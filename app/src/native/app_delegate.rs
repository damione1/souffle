//! Optional `NSApplicationDelegate` methods added to winit's delegate class.
//! Keep winit's delegate: replacing it breaks its event-loop identity.
use objc2::runtime::{AnyObject, Imp, Sel};
use objc2_app_kit::NSApplication;
use objc2_foundation::MainThreadMarker;
use std::ffi::CString;

/// Call on main before running the event loop. Reinstallation is safe; an
/// existing foreign implementation is refused rather than silently replaced.
pub(super) fn add_method(
    mtm: MainThreadMarker,
    selector: Sel,
    implementation: Imp,
    encoding: &str,
) -> Result<(), String> {
    let app = NSApplication::sharedApplication(mtm);
    let delegate = app.delegate().ok_or("AppKit delegate is unavailable")?;
    let object: &AnyObject = delegate.as_ref();
    let class = object.class();
    if let Some(method) = class.instance_method(selector) {
        if !std::ptr::fn_addr_eq(method.implementation(), implementation) {
            return Err(format!(
                "AppKit delegate already implements {}",
                selector.name().to_string_lossy()
            ));
        }
    } else {
        let encoding = CString::new(encoding).map_err(|error| error.to_string())?;
        // SAFETY: Runtime mutation is performed on main before event dispatch;
        // no Rust layout is changed. Callers pass an IMP and an encoding that
        // match the selector's signature.
        let added = unsafe {
            objc2::ffi::class_addMethod(
                std::ptr::from_ref(class).cast_mut(),
                selector,
                implementation,
                encoding.as_ptr(),
            )
        };
        if !added.as_bool() {
            return Err(format!(
                "Could not install {}",
                selector.name().to_string_lossy()
            ));
        }
    }
    // Preserve the exact delegate instance and refresh AppKit's optional
    // method lookup after adding the method to its already-registered class.
    app.setDelegate(Some(&delegate));
    Ok(())
}
