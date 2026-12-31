use serde::{Deserialize, Serialize};

/// Drain Metal autorelease pool to prevent GPU memory leak.
/// Candle's Metal backend creates autoreleased ObjC objects per tensor operation.
/// Without periodic draining, these accumulate and corrupt GPU state after ~3 sessions.
/// See: https://github.com/huggingface/candle/issues/2271
#[cfg(target_os = "macos")]
pub fn with_autorelease_pool<T, F: FnOnce() -> T>(f: F) -> T {
    unsafe extern "C" {
        fn objc_autoreleasePoolPush() -> *mut std::ffi::c_void;
        fn objc_autoreleasePoolPop(pool: *mut std::ffi::c_void);
    }
    unsafe {
        let pool = objc_autoreleasePoolPush();
        let result = f();
        objc_autoreleasePoolPop(pool);
        result
    }
}

#[cfg(not(target_os = "macos"))]
pub fn with_autorelease_pool<T, F: FnOnce() -> T>(f: F) -> T {
    f()
}

/// A macOS version, written the way `sw_vers` and `LSMinimumSystemVersion` do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct MacosVersion {
    major: u32,
    minor: u32,
    patch: u32,
}

impl MacosVersion {
    /// The version this Mac runs.
    #[cfg(target_os = "macos")]
    pub fn running() -> Self {
        let version = objc2_foundation::NSProcessInfo::processInfo().operatingSystemVersion();
        let part = |value: isize| u32::try_from(value).unwrap_or(0);
        Self {
            major: part(version.majorVersion),
            minor: part(version.minorVersion),
            patch: part(version.patchVersion),
        }
    }
}

impl std::str::FromStr for MacosVersion {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let invalid = || format!("\"{text}\" is not a macOS version");
        let parts = text
            .split('.')
            .map(|part| part.parse::<u32>().map_err(|_| invalid()))
            .collect::<Result<Vec<_>, _>>()?;
        let (major, minor, patch) = match parts[..] {
            [major] => (major, 0, 0),
            [major, minor] => (major, minor, 0),
            [major, minor, patch] => (major, minor, patch),
            _ => return Err(invalid()),
        };
        Ok(Self {
            major,
            minor,
            patch,
        })
    }
}

impl TryFrom<String> for MacosVersion {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        text.parse()
    }
}

impl From<MacosVersion> for String {
    fn from(version: MacosVersion) -> Self {
        version.to_string()
    }
}

/// Without the zeros Apple leaves out: "15", "15.4".
impl std::fmt::Display for MacosVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.major)?;
        if self.minor > 0 || self.patch > 0 {
            write!(f, ".{}", self.minor)?;
        }
        if self.patch > 0 {
            write!(f, ".{}", self.patch)?;
        }
        Ok(())
    }
}

/// Whether Core Audio process taps are available (macOS 14.4+).
/// All tap calls must be gated behind this check: the symbols are bound when
/// they are first called, and that call ends the app on older systems.
#[cfg(target_os = "macos")]
pub fn system_audio_capture_supported() -> bool {
    use objc2_foundation::{NSOperatingSystemVersion, NSProcessInfo};

    NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(NSOperatingSystemVersion {
        majorVersion: 14,
        minorVersion: 4,
        patchVersion: 0,
    })
}

#[cfg(not(target_os = "macos"))]
pub fn system_audio_capture_supported() -> bool {
    false
}

/// Whether macOS grants the Accessibility rights of this app under the name
/// "System & App Protection Override". macOS 27.3 does so for every app
/// without the entitlement reserved for assistive technologies.
#[cfg(target_os = "macos")]
pub fn has_protection_override() -> bool {
    let version = objc2_foundation::NSProcessInfo::processInfo().operatingSystemVersion();
    is_protection_override_version(version.majorVersion, version.minorVersion)
}

#[cfg(target_os = "macos")]
fn is_protection_override_version(major: isize, minor: isize) -> bool {
    (major, minor) >= (27, 3)
}

#[cfg(not(target_os = "macos"))]
pub fn has_protection_override() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::{MacosVersion, with_autorelease_pool};

    #[test]
    fn macos_versions_compare_by_number_and_reject_anything_else() {
        let version = |text: &str| text.parse::<MacosVersion>().unwrap();
        assert!(version("9.0") < version("15"));
        assert!(version("14.8.3") < version("15.0"));
        assert!(version("15.0.1") > version("15.0"));
        assert_eq!(version("15"), version("15.0.0"));
        assert_eq!(version("15.0").to_string(), "15");
        assert_eq!(version("15.4").to_string(), "15.4");
        assert_eq!(version("15.0.1").to_string(), "15.0.1");
        for text in ["", "15.", "15.x", "-1", "1.2.3.4", "macOS 15"] {
            assert!(text.parse::<MacosVersion>().is_err(), "{text:?}");
        }
    }

    #[test]
    fn this_mac_runs_a_supported_version() {
        assert!(MacosVersion::running() >= "13.0".parse().unwrap());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_protection_override_starts_with_macos_27_3() {
        for (major, minor, expected) in [
            (13, 0, false),
            (26, 9, false),
            (27, 0, false),
            (27, 2, false),
            (27, 3, true),
            (28, 0, true),
        ] {
            assert_eq!(
                super::is_protection_override_version(major, minor),
                expected,
                "{major}.{minor}"
            );
        }
    }

    #[test]
    fn autorelease_pool_passes_the_closure_result_through() {
        let ok: Result<u32, String> = with_autorelease_pool(|| Ok(7));
        assert_eq!(ok, Ok(7));
        let err: Result<(), String> = with_autorelease_pool(|| Err("reset failed".to_string()));
        assert_eq!(err, Err("reset failed".to_string()));
    }

    #[test]
    fn nested_autorelease_pools_keep_the_inner_error_and_mutations() {
        let mut steps = Vec::new();
        let result: Result<(), String> = with_autorelease_pool(|| {
            steps.push("outer");
            with_autorelease_pool(|| {
                steps.push("inner");
                Err("inner".to_string())
            })?;
            steps.push("unreachable");
            Ok(())
        });
        assert_eq!(result, Err("inner".to_string()));
        assert_eq!(steps, ["outer", "inner"]);
    }
}
