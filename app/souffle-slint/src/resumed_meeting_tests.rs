//! What is typed while a finished meeting resumes is never lost, and neither
//! are the notes it already had.
use crate::failures_tests::MEETING;
use crate::new_meeting_tests::{FAILURE, Starts};
use crate::resumed_meeting::Resuming;
use crate::{NotesSaveState, RecordingMode, TimelineKind};
use souffle_lib::state_machine::{AppStateMachine, FailureSource};
use std::sync::atomic::AtomicBool;

/// A resume asked for on the page of the meeting. As for a new meeting, its
/// end is played by [`Self::fail`] or [`Self::succeed`].
pub(crate) struct Resume<'a> {
    starts: &'a Starts,
    resuming: Resuming,
}

impl<'a> Resume<'a> {
    pub(crate) fn ask(starts: &'a Starts) -> Self {
        let window = starts.window();
        window.invoke_timeline_item_opened(TimelineKind::Meeting, MEETING.into());
        window.invoke_meeting_detail_resume();
        assert!(window.get_recording_starting());
        let meeting = starts.fixture.state.db.load_meeting(MEETING).unwrap();
        Self {
            starts,
            resuming: Resuming::of(&meeting),
        }
    }

    fn settle(&self, result: Result<(), String>) {
        crate::resumed_meeting::settle(
            self.starts.window(),
            &self.starts.fixture.state,
            &AtomicBool::new(false),
            &self.resuming,
            result,
        );
    }

    pub(crate) fn fail(&self) {
        self.settle(Err(FAILURE.into()));
        let window = self.starts.window();
        assert_eq!(window.get_recording_mode(), RecordingMode::Idle);
        assert_eq!(window.get_meeting_detail_resume_error(), FAILURE);
    }

    fn succeed(&self) {
        self.starts.machine(AppStateMachine::RecordingMeeting {
            profile: souffle_lib::engine::default_transcription_profile(),
            session_id: 1,
            meeting_id: MEETING.into(),
        });
        self.settle(Ok(()));
        assert_eq!(
            self.starts.window().get_recording_mode(),
            RecordingMode::Meeting
        );
    }
}

fn with_notes(notes: &str) -> Starts {
    let starts = Starts::new();
    starts
        .fixture
        .sql(&format!("UPDATE meetings SET notes = '{notes}'"));
    starts
}

#[test]
fn notes_typed_during_a_failed_resume_are_stored_and_shown_on_the_page() {
    let starts = with_notes("agenda");
    let resume = Resume::ask(&starts);
    starts.type_notes("agenda, call Camille");
    resume.fail();

    assert_eq!(starts.stored().as_deref(), Some("agenda, call Camille"));
    let window = starts.window();
    assert_eq!(window.get_meeting_detail_notes(), "agenda, call Camille");
    assert_eq!(
        window.get_meeting_detail_notes_save_state(),
        NotesSaveState::Saved
    );
}

#[test]
fn a_failed_resume_without_typing_leaves_the_notes_alone() {
    let starts = with_notes("agenda");
    starts.fixture.refuse("UPDATE", "meetings");
    Resume::ask(&starts).fail();

    assert_eq!(starts.stored().as_deref(), Some("agenda"));
    let window = starts.window();
    assert_eq!(window.get_meeting_detail_notes(), "agenda");
    assert_eq!(window.get_meeting_detail_export_error(), "");
}

#[test]
fn notes_a_failed_resume_cannot_store_stay_on_the_page() {
    let starts = with_notes("agenda");
    let resume = Resume::ask(&starts);
    starts.type_notes("agenda, call Camille");
    starts.fixture.refuse("UPDATE", "meetings");
    resume.fail();

    assert_eq!(starts.stored().as_deref(), Some("agenda"));
    let window = starts.window();
    assert_eq!(window.get_meeting_detail_notes(), "agenda, call Camille");
    let message = window.get_meeting_detail_export_error();
    assert!(message.contains("refused"), "{message}");
}

/// A failed resume removes a meeting without words, sound or notes.
#[test]
fn notes_of_a_meeting_a_failed_resume_removed_are_not_said_to_be_saved() {
    let starts = Starts::new();
    let resume = Resume::ask(&starts);
    starts.type_notes("call Camille");
    starts.fixture.sql("DELETE FROM meetings");
    resume.fail();

    let window = starts.window();
    assert_eq!(window.get_meeting_detail_notes(), "call Camille");
    assert_eq!(
        window.get_meeting_detail_notes_save_state(),
        NotesSaveState::Idle
    );
    assert_ne!(window.get_meeting_detail_export_error(), "");
}

/// Its notes are unknown: a recording would open on a blank field, and store
/// that.
#[test]
fn a_meeting_that_cannot_be_read_does_not_resume() {
    let starts = with_notes("agenda");
    let window = starts.window();
    window.invoke_timeline_item_opened(TimelineKind::Meeting, MEETING.into());
    starts
        .fixture
        .sql("UPDATE meetings SET participants = 'unreadable'");
    window.invoke_meeting_detail_resume();

    assert!(!window.get_recording_starting());
    assert_eq!(window.get_recording_mode(), RecordingMode::Idle);
    assert_ne!(window.get_meeting_detail_resume_error(), "");
    assert_eq!(window.get_meeting_detail_notes(), "agenda");
}

/// A resume whose session dies after more notes were typed.
fn resumed_session_dies(starts: &Starts) {
    Resume::ask(starts).succeed();
    starts.type_notes("agenda, call Camille");
    let state = &starts.fixture.state;
    state.abort_active_session(FailureSource::Model, "The engine is gone".into());
    crate::settle_failed_stop(starts.window(), state, "The engine is gone".into());
}

/// The page was open under the recording. Editing it from the older notes would
/// erase those of the session.
#[test]
fn the_page_shows_the_notes_of_a_resumed_session_that_died() {
    let starts = with_notes("agenda");
    resumed_session_dies(&starts);

    assert_eq!(starts.stored().as_deref(), Some("agenda, call Camille"));
    let window = starts.window();
    assert_eq!(window.get_meeting_detail_notes(), "agenda, call Camille");
    assert_eq!(
        window.get_meeting_detail_resume_error(),
        "The engine is gone"
    );
}

#[test]
fn notes_of_a_dead_session_that_cannot_be_stored_stay_on_the_page() {
    let starts = with_notes("agenda");
    starts.fixture.refuse("UPDATE", "meetings");
    resumed_session_dies(&starts);

    let window = starts.window();
    assert_eq!(window.get_meeting_detail_notes(), "agenda, call Camille");
    let message = window.get_meeting_detail_resume_error();
    assert!(message.contains("refused"), "{message}");
}
