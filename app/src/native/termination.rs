//! Route AppKit termination through the application's asynchronous save/quit
//! barrier.
use objc2::{
    Encode,
    runtime::{AnyObject, Imp, Sel},
    sel,
};
use objc2_app_kit::{NSApplication, NSApplicationTerminateReply};
use objc2_foundation::MainThreadMarker;

extern "C-unwind" fn should_terminate(
    _delegate: &AnyObject,
    _selector: Sel,
    _application: &NSApplication,
) -> NSApplicationTerminateReply {
    super::bridge::dispatch(super::bridge::NativeAction::Quit);
    // TerminateLater enters AppKit's modal run loop, where winit does not
    // drain the UI tasks needed by the save barrier. Cancel keeps its normal
    // loop running; the quit worker exits only after saving and joining.
    NSApplicationTerminateReply::TerminateCancel
}

/// Install after the native action sink and winit backend exist, before
/// running the event loop.
pub fn install(mtm: MainThreadMarker) -> Result<(), String> {
    type Callback =
        extern "C-unwind" fn(&AnyObject, Sel, &NSApplication) -> NSApplicationTerminateReply;
    // SAFETY: Objective-C IMP erases the signature. The encoding below and
    // callback match applicationShouldTerminate: (NSUInteger, self, SEL, app).
    let implementation: Imp = unsafe { std::mem::transmute(should_terminate as Callback) };
    super::app_delegate::add_method(
        mtm,
        sel!(applicationShouldTerminate:),
        implementation,
        &format!("{}@:@", NSApplicationTerminateReply::ENCODING),
    )?;
    tracing::info!("Native macOS quit routes through the application save barrier");
    Ok(())
}
