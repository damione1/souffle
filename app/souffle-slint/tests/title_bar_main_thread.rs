//! Double-clicks the header of the real native window, where AppKit lays its
//! own title bar over the top of the Slint content. Slint's testing backend
//! has no title bar, so only a winit window shows who answers there.
//!
//! The events go through the queue of this process alone. The window is
//! transparent before it is first shown, ignores the real mouse and belongs to
//! an app that can never become active.
use souffle_slint::*;

// The unit tests of both modules compile here too but only run under libtest,
// hence the allows.
#[allow(dead_code, unused_imports)]
#[path = "../src/settings_kit.rs"]
mod settings_kit;
#[allow(dead_code, unused_imports)]
#[path = "../src/window_chrome.rs"]
mod window_chrome;

use i_slint_backend_testing::{AccessibleRole, ElementRoot};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, runtime::AnyObject};
use objc2_app_kit::{
    NSApplication, NSEvent, NSEventModifierFlags, NSEventType, NSWindow, NSWindowButton,
};
use objc2_foundation::{NSDictionary, NSPoint, NSProcessInfo, NSString, NSUserDefaults, ns_string};
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::event_loop::EventLoop;
use slint::winit_030::winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
use slint::{ComponentHandle, LogicalPosition};
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

const WIDTH: f64 = 900.;
const HEIGHT: f64 = 640.;
/// From the top of the window: inside AppKit's own title bar, then below it.
const HEADER_POINTS: [f32; 6] = [6., 12., 20., 28., 34., 47.];

async fn wait(milliseconds: u64) {
    let (done, waited) = tokio::sync::oneshot::channel();
    slint::Timer::single_shot(Duration::from_millis(milliseconds), move || {
        let _ = done.send(());
    });
    waited.await.expect("the event loop is running");
}

fn post(window: &NSWindow, kind: NSEventType, at: LogicalPosition, clicks_in_a_row: isize) {
    let location = NSPoint::new(
        f64::from(at.x),
        window.frame().size.height - f64::from(at.y),
    );
    let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        kind,
        location,
        NSEventModifierFlags::empty(),
        NSProcessInfo::processInfo().systemUptime(),
        window.windowNumber(),
        None,
        0,
        clicks_in_a_row,
        1.0,
    )
    .expect("mouse event");
    let mtm = MainThreadMarker::new().expect("OS main thread");
    NSApplication::sharedApplication(mtm).postEvent_atStart(&event, false);
}

/// Nothing of this test may reach the user's screen or take their focus.
fn assert_unseen(window: &NSWindow) {
    let mtm = MainThreadMarker::new().expect("OS main thread");
    assert_eq!(window.alphaValue(), 0., "the window stays transparent");
    assert!(
        !NSApplication::sharedApplication(mtm).isActive(),
        "the app never becomes active"
    );
}

async fn double_click(window: &NSWindow, at: LogicalPosition) {
    // Queued in one go: Slint times the presses as it receives them, so a busy
    // main thread between two posts would make them two single clicks.
    for clicks_in_a_row in [1, 2] {
        post(window, NSEventType::LeftMouseDown, at, clicks_in_a_row);
        post(window, NSEventType::LeftMouseUp, at, clicks_in_a_row);
    }
    // The zoom animation, then long enough for the next press to be a new gesture.
    wait(1200).await;
    assert_unseen(window);
}

fn gear(window: &MainWindow) -> LogicalPosition {
    let gear = window
        .root_element()
        .query_descendants()
        .match_predicate(|element| {
            element.accessible_role() == Some(AccessibleRole::Button)
                && element
                    .accessible_label()
                    .is_some_and(|label| label == "Paramètres" || label == "Settings")
        })
        .find_first()
        .expect("the header has a settings button");
    let origin = gear.absolute_position();
    LogicalPosition::new(origin.x + gear.size().width / 2., origin.y + 8.)
}

/// Slint makes a shown window transparent until its first frame, then puts
/// back the alpha it found: that one has to be zero already.
async fn show_transparent(window: &MainWindow, mtm: MainThreadMarker) -> Retained<NSWindow> {
    window
        .window()
        .winit_window()
        .await
        .expect("a native window");
    let native = NSApplication::sharedApplication(mtm)
        .windows()
        .firstObject()
        .expect("the main window");
    assert!(!native.isVisible(), "the window is not shown yet");
    native.setAlphaValue(0.);
    native.setIgnoresMouseEvents(true);
    window.show().expect("shown");
    assert!(native.isVisible(), "AppKit has the window on screen");
    native
}

async fn check(window: MainWindow, mtm: MainThreadMarker) {
    let native = show_transparent(&window, mtm).await;
    wait(500).await;
    assert_unseen(&native);
    let visible = native.screen().expect("a screen").visibleFrame().size;
    assert!(
        !native.isZoomed(),
        "the window starts zoomed: {:?} on a screen with {visible:?} free",
        native.frame().size
    );
    let middle = |y: f32| LogicalPosition::new(WIDTH as f32 / 2., y);
    let mut failures = Vec::new();
    let mut expect = |holds: bool, what: String| {
        println!("{} {what}", if holds { "ok  " } else { "FAIL" });
        if !holds {
            failures.push(what);
        }
    };

    for y in HEADER_POINTS {
        for wanted in [true, false] {
            let before = native.isZoomed();
            double_click(&native, middle(y)).await;
            expect(
                native.isZoomed() != before,
                format!("a double-click at {y} points toggles the zoom once (to {wanted})"),
            );
        }
    }
    if native.isZoomed() {
        native.zoom(None);
        wait(1200).await;
    }

    let presses = Rc::new(Cell::new(0));
    let count = presses.clone();
    window.on_settings_requested(move || count.set(count.get() + 1));
    let gear = gear(&window);
    double_click(&native, gear).await;
    expect(
        !native.isZoomed(),
        format!(
            "a double-click on the gear at {} points leaves the window",
            gear.y
        ),
    );
    expect(
        presses.get() == 2,
        format!("the gear got {} of 2 clicks", presses.get()),
    );

    let before = native.frame();
    double_click(&native, middle(HEIGHT as f32 / 2.)).await;
    expect(
        native.frame() == before,
        "a double-click on the content leaves the window".into(),
    );

    // From here on the app only counts, so a zoom can only come from AppKit.
    let answers = Rc::new(Cell::new(0));
    let count = answers.clone();
    window.on_title_bar_double_clicked(move || count.set(count.get() + 1));
    for y in HEADER_POINTS {
        answers.set(0);
        let before = native.isZoomed();
        double_click(&native, middle(y)).await;
        expect(
            answers.get() == 1,
            format!("the app got {} double-clicks at {y} points", answers.get()),
        );
        expect(
            native.isZoomed() == before,
            format!("AppKit leaves a double-click at {y} points to the app"),
        );
    }

    let content = native.contentView().expect("content view");
    // SAFETY: the frame view lives as long as its window.
    let frame_view = unsafe { content.superview() }.expect("frame view");
    for button in [
        NSWindowButton::CloseButton,
        NSWindowButton::MiniaturizeButton,
        NSWindowButton::ZoomButton,
    ] {
        let button = native.standardWindowButton(button).expect("window button");
        let bounds = button.bounds();
        let center = NSPoint::new(bounds.size.width / 2., bounds.size.height / 2.);
        let hit = frame_view.hitTest(button.convertPoint_toView(center, Some(&frame_view)));
        expect(
            hit.is_some_and(|hit| hit.isDescendantOf(&button)),
            "a window button is above the header".into(),
        );
    }
    expect(
        native.isMovable(),
        "macOS can move and tile the window".into(),
    );

    assert!(failures.is_empty(), "{failures:#?}");
    println!("title_bar_main_thread: the header answers each double-click once");
    std::process::exit(0);
}

fn main() {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(90));
        eprintln!("title_bar_main_thread: the gestures never ended");
        std::process::exit(1);
    });
    let mtm = MainThreadMarker::new().expect("harness = false runs main on the main thread");

    // The choice of the machine running the test must not decide its result.
    let choice: Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::from_slices(
        &[ns_string!("AppleActionOnDoubleClick")],
        &[ns_string!("Maximize").as_ref()],
    );
    // SAFETY: a dictionary of property list values, as the method requires.
    unsafe {
        let defaults = NSUserDefaults::standardUserDefaults();
        defaults.removeVolatileDomainForName(objc2_foundation::NSArgumentDomain);
        defaults.setVolatileDomain_forName(&choice, objc2_foundation::NSArgumentDomain);
    }

    let mut event_loop = EventLoop::<slint::winit_030::SlintEvent>::with_user_event();
    event_loop
        .with_activation_policy(ActivationPolicy::Prohibited)
        .with_activate_ignoring_other_apps(false);
    slint::BackendSelector::new()
        .renderer_name("skia".into())
        .with_winit_event_loop_builder(event_loop)
        .with_winit_window_attributes_hook(|attributes| {
            window_chrome::window_attributes(attributes, WIDTH, HEIGHT)
        })
        .select()
        .expect("winit backend");
    let window = settings_kit::new_window().expect("main window");
    window_chrome::wire(&window);
    // The preferred size of the interface replaces the one of the attributes,
    // and fills a small screen: the window would start zoomed.
    window
        .window()
        .set_size(slint::LogicalSize::new(WIDTH as f32, HEIGHT as f32));
    let driven = window.clone_strong();
    slint::spawn_local(check(driven, mtm)).expect("event loop");
    slint::run_event_loop_until_quit().expect("event loop");
}
