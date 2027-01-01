//! The frontmost application: its name for the dictation polish, its process
//! for what may be sent to it.
//! Capture at shortcut press, before the pill steals focus.

/// Whose process is in front.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontmostProcess {
    /// Soufflé itself.
    Own,
    Other(i32),
    Unknown,
}

impl FrontmostProcess {
    #[cfg(any(test, target_os = "macos"))]
    fn from_pid(pid: i32, own_pid: u32) -> Self {
        match u32::try_from(pid) {
            Err(_) | Ok(0) => Self::Unknown,
            Ok(process) if process == own_pid => Self::Own,
            Ok(_) => Self::Other(pid),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontmostApp {
    pub process: FrontmostProcess,
    /// Localized, `None` when unavailable.
    pub name: Option<String>,
}

/// The frontmost app. Only the main thread keeps this up to date.
pub fn current() -> FrontmostApp {
    #[cfg(target_os = "macos")]
    let app = macos_frontmost();
    #[cfg(not(target_os = "macos"))]
    let app = None;
    app.unwrap_or(FrontmostApp {
        process: FrontmostProcess::Unknown,
        name: None,
    })
}

/// Whether the user can see a window of `process`. An app stays in front after
/// its last window is closed, and can come to the front without opening one: the
/// keys then go to it although another app fills the screen. `true` when unknown.
#[cfg(target_os = "macos")]
pub(crate) fn has_window_on_screen(process: FrontmostProcess) -> bool {
    let (pid, own) = match process {
        FrontmostProcess::Own => (std::process::id() as i32, true),
        FrontmostProcess::Other(pid) => (pid, false),
        FrontmostProcess::Unknown => return true,
    };
    windows_on_screen().is_none_or(|list| {
        read_windows(&list)
            .iter()
            .any(|window| window.pid == pid && window.can_take_text(own))
    })
}

#[cfg(any(test, target_os = "macos"))]
#[derive(Debug, Clone, Copy)]
struct ScreenWindow {
    pid: i32,
    layer: i64,
    height: f64,
    alpha: f64,
}

#[cfg(any(test, target_os = "macos"))]
impl ScreenWindow {
    /// The desktop is below layer 0, panels and launchers are above it. An item
    /// of the menu bar is a window too, no higher than the bar. Our own panels
    /// have no text field.
    fn can_take_text(self, own: bool) -> bool {
        const MENU_BAR_HEIGHT: f64 = 40.0;
        let layer = if own {
            self.layer == 0
        } else {
            self.layer >= 0
        };
        layer && self.alpha > 0.0 && self.height > MENU_BAR_HEIGHT
    }
}

#[cfg(target_os = "macos")]
fn windows_on_screen() -> Option<core_foundation::array::CFArray> {
    use core_graphics::window::{
        copy_window_info, kCGNullWindowID, kCGWindowListOptionOnScreenOnly,
    };

    copy_window_info(kCGWindowListOptionOnScreenOnly, kCGNullWindowID)
}

/// Neither titles nor contents are read, so no Screen Recording permission is
/// needed.
#[cfg(target_os = "macos")]
fn read_windows(list: &core_foundation::array::CFArray) -> Vec<ScreenWindow> {
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::number::CFNumber;
    use core_foundation::string::{CFString, CFStringRef};
    use core_graphics::geometry::CGRect;
    use core_graphics::window::{
        kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer, kCGWindowOwnerPID,
    };

    let windows = list.iter().filter_map(|entry| {
        // SAFETY: the list holds CFDictionaries keyed by CFString, and lives
        // longer than this borrow. The keys are constants of the framework.
        let window: CFDictionary<CFString, CFType> =
            unsafe { CFDictionary::wrap_under_get_rule(*entry as CFDictionaryRef) };
        let value = |key: CFStringRef| {
            window
                .find(unsafe { CFString::wrap_under_get_rule(key) })
                .map(|value| value.clone())
        };
        let number = |key| value(key)?.downcast::<CFNumber>();
        let bounds = value(unsafe { kCGWindowBounds })?.downcast::<CFDictionary>()?;
        Some(ScreenWindow {
            pid: number(unsafe { kCGWindowOwnerPID })?.to_i32()?,
            layer: number(unsafe { kCGWindowLayer })?.to_i64()?,
            height: CGRect::from_dict_representation(&bounds)?.size.height,
            alpha: number(unsafe { kCGWindowAlpha })?.to_f64()?,
        })
    });
    windows.collect()
}

/// Bundle identifier of the frontmost app. Call it on the main thread.
#[cfg(target_os = "macos")]
pub(crate) fn bundle_id() -> Option<String> {
    let app = objc2_app_kit::NSWorkspace::sharedWorkspace().frontmostApplication()?;
    Some(app.bundleIdentifier()?.to_string())
}

/// Localized name of the frontmost app, or `None` when unavailable.
pub fn localized_name() -> Option<String> {
    current().name
}

fn normalize_localized_name(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(target_os = "macos")]
fn macos_frontmost() -> Option<FrontmostApp> {
    // `None` on failure rather than a panic in the caller.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let app = objc2_app_kit::NSWorkspace::sharedWorkspace().frontmostApplication()?;
        Some(FrontmostApp {
            process: FrontmostProcess::from_pid(app.processIdentifier(), std::process::id()),
            name: app
                .localizedName()
                .and_then(|name| normalize_localized_name(&name.to_string())),
        })
    }))
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    #[test]
    fn missing_frontmost_is_none_off_macos() {
        #[cfg(not(target_os = "macos"))]
        assert!(super::localized_name().is_none());
    }

    #[test]
    fn a_process_is_ours_another_or_unknown() {
        use super::FrontmostProcess;

        for (pid, expected) in [
            (42, FrontmostProcess::Own),
            (43, FrontmostProcess::Other(43)),
            (0, FrontmostProcess::Unknown),
            (-1, FrontmostProcess::Unknown),
        ] {
            assert_eq!(FrontmostProcess::from_pid(pid, 42), expected, "{pid}");
        }
    }

    #[test]
    fn only_a_window_the_user_can_type_in_counts() {
        use super::ScreenWindow;

        let window = |layer, height, alpha| ScreenWindow {
            pid: 1,
            layer,
            height,
            alpha,
        };
        for (shown, name, other, own) in [
            (window(0, 1084.0, 1.0), "a full-screen window", true, true),
            (window(8, 60.0, 1.0), "a launcher", true, false),
            (window(25, 33.0, 1.0), "a menu bar item", false, false),
            (window(0, 1084.0, 0.0), "a transparent window", false, false),
            (
                window(-2_147_483_603, 1117.0, 1.0),
                "the desktop",
                false,
                false,
            ),
        ] {
            assert_eq!(shown.can_take_text(false), other, "{name}");
            assert_eq!(shown.can_take_text(true), own, "{name} of ours");
        }
    }

    // A test binary has no window, like an app whose last one was closed.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_process_without_a_window_is_told_from_an_unknown_one() {
        use super::{FrontmostProcess, has_window_on_screen};

        assert!(!has_window_on_screen(FrontmostProcess::Own));
        assert!(has_window_on_screen(FrontmostProcess::Unknown));
    }

    // One that cannot be read would make an app look like it has no window.
    #[cfg(target_os = "macos")]
    #[test]
    fn every_window_of_the_system_is_read() {
        let Some(list) = super::windows_on_screen() else {
            return;
        };
        assert_eq!(super::read_windows(&list).len(), list.len() as usize);
    }

    #[test]
    fn empty_or_whitespace_names_are_none() {
        assert_eq!(super::normalize_localized_name(""), None);
        assert_eq!(super::normalize_localized_name("   "), None);
        assert_eq!(super::normalize_localized_name("\t\n"), None);
        assert_eq!(
            super::normalize_localized_name("Safari"),
            Some("Safari".to_string())
        );
        assert_eq!(
            super::normalize_localized_name("  Mail  "),
            Some("Mail".to_string())
        );
    }
}
