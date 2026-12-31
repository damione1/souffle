//! Download and install in-app updates via `native::updater` (SOU-191).
//!
//! Detection stays in [`crate::update_check`]: this module only executes.
//! Progress and ready bytes live here so a UI reload cannot lose them.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::app_events::UpdatePhase;
use crate::lock_ext::MutexExt;
use crate::native::updater::ReadyUpdate;
use crate::state::AppState;
use crate::state_machine::AppStateMachine;

/// Why "Install and restart" must stay disabled / refuse before any side effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallBlockReason {
    RuntimeBusy,
    Starting,
    RecordingDictation,
    RecordingMeeting,
    TranscribingFile,
    Stopping,
    Downloading,
    Loading,
    Unloading,
}

impl InstallBlockReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RuntimeBusy => "runtime_busy",
            Self::Starting => "starting",
            Self::RecordingDictation => "recording_dictation",
            Self::RecordingMeeting => "recording_meeting",
            Self::TranscribingFile => "transcribing_file",
            Self::Stopping => "stopping",
            Self::Downloading => "downloading",
            Self::Loading => "loading",
            Self::Unloading => "unloading",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateDownloadStatus {
    pub phase: UpdatePhase,
    pub version: Option<String>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub error: Option<String>,
    /// Offer the GitHub release-page fallback when true.
    pub manual_fallback: bool,
}

struct DownloadState {
    phase: UpdatePhase,
    version: Option<String>,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    error: Option<String>,
    manual_fallback: bool,
    ready: Option<ReadyUpdate>,
}

impl Default for DownloadState {
    fn default() -> Self {
        Self {
            phase: UpdatePhase::Idle,
            version: None,
            downloaded_bytes: 0,
            total_bytes: None,
            error: None,
            manual_fallback: false,
            ready: None,
        }
    }
}

impl DownloadState {
    fn status(&self) -> UpdateDownloadStatus {
        UpdateDownloadStatus {
            phase: self.phase,
            version: self.version.clone(),
            downloaded_bytes: self.downloaded_bytes,
            total_bytes: self.total_bytes,
            error: self.error.clone(),
            manual_fallback: self.manual_fallback,
        }
    }
}

static DOWNLOAD: Mutex<DownloadState> = Mutex::new(DownloadState {
    phase: UpdatePhase::Idle,
    version: None,
    downloaded_bytes: 0,
    total_bytes: None,
    error: None,
    manual_fallback: false,
    ready: None,
});

static CANCEL_DOWNLOAD: AtomicBool = AtomicBool::new(false);
/// Bumped on each new download attempt and on cancel so a stale callback/result
/// cannot mutate the shared state of a later attempt.
static DOWNLOAD_ATTEMPT: AtomicU64 = AtomicU64::new(0);

/// Map a machine state to an install block, if any.
pub fn install_blocked_reason(machine: &AppStateMachine) -> Option<InstallBlockReason> {
    match machine {
        AppStateMachine::RecordingDictation { .. } => Some(InstallBlockReason::RecordingDictation),
        AppStateMachine::RecordingMeeting { .. } => Some(InstallBlockReason::RecordingMeeting),
        AppStateMachine::TranscribingFile { .. } => Some(InstallBlockReason::TranscribingFile),
        AppStateMachine::Stopping { .. } => Some(InstallBlockReason::Stopping),
        AppStateMachine::Downloading { .. } => Some(InstallBlockReason::Downloading),
        AppStateMachine::Loading { .. } => Some(InstallBlockReason::Loading),
        AppStateMachine::Unloading { .. } => Some(InstallBlockReason::Unloading),
        AppStateMachine::Idle
        | AppStateMachine::Downloaded { .. }
        | AppStateMachine::Ready { .. }
        | AppStateMachine::Error { .. } => None,
    }
}

fn with_state<R>(f: impl FnOnce(&mut DownloadState) -> R) -> Result<R, String> {
    let mut guard = DOWNLOAD
        .lock()
        .map_err(|_| "Update download state lock poisoned".to_string())?;
    Ok(f(&mut guard))
}

/// Whether a new download may start from `phase`. An in-flight download or a
/// verified package waiting to be installed is reused, never restarted; a
/// failure (download or install) can always be retried.
fn download_can_start(phase: UpdatePhase) -> bool {
    match phase {
        UpdatePhase::Idle | UpdatePhase::Failed => true,
        UpdatePhase::Downloading | UpdatePhase::Ready => false,
    }
}

fn attempt_is_current(attempt: u64) -> bool {
    DOWNLOAD_ATTEMPT.load(Ordering::SeqCst) == attempt
}

/// Snapshot of the in-flight / ready update download. Source of truth for the UI.
pub fn get_update_download_status() -> Result<UpdateDownloadStatus, String> {
    with_state(|s| s.status())
}

/// Why install is currently refused, if it is. Pure read — no side effects.
pub fn get_update_install_block(
    state: Arc<AppState>,
) -> Result<Option<InstallBlockReason>, String> {
    read_install_block(&state.capture_start, &state.machine)
}

fn read_install_block(
    gate: &crate::audio::start_gate::CaptureStartGate,
    machine: &Mutex<AppStateMachine>,
) -> Result<Option<InstallBlockReason>, String> {
    gate.try_with_start_boundary(|starting| {
        let machine = match machine.try_lock() {
            Ok(machine) => machine,
            Err(std::sync::TryLockError::WouldBlock) => {
                return Ok(Some(InstallBlockReason::RuntimeBusy));
            }
            Err(std::sync::TryLockError::Poisoned(error)) => {
                return Err(format!("Lock poisoned: {error}"));
            }
        };
        Ok(if starting {
            Some(InstallBlockReason::Starting)
        } else {
            install_blocked_reason(&machine)
        })
    })
    .unwrap_or(Ok(Some(InstallBlockReason::RuntimeBusy)))
}

/// Start downloading the updater artifact. Detection has already happened via
/// `update_check`; this fetches the signed manifest, downloads, and verifies.
pub async fn download_update() -> Result<UpdateDownloadStatus, String> {
    let attempt = {
        let can_start = with_state(|s| download_can_start(s.phase))?;
        if !can_start {
            return with_state(|s| s.status());
        }
        CANCEL_DOWNLOAD.store(false, Ordering::SeqCst);
        let attempt = DOWNLOAD_ATTEMPT.fetch_add(1, Ordering::SeqCst) + 1;
        with_state(|s| {
            *s = DownloadState {
                phase: UpdatePhase::Downloading,
                ..DownloadState::default()
            };
        })?;
        attempt
    };

    let result = crate::native::updater::download_and_verify(move |downloaded, total| {
        if !attempt_is_current(attempt) {
            return;
        }
        let _ = with_state(|s| {
            if s.phase == UpdatePhase::Downloading {
                s.downloaded_bytes = downloaded;
                if let Some(total) = total {
                    s.total_bytes = Some(total);
                }
            }
        });
    })
    .await;

    if CANCEL_DOWNLOAD.load(Ordering::SeqCst) || !attempt_is_current(attempt) {
        return with_state(|s| s.status());
    }

    match result {
        Ok(ready) => {
            info!(
                version = %ready.version,
                bytes = ready.bytes.len(),
                "Update package downloaded and verified"
            );
            with_state(|s| {
                if !attempt_is_current(attempt) || s.phase != UpdatePhase::Downloading {
                    return s.status();
                }
                s.phase = UpdatePhase::Ready;
                s.version = Some(ready.version.clone());
                s.downloaded_bytes = ready.bytes.len() as u64;
                s.total_bytes = Some(ready.bytes.len() as u64);
                s.error = None;
                s.manual_fallback = false;
                s.ready = Some(ready);
                s.status()
            })
        }
        Err(e) => fail(format!("Update download failed: {e}"), true),
    }
}

/// Abandon an in-flight download. No-op if nothing is downloading.
pub fn cancel_update_download() -> Result<UpdateDownloadStatus, String> {
    CANCEL_DOWNLOAD.store(true, Ordering::SeqCst);
    DOWNLOAD_ATTEMPT.fetch_add(1, Ordering::SeqCst);
    with_state(|s| {
        if matches!(s.phase, UpdatePhase::Downloading) {
            *s = DownloadState::default();
        }
        s.status()
    })
}

/// Replace the on-disk bundle and restart. Refuses before any side effect when
/// the state machine is busy (the package stays ready, so install can be
/// retried once the recording or model work is over). A failed bundle swap
/// marks the download failed: the package bytes are consumed by then, so the
/// only way forward is a fresh download, which `download_update` allows.
pub async fn install_update(state: Arc<AppState>) -> Result<(), String> {
    crate::async_runtime::spawn_blocking(move || install_update_blocking(state))
        .await
        .map_err(|error| format!("Could not join update installation: {error}"))?
}

fn install_update_blocking(state: Arc<AppState>) -> Result<(), String> {
    state.capture_start.with_start_boundary(|starting| {
        // No window operation inside this capture-gate -> machine boundary.
        // Release the machine before engine shutdown; keep capture reservations
        // excluded until native relaunch exits this process.
        let package = with_install_permission(
            &state.machine,
            starting,
            || {
                with_state(|s| {
                    if s.phase != UpdatePhase::Ready {
                        return Err("No update package is ready to install".to_string());
                    }
                    s.ready
                        .take()
                        .ok_or_else(|| "No update package is ready to install".to_string())
                })?
            },
            |package| {
                info!(version = %package.version, "Installing update");
                if let Err(e) = crate::native::updater::install_bundle(&package.bytes) {
                    let error = format!("Update install failed: {e}");
                    let _ = fail(error.clone(), true);
                    return Err(error);
                }
                Ok(package)
            },
        )?;

        // Explicit shutdown only once the new bundle is in place: free Metal
        // before the process exits as part of the relaunch, same requirement
        // `RunEvent::ExitRequested` enforced before this ticket. A failed swap
        // above returns with the engine still running.
        if let Err(e) = state.engine_actor.shutdown() {
            warn!("Engine shutdown before update restart: {e}");
        }

        info!(version = %package.version, "Update installed; relaunching");
        crate::native::updater::relaunch_and_exit()
    })
}

fn with_install_permission<T>(
    machine: &Mutex<AppStateMachine>,
    starting: bool,
    consume: impl FnOnce() -> Result<T, String>,
    install: impl FnOnce(T) -> Result<T, String>,
) -> Result<T, String> {
    let package = {
        let machine = machine.acquire()?;
        let reason = if starting {
            Some(InstallBlockReason::Starting)
        } else {
            install_blocked_reason(&machine)
        };
        if let Some(reason) = reason {
            return Err(format!(
                "Cannot install update while {}",
                reason.as_str().replace('_', " ")
            ));
        }
        consume()?
    };
    // Package consumption is the installation decision. Extraction/swap may
    // take seconds: neither UI refresh nor the engine actor waits on that I/O.
    // The caller still owns the capture boundary through install and relaunch.
    install(package)
}

fn fail(error: String, manual_fallback: bool) -> Result<UpdateDownloadStatus, String> {
    warn!("{error}");
    with_state(|s| {
        let version = s.version.clone();
        *s = DownloadState {
            phase: UpdatePhase::Failed,
            version,
            error: Some(error),
            manual_fallback,
            ..DownloadState::default()
        };
        s.status()
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn busy_install_refuses_before_consuming_package_or_swapping_bundle() {
        use std::cell::Cell;
        use std::sync::Mutex;
        let profile = profile();
        for (machine, starting) in [
            (
                AppStateMachine::Ready {
                    profile: profile.clone(),
                },
                true,
            ),
            (
                AppStateMachine::RecordingDictation {
                    profile: profile.clone(),
                    session_id: 1,
                },
                false,
            ),
            (
                AppStateMachine::RecordingMeeting {
                    profile: profile.clone(),
                    session_id: 1,
                    meeting_id: "fixture".into(),
                },
                false,
            ),
            (
                AppStateMachine::Stopping {
                    profile: profile.clone(),
                    was_recording: crate::state_machine::RecordingKind::Dictation,
                },
                false,
            ),
            (
                AppStateMachine::Downloading {
                    profile: profile.clone(),
                },
                false,
            ),
            (AppStateMachine::Loading { profile }, false),
        ] {
            let consumed = Cell::new(false);
            let result = super::with_install_permission(
                &Mutex::new(machine),
                starting,
                || {
                    consumed.set(true);
                    Ok(())
                },
                |_| panic!("a refused install must not swap the bundle"),
            );
            assert!(result.is_err());
            assert!(!consumed.get());
        }
    }
    use super::*;
    use crate::engine::TranscriptionProfile;
    use crate::state_machine::{AppStateMachine, ErrorRecovery};

    fn profile() -> TranscriptionProfile {
        TranscriptionProfile {
            engine_id: "test".into(),
            engine_label: "Test".into(),
            model_id: "m".into(),
            model_label: "M".into(),
            backend_id: "b".into(),
            backend_label: "B".into(),
        }
    }

    #[test]
    fn install_reads_refuse_without_waiting_for_capture_or_machine_locks() {
        use crate::audio::start_gate::CaptureStartGate;
        use std::sync::mpsc;
        use std::time::Duration;

        let gate = Arc::new(CaptureStartGate::new());
        let machine = Arc::new(Mutex::new(AppStateMachine::Idle));
        let check = || {
            let (tx, rx) = mpsc::channel();
            let gate = gate.clone();
            let machine = machine.clone();
            let worker = std::thread::spawn(move || {
                tx.send(read_install_block(&gate, &machine)).unwrap();
            });
            (worker, rx)
        };
        let (worker, observed) = gate.with_start_boundary(|_| {
            let (worker, rx) = check();
            (worker, rx.recv_timeout(Duration::from_secs(1)))
        });
        worker.join().unwrap();
        assert_eq!(observed.unwrap(), Ok(Some(InstallBlockReason::RuntimeBusy)));

        let held = machine.lock().unwrap();
        let (worker, rx) = check();
        let observed = rx.recv_timeout(Duration::from_secs(1));
        drop(held);
        worker.join().unwrap();
        assert_eq!(observed.unwrap(), Ok(Some(InstallBlockReason::RuntimeBusy)));
    }

    #[test]
    fn bundle_swap_releases_machine_but_keeps_capture_excluded() {
        use crate::audio::start_gate::CaptureStartGate;
        let gate = CaptureStartGate::new();
        let machine = Mutex::new(AppStateMachine::Ready { profile: profile() });
        let result = gate.with_start_boundary(|starting| {
            with_install_permission(
                &machine,
                starting,
                || {
                    assert!(
                        machine.try_lock().is_err(),
                        "decision and consumption are atomic"
                    );
                    Ok("verified package")
                },
                |package| {
                    assert!(
                        machine.try_lock().is_ok(),
                        "bundle I/O must release the machine"
                    );
                    assert_eq!(
                        read_install_block(&gate, &machine).unwrap(),
                        Some(InstallBlockReason::RuntimeBusy)
                    );
                    assert!(
                        gate.start_in_flight_or_locked(),
                        "capture stays excluded until relaunch"
                    );
                    assert_eq!(package, "verified package");
                    Err("injected swap failure".into())
                },
            )
        });
        assert_eq!(result, Err("injected swap failure".into()));
        assert_eq!(
            read_install_block(&gate, &machine),
            Ok(None),
            "failure releases the boundary"
        );
    }

    #[test]
    fn install_is_blocked_in_every_busy_state() {
        let p = profile();
        let cases = [
            (
                AppStateMachine::RecordingDictation {
                    profile: p.clone(),
                    session_id: 1,
                },
                InstallBlockReason::RecordingDictation,
            ),
            (
                AppStateMachine::RecordingMeeting {
                    profile: p.clone(),
                    session_id: 1,
                    meeting_id: "m1".into(),
                },
                InstallBlockReason::RecordingMeeting,
            ),
            (
                AppStateMachine::TranscribingFile { profile: p.clone() },
                InstallBlockReason::TranscribingFile,
            ),
            (
                AppStateMachine::Stopping {
                    profile: p.clone(),
                    was_recording: crate::state_machine::RecordingKind::Dictation,
                },
                InstallBlockReason::Stopping,
            ),
            (
                AppStateMachine::Downloading { profile: p.clone() },
                InstallBlockReason::Downloading,
            ),
            (
                AppStateMachine::Loading { profile: p.clone() },
                InstallBlockReason::Loading,
            ),
            (
                AppStateMachine::Unloading {
                    profile: p.clone(),
                    next_profile: None,
                },
                InstallBlockReason::Unloading,
            ),
        ];
        for (machine, expected) in cases {
            assert_eq!(install_blocked_reason(&machine), Some(expected));
        }
    }

    #[test]
    fn install_block_reason_wire_encoding_matches_as_str() {
        for reason in [
            InstallBlockReason::RuntimeBusy,
            InstallBlockReason::Starting,
            InstallBlockReason::RecordingDictation,
            InstallBlockReason::RecordingMeeting,
            InstallBlockReason::TranscribingFile,
            InstallBlockReason::Stopping,
            InstallBlockReason::Downloading,
            InstallBlockReason::Loading,
            InstallBlockReason::Unloading,
        ] {
            let json = serde_json::to_string(&reason).unwrap();
            assert_eq!(json, format!("\"{}\"", reason.as_str()));
            assert_eq!(
                serde_json::from_str::<InstallBlockReason>(&json).unwrap(),
                reason
            );
        }
    }

    #[test]
    fn install_is_allowed_when_idle_ready_or_error() {
        let p = profile();
        assert!(install_blocked_reason(&AppStateMachine::Idle).is_none());
        assert!(install_blocked_reason(&AppStateMachine::Ready { profile: p.clone() }).is_none());
        assert!(
            install_blocked_reason(&AppStateMachine::Downloaded { profile: p.clone() }).is_none()
        );
        assert!(
            install_blocked_reason(&AppStateMachine::Error {
                source: crate::state_machine::FailureSource::Model,
                message: "x".into(),
                recovery: ErrorRecovery::RetryFromIdle,
            })
            .is_none()
        );
    }

    #[test]
    fn a_download_starts_only_from_idle_or_after_a_failure() {
        assert!(download_can_start(UpdatePhase::Idle));
        assert!(download_can_start(UpdatePhase::Failed));
        assert!(!download_can_start(UpdatePhase::Downloading));
        assert!(!download_can_start(UpdatePhase::Ready));
    }

    #[test]
    fn cancel_invalidates_prior_download_attempt() {
        let before = DOWNLOAD_ATTEMPT.load(Ordering::SeqCst);
        CANCEL_DOWNLOAD.store(false, Ordering::SeqCst);
        let _ = with_state(|s| {
            *s = DownloadState {
                phase: UpdatePhase::Downloading,
                ..DownloadState::default()
            };
        });
        CANCEL_DOWNLOAD.store(true, Ordering::SeqCst);
        DOWNLOAD_ATTEMPT.fetch_add(1, Ordering::SeqCst);
        let _ = with_state(|s| {
            if matches!(s.phase, UpdatePhase::Downloading) {
                *s = DownloadState::default();
            }
        });
        assert!(CANCEL_DOWNLOAD.load(Ordering::SeqCst));
        assert_eq!(DOWNLOAD_ATTEMPT.load(Ordering::SeqCst), before + 1);
        assert!(!attempt_is_current(before));
        let phase = with_state(|s| s.phase).unwrap();
        assert_eq!(phase, UpdatePhase::Idle);
    }
}
