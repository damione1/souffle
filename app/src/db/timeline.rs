use souffle_schema::sql::{
    column::{DURATION_SECONDS, ID, STARTED_AT, SUMMARY, SUMMARY_IS_STALE, TEXT, TIMESTAMP, TITLE},
    table::{DICTATION_ENTRIES, MEETINGS},
};

use chrono::{DateTime, Utc};
use rusqlite::params;

use crate::lock_ext::MutexExt;

use super::Database;
use super::search::SearchSource;

/// One home history row, dictation or meeting, in the shape both share.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineItem {
    pub source: SearchSource,
    pub id: String,
    /// The meeting title, or the dictated text.
    pub title: String,
    pub at: DateTime<Utc>,
    pub duration_seconds: f64,
    pub has_summary: bool,
    pub summary_is_stale: bool,
}

/// Dictations and meetings as one list. Timestamps are compared as instants
/// and read back in one UTC spelling, since rows written by different
/// versions do not all spell the offset the same way. A row whose timestamp
/// SQLite cannot read is left out of the list and of its count alike.
fn timeline_union() -> String {
    format!(
        "SELECT kind, {ID}, title, strftime('%Y-%m-%dT%H:%M:%fZ', at), duration, has_summary,
                stale, julianday(at) AS instant
         FROM (
           SELECT '{meeting}' AS kind, {ID}, {TITLE} AS title, {STARTED_AT} AS at,
                  {DURATION_SECONDS} AS duration, {SUMMARY} IS NOT NULL AS has_summary,
                  {SUMMARY_IS_STALE} AS stale
           FROM {MEETINGS}
           UNION ALL
           SELECT '{dictation}', {ID}, {TEXT}, {TIMESTAMP}, 0.0, 0, 0
           FROM {DICTATION_ENTRIES}
         )
         WHERE julianday(at) IS NOT NULL AND (?1 IS NULL OR kind = ?1)",
        meeting = SearchSource::Meeting.as_str(),
        dictation = SearchSource::Dictation.as_str(),
    )
}

impl Database {
    /// Home history, newest first: `limit` rows after the first `offset`,
    /// or all of them when `limit` is `None`. `source` keeps one kind only.
    pub fn list_timeline(
        &self,
        source: Option<SearchSource>,
        offset: usize,
        limit: Option<usize>,
    ) -> Result<Vec<TimelineItem>, String> {
        let conn = self.conn.acquire()?;
        let mut stmt = conn
            .prepare(&format!(
                "{} ORDER BY instant DESC, kind, {ID} LIMIT ?2 OFFSET ?3",
                timeline_union()
            ))
            .map_err(|e| format!("Prepare: {e}"))?;

        let limit = limit.map_or(-1, |limit| i64::try_from(limit).unwrap_or(i64::MAX));
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let rows = stmt
            .query_map(params![source, limit, offset], |row| {
                let kind: String = row.get(0)?;
                let at: String = row.get(3)?;
                let at = DateTime::parse_from_rfc3339(&at).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        3,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
                let source = SearchSource::parse(&kind).ok_or_else(|| {
                    rusqlite::Error::InvalidColumnType(0, kind, rusqlite::types::Type::Text)
                })?;
                Ok(TimelineItem {
                    source,
                    id: row.get(1)?,
                    title: row.get(2)?,
                    at: at.with_timezone(&Utc),
                    duration_seconds: row.get(4)?,
                    has_summary: row.get(5)?,
                    summary_is_stale: row.get::<_, i32>(6)? != 0,
                })
            })
            .map_err(|e| format!("Query: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Collect: {e}"))?;

        Ok(rows)
    }

    /// Number of rows `list_timeline` has for `source`.
    pub fn count_timeline(&self, source: Option<SearchSource>) -> Result<usize, String> {
        let conn = self.conn.acquire()?;
        let count: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM ({})", timeline_union()),
                params![source],
                |row| row.get(0),
            )
            .map_err(|e| format!("Count: {e}"))?;
        Ok(usize::try_from(count).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::fixtures::{sample_meeting, test_db};
    use chrono::TimeZone;

    fn meeting_at(db: &Database, id: &str, minute: u32) {
        let mut meeting = sample_meeting(id);
        meeting.started_at = Utc.with_ymd_and_hms(2026, 3, 2, 9, minute, 0).unwrap();
        db.save_meeting(&meeting).unwrap();
    }

    fn ids(items: &[TimelineItem]) -> Vec<&str> {
        items.iter().map(|item| item.id.as_str()).collect()
    }

    #[test]
    fn one_page_mixes_both_kinds_newest_first() {
        let (db, _dir) = test_db();
        for minute in 0..20 {
            meeting_at(&db, &format!("m{minute:02}"), minute * 2);
            db.add_dictation_entry(
                &format!("d{minute:02}"),
                "dictée",
                &format!("2026-03-02T09:{:02}:00Z", minute * 2 + 1),
            )
            .unwrap();
        }

        let page = db.list_timeline(None, 0, Some(30)).unwrap();
        assert_eq!(page.len(), 30);
        assert_eq!(&ids(&page)[..3], ["d19", "m19", "d18"]);
        assert!(page.windows(2).all(|pair| pair[0].at >= pair[1].at));

        let rest = db.list_timeline(None, 30, Some(30)).unwrap();
        assert_eq!(rest.len(), 10);
        assert_eq!(ids(&rest).last(), Some(&"m00"));
        assert_eq!(db.count_timeline(None).unwrap(), 40);
    }

    #[test]
    fn every_dictation_is_reachable_past_the_old_cap() {
        let (db, _dir) = test_db();
        let base = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        for index in 0..250 {
            let at = base + chrono::Duration::minutes(index);
            db.add_dictation_entry(&format!("d{index:03}"), "texte", &at.to_rfc3339())
                .unwrap();
        }

        assert_eq!(db.count_timeline(None).unwrap(), 250);
        let oldest = db.list_timeline(None, 240, Some(30)).unwrap();
        assert_eq!(ids(&oldest).last(), Some(&"d000"));
        assert_eq!(db.list_timeline(None, 0, None).unwrap().len(), 250);
    }

    #[test]
    fn the_kind_filter_applies_to_the_page_and_the_count() {
        let (db, _dir) = test_db();
        meeting_at(&db, "m1", 0);
        meeting_at(&db, "m2", 10);
        db.add_dictation_entry("d1", "dictée", "2026-03-02T09:05:00Z")
            .unwrap();

        let meetings = db
            .list_timeline(Some(SearchSource::Meeting), 0, None)
            .unwrap();
        assert_eq!(ids(&meetings), ["m2", "m1"]);
        assert!(meetings.iter().all(|item| item.duration_seconds == 60.0));
        assert_eq!(db.count_timeline(Some(SearchSource::Meeting)).unwrap(), 2);

        let dictations = db
            .list_timeline(Some(SearchSource::Dictation), 0, None)
            .unwrap();
        assert_eq!(ids(&dictations), ["d1"]);
        assert_eq!(dictations[0].title, "dictée");
        assert_eq!(db.count_timeline(Some(SearchSource::Dictation)).unwrap(), 1);
    }

    #[test]
    fn timestamps_are_ordered_as_instants_whatever_their_spelling() {
        let (db, _dir) = test_db();
        db.add_dictation_entry("utc-z", "a", "2026-03-02T09:00:00.500Z")
            .unwrap();
        db.add_dictation_entry("offset", "b", "2026-03-02T10:00:00.250+02:00")
            .unwrap();
        db.add_dictation_entry("nanos", "c", "2026-03-02T08:30:00.123456789+00:00")
            .unwrap();
        db.add_dictation_entry("broken", "d", "not a date").unwrap();

        let items = db.list_timeline(None, 0, None).unwrap();
        assert_eq!(ids(&items), ["utc-z", "nanos", "offset"]);
        assert_eq!(
            items[2].at,
            Utc.with_ymd_and_hms(2026, 3, 2, 8, 0, 0).unwrap()
                + chrono::Duration::milliseconds(250)
        );
        assert_eq!(db.count_timeline(None).unwrap(), 3);
    }

    #[test]
    fn rows_at_the_same_instant_keep_one_order_across_pages() {
        let (db, _dir) = test_db();
        for id in ["b", "a", "c"] {
            db.add_dictation_entry(id, "x", "2026-03-02T09:00:00Z")
                .unwrap();
        }
        meeting_at(&db, "m", 0);

        let pages: Vec<_> = (0..4)
            .flat_map(|offset| db.list_timeline(None, offset, Some(1)).unwrap())
            .collect();
        assert_eq!(ids(&pages), ["a", "b", "c", "m"]);
    }

    #[test]
    fn a_new_row_shifts_the_next_page_by_exactly_one() {
        let (db, _dir) = test_db();
        for minute in 0..4 {
            meeting_at(&db, &format!("m{minute}"), minute);
        }
        let first = db.list_timeline(None, 0, Some(2)).unwrap();
        assert_eq!(ids(&first), ["m3", "m2"]);

        meeting_at(&db, "m9", 9);
        let second = db.list_timeline(None, 2, Some(2)).unwrap();
        assert_eq!(ids(&second), ["m2", "m1"]);
        assert_eq!(db.count_timeline(None).unwrap(), 5);
    }
}
