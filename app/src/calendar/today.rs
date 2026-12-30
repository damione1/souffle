//! Reads of today's events. The reminder task and the home list both make some,
//! without waiting for each other, so a slow one can end after what it read has
//! changed.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};

use super::{CalendarEvent, TodayCalendar};
use crate::permissions::PermState;

/// The calendar today's events are read from. Fixtures make one up: a test
/// never reads the calendar of the Mac it runs on.
pub trait CalendarSource: Send + Sync {
    fn authorization(&self) -> PermState;
    /// Where the set of today's events rolls over.
    fn day_end(&self) -> DateTime<Utc>;
    fn events(
        &self,
        selected_calendar_ids: &[String],
        only_with_others: bool,
    ) -> Result<Vec<CalendarEvent>, String>;
    fn observe_changes(&self, on_change: Box<dyn Fn() + Send + Sync>);
}

struct MacCalendar;

impl CalendarSource for MacCalendar {
    fn authorization(&self) -> PermState {
        super::authorization_state()
    }

    fn day_end(&self) -> DateTime<Utc> {
        super::local_day_end()
    }

    fn events(
        &self,
        selected_calendar_ids: &[String],
        only_with_others: bool,
    ) -> Result<Vec<CalendarEvent>, String> {
        super::fetch_todays_events(selected_calendar_ids, only_with_others)
    }

    fn observe_changes(&self, on_change: Box<dyn Fn() + Send + Sync>) {
        super::observe_store_changes(on_change);
    }
}

/// The rank of a read among the others, by when they began.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadRank(u64);

/// Ranks the reads of `source`, and tells which may still be shown.
pub struct TodayReads {
    pub source: Arc<dyn CalendarSource>,
    begun: AtomicU64,
    /// Reads up to this rank must not be shown any more.
    outdated: AtomicU64,
}

impl Default for TodayReads {
    fn default() -> Self {
        Self {
            source: Arc::new(MacCalendar),
            begun: AtomicU64::new(0),
            outdated: AtomicU64::new(0),
        }
    }
}

impl TodayReads {
    /// Call it before reading anything the events depend on, settings included.
    pub(crate) fn begin(&self) -> ReadRank {
        ReadRank(self.begun.fetch_add(1, Ordering::SeqCst) + 1)
    }

    /// The calendar, its settings or the day changed: whatever was being read
    /// may not know it.
    pub(crate) fn outdate(&self) {
        self.outdated
            .fetch_max(self.begun.load(Ordering::SeqCst), Ordering::SeqCst);
    }

    /// Whether `today` may be shown. If so, no read begun before it can be.
    pub fn accept(&self, today: &TodayCalendar) -> bool {
        let ReadRank(rank) = today.rank;
        self.outdated.fetch_max(rank, Ordering::SeqCst) < rank
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(reads: &TodayReads) -> TodayCalendar {
        TodayCalendar::new(reads.begin(), PermState::Granted, Vec::new())
    }

    #[test]
    fn a_read_is_shown_once_and_never_after_a_later_one() {
        let reads = TodayReads::default();
        let (first, second, third) = (read(&reads), read(&reads), read(&reads));
        assert!(reads.accept(&second));
        assert!(!reads.accept(&first), "begun before the one shown");
        assert!(!reads.accept(&second));
        assert!(reads.accept(&third));
    }

    #[test]
    fn a_change_outdates_the_reads_already_begun_only() {
        let reads = TodayReads::default();
        let before = read(&reads);
        reads.outdate();
        let after = read(&reads);
        assert!(!reads.accept(&before));
        assert!(reads.accept(&after));
    }
}
