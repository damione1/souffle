//! SOU-436: today's meetings follow the clock while the app stays open.
use crate::timeline::{occurrence_key, upcoming_rows};
use crate::ui_feedback_tests::{elapse, main_window, state_in};
use crate::{AppHandle, MainWindow, UPCOMING, UPCOMING_REFRESH, UpcomingEvent, UpcomingPhase};
use chrono::{DateTime, TimeDelta, Utc};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementRoot};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, ModelRc, ModelTracker, VecModel};
use souffle_lib::calendar::CalendarEvent;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The rows on screen, counting the ones written again.
struct CountedRows {
    rows: VecModel<UpcomingEvent>,
    writes: Cell<usize>,
}

impl Model for CountedRows {
    type Data = UpcomingEvent;

    fn row_count(&self) -> usize {
        self.rows.row_count()
    }

    fn row_data(&self, row: usize) -> Option<UpcomingEvent> {
        self.rows.row_data(row)
    }

    fn set_row_data(&self, row: usize, data: UpcomingEvent) {
        self.writes.set(self.writes.get() + 1);
        self.rows.set_row_data(row, data);
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        self.rows.model_tracker()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Home behind the real callbacks. The calendar is off, so that nothing reads
/// the one of this Mac.
struct Home {
    window: MainWindow,
    state: AppHandle,
    _dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        let window = main_window();
        let dir = tempfile::tempdir().unwrap();
        let state = state_in(dir.path());
        let cache =
            crate::settings_values::SettingsCache::with_observed(&window, Default::default());
        let io = crate::settings_io::SettingsIoCoordinator::new(Arc::clone(&state), cache.clone());
        let drafts = crate::settings_drafts::SettingsDraftController::new(&window, Rc::clone(&io));
        assert!(!window.get_settings_calendar_enabled());
        crate::wire_callbacks(
            &window,
            Arc::clone(&state),
            crate::permissions_ui::PermissionController::new(&window, Rc::default()),
            cache,
            io,
            drafts,
            Arc::new(Mutex::new(crate::live_transcript::LiveTranscript::new())),
            crate::dictation_output::fake::FakeOutput::another_app(),
        );
        Self {
            window,
            state,
            _dir: dir,
        }
    }

    /// Shows `events` as they were at `opened`. The timer reads the real time.
    fn open_at(&self, opened: DateTime<Utc>, events: &[CalendarEvent]) -> Rc<CountedRows> {
        let rows = Rc::new(CountedRows {
            rows: VecModel::from(upcoming_rows(events, opened)),
            writes: Cell::new(0),
        });
        UPCOMING.with(|upcoming| *upcoming.events.borrow_mut() = events.to_vec());
        self.window
            .set_upcoming_events(ModelRc::from(Rc::clone(&rows)));
        elapse(Duration::ZERO);
        rows
    }

    fn phases(&self) -> Vec<UpcomingPhase> {
        let rows = self.window.get_upcoming_events();
        rows.iter().map(|row| row.phase).collect()
    }

    fn shows(&self, rows: &Rc<CountedRows>) -> bool {
        self.window.get_upcoming_events() == ModelRc::from(Rc::clone(rows))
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

/// 11:00 is now: 09:00 to 10:00, 10:00 to 10:45, 10:50 to 11:30, then 14:00.
fn day() -> (DateTime<Utc>, Vec<CalendarEvent>) {
    let eleven = Utc::now();
    let event = |id: &str, start: i64, end: i64| CalendarEvent {
        id: id.into(),
        title: format!("Meeting {id}"),
        start: eleven + TimeDelta::minutes(start),
        end: eleven + TimeDelta::minutes(end),
        calendar_id: "fixture".into(),
        calendar_title: "Fixture".into(),
        participants: vec![],
        location: None,
        url: None,
        description: None,
    };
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
    assert_eq!(rows.writes.get(), 4);

    elapse(UPCOMING_REFRESH);
    elapse(UPCOMING_REFRESH);
    assert_eq!(home.phases(), ELEVEN);
    assert_eq!(rows.writes.get(), 4, "nothing changed since");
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

    let cache = UPCOMING.with(|upcoming| Rc::clone(&upcoming.events));
    crate::refresh_upcoming(&home.window, &home.state, cache);
    assert_eq!(home.phases(), []);
    let rows = home.open_at(morning, &[]);
    elapse(UPCOMING_REFRESH);
    assert_eq!(home.phases(), []);
    assert_eq!(rows.writes.get(), 0);
    assert!(home.shows(&rows));
}

#[test]
fn a_start_button_held_during_an_update_still_starts_its_meeting() {
    let home = Home::new();
    let (morning, events) = day();
    home.window
        .set_model_runtime_phase(crate::TranscriptionPhase::Ready);
    let asked: Rc<RefCell<Vec<String>>> = Rc::default();
    let sink = Rc::clone(&asked);
    home.window
        .on_calendar_event_start_requested(move |id| sink.borrow_mut().push(id.into()));
    home.open_at(morning, &events);

    let button = &home.start_buttons()[2];
    let (origin, size) = (button.absolute_position(), button.size());
    let position = LogicalPosition::new(origin.x + size.width / 2., origin.y + size.height / 2.);
    let left = PointerEventButton::Left;
    let window = home.window.window();
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: left,
    });
    elapse(UPCOMING_REFRESH);
    assert_eq!(home.phases(), ELEVEN);
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: left,
    });
    assert_eq!(*asked.borrow(), [occurrence_key(&events[2])]);
}
