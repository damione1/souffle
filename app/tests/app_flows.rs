//! Smoke-level end-to-end tests for the two critical lifecycles: dictation
//! round-trip and "meeting stop persists a meeting". Drives the real command
//! functions from `souffle_lib::commands` against a plain `Arc<AppState>`,
//! with a `MockEngine` swapped in for the transcription engine (via the
//! actor's injectable `EngineFactory`) and a temp-file SQLite database. No
//! GPU, no real audio hardware.
//!
//! SOU-191 note: before this ticket, `AppState` was managed inside a
//! `tauri::test::MockRuntime` app because commands took `tauri::State`/
//! `AppHandle`, and `stop_meeting_recording`'s background finalize task
//! specifically could not be driven here — building a real, window-backed
//! `AppHandle<Wry>` needs the platform event loop, which conflicts with the
//! `cargo test` harness's threading model. Now that commands take
//! `Arc<AppState>` directly (owned, 'static, no runtime container), that
//! whole workaround is gone: `stop_meeting_recording` runs as the literal,
//! unmodified command below, same as everything else in this suite.

// `other => panic!("expected X, got {other:?}")` is the assertion itself here:
// a new variant makes the test fail loudly with the state it actually saw,
// which is the property the lint protects, reached another way. Enumerating
// nine variants per assertion would bury it.
#![allow(clippy::wildcard_enum_match_arm)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};
use tempfile::TempDir;

use souffle_lib::audio::{AudioChunk, AudioMessage};
use souffle_lib::commands;
use souffle_lib::constants::MIMI_FRAME_SIZE;
use souffle_lib::db::Database;
use souffle_lib::engine::mock::MockEngine;
use souffle_lib::engine::{
    TranscriptionEngine, TranscriptionSegment, default_transcription_profile,
};
use souffle_lib::pipeline::EngineActorHandle;
use souffle_lib::progress::ProgressChannel;
use souffle_lib::settings::AppSettings;
use souffle_lib::state::{AppState, AudioCommand};
use souffle_lib::state_machine::{AppStateMachine, StateAction};

/// Spawn the engine actor with a `MockEngine` in place of the real
/// transcription backend, mirroring `pipeline::actor::tests::spawn_with_mock`.
fn spawn_mock_actor(mock: MockEngine) -> (EngineActorHandle, Sender<AudioMessage>) {
    let (audio_tx, audio_rx) = crossbeam_channel::unbounded();
    let cell = std::sync::Mutex::new(Some(mock));
    let actor = EngineActorHandle::spawn(
        audio_rx,
        Arc::new(std::sync::atomic::AtomicU64::new(0)),
        Arc::new(std::sync::Mutex::new(None)),
        Box::new(move |_profile| {
            cell.lock()
                .unwrap()
                .take()
                .map(|m| Box::new(m) as Box<dyn TranscriptionEngine>)
                .ok_or_else(|| "mock engine already taken".to_string())
        }),
    )
    .expect("spawn engine actor");
    (actor, audio_tx)
}

/// Drive the app-level state machine through Idle -> Ready, the same
/// sequence `commands::load_model` runs, and load the mock engine so the
/// actor has something to transcribe with.
fn bring_to_ready(state: &AppState, actor: &EngineActorHandle) {
    let profile = default_transcription_profile();
    actor
        .load_model(profile.clone(), PathBuf::from("/tmp"))
        .expect("mock engine load");

    state
        .apply_transition(StateAction::StartDownload {
            profile: profile.clone(),
        })
        .unwrap();
    state
        .apply_transition(StateAction::DownloadComplete)
        .unwrap();
    state
        .apply_transition(StateAction::StartLoad {
            profile: profile.clone(),
        })
        .unwrap();
    state.apply_transition(StateAction::LoadComplete).unwrap();
}

/// Test harness: everything needed to call commands end-to-end plus the
/// pieces (audio channel, actor, db) needed to drive/inspect them directly.
struct Harness {
    state: Arc<AppState>,
    db: Arc<Database>,
    /// Kept alive via `state.engine_actor` (same `Arc`); nothing in this
    /// test suite needs to touch it directly anymore now that
    /// `stop_meeting_recording` runs unmodified (see the module doc).
    audio_msg_tx: Sender<AudioMessage>,
    /// The mock consumes queued capture commands before emitting EOS. A
    /// pending Start owns its meeting until consumed, just like real capture.
    pub audio_cmd_rx: Receiver<AudioCommand>,
    _tmp: TempDir,
}

impl Harness {
    fn finish_mock_capture(&self, session_id: u64) {
        // This fixture has no native capture or Ogg writer. Consuming Start
        // completes its capture ownership before the mock produces EOS.
        self.audio_cmd_rx.try_iter().for_each(drop);
        self.audio_msg_tx
            .send(AudioMessage::EndOfStream { session_id })
            .unwrap();
    }
}

fn build_harness(mock: MockEngine) -> Harness {
    let tmp = TempDir::new().expect("tempdir");
    let db = Arc::new(Database::open(&tmp.path().join("test.db")).expect("open test db"));

    // Test-friendly settings: no auto-stop timers, no feedback sound playback.
    AppSettings {
        meeting_autostop_enabled: false,
        feedback_sounds_enabled: false,
        ..AppSettings::default()
    }
    .save(&db)
    .expect("save test settings");

    let (actor, audio_msg_tx) = spawn_mock_actor(mock);
    let actor = Arc::new(actor);

    let (audio_cmd_tx, audio_cmd_rx) = crossbeam_channel::unbounded::<AudioCommand>();
    let audio_rms = Arc::new(AtomicU32::new(0f32.to_bits()));

    let mut state = AppState::new(audio_cmd_tx, Arc::clone(&actor), Arc::clone(&db), audio_rms);
    state.recordings_root = tmp.path().join("recordings");
    // The synthetic chunks are not speech: without a voice gate they reach
    // the mock engine.
    state.vad_model_path = None;
    // Without a tap the session stays in single-stream mode, away from the
    // diarized dual-lane path.
    state.system_audio.mount = || Err("no tap in a test".into());
    let state = Arc::new(state);
    bring_to_ready(&state, &actor);

    Harness {
        state,
        db,
        audio_msg_tx,
        audio_cmd_rx,
        _tmp: tmp,
    }
}

#[test]
fn recording_settings_commands_refuse_reset_and_rebind_but_keep_hot_swap() {
    let h = build_harness(MockEngine::new());
    let profile = default_transcription_profile();
    let before = h.db.get_all_settings().unwrap();
    for machine in [
        AppStateMachine::RecordingDictation {
            profile: profile.clone(),
            session_id: 1,
        },
        AppStateMachine::RecordingMeeting {
            profile: profile.clone(),
            session_id: 1,
            meeting_id: "fixture".into(),
        },
        AppStateMachine::Stopping {
            profile: profile.clone(),
            was_recording: souffle_lib::state_machine::RecordingKind::Dictation,
        },
        AppStateMachine::Ready { profile },
    ] {
        let starting = !machine.is_recording();
        *h.state.machine.lock().unwrap() = machine;
        if starting {
            h.state.capture_start.begin(1);
        }
        assert!(commands::settings_capture_busy(&h.state).unwrap());
        assert!(
            commands::save_shortcuts(
                h.state.clone(),
                commands::get_shortcuts(h.state.clone()).unwrap()
            )
            .is_err()
        );
        assert!(
            souffle_lib::async_runtime::block_on(commands::reset_input_sample_rate(
                h.state.clone(),
                "fixture-mic".into()
            ))
            .is_err()
        );
        assert_eq!(h.db.get_all_settings().unwrap(), before);
        assert!(h.audio_cmd_rx.try_recv().is_err());
        h.state.capture_start.abandon(1);
    }
}

/// A non-silent chunk carrying exactly one engine frame's worth of samples,
/// tagged for the given session (matches `pipeline::actor::tests::audio_chunk`).
fn audio_chunk(session_id: u64) -> AudioMessage {
    AudioMessage::Chunk(AudioChunk {
        queue_permit: None,
        session_id,
        samples: vec![0.1f32; MIMI_FRAME_SIZE],
        captured_at: std::time::Instant::now(),
        speaker: None,
    })
}

/// `stop_meeting_recording` is a decoupled stop: it returns once the state
/// machine reaches `Stopping`, while the drain+save finishes on a background
/// task. Tests that need the stop fully settled (machine back to `Ready`,
/// the meeting row saved) poll for it instead of assuming it finished
/// synchronously.
async fn wait_until_ready(state: &AppState) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if matches!(
            state.current_machine_state().unwrap(),
            AppStateMachine::Ready { .. }
        ) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("machine did not reach Ready within the deadline");
}

/// A channel that appends every message to a shared `Vec`, so tests can
/// assert on what streamed back.
fn collecting_channel() -> (
    Arc<std::sync::Mutex<Vec<TranscriptionSegment>>>,
    ProgressChannel<TranscriptionSegment>,
) {
    let collected: Arc<std::sync::Mutex<Vec<TranscriptionSegment>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let collected_ref = Arc::clone(&collected);
    let channel = ProgressChannel::new(move |segment| {
        collected_ref.lock().unwrap().push(segment);
    });
    (collected, channel)
}

/// SOU-334: the transcript popover used to add a whole entry, which the
/// dictionary refuses for a term it already holds, so a second alias was lost.
#[tokio::test]
async fn a_second_alias_saved_from_a_transcript_word_joins_the_first() {
    let h = build_harness(MockEngine::new());
    for alias in ["Olama", "Oh lama"] {
        commands::save_dictionary_alias(h.state.clone(), "Ollama".into(), Some(alias.into()))
            .unwrap();
    }
    let entries = h.db.list_dictionary_entries().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].term, "Ollama");
    assert_eq!(entries[0].pronunciation.as_deref(), Some("Olama, Oh lama"));
    assert!(commands::save_dictionary_alias(h.state.clone(), "  ".into(), None).is_err());
}

/// SOU-334: an engine that emits one word per segment never shows the live
/// filter an alias of several words; the pass over the finished dictation does.
#[tokio::test]
async fn a_finished_dictation_gets_its_alias_of_several_words_replaced() {
    let h = build_harness(MockEngine::new());
    h.db.set_setting("dictionary_correction", "false").unwrap();
    let dictated = "le moteur vee six tourne";
    assert_eq!(
        commands::correct_dictation_text(h.state.clone(), dictated.into()),
        dictated,
        "an empty dictionary changes nothing"
    );
    commands::add_dictionary_entry(h.state.clone(), "V6".into(), Some("vee six".into()), None)
        .unwrap();
    assert_eq!(
        commands::correct_dictation_text(h.state.clone(), dictated.into()),
        "le moteur V6 tourne"
    );
}

/// The rows of the settings that used to turn the text filters off are ignored.
#[tokio::test]
async fn dictations_and_meetings_always_go_through_the_text_filters() {
    for meeting in [false, true] {
        let h = build_harness(MockEngine::new().with_transcribe_response(
            Ok(vec![TranscriptionSegment {
                text: "euh le moteur vee six tourne".into(),
                start_time: 0.0,
                end_time: 1.0,
                is_final: true,
                language: Some("fr".into()),
                confidence: Some(0.9),
                speaker: None,
            }]),
            1,
        ));
        for key in ["filler_removal", "dictionary_correction"] {
            h.db.set_setting(key, "false").unwrap();
        }
        commands::add_dictionary_entry(h.state.clone(), "V6".into(), Some("vee six".into()), None)
            .unwrap();
        let (collected, channel) = collecting_channel();
        if meeting {
            commands::start_meeting_recording(h.state.clone(), "Weekly".into(), None, channel)
                .await
                .unwrap();
        } else {
            commands::start_transcription(h.state.clone(), channel, false)
                .await
                .unwrap();
        }
        let session_id = match h.state.current_machine_state().unwrap() {
            AppStateMachine::RecordingDictation { session_id, .. }
            | AppStateMachine::RecordingMeeting { session_id, .. } => session_id,
            other => panic!("expected a recording, got {other:?}"),
        };
        h.audio_msg_tx.send(audio_chunk(session_id)).unwrap();
        h.finish_mock_capture(session_id);
        if meeting {
            commands::stop_meeting_recording(h.state.clone())
                .await
                .unwrap();
        } else {
            commands::stop_transcription(h.state.clone()).await.unwrap();
        }
        wait_until_ready(&h.state).await;
        let texts: Vec<String> = collected
            .lock()
            .unwrap()
            .iter()
            .map(|segment| segment.text.clone())
            .collect();
        assert_eq!(texts, ["le moteur V6 tourne"], "meeting: {meeting}");
    }
}

#[tokio::test]
async fn dictionary_learning_modes_keep_live_session_and_manual_aliases_immediate() {
    use souffle_lib::engine::Speaker;
    use souffle_lib::settings::DictionaryLearningMode;

    for mode in DictionaryLearningMode::ALL {
        let segment = TranscriptionSegment {
            text: "use Kubernetis".into(),
            start_time: 3.0,
            end_time: 4.0,
            is_final: true,
            language: Some("en".into()),
            confidence: Some(0.9),
            speaker: Some(Speaker::Me),
        };
        let h =
            build_harness(MockEngine::new().with_transcribe_response(Ok(vec![segment.clone()]), 1));
        let mut settings = AppSettings::load(&h.db).unwrap();
        settings.dictionary_learning_mode = mode;
        settings.save(&h.db).unwrap();
        let (collected, channel) = collecting_channel();
        commands::start_meeting_recording(h.state.clone(), "Learning".into(), None, channel)
            .await
            .unwrap();
        let (session_id, meeting_id) = match h.state.current_machine_state().unwrap() {
            AppStateMachine::RecordingMeeting {
                session_id,
                meeting_id,
                ..
            } => (session_id, meeting_id),
            other => panic!("expected recording meeting, got {other:?}"),
        };
        let other = TranscriptionSegment {
            text: "other speaker".into(),
            start_time: 4.5,
            end_time: 5.5,
            speaker: Some(Speaker::Them),
            ..segment.clone()
        };
        {
            let mut acc = h.state.meeting_accumulator.lock().unwrap();
            acc.as_mut().unwrap().new_segments = vec![segment.clone(), other.clone()];
        }
        let session_started_at = h
            .state
            .meeting_accumulator
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .session_started_at;
        for context in [
            commands::LiveParagraphEditContext {
                session_started_at: session_started_at - chrono::Duration::seconds(1),
                original_text: segment.text.clone(),
            },
            commands::LiveParagraphEditContext {
                session_started_at,
                original_text: "stale editor text".into(),
            },
        ] {
            assert!(
                commands::apply_live_paragraph_edit_checked(
                    h.state.clone(),
                    meeting_id.clone(),
                    vec![0],
                    "bad stale update".into(),
                    context,
                )
                .is_err()
            );
        }
        let updates = commands::apply_live_paragraph_edit_checked(
            h.state.clone(),
            meeting_id.clone(),
            vec![0],
            "use Kubernetes".into(),
            commands::LiveParagraphEditContext {
                session_started_at,
                original_text: segment.text.clone(),
            },
        )
        .unwrap();
        assert_eq!(updates, vec![(0, "use Kubernetes".into())]);
        {
            let acc = h.state.meeting_accumulator.lock().unwrap();
            let segments = &acc.as_ref().unwrap().new_segments;
            assert_eq!(segments[0].text, "use Kubernetes");
            assert_eq!(
                (
                    segments[0].start_time,
                    segments[0].end_time,
                    segments[0].speaker
                ),
                (segment.start_time, segment.end_time, segment.speaker)
            );
            assert_eq!(
                (
                    segments[1].text.as_str(),
                    segments[1].start_time,
                    segments[1].end_time,
                    segments[1].speaker
                ),
                (
                    other.text.as_str(),
                    other.start_time,
                    other.end_time,
                    other.speaker
                )
            );
        }
        assert!(h.db.list_dictionary_entries().unwrap().is_empty());
        let pending_count = match mode {
            DictionaryLearningMode::Suggestions => 1,
            DictionaryLearningMode::Disabled | DictionaryLearningMode::Automatic => 0,
        };
        assert_eq!(
            h.db.list_dictionary_suggestions().unwrap().len(),
            pending_count
        );
        commands::add_dictionary_entry(
            h.state.clone(),
            "Manual".into(),
            Some("manuel".into()),
            None,
        )
        .unwrap();
        assert_eq!(
            h.db.list_dictionary_entries().unwrap()[0]
                .pronunciation
                .as_deref(),
            Some("manuel")
        );
        h.audio_msg_tx.send(audio_chunk(session_id)).unwrap();
        h.audio_msg_tx
            .send(AudioMessage::EndOfStream { session_id })
            .unwrap();
        commands::stop_meeting_recording(h.state.clone())
            .await
            .unwrap();
        wait_until_ready(&h.state).await;
        assert!(
            collected
                .lock()
                .unwrap()
                .iter()
                .any(|segment| segment.text == "use Kubernetes"),
            "session correction must apply immediately in {mode:?}"
        );
        assert_eq!(
            h.db.list_dictionary_suggestions().unwrap().len(),
            pending_count
        );
    }
}

#[tokio::test]
async fn meeting_stop_persists_meeting() {
    let mock = MockEngine::new().with_transcribe_response(
        Ok(vec![TranscriptionSegment {
            text: "hello meeting".to_string(),
            start_time: 0.0,
            end_time: 1.0,
            is_final: true,
            language: Some("en".to_string()),
            confidence: Some(0.9),
            speaker: None,
        }]),
        1,
    );
    let h = build_harness(mock);
    let state = Arc::clone(&h.state);

    let (collected, channel) = collecting_channel();

    commands::start_meeting_recording(Arc::clone(&state), "Weekly Sync".to_string(), None, channel)
        .await
        .expect("start_meeting_recording");

    let (session_id, meeting_id) = match state.current_machine_state().unwrap() {
        AppStateMachine::RecordingMeeting {
            session_id,
            meeting_id,
            ..
        } => (session_id, meeting_id),
        other => panic!("expected RecordingMeeting after start, got {other:?}"),
    };

    // Feed one synthetic audio frame through the actor's audio channel
    // directly — there's no real AudioCapture thread in this test, so this
    // stands in for the microphone.
    h.audio_msg_tx.send(audio_chunk(session_id)).unwrap();
    h.finish_mock_capture(session_id);

    let returned_id = commands::stop_meeting_recording(Arc::clone(&state))
        .await
        .expect("stop_meeting_recording");
    assert_eq!(returned_id, meeting_id);

    // Decoupled stop: the background drain+save runs after the command
    // returns.
    wait_until_ready(&state).await;

    // Segments streamed live during the meeting.
    let streamed = collected.lock().unwrap();
    assert!(
        streamed.iter().any(|s| s.text == "hello meeting"),
        "expected a live-streamed 'hello meeting' segment, got: {:?}",
        streamed.iter().map(|s| &s.text).collect::<Vec<_>>()
    );
    drop(streamed);

    // The meeting row exists with ended_at set and the segment persisted —
    // the actual "stop persists a meeting" assertion.
    let meeting =
        h.db.load_meeting(&meeting_id)
            .expect("load persisted meeting");
    assert_eq!(meeting.title, "Weekly Sync");
    assert!(meeting.ended_at.is_some(), "meeting should be finalized");
    assert!(
        meeting.segments.iter().any(|s| s.text == "hello meeting"),
        "expected the transcribed segment to be persisted, got: {:?}",
        meeting.segments.iter().map(|s| &s.text).collect::<Vec<_>>()
    );

    let list = commands::list_meetings(Arc::clone(&state)).expect("list_meetings");
    assert!(
        list.iter().any(|m| m.id == meeting_id),
        "expected the finalized meeting to show up in list_meetings"
    );
}

#[tokio::test]
async fn dictation_round_trip() {
    let mock = MockEngine::new().with_transcribe_response(
        Ok(vec![TranscriptionSegment {
            text: "hello dictation".to_string(),
            start_time: 0.0,
            end_time: 1.0,
            is_final: true,
            language: Some("en".to_string()),
            confidence: Some(0.9),
            speaker: None,
        }]),
        1,
    );
    let h = build_harness(mock);
    let state = Arc::clone(&h.state);

    let (collected, channel) = collecting_channel();

    commands::start_transcription(Arc::clone(&state), channel, false)
        .await
        .expect("start_transcription");

    let session_id = match state.current_machine_state().unwrap() {
        AppStateMachine::RecordingDictation { session_id, .. } => session_id,
        other => panic!("expected RecordingDictation after start, got {other:?}"),
    };

    h.audio_msg_tx.send(audio_chunk(session_id)).unwrap();
    h.finish_mock_capture(session_id);

    commands::stop_transcription(Arc::clone(&state))
        .await
        .expect("stop_transcription");

    assert!(matches!(
        state.current_machine_state().unwrap(),
        AppStateMachine::Ready { .. }
    ));

    let streamed = collected.lock().unwrap();
    let full_text: String = streamed
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        full_text.contains("hello dictation"),
        "expected the dictation callback to receive the transcribed text, got: {full_text:?}"
    );
    drop(streamed);

    // Mirrors what the UI does after a dictation session ends: save the
    // assembled text to history.
    commands::add_dictation_entry(Arc::clone(&state), full_text.clone())
        .expect("add_dictation_entry");

    let history =
        commands::list_dictation_entries(Arc::clone(&state), None).expect("list_dictation_entries");
    assert!(
        history.iter().any(|e| e.text == full_text),
        "expected the dictation entry to be saved to history, got: {:?}",
        history.iter().map(|e| &e.text).collect::<Vec<_>>()
    );
}

/// SOU-044: the dictation shortcut's `stop_transcription` must refuse to
/// touch a meeting recording, not silently stop it (and lose the
/// accumulator) as if it were a dictation session.
#[tokio::test]
async fn stop_transcription_refuses_a_meeting_recording() {
    let mock = MockEngine::new().with_transcribe_response(
        Ok(vec![TranscriptionSegment {
            text: "hello meeting".to_string(),
            start_time: 0.0,
            end_time: 1.0,
            is_final: true,
            language: Some("en".to_string()),
            confidence: Some(0.9),
            speaker: None,
        }]),
        1,
    );
    let h = build_harness(mock);
    let state = Arc::clone(&h.state);

    let (_collected, channel) = collecting_channel();

    commands::start_meeting_recording(Arc::clone(&state), "Weekly Sync".to_string(), None, channel)
        .await
        .expect("start_meeting_recording");

    let meeting_id = match state.current_machine_state().unwrap() {
        AppStateMachine::RecordingMeeting { meeting_id, .. } => meeting_id,
        other => panic!("expected RecordingMeeting after start, got {other:?}"),
    };

    let result = commands::stop_transcription(Arc::clone(&state)).await;
    assert!(
        result.is_err(),
        "stop_transcription must refuse a meeting recording, got {result:?}"
    );

    assert!(
        matches!(
            state.current_machine_state().unwrap(),
            AppStateMachine::RecordingMeeting { .. }
        ),
        "the meeting must still be recording after the refused stop"
    );

    let accumulator_meeting_id = state
        .meeting_accumulator
        .lock()
        .unwrap()
        .as_ref()
        .map(|m| m.id.clone());
    assert_eq!(
        accumulator_meeting_id,
        Some(meeting_id),
        "meeting_accumulator must be left intact by the refused stop"
    );
}

/// Regression test for SOU-040: `peek_sleep_paused_meeting` must not clear
/// the flag on read (the old `take_sleep_paused_meeting` did, which burned
/// the id before the frontend had a chance to wait out a still-draining
/// sleep-triggered stop). The flag only goes away once a recording actually
/// starts again, via `launch_meeting`.
#[tokio::test]
async fn sleep_paused_meeting_flag_survives_peek_and_clears_on_resume() {
    let mock = MockEngine::new().with_transcribe_response(
        Ok(vec![TranscriptionSegment {
            text: "before sleep".to_string(),
            start_time: 0.0,
            end_time: 1.0,
            is_final: true,
            language: Some("en".to_string()),
            confidence: Some(0.9),
            speaker: None,
        }]),
        1,
    );
    let h = build_harness(mock);
    let state = Arc::clone(&h.state);

    let (_collected, channel) = collecting_channel();
    commands::start_meeting_recording(Arc::clone(&state), "Sleepy Sync".to_string(), None, channel)
        .await
        .expect("start_meeting_recording");

    let (session_id, meeting_id) = match state.current_machine_state().unwrap() {
        AppStateMachine::RecordingMeeting {
            session_id,
            meeting_id,
            ..
        } => (session_id, meeting_id),
        other => panic!("expected RecordingMeeting after start, got {other:?}"),
    };

    h.audio_msg_tx.send(audio_chunk(session_id)).unwrap();
    h.finish_mock_capture(session_id);

    // Mirror handle_system_will_sleep: remember the id, then stop through
    // the same command a user-initiated stop takes.
    state.set_sleep_paused_meeting(meeting_id.clone());
    commands::stop_meeting_recording(Arc::clone(&state))
        .await
        .expect("stop_meeting_recording");
    wait_until_ready(&state).await;

    // Two peeks in a row (matching the UI's wake handling plus a
    // belt-and-braces recheck) must both see the id: neither call may
    // consume it.
    assert_eq!(
        commands::get_meeting_delete_block(&state, &meeting_id).unwrap(),
        None,
        "mock capture and DB writers must be quiescent before resume"
    );
    assert_eq!(
        commands::peek_sleep_paused_meeting(Arc::clone(&state)),
        Some(meeting_id.clone())
    );
    assert_eq!(
        commands::peek_sleep_paused_meeting(Arc::clone(&state)),
        Some(meeting_id.clone())
    );

    // Resuming goes through launch_meeting, which clears the flag
    // unconditionally: a later wake must not re-offer this meeting.
    let (_collected2, channel2) = collecting_channel();
    commands::resume_meeting_recording(Arc::clone(&state), meeting_id.clone(), channel2)
        .await
        .expect("resume_meeting_recording");

    assert_eq!(
        commands::peek_sleep_paused_meeting(Arc::clone(&state)),
        None
    );
}

#[tokio::test]
async fn queued_capture_start_keeps_delete_and_resume_blocked_after_machine_ready() {
    let h = build_harness(MockEngine::new());
    let state = Arc::clone(&h.state);
    commands::start_meeting_recording(
        Arc::clone(&state),
        "Queued capture".into(),
        None,
        ProgressChannel::new(|_| {}),
    )
    .await
    .unwrap();
    let (session_id, meeting_id) = match state.current_machine_state().unwrap() {
        AppStateMachine::RecordingMeeting {
            session_id,
            meeting_id,
            ..
        } => (session_id, meeting_id),
        other => panic!("expected RecordingMeeting, got {other:?}"),
    };
    // Deliberately forge actor EOS without consuming capture's queued Start:
    // the actor/DB may finish first, but this message could still open Ogg.
    h.audio_msg_tx
        .send(AudioMessage::EndOfStream { session_id })
        .unwrap();
    commands::stop_meeting_recording(Arc::clone(&state))
        .await
        .unwrap();
    wait_until_ready(&state).await;
    assert_eq!(
        commands::get_meeting_delete_block(&state, &meeting_id).unwrap(),
        Some(souffle_lib::meeting_access::MeetingDeleteBlockReason::Finalizing)
    );
    let before = serde_json::to_value(state.db.load_meeting(&meeting_id).unwrap()).unwrap();
    assert!(commands::delete_meeting(Arc::clone(&state), meeting_id.clone()).is_err());
    assert!(
        commands::resume_meeting_recording(
            Arc::clone(&state),
            meeting_id.clone(),
            ProgressChannel::new(|_| {}),
        )
        .await
        .is_err()
    );
    assert_eq!(
        serde_json::to_value(state.db.load_meeting(&meeting_id).unwrap()).unwrap(),
        before
    );
    h.audio_cmd_rx.try_iter().for_each(drop);
    assert_eq!(
        commands::get_meeting_delete_block(&state, &meeting_id).unwrap(),
        None
    );
    commands::resume_meeting_recording(
        Arc::clone(&state),
        meeting_id,
        ProgressChannel::new(|_| {}),
    )
    .await
    .unwrap();
    let resumed_session_id = match state.current_machine_state().unwrap() {
        AppStateMachine::RecordingMeeting { session_id, .. } => session_id,
        other => panic!("expected resumed meeting, got {other:?}"),
    };
    h.finish_mock_capture(resumed_session_id);
    commands::stop_meeting_recording(Arc::clone(&state))
        .await
        .unwrap();
    wait_until_ready(&state).await;
}

/// `clear_sleep_paused_meeting` lets the frontend drop the flag on an
/// explicit user refusal (or once a resume actually starts) without going
/// through a full recording start.
#[tokio::test]
async fn clear_sleep_paused_meeting_command_clears_without_resuming() {
    let h = build_harness(MockEngine::new());
    let state = Arc::clone(&h.state);

    state.set_sleep_paused_meeting("meeting-x".to_string());
    assert_eq!(
        commands::peek_sleep_paused_meeting(Arc::clone(&state)),
        Some("meeting-x".to_string())
    );

    commands::clear_sleep_paused_meeting(Arc::clone(&state));

    assert_eq!(
        commands::peek_sleep_paused_meeting(Arc::clone(&state)),
        None
    );
}

#[tokio::test]
async fn failed_resume_preserves_sleep_paused_flag() {
    let h = build_harness(MockEngine::new());
    let state = Arc::clone(&h.state);

    // Mock a sleeping meeting
    state.set_sleep_paused_meeting("meeting-x".to_string());
    assert_eq!(
        commands::peek_sleep_paused_meeting(Arc::clone(&state)),
        Some("meeting-x".to_string())
    );

    // Drop the audio receiver so the command channel send in start_pipeline_blocking fails
    drop(h.audio_cmd_rx);

    let (_collected, channel) = collecting_channel();
    let result =
        commands::resume_meeting_recording(Arc::clone(&state), "meeting-x".to_string(), channel)
            .await;
    assert!(
        result.is_err(),
        "resume should fail because audio cmd channel is dropped"
    );

    // The flag must survive because the resume failed
    assert_eq!(
        commands::peek_sleep_paused_meeting(Arc::clone(&state)),
        Some("meeting-x".to_string())
    );
}
