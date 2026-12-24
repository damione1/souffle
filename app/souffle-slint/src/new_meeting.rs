//! The start of a new meeting, asked for from Home or from the calendar.
//!
//! The notes field opens before the meeting exists. If the start fails, what
//! was typed waits for the next new meeting (SOU-397). A resumed meeting has
//! notes of its own and a dictation has none: neither goes through here.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use slint::SharedString;

use crate::live_view::LiveTranscriptState;
use crate::{AppHandle, MainWindow, RecordingMode};

thread_local! {
    // UI thread only, like the notes field.
    static WAITING_NOTES: RefCell<SharedString> = RefCell::default();
}

pub fn begin(
    window: &MainWindow,
    live_state: &LiveTranscriptState,
    pending_stop: &AtomicBool,
    handle: &AppHandle,
) {
    crate::show_recording_starting(
        window,
        live_state,
        RecordingMode::Meeting,
        pending_stop,
        crate::live_notes_autosave(Arc::clone(handle)),
    );
    window.set_live_notes(WAITING_NOTES.take());
}

pub fn settle(
    window: &MainWindow,
    handle: &AppHandle,
    pending_stop: &AtomicBool,
    result: Result<(), String>,
) {
    match crate::settle_recording_start(window, result) {
        Ok(()) => {
            crate::anchor_live_elapsed_offset(window, handle);
            crate::recording_started(window, handle, pending_stop);
        }
        Err(e) => {
            WAITING_NOTES.set(window.get_live_notes());
            window.set_live_notes("".into());
            window.set_meeting_status_message(e.into());
        }
    }
}
