//! SOU-436: today's meetings follow the clock while the app stays open.
//! SOU-437: and the calendar, by the reminder task, in the order it was read.
use crate::timeline::{occurrence_key, upcoming_rows};
use crate::ui_feedback_tests::{alone, elapse, main_window, settle_until, state_in};
use crate::{AccessState, AppHandle, MainWindow, StartupPresentationGate};
use crate::{UPCOMING, UPCOMING_REFRESH, UpcomingEvent, UpcomingPhase};
use chrono::{DateTime, TimeDelta, Utc};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementRoot};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, FilterModel, LogicalPosition, Model, ModelRc, VecModel};
use souffle_lib::calendar::{CalendarEvent, CalendarSource, scheduler};
use souffle_lib::permissions::PermState;
use souffle_lib::settings::AppSettings;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

/// The list on screen, with the title of every row written or added since.
struct WatchedRows {
    rows: ModelRc<UpcomingEvent>,
    written: Rc<RefCell<Vec<String>>>,
    _watch: ModelRc<UpcomingEvent>,
}

/// Home behind the real callbacks. The calendar is off or made up, so that
/// nothing reads the one of this Mac.
struct Home {
    window: MainWindow,
    state: AppHandle,
    settings_io: Rc<crate::settings_io::SettingsIoCoordinator>,
    /// Who holds the events while the home reads nothing.
    idle_holders: usize,
    _dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        Self::with(&FakeCalendar::with(&[]), false)
    }

    /// The app just started with the integration on: the window learns it from
    /// the settings later. The reminder task runs, and reaches the window as it
    /// does in the app.
    fn started(calendar: &Arc<FakeCalendar>) -> Self {
        let home = Self::with(calendar, true);
        home.start_the_task();
        home
    }

    fn start_the_task(&self) {
        crate::spawn_native_action_receiver(
            self.window.as_weak(),
            Arc::clone(&self.state),
            Arc::new(StartupPresentationGate::new()),
        );
    }

    fn with(calendar: &Arc<FakeCalendar>, enabled: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state_in(dir.path());
        Arc::get_mut(&mut state).unwrap().today.source = Arc::clone(calendar) as _;
        let settings = AppSettings {
            calendar_integration_enabled: enabled,
            ..Default::default()
        };
        settings.save(&state.db).unwrap();
        Self::wired(state, settings, dir)
    }

    fn wired(state: AppHandle, settings: AppSettings, dir: tempfile::TempDir) -> Self {
        let window = main_window();
        let cache = crate::settings_values::SettingsCache::with_observed(&window, settings);
        let io = crate::settings_io::SettingsIoCoordinator::new(Arc::clone(&state), cache.clone());
        let drafts = crate::settings_drafts::SettingsDraftController::new(&window, Rc::clone(&io));
        assert!(!window.get_settings_calendar_enabled());
        crate::wire_callbacks(
            &window,
            Arc::clone(&state),
            crate::permissions_ui::PermissionController::new(&window, Rc::default()),
            cache,
            Rc::clone(&io),
            drafts,
            Arc::new(Mutex::new(crate::live_transcript::LiveTranscript::new())),
            crate::dictation_output::fake::FakeOutput::another_app(),
        );
        Self {
            window,
            state,
            settings_io: io,
            idle_holders: holders(),
            _dir: dir,
        }
    }

    /// Shows `events` as they were at `opened`. The timer reads the real time.
    fn open_at(&self, opened: DateTime<Utc>, events: &[CalendarEvent]) -> WatchedRows {
        UPCOMING.with(|upcoming| *upcoming.events.borrow_mut() = events.to_vec());
        self.window
            .set_upcoming_events(ModelRc::new(VecModel::from(upcoming_rows(events, opened))));
        elapse(Duration::ZERO);
        self.watch()
    }

    fn watch(&self) -> WatchedRows {
        if self.titles().is_empty() {
            // Nothing was shown yet: the list has no model to write to.
            self.window
                .set_upcoming_events(ModelRc::new(VecModel::default()));
        }
        let rows = self.window.get_upcoming_events();
        let written: Rc<RefCell<Vec<String>>> = Rc::default();
        let sink = Rc::clone(&written);
        let watch = FilterModel::new(rows.clone(), move |row: &UpcomingEvent| {
            sink.borrow_mut().push(row.title.to_string());
            true
        });
        written.borrow_mut().clear();
        WatchedRows {
            rows,
            written,
            _watch: ModelRc::new(watch),
        }
    }

    /// What the settings close with.
    fn refresh(&self) {
        let cache = UPCOMING.with(|upcoming| Rc::clone(&upcoming.events));
        crate::refresh_upcoming(&self.window, &self.state, cache);
    }

    /// Until what the home reads by itself is shown, or dropped.
    fn settle_on_its_reads(&self) {
        settle_until("the end of its reads", || holders() == self.idle_holders);
    }

    /// Until it is saved: the window is not told yet.
    fn save_the_calendar_off(&self) {
        self.window.invoke_settings_calendar_enabled_changed(false);
        while AppSettings::load_read_only(&self.state.db)
            .unwrap()
            .calendar_integration_enabled
        {
            std::thread::yield_now();
        }
        assert!(self.window.get_settings_calendar_enabled());
    }

    /// The next result shown tells it again, whatever its meetings.
    fn forget_the_access(&self) {
        self.window
            .set_settings_calendar_permission(AccessState::Unknown);
    }

    fn settle_on_access(&self) {
        settle_until("a result shown", || {
            self.window.get_settings_calendar_permission() == AccessState::Granted
        });
    }

    fn titles(&self) -> Vec<String> {
        let rows = self.window.get_upcoming_events();
        rows.iter().map(|row| row.title.into()).collect()
    }

    fn settle_on(&self, titles: &[&str]) {
        settle_until(&format!("{titles:?} on screen"), || self.titles() == titles);
    }

    /// Presses the start button of the third meeting. Answers where, and what
    /// the clicks then ask to start.
    fn hold_the_third_button(&self) -> (LogicalPosition, Rc<RefCell<Vec<String>>>) {
        self.window
            .set_model_runtime_phase(crate::TranscriptionPhase::Ready);
        let asked: Rc<RefCell<Vec<String>>> = Rc::default();
        let sink = Rc::clone(&asked);
        self.window
            .on_calendar_event_start_requested(move |id| sink.borrow_mut().push(id.into()));
        elapse(Duration::ZERO);
        let button = &self.start_buttons()[2];
        let (origin, size) = (button.absolute_position(), button.size());
        let position =
            LogicalPosition::new(origin.x + size.width / 2., origin.y + size.height / 2.);
        let window = self.window.window();
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        (position, asked)
    }

    fn release(&self, position: LogicalPosition) {
        self.window
            .window()
            .dispatch_event(WindowEvent::PointerReleased {
                position,
                button: PointerEventButton::Left,
            });
    }

    fn phases(&self) -> Vec<UpcomingPhase> {
        let rows = self.window.get_upcoming_events();
        rows.iter().map(|row| row.phase).collect()
    }

    fn shows(&self, watched: &WatchedRows) -> bool {
        self.window.get_upcoming_events() == watched.rows
    }

    fn start_buttons(&self) -> Vec<ElementHandle> {
        self.window
            .root_element()
            .query_descendants()
            .match_predicate(|element| {
                element.accessible_role() == Some(AccessibleRole::Button)
                    && element.accessible_label().is_some_and(|label| {
                        label == "Start transcription" || label == "Démarrer la transcription"
                    })
            })
            .find_all()
    }
}

/// Who holds the events shown: a read of the home does until it ends.
fn holders() -> usize {
    UPCOMING.with(|upcoming| Rc::strong_count(&upcoming.events))
}

/// From `start` to `end`, in minutes after `now`.
fn meeting(now: DateTime<Utc>, title: &str, start: i64, end: i64) -> CalendarEvent {
    CalendarEvent {
        id: title.into(),
        title: title.into(),
        start: now + TimeDelta::minutes(start),
        end: now + TimeDelta::minutes(end),
        calendar_id: "fixture".into(),
        calendar_title: "Fixture".into(),
        participants: vec![],
        location: None,
        url: None,
        description: None,
    }
}

/// 11:00 is now: 09:00 to 10:00, 10:00 to 10:45, 10:50 to 11:30, then 14:00.
fn day() -> (DateTime<Utc>, Vec<CalendarEvent>) {
    let eleven = Utc::now();
    let event = |title: &str, start, end| meeting(eleven, title, start, end);
    let events = vec![
        event("first", -120, -60),
        event("second", -60, -15),
        event("third", -10, 30),
        event("afternoon", 180, 240),
    ];
    (eleven - TimeDelta::minutes(115), events)
}

const MORNING: [UpcomingPhase; 4] = [
    UpcomingPhase::Now,
    UpcomingPhase::Next,
    UpcomingPhase::Later,
    UpcomingPhase::Later,
];
const ELEVEN: [UpcomingPhase; 4] = [
    UpcomingPhase::Past,
    UpcomingPhase::Past,
    UpcomingPhase::Now,
    UpcomingPhase::Next,
];

/// AC1, AC2, AC3 and AC4.
#[test]
fn the_meetings_of_the_day_follow_the_clock_and_are_written_only_when_they_change() {
    let home = Home::new();
    let (morning, events) = day();
    let rows = home.open_at(morning, &events);
    assert_eq!(home.phases(), MORNING);
    assert_eq!(home.start_buttons().len(), 4);

    elapse(UPCOMING_REFRESH);
    assert_eq!(home.phases(), ELEVEN);
    assert_eq!(home.start_buttons().len(), 2, "over: nothing to start");
    assert_eq!(rows.written.borrow().len(), 4);

    elapse(UPCOMING_REFRESH);
    elapse(UPCOMING_REFRESH);
    assert_eq!(home.phases(), ELEVEN);
    assert_eq!(rows.written.borrow().len(), 4, "nothing changed since");
    assert!(home.shows(&rows), "the list is not built again");
}

/// AC5, after an update that did happen.
#[test]
fn a_calendar_turned_off_stays_empty() {
    let home = Home::new();
    let (morning, events) = day();
    home.open_at(morning, &events);
    elapse(UPCOMING_REFRESH);
    assert_eq!(home.phases(), ELEVEN);

    home.refresh();
    home.settle_on_its_reads();
    assert_eq!(home.phases(), []);
    let rows = home.open_at(morning, &[]);
    elapse(UPCOMING_REFRESH);
    assert_eq!(home.phases(), []);
    assert_eq!(rows.written.borrow().len(), 0);
    assert!(home.shows(&rows));
}

#[test]
fn a_start_button_held_during_an_update_still_starts_its_meeting() {
    let home = Home::new();
    let (morning, events) = day();
    home.open_at(morning, &events);

    let (position, asked) = home.hold_the_third_button();
    elapse(UPCOMING_REFRESH);
    assert_eq!(home.phases(), ELEVEN);
    home.release(position);
    assert_eq!(*asked.borrow(), [occurrence_key(&events[2])]);
}

/// A made-up calendar, whose changes are announced as those of the Mac are.
struct FakeCalendar {
    /// It can be slow to answer: nothing asks it from the thread of the window.
    window_thread: ThreadId,
    access: Mutex<PermState>,
    events: Mutex<Result<Vec<CalendarEvent>, String>>,
    /// The meetings of the day that begins during the next read.
    next_day: Mutex<Option<Vec<CalendarEvent>>>,
    held: Mutex<VecDeque<Receiver<()>>>,
    reads: AtomicUsize,
    on_change: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl FakeCalendar {
    fn with(events: &[CalendarEvent]) -> Arc<Self> {
        Arc::new(Self {
            window_thread: std::thread::current().id(),
            access: Mutex::new(PermState::Granted),
            events: Mutex::new(Ok(events.to_vec())),
            next_day: Mutex::default(),
            held: Mutex::default(),
            reads: AtomicUsize::new(0),
            on_change: Mutex::default(),
        })
    }

    /// Without a word to the app.
    fn set(&self, events: &[CalendarEvent]) {
        *self.events.lock().unwrap() = Ok(events.to_vec());
    }

    fn announce(&self) {
        self.on_change.lock().unwrap().as_ref().expect("observed")();
    }

    fn change(&self, events: &[CalendarEvent]) {
        self.set(events);
        self.announce();
    }

    /// The next read finds the last meetings of a day that ends meanwhile. The
    /// task then reads again by itself, which outdates nothing.
    fn end_the_day_in_the_next_read(&self, next_day: &[CalendarEvent]) {
        *self.next_day.lock().unwrap() = Some(next_day.to_vec());
    }

    /// The next read finds its events, then waits for the answer to end.
    fn hold_next_read(&self) -> Sender<()> {
        let (release, held) = channel();
        self.held.lock().unwrap().push_back(held);
        release
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    fn settle_on_reads(&self, count: usize) {
        settle_until(&format!("{count} reads"), || self.reads() == count);
    }
}

/// How long a day lasts once it is about to end.
const TO_MIDNIGHT: TimeDelta = TimeDelta::milliseconds(20);

impl CalendarSource for FakeCalendar {
    fn authorization(&self) -> PermState {
        assert_ne!(std::thread::current().id(), self.window_thread);
        *self.access.lock().unwrap()
    }

    fn day_end(&self) -> DateTime<Utc> {
        let ending = self.next_day.lock().unwrap().is_some();
        Utc::now()
            + if ending {
                TO_MIDNIGHT
            } else {
                TimeDelta::days(1)
            }
    }

    fn events(&self, _: &[String], _: bool) -> Result<Vec<CalendarEvent>, String> {
        assert_ne!(std::thread::current().id(), self.window_thread);
        let found = self.events.lock().unwrap().clone();
        if let Some(next_day) = self.next_day.lock().unwrap().take() {
            self.set(&next_day);
        }
        let held = self.held.lock().unwrap().pop_front();
        self.reads.fetch_add(1, Ordering::SeqCst);
        if let Some(held) = held {
            let _ = held.recv();
        }
        found
    }

    fn observe_changes(&self, on_change: Box<dyn Fn() + Send + Sync>) {
        self.on_change.lock().unwrap().get_or_insert(on_change);
    }
}

/// A failed read of the task tells nobody that it ended: this only leaves time
/// for what it should not have sent.
fn linger() {
    let end = Instant::now() + Duration::from_millis(150);
    settle_until("the end of the wait", || Instant::now() >= end);
}

/// SOU-437 AC1 and AC6: the window is wired before it learns that the calendar
/// is on, so it reads nothing by itself.
#[test]
fn the_list_is_there_at_launch_from_the_only_read_of_the_reminder_task() {
    alone(|| {
        let now = Utc::now();
        let calendar = FakeCalendar::with(&[meeting(now, "standup", 60, 90)]);
        let home = Home::started(&calendar);
        assert!(!home.window.get_settings_calendar_enabled());
        home.settle_on(&["standup"]);

        let settings = AppSettings::load_read_only(&home.state.db).unwrap();
        crate::project_startup_settings(&home.window, &settings, &Rc::default());
        assert!(home.window.get_settings_calendar_enabled());
        elapse(Duration::ZERO);
        home.settle_on_its_reads();
        assert_eq!(home.titles(), ["standup"]);
        assert_eq!(calendar.reads(), 1);
    });
}

/// SOU-437 AC4: nothing else tells it before the settings are opened.
#[test]
fn a_refused_access_is_known_at_launch() {
    alone(|| {
        let calendar = FakeCalendar::with(&[]);
        *calendar.access.lock().unwrap() = PermState::Denied;
        let home = Home::started(&calendar);
        settle_until("the refusal is known", || {
            home.window.get_settings_calendar_permission() == AccessState::Denied
        });
        assert_eq!(calendar.reads(), 0);
    });
}

/// SOU-437 AC1, AC3 and AC6.
#[test]
fn the_list_follows_the_calendar_and_costs_no_other_read() {
    alone(|| {
        let now = Utc::now();
        let (standup, review) = (
            meeting(now, "standup", 60, 90),
            meeting(now, "review", 120, 150),
        );
        let calendar = FakeCalendar::with(std::slice::from_ref(&standup));
        let home = Home::started(&calendar);
        home.settle_on(&["standup"]);

        calendar.change(&[standup.clone(), review.clone()]);
        home.settle_on(&["standup", "review"]);
        let moved = meeting(now, "standup", 180, 210);
        calendar.change(&[review.clone(), moved.clone()]);
        home.settle_on(&["review", "standup"]);
        calendar.change(std::slice::from_ref(&moved));
        home.settle_on(&["standup"]);
        assert_eq!(calendar.reads(), 4, "one for the start and each change");

        let rows = home.watch();
        home.forget_the_access();
        calendar.announce();
        home.settle_on_access();
        assert_eq!(calendar.reads(), 5);
        assert_eq!(*rows.written.borrow(), [""; 0], "the same meetings");
        assert!(home.shows(&rows));

        *calendar.events.lock().unwrap() = Err("no answer".into());
        calendar.announce();
        calendar.settle_on_reads(6);
        linger();
        assert_eq!(home.titles(), ["standup"], "a failed read says nothing");
        home.refresh();
        home.settle_on_its_reads();
        assert_eq!(calendar.reads(), 7);
        assert_eq!(home.titles(), ["standup"], "nor does one of the home");

        calendar.change(&[]);
        home.settle_on(&[]);
        assert_eq!(calendar.reads(), 8);
    });
}

/// SOU-437 AC2: nothing announces midnight, even in the middle of a read.
#[test]
fn a_new_day_brings_its_own_meetings() {
    alone(|| {
        let now = Utc::now();
        let day = |title| vec![meeting(now, title, 60, 90)];
        let calendar = FakeCalendar::with(&day("monday"));
        let home = Home::started(&calendar);
        home.settle_on(&["monday"]);

        calendar.end_the_day_in_the_next_read(&day("tuesday"));
        calendar.announce();
        home.settle_on(&["tuesday"]);
        assert_eq!(calendar.reads(), 3, "monday again, then tuesday");

        calendar.end_the_day_in_the_next_read(&day("wednesday"));
        let release = calendar.hold_next_read();
        calendar.announce();
        calendar.settle_on_reads(4);
        let midnight = Utc::now() + TO_MIDNIGHT;
        settle_until("midnight", || Utc::now() > midnight);
        release.send(()).unwrap();
        home.settle_on(&["wednesday"]);
        assert_eq!(calendar.reads(), 5);
    });
}

/// SOU-437 AC2 and AC5: `wake` is what the end of a sleep calls, and what a
/// saved setting and a change in Calendar come down to.
#[test]
fn what_was_being_read_before_a_change_is_never_shown() {
    alone(|| {
        let now = Utc::now();
        let calendar = FakeCalendar::with(&[meeting(now, "before", 60, 90)]);
        let release = calendar.hold_next_read();
        let home = Home::started(&calendar);
        let rows = home.watch();
        calendar.settle_on_reads(1);

        calendar.set(&[meeting(now, "after", 60, 90)]);
        scheduler::wake(&home.state);
        release.send(()).unwrap();
        home.settle_on(&["after"]);
        assert_eq!(*rows.written.borrow(), ["after"]);
    });
}

/// SOU-437 AC5, with nothing but the order of the reads to tell them apart.
#[test]
fn a_slow_read_never_replaces_a_later_one() {
    alone(|| {
        let now = Utc::now();
        let day = |title| [meeting(now, title, 60, 90)];
        let calendar = FakeCalendar::with(&day("first"));
        calendar.end_the_day_in_the_next_read(&day("second"));
        let slow_task = calendar.hold_next_read();
        let home = Home::started(&calendar);
        home.window.set_settings_calendar_enabled(true);
        let rows = home.watch();
        calendar.settle_on_reads(1);
        home.refresh();
        home.settle_on(&["second"]);

        calendar.end_the_day_in_the_next_read(&day("third"));
        let next_task = calendar.hold_next_read();
        slow_task.send(()).unwrap();
        calendar.settle_on_reads(3);
        let slow_home = calendar.hold_next_read();
        home.refresh();
        calendar.settle_on_reads(4);
        calendar.set(&day("fourth"));
        next_task.send(()).unwrap();
        home.settle_on(&["fourth"]);
        assert_eq!(*rows.written.borrow(), ["second", "fourth"], "not the task");

        slow_home.send(()).unwrap();
        home.settle_on_its_reads();
        assert_eq!(*rows.written.borrow(), ["second", "fourth"], "nor the home");
        assert_eq!(home.titles(), ["fourth"]);
        assert_eq!(calendar.reads(), 5);
    });
}

fn switch_the_calendar_off_during_a_read(then_close: bool) {
    let now = Utc::now();
    let standup = meeting(now, "standup", 60, 90);
    let calendar = FakeCalendar::with(std::slice::from_ref(&standup));
    let home = Home::started(&calendar);
    home.window.set_settings_calendar_enabled(true);
    home.settle_on(&["standup"]);
    let rows = home.watch();
    home.settings_io.begin_open();

    let release = calendar.hold_next_read();
    calendar.change(&[standup, meeting(now, "review", 120, 150)]);
    calendar.settle_on_reads(2);
    home.save_the_calendar_off();
    if then_close {
        home.window.invoke_settings_closed();
    }
    home.settle_on(&[]);
    home.settle_on_its_reads();
    assert!(!home.window.get_settings_calendar_enabled());

    // The task then learns that the calendar is off, after what it was reading.
    home.forget_the_access();
    release.send(()).unwrap();
    home.settle_on_access();
    assert_eq!(home.titles(), [""; 0]);
    assert_eq!(*rows.written.borrow(), [""; 0], "nothing came back");
    assert_eq!(calendar.reads(), 2);
}

/// SOU-437 AC4.
#[test]
fn a_calendar_switched_off_during_a_read_stays_off() {
    alone(|| switch_the_calendar_off_during_a_read(false));
}

/// SOU-437 AC4: settings closed before the switch is saved.
#[test]
fn a_calendar_switched_off_as_the_settings_close_stays_off() {
    alone(|| switch_the_calendar_off_during_a_read(true));
}

/// SOU-437 AC4: the read of the settings that close began before the save, so
/// only the reminder task can tell that the calendar is off.
#[test]
fn a_calendar_switched_off_once_the_settings_are_closed_empties_the_list() {
    alone(|| {
        let calendar = FakeCalendar::with(&[meeting(Utc::now(), "standup", 60, 90)]);
        let home = Home::started(&calendar);
        home.window.set_settings_calendar_enabled(true);
        home.settle_on(&["standup"]);

        let release = calendar.hold_next_read();
        home.refresh();
        calendar.settle_on_reads(2);
        home.save_the_calendar_off();
        home.settle_on(&[]);
        release.send(()).unwrap();
        home.settle_on_its_reads();
        assert_eq!(home.titles(), [""; 0]);
        assert_eq!(calendar.reads(), 2);
    });
}

/// SOU-437 AC1 and AC5: settings closed before the window is told that the
/// switch is saved, and told that they are closed after the task has read.
#[test]
fn a_calendar_switched_on_as_the_settings_close_keeps_its_meetings() {
    alone(|| {
        let calendar = FakeCalendar::with(&[meeting(Utc::now(), "standup", 60, 90)]);
        let home = Home::with(&calendar, false);
        home.start_the_task();
        home.settings_io.begin_open();

        // What the switch does once the access is granted: asking for it here
        // would ask the user of this Mac.
        let lane = souffle_lib::commands::SettingsSaveLane::General;
        home.settings_io.submit(
            lane,
            |settings| settings.calendar_integration_enabled = true,
            |order, _| assert!(!order.publishes_to_open_window(), "closed since"),
        );
        let (finish, slow) = channel::<()>();
        home.settings_io.submit(
            lane,
            move |_| {
                let _ = slow.recv();
            },
            |_, _| {},
        );
        home.window.invoke_settings_closed();
        home.settle_on(&["standup"]);
        let rows = home.watch();

        // From here no read can bring back a list emptied by the close.
        *calendar.events.lock().unwrap() = Err("no answer".into());
        finish.send(()).unwrap();
        settle_until("the settings are closed", || {
            home.settings_io.is_idle_for_test()
        });
        home.settle_on_its_reads();
        assert_eq!(home.titles(), ["standup"]);
        assert_eq!(*rows.written.borrow(), [""; 0]);
        assert!(home.window.get_settings_calendar_enabled());
    });
}

/// SOU-437 AC6: Calendar gives the meetings of a same time in any order.
#[test]
fn meetings_at_the_same_time_keep_their_places() {
    alone(|| {
        let now = Utc::now();
        let [standup, review, demo] =
            ["standup", "review", "demo"].map(|title| meeting(now, title, 60, 90));
        let calendar = FakeCalendar::with(&[standup.clone(), review.clone(), demo.clone()]);
        let home = Home::started(&calendar);
        settle_until("the meetings", || home.titles().len() == 3);
        let (titles, phases, rows) = (home.titles(), home.phases(), home.watch());

        home.forget_the_access();
        calendar.change(&[demo, standup, review]);
        home.settle_on_access();
        assert_eq!(home.titles(), titles);
        assert_eq!(home.phases(), phases);
        assert_eq!(*rows.written.borrow(), [""; 0]);
    });
}

/// SOU-437 AC4.
#[test]
fn access_withdrawn_during_a_read_empties_the_list() {
    alone(|| {
        let now = Utc::now();
        let standup = meeting(now, "standup", 60, 90);
        let calendar = FakeCalendar::with(std::slice::from_ref(&standup));
        let home = Home::started(&calendar);
        home.settle_on(&["standup"]);
        let rows = home.watch();

        let release = calendar.hold_next_read();
        calendar.change(&[standup, meeting(now, "review", 120, 150)]);
        calendar.settle_on_reads(2);
        *calendar.access.lock().unwrap() = PermState::Denied;
        release.send(()).unwrap();
        home.settle_on(&[]);
        assert_eq!(
            home.window.get_settings_calendar_permission(),
            AccessState::Denied
        );

        *calendar.access.lock().unwrap() = PermState::Granted;
        calendar.announce();
        home.settle_on(&["standup", "review"]);
        *calendar.access.lock().unwrap() = PermState::Denied;
        calendar.announce();
        home.settle_on(&[]);
        assert_eq!(calendar.reads(), 3, "none without access");
        assert_eq!(*rows.written.borrow(), ["standup", "review"]);
    });
}

/// SOU-437 AC7.
#[test]
fn a_start_button_held_while_the_day_changes_starts_no_other_meeting() {
    alone(|| {
        let now = Utc::now();
        let [first, second, third, fourth, fifth] = [
            ("first", 60),
            ("second", 120),
            ("third", 180),
            ("fourth", 240),
            ("fifth", 300),
        ]
        .map(|(title, start)| meeting(now, title, start, start + 30));
        let calendar =
            FakeCalendar::with(&[first.clone(), second.clone(), third.clone(), fourth.clone()]);
        let home = Home::started(&calendar);
        home.settle_on(&["first", "second", "third", "fourth"]);

        let (position, asked) = home.hold_the_third_button();
        calendar.change(&[first.clone(), second.clone(), fourth.clone(), fifth.clone()]);
        home.settle_on(&["first", "second", "fourth", "fifth"]);
        home.release(position);
        assert_eq!(*asked.borrow(), [""; 0], "another took its place");

        let (position, asked) = home.hold_the_third_button();
        calendar.change(&[first, second, fourth.clone()]);
        home.settle_on(&["first", "second", "fourth"]);
        home.release(position);
        assert_eq!(*asked.borrow(), [occurrence_key(&fourth)], "still its own");
    });
}
