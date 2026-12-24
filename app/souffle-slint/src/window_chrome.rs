//! The main window's native chrome: how the window is created, and what a
//! double-click on its header asks of macOS. The window moves from the
//! `title-bar` band of main_window.slint only, never from its content.
use crate::MainWindow;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSControl, NSEvent, NSView, NSWindow};
use objc2_foundation::{NSObjectProtocol, NSPoint, NSRect, NSSize, NSUserDefaults, ns_string};
use slint::ComponentHandle;
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::dpi::LogicalSize;
use slint::winit_030::winit::platform::macos::WindowAttributesExtMacOS;
use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::winit::window::{Window as WinitWindow, WindowAttributes};

/// Keeps the traffic lights, removes the native title strip and lets the
/// Slint header draw one continuous bar under them.
///
/// Not movable by its background: AppKit would then move the window from any
/// press on the content, a scroll bar or a text selection included.
pub(crate) fn window_attributes(
    attributes: WindowAttributes,
    width: f64,
    height: f64,
) -> WindowAttributes {
    attributes
        .with_inner_size(LogicalSize::new(width, height))
        .with_titlebar_transparent(true)
        .with_title_hidden(true)
        .with_fullsize_content_view(true)
}

/// The "Double-click a window's title bar to" choice of System Settings,
/// stored as `AppleActionOnDoubleClick` in the global defaults domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TitleBarDoubleClickSetting {
    /// Never changed: macOS applies its own default.
    Unset,
    Zoom,
    Fill,
    Minimize,
    DoNothing,
    /// A choice this version does not know.
    Unrecognized,
}

impl TitleBarDoubleClickSetting {
    fn parse(stored: Option<&str>) -> Self {
        match stored {
            None => Self::Unset,
            Some("Maximize") => Self::Zoom,
            Some("Fill") => Self::Fill,
            Some("Minimize") => Self::Minimize,
            Some("None") => Self::DoNothing,
            Some(_) => Self::Unrecognized,
        }
    }

    fn read() -> Self {
        let stored = NSUserDefaults::standardUserDefaults()
            .stringForKey(ns_string!("AppleActionOnDoubleClick"))
            .map(|value| value.to_string());
        Self::parse(stored.as_deref())
    }

    fn action(self) -> TitleBarAction {
        match self {
            // AppKit has no public entry point for Fill, and zooming a
            // window that sets no standard frame of its own fills the screen
            // as well. The system default has always been one of the two,
            // so an unset or unknown choice zooms too.
            Self::Unset | Self::Zoom | Self::Fill | Self::Unrecognized => TitleBarAction::Zoom,
            Self::Minimize => TitleBarAction::Minimize,
            Self::DoNothing => TitleBarAction::Nothing,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TitleBarAction {
    Zoom,
    Minimize,
    Nothing,
}

/// Slint reads this state back on a resize or a visibility change, not on a
/// move, and macOS no longer calls a zoomed window zoomed once it has moved:
/// ask the native window.
fn is_zoomed(window: &slint::Window) -> bool {
    window
        .with_winit_window(|native| native.is_maximized())
        .unwrap_or_else(|| window.is_maximized())
}

/// Slint passes a state on only when it differs from the one it holds, so
/// that one is first set to what the native window says.
fn toggle_zoom(window: &slint::Window, zoomed: bool) {
    window.set_maximized(zoomed);
    window.set_maximized(!zoomed);
}

fn perform(window: &slint::Window, action: TitleBarAction) {
    // A full-screen window has no title bar to double-click.
    if window.is_fullscreen() {
        return;
    }
    match action {
        TitleBarAction::Zoom => toggle_zoom(window, is_zoomed(window)),
        TitleBarAction::Minimize => window.set_minimized(true),
        TitleBarAction::Nothing => {}
    }
}

define_class!(
    /// Lies over the part of the header that AppKit still treats as its own
    /// title bar. There it zooms the window on any double-click, one on a
    /// Slint button included, unless the click lands on a control. This one
    /// draws nothing and hands every click to the Slint view under it.
    // SAFETY: `NSControl` has no subclassing requirement, and this class has
    // no `Drop`.
    #[unsafe(super(NSControl))]
    #[thread_kind = MainThreadOnly]
    #[name = "SouffleTitleBarShield"]
    pub(crate) struct TitleBarShield;

    // SAFETY: `NSObjectProtocol` has no safety requirement.
    unsafe impl NSObjectProtocol for TitleBarShield {}

    impl TitleBarShield {
        // The releases and drags of a press follow the responder chain on
        // their own: only `NSControl`'s press does not.
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if let Some(view) = self.slint_view() {
                view.mouseDown(event);
            }
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, event: Option<&NSEvent>) -> bool {
            self.slint_view()
                .is_some_and(|view| view.acceptsFirstMouse(event))
        }

        #[unsafe(method_id(accessibilityHitTest:))]
        fn accessibility_hit_test(&self, point: NSPoint) -> Option<Retained<AnyObject>> {
            self.slint_view().and_then(|view| {
                // SAFETY: the `NSAccessibility` method every view has.
                unsafe { msg_send![&*view, accessibilityHitTest: point] }
            })
        }
    }
);

impl TitleBarShield {
    fn slint_view(&self) -> Option<Retained<NSView>> {
        // SAFETY: a view is removed from its superview before that one goes.
        unsafe { self.superview() }
    }

    fn install(mtm: MainThreadMarker, view: &NSView, window: &NSWindow) {
        let bounds = view.bounds();
        let height = bounds.size.height - window.contentLayoutRect().size.height;
        // winit's view is flipped: its origin is the top left corner.
        let frame = NSRect::new(NSPoint::ZERO, NSSize::new(bounds.size.width, height));
        // SAFETY: `initWithFrame:` is the designated initializer of `NSControl`.
        let shield: Retained<Self> = unsafe { msg_send![Self::alloc(mtm), initWithFrame: frame] };
        shield.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMaxYMargin,
        );
        view.addSubview(&shield);
    }
}

fn shield_title_bar(window: &WinitWindow) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: winit gives its live `NSView`, borrowed no longer than `window`.
    let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };
    if let Some(native) = view.window() {
        TitleBarShield::install(mtm, view, &native);
    }
}

/// The header band is Slint content, not a native title bar: a double-click
/// on it asks for the action the user chose for title bars.
pub(crate) fn wire(window: &MainWindow) {
    // The native window exists once the event loop runs, and then for as long
    // as the app: closing it only hides it.
    let weak = window.as_weak();
    let shielded = slint::spawn_local(async move {
        let Some(window) = weak.upgrade() else {
            return;
        };
        match window.window().winit_window().await {
            Ok(native) => shield_title_bar(&native),
            Err(error) => tracing::warn!(%error, "no native window: title bar left to AppKit"),
        }
    });
    if let Err(error) = shielded {
        tracing::warn!(%error, "no event loop: title bar left to AppKit");
    }

    let weak = window.as_weak();
    window.on_title_bar_double_clicked(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        perform(window.window(), TitleBarDoubleClickSetting::read().action());
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RecordingMode, Theme};
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementRoot};
    use slint::LogicalPosition;
    use slint::platform::software_renderer::SoftwareRenderer;
    use slint::platform::{
        Platform, PointerEventButton, Renderer, WindowAdapter, WindowEvent, WindowProperties,
    };
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Duration;

    const WIDTH: f32 = 1040.;
    const HEIGHT: f32 = 760.;

    /// One testing backend per thread, hence the thread.
    fn with_window(test: impl FnOnce(&MainWindow) + Send + 'static) {
        std::thread::spawn(move || {
            i_slint_backend_testing::init_no_event_loop();
            let window = crate::settings_kit::new_window().unwrap();
            window
                .window()
                .set_size(slint::LogicalSize::new(WIDTH, HEIGHT));
            let weak = window.as_weak();
            window.on_settings_requested(move || weak.unwrap().set_settings_open(true));
            window.show().unwrap();
            test(&window);
        })
        .join()
        .expect("the window test failed");
    }

    fn double_clicks(window: &MainWindow) -> Rc<Cell<u32>> {
        let reported = Rc::new(Cell::new(0));
        let count = reported.clone();
        window.on_title_bar_double_clicked(move || count.set(count.get() + 1));
        reported
    }

    /// Keeps two gestures from being read as one double-click.
    fn pause() {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_secs(2));
    }

    fn press(window: &MainWindow, position: LogicalPosition) {
        for event in [
            WindowEvent::PointerMoved { position },
            WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            },
        ] {
            window.window().dispatch_event(event);
        }
    }

    fn release(window: &MainWindow, position: LogicalPosition) {
        window
            .window()
            .dispatch_event(WindowEvent::PointerReleased {
                position,
                button: PointerEventButton::Left,
            });
    }

    fn click(window: &MainWindow, position: LogicalPosition) {
        press(window, position);
        release(window, position);
    }

    fn double_click(window: &MainWindow, position: LogicalPosition) {
        pause();
        click(window, position);
        click(window, position);
    }

    fn header_height(window: &MainWindow) -> f32 {
        window.global::<Theme>().get_header_height()
    }

    /// Header space with no control on it, between the name and the status.
    fn empty_header_space(window: &MainWindow) -> LogicalPosition {
        LogicalPosition::new(WIDTH / 2., header_height(window) / 2.)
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
        let size = gear.size();
        LogicalPosition::new(origin.x + size.width / 2., origin.y + size.height / 2.)
    }

    #[test]
    fn the_window_is_not_movable_by_its_background() {
        // winit keeps its macOS attributes private: their Debug output is
        // the only way to read them back.
        let attributes = format!(
            "{:?}",
            window_attributes(WindowAttributes::default(), 900., 700.)
        );
        assert!(
            attributes.contains("fullsize_content_view: true"),
            "{attributes}"
        );
        assert!(
            attributes.contains("movable_by_window_background: false"),
            "{attributes}"
        );
    }

    /// With background dragging off, only a move band can start a window
    /// move: on every screen there is one, and it is the header.
    #[test]
    fn the_only_move_band_is_the_header_on_every_screen() {
        with_window(|window| {
            let check = |screen: &str| {
                let bands: Vec<ElementHandle> = window
                    .root_element()
                    .query_descendants()
                    .match_type_name("WindowMoveArea")
                    .find_all();
                let [band] = bands.as_slice() else {
                    panic!("{screen}: expected one move band, found {}", bands.len());
                };
                assert_eq!(
                    band.absolute_position(),
                    LogicalPosition::new(0., 0.),
                    "{screen}"
                );
                assert_eq!(
                    band.size(),
                    slint::LogicalSize::new(WIDTH, header_height(window)),
                    "{screen}"
                );
            };

            check("home");
            window.set_settings_open(true);
            check("settings");
            window.set_settings_open(false);
            window.set_active_meeting_id("meeting".into());
            check("meeting detail");
            window.set_active_meeting_id("".into());
            window.set_recording_mode(RecordingMode::Meeting);
            check("recording");
            window.set_recording_mode(RecordingMode::Idle);
            window.set_onboarding_open(true);
            check("first setup");
        });
    }

    #[test]
    fn only_empty_header_space_reports_a_title_bar_double_click() {
        with_window(|window| {
            let reported = double_clicks(window);

            double_click(window, empty_header_space(window));
            assert_eq!(reported.get(), 1);
            // Left of the name, where macOS draws the traffic lights.
            double_click(window, LogicalPosition::new(90., 40.));
            assert_eq!(reported.get(), 2);

            double_click(window, gear(window));
            double_click(window, LogicalPosition::new(WIDTH / 2., HEIGHT / 2.));
            assert_eq!(
                reported.get(),
                2,
                "controls and content are not the title bar"
            );
        });
    }

    #[test]
    fn the_first_setup_answers_on_the_same_band() {
        with_window(|window| {
            let reported = double_clicks(window);
            window.set_onboarding_open(true);
            double_click(window, LogicalPosition::new(WIDTH / 2., 12.));
            assert_eq!(reported.get(), 1);
        });
    }

    #[test]
    fn the_settings_button_keeps_its_press() {
        with_window(|window| {
            click(window, gear(window));
            assert!(window.get_settings_open());
        });
    }

    /// The band takes a drag for the window move: the press that started it
    /// no longer counts as a click.
    #[test]
    fn a_header_drag_is_a_window_move_not_a_double_click() {
        with_window(|window| {
            let reported = double_clicks(window);
            let start = empty_header_space(window);
            pause();
            click(window, start);
            press(window, start);
            let end = LogicalPosition::new(start.x + 60., start.y + 20.);
            for step in 1..=6_u8 {
                let share = f32::from(step) / 6.;
                window.window().dispatch_event(WindowEvent::PointerMoved {
                    position: LogicalPosition::new(start.x + 60. * share, start.y + 20. * share),
                });
            }
            release(window, end);
            assert_eq!(reported.get(), 0);

            double_click(window, start);
            assert_eq!(reported.get(), 1, "the band answers again after a drag");
        });
    }

    #[test]
    fn the_stored_choice_decides_the_double_click_action() {
        use TitleBarAction as Action;
        use TitleBarDoubleClickSetting as Setting;
        for (stored, setting, action) in [
            (None, Setting::Unset, Action::Zoom),
            (Some("Maximize"), Setting::Zoom, Action::Zoom),
            (Some("Fill"), Setting::Fill, Action::Zoom),
            (Some("Minimize"), Setting::Minimize, Action::Minimize),
            (Some("None"), Setting::DoNothing, Action::Nothing),
            (Some("Tile"), Setting::Unrecognized, Action::Zoom),
            (Some("minimize"), Setting::Unrecognized, Action::Zoom),
        ] {
            assert_eq!(Setting::parse(stored), setting, "{stored:?}");
            assert_eq!(setting.action(), action, "{stored:?}");
        }
    }

    /// Slint's native backend in short: a state reaches the native window
    /// only when it differs from the last one the backend knows.
    struct NativeWindow {
        window: slint::Window,
        renderer: SoftwareRenderer,
        known: Cell<bool>,
        zoomed: Cell<bool>,
    }

    impl WindowAdapter for NativeWindow {
        fn window(&self) -> &slint::Window {
            &self.window
        }

        fn size(&self) -> slint::PhysicalSize {
            slint::PhysicalSize::new(WIDTH as u32, HEIGHT as u32)
        }

        fn renderer(&self) -> &dyn Renderer {
            &self.renderer
        }

        fn update_window_properties(&self, properties: WindowProperties<'_>) {
            let maximized = properties.is_maximized();
            if self.known.replace(maximized) != maximized {
                self.zoomed.set(maximized);
            }
        }
    }

    struct NativePlatform(Rc<NativeWindow>);

    impl Platform for NativePlatform {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn a_zoomed_window_that_was_moved_zooms_on_the_first_double_click() {
        std::thread::spawn(|| {
            let native = Rc::new_cyclic(|weak: &std::rc::Weak<NativeWindow>| NativeWindow {
                window: slint::Window::new(weak.clone()),
                renderer: SoftwareRenderer::default(),
                known: Cell::new(false),
                zoomed: Cell::new(false),
            });
            slint::platform::set_platform(Box::new(NativePlatform(native.clone()))).unwrap();
            let main_window = crate::settings_kit::new_window().unwrap();
            let window = main_window.window();

            toggle_zoom(window, native.zoomed.get());
            assert!(native.zoomed.get());
            toggle_zoom(window, native.zoomed.get());
            assert!(!native.zoomed.get());

            toggle_zoom(window, native.zoomed.get());
            // The header drag: for macOS the window is no longer zoomed, and
            // Slint is not told.
            native.zoomed.set(false);
            assert!(window.is_maximized());
            toggle_zoom(window, native.zoomed.get());
            assert!(native.zoomed.get());
        })
        .join()
        .expect("the window test failed");
    }

    #[test]
    fn the_double_click_action_zooms_minimizes_or_leaves_the_window() {
        with_window(|window| {
            let native = window.window();
            perform(native, TitleBarAction::Nothing);
            assert!(!native.is_maximized() && !native.is_minimized());

            perform(native, TitleBarAction::Zoom);
            assert!(native.is_maximized());
            perform(native, TitleBarAction::Zoom);
            assert!(!native.is_maximized(), "a second double-click zooms back");

            native.set_fullscreen(true);
            perform(native, TitleBarAction::Zoom);
            perform(native, TitleBarAction::Minimize);
            assert!(!native.is_maximized() && !native.is_minimized());

            native.set_fullscreen(false);
            perform(native, TitleBarAction::Minimize);
            assert!(native.is_minimized());
        });
    }
}
