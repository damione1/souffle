//! One-shot "is a meeting app capturing the microphone right now?" probe.
//!
//! The calendar scheduler needs this answer at most once a minute, inside the
//! auto-start window of an event that has not been nudged yet. Reading it from
//! CoreAudio's per-process object list costs a few property reads and opens no
//! IO context, which matters: starting an IOProc (what a process tap needs)
//! makes coreaudiod raise `PreventUserIdleSystemSleep` on our behalf for as
//! long as the stream lives, so the previous streaming probe kept the machine
//! awake for the whole duration of every calendar event.
//!
//! `kAudioDevicePropertyDeviceIsRunningSomewhere` is deliberately not used
//! here: it reports any open stream on the device, including a silent one, and
//! says nothing about which app owns it.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Bundle ids treated as meeting / huddle clients, with their display label.
pub const KNOWN_MEETING_APPS: &[(&str, &str)] = &[
    ("us.zoom.xos", "Zoom"),
    ("com.microsoft.teams", "Microsoft Teams"),
    ("com.microsoft.teams2", "Microsoft Teams"),
    ("com.cisco.webexmeetingsapp", "Webex"),
    ("com.google.Chrome", "Google Chrome"),
    ("com.apple.FaceTime", "FaceTime"),
    ("com.hnc.Discord", "Discord"),
    ("com.tinyspeck.slackmacgap", "Slack"),
];

/// Human label for a known meeting bundle id, if any.
///
/// Matches the helper processes too: Chrome and the Electron apps open the
/// input from a child process whose bundle id extends the parent's
/// (`com.google.Chrome.helper`), and that child is the one CoreAudio lists as
/// running input.
pub fn meeting_app_label(bundle_id: &str) -> Option<&'static str> {
    KNOWN_MEETING_APPS
        .iter()
        .find(|(id, _)| bundle_id == *id || bundle_id.starts_with(&format!("{id}.")))
        .map(|(_, label)| *label)
}

/// What is holding the microphone open right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicCapture {
    /// A known meeting app, by display label.
    MeetingApp(&'static str),
    /// Something else has the default input device open. Browsers other than
    /// Chrome, and every conferencing tool not on the list, land here.
    OtherApp,
}

/// What is capturing the microphone right now, or `None` when nothing is.
///
/// Callers must not be recording themselves when they ask: Soufflé's own
/// capture would answer `OtherApp`.
pub fn mic_capture_in_progress() -> Option<MicCapture> {
    #[cfg(target_os = "macos")]
    {
        crate::platform::with_autorelease_pool(|| {
            // Per-process attribution is macOS 14.4+; the device-level answer
            // works everywhere and is the fallback when it is unavailable.
            if crate::platform::system_audio_capture_supported()
                && let Some(label) = macos::first_meeting_app_capturing_mic()
            {
                return Some(MicCapture::MeetingApp(label));
            }
            macos::default_input_is_running().then_some(MicCapture::OtherApp)
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// macOS holds the microphone of FaceTime and iPhone calls in this process,
/// outside any app.
const CALL_PROCESS: (&str, &str) = (
    "/usr/libexec/avconferenced",
    "/System/Applications/FaceTime.app",
);

/// Listens for "Siri" and the dictation of macOS, with no call going on.
const SPEECH_SERVICE: &str = "com.apple.CoreSpeech";

/// The app of each process that uses the microphone, Soufflé and the speech
/// service of macOS left out; `None` for a process that belongs to no app.
/// `None` altogether when the processes cannot be listed (before macOS 14.4),
/// or when one of them does not say whether it uses the microphone.
pub(crate) fn apps_on_microphone() -> Option<Vec<Option<PathBuf>>> {
    #[cfg(target_os = "macos")]
    {
        if !crate::platform::system_audio_capture_supported() {
            return None;
        }
        crate::platform::with_autorelease_pool(macos::apps_on_microphone)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// `None` as soon as one cannot be read: it may be the one in a call.
fn using_microphone<P: Copy>(
    processes: &[P],
    uses_it: impl Fn(P) -> Option<bool>,
) -> Option<Vec<P>> {
    let mut found = Vec::new();
    for process in processes {
        if uses_it(*process)? {
            found.push(*process);
        }
    }
    Some(found)
}

/// Soufflé itself and the speech service of macOS are not another app.
fn is_another_app(bundle_id: Option<&str>, pid: Option<i32>) -> bool {
    bundle_id != Some(SPEECH_SERVICE) && pid != i32::try_from(std::process::id()).ok()
}

/// The app a process belongs to.
pub(crate) fn app_of_process(pid: i32) -> Option<PathBuf> {
    let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is writable for the length given with it.
    let length = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    let path = path.get(..usize::try_from(length).ok()?)?;
    app_around(Path::new(OsStr::from_bytes(path)))
}

/// The outermost bundle: a browser opens the microphone from a helper app
/// inside its own.
fn app_around(executable: &Path) -> Option<PathBuf> {
    let (process, app) = CALL_PROCESS;
    if executable == Path::new(process) {
        return Some(app.into());
    }
    executable
        .ancestors()
        .filter(|path| path.extension().is_some_and(|extension| extension == "app"))
        .last()
        .map(Path::to_path_buf)
}

#[cfg(target_os = "macos")]
mod macos {
    use std::path::PathBuf;
    use std::ptr::NonNull;

    use objc2_app_kit::NSRunningApplication;
    use objc2_core_audio::{
        AudioObjectID, kAudioDevicePropertyDeviceIsRunningSomewhere,
        kAudioHardwarePropertyProcessObjectList, kAudioObjectSystemObject,
        kAudioProcessPropertyBundleID, kAudioProcessPropertyIsRunningInput,
        kAudioProcessPropertyPID,
    };
    use objc2_core_foundation::{CFRetained, CFString};

    use super::meeting_app_label;
    use crate::audio::device_watch::{audio_object_ids, get_property, global_address};

    pub(super) fn first_meeting_app_capturing_mic() -> Option<&'static str> {
        let system = kAudioObjectSystemObject as AudioObjectID;
        audio_object_ids(
            system,
            global_address(kAudioHardwarePropertyProcessObjectList),
        )
        .into_iter()
        .find_map(meeting_app_for_process)
    }

    pub(super) fn apps_on_microphone() -> Option<Vec<Option<PathBuf>>> {
        let processes = audio_object_ids(
            kAudioObjectSystemObject as AudioObjectID,
            global_address(kAudioHardwarePropertyProcessObjectList),
        );
        // The Mac always has some: none at all is a failed read.
        if processes.is_empty() {
            return None;
        }
        let on_microphone = super::using_microphone(&processes, running_input)?;
        Some(
            on_microphone
                .into_iter()
                .map(|process| (process_bundle_id(process), process_pid(process)))
                .filter(|(bundle_id, pid)| super::is_another_app(bundle_id.as_deref(), *pid))
                .map(|(_, pid)| super::app_of_process(pid?))
                .collect(),
        )
    }

    fn meeting_app_for_process(process_id: AudioObjectID) -> Option<&'static str> {
        if !process_is_running_input(process_id) {
            return None;
        }
        let bundle_id = process_bundle_id(process_id).or_else(|| bundle_id_for_pid(process_id))?;
        meeting_app_label(&bundle_id)
    }

    /// Whether the default input device has a stream running, whoever owns
    /// it. Answers "someone is on the mic" for apps the allowlist misses.
    pub(super) fn default_input_is_running() -> bool {
        let Some(device_id) = crate::audio::device_watch::default_input_device_id() else {
            return false;
        };
        let mut running: u32 = 0;
        get_property(
            device_id,
            global_address(kAudioDevicePropertyDeviceIsRunningSomewhere),
            &mut running,
        ) && running != 0
    }

    fn process_is_running_input(process_id: AudioObjectID) -> bool {
        running_input(process_id) == Some(true)
    }

    fn running_input(process_id: AudioObjectID) -> Option<bool> {
        let mut running: u32 = 0;
        get_property(
            process_id,
            global_address(kAudioProcessPropertyIsRunningInput),
            &mut running,
        )
        .then_some(running != 0)
    }

    fn process_bundle_id(process_id: AudioObjectID) -> Option<String> {
        let mut bundle_ptr: *const CFString = std::ptr::null();
        if !get_property(
            process_id,
            global_address(kAudioProcessPropertyBundleID),
            &mut bundle_ptr,
        ) {
            return None;
        }
        NonNull::new(bundle_ptr.cast_mut())
            .map(|ptr| unsafe { CFRetained::from_raw(ptr) }.to_string())
    }

    /// Some processes expose no bundle id on the audio object; fall back to
    /// resolving the pid through AppKit.
    fn bundle_id_for_pid(process_id: AudioObjectID) -> Option<String> {
        NSRunningApplication::runningApplicationWithProcessIdentifier(process_pid(process_id)?)
            .and_then(|app| app.bundleIdentifier().map(|id| id.to_string()))
    }

    fn process_pid(process_id: AudioObjectID) -> Option<i32> {
        let mut pid: i32 = 0;
        (get_property(
            process_id,
            global_address(kAudioProcessPropertyPID),
            &mut pid,
        ) && pid > 0)
            .then_some(pid)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        KNOWN_MEETING_APPS, SPEECH_SERVICE, app_around, app_of_process, is_another_app,
        meeting_app_label, mic_capture_in_progress, using_microphone,
    };

    /// SOU-440 AC12, AC13: the app that plays and the one on the microphone
    /// are compared by bundle, and both can be helpers.
    #[test]
    fn a_process_belongs_to_the_outermost_app_around_it() {
        let app = |path| app_around(Path::new(path));
        let bundle = |path| Some(Path::new(path).to_path_buf());
        assert_eq!(
            app("/Applications/Spotify.app/Contents/MacOS/Spotify"),
            bundle("/Applications/Spotify.app")
        );
        assert_eq!(
            app(
                "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Versions/A/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper"
            ),
            bundle("/Applications/Google Chrome.app")
        );
        assert_eq!(
            app("/usr/libexec/avconferenced"),
            bundle("/System/Applications/FaceTime.app")
        );
        // Safari and every web view play and listen from here.
        assert_eq!(
            app(
                "/System/Library/Frameworks/WebKit.framework/Versions/A/XPCServices/com.apple.WebKit.GPU.xpc/Contents/MacOS/com.apple.WebKit.GPU"
            ),
            None
        );
    }

    /// SOU-440 AC8, AC13.
    #[test]
    fn one_process_that_cannot_be_read_makes_the_answer_unknown() {
        let uses_it = |process| match process {
            "call" => Some(true),
            "idle" => Some(false),
            _ => None,
        };
        assert_eq!(
            using_microphone(&["idle", "call"], uses_it),
            Some(vec!["call"])
        );
        assert_eq!(using_microphone(&["idle"], uses_it), Some(vec![]));
        assert_eq!(using_microphone(&["idle", "unreadable"], uses_it), None);
    }

    /// SOU-440 AC8.
    #[test]
    fn souffle_and_the_speech_service_are_not_another_app() {
        let own = i32::try_from(std::process::id()).ok();
        assert!(!is_another_app(Some("com.souffle.desktop"), own));
        assert!(!is_another_app(Some(SPEECH_SERVICE), Some(1)));
        assert!(is_another_app(Some("us.zoom.xos"), Some(1)));
        assert!(is_another_app(None, None), "a process that says nothing");
    }

    #[test]
    fn a_process_outside_any_app_or_gone_has_none() {
        assert_eq!(app_of_process(1), None, "launchd");
        assert_eq!(app_of_process(-1), None);
    }

    #[test]
    fn known_bundles_resolve_to_labels() {
        assert_eq!(meeting_app_label("us.zoom.xos"), Some("Zoom"));
        assert_eq!(meeting_app_label("com.apple.FaceTime"), Some("FaceTime"));
        assert_eq!(meeting_app_label("com.apple.Safari"), None);
    }

    /// The process CoreAudio reports as running input is usually a helper,
    /// not the app itself.
    #[test]
    fn helper_processes_resolve_to_their_parent_app() {
        assert_eq!(
            meeting_app_label("com.google.Chrome.helper"),
            Some("Google Chrome")
        );
        assert_eq!(
            meeting_app_label("com.tinyspeck.slackmacgap.helper.renderer"),
            Some("Slack")
        );
        // A different app that merely shares a prefix must not match.
        assert_eq!(meeting_app_label("com.google.ChromeCanary"), None);
    }

    #[test]
    fn known_meeting_apps_have_no_duplicate_bundle_ids() {
        let mut ids: Vec<&str> = KNOWN_MEETING_APPS.iter().map(|(id, _)| *id).collect();
        ids.sort_unstable();
        let before = ids.len();
        ids.dedup();
        assert_eq!(
            before,
            ids.len(),
            "duplicate bundle id in KNOWN_MEETING_APPS"
        );
    }

    /// The probe must be callable from any thread and never panic, whatever
    /// the machine is doing: the scheduler calls it on a blocking worker.
    #[test]
    fn probe_is_callable_and_total() {
        let _ = mic_capture_in_progress();
    }
}
