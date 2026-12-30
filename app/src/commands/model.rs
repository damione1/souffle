use std::sync::{Arc, Mutex};

use tracing::{info, warn};

use crate::progress::ProgressChannel;

use crate::engine::{
    TranscriptionCatalog, TranscriptionProfile, TranscriptionProfileSelection,
    TranscriptionRuntimePhase, TranscriptionRuntimeStatus, resolve_transcription_selection,
    transcription_engine_catalog,
};
use crate::models;
use crate::settings::AppSettings;
use crate::state::AppState;
use crate::state_machine::{AppStateMachine, ErrorRecovery, StateAction};

/// Drop the loaded engine so the machine can leave Ready. On actor error,
/// Fail out of Unloading — never leave that corridor without UnloadComplete.
fn unload_loaded_model(
    state: &AppState,
    next_profile: Option<TranscriptionProfile>,
) -> Result<(), String> {
    state.apply_transition(StateAction::Unload { next_profile })?;
    finish_unload(state)
}

/// Second half of an unload whose `Unload` transition is already applied.
fn finish_unload(state: &AppState) -> Result<(), String> {
    if let Err(e) = state.engine_actor.unload_model() {
        state.apply_transition(StateAction::Fail {
            source: crate::state_machine::FailureSource::Model,
            message: e.clone(),
        })?;
        return Err(e);
    }
    state.apply_transition(StateAction::UnloadComplete)?;
    Ok(())
}

/// Build the transcription catalogue from an already-observed Settings
/// snapshot. UI clients that obtained Settings through their worker actor can
/// use this without performing a second database read on the event thread.
pub fn transcription_catalog_from_settings(
    settings: &AppSettings,
) -> Result<TranscriptionCatalog, String> {
    Ok(TranscriptionCatalog {
        engines: transcription_engine_catalog(),
        selected_engine_id: settings.transcription_engine_id.clone(),
        selected_model_id: settings.transcription_model_id.clone(),
        selected_backend_id: settings.transcription_backend_id.clone(),
    })
}

/// Catalog of supported transcription engines and models.
pub fn get_transcription_catalog(state: Arc<AppState>) -> Result<TranscriptionCatalog, String> {
    let settings = AppSettings::load(&state.db)?;
    transcription_catalog_from_settings(&settings)
}

/// Check whether the selected transcription model is downloaded and loaded.
pub fn get_model_status(
    state: Arc<AppState>,
    selection: TranscriptionProfileSelection,
) -> Result<TranscriptionRuntimeStatus, String> {
    let profile = resolve_transcription_selection(&selection)?;
    let model_dir = match models::model_location(&profile)? {
        crate::engine::ModelLocation::Files(path) => Some(path.display().to_string()),
        crate::engine::ModelLocation::SystemSpeech { .. } => None,
    };

    // Derive phase from the state machine
    let machine = state.current_machine_state()?;
    let mut phase = machine.runtime_phase(&profile, models::model_exists(&profile));
    // A file holds the state from before the load of its model.
    if phase == TranscriptionRuntimePhase::Ready
        && machine.is_transcribing_file()
        && state.engine_actor.loaded_engine_info().is_none()
    {
        phase = TranscriptionRuntimePhase::Loading;
    }

    Ok(TranscriptionRuntimeStatus {
        profile: profile.clone(),
        phase,
        model_dir,
    })
}

/// Return the current state machine state.
pub fn get_machine_state(state: Arc<AppState>) -> Result<AppStateMachine, String> {
    state.current_machine_state()
}

/// Recover from an error state.
pub fn recover_state(state: Arc<AppState>) -> Result<AppStateMachine, String> {
    state.apply_transition(StateAction::Recover)
}

/// Last progress report of the current download thread. The Channel a
/// download streams to dies with the webview that opened it, so a reload
/// mid-download would otherwise show a gauge stuck at zero (SOU-073).
/// Reset when a download starts, so an earlier download's `Complete` can
/// never be read as the new one's.
static LAST_DOWNLOAD_PROGRESS: Mutex<Option<models::DownloadProgress>> = Mutex::new(None);

fn record_download_progress(progress: Option<&models::DownloadProgress>) {
    if let Ok(mut guard) = LAST_DOWNLOAD_PROGRESS.lock() {
        *guard = progress.cloned();
    }
}

/// Snapshot of the in-flight model download, for a webview that reloaded
/// while the machine was `Downloading` and lost its progress Channel.
/// `None` until the first download of the process starts.
pub fn get_download_progress() -> Option<models::DownloadProgress> {
    LAST_DOWNLOAD_PROGRESS
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
}

/// Whether a progress report from `models::download_model` reaches the
/// channel. Its per-file `Complete` for the last file already covers every
/// file, yet it is sent before this command applies `DownloadComplete`: a UI
/// treating it as "done" would start loading against a machine still in
/// Downloading, then ignore the terminal event sent right after (SOU-297).
/// The only globally complete report a channel sees is that terminal one.
fn relay_inner_progress(progress: &models::DownloadProgress) -> bool {
    !progress.is_globally_complete()
}

/// Download the selected transcription model.
/// Progress is streamed back via the Channel API.
pub fn download_model(
    state: Arc<AppState>,
    selection: TranscriptionProfileSelection,
    channel: ProgressChannel<models::DownloadProgress>,
) -> Result<(), String> {
    let profile = resolve_transcription_selection(&selection)?;

    // Auto-recover from a previous failure so picking another model works
    // without restarting the app (mirrors `load_model`). Must run before
    // the existing-model fast path, otherwise Error + files on disk
    // reports Complete while the machine stays wedged.
    let machine = state.current_machine_state()?;
    if matches!(machine, AppStateMachine::Error { .. }) {
        state.apply_transition(StateAction::Recover)?;
    }

    if models::model_exists(&profile) {
        // Ensure machine reflects downloaded state
        let machine = state.current_machine_state()?;
        if matches!(machine, AppStateMachine::Idle) {
            let _ = state.apply_transition(StateAction::StartDownload {
                profile: profile.clone(),
            });
            let _ = state.apply_transition(StateAction::DownloadComplete);
        }

        channel.send(models::DownloadProgress {
            file: "all".into(),
            downloaded_bytes: 0,
            total_bytes: None,
            completed_files: 1,
            total_files: 1,
            status: models::DownloadStatus::Complete,
        });
        return Ok(());
    }

    let machine = state.current_machine_state()?;
    super::refuse_during_file(&machine)?;
    if machine.is_recording() {
        return Err("Cannot switch models while recording".into());
    }

    // Switching to a different, not-yet-downloaded model while one is loaded:
    // drop the current engine first so the state machine can move out of
    // Ready (it tracks a single profile through download → load → ready).
    let machine = state.current_machine_state()?;
    if machine.is_model_ready() && machine.active_profile() != Some(&profile) {
        unload_loaded_model(&state, None)?;
        // Machine is now Downloaded { current } — different from `profile`.
    }

    // Transition to Downloading
    state.apply_transition(StateAction::StartDownload {
        profile: profile.clone(),
    })?;
    record_download_progress(None);

    // Clone what we need for the thread
    let channel_clone = channel.clone();
    let state_for_thread = Arc::clone(&state);

    std::thread::Builder::new()
        .name("model-download".into())
        .spawn(move || {
            let result = models::download_model(&profile, |progress| {
                if !relay_inner_progress(&progress) {
                    return;
                }
                record_download_progress(Some(&progress));
                channel_clone.send(progress);
            });

            let apply = |action: StateAction| {
                let _ = state_for_thread.apply_transition(action);
            };

            match result {
                Ok(()) => {
                    apply(StateAction::DownloadComplete);
                    let progress = models::DownloadProgress {
                        file: "all".into(),
                        downloaded_bytes: 0,
                        total_bytes: None,
                        completed_files: 1,
                        total_files: 1,
                        status: models::DownloadStatus::Complete,
                    };
                    record_download_progress(Some(&progress));
                    channel_clone.send(progress);
                }
                Err(e) => {
                    apply(StateAction::Fail {
                        source: crate::state_machine::FailureSource::Model,
                        message: e.clone(),
                    });
                    let progress = models::DownloadProgress {
                        file: "error".into(),
                        downloaded_bytes: 0,
                        total_bytes: None,
                        completed_files: 0,
                        total_files: 1,
                        status: models::DownloadStatus::Error(e),
                    };
                    record_download_progress(Some(&progress));
                    channel_clone.send(progress);
                }
            }
        })
        .map_err(|e| format!("Failed to spawn download thread: {e}"))?;

    Ok(())
}

/// Load the model into memory (GPU/CPU). Must be called after download.
/// The engine actor creates the engine, swaps out any previous one, and
/// loads the weights — all on its own thread.
pub fn load_model(
    state: Arc<AppState>,
    selection: TranscriptionProfileSelection,
) -> Result<(), String> {
    let profile = resolve_transcription_selection(&selection)?;
    let model_dir = models::model_location(&profile)?;
    if !models::model_exists(&profile) {
        return Err("Model not downloaded yet".into());
    }

    let machine = state.current_machine_state()?;
    super::refuse_during_file(&machine)?;
    if machine.is_recording() {
        return Err("Cannot load the model while recording".into());
    }

    // Auto-recover from Error state so "Load model" works after a failure
    if matches!(machine, AppStateMachine::Error { .. }) {
        state.apply_transition(StateAction::Recover)?;
    }

    let machine = state.current_machine_state()?;

    // Check if already loaded with this profile
    if machine.is_model_ready() && machine.active_profile() == Some(&profile) {
        info!("Model already loaded, reusing existing engine");
        return Ok(());
    }

    // If model is ready with a different profile, unload first
    if machine.is_model_ready() && machine.active_profile() != Some(&profile) {
        unload_loaded_model(&state, Some(profile.clone()))?;
        // Machine is now in Loading { next_profile }
    } else {
        // Ensure machine is in Downloaded state before loading
        let machine = state.current_machine_state()?;
        if matches!(machine, AppStateMachine::Idle) {
            // Model exists on disk but machine doesn't know — fix up
            state.apply_transition(StateAction::StartDownload {
                profile: profile.clone(),
            })?;
            state.apply_transition(StateAction::DownloadComplete)?;
        }

        state.apply_transition(StateAction::StartLoad {
            profile: profile.clone(),
        })?;
    }

    info!(location = ?model_dir, "Loading model");
    if let Err(e) = state.engine_actor.load_model(profile, model_dir) {
        state.apply_transition(StateAction::Fail {
            source: crate::state_machine::FailureSource::Model,
            message: e.clone(),
        })?;
        return Err(e);
    }

    state.apply_transition(StateAction::LoadComplete)?;

    info!("Model loaded, engine ready");
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelDeletionError {
    ManagedAsset,
    TransitionBusy,
    ActiveModel,
    OperationFailed { message: String },
}

impl std::fmt::Display for ModelDeletionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ManagedAsset => formatter.write_str("Apple Speech assets are managed by macOS and cannot be deleted by Soufflé."),
            Self::TransitionBusy => formatter.write_str("Cannot delete a model while it is downloading, loading, unloading, or recovering from a failed unload."),
            Self::ActiveModel => formatter.write_str("Cannot delete a model while it is recording or a recording is starting."),
            Self::OperationFailed { message } => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ModelDeletionError {}

impl From<String> for ModelDeletionError {
    fn from(message: String) -> Self {
        Self::OperationFailed { message }
    }
}

/// Delete a downloaded model from disk. A model that is loaded and idle is
/// unloaded first. Blocks on the engine actor: call it off the UI thread.
pub fn delete_model(
    state: Arc<AppState>,
    selection: TranscriptionProfileSelection,
) -> Result<(), ModelDeletionError> {
    let profile = resolve_transcription_selection(&selection)?;

    if !models::can_delete_model_files(&profile) {
        return Err(ModelDeletionError::ManagedAsset);
    }

    delete_model_in(&state, &profile, &models::model_dir(&profile))
}

fn delete_model_in(
    state: &AppState,
    profile: &TranscriptionProfile,
    model_dir: &std::path::Path,
) -> Result<(), ModelDeletionError> {
    let machine = state.current_machine_state()?;
    validate_model_deletion(&machine, profile)?;
    if is_loaded_idle(&machine, profile) {
        unload_for_deletion(state)?;
    }

    // The unload ran without the machine lock, so anything may have moved
    // since: check again under the lock that also covers the removal.
    state.apply_guarded_transition(|machine| {
        validate_file_removal(machine, profile)?;
        models::download::delete_model_files(model_dir)?;
        Ok::<_, ModelDeletionError>(StateAction::ModelDeleted {
            profile: profile.clone(),
        })
    })?;

    info!(
        engine = %profile.engine_id,
        model = %profile.model_id,
        "Model files deleted"
    );

    Ok(())
}

fn is_loaded_idle(machine: &AppStateMachine, profile: &TranscriptionProfile) -> bool {
    matches!(machine, AppStateMachine::Ready { profile: loaded } if loaded == profile)
}

/// Unload the idle model so its files can go. The `Unload` transition is
/// taken inside the capture start boundary: a recording that is starting
/// wins, and none can start once the machine has left Ready. No window work
/// is allowed inside the boundary, so the sync follows it.
fn unload_for_deletion(state: &AppState) -> Result<(), ModelDeletionError> {
    use super::settings_guard::{SettingsCaptureError, with_capture_idle};
    let unloading = with_capture_idle(&state.capture_start, &state.machine, || {
        state.transition_unsynced(|_| Ok(StateAction::Unload { next_profile: None }))
    });
    match unloading {
        Ok(unloading) => {
            state.sync_transition(&unloading);
            Ok(finish_unload(state)?)
        }
        Err(SettingsCaptureError::CaptureBusy) => Err(ModelDeletionError::ActiveModel),
        Err(SettingsCaptureError::RuntimeBusy) => Err(ModelDeletionError::TransitionBusy),
        // The machine left Ready on its own (the idle timer unloads too).
        // The check made under the lock decides what that means.
        Err(SettingsCaptureError::OperationFailed { message }) => {
            warn!("Model deletion: unload skipped: {message}");
            Ok(())
        }
    }
}

/// Settings checks the same permission before invoking the destructive command.
pub fn can_delete_model(
    state: &AppState,
    selection: &TranscriptionProfileSelection,
) -> Result<(), ModelDeletionError> {
    let profile = resolve_transcription_selection(selection)?;
    if !models::can_delete_model_files(&profile) {
        return Err(ModelDeletionError::ManagedAsset);
    }
    // The machine alone is still Ready while a recording starts.
    if state.capture_start.start_in_flight_or_locked() {
        return Err(ModelDeletionError::ActiveModel);
    }
    let machine = match state.machine.try_lock() {
        Ok(machine) => machine,
        Err(std::sync::TryLockError::WouldBlock) => return Err(ModelDeletionError::TransitionBusy),
        Err(std::sync::TryLockError::Poisoned(error)) => {
            return Err(ModelDeletionError::OperationFailed {
                message: format!("Lock poisoned: {error}"),
            });
        }
    };
    validate_model_deletion(&machine, &profile)
}

/// Whether deletion may be requested. A loaded model that is idle may: the
/// command unloads it first.
fn validate_model_deletion(
    machine: &AppStateMachine,
    profile: &TranscriptionProfile,
) -> Result<(), ModelDeletionError> {
    if model_delete_blocked_by_transition(machine) {
        return Err(ModelDeletionError::TransitionBusy);
    }
    if machine.holds_engine() && machine.active_profile() == Some(profile) {
        return Err(ModelDeletionError::ActiveModel);
    }

    Ok(())
}

/// Whether the files may be removed right now: never while the model is loaded.
fn validate_file_removal(
    machine: &AppStateMachine,
    profile: &TranscriptionProfile,
) -> Result<(), ModelDeletionError> {
    if model_delete_blocked_by_transition(machine) {
        return Err(ModelDeletionError::TransitionBusy);
    }
    let in_use = machine.is_model_ready() || machine.is_transcribing_file();
    if in_use && machine.active_profile() == Some(profile) {
        return Err(ModelDeletionError::ActiveModel);
    }

    Ok(())
}

/// Downloading/loading/unloading all hold model files; Unloading and
/// RetryFromReady are not `is_model_ready`, so they must be listed here or
/// delete can race teardown (or delete files still held after a failed unload).
fn model_delete_blocked_by_transition(machine: &AppStateMachine) -> bool {
    match machine {
        AppStateMachine::Downloading { .. }
        | AppStateMachine::Loading { .. }
        | AppStateMachine::Unloading { .. }
        | AppStateMachine::Error {
            recovery: ErrorRecovery::RetryFromReady { .. },
            ..
        } => true,
        AppStateMachine::Idle
        | AppStateMachine::Downloaded { .. }
        | AppStateMachine::Ready { .. }
        | AppStateMachine::RecordingDictation { .. }
        | AppStateMachine::RecordingMeeting { .. }
        | AppStateMachine::Stopping { .. }
        | AppStateMachine::TranscribingFile { .. }
        | AppStateMachine::Error {
            recovery: ErrorRecovery::RetryFromIdle | ErrorRecovery::RetryFromDownloaded { .. },
            ..
        } => false,
    }
}

/// Debug: feed the debug WAV through the engine to test model in isolation.
pub fn test_transcribe_wav(state: Arc<AppState>) -> Result<String, String> {
    use crate::constants::{SAMPLE_RATE_F64, SILENCE_SUFFIX_SAMPLES};

    let wav_path = crate::debug::engine_input_capture_path();

    if !wav_path.exists() {
        return Err("No debug WAV found. Record something first.".into());
    }

    let mut reader = hound::WavReader::open(&wav_path).map_err(|e| format!("WAV read: {e}"))?;
    let pcm: Vec<f32> = reader.samples::<f32>().filter_map(|s| s.ok()).collect();
    info!(
        samples = pcm.len(),
        duration_s = format_args!("{:.1}", pcm.len() as f64 / SAMPLE_RATE_F64),
        "Test WAV loaded"
    );

    // Add silence suffix for flush
    let mut audio = pcm;
    audio.resize(audio.len() + SILENCE_SUFFIX_SAMPLES, 0.0);

    let result = state.engine_actor.debug_transcribe(audio)?;

    let text: String = result
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    info!(
        segments = result.len(),
        chars = text.len(),
        "Test transcription result"
    );
    if crate::debug::transcription_debug_enabled() {
        info!(target: crate::logging::TRANSCRIPT_TARGET, text = %text, "Test transcription result");
    }

    if text.is_empty() {
        Ok("No words detected (model produced 0 segments)".into())
    } else {
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> TranscriptionProfile {
        TranscriptionProfile::default()
    }

    #[test]
    fn catalogue_uses_the_already_observed_settings_selection() {
        let settings = AppSettings::default();

        let catalog = transcription_catalog_from_settings(&settings).expect("valid defaults");

        assert_eq!(catalog.selected_engine_id, settings.transcription_engine_id);
        assert_eq!(catalog.selected_model_id, settings.transcription_model_id);
        assert_eq!(
            catalog.selected_backend_id,
            settings.transcription_backend_id
        );
    }

    fn progress(completed_files: u32, status: models::DownloadStatus) -> models::DownloadProgress {
        models::DownloadProgress {
            file: "tokenizer_en_fr_audio_8000.model".into(),
            downloaded_bytes: 0,
            total_bytes: None,
            completed_files,
            total_files: 4,
            status,
        }
    }

    // SOU-297: the last file's own `Complete` (4/4) reads as "download done"
    // while the machine is still Downloading. Relaying it let the onboarding
    // wizard consume its one load attempt against Downloading, then ignore
    // the real terminal event.
    #[test]
    fn last_file_complete_is_not_relayed_before_download_complete() {
        assert!(!relay_inner_progress(&progress(
            4,
            models::DownloadStatus::Complete
        )));
    }

    #[test]
    fn intermediate_progress_is_still_relayed() {
        use models::DownloadStatus::{Complete, Downloading, Error, Starting};
        assert!(relay_inner_progress(&progress(3, Complete)));
        assert!(relay_inner_progress(&progress(3, Downloading)));
        assert!(relay_inner_progress(&progress(1, Starting)));
        assert!(relay_inner_progress(&progress(3, Error("x".into()))));
    }

    #[test]
    fn delete_is_blocked_while_unloading() {
        let unloading = AppStateMachine::Unloading {
            profile: profile(),
            next_profile: None,
        };
        assert!(model_delete_blocked_by_transition(&unloading));
        assert!(!unloading.is_model_ready());
    }

    #[test]
    fn deletion_may_be_requested_for_a_loaded_idle_model_but_files_go_only_once_unloaded() {
        let active = profile();
        let other = TranscriptionProfile {
            model_id: "different-fixture-model".into(),
            ..active.clone()
        };
        let ready = AppStateMachine::Ready {
            profile: active.clone(),
        };
        assert_eq!(validate_model_deletion(&ready, &active), Ok(()));
        assert_eq!(
            validate_file_removal(&ready, &active),
            Err(ModelDeletionError::ActiveModel)
        );
        assert_eq!(validate_file_removal(&ready, &other), Ok(()));
        for machine in [
            AppStateMachine::RecordingDictation {
                profile: active.clone(),
                session_id: 1,
            },
            AppStateMachine::RecordingMeeting {
                profile: active.clone(),
                session_id: 1,
                meeting_id: "fixture".into(),
            },
            AppStateMachine::Stopping {
                profile: active.clone(),
                was_recording: crate::state_machine::RecordingKind::Dictation,
            },
        ] {
            for validate in [validate_model_deletion, validate_file_removal] {
                assert_eq!(
                    validate(&machine, &active),
                    Err(ModelDeletionError::ActiveModel)
                );
                assert_eq!(validate(&machine, &other), Ok(()));
            }
        }
        for machine in [
            AppStateMachine::Downloading {
                profile: active.clone(),
            },
            AppStateMachine::Loading {
                profile: active.clone(),
            },
            AppStateMachine::Unloading {
                profile: active.clone(),
                next_profile: None,
            },
        ] {
            for validate in [validate_model_deletion, validate_file_removal] {
                for target in [&active, &other] {
                    assert_eq!(
                        validate(&machine, target),
                        Err(ModelDeletionError::TransitionBusy)
                    );
                }
            }
        }
        for machine in [
            AppStateMachine::Idle,
            AppStateMachine::Downloaded {
                profile: active.clone(),
            },
        ] {
            assert_eq!(validate_model_deletion(&machine, &active), Ok(()));
            assert_eq!(validate_file_removal(&machine, &active), Ok(()));
        }
    }

    /// An isolated state plus a stand-in model directory. Deletion tests go
    /// through `delete_model_in` with this directory only: `delete_model`
    /// resolves the real model directory and must never run in a test.
    fn deletion_fixture(machine: AppStateMachine) -> (Arc<AppState>, tempfile::TempDir) {
        let (db, dir) = crate::test_helpers::fixtures::test_db();
        let (_audio, rx) = crossbeam_channel::unbounded();
        let actor = crate::pipeline::EngineActorHandle::spawn(
            rx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(|_| Err("No engine in the deletion fixture".into())),
        )
        .unwrap();
        let (tx, _commands) = crossbeam_channel::unbounded();
        let state = AppState::new(
            tx,
            Arc::new(actor),
            Arc::new(db),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        );
        *state.machine.lock().unwrap() = machine;
        let model_dir = dir.path().join("fixture-model");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("weights.bin"), b"fixture").unwrap();
        (Arc::new(state), dir)
    }

    fn fixture_model_dir(dir: &tempfile::TempDir) -> std::path::PathBuf {
        dir.path().join("fixture-model")
    }

    #[test]
    fn deleting_a_loaded_idle_model_unloads_it_first() {
        let (state, dir) = deletion_fixture(AppStateMachine::Ready { profile: profile() });
        let model_dir = fixture_model_dir(&dir);

        assert_eq!(delete_model_in(&state, &profile(), &model_dir), Ok(()));

        assert!(!model_dir.exists());
        assert!(matches!(
            state.current_machine_state().unwrap(),
            AppStateMachine::Idle
        ));
    }

    #[test]
    fn a_deleted_model_can_be_downloaded_again() {
        let (state, dir) = deletion_fixture(AppStateMachine::Downloaded { profile: profile() });
        let model_dir = fixture_model_dir(&dir);

        assert_eq!(delete_model_in(&state, &profile(), &model_dir), Ok(()));

        assert!(!model_dir.exists());
        let restarted = state
            .apply_transition(StateAction::StartDownload { profile: profile() })
            .unwrap();
        assert!(matches!(restarted, AppStateMachine::Downloading { .. }));
    }

    #[test]
    fn deletion_leaves_the_files_of_a_recording_or_starting_model_alone() {
        let (state, dir) = deletion_fixture(AppStateMachine::RecordingDictation {
            profile: profile(),
            session_id: 1,
        });
        let model_dir = fixture_model_dir(&dir);
        assert_eq!(
            delete_model_in(&state, &profile(), &model_dir),
            Err(ModelDeletionError::ActiveModel)
        );
        assert!(model_dir.join("weights.bin").exists());
        assert!(state.current_machine_state().unwrap().is_recording());

        let (state, dir) = deletion_fixture(AppStateMachine::Ready { profile: profile() });
        let model_dir = fixture_model_dir(&dir);
        state.capture_start.begin(1);
        assert_eq!(
            delete_model_in(&state, &profile(), &model_dir),
            Err(ModelDeletionError::ActiveModel)
        );
        assert!(model_dir.join("weights.bin").exists());
        assert!(matches!(
            state.current_machine_state().unwrap(),
            AppStateMachine::Ready { .. }
        ));
    }

    #[test]
    fn deleting_another_model_keeps_the_loaded_one() {
        let (state, dir) = deletion_fixture(AppStateMachine::Ready { profile: profile() });
        let model_dir = fixture_model_dir(&dir);
        let other = TranscriptionProfile {
            model_id: "different-fixture-model".into(),
            ..profile()
        };

        assert_eq!(delete_model_in(&state, &other, &model_dir), Ok(()));

        assert!(!model_dir.exists());
        assert!(matches!(
            state.current_machine_state().unwrap(),
            AppStateMachine::Ready { .. }
        ));
    }

    #[test]
    fn delete_is_blocked_while_downloading_or_loading() {
        assert!(model_delete_blocked_by_transition(
            &AppStateMachine::Downloading { profile: profile() }
        ));
        assert!(model_delete_blocked_by_transition(
            &AppStateMachine::Loading { profile: profile() }
        ));
        assert!(!model_delete_blocked_by_transition(&AppStateMachine::Idle));
        assert!(!model_delete_blocked_by_transition(
            &AppStateMachine::Ready { profile: profile() }
        ));
    }

    #[test]
    fn delete_is_blocked_while_retry_from_ready() {
        let failed = AppStateMachine::Error {
            source: crate::state_machine::FailureSource::Model,
            message: "Recording session active".into(),
            recovery: ErrorRecovery::RetryFromReady { profile: profile() },
        };
        assert!(model_delete_blocked_by_transition(&failed));
        assert!(!failed.is_model_ready());
        assert!(!model_delete_blocked_by_transition(
            &AppStateMachine::Error {
                source: crate::state_machine::FailureSource::Model,
                message: "download failed".into(),
                recovery: ErrorRecovery::RetryFromIdle,
            }
        ));
    }
}
