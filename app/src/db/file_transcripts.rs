use souffle_schema::sql::{
    column::{CONTENT, DURATION_SECONDS, FILE_NAME, ID, SOURCE_ID, SOURCE_TYPE, TEXT, TIMESTAMP},
    table::{FILE_TRANSCRIPTS, TEXT_SEARCH},
};

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::lock_ext::MutexExt;

use super::Database;
use super::search::SearchSource;

/// What was heard in an audio file the user chose.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileTranscript {
    pub id: String,
    /// Without its folder: where a file sits says more than the history needs.
    pub file_name: String,
    pub duration_seconds: f64,
    pub text: String,
    pub timestamp: String,
}

impl Database {
    /// Asks `keep` once everything is ready to be committed, and saves nothing
    /// if it refuses. Returns its answer.
    pub fn add_file_transcript(
        &self,
        transcript: &FileTranscript,
        keep: impl FnOnce() -> bool,
    ) -> Result<bool, String> {
        let mut conn = self.conn.acquire()?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Transaction: {e}"))?;
        tx.execute(
            &format!(
                "INSERT INTO {FILE_TRANSCRIPTS}
                     ({ID}, {FILE_NAME}, {DURATION_SECONDS}, {TEXT}, {TIMESTAMP})
                 VALUES (?1, ?2, ?3, ?4, ?5)"
            ),
            params![
                transcript.id,
                transcript.file_name,
                transcript.duration_seconds,
                transcript.text,
                transcript.timestamp
            ],
        )
        .map_err(|e| format!("Insert file transcript: {e}"))?;
        tx.execute(
            &format!(
                "INSERT INTO {TEXT_SEARCH} ({CONTENT}, {SOURCE_TYPE}, {SOURCE_ID})
                 VALUES (?1, ?2, ?3)"
            ),
            params![transcript.text, SearchSource::File, transcript.id],
        )
        .map_err(|e| format!("FTS insert: {e}"))?;
        if !keep() {
            return Ok(false);
        }
        tx.commit().map_err(|e| format!("Commit: {e}"))?;
        Ok(true)
    }

    pub fn count_file_transcripts(&self) -> Result<u32, String> {
        let conn = self.conn.acquire()?;
        conn.query_row(
            &format!("SELECT COUNT(*) FROM {FILE_TRANSCRIPTS}"),
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("Count file transcripts: {e}"))
    }

    /// Every file transcript, newest first.
    pub fn list_file_transcripts(&self) -> Result<Vec<FileTranscript>, String> {
        let conn = self.conn.acquire()?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {ID}, {FILE_NAME}, {DURATION_SECONDS}, {TEXT}, {TIMESTAMP}
                 FROM {FILE_TRANSCRIPTS} ORDER BY {TIMESTAMP} DESC"
            ))
            .map_err(|e| format!("Prepare: {e}"))?;
        stmt.query_map([], |row| {
            Ok(FileTranscript {
                id: row.get(0)?,
                file_name: row.get(1)?,
                duration_seconds: row.get(2)?,
                text: row.get(3)?,
                timestamp: row.get(4)?,
            })
        })
        .map_err(|e| format!("Query: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Collect: {e}"))
    }

    pub fn delete_file_transcript(&self, id: &str) -> Result<(), String> {
        let mut conn = self.conn.acquire()?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Transaction: {e}"))?;
        tx.execute(
            &format!("DELETE FROM {TEXT_SEARCH} WHERE {SOURCE_TYPE} = ?1 AND {SOURCE_ID} = ?2"),
            params![SearchSource::File, id],
        )
        .map_err(|e| format!("Delete FTS: {e}"))?;
        tx.execute(
            &format!("DELETE FROM {FILE_TRANSCRIPTS} WHERE {ID} = ?1"),
            params![id],
        )
        .map_err(|e| format!("Delete: {e}"))?;
        tx.commit().map_err(|e| format!("Commit: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::timeline::{TimelineItem, TimelineScope};
    use crate::test_helpers::fixtures::test_db;

    fn transcript(id: &str, text: &str) -> FileTranscript {
        FileTranscript {
            id: id.into(),
            file_name: "Entretien Martin.m4a".into(),
            duration_seconds: 1107.0,
            text: text.into(),
            timestamp: "2026-03-02T09:00:00Z".into(),
        }
    }

    fn found(db: &Database, typed: &str) -> Vec<(TimelineItem, Option<String>)> {
        db.search_timeline(&TimelineScope::default(), typed)
            .unwrap()
            .into_iter()
            .map(|hit| (hit.item.clone(), db.hit_excerpt(&hit, typed)))
            .collect()
    }

    /// SOU-435 AC6.
    #[test]
    fn a_file_transcript_is_in_the_history_and_leaves_with_its_deletion() {
        let (db, _dir) = test_db();
        db.add_dictation_entry("d", "une dictée", "2026-03-02T10:00:00Z")
            .unwrap();
        db.add_file_transcript(&transcript("f", "on relance le fournisseur"), || true)
            .unwrap();

        let rows = db
            .list_timeline(&TimelineScope::default(), 0, None)
            .unwrap();
        let ids: Vec<_> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, ["d", "f"]);
        assert_eq!(rows[1].source, SearchSource::File);
        assert_eq!(rows[1].title, "Entretien Martin.m4a");
        assert_eq!(rows[1].text.as_deref(), Some("on relance le fournisseur"));
        assert_eq!(rows[1].duration_seconds, 1107.0);
        assert_eq!(rows[0].text, None);

        let files = TimelineScope {
            source: Some(SearchSource::File),
            during: None,
        };
        assert_eq!(db.count_timeline(&files).unwrap(), 1);
        assert_eq!(db.count_file_transcripts().unwrap(), 1);

        db.delete_file_transcript("f").unwrap();
        assert_eq!(db.count_timeline(&files).unwrap(), 0);
        assert!(found(&db, "fournisseur").is_empty());
        assert_eq!(db.count_timeline(&TimelineScope::default()).unwrap(), 1);
    }

    #[test]
    fn a_transcript_refused_just_before_the_commit_leaves_nothing() {
        let (db, _dir) = test_db();
        let text = transcript("f", "on relance le fournisseur");
        assert_eq!(db.add_file_transcript(&text, || false), Ok(false));
        assert_eq!(db.list_file_transcripts().unwrap(), []);
        assert!(found(&db, "fournisseur").is_empty());

        assert_eq!(db.add_file_transcript(&text, || true), Ok(true));
        assert_eq!(db.list_file_transcripts().unwrap(), [text]);
    }

    /// SOU-435 AC6.
    #[test]
    fn a_file_is_found_by_its_name_and_by_what_was_said_in_it() {
        let (db, _dir) = test_db();
        db.add_file_transcript(&transcript("f", "on relance le fournisseur"), || true)
            .unwrap();

        let by_name = found(&db, "martin");
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].1, None);
        let by_text = found(&db, "fournisseur");
        assert_eq!(by_text.len(), 1);
        assert_eq!(by_text[0].1.as_deref(), Some("on relance le fournisseur"));
    }
}
