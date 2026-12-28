//! SOU-389: a shortcut pressed while the previous dictation is still ending.
use crate::ui_feedback_tests::{main_window, state_in};
use crate::{AppHandle, MainWindow, RecordingMode};
use slint::ComponentHandle;
use souffle_lib::app_events::DictationFailure;
use souffle_lib::native::bridge::NativeAction;
use souffle_lib::state_machine::{AppStateMachine, FailureSource};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

/// The real recording callbacks on a dictation in progress. Only the start is
/// replaced, by a count: it would open the microphone.
struct Dictation {
    window: MainWindow,
    state: AppHandle,
    live: crate::LiveTranscriptState,
    starts: Rc<Cell<u32>>,
    _dir: tempfile::TempDir,
}

impl Dictation {
    fn recording() -> Self {
        let window = main_window();
        let dir = tempfile::tempdir().unwrap();
        let state = state_in(dir.path());
        let cache =
            crate::settings_values::SettingsCache::with_observed(&window, Default::default());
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
            crate::dictation_output::fake::FakeOutput::another_app(),
        );
        let starts = Rc::new(Cell::new(0));
        let count = Rc::clone(&starts);
        let weak = window.as_weak();
        window.on_dictate_requested(move || {
            assert_eq!(weak.unwrap().get_recording_mode(), RecordingMode::Idle);
            count.set(count.get() + 1);
        });
        // Nothing for the backend to stop: the handler's worker gives up at once,
        // and [`Self::end`] plays the end of the stop.
        *state.machine.lock().unwrap() = AppStateMachine::Ready {
            profile: souffle_lib::engine::default_transcription_profile(),
        };
        window.set_recording_mode(RecordingMode::Dictation);
        Self {
            window,
            state,
            live,
            starts,
            _dir: dir,
        }
    }

    fn act(&self, action: NativeAction) {
        crate::dispatch_native_action(
            &self.window,
            &self.state,
            &crate::StartupPresentationGate::new(),
            action,
        );
    }

    /// The stop in flight ends well.
    fn end(&self) {
        assert_eq!(self.end_with(Ok(()), false), None);
    }

    /// The stop in flight ends. Answers what the pill is told.
    fn end_with(
        &self,
        stopped: Result<(), String>,
        microphone_silent: bool,
    ) -> Option<DictationFailure> {
        let mut said = None;
        crate::settle_ended_dictation(
            &self.window,
            &self.state,
            &self.live,
            crate::DictationEndIntent::Finalize,
            stopped,
            microphone_silent,
            |failure| said = Some(failure),
        );
        assert_eq!(self.window.get_recording_mode(), RecordingMode::Idle);
        said
    }
}

#[test]
fn a_hold_pressed_while_the_previous_dictation_ends_starts_the_next_one() {
    let dictation = Dictation::recording();
    dictation.act(NativeAction::PttStop);
    dictation.act(NativeAction::PttStart);
    assert_eq!(dictation.starts.get(), 0, "the previous one is not over");
    dictation.end();
    assert_eq!(dictation.starts.get(), 1);
}

#[test]
fn a_toggle_pressed_while_the_previous_dictation_ends_starts_the_next_one() {
    let dictation = Dictation::recording();
    dictation.act(NativeAction::ToggleDictation);
    dictation.act(NativeAction::ToggleDictation);
    dictation.end();
    assert_eq!(dictation.starts.get(), 1);
}

/// AC5: the worst outcome is a microphone open for a key nobody holds.
#[test]
fn a_hold_released_before_its_start_never_starts() {
    let dictation = Dictation::recording();
    dictation.act(NativeAction::PttStop);
    dictation.act(NativeAction::PttStart);
    dictation.act(NativeAction::PttStop);
    dictation.end();
    assert_eq!(dictation.starts.get(), 0);
}

#[test]
fn a_hold_released_then_pressed_again_starts_once() {
    let dictation = Dictation::recording();
    dictation.act(NativeAction::PttStop);
    dictation.act(NativeAction::PttStart);
    dictation.act(NativeAction::PttStop);
    dictation.act(NativeAction::PttStart);
    dictation.end();
    assert_eq!(dictation.starts.get(), 1);
}

#[test]
fn every_way_to_stop_forgets_the_dictation_that_waits() {
    for cancel in [
        NativeAction::ToggleDictation,
        NativeAction::CancelDictation,
        NativeAction::StopDictation,
    ] {
        let dictation = Dictation::recording();
        dictation.act(NativeAction::ToggleDictation);
        dictation.act(NativeAction::ToggleDictation);
        dictation.act(cancel.clone());
        dictation.end();
        assert_eq!(dictation.starts.get(), 0, "{cancel:?}");
    }

    let dictation = Dictation::recording();
    dictation.act(NativeAction::ToggleDictation);
    dictation.act(NativeAction::ToggleDictation);
    dictation.window.invoke_stop_requested();
    dictation.end();
    assert_eq!(dictation.starts.get(), 0, "the Stop button");
}

#[test]
fn a_press_after_escape_starts_once_the_cancelled_dictation_is_gone() {
    let dictation = Dictation::recording();
    dictation.act(NativeAction::CancelDictation);
    dictation.act(NativeAction::ToggleDictation);
    dictation.end();
    assert_eq!(dictation.starts.get(), 1);
}

/// AC4: a double press from rest is one start and one stop, as before. The
/// stop lands while the first dictation is still starting.
#[test]
fn a_quick_double_press_from_rest_does_not_ask_for_a_second_dictation() {
    let dictation = Dictation::recording();
    dictation.window.set_recording_starting(true);
    dictation.act(NativeAction::ToggleDictation);
    assert!(dictation.window.get_recording_stop_pending());
    assert!(!dictation.state.next_dictation.is_queued());
}

/// The stop made during a start is replayed once it has settled, and the press
/// that followed it still counts.
#[test]
fn a_press_after_a_stop_made_during_the_start_starts_the_next_one() {
    let dictation = Dictation::recording();
    dictation.window.set_recording_starting(true);
    dictation.act(NativeAction::PttStop);
    dictation.act(NativeAction::PttStart);

    crate::settle_recording_start(&dictation.window, Ok(())).unwrap();
    crate::recording_started(
        &dictation.window,
        &dictation.state,
        &std::sync::atomic::AtomicBool::new(true),
    );
    dictation.end();
    assert_eq!(dictation.starts.get(), 1);
}

/// AC2: the press is not lost in silence.
#[test]
fn a_failed_stop_starts_nothing_and_says_so() {
    let dictation = Dictation::recording();
    dictation.act(NativeAction::PttStop);
    dictation.act(NativeAction::PttStart);
    let said = dictation.end_with(Err("Not recording".into()), false);
    assert_eq!(said, Some(DictationFailure::Unknown));
    assert_eq!(dictation.starts.get(), 0);
}

#[test]
fn a_failed_stop_nobody_waits_for_adds_nothing_to_the_pill() {
    let dictation = Dictation::recording();
    dictation.act(NativeAction::PttStop);
    assert_eq!(dictation.end_with(Err("Not recording".into()), false), None);
}

/// The pill already names the microphone: a second start would hide it.
#[test]
fn a_silent_microphone_does_not_start_the_next_dictation() {
    let dictation = Dictation::recording();
    dictation.act(NativeAction::PttStop);
    dictation.act(NativeAction::PttStart);
    assert_eq!(dictation.end_with(Ok(()), true), None);
    assert_eq!(dictation.starts.get(), 0);
}

/// A failure during the stop must not pass for the user's own cancel.
#[test]
fn a_session_that_dies_while_it_stops_keeps_the_press_until_the_stop_ends() {
    let dictation = Dictation::recording();
    dictation.act(NativeAction::PttStop);
    dictation.act(NativeAction::PttStart);
    dictation
        .state
        .abort_active_session(FailureSource::Model, "The engine is gone".into());
    dictation.act(NativeAction::RefreshRuntime);
    let said = dictation.end_with(Err("The engine is gone".into()), false);
    assert_eq!(said, Some(DictationFailure::ModelFailed));
}

#[test]
fn asking_for_a_meeting_forgets_the_dictation_that_waits() {
    let dictation = Dictation::recording();
    dictation.act(NativeAction::PttStop);
    dictation.act(NativeAction::PttStart);
    dictation.window.invoke_meeting_requested();
    assert_eq!(
        dictation.window.get_recording_mode(),
        RecordingMode::Dictation
    );
    dictation.end();
    assert_eq!(dictation.starts.get(), 0);
}
