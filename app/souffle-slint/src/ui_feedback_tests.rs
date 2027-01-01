//! The real window paths behind the settings focus ring and the microphone rows.
use crate::{MainWindow, RecordingMode, SettingsTab, ShortcutField, audio_ui, microphone_list};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery, ElementRoot};
use slint::platform::software_renderer::MinimalSoftwareWindow;
use slint::platform::{
    EventLoopProxy, Key, Platform, PointerEventButton, WindowAdapter, WindowEvent,
};
use slint::{ComponentHandle, LogicalPosition};
use souffle_lib::audio::{AudioInputDevice, InputPriority, KnownDevice, TransportType};
use souffle_lib::engine::{Speaker, TranscriptionSegment};
use souffle_lib::native::bridge::NativeAction;
use souffle_lib::state::{AppState, MeetingAccumulator};
use souffle_lib::state_machine::{AppStateMachine, FailureSource, StateAction};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

const WIDTH: u32 = 1040;
const HEIGHT: u32 = 1900;

thread_local! {
    static TEST_WINDOW: std::cell::RefCell<Option<Rc<MinimalSoftwareWindow>>> =
        const { std::cell::RefCell::new(None) };
}

type UiEvent = Box<dyn FnOnce() + Send>;

thread_local!(static EVENTS: (Sender<UiEvent>, Receiver<UiEvent>) = std::sync::mpsc::channel());

struct TestProxy(Sender<UiEvent>);

impl EventLoopProxy for TestProxy {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        Ok(())
    }

    fn invoke_from_event_loop(&self, event: UiEvent) -> Result<(), slint::EventLoopError> {
        self.0
            .send(event)
            .map_err(|_| slint::EventLoopError::EventLoopTerminated)
    }
}

const ALONE: &str = "SOUFFLE_TEST_ALONE";

fn is_alone() -> bool {
    std::env::var_os(ALONE).is_some()
}

/// Runs a test body in a process of its own, where worker threads reach the
/// window as they do in the app: the event loop they post to is process-wide.
pub(crate) fn alone<F: FnOnce()>(test: F) {
    if is_alone() {
        return test();
    }
    let path = std::any::type_name::<F>();
    let name = path
        .strip_suffix("::{{closure}}")
        .and_then(|path| path.split_once("::"))
        .map(|(_crate, name)| name)
        .expect("a closure written in the test itself");
    let run = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(ALONE, "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&run.stdout);
    assert!(
        run.status.success() && said.contains("1 passed"),
        "{name}: {said}{}",
        String::from_utf8_lossy(&run.stderr)
    );
}

struct TestPlatform {
    registering: std::cell::Cell<bool>,
}

impl Platform for TestPlatform {
    /// None while the platform registers: that proxy would serve every test
    /// thread. Later calls ask for the one of this thread.
    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        if self.registering.replace(false) && !is_alone() {
            return None;
        }
        Some(Box::new(TestProxy(EVENTS.with(|events| events.0.clone()))))
    }

    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        let window = MinimalSoftwareWindow::new(Default::default());
        TEST_WINDOW.with(|slot| *slot.borrow_mut() = Some(window.clone()));
        Ok(window)
    }

    fn duration_since_start(&self) -> std::time::Duration {
        std::time::Duration::from_millis(CLOCK.with(|clock| clock.get()))
    }
}

thread_local!(static CLOCK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });

pub(crate) fn settle() {
    let window = TEST_WINDOW
        .with(|slot| slot.borrow().clone())
        .expect("no test window");
    for _ in 0..8 {
        CLOCK.with(|clock| clock.set(clock.get() + 100));
        run_events();
        crate::test_frames::draw(&window);
    }
}

/// Runs what waits for the event loop, at the time it is for the window.
pub(crate) fn run_events() {
    while let Some(event) = EVENTS.with(|events| events.1.try_recv().ok()) {
        event();
    }
    slint::platform::update_timers_and_animations();
}

/// Lets `time` pass for the timers of the window.
pub(crate) fn elapse(time: std::time::Duration) {
    CLOCK.with(|clock| clock.set(clock.get() + time.as_millis() as u64));
    settle();
}

pub(crate) fn main_window() -> MainWindow {
    main_window_naming(false)
}

/// The version of the Mac that runs the tests must not choose the name.
fn main_window_naming(protection_override: bool) -> MainWindow {
    let _ = slint::platform::set_platform(Box::new(TestPlatform {
        registering: std::cell::Cell::new(true),
    }));
    let window = crate::settings_kit::new_window_naming(protection_override).unwrap();
    crate::typography::initialize(&window).unwrap();
    window
        .window()
        .set_size(slint::PhysicalSize::new(WIDTH, HEIGHT));
    let weak = window.as_weak();
    window.on_settings_requested(move || weak.unwrap().set_settings_open(true));
    window.show().unwrap();
    settle();
    window
}

pub(crate) fn labelled(
    window: &MainWindow,
    role: AccessibleRole,
    labels: &[&str],
) -> ElementHandle {
    window
        .root_element()
        .query_descendants()
        .match_predicate({
            let labels: Vec<String> = labels.iter().map(|label| label.to_string()).collect();
            move |element| {
                element.accessible_role() == Some(role)
                    && element
                        .accessible_label()
                        .is_some_and(|label| labels.iter().any(|wanted| label == wanted.as_str()))
            }
        })
        .find_first()
        .unwrap_or_else(|| panic!("no {role:?} labelled {labels:?}"))
}

fn gear(window: &MainWindow) -> ElementHandle {
    labelled(window, AccessibleRole::Button, &["Paramètres", "Settings"])
}

fn centre(element: &ElementHandle) -> LogicalPosition {
    let origin = element.absolute_position();
    let size = element.size();
    LogicalPosition::new(origin.x + size.width / 2., origin.y + size.height / 2.)
}

pub(crate) fn click(window: &MainWindow, element: &ElementHandle) {
    tap(window, element);
    settle();
}

/// A click after which no time passes.
pub(crate) fn tap(window: &MainWindow, element: &ElementHandle) {
    let position = centre(element);
    for event in [
        WindowEvent::PointerMoved { position },
        WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        },
        WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        },
    ] {
        window.window().dispatch_event(event);
    }
}

pub(crate) fn press(window: &MainWindow, key: impl Into<slint::SharedString>) {
    let text = key.into();
    window
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window
        .window()
        .dispatch_event(WindowEvent::KeyReleased { text });
    settle();
}

pub(crate) fn rings(window: &MainWindow) -> Vec<ElementHandle> {
    ElementQuery::from_root(window)
        .match_inherits("FocusOutline")
        .find_all()
        .into_iter()
        .filter(|ring| ring.size().width > 0.)
        .collect()
}

pub(crate) fn surrounds(ring: &ElementHandle, element: &ElementHandle) -> bool {
    let origin = ring.absolute_position();
    let size = ring.size();
    let point = centre(element);
    (origin.x..origin.x + size.width).contains(&point.x)
        && (origin.y..origin.y + size.height).contains(&point.y)
}

fn open_settings_and_click_a_tab(window: &MainWindow) {
    click(window, &gear(window));
    assert!(window.get_settings_open());
    click(window, &labelled(window, AccessibleRole::Tab, &["Audio"]));
    assert_eq!(window.get_settings_tab(), SettingsTab::Audio);
}

#[test]
fn a_mouse_leaves_no_ring_on_a_settings_tab_or_on_the_gear() {
    let window = main_window();
    open_settings_and_click_a_tab(&window);
    assert_eq!(rings(&window).len(), 0, "clicked tab");

    click(&window, &gear(&window));
    assert!(!window.get_settings_open());
    assert_eq!(rings(&window).len(), 0, "gear after a mouse close");
}

#[test]
fn the_keyboard_rings_the_tab_it_moves_to_and_the_gear_it_returns_to() {
    let window = main_window();
    open_settings_and_click_a_tab(&window);
    press(&window, Key::RightArrow);
    let tab = labelled(&window, AccessibleRole::Tab, &["Interface"]);
    let shown = rings(&window);
    assert_eq!(shown.len(), 1, "arrow navigation");
    assert!(surrounds(&shown[0], &tab));

    press(&window, Key::Escape);
    assert!(!window.get_settings_open());
    let shown = rings(&window);
    assert_eq!(shown.len(), 1, "gear after a keyboard close");
    assert!(surrounds(&shown[0], &gear(&window)));
}

fn assert_escape_leaves_settings_for_the_gear(window: &MainWindow, context: &str) {
    press(window, Key::Escape);
    assert!(!window.get_settings_open(), "{context}: Settings stay open");
    let shown = rings(window);
    assert_eq!(shown.len(), 1, "{context}: focus after the close");
    assert!(surrounds(&shown[0], &gear(window)), "{context}");
}

/// SOU-378 AC1 and AC3.
#[test]
fn escape_closes_settings_that_were_just_opened_and_returns_to_the_gear() {
    let window = main_window();
    click(&window, &gear(&window));
    assert!(window.get_settings_open());
    assert_eq!(rings(&window).len(), 0, "a mouse opening shows no ring");
    assert_escape_leaves_settings_for_the_gear(&window, "mouse");

    // The focus is on the gear again, so the keyboard opens from there.
    for key in [Key::Return, Key::Space] {
        press(&window, key);
        assert!(window.get_settings_open());
        assert_escape_leaves_settings_for_the_gear(&window, "keyboard");
    }

    window.invoke_settings_requested();
    settle();
    assert_escape_leaves_settings_for_the_gear(&window, "menu bar");
}

/// SOU-378 AC2: a dialog closes first, whether it opened with Settings or over
/// them, and the page answers right after.
#[test]
fn escape_closes_a_dialog_then_settings() {
    type Open = fn(&MainWindow, bool);
    type IsOpen = fn(&MainWindow) -> bool;
    let dialogs: [(&str, Open, IsOpen); 4] = [
        (
            "permissions",
            |window, open| window.set_settings_permissions_dialog_open(open),
            |window| window.get_settings_permissions_dialog_open(),
        ),
        (
            "what's new",
            |window, open| window.set_whats_new_open(open),
            |window| window.get_whats_new_open(),
        ),
        (
            "update",
            |window, open| window.set_update_available_open(open),
            |window| window.get_update_available_open(),
        ),
        (
            "quit",
            |window, open| window.set_quit_confirmation_open(open),
            |window| window.get_quit_confirmation_open(),
        ),
    ];
    for (name, open, is_open) in dialogs {
        for with_settings in [true, false] {
            let context = format!("{name}, opened with Settings: {with_settings}");
            let window = main_window();
            window.set_onboarding_open(false);
            window.invoke_settings_requested();
            if !with_settings {
                settle();
            }
            open(&window, true);
            settle();
            assert!(is_open(&window), "{context}");

            press(&window, Key::Escape);
            assert!(!is_open(&window), "{context}");
            assert!(window.get_settings_open(), "{context}: both closed");
            assert_escape_leaves_settings_for_the_gear(&window, &context);
        }
    }
}

/// SOU-378 AC2.
#[test]
fn escape_closes_an_open_menu_then_settings() {
    let window = main_window();
    click(&window, &gear(&window));
    window.set_settings_tab(SettingsTab::Interface);
    settle();
    let menu_is_open = || {
        window
            .root_element()
            .query_descendants()
            .match_predicate(|element| element.accessible_expanded() == Some(true))
            .find_first()
            .is_some()
    };
    let picker = ElementQuery::from_root(&window)
        .match_inherits("KitSelect")
        .find_first()
        .expect("the language picker");
    click(&window, &picker);
    assert!(menu_is_open());

    press(&window, Key::Escape);
    assert!(!menu_is_open());
    assert!(window.get_settings_open());
    assert_escape_leaves_settings_for_the_gear(&window, "menu");
}

/// SOU-378 AC2.
#[test]
fn escape_cancels_a_shortcut_capture_then_settings() {
    let window = main_window();
    let weak = window.as_weak();
    window.on_settings_shortcut_cancelled(move || {
        let window = weak.unwrap();
        window.set_settings_recording_field(ShortcutField::None);
    });
    click(&window, &gear(&window));
    window.set_settings_tab(SettingsTab::Interface);
    // The recorder no longer has the focus, as after a click elsewhere.
    window.set_settings_recording_field(ShortcutField::Toggle);
    settle();

    press(&window, Key::Escape);
    assert_eq!(window.get_settings_recording_field(), ShortcutField::None);
    assert!(window.get_settings_open());
    assert_escape_leaves_settings_for_the_gear(&window, "capture");
}

/// SOU-378 AC2: the edit is cancelled as its button does, from the button that
/// opened it or from a field, and only where it is on screen.
#[test]
fn escape_cancels_a_dictionary_edit_then_settings() {
    let window = main_window();
    slint::select_bundled_translation("en").expect("bundled translation");
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path());
    state
        .db
        .add_dictionary_entry("Ollama", Some("Olama"), None)
        .unwrap();
    let models = crate::lists_ui::SettingsListModels::install(&window);
    models.populate_dictionary(&state.db.list_dictionary_entries().unwrap());
    crate::lists_ui::connect_dictionary_editing(&window, state, models);
    let button = |label: &str| labelled(&window, AccessibleRole::Button, &[label]);

    for from_field in [false, true] {
        click(&window, &gear(&window));
        window.set_settings_tab(SettingsTab::Transcription);
        settle();
        click(&window, &button("Edit"));
        assert!(window.get_settings_dictionary_editing());
        if from_field {
            let field = ElementQuery::from_root(&window)
                .match_inherits("KitTextField")
                .find_first()
                .expect("the term field");
            click(&window, &field);
        }
        press(&window, Key::Escape);
        assert!(!window.get_settings_dictionary_editing());
        assert_eq!(window.get_settings_new_dictionary_term_draft(), "");
        assert!(window.get_settings_open(), "from a field: {from_field}");
        assert_escape_leaves_settings_for_the_gear(&window, "dictionary edit");
    }

    click(&window, &gear(&window));
    settle();
    click(&window, &button("Edit"));
    click(&window, &button("Cancel"));
    assert!(window.get_settings_open());
    assert_escape_leaves_settings_for_the_gear(&window, "cancelled with the button");

    click(&window, &gear(&window));
    click(&window, &button("Edit"));
    click(&window, &labelled(&window, AccessibleRole::Tab, &["Audio"]));
    assert_escape_leaves_settings_for_the_gear(&window, "edit on another tab");
    assert!(window.get_settings_dictionary_editing(), "kept as typed");
    slint::select_bundled_translation("fr").expect("bundled translation");
}

/// SOU-378 AC2: the row being edited replaces the buttons that had the focus.
#[test]
fn escape_cancels_a_snippet_edit_then_settings() {
    let window = main_window();
    slint::select_bundled_translation("en").expect("bundled translation");
    let models = crate::lists_ui::SettingsListModels::install(&window);
    let snippets = Rc::new([souffle_lib::db::snippets::SnippetEntry {
        id: 1,
        trigger: "signature mail".into(),
        expansion: "Regards".into(),
        placement: souffle_lib::snippets::SnippetPlacement::Anywhere,
        created_at: String::new(),
    }]);
    models.populate_snippets(&*snippets, None);
    window.on_settings_snippet_edit_requested({
        let (models, snippets) = (models.clone(), snippets.clone());
        move |id| models.populate_snippets(&*snippets, Some(i64::from(id)))
    });
    window.on_settings_snippet_cancel_edit_requested({
        let (models, snippets) = (models.clone(), snippets.clone());
        move || models.populate_snippets(&*snippets, None)
    });
    window.on_settings_snippet_save_edit_requested({
        let (models, snippets) = (models.clone(), snippets.clone());
        move |_, _, _, _| models.populate_snippets(&*snippets, None)
    });
    window.set_settings_edit_snippet_trigger_draft("signature mail".into());
    window.set_settings_edit_snippet_expansion_draft("Regards".into());
    let button = |label: &str| labelled(&window, AccessibleRole::Button, &[label]);
    let editing = || {
        use slint::Model;
        window.get_settings_snippets().iter().any(|row| row.editing)
    };

    for close in [None, Some("Cancel"), Some("Save")] {
        click(&window, &gear(&window));
        window.set_settings_tab(SettingsTab::Transcription);
        settle();
        click(&window, &button("Edit"));
        assert!(editing());
        match close {
            None => press(&window, Key::Escape),
            Some(label) => click(&window, &button(label)),
        }
        assert!(!editing(), "{close:?}");
        assert!(window.get_settings_open(), "{close:?}");
        assert_escape_leaves_settings_for_the_gear(&window, &format!("snippet {close:?}"));
    }
    slint::select_bundled_translation("fr").expect("bundled translation");
}

#[test]
fn microphone_rows_show_whole_ages_and_keep_their_actions_in_columns() {
    let window = main_window();
    window.set_settings_open(true);
    window.set_settings_tab(SettingsTab::Audio);
    let now = chrono::Utc::now().timestamp();
    // None of these ages divides evenly by its unit.
    let ages = [
        ("days", 4 * 86_400 + 74_400),
        ("hours", 2 * 3_600 + 1_900),
        ("minutes", 5 * 60 + 29),
    ];
    let connected = [AudioInputDevice {
        uid: "builtin".into(),
        name: "builtin".into(),
        transport: TransportType::BuiltIn,
        is_default: true,
    }];
    let priority = InputPriority {
        priorities: vec!["days".into(), "builtin".into()],
        known: ages
            .iter()
            .map(|(uid, age)| KnownDevice {
                uid: uid.to_string(),
                name: uid.to_string(),
                last_seen: now - age,
            })
            .collect(),
    };
    let list = microphone_list::build_microphone_list(&connected, &priority);
    audio_ui::populate_microphones(&window, &list);
    settle();

    let rows = ElementQuery::from_root(&window)
        .match_inherits("MicrophonePriorityRow")
        .find_all();
    assert!(rows.len() >= 3, "mounted rows: {}", rows.len());
    let mut columns: [Vec<f32>; 3] = Default::default();
    for row in &rows {
        let name = row.accessible_label().unwrap().to_string();
        let description = row.accessible_description().unwrap().to_string();
        let expected: &[&str] = match name.as_str() {
            "days" => &["il y a 4 j", "4 d ago"],
            "hours" => &["il y a 2 h", "2 h ago"],
            "minutes" => &["il y a 5 min", "5 min ago"],
            _ => &[],
        };
        assert!(
            expected.is_empty() || expected.iter().any(|end| description.ends_with(end)),
            "{name}: {description}"
        );
        let buttons = row
            .query_descendants()
            .match_inherits("MicrophoneActionButton")
            .find_all();
        assert_eq!(
            buttons.len(),
            if name == "builtin" { 2 } else { 3 },
            "{name}"
        );
        for (column, button) in columns.iter_mut().zip(&buttons) {
            column.push(button.absolute_position().x);
        }
    }
    for column in &columns {
        assert!(
            column.windows(2).all(|pair| pair[0] == pair[1]),
            "columns: {columns:?}"
        );
    }
}

/// The wizard in its default window, once with each name of the Accessibility
/// permission, in every interface language.
fn for_each_wizard_wording(check: impl Fn(&MainWindow, &str, bool)) {
    for protection_override in [false, true] {
        let window = main_window_naming(protection_override);
        window
            .window()
            .set_size(slint::PhysicalSize::new(WIDTH, 860));
        window.set_onboarding_open(true);
        window.set_onboarding_step_count(4);
        for locale in souffle_lib::i18n::UiLocale::ALL.map(|locale| locale.code()) {
            slint::select_bundled_translation(locale).expect("bundled translation");
            check(&window, locale, protection_override);
        }
    }
}

/// The overflow of the scrolled column past its viewport, in logical pixels.
fn wizard_overflow(window: &MainWindow) -> f32 {
    settle();
    let height = |id: &str| {
        ElementHandle::find_by_element_id(window, id)
            .next()
            .unwrap_or_else(|| panic!("{id}"))
            .size()
            .height
    };
    height("OnboardingView::content") - height("OnboardingView::viewport")
}

#[test]
fn the_permissions_step_needs_no_scrolling_in_an_860px_window() {
    use crate::{AccessState, OnboardingStep, PermissionKind, PermissionRow};
    let rows = |states: [AccessState; 3]| {
        let kinds = [
            PermissionKind::Microphone,
            PermissionKind::SystemAudio,
            PermissionKind::Accessibility,
        ];
        let rows: Vec<_> = kinds
            .into_iter()
            .zip(states)
            .map(|(kind, state)| PermissionRow {
                kind,
                state,
                busy: false,
            })
            .collect();
        slint::ModelRc::new(slint::VecModel::from(rows))
    };
    use AccessState::{Denied, GrantedStale, NoDevice, Unknown};
    for_each_wizard_wording(|window, locale, protection_override| {
        window.set_onboarding_step(OnboardingStep::Permissions);
        window.set_onboarding_repair_notice(crate::AccessibilityRepairNotice::None);
        window.set_onboarding_duplicate_app("".into());
        // Dutch and Russian were already too tall with the earlier name.
        let allowed = match (locale, protection_override) {
            ("nl" | "ru", false) => 15.5,
            _ => 0.5,
        };
        for (name, states, error) in [
            ("microphone given back", [GrantedStale, Unknown, Denied], ""),
            ("first run", [Unknown, Unknown, Denied], ""),
            ("everything denied", [Denied, Denied, Denied], ""),
            ("no microphone", [NoDevice, Unknown, Denied], ""),
            (
                "status error",
                [Unknown, Unknown, Denied],
                "The permission status could not be read.",
            ),
        ] {
            window.set_onboarding_permission_rows(rows(states));
            window.set_onboarding_permissions_error(error.into());
            let overflow = wizard_overflow(window);
            assert!(
                overflow <= allowed,
                "{locale}, protection override {protection_override}, {name}: overflows by {overflow}px"
            );
        }
        // SOU-329: the longest repair line and the duplicate-copy warning.
        window.set_onboarding_permissions_error("".into());
        window.set_onboarding_repair_notice(crate::AccessibilityRepairNotice::NotRegistered);
        window.set_onboarding_duplicate_app("/Applications/Souffle.app".into());
        let overflow = wizard_overflow(window);
        assert!(
            overflow <= allowed,
            "{locale}, protection override {protection_override}, repair notice: overflows by {overflow}px"
        );
    });
}

/// The guide exists for the permission of macOS 27.3. Settings always offer it
/// there, since an access limited to some apps reads as granted.
#[test]
fn the_permission_guide_is_offered_on_macos_27_3_only() {
    use crate::{AccessState, OnboardingStep, PermissionKind, PermissionRow};
    for protection_override in [false, true] {
        let window = main_window_naming(protection_override);
        window
            .window()
            .set_size(slint::PhysicalSize::new(WIDTH, 860));
        window.set_onboarding_step_count(4);
        window.set_onboarding_step(OnboardingStep::Permissions);
        let opened = std::rc::Rc::new(std::cell::Cell::new(0));
        window.on_onboarding_permission_help_requested({
            let opened = opened.clone();
            move || opened.set(opened.get() + 1)
        });
        for state in [AccessState::Denied, AccessState::Granted] {
            window.set_onboarding_permission_rows(slint::ModelRc::new(slint::VecModel::from(
                vec![PermissionRow {
                    kind: PermissionKind::Accessibility,
                    state,
                    busy: false,
                }],
            )));
            for (wizard, id) in [
                (true, "PermissionsStep::hint-action"),
                (false, "PermissionsStep::compact-help"),
            ] {
                window.set_onboarding_open(wizard);
                window.set_settings_permissions_dialog_open(!wizard);
                settle();
                let link = ElementHandle::find_by_element_id(&window, id).next();
                let offered = protection_override && (!wizard || state == AccessState::Denied);
                assert_eq!(link.is_some(), offered, "{id}, {state:?}");
                if let Some(link) = link {
                    let before = opened.get();
                    link.invoke_accessible_default_action();
                    assert_eq!(opened.get(), before + 1, "{id}");
                }
            }
        }
    }
}

#[test]
fn the_last_wizard_step_needs_no_scrolling_in_an_860px_window() {
    use crate::{OnboardingStep, ShortcutNotice};
    for_each_wizard_wording(|window, locale, protection_override| {
        window.set_onboarding_step(OnboardingStep::Shortcut);
        window.set_onboarding_step_index(3);
        window.set_onboarding_toggle_shortcut_label("⌘ ⇧ Space".into());
        // The tallest state: no Accessibility, a shortcut notice and a refused
        // launch at login.
        for (granted, notice, failed) in [
            (true, ShortcutNotice::None, false),
            (false, ShortcutNotice::None, false),
            (false, ShortcutNotice::TypesCharacter, true),
        ] {
            window.set_onboarding_accessibility_granted(granted);
            window.set_onboarding_shortcut_notice(notice);
            window.set_onboarding_autostart_failed(failed);
            let overflow = wizard_overflow(window);
            assert!(
                overflow <= 0.5,
                "{locale}, protection override {protection_override}, granted {granted}, failed {failed}: overflows by {overflow}px"
            );
        }
    });
}

fn model_step() -> MainWindow {
    use crate::{OnboardingStep, model_ui::FlatModelOption};
    let window = main_window();
    window
        .window()
        .set_size(slint::PhysicalSize::new(WIDTH, 860));
    let options = [
        ("english", &["en"][..], Some(5_620_000_000)),
        (
            "european",
            &["bg", "de", "en", "es", "fr"],
            Some(1_620_000_000),
        ),
        ("system", &["fr_CA"], None),
        ("unavailable", &[], Some(672_000_000)),
    ]
    .map(
        |(model_id, languages, download_size_bytes)| FlatModelOption {
            engine_id: "engine".into(),
            model_id: model_id.into(),
            backend_id: "backend".into(),
            label: model_id.into(),
            advised_instead: None,
            highlights: souffle_lib::engine::ModelHighlights {
                strengths: vec![
                    souffle_lib::engine::ModelStrength::LighterThanTurbo,
                    souffle_lib::engine::ModelStrength::LessMemoryThanTurbo,
                ],
                limit: souffle_lib::engine::ModelLimit::SlowerAndMaySkipSentences,
            },
            languages: languages.iter().map(|tag| tag.to_string()).collect(),
            download_size_bytes,
            recommended_for: Vec::new(),
        },
    );
    crate::model_ui::wire_model_details(&window, &options);
    window.set_onboarding_model_ids(slint::VecModel::from_slice(
        &options.each_ref().map(|option| option.key().into()),
    ));
    window.set_onboarding_model_labels(slint::VecModel::from_slice(
        &options
            .each_ref()
            .map(|option| option.label.as_str().into()),
    ));
    window.set_onboarding_open(true);
    window.set_onboarding_step(OnboardingStep::Model);
    window.set_onboarding_step_count(4);
    window.set_onboarding_step_index(2);
    window
}

pub(crate) fn show_locale(window: &MainWindow, locale: souffle_lib::i18n::UiLocale) {
    slint::select_bundled_translation(locale.code()).expect("bundled translation");
    window.set_settings_locale(locale.into());
    settle();
}

// SOU-360 AC1, AC2, AC3, AC5: both lines follow the model and the interface
// language without the step being shown again.
#[test]
fn the_wizard_names_the_languages_of_the_chosen_model() {
    use souffle_lib::i18n::UiLocale;
    let window = model_step();
    const ENGLISH: &str = "This model does not understand English.";
    const FRENCH: &str = "Ce modèle ne comprend pas le français.";
    const POLISH: &str = "Ten model nie rozumie języka polskiego.";
    for (model, locale, line, alert) in [
        (0, UiLocale::En, "Languages: English", None),
        (0, UiLocale::Fr, "Langues : anglais", Some(FRENCH)),
        (
            1,
            UiLocale::Fr,
            "Langues : français et d'autres (5 au total)",
            None,
        ),
        (
            1,
            UiLocale::En,
            "Languages: English and others (5 in total)",
            None,
        ),
        (1, UiLocale::Pl, "Języki: łącznie 5", Some(POLISH)),
        (2, UiLocale::Fr, "Langues : français", None),
        (2, UiLocale::En, "Languages: French", Some(ENGLISH)),
    ] {
        window.set_onboarding_selected_model_index(model);
        show_locale(&window, locale);
        let shown = |text: &str| count_labelled(&window, AccessibleRole::Text, text);
        assert_eq!(shown(line), 1, "{model} {locale:?}: {line}");
        for text in [ENGLISH, FRENCH, POLISH] {
            let expected = usize::from(alert == Some(text));
            assert_eq!(shown(text), expected, "{model} {locale:?}: {text}");
        }
    }
}

// SOU-409: both pickers name every offered model in full and show the same
// strengths and limit, worded in each interface language.
#[test]
fn both_pickers_say_the_same_of_every_model() {
    use crate::{
        CatalogChoices, ModelPhase, OnboardingStep, SettingsTab, TranscriptionLabels, model_ui,
    };
    use slint::Model;
    use souffle_lib::i18n::UiLocale;
    let window = main_window();
    let settings = souffle_lib::settings::AppSettings::default();
    let mut catalog =
        souffle_lib::commands::transcription_catalog_from_settings(&settings).unwrap();
    let options = model_ui::list_available_model_options(&catalog);
    for name in [
        "Kyutai STT 1B FR/EN",
        "Kyutai STT 2.6B EN",
        "Whisper Large V3 Turbo",
        "Whisper Large V3 Turbo Q5",
        "Parakeet Ultra",
        "Parakeet TDT 0.6B v3",
        "Cohere Transcribe 2.0 Nano",
        "GigaAM v4",
    ] {
        assert!(options.iter().any(|option| option.label == name), "{name}");
    }
    model_ui::populate_options(&window, &catalog, 15, &[0, 15]);
    window.set_onboarding_model_labels(window.get_settings_model_labels());
    window.set_onboarding_model_ids(window.get_settings_model_ids());
    window.set_onboarding_step(OnboardingStep::Model);
    window.set_settings_tab(SettingsTab::Transcription);
    window.set_settings_open(true);
    let lines = |key: String| {
        let labels = window.global::<TranscriptionLabels>();
        let highlights = labels.invoke_highlights_of(key.into());
        let mut lines: Vec<_> = highlights
            .strengths
            .iter()
            .map(|strength| labels.invoke_strength_label(strength, highlights.languages))
            .collect();
        lines.push(labels.invoke_limit_label(highlights.limit));
        lines
    };
    for locale in UiLocale::ALL {
        slint::select_bundled_translation(locale.code()).unwrap();
        for option in &options {
            let lines = lines(option.key());
            assert!(lines.len() >= 2, "{}", option.label);
            assert!(lines.iter().all(|line| !line.is_empty()), "{locale:?}");
        }
    }
    show_locale(&window, UiLocale::Fr);
    for (index, option) in options.iter().enumerate() {
        let selection = option.selection();
        catalog.selected_engine_id = selection.engine_id;
        catalog.selected_model_id = selection.model_id;
        catalog.selected_backend_id = selection.backend_id;
        model_ui::populate_options(&window, &catalog, 15, &[0, 15]);
        window.set_onboarding_selected_model_index(index as i32);
        for wizard in [false, true] {
            window.set_onboarding_open(wizard);
            settle();
            for line in lines(option.key()) {
                let shown = count_labelled(&window, AccessibleRole::Text, &line);
                assert_eq!(shown, 1, "{} wizard={wizard}: {line}", option.label);
            }
        }
    }
    window.set_onboarding_model_phase(ModelPhase::Ready);
    settle();
    let last = lines(options.last().unwrap().key());
    assert_eq!(count_labelled(&window, AccessibleRole::Text, &last[0]), 0);
    let rows = window.global::<CatalogChoices>().invoke_snapshot(
        window.get_settings_model_labels(),
        window.get_settings_model_ids(),
        window.get_settings_selected_model_id(),
        -1,
    );
    for row in rows.rows.iter() {
        assert_eq!(row.description.lines().count(), 2, "{}", row.label);
    }
}

// SOU-425 AC4: both screens and the list mark v3 as deprecated and advise
// Ultra, in each interface language, and say it of no other model.
#[test]
fn both_pickers_mark_parakeet_v3_as_deprecated_and_advise_ultra() {
    use crate::{CatalogChoices, OnboardingStep, SettingsTab, model_ui};
    use slint::Model;
    use souffle_lib::engine::PARAKEET_MODEL_TDT_06B_V3_ID;
    use souffle_lib::i18n::UiLocale;
    let window = main_window();
    let settings = souffle_lib::settings::AppSettings::default();
    let mut catalog =
        souffle_lib::commands::transcription_catalog_from_settings(&settings).unwrap();
    let options = model_ui::list_available_model_options(&catalog);
    model_ui::populate_options(&window, &catalog, 15, &[0, 15]);
    window.set_onboarding_model_labels(window.get_settings_model_labels());
    window.set_onboarding_model_ids(window.get_settings_model_ids());
    window.set_onboarding_step(OnboardingStep::Model);
    window.set_settings_tab(SettingsTab::Transcription);
    window.set_settings_open(true);
    for (locale, badge, advice, name) in [
        (
            UiLocale::En,
            "Deprecated",
            "We recommend Parakeet Ultra instead.",
            "Parakeet TDT 0.6B v3 (deprecated)",
        ),
        (
            UiLocale::Fr,
            "Déprécié",
            "Nous conseillons Parakeet Ultra à la place.",
            "Parakeet TDT 0.6B v3 (déprécié)",
        ),
        (
            UiLocale::De,
            "Veraltet",
            "Wir empfehlen stattdessen Parakeet Ultra.",
            "Parakeet TDT 0.6B v3 (veraltet)",
        ),
        (
            UiLocale::Es,
            "Obsoleto",
            "Recomendamos Parakeet Ultra en su lugar.",
            "Parakeet TDT 0.6B v3 (obsoleto)",
        ),
        (
            UiLocale::It,
            "Obsoleto",
            "Consigliamo Parakeet Ultra al suo posto.",
            "Parakeet TDT 0.6B v3 (obsoleto)",
        ),
        (
            UiLocale::PtBr,
            "Descontinuado",
            "Recomendamos o Parakeet Ultra no lugar dele.",
            "Parakeet TDT 0.6B v3 (descontinuado)",
        ),
        (
            UiLocale::Nl,
            "Verouderd",
            "We raden in plaats daarvan Parakeet Ultra aan.",
            "Parakeet TDT 0.6B v3 (verouderd)",
        ),
        (
            UiLocale::Pl,
            "Przestarzały",
            "Zamiast niego polecamy Parakeet Ultra.",
            "Parakeet TDT 0.6B v3 (przestarzały)",
        ),
        (
            UiLocale::Ru,
            "Устарела",
            "Вместо неё рекомендуем Parakeet Ultra.",
            "Parakeet TDT 0.6B v3 (устарела)",
        ),
        (
            UiLocale::Uk,
            "Застаріла",
            "Натомість радимо Parakeet Ultra.",
            "Parakeet TDT 0.6B v3 (застаріла)",
        ),
    ] {
        for (index, option) in options.iter().enumerate() {
            let selection = option.selection();
            catalog.selected_engine_id = selection.engine_id;
            catalog.selected_model_id = selection.model_id;
            catalog.selected_backend_id = selection.backend_id;
            model_ui::populate_options(&window, &catalog, 15, &[0, 15]);
            window.set_onboarding_selected_model_index(index as i32);
            let deprecated = option.model_id == PARAKEET_MODEL_TDT_06B_V3_ID;
            for wizard in [false, true] {
                window.set_onboarding_open(wizard);
                show_locale(&window, locale);
                for text in [badge, advice] {
                    let shown = count_labelled(&window, AccessibleRole::Text, text);
                    let context = format!("{} {locale:?} wizard={wizard}: {text}", option.label);
                    assert_eq!(shown, usize::from(deprecated), "{context}");
                }
            }
            let rows = window.global::<CatalogChoices>().invoke_snapshot(
                window.get_settings_model_labels(),
                window.get_settings_model_ids(),
                window.get_settings_selected_model_id(),
                -1,
            );
            let row = rows.rows.row_data(index).unwrap();
            let marked: Vec<_> = rows.rows.iter().filter(|row| row.label == name).collect();
            assert_eq!(marked.len(), 1, "{locale:?}");
            assert_eq!(row.label == name, deprecated, "{locale:?} {}", option.label);
        }
    }
}

// SOU-427 AC7: in each language the wizard marks one model, the settings none.
#[test]
fn only_the_wizard_marks_the_recommended_model() {
    use crate::{OnboardingStep, SettingsTab, model_ui};
    use souffle_lib::i18n::UiLocale;
    let window = main_window();
    let settings = souffle_lib::settings::AppSettings::default();
    let mut catalog =
        souffle_lib::commands::transcription_catalog_from_settings(&settings).unwrap();
    let options = model_ui::list_available_model_options(&catalog);
    model_ui::populate_options(&window, &catalog, 15, &[0, 15]);
    window.set_onboarding_model_labels(window.get_settings_model_labels());
    window.set_onboarding_model_ids(window.get_settings_model_ids());
    window.set_onboarding_step(OnboardingStep::Model);
    window.set_settings_tab(SettingsTab::Transcription);
    window.set_settings_open(true);
    let narrow = 680.0;
    window
        .window()
        .set_size(slint::LogicalSize::new(narrow, 760.0));
    for (locale, badge) in [
        (UiLocale::En, "Recommended"),
        (UiLocale::Fr, "Recommandé"),
        (UiLocale::De, "Empfohlen"),
        (UiLocale::Es, "Recomendado"),
        (UiLocale::It, "Consigliato"),
        (UiLocale::PtBr, "Recomendado"),
        (UiLocale::Nl, "Aanbevolen"),
        (UiLocale::Pl, "Zalecany"),
        (UiLocale::Uk, "Рекомендовано"),
        (UiLocale::Ru, "Рекомендуется"),
    ] {
        let mut marked = Vec::new();
        for (index, option) in options.iter().enumerate() {
            let selection = option.selection();
            catalog.selected_engine_id = selection.engine_id;
            catalog.selected_model_id = selection.model_id;
            catalog.selected_backend_id = selection.backend_id;
            model_ui::populate_options(&window, &catalog, 15, &[0, 15]);
            window.set_onboarding_selected_model_index(index as i32);
            if option.recommended_for.contains(&locale) {
                window.set_onboarding_open(false);
                show_locale(&window, locale);
                let shown = count_labelled(&window, AccessibleRole::Text, badge);
                assert_eq!(shown, 0, "{locale:?}");
            }
            window.set_onboarding_open(true);
            show_locale(&window, locale);
            if count_labelled(&window, AccessibleRole::Text, badge) == 1 {
                marked.push(index);
            }
        }
        let recommended = model_ui::recommended_index(&options, locale).unwrap();
        assert_eq!(marked, [recommended], "{locale:?}");

        // Another model is selected, so the only mark is in the list.
        let last = options.len() - 1;
        let other = if recommended == last { last - 1 } else { last };
        window.set_onboarding_selected_model_index(other as i32);
        for (wizard, expected) in [(true, 1), (false, 0)] {
            window.set_onboarding_open(wizard);
            settle();
            let id = if wizard {
                "OnboardingView::model-picker"
            } else {
                "ModelSection::model-picker"
            };
            let trigger = ElementHandle::find_by_element_id(&window, id)
                .next()
                .unwrap()
                .query_descendants()
                .match_accessible_role(AccessibleRole::Combobox)
                .find_first()
                .unwrap();
            trigger.invoke_accessible_expand_action();
            settle();
            assert!(
                count_labelled(&window, AccessibleRole::ListItem, "GigaAM v4") > 0,
                "{locale:?} wizard={wizard}: the list is open"
            );
            assert_eq!(
                count_labelled(&window, AccessibleRole::Text, badge),
                expected,
                "{locale:?} wizard={wizard}"
            );
            for mark in ElementHandle::find_by_accessible_label(&window, badge) {
                let right = mark.absolute_position().x + mark.size().width;
                assert!(right <= narrow, "{locale:?}: the mark fits a narrow window");
            }
            trigger.invoke_accessible_default_action();
            settle();
        }
    }
}

// SOU-360 AC3, AC4, AC7: in each language the alert names that language, fits
// the step and leaves Continue usable.
#[test]
fn the_missing_language_alert_fits_and_does_not_block() {
    use crate::ModelPhase;
    use souffle_lib::i18n::UiLocale;
    let window = model_step();
    window.set_onboarding_model_needs_download(true);
    let continued = Rc::new(std::cell::Cell::new(0));
    window.on_onboarding_continue_requested({
        let continued = continued.clone();
        move || continued.set(continued.get() + 1)
    });
    let height = |id: &str| {
        ElementHandle::find_by_element_id(&window, id)
            .next()
            .unwrap_or_else(|| panic!("{id}"))
            .size()
            .height
    };
    let cases = [
        (
            UiLocale::En,
            "This model does not understand English.",
            "Download and continue",
        ),
        (
            UiLocale::Fr,
            "Ce modèle ne comprend pas le français.",
            "Télécharger et continuer",
        ),
        (
            UiLocale::De,
            "Dieses Modell versteht kein Deutsch.",
            "Laden und fortfahren",
        ),
        (
            UiLocale::Es,
            "Este modelo no entiende el español.",
            "Descargar y continuar",
        ),
        (
            UiLocale::It,
            "Questo modello non capisce l'italiano.",
            "Scarica e continua",
        ),
        (
            UiLocale::PtBr,
            "Este modelo não entende português.",
            "Baixar e continuar",
        ),
        (
            UiLocale::Nl,
            "Dit model verstaat geen Nederlands.",
            "Download en ga verder",
        ),
        (
            UiLocale::Pl,
            "Ten model nie rozumie języka polskiego.",
            "Pobierz i kontynuuj",
        ),
        (
            UiLocale::Uk,
            "Ця модель не розуміє української мови.",
            "Завантажити й продовжити",
        ),
        (
            UiLocale::Ru,
            "Эта модель не понимает русский язык.",
            "Скачать и продолжить",
        ),
    ];
    assert_eq!(cases.map(|(locale, _, _)| locale), UiLocale::ALL);
    for (locale, alert, button) in cases {
        let other_language = if locale == UiLocale::En { 2 } else { 0 };
        window.set_onboarding_selected_model_index(other_language);
        show_locale(&window, locale);
        assert_eq!(
            count_labelled(&window, AccessibleRole::Text, alert),
            1,
            "{alert}"
        );
        let before = continued.get();
        click(
            &window,
            &labelled(&window, AccessibleRole::Button, &[button]),
        );
        assert_eq!(continued.get(), before + 1, "{locale:?}");
        for phase in [ModelPhase::Downloading, ModelPhase::Pick] {
            window.set_onboarding_model_phase(phase);
            settle();
            let overflow = height("OnboardingView::content") - height("OnboardingView::viewport");
            assert!(
                overflow <= 0.5,
                "{locale:?} {phase:?}: overflows by {overflow}px"
            );
        }
    }
}

fn model_details(window: &MainWindow) -> Option<String> {
    settle();
    ElementHandle::find_by_element_id(window, "OnboardingView::model-details")
        .next()
        .map(|line| line.accessible_label().expect("a text").to_string())
}

// SOU-384 AC1, AC2, AC3: the size sits beside the languages and follows the
// chosen model without the step being shown again.
#[test]
fn the_wizard_announces_the_download_size_of_the_chosen_model() {
    use souffle_lib::i18n::UiLocale;
    let window = model_step();
    window.set_onboarding_model_needs_download(true);
    for (locale, lines) in [
        (
            UiLocale::En,
            [
                "Languages: English · Download: 5.62 GB",
                "Languages: English and others (5 in total) · Download: 1.62 GB",
                "Languages: French",
                "Download: 672 MB",
            ],
        ),
        (
            UiLocale::Fr,
            [
                "Langues : anglais · Téléchargement : 5,62 Go",
                "Langues : français et d'autres (5 au total) · Téléchargement : 1,62 Go",
                "Langues : français",
                "Téléchargement : 672 Mo",
            ],
        ),
    ] {
        show_locale(&window, locale);
        for (model, line) in (0..).zip(lines) {
            window.set_onboarding_selected_model_index(model);
            assert_eq!(model_details(&window).as_deref(), Some(line));
        }
    }
}

#[test]
fn the_download_size_stays_on_the_languages_line_and_fits_the_step() {
    let window = model_step();
    window.set_onboarding_model_needs_download(true);
    let height = |id: &str| {
        ElementHandle::find_by_element_id(&window, id)
            .next()
            .unwrap_or_else(|| panic!("{id}"))
            .size()
            .height
    };
    for locale in souffle_lib::i18n::UiLocale::ALL {
        show_locale(&window, locale);
        for model in [0, 1] {
            window.set_onboarding_selected_model_index(model);
            window.set_onboarding_model_needs_download(false);
            settle();
            let languages_only = height("OnboardingView::model-details");
            window.set_onboarding_model_needs_download(true);
            settle();
            let with_size = height("OnboardingView::model-details");
            assert_eq!(with_size, languages_only, "{locale:?} {model}: wraps");
            let overflow = height("OnboardingView::content") - height("OnboardingView::viewport");
            assert!(
                overflow <= 0.5,
                "{locale:?} {model}: overflows by {overflow}px"
            );
        }
    }
}

// SOU-384 AC4.
#[test]
fn the_wizard_announces_no_size_without_a_download_to_start() {
    use crate::ModelPhase;
    let window = model_step();
    show_locale(&window, souffle_lib::i18n::UiLocale::En);
    window.set_onboarding_selected_model_index(0);
    assert_eq!(
        model_details(&window).as_deref(),
        Some("Languages: English")
    );
    window.set_onboarding_selected_model_index(3);
    assert_eq!(model_details(&window), None);

    window.set_onboarding_model_needs_download(true);
    window.set_onboarding_selected_model_index(0);
    for phase in [
        ModelPhase::Downloading,
        ModelPhase::Loading,
        ModelPhase::Ready,
    ] {
        window.set_onboarding_model_phase(phase);
        assert_eq!(
            model_details(&window).as_deref(),
            Some("Languages: English"),
            "{phase:?}"
        );
    }
}

#[test]
fn a_model_without_known_languages_shows_neither_line_nor_alert() {
    let window = model_step();
    show_locale(&window, souffle_lib::i18n::UiLocale::En);
    window.set_onboarding_selected_model_index(3);
    settle();
    let shown = window
        .root_element()
        .query_descendants()
        .match_predicate(|element| {
            element.accessible_label().is_some_and(|text| {
                text.starts_with("Languages") || text.contains("does not understand")
            })
        })
        .find_all();
    assert!(shown.is_empty());
}

pub(crate) fn count_labelled(window: &MainWindow, role: AccessibleRole, label: &str) -> usize {
    let label = label.to_string();
    window
        .root_element()
        .query_descendants()
        .match_predicate(move |element| {
            element.accessible_role() == Some(role)
                && element
                    .accessible_label()
                    .is_some_and(|text| text == label.as_str())
        })
        .find_all()
        .len()
}

// SOU-329: the repair line under the rows says what the last repair found
// and offers the one action that fits it.
#[test]
fn the_accessibility_repair_line_names_each_state_and_its_action() {
    use crate::{AccessState, AccessibilityRepairNotice as Notice, PermissionKind, PermissionRow};
    let window = main_window();
    slint::select_bundled_translation("fr").expect("bundled translation");
    let rows = vec![PermissionRow {
        kind: PermissionKind::Accessibility,
        state: AccessState::Denied,
        busy: false,
    }];
    window.set_onboarding_permission_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
    window.set_settings_permissions_dialog_open(true);
    let relaunched = Rc::new(std::cell::Cell::new(false));
    window.on_onboarding_relaunch_requested({
        let relaunched = relaunched.clone();
        move || relaunched.set(true)
    });

    let text = AccessibleRole::Text;
    let button = AccessibleRole::Button;
    for (notice, line, settings_links, repair, relaunch) in [
        (
            Notice::None,
            "Un problème persiste ? Réparez l'entrée Accessibilité.",
            1,
            1,
            0,
        ),
        (
            Notice::EnableInSettings,
            "Activez Soufflé dans Réglages Système > Confidentialité > Accessibilité.",
            2,
            1,
            0,
        ),
        (
            Notice::NotRegistered,
            "macOS n'a pas réinscrit Soufflé. Ajoutez-le dans Réglages Système > Confidentialité > Accessibilité.",
            2,
            1,
            0,
        ),
        (
            Notice::Relaunch,
            "Autorisation accordée, relancez Soufflé.",
            1,
            0,
            1,
        ),
        (
            Notice::Healthy,
            "L'Accessibilité fonctionne, rien à réparer.",
            1,
            1,
            0,
        ),
    ] {
        window.set_onboarding_repair_notice(notice);
        settle();
        assert_eq!(count_labelled(&window, text, line), 1, "{notice:?}");
        // The row's own button is the first "Ouvrir les Réglages".
        assert_eq!(
            count_labelled(&window, button, "Ouvrir les Réglages"),
            settings_links,
            "{notice:?}"
        );
        assert_eq!(
            count_labelled(&window, button, "Réparer"),
            repair,
            "{notice:?}"
        );
        assert_eq!(
            count_labelled(&window, button, "Relancer Soufflé"),
            relaunch,
            "{notice:?}"
        );
    }

    window.set_onboarding_repair_notice(Notice::Relaunch);
    settle();
    click(&window, &labelled(&window, button, &["Relancer Soufflé"]));
    assert!(
        relaunched.get(),
        "the relaunch button reaches the Rust side"
    );
}

// SOU-367: macOS keeps the refusal it gave this process, so the check says to
// relaunch next to the microphone, and offers it once the grant is there.
#[test]
fn the_check_says_to_relaunch_next_to_a_refused_microphone() {
    use crate::{AccessState, PermissionKind, PermissionRow};
    let window = main_window();
    slint::select_bundled_translation("fr").expect("bundled translation");
    let relaunched = Rc::new(std::cell::Cell::new(false));
    window.on_onboarding_relaunch_requested({
        let relaunched = relaunched.clone();
        move || relaunched.set(true)
    });
    window.on_onboarding_grant_requested(|_| panic!("the permission is already granted"));
    window.set_settings_permissions_dialog_open(true);
    let show = |state| {
        let row = PermissionRow {
            kind: PermissionKind::Microphone,
            state,
            busy: false,
        };
        window
            .set_onboarding_permission_rows(slint::ModelRc::new(slint::VecModel::from(vec![row])));
        settle();
    };
    let text = AccessibleRole::Text;
    let button = AccessibleRole::Button;

    show(AccessState::Denied);
    assert_eq!(
        count_labelled(
            &window,
            text,
            "Refusé. Autorisez-le dans Réglages Système, puis relancez Soufflé."
        ),
        1
    );
    assert_eq!(count_labelled(&window, button, "Réglages Système"), 1);
    assert_eq!(count_labelled(&window, button, "Relancer Soufflé"), 0);

    show(crate::settings_ui::perm_state_to_slint(
        souffle_lib::permissions::PermState::GrantedStale,
    ));
    assert_eq!(
        count_labelled(&window, text, "Autorisation accordée, relancez Soufflé."),
        1
    );
    assert_eq!(count_labelled(&window, button, "Réglages Système"), 0);
    assert_eq!(count_labelled(&window, button, "Autoriser"), 0);
    click(&window, &labelled(&window, button, &["Relancer Soufflé"]));
    assert!(relaunched.get());
}

// SOU-370: an alert for a missing permission says what fails and why, and its
// button lands on the check that Settings opens, where the repair is.
#[test]
fn a_missing_permission_alert_opens_the_check_in_one_click() {
    for (code, text) in [
        (
            "PASTE_ACCESSIBILITY_MISSING",
            "Collage impossible : Soufflé n'a pas l'autorisation Accessibilité. Le texte a été copié dans le presse-papiers.",
        ),
        (
            "MICROPHONE_DENIED",
            "Dictée impossible : Soufflé n'a pas l'autorisation Microphone.",
        ),
    ] {
        let window = main_window();
        slint::select_bundled_translation("fr").expect("bundled translation");
        let repaired = Rc::new(std::cell::Cell::new(false));
        window.on_onboarding_repair_requested({
            let repaired = repaired.clone();
            move || repaired.set(true)
        });
        window.set_transcription_status_message(code.into());
        settle();
        assert_eq!(
            count_labelled(&window, AccessibleRole::Text, text),
            1,
            "{code}"
        );
        click(
            &window,
            &labelled(
                &window,
                AccessibleRole::Button,
                &["Vérifier les permissions"],
            ),
        );
        assert!(window.get_settings_open(), "{code}");
        assert_eq!(window.get_settings_tab(), SettingsTab::System, "{code}");
        assert!(window.get_settings_permissions_dialog_open(), "{code}");

        click(
            &window,
            &labelled(&window, AccessibleRole::Button, &["Réparer"]),
        );
        assert!(repaired.get(), "{code}: the repair stays in the check");

        press(&window, Key::Escape);
        assert!(!window.get_settings_permissions_dialog_open(), "{code}");
        assert!(
            window.get_settings_open(),
            "{code}: Escape closes the check, not Settings"
        );
        assert_eq!(window.get_settings_tab(), SettingsTab::System, "{code}");
    }
}

#[test]
fn an_alert_no_permission_solves_does_not_offer_the_check() {
    let window = main_window();
    slint::select_bundled_translation("fr").expect("bundled translation");
    for code in [
        "PASTE_UNCONFIRMED",
        "PASTE_NO_WINDOW",
        "PASTE_FAILED_COPIED",
        "PASTE_AND_COPY_FAILED",
        "MODEL_NOT_DOWNLOADED",
        "MODEL_PREPARING",
        "MODEL_ERROR",
    ] {
        window.set_transcription_status_message(code.into());
        settle();
        assert_eq!(
            count_labelled(&window, AccessibleRole::Button, "Vérifier les permissions"),
            0,
            "{code}"
        );
    }
}

// The button of Settings and the one of the alert open the same check.
#[test]
fn the_settings_button_opens_the_permissions_check() {
    let window = main_window();
    slint::select_bundled_translation("fr").expect("bundled translation");
    window.set_settings_open(true);
    window.set_settings_tab(SettingsTab::System);
    settle();
    click(
        &window,
        &labelled(
            &window,
            AccessibleRole::Button,
            &["Vérifier les permissions"],
        ),
    );
    assert!(window.get_settings_permissions_dialog_open());
}

// SOU-056: every paste failure banner follows the interface language. Only
// the one that no permission check explains names the setting (SOU-447).
#[test]
fn paste_failure_banners_are_translated() {
    let window = main_window();
    slint::select_bundled_translation("en").expect("bundled translation");
    for (code, text) in [
        (
            "PASTE_ACCESSIBILITY_MISSING",
            "Paste failed: Soufflé does not have the Accessibility permission. The text was copied to the clipboard.",
        ),
        (
            "PASTE_FAILED_COPIED",
            "Paste failed. The text was copied to the clipboard.",
        ),
        (
            "PASTE_AND_COPY_FAILED",
            "Paste and copy failed. Recover the text below.",
        ),
        (
            "PASTE_NO_WINDOW",
            "The active app had no window on screen, so the text may not have arrived. It was copied to the clipboard: click where it goes, then press ⌘V.",
        ),
        (
            "PASTE_UNCONFIRMED",
            "macOS may have blocked the paste. The text was copied to the clipboard: press ⌘V if it did not arrive. Then check Soufflé in System Settings > Privacy & Security > System & App Protection Override.",
        ),
    ] {
        window.set_transcription_status_message(code.into());
        settle();
        assert_eq!(
            count_labelled(&window, AccessibleRole::Text, text),
            1,
            "{code}"
        );
    }
    slint::select_bundled_translation("fr").expect("bundled translation");
}

// SOU-355 AC4: Home keeps the full reason of a dictation that did not start.
#[test]
fn home_says_why_a_dictation_did_not_start() {
    let window = main_window();
    slint::select_bundled_translation("fr").expect("bundled translation");
    for (code, text) in [
        (
            "MODEL_NOT_DOWNLOADED",
            "Modèle non téléchargé - ouvrez Paramètres pour le télécharger.",
        ),
        (
            "MICROPHONE_DENIED",
            "Dictée impossible : Soufflé n'a pas l'autorisation Microphone.",
        ),
    ] {
        window.set_transcription_status_message(code.into());
        settle();
        assert_eq!(
            count_labelled(&window, AccessibleRole::Text, text),
            1,
            "{code}"
        );
    }
}

// SOU-374 AC4: a dead capture thread only comes back with the app.
#[test]
fn a_dead_audio_capture_says_to_relaunch_on_home_and_in_settings() {
    let window = main_window();
    slint::select_bundled_translation("fr").expect("bundled translation");
    let text = "La capture audio s'est arrêtée. Relancez Soufflé pour enregistrer à nouveau.";
    let code = souffle_lib::audio::capture::CAPTURE_WORKER_GONE;
    window.set_transcription_status_message(code.into());
    settle();
    assert_eq!(count_labelled(&window, AccessibleRole::Text, text), 1);

    window.set_transcription_status_message("".into());
    window.set_settings_model_error_message(code.into());
    window.set_settings_open(true);
    window.set_settings_tab(SettingsTab::Transcription);
    settle();
    assert_eq!(count_labelled(&window, AccessibleRole::Text, text), 1);
}

#[test]
fn the_high_rate_alert_names_the_rate_in_kilohertz() {
    let window = main_window();
    window.set_settings_open(true);
    window.set_settings_tab(SettingsTab::Audio);
    window.set_settings_sample_rate_high(true);
    for (locale, hz, expected) in [
        ("en", 96_000, "96 kHz"),
        ("en", 88_200, "88.2 kHz"),
        ("fr", 88_200, "88,2 kHz"),
    ] {
        slint::select_bundled_translation(locale).expect("bundled translation");
        window.set_settings_sample_rate_hz(hz);
        settle();
        let shown = window
            .root_element()
            .query_descendants()
            .match_predicate(move |element| {
                element
                    .accessible_label()
                    .is_some_and(|text| text.contains(expected))
            })
            .find_first();
        assert!(shown.is_some(), "{locale}: {expected} is not shown");
    }
}

/// Saving the form writes back the aliases it was opened with, so one accepted
/// meanwhile for the same entry would be lost.
#[test]
fn a_dictionary_suggestion_is_not_accepted_while_an_entry_is_being_edited() {
    let window = main_window();
    slint::select_bundled_translation("en").expect("bundled translation");
    window.set_settings_open(true);
    window.set_settings_tab(SettingsTab::Transcription);
    let models = crate::lists_ui::SettingsListModels::install(&window);
    models.populate_suggestions(&[souffle_lib::db::dictionary::DictionarySuggestion {
        id: 1,
        misspelling: "Olama".into(),
        term: "Ollama".into(),
    }]);
    for editing in [false, true] {
        window.set_settings_dictionary_editing(editing);
        settle();
        let accept = labelled(&window, AccessibleRole::Button, &["Accept Olama → Ollama"]);
        assert_eq!(
            accept.accessible_enabled(),
            Some(!editing),
            "editing: {editing}"
        );
    }
    slint::select_bundled_translation("fr").expect("bundled translation");
}

pub(crate) fn state_in(directory: &std::path::Path) -> Arc<AppState> {
    let db = souffle_lib::db::Database::open(&directory.join("editor.db")).unwrap();
    let (_audio_tx, audio_rx) = crossbeam_channel::unbounded();
    let actor = souffle_lib::pipeline::EngineActorHandle::spawn(
        audio_rx,
        Arc::new(std::sync::atomic::AtomicU64::new(0)),
        Arc::new(Mutex::new(None)),
        Box::new(|_| Err("No engine in the editor fixture".into())),
    )
    .unwrap();
    let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
    Arc::new(AppState::new(
        cmd_tx,
        Arc::new(actor),
        Arc::new(db),
        Arc::new(std::sync::atomic::AtomicU32::new(0)),
    ))
}

/// A database read ends on a worker thread.
pub(crate) fn settle_until(what: &str, reached: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !reached() {
        assert!(std::time::Instant::now() < deadline, "never: {what}");
        std::thread::yield_now();
        settle();
    }
}

/// SOU-361 AC1 to AC4: the lists follow what is learned while Settings are
/// open, and the entry being edited in the form stays as typed.
#[test]
fn open_settings_follow_what_is_learned_and_keep_the_entry_being_edited() {
    use slint::Model;
    use souffle_lib::db::dictionary::DictionaryCorrectionSource;

    let window = main_window();
    let dir = tempfile::tempdir().unwrap();
    let state = state_in(dir.path());
    let edited = state
        .db
        .add_dictionary_entry("Ollama", Some("Olama"), None)
        .unwrap();
    let models = crate::lists_ui::SettingsListModels::install(&window);
    models.populate_dictionary(&state.db.list_dictionary_entries().unwrap());
    crate::lists_ui::connect_dictionary_editing(&window, state.clone(), models.clone());
    crate::lists_ui::connect_dictionary_reload(&window, state.clone(), models);
    window.set_settings_open(true);
    window.set_settings_tab(SettingsTab::Transcription);
    settle();
    window.invoke_settings_dictionary_edit_requested(edited.id as i32);
    window.set_settings_new_dictionary_term_draft("Ollama 2".into());

    let terms = || -> Vec<String> {
        let rows = window.get_settings_dictionary_entries();
        rows.iter().map(|row| row.term.to_string()).collect()
    };
    let changed = || {
        crate::dispatch_native_action(
            &window,
            &state,
            &crate::StartupPresentationGate::new(),
            souffle_lib::native::bridge::NativeAction::DictionaryChanged,
        );
    };

    let observe = |dictation| {
        let learned = state
            .db
            .observe_correction("Kubernetis", "Kubernetes", dictation);
        learned.unwrap()
    };
    assert!(observe("first").is_none());
    let learned = observe("second").expect("learned after two dictations");
    changed();
    settle_until("the learned word is listed", || {
        terms() == ["Kubernetes", "Ollama"]
    });

    state.db.undo_learned_alias(&learned).unwrap();
    changed();
    settle_until("the undone word is gone", || terms() == ["Ollama"]);

    let source = DictionaryCorrectionSource::LiveMeeting;
    let suggested = state
        .db
        .suggest_dictionary_alias("Damian", "Damien", source);
    assert!(suggested.unwrap());
    changed();
    settle_until("the correction to review is listed", || {
        window.get_settings_dictionary_suggestions().row_count() == 1
    });

    assert!(window.get_settings_dictionary_editing());
    assert_eq!(window.get_settings_new_dictionary_term_draft(), "Ollama 2");
    assert_eq!(
        window.get_settings_new_dictionary_pronunciation_draft(),
        "Olama"
    );
    window.invoke_settings_dictionary_save_edit_requested(
        "Ollama 2".into(),
        "Olama".into(),
        "".into(),
    );
    assert_eq!(terms(), ["Ollama 2"]);
}

/// A session on screen, as its start left it, with what the user typed since.
struct LiveSession {
    window: MainWindow,
    state: Arc<AppState>,
    _dir: tempfile::TempDir,
}

impl LiveSession {
    const MEETING: &str = "live";

    fn new(mode: RecordingMode) -> Self {
        let window = main_window();
        let dir = tempfile::tempdir().unwrap();
        let state = state_in(dir.path());
        let profile = souffle_lib::engine::default_transcription_profile();
        *state.machine.lock().unwrap() = match mode {
            RecordingMode::Idle => AppStateMachine::Ready { profile },
            RecordingMode::Dictation => AppStateMachine::RecordingDictation {
                profile,
                session_id: 1,
            },
            RecordingMode::Meeting => {
                let segment = TranscriptionSegment {
                    text: "bonjour".into(),
                    start_time: 0.0,
                    end_time: 1.0,
                    is_final: true,
                    language: None,
                    confidence: None,
                    speaker: None,
                };
                *state.meeting_accumulator.lock().unwrap() =
                    Some(accumulated_meeting(Self::MEETING, segment));
                AppStateMachine::RecordingMeeting {
                    profile,
                    session_id: 1,
                    meeting_id: Self::MEETING.into(),
                }
            }
        };
        window.set_recording_mode(mode);
        Self {
            window,
            state,
            _dir: dir,
        }
    }

    fn act(&self, action: NativeAction) {
        crate::dispatch_native_action(
            &self.window,
            &self.state,
            &crate::StartupPresentationGate::new(),
            action,
        );
    }

    fn refresh(&self) {
        self.act(NativeAction::RefreshRuntime);
    }

    /// The app's own callbacks.
    fn wire(&self) {
        let window = &self.window;
        let cache =
            crate::settings_values::SettingsCache::with_observed(window, Default::default());
        let io =
            crate::settings_io::SettingsIoCoordinator::new(Arc::clone(&self.state), cache.clone());
        let drafts = crate::settings_drafts::SettingsDraftController::new(window, Rc::clone(&io));
        crate::wire_callbacks(
            window,
            Arc::clone(&self.state),
            crate::permissions_ui::PermissionController::new(window, Rc::default()),
            cache,
            io,
            drafts,
            Arc::new(Mutex::new(crate::live_transcript::LiveTranscript::new())),
            crate::dictation_output::fake::FakeOutput::another_app(),
        );
    }
}

/// SOU-446 AC1 and AC2.
#[test]
fn the_audio_page_keeps_three_switches_and_the_lid_choice_under_the_microphones() {
    let window = main_window();
    show_locale(&window, souffle_lib::i18n::UiLocale::En);
    window.set_settings_open(true);
    window.set_settings_tab(SettingsTab::Audio);
    window.set_settings_pause_media_supported(true);
    window.set_settings_pause_media_during_dictation(true);
    let devices = ["Desk", "Studio"].map(|name| AudioInputDevice {
        uid: name.to_lowercase(),
        name: name.into(),
        transport: TransportType::Usb,
        is_default: false,
    });
    let list = microphone_list::build_microphone_list(&devices, &InputPriority::default());
    audio_ui::populate_microphones(&window, &list);
    audio_ui::populate_clamshell_picker(&window, &devices, Some("desk"));
    let chosen = Rc::new(RefCell::new(Vec::new()));
    let log = Rc::clone(&chosen);
    window.on_settings_clamshell_device_changed(move |uid| log.borrow_mut().push(uid));
    settle();

    let switches = ElementQuery::from_root(&window)
        .match_accessible_role(AccessibleRole::Switch)
        .find_all();
    let labels: Vec<_> = switches
        .iter()
        .filter_map(ElementHandle::accessible_label)
        .collect();
    assert_eq!(
        labels,
        [
            "Auto-stop meetings",
            "Pause what plays while you dictate",
            "Also when a meeting starts"
        ]
    );

    let pickers = || {
        ElementQuery::from_root(&window)
            .match_inherits("CatalogPicker")
            .find_all()
    };
    assert!(
        pickers().is_empty(),
        "a Mac without a lid has no such choice"
    );
    window.set_settings_is_laptop(true);
    settle();
    let [picker] = &pickers()[..] else {
        panic!("one choice on a laptop");
    };
    let list = ElementHandle::find_by_element_id(&window, "MicrophoneSection::priority-list")
        .next()
        .expect("the preference order");
    let below = |upper: &ElementHandle, lower: &ElementHandle| {
        upper.absolute_position().y + upper.size().height <= lower.absolute_position().y
    };
    assert!(below(&list, picker) && below(picker, &switches[0]));

    click(&window, picker);
    press(&window, Key::DownArrow);
    press(&window, Key::Return);
    assert_eq!(*chosen.borrow(), ["studio"]);
}

/// SOU-440 AC1 and AC7: off until asked for, meetings after dictations.
#[test]
fn the_switches_that_pause_media_are_saved_and_shown_where_they_can_work() {
    alone(|| {
        const DICTATION: &str = "Pause what plays while you dictate";
        const MEETINGS: &str = "Also when a meeting starts";
        let live = LiveSession::new(RecordingMode::Idle);
        live.wire();
        let window = &live.window;
        show_locale(window, souffle_lib::i18n::UiLocale::En);
        let stored = || {
            let settings = souffle_lib::settings::AppSettings::load(&live.state.db).unwrap();
            let asked = (
                settings.pause_media_during_dictation,
                settings.pause_media_during_meetings,
            );
            crate::media_pause_ui::populate(window, &settings);
            // Depends on the build and on the version of macOS.
            window.set_settings_pause_media_supported(true);
            asked
        };
        let shown = || {
            settle();
            [DICTATION, MEETINGS].map(|label| count_labelled(window, AccessibleRole::Switch, label))
        };
        let toggle = |label| click(window, &labelled(window, AccessibleRole::Switch, &[label]));
        window.set_settings_open(true);
        window.set_settings_tab(SettingsTab::Audio);

        assert_eq!(stored(), (false, false));
        assert_eq!(shown(), [1, 0]);
        toggle(DICTATION);
        settle_until("dictations are saved", || stored() == (true, false));
        assert_eq!(shown(), [1, 1]);
        toggle(MEETINGS);
        settle_until("meetings are saved", || stored() == (true, true));
        toggle(DICTATION);
        settle_until("both are off", || !stored().0);
        assert_eq!(shown(), [1, 0]);

        window.set_settings_pause_media_supported(false);
        assert_eq!(shown(), [0, 0]);
        assert!(cfg!(feature = "private-media") || !souffle_lib::media_pause::supported());
    });
}

/// SOU-372 AC1 and AC2.
#[test]
fn a_meeting_that_dies_closes_its_view_keeps_its_notes_and_says_why() {
    let live = LiveSession::new(RecordingMode::Meeting);
    let window = &live.window;
    window.set_live_notes("typed after the failure".into());
    let weak = window.as_weak();
    let state = Arc::clone(&live.state);
    window.on_stop_requested(move || {
        let stopped = souffle_lib::async_runtime::block_on(crate::stop_meeting(Arc::clone(&state)));
        crate::settle_failed_stop(&weak.unwrap(), &state, stopped.unwrap_err());
    });

    live.state
        .abort_active_session(FailureSource::AudioCapture, "The microphone is gone".into());
    live.refresh();

    assert_eq!(window.get_recording_mode(), RecordingMode::Idle);
    assert_eq!(
        window.get_meeting_status_message(),
        "The microphone is gone"
    );
    let stored = live.state.db.load_meeting(LiveSession::MEETING).unwrap();
    assert_eq!(stored.notes.as_deref(), Some("typed after the failure"));
}

/// SOU-372 AC2: the failure lands while the Stop button's own stop drains, so
/// the notes are those typed until the view closes. The next session that
/// dies has no meeting to name.
#[test]
fn a_meeting_that_dies_while_it_stops_keeps_its_notes_too() {
    let live = LiveSession::new(RecordingMode::Meeting);
    live.state
        .apply_transition(StateAction::StopRecording)
        .unwrap();
    live.state
        .abort_active_session(FailureSource::Model, "The engine is gone".into());
    live.window.set_live_notes("typed during the stop".into());

    crate::settle_failed_stop(&live.window, &live.state, "The engine is gone".into());
    let stored = || {
        let meeting = live.state.db.load_meeting(LiveSession::MEETING).unwrap();
        meeting.notes.unwrap_or_default()
    };
    assert_eq!(stored(), "typed during the stop");

    live.window.set_live_notes("another meeting".into());
    crate::settle_failed_stop(&live.window, &live.state, "Not recording".into());
    assert_eq!(stored(), "typed during the stop");
}

/// SOU-372 AC2, for a stop that ends well: the notes can be edited until the
/// view closes.
#[test]
fn notes_typed_while_a_meeting_stops_are_stored() {
    alone(|| {
        let live = LiveSession::new(RecordingMode::Meeting);
        live.wire();
        let window = &live.window;

        window.set_live_notes("typed before the stop".into());
        window.invoke_stop_requested();
        window.set_live_notes("typed during the stop".into());
        settle_until("the recording view closes", || {
            window.get_recording_mode() == RecordingMode::Idle
        });
        assert_eq!(window.get_meeting_status_message(), "");
        settle_until("the engine this meeting never had is missed", || {
            matches!(
                live.state.current_machine_state().unwrap(),
                AppStateMachine::Downloaded { .. }
            )
        });
        assert_eq!(window.get_meeting_detail_notes(), "typed during the stop");
        let stored = live.state.db.load_meeting(LiveSession::MEETING).unwrap();
        assert_eq!(stored.notes.as_deref(), Some("typed during the stop"));
    });
}

/// A wake resumes the meeting that the sleep stopped (SOU-295), unless the
/// user presses Stop while that stop still ends.
#[test]
fn a_meeting_stopped_as_the_mac_wakes_up_is_not_recorded_again() {
    alone(|| {
        let live = LiveSession::new(RecordingMode::Meeting);
        live.wire();
        let window = &live.window;
        let resumes = Rc::new(std::cell::Cell::new(0));
        let counter = Rc::clone(&resumes);
        window.on_meeting_detail_resume(move || counter.set(counter.get() + 1));
        let machine = || live.state.current_machine_state().unwrap();

        let last_save = live.state.meeting_flush_lock.lock().unwrap();
        souffle_lib::commands::handle_system_will_sleep(&live.state);
        settle_until("the sleep stops the meeting", || {
            matches!(machine(), AppStateMachine::Stopping { .. })
        });
        live.act(NativeAction::SystemWokeUp);
        window.invoke_stop_requested();
        window.set_live_notes("typed during the stop".into());
        drop(last_save);
        settle_until("the meeting is saved", || {
            !matches!(machine(), AppStateMachine::Stopping { .. })
        });
        live.refresh();
        settle_until("the recording view closes", || {
            window.get_recording_mode() == RecordingMode::Idle
        });

        assert_eq!(resumes.get(), 0, "the user has ended this meeting");
        assert_eq!(window.get_meeting_status_message(), "");
        let stored = live.state.db.load_meeting(LiveSession::MEETING).unwrap();
        assert_eq!(stored.notes.as_deref(), Some("typed during the stop"));
    });
}

/// SOU-372 AC1 and AC4.
#[test]
fn a_dictation_that_dies_closes_its_view_and_keeps_its_text_for_recovery() {
    let live = LiveSession::new(RecordingMode::Dictation);
    let window = &live.window;
    window.set_live_text("on se voit mardi".into());
    let weak = window.as_weak();
    let state = Arc::clone(&live.state);
    window.on_stop_requested(move || {
        let stopped =
            souffle_lib::async_runtime::block_on(crate::stop_dictation(Arc::clone(&state)))
                .map(|_| ());
        let transcript = Arc::new(Mutex::new(crate::live_transcript::LiveTranscript::new()));
        crate::settle_stopped_dictation(
            &weak.unwrap(),
            &transcript,
            crate::DictationEndIntent::Finalize,
            stopped,
        );
    });

    live.state
        .abort_active_session(FailureSource::Model, "The engine is gone".into());
    live.refresh();

    assert_eq!(window.get_recording_mode(), RecordingMode::Idle);
    assert_eq!(
        window.get_transcription_status_message(),
        "The engine is gone"
    );
    assert_eq!(window.get_dictation_recovery_text(), "on se voit mardi");
    assert_eq!(window.get_live_text(), "");
}

/// SOU-372 AC3: a session can die between its start and the end of its
/// "Starting" state, and nothing changes in the machine afterwards.
#[test]
fn a_session_that_dies_during_its_start_is_closed_once_the_start_settles() {
    let live = LiveSession::new(RecordingMode::Meeting);
    let window = &live.window;
    let stops = Rc::new(std::cell::Cell::new(0));
    let counter = Rc::clone(&stops);
    window.on_stop_requested(move || counter.set(counter.get() + 1));
    window.set_recording_starting(true);

    live.state
        .abort_active_session(FailureSource::Model, "The engine is gone".into());
    live.refresh();
    assert_eq!(stops.get(), 0, "the start owns its view");

    crate::settle_recording_start(window, Ok(())).unwrap();
    crate::recording_started(
        window,
        &live.state,
        &std::sync::atomic::AtomicBool::new(false),
    );
    assert_eq!(stops.get(), 1);
}

/// The real lists on a database of their own, with the actions of the user and
/// what the backend announces.
struct LearnedWords {
    window: MainWindow,
    state: Arc<AppState>,
    _dir: tempfile::TempDir,
}

impl LearnedWords {
    fn new() -> Self {
        let window = main_window();
        slint::select_bundled_translation("en").expect("bundled translation");
        window.set_onboarding_open(false);
        let dir = tempfile::tempdir().unwrap();
        let state = state_in(dir.path());
        let models = crate::lists_ui::SettingsListModels::install(&window);
        crate::lists_ui::connect_dictionary_reload(&window, state.clone(), models.clone());
        crate::lists_ui::connect_dictionary_review(&window, state.clone(), models);
        Self {
            window,
            state,
            _dir: dir,
        }
    }

    fn learn(&self, misspelling: &str, term: &str) {
        for dictation in ["first", "second"] {
            self.state
                .db
                .observe_correction(misspelling, term, dictation)
                .unwrap();
        }
        self.reload();
    }

    fn reload(&self) {
        crate::dispatch_native_action(
            &self.window,
            &self.state,
            &crate::StartupPresentationGate::new(),
            souffle_lib::native::bridge::NativeAction::DictionaryChanged,
        );
    }

    fn count(&self, role: AccessibleRole, label: &str) -> usize {
        let label = label.to_string();
        self.window
            .root_element()
            .query_descendants()
            .match_predicate(move |element| {
                element.accessible_role() == Some(role)
                    && element
                        .accessible_label()
                        .is_some_and(|text| text == label.as_str())
            })
            .find_all()
            .len()
    }
}

/// SOU-363 AC1, AC2 and AC3.
#[test]
fn a_learned_word_is_marked_on_its_row_until_it_is_validated() {
    let words = LearnedWords::new();
    let window = &words.window;
    words
        .state
        .db
        .add_dictionary_entry("Ollama", Some("Olama"), None)
        .unwrap();
    window.set_settings_open(true);
    window.set_settings_tab(SettingsTab::Transcription);
    words.learn("Kubernetis", "Kubernetes");
    let marks = || words.count(AccessibleRole::Text, "To review");
    settle_until("the learned word is marked", || marks() == 1);
    assert_eq!(words.count(AccessibleRole::Button, "Confirm Ollama"), 0);
    let height = window.get_settings_dictionary_content_height();

    click(
        window,
        &labelled(window, AccessibleRole::Button, &["Confirm Kubernetes"]),
    );
    settle_until("the mark is gone", || marks() == 0);
    assert_eq!(window.get_settings_dictionary_count(), 2);
    assert!(window.get_settings_dictionary_content_height() < height);
    slint::select_bundled_translation("fr").expect("bundled translation");
}

/// SOU-378 AC2: each answer removes the button that had the focus.
#[test]
fn escape_closes_settings_after_an_answer_to_a_learned_word() {
    for answer in [
        "Confirm Kubernetes",
        "Delete",
        "Accept Olama → Ollama",
        "Dismiss Olama → Ollama",
    ] {
        let words = LearnedWords::new();
        let window = &words.window;
        let (weak, state) = (window.as_weak(), words.state.clone());
        window.on_settings_dictionary_delete_requested(move |id| {
            state.db.delete_dictionary_entry(id.into()).unwrap();
            weak.unwrap().invoke_settings_dictionary_reload_requested();
        });
        let (weak, state) = (window.as_weak(), words.state.clone());
        window.on_settings_dictionary_suggestion_accept_requested(move |id| {
            state.db.accept_dictionary_suggestion(id.into()).unwrap();
            weak.unwrap().invoke_settings_dictionary_reload_requested();
        });
        let (weak, state) = (window.as_weak(), words.state.clone());
        window.on_settings_dictionary_suggestion_dismiss_requested(move |id| {
            state.db.dismiss_dictionary_suggestion(id.into()).unwrap();
            weak.unwrap().invoke_settings_dictionary_reload_requested();
        });
        words.learn("Kubernetis", "Kubernetes");
        words
            .state
            .db
            .suggest_dictionary_alias(
                "Olama",
                "Ollama",
                souffle_lib::db::dictionary::DictionaryCorrectionSource::LiveMeeting,
            )
            .unwrap();
        words.reload();
        click(window, &gear(window));
        window.set_settings_tab(SettingsTab::Transcription);
        settle_until("both lists are read", || {
            words.count(AccessibleRole::Button, answer) == 1
        });
        click(window, &labelled(window, AccessibleRole::Button, &[answer]));
        settle_until("the answer is stored", || {
            words.count(AccessibleRole::Button, answer) == 0
        });
        assert!(window.get_settings_open(), "{answer}");
        assert_escape_leaves_settings_for_the_gear(window, answer);
    }
    slint::select_bundled_translation("fr").expect("bundled translation");
}

/// SOU-363 AC5, AC6 and AC7.
#[test]
fn the_home_reminder_opens_the_list_and_comes_back_only_for_a_new_word() {
    let words = LearnedWords::new();
    let window = &words.window;
    window
        .window()
        .set_size(slint::PhysicalSize::new(WIDTH, 760));
    for index in 0..40 {
        let term = format!("Alpha {index:02}");
        words
            .state
            .db
            .add_dictionary_entry(&term, None, None)
            .unwrap();
    }
    words.reload();
    settle_until("the list is read", || {
        window.get_settings_dictionary_count() == 40
    });
    assert_eq!(window.get_dictionary_reminder_count(), 0);

    words.learn("Kubernetis", "Kubernetes");
    words.learn("Olama", "Ollama");
    let shown = |count| {
        let title = format!("{count} words to review in the dictionary");
        words.count(AccessibleRole::Groupbox, &title) == 1
    };
    settle_until("the reminder counts both words", || shown(2));
    let hint = "Soufflé added what it learned from your corrections. The dictionary corrects your transcriptions: a mistake that keeps coming back may come from it.";
    assert_eq!(words.count(AccessibleRole::Text, hint), 1);

    let open = labelled(window, AccessibleRole::Button, &["Open the dictionary"]);
    click(window, &open);
    settle();
    assert!(window.get_settings_open());
    assert_eq!(window.get_settings_tab(), SettingsTab::Transcription);
    // The list is scrolled to the first word to review, and the page to the
    // list: its button is inside what the page shows, below the tabs.
    let page = ElementQuery::from_root(window)
        .match_inherits("SettingsTabPage")
        .find_first()
        .expect("the settings page");
    settle_until("the first word to review is on screen", || {
        let validate = labelled(window, AccessibleRole::Button, &["Confirm Kubernetes"]);
        let top = validate.absolute_position().y - page.absolute_position().y;
        top >= 0.0 && top + validate.size().height <= page.size().height
    });

    window.set_settings_open(false);
    settle();
    let close = ElementQuery::from_root(window)
        .match_inherits("StatusBanner")
        .find_first()
        .expect("the reminder")
        .query_descendants()
        .match_inherits("KitIconButton")
        .find_first()
        .expect("its close button");
    click(window, &close);
    let waiting = || {
        let entries = words.state.db.list_dictionary_entries().unwrap();
        let mut aliases = entries.iter().flat_map(|entry| &entry.to_review);
        aliases.any(|review| !review.reminder_dismissed)
    };
    settle_until("the choice is stored", || !waiting());
    words.reload();
    for _ in 0..20 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        settle();
        assert_eq!(window.get_dictionary_reminder_count(), 0);
    }

    words.learn("Damian", "Damien");
    settle_until("a new word brings it back with all of them", || shown(3));
    slint::select_bundled_translation("fr").expect("bundled translation");
}

fn accumulated_meeting(id: &str, segment: TranscriptionSegment) -> MeetingAccumulator {
    MeetingAccumulator {
        write_lease: None,
        id: id.into(),
        title: "Point budget".into(),
        existing_segments: Vec::new(),
        new_segments: vec![segment],
        recording_sessions: Vec::new(),
        session_started_at: chrono::Utc::now(),
        transcription_profile: souffle_lib::engine::default_transcription_profile(),
        summary: None,
        summary_is_stale: false,
        summary_model: None,
        summary_generated_at: None,
        structured_summary: None,
        notes: None,
        calendar_event_id: None,
        participants: Vec::new(),
        persisted_new_count: 0,
    }
}

#[derive(Clone, Copy, Debug)]
enum EditorKind {
    LiveMeeting,
    FinishedMeeting,
}

#[derive(Clone, Copy, Debug)]
enum EditorClose {
    Save,
    Cancel,
    CloseButton,
    Escape,
    Backdrop,
}

/// A window whose meeting has one paragraph to correct, with the real editor
/// callbacks behind it.
struct EditedMeeting {
    window: MainWindow,
    state: Arc<AppState>,
    live: crate::live_view::LiveTranscriptState,
    kind: EditorKind,
    _dir: tempfile::TempDir,
}

impl EditedMeeting {
    fn new(kind: EditorKind) -> Self {
        let window = main_window();
        window.set_onboarding_open(false);
        window
            .window()
            .set_size(slint::PhysicalSize::new(WIDTH, 760));
        let dir = tempfile::tempdir().unwrap();
        let state = state_in(dir.path());
        let live = Arc::new(Mutex::new(crate::live_transcript::LiveTranscript::new()));
        let segment = TranscriptionSegment {
            text: "le bugdet".into(),
            start_time: 0.0,
            end_time: 1.0,
            is_final: true,
            language: None,
            confidence: None,
            speaker: Some(Speaker::Me),
        };
        let accumulator = accumulated_meeting("meeting", segment.clone());
        match kind {
            EditorKind::LiveMeeting => {
                crate::live_edit::wire_callbacks(&window, state.clone(), live.clone());
                *state.meeting_accumulator.lock().unwrap() = Some(accumulator);
                window.set_recording_mode(RecordingMode::Meeting);
                crate::live_view::apply_live_segment(&window, &live, &segment);
            }
            EditorKind::FinishedMeeting => {
                let transcript = Rc::new(RefCell::new(None));
                crate::detail_edit::wire_callbacks(&window, state.clone(), transcript.clone());
                let meeting = accumulator.into_transcript(chrono::Utc::now());
                state.db.save_meeting(&meeting).unwrap();
                window.set_active_meeting_id("meeting".into());
                window.set_meeting_detail_transcript_segment_count(1);
                crate::transcript_window::mount_meeting(&window, &meeting, &transcript);
                window.set_meeting_detail_view(crate::MeetingDetailView::Transcript);
            }
        }
        settle();
        Self {
            window,
            state,
            live,
            kind,
            _dir: dir,
        }
    }

    fn is_open(&self) -> bool {
        self.editor().is_some()
    }

    fn editor(&self) -> Option<ElementHandle> {
        ElementQuery::from_root(&self.window)
            .match_inherits("LiveParagraphEditor")
            .find_first()
    }

    fn in_editor(&self, type_name: &str) -> Vec<ElementHandle> {
        self.editor()
            .expect("the editor is open")
            .query_descendants()
            .match_inherits(type_name)
            .find_all()
    }

    fn open(&self) {
        click(
            &self.window,
            &labelled(
                &self.window,
                AccessibleRole::Button,
                &["Corriger", "Correct"],
            ),
        );
        assert!(self.is_open(), "{:?}: the editor opens", self.kind);
    }

    fn typed(&self) -> String {
        match self.kind {
            EditorKind::LiveMeeting => self.window.get_live_edit_text(),
            EditorKind::FinishedMeeting => self.window.get_detail_edit_text(),
        }
        .into()
    }

    fn stored(&self) -> String {
        match self.kind {
            EditorKind::LiveMeeting => {
                let accumulator = self.state.meeting_accumulator.lock().unwrap();
                accumulator.as_ref().unwrap().new_segments[0].text.clone()
            }
            EditorKind::FinishedMeeting => {
                let meeting = self.state.db.load_meeting("meeting").unwrap();
                meeting.segments[0].text.clone()
            }
        }
    }

    fn close(&self, path: EditorClose) {
        let window = &self.window;
        match path {
            EditorClose::Save => click(window, &self.in_editor("DialogActionButton")[1]),
            EditorClose::Cancel => click(window, &self.in_editor("DialogActionButton")[0]),
            EditorClose::CloseButton => click(window, &self.in_editor("DialogCloseButton")[0]),
            EditorClose::Escape => press(window, Key::Escape),
            // The press lands on the scrim, above the gear.
            EditorClose::Backdrop => click(window, &gear(window)),
        }
        // A save ends on a worker thread.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while self.is_open() {
            assert!(
                std::time::Instant::now() < deadline,
                "{:?} {path:?}: the editor stays open",
                self.kind
            );
            std::thread::yield_now();
            settle();
        }
        assert!(!window.get_settings_open(), "{:?} {path:?}", self.kind);
    }

    fn assert_background_is_inert(&self, context: &str) {
        let gear = gear(&self.window);
        assert_eq!(gear.accessible_enabled(), Some(false), "{context}");
        gear.invoke_accessible_default_action();
        settle();
        assert!(!self.window.get_settings_open(), "{context}");
    }

    /// The gear opens Settings with the mouse, then closes it again.
    fn assert_window_answers(&self, context: &str) {
        for open in [true, false] {
            click(&self.window, &gear(&self.window));
            assert_eq!(self.window.get_settings_open(), open, "{context}");
        }
    }
}

/// SOU-364 AC1, AC2, AC3 and AC4: twice in a row, so a second correction
/// starts from the same window state as the first.
#[test]
fn the_window_answers_after_every_way_to_close_a_paragraph_editor() {
    for kind in [EditorKind::FinishedMeeting, EditorKind::LiveMeeting] {
        for path in [
            EditorClose::Save,
            EditorClose::Cancel,
            EditorClose::CloseButton,
            EditorClose::Escape,
            EditorClose::Backdrop,
        ] {
            let meeting = EditedMeeting::new(kind);
            meeting.assert_window_answers("before any correction");
            for round in 1..=2 {
                let context = format!("{kind:?} {path:?} round {round}");
                let before = meeting.stored();
                meeting.open();
                assert_eq!(meeting.typed(), before, "{context}");
                meeting.assert_background_is_inert(&context);

                click(&meeting.window, &meeting.in_editor("KitTextArea")[0]);
                press(&meeting.window, Key::End);
                press(&meeting.window, 'x');
                assert_eq!(meeting.typed(), format!("{before}x"), "{context}");

                meeting.close(path);
                let expected = match path {
                    EditorClose::Save => format!("{before}x"),
                    EditorClose::Cancel
                    | EditorClose::CloseButton
                    | EditorClose::Escape
                    | EditorClose::Backdrop => before,
                };
                assert_eq!(meeting.stored(), expected, "{context}");
                meeting.assert_window_answers(&context);
            }
        }
    }
}

/// SOU-364 AC4: the keyboard is in the editor as soon as it opens.
#[test]
fn escape_closes_a_paragraph_editor_that_was_just_opened() {
    for kind in [EditorKind::FinishedMeeting, EditorKind::LiveMeeting] {
        let meeting = EditedMeeting::new(kind);
        for _ in 0..2 {
            meeting.open();
            meeting.close(EditorClose::Escape);
        }
        meeting.assert_window_answers(&format!("{kind:?}"));
    }
}

/// SOU-364 AC2.
#[test]
fn the_window_answers_when_the_meeting_stops_under_its_paragraph_editor() {
    type Stop = fn(&EditedMeeting);
    let stops: [(&str, Stop); 3] = [
        ("stop requested", |meeting| {
            meeting.window.set_recording_stop_pending(true)
        }),
        ("recording over", |meeting| {
            meeting.window.set_recording_mode(RecordingMode::Idle)
        }),
        ("transcript cleared", |meeting| {
            crate::clear_live_transcript(&meeting.window, &meeting.live)
        }),
    ];
    for (name, stop) in stops {
        let meeting = EditedMeeting::new(EditorKind::LiveMeeting);
        meeting.open();
        stop(&meeting);
        settle();
        assert!(!meeting.is_open(), "{name}");
        meeting.assert_window_answers(name);
    }
}

/// SOU-364 AC3: the two dialogs do not release the window for each other.
#[test]
fn a_permissions_dialog_over_a_paragraph_editor_keeps_the_window_inert() {
    for kind in [EditorKind::FinishedMeeting, EditorKind::LiveMeeting] {
        let meeting = EditedMeeting::new(kind);
        let window = &meeting.window;
        meeting.open();
        window.set_settings_permissions_dialog_open(true);
        settle();
        meeting.assert_background_is_inert("both dialogs");
        window.set_settings_permissions_dialog_open(false);
        settle();
        meeting.assert_background_is_inert("the editor again");

        window.set_settings_permissions_dialog_open(true);
        settle();
        match kind {
            EditorKind::LiveMeeting => window.set_recording_mode(RecordingMode::Idle),
            EditorKind::FinishedMeeting => window.set_detail_edit_open(false),
        }
        settle();
        assert!(!meeting.is_open());
        meeting.assert_background_is_inert("the permissions dialog alone");
        window.set_settings_permissions_dialog_open(false);
        settle();
        meeting.assert_window_answers("both closed");
    }
}
