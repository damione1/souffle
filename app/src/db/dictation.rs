use souffle_schema::sql::{
    column::{
        CONTENT, ID, POLISH_DURATION_MS, POLISH_OUTCOME, POLISH_PROVIDER, POLISH_REASON,
        POLISH_STYLE, RAW_TEXT, SOURCE_ID, SOURCE_TYPE, TEXT, TIMESTAMP,
    },
    table::{DICTATION_ENTRIES, TEXT_SEARCH},
};

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::lock_ext::MutexExt;
use crate::settings::PolishTemplateId;
use crate::summary::{PolishOutcome, SummaryProviderKind};

use super::Database;
use super::search::SearchSource;

/// A dictation history entry
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DictationEntry {
    pub id: String,
    /// The text that went out: the rewrite or the snippet expansion when
    /// there was one.
    pub text: String,
    pub timestamp: String,
    /// The text as heard. `None` on an entry saved before it was kept, or
    /// whose finalization never ended.
    #[serde(default)]
    pub raw_text: Option<String>,
    #[serde(default)]
    pub rewrite: RewriteRecord,
}

/// `raw_text` when `text` is its rewrite: the second version the history
/// offers next to the one that went out.
pub(super) fn original_text<'a>(
    text: &str,
    raw_text: Option<&'a str>,
    outcome: Option<PolishOutcome>,
) -> Option<&'a str> {
    raw_text.filter(|raw| outcome == Some(PolishOutcome::Changed) && *raw != text)
}

/// How the optional rewrite of one dictation went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictationRewrite {
    pub outcome: PolishOutcome,
    /// The template the rewrite used, or would have used.
    pub style: Option<PolishTemplateId>,
    pub provider: Option<SummaryProviderKind>,
    pub duration_ms: u64,
}

impl DictationRewrite {
    /// A result reached without calling a provider.
    pub fn without_attempt(outcome: PolishOutcome) -> Self {
        Self {
            outcome,
            style: None,
            provider: None,
            duration_ms: 0,
        }
    }
}

/// What the history holds about the rewrite of an entry.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(from = "Option<StoredRewrite>", into = "Option<StoredRewrite>")]
pub enum RewriteRecord {
    /// Saved before rewrites were recorded, or never finalized.
    #[default]
    NotRecorded,
    Recorded(DictationRewrite),
    /// Written with a spelling this version does not know.
    Unrecognized,
}

/// The columns and the exported fields of a recorded rewrite.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredRewrite {
    outcome: String,
    reason: Option<String>,
    style: Option<String>,
    provider: Option<String>,
    duration_ms: Option<i64>,
}

const UNRECOGNIZED_OUTCOME: &str = "unrecognized";

impl StoredRewrite {
    fn parse(&self) -> Option<DictationRewrite> {
        let provider = match &self.provider {
            Some(provider) => Some(SummaryProviderKind::parse(provider)?),
            None => None,
        };
        Some(DictationRewrite {
            outcome: PolishOutcome::parse(&self.outcome, self.reason.as_deref())?,
            style: self.style.clone().map(PolishTemplateId),
            provider,
            duration_ms: u64::try_from(self.duration_ms?).ok()?,
        })
    }
}

impl From<&DictationRewrite> for StoredRewrite {
    fn from(rewrite: &DictationRewrite) -> Self {
        Self {
            outcome: rewrite.outcome.code().to_string(),
            reason: rewrite.outcome.reason().map(str::to_string),
            style: rewrite.style.as_ref().map(|style| style.0.clone()),
            provider: rewrite
                .provider
                .map(|provider| provider.as_str().to_string()),
            duration_ms: Some(i64::try_from(rewrite.duration_ms).unwrap_or(i64::MAX)),
        }
    }
}

impl From<Option<StoredRewrite>> for RewriteRecord {
    fn from(stored: Option<StoredRewrite>) -> Self {
        match stored {
            None => Self::NotRecorded,
            Some(stored) => stored.parse().map_or(Self::Unrecognized, Self::Recorded),
        }
    }
}

impl From<RewriteRecord> for Option<StoredRewrite> {
    fn from(record: RewriteRecord) -> Self {
        match record {
            RewriteRecord::NotRecorded => None,
            RewriteRecord::Recorded(rewrite) => Some(StoredRewrite::from(&rewrite)),
            RewriteRecord::Unrecognized => Some(StoredRewrite {
                outcome: UNRECOGNIZED_OUTCOME.to_string(),
                reason: None,
                style: None,
                provider: None,
                duration_ms: None,
            }),
        }
    }
}

impl Database {
    /// List dictation entries, newest first, with optional limit.
    pub fn list_dictation_entries(&self, limit: i64) -> Result<Vec<DictationEntry>, String> {
        let conn = self.conn.acquire()?;

        let mut stmt = conn
            .prepare(&format!(
                "SELECT {ID}, {TEXT}, {TIMESTAMP}, {RAW_TEXT}, {POLISH_OUTCOME}, {POLISH_REASON},
                        {POLISH_STYLE}, {POLISH_PROVIDER}, {POLISH_DURATION_MS}
                 FROM {DICTATION_ENTRIES} ORDER BY {TIMESTAMP} DESC LIMIT ?1"
            ))
            .map_err(|e| format!("Prepare: {e}"))?;

        let entries = stmt
            .query_map(params![limit], |row| {
                let outcome: Option<String> = row.get(4)?;
                let stored = match outcome {
                    Some(outcome) => Some(StoredRewrite {
                        outcome,
                        reason: row.get(5)?,
                        style: row.get(6)?,
                        provider: row.get(7)?,
                        duration_ms: row.get(8)?,
                    }),
                    None => None,
                };
                Ok(DictationEntry {
                    id: row.get(0)?,
                    text: row.get(1)?,
                    timestamp: row.get(2)?,
                    raw_text: row.get(3)?,
                    rewrite: RewriteRecord::from(stored),
                })
            })
            .map_err(|e| format!("Query: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Collect: {e}"))?;

        Ok(entries)
    }

    /// Add a new dictation entry. What it was heard as and how its rewrite
    /// went stay unknown until `finish_dictation_entry`.
    pub fn add_dictation_entry(&self, id: &str, text: &str, timestamp: &str) -> Result<(), String> {
        let mut conn = self.conn.acquire()?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Transaction: {e}"))?;

        tx.execute(
            &format!("INSERT INTO {DICTATION_ENTRIES} ({ID}, {TEXT}, {TIMESTAMP}) VALUES (?1, ?2, ?3)
             ON CONFLICT({ID}) DO UPDATE SET {TEXT} = excluded.{TEXT}, {TIMESTAMP} = excluded.{TIMESTAMP},
                 {RAW_TEXT} = NULL, {POLISH_OUTCOME} = NULL, {POLISH_REASON} = NULL,
                 {POLISH_STYLE} = NULL, {POLISH_PROVIDER} = NULL, {POLISH_DURATION_MS} = NULL"),
            params![id, text, timestamp],
        )
        .map_err(|e| format!("Insert/Update dictation: {e}"))?;

        tx.execute(
            &format!("DELETE FROM {TEXT_SEARCH} WHERE {SOURCE_TYPE} = ?1 AND {SOURCE_ID} = ?2"),
            params![SearchSource::Dictation, id],
        )
        .map_err(|e| format!("Delete FTS: {e}"))?;

        tx.execute(
            &format!("INSERT INTO {TEXT_SEARCH} ({CONTENT}, {SOURCE_TYPE}, {SOURCE_ID}) VALUES (?1, ?2, ?3)"),
            params![text, SearchSource::Dictation, id],
        )
        .map_err(|e| format!("FTS insert: {e}"))?;

        tx.commit().map_err(|e| format!("Commit: {e}"))?;

        Ok(())
    }

    /// Close an entry once its rewrite is settled: `text` is what went out,
    /// `raw_text` what was heard. Keeps the original timestamp so the entry
    /// neither doubles nor jumps in the history. Only `text` is searchable.
    pub fn finish_dictation_entry(
        &self,
        id: &str,
        raw_text: &str,
        text: &str,
        rewrite: &DictationRewrite,
    ) -> Result<(), String> {
        let stored = StoredRewrite::from(rewrite);
        let mut conn = self.conn.acquire()?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Transaction: {e}"))?;

        let updated = tx
            .execute(
                &format!(
                    "UPDATE {DICTATION_ENTRIES}
                     SET {TEXT} = ?2, {RAW_TEXT} = ?3, {POLISH_OUTCOME} = ?4, {POLISH_REASON} = ?5,
                         {POLISH_STYLE} = ?6, {POLISH_PROVIDER} = ?7, {POLISH_DURATION_MS} = ?8
                     WHERE {ID} = ?1"
                ),
                params![
                    id,
                    text,
                    raw_text,
                    stored.outcome,
                    stored.reason,
                    stored.style,
                    stored.provider,
                    stored.duration_ms
                ],
            )
            .map_err(|e| format!("Update dictation: {e}"))?;

        if updated == 0 {
            return Err(format!("Dictation entry not found: {id}"));
        }

        tx.execute(
            &format!("DELETE FROM {TEXT_SEARCH} WHERE {SOURCE_TYPE} = ?1 AND {SOURCE_ID} = ?2"),
            params![SearchSource::Dictation, id],
        )
        .map_err(|e| format!("Delete FTS: {e}"))?;

        tx.execute(
            &format!("INSERT INTO {TEXT_SEARCH} ({CONTENT}, {SOURCE_TYPE}, {SOURCE_ID}) VALUES (?1, ?2, ?3)"),
            params![text, SearchSource::Dictation, id],
        )
        .map_err(|e| format!("FTS insert: {e}"))?;

        tx.commit().map_err(|e| format!("Commit: {e}"))?;

        Ok(())
    }

    /// Delete a single dictation entry.
    pub fn delete_dictation_entry(&self, id: &str) -> Result<(), String> {
        let conn = self.conn.acquire()?;

        conn.execute(
            &format!("DELETE FROM {TEXT_SEARCH} WHERE {SOURCE_TYPE} = ?1 AND {SOURCE_ID} = ?2"),
            params![SearchSource::Dictation, id],
        )
        .map_err(|e| format!("Delete FTS: {e}"))?;

        conn.execute(
            &format!("DELETE FROM {DICTATION_ENTRIES} WHERE {ID} = ?1"),
            params![id],
        )
        .map_err(|e| format!("Delete: {e}"))?;

        Ok(())
    }

    /// Total number of dictation entries, for the Settings > Data stats line.
    pub fn count_dictation_entries(&self) -> Result<u32, String> {
        let conn = self.conn.acquire()?;
        let count: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {DICTATION_ENTRIES}"),
                [],
                |row| row.get(0),
            )
            .map_err(|e| format!("Count dictation entries: {e}"))?;
        Ok(count.max(0) as u32)
    }

    /// Clear all dictation history.
    pub fn clear_dictation_entries(&self) -> Result<(), String> {
        let conn = self.conn.acquire()?;

        conn.execute(
            &format!("DELETE FROM {TEXT_SEARCH} WHERE {SOURCE_TYPE} = ?1"),
            params![SearchSource::Dictation],
        )
        .map_err(|e| format!("Delete FTS: {e}"))?;

        conn.execute(&format!("DELETE FROM {DICTATION_ENTRIES}"), [])
            .map_err(|e| format!("Delete: {e}"))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::SearchSource;
    use crate::test_helpers::fixtures::test_db;

    #[test]
    fn add_and_list_entries() {
        let (db, _dir) = test_db();
        db.add_dictation_entry("d1", "Hello", "2024-01-01T00:00:00Z")
            .unwrap();
        db.add_dictation_entry("d2", "World", "2024-01-01T00:01:00Z")
            .unwrap();

        let entries = db.list_dictation_entries(50).unwrap();
        assert_eq!(entries.len(), 2);
        // Newest first
        assert_eq!(entries[0].text, "World");
    }

    #[test]
    fn delete_single_entry() {
        let (db, _dir) = test_db();
        db.add_dictation_entry("d1", "Hello", "2024-01-01T00:00:00Z")
            .unwrap();
        db.add_dictation_entry("d2", "World", "2024-01-01T00:01:00Z")
            .unwrap();

        db.delete_dictation_entry("d1").unwrap();
        let entries = db.list_dictation_entries(50).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "d2");
    }

    #[test]
    fn clear_all_entries() {
        let (db, _dir) = test_db();
        db.add_dictation_entry("d1", "Hello", "2024-01-01T00:00:00Z")
            .unwrap();
        db.add_dictation_entry("d2", "World", "2024-01-01T00:01:00Z")
            .unwrap();

        db.clear_dictation_entries().unwrap();
        let entries = db.list_dictation_entries(50).unwrap();
        assert_eq!(entries.len(), 0);
    }

    #[test]
    fn count_reflects_entries() {
        let (db, _dir) = test_db();
        assert_eq!(db.count_dictation_entries().unwrap(), 0);

        db.add_dictation_entry("d1", "Hello", "2024-01-01T00:00:00Z")
            .unwrap();
        db.add_dictation_entry("d2", "World", "2024-01-01T00:01:00Z")
            .unwrap();
        assert_eq!(db.count_dictation_entries().unwrap(), 2);

        db.delete_dictation_entry("d1").unwrap();
        assert_eq!(db.count_dictation_entries().unwrap(), 1);
    }

    #[test]
    fn list_with_limit() {
        let (db, _dir) = test_db();
        for i in 0..10 {
            db.add_dictation_entry(
                &format!("d{i}"),
                &format!("Entry {i}"),
                &format!("2024-01-01T00:{i:02}:00Z"),
            )
            .unwrap();
        }

        let entries = db.list_dictation_entries(3).unwrap();
        assert_eq!(entries.len(), 3);
    }

    use super::{DictationRewrite, RewriteRecord};
    use crate::lock_ext::MutexExt;
    use crate::settings::PolishTemplateId;
    use crate::summary::{PolishOutcome, PolishRejection, SummaryProviderKind};

    fn rewrite(outcome: PolishOutcome) -> DictationRewrite {
        DictationRewrite {
            outcome,
            style: Some(PolishTemplateId("clean".into())),
            provider: Some(SummaryProviderKind::Ollama),
            duration_ms: 840,
        }
    }

    fn search_rows(db: &crate::db::Database, id: &str) -> i64 {
        db.conn
            .acquire()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM text_search WHERE source_id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// AC1: a rewrite that changes the text leaves both versions in the entry.
    #[test]
    fn a_rewrite_keeps_the_original_text() {
        let (db, _dir) = test_db();
        db.add_dictation_entry("d1", "euh bonjour tout le monde", "2024-01-01T00:00:00Z")
            .unwrap();
        let changed = rewrite(PolishOutcome::Changed);
        db.finish_dictation_entry(
            "d1",
            "euh bonjour tout le monde",
            "Bonjour tout le monde.",
            &changed,
        )
        .unwrap();

        let entries = db.list_dictation_entries(50).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "Bonjour tout le monde.");
        assert_eq!(
            entries[0].raw_text.as_deref(),
            Some("euh bonjour tout le monde")
        );
        assert_eq!(entries[0].rewrite, RewriteRecord::Recorded(changed));
        assert_eq!(entries[0].timestamp, "2024-01-01T00:00:00Z");
    }

    /// AC2: an entry whose rewrite did not land says why.
    #[test]
    fn a_rewrite_that_did_not_land_keeps_its_reason() {
        let (db, _dir) = test_db();
        for (id, outcome) in [
            (
                "rejected",
                PolishOutcome::Rejected(PolishRejection::ContentDropped),
            ),
            (
                "failed",
                PolishOutcome::Error(crate::summary::PolishFailure::RequestFailed),
            ),
            ("late", PolishOutcome::TimedOut),
        ] {
            db.add_dictation_entry(id, "ne pars pas sans moi", "2024-01-01T00:00:00Z")
                .unwrap();
            db.finish_dictation_entry(
                id,
                "ne pars pas sans moi",
                "ne pars pas sans moi",
                &rewrite(outcome),
            )
            .unwrap();
        }

        for entry in db.list_dictation_entries(50).unwrap() {
            let RewriteRecord::Recorded(recorded) = &entry.rewrite else {
                panic!("{} has no recorded rewrite", entry.id);
            };
            assert!(recorded.outcome.kept_original_after_attempt());
            assert_eq!(entry.text, "ne pars pas sans moi");
        }
        let stored: (String, Option<String>) = db
            .conn
            .acquire()
            .unwrap()
            .query_row(
                "SELECT polish_outcome, polish_reason FROM dictation_entries WHERE id = 'rejected'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            stored,
            ("rejected".to_string(), Some("content_dropped".to_string()))
        );
    }

    /// AC4: neither version outlives the entry, in the table or in the index.
    #[test]
    fn deleting_or_clearing_removes_both_versions_and_the_search_row() {
        let finished = |db: &crate::db::Database, id: &str| {
            db.add_dictation_entry(id, "brouillon bancal", "2024-01-01T00:00:00Z")
                .unwrap();
            db.finish_dictation_entry(
                id,
                "brouillon bancal",
                "Version soignée.",
                &rewrite(PolishOutcome::Changed),
            )
            .unwrap();
        };
        let assert_gone = |db: &crate::db::Database, id: &str| {
            let rows: i64 = db
                .conn
                .acquire()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM dictation_entries WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(rows, 0);
            assert_eq!(search_rows(db, id), 0);
            assert!(db.search_text("bancal", 20).unwrap().is_empty());
            assert!(db.search_text("soignée", 20).unwrap().is_empty());
        };

        let (db, _dir) = test_db();
        finished(&db, "d1");
        assert_eq!(search_rows(&db, "d1"), 1);
        db.delete_dictation_entry("d1").unwrap();
        assert_gone(&db, "d1");

        finished(&db, "d2");
        db.clear_dictation_entries().unwrap();
        assert_gone(&db, "d2");
    }

    #[test]
    fn only_the_text_that_went_out_is_searchable() {
        let (db, _dir) = test_db();
        db.add_dictation_entry("d1", "raw hello", "2024-01-01T00:00:00Z")
            .unwrap();
        db.finish_dictation_entry(
            "d1",
            "raw hello",
            "polished kubernetes",
            &rewrite(PolishOutcome::Changed),
        )
        .unwrap();

        assert!(db.search_text("raw", 20).unwrap().is_empty());
        let results = db.search_text("kubernetes", 20).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].source_type, SearchSource::Dictation);
        assert_eq!(results[0].source_id, "d1");
    }

    #[test]
    fn saving_an_id_again_forgets_the_previous_rewrite() {
        let (db, _dir) = test_db();
        db.add_dictation_entry("d1", "avant", "2024-01-01T00:00:00Z")
            .unwrap();
        db.finish_dictation_entry("d1", "avant", "Avant.", &rewrite(PolishOutcome::Changed))
            .unwrap();
        db.add_dictation_entry("d1", "après", "2024-01-02T00:00:00Z")
            .unwrap();

        let entries = db.list_dictation_entries(50).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "après");
        assert_eq!(entries[0].raw_text, None);
        assert_eq!(entries[0].rewrite, RewriteRecord::NotRecorded);
    }

    /// A spelling written by a later version is named, and the history still
    /// loads and exports.
    #[test]
    fn an_unknown_rewrite_spelling_does_not_fail_the_list() {
        let (db, _dir) = test_db();
        db.add_dictation_entry("d1", "bonjour", "2024-01-01T00:00:00Z")
            .unwrap();
        db.conn
            .acquire()
            .unwrap()
            .execute(
                "UPDATE dictation_entries SET polish_outcome = 'translated' WHERE id = 'd1'",
                [],
            )
            .unwrap();

        let entries = db.list_dictation_entries(50).unwrap();
        assert_eq!(entries[0].rewrite, RewriteRecord::Unrecognized);
        let exported = serde_json::to_value(&entries[0]).unwrap();
        assert_eq!(exported["rewrite"]["outcome"], "unrecognized");
        let read_back: super::DictationEntry = serde_json::from_value(exported).unwrap();
        assert_eq!(read_back, entries[0]);
    }

    #[test]
    fn finishing_a_missing_entry_errors() {
        let (db, _dir) = test_db();
        let err = db
            .finish_dictation_entry(
                "missing",
                "nope",
                "nope",
                &rewrite(PolishOutcome::Unchanged),
            )
            .unwrap_err();
        assert!(err.contains("not found"));
        assert_eq!(db.list_dictation_entries(50).unwrap().len(), 0);
    }
}
