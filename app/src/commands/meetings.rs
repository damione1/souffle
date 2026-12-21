use std::path::PathBuf;
use std::sync::Arc;

use crate::db::search::SearchResult;
use crate::engine::TranscriptionSegment;
use crate::export::{self, ExportFormat};
use crate::progress::ProgressChannel;
use crate::settings::AppSettings;
use crate::state::AppState;

/// Native save panel. Must be called from the main thread (`native::dialog`'s
/// own precondition) — callers in `souffle-slint` already have a
/// `run_on_main_thread` helper for exactly this.
pub(crate) fn pick_save_path(file_name: &str, extension: &str) -> Result<Option<PathBuf>, String> {
    crate::native::dialog::pick_save_path(file_name, extension)
}

/// List all saved meetings
pub fn list_meetings(
    state: Arc<AppState>,
) -> Result<Vec<crate::transcript::MeetingListItem>, String> {
    state.db.list_meetings()
}

/// Get a full meeting transcript by ID
pub fn get_meeting(
    state: Arc<AppState>,
    id: String,
) -> Result<crate::transcript::MeetingTranscript, String> {
    state.db.load_meeting(&id)
}

/// Delete a meeting by ID, including any recorded audio.
pub fn delete_meeting(
    state: Arc<AppState>,
    id: String,
) -> Result<(), crate::meeting_access::MeetingDeleteError> {
    let recordings_dir = state.recordings_root.join(&id);
    delete_meeting_in(&state, &id, &recordings_dir)
}

fn delete_meeting_in(
    state: &AppState,
    id: &str,
    recordings_dir: &std::path::Path,
) -> Result<(), crate::meeting_access::MeetingDeleteError> {
    state.meeting_access.delete(&state.machine, id, || {
        state.compression.cancel(id);
        state.db.delete_meeting(id)?;
        if recordings_dir.exists()
            && let Err(e) = std::fs::remove_dir_all(recordings_dir)
        {
            tracing::warn!(meeting_id = %id, "Failed to delete meeting recordings: {e}");
        }

        Ok(())
    })
}

/// The same authoritative permission used by rendering, handlers and delete.
pub fn get_meeting_delete_block(
    state: &AppState,
    id: &str,
) -> Result<
    Option<crate::meeting_access::MeetingDeleteBlockReason>,
    crate::meeting_access::PoisonedLock,
> {
    state.meeting_access.block(&state.machine, id)
}

/// Edits, exports and summaries read a snapshot of the meeting, so they refuse
/// the id a live writer still owns. Other meetings stay available meanwhile.
pub fn ensure_meeting_released(
    state: &AppState,
    id: &str,
) -> Result<(), crate::meeting_access::MeetingDeleteError> {
    use crate::meeting_access::MeetingDeleteError;
    match get_meeting_delete_block(state, id)? {
        Some(reason) => Err(MeetingDeleteError::Blocked(reason)),
        None => Ok(()),
    }
}

/// A text export only reads, so a recording meeting can export its current
/// state. Starting and finalizing still refuse: the stored meeting is then
/// mid-rewrite.
fn ensure_meeting_text_exportable(
    state: &AppState,
    id: &str,
) -> Result<(), crate::meeting_access::MeetingDeleteError> {
    use crate::meeting_access::{MeetingDeleteBlockReason, MeetingDeleteError};
    match get_meeting_delete_block(state, id)? {
        Some(
            reason @ (MeetingDeleteBlockReason::Starting | MeetingDeleteBlockReason::Finalizing),
        ) => Err(MeetingDeleteError::Blocked(reason)),
        Some(MeetingDeleteBlockReason::Recording) | None => Ok(()),
    }
}

/// The stored meeting, or for the meeting being recorded its state so far:
/// every final segment flushed first, and the running session counted in the
/// duration the header still holds at zero.
fn load_meeting_for_export(
    state: &AppState,
    id: &str,
) -> Result<crate::transcript::MeetingTranscript, String> {
    use crate::lock_ext::MutexExt;
    let live_session_start = state
        .meeting_accumulator
        .acquire()?
        .as_ref()
        .filter(|meeting| meeting.id == id)
        .map(|meeting| meeting.session_started_at);
    if live_session_start.is_some() {
        crate::commands::flush_live_meeting_segments(state);
    }
    let mut meeting = state.db.load_meeting(id)?;
    if let Some(started_at) = live_session_start {
        let running = (chrono::Utc::now() - started_at).num_milliseconds().max(0) as f64 / 1000.0;
        meeting.duration_seconds = meeting
            .recording_sessions
            .iter()
            .map(|session| session.duration_seconds)
            .sum::<f64>()
            + running;
    }
    Ok(meeting)
}

#[cfg(test)]
mod delete_guard {
    use super::*;
    use crate::engine::default_transcription_profile;
    use crate::meeting_access::{MeetingDeleteBlockReason, MeetingDeleteError, PoisonedLock};
    use crate::pipeline::EngineActorHandle;
    use crate::state_machine::{AppStateMachine, RecordingKind};
    use crate::test_helpers::fixtures::{sample_meeting, test_db};

    fn fixture() -> (Arc<AppState>, tempfile::TempDir) {
        let (db, dir) = test_db();
        db.save_meeting(&sample_meeting("active")).unwrap();
        db.save_meeting(&sample_meeting("old")).unwrap();
        let (_audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let actor = EngineActorHandle::spawn(
            audio_rx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(std::sync::Mutex::new(None)),
            Box::new(|_| Err("No engine needed".into())),
        )
        .unwrap();
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        let state = Arc::new(AppState::new(
            cmd_tx,
            Arc::new(actor),
            Arc::new(db),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ));
        std::fs::create_dir(dir.path().join("audio")).unwrap();
        std::fs::write(dir.path().join("audio/0.ogg"), b"isolated recording").unwrap();
        (state, dir)
    }

    fn assert_protected(machine: AppStateMachine) {
        let (state, dir) = fixture();
        *state.machine.lock().unwrap() = machine;
        let before = serde_json::to_value(state.db.load_meeting("active").unwrap()).unwrap();
        let audio = std::fs::read(dir.path().join("audio/0.ogg")).unwrap();
        let result = delete_meeting_in(&state, "active", &dir.path().join("audio"));
        assert!(
            matches!(result, Err(MeetingDeleteError::Blocked(_))),
            "owned meeting deletion must be refused; got {result:?}"
        );
        assert_eq!(
            serde_json::to_value(state.db.load_meeting("active").unwrap()).unwrap(),
            before
        );
        assert_eq!(
            std::fs::read(dir.path().join("audio/0.ogg")).unwrap(),
            audio
        );
        assert_eq!(state.db.search_text("Hello", 20).unwrap().len(), 2);
    }

    #[test]
    fn poisoned_state_lock_is_a_typed_refusal_without_mutation() {
        let (state, dir) = fixture();
        let poison = Arc::clone(&state);
        std::thread::spawn(move || {
            let _machine = poison.machine.lock().unwrap();
            panic!("poison the state machine lock");
        })
        .join()
        .unwrap_err();
        let before = serde_json::to_value(state.db.load_meeting("active").unwrap()).unwrap();

        assert_eq!(
            get_meeting_delete_block(&state, "active"),
            Err(PoisonedLock::Machine)
        );
        assert!(matches!(
            ensure_meeting_released(&state, "active"),
            Err(MeetingDeleteError::Lock(PoisonedLock::Machine))
        ));
        assert!(matches!(
            delete_meeting_in(&state, "active", &dir.path().join("audio")),
            Err(MeetingDeleteError::Lock(PoisonedLock::Machine))
        ));
        assert!(matches!(
            crate::async_runtime::block_on(summarize_meeting_with_settings(
                state.clone(),
                "active".into(),
                "unused-model".into(),
                None,
                ProgressChannel::new(|_| {}),
                AppSettings::default(),
            )),
            Err(SummaryCommandError::Database { .. })
        ));
        assert_eq!(
            serde_json::to_value(state.db.load_meeting("active").unwrap()).unwrap(),
            before
        );
        assert!(dir.path().join("audio/0.ogg").exists());
    }

    #[test]
    fn failed_delete_action_is_distinct_from_a_refusal() {
        let (state, dir) = fixture();
        let result = state.meeting_access.delete(&state.machine, "old", || {
            Err::<(), _>("disk full".to_string())
        });
        assert!(matches!(result, Err(MeetingDeleteError::Failed(detail)) if detail == "disk full"));
        let lease = state.meeting_access.reserve("active").unwrap();
        assert!(matches!(
            delete_meeting(Arc::clone(&state), "active".into()),
            Err(MeetingDeleteError::Blocked(
                MeetingDeleteBlockReason::Starting
            ))
        ));
        drop(lease);
        assert!(dir.path().join("audio/0.ogg").exists());
    }

    #[test]
    fn recording_meeting_refuses_delete_without_mutating_db_or_audio() {
        assert_protected(AppStateMachine::RecordingMeeting {
            profile: default_transcription_profile(),
            session_id: 1,
            meeting_id: "active".into(),
        });
    }

    #[test]
    fn stopping_meeting_refuses_delete_without_mutating_db_or_audio() {
        assert_protected(AppStateMachine::Stopping {
            profile: default_transcription_profile(),
            was_recording: RecordingKind::Meeting {
                meeting_id: "active".into(),
            },
        });
    }

    #[test]
    fn old_meeting_remains_deletable_while_another_records_or_finalizes() {
        for machine in [
            AppStateMachine::RecordingMeeting {
                profile: default_transcription_profile(),
                session_id: 1,
                meeting_id: "active".into(),
            },
            AppStateMachine::Stopping {
                profile: default_transcription_profile(),
                was_recording: RecordingKind::Meeting {
                    meeting_id: "active".into(),
                },
            },
        ] {
            let (state, dir) = fixture();
            *state.machine.lock().unwrap() = machine;
            let before = serde_json::to_value(state.db.load_meeting("active").unwrap()).unwrap();
            let active_audio = std::fs::read(dir.path().join("audio/0.ogg")).unwrap();
            std::fs::create_dir(dir.path().join("old-audio")).unwrap();
            std::fs::write(dir.path().join("old-audio/0.ogg"), b"archived recording").unwrap();
            delete_meeting_in(&state, "old", &dir.path().join("old-audio")).unwrap();
            assert!(state.db.load_meeting("old").is_err());
            assert!(!dir.path().join("old-audio").exists());
            assert_eq!(
                serde_json::to_value(state.db.load_meeting("active").unwrap()).unwrap(),
                before
            );
            assert_eq!(
                std::fs::read(dir.path().join("audio/0.ogg")).unwrap(),
                active_audio
            );
        }
    }

    #[test]
    fn retention_sweep_keeps_the_expired_directory_of_an_active_meeting() {
        let (mut state, dir) = fixture();
        let root = dir.path().join("recordings");
        Arc::get_mut(&mut state).unwrap().recordings_root = root.clone();
        let ten_days_ago =
            std::time::SystemTime::now() - std::time::Duration::from_secs(10 * 86_400);
        for id in ["active", "old"] {
            std::fs::create_dir_all(root.join(id)).unwrap();
            let ogg = root.join(id).join("0.ogg");
            std::fs::write(&ogg, b"opus data").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&ogg)
                .unwrap()
                .set_modified(ten_days_ago)
                .unwrap();
        }
        let lease = state.meeting_access.reserve("active").unwrap();

        crate::audio::retention::sweep_expired_recordings(
            &state,
            crate::settings::MeetingAudioRetention::Keep7d,
            std::time::SystemTime::now(),
        );

        assert!(root.join("active/0.ogg").exists());
        assert!(!root.join("old").exists());
        drop(lease);
    }

    #[test]
    fn stale_render_permission_cannot_bypass_start_reservation() {
        let (state, dir) = fixture();
        assert!(
            get_meeting_delete_block(&state, "active")
                .unwrap()
                .is_none()
        );
        let lease = state.meeting_access.reserve("active").unwrap();
        assert_eq!(
            get_meeting_delete_block(&state, "active").unwrap(),
            Some(crate::meeting_access::MeetingDeleteBlockReason::Starting)
        );
        let before = serde_json::to_value(state.db.load_meeting("active").unwrap()).unwrap();
        assert!(delete_meeting_in(&state, "active", &dir.path().join("audio")).is_err());
        assert_eq!(
            serde_json::to_value(state.db.load_meeting("active").unwrap()).unwrap(),
            before
        );
        drop(lease);
        delete_meeting_in(&state, "active", &dir.path().join("audio")).unwrap();
    }

    #[test]
    fn writer_in_flight_after_error_protects_the_final_db_save() {
        let (state, dir) = fixture();
        let lease = state.meeting_access.reserve("active").unwrap();
        lease.set_phase(MeetingDeleteBlockReason::Finalizing);
        *state.machine.lock().unwrap() = AppStateMachine::Error {
            source: crate::state_machine::FailureSource::AudioCapture,
            message: "abort during final save".into(),
            recovery: crate::state_machine::ErrorRecovery::RetryFromReady {
                profile: default_transcription_profile(),
            },
        };
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let db = Arc::clone(&state.db);
        let writer = std::thread::spawn(move || {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            db.save_meeting(&sample_meeting("active")).unwrap();
            drop(lease);
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            get_meeting_delete_block(&state, "active").unwrap(),
            Some(MeetingDeleteBlockReason::Finalizing)
        );
        assert!(delete_meeting_in(&state, "active", &dir.path().join("audio")).is_err());
        assert!(state.db.load_meeting("active").is_ok());
        assert!(dir.path().join("audio/0.ogg").exists());
        release_tx.send(()).unwrap();
        writer.join().unwrap();
        delete_meeting_in(&state, "active", &dir.path().join("audio")).unwrap();
        assert!(state.db.load_meeting("active").is_err());
        assert!(!dir.path().join("audio").exists());
    }

    #[test]
    fn actual_ogg_writer_keeps_ownership_after_db_and_actor_finish() {
        let (state, dir) = fixture();
        let lease = state.meeting_access.reserve("active").unwrap();
        lease.set_phase(crate::meeting_access::MeetingDeleteBlockReason::Finalizing);
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let recorder = crate::audio::recorder::MeetingRecorder::start_paused_finalize(
            dir.path().join("audio/0.ogg"),
            lease,
            entered_tx,
            release_rx,
        )
        .unwrap();
        recorder.push(&vec![0.1; 960]);
        let finish = std::thread::spawn(move || drop(recorder));
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        // Simulate the actor already having consumed EOS, DB saved and the
        // machine back to Ready, while the actual Ogg tail is still in flight.
        *state.machine.lock().unwrap() = AppStateMachine::Ready {
            profile: default_transcription_profile(),
        };
        assert!(delete_meeting_in(&state, "active", &dir.path().join("audio")).is_err());
        assert!(state.db.load_meeting("active").is_ok());
        release_tx.send(()).unwrap();
        finish.join().unwrap();
        assert!(crate::audio::recorder::decode_ogg_opus(&dir.path().join("audio/0.ogg")).is_ok());
        delete_meeting_in(&state, "active", &dir.path().join("audio")).unwrap();
        assert!(!dir.path().join("audio").exists());
    }

    #[test]
    fn completed_delete_cannot_be_resurrected_by_resume() {
        let (state, dir) = fixture();
        *state.machine.lock().unwrap() = AppStateMachine::Ready {
            profile: default_transcription_profile(),
        };
        delete_meeting_in(&state, "active", &dir.path().join("audio")).unwrap();
        let result = crate::async_runtime::block_on(crate::commands::resume_meeting_recording(
            Arc::clone(&state),
            "active".into(),
            ProgressChannel::new(|_| {}),
        ));
        assert!(result.is_err());
        assert!(!state.db.meeting_exists("active").unwrap());
        assert!(
            get_meeting_delete_block(&state, "active")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn live_text_export_holds_the_meeting_so_far_without_duplicates() {
        let (state, dir) = fixture();
        *state.machine.lock().unwrap() = AppStateMachine::RecordingMeeting {
            profile: default_transcription_profile(),
            session_id: 1,
            meeting_id: "active".into(),
        };
        let stored = state.db.load_meeting("active").unwrap();
        *state.meeting_accumulator.lock().unwrap() = Some(crate::state::MeetingAccumulator {
            write_lease: None,
            id: stored.id.clone(),
            title: stored.title.clone(),
            existing_segments: stored.segments.clone(),
            new_segments: vec![TranscriptionSegment {
                text: "still speaking".into(),
                start_time: 3.0,
                end_time: 4.0,
                is_final: true,
                language: None,
                confidence: None,
                speaker: None,
            }],
            recording_sessions: stored.recording_sessions.clone(),
            session_started_at: chrono::Utc::now() - chrono::Duration::seconds(30),
            transcription_profile: stored.transcription_profile.clone(),
            summary: None,
            summary_is_stale: false,
            summary_model: None,
            summary_generated_at: None,
            structured_summary: None,
            notes: None,
            calendar_event_id: None,
            participants: Vec::new(),
            persisted_new_count: 0,
        });

        for attempt in ["first.md", "second.md"] {
            let export = dir.path().join(attempt);
            export_meeting_to_file(
                state.clone(),
                "active".into(),
                ExportFormat::Markdown,
                export.to_string_lossy().into_owned(),
            )
            .unwrap();
            let rendered = std::fs::read_to_string(&export).unwrap();
            assert_eq!(rendered.matches("Hello world").count(), 1);
            assert_eq!(rendered.matches("still speaking").count(), 1);
            assert!(rendered.contains("- **Duration:** 1m 3"), "{rendered}");
        }

        let audio = dir.path().join("active.ogg");
        let refused = export_meeting_audio_to_file(
            state.clone(),
            "active".into(),
            audio.to_string_lossy().into_owned(),
        );
        assert_eq!(refused, Err("This meeting is recording".to_string()));
        assert!(!audio.exists());
    }

    #[test]
    fn snapshot_commands_refuse_the_owned_meeting_and_serve_other_meetings() {
        let owned = [
            AppStateMachine::RecordingMeeting {
                profile: default_transcription_profile(),
                session_id: 1,
                meeting_id: "active".into(),
            },
            AppStateMachine::Stopping {
                profile: default_transcription_profile(),
                was_recording: RecordingKind::Meeting {
                    meeting_id: "active".into(),
                },
            },
        ];
        for machine in owned.into_iter().map(Some).chain([None]) {
            let (state, dir) = fixture();
            let recording = matches!(machine, Some(AppStateMachine::RecordingMeeting { .. }));
            let lease = match machine {
                Some(machine) => {
                    *state.machine.lock().unwrap() = machine;
                    None
                }
                None => Some(state.meeting_access.reserve("active").unwrap()),
            };
            let before = serde_json::to_value(state.db.load_meeting("active").unwrap()).unwrap();
            let export = dir.path().join("active.md");
            let audio = dir.path().join("active.ogg");

            assert!(
                save_edited_transcript(state.clone(), "active".into(), Some("edited".into()))
                    .is_err()
            );
            assert_eq!(
                export_meeting_to_file(
                    state.clone(),
                    "active".into(),
                    ExportFormat::Markdown,
                    export.to_string_lossy().into_owned(),
                )
                .is_ok(),
                recording
            );
            assert!(
                export_meeting_audio_to_file(
                    state.clone(),
                    "active".into(),
                    audio.to_string_lossy().into_owned(),
                )
                .is_err()
            );
            let summary = crate::async_runtime::block_on(summarize_meeting_with_settings(
                state.clone(),
                "active".into(),
                "unused-model".into(),
                None,
                ProgressChannel::new(|_| {}),
                AppSettings::default(),
            ));
            assert!(matches!(
                summary,
                Err(SummaryCommandError::MeetingInUse {
                    reason: MeetingDeleteBlockReason::Starting
                        | MeetingDeleteBlockReason::Recording
                        | MeetingDeleteBlockReason::Finalizing
                })
            ));
            assert_eq!(export.exists(), recording);
            assert!(!audio.exists());
            assert_eq!(
                serde_json::to_value(state.db.load_meeting("active").unwrap()).unwrap(),
                before
            );

            let old_export = dir.path().join("old.md");
            save_edited_transcript(state.clone(), "old".into(), Some("edited".into())).unwrap();
            export_meeting_to_file(
                state.clone(),
                "old".into(),
                ExportFormat::Markdown,
                old_export.to_string_lossy().into_owned(),
            )
            .unwrap();
            assert!(old_export.exists());
            drop(lease);
        }
    }
}

/// List the recorded audio files for a meeting (empty if recording was never
/// enabled, or none survived retention). Reads the filesystem directly —
/// nothing here is persisted in the database.
pub fn get_meeting_audio(
    meeting_id: String,
) -> Result<Vec<crate::transcript::MeetingAudioSession>, String> {
    Ok(crate::audio::recorder::list_session_files(&meeting_id)
        .map_err(|e| format!("List session files: {e}"))?
        .into_iter()
        .map(
            |(session_index, path)| crate::transcript::MeetingAudioSession {
                session_index,
                path: path.to_string_lossy().to_string(),
                duration_seconds: None,
            },
        )
        .collect())
}

/// Save the user's live meeting notes. Updates the in-memory accumulator
/// and immediately persists to the DB (for crash recovery).
pub fn save_meeting_notes(
    state: Arc<AppState>,
    id: String,
    notes: Option<String>,
) -> Result<(), String> {
    let notes = notes
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty());

    {
        use crate::lock_ext::MutexExt;
        let mut acc = state.meeting_accumulator.acquire()?;
        if let Some(ref mut meeting) = *acc
            && meeting.id == id
        {
            meeting.notes = notes.clone();
        }
    }

    state.db.save_meeting_notes(&id, notes.as_deref())
}

/// Rename a meeting. Updates the in-memory accumulator and immediately
/// persists to the DB (for crash recovery).
pub fn rename_meeting(state: Arc<AppState>, id: String, title: String) -> Result<(), String> {
    let title = title.trim().to_string();
    if title.is_empty() {
        return Err("Title cannot be empty".into());
    }

    {
        use crate::lock_ext::MutexExt;
        let mut acc = state.meeting_accumulator.acquire()?;
        if let Some(ref mut meeting) = *acc
            && meeting.id == id
        {
            meeting.title = title.clone();
        }
    }

    state.db.update_meeting_title(&id, &title)
}

/// Save an edited transcript for a meeting
pub fn save_edited_transcript(
    state: Arc<AppState>,
    id: String,
    edited_transcript: Option<String>,
) -> Result<(), String> {
    ensure_meeting_released(&state, &id).map_err(|e| e.to_string())?;
    state
        .db
        .save_edited_transcript(&id, edited_transcript.as_deref())
}

/// Apply a live paragraph edit during an active meeting: patch the edited
/// segments in the accumulator (and on disk when already flushed), and
/// register session corrections so later STT output of the same misspelling
/// is rewritten for the rest of this recording session.
pub fn apply_live_paragraph_edit(
    state: Arc<AppState>,
    meeting_id: String,
    segment_indices: Vec<u32>,
    new_text: String,
) -> Result<(), String> {
    apply_live_paragraph_edit_inner(state, meeting_id, segment_indices, new_text, None).map(|_| ())
}

/// A native editor freezes both the recording session and the original text.
/// Grouping may change while it is open; neither a resumed session nor another
/// edit may silently receive the stale replacement.
pub struct LiveParagraphEditContext {
    pub session_started_at: chrono::DateTime<chrono::Utc>,
    pub original_text: String,
}

pub fn apply_live_paragraph_edit_checked(
    state: Arc<AppState>,
    meeting_id: String,
    segment_indices: Vec<u32>,
    new_text: String,
    context: LiveParagraphEditContext,
) -> Result<Vec<(u32, String)>, String> {
    apply_live_paragraph_edit_inner(state, meeting_id, segment_indices, new_text, Some(context))
}

fn apply_live_paragraph_edit_inner(
    state: Arc<AppState>,
    meeting_id: String,
    segment_indices: Vec<u32>,
    new_text: String,
    context: Option<LiveParagraphEditContext>,
) -> Result<Vec<(u32, String)>, String> {
    use crate::filter::session_terms::{cap_learned_pairs, derive_corrections_from_edit};
    use crate::lock_ext::MutexExt;

    if segment_indices.is_empty() {
        return Err("Paragraph has no segments".into());
    }

    let new_text = new_text.trim().to_string();
    if new_text.is_empty() {
        return Err("Paragraph text cannot be empty".into());
    }

    // Held for the whole edit. The accumulator lock alone would not do: it is
    // dropped before the row update so a segment arriving mid-edit is not
    // blocked on SQLite, which leaves a window where a second edit of the same
    // segments could commit its rows first, or where the restore below could
    // put stale words over a newer edit.
    let _serialized = state.live_edit_lock.acquire()?;

    let (previous_texts, db_updates, corrections, original_text, edited_texts) = {
        let mut acc = state.meeting_accumulator.acquire()?;
        let Some(meeting) = acc.as_mut() else {
            return Err("No meeting is recording".into());
        };
        if meeting.id != meeting_id {
            return Err("Meeting id mismatch".into());
        }

        let indices = unique_ordered_indices(&segment_indices, meeting.new_segments.len())?;
        let speaker = meeting.new_segments[indices[0]].speaker;
        if indices
            .iter()
            .any(|&index| meeting.new_segments[index].speaker != speaker)
        {
            return Err("Paragraph edit spans more than one speaker".into());
        }

        let original_text = indices
            .iter()
            .map(|&index| meeting.new_segments[index].text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if let Some(context) = &context
            && (context.session_started_at != meeting.session_started_at
                || context.original_text != original_text)
        {
            return Err("This paragraph changed or its recording session ended".into());
        }
        // Bail before touching anything: redistribution would still reshuffle
        // the words across the segments, and with no database write behind it
        // the accumulator would drift from the rows already on disk.
        if original_text == new_text {
            return Ok(indices
                .iter()
                .map(|&index| (index as u32, meeting.new_segments[index].text.clone()))
                .collect());
        }
        let corrections =
            cap_learned_pairs(derive_corrections_from_edit(&original_text, &new_text));

        let previous_texts: Vec<(usize, String)> = indices
            .iter()
            .map(|&index| (index, meeting.new_segments[index].text.clone()))
            .collect();

        redistribute_segment_texts_at(&mut meeting.new_segments, &indices, &new_text);
        let edited_texts = indices
            .iter()
            .map(|&index| (index as u32, meeting.new_segments[index].text.clone()))
            .collect();

        let global_base = meeting.existing_segments.len();
        let db_updates: Vec<(i64, String)> = indices
            .iter()
            .copied()
            .filter(|index| *index < meeting.persisted_new_count)
            .map(|index| {
                (
                    (global_base + index) as i64,
                    meeting.new_segments[index].text.clone(),
                )
            })
            .collect();

        (
            previous_texts,
            db_updates,
            corrections,
            original_text,
            edited_texts,
        )
    };

    // The accumulator drives the summary and the rows still to be flushed, so
    // it must not keep an edit the transcript on disk rejected. Put the old
    // words back before reporting the failure the UI rolls its own copy back
    // on. The mutation stays inside the lock so a flush racing us persists the
    // edited text rather than the text it is about to replace.
    if let Err(e) = state.db.update_segment_texts(&meeting_id, &db_updates) {
        restore_segment_texts(&state, &meeting_id, &previous_texts);
        return Err(e);
    }

    // The text is committed on both sides by now. A dead engine actor only
    // costs the session rewrite rule, so do not report a failure the caller
    // would undo a landed edit for.
    for correction in corrections {
        if let Err(e) = state.engine_actor.add_session_correction(correction) {
            tracing::warn!(error = %e, "Live paragraph edit could not register its session correction");
            break;
        }
    }

    // The edit and its immediate session corrections already landed. A queue
    // failure must not make the caller undo the committed transcript.
    if let Err(error) = super::dictionary::collect_edit_corrections(
        &state.db,
        &original_text,
        &new_text,
        crate::db::dictionary::DictionaryCorrectionSource::LiveMeeting,
    ) {
        tracing::warn!(%error, "Live edit could not collect dictionary suggestions");
    }

    Ok(edited_texts)
}

/// Undo a live edit in the accumulator after the database refused it.
fn restore_segment_texts(state: &AppState, meeting_id: &str, previous: &[(usize, String)]) {
    use crate::lock_ext::MutexExt;

    let Ok(mut acc) = state.meeting_accumulator.acquire() else {
        return;
    };
    let Some(meeting) = acc.as_mut() else {
        return;
    };
    if meeting.id != meeting_id {
        return;
    }
    for (index, text) in previous {
        if let Some(segment) = meeting.new_segments.get_mut(*index) {
            segment.text.clone_from(text);
        }
    }
}

/// Register a misspelling-to-term pair for the active recording session so
/// later STT output of the same form is rewritten immediately.
pub fn add_session_correction(
    state: Arc<AppState>,
    misspelling: String,
    term: String,
) -> Result<(), String> {
    use crate::filter::session_terms::SessionCorrection;
    use crate::lock_ext::MutexExt;

    let misspelling = misspelling.trim().to_string();
    let term = term.trim().to_string();
    if misspelling.is_empty() || term.is_empty() {
        return Err("Misspelling and term cannot be empty".into());
    }
    if misspelling == term {
        return Ok(());
    }

    {
        let acc = state.meeting_accumulator.acquire()?;
        if acc.is_none() {
            return Err("No meeting is recording".into());
        }
    }

    state
        .engine_actor
        .add_session_correction(SessionCorrection { misspelling, term })
}

fn unique_ordered_indices(raw: &[u32], len: usize) -> Result<Vec<usize>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut indices = Vec::with_capacity(raw.len());
    for &raw_index in raw {
        let index = raw_index as usize;
        if index >= len {
            return Err("Segment range out of bounds".into());
        }
        if seen.insert(index) {
            indices.push(index);
        }
    }
    if indices.is_empty() {
        return Err("Paragraph has no segments".into());
    }
    Ok(indices)
}

fn redistribute_segment_texts_at(
    segments: &mut [TranscriptionSegment],
    indices: &[usize],
    new_text: &str,
) {
    let words: Vec<&str> = new_text.split_whitespace().collect();
    if indices.is_empty() {
        return;
    }
    if words.is_empty() {
        for &index in indices {
            segments[index].text.clear();
        }
        return;
    }
    if indices.len() == 1 {
        segments[indices[0]].text = new_text.to_string();
        return;
    }
    let last = indices.len() - 1;
    for (offset, &index) in indices.iter().enumerate() {
        if offset < last {
            segments[index].text = words.get(offset).copied().unwrap_or("").to_string();
        } else {
            segments[index].text = words.get(offset..).unwrap_or(&[""]).join(" ");
        }
    }
}

/// Render a meeting export without writing to disk. Used by tests and, if
/// ever needed, a clipboard-copy affordance.
pub fn export_meeting_preview(
    state: Arc<AppState>,
    id: String,
    format: ExportFormat,
) -> Result<String, String> {
    let meeting = state.db.load_meeting(&id)?;
    export::render_meeting(&meeting, format)
}

/// Suggested filename for a meeting export (e.g. `2026-07-09-weekly-sync.md`),
/// used as the save dialog's default path.
pub fn export_meeting_filename(
    state: Arc<AppState>,
    id: String,
    format: ExportFormat,
) -> Result<String, String> {
    let meeting = state.db.load_meeting(&id)?;
    Ok(export::export_default_filename(&meeting, format))
}

/// Render a meeting export and write it to `path`. The save dialog itself
/// (picking `path`) runs frontend-side via the dialog plugin.
pub fn export_meeting_to_file(
    state: Arc<AppState>,
    id: String,
    format: ExportFormat,
    path: String,
) -> Result<(), String> {
    ensure_meeting_text_exportable(&state, &id).map_err(|e| e.to_string())?;
    let meeting = load_meeting_for_export(&state, &id)?;
    let rendered = export::render_meeting(&meeting, format)?;
    std::fs::write(&path, rendered).map_err(|e| format!("Write export file: {e}"))
}

/// Show a native save dialog and write the meeting export. `pick_save_path`
/// requires the main thread (see its own doc comment); the caller in
/// `souffle-slint` runs this whole command through its `run_on_main_thread`
/// helper for exactly that reason. Cancel is a no-op, not an error.
pub async fn save_meeting_export(
    state: Arc<AppState>,
    id: String,
    format: ExportFormat,
) -> Result<(), String> {
    ensure_meeting_text_exportable(&state, &id).map_err(|e| e.to_string())?;
    let meeting = load_meeting_for_export(&state, &id)?;
    let filename = export::export_default_filename(&meeting, format);
    let extension = export::export_extension(format).to_string();
    let rendered = export::render_meeting(&meeting, format)?;

    let Some(path) = pick_save_path(&filename, &extension)? else {
        return Ok(());
    };
    std::fs::write(&path, rendered).map_err(|e| format!("Write export file: {e}"))
}

/// Suggested filename for a meeting audio export (e.g. `2026-07-09-weekly-sync.ogg`).
pub fn export_meeting_audio_filename(state: Arc<AppState>, id: String) -> Result<String, String> {
    let meeting = state.db.load_meeting(&id)?;
    Ok(export::export_audio_filename(&meeting))
}

/// Copy recorded audio for a meeting to `path`. One session writes that
/// file; several sessions write `{stem}-1.ogg`, `{stem}-2.ogg`, … next to it.
pub fn export_meeting_audio_to_file(
    state: Arc<AppState>,
    id: String,
    path: String,
) -> Result<(), String> {
    ensure_meeting_released(&state, &id).map_err(|e| e.to_string())?;
    let sources: Vec<_> = crate::audio::recorder::list_session_files(&id)
        .map_err(|e| format!("List session files: {e}"))?
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    export::copy_audio_sessions(&sources, std::path::Path::new(&path))?;
    Ok(())
}

/// Show a native save dialog and copy recorded audio. Same main-thread
/// requirement as [`save_meeting_export`]; cancel is a no-op.
pub async fn save_meeting_audio_export(state: Arc<AppState>, id: String) -> Result<(), String> {
    ensure_meeting_released(&state, &id).map_err(|e| e.to_string())?;
    let meeting = state.db.load_meeting(&id)?;
    let filename = export::export_audio_filename(&meeting);
    let sources: Vec<_> = crate::audio::recorder::list_session_files(&id)
        .map_err(|e| format!("List session files: {e}"))?
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    if sources.is_empty() {
        return Err("No recorded audio for this meeting".into());
    }

    let Some(path) = pick_save_path(&filename, "ogg")? else {
        return Ok(());
    };
    export::copy_audio_sessions(&sources, &path)?;
    Ok(())
}

/// List available summary providers and models (Ollama + Apple Intelligence).
pub async fn check_summary_providers(
    state: Arc<AppState>,
) -> Result<crate::summary::SummaryProvidersStatus, String> {
    let settings = AppSettings::load(&state.db)?;
    Ok(crate::summary::check_providers(&settings.ollama_url).await)
}

/// Pull the recommended Ollama chat model (`qwen2.5:7b`) into the configured
/// server. Progress is streamed back via the Channel API.
pub async fn pull_recommended_ollama_model(
    state: Arc<AppState>,
    channel: ProgressChannel<crate::summary::OllamaPullProgress>,
) -> Result<String, String> {
    let settings = AppSettings::load(&state.db)?;
    let url = if settings.ollama_url.trim().is_empty() {
        crate::constants::OLLAMA_DEFAULT_URL
    } else {
        settings.ollama_url.trim()
    };
    let model = crate::summary::RECOMMENDED_OLLAMA_MODEL;
    crate::summary::pull_model(url, model, |progress| {
        channel.send(progress);
    })
    .await?;
    Ok(model.to_string())
}

/// Summarize a meeting transcript using the selected provider, streaming results back.
///
/// `template_id` picks the summary template controlling the final-pass system
/// prompt; `None` (or an unknown id) falls back to the default template
/// configured in settings, so automatic summarization always uses the default.
pub use crate::summary::SummaryCommandError;

/// Legacy generic-string command boundary, retained for existing consumers.
pub async fn summarize_meeting(
    state: Arc<AppState>,
    id: String,
    model: String,
    template_id: Option<String>,
    channel: ProgressChannel<crate::summary::SummarizeProgress>,
) -> Result<(), String> {
    summarize_meeting_typed(state, id, model, template_id, channel)
        .await
        .map_err(|error| error.to_string())
}
/// Native lifecycle consumers keep database/provider/generation failures typed.
pub async fn summarize_meeting_typed(
    state: Arc<AppState>,
    id: String,
    model: String,
    template_id: Option<String>,
    channel: ProgressChannel<crate::summary::SummarizeProgress>,
) -> Result<(), SummaryCommandError> {
    let settings =
        AppSettings::load(&state.db).map_err(|detail| SummaryCommandError::Database { detail })?;
    summarize_meeting_with_settings(state, id, model, template_id, channel, settings).await
}

/// Summarize with invocation-specific settings; compact persistence precedes
/// generative work, while compression failure falls back to the original input.
pub async fn summarize_meeting_with_settings(
    state: Arc<AppState>,
    id: String,
    model: String,
    template_id: Option<String>,
    channel: ProgressChannel<crate::summary::SummarizeProgress>,
    settings: AppSettings,
) -> Result<(), SummaryCommandError> {
    ensure_meeting_released(&state, &id).map_err(|error| match error {
        crate::meeting_access::MeetingDeleteError::Blocked(reason) => {
            SummaryCommandError::MeetingInUse { reason }
        }
        crate::meeting_access::MeetingDeleteError::Lock(lock) => SummaryCommandError::Database {
            detail: lock.to_string(),
        },
        crate::meeting_access::MeetingDeleteError::Failed(detail) => {
            SummaryCommandError::Database { detail }
        }
    })?;
    let transcript = state
        .db
        .load_meeting(&id)
        .map_err(|detail| SummaryCommandError::Database { detail })?;
    let generated_from_notes = transcript.notes.clone();

    let source = crate::summary::compress::CompressionInput::from_meeting(&transcript);
    let text = source.lines.join("\n");
    if text.is_empty() {
        return Err(SummaryCommandError::EmptyTranscript);
    }
    let turn_units = source.segmented.then_some(source.lines.as_slice());
    let compressed_map = state
        .compression
        .prepare_summary_map(
            state.clone(),
            &transcript,
            &source,
            &text,
            &model,
            &settings,
        )
        .await?;

    let final_system_prompt =
        crate::summary::resolve_summary_template_prompt(&settings, template_id.as_deref());
    let output_language =
        crate::summary::resolve_summary_language(&transcript.segments, &settings.locale);

    let channel_clone = channel.clone();
    let db = state.db.clone();
    let summary = crate::summary::summarize_stream(
        &text,
        turn_units,
        compressed_map.as_ref(),
        transcript.notes.as_deref(),
        &transcript.participants,
        &model,
        Some(&settings.ollama_url),
        &final_system_prompt,
        output_language,
        move |progress| {
            channel_clone.send(progress);
        },
    )
    .await
    .map_err(|detail| SummaryCommandError::Generation { detail })?;

    channel.send(crate::summary::SummarizeProgress {
        text: String::new(),
        done: false,
        stage: crate::summary::SummarizeStage::Extract,
        current: None,
        total: None,
    });

    let structured_result = crate::summary::extract_structured_summary(
        &summary,
        transcript.notes.as_deref(),
        &transcript.participants,
        &model,
        Some(&settings.ollama_url),
        output_language,
    )
    .await;

    let (structured, extract_warning) =
        crate::summary::structured_extract_for_persist(structured_result);
    if let Some(warning) = extract_warning {
        tracing::warn!("Structured summary extract failed, saving prose only: {warning}");
    }

    db.update_meeting_summary(
        &id,
        &summary,
        structured.as_ref(),
        &model,
        &source.source_sha256,
        generated_from_notes.as_deref(),
    )
    .map_err(|detail| SummaryCommandError::Database { detail })?;

    Ok(())
}

/// Full-text search across meetings and dictation entries
pub fn search_text(
    state: Arc<AppState>,
    query: String,
    limit: Option<i64>,
) -> Result<Vec<SearchResult>, String> {
    if query.trim().is_empty() {
        return Ok(vec![]);
    }
    state.db.search_text(&query, limit.unwrap_or(20))
}

#[cfg(test)]
mod live_edit {
    use super::*;
    use crate::engine::{Speaker, TranscriptionSegment};

    fn seg(text: &str, speaker: Option<Speaker>) -> TranscriptionSegment {
        TranscriptionSegment {
            text: text.to_string(),
            start_time: 0.0,
            end_time: 0.5,
            is_final: true,
            language: None,
            confidence: None,
            speaker,
        }
    }

    #[test]
    fn redistribute_at_indices_leaves_the_other_speaker() {
        let mut segments = vec![
            seg("hello", Some(Speaker::Me)),
            seg("hi", Some(Speaker::Them)),
            seg("how", Some(Speaker::Me)),
            seg("good", Some(Speaker::Them)),
            seg("are", Some(Speaker::Me)),
            seg("thanks", Some(Speaker::Them)),
            seg("you", Some(Speaker::Me)),
        ];
        redistribute_segment_texts_at(&mut segments, &[0, 2, 4, 6], "hello how are we");
        assert_eq!(
            segments
                .iter()
                .map(|segment| segment.text.as_str())
                .collect::<Vec<_>>(),
            ["hello", "hi", "how", "good", "are", "thanks", "we"]
        );
    }

    #[test]
    fn unique_ordered_indices_rejects_out_of_bounds() {
        assert!(unique_ordered_indices(&[0, 9], 3).is_err());
        assert_eq!(
            unique_ordered_indices(&[0, 2, 0, 4], 7).unwrap(),
            vec![0, 2, 4]
        );
    }

    #[test]
    fn original_text_joins_listed_segments_in_display_order() {
        let segments = [
            seg("hello", Some(Speaker::Me)),
            seg("hi", Some(Speaker::Them)),
            seg("how", Some(Speaker::Me)),
        ];
        let indices = unique_ordered_indices(&[0, 2], segments.len()).unwrap();
        let original: String = indices
            .iter()
            .map(|&index| segments[index].text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(original, "hello how");
        assert_eq!(segments[1].text, "hi");
    }
}
