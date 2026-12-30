//! Read-only macOS Calendar (EventKit) access.
//!
//! Everything goes through the local EventKit store, so any account synced
//! into Calendar.app (iCloud, Google, Outlook/Exchange, CalDAV) is visible
//! with zero cloud connectors. The app never writes to the calendar.
//!
//! Threading: `Retained<EKEventStore>` is `!Send`, so no EK object ever
//! crosses a thread boundary. Each public function allocates a fresh store,
//! does all EventKit work, and returns plain Rust DTOs. Callers invoke these
//! via `spawn_blocking` (they can block on TCC prompts or cross-process
//! calendar queries).

pub mod scheduler;
mod today;

pub use today::{CalendarSource, ReadRank, TodayReads};

use chrono::{DateTime, Duration as ChronoDuration, Local, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::permissions::PermState;
use crate::transcript::MeetingParticipant;

/// One calendar as shown in the settings picker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalendarInfo {
    pub id: String,
    pub title: String,
    /// Account the calendar belongs to (e.g. "iCloud", "Google"), for grouping.
    pub source_title: Option<String>,
}

/// One occurrence of a calendar event (recurring events arrive pre-expanded).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalendarEvent {
    /// EKEvent identifier — shared by all occurrences of a recurring event,
    /// so dedup keys must combine it with `start`.
    pub id: String,
    pub title: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub calendar_id: String,
    pub calendar_title: String,
    pub participants: Vec<MeetingParticipant>,
    pub location: Option<String>,
    /// The event URL — for video meetings this is usually the conference link.
    pub url: Option<String>,
    /// The invitation body (EKCalendarItem notes). Mined for session-scoped
    /// transcription hints when a meeting starts from this event.
    pub description: Option<String>,
}

/// Today's events plus the permission state, so the UI can render the
/// no-permission case without string-matching errors.
#[derive(Debug, Clone, PartialEq)]
pub struct TodayCalendar {
    rank: ReadRank,
    pub permission: PermState,
    pub events: Vec<CalendarEvent>,
}

impl TodayCalendar {
    /// `permission` is the one held once the events are read: withdrawn in the
    /// meantime, it leaves none to show.
    pub(crate) fn new(rank: ReadRank, permission: PermState, events: Vec<CalendarEvent>) -> Self {
        let events = match permission {
            PermState::Granted => events,
            PermState::Denied
            | PermState::Unknown
            | PermState::Unsupported
            | PermState::NoDevice
            | PermState::GrantedStale => Vec::new(),
        };
        Self {
            rank,
            permission,
            events,
        }
    }
}

/// Local-midnight to next local-midnight around `now`, as epoch seconds.
/// "Today" means the user's wall-clock day regardless of event timezones.
/// DST-ambiguous midnights resolve to the earliest valid instant.
fn local_day_bounds(now: DateTime<Local>) -> (i64, i64) {
    let day = now.date_naive();
    let start_naive = day.and_hms_opt(0, 0, 0).unwrap_or_else(|| {
        // 00:00:00 is always a valid time-of-day; keep a non-panicking fallback.
        now.naive_local()
    });
    let end_naive = start_naive + ChronoDuration::days(1);
    let resolve = |naive| match Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => dt,
        chrono::LocalResult::Ambiguous(a, _) => a,
        // Skipped by a DST jump: shift forward an hour.
        chrono::LocalResult::None => Local.from_utc_datetime(&(naive - ChronoDuration::hours(1))),
    };
    (
        resolve(start_naive).timestamp(),
        resolve(end_naive).timestamp(),
    )
}

/// The next local midnight, where the set of "today's events" rolls over.
pub fn local_day_end() -> DateTime<Utc> {
    let (_, end) = local_day_bounds(Local::now());
    DateTime::from_timestamp(end, 0).unwrap_or_else(|| Utc::now() + ChronoDuration::days(1))
}

/// Whether anyone besides the current user is listed on the event. Personal
/// blocks have no attendee, or only the user as organizer.
pub fn has_other_participant(event: &CalendarEvent) -> bool {
    event.participants.iter().any(|p| !p.is_current_user)
}

/// Strip a `mailto:` scheme from a participant URL, keeping only plausible
/// email addresses.
fn email_from_participant_url(url: &str) -> Option<String> {
    let candidate = url.strip_prefix("mailto:").unwrap_or(url);
    if candidate.contains('@') && !candidate.contains('/') {
        Some(candidate.to_string())
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use objc2::runtime::Bool;
    use objc2_event_kit::{
        EKAuthorizationStatus, EKEntityType, EKEvent, EKEventStore, EKParticipant,
        EKParticipantType,
    };
    use objc2_foundation::{NSDate, NSError};

    fn map_status(status: EKAuthorizationStatus) -> PermState {
        match status {
            EKAuthorizationStatus::NotDetermined => PermState::Unknown,
            // The deprecated pre-macOS-14 `Authorized` shares this value.
            EKAuthorizationStatus::FullAccess => PermState::Granted,
            // WriteOnly cannot read events, which is all we do.
            _ => PermState::Denied,
        }
    }

    pub fn authorization_state() -> PermState {
        map_status(unsafe { EKEventStore::authorizationStatusForEntityType(EKEntityType::Event) })
    }

    pub fn open_calendar_settings() {
        let _ = std::process::Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Calendars")
            .spawn();
    }

    /// Trigger the TCC prompt (first time) or open System Settings (after a
    /// deny — macOS never re-prompts). Blocks until the user answers the
    /// dialog, so call from `spawn_blocking`.
    pub fn request_access() -> PermState {
        match authorization_state() {
            PermState::Granted => return PermState::Granted,
            PermState::Denied => {
                open_calendar_settings();
                return PermState::Denied;
            }
            PermState::Unknown
            | PermState::Unsupported
            | PermState::NoDevice
            | PermState::GrantedStale => {}
        }

        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        // Same hop as microphone (SOU-122): a TCC prompt only registers this
        // process with System Settings when the request is raised from the
        // main thread. `request_permission` runs on a blocking pool thread,
        // so only the EventKit call hops; the wait stays here so the UI
        // run loop can keep pumping the dialog.
        crate::main_thread::on_main(move || {
            crate::platform::with_autorelease_pool(|| {
                let store = unsafe { EKEventStore::new() };
                let block = block2::RcBlock::new(move |granted: Bool, _error: *mut NSError| {
                    let _ = tx.send(granted.as_bool());
                });
                let handler = &*block as *const block2::DynBlock<dyn Fn(Bool, *mut NSError)>
                    as *mut block2::DynBlock<dyn Fn(Bool, *mut NSError)>;
                let macos14 = objc2_foundation::NSProcessInfo::processInfo()
                    .isOperatingSystemAtLeastVersion(objc2_foundation::NSOperatingSystemVersion {
                        majorVersion: 14,
                        minorVersion: 0,
                        patchVersion: 0,
                    });
                unsafe {
                    if macos14 {
                        store.requestFullAccessToEventsWithCompletion(handler);
                    } else {
                        #[allow(deprecated)] // the only API available on macOS 13
                        store.requestAccessToEntityType_completion(EKEntityType::Event, handler);
                    }
                }
                // EKEventStore is !Send, so it cannot travel with the wait on
                // the blocking thread. Leaking it until process exit keeps the
                // request alive for one permission prompt.
                std::mem::forget(store);
            });
        });
        match rx.recv_timeout(std::time::Duration::from_secs(300)) {
            Ok(true) => PermState::Granted,
            _ => PermState::Denied,
        }
    }

    pub fn list_calendars() -> Result<Vec<CalendarInfo>, String> {
        if authorization_state() != PermState::Granted {
            return Err("Calendar access not granted".to_string());
        }
        crate::platform::with_autorelease_pool(|| {
            let store = unsafe { EKEventStore::new() };
            let calendars = unsafe { store.calendarsForEntityType(EKEntityType::Event) };
            let mut out = Vec::with_capacity(calendars.len());
            for calendar in calendars.iter() {
                let source_title =
                    unsafe { calendar.source() }.map(|s| unsafe { s.title() }.to_string());
                out.push(CalendarInfo {
                    id: unsafe { calendar.calendarIdentifier() }.to_string(),
                    title: unsafe { calendar.title() }.to_string(),
                    source_title,
                });
            }
            out.sort_by(|a, b| {
                (a.source_title.as_deref(), a.title.as_str())
                    .cmp(&(b.source_title.as_deref(), b.title.as_str()))
            });
            Ok(out)
        })
    }

    fn convert_participant(participant: &EKParticipant, is_organizer: bool) -> MeetingParticipant {
        let url = unsafe { participant.URL().absoluteString() }
            .map(|s| s.to_string())
            .unwrap_or_default();
        let email = email_from_participant_url(&url);
        let name = unsafe { participant.name() }
            .map(|n| n.to_string())
            .filter(|n| !n.trim().is_empty())
            .or_else(|| email.clone())
            .unwrap_or_else(|| "Unknown".to_string());
        MeetingParticipant {
            name,
            email,
            is_organizer,
            is_current_user: unsafe { participant.isCurrentUser() },
        }
    }

    fn convert_event(event: &EKEvent) -> Option<CalendarEvent> {
        if unsafe { event.isAllDay() } {
            return None;
        }
        let title = unsafe { event.title() }.to_string();
        if title.trim().is_empty() {
            return None;
        }
        let calendar = unsafe { event.calendar() }?;
        let start = unsafe { event.startDate().timeIntervalSince1970() } as i64;
        let end = unsafe { event.endDate().timeIntervalSince1970() } as i64;

        // People and groups only; rooms/resources are noise for a transcript.
        let mut participants: Vec<MeetingParticipant> = Vec::new();
        if let Some(attendees) = unsafe { event.attendees() } {
            for attendee in attendees.iter() {
                let kind = unsafe { attendee.participantType() };
                if kind == EKParticipantType::Room || kind == EKParticipantType::Resource {
                    continue;
                }
                participants.push(convert_participant(&attendee, false));
            }
        }
        // The organizer is frequently absent from `attendees`; match by URL,
        // otherwise prepend as an extra participant.
        if let Some(organizer) = unsafe { event.organizer() } {
            let organizer_url = unsafe { organizer.URL().absoluteString() }
                .map(|s| s.to_string())
                .unwrap_or_default();
            let organizer_email = email_from_participant_url(&organizer_url);
            let matched = participants
                .iter_mut()
                .find(|p| p.email.is_some() && p.email == organizer_email);
            match matched {
                Some(p) => p.is_organizer = true,
                None => participants.insert(0, convert_participant(&organizer, true)),
            }
        }

        Some(CalendarEvent {
            id: unsafe { event.eventIdentifier() }
                .map(|s| s.to_string())
                .unwrap_or_default(),
            title,
            start: DateTime::from_timestamp(start, 0)?,
            end: DateTime::from_timestamp(end, 0)?,
            calendar_id: unsafe { calendar.calendarIdentifier() }.to_string(),
            calendar_title: unsafe { calendar.title() }.to_string(),
            participants,
            location: unsafe { event.location() }
                .map(|l| l.to_string())
                .filter(|l| !l.trim().is_empty()),
            url: unsafe { event.URL() }.and_then(|u| u.absoluteString().map(|s| s.to_string())),
            description: unsafe { event.notes() }
                .map(|n| n.to_string())
                .filter(|n| !n.trim().is_empty()),
        })
    }

    /// Call `on_change` whenever the EventKit database changes (an event
    /// created, moved or deleted in Calendar, a sync, or an access change).
    /// Installs one observer for the life of the process; later calls are
    /// no-ops. The store must stay alive for its change notifications to be
    /// posted, so it is leaked together with the observer token.
    pub fn observe_store_changes(on_change: impl Fn() + Send + Sync + 'static) {
        use std::ptr::NonNull;
        use std::sync::Once;

        use objc2_event_kit::EKEventStoreChangedNotification;
        use objc2_foundation::{NSNotification, NSNotificationCenter};

        static INSTALLED: Once = Once::new();
        INSTALLED.call_once(move || {
            // Main thread: it has a run loop, and EKEventStore is !Send so
            // it must be created where it will live.
            crate::main_thread::on_main(move || {
                crate::platform::with_autorelease_pool(|| {
                    let store = unsafe { EKEventStore::new() };
                    let store_object: &objc2::runtime::AnyObject = &store;
                    let block = block2::RcBlock::new(move |_note: NonNull<NSNotification>| {
                        on_change();
                    });
                    // SAFETY: the block takes one `NSNotification*` and
                    // returns nothing, matching
                    // `addObserverForName:object:queue:usingBlock:`; `name` is
                    // Apple's documented EventKit constant, `object` is the
                    // leaked store below, `queue` nil, all allowed by the API.
                    //
                    // Scoped to this one store, not `nil`: every pass (and the
                    // Settings UI) creates short-lived stores, and a posting
                    // from one of those must not wake the scheduler into
                    // another fetch, which creates another store.
                    let token = unsafe {
                        NSNotificationCenter::defaultCenter()
                            .addObserverForName_object_queue_usingBlock(
                                Some(EKEventStoreChangedNotification),
                                Some(store_object),
                                None,
                                &block,
                            )
                    };
                    std::mem::forget(token);
                    std::mem::forget(store);
                });
            });
        });
    }

    /// Timed events of the local day, sorted by start. `selected_calendar_ids`
    /// empty means all calendars; `only_with_others` drops events without
    /// another participant. Recurring events arrive expanded into
    /// occurrences (that's what `eventsMatchingPredicate` does).
    pub fn fetch_todays_events(
        selected_calendar_ids: &[String],
        only_with_others: bool,
    ) -> Result<Vec<CalendarEvent>, String> {
        if authorization_state() != PermState::Granted {
            return Err("Calendar access not granted".to_string());
        }
        let (day_start, day_end) = local_day_bounds(Local::now());
        crate::platform::with_autorelease_pool(|| {
            let store = unsafe { EKEventStore::new() };
            let start = NSDate::dateWithTimeIntervalSince1970(day_start as f64);
            let end = NSDate::dateWithTimeIntervalSince1970(day_end as f64);
            let predicate = unsafe {
                store.predicateForEventsWithStartDate_endDate_calendars(&start, &end, None)
            };
            let events = unsafe { store.eventsMatchingPredicate(&predicate) };
            let mut out: Vec<CalendarEvent> = events
                .iter()
                .filter_map(|e| convert_event(&e))
                .filter(|e| {
                    selected_calendar_ids.is_empty()
                        || selected_calendar_ids.contains(&e.calendar_id)
                })
                .filter(|e| !only_with_others || has_other_participant(e))
                .collect();
            out.sort_by_key(|e| e.start);
            Ok(out)
        })
    }
}

#[cfg(target_os = "macos")]
pub use macos::{
    authorization_state, fetch_todays_events, list_calendars, observe_store_changes,
    open_calendar_settings, request_access,
};

#[cfg(not(target_os = "macos"))]
pub fn authorization_state() -> PermState {
    PermState::Unsupported
}

#[cfg(not(target_os = "macos"))]
pub fn request_access() -> PermState {
    PermState::Unsupported
}

#[cfg(not(target_os = "macos"))]
pub fn open_calendar_settings() {}

#[cfg(not(target_os = "macos"))]
pub fn observe_store_changes(_on_change: impl Fn() + Send + Sync + 'static) {}

#[cfg(not(target_os = "macos"))]
pub fn list_calendars() -> Result<Vec<CalendarInfo>, String> {
    Ok(Vec::new())
}

#[cfg(not(target_os = "macos"))]
pub fn fetch_todays_events(
    _selected_calendar_ids: &[String],
    _only_with_others: bool,
) -> Result<Vec<CalendarEvent>, String> {
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, Timelike};

    #[test]
    fn day_bounds_cover_exactly_one_day() {
        let now = Local.with_ymd_and_hms(2026, 7, 6, 15, 30, 0).unwrap();
        let (start, end) = local_day_bounds(now);
        assert_eq!(end - start, 86_400);
        let start_local = Local.timestamp_opt(start, 0).unwrap();
        assert_eq!(start_local.hour(), 0);
        assert_eq!(start_local.minute(), 0);
        assert_eq!(
            (start_local.year(), start_local.month(), start_local.day()),
            (2026, 7, 6)
        );
        assert!(now.timestamp() >= start && now.timestamp() < end);
    }

    fn participant(is_current_user: bool, is_organizer: bool) -> MeetingParticipant {
        MeetingParticipant {
            name: "Someone".into(),
            email: None,
            is_organizer,
            is_current_user,
        }
    }

    fn event_with(participants: Vec<MeetingParticipant>) -> CalendarEvent {
        CalendarEvent {
            id: "event".into(),
            title: "Event".into(),
            start: Utc::now(),
            end: Utc::now(),
            calendar_id: "cal".into(),
            calendar_title: "Cal".into(),
            participants,
            location: None,
            url: None,
            description: None,
        }
    }

    #[test]
    fn other_participant_predicate() {
        assert!(!has_other_participant(&event_with(Vec::new())));
        assert!(!has_other_participant(&event_with(vec![participant(
            true, true
        )])));
        assert!(has_other_participant(&event_with(vec![
            participant(true, true),
            participant(false, false),
        ])));
        assert!(has_other_participant(&event_with(vec![participant(
            false, true
        )])));
    }

    #[test]
    fn email_extraction_from_mailto() {
        assert_eq!(
            email_from_participant_url("mailto:alice@corp.com"),
            Some("alice@corp.com".to_string())
        );
        assert_eq!(
            email_from_participant_url("alice@corp.com"),
            Some("alice@corp.com".to_string())
        );
        assert_eq!(email_from_participant_url("urn:uuid:1234"), None);
        assert_eq!(
            email_from_participant_url("https://example.com/user@host"),
            None
        );
    }
}
