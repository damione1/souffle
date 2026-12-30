//! A session that dies on its own (engine failure, microphone lost) leaves the
//! recording view open while nothing records (SOU-372).
//!
//! The view is closed through the Stop button's own handler. The backend
//! refuses that stop with the failure, so the handler shows it, saves the notes
//! of a meeting and keeps the text of a dictation for recovery. A stop already
//! in flight closes the view itself.

use souffle_lib::state_machine::AppStateMachine;

use crate::{AppHandle, MainWindow, RecordingMode};

/// `stopped_by_sleep`: the view of that meeting is closed on wake, by
/// `wake_resume_ui`.
fn view_outlived_session(
    view: RecordingMode,
    starting: bool,
    stopped_by_sleep: bool,
    machine: &AppStateMachine,
) -> bool {
    let closed_by_others = match view {
        RecordingMode::Idle => true,
        // The start settles its own view. The error may also be an older one,
        // which that start is recovering from.
        RecordingMode::Dictation => starting,
        RecordingMode::Meeting => starting || stopped_by_sleep,
    };
    if closed_by_others {
        return false;
    }
    match machine {
        AppStateMachine::Error { .. } => true,
        // A stop that ends well reaches Ready before its view closes.
        AppStateMachine::Idle
        | AppStateMachine::Downloading { .. }
        | AppStateMachine::Downloaded { .. }
        | AppStateMachine::Loading { .. }
        | AppStateMachine::Ready { .. }
        | AppStateMachine::RecordingDictation { .. }
        | AppStateMachine::RecordingMeeting { .. }
        | AppStateMachine::Stopping { .. }
        | AppStateMachine::TranscribingFile { .. }
        | AppStateMachine::Unloading { .. } => false,
    }
}

/// On each `NativeAction::RefreshRuntime`, and once a start has settled.
pub fn state_changed(window: &MainWindow, handle: &AppHandle) {
    // The stop in flight closes the view, and tells a dictation that waits for
    // it that it cannot start.
    if handle.next_dictation.is_previous_ending() {
        return;
    }
    let Ok(machine) = handle.current_machine_state() else {
        return;
    };
    if view_outlived_session(
        window.get_recording_mode(),
        window.get_recording_starting(),
        handle.peek_sleep_paused_meeting().is_some(),
        &machine,
    ) {
        window.invoke_stop_requested();
    }
}

#[cfg(test)]
mod tests {
    use super::view_outlived_session;
    use crate::RecordingMode;
    use souffle_lib::engine::default_transcription_profile;
    use souffle_lib::state_machine::{
        AppStateMachine, ErrorRecovery, FailureSource, RecordingKind,
    };

    fn every_state() -> Vec<AppStateMachine> {
        let profile = default_transcription_profile();
        let meeting_id = "meeting".to_string();
        vec![
            AppStateMachine::Idle,
            AppStateMachine::Downloading {
                profile: profile.clone(),
            },
            AppStateMachine::Downloaded {
                profile: profile.clone(),
            },
            AppStateMachine::Loading {
                profile: profile.clone(),
            },
            AppStateMachine::Ready {
                profile: profile.clone(),
            },
            AppStateMachine::RecordingDictation {
                profile: profile.clone(),
                session_id: 1,
            },
            AppStateMachine::RecordingMeeting {
                profile: profile.clone(),
                session_id: 1,
                meeting_id: meeting_id.clone(),
            },
            AppStateMachine::Stopping {
                profile: profile.clone(),
                was_recording: RecordingKind::Dictation,
            },
            AppStateMachine::Stopping {
                profile: profile.clone(),
                was_recording: RecordingKind::Meeting { meeting_id },
            },
            AppStateMachine::Unloading {
                profile,
                next_profile: None,
            },
            AppStateMachine::Error {
                source: FailureSource::Model,
                message: "engine gone".into(),
                recovery: ErrorRecovery::RetryFromIdle,
            },
        ]
    }

    #[test]
    fn only_a_failed_session_nobody_else_closes_has_a_view_to_close() {
        use RecordingMode::{Dictation, Idle, Meeting};
        for machine in every_state() {
            let failed = matches!(machine, AppStateMachine::Error { .. });
            for (view, starting, stopped_by_sleep, closes) in [
                (Idle, false, false, false),
                (Idle, false, true, false),
                (Dictation, false, false, failed),
                // Another meeting may still wait for its resume.
                (Dictation, false, true, failed),
                (Dictation, true, false, false),
                (Meeting, false, false, failed),
                (Meeting, false, true, false),
                (Meeting, true, false, false),
                (Meeting, true, true, false),
            ] {
                assert_eq!(
                    view_outlived_session(view, starting, stopped_by_sleep, &machine),
                    closes,
                    "{view:?} starting={starting} sleep={stopped_by_sleep} {machine:?}"
                );
            }
        }
    }
}
