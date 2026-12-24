//! Shortcuts pressed while the previous dictation is still ending (SOU-389).
//!
//! The view keeps showing that dictation until its text is read, so a press
//! cannot start another one yet. It waits in [`NextDictation`] and starts in the
//! same main-thread turn that ends the previous one: a release handled in
//! between would find nothing to cancel, and the microphone would open for a
//! key nobody holds.
//!
//! [`NextDictation`]: souffle_lib::next_dictation::NextDictation

use souffle_lib::app_events::DictationFailure;

use crate::{AppHandle, MainWindow};

/// How the previous dictation ended, for the one that waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviousEnding {
    Well,
    /// The pill already says why no dictation can run.
    AlreadyExplained,
    Failed(DictationFailure),
}

/// The toggle shortcut, while the view shows a dictation.
pub fn toggled(window: &MainWindow, handle: &AppHandle) {
    let next = &handle.next_dictation;
    if next.cancel() || next.press() {
        sync_escape(handle);
    } else {
        window.invoke_stop_requested();
    }
}

/// The hold shortcut goes down, while the view shows a dictation.
pub fn hold_pressed(handle: &AppHandle) {
    if handle.next_dictation.press() {
        sync_escape(handle);
    }
}

/// Forgets the dictation that waits, and answers whether there was one.
pub fn cancel(handle: &AppHandle) -> bool {
    let cancelled = handle.next_dictation.cancel();
    if cancelled {
        sync_escape(handle);
    }
    cancelled
}

/// The previous dictation left the view: starts the one that waits, or has
/// `say` tell why it does not.
pub fn previous_ended(
    window: &MainWindow,
    handle: &AppHandle,
    ending: PreviousEnding,
    say: impl FnOnce(DictationFailure),
) {
    if !handle.next_dictation.close() {
        return;
    }
    sync_escape(handle);
    match ending {
        PreviousEnding::Well => window.invoke_dictate_requested(),
        PreviousEnding::AlreadyExplained => {}
        PreviousEnding::Failed(failure) => say(failure),
    }
}

/// Escape cancels the dictation that waits, as it does one that records. On
/// the main thread, where the key has to be bound.
fn sync_escape(handle: &AppHandle) {
    if let Ok(machine) = handle.current_machine_state() {
        souffle_lib::dictation_cancel::sync(handle, &machine);
    }
}
