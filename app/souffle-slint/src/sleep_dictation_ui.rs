//! A dictation the Mac's sleep interrupts (SOU-398).
//!
//! It ends through the Stop button's own handler, so a stop the user makes just
//! before or after the sleep is the same stop. What differs is the outcome: the
//! text goes to the recovery card and the history, never into an app, since on
//! wake the screen may be locked or another app in front.

use std::sync::Arc;

use souffle_lib::system_sleep::SleepMark;

use crate::failures::log_safe;
use crate::{AppHandle, DictationEndIntent, MainWindow, RecordingMode};

/// `NativeAction::SystemWillSleep`.
pub fn system_will_sleep(window: &MainWindow) {
    match window.get_recording_mode() {
        RecordingMode::Dictation => window.invoke_stop_requested(),
        // The backend stops a meeting, and `wake_resume_ui` resumes it.
        RecordingMode::Idle | RecordingMode::Meeting => {}
    }
}

/// How a dictation asked for at `started` ends once its stop returns.
pub fn end_intent(handle: &AppHandle, started: SleepMark) -> DictationEndIntent {
    if handle.system_sleep.slept_since(started) {
        DictationEndIntent::Interrupted
    } else {
        DictationEndIntent::Finalize
    }
}

/// The recovery card does not outlive the app; the history does.
pub fn keep_in_history(handle: &AppHandle, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    let text = souffle_lib::commands::correct_dictation_text(Arc::clone(handle), text.to_string());
    if let Err(error) = souffle_lib::commands::add_dictation_entry(Arc::clone(handle), text) {
        tracing::error!(
            "Failed to save a dictation interrupted by sleep: {}",
            log_safe(error)
        );
    }
}
