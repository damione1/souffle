//! Show the main window when the running app is reopened from the Dock.
//! Winit's delegate does not implement `applicationShouldHandleReopen:`, and
//! AppKit's default only deminiaturizes: a window hidden by its close button
//! (`orderOut:`) stays hidden.
use objc2::{
    Encode,
    runtime::{AnyObject, Bool, Imp, Sel},
    sel,
};
use objc2_app_kit::NSApplication;
use objc2_foundation::MainThreadMarker;

extern "C-unwind" fn should_handle_reopen(
    _delegate: &AnyObject,
    _selector: Sel,
    _application: &NSApplication,
    _has_visible_windows: Bool,
) -> Bool {
    // Not gated on the flag: the dictation pill counts as a visible window
    // while the main window is hidden.
    crate::tray::show_main_window();
    // YES keeps AppKit's own handling, which restores a minimized window.
    Bool::YES
}

/// Install after the native action sink and winit backend exist, before
/// running the event loop.
pub fn install(mtm: MainThreadMarker) -> Result<(), String> {
    type Callback = extern "C-unwind" fn(&AnyObject, Sel, &NSApplication, Bool) -> Bool;
    // SAFETY: Objective-C IMP erases the signature. The encoding below and
    // callback match applicationShouldHandleReopen:hasVisibleWindows:
    // (BOOL, self, SEL, app, BOOL).
    let implementation: Imp = unsafe { std::mem::transmute(should_handle_reopen as Callback) };
    super::app_delegate::add_method(
        mtm,
        sel!(applicationShouldHandleReopen:hasVisibleWindows:),
        implementation,
        &format!("{}@:@{}", Bool::ENCODING, Bool::ENCODING),
    )
}
