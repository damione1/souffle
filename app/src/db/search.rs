use std::collections::HashMap;

use souffle_schema::sql::{
    column::{CONTENT, RANK, SOURCE_ID, SOURCE_TYPE},
    table::TEXT_SEARCH,
};

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::lock_ext::MutexExt;

use super::Database;

/// Shared DB/wire source contract, owned by the schema crate.
pub use souffle_schema::SearchSource;

/// Search result from FTS5 full-text search
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub source_type: SearchSource,
    pub source_id: String,
    pub snippet: String,
    pub rank: f64,
}

/// Words of an excerpt, enough to fill its line in the history.
const EXCERPT_WORDS: i64 = 16;

/// Words of an excerpt whose match would otherwise be past the end of that
/// line: FTS5 starts at the beginning of the sentence when it can.
const SHORT_EXCERPT_WORDS: i64 = 8;

/// Characters of an excerpt sure to show in the narrowest window.
const EXCERPT_LINE: usize = 55;

/// Marks the end of each match in what FTS5 returns.
const MATCH_END: &str = "\u{1}";

/// Shortest last word that also finds the longer words it begins. One letter
/// begins a word of nearly every meeting.
const MIN_PREFIX_LETTERS: usize = 2;

/// Free text from a search field, as an FTS5 expression. An apostrophe or an
/// unpaired quote is a syntax error there, and `meeting` alone would match the
/// source column of every meeting, so each word is quoted and only the indexed
/// text is searched.
pub struct ContentQuery(String);

impl ContentQuery {
    /// `None` when nothing in `typed` is part of a word.
    pub fn parse(typed: &str) -> Option<Self> {
        let words: Vec<&str> = typed
            .split(|c: char| c.is_whitespace() || c.is_control())
            .filter(|word| word.contains(char::is_alphanumeric))
            .collect();
        let last = words.last()?;
        let letters = last.chars().filter(|c| c.is_alphanumeric()).count();
        let prefix = if letters >= MIN_PREFIX_LETTERS {
            "*"
        } else {
            ""
        };
        let quoted: Vec<String> = words
            .iter()
            .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
            .collect();
        Some(Self(format!("{CONTENT} : ({}{prefix})", quoted.join(" "))))
    }
}

/// A row of the search index. The index may drop it at any time, when the text
/// it holds is edited or deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexRow(i64);

/// FTS5 repeats what was searched in its error messages, and those reach the
/// log: only the error code is kept.
fn index_error(error: &rusqlite::Error) -> String {
    format!("Search index: {:?}", error.sqlite_error_code())
}

impl Database {
    /// Every meeting, dictation and audio file whose text matches `query`.
    pub(super) fn search_content(
        &self,
        query: &ContentQuery,
    ) -> Result<HashMap<(SearchSource, String), IndexRow>, String> {
        let conn = self.conn.acquire()?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT ROWID, {SOURCE_TYPE}, {SOURCE_ID} FROM {TEXT_SEARCH}
                 WHERE {TEXT_SEARCH} MATCH ?1"
            ))
            .map_err(|e| index_error(&e))?;
        let rows = stmt
            .query_map(params![query.0], |row| {
                let source: String = row.get(1)?;
                Ok((SearchSource::parse(&source), row.get(2)?, row.get(0)?))
            })
            .map_err(|e| index_error(&e))?
            .collect::<Result<Vec<(Option<SearchSource>, String, i64)>, _>>()
            .map_err(|e| index_error(&e))?;
        Ok(rows
            .into_iter()
            .filter_map(|(source, id, row)| Some(((source?, id), IndexRow(row))))
            .collect())
    }

    /// The words around what `query` matches in the text of `id`, on one line.
    /// `None` when `row` no longer holds a text of `id` that matches.
    pub(super) fn content_excerpt(
        &self,
        query: &ContentQuery,
        row: IndexRow,
        id: &str,
    ) -> Result<Option<String>, String> {
        let conn = self.conn.acquire()?;
        let excerpts: Option<[String; 2]> = conn
            .query_row(
                &format!(
                    "SELECT snippet({TEXT_SEARCH}, 0, '', ?4, '…', {EXCERPT_WORDS}),
                            snippet({TEXT_SEARCH}, 0, '', ?4, '…', {SHORT_EXCERPT_WORDS})
                     FROM {TEXT_SEARCH}
                     WHERE {TEXT_SEARCH} MATCH ?1 AND ROWID = ?2 AND {SOURCE_ID} = ?3"
                ),
                params![query.0, row.0, id, MATCH_END],
                |row| Ok([row.get(0)?, row.get(1)?]),
            )
            .optional()
            .map_err(|e| index_error(&e))?;
        let one_line = |text: String| text.split_whitespace().collect::<Vec<_>>().join(" ");
        Ok(excerpts.map(|[long, short]| {
            let long = one_line(long);
            let in_sight = long
                .rfind(MATCH_END)
                .is_none_or(|end| long[..end].chars().count() <= EXCERPT_LINE);
            let excerpt = if in_sight { long } else { one_line(short) };
            excerpt.replace(MATCH_END, "")
        }))
    }

    /// Full-text search across meetings and dictation entries.
    /// Returns highlighted snippets with `<mark>` tags around matched terms.
    pub fn search_text(&self, query: &str, limit: i64) -> Result<Vec<SearchResult>, String> {
        if query.trim().is_empty() {
            return Ok(vec![]);
        }

        let conn = self.conn.acquire()?;

        let mut stmt = conn
            .prepare(&format!(
                "SELECT snippet({TEXT_SEARCH}, 0, '<mark>', '</mark>', '...', 32),
                        {SOURCE_TYPE},
                        {SOURCE_ID},
                        {RANK}
                 FROM {TEXT_SEARCH}
                 WHERE {TEXT_SEARCH} MATCH ?1
                 ORDER BY {RANK}
                 LIMIT ?2"
            ))
            .map_err(|e| format!("Prepare search: {e}"))?;

        let results = stmt
            .query_map(params![query, limit], |row| {
                let snippet: String = row.get(0)?;
                let source: String = row.get(1)?;
                let source_id: String = row.get(2)?;
                let rank: f64 = row.get(3)?;
                // A row whose source_type is neither known value is dropped
                // rather than surfaced: the UI already filters hits into the
                // meeting and dictation buckets and shows nothing else.
                Ok(
                    SearchSource::parse(&source).map(|source_type| SearchResult {
                        snippet,
                        source_type,
                        source_id,
                        rank,
                    }),
                )
            })
            .map_err(|e| format!("Search query: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Collect results: {e}"))?;

        Ok(results.into_iter().flatten().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::SearchSource;
    use crate::test_helpers::fixtures::{sample_meeting, test_db};

    #[test]
    fn search_source_wire_encoding_matches_as_str() {
        for source in [SearchSource::Meeting, SearchSource::Dictation] {
            let json = serde_json::to_string(&source).unwrap();
            assert_eq!(json, format!("\"{}\"", source.as_str()));
            assert_eq!(SearchSource::parse(source.as_str()), Some(source));
        }
    }

    /// AC3: the column encoding is what every past version of the app wrote.
    /// Renaming a variant must not silently reindex the user's history.
    #[test]
    fn search_source_strings_are_the_on_disk_encoding() {
        assert_eq!(SearchSource::Meeting.as_str(), "meeting");
        assert_eq!(SearchSource::Dictation.as_str(), "dictation");
    }

    #[test]
    fn indexed_rows_carry_the_legacy_source_type_text() {
        use crate::lock_ext::MutexExt;

        let (db, _dir) = test_db();
        db.save_meeting(&sample_meeting("m1")).unwrap();
        db.add_dictation_entry("d1", "Important notes", "2024-01-01T00:00:00Z")
            .unwrap();

        let conn = db.conn.acquire().unwrap();
        let mut stmt = conn
            .prepare("SELECT source_type, source_id FROM text_search ORDER BY source_id")
            .unwrap();
        let rows: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("dictation".to_string(), "d1".to_string()),
                ("meeting".to_string(), "m1".to_string()),
            ]
        );
    }

    #[test]
    fn search_finds_meeting_text() {
        let (db, _dir) = test_db();
        db.save_meeting(&sample_meeting("m1")).unwrap();

        let results = db.search_text("Hello", 20).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].source_type, SearchSource::Meeting);
        assert_eq!(results[0].source_id, "m1");
        assert!(results[0].snippet.contains("<mark>"));
    }

    #[test]
    fn search_finds_dictation_text() {
        let (db, _dir) = test_db();
        db.add_dictation_entry("d1", "Important meeting notes", "2024-01-01T00:00:00Z")
            .unwrap();

        let results = db.search_text("Important", 20).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].source_type, SearchSource::Dictation);
    }

    #[test]
    fn search_empty_query_returns_empty() {
        let (db, _dir) = test_db();
        let results = db.search_text("", 20).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn search_no_match_returns_empty() {
        let (db, _dir) = test_db();
        db.save_meeting(&sample_meeting("m1")).unwrap();
        let results = db.search_text("nonexistent_xyz", 20).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn search_respects_limit() {
        let (db, _dir) = test_db();
        for i in 0..5 {
            db.add_dictation_entry(
                &format!("d{i}"),
                &format!("Hello world entry {i}"),
                &format!("2024-01-01T00:{i:02}:00Z"),
            )
            .unwrap();
        }

        let results = db.search_text("Hello", 3).unwrap();
        assert_eq!(results.len(), 3);
    }

    #[test]
    fn search_prefers_edited_transcript_over_segments() {
        let (db, _dir) = test_db();
        db.save_meeting(&sample_meeting("m1")).unwrap();
        db.save_edited_transcript("m1", Some("Kubernetes cluster"))
            .unwrap();

        assert_eq!(db.search_text("Kubernetes", 20).unwrap().len(), 1);
        assert!(
            db.search_text("Hello", 20).unwrap().is_empty(),
            "ASR text must leave FTS after an edit"
        );

        let mut again = sample_meeting("m1");
        again.edited_transcript = Some("Kubernetes cluster".into());
        db.save_meeting(&again).unwrap();
        assert_eq!(
            db.search_text("Kubernetes", 20).unwrap().len(),
            1,
            "save_meeting must keep the edited transcript in FTS"
        );
        assert!(db.search_text("Hello", 20).unwrap().is_empty());

        db.save_edited_transcript("m1", None).unwrap();
        assert_eq!(db.search_text("Hello", 20).unwrap().len(), 1);
        assert!(db.search_text("Kubernetes", 20).unwrap().is_empty());
    }
}
