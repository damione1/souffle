//! What a system sleep does to the recording session in progress.

use crate::state_machine::AppStateMachine;

/// The stop a system sleep asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SleepStop {
    /// Stop the meeting and remember its id, so the UI can offer to resume
    /// it after wake.
    Meeting { meeting_id: String },
    /// Close the microphone; the UI ends the dictation.
    Dictation,
}

/// Which stop a system sleep triggers in this machine state, if any.
pub(crate) fn sleep_stop(machine: &AppStateMachine) -> Option<SleepStop> {
    match machine {
        AppStateMachine::RecordingMeeting { meeting_id, .. } => Some(SleepStop::Meeting {
            meeting_id: meeting_id.clone(),
        }),
        AppStateMachine::RecordingDictation { .. } => Some(SleepStop::Dictation),
        AppStateMachine::Idle
        | AppStateMachine::Downloading { .. }
        | AppStateMachine::Downloaded { .. }
        | AppStateMachine::Loading { .. }
        | AppStateMachine::Ready { .. }
        // Its own stop closes the microphone.
        | AppStateMachine::Stopping { .. }
        // The file waits on disk: its transcription goes on after the wake.
        | AppStateMachine::TranscribingFile { .. }
        | AppStateMachine::Unloading { .. }
        | AppStateMachine::Error { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{SleepStop, sleep_stop};
    use crate::engine::default_transcription_profile;
    use crate::state_machine::{AppStateMachine, RecordingKind};

    #[test]
    fn a_recording_meeting_is_stopped_and_named_for_the_resume() {
        let machine = AppStateMachine::RecordingMeeting {
            profile: default_transcription_profile(),
            session_id: 3,
            meeting_id: "weekly".to_string(),
        };
        assert_eq!(
            sleep_stop(&machine),
            Some(SleepStop::Meeting {
                meeting_id: "weekly".to_string()
            })
        );
    }

    #[test]
    fn a_dictation_is_stopped_without_a_meeting_to_resume() {
        let machine = AppStateMachine::RecordingDictation {
            profile: default_transcription_profile(),
            session_id: 3,
        };
        assert_eq!(sleep_stop(&machine), Some(SleepStop::Dictation));
    }

    /// A sleep landing while a stop still drains leaves it alone: the meeting
    /// is not named a second time.
    #[test]
    fn a_stop_already_in_flight_is_left_alone() {
        for was_recording in [
            RecordingKind::Dictation,
            RecordingKind::Meeting {
                meeting_id: "weekly".to_string(),
            },
        ] {
            let machine = AppStateMachine::Stopping {
                profile: default_transcription_profile(),
                was_recording,
            };
            assert_eq!(sleep_stop(&machine), None);
        }
    }

    #[test]
    fn nothing_is_stopped_when_nothing_records() {
        let profile = default_transcription_profile();
        for machine in [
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
            AppStateMachine::Unloading {
                profile,
                next_profile: None,
            },
        ] {
            assert_eq!(sleep_stop(&machine), None, "{machine:?}");
        }
    }
}
