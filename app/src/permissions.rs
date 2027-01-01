//! macOS permission detection + prompting for the startup onboarding.
//!
//! Reading a status never opens a device. The microphone answers from
//! `AVCaptureDevice`'s `authorizationStatus` and is asked for through
//! `requestAccessForMediaType:completionHandler:`, whose completion block is
//! the only in-process signal that carries a fresh answer. A refusal lasts as
//! long as the process, so a fresh one reads TCC to tell it from a grant
//! given since (SOU-367). System audio is
//! read through TCC's `TCCAccessPreflight` SPI, re-read from a fresh process
//! whenever the answer is not a grant (SOU-309), and asked for by mounting
//! the tap. Accessibility (needed for the synthesized Cmd+V paste and for the
//! native single-key shortcut tap) is granted only when this process's own
//! `AXIsProcessTrusted` says so, since that is what paste checks; when it
//! says no, a fresh process reads TCC to tell a refusal from a grant this
//! process has not caught up with (SOU-298, SOU-308, SOU-329). It is
//! granted only via System Settings: its "request" raises macOS's alert, or
//! opens the pane when macOS does not show it.
//!
//! Input Monitoring is deliberately absent. An active `CGEventTap` is
//! authorized by Accessibility, which subsumes the listen right, so the
//! permission gated nothing; and once the app has an Accessibility TCC
//! record, tccd answers a ListenEvent request by composing from that parent
//! record, so asking could not even create the row it promised.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Pause between the TCC insert call and `open` of System Settings. The
/// insert is asynchronous; opening the pane in the same turn shows a stale
/// list (empty, or a differently-signed Soufflé already ticked).
const TCC_INSERT_SETTLE: Duration = Duration::from_millis(400);

/// A microphone grant reported by the `requestAccess` completion block.
///
/// `AVCaptureDevice`'s `authorizationStatus` is answered from a per-process
/// cache filled on the first call. AVFoundation's own request path refreshes
/// it, so this flag should never be needed; it exists because the panel must
/// not be able to stick on "Grant" if it ever is. In this process only: a
/// grant is not a fact the app owns, and a persisted copy could only go on
/// claiming a permission the user has since revoked.
static MICROPHONE_GRANT_OBSERVED: AtomicBool = AtomicBool::new(false);

/// A system-audio grant reported by this process's own request.
///
/// Same contract as `MICROPHONE_GRANT_OBSERVED`, for the cases no read can
/// answer: `TCCAccessPreflight` gone from a future macOS, or a refusal that
/// no fresh process could re-read. Without it the row would stick on "Grant"
/// for a permission the user has already given, which is the defect SOU-120
/// opened. In this process only.
static SYSTEM_AUDIO_GRANT_OBSERVED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermState {
    Granted,
    Denied,
    /// TCC has no answer on record: the user has not been asked yet.
    Unknown,
    /// The OS doesn't support this capability (e.g. taps need macOS 14.4+).
    Unsupported,
    /// Microphone only: TCC access may well be granted, but there is no
    /// usable input device (none plugged in, or its config can't be read).
    /// Kept distinct from `Denied` because the fix isn't the same: plug in
    /// or pick a device, not open System Settings.
    NoDevice,
    /// Accessibility and microphone: TCC grants it, read from a fresh
    /// process, but this process still has the old refusal. Paste, the AX
    /// reads and the capture need the in-process answer, so System Settings
    /// has nothing left to fix. The Accessibility cache usually catches up,
    /// the microphone one does not, and a relaunch always does.
    GrantedStale,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionStatus {
    pub microphone: PermState,
    pub system_audio: PermState,
    pub accessibility: PermState,
    pub calendar: PermState,
}

/// Which capability to probe or prompt for via `request`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionKind {
    Microphone,
    SystemAudio,
    Accessibility,
    Calendar,
}

/// Outcome of `repair_accessibility`. Distinct from `PermState` because a
/// successful `tccutil reset` plus prompt cannot observe the user's grant:
/// `AXIsProcessTrustedWithOptions` returns the *current* trust, which is
/// necessarily false a few milliseconds after the TCC entry was deleted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepairAccessibilityResult {
    pub reset_performed: bool,
    pub prompt_shown: bool,
    /// After the reset, TCC holds a row for this app again, so the
    /// Accessibility pane lists it ready to toggle. True when it could not
    /// be checked (no fresh reader), since the pane is still the next step.
    pub entry_registered: bool,
    /// Set when the repair stopped before any reset: `Granted` (nothing to
    /// repair) or `GrantedStale` (TCC is fine, only this process is behind).
    pub skipped_because: Option<PermState>,
}

/// Cheap, non-prompting snapshot for the initial onboarding render. No
/// entry in it opens a device **or raises a TCC dialog**: every capability
/// answers from a status API (`authorizationStatus`, `TCCAccessPreflight`,
/// EventKit). Privacy claim: boot and the 600 ms poll never call
/// `TCCAccessRequest` / `requestAccess` / a tap mount.
pub fn snapshot() -> PermissionStatus {
    PermissionStatus {
        microphone: microphone_status(),
        system_audio: system_audio_status(),
        accessibility: accessibility_status(),
        // EventKit has a real read-only status API, so the snapshot is truthful
        // here (no probe needed).
        calendar: crate::calendar::authorization_state(),
    }
}

/// Live microphone status, read without prompting or opening a device.
pub fn microphone_status() -> PermState {
    microphone_status_with(microphone_in_process(), fresh_microphone_preflight)
}

/// Whether a capture started by this process would get silence. A grant given
/// since the refusal does not change that, so no helper runs.
pub fn microphone_refused() -> bool {
    microphone_in_process() == PermState::Denied
}

fn microphone_in_process() -> PermState {
    microphone_snapshot_state(
        microphone_authorization_status(),
        MICROPHONE_GRANT_OBSERVED.load(Ordering::Relaxed),
    )
}

/// Only a refusal is worth a fresh read. A helper that cannot answer leaves
/// it as it is, and the panel still offers System Settings.
fn microphone_status_with(
    in_process: PermState,
    fresh: impl FnOnce() -> Option<PermState>,
) -> PermState {
    if in_process == PermState::Denied && fresh() == Some(PermState::Granted) {
        PermState::GrantedStale
    } else {
        in_process
    }
}

/// Live system-audio status, read without creating any audio object.
pub fn system_audio_status() -> PermState {
    system_audio_state_with(
        system_audio_supported(),
        audio_capture_preflight,
        fresh_audio_capture_preflight,
        SYSTEM_AUDIO_GRANT_OBSERVED.load(Ordering::Relaxed),
    )
}

/// A read never mounts a tap, not even when the SPI is missing. Mounting one
/// would block the caller for two seconds and, on a fresh install, raise the
/// AudioCapture prompt nobody asked for, on every 600 ms poll of the panel.
/// With no SPI the honest answer is "not determined", narrowed by the one
/// grant this process may have seen itself.
///
/// A "granted" reply is never cached by libTCC, so it is taken as is and no
/// helper runs. Any other answer may be a cached leftover (SOU-308), and a
/// fresh process decides, even against a grant this process observed: that
/// is how a revocation shows.
///
/// The observed grant only stands in when nothing fresh can answer. There a
/// `Denied` may be the false reading seen after an Accessibility round-trip
/// (SOU-130), and bouncing the row back to Grant while the tap works is
/// worse than a stale Granted until restart.
pub fn system_audio_state_with(
    supported: bool,
    in_process: impl FnOnce() -> Option<PermState>,
    fresh: impl FnOnce() -> Option<PermState>,
    observed_grant: bool,
) -> PermState {
    if !supported {
        return PermState::Unsupported;
    }
    let cached = match in_process() {
        Some(PermState::Granted) => return PermState::Granted,
        Some(cached) => cached,
        None if observed_grant => return PermState::Granted,
        None => return PermState::Unknown,
    };
    match fresh() {
        Some(state) => {
            if observed_grant && state != PermState::Granted {
                // Surfaced so a return of the SOU-130 bounce is measurable.
                tracing::debug!(
                    ?state,
                    "A fresh TCC read contradicts the AudioCapture grant this process observed"
                );
            }
            state
        }
        None if observed_grant => PermState::Granted,
        None => cached,
    }
}

/// Snapshot value for the microphone. The live status wins whenever the OS
/// has decided; a grant seen by this process covers the one case it cannot
/// answer, a cached `NotDetermined` taken before the user said yes.
pub fn microphone_snapshot_state(live: PermState, observed_grant: bool) -> PermState {
    match live {
        PermState::Unknown if observed_grant => PermState::Granted,
        PermState::Unknown
        | PermState::Granted
        | PermState::Denied
        | PermState::Unsupported
        | PermState::NoDevice
        | PermState::GrantedStale => live,
    }
}

/// Whether macOS surely refuses system audio to this app, read without
/// prompting. A mounted tap does not tell: after a refusal it comes up and
/// delivers silence. Any doubt counts as not refused, because believing a
/// wrong refusal would lose the other participants.
pub fn system_audio_refused() -> bool {
    refused_within(REFUSAL_READ_LIMIT, || {
        system_audio_refused_with(
            audio_capture_preflight,
            fresh_audio_capture_preflight,
            screen_capture_preflight,
        )
    })
}

/// Only a fresh process can tell a refusal from a cached leftover (SOU-130,
/// SOU-308). An app allowed to record the screen stays in doubt: System
/// Settings describes that permission as covering the audio too.
pub(crate) fn system_audio_refused_with(
    in_process: impl FnOnce() -> Option<PermState>,
    fresh: impl FnOnce() -> Option<PermState>,
    screen: impl FnOnce() -> Option<PermState>,
) -> bool {
    match in_process() {
        Some(PermState::Granted) | None => false,
        Some(_) => fresh() == Some(PermState::Denied) && screen() != Some(PermState::Granted),
    }
}

/// No answer in time, or no thread to ask from, is not a refusal.
fn refused_within(limit: Duration, read: impl FnOnce() -> bool + Send + 'static) -> bool {
    let (answer, answered) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("system-audio-refused".into())
        .spawn(move || {
            let _ = answer.send(read());
        });
    answered.recv_timeout(limit).unwrap_or(false)
}

fn system_audio_supported() -> bool {
    crate::platform::system_audio_capture_supported()
}

/// An `AXIsProcessTrustedWithOptions` prompt only registers this process
/// with System Settings when it runs on the main thread. `request_permission`
/// is `spawn_blocking`, so hop. Reads (`AXIsProcessTrusted`) stay on the
/// caller: `cargo test` has no main runloop, and a `dispatch_sync` there
/// hangs (SOU-122 AC3).
///
/// Main-thread is necessary but not sufficient after an in-place rebuild:
/// Launch Services must point at *this* binary, and System Settings must
/// not open before TCC has committed the new row.
#[cfg(target_os = "macos")]
use crate::main_thread::on_main;
#[cfg(all(target_os = "macos", test))]
use crate::main_thread::on_main_with;

/// Walk `.../Name.app/Contents/MacOS/<exe>` up to the `.app` bundle.
/// A bare debug binary (`target/debug/souffle`) has no bundle to register.
pub(crate) fn app_bundle_path_from_exe(exe: &Path) -> Option<&Path> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()?.to_str() != Some("MacOS") {
        return None;
    }
    let contents = macos_dir.parent()?;
    if contents.file_name()?.to_str() != Some("Contents") {
        return None;
    }
    let app = contents.parent()?;
    if app.extension()?.to_str() != Some("app") {
        return None;
    }
    Some(app)
}

fn current_app_bundle_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    app_bundle_path_from_exe(&exe).map(Path::to_path_buf)
}

/// Re-register this `.app` with Launch Services so TCC / System Settings
/// resolve the current binary after an in-place rebuild. No-op outside a
/// bundle, and no-op off macOS. Safe to call more than once.
pub fn register_with_launch_services() {
    #[cfg(target_os = "macos")]
    register_current_bundle_with_launch_services();
}

#[cfg(target_os = "macos")]
fn register_current_bundle_with_launch_services() {
    use core_foundation::base::TCFType;
    use core_foundation::url::CFURL;

    let Some(path) = current_app_bundle_path() else {
        return;
    };
    // Apple's recipe for an overwritten bundle: bump mtime, then
    // LSRegisterURL(..., true), so the next TCC lookup is this binary.
    let _ = std::fs::File::open(&path).and_then(|f| f.set_modified(std::time::SystemTime::now()));
    let Some(url) = CFURL::from_path(&path, true) else {
        tracing::warn!(path = %path.display(), "CFURL for app bundle failed");
        return;
    };
    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        fn LSRegisterURL(in_url: core_foundation::url::CFURLRef, in_update: u8) -> i32;
    }
    let status = unsafe { LSRegisterURL(url.as_concrete_TypeRef(), 1) };
    if status != 0 {
        tracing::warn!(status, path = %path.display(), "LSRegisterURL failed");
    }
}

/// Other installed copies of this app (same bundle identifier) that macOS
/// may resolve the Accessibility row to. An ad hoc copy can rewrite the row
/// with a requirement this build does not meet. A mounted disk image is
/// where an install comes from, and the Trash is on its way out: neither
/// counts.
pub fn duplicate_app_bundles() -> Vec<PathBuf> {
    let Some(current) = current_app_bundle_path() else {
        return Vec::new();
    };
    let bundle_id = crate::constants::running_app_identifier();
    other_app_bundles(&current, &registered_app_bundles(&bundle_id), same_file)
}

/// `same` compares on-disk identity: Launch Services and the running
/// executable may spell "é" in different Unicode forms.
fn other_app_bundles(
    current: &Path,
    candidates: &[PathBuf],
    same: impl Fn(&Path, &Path) -> bool,
) -> Vec<PathBuf> {
    candidates
        .iter()
        .filter(|candidate| {
            !candidate.starts_with("/Volumes")
                && !candidate
                    .components()
                    .any(|part| part.as_os_str() == ".Trash")
                && !same(current, candidate)
        })
        .cloned()
        .collect()
}

pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => a == b,
    }
}

#[cfg(target_os = "macos")]
fn registered_app_bundles(bundle_id: &str) -> Vec<PathBuf> {
    use core_foundation::array::{CFArray, CFArrayRef};
    use core_foundation::base::TCFType;
    use core_foundation::error::CFErrorRef;
    use core_foundation::string::{CFString, CFStringRef};
    use core_foundation::url::CFURL;

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        fn LSCopyApplicationURLsForBundleIdentifier(
            bundle_id: CFStringRef,
            error: *mut CFErrorRef,
        ) -> CFArrayRef;
    }
    let id = CFString::new(bundle_id);
    let raw = unsafe {
        LSCopyApplicationURLsForBundleIdentifier(id.as_concrete_TypeRef(), std::ptr::null_mut())
    };
    if raw.is_null() {
        return Vec::new();
    }
    let urls: CFArray<CFURL> = unsafe { CFArray::wrap_under_create_rule(raw) };
    urls.iter()
        .filter_map(|url| url.to_path())
        .filter(|path| path.exists())
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn registered_app_bundles(_bundle_id: &str) -> Vec<PathBuf> {
    Vec::new()
}

fn wait_for_tcc_insert() {
    if cfg!(test) {
        return;
    }
    std::thread::sleep(TCC_INSERT_SETTLE);
}

fn open_privacy_pane(pane: &str) {
    let _ = std::process::Command::new("open")
        .arg(format!(
            "x-apple.systempreferences:com.apple.preference.security?{pane}"
        ))
        .spawn();
}

fn settings_pane(kind: PermissionKind) -> &'static str {
    match kind {
        PermissionKind::Microphone => "Privacy_Microphone",
        PermissionKind::SystemAudio => "Privacy_ScreenCapture",
        PermissionKind::Accessibility => "Privacy_Accessibility",
        PermissionKind::Calendar => "Privacy_Calendars",
    }
}

/// Open the System Settings destination for one permission without raising a
/// new prompt. This is the help-link path; explicit Grant actions still use
/// [`request`].
pub fn open_settings(kind: PermissionKind) {
    open_privacy_pane(settings_pane(kind));
}

/// Prompt (and any Launch Services registration) first, let TCC commit the
/// row, then open the pane. Opening in the same turn shows a stale list.
fn prompt_then_open_settings(prompt: impl FnOnce(), wait: impl FnOnce(), open: impl FnOnce()) {
    prompt();
    wait();
    open();
}

// --- Accessibility (synthesized Cmd+V paste) ---

/// Whether this process can paste and read other apps through Accessibility.
///
/// Only `AXIsProcessTrusted` answers that: Enigo and every AX call check it,
/// not TCC. A TCC "granted" (fresh, since tccd marks it `do_not_cache`) can
/// sit next to an in-process "no": HIServices refills its cache when System
/// Settings posts `com.apple.accessibility.api`, on the click and before tccd
/// commits, so a first toggle behind Touch ID leaves the old "no" there
/// (SOU-308). Trusting TCC here let paste past this gate into Enigo's
/// refusal, with nothing copied (SOU-329). [`accessibility_status`] tells
/// that case apart for the UI.
#[cfg(target_os = "macos")]
pub fn accessibility_granted() -> bool {
    ax_is_process_trusted()
}

/// Accessibility as the UI shows it: `Granted` only when this process is
/// trusted, `GrantedStale` when TCC says yes but this process does not see
/// it yet, `Denied` otherwise.
pub fn accessibility_status() -> PermState {
    accessibility_status_with(
        ax_trusted_now,
        fresh_accessibility_preflight,
        ACCESSIBILITY_RESET_OBSERVED.load(Ordering::Relaxed),
    )
}

/// When the process is trusted no helper runs: the steady state costs
/// nothing. Otherwise only a fresh process can tell a refusal from a grant
/// this process missed. The in-process preflight is not asked: a cached
/// "no" is what makes the fresh read necessary, and a "granted" is TCC's
/// verdict, not this process's trust. A helper that cannot answer reads as
/// `Denied`, which keeps the pane and the Repair action on offer.
///
/// After a reset in this process, a cached AX "yes" may describe the deleted
/// row, so it also needs the helper not to say otherwise.
fn accessibility_status_with(
    ax_trusted: impl FnOnce() -> bool,
    fresh: impl FnOnce() -> Option<PermState>,
    reset_observed: bool,
) -> PermState {
    if ax_trusted() {
        if !reset_observed {
            return PermState::Granted;
        }
        return match fresh() {
            Some(PermState::Granted) | None => PermState::Granted,
            Some(_) => PermState::Denied,
        };
    }
    if fresh() == Some(PermState::Granted) {
        PermState::GrantedStale
    } else {
        PermState::Denied
    }
}

/// Whether TCC lets this app install the native shortcut tap.
/// `CGEventTap::new` makes its own request to tccd, so a TCC grant is
/// enough there even while the in-process AX cache is behind (SOU-308 AC6).
pub fn accessibility_allowed_by_tcc() -> bool {
    accessibility_status() != PermState::Denied
}

/// Set once this process has run `tccutil reset` on its Accessibility row.
/// Past that point an in-process TCC answer describes a row that no longer
/// exists, so every TCC read goes through a fresh process.
static ACCESSIBILITY_RESET_OBSERVED: AtomicBool = AtomicBool::new(false);

/// TCC's Accessibility answer for this app, re-read in a fresh process
/// whenever the in-process one could be stale.
fn accessibility_state() -> Option<PermState> {
    accessibility_state_with(
        accessibility_preflight(),
        fresh_accessibility_preflight,
        ACCESSIBILITY_RESET_OBSERVED.load(Ordering::Relaxed),
    )
}

/// A "granted" reply is never cached by libTCC, so before any reset it is
/// already fresh and no helper runs. Any other answer may be a cached
/// leftover, and a fresh process decides; a helper that could not answer
/// leaves the in-process value. After a reset only the helper is believed.
/// With no SPI (`None`) the helper has none either.
fn accessibility_state_with(
    in_process: Option<PermState>,
    fresh: impl FnOnce() -> Option<PermState>,
    reset_observed: bool,
) -> Option<PermState> {
    if reset_observed {
        return in_process.and_then(|_| fresh());
    }
    match in_process {
        Some(PermState::Granted) | None => in_process,
        Some(_) => fresh().or(in_process),
    }
}

const TCC_SERVICE_ACCESSIBILITY: &str = "kTCCServiceAccessibility";
const TCC_SERVICE_AUDIO_CAPTURE: &str = "kTCCServiceAudioCapture";
const TCC_SERVICE_SCREEN_CAPTURE: &str = "kTCCServiceScreenCapture";
const TCC_SERVICE_MICROPHONE: &str = "kTCCServiceMicrophone";

/// Each turns the app's own executable into a one-shot reader of one TCC
/// service. An exact second argument, so nothing Finder or launchd passes
/// (`-psn_...`) can reach it.
const ACCESSIBILITY_PREFLIGHT_HELPER_ARG: &str = "--internal-tcc-preflight-accessibility";
const AUDIO_CAPTURE_PREFLIGHT_HELPER_ARG: &str = "--internal-tcc-preflight-audio-capture";
const MICROPHONE_PREFLIGHT_HELPER_ARG: &str = "--internal-tcc-preflight-microphone";
/// Reads `CGPreflightPostEventAccess` instead of a TCC service.
const SENT_KEYS_PREFLIGHT_HELPER_ARG: &str = "--internal-sent-keys-preflight";

/// A healthy helper answers in 10 to 20 ms. The deadline only bounds a
/// wedged one; the in-process answer stands in.
#[cfg(all(target_os = "macos", feature = "private-tcc"))]
const PREFLIGHT_HELPER_DEADLINE: Duration = Duration::from_secs(1);

/// Above the deadline of the helper: only a tccd that hangs reaches it.
const REFUSAL_READ_LIMIT: Duration = Duration::from_secs(2);

// Away from 0/1/2 and from clap's and a panic's codes, so no crash or
// argument error is ever read as a verdict.
const PREFLIGHT_EXIT_GRANTED: i32 = 40;
const PREFLIGHT_EXIT_DENIED: i32 = 41;
const PREFLIGHT_EXIT_UNKNOWN: i32 = 42;
const PREFLIGHT_EXIT_UNAVAILABLE: i32 = 43;

fn preflight_exit_code(state: Option<PermState>) -> i32 {
    match state {
        Some(PermState::Granted) => PREFLIGHT_EXIT_GRANTED,
        Some(PermState::Denied) => PREFLIGHT_EXIT_DENIED,
        Some(PermState::Unknown) => PREFLIGHT_EXIT_UNKNOWN,
        _ => PREFLIGHT_EXIT_UNAVAILABLE,
    }
}

fn preflight_state_from_exit(code: Option<i32>) -> Option<PermState> {
    match code? {
        PREFLIGHT_EXIT_GRANTED => Some(PermState::Granted),
        PREFLIGHT_EXIT_DENIED => Some(PermState::Denied),
        PREFLIGHT_EXIT_UNKNOWN => Some(PermState::Unknown),
        _ => None,
    }
}

fn preflight_helper_service(args: &[String]) -> Option<&'static str> {
    match args {
        [_, arg] if arg == ACCESSIBILITY_PREFLIGHT_HELPER_ARG => Some(TCC_SERVICE_ACCESSIBILITY),
        [_, arg] if arg == AUDIO_CAPTURE_PREFLIGHT_HELPER_ARG => Some(TCC_SERVICE_AUDIO_CAPTURE),
        [_, arg] if arg == MICROPHONE_PREFLIGHT_HELPER_ARG => Some(TCC_SERVICE_MICROPHONE),
        _ => None,
    }
}

fn is_sent_keys_helper(args: &[String]) -> bool {
    matches!(args, [_, arg] if arg == SENT_KEYS_PREFLIGHT_HELPER_ARG)
}

fn sent_keys_state(can_post: bool) -> PermState {
    if can_post {
        PermState::Granted
    } else {
        PermState::Denied
    }
}

/// Helper mode, dispatched from `main` before the single-instance guard and
/// the bootstrap. It only reads: one `TCCAccessPreflight` for the service
/// its argument names, no prompt, no device, no log. tccd attributes the child to the app that spawned it
/// (`responsible=`), so it answers for Soufflé, from an empty cache.
pub fn try_run_preflight_helper(args: &[String]) -> Option<i32> {
    if is_sent_keys_helper(args) {
        return Some(preflight_exit_code(Some(
            sent_keys_state(can_post_events()),
        )));
    }
    preflight_helper_service(args).map(|service| preflight_exit_code(tcc_preflight(service)))
}

/// Spawned only from inside an `.app`: a bare binary (a test harness, a
/// `cargo run`) would not understand the argument.
#[cfg(all(target_os = "macos", feature = "private-tcc"))]
fn fresh_preflight(helper_arg: &'static str) -> Option<PermState> {
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let exe = std::env::current_exe().ok()?;
    app_bundle_path_from_exe(&exe)?;
    let mut child = match Command::new(&exe)
        .arg(helper_arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            tracing::warn!(%error, helper_arg, "TCC preflight helper did not start");
            return None;
        }
    };
    let deadline = Instant::now() + PREFLIGHT_HELPER_DEADLINE;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return preflight_state_from_exit(status.code()),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                tracing::warn!(helper_arg, "TCC preflight helper timed out");
                return None;
            }
            Err(error) => {
                tracing::warn!(%error, helper_arg, "TCC preflight helper wait failed");
                return None;
            }
        }
    }
}

#[cfg(not(all(target_os = "macos", feature = "private-tcc")))]
fn fresh_preflight(_helper_arg: &'static str) -> Option<PermState> {
    None
}

fn fresh_accessibility_preflight() -> Option<PermState> {
    fresh_preflight(ACCESSIBILITY_PREFLIGHT_HELPER_ARG)
}

fn fresh_audio_capture_preflight() -> Option<PermState> {
    fresh_preflight(AUDIO_CAPTURE_PREFLIGHT_HELPER_ARG)
}

fn fresh_microphone_preflight() -> Option<PermState> {
    fresh_preflight(MICROPHONE_PREFLIGHT_HELPER_ARG)
}

fn fresh_sent_keys_preflight() -> Option<PermState> {
    fresh_preflight(SENT_KEYS_PREFLIGHT_HELPER_ARG)
}

#[cfg(not(target_os = "macos"))]
pub fn accessibility_granted() -> bool {
    true
}

#[cfg(target_os = "macos")]
fn ax_is_process_trusted() -> bool {
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }
    unsafe { AXIsProcessTrusted() }
}

fn ax_trusted_now() -> bool {
    accessibility_granted()
}

/// Whether macOS says that the keys this app sends are blocked, although
/// Accessibility is granted. From macOS 27.3 a person can allow some apps only.
/// Reading it shows no prompt.
pub(crate) fn sent_keys_blocked() -> bool {
    sent_keys_blocked_with(
        crate::platform::has_protection_override(),
        can_post_events,
        fresh_sent_keys_preflight,
    )
}

/// Earlier versions have no partial access, so they are not asked. This process
/// keeps an old "no" until it restarts, while its keys already arrive, so only a
/// fresh process confirms one. No fresh answer leaves the "no" as it is.
fn sent_keys_blocked_with(
    partial_access: bool,
    can_post: impl FnOnce() -> bool,
    fresh: impl FnOnce() -> Option<PermState>,
) -> bool {
    partial_access && !can_post() && fresh() != Some(PermState::Granted)
}

#[cfg(target_os = "macos")]
fn can_post_events() -> bool {
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightPostEventAccess() -> bool;
    }
    unsafe { CGPreflightPostEventAccess() }
}

#[cfg(not(target_os = "macos"))]
fn can_post_events() -> bool {
    true
}

fn accessibility_preflight() -> Option<PermState> {
    tcc_preflight(TCC_SERVICE_ACCESSIBILITY)
}

/// Whether Grant must open the Accessibility pane itself, given TCC's answer
/// *before* the prompt. With no record yet, the prompt raises macOS's own
/// "would like to control this Mac" alert, whose "Open System Settings"
/// button already opens the pane: opening it too put the alert and the pane
/// on screen at once (SOU-298). Once a record exists macOS no longer shows
/// the alert, so the pane is the only way forward. macOS 27.3 never shows it,
/// not even the first time. Without the SPI the old prompt-then-open path stays.
fn accessibility_grant_opens_pane(
    before_prompt: Option<PermState>,
    protection_override: bool,
) -> bool {
    protection_override || before_prompt != Some(PermState::Unknown)
}

/// Always prompt: it registers this binary with Launch Services and
/// creates the TCC row, so the pane lists this build ready to toggle
/// (SOU-116 AC5). Then open the pane only when macOS showed no alert.
fn request_accessibility_with(
    before_prompt: Option<PermState>,
    protection_override: bool,
    prompt: impl FnOnce(),
    wait: impl FnOnce(),
    open: impl FnOnce(),
) {
    if accessibility_grant_opens_pane(before_prompt, protection_override) {
        prompt_then_open_settings(prompt, wait, open);
    } else {
        prompt();
    }
}

#[cfg(target_os = "macos")]
fn open_accessibility_settings() {
    request_accessibility_with(
        accessibility_state(),
        crate::platform::has_protection_override(),
        || {
            on_main(|| {
                let _ = accessibility_trusted_with_prompt_now(true);
            });
        },
        wait_for_tcc_insert,
        || open_privacy_pane("Privacy_Accessibility"),
    );
}

#[cfg(not(target_os = "macos"))]
fn open_accessibility_settings() {}

/// `AXIsProcessTrustedWithOptions`, with the option to have macOS pop the
/// native "would like to control this computer" prompt if not yet trusted.
/// Used by `repair_accessibility` to force the TCC database to (re)create
/// the entry keyed to the current binary's code signature, after
/// `tccutil reset` has cleared out a stale one.
#[cfg(target_os = "macos")]
fn accessibility_trusted_with_prompt(prompt: bool) -> bool {
    on_main(move || accessibility_trusted_with_prompt_now(prompt))
}

#[cfg(target_os = "macos")]
fn accessibility_trusted_with_prompt_now(prompt: bool) -> bool {
    use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString};
    use std::ffi::c_void;

    register_current_bundle_with_launch_services();

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
        static kAXTrustedCheckOptionPrompt: *const CFString;
    }

    unsafe {
        let key: &CFString = &*kAXTrustedCheckOptionPrompt;
        let value: &CFBoolean = CFBoolean::new(prompt);
        let options: CFRetained<CFDictionary<CFString, CFBoolean>> =
            CFDictionary::from_slices(&[key], &[value]);
        AXIsProcessTrustedWithOptions(CFRetained::as_ptr(&options).as_ptr().cast())
    }
}

#[cfg(not(target_os = "macos"))]
fn accessibility_trusted_with_prompt(_prompt: bool) -> bool {
    true
}

/// The Accessibility TCC entry is keyed to the app's code-signing identity.
/// Overwriting the .app bundle in place (e.g. an in-place update) or
/// reinstalling a differently-signed build can leave a stale entry that
/// still shows as "checked" in System Settings but no longer matches, so
/// TCC refuses this binary. Resetting the TCC entry and re-prompting lets
/// macOS create a fresh, correctly-keyed one. A row TCC still grants is
/// left alone (see `repair_accessibility_with`).
///
/// Returns what the repair *did*, not a permission verdict. The AX check
/// after a successful reset is almost always false (the user hasn't ticked
/// the fresh prompt yet); treating that as `Denied` made the UI claim every
/// repair had failed, including the ones that worked (SOU-054).
pub fn repair_accessibility() -> Result<RepairAccessibilityResult, String> {
    let bundle_id = crate::constants::running_app_identifier();
    // The only trace this path leaves. Without it a repair that never runs
    // and a repair that runs and changes nothing look identical from the
    // outside, and both are reported as "the button does nothing".
    tracing::info!(bundle_id, "Repairing the Accessibility permission");
    let result = repair_accessibility_with(
        &bundle_id,
        ax_trusted_now,
        fresh_accessibility_preflight,
        |id| {
            tccutil_reset_service("Accessibility", id)?;
            ACCESSIBILITY_RESET_OBSERVED.store(true, Ordering::Relaxed);
            tracing::info!("Accessibility TCC entry reset; asking macOS to prompt");
            Ok(())
        },
        || {
            let _ = accessibility_trusted_with_prompt(true);
        },
        std::thread::sleep,
    );
    tracing::info!(?result, "Accessibility repair finished");
    result
}

/// How long the repair waits for macOS to recreate the row after a prompt.
/// The alert's helper writes it about 100 ms after the reset when it works;
/// a row still missing past this is not coming (SOU-329: 59 s without one).
const REPAIR_ENTRY_BUDGET: Duration = Duration::from_secs(3);
const REPAIR_ENTRY_POLL: Duration = Duration::from_millis(200);

/// Reset only what is broken. TCC granting Accessibility means the row is
/// sound: resetting it destroyed a working grant (SOU-329), and when only
/// this process is behind, a relaunch is the fix. After the reset and the
/// prompt, wait until TCC holds a row again; if none appears, prompt once
/// more, then report it so the UI can point to the pane instead.
fn repair_accessibility_with(
    bundle_id: &str,
    ax_trusted: impl FnOnce() -> bool,
    mut fresh: impl FnMut() -> Option<PermState>,
    reset: impl FnOnce(&str) -> Result<(), String>,
    mut prompt: impl FnMut(),
    mut sleep: impl FnMut(Duration),
) -> Result<RepairAccessibilityResult, String> {
    let before = fresh();
    let trusted = ax_trusted();
    let skipped_because = match (before, trusted) {
        (Some(PermState::Granted), true) | (None, true) => Some(PermState::Granted),
        (Some(PermState::Granted), false) => Some(PermState::GrantedStale),
        _ => None,
    };
    if skipped_because.is_some() {
        return Ok(RepairAccessibilityResult {
            reset_performed: false,
            prompt_shown: false,
            entry_registered: true,
            skipped_because,
        });
    }

    reset(bundle_id)?;
    // Always ask macOS to show the prompt. The trust it returns is the
    // *current* one, not whether the user accepted, so it is no verdict.
    prompt();
    let mut registered = wait_for_accessibility_entry(&mut fresh, &mut sleep);
    if registered == Some(false) {
        tracing::warn!("No Accessibility row after the prompt; prompting once more");
        prompt();
        registered = wait_for_accessibility_entry(&mut fresh, &mut sleep);
    }
    Ok(RepairAccessibilityResult {
        reset_performed: true,
        prompt_shown: true,
        entry_registered: registered != Some(false),
        skipped_because: None,
    })
}

/// `Some(true)` once TCC answers anything but "not determined", `Some(false)`
/// when it still has no row at the end of the budget, `None` when the fresh
/// reader cannot answer at all (no SPI, no bundle): that is no verdict.
fn wait_for_accessibility_entry(
    fresh: &mut impl FnMut() -> Option<PermState>,
    sleep: &mut impl FnMut(Duration),
) -> Option<bool> {
    let polls = REPAIR_ENTRY_BUDGET.as_millis() / REPAIR_ENTRY_POLL.as_millis();
    for poll in 0..=polls {
        if fresh()? != PermState::Unknown {
            return Some(true);
        }
        if poll < polls {
            sleep(REPAIR_ENTRY_POLL);
        }
    }
    Some(false)
}

fn tccutil_reset_service(service: &str, bundle_id: &str) -> Result<(), String> {
    let output = std::process::Command::new("tccutil")
        .args(["reset", service, bundle_id])
        .output()
        .map_err(|e| format!("Failed to run tccutil: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let code = output.status.code().unwrap_or(-1);
    tracing::error!(bundle_id, service, code, %stderr, "tccutil reset failed");
    Err(if stderr.is_empty() {
        format!("tccutil reset {service} failed (exit {code})")
    } else {
        format!("tccutil reset {service} failed (exit {code}): {stderr}")
    })
}

// --- Microphone ---

/// Read-only TCC status via `AVCaptureDevice`, no prompt. Lets `request`
/// tell "the user already said no" apart from "hasn't been asked yet",
/// which the probe alone can't do.
#[cfg(target_os = "macos")]
fn microphone_authorization_status() -> PermState {
    use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};

    // Falling back to Unknown (rather than panicking) keeps a missing symbol
    // from taking down a permission check: the caller just probes instead.
    let Some(media_type) = (unsafe { AVMediaTypeAudio }) else {
        return PermState::Unknown;
    };
    match unsafe { AVCaptureDevice::authorizationStatusForMediaType(media_type) } {
        AVAuthorizationStatus::NotDetermined => PermState::Unknown,
        AVAuthorizationStatus::Authorized => PermState::Granted,
        // Restricted (parental controls/MDM) can't be changed from the app
        // either, so it gets the same treatment as an explicit deny.
        _ => PermState::Denied,
    }
}

#[cfg(not(target_os = "macos"))]
fn microphone_authorization_status() -> PermState {
    PermState::Unknown
}

#[cfg(target_os = "macos")]
fn open_microphone_settings() {
    let _ = std::process::Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone")
        .spawn();
}

#[cfg(not(target_os = "macos"))]
fn open_microphone_settings() {}

/// `Denied` also covers `Restricted` (parental controls, MDM): macOS never
/// re-prompts once it has an answer, so the only move left is the pane.
///
/// `request_access` returns `None` when the completion block never reported:
/// a dialog left open on screen is not a refusal, so that becomes `Unknown`
/// and the panel's poll settles it once the user answers.
fn request_microphone_with(
    status: impl FnOnce() -> PermState,
    open_settings: impl FnOnce(),
    request_access: impl FnOnce() -> Option<bool>,
    has_device: impl FnOnce() -> bool,
) -> PermState {
    match status() {
        PermState::Granted => granted_or_no_device(has_device),
        PermState::Denied => {
            open_settings();
            PermState::Denied
        }
        PermState::Unknown
        | PermState::Unsupported
        | PermState::NoDevice
        | PermState::GrantedStale => match request_access() {
            Some(true) => granted_or_no_device(has_device),
            Some(false) => PermState::Denied,
            None => PermState::Unknown,
        },
    }
}

/// TCC access and a usable input device are different problems with
/// different fixes, so a grant with nothing plugged in is not `Granted`.
fn granted_or_no_device(has_device: impl FnOnce() -> bool) -> PermState {
    if has_device() {
        PermState::Granted
    } else {
        PermState::NoDevice
    }
}

fn has_microphone_device() -> bool {
    use cpal::traits::HostTrait;
    cpal::default_host().default_input_device().is_some()
}

fn request_microphone() -> PermState {
    request_microphone_with(
        microphone_authorization_status,
        open_microphone_settings,
        || {
            let answer = request_microphone_access();
            if answer == Some(true) {
                MICROPHONE_GRANT_OBSERVED.store(true, Ordering::Relaxed);
            }
            answer
        },
        has_microphone_device,
    )
}

/// The native prompt, and the only in-process event that reports its answer.
/// `None` means no answer came back: the prompt could not be raised, or the
/// user walked away from an open dialog.
///
/// Going through the CoreAudio HAL instead (opening an input stream) raises
/// the same dialog but leaves AVFoundation's cached status untouched, so the
/// process keeps reading `NotDetermined` for the rest of its life.
#[cfg(target_os = "macos")]
fn request_microphone_access() -> Option<bool> {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_av_foundation::{AVCaptureDevice, AVMediaTypeAudio};

    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    // A TCC request has to be raised from the main thread (SOU-122), and
    // `request` runs on a blocking pool thread. Only the call hops: it
    // returns as soon as the dialog is up, and the completion block fires
    // later on an arbitrary queue.
    let asked = on_main(move || unsafe {
        let Some(media_type) = AVMediaTypeAudio else {
            return false;
        };
        let block = RcBlock::new(move |granted: Bool| {
            let _ = tx.send(granted.as_bool());
        });
        AVCaptureDevice::requestAccessForMediaType_completionHandler(media_type, &block);
        true
    });
    if !asked {
        return None;
    }
    // Generous: the user may leave the dialog on screen. A timeout is not a
    // refusal, so it answers `None` and the panel's poll settles the row.
    rx.recv_timeout(Duration::from_secs(300)).ok()
}

#[cfg(not(target_os = "macos"))]
fn request_microphone_access() -> Option<bool> {
    None
}

// --- System audio (kTCCServiceAudioCapture) ---

/// `TCCAccessPreflight(service, NULL)`, from the private TCC framework.
/// CoreAudio ships no permission query for process taps, so this SPI is the
/// only way to read the status without mounting one. It is **not** live on
/// every call: libTCC keeps each reply tccd does not mark `do_not_cache`,
/// and tccd marks only "allowed" ones, so a "denied" or "not determined"
/// can be served from this process's memory long after it changed
/// (measured on macOS 27, SOU-308). A "granted" answer is fresh, but it is
/// TCC's verdict for the app, not this process's AX trust: for
/// Accessibility the two can disagree (SOU-329, see `accessibility_granted`).
#[cfg(all(target_os = "macos", feature = "private-tcc"))]
fn tcc_preflight(service: &str) -> Option<PermState> {
    use objc2_core_foundation::{CFRetained, CFString};
    use std::ffi::c_void;
    use std::sync::OnceLock;

    type TccAccessPreflight = unsafe extern "C" fn(*const c_void, *const c_void) -> i32;

    static SYMBOL: OnceLock<Option<TccAccessPreflight>> = OnceLock::new();
    let preflight = (*SYMBOL.get_or_init(|| unsafe {
        let handle = libc::dlopen(
            c"/System/Library/PrivateFrameworks/TCC.framework/Versions/A/TCC".as_ptr(),
            libc::RTLD_LAZY,
        );
        if handle.is_null() {
            tracing::warn!("TCC.framework not loadable; falling back to the tap probe");
            return None;
        }
        let symbol = libc::dlsym(handle, c"TCCAccessPreflight".as_ptr());
        if symbol.is_null() {
            tracing::warn!("TCCAccessPreflight missing; falling back to the tap probe");
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, TccAccessPreflight>(
            symbol,
        ))
    }))?;

    let service = CFString::from_str(service);
    let raw = unsafe {
        preflight(
            CFRetained::as_ptr(&service).as_ptr().cast(),
            std::ptr::null(),
        )
    };
    tcc_preflight_state(raw)
}

#[cfg(not(all(target_os = "macos", feature = "private-tcc")))]
fn tcc_preflight(_service: &str) -> Option<PermState> {
    None
}

fn audio_capture_preflight() -> Option<PermState> {
    tcc_preflight(TCC_SERVICE_AUDIO_CAPTURE)
}

fn screen_capture_preflight() -> Option<PermState> {
    tcc_preflight(TCC_SERVICE_SCREEN_CAPTURE)
}

/// `TCCAccessRequest(service, NULL, completion)` — the AudioCap / Hyprnote
/// request path. The completion block carries the user's answer; mounting a
/// tap only raises the same dialog and then lies about the result (Create
/// ProcessTap returns `noErr` on refusal, and a brand-new Allow does not
/// deliver IO callbacks until Quit & Reopen).
///
/// **Privacy:** call only from [`request`] / the Grant button. Never from
/// [`snapshot`], setup, or any boot path — this SPI *does* prompt when the
/// status is undetermined.
#[cfg(all(target_os = "macos", feature = "private-tcc"))]
fn tcc_request(service: &str) -> Option<bool> {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_core_foundation::{CFRetained, CFString};
    use std::ffi::c_void;
    use std::sync::OnceLock;

    type TccAccessRequest =
        unsafe extern "C" fn(*const c_void, *const c_void, *mut block2::DynBlock<dyn Fn(Bool)>);

    static SYMBOL: OnceLock<Option<TccAccessRequest>> = OnceLock::new();
    let request = (*SYMBOL.get_or_init(|| unsafe {
        let handle = libc::dlopen(
            c"/System/Library/PrivateFrameworks/TCC.framework/Versions/A/TCC".as_ptr(),
            libc::RTLD_LAZY,
        );
        if handle.is_null() {
            tracing::warn!("TCC.framework not loadable; falling back to the tap probe");
            return None;
        }
        let symbol = libc::dlsym(handle, c"TCCAccessRequest".as_ptr());
        if symbol.is_null() {
            tracing::warn!("TCCAccessRequest missing; falling back to the tap probe");
            return None;
        }
        Some(std::mem::transmute::<*mut c_void, TccAccessRequest>(symbol))
    }))?;

    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    let service = service.to_string();
    // Same main-thread rule as the microphone prompt (SOU-122).
    let asked = on_main(move || {
        let service = CFString::from_str(&service);
        let block = RcBlock::new(move |granted: Bool| {
            let _ = tx.send(granted.as_bool());
        });
        unsafe {
            request(
                CFRetained::as_ptr(&service).as_ptr().cast(),
                std::ptr::null(),
                &*block as *const block2::DynBlock<dyn Fn(Bool)>
                    as *mut block2::DynBlock<dyn Fn(Bool)>,
            );
        }
        // TCC retains the block for the completion; keep our retain until
        // then so a fast denial cannot drop it under the daemon.
        std::mem::forget(block);
        true
    });
    if !asked {
        return None;
    }
    rx.recv_timeout(Duration::from_secs(300)).ok()
}

#[cfg(not(all(target_os = "macos", feature = "private-tcc")))]
fn tcc_request(_service: &str) -> Option<bool> {
    None
}

fn tcc_request_audio_capture() -> Option<bool> {
    tcc_request(TCC_SERVICE_AUDIO_CAPTURE)
}

/// AudioCap, Hyprnote and screenpipe all read the same three values out of
/// this SPI. Anything else means the contract moved, and an unknown number
/// must not be read as a verdict.
///
/// It does not validate the service name: an unknown service answers 1
/// (denied), not an out-of-range value. The only signal that the SPI itself
/// is gone is a null `dlsym`, which `tcc_preflight` handles.
#[cfg(any(test, all(target_os = "macos", feature = "private-tcc")))]
fn tcc_preflight_state(raw: i32) -> Option<PermState> {
    match raw {
        0 => Some(PermState::Granted),
        1 => Some(PermState::Denied),
        2 => Some(PermState::Unknown),
        other => {
            tracing::warn!(value = other, "Unexpected TCCAccessPreflight value");
            None
        }
    }
}

/// Mounts a tap to raise the native prompt. Fallback only when
/// `TCCAccessRequest` is missing — still **request-path only**, never a
/// status read (SOU-124 AC7).
#[cfg(target_os = "macos")]
fn probe_system_audio() -> PermState {
    use ringbuf::HeapRb;
    use ringbuf::traits::Split;

    if !system_audio_supported() {
        return PermState::Unsupported;
    }
    let (prod, _cons) = HeapRb::<f32>::new(crate::audio::mixer::MIX_RATE as usize).split();
    match crate::audio::system_tap::spawn_tap(prod, Duration::from_secs(2)) {
        Ok(_tap) => PermState::Granted, // dropping the handle tears the tap down
        Err(_) => PermState::Denied,
    }
}

#[cfg(not(target_os = "macos"))]
fn probe_system_audio() -> PermState {
    PermState::Unsupported
}

/// Raise the AudioCapture prompt via `TCCAccessRequest` (AudioCap pattern).
/// The completion block is the only in-process signal that carries the
/// user's answer. A tap probe is the fallback when the SPI is missing —
/// it can flash Granted on "Don't Allow" (CoreAudio quirk), which is why
/// the SPI path is preferred.
fn request_system_audio() -> PermState {
    request_system_audio_with(
        tcc_request_audio_capture,
        probe_system_audio,
        audio_capture_preflight,
        &SYSTEM_AUDIO_GRANT_OBSERVED,
    )
}

fn request_system_audio_with(
    tcc_request: impl FnOnce() -> Option<bool>,
    probe: impl FnOnce() -> PermState,
    preflight: impl FnOnce() -> Option<PermState>,
    observed: &AtomicBool,
) -> PermState {
    if let Some(granted) = tcc_request() {
        if granted {
            observed.store(true, Ordering::Relaxed);
            return PermState::Granted;
        }
        return PermState::Denied;
    }

    // SPI missing: raise the prompt by mounting the tap, then read preflight.
    let probed = probe();
    if probed == PermState::Unsupported {
        return probed;
    }
    let spi = preflight();
    if probed == PermState::Granted || spi == Some(PermState::Granted) {
        observed.store(true, Ordering::Relaxed);
        return PermState::Granted;
    }
    system_audio_state_with(true, || spi, || None, observed.load(Ordering::Relaxed))
}

/// Trigger the native prompt (or open Settings) for one permission and return
/// the resulting state.
pub fn request(kind: PermissionKind) -> PermState {
    match kind {
        PermissionKind::Microphone => request_microphone(),
        PermissionKind::SystemAudio => request_system_audio(),
        PermissionKind::Accessibility => {
            open_accessibility_settings();
            accessibility_status()
        }
        PermissionKind::Calendar => crate::calendar::request_access(),
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;
    use crate::constants::APP_IDENTIFIER;
    use std::cell::Cell;

    /// The onboarding UI matches on this exact string (`s === "denied"`), so
    /// a rename here would silently break the repair-permission affordance.
    #[test]
    fn perm_state_denied_serializes_snake_case() {
        let json = serde_json::to_string(&PermState::Denied).unwrap();
        assert_eq!(json, "\"denied\"");
    }

    #[test]
    fn each_permission_kind_has_its_own_settings_destination() {
        assert_eq!(
            settings_pane(PermissionKind::Microphone),
            "Privacy_Microphone"
        );
        assert_eq!(
            settings_pane(PermissionKind::SystemAudio),
            "Privacy_ScreenCapture"
        );
        assert_eq!(
            settings_pane(PermissionKind::Accessibility),
            "Privacy_Accessibility"
        );
        assert_eq!(settings_pane(PermissionKind::Calendar), "Privacy_Calendars");
    }

    // SOU-447
    #[test]
    fn only_a_macos_with_partial_access_is_asked_about_sent_keys() {
        assert!(!sent_keys_blocked_with(
            false,
            || panic!("asked"),
            || panic!("asked")
        ));
        assert!(!sent_keys_blocked_with(true, || true, || panic!("asked")));
    }

    // SOU-447
    #[test]
    fn a_fresh_process_decides_when_this_one_says_sent_keys_are_blocked() {
        let blocked = |fresh| sent_keys_blocked_with(true, || false, || fresh);
        assert!(!blocked(Some(PermState::Granted)), "allowed since launch");
        assert!(blocked(Some(PermState::Denied)));
        assert!(blocked(None), "no fresh answer");
    }

    #[test]
    fn the_sent_keys_helper_runs_only_on_its_exact_argument() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let arg = SENT_KEYS_PREFLIGHT_HELPER_ARG;
        assert!(is_sent_keys_helper(&args(&["souffle", arg])));
        assert!(!is_sent_keys_helper(&args(&["souffle", arg, "extra"])));
        assert!(!is_sent_keys_helper(&args(&["souffle"])));
        assert_eq!(sent_keys_state(true), PermState::Granted);
        assert_eq!(sent_keys_state(false), PermState::Denied);
    }

    #[test]
    fn on_main_runs_inline_when_already_on_the_main_thread() {
        // cargo test worker threads have no dispatch runloop. Hopping
        // (`already_main: false`) would hang; the production path uses
        // `pthread_main_np` so a test must only exercise the inline arm.
        let ran = std::sync::atomic::AtomicBool::new(false);
        on_main_with(true, || {
            ran.store(true, std::sync::atomic::Ordering::SeqCst)
        });
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn tcc_prompt_runs_before_the_settings_pane_opens() {
        use std::cell::RefCell;
        let order = RefCell::new(Vec::new());
        prompt_then_open_settings(
            || order.borrow_mut().push("prompt"),
            || order.borrow_mut().push("wait"),
            || order.borrow_mut().push("open"),
        );
        assert_eq!(
            *order.borrow(),
            ["prompt", "wait", "open"],
            "System Settings must not open in the same turn as the TCC insert"
        );
    }

    fn counted<'a, T: Copy + 'a>(calls: &'a Cell<u32>, value: T) -> impl FnOnce() -> T + 'a {
        move || {
            calls.set(calls.get() + 1);
            value
        }
    }

    // SOU-329: paste goes through Enigo, which checks this process's AX
    // trust. A TCC grant alone must never read as Granted.
    #[test]
    fn a_tcc_grant_without_in_process_trust_is_not_granted() {
        assert_eq!(
            accessibility_status_with(|| false, || Some(PermState::Granted), false),
            PermState::GrantedStale
        );
        for fresh in [Some(PermState::Denied), Some(PermState::Unknown), None] {
            assert_eq!(
                accessibility_status_with(|| false, || fresh, false),
                PermState::Denied,
                "fresh {fresh:?}"
            );
        }
    }

    #[test]
    fn a_trusted_process_is_granted_without_spawning_the_helper() {
        let helper_calls = Cell::new(0);
        assert_eq!(
            accessibility_status_with(
                || true,
                counted(&helper_calls, Some(PermState::Denied)),
                false
            ),
            PermState::Granted
        );
        assert_eq!(helper_calls.get(), 0);
    }

    #[test]
    fn after_a_reset_a_cached_ax_yes_needs_the_helper_to_agree() {
        assert_eq!(
            accessibility_status_with(|| true, || Some(PermState::Unknown), true),
            PermState::Denied,
            "the row was deleted"
        );
        assert_eq!(
            accessibility_status_with(|| true, || Some(PermState::Granted), true),
            PermState::Granted
        );
        assert_eq!(
            accessibility_status_with(|| true, || None, true),
            PermState::Granted,
            "no reader, no reason to doubt AX"
        );
    }

    // SOU-308 AC6: the tap makes its own TCC request, so it follows TCC
    // even while the in-process AX cache is behind.
    #[test]
    fn the_shortcut_tap_follows_tcc_while_paste_follows_ax() {
        let stale = accessibility_status_with(|| false, || Some(PermState::Granted), false);
        assert_ne!(stale, PermState::Denied, "the tap may install");
        assert_ne!(stale, PermState::Granted, "paste must not run");
    }

    // SOU-308: libTCC never caches a "granted" reply, so it needs no helper;
    // any other in-process answer can be a cached leftover from before the
    // first toggle committed, and a fresh process decides.
    #[test]
    fn accessibility_state_rereads_every_answer_short_of_granted() {
        let helper_calls = Cell::new(0);
        assert_eq!(
            accessibility_state_with(
                Some(PermState::Granted),
                counted(&helper_calls, Some(PermState::Denied)),
                false
            ),
            Some(PermState::Granted)
        );
        assert_eq!(
            accessibility_state_with(
                None,
                counted(&helper_calls, Some(PermState::Granted)),
                false
            ),
            None,
            "no SPI in process means none in the helper either"
        );
        assert_eq!(helper_calls.get(), 0);

        for cached in [PermState::Denied, PermState::Unknown] {
            assert_eq!(
                accessibility_state_with(
                    Some(cached),
                    counted(&helper_calls, Some(PermState::Granted)),
                    false
                ),
                Some(PermState::Granted),
                "cached {cached:?}"
            );
        }
        assert_eq!(
            accessibility_state_with(
                Some(PermState::Unknown),
                counted(&helper_calls, Some(PermState::Denied)),
                false
            ),
            Some(PermState::Denied)
        );
        assert_eq!(helper_calls.get(), 3);
    }

    #[test]
    fn a_helper_that_cannot_answer_keeps_the_in_process_value() {
        for cached in [PermState::Denied, PermState::Unknown] {
            assert_eq!(
                accessibility_state_with(Some(cached), || None, false),
                Some(cached)
            );
        }
    }

    // SOU-329: after a reset the in-process answer describes a deleted row,
    // so only the helper is believed, even for "granted".
    #[test]
    fn the_in_process_preflight_is_ignored_after_a_reset() {
        let helper_calls = Cell::new(0);
        assert_eq!(
            accessibility_state_with(
                Some(PermState::Granted),
                counted(&helper_calls, Some(PermState::Unknown)),
                true
            ),
            Some(PermState::Unknown)
        );
        assert_eq!(
            accessibility_state_with(Some(PermState::Denied), || None, true),
            None,
            "a helper with no answer leaves no verdict, not the stale one"
        );
        assert_eq!(helper_calls.get(), 1);
    }

    #[test]
    fn preflight_helper_exit_codes_round_trip_and_reject_foreign_codes() {
        for state in [PermState::Granted, PermState::Denied, PermState::Unknown] {
            assert_eq!(
                preflight_state_from_exit(Some(preflight_exit_code(Some(state)))),
                Some(state)
            );
        }
        assert_eq!(preflight_exit_code(None), PREFLIGHT_EXIT_UNAVAILABLE);
        // Raw SPI values, clap's 1/2, a panic's 101, and a signal (no code)
        // must never be read as a verdict.
        for code in [
            Some(PREFLIGHT_EXIT_UNAVAILABLE),
            Some(0),
            Some(1),
            Some(2),
            Some(101),
            None,
        ] {
            assert_eq!(preflight_state_from_exit(code), None, "code {code:?}");
        }
    }

    #[test]
    fn preflight_helper_runs_only_on_its_exact_argument() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for (helper_arg, service) in [
            (
                ACCESSIBILITY_PREFLIGHT_HELPER_ARG,
                TCC_SERVICE_ACCESSIBILITY,
            ),
            (
                AUDIO_CAPTURE_PREFLIGHT_HELPER_ARG,
                TCC_SERVICE_AUDIO_CAPTURE,
            ),
            (MICROPHONE_PREFLIGHT_HELPER_ARG, TCC_SERVICE_MICROPHONE),
        ] {
            assert_eq!(
                preflight_helper_service(&args(&["souffle", helper_arg])),
                Some(service)
            );
            for list in [
                &["souffle", helper_arg, "extra"][..],
                &[helper_arg],
                &["souffle", "run", helper_arg],
            ] {
                assert_eq!(try_run_preflight_helper(&args(list)), None, "{list:?}");
            }
        }
        for list in [
            &["souffle"][..],
            &["souffle", "-psn_0_123456"],
            &["souffle", "--internal-tcc-preflight"],
            &["souffle", "--internal-tcc-preflight-audio"],
        ] {
            assert_eq!(try_run_preflight_helper(&args(list)), None, "{list:?}");
        }
    }

    // SOU-298: with no TCC record, macOS's own alert carries the "Open
    // System Settings" button, so Grant must not open the pane on top of
    // it. Every other state keeps the prompt-then-open path (SOU-116 AC5).
    #[test]
    fn grant_opens_the_pane_only_when_macos_shows_no_alert() {
        use std::cell::RefCell;
        let run = |before: Option<PermState>, protection_override: bool| {
            let order = RefCell::new(Vec::new());
            request_accessibility_with(
                before,
                protection_override,
                || order.borrow_mut().push("prompt"),
                || order.borrow_mut().push("wait"),
                || order.borrow_mut().push("open"),
            );
            order.into_inner()
        };
        assert_eq!(run(Some(PermState::Unknown), false), ["prompt"]);
        assert_eq!(
            run(Some(PermState::Unknown), true),
            ["prompt", "wait", "open"],
            "macOS 27.3 shows no alert"
        );
        for before in [Some(PermState::Denied), Some(PermState::Granted), None] {
            assert_eq!(
                run(before, false),
                ["prompt", "wait", "open"],
                "before = {before:?}"
            );
        }
    }

    // SOU-329 risk: an ad hoc /Applications/Souffle.app next to the signed
    // Soufflé.app, both com.souffle.desktop.
    #[test]
    fn a_second_installed_copy_is_reported_but_not_the_running_one() {
        let current = Path::new("/Applications/Soufflé.app");
        let candidates = [
            PathBuf::from("/Applications/Soufflé.app"),
            PathBuf::from("/Applications/Souffle.app"),
            PathBuf::from("/Volumes/Soufflé/Soufflé.app"),
            PathBuf::from("/Users/me/.Trash/Soufflé.app"),
        ];
        assert_eq!(
            other_app_bundles(current, &candidates, |a, b| a == b),
            [PathBuf::from("/Applications/Souffle.app")]
        );
        assert!(other_app_bundles(current, &candidates[..1], |a, b| a == b).is_empty());
    }

    #[test]
    fn the_running_copy_is_recognised_by_identity_not_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("Souffl\u{e9}.app");
        std::fs::create_dir(&bundle).unwrap();
        let alias = dir.path().join("alias.app");
        std::os::unix::fs::symlink(&bundle, &alias).unwrap();
        assert!(same_file(&bundle, &alias));
        assert!(!same_file(&bundle, dir.path()));
        assert!(other_app_bundles(&bundle, &[alias], same_file).is_empty());
    }

    #[test]
    fn app_bundle_path_walks_contents_macos() {
        let exe = Path::new("/tmp/Soufflé.app/Contents/MacOS/souffle");
        assert_eq!(
            app_bundle_path_from_exe(exe),
            Some(Path::new("/tmp/Soufflé.app"))
        );
    }

    #[test]
    fn app_bundle_path_rejects_a_bare_debug_binary() {
        assert_eq!(
            app_bundle_path_from_exe(Path::new("/tmp/target/debug/souffle")),
            None
        );
        assert_eq!(
            app_bundle_path_from_exe(Path::new("/tmp/Soufflé.app/Contents/MacOS")),
            None,
            "the MacOS directory itself is not the executable"
        );
    }

    /// The app never asks for Input Monitoring, but `CGEventTap::new` still
    /// makes macOS raise a ListenEvent access request for this process (a
    /// tap at the HID location asks for both listen and post rights). A TCC
    /// request with no usage string is refused out of hand, so the key stays.
    #[test]
    fn info_plist_declares_input_monitoring_usage() {
        let plist = std::fs::read_to_string(format!("{}/Info.plist", env!("CARGO_MANIFEST_DIR")))
            .expect("app/Info.plist");
        assert!(
            plist.contains("<key>NSInputMonitoringUsageDescription</key>"),
            "the native shortcut tap makes macOS ask for ListenEvent on our behalf"
        );
        assert!(
            plist.contains("keyboard and mouse events"),
            "usage string should describe what the tap reads"
        );
    }

    /// `NoDevice` must serialize to its own value, distinct from `Denied`:
    /// the two need different instructions in the UI (plug in a mic vs.
    /// open System Settings), so they can't collapse to the same state.
    #[test]
    fn perm_state_no_device_is_distinct_from_denied() {
        let no_device = serde_json::to_string(&PermState::NoDevice).unwrap();
        let denied = serde_json::to_string(&PermState::Denied).unwrap();
        assert_ne!(no_device, denied);
        assert_eq!(no_device, "\"no_device\"");
    }

    /// AC4: a settled `Denied` (or `Restricted`) opens Settings and must NOT
    /// ask again. macOS never re-prompts after an answer, so a request would
    /// return the same verdict without showing anything.
    #[test]
    fn denied_opens_settings_without_asking() {
        let opened = Cell::new(false);
        let asked = Cell::new(false);

        let result = request_microphone_with(
            || PermState::Denied,
            || opened.set(true),
            || {
                asked.set(true);
                Some(true)
            },
            || true,
        );

        assert_eq!(result, PermState::Denied);
        assert!(opened.get(), "Denied must open System Settings");
        assert!(!asked.get(), "Denied must not request access");
    }

    /// AC3: `NotDetermined` (modeled as `Unknown` here) goes through
    /// `requestAccess`, and the completion block's answer is the verdict.
    #[test]
    fn not_determined_requests_access_without_opening_settings() {
        let opened = Cell::new(false);
        let asked = Cell::new(false);

        let result = request_microphone_with(
            || PermState::Unknown,
            || opened.set(true),
            || {
                asked.set(true);
                Some(true)
            },
            || true,
        );

        assert_eq!(result, PermState::Granted);
        assert!(!opened.get(), "NotDetermined must not open Settings");
        assert!(asked.get(), "NotDetermined must request access");
    }

    #[test]
    fn a_refused_request_is_denied() {
        let result = request_microphone_with(
            || PermState::Unknown,
            || panic!("the request answers, so Settings must stay shut"),
            || Some(false),
            || true,
        );
        assert_eq!(result, PermState::Denied);
    }

    /// A dialog the user walked away from is not a refusal. Reporting Denied
    /// would paint the row red and offer System Settings for a permission
    /// that is still merely unanswered.
    #[test]
    fn a_request_that_never_answers_is_unknown_not_denied() {
        let result = request_microphone_with(
            || PermState::Unknown,
            || panic!("an unanswered prompt must not open Settings"),
            || None,
            || true,
        );
        assert_eq!(result, PermState::Unknown);
    }

    /// A grant with nothing plugged in is not a permission problem, and the
    /// UI says something else about it.
    #[test]
    fn a_grant_without_an_input_device_is_no_device() {
        let result = request_microphone_with(|| PermState::Unknown, || {}, || Some(true), || false);
        assert_eq!(result, PermState::NoDevice);
    }

    /// Already-authorized short-circuits to `Granted` without touching
    /// Settings or raising a prompt.
    #[test]
    fn granted_short_circuits() {
        let result = request_microphone_with(
            || PermState::Granted,
            || panic!("Granted must not open Settings"),
            || panic!("Granted must not request access"),
            || true,
        );
        assert_eq!(result, PermState::Granted);
    }

    /// Runs `repair_accessibility_with` against scripted helper answers and
    /// records every side effect, without sleeping.
    struct RepairRun {
        result: Result<RepairAccessibilityResult, String>,
        resets: Vec<String>,
        prompts: u32,
        slept: Duration,
        helper_reads: usize,
    }

    fn run_repair(
        ax_trusted: bool,
        helper: &[Option<PermState>],
        reset_result: Result<(), String>,
    ) -> RepairRun {
        let resets = std::cell::RefCell::new(Vec::new());
        let prompts = Cell::new(0);
        let slept = Cell::new(Duration::ZERO);
        let reads = Cell::new(0usize);
        let result = repair_accessibility_with(
            APP_IDENTIFIER,
            || ax_trusted,
            || {
                let index = reads.get();
                reads.set(index + 1);
                // The last scripted answer repeats, like a row that stays put.
                helper[index.min(helper.len() - 1)]
            },
            |id| {
                resets.borrow_mut().push(id.to_string());
                reset_result
            },
            || prompts.set(prompts.get() + 1),
            |pause| slept.set(slept.get() + pause),
        );
        RepairRun {
            result,
            resets: resets.into_inner(),
            prompts: prompts.get(),
            slept: slept.get(),
            helper_reads: reads.get(),
        }
    }

    // SOU-329 P1: the first repair reset a row tccd was still granting.
    #[test]
    fn a_healthy_permission_is_not_reset() {
        let run = run_repair(true, &[Some(PermState::Granted)], Ok(()));
        let result = run.result.unwrap();
        assert!(!result.reset_performed);
        assert!(!result.prompt_shown);
        assert_eq!(result.skipped_because, Some(PermState::Granted));
        assert!(run.resets.is_empty());
        assert_eq!(run.prompts, 0);
    }

    #[test]
    fn a_grant_this_process_has_not_seen_asks_for_a_relaunch_not_a_reset() {
        let run = run_repair(false, &[Some(PermState::Granted)], Ok(()));
        let result = run.result.unwrap();
        assert!(!result.reset_performed);
        assert_eq!(result.skipped_because, Some(PermState::GrantedStale));
        assert!(run.resets.is_empty());
    }

    #[test]
    fn repair_reports_reset_not_denied_when_ax_is_still_false() {
        // The row is back (as "off") on the first read after the prompt.
        let run = run_repair(
            false,
            &[Some(PermState::Denied), Some(PermState::Denied)],
            Ok(()),
        );
        let result = run
            .result
            .expect("successful tccutil must not become an error");
        assert!(result.reset_performed);
        assert!(result.prompt_shown);
        assert!(result.entry_registered);
        assert_eq!(result.skipped_because, None);
        assert_eq!(run.resets, [APP_IDENTIFIER]);
        assert_eq!(run.prompts, 1);
        assert_eq!(run.slept, Duration::ZERO);
    }

    #[test]
    fn repair_waits_for_the_row_and_stops_as_soon_as_it_appears() {
        let run = run_repair(
            false,
            &[
                Some(PermState::Denied),
                Some(PermState::Unknown),
                Some(PermState::Unknown),
                Some(PermState::Denied),
            ],
            Ok(()),
        );
        assert!(run.result.unwrap().entry_registered);
        assert_eq!(run.prompts, 1, "a row that shows up needs no second prompt");
        assert_eq!(run.slept, REPAIR_ENTRY_POLL * 2);
    }

    // SOU-329 P3: once macOS did not recreate the row for a whole minute.
    #[test]
    fn a_row_that_never_comes_back_is_reported_after_exactly_one_reprompt() {
        let run = run_repair(
            false,
            &[Some(PermState::Denied), Some(PermState::Unknown)],
            Ok(()),
        );
        let result = run.result.unwrap();
        assert!(result.reset_performed);
        assert!(!result.entry_registered);
        assert_eq!(run.prompts, 2, "one prompt, then exactly one more");
        assert_eq!(run.resets.len(), 1, "never a second reset");
        assert_eq!(run.slept, REPAIR_ENTRY_BUDGET * 2, "bounded by two budgets");
    }

    #[test]
    fn a_reader_that_cannot_answer_is_no_verdict_and_no_reprompt() {
        let run = run_repair(false, &[None], Ok(()));
        let result = run.result.unwrap();
        assert!(
            result.reset_performed,
            "without TCC's view, keep the old repair"
        );
        assert!(result.entry_registered);
        assert_eq!(run.prompts, 1);
        assert_eq!(run.helper_reads, 2, "one read before, one after");
        assert_eq!(run.slept, Duration::ZERO);
    }

    #[test]
    fn a_trusted_process_without_a_reader_has_nothing_to_repair() {
        let run = run_repair(true, &[None], Ok(()));
        assert_eq!(
            run.result.unwrap().skipped_because,
            Some(PermState::Granted)
        );
        assert!(run.resets.is_empty());
    }

    #[test]
    fn repair_surfaces_tccutil_failure_and_skips_the_prompt() {
        let run = run_repair(
            false,
            &[Some(PermState::Denied)],
            Err("tccutil reset Accessibility failed (exit 64): No such bundle identifier".into()),
        );
        let err = run
            .result
            .expect_err("a failed reset must not look like success");
        assert!(err.contains("64"), "{err}");
        assert_eq!(run.prompts, 0, "do not prompt after a failed reset");
    }

    #[test]
    fn repair_uses_the_app_bundle_id() {
        let run = run_repair(false, &[Some(PermState::Denied)], Ok(()));
        assert_eq!(run.resets, [APP_IDENTIFIER]);
        assert_eq!(APP_IDENTIFIER, "com.souffle.desktop");
    }

    #[test]
    fn microphone_snapshot_prefers_the_live_status_when_the_os_has_decided() {
        assert_eq!(
            microphone_snapshot_state(PermState::Denied, true),
            PermState::Denied,
            "a revoke read on this process must beat a grant seen earlier"
        );
        assert_eq!(
            microphone_snapshot_state(PermState::Granted, false),
            PermState::Granted
        );
    }

    /// SOU-367: macOS keeps the refusal it gave this process. A fresh one
    /// tells a grant given since, which only a relaunch makes effective.
    #[test]
    fn a_microphone_grant_this_process_missed_asks_for_a_relaunch() {
        let refused_then = |fresh| microphone_status_with(PermState::Denied, || fresh);
        assert_eq!(
            refused_then(Some(PermState::Granted)),
            PermState::GrantedStale
        );
        for fresh in [Some(PermState::Denied), Some(PermState::Unknown), None] {
            assert_eq!(refused_then(fresh), PermState::Denied, "{fresh:?}");
        }
        for settled in [PermState::Granted, PermState::Unknown] {
            let status = microphone_status_with(settled, || panic!("only a refusal is re-read"));
            assert_eq!(status, settled);
        }
    }

    /// AC5: the reported failure was a process that read NotDetermined two
    /// seconds before the user granted the permission and kept returning it
    /// from the AVFoundation cache, so the row showed "Grant" forever. A
    /// grant the request callback reported wins over that stale read.
    #[test]
    fn microphone_snapshot_uses_a_grant_this_process_observed() {
        assert_eq!(
            microphone_snapshot_state(PermState::Unknown, true),
            PermState::Granted
        );
        assert_eq!(
            microphone_snapshot_state(PermState::Unknown, false),
            PermState::Unknown
        );
    }

    /// AC6: the two permission rows are gone from the code, and a database
    /// still carrying them opens and reads back like any other.
    #[test]
    fn a_database_carrying_the_removed_permission_rows_still_loads() {
        let (db, dir) = crate::test_helpers::fixtures::test_db();
        db.set_setting("microphone_permission", "\"granted\"")
            .unwrap();
        db.set_setting("system_audio_permission", "\"denied\"")
            .unwrap();
        drop(db);

        let db = crate::db::Database::open(&dir.path().join("test.db"))
            .expect("a database holding the old permission rows must still open");
        let settings = db.get_all_settings().expect("settings must read back");
        assert!(
            settings
                .iter()
                .any(|(key, _)| key == "microphone_permission"),
            "the rows are left in place, just unread"
        );
    }

    /// AC7: the SPI answers on its own, and its verdict is the row.
    #[test]
    fn system_audio_reads_the_tcc_preflight_without_mounting_a_tap() {
        for (raw, expected) in [
            (PermState::Granted, PermState::Granted),
            (PermState::Denied, PermState::Denied),
            (PermState::Unknown, PermState::Unknown),
        ] {
            assert_eq!(
                system_audio_state_with(true, || Some(raw), || None, false),
                expected
            );
        }
    }

    /// SOU-309: libTCC never caches a "granted" reply, so it needs no helper.
    /// Any other in-process answer can be a cached leftover, and a fresh
    /// process decides.
    #[test]
    fn system_audio_rereads_every_answer_short_of_granted() {
        let helper_calls = Cell::new(0);
        for observed in [false, true] {
            assert_eq!(
                system_audio_state_with(
                    true,
                    || Some(PermState::Granted),
                    counted(&helper_calls, Some(PermState::Denied)),
                    observed
                ),
                PermState::Granted
            );
        }
        assert_eq!(helper_calls.get(), 0, "a grant spawns nothing");

        for cached in [PermState::Denied, PermState::Unknown] {
            assert_eq!(
                system_audio_state_with(
                    true,
                    || Some(cached),
                    counted(&helper_calls, Some(PermState::Granted)),
                    false
                ),
                PermState::Granted,
                "cached {cached:?}"
            );
        }
        assert_eq!(
            system_audio_state_with(
                true,
                || Some(PermState::Unknown),
                counted(&helper_calls, Some(PermState::Denied)),
                false
            ),
            PermState::Denied
        );
        assert_eq!(helper_calls.get(), 3);
    }

    #[test]
    fn a_system_audio_helper_that_cannot_answer_keeps_the_in_process_value() {
        for cached in [PermState::Denied, PermState::Unknown] {
            assert_eq!(
                system_audio_state_with(true, || Some(cached), || None, false),
                cached
            );
        }
    }

    #[test]
    fn only_a_fresh_refusal_without_screen_access_counts_as_refused() {
        use PermState::{Denied, Granted, Unknown};

        for (in_process, fresh, screen, refused) in [
            (Some(Denied), Some(Denied), Some(Denied), true),
            (Some(Unknown), Some(Denied), Some(Unknown), true),
            (Some(Denied), Some(Denied), None, true),
            (Some(Denied), Some(Denied), Some(Granted), false),
            (Some(Denied), Some(Granted), Some(Denied), false),
            (Some(Denied), Some(Unknown), Some(Denied), false),
            (Some(Denied), None, Some(Denied), false),
            (Some(Unknown), Some(Unknown), Some(Unknown), false),
        ] {
            assert_eq!(
                system_audio_refused_with(|| in_process, || fresh, || screen),
                refused,
                "in process {in_process:?}, fresh {fresh:?}, screen {screen:?}"
            );
        }
        for in_process in [Some(Granted), None] {
            assert!(
                !system_audio_refused_with(
                    || in_process,
                    || panic!("{in_process:?} starts no helper"),
                    || None
                ),
                "{in_process:?}"
            );
        }
    }

    #[test]
    fn a_permission_read_that_hangs_is_not_a_refusal() {
        let (_never, wait) = std::sync::mpsc::channel::<()>();
        assert!(!refused_within(Duration::from_millis(20), move || {
            let _ = wait.recv();
            true
        }));
        assert!(refused_within(Duration::from_secs(5), || true));
    }

    /// AC8: a missing `TCCAccessPreflight` reads as "not determined". It must
    /// not fall back to the tap: a read that mounts a tap blocks the poll for
    /// two seconds and raises the prompt the user never asked for.
    #[test]
    fn system_audio_without_the_spi_reads_unknown_and_never_probes() {
        assert_eq!(
            system_audio_state_with(
                true,
                || None,
                || panic!("no SPI in process means none in the helper either"),
                false
            ),
            PermState::Unknown,
            "a null dlsym must degrade to Unknown, not panic and not probe"
        );
    }

    /// The cases no read can answer: no SPI, or a refusal no fresh process
    /// could re-read, while this process saw the grant itself. Without this
    /// the row would stick on "Grant" forever (SOU-120), or bounce back to it
    /// on a false Denied after an Accessibility round-trip while
    /// CreateProcessTap still succeeded (SOU-130).
    #[test]
    fn system_audio_uses_a_grant_this_process_observed_when_nothing_fresh_answers() {
        assert_eq!(
            system_audio_state_with(
                true,
                || None,
                || panic!("no SPI in process means none in the helper either"),
                true
            ),
            PermState::Granted
        );
        for cached in [PermState::Unknown, PermState::Denied] {
            assert_eq!(
                system_audio_state_with(true, || Some(cached), || None, true),
                PermState::Granted,
                "an observed grant must survive an unverified SPI {cached:?}"
            );
        }
    }

    /// SOU-309 AC2: a fresh answer is TCC's current verdict, so it beats a
    /// grant this process observed earlier in the session.
    #[test]
    fn a_fresh_system_audio_refusal_beats_an_observed_grant() {
        for fresh in [PermState::Denied, PermState::Unknown] {
            assert_eq!(
                system_audio_state_with(true, || Some(PermState::Denied), || Some(fresh), true),
                fresh
            );
        }
        assert_eq!(
            system_audio_state_with(
                true,
                || Some(PermState::Denied),
                || Some(PermState::Granted),
                true
            ),
            PermState::Granted
        );
    }

    /// Re-click after the Accessibility bounce: SPI says Denied, but this
    /// process already stored the grant. Must return Granted or the button
    /// stays on Grant forever while the tap still mounts.
    #[test]
    fn a_reclick_after_a_false_spi_denied_still_returns_granted() {
        let observed = AtomicBool::new(true);
        assert_eq!(
            request_system_audio_with(
                || None, // no TCCAccessRequest; fall through
                || PermState::Granted,
                || Some(PermState::Denied),
                &observed
            ),
            PermState::Granted
        );
    }

    /// `TCCAccessRequest`'s completion block is the grant (AudioCap pattern).
    /// A false SPI Denied must not matter once the block said yes.
    #[test]
    fn tcc_access_request_yes_is_granted_even_when_preflight_would_deny() {
        let observed = AtomicBool::new(false);
        assert_eq!(
            request_system_audio_with(
                || Some(true),
                || panic!("TCCAccessRequest answered; must not mount a tap"),
                || panic!("TCCAccessRequest answered; must not preflight"),
                &observed
            ),
            PermState::Granted
        );
        assert!(observed.load(Ordering::Relaxed));
    }

    /// `TCCAccessRequest` said no — Don't Allow. Probe must not run.
    #[test]
    fn tcc_access_request_no_is_denied_without_probing() {
        let observed = AtomicBool::new(false);
        assert_eq!(
            request_system_audio_with(
                || Some(false),
                || panic!("TCCAccessRequest answered; must not mount a tap"),
                || panic!("TCCAccessRequest answered; must not preflight"),
                &observed
            ),
            PermState::Denied
        );
        assert!(!observed.load(Ordering::Relaxed));
    }

    /// Fallback when `TCCAccessRequest` is missing: a live probe (or an
    /// honest SPI Granted) sets observed.
    #[test]
    fn fallback_probe_grant_is_observed_when_request_spi_is_missing() {
        let observed = AtomicBool::new(false);
        assert_eq!(
            request_system_audio_with(
                || None,
                || PermState::Granted,
                || Some(PermState::Denied),
                &observed
            ),
            PermState::Granted
        );
        assert!(observed.load(Ordering::Relaxed));
    }

    /// With no SPI the probe is all there is, and an unsupported OS is not
    /// asked at all.
    #[test]
    fn system_audio_request_falls_back_to_the_probe_and_skips_unsupported() {
        let observed = AtomicBool::new(false);
        assert_eq!(
            request_system_audio_with(|| None, || PermState::Granted, || None, &observed),
            PermState::Granted
        );
        assert!(observed.load(Ordering::Relaxed));
        let observed = AtomicBool::new(false);
        assert_eq!(
            request_system_audio_with(
                || None,
                || PermState::Unsupported,
                || panic!("an unsupported OS must not be preflighted"),
                &observed
            ),
            PermState::Unsupported
        );
    }

    #[test]
    fn system_audio_stays_unsupported_before_macos_14_4() {
        assert_eq!(
            system_audio_state_with(
                false,
                || panic!("an unsupported OS must not be asked"),
                || panic!("an unsupported OS must not spawn a helper"),
                true
            ),
            PermState::Unsupported
        );
    }

    /// 0/1/2 is the mapping AudioCap, Hyprnote and screenpipe agree on.
    #[test]
    fn tcc_preflight_values_map_to_states() {
        assert_eq!(tcc_preflight_state(0), Some(PermState::Granted));
        assert_eq!(tcc_preflight_state(1), Some(PermState::Denied));
        assert_eq!(tcc_preflight_state(2), Some(PermState::Unknown));
        assert_eq!(
            tcc_preflight_state(-1),
            None,
            "an unknown value must fall back, not be read as a verdict"
        );
    }
}
