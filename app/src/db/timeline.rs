use std::collections::HashMap;

use souffle_schema::sql::{
    column::{
        DURATION_SECONDS, FILE_NAME, ID, POLISH_OUTCOME, POLISH_REASON, RAW_TEXT, STARTED_AT,
        SUMMARY, SUMMARY_IS_STALE, TEXT, TIMESTAMP, TITLE,
    },
    table::{DICTATION_ENTRIES, FILE_TRANSCRIPTS, MEETINGS},
};

use chrono::{DateTime, Utc};
use rusqlite::params;

use crate::lock_ext::MutexExt;
use crate::summary::PolishOutcome;

use super::Database;
use super::dictation::original_text;
use super::search::{ContentQuery, IndexRow, SearchSource};

/// One home history row, dictation, meeting or audio file, in the shape they
/// share.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineItem {
    pub source: SearchSource,
    pub id: String,
    /// The meeting title, the dictated text, or the name of the audio file.
    pub title: String,
    /// What was heard in an audio file. `None` for the other kinds.
    pub text: Option<String>,
    /// What a dictation was heard as, when `title` is its rewrite or its
    /// snippet expansion.
    pub original: Option<String>,
    /// How the rewrite of a dictation went. `None` for a meeting, and for a
    /// dictation without a recorded outcome.
    pub rewrite: Option<PolishOutcome>,
    pub at: DateTime<Utc>,
    pub duration_seconds: f64,
    pub has_summary: bool,
    pub summary_is_stale: bool,
}

/// Which part of the home history to read. `source` keeps one kind only,
/// `during` keeps the rows from its first instant up to, not including,
/// its second.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TimelineScope {
    pub source: Option<SearchSource>,
    pub during: Option<(DateTime<Utc>, DateTime<Utc>)>,
}

/// What a search matched in a history row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineMatch {
    /// The title, which is the whole text for a dictation.
    Title,
    /// Only the text behind the title, held by this row of the search index.
    Content(IndexRow),
}

/// A history row a search kept.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineHit {
    pub item: TimelineItem,
    pub matched: TimelineMatch,
}

impl TimelineScope {
    fn bounds(&self) -> (Option<String>, Option<String>) {
        self.during
            .map(|(from, until)| (Some(from.to_rfc3339()), Some(until.to_rfc3339())))
            .unwrap_or_default()
    }
}

/// Dictations, meetings and audio files as one list. Timestamps are compared as instants
/// and read back in one UTC spelling, since rows written by different
/// versions do not all spell the offset the same way. A row whose timestamp
/// SQLite cannot read is left out of the list and of its count alike.
fn timeline_union() -> String {
    format!(
        "SELECT kind, {ID}, title, strftime('%Y-%m-%dT%H:%M:%fZ', at), duration, has_summary,
                stale, raw, outcome, reason, heard, julianday(at) AS instant
         FROM (
           SELECT '{meeting}' AS kind, {ID}, {TITLE} AS title, {STARTED_AT} AS at,
                  {DURATION_SECONDS} AS duration, {SUMMARY} IS NOT NULL AS has_summary,
                  {SUMMARY_IS_STALE} AS stale, NULL AS raw, NULL AS outcome, NULL AS reason,
                  NULL AS heard
           FROM {MEETINGS}
           UNION ALL
           SELECT '{dictation}', {ID}, {TEXT}, {TIMESTAMP}, 0.0, 0, 0, {RAW_TEXT},
                  {POLISH_OUTCOME}, {POLISH_REASON}, NULL
           FROM {DICTATION_ENTRIES}
           UNION ALL
           SELECT '{file}', {ID}, {FILE_NAME}, {TIMESTAMP}, {DURATION_SECONDS}, 0, 0, NULL, NULL,
                  NULL, {TEXT}
           FROM {FILE_TRANSCRIPTS}
         )
         WHERE julianday(at) IS NOT NULL AND (?1 IS NULL OR kind = ?1)
           AND (?2 IS NULL OR julianday(at) >= julianday(?2))
           AND (?3 IS NULL OR julianday(at) < julianday(?3))",
        meeting = SearchSource::Meeting.as_str(),
        dictation = SearchSource::Dictation.as_str(),
        file = SearchSource::File.as_str(),
    )
}

impl Database {
    /// Home history, newest first: `limit` rows after the first `offset`,
    /// or all of them when `limit` is `None`, within `scope`.
    pub fn list_timeline(
        &self,
        scope: &TimelineScope,
        offset: usize,
        limit: Option<usize>,
    ) -> Result<Vec<TimelineItem>, String> {
        let conn = self.conn.acquire()?;
        let mut stmt = conn
            .prepare(&format!(
                "{} ORDER BY instant DESC, kind, {ID} LIMIT ?4 OFFSET ?5",
                timeline_union()
            ))
            .map_err(|e| format!("Prepare: {e}"))?;

        let limit = limit.map_or(-1, |limit| i64::try_from(limit).unwrap_or(i64::MAX));
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let (from, until) = scope.bounds();
        let rows = stmt
            .query_map(params![scope.source, from, until, limit, offset], |row| {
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
                let title: String = row.get(2)?;
                let raw: Option<String> = row.get(7)?;
                let outcome: Option<String> = row.get(8)?;
                let reason: Option<String> = row.get(9)?;
                let outcome =
                    outcome.and_then(|outcome| PolishOutcome::parse(&outcome, reason.as_deref()));
                let original = original_text(&title, raw.as_deref(), outcome).map(str::to_string);
                Ok(TimelineItem {
                    source,
                    id: row.get(1)?,
                    title,
                    text: row.get(10)?,
                    original,
                    rewrite: outcome,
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

    /// The rows of `scope` whose title contains `typed`, ignoring case, or
    /// whose text holds its words, newest first. The database is free between
    /// the two reads: a long search must not hold back a recording.
    pub fn search_timeline(
        &self,
        scope: &TimelineScope,
        typed: &str,
    ) -> Result<Vec<TimelineHit>, String> {
        let mut texts = match ContentQuery::parse(typed).map(|query| self.search_content(&query)) {
            None => HashMap::new(),
            Some(Ok(texts)) => texts,
            Some(Err(e)) => {
                tracing::warn!("Searching the titles only: {e}");
                HashMap::new()
            }
        };
        let title_part = typed.trim().to_lowercase();
        let hits = self
            .list_timeline(scope, 0, None)?
            .into_iter()
            .filter_map(|item| {
                let matched = if item.title.to_lowercase().contains(&title_part) {
                    TimelineMatch::Title
                } else {
                    TimelineMatch::Content(texts.remove(&(item.source, item.id.clone()))?)
                };
                Some(TimelineHit { item, matched })
            })
            .collect();
        Ok(hits)
    }

    /// The words around `typed` in the text of `hit`. `None` when the title
    /// already shows them, or when the text changed since the search.
    pub fn hit_excerpt(&self, hit: &TimelineHit, typed: &str) -> Option<String> {
        let row = match hit.matched {
            TimelineMatch::Title => return None,
            TimelineMatch::Content(row) => row,
        };
        self.content_excerpt(&ContentQuery::parse(typed)?, row, &hit.item.id)
            .unwrap_or_else(|e| {
                tracing::warn!("No excerpt for a search result: {e}");
                None
            })
    }

    /// Number of rows `list_timeline` has within `scope`.
    pub fn count_timeline(&self, scope: &TimelineScope) -> Result<usize, String> {
        let conn = self.conn.acquire()?;
        let (from, until) = scope.bounds();
        let count: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM ({})", timeline_union()),
                params![scope.source, from, until],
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

    fn kind(source: SearchSource) -> TimelineScope {
        TimelineScope {
            source: Some(source),
            during: None,
        }
    }

    fn ids(items: &[TimelineItem]) -> Vec<&str> {
        items.iter().map(|item| item.id.as_str()).collect()
    }

    /// SOU-333: the history offers what was heard only next to a rewrite
    /// that changed it.
    #[test]
    fn only_a_rewritten_dictation_carries_its_original() {
        use crate::db::dictation::DictationRewrite;
        use crate::summary::{PolishOutcome, PolishRejection};

        let (db, _dir) = test_db();
        meeting_at(&db, "m", 0);
        db.add_dictation_entry("old", "avant la version 19", "2026-03-02T09:01:00Z")
            .unwrap();
        for (id, text, outcome) in [
            ("changed", "On se voit mardi.", PolishOutcome::Changed),
            (
                "rejected",
                "euh on se voit mardi",
                PolishOutcome::Rejected(PolishRejection::ContentDropped),
            ),
        ] {
            db.add_dictation_entry(id, "euh on se voit mardi", "2026-03-02T09:02:00Z")
                .unwrap();
            db.finish_dictation_entry(
                id,
                "euh on se voit mardi",
                text,
                &DictationRewrite::without_attempt(outcome),
            )
            .unwrap();
        }

        let originals: std::collections::BTreeMap<_, _> = db
            .list_timeline(&TimelineScope::default(), 0, None)
            .unwrap()
            .into_iter()
            .map(|item| (item.id, item.original))
            .collect();
        assert_eq!(
            originals["changed"].as_deref(),
            Some("euh on se voit mardi")
        );
        for id in ["rejected", "old", "m"] {
            assert_eq!(originals[id], None, "{id}");
        }
    }

    /// SOU-336 AC1: the history can say why a dictation went out as heard.
    #[test]
    fn a_dictation_carries_how_its_rewrite_went() {
        use crate::db::dictation::DictationRewrite;

        let (db, _dir) = test_db();
        meeting_at(&db, "m", 0);
        for id in ["late", "rewritten", "unfinished"] {
            db.add_dictation_entry(id, "on se voit mardi", "2026-03-02T09:01:00Z")
                .unwrap();
        }
        for (id, text, outcome) in [
            ("late", "on se voit mardi", PolishOutcome::TimedOut),
            ("rewritten", "On se voit mardi.", PolishOutcome::Changed),
        ] {
            let rewrite = DictationRewrite::without_attempt(outcome);
            db.finish_dictation_entry(id, "on se voit mardi", text, &rewrite)
                .unwrap();
        }

        let rewrites: HashMap<_, _> = db
            .list_timeline(&TimelineScope::default(), 0, None)
            .unwrap()
            .into_iter()
            .map(|item| (item.id, item.rewrite))
            .collect();
        assert_eq!(rewrites["late"], Some(PolishOutcome::TimedOut));
        assert_eq!(rewrites["rewritten"], Some(PolishOutcome::Changed));
        assert_eq!((rewrites["unfinished"], rewrites["m"]), (None, None));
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

        let page = db
            .list_timeline(&TimelineScope::default(), 0, Some(30))
            .unwrap();
        assert_eq!(page.len(), 30);
        assert_eq!(&ids(&page)[..3], ["d19", "m19", "d18"]);
        assert!(page.windows(2).all(|pair| pair[0].at >= pair[1].at));

        let rest = db
            .list_timeline(&TimelineScope::default(), 30, Some(30))
            .unwrap();
        assert_eq!(rest.len(), 10);
        assert_eq!(ids(&rest).last(), Some(&"m00"));
        assert_eq!(db.count_timeline(&TimelineScope::default()).unwrap(), 40);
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

        assert_eq!(db.count_timeline(&TimelineScope::default()).unwrap(), 250);
        let oldest = db
            .list_timeline(&TimelineScope::default(), 240, Some(30))
            .unwrap();
        assert_eq!(ids(&oldest).last(), Some(&"d000"));
        assert_eq!(
            db.list_timeline(&TimelineScope::default(), 0, None)
                .unwrap()
                .len(),
            250
        );
    }

    #[test]
    fn the_kind_filter_applies_to_the_page_and_the_count() {
        let (db, _dir) = test_db();
        meeting_at(&db, "m1", 0);
        meeting_at(&db, "m2", 10);
        db.add_dictation_entry("d1", "dictée", "2026-03-02T09:05:00Z")
            .unwrap();

        let meetings = db
            .list_timeline(&kind(SearchSource::Meeting), 0, None)
            .unwrap();
        assert_eq!(ids(&meetings), ["m2", "m1"]);
        assert!(meetings.iter().all(|item| item.duration_seconds == 60.0));
        assert_eq!(db.count_timeline(&kind(SearchSource::Meeting)).unwrap(), 2);

        let dictations = db
            .list_timeline(&kind(SearchSource::Dictation), 0, None)
            .unwrap();
        assert_eq!(ids(&dictations), ["d1"]);
        assert_eq!(dictations[0].title, "dictée");
        assert_eq!(
            db.count_timeline(&kind(SearchSource::Dictation)).unwrap(),
            1
        );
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

        let items = db
            .list_timeline(&TimelineScope::default(), 0, None)
            .unwrap();
        assert_eq!(ids(&items), ["utc-z", "nanos", "offset"]);
        assert_eq!(
            items[2].at,
            Utc.with_ymd_and_hms(2026, 3, 2, 8, 0, 0).unwrap()
                + chrono::Duration::milliseconds(250)
        );
        assert_eq!(db.count_timeline(&TimelineScope::default()).unwrap(), 3);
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
            .flat_map(|offset| {
                db.list_timeline(&TimelineScope::default(), offset, Some(1))
                    .unwrap()
            })
            .collect();
        assert_eq!(ids(&pages), ["a", "b", "c", "m"]);
    }

    #[test]
    fn a_new_row_shifts_the_next_page_by_exactly_one() {
        let (db, _dir) = test_db();
        for minute in 0..4 {
            meeting_at(&db, &format!("m{minute}"), minute);
        }
        let first = db
            .list_timeline(&TimelineScope::default(), 0, Some(2))
            .unwrap();
        assert_eq!(ids(&first), ["m3", "m2"]);

        meeting_at(&db, "m9", 9);
        let second = db
            .list_timeline(&TimelineScope::default(), 2, Some(2))
            .unwrap();
        assert_eq!(ids(&second), ["m2", "m1"]);
        assert_eq!(db.count_timeline(&TimelineScope::default()).unwrap(), 5);
    }

    #[test]
    fn a_day_bounds_the_page_and_the_count_with_the_kind() {
        let (db, _dir) = test_db();
        meeting_at(&db, "m-in", 0);
        db.add_dictation_entry("before", "a", "2026-03-01T23:59:59Z")
            .unwrap();
        db.add_dictation_entry("first", "b", "2026-03-02T00:00:00Z")
            .unwrap();
        db.add_dictation_entry("last", "c", "2026-03-02T23:59:59.900+00:00")
            .unwrap();
        db.add_dictation_entry("next", "d", "2026-03-03T00:00:00Z")
            .unwrap();
        db.add_dictation_entry("offset", "e", "2026-03-02T22:00:00-05:00")
            .unwrap();

        let day = TimelineScope {
            source: None,
            during: Some((
                Utc.with_ymd_and_hms(2026, 3, 2, 0, 0, 0).unwrap(),
                Utc.with_ymd_and_hms(2026, 3, 3, 0, 0, 0).unwrap(),
            )),
        };
        assert_eq!(
            ids(&db.list_timeline(&day, 0, None).unwrap()),
            ["last", "m-in", "first"]
        );
        assert_eq!(db.count_timeline(&day).unwrap(), 3);
        assert_eq!(ids(&db.list_timeline(&day, 1, Some(1)).unwrap()), ["m-in"]);

        let dictations = TimelineScope {
            source: Some(SearchSource::Dictation),
            ..day
        };
        assert_eq!(
            ids(&db.list_timeline(&dictations, 0, None).unwrap()),
            ["last", "first"]
        );
        assert_eq!(db.count_timeline(&dictations).unwrap(), 2);
    }

    fn spoken_meeting(db: &Database, id: &str, title: &str, day: u32, spoken: &str) {
        let mut meeting = sample_meeting(id);
        meeting.title = title.into();
        meeting.started_at = Utc.with_ymd_and_hms(2026, 3, day, 9, 0, 0).unwrap();
        meeting.segments[0].text = spoken.into();
        db.save_meeting(&meeting).unwrap();
    }

    /// The ids found, newest first, each with its excerpt when it has one.
    fn found(db: &Database, scope: &TimelineScope, typed: &str) -> Vec<(String, Option<String>)> {
        db.search_timeline(scope, typed)
            .unwrap()
            .into_iter()
            .map(|hit| (hit.item.id.clone(), db.hit_excerpt(&hit, typed)))
            .collect()
    }

    /// SOU-344 AC1.
    #[test]
    fn a_word_only_spoken_finds_its_meeting_with_a_short_excerpt() {
        let (db, _dir) = test_db();
        let before = "avant ".repeat(200);
        let after = " après".repeat(200);
        let spoken = format!("{before}on relance le\nfournisseur de câbles{after}");
        spoken_meeting(&db, "m1", "Point client", 2, &spoken);
        spoken_meeting(&db, "m2", "Atelier", 3, "rien à voir");

        for typed in ["fournisseur", "câbles FOURNISSEUR", "fourni"] {
            let hits = found(&db, &TimelineScope::default(), typed);
            assert_eq!(hits.len(), 1, "{typed}");
            assert_eq!(hits[0].0, "m1");
            let excerpt = hits[0].1.as_deref().expect("an excerpt");
            assert!(excerpt.contains("le fournisseur de câbles"), "{excerpt}");
            assert!(excerpt.starts_with('…') && excerpt.ends_with('…'));
            assert!(excerpt.split(' ').count() <= 16, "{excerpt}");
        }

        let hits = db
            .search_timeline(&TimelineScope::default(), "fournisseur")
            .unwrap();
        db.save_edited_transcript("m1", Some("texte corrigé"))
            .unwrap();
        assert_eq!(
            db.hit_excerpt(&hits[0], "fournisseur"),
            None,
            "the text was edited since the search"
        );
    }

    /// The history cuts the end of an excerpt that does not fit on its line:
    /// about 60 characters are left in the narrowest window.
    #[test]
    fn an_excerpt_shows_the_words_it_is_there_for() {
        let (db, _dir) = test_db();
        let spoken = "On a bien avancé. Alors du coup je pense que la semaine prochaine \
                      on pourra finalement relancer le fournisseur de câbles. Merci à \
                      tous pour votre présence ce matin.";
        spoken_meeting(&db, "m1", "Point client", 2, spoken);
        let excerpt = |typed: &str| {
            let mut hits = found(&db, &TimelineScope::default(), typed);
            hits.remove(0).1.expect("an excerpt")
        };

        for typed in ["fournisseur", "le fournisseur", "relancer fourni"] {
            let excerpt = excerpt(typed);
            let (before, _) = excerpt.split_once("fournisseur").expect(&excerpt);
            assert!(before.chars().count() < 45, "{typed}: {excerpt}");
        }
        assert_eq!(
            excerpt("semaine"),
            "…Alors du coup je pense que la semaine prochaine on pourra finalement \
             relancer le fournisseur de…",
            "a match near the start leaves room for more words"
        );
    }

    /// SOU-344 AC2.
    #[test]
    fn a_title_matches_inside_a_word_whatever_the_case_and_once() {
        let (db, _dir) = test_db();
        spoken_meeting(&db, "m1", "Revue Équipe", 2, "équipe au complet");
        spoken_meeting(&db, "m2", "Point client", 3, "l'équipe avance");
        db.add_dictation_entry("d1", "Coéquipier absent", "2026-03-04T09:00:00Z")
            .unwrap();

        let hits = found(&db, &TimelineScope::default(), "  éQuip ");
        let ids: Vec<_> = hits.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["d1", "m2", "m1"]);
        assert_eq!(hits[0].1, None, "the title already shows the match");
        assert_eq!(hits[1].1.as_deref(), Some("l'équipe avance second segment"));
        assert_eq!(hits[2].1, None, "the title already shows the match");
        assert_eq!(found(&db, &TimelineScope::default(), " ").len(), 3);
    }

    /// SOU-344 AC3.
    #[test]
    fn the_kind_and_the_day_bound_title_and_text_matches() {
        let (db, _dir) = test_db();
        for day in [2, 3] {
            spoken_meeting(&db, &format!("title{day}"), "Budget", day, "rien");
            spoken_meeting(&db, &format!("text{day}"), "Point", day, "le budget");
            db.add_dictation_entry(
                &format!("dictation{day}"),
                "budget voté",
                &format!("2026-03-0{day}T10:00:00Z"),
            )
            .unwrap();
        }
        let ids = |scope: &TimelineScope| -> Vec<String> {
            found(&db, scope, "budget")
                .into_iter()
                .map(|(id, _)| id)
                .collect()
        };
        let second = TimelineScope {
            source: None,
            during: Some((
                Utc.with_ymd_and_hms(2026, 3, 2, 0, 0, 0).unwrap(),
                Utc.with_ymd_and_hms(2026, 3, 3, 0, 0, 0).unwrap(),
            )),
        };

        assert_eq!(ids(&TimelineScope::default()).len(), 6);
        assert_eq!(
            ids(&kind(SearchSource::Meeting)),
            ["text3", "title3", "text2", "title2"]
        );
        assert_eq!(
            ids(&kind(SearchSource::Dictation)),
            ["dictation3", "dictation2"]
        );
        assert_eq!(ids(&second), ["dictation2", "text2", "title2"]);
        let second_meetings = TimelineScope {
            source: Some(SearchSource::Meeting),
            ..second
        };
        assert_eq!(ids(&second_meetings), ["text2", "title2"]);
    }

    /// SOU-344 AC4. The words of the index syntax and of its source columns
    /// are ordinary words too.
    #[test]
    fn free_text_is_searched_as_words_and_never_fails() {
        let (db, _dir) = test_db();
        let spoken = "l'équipe dit « d'accord » pour le budget";
        spoken_meeting(&db, "m1", "Point", 2, spoken);
        db.add_dictation_entry("d1", "note", "2026-03-02T09:00:00Z")
            .unwrap();

        for typed in [
            "l'équipe",
            "l’équipe",
            "L'EQUIPE",
            "\"budget",
            "\"d'accord\" budget",
            "budget \"",
            "(budget)",
            "budget*",
            "-budget",
            "équipe : budget",
            "budget\0",
        ] {
            let hits = db.search_content(&ContentQuery::parse(typed).unwrap());
            assert_eq!(hits.map(|hits| hits.len()), Ok(1), "{typed:?}");
            assert_eq!(found(&db, &TimelineScope::default(), typed).len(), 1);
        }
        for typed in [
            "'",
            "\"",
            "\"\"",
            "(",
            "*",
            "« »",
            "NEAR(",
            "AND",
            "NOT budget",
            "content:",
            "meeting",
            "dictation",
            "m1",
            "d1",
            "\u{0301}",
        ] {
            if let Some(query) = ContentQuery::parse(typed) {
                assert_eq!(db.search_content(&query), Ok(HashMap::new()), "{typed:?}");
            }
            assert_eq!(
                found(&db, &TimelineScope::default(), typed),
                [],
                "{typed:?}"
            );
        }
    }

    #[test]
    fn only_a_word_of_one_letter_has_to_be_whole() {
        let (db, _dir) = test_db();
        spoken_meeting(&db, "m1", "Point", 2, "plan b pour le budget");
        spoken_meeting(&db, "m2", "Point", 3, "le budget");
        let count = |typed: &str| found(&db, &TimelineScope::default(), typed).len();
        assert_eq!((count("b"), count("bu"), count("udget")), (1, 2, 0));
    }
}
