//! Clicks the text button of the native pill on the real OS main thread. The
//! panel is never ordered in and no event leaves this process.

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() {
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSButton, NSEvent, NSEventModifierFlags,
        NSEventType, NSView, NSWindow,
    };
    use objc2_foundation::{NSPoint, NSProcessInfo};
    use souffle_lib::pill::PillPanelMode;
    use std::ffi::{CStr, c_char};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    unsafe extern "C" {
        fn pill_panel_create();
        fn pill_panel_set_mode(
            mode: i32,
            title: *const c_char,
            button: *const c_char,
            a11y: *const c_char,
        );
        fn pill_panel_set_stop_callback(callback: Option<unsafe extern "C" fn(mode: i32)>);
    }

    static ANSWERS: AtomicUsize = AtomicUsize::new(0);

    fn ask(mode: i32, question: &CStr) {
        let button = c"Turn on";
        // SAFETY: Swift copies the strings before it returns.
        unsafe { pill_panel_set_mode(mode, question.as_ptr(), button.as_ptr(), question.as_ptr()) };
    }

    // As in the app: the next waiting notice takes the place of the answered one.
    unsafe extern "C" fn answered(mode: i32) {
        ANSWERS.fetch_add(1, Ordering::SeqCst);
        ask(mode, c"The next question");
    }

    fn click(app: &NSApplication, panel: &NSWindow, clicks_in_a_row: isize) {
        let content = panel.contentView().expect("panel content");
        content.layoutSubtreeIfNeeded();
        let button = content
            .subviews()
            .iter()
            .filter(|view| !view.isHidden())
            .find_map(|view| view.downcast::<NSButton>().ok())
            .expect("the button of the notice");
        let bounds = button.bounds();
        let center = NSPoint::new(bounds.size.width / 2.0, bounds.size.height / 2.0);
        let location = button.convertPoint_toView(center, None);
        let event = |kind| {
            NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
                kind,
                location,
                NSEventModifierFlags::empty(),
                NSProcessInfo::processInfo().systemUptime(),
                panel.windowNumber(),
                None,
                0,
                clicks_in_a_row,
                1.0,
            )
            .expect("mouse event")
        };
        // The button tracks the mouse until this release, queued beforehand.
        app.postEvent_atStart(&event(NSEventType::LeftMouseUp), false);
        // SAFETY: the content view stays in its panel for the whole process.
        let frame_view = unsafe { content.superview() }.expect("frame view");
        let hit: Option<_> =
            NSView::hitTest(&content, frame_view.convertPoint_fromView(location, None));
        hit.expect("the button is hit")
            .mouseDown(&event(NSEventType::LeftMouseDown));
    }

    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(30));
        eprintln!("pill_button_main_thread: a click never ended");
        std::process::exit(1);
    });

    let mtm = objc2::MainThreadMarker::new().expect("OS main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
    souffle_lib::pill::register_fonts().expect("HUD fonts");
    // SAFETY: called on the main thread, with a plain function pointer.
    unsafe {
        pill_panel_create();
        pill_panel_set_stop_callback(Some(answered));
    }
    let windows = app.windows();
    assert_eq!(windows.count(), 1, "only the pill");
    let panel = windows.objectAtIndex(0);

    for mode in [PillPanelMode::Learned, PillPanelMode::StyleOffer] {
        ANSWERS.store(0, Ordering::SeqCst);
        ask(mode as i32, c"The first question");
        click(&app, &panel, 1);
        assert_eq!(ANSWERS.load(Ordering::SeqCst), 1, "{mode:?}: a click");
        click(&app, &panel, 2);
        assert_eq!(
            ANSWERS.load(Ordering::SeqCst),
            1,
            "{mode:?}: the second half of a double-click answered the next notice"
        );
        click(&app, &panel, 1);
        assert_eq!(ANSWERS.load(Ordering::SeqCst), 2, "{mode:?}: a later click");
    }
    assert!(!panel.isVisible());
    println!("pill_button_main_thread: a double-click answers one notice");
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() {}
