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
    // AppKit generally wants the main thread. This runs from a Tauri command
    // thread; NSWorkspace.frontmostApplication is often OK off-main for a
    // name read. Return None on failure rather than panicking the command.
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
