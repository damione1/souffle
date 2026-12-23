//! The participants editor of the live meeting view and of the meeting
//! detail (SOU-316): add a name, typed or picked among the participants of
//! earlier meetings, and remove one.
//!
//! Rust owns the list. Every add or remove goes through the backend, which
//! answers with the meeting's participants, and the window shows that answer.

use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use souffle_lib::participants::KnownParticipant;
use souffle_lib::transcript::MeetingParticipant;

use crate::failures::{UserAction, log_safe};
use crate::{AppHandle, MainWindow, MeetingParticipantChip, ParticipantSuggestion};

/// Which of the two editors a request comes from. The recording view and the
/// meeting detail are never on screen together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Editor {
    Live,
    Detail,
}

fn chips(participants: &[MeetingParticipant]) -> ModelRc<MeetingParticipantChip> {
    let chips: Vec<MeetingParticipantChip> = participants
        .iter()
        .map(|participant| MeetingParticipantChip {
            name: participant.name.clone().into(),
            is_organizer: participant.is_organizer,
            is_current_user: participant.is_current_user,
        })
        .collect();
    Rc::new(VecModel::from(chips)).into()
}

fn suggestions(known: Vec<KnownParticipant>) -> ModelRc<ParticipantSuggestion> {
    let suggestions: Vec<ParticipantSuggestion> = known
        .into_iter()
        .map(|participant| ParticipantSuggestion {
            name: participant.name.into(),
            email: participant.email.unwrap_or_default().into(),
        })
        .collect();
    Rc::new(VecModel::from(suggestions)).into()
}

fn meeting_id(window: &MainWindow, handle: &AppHandle, editor: Editor) -> Option<String> {
    match editor {
        Editor::Live => crate::recording_meeting_id(handle),
        Editor::Detail => {
            Some(window.get_active_meeting_id().to_string()).filter(|id| !id.is_empty())
        }
    }
}

fn show(window: &MainWindow, editor: Editor, participants: &[MeetingParticipant]) {
    match editor {
        Editor::Live => window.set_live_participants(chips(participants)),
        Editor::Detail => {
            // The summary was written with the previous participants.
            let changed =
                window.get_meeting_detail_participants().row_count() != participants.len();
            if changed && !window.get_meeting_detail_summary().is_empty() {
                window.set_meeting_detail_summary_is_stale(true);
            }
            window.set_meeting_detail_participants(chips(participants));
        }
    }
}

/// Shows an edit's participants, or why it failed. Whether it worked.
fn show_edit(
    window: &MainWindow,
    editor: Editor,
    edited: Result<Vec<MeetingParticipant>, String>,
) -> bool {
    let edited = edited.map(|participants| show(window, editor, &participants));
    let worked = edited.is_ok();
    let message = UserAction::EditParticipants.outcome(edited);
    match editor {
        Editor::Live => window.set_live_export_error(message),
        Editor::Detail => window.set_meeting_detail_export_error(message),
    }
    worked
}

fn show_suggestions(window: &MainWindow, editor: Editor, known: Vec<KnownParticipant>) {
    match editor {
        Editor::Live => window.set_live_participant_suggestions(suggestions(known)),
        Editor::Detail => window.set_meeting_detail_participant_suggestions(suggestions(known)),
    }
}

fn suggest(window: &MainWindow, handle: &AppHandle, editor: Editor, query: &str) {
    let Some(id) = meeting_id(window, handle, editor) else {
        return;
    };
    match souffle_lib::commands::suggest_meeting_participants(handle.clone(), id, query.into()) {
        Ok(known) => show_suggestions(window, editor, known),
        Err(error) => tracing::warn!(
            "Failed to suggest meeting participants: {}",
            log_safe(error)
        ),
    }
}

fn add(window: &MainWindow, handle: &AppHandle, editor: Editor, name: &str) {
    let Some(id) = meeting_id(window, handle, editor) else {
        return;
    };
    show_edit(
        window,
        editor,
        souffle_lib::commands::add_meeting_participant(handle.clone(), id, name.into()),
    );
}

fn remove(window: &MainWindow, handle: &AppHandle, editor: Editor, index: i32, name: &str) {
    let (Some(id), Ok(index)) = (meeting_id(window, handle, editor), usize::try_from(index)) else {
        return;
    };
    let removed =
        souffle_lib::commands::remove_meeting_participant(handle.clone(), id, index, name.into());
    if show_edit(window, editor, removed) {
        // The removed name can be suggested again.
        suggest(window, handle, editor, "");
    }
}

/// Shows the participants of the meeting in the detail. Also runs when the
/// open meeting is refreshed, so the editor is left as it is.
pub fn show_detail(window: &MainWindow, participants: &[MeetingParticipant]) {
    window.set_meeting_detail_participants(chips(participants));
}

/// The detail is reused from one meeting to the next: opening a meeting
/// closes the editor left open on the previous one.
pub fn close_detail_editor(window: &MainWindow) {
    window.set_meeting_detail_participants_editing(false);
    window.set_meeting_detail_participant_suggestions(ModelRc::default());
}

/// A recording view that is starting shows no participant of the previous
/// meeting; [`state_changed`] fills it once the meeting records.
pub fn clear_live(window: &MainWindow) {
    window.set_live_participants_editing(false);
    window.set_live_participant_suggestions(ModelRc::default());
    window.set_live_participants(ModelRc::default());
}

/// `NativeAction::RefreshRuntime`: a meeting that starts or resumes brings
/// its participants (the calendar event's, or the resumed meeting's).
pub fn state_changed(window: &MainWindow, handle: &AppHandle) {
    let Some(id) = crate::recording_meeting_id(handle) else {
        return;
    };
    match souffle_lib::commands::meeting_participants(handle, &id) {
        Ok(participants) => show(window, Editor::Live, &participants),
        Err(error) => tracing::error!(
            "Failed to load the live meeting participants: {}",
            log_safe(error)
        ),
    }
}

pub fn wire(window: &MainWindow, handle: &AppHandle) {
    for editor in [Editor::Live, Editor::Detail] {
        let weak = window.as_weak();
        let state = handle.clone();
        let on_add = move |name: slint::SharedString| {
            if let Some(window) = weak.upgrade() {
                add(&window, &state, editor, &name);
            }
        };
        let weak = window.as_weak();
        let state = handle.clone();
        let on_remove = move |index: i32, name: slint::SharedString| {
            if let Some(window) = weak.upgrade() {
                remove(&window, &state, editor, index, &name);
            }
        };
        let weak = window.as_weak();
        let state = handle.clone();
        let on_query = move |query: slint::SharedString| {
            if let Some(window) = weak.upgrade() {
                suggest(&window, &state, editor, &query);
            }
        };
        match editor {
            Editor::Live => {
                window.on_live_participant_add_requested(on_add);
                window.on_live_participant_remove_requested(on_remove);
                window.on_live_participant_query_changed(on_query);
            }
            Editor::Detail => {
                window.on_meeting_detail_participant_add_requested(on_add);
                window.on_meeting_detail_participant_remove_requested(on_remove);
                window.on_meeting_detail_participant_query_changed(on_query);
            }
        }
    }
}
