//! The autosave of a finished meeting's notes: they are stored once the user
//! pauses, or as soon as they leave the page or the app (SOU-376).

use std::cell::RefCell;
use std::sync::Arc;

use slint::{ComponentHandle, SharedString};
use souffle_slint::failures::UserAction;

use crate::{AppHandle, MainWindow, NOTES_DEBOUNCE, NotesSaveState};

struct PendingNotes {
    handle: AppHandle,
    meeting_id: String,
    text: String,
}

#[derive(Default)]
struct Autosave {
    pending: Option<PendingNotes>,
    timer: slint::Timer,
}

thread_local! {
    // UI thread only: the page, its timer and the quit all run on it.
    static AUTOSAVE: RefCell<Autosave> = RefCell::default();
}

pub fn wire(window: &MainWindow, handle: AppHandle) {
    let weak = window.as_weak();
    window.on_meeting_detail_notes_changed(move |value| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        window.set_meeting_detail_notes_save_state(NotesSaveState::Pending);
        let pending = PendingNotes {
            handle: Arc::clone(&handle),
            meeting_id: window.get_active_meeting_id().to_string(),
            text: value.to_string(),
        };
        let weak = weak.clone();
        AUTOSAVE.with(|slot| {
            let mut autosave = slot.borrow_mut();
            autosave.pending = Some(pending);
            autosave
                .timer
                .start(slint::TimerMode::SingleShot, NOTES_DEBOUNCE, move || {
                    if let Some(window) = weak.upgrade() {
                        // The page or Home shows the failure.
                        let _ = flush(&window);
                    }
                });
        });
    });
}

/// Stores the notes still waiting for the autosave, if any. Every way out of
/// the page goes through here first.
pub fn flush(window: &MainWindow) -> Result<(), SharedString> {
    let pending = AUTOSAVE.with(|slot| slot.borrow_mut().pending.take());
    pending.map_or(Ok(()), |notes| store(window, notes))
}

/// The meeting is deleted: its notes go with it.
pub fn discard(meeting_id: &str) {
    AUTOSAVE.with(|slot| {
        slot.borrow_mut()
            .pending
            .take_if(|notes| notes.meeting_id == meeting_id);
    });
}

/// Notes typed in the recording view, for a meeting whose page is back on
/// screen: they go on there, stored at once. Refused, they stay in its field.
pub fn carry_over(window: &MainWindow, handle: &AppHandle, meeting_id: &str, text: SharedString) {
    if window.get_active_meeting_id() == meeting_id {
        window.set_meeting_detail_notes(text.clone());
    }
    // The page or Home shows the failure.
    let _ = store(
        window,
        PendingNotes {
            handle: Arc::clone(handle),
            meeting_id: meeting_id.to_string(),
            text: text.into(),
        },
    );
}

/// The error is the message already shown: on the page of the meeting, or on
/// Home once it is closed.
fn store(window: &MainWindow, notes: PendingNotes) -> Result<(), SharedString> {
    let saved = souffle_lib::commands::save_meeting_notes(
        notes.handle,
        notes.meeting_id.clone(),
        Some(notes.text),
    );
    let on_screen = window.get_active_meeting_id() == notes.meeting_id.as_str();
    if on_screen {
        window.set_meeting_detail_notes_save_state(if saved.is_ok() {
            NotesSaveState::Saved
        } else {
            NotesSaveState::Idle
        });
    }
    let message = UserAction::SaveNotes.outcome(saved);
    let failure = (!message.is_empty()).then(|| message.clone());
    if on_screen {
        window.set_meeting_detail_export_error(message);
    } else if failure.is_some() {
        window.set_meeting_status_message(message);
    }
    failure.map_or(Ok(()), Err)
}
