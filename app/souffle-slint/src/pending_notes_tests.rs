//! SOU-376: what is typed in the notes of a finished meeting is stored even
//! when the user moves on before the autosave.
use crate::failures_tests::{Fixture, MEETING};
use crate::settings_drafts::SettingsDraftController;
use crate::settings_io::SettingsIoCoordinator;
use crate::settings_values::SettingsCache;
use crate::{MainWindow, NOTES_DEBOUNCE, NotesSaveState, TimelineKind};
use souffle_lib::state_machine::AppStateMachine;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const OTHER: &str = "m2";

/// The real callbacks on two finished meetings, the first one open.
struct Notes {
    fixture: Fixture,
    io: Rc<SettingsIoCoordinator>,
    drafts: Rc<SettingsDraftController>,
    /// The notes of [`MEETING`] when the app exits, once it does.
    at_exit: Rc<RefCell<Option<String>>>,
}

impl Notes {
    fn new() -> Self {
        let fixture = Fixture::new();
        let window = &fixture.window;
        fixture.sql(&format!(
            "INSERT INTO meetings (id, title, started_at, duration_seconds,
                                   transcription_profile, recording_sessions, summary_is_stale)
             SELECT '{OTHER}', 'Other', started_at, duration_seconds,
                    transcription_profile, recording_sessions, summary_is_stale
             FROM meetings"
        ));
        let cache = SettingsCache::with_observed(window, Default::default());
        let io = SettingsIoCoordinator::new(Arc::clone(&fixture.state), cache.clone());
        let at_exit = Rc::new(RefCell::new(None));
        let seen = Rc::clone(&at_exit);
        let state = Arc::clone(&fixture.state);
        let drafts = SettingsDraftController::new_with_quit(
            window,
            Rc::clone(&io),
            Rc::new(move || {
                let meeting = state.db.load_meeting(MEETING).unwrap();
                *seen.borrow_mut() = Some(meeting.notes.unwrap_or_default());
            }),
        );
        crate::wire_callbacks(
            window,
            Arc::clone(&fixture.state),
            crate::permissions_ui::PermissionController::new(window, Rc::default()),
            cache,
            Rc::clone(&io),
            Rc::clone(&drafts),
            Arc::new(Mutex::new(crate::live_transcript::LiveTranscript::new())),
            crate::dictation_output::fake::FakeOutput::another_app(),
        );
        let notes = Self {
            fixture,
            io,
            drafts,
            at_exit,
        };
        notes.open(MEETING);
        notes
    }

    fn window(&self) -> &MainWindow {
        &self.fixture.window
    }

    fn open(&self, id: &str) {
        self.window()
            .invoke_timeline_item_opened(TimelineKind::Meeting, id.into());
        assert_eq!(self.window().get_active_meeting_id(), id);
    }

    fn type_notes(&self, text: &str) {
        self.window()
            .invoke_meeting_detail_notes_changed(text.into());
    }

    fn stored(&self, id: &str) -> String {
        let meeting = self.fixture.state.db.load_meeting(id).unwrap();
        meeting.notes.unwrap_or_default()
    }

    fn wait_for_the_autosave(&self) {
        std::thread::sleep(NOTES_DEBOUNCE + Duration::from_millis(50));
        slint::platform::update_timers_and_animations();
    }

    fn quit(&self) {
        self.drafts.request_quit();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.io.is_idle_for_test() {
            assert!(Instant::now() < deadline, "no answer from the worker");
            self.io.drain_for_test();
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

#[test]
fn notes_typed_just_before_quitting_are_stored_when_the_app_exits() {
    let notes = Notes::new();
    notes.type_notes("last words");
    notes.quit();
    assert_eq!(notes.at_exit.borrow().as_deref(), Some("last words"));
}

#[test]
fn notes_typed_just_before_leaving_the_page_are_stored() {
    let notes = Notes::new();
    notes.type_notes("last words");
    notes.window().invoke_meeting_detail_back();
    assert_eq!(notes.stored(MEETING), "last words");
}

#[test]
fn notes_typed_in_two_meetings_in_a_row_stay_with_their_meeting() {
    let notes = Notes::new();
    notes.type_notes("first");
    notes.open(OTHER);
    notes.type_notes("second");
    notes.wait_for_the_autosave();
    assert_eq!(notes.stored(MEETING), "first");
    assert_eq!(notes.stored(OTHER), "second");
}

#[test]
fn reopening_a_meeting_shows_what_was_just_typed() {
    let notes = Notes::new();
    notes.type_notes("last words");
    notes.open(MEETING);
    assert_eq!(notes.window().get_meeting_detail_notes(), "last words");
}

#[test]
fn the_saved_status_is_about_the_meeting_on_screen() {
    let notes = Notes::new();
    let status = || notes.window().get_meeting_detail_notes_save_state();
    notes.type_notes("first");
    assert_eq!(status(), NotesSaveState::Pending);
    notes.open(OTHER);
    notes.wait_for_the_autosave();
    assert_eq!(status(), NotesSaveState::Idle);

    notes.type_notes("second");
    notes.wait_for_the_autosave();
    assert_eq!(status(), NotesSaveState::Saved);
}

/// A summary takes minutes, and its page is then filled from a meeting read
/// before the last words, whether they were stored since or not.
#[test]
fn a_summary_that_arrives_leaves_the_notes_being_typed_alone() {
    for (stored, status) in [
        (false, NotesSaveState::Pending),
        (true, NotesSaveState::Saved),
    ] {
        let notes = Notes::new();
        let window = notes.window();
        let read = notes.fixture.state.db.load_meeting(MEETING).unwrap();
        window.set_meeting_detail_notes("last words".into());
        notes.type_notes("last words");
        if stored {
            notes.wait_for_the_autosave();
        }
        crate::populate_meeting_detail(window, &notes.fixture.state, &read);

        assert_eq!(window.get_meeting_detail_notes(), "last words");
        assert_eq!(window.get_meeting_detail_notes_save_state(), status);
        notes.wait_for_the_autosave();
        assert_eq!(notes.stored(MEETING), "last words");
    }
}

#[test]
fn deleting_a_meeting_drops_the_notes_just_typed() {
    let notes = Notes::new();
    let window = notes.window();
    *notes.fixture.state.machine.lock().unwrap() = AppStateMachine::Idle;
    notes.type_notes("last words");
    window.invoke_meeting_detail_delete();
    assert_eq!(window.get_active_meeting_id(), "");
    notes.wait_for_the_autosave();
    assert_eq!(window.get_meeting_status_message(), "");
}

/// The live notes start from the stored ones, and their autosave writes them
/// back.
#[test]
fn resuming_a_meeting_starts_from_the_notes_just_typed() {
    let notes = Notes::new();
    notes.type_notes("last words");
    notes.window().invoke_meeting_detail_resume();
    assert_eq!(notes.window().get_live_notes(), "last words");
}

/// Like a settings draft, notes that cannot be stored bring the window back.
/// Quitting again leaves without them.
#[test]
fn notes_that_cannot_be_stored_stop_the_first_quit_only() {
    let notes = Notes::new();
    notes.fixture.refuse("UPDATE", "meetings");
    notes.type_notes("last words");
    notes.quit();
    assert_eq!(*notes.at_exit.borrow(), None);
    let message = notes.window().get_meeting_detail_export_error();
    assert!(message.contains("refused"), "{message}");

    notes.quit();
    assert_eq!(notes.at_exit.borrow().as_deref(), Some(""));
}
