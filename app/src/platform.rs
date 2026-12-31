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

/// Whether Core Audio process taps are available (macOS 14.4+).
/// All tap calls must be gated behind this check — the symbols are weakly
/// linked and crash on older systems.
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
    use super::with_autorelease_pool;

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
