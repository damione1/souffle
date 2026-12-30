use serde::{Deserialize, Serialize};

use crate::engine::TranscriptionProfile;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FailureSource {
    Model,
    AudioCapture,
}

/// Unified application state machine.
/// Replaces scattered `is_recording`, `model_loaded`, `recording_mode`, `active_profile` booleans
/// with a single enum that enforces valid transitions.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", content = "data")]
#[serde(rename_all = "snake_case")]
pub enum AppStateMachine {
    Idle,
    Downloading {
        profile: TranscriptionProfile,
    },
    Downloaded {
        profile: TranscriptionProfile,
    },
    Loading {
        profile: TranscriptionProfile,
    },
    Ready {
        profile: TranscriptionProfile,
    },
    RecordingDictation {
        profile: TranscriptionProfile,
        session_id: u64,
    },
    RecordingMeeting {
        profile: TranscriptionProfile,
        session_id: u64,
        meeting_id: String,
    },
    Stopping {
        profile: TranscriptionProfile,
        was_recording: RecordingKind,
    },
    /// An audio file has the engine to itself, from before its model loads:
    /// nothing can be recorded until it ends or is cancelled.
    TranscribingFile {
        profile: TranscriptionProfile,
    },
    Unloading {
        profile: TranscriptionProfile,
        next_profile: Option<TranscriptionProfile>,
    },
    Error {
        source: FailureSource,
        message: String,
        recovery: ErrorRecovery,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingKind {
    Dictation,
    Meeting { meeting_id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorRecovery {
    RetryFromIdle,
    RetryFromDownloaded { profile: TranscriptionProfile },
    RetryFromReady { profile: TranscriptionProfile },
}

/// What the engine holds when a file transcription gives the machine back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineAfterFile {
    Loaded,
    /// Cancelled while the model was loading, which goes on.
    Loading,
    Unloaded,
}

/// Internal-only actions that drive state transitions.
pub enum StateAction {
    StartDownload {
        profile: TranscriptionProfile,
    },
    DownloadComplete,
    StartLoad {
        profile: TranscriptionProfile,
    },
    LoadComplete,
    StartDictation {
        session_id: u64,
    },
    StartMeeting {
        session_id: u64,
        meeting_id: String,
    },
    StopRecording,
    StopComplete,
    StartFile {
        profile: TranscriptionProfile,
    },
    EndFile {
        engine: EngineAfterFile,
    },
    /// The file ended before the engine was asked for anything.
    GiveUpFile {
        before: Box<AppStateMachine>,
    },
    Unload {
        next_profile: Option<TranscriptionProfile>,
    },
    UnloadComplete,
    /// The engine actor has already released an idle model.
    EngineGone,
    Fail {
        source: FailureSource,
        message: String,
    },
    Recover,
    /// The files of `profile` were removed from disk.
    ModelDeleted {
        profile: TranscriptionProfile,
    },
}

impl AppStateMachine {
    /// A late Stop must report the failure that ended capture, rather than
    /// replacing it with the secondary fact that recording has already ended.
    pub fn inactive_recording_error(&self) -> String {
        match self {
            Self::Error { message, .. } => message.clone(),
            Self::Idle
            | Self::Downloading { .. }
            | Self::Downloaded { .. }
            | Self::Loading { .. }
            | Self::Ready { .. }
            | Self::RecordingDictation { .. }
            | Self::RecordingMeeting { .. }
            | Self::Stopping { .. }
            | Self::TranscribingFile { .. }
            | Self::Unloading { .. } => "Not recording".into(),
        }
    }

    /// Apply an action to the current state, returning the new state or an error
    /// if the transition is invalid.
    pub fn transition(self, action: StateAction) -> Result<AppStateMachine, String> {
        use AppStateMachine::*;
        use StateAction::*;

        match (self, action) {
            // --- Download transitions ---
            (Idle, StartDownload { profile }) => Ok(Downloading { profile }),
            (Downloaded { profile: current }, StartDownload { profile }) if current != profile => {
                Ok(Downloading { profile })
            }
            (Downloading { profile }, DownloadComplete) => Ok(Downloaded { profile }),
            (Downloading { .. }, Fail { source, message }) => Ok(Error {
                source,
                message,
                recovery: ErrorRecovery::RetryFromIdle,
            }),

            // --- Load transitions ---
            // The profile being loaded is the caller's, not the one the
            // machine last downloaded: switching to an already-downloaded
            // model from `Downloaded` must not keep the previous profile.
            (Downloaded { .. }, StartLoad { profile }) => Ok(Loading { profile }),
            (Loading { profile }, LoadComplete) => Ok(Ready { profile }),
            (Loading { profile }, Fail { source, message }) => Ok(Error {
                source,
                message,
                recovery: ErrorRecovery::RetryFromDownloaded { profile },
            }),

            // --- Recording transitions ---
            (Ready { profile }, StartDictation { session_id }) => Ok(RecordingDictation {
                profile,
                session_id,
            }),
            (
                Ready { profile },
                StartMeeting {
                    session_id,
                    meeting_id,
                },
            ) => Ok(RecordingMeeting {
                profile,
                session_id,
                meeting_id,
            }),

            // --- Stop recording ---
            (RecordingDictation { profile, .. }, StopRecording) => Ok(Stopping {
                profile,
                was_recording: RecordingKind::Dictation,
            }),
            (
                RecordingMeeting {
                    profile,
                    meeting_id,
                    ..
                },
                StopRecording,
            ) => Ok(Stopping {
                profile,
                was_recording: RecordingKind::Meeting { meeting_id },
            }),
            (Stopping { profile, .. }, StopComplete) => Ok(Ready { profile }),
            // Idempotent: the decoupled stop finalizes in a background task, so a
            // late/duplicate StopComplete (e.g. after an abort already moved the
            // machine on) must not wedge or error noisily.
            (Ready { profile }, StopComplete) => Ok(Ready { profile }),
            // Background stop/drain can complete after an abort. Its completion
            // must not erase the original failure or produce a new error.
            (failed @ Error { .. }, StopComplete) => Ok(failed),
            // A session can also die before the machine records it.
            (
                Error { message, .. },
                StopRecording | StartDictation { .. } | StartMeeting { .. },
            ) => Err(message),
            // `Fail` is total over every model-loaded state. The async/decoupled
            // stop widens the `Stopping` window, so an abort can land while the
            // machine is Stopping (or already Ready) — without these arms it would
            // hit the invalid-transition catch-all and stick in `Stopping`.
            // `Unloading` is the same trap: unload_model can refuse while a
            // session is still on the actor, and without Fail the process stays
            // Unloading until restart.
            (RecordingDictation { profile, .. }, Fail { source, message })
            | (RecordingMeeting { profile, .. }, Fail { source, message })
            | (Stopping { profile, .. }, Fail { source, message })
            | (Ready { profile }, Fail { source, message })
            | (Unloading { profile, .. }, Fail { source, message }) => Ok(Error {
                source,
                message,
                recovery: ErrorRecovery::RetryFromReady { profile },
            }),

            // --- Audio file ---
            // The job loads its own model, whatever the machine last knew of.
            (Idle | Downloaded { .. } | Ready { .. } | Error { .. }, StartFile { profile }) => {
                Ok(TranscribingFile { profile })
            }
            (TranscribingFile { profile }, EndFile { engine }) => Ok(match engine {
                EngineAfterFile::Loaded => Ready { profile },
                EngineAfterFile::Loading => Loading { profile },
                EngineAfterFile::Unloaded => Downloaded { profile },
            }),
            (TranscribingFile { .. }, GiveUpFile { before }) => Ok(*before),
            // The idle timer won over the job, which loads the model again.
            (transcribing @ TranscribingFile { .. }, EngineGone) => Ok(transcribing),

            // --- Unload / model swap ---
            (Ready { profile }, Unload { next_profile }) => Ok(Unloading {
                profile,
                next_profile,
            }),
            (
                Unloading {
                    next_profile: Some(next),
                    ..
                },
                UnloadComplete,
            ) => Ok(Loading { profile: next }),
            (
                Unloading {
                    profile,
                    next_profile: None,
                    ..
                },
                UnloadComplete,
            ) => Ok(Downloaded { profile }),

            // The engine is already released: no `Unloading` step. A failure
            // keeps its message, but its retry must load the model again.
            (Ready { profile }, EngineGone) => Ok(Downloaded { profile }),
            (
                Error {
                    source,
                    message,
                    recovery: ErrorRecovery::RetryFromReady { profile },
                },
                EngineGone,
            ) => Ok(Error {
                source,
                message,
                recovery: ErrorRecovery::RetryFromDownloaded { profile },
            }),
            (failed @ Error { .. }, EngineGone) => Ok(failed),

            // --- Error recovery ---
            (
                Error {
                    recovery: ErrorRecovery::RetryFromIdle,
                    ..
                },
                Recover,
            ) => Ok(Idle),
            (
                Error {
                    recovery: ErrorRecovery::RetryFromDownloaded { profile },
                    ..
                },
                Recover,
            ) => Ok(Downloaded { profile }),
            (
                Error {
                    recovery: ErrorRecovery::RetryFromReady { profile },
                    ..
                },
                Recover,
            ) => Ok(Ready { profile }),

            // --- Model files removed from disk ---
            // A state that still names the deleted profile as downloaded would
            // treat its next download as already done and never start it.
            (Downloaded { profile: current }, ModelDeleted { profile }) if current == profile => {
                Ok(Idle)
            }
            (
                Error {
                    source,
                    message,
                    recovery: ErrorRecovery::RetryFromDownloaded { profile: current },
                },
                ModelDeleted { profile },
            ) if current == profile => Ok(Error {
                source,
                message,
                recovery: ErrorRecovery::RetryFromIdle,
            }),
            (state, ModelDeleted { .. }) => Ok(state),

            // --- Already in target state (idempotent) ---
            (
                Downloaded {
                    profile: ref current,
                },
                StartDownload { ref profile },
            ) if current == profile => Ok(Downloaded {
                profile: profile.clone(),
            }),

            // --- Invalid transition ---
            (state, _action) => Err(format!(
                "Invalid state transition: cannot apply action from '{}'",
                state.variant_name(),
            )),
        }
    }

    /// Checks whether the state machine is currently in a recording state (dictation or meeting)
    /// or in the process of stopping a recording.
    pub fn is_recording(&self) -> bool {
        match self {
            AppStateMachine::RecordingDictation { .. }
            | AppStateMachine::RecordingMeeting { .. }
            | AppStateMachine::Stopping { .. } => true,
            AppStateMachine::Idle
            | AppStateMachine::Downloading { .. }
            | AppStateMachine::Downloaded { .. }
            | AppStateMachine::Loading { .. }
            | AppStateMachine::Ready { .. }
            | AppStateMachine::TranscribingFile { .. }
            | AppStateMachine::Unloading { .. }
            | AppStateMachine::Error { .. } => false,
        }
    }

    pub fn is_transcribing_file(&self) -> bool {
        matches!(self, AppStateMachine::TranscribingFile { .. })
    }

    /// A recording or an audio file needs the model as it is.
    pub fn holds_engine(&self) -> bool {
        self.is_recording() || self.is_transcribing_file()
    }

    /// The meeting being recorded, or finalized after a stop.
    pub fn recorded_meeting_id(&self) -> Option<&str> {
        match self {
            AppStateMachine::RecordingMeeting { meeting_id, .. }
            | AppStateMachine::Stopping {
                was_recording: RecordingKind::Meeting { meeting_id },
                ..
            } => Some(meeting_id),
            AppStateMachine::Idle
            | AppStateMachine::Downloading { .. }
            | AppStateMachine::Downloaded { .. }
            | AppStateMachine::Loading { .. }
            | AppStateMachine::Ready { .. }
            | AppStateMachine::RecordingDictation { .. }
            | AppStateMachine::Stopping {
                was_recording: RecordingKind::Dictation,
                ..
            }
            | AppStateMachine::TranscribingFile { .. }
            | AppStateMachine::Unloading { .. }
            | AppStateMachine::Error { .. } => None,
        }
    }

    /// Checks whether a model is currently fully loaded and ready to transcribe.
    /// Returns true in Ready, Recording, and Stopping states.
    pub fn is_model_ready(&self) -> bool {
        matches!(
            self,
            AppStateMachine::Ready { .. }
                | AppStateMachine::RecordingDictation { .. }
                | AppStateMachine::RecordingMeeting { .. }
                | AppStateMachine::Stopping { .. }
        )
    }

    /// Returns the active transcription profile if the machine is in a state
    /// where a specific profile is being targeted, downloaded, loaded, or used.
    pub fn active_profile(&self) -> Option<&TranscriptionProfile> {
        match self {
            AppStateMachine::Downloading { profile }
            | AppStateMachine::Downloaded { profile }
            | AppStateMachine::Loading { profile }
            | AppStateMachine::Ready { profile }
            | AppStateMachine::RecordingDictation { profile, .. }
            | AppStateMachine::RecordingMeeting { profile, .. }
            | AppStateMachine::Stopping { profile, .. }
            | AppStateMachine::TranscribingFile { profile }
            | AppStateMachine::Unloading { profile, .. } => Some(profile),
            AppStateMachine::Idle | AppStateMachine::Error { .. } => None,
        }
    }

    /// Returns a string representation of the current state variant.
    pub fn variant_name(&self) -> &'static str {
        match self {
            AppStateMachine::Idle => "idle",
            AppStateMachine::Downloading { .. } => "downloading",
            AppStateMachine::Downloaded { .. } => "downloaded",
            AppStateMachine::Loading { .. } => "loading",
            AppStateMachine::Ready { .. } => "ready",
            AppStateMachine::RecordingDictation { .. } => "recording_dictation",
            AppStateMachine::RecordingMeeting { .. } => "recording_meeting",
            AppStateMachine::Stopping { .. } => "stopping",
            AppStateMachine::TranscribingFile { .. } => "transcribing_file",
            AppStateMachine::Unloading { .. } => "unloading",
            AppStateMachine::Error { .. } => "error",
        }
    }

    /// Project the selected profile's runtime phase from the authoritative FSM.
    /// Disk presence matters before the process has loaded any model, and when
    /// the selected profile differs from the loaded one. In-flight operations
    /// remain visible instead of being mistaken for missing model files.
    pub fn runtime_phase(
        &self,
        selected: &TranscriptionProfile,
        downloaded: bool,
    ) -> crate::engine::TranscriptionRuntimePhase {
        use crate::engine::{TranscriptionRuntimePhase, transcription_runtime_phase};
        match self {
            AppStateMachine::Idle | AppStateMachine::Downloaded { .. } => {
                transcription_runtime_phase(downloaded, false)
            }
            AppStateMachine::Downloading { .. } => TranscriptionRuntimePhase::Downloading,
            AppStateMachine::Loading { .. } => TranscriptionRuntimePhase::Loading,
            AppStateMachine::Ready { profile }
            | AppStateMachine::RecordingDictation { profile, .. }
            | AppStateMachine::RecordingMeeting { profile, .. }
            | AppStateMachine::Stopping { profile, .. }
            | AppStateMachine::TranscribingFile { profile } => {
                transcription_runtime_phase(downloaded, profile == selected)
            }
            AppStateMachine::Unloading { .. } => TranscriptionRuntimePhase::Unloading,
            AppStateMachine::Error { source, .. } => match source {
                FailureSource::Model => TranscriptionRuntimePhase::Failed,
                FailureSource::AudioCapture => TranscriptionRuntimePhase::AudioFailed,
            },
        }
    }
}

#[cfg(test)]
mod failure_tests {
    use super::*;
    use crate::engine::{TranscriptionRuntimePhase, default_transcription_profile};

    #[test]
    fn audio_recovery_recomputes_readiness_for_the_selected_profile() {
        let retained = default_transcription_profile();
        let selected = TranscriptionProfile {
            model_id: "another-model".into(),
            ..retained.clone()
        };
        for (recovery, profile, downloaded, expected) in [
            (
                ErrorRecovery::RetryFromReady {
                    profile: retained.clone(),
                },
                retained.clone(),
                true,
                TranscriptionRuntimePhase::Ready,
            ),
            (
                ErrorRecovery::RetryFromReady {
                    profile: retained.clone(),
                },
                selected.clone(),
                true,
                TranscriptionRuntimePhase::LoadRequired,
            ),
            (
                ErrorRecovery::RetryFromReady {
                    profile: retained.clone(),
                },
                selected,
                false,
                TranscriptionRuntimePhase::DownloadRequired,
            ),
            (
                ErrorRecovery::RetryFromDownloaded {
                    profile: retained.clone(),
                },
                retained.clone(),
                true,
                TranscriptionRuntimePhase::LoadRequired,
            ),
            (
                ErrorRecovery::RetryFromIdle,
                retained,
                false,
                TranscriptionRuntimePhase::DownloadRequired,
            ),
        ] {
            let recovered = AppStateMachine::Error {
                source: FailureSource::AudioCapture,
                message: "capture failure".into(),
                recovery,
            }
            .transition(StateAction::Recover)
            .unwrap();
            assert_eq!(recovered.runtime_phase(&profile, downloaded), expected);
        }
    }

    #[test]
    fn failure_source_survives_late_stop_and_projects_the_correct_status() {
        let profile = default_transcription_profile();
        for (source, expected) in [
            (
                FailureSource::AudioCapture,
                TranscriptionRuntimePhase::AudioFailed,
            ),
            (FailureSource::Model, TranscriptionRuntimePhase::Failed),
        ] {
            let failed = AppStateMachine::RecordingDictation {
                profile: profile.clone(),
                session_id: 1,
            }
            .transition(StateAction::Fail {
                source,
                message: "original diagnostic".into(),
            })
            .unwrap();
            assert_eq!(failed.runtime_phase(&profile, true), expected);
            assert_eq!(failed.inactive_recording_error(), "original diagnostic");
            let failed = failed.transition(StateAction::StopComplete).unwrap();
            assert_eq!(failed.runtime_phase(&profile, true), expected);
            assert_eq!(failed.inactive_recording_error(), "original diagnostic");
        }
    }
}

#[cfg(test)]
// `other => panic!("expected X, got {other:?}")` is the assertion itself here:
// a new variant makes the test fail loudly with the state it actually saw,
// which is the property the lint protects, reached another way. Enumerating
// nine variants per assertion would bury it.
#[allow(clippy::wildcard_enum_match_arm)]
mod tests {
    use super::*;
    use crate::engine::default_transcription_profile;

    fn test_profile() -> TranscriptionProfile {
        default_transcription_profile()
    }

    fn other_profile() -> TranscriptionProfile {
        TranscriptionProfile {
            model_id: "stt-2.6b-en".to_string(),
            model_label: "STT 2.6B EN".to_string(),
            ..default_transcription_profile()
        }
    }

    // --- Happy path: full lifecycle ---

    #[test]
    fn idle_to_downloading_to_downloaded() {
        let state = AppStateMachine::Idle;
        let state = state
            .transition(StateAction::StartDownload {
                profile: test_profile(),
            })
            .unwrap();
        assert!(matches!(state, AppStateMachine::Downloading { .. }));
        let state = state.transition(StateAction::DownloadComplete).unwrap();
        assert!(matches!(state, AppStateMachine::Downloaded { .. }));
    }

    #[test]
    fn downloaded_to_loading_to_ready() {
        let state = AppStateMachine::Downloaded {
            profile: test_profile(),
        };
        let state = state
            .transition(StateAction::StartLoad {
                profile: test_profile(),
            })
            .unwrap();
        assert!(matches!(state, AppStateMachine::Loading { .. }));
        let state = state.transition(StateAction::LoadComplete).unwrap();
        assert!(matches!(state, AppStateMachine::Ready { .. }));
    }

    #[test]
    fn deleted_model_is_no_longer_downloaded() {
        let state = AppStateMachine::Downloaded {
            profile: test_profile(),
        }
        .transition(StateAction::ModelDeleted {
            profile: test_profile(),
        })
        .unwrap();
        assert!(matches!(state, AppStateMachine::Idle));
        let state = state
            .transition(StateAction::StartDownload {
                profile: test_profile(),
            })
            .unwrap();
        assert!(matches!(state, AppStateMachine::Downloading { .. }));
    }

    #[test]
    fn deleted_model_turns_a_failed_load_into_a_retry_from_idle() {
        let failed = AppStateMachine::Loading {
            profile: test_profile(),
        }
        .transition(StateAction::Fail {
            source: FailureSource::Model,
            message: "load failed".into(),
        })
        .unwrap();
        let state = failed
            .transition(StateAction::ModelDeleted {
                profile: test_profile(),
            })
            .unwrap();
        match &state {
            AppStateMachine::Error {
                message,
                recovery: ErrorRecovery::RetryFromIdle,
                ..
            } => assert_eq!(message, "load failed"),
            other => panic!("expected a retry from idle, got {other:?}"),
        }
        assert!(matches!(
            state.transition(StateAction::Recover).unwrap(),
            AppStateMachine::Idle
        ));
    }

    #[test]
    fn deleting_another_model_changes_nothing() {
        for state in [
            AppStateMachine::Idle,
            AppStateMachine::Downloaded {
                profile: test_profile(),
            },
            AppStateMachine::Ready {
                profile: test_profile(),
            },
            AppStateMachine::RecordingDictation {
                profile: test_profile(),
                session_id: 1,
            },
        ] {
            let name = state.variant_name();
            let after = state
                .transition(StateAction::ModelDeleted {
                    profile: other_profile(),
                })
                .unwrap();
            assert_eq!(after.variant_name(), name);
            if name != "idle" {
                assert_eq!(after.active_profile(), Some(&test_profile()));
            }
        }
    }

    #[test]
    fn downloaded_can_load_a_different_downloaded_model() {
        let state = AppStateMachine::Downloaded {
            profile: test_profile(),
        };
        let state = state
            .transition(StateAction::StartLoad {
                profile: other_profile(),
            })
            .unwrap();
        assert_eq!(state.active_profile(), Some(&other_profile()));
        let state = state.transition(StateAction::LoadComplete).unwrap();
        assert_eq!(state.active_profile(), Some(&other_profile()));
    }

    #[test]
    fn ready_to_recording_dictation_to_stopping_to_ready() {
        let state = AppStateMachine::Ready {
            profile: test_profile(),
        };
        let state = state
            .transition(StateAction::StartDictation { session_id: 1 })
            .unwrap();
        assert!(matches!(state, AppStateMachine::RecordingDictation { .. }));
        assert!(state.is_recording());
        let state = state.transition(StateAction::StopRecording).unwrap();
        assert!(matches!(state, AppStateMachine::Stopping { .. }));
        assert!(state.is_recording());
        let state = state.transition(StateAction::StopComplete).unwrap();
        assert!(matches!(state, AppStateMachine::Ready { .. }));
        assert!(!state.is_recording());
    }

    #[test]
    fn ready_to_recording_meeting_to_stopping_to_ready() {
        let state = AppStateMachine::Ready {
            profile: test_profile(),
        };
        let state = state
            .transition(StateAction::StartMeeting {
                session_id: 1,
                meeting_id: "m1".to_string(),
            })
            .unwrap();
        assert!(matches!(state, AppStateMachine::RecordingMeeting { .. }));
        let state = state.transition(StateAction::StopRecording).unwrap();
        assert!(matches!(
            state,
            AppStateMachine::Stopping {
                was_recording: RecordingKind::Meeting { .. },
                ..
            }
        ));
        let state = state.transition(StateAction::StopComplete).unwrap();
        assert!(matches!(state, AppStateMachine::Ready { .. }));
    }

    // --- Model swap ---

    #[test]
    fn ready_unload_with_next_profile_loads_new() {
        let state = AppStateMachine::Ready {
            profile: test_profile(),
        };
        let next = other_profile();
        let state = state
            .transition(StateAction::Unload {
                next_profile: Some(next.clone()),
            })
            .unwrap();
        assert!(matches!(state, AppStateMachine::Unloading { .. }));
        let state = state.transition(StateAction::UnloadComplete).unwrap();
        match &state {
            AppStateMachine::Loading { profile } => assert_eq!(profile.model_id, next.model_id),
            other => panic!("Expected Loading, got {:?}", other),
        }
    }

    #[test]
    fn ready_unload_without_next_returns_to_downloaded() {
        let state = AppStateMachine::Ready {
            profile: test_profile(),
        };
        let state = state
            .transition(StateAction::Unload { next_profile: None })
            .unwrap();
        let state = state.transition(StateAction::UnloadComplete).unwrap();
        assert!(matches!(state, AppStateMachine::Downloaded { .. }));
    }

    #[test]
    fn engine_gone_from_ready_needs_a_load() {
        let state = AppStateMachine::Ready {
            profile: test_profile(),
        }
        .transition(StateAction::EngineGone)
        .unwrap();
        match state {
            AppStateMachine::Downloaded { profile } => {
                assert_eq!(profile.model_id, test_profile().model_id)
            }
            other => panic!("Expected Downloaded, got {other:?}"),
        }
    }

    #[test]
    fn engine_gone_during_an_error_keeps_the_failure_and_never_recovers_to_ready() {
        let profile = test_profile();
        for failure in [FailureSource::Model, FailureSource::AudioCapture] {
            for (recovery, expected) in [
                (
                    ErrorRecovery::RetryFromReady {
                        profile: profile.clone(),
                    },
                    "downloaded",
                ),
                (
                    ErrorRecovery::RetryFromDownloaded {
                        profile: profile.clone(),
                    },
                    "downloaded",
                ),
                (ErrorRecovery::RetryFromIdle, "idle"),
            ] {
                let state = AppStateMachine::Error {
                    source: failure,
                    message: "original diagnostic".into(),
                    recovery,
                }
                .transition(StateAction::EngineGone)
                .unwrap();
                match &state {
                    AppStateMachine::Error {
                        source, message, ..
                    } => {
                        assert_eq!(*source, failure);
                        assert_eq!(message, "original diagnostic");
                    }
                    other => panic!("Expected Error, got {other:?}"),
                }
                let recovered = state.transition(StateAction::Recover).unwrap();
                assert_eq!(recovered.variant_name(), expected);
            }
        }
    }

    #[test]
    fn engine_gone_is_refused_in_every_other_state() {
        let profile = test_profile();
        for state in [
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
            AppStateMachine::RecordingDictation {
                profile: profile.clone(),
                session_id: 1,
            },
            AppStateMachine::RecordingMeeting {
                profile: profile.clone(),
                session_id: 1,
                meeting_id: "m1".into(),
            },
            AppStateMachine::Stopping {
                profile: profile.clone(),
                was_recording: RecordingKind::Dictation,
            },
            AppStateMachine::Unloading {
                profile,
                next_profile: None,
            },
        ] {
            let name = state.variant_name();
            assert!(state.transition(StateAction::EngineGone).is_err(), "{name}");
        }
    }

    fn every_state() -> [AppStateMachine; 10] {
        let profile = test_profile();
        [
            AppStateMachine::Idle,
            AppStateMachine::Downloaded {
                profile: profile.clone(),
            },
            AppStateMachine::Ready {
                profile: profile.clone(),
            },
            AppStateMachine::Error {
                source: FailureSource::AudioCapture,
                message: "microphone lost".into(),
                recovery: ErrorRecovery::RetryFromReady {
                    profile: profile.clone(),
                },
            },
            AppStateMachine::Downloading {
                profile: profile.clone(),
            },
            AppStateMachine::Loading {
                profile: profile.clone(),
            },
            AppStateMachine::RecordingDictation {
                profile: profile.clone(),
                session_id: 1,
            },
            AppStateMachine::RecordingMeeting {
                profile: profile.clone(),
                session_id: 1,
                meeting_id: "m1".into(),
            },
            AppStateMachine::Stopping {
                profile: profile.clone(),
                was_recording: RecordingKind::Dictation,
            },
            AppStateMachine::Unloading {
                profile,
                next_profile: None,
            },
        ]
    }

    #[test]
    fn a_file_starts_only_when_nothing_uses_the_engine() {
        for state in every_state() {
            let name = state.variant_name();
            let started = state.transition(StateAction::StartFile {
                profile: other_profile(),
            });
            if ["idle", "downloaded", "ready", "error"].contains(&name) {
                let started = started.unwrap();
                assert!(started.is_transcribing_file(), "{name}");
                assert_eq!(started.active_profile(), Some(&other_profile()));
                assert!(started.holds_engine());
                assert!(!started.is_recording());
                assert!(!started.is_model_ready());
            } else {
                assert!(started.is_err(), "{name}");
            }
        }
    }

    #[test]
    fn nothing_but_its_own_end_takes_the_app_from_a_file() {
        let transcribing = AppStateMachine::TranscribingFile {
            profile: test_profile(),
        };
        let refused = [
            StateAction::StartDownload {
                profile: test_profile(),
            },
            StateAction::StartLoad {
                profile: other_profile(),
            },
            StateAction::LoadComplete,
            StateAction::StartDictation { session_id: 1 },
            StateAction::StartMeeting {
                session_id: 1,
                meeting_id: "m1".into(),
            },
            StateAction::StopRecording,
            StateAction::StopComplete,
            StateAction::StartFile {
                profile: test_profile(),
            },
            StateAction::Unload { next_profile: None },
            StateAction::Recover,
        ];
        for (index, action) in refused.into_iter().enumerate() {
            let after = transcribing.clone().transition(action);
            assert!(after.is_err(), "action {index} was accepted");
        }
        assert!(
            transcribing
                .transition(StateAction::EngineGone)
                .unwrap()
                .is_transcribing_file()
        );
    }

    #[test]
    fn the_end_of_a_file_says_what_the_engine_holds() {
        for (engine, expected) in [
            (EngineAfterFile::Loaded, "ready"),
            (EngineAfterFile::Loading, "loading"),
            (EngineAfterFile::Unloaded, "downloaded"),
        ] {
            let ended = AppStateMachine::TranscribingFile {
                profile: test_profile(),
            }
            .transition(StateAction::EndFile { engine })
            .unwrap();
            assert_eq!(ended.variant_name(), expected);
            assert_eq!(ended.active_profile(), Some(&test_profile()));
        }
        for state in every_state() {
            let name = state.variant_name();
            let ended = state.transition(StateAction::EndFile {
                engine: EngineAfterFile::Loaded,
            });
            assert!(ended.is_err(), "{name}");
        }
    }

    #[test]
    fn a_file_given_up_gives_back_the_state_it_found() {
        let give_up = |machine: AppStateMachine| {
            machine.transition(StateAction::GiveUpFile {
                before: Box::new(AppStateMachine::Idle),
            })
        };
        let transcribing = AppStateMachine::TranscribingFile {
            profile: test_profile(),
        };
        assert_eq!(give_up(transcribing).unwrap().variant_name(), "idle");
        for state in every_state() {
            let name = state.variant_name();
            assert!(give_up(state).is_err(), "{name}");
        }
    }

    #[test]
    fn unloading_fail_is_recoverable_from_ready() {
        let profile = test_profile();
        let unloading = AppStateMachine::Ready {
            profile: profile.clone(),
        }
        .transition(StateAction::Unload {
            next_profile: Some(other_profile()),
        })
        .unwrap();
        assert!(matches!(unloading, AppStateMachine::Unloading { .. }));

        assert!(unloading.clone().transition(StateAction::Recover).is_err());
        assert!(
            unloading
                .clone()
                .transition(StateAction::StartLoad {
                    profile: other_profile(),
                })
                .is_err()
        );

        let failed = unloading
            .transition(StateAction::Fail {
                source: FailureSource::Model,
                message: "Recording session active".into(),
            })
            .unwrap();
        match &failed {
            AppStateMachine::Error {
                recovery: ErrorRecovery::RetryFromReady { profile: p },
                message,
                ..
            } => {
                assert_eq!(p.model_id, profile.model_id);
                assert_eq!(message, "Recording session active");
            }
            other => panic!("Expected Error RetryFromReady, got {other:?}"),
        }

        let recovered = failed.transition(StateAction::Recover).unwrap();
        match recovered {
            AppStateMachine::Ready { profile: p } => {
                assert_eq!(p.model_id, profile.model_id)
            }
            other => panic!("Expected Ready, got {other:?}"),
        }
    }

    #[test]
    fn unloading_without_next_fail_is_recoverable_from_ready() {
        let profile = test_profile();
        let unloading = AppStateMachine::Ready {
            profile: profile.clone(),
        }
        .transition(StateAction::Unload { next_profile: None })
        .unwrap();
        assert!(matches!(unloading, AppStateMachine::Unloading { .. }));

        let failed = unloading
            .transition(StateAction::Fail {
                source: FailureSource::Model,
                message: "Unload failed".into(),
            })
            .unwrap();

        match &failed {
            AppStateMachine::Error {
                recovery: ErrorRecovery::RetryFromReady { profile: p },
                ..
            } => assert_eq!(p.model_id, profile.model_id),
            other => panic!("Expected Error RetryFromReady, got {other:?}"),
        }

        let recovered = failed.transition(StateAction::Recover).unwrap();
        assert!(matches!(recovered, AppStateMachine::Ready { .. }));
    }

    // --- Error and recovery ---

    #[test]
    fn download_failure_and_recovery() {
        let state = AppStateMachine::Downloading {
            profile: test_profile(),
        };
        let state = state
            .transition(StateAction::Fail {
                source: FailureSource::Model,
                message: "network".into(),
            })
            .unwrap();
        assert!(matches!(state, AppStateMachine::Error { .. }));
        let state = state.transition(StateAction::Recover).unwrap();
        assert!(matches!(state, AppStateMachine::Idle));
    }

    #[test]
    fn load_failure_and_recovery() {
        let profile = test_profile();
        let state = AppStateMachine::Loading {
            profile: profile.clone(),
        };
        let state = state
            .transition(StateAction::Fail {
                source: FailureSource::Model,
                message: "oom".into(),
            })
            .unwrap();
        let state = state.transition(StateAction::Recover).unwrap();
        match state {
            AppStateMachine::Downloaded { profile: p } => {
                assert_eq!(p.model_id, profile.model_id)
            }
            other => panic!("Expected Downloaded, got {:?}", other),
        }
    }

    #[test]
    fn stopping_can_fail_without_wedging() {
        // The decoupled stop sits in Stopping during background finalize; an
        // abort that lands here must move to a recoverable Error, not stick.
        let state = AppStateMachine::Stopping {
            profile: test_profile(),
            was_recording: RecordingKind::Meeting {
                meeting_id: "m1".into(),
            },
        };
        let state = state
            .transition(StateAction::Fail {
                source: FailureSource::Model,
                message: "audio gone".into(),
            })
            .unwrap();
        assert!(matches!(state, AppStateMachine::Error { .. }));
        let state = state.transition(StateAction::Recover).unwrap();
        assert!(matches!(state, AppStateMachine::Ready { .. }));
    }

    #[test]
    fn ready_can_fail_and_tolerates_late_stop_complete() {
        let profile = test_profile();
        // A late abort after stop already finalized (machine back to Ready).
        let failed = AppStateMachine::Ready {
            profile: profile.clone(),
        }
        .transition(StateAction::Fail {
            source: FailureSource::Model,
            message: "late abort".into(),
        })
        .unwrap();
        assert!(matches!(failed, AppStateMachine::Error { .. }));

        // A duplicate/late StopComplete on Ready is a harmless no-op.
        let ready = AppStateMachine::Ready { profile }
            .transition(StateAction::StopComplete)
            .unwrap();
        assert!(matches!(ready, AppStateMachine::Ready { .. }));
    }

    #[test]
    fn recording_failure_and_recovery() {
        let profile = test_profile();
        let state = AppStateMachine::RecordingDictation {
            profile: profile.clone(),
            session_id: 1,
        };
        let state = state
            .transition(StateAction::Fail {
                source: FailureSource::Model,
                message: "audio error".into(),
            })
            .unwrap();
        let state = state.transition(StateAction::Recover).unwrap();
        assert!(matches!(state, AppStateMachine::Ready { .. }));
    }

    // --- Invalid transitions ---

    #[test]
    fn idle_cannot_start_load() {
        let state = AppStateMachine::Idle;
        assert!(
            state
                .transition(StateAction::StartLoad {
                    profile: test_profile(),
                })
                .is_err()
        );
    }

    #[test]
    fn idle_cannot_start_recording() {
        let state = AppStateMachine::Idle;
        assert!(
            state
                .transition(StateAction::StartDictation { session_id: 1 })
                .is_err()
        );
    }

    #[test]
    fn recording_cannot_start_another_recording() {
        let state = AppStateMachine::RecordingDictation {
            profile: test_profile(),
            session_id: 1,
        };
        assert!(
            state
                .transition(StateAction::StartMeeting {
                    session_id: 2,
                    meeting_id: "m".into()
                })
                .is_err()
        );
    }

    #[test]
    fn ready_cannot_stop_recording() {
        let state = AppStateMachine::Ready {
            profile: test_profile(),
        };
        assert!(state.transition(StateAction::StopRecording).is_err());
    }

    #[test]
    fn recording_cannot_unload() {
        let state = AppStateMachine::RecordingDictation {
            profile: test_profile(),
            session_id: 1,
        };
        assert!(
            state
                .transition(StateAction::Unload { next_profile: None })
                .is_err()
        );
    }

    // --- Helper methods ---

    #[test]
    fn is_model_ready_for_ready_and_recording_states() {
        assert!(!AppStateMachine::Idle.is_model_ready());
        assert!(
            !AppStateMachine::Downloaded {
                profile: test_profile()
            }
            .is_model_ready()
        );
        assert!(
            AppStateMachine::Ready {
                profile: test_profile()
            }
            .is_model_ready()
        );
        assert!(
            AppStateMachine::RecordingDictation {
                profile: test_profile(),
                session_id: 1
            }
            .is_model_ready()
        );
    }

    #[test]
    fn active_profile_returns_none_for_idle_and_error() {
        assert!(AppStateMachine::Idle.active_profile().is_none());
        assert!(
            AppStateMachine::Error {
                source: FailureSource::Model,
                message: "x".into(),
                recovery: ErrorRecovery::RetryFromIdle
            }
            .active_profile()
            .is_none()
        );
    }

    #[test]
    fn active_profile_returns_some_for_all_other_states() {
        let p = test_profile();
        assert!(
            AppStateMachine::Ready { profile: p.clone() }
                .active_profile()
                .is_some()
        );
        assert!(
            AppStateMachine::RecordingDictation {
                profile: p,
                session_id: 1
            }
            .active_profile()
            .is_some()
        );
    }

    #[test]
    fn runtime_phase_mapping() {
        use crate::engine::TranscriptionRuntimePhase;
        assert_eq!(
            AppStateMachine::Idle.runtime_phase(&test_profile(), false),
            TranscriptionRuntimePhase::DownloadRequired
        );
        assert_eq!(
            AppStateMachine::Downloaded {
                profile: test_profile()
            }
            .runtime_phase(&test_profile(), true),
            TranscriptionRuntimePhase::LoadRequired
        );
        assert_eq!(
            AppStateMachine::Ready {
                profile: test_profile()
            }
            .runtime_phase(&test_profile(), true),
            TranscriptionRuntimePhase::Ready
        );
    }

    #[test]
    fn cold_boot_with_downloaded_configured_model_requires_load_not_download() {
        assert_eq!(
            AppStateMachine::Idle.runtime_phase(&other_profile(), true),
            crate::engine::TranscriptionRuntimePhase::LoadRequired
        );
    }

    #[test]
    fn runtime_phase_preserves_transitions_errors_and_selected_profile() {
        use crate::engine::TranscriptionRuntimePhase as Phase;
        let profile = test_profile();
        let cases = [
            (
                AppStateMachine::Downloading {
                    profile: profile.clone(),
                },
                Phase::Downloading,
            ),
            (
                AppStateMachine::Loading {
                    profile: profile.clone(),
                },
                Phase::Loading,
            ),
            (
                AppStateMachine::Unloading {
                    profile: profile.clone(),
                    next_profile: None,
                },
                Phase::Unloading,
            ),
            (
                AppStateMachine::Error {
                    source: FailureSource::Model,
                    message: "load failed".into(),
                    recovery: ErrorRecovery::RetryFromDownloaded {
                        profile: profile.clone(),
                    },
                },
                Phase::Failed,
            ),
        ];
        for (machine, expected) in cases {
            assert_eq!(machine.runtime_phase(&profile, true), expected);
            assert_eq!(machine.runtime_phase(&profile, false), expected);
        }
        let loaded_other = AppStateMachine::Ready {
            profile: other_profile(),
        };
        assert_eq!(
            loaded_other.runtime_phase(&profile, true),
            Phase::LoadRequired
        );
        assert_eq!(
            loaded_other.runtime_phase(&profile, false),
            Phase::DownloadRequired
        );
    }

    #[test]
    fn idempotent_download_when_already_downloaded() {
        let profile = test_profile();
        let state = AppStateMachine::Downloaded {
            profile: profile.clone(),
        };
        let result = state.transition(StateAction::StartDownload {
            profile: profile.clone(),
        });
        assert!(result.is_ok());
        assert!(matches!(
            result.unwrap(),
            AppStateMachine::Downloaded { .. }
        ));
    }

    #[test]
    fn download_different_profile_from_downloaded() {
        let state = AppStateMachine::Downloaded {
            profile: test_profile(),
        };
        let next = other_profile();
        let result = state.transition(StateAction::StartDownload {
            profile: next.clone(),
        });
        assert!(result.is_ok());
        match result.unwrap() {
            AppStateMachine::Downloading { profile } => {
                assert_eq!(profile.model_id, next.model_id)
            }
            other => panic!("Expected Downloading, got {:?}", other),
        }
    }

    #[test]
    fn error_recovery_then_download_and_load() {
        // Simulates the fix: recover from error, then re-download + load
        let profile = test_profile();
        let state = AppStateMachine::Error {
            source: FailureSource::Model,
            message: "previous failure".into(),
            recovery: ErrorRecovery::RetryFromIdle,
        };
        let state = state.transition(StateAction::Recover).unwrap();
        assert!(matches!(state, AppStateMachine::Idle));

        let state = state
            .transition(StateAction::StartDownload {
                profile: profile.clone(),
            })
            .unwrap();
        let state = state.transition(StateAction::DownloadComplete).unwrap();
        let state = state
            .transition(StateAction::StartLoad {
                profile: profile.clone(),
            })
            .unwrap();
        let state = state.transition(StateAction::LoadComplete).unwrap();
        assert!(matches!(state, AppStateMachine::Ready { .. }));
    }

    #[test]
    fn error_cannot_start_load_directly() {
        let state = AppStateMachine::Error {
            source: FailureSource::Model,
            message: "oops".into(),
            recovery: ErrorRecovery::RetryFromIdle,
        };
        assert!(
            state
                .transition(StateAction::StartLoad {
                    profile: test_profile(),
                })
                .is_err()
        );
    }
}
