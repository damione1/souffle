//! SOU-398: the Mac goes to sleep during a dictation. The sleep is always the
//! handler's call, and the microphone is the test's own channel.
use crate::dictation_output::Recipient;
use crate::dictation_output::fake::{FakeOutput, Sent};
use crate::ui_feedback_tests::{alone, labelled, main_window, settle, settle_until};
use crate::{AppHandle, DictationDelivery, MainWindow, RecordingMode};
use i_slint_backend_testing::AccessibleRole;
use slint::ComponentHandle;
use souffle_lib::audio::{AudioChunk, AudioMessage};
use souffle_lib::engine::mock::MockEngine;
use souffle_lib::engine::{
    TranscriptionEngine, TranscriptionSegment, default_transcription_profile,
};
use souffle_lib::frontmost::{FrontmostApp, FrontmostProcess};
use souffle_lib::native::bridge::NativeAction;
use souffle_lib::settings::AppSettings;
use souffle_lib::state::{AppState, AudioCommand};
use souffle_lib::state_machine::AppStateMachine;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub(crate) const SPOKEN: &str = "on se voit";
pub(crate) const LAST_WORDS: &str = "mardi";
pub(crate) const ALL_WORDS: &str = "on se voit mardi";

pub(crate) fn segment(text: &str, start_time: f64) -> TranscriptionSegment {
    TranscriptionSegment {
        text: text.into(),
        start_time,
        end_time: start_time + 1.0,
        is_final: true,
        language: None,
        confidence: None,
        speaker: None,
    }
}

/// Hears [`SPOKEN`], and [`LAST_WORDS`] only once the microphone's end has
/// reached it.
pub(crate) fn hearing_engine() -> MockEngine {
    MockEngine::new()
        .with_transcribe_response(Ok(vec![segment(SPOKEN, 0.0)]), 1)
        .with_flush_response(Ok(vec![segment(LAST_WORDS, 1.0)]))
}

/// The real recording callbacks on a real session of a scripted engine.
pub(crate) struct Dictation {
    pub(crate) window: MainWindow,
    pub(crate) state: AppHandle,
    live: crate::LiveTranscriptState,
    microphone: crossbeam_channel::Sender<AudioMessage>,
    starts: Rc<Cell<u32>>,
    pub(crate) output: Arc<FakeOutput>,
    /// Kept open: a stop fails once the capture thread is gone.
    pub(crate) capture: crossbeam_channel::Receiver<AudioCommand>,
    /// Counts what the capture thread could not hand to the engine.
    lost_audio: Arc<AtomicU64>,
    dir: tempfile::TempDir,
}

impl Dictation {
    fn speaking() -> Self {
        Self::speaking_to(FakeOutput::another_app())
    }

    fn speaking_to(output: Arc<FakeOutput>) -> Self {
        let dictation = Self::started(Self::with_output(hearing_engine(), output));
        dictation.speak();
        dictation
    }

    fn silent() -> Self {
        Self::with_engine(MockEngine::new())
    }

    /// In progress, with a count in place of the next start.
    fn with_engine(engine: MockEngine) -> Self {
        Self::started(Self::at_rest(engine))
    }

    fn started(dictation: Self) -> Self {
        let count = Rc::clone(&dictation.starts);
        dictation
            .window
            .on_dictate_requested(move || count.set(count.get() + 1));
        dictation
            .window
            .set_recording_mode(RecordingMode::Dictation);
        let live = Arc::clone(&dictation.live);
        souffle_lib::async_runtime::block_on(souffle_lib::commands::start_transcription(
            Arc::clone(&dictation.state),
            crate::live_segment_channel(dictation.window.as_weak(), live),
            false,
        ))
        .unwrap();
        dictation
    }

    /// Not started: a shortcut goes through the real start.
    pub(crate) fn at_rest(engine: MockEngine) -> Self {
        Self::with_output(engine, FakeOutput::another_app())
    }

    fn with_output(engine: MockEngine, output: Arc<FakeOutput>) -> Self {
        let window = main_window();
        let dir = tempfile::tempdir().unwrap();
        let db = souffle_lib::db::Database::open(&dir.path().join("sleep.db")).unwrap();
        let settings = AppSettings {
            auto_paste: true,
            feedback_sounds_enabled: false,
            dictation_polish_enabled: false,
            ..AppSettings::default()
        };
        settings.save(&db).unwrap();
        let (microphone, audio) = crossbeam_channel::unbounded();
        let engine = Mutex::new(Some(engine));
        let lost_audio = Arc::new(AtomicU64::new(0));
        let actor = souffle_lib::pipeline::EngineActorHandle::spawn(
            audio,
            Arc::clone(&lost_audio),
            Arc::default(),
            Box::new(move |_| {
                let engine: Box<dyn TranscriptionEngine> =
                    Box::new(engine.lock().unwrap().take().unwrap());
                Ok(engine)
            }),
        )
        .unwrap();
        let profile = default_transcription_profile();
        actor
            .load_model(profile.clone(), dir.path().to_path_buf())
            .unwrap();
        let (commands, capture) = crossbeam_channel::unbounded();
        let mut state = AppState::new(commands, Arc::new(actor), Arc::new(db), Arc::default());
        state.vad_model_path = None;
        *state.machine.lock().unwrap() = AppStateMachine::Ready { profile };
        let state = Arc::new(state);

        let cache = crate::settings_values::SettingsCache::with_observed(&window, settings);
        let io = crate::settings_io::SettingsIoCoordinator::new(Arc::clone(&state), cache.clone());
        let live: crate::LiveTranscriptState =
            Arc::new(Mutex::new(crate::live_transcript::LiveTranscript::new()));
        let drafts = crate::settings_drafts::SettingsDraftController::new(&window, Rc::clone(&io));
        crate::wire_callbacks(
            &window,
            Arc::clone(&state),
            crate::permissions_ui::PermissionController::new(&window, Rc::default()),
            cache,
            io,
            drafts,
            Arc::clone(&live),
            Arc::<FakeOutput>::clone(&output),
        );
        Self {
            window,
            state,
            live,
            microphone,
            starts: Rc::default(),
            output,
            capture,
            lost_audio,
            dir,
        }
    }

    pub(crate) fn speak(&self) {
        self.send_speech();
        settle_until("the first words are shown", || {
            self.window.get_live_text().trim() == SPOKEN
        });
    }

    pub(crate) fn send_speech(&self) {
        self.send_audio(souffle_lib::constants::MIMI_FRAME_SIZE);
    }

    /// Too short for the engine to be given it before the stop.
    pub(crate) fn send_the_end_of_a_word(&self) {
        self.send_audio(souffle_lib::constants::MIMI_FRAME_SIZE / 2);
    }

    fn send_audio(&self, samples: usize) {
        self.microphone
            .send(AudioMessage::Chunk(AudioChunk {
                queue_permit: None,
                session_id: self.session(),
                samples: vec![0.1; samples],
                captured_at: std::time::Instant::now(),
                speaker: None,
            }))
            .unwrap();
    }

    pub(crate) fn session(&self) -> u64 {
        match self.state.current_machine_state().unwrap() {
            AppStateMachine::RecordingDictation { session_id, .. } => session_id,
            AppStateMachine::Idle
            | AppStateMachine::Downloading { .. }
            | AppStateMachine::Downloaded { .. }
            | AppStateMachine::Loading { .. }
            | AppStateMachine::Ready { .. }
            | AppStateMachine::RecordingMeeting { .. }
            | AppStateMachine::Stopping { .. }
            | AppStateMachine::TranscribingFile { .. }
            | AppStateMachine::Unloading { .. }
            | AppStateMachine::Error { .. } => panic!("no dictation is recording"),
        }
    }

    pub(crate) fn act(&self, action: NativeAction) {
        crate::dispatch_native_action(
            &self.window,
            &self.state,
            &crate::StartupPresentationGate::new(),
            action,
        );
    }

    /// The handler, then the action it sends to the UI.
    pub(crate) fn sleep(&self) {
        souffle_lib::commands::handle_system_will_sleep(&self.state);
        self.act(NativeAction::SystemWillSleep);
    }

    pub(crate) fn wait_for_the_drain(&self) {
        settle_until("the stop drains", || {
            matches!(
                self.state.current_machine_state().unwrap(),
                AppStateMachine::Stopping { .. }
            )
        });
    }

    /// The engine is so late that what the microphone heard finds no room.
    pub(crate) fn lose_audio(&self) {
        self.lost_audio.fetch_add(1, Ordering::Relaxed);
    }

    /// The microphone's end reaches the engine, so the drain can finish.
    pub(crate) fn finish_the_drain(&self, session_id: u64) {
        self.microphone
            .send(AudioMessage::EndOfStream { session_id })
            .unwrap();
    }

    /// Plays the capture thread: a stop ends the audio of the open session.
    /// Returns whether the microphone had opened for it.
    pub(crate) fn wait_for_the_microphone_to_close(&self) -> bool {
        let open = Cell::new(None);
        let opened = Cell::new(false);
        settle_until("the microphone closes", || {
            match self.capture.try_recv() {
                Ok(AudioCommand::Start {
                    session_id, wanted, ..
                }) => {
                    open.set(Some(session_id));
                    opened.set(wanted.is_none_or(|wanted| wanted.check()));
                }
                Ok(AudioCommand::Stop) => {
                    if let Some(session_id) = open.take() {
                        self.finish_the_drain(session_id);
                        return true;
                    }
                }
                Ok(
                    AudioCommand::ConfirmStart { .. }
                    | AudioCommand::Discard { .. }
                    | AudioCommand::SetClamshellDevice(_)
                    | AudioCommand::SetInputPolicy { .. }
                    | AudioCommand::RefreshInputRoute,
                )
                | Err(_) => {}
            }
            false
        });
        opened.get()
    }

    pub(crate) fn sql(&self, sql: &str) {
        rusqlite::Connection::open(self.dir.path().join("sleep.db"))
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }

    pub(crate) fn wait_for_the_view_to_close(&self) {
        settle_until("the recording view closes", || {
            self.window.get_recording_mode() == RecordingMode::Idle
        });
        assert_eq!(self.window.get_transcription_status_message(), "");
        assert_eq!(self.window.get_live_text(), "");
    }

    pub(crate) fn history(&self) -> Vec<String> {
        let entries = self.state.db.list_dictation_entries(10).unwrap();
        entries.into_iter().map(|entry| entry.text).collect()
    }

    fn assert_offered(&self, text: &str) {
        assert_eq!(self.window.get_dictation_recovery_text(), text);
        assert_eq!(self.history(), [text]);
        assert_eq!(self.output.sent(), []);
    }
}

/// SOU-447: a text that may be in place already must not hold up what comes next.
#[test]
fn a_paste_in_doubt_leaves_home_free() {
    use souffle_lib::clipboard::{
        ACCESSIBILITY_STALE_ERROR, PASTE_NO_WINDOW_ERROR, PASTE_UNCONFIRMED_ERROR,
    };
    alone(|| {
        for (error, status, offered) in [
            (PASTE_UNCONFIRMED_ERROR, "PASTE_UNCONFIRMED", ""),
            (PASTE_NO_WINDOW_ERROR, "PASTE_NO_WINDOW", ""),
            (
                ACCESSIBILITY_STALE_ERROR,
                "PASTE_ACCESSIBILITY_MISSING",
                ALL_WORDS,
            ),
        ] {
            let dictation = Dictation::speaking();
            dictation.output.fail_pastes(error);
            let window = &dictation.window;
            window.set_model_runtime_phase(crate::TranscriptionPhase::Ready);
            let session = dictation.session();
            window.invoke_stop_requested();
            dictation.wait_for_the_drain();
            dictation.finish_the_drain(session);
            settle_until("Home says it", || {
                window.get_transcription_status_message() == status
            });
            assert_eq!(
                dictation.output.sent(),
                [
                    Sent::Pasted(ALL_WORDS.into()),
                    Sent::PasteFailureNotified(error.into())
                ]
            );
            assert_eq!(dictation.history(), [ALL_WORDS]);
            assert_eq!(window.get_dictation_recovery_text(), offered);
            slint::select_bundled_translation("en").expect("bundled translation");
            settle();
            for action in ["Start dictation", "Transcribe a file", "Start meeting"] {
                assert_eq!(
                    labelled(window, AccessibleRole::Button, &[action]).accessible_enabled(),
                    Some(offered.is_empty()),
                    "{status}: {action}"
                );
            }
        }
    });
}

/// AC1, AC2: nobody touches anything.
#[test]
fn a_sleep_closes_the_view_and_offers_the_whole_text() {
    alone(|| {
        let dictation = Dictation::speaking();
        let session = dictation.session();
        dictation.sleep();
        dictation.finish_the_drain(session);
        dictation.wait_for_the_view_to_close();
        dictation.act(NativeAction::SystemWokeUp);
        dictation.assert_offered(ALL_WORDS);
    });
}

/// AC1, AC2, the other order.
#[test]
fn a_wake_during_the_drain_still_offers_the_last_words() {
    alone(|| {
        let dictation = Dictation::speaking();
        let session = dictation.session();
        dictation.sleep();
        dictation.wait_for_the_drain();
        dictation.act(NativeAction::SystemWokeUp);
        dictation.act(NativeAction::RefreshRuntime);
        assert_eq!(
            dictation.window.get_recording_mode(),
            RecordingMode::Dictation,
            "the last words are not there yet"
        );
        dictation.finish_the_drain(session);
        dictation.wait_for_the_view_to_close();
        dictation.assert_offered(ALL_WORDS);
    });
}

/// The app's usual order: the capture answers the handler at once, and the
/// interface only gets to its stop later, possibly on wake.
#[test]
fn a_microphone_closed_before_the_interface_stops_loses_no_word() {
    alone(|| {
        let dictation = Dictation::speaking();
        let session = dictation.session();
        souffle_lib::commands::handle_system_will_sleep(&dictation.state);
        dictation.finish_the_drain(session);
        settle_until("the engine takes the end of the audio", || {
            dictation.microphone.is_empty()
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        dictation.act(NativeAction::RefreshRuntime);
        dictation.act(NativeAction::SystemWokeUp);
        dictation.act(NativeAction::SystemWillSleep);
        dictation.wait_for_the_view_to_close();
        dictation.assert_offered(ALL_WORDS);
    });
}

/// AC3: a stop asks for a paste, which the sleep calls off.
#[test]
fn a_stop_just_before_the_sleep_offers_the_text_instead_of_pasting_it() {
    alone(|| {
        for stop in [NativeAction::PttStop, NativeAction::ToggleDictation] {
            let dictation = Dictation::speaking();
            let session = dictation.session();
            dictation.act(stop);
            dictation.wait_for_the_drain();
            dictation.sleep();
            dictation.finish_the_drain(session);
            dictation.wait_for_the_view_to_close();
            dictation.assert_offered(ALL_WORDS);
            assert_eq!(dictation.starts.get(), 0);
        }
    });
}

/// AC3: a key released or a click made on wake is one stop with the sleep's.
#[test]
fn a_stop_just_after_the_sleep_changes_nothing() {
    alone(|| {
        let dictation = Dictation::speaking();
        let session = dictation.session();
        dictation.sleep();
        dictation.act(NativeAction::PttStop);
        dictation.window.invoke_stop_requested();
        dictation.finish_the_drain(session);
        dictation.wait_for_the_view_to_close();
        dictation.assert_offered(ALL_WORDS);
        assert_eq!(dictation.starts.get(), 0);
    });
}

/// AC3: the click reaches the UI between the sleep and the action it sends.
#[test]
fn a_stop_between_the_sleep_and_its_action_does_not_paste() {
    alone(|| {
        let dictation = Dictation::speaking();
        let session = dictation.session();
        souffle_lib::commands::handle_system_will_sleep(&dictation.state);
        dictation.window.invoke_stop_requested();
        dictation.act(NativeAction::SystemWillSleep);
        dictation.finish_the_drain(session);
        dictation.wait_for_the_view_to_close();
        dictation.assert_offered(ALL_WORDS);
    });
}

/// AC3: the recording was over, its text was still being prepared.
#[test]
fn a_sleep_before_the_paste_withholds_it() {
    let dictation = Dictation::silent();
    let started = dictation.state.system_sleep.mark();
    souffle_lib::commands::handle_system_will_sleep(&dictation.state);
    let delivery = souffle_lib::async_runtime::block_on(crate::finalize_dictation(
        Arc::clone(&dictation.state),
        ALL_WORDS.into(),
        FrontmostApp {
            process: FrontmostProcess::Unknown,
            name: None,
        },
        None,
        Recipient::FrontApp(None),
        started,
        &*dictation.output,
    ));
    assert_eq!(delivery, Ok(DictationDelivery::Withheld));
    assert_eq!(dictation.history(), [ALL_WORDS]);
}

/// AC4.
#[test]
fn an_empty_dictation_closes_the_view_and_offers_nothing() {
    alone(|| {
        let dictation = Dictation::silent();
        let session = dictation.session();
        dictation.sleep();
        dictation.finish_the_drain(session);
        dictation.wait_for_the_view_to_close();
        assert_eq!(dictation.window.get_dictation_recovery_text(), "");
        assert!(dictation.history().is_empty());
    });
}

/// AC5, and AC2: the card stays when the next dictation starts.
#[test]
fn a_dictation_asked_for_on_wake_starts_once_and_keeps_the_card() {
    alone(|| {
        let dictation = Dictation::speaking();
        let session = dictation.session();
        dictation.sleep();
        dictation.wait_for_the_drain();
        dictation.act(NativeAction::SystemWokeUp);
        dictation.act(NativeAction::ToggleDictation);
        dictation.finish_the_drain(session);
        dictation.wait_for_the_view_to_close();
        assert_eq!(dictation.starts.get(), 1);

        let live = Arc::new(Mutex::new(crate::live_transcript::LiveTranscript::new()));
        crate::show_recording_starting(
            &dictation.window,
            &live,
            RecordingMode::Dictation,
            &Default::default(),
            Box::new(|_, _| {}),
        );
        dictation.assert_offered(ALL_WORDS);
        crate::set_recording_idle(&dictation.window);
    });
}

/// AC5: nobody is there to speak once the previous one has ended.
#[test]
fn a_dictation_waiting_when_the_mac_sleeps_does_not_start_on_wake() {
    alone(|| {
        let dictation = Dictation::speaking();
        let session = dictation.session();
        dictation.act(NativeAction::PttStop);
        dictation.act(NativeAction::PttStart);
        dictation.sleep();
        dictation.act(NativeAction::SystemWokeUp);
        dictation.finish_the_drain(session);
        dictation.wait_for_the_view_to_close();
        assert_eq!(dictation.starts.get(), 0);
        dictation.assert_offered(ALL_WORDS);
    });
}

/// The view belongs to the start: the stop is kept until it settles.
#[test]
fn a_sleep_during_the_start_ends_the_dictation_once_it_has_started() {
    alone(|| {
        let dictation = Dictation::speaking();
        let session = dictation.session();
        dictation.window.set_recording_starting(true);
        dictation.sleep();
        assert!(dictation.window.get_recording_stop_pending());

        crate::settle_recording_start(&dictation.window, Ok(())).unwrap();
        crate::recording_started(
            &dictation.window,
            &dictation.state,
            &std::sync::atomic::AtomicBool::new(true),
        );
        dictation.finish_the_drain(session);
        dictation.wait_for_the_view_to_close();
        dictation.assert_offered(ALL_WORDS);
    });
}

/// AC5: only a sleep during the dictation keeps its text from being pasted.
#[test]
fn a_dictation_asked_for_after_a_sleep_is_pasted() {
    alone(|| {
        let dictation = Dictation::at_rest(hearing_engine());
        dictation.sleep();
        dictation.act(NativeAction::SystemWokeUp);

        dictation.act(NativeAction::ToggleDictation);
        settle_until("the dictation has started", || {
            !dictation.window.get_recording_starting()
        });
        dictation.speak();
        let session = dictation.session();
        dictation.act(NativeAction::ToggleDictation);
        dictation.finish_the_drain(session);
        dictation.wait_for_the_view_to_close();
        assert_eq!(dictation.window.get_dictation_recovery_text(), "");
        settle_until("the text is pasted", || !dictation.output.sent().is_empty());
        assert_eq!(dictation.output.sent()[0], Sent::Pasted(ALL_WORDS.into()));
        assert_eq!(dictation.history(), [ALL_WORDS]);
    });
}

/// SOU-432: however a dictation is stopped, its text goes the same way, and only
/// another app is followed for corrections. The menu bar sends the action of the
/// toggle shortcut.
#[test]
fn every_way_to_stop_delivers_the_text_the_same_way() {
    alone(|| {
        type Stop = fn(&Dictation);
        let stops: [(&str, Stop); 4] = [
            ("the Stop button", |dictation| {
                dictation.window.invoke_stop_requested();
            }),
            ("the toggle shortcut", |dictation| {
                dictation.act(NativeAction::ToggleDictation);
            }),
            ("the hold shortcut", |dictation| {
                dictation.act(NativeAction::PttStop);
            }),
            ("the pill", |dictation| {
                dictation.act(NativeAction::StopDictation);
            }),
        ];
        let pasted = Sent::Pasted(ALL_WORDS.into());
        let learning = Sent::Learning {
            pasted: ALL_WORDS.into(),
            target_app: Some("Notes".into()),
        };
        for (process, name, expected) in [
            (
                FrontmostProcess::Own,
                "Soufflé",
                vec![pasted.clone(), Sent::LearningStopped],
            ),
            (FrontmostProcess::Other(1), "Notes", vec![pasted, learning]),
        ] {
            for (way, stop) in stops {
                let dictation = Dictation::speaking_to(FakeOutput::with(process, name));
                let at_rest = Arc::strong_count(&dictation.output);
                let session = dictation.session();
                stop(&dictation);
                dictation.finish_the_drain(session);
                dictation.wait_for_the_view_to_close();
                settle_until("the text has gone out", || {
                    !dictation.output.sent().is_empty()
                        && Arc::strong_count(&dictation.output) == at_rest
                });
                assert_eq!(dictation.output.sent(), expected, "{way}, {name} in front");
                assert_eq!(dictation.history(), [ALL_WORDS], "{way}");
                assert_eq!(dictation.window.get_dictation_recovery_text(), "", "{way}");
            }
        }
    });
}

/// SOU-389 AC5: Escape, pressed for a dictation that waits, can land once it
/// starts, before or after the engine has answered.
#[test]
fn an_escape_during_the_start_closes_the_microphone_and_pastes_nothing() {
    alone(|| {
        for engine_answered in [false, true] {
            let dictation = Dictation::at_rest(hearing_engine());
            let at_rest = Arc::strong_count(&dictation.state);
            dictation.act(NativeAction::ToggleDictation);
            if engine_answered {
                // The interface has not heard of it yet.
                while !matches!(
                    dictation.state.current_machine_state().unwrap(),
                    AppStateMachine::RecordingDictation { .. }
                ) {
                    std::thread::yield_now();
                }
                dictation.send_speech();
            }
            dictation.act(NativeAction::CancelDictation);

            assert!(dictation.wait_for_the_microphone_to_close());
            dictation.wait_for_the_view_to_close();
            settle_until("every task of the dictation is over", || {
                Arc::strong_count(&dictation.state) == at_rest
            });
            assert_eq!(dictation.window.get_dictation_recovery_text(), "");
            assert!(dictation.history().is_empty());
            assert_eq!(dictation.output.sent(), []);
        }
    });
}

/// AC5: the backend stops a meeting, and its view waits for the wake.
#[test]
fn a_sleep_leaves_a_meeting_and_a_resting_app_alone() {
    let dictation = Dictation::silent();
    let stops = Rc::new(Cell::new(0));
    let count = Rc::clone(&stops);
    dictation
        .window
        .on_stop_requested(move || count.set(count.get() + 1));
    for mode in [RecordingMode::Meeting, RecordingMode::Idle] {
        dictation.window.set_recording_mode(mode);
        dictation.act(NativeAction::SystemWillSleep);
        assert_eq!(dictation.window.get_recording_mode(), mode);
    }
    assert_eq!(stops.get(), 0);
}
