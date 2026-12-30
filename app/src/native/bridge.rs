//! Cross-crate action dispatch (SOU-191).
//!
//! `souffle_lib` has no knowledge of the Slint `MainWindow` (it lives in the
//! `souffle-slint` crate), but native OS surfaces it *does* own — the tray
//! menu, the floating pill's HUD stop button, the global keyboard shortcuts —
//! need to reach into it (start/stop a session, show the window, switch
//! view). Before this ticket that gap was papered over with
//! `tauri_specta::Event::emit`, which only ever had a listener when the old
//! Svelte webview was still around; grepped, there is now no `.listen(` call
//! anywhere in the tree, so every one of those emits was already inert.
//!
//! This is the replacement: `souffle-slint::main()` calls [`set_sink`] once
//! at startup with a channel it owns, and native code calls [`dispatch`].
//! Nothing here is Tauri-specific; a plain `crossbeam_channel` is enough
//! since both ends are the same process.

use std::sync::Mutex;

use crossbeam_channel::Sender;

use crate::calendar::TodayCalendar;
use crate::dictation_client::ClientRequest;
use crate::settings::AppBranchId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppView {
    Home,
    Settings,
}

#[derive(Debug, Clone, PartialEq)]
pub enum NativeAction {
    /// The canonical state machine changed. The UI re-reads its snapshot;
    /// no second state or potentially stale event payload is maintained.
    RefreshRuntime,
    /// A meeting writer reserved, changed phase, or released its final owner.
    /// Re-read delete permissions without refreshing engine/model catalogues.
    MeetingDeletePermissionsChanged,
    /// Global shortcut / tray menu: start dictation if idle, stop if
    /// recording a dictation. A no-op while a meeting is recording (SOU-044:
    /// a meeting owns the session).
    ToggleDictation,
    /// Native push-to-talk key pressed.
    PttStart,
    /// Native push-to-talk key released.
    PttStop,
    /// Pill HUD stop button, or tray "Stop Meeting Recording".
    StopMeeting,
    /// Pill HUD stop button, routed to dictation instead of a meeting.
    StopDictation,
    /// Escape pressed during a cancelable toggle dictation (SOU-117).
    CancelDictation,
    /// Another program starts, ends or leaves a dictation (SOU-433).
    DictationClient(ClientRequest),
    /// The user accepted the style the pill proposed: switch its rule on.
    EnableAppRule(AppBranchId),
    Navigate(AppView),
    ShowMainWindow,
    /// Flush recoverable Settings drafts before terminating the process.
    Quit,
    /// Engine cleanup failed or exceeded its wait budget. Restore the window
    /// and display this diagnostic without exiting with live Metal resources.
    QuitFailed(String),
    /// The capture thread recorded or cleared a stuck microphone (SOU-126
    /// AC5). The UI re-reads `commands::get_mic_stall_notice` once, instead
    /// of polling it (SOU-281).
    MicStallChanged,
    /// CoreAudio reported a device-list or default-input change and the
    /// known devices were stored. An open Settings page rebuilds its
    /// microphone list.
    InputDevicesChanged,
    /// Learning, its undo or a transcript word's popover wrote to the
    /// dictionary or to the suggestions. The UI re-reads both lists, which
    /// Settings may be showing, and the home reminder.
    DictionaryChanged,
    /// The reminder task read today's events. The home list shows them unless
    /// they are outdated by then (`TodayReads::accept`).
    TodayCalendarRead(TodayCalendar),
    /// The Mac is about to sleep. The UI ends the dictation in progress through
    /// its own stop, which alone knows the text; it may only get to it on wake.
    SystemWillSleep,
    /// The Mac woke from sleep (SOU-295). The UI checks
    /// `commands::peek_sleep_paused_meeting` and resumes the meeting the
    /// sleep stopped, the port of the Svelte-era `SystemWokeUp` event.
    SystemWokeUp,
    /// A newer GitHub release was found by the background scheduler.
    UpdateAvailable {
        latest_version: String,
        release_notes: Option<String>,
        release_url: Option<String>,
    },
}

static ACTION_SINK: Mutex<Option<Sender<NativeAction>>> = Mutex::new(None);

/// Called once by `souffle-slint::main()` before any native module (tray,
/// shortcuts, pill) can produce an action that needs the Slint window.
pub fn set_sink(tx: Sender<NativeAction>) {
    if let Ok(mut guard) = ACTION_SINK.lock() {
        *guard = Some(tx);
    }
}

/// Send an action to whoever is listening (`souffle-slint`'s receiver
/// thread). Silently dropped if no sink is registered yet (startup race) or
/// the receiver is gone (shutdown race) — neither is a correctness issue,
/// only a missed UI update for an action taken at a bad moment.
pub fn dispatch(action: NativeAction) {
    if let Ok(guard) = ACTION_SINK.lock()
        && let Some(tx) = guard.as_ref()
    {
        let _ = tx.send(action);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quit_action_crosses_the_native_bridge() {
        let (tx, rx) = crossbeam_channel::unbounded();
        set_sink(tx);

        dispatch(NativeAction::Quit);

        // The sink is process-wide: other tests' capture code may dispatch
        // `MicStallChanged` into it meanwhile (SOU-281), so skip those.
        let received =
            std::iter::from_fn(|| rx.recv_timeout(std::time::Duration::from_secs(5)).ok())
                .find(|action| *action == NativeAction::Quit);
        assert_eq!(received, Some(NativeAction::Quit));
    }
}
