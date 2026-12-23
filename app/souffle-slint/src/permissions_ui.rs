//! Shared permission observation/controller for onboarding and Settings.
//!
//! Both surfaces project the same snapshot and use the same bounded poll.
//! The controller owns only a weak Slint window handle; timers and async
//! completions hold a weak controller handle so closing the surface cannot
//! retain either one.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use slint::ComponentHandle;
use souffle_lib::permissions::{
    PermState, PermissionKind, PermissionStatus, RepairAccessibilityResult,
};

use crate::failures::{RepeatedFailure, log_safe};
use crate::{AccessibilityRepairNotice, MainWindow, onboarding_ui};

const PERMISSION_POLL_INTERVAL: Duration = Duration::from_millis(600);
/// Each repair ends in a `tccutil reset`. Resets chained a few seconds
/// apart left macOS no time to recreate the row (SOU-329), and the repair
/// itself already waits for it, so the button stays off well past that.
const REPAIR_COOLDOWN: Duration = Duration::from_secs(10);
/// A grant this process has not seen yet usually catches up on its own
/// within a poll or two. Only one that lasts is worth a relaunch.
const RELAUNCH_NOTICE_DELAY: Duration = Duration::from_secs(3);

/// What the last repair found, kept for the notice under the rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepairReport {
    NothingToRepair,
    ProcessBehind,
    EntryRegistered,
    EntryMissing,
}

fn repair_report(result: &RepairAccessibilityResult) -> RepairReport {
    match result.skipped_because {
        Some(PermState::GrantedStale) => RepairReport::ProcessBehind,
        Some(_) => RepairReport::NothingToRepair,
        None if result.entry_registered => RepairReport::EntryRegistered,
        None => RepairReport::EntryMissing,
    }
}

/// The repair line under the rows. A live Granted retires every repair
/// instruction; a grant this process has missed asks for a relaunch once it
/// has lasted, or at once when a repair has just found exactly that.
fn repair_notice(
    accessibility: PermState,
    stale_for: Option<Duration>,
    last_repair: Option<RepairReport>,
) -> AccessibilityRepairNotice {
    if accessibility == PermState::GrantedStale
        && (stale_for.is_some_and(|stale| stale >= RELAUNCH_NOTICE_DELAY)
            || last_repair == Some(RepairReport::ProcessBehind))
    {
        return AccessibilityRepairNotice::Relaunch;
    }
    let granted = accessibility == PermState::Granted;
    match last_repair {
        Some(RepairReport::NothingToRepair) if granted => AccessibilityRepairNotice::Healthy,
        Some(RepairReport::EntryRegistered) if !granted => {
            AccessibilityRepairNotice::EnableInSettings
        }
        Some(RepairReport::EntryMissing) if !granted => AccessibilityRepairNotice::NotRegistered,
        _ => AccessibilityRepairNotice::None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollTransition {
    Start,
    Stop,
    Unchanged,
}

#[derive(Debug, Default)]
struct PollLifecycle {
    active: bool,
    generation: u64,
}

impl PollLifecycle {
    fn update(&mut self, active: bool) -> PollTransition {
        if self.active == active {
            return PollTransition::Unchanged;
        }
        self.active = active;
        self.generation = self.generation.wrapping_add(1);
        if active {
            PollTransition::Start
        } else {
            PollTransition::Stop
        }
    }

    #[cfg(test)]
    fn timer_count(&self) -> usize {
        usize::from(self.active)
    }
}

#[derive(Clone)]
struct PermissionViewState {
    status: PermissionStatus,
    busy: [bool; 3],
}

impl Default for PermissionViewState {
    fn default() -> Self {
        Self {
            status: PermissionStatus {
                microphone: PermState::Unknown,
                system_audio: PermState::Unknown,
                accessibility: PermState::Unknown,
                calendar: PermState::Unknown,
            },
            busy: [false; 3],
        }
    }
}

impl PermissionViewState {
    fn observe(&mut self, status: PermissionStatus) {
        self.status = status;
    }
}

/// Whether a permission surface is on screen, so the TCC poll should run.
/// SOU-282: gated on the window being visible (not closed, not fully
/// covered), deliberately not on focus - the user grants a permission in
/// System Settings while this window stays visible but unfocused, and the
/// row must update within one poll.
fn poll_surface_active(
    permission_dialog_open: bool,
    onboarding_on_permissions: bool,
    window_visible: bool,
) -> bool {
    (permission_dialog_open || onboarding_on_permissions) && window_visible
}

pub(crate) struct PermissionController {
    window: slint::Weak<MainWindow>,
    state: RefCell<PermissionViewState>,
    lifecycle: RefCell<PollLifecycle>,
    poll_timer: RefCell<Option<slint::Timer>>,
    cooldown_timer: RefCell<Option<slint::Timer>>,
    refresh_in_flight: Cell<bool>,
    repair_in_flight: Cell<bool>,
    /// Internal anti-spam state for the Accessibility repair. Unlike the
    /// `onboarding-repair-cooldown` window property (pure display), this must
    /// stay armed even when the surface closes mid-repair, so reopening the
    /// panel cannot immediately re-run `tccutil reset`.
    cooldown_active: Cell<bool>,
    observation_revision: Cell<u64>,
    applied_revision: Cell<u64>,
    last_repair: Cell<Option<RepairReport>>,
    /// Why the last request or repair failed, for the line under the rows.
    /// Each poll writes that line again and must not erase it.
    action_error: RefCell<Option<(PermissionKind, String)>>,
    read_failure: RepeatedFailure,
    /// Since when every observation has read `GrantedStale`.
    stale_since: Cell<Option<Instant>>,
    /// SOU-282: the main window's visibility, shared with
    /// `WindowActivity` in main.rs. A Settings panel left open behind a
    /// closed or fully covered window must not keep polling TCC.
    window_visible: Rc<Cell<bool>>,
}

impl PermissionController {
    pub(crate) fn new(window: &MainWindow, window_visible: Rc<Cell<bool>>) -> Rc<Self> {
        Rc::new(Self {
            window: window.as_weak(),
            state: RefCell::new(PermissionViewState::default()),
            lifecycle: RefCell::new(PollLifecycle::default()),
            poll_timer: RefCell::new(None),
            cooldown_timer: RefCell::new(None),
            refresh_in_flight: Cell::new(false),
            repair_in_flight: Cell::new(false),
            cooldown_active: Cell::new(false),
            observation_revision: Cell::new(0),
            applied_revision: Cell::new(0),
            last_repair: Cell::new(None),
            action_error: RefCell::new(None),
            read_failure: RepeatedFailure::default(),
            stale_since: Cell::new(None),
            window_visible,
        })
    }

    pub(crate) fn status(&self) -> PermissionStatus {
        self.state.borrow().status.clone()
    }

    pub(crate) fn project(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let state = self.state.borrow();
        onboarding_ui::populate_permission_rows(&window, &state.status, state.busy);
        window
            .set_onboarding_accessibility_granted(state.status.accessibility == PermState::Granted);
        window.set_onboarding_repair_notice(repair_notice(
            state.status.accessibility,
            self.stale_since.get().map(|since| since.elapsed()),
            self.last_repair.get(),
        ));
    }

    fn track_staleness(&self, accessibility: PermState) {
        let since = (accessibility == PermState::GrantedStale)
            .then(|| self.stale_since.get().unwrap_or_else(Instant::now));
        self.stale_since.set(since);
    }

    /// Another copy of the app can take over the Accessibility row; looked
    /// up once each time a permission surface opens, off the UI thread.
    fn refresh_duplicate_app(&self) {
        let window = self.window.clone();
        let lookup = slint::spawn_local(async move {
            let duplicates = souffle_lib::async_runtime::spawn_blocking(
                souffle_lib::permissions::duplicate_app_bundles,
            )
            .await
            .unwrap_or_default();
            // One path is enough to act on: Launch Services can list dozens
            // of stale build copies.
            let text = duplicates
                .first()
                .map(|path| path.display().to_string())
                .unwrap_or_default();
            if let Some(window) = window.upgrade() {
                window.set_onboarding_duplicate_app(text.into());
            }
        });
        // Advisory only: without an event loop (unit tests) there is no
        // surface to warn on.
        if let Err(error) = lookup {
            tracing::warn!("Duplicate app lookup not scheduled: {}", log_safe(error));
        }
    }

    fn surface_active(&self) -> bool {
        self.window.upgrade().is_some_and(|window| {
            poll_surface_active(
                window.get_settings_permissions_dialog_open(),
                window.get_onboarding_open()
                    && window.get_onboarding_step() == crate::OnboardingStep::Permissions,
                self.window_visible.get(),
            )
        })
    }

    pub(crate) fn sync_activity(self: &Rc<Self>) {
        let active = self.surface_active();
        let transition = self.lifecycle.borrow_mut().update(active);
        match transition {
            PollTransition::Start => {
                let timer = slint::Timer::default();
                let controller = Rc::downgrade(self);
                timer.start(
                    slint::TimerMode::Repeated,
                    PERMISSION_POLL_INTERVAL,
                    move || {
                        if let Some(controller) = controller.upgrade() {
                            controller.refresh();
                        }
                    },
                );
                *self.poll_timer.borrow_mut() = Some(timer);
                // Re-project internal repair state on reopen: a repair still
                // in flight shows busy again, and a cooldown armed while the
                // surface was closed keeps the button disabled.
                if let Some(window) = self.window.upgrade() {
                    window.set_onboarding_repair_busy(self.repair_in_flight.get());
                    window.set_onboarding_repair_cooldown(self.cooldown_active.get());
                }
                self.refresh_duplicate_app();
                self.refresh();
            }
            PollTransition::Stop => {
                *self.poll_timer.borrow_mut() = None;
                // Keep `cooldown_timer` alive: the anti-spam cooldown is
                // internal state and must expire on schedule even while the
                // surface is closed.
                if let Some(window) = self.window.upgrade() {
                    window.set_onboarding_repair_busy(false);
                    window.set_onboarding_repair_cooldown(false);
                }
                // The notice is display-only: it must not reappear stale on
                // the next open.
                self.last_repair.set(None);
                self.show_action_error(None);
                self.project();
            }
            PollTransition::Unchanged => {}
        }
    }

    pub(crate) fn refresh(self: &Rc<Self>) {
        if !self.surface_active()
            || self.refresh_in_flight.get()
            || self.repair_in_flight.get()
            || self.state.borrow().busy.iter().any(|busy| *busy)
        {
            return;
        }
        self.refresh_in_flight.set(true);
        let generation = self.lifecycle.borrow().generation;
        let revision = self.begin_observation();
        let controller = Rc::downgrade(self);
        slint::spawn_local(async move {
            let result = souffle_lib::commands::get_permission_status().await;
            let Some(controller) = controller.upgrade() else {
                return;
            };
            controller.refresh_in_flight.set(false);
            if generation != controller.lifecycle.borrow().generation
                || !controller.surface_active()
                || controller.state.borrow().busy.iter().any(|busy| *busy)
            {
                return;
            }
            controller.apply_observation(revision, result);
        })
        .expect("slint event loop not running");
    }

    fn show_action_error(&self, error: Option<(PermissionKind, String)>) {
        if let Some(window) = self.window.upgrade() {
            let text = error.as_ref().map(|(_, text)| text.as_str());
            window.set_onboarding_permissions_error(text.unwrap_or_default().into());
        }
        self.action_error.replace(error);
    }

    fn begin_observation(&self) -> u64 {
        let revision = self.observation_revision.get().wrapping_add(1);
        self.observation_revision.set(revision);
        revision
    }

    fn apply_observation(&self, revision: u64, result: Result<PermissionStatus, String>) {
        if revision < self.applied_revision.get() {
            return;
        }
        self.applied_revision.set(revision);
        let Some(window) = self.window.upgrade() else {
            return;
        };
        if let Some(error) = self.read_failure.news(&result) {
            tracing::error!("Failed to read the permissions: {error}");
        }
        match result {
            Ok(status) => {
                self.track_staleness(status.accessibility);
                let unresolved = self.action_error.take().filter(|(kind, _)| {
                    onboarding_ui::state_of(&status, *kind) != PermState::Granted
                });
                self.show_action_error(unresolved);
                self.state.borrow_mut().observe(status);
                self.project();
            }
            Err(error) => window.set_onboarding_permissions_error(error.into()),
        }
    }

    pub(crate) fn request(self: &Rc<Self>, kind: PermissionKind) {
        let Some(index) = onboarding_ui::row_index(kind) else {
            return;
        };
        self.state.borrow_mut().busy[index] = true;
        self.show_action_error(None);
        self.project();
        let revision = self.begin_observation();
        let controller = Rc::downgrade(self);
        slint::spawn_local(async move {
            let request = souffle_lib::commands::request_permission(kind).await;
            let observation = souffle_lib::commands::get_permission_status().await;
            let Some(controller) = controller.upgrade() else {
                return;
            };
            controller.state.borrow_mut().busy[index] = false;
            controller.settle_request(kind, revision, request, observation);
        })
        .expect("slint event loop not running");
    }

    fn settle_request(
        &self,
        kind: PermissionKind,
        revision: u64,
        request: Result<PermState, String>,
        observation: Result<PermissionStatus, String>,
    ) {
        if let Err(error) = request {
            tracing::error!("Failed to request a permission: {}", log_safe(&error));
            self.show_action_error(Some((kind, error)));
        }
        self.apply_observation(revision, observation);
    }

    pub(crate) fn open_settings(&self, kind: PermissionKind) {
        souffle_lib::commands::open_permission_settings(kind);
    }

    pub(crate) fn repair_accessibility(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        window.set_onboarding_repair_busy(true);
        self.last_repair.set(None);
        self.show_action_error(None);
        self.project();
        self.repair_in_flight.set(true);
        let revision = self.begin_observation();
        let controller = Rc::downgrade(self);
        slint::spawn_local(async move {
            let repair = souffle_lib::commands::repair_accessibility_permission().await;
            // The repair result says what was attempted, never what TCC now
            // grants. Only a fresh observation may change the row to Granted.
            let observation = souffle_lib::commands::get_permission_status().await;
            if let Some(controller) = controller.upgrade() {
                controller.settle_repair(revision, repair, observation);
            }
        })
        .expect("slint event loop not running");
    }

    fn settle_repair(
        self: &Rc<Self>,
        revision: u64,
        repair: Result<RepairAccessibilityResult, String>,
        observation: Result<PermissionStatus, String>,
    ) {
        self.repair_in_flight.set(false);
        let Some(window) = self.window.upgrade() else {
            return;
        };
        window.set_onboarding_repair_busy(false);
        match repair {
            Ok(result) => {
                // A surface closed before the repair finished keeps no
                // notice for the next open.
                if self.surface_active() {
                    self.last_repair.set(Some(repair_report(&result)));
                }
                self.start_repair_cooldown();
            }
            Err(error) => {
                tracing::error!("Failed to repair Accessibility: {}", log_safe(&error));
                self.show_action_error(Some((PermissionKind::Accessibility, error)));
            }
        }
        self.apply_observation(revision, observation);
        self.project();
    }

    fn start_repair_cooldown(self: &Rc<Self>) {
        // Arm the internal cooldown unconditionally: a repair that actually
        // ran must not be re-triggerable right away, even when the surface
        // closed before the async call resolved. Only the window property
        // (display) is gated on the surface being visible.
        self.cooldown_active.set(true);
        if self.surface_active()
            && let Some(window) = self.window.upgrade()
        {
            window.set_onboarding_repair_cooldown(true);
        }
        let timer = slint::Timer::default();
        let controller: Weak<Self> = Rc::downgrade(self);
        timer.start(slint::TimerMode::SingleShot, REPAIR_COOLDOWN, move || {
            if let Some(controller) = controller.upgrade() {
                controller.cooldown_active.set(false);
                if let Some(window) = controller.window.upgrade() {
                    window.set_onboarding_repair_cooldown(false);
                }
                *controller.cooldown_timer.borrow_mut() = None;
            }
        });
        *self.cooldown_timer.borrow_mut() = Some(timer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(state: PermState) -> PermissionStatus {
        PermissionStatus {
            microphone: state,
            system_audio: state,
            accessibility: state,
            calendar: state,
        }
    }

    #[test]
    fn settings_permission_timer_follows_the_actual_dialog() {
        i_slint_backend_testing::init_no_event_loop();
        let window = crate::settings_kit::new_window().unwrap();
        let visible = Rc::new(Cell::new(true));
        let controller = PermissionController::new(&window, visible.clone());
        // A pending read keeps this test independent of macOS permission state.
        controller.refresh_in_flight.set(true);
        window.set_settings_open(true);
        controller.sync_activity();
        assert!(controller.poll_timer.borrow().is_none());
        window.set_settings_permissions_dialog_open(true);
        controller.sync_activity();
        assert!(controller.poll_timer.borrow().as_ref().unwrap().running());
        visible.set(false);
        controller.sync_activity();
        assert!(controller.poll_timer.borrow().is_none());
        visible.set(true);
        controller.sync_activity();
        assert!(controller.poll_timer.borrow().as_ref().unwrap().running());
        window.set_settings_permissions_dialog_open(false);
        controller.sync_activity();
        assert!(controller.poll_timer.borrow().is_none());
    }

    #[test]
    fn poll_stops_while_the_window_is_hidden_and_resumes_on_show() {
        // Settings open, window visible: polls. Window closed or covered:
        // stops. Reopened: starts again (a Start refreshes immediately).
        let mut lifecycle = PollLifecycle::default();
        assert_eq!(
            lifecycle.update(poll_surface_active(true, false, true)),
            PollTransition::Start
        );
        assert_eq!(
            lifecycle.update(poll_surface_active(true, false, false)),
            PollTransition::Stop
        );
        assert_eq!(lifecycle.timer_count(), 0);
        assert_eq!(
            lifecycle.update(poll_surface_active(true, false, true)),
            PollTransition::Start
        );
        assert!(poll_surface_active(false, true, true));
        assert!(!poll_surface_active(false, true, false));
        assert!(!poll_surface_active(false, false, true));
    }

    #[test]
    fn simulated_observations_replace_every_permission_state() {
        let mut view = PermissionViewState::default();
        for state in [PermState::Granted, PermState::Denied, PermState::Unknown] {
            view.observe(status(state));
            assert_eq!(view.status.microphone, state);
            assert_eq!(view.status.system_audio, state);
            assert_eq!(view.status.accessibility, state);
            assert_eq!(view.status.calendar, state);
        }
    }

    #[test]
    fn denied_observation_wins_after_successful_repair_attempt() {
        let mut view = PermissionViewState::default();
        view.observe(status(PermState::Granted));
        view.observe(status(PermState::Denied));
        assert_eq!(view.status.accessibility, PermState::Denied);
    }

    fn repair(skipped_because: Option<PermState>, entry_registered: bool) -> RepairReport {
        repair_report(&RepairAccessibilityResult {
            reset_performed: skipped_because.is_none(),
            prompt_shown: skipped_because.is_none(),
            entry_registered,
            skipped_because,
        })
    }

    #[test]
    fn each_repair_result_maps_to_its_report() {
        assert_eq!(
            repair(Some(PermState::Granted), true),
            RepairReport::NothingToRepair
        );
        assert_eq!(
            repair(Some(PermState::GrantedStale), true),
            RepairReport::ProcessBehind
        );
        assert_eq!(repair(None, true), RepairReport::EntryRegistered);
        assert_eq!(repair(None, false), RepairReport::EntryMissing);
    }

    // SOU-329: a registered row means "turn it on", a missing one means
    // "add it by hand", a grant this process missed means "relaunch".
    #[test]
    fn the_repair_notice_follows_the_repair_and_the_live_state() {
        use AccessibilityRepairNotice as Notice;
        let denied = PermState::Denied;
        assert_eq!(repair_notice(denied, None, None), Notice::None);
        assert_eq!(
            repair_notice(denied, None, Some(RepairReport::EntryRegistered)),
            Notice::EnableInSettings
        );
        assert_eq!(
            repair_notice(denied, None, Some(RepairReport::EntryMissing)),
            Notice::NotRegistered
        );
        assert_eq!(
            repair_notice(
                PermState::Granted,
                None,
                Some(RepairReport::NothingToRepair)
            ),
            Notice::Healthy
        );
        assert_eq!(
            repair_notice(
                PermState::Granted,
                None,
                Some(RepairReport::EntryRegistered)
            ),
            Notice::None,
            "a live grant retires the instruction"
        );
    }

    #[test]
    fn a_grant_this_process_missed_asks_for_a_relaunch_only_once_it_lasts() {
        use AccessibilityRepairNotice as Notice;
        let stale = PermState::GrantedStale;
        assert_eq!(
            repair_notice(stale, Some(Duration::ZERO), None),
            Notice::None
        );
        assert_eq!(
            repair_notice(
                stale,
                Some(RELAUNCH_NOTICE_DELAY - Duration::from_millis(1)),
                None
            ),
            Notice::None
        );
        assert_eq!(
            repair_notice(stale, Some(RELAUNCH_NOTICE_DELAY), None),
            Notice::Relaunch
        );
        assert_eq!(
            repair_notice(
                stale,
                Some(Duration::ZERO),
                Some(RepairReport::ProcessBehind)
            ),
            Notice::Relaunch,
            "the repair already established it"
        );
        assert_eq!(
            repair_notice(
                PermState::Granted,
                Some(RELAUNCH_NOTICE_DELAY),
                Some(RepairReport::ProcessBehind)
            ),
            Notice::None
        );
    }

    #[test]
    fn repairs_cannot_be_chained_faster_than_macos_recreates_the_row() {
        assert!(REPAIR_COOLDOWN >= Duration::from_secs(10));
    }

    #[test]
    fn staleness_is_timed_from_the_first_stale_reading_and_cleared_by_any_other() {
        i_slint_backend_testing::init_no_event_loop();
        let window = crate::settings_kit::new_window().unwrap();
        let controller = PermissionController::new(&window, Rc::new(Cell::new(true)));
        controller.track_staleness(PermState::GrantedStale);
        let first = controller.stale_since.get().expect("stale since");
        controller.track_staleness(PermState::GrantedStale);
        assert_eq!(controller.stale_since.get(), Some(first));
        controller.track_staleness(PermState::Granted);
        assert_eq!(controller.stale_since.get(), None);
    }

    impl PermissionController {
        /// The error under the rows after one more poll.
        fn error_after_poll(&self, state: PermState) -> slint::SharedString {
            self.apply_observation(self.begin_observation(), Ok(status(state)));
            let window = self.window.upgrade().unwrap();
            window.get_onboarding_permissions_error()
        }
    }

    // SOU-342: the poll reads the permissions every 600 ms.
    #[test]
    fn a_failed_repair_says_why_until_the_permission_is_granted() {
        i_slint_backend_testing::init_no_event_loop();
        let window = crate::settings_kit::new_window().unwrap();
        let controller = PermissionController::new(&window, Rc::new(Cell::new(true)));
        let failed = "tccutil reset Accessibility failed (exit 70)";

        controller.settle_repair(
            controller.begin_observation(),
            Err(failed.into()),
            Ok(status(PermState::Denied)),
        );
        assert_eq!(window.get_onboarding_permissions_error(), failed);
        assert_eq!(controller.error_after_poll(PermState::Denied), failed);
        assert_eq!(controller.error_after_poll(PermState::Granted), "");
        assert_eq!(controller.error_after_poll(PermState::Denied), "");
    }

    #[test]
    fn a_failed_permission_request_says_why_until_the_panel_closes() {
        i_slint_backend_testing::init_no_event_loop();
        let window = crate::settings_kit::new_window().unwrap();
        let controller = PermissionController::new(&window, Rc::new(Cell::new(true)));
        // A pending read keeps this test independent of macOS permission state.
        controller.refresh_in_flight.set(true);
        window.set_settings_permissions_dialog_open(true);
        controller.sync_activity();
        let failed = "Permission request failed: task 3 panicked";

        controller.settle_request(
            PermissionKind::Microphone,
            controller.begin_observation(),
            Err(failed.into()),
            Ok(status(PermState::Denied)),
        );
        assert_eq!(controller.error_after_poll(PermState::Denied), failed);

        window.set_settings_permissions_dialog_open(false);
        controller.sync_activity();
        assert_eq!(window.get_onboarding_permissions_error(), "");
        assert_eq!(controller.error_after_poll(PermState::Denied), "");
    }

    #[test]
    fn poll_lifecycle_never_owns_more_than_one_timer_and_stops_on_close() {
        let mut lifecycle = PollLifecycle::default();
        assert_eq!(lifecycle.update(true), PollTransition::Start);
        assert_eq!(lifecycle.timer_count(), 1);
        assert_eq!(lifecycle.update(true), PollTransition::Unchanged);
        assert_eq!(lifecycle.timer_count(), 1);
        assert_eq!(lifecycle.update(false), PollTransition::Stop);
        assert_eq!(lifecycle.timer_count(), 0);
    }
}
