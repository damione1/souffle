//! The start of a new session of a meeting that already exists.
//!
//! The notes field opens on the stored notes, before the session exists. If the
//! start fails, what was typed goes on with the page of the meeting, which is
//! back on screen.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use souffle_lib::transcript::MeetingTranscript;

use crate::live_view::LiveTranscriptState;
use crate::{AppHandle, MainWindow, RecordingMode, pending_notes, wake_resume_ui};

pub struct Resuming {
    meeting_id: String,
    /// What the notes field opened on.
    notes: String,
}

impl Resuming {
    pub fn of(meeting: &MeetingTranscript) -> Self {
        Self {
            meeting_id: meeting.id.clone(),
            notes: meeting.notes.clone().unwrap_or_default(),
        }
    }
}

pub fn begin(
    window: &MainWindow,
    live_state: &LiveTranscriptState,
    pending_stop: &AtomicBool,
    handle: &AppHandle,
    meeting: &MeetingTranscript,
) -> Resuming {
    crate::show_recording_starting(
        window,
        live_state,
        RecordingMode::Meeting,
        pending_stop,
        crate::live_notes_autosave(Arc::clone(handle)),
    );
    let resuming = Resuming::of(meeting);
    // Blank, the autosave would erase the notes of the resumed meeting.
    window.set_live_notes(resuming.notes.as_str().into());
    resuming
}

pub fn settle(
    window: &MainWindow,
    handle: &AppHandle,
    pending_stop: &AtomicBool,
    resuming: &Resuming,
    result: Result<(), String>,
) {
    let resumed = result.is_ok();
    match crate::settle_recording_start(window, result) {
        Ok(()) => {
            crate::anchor_live_elapsed_offset(window, handle);
            crate::recording_started(window, handle, pending_stop);
        }
        Err(e) => {
            window.set_meeting_detail_resume_error(e.into());
            let typed = window.get_live_notes();
            window.set_live_notes("".into());
            if typed != resuming.notes.as_str() {
                pending_notes::carry_over(window, handle, &resuming.meeting_id, typed);
            }
        }
    }
    wake_resume_ui::resume_settled(window, &resuming.meeting_id, resumed);
}
