//! SOU-397: what is typed while a new meeting starts is never lost.
use crate::failures_tests::{Fixture, MEETING};
use crate::resumed_meeting_tests::Resume;
use crate::settings_drafts::SettingsDraftController;
use crate::settings_io::SettingsIoCoordinator;
use crate::settings_values::SettingsCache;
use crate::{LiveTranscriptState, MainWindow, NOTES_DEBOUNCE, RecordingMode};
use souffle_lib::state_machine::AppStateMachine;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) const FAILURE: &str = "The model is not loaded";

/// The real callbacks. The model never gets ready, so the start they launch is
/// refused before it reaches the microphone, and [`Self::fail`] or
/// [`Self::succeed`] plays its end.
pub(crate) struct Starts {
    pub(crate) fixture: Fixture,
    live: LiveTranscriptState,
}

impl Starts {
    pub(crate) fn new() -> Self {
        let fixture = Fixture::new();
        let window = &fixture.window;
        let cache = SettingsCache::with_observed(window, Default::default());
        let io = SettingsIoCoordinator::new(Arc::clone(&fixture.state), cache.clone());
        let drafts = SettingsDraftController::new(window, Rc::clone(&io));
        let live: LiveTranscriptState =
            Arc::new(Mutex::new(crate::live_transcript::LiveTranscript::new()));
        crate::wire_callbacks(
            window,
            Arc::clone(&fixture.state),
            crate::permissions_ui::PermissionController::new(window, Rc::default()),
            cache,
            io,
            drafts,
            Arc::clone(&live),
            crate::dictation_output::fake::FakeOutput::another_app(),
        );
        let starts = Self { fixture, live };
        starts.nothing_records();
        starts
    }

    pub(crate) fn window(&self) -> &MainWindow {
        &self.fixture.window
    }

    fn field(&self) -> String {
        self.window().get_live_notes().to_string()
    }

    pub(crate) fn type_notes(&self, text: &str) {
        self.window().set_live_notes(text.into());
    }

    fn ask(&self) {
        self.window().invoke_meeting_requested();
        assert!(self.window().get_recording_starting());
    }

    fn settle(&self, result: Result<(), String>) {
        crate::new_meeting::settle(
            self.window(),
            &self.fixture.state,
            &AtomicBool::new(false),
            result,
        );
    }

    fn fail(&self) {
        self.settle(Err(FAILURE.into()));
        assert_eq!(self.window().get_recording_mode(), RecordingMode::Idle);
        assert_eq!(self.window().get_meeting_status_message(), FAILURE);
    }

    /// The meeting that starts is the one the fixture holds.
    fn succeed(&self) {
        self.machine(AppStateMachine::RecordingMeeting {
            profile: souffle_lib::engine::default_transcription_profile(),
            session_id: 1,
            meeting_id: MEETING.into(),
        });
        self.settle(Ok(()));
        assert_eq!(self.window().get_recording_mode(), RecordingMode::Meeting);
    }

    fn wait_for_the_autosave(&self) {
        std::thread::sleep(NOTES_DEBOUNCE + Duration::from_millis(50));
        slint::platform::update_timers_and_animations();
    }

    fn end(&self) {
        crate::set_recording_idle(self.window());
        self.nothing_records();
    }

    fn nothing_records(&self) {
        self.machine(AppStateMachine::Loading {
            profile: souffle_lib::engine::default_transcription_profile(),
        });
    }

    pub(crate) fn machine(&self, machine: AppStateMachine) {
        *self.fixture.state.machine.lock().unwrap() = machine;
    }

    pub(crate) fn stored(&self) -> Option<String> {
        self.fixture.state.db.load_meeting(MEETING).unwrap().notes
    }
}

/// AC1.
#[test]
fn notes_typed_during_a_failed_start_come_back_at_the_next_one() {
    let starts = Starts::new();
    starts.ask();
    assert_eq!(starts.field(), "");
    starts.type_notes("typed while starting");
    starts.fail();

    starts.ask();
    assert_eq!(starts.field(), "typed while starting");
}

/// AC1: the second failure keeps what was added, and what was erased is gone.
#[test]
fn notes_survive_several_failed_starts_as_last_edited() {
    let starts = Starts::new();
    starts.ask();
    starts.type_notes("first");
    starts.fail();
    starts.ask();
    starts.fail();
    starts.ask();
    assert_eq!(starts.field(), "first", "untouched by a second failure");
    starts.type_notes("first and second");
    starts.fail();
    starts.ask();
    assert_eq!(starts.field(), "first and second");

    starts.type_notes("");
    starts.fail();
    starts.ask();
    assert_eq!(starts.field(), "");
}

/// AC2.
#[test]
fn restored_notes_are_stored_with_the_meeting_that_starts_and_only_there() {
    let starts = Starts::new();
    starts.ask();
    starts.type_notes("typed while starting");
    starts.fail();

    starts.ask();
    starts.wait_for_the_autosave();
    assert_eq!(starts.stored(), None, "no meeting records yet");
    starts.succeed();
    starts.wait_for_the_autosave();
    assert_eq!(starts.stored().as_deref(), Some("typed while starting"));

    starts.end();
    starts.ask();
    assert_eq!(starts.field(), "");
    starts.fail();
    starts.ask();
    assert_eq!(starts.field(), "", "nor after a failure without notes");
}

/// Notes typed in a start that succeeds belong to that meeting alone.
#[test]
fn notes_typed_during_a_start_that_succeeds_stay_in_that_meeting() {
    let starts = Starts::new();
    starts.ask();
    starts.type_notes("typed while starting");
    starts.succeed();
    assert_eq!(starts.field(), "typed while starting");
    starts.wait_for_the_autosave();
    assert_eq!(starts.stored().as_deref(), Some("typed while starting"));

    starts.end();
    starts.ask();
    assert_eq!(starts.field(), "");
}

/// AC4: a resume that fails puts neither its own notes in the next meeting,
/// nor the waiting ones in the resumed meeting.
#[test]
fn a_resume_neither_takes_nor_erases_the_waiting_notes() {
    let starts = Starts::new();
    starts
        .fixture
        .sql("UPDATE meetings SET notes = 'notes of the old meeting'");
    starts.ask();
    starts.type_notes("typed while starting");
    starts.fail();

    let resume = Resume::ask(&starts);
    assert_eq!(starts.field(), "notes of the old meeting");
    resume.fail();
    assert_eq!(starts.stored().as_deref(), Some("notes of the old meeting"));

    starts.ask();
    assert_eq!(starts.field(), "typed while starting");
}

/// AC4.
#[test]
fn a_dictation_neither_takes_nor_erases_the_waiting_notes() {
    let starts = Starts::new();
    starts.ask();
    starts.type_notes("typed while starting");
    starts.fail();

    for result in [Ok(()), Err(FAILURE.to_string())] {
        crate::show_recording_starting(
            starts.window(),
            &starts.live,
            RecordingMode::Dictation,
            &AtomicBool::new(false),
            crate::live_notes_autosave(Arc::clone(&starts.fixture.state)),
        );
        assert_eq!(starts.field(), "");
        let _ = crate::settle_recording_start(starts.window(), result);
        starts.end();
    }

    starts.ask();
    assert_eq!(starts.field(), "typed while starting");
}
