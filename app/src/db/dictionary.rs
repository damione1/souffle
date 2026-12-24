use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};

use crate::filter::{DictionaryEntry, UnreviewedAlias, pronunciation_aliases};
use crate::lock_ext::MutexExt;

use super::Database;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictionaryCorrectionSource<'a> {
    /// Made in the field this dictation was pasted into.
    PostPaste {
        dictation_id: &'a str,
    },
    LiveMeeting,
}

/// How [`DictionaryCorrectionSource::PostPaste`] is stored.
const POST_PASTE: i64 = 0;

impl DictionaryCorrectionSource<'_> {
    fn database_value(self) -> i64 {
        match self {
            Self::PostPaste { .. } => POST_PASTE,
            Self::LiveMeeting => 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictionarySuggestion {
    pub id: i64,
    pub misspelling: String,
    pub term: String,
}

/// Dictations in which the same correction has to be made before Automatic
/// turns it into a rule: made once, it may be a rewording.
const DICTATIONS_TO_LEARN: i64 = 2;

/// What automatic learning added to the dictionary, for the user to undo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LearnedAlias {
    pub term: String,
    pub(crate) misspelling: String,
    pub(crate) entry_id: i64,
    pub(crate) addition: Addition,
}

impl LearnedAlias {
    /// Once the alias that created an entry is undone, the entry only stays for
    /// those learned after it: undoing the last of them has to remove it.
    pub(crate) fn take_over_from(&mut self, undone: &Self) {
        if undone.addition == Addition::Entry && undone.entry_id == self.entry_id {
            self.addition = Addition::Entry;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Addition {
    /// The term was not in the dictionary, or only was for what the user has
    /// undone since.
    Entry,
    /// The term was there and only got one more alias.
    Alias,
}

fn normalized(value: &str) -> String {
    value.trim().to_lowercase()
}

#[derive(Clone, Copy)]
enum SuggestionState {
    Pending,
    Dismissed,
}

impl SuggestionState {
    fn database_value(self) -> i64 {
        match self {
            Self::Pending => 0,
            Self::Dismissed => 1,
        }
    }
}

/// The canonical learning upsert, shared by automatic learning and acceptance.
/// Its caller holds a transaction, so alias merges cannot lose concurrent edits.
/// `None` when the term already has the alias, else the entry it is in now.
fn upsert_alias(
    conn: &Connection,
    term: &str,
    misspelling: &str,
) -> Result<Option<(i64, Addition)>, String> {
    let entry = find_term(conn, term)?;
    if let Some((id, existing_term, pronunciation)) = entry {
        if pronunciation_aliases(&existing_term, pronunciation.as_deref())
            .iter()
            .any(|alias| normalized(alias) == normalized(misspelling))
        {
            return Ok(None);
        }
        let aliases = match pronunciation
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => format!("{raw}, {misspelling}"),
            None => misspelling.to_string(),
        };
        conn.execute(
            "UPDATE dictionary SET phonetic_code = ?1 WHERE id = ?2",
            params![aliases, id],
        )
        .map_err(|e| format!("Merge dictionary alias: {e}"))?;
        Ok(Some((id, Addition::Alias)))
    } else {
        conn.execute(
            "INSERT INTO dictionary (term, phonetic_code, created_at) VALUES (?1, ?2, ?3)",
            params![
                term.trim(),
                misspelling.trim(),
                chrono::Utc::now().to_rfc3339()
            ],
        )
        .map_err(|e| format!("Insert learned dictionary entry: {e}"))?;
        Ok(Some((conn.last_insert_rowid(), Addition::Entry)))
    }
}

/// Whether there is nothing to learn from the pair: the dictionary has it, or
/// it wrote the "misheard" word itself, which is one of its terms.
fn is_known(conn: &Connection, misspelling: &str, term: &str) -> Result<bool, String> {
    if find_term(conn, misspelling)?.is_some() {
        return Ok(true);
    }
    Ok(
        find_term(conn, term)?.is_some_and(|(_, existing_term, pronunciation)| {
            pronunciation_aliases(&existing_term, pronunciation.as_deref())
                .iter()
                .any(|alias| normalized(alias) == normalized(misspelling))
        }),
    )
}

type LearnedTerm = (i64, String, Option<String>);

fn find_term(conn: &Connection, term: &str) -> Result<Option<LearnedTerm>, String> {
    let mut stmt = conn
        .prepare("SELECT id, term, phonetic_code FROM dictionary")
        .map_err(|e| format!("Find dictionary term: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|e| format!("Query dictionary term: {e}"))?;
    for row in rows {
        let entry = row.map_err(|e| format!("Read dictionary term: {e}"))?;
        if normalized(&entry.1) == normalized(term) {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}

fn unreviewed_aliases(conn: &Connection) -> Result<HashMap<i64, Vec<UnreviewedAlias>>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT entry_id, alias, reminder_dismissed FROM dictionary_unreviewed ORDER BY rowid",
        )
        .map_err(|e| format!("Prepare aliases to review: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                UnreviewedAlias {
                    alias: row.get(1)?,
                    reminder_dismissed: row.get(2)?,
                },
            ))
        })
        .map_err(|e| format!("Query aliases to review: {e}"))?;
    let mut by_entry: HashMap<i64, Vec<UnreviewedAlias>> = HashMap::new();
    for row in rows {
        let (entry_id, alias) = row.map_err(|e| format!("Read alias to review: {e}"))?;
        by_entry.entry(entry_id).or_default().push(alias);
    }
    Ok(by_entry)
}

fn mark_reviewed(conn: &Connection, entry_id: i64) -> Result<(), String> {
    conn.execute(
        "DELETE FROM dictionary_unreviewed WHERE entry_id = ?1",
        params![entry_id],
    )
    .map_err(|e| format!("Mark dictionary entry as reviewed: {e}"))?;
    Ok(())
}

fn mark_alias_reviewed(conn: &Connection, term: &str, alias: &str) -> Result<(), String> {
    let Some((entry_id, _, _)) = find_term(conn, term)? else {
        return Ok(());
    };
    let waiting = unreviewed_aliases(conn)?.remove(&entry_id);
    for waiting in waiting.into_iter().flatten() {
        if normalized(&waiting.alias) == normalized(alias) {
            conn.execute(
                "DELETE FROM dictionary_unreviewed WHERE entry_id = ?1 AND alias = ?2",
                params![entry_id, waiting.alias],
            )
            .map_err(|e| format!("Mark dictionary alias as reviewed: {e}"))?;
        }
    }
    Ok(())
}

impl Database {
    /// Counts a correction made in `dictation_id` and adds it to the
    /// dictionary once enough dictations had it. `None` when nothing was
    /// added: too early, already known, or refused by the user before.
    pub fn observe_correction(
        &self,
        misspelling: &str,
        term: &str,
        dictation_id: &str,
    ) -> Result<Option<LearnedAlias>, String> {
        let mut conn = self.conn.acquire()?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Begin correction count: {e}"))?;
        let keys = (normalized(misspelling), normalized(term));
        let refused: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM dictionary_suggestions WHERE misspelling_key = ?1 AND term_key = ?2 AND state = ?3)",
                params![keys.0, keys.1, SuggestionState::Dismissed.database_value()],
                |row| row.get(0),
            )
            .map_err(|e| format!("Read refused correction: {e}"))?;
        if refused || is_known(&tx, misspelling, term)? {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO dictionary_observations (misspelling_key, term_key, dictation_id) VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
            params![keys.0, keys.1, dictation_id],
        )
        .map_err(|e| format!("Count correction: {e}"))?;
        let dictations: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM dictionary_observations WHERE misspelling_key = ?1 AND term_key = ?2",
                params![keys.0, keys.1],
                |row| row.get(0),
            )
            .map_err(|e| format!("Read correction count: {e}"))?;
        let mut learned = None;
        if dictations >= DICTATIONS_TO_LEARN {
            learned =
                upsert_alias(&tx, term, misspelling)?.map(|(entry_id, addition)| LearnedAlias {
                    term: term.trim().to_string(),
                    misspelling: misspelling.trim().to_string(),
                    entry_id,
                    addition,
                });
            if let Some(learned) = &learned {
                tx.execute(
                    "INSERT INTO dictionary_unreviewed (entry_id, alias) VALUES (?1, ?2) ON CONFLICT(entry_id, alias) DO UPDATE SET reminder_dismissed = 0",
                    params![learned.entry_id, learned.misspelling],
                )
                .map_err(|e| format!("Mark learned correction for review: {e}"))?;
            }
            for table in ["dictionary_observations", "dictionary_suggestions"] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE misspelling_key = ?1 AND term_key = ?2"),
                    params![keys.0, keys.1],
                )
                .map_err(|e| format!("Clear learned correction: {e}"))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("Commit correction count: {e}"))?;
        Ok(learned)
    }

    /// Takes back exactly what [`Self::observe_correction`] added, and keeps
    /// the refusal so the pair is never learned or suggested again.
    pub fn undo_learned_alias(&self, learned: &LearnedAlias) -> Result<(), String> {
        let mut conn = self.conn.acquire()?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Begin undo of a learned alias: {e}"))?;
        let entry: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT term, phonetic_code FROM dictionary WHERE id = ?1",
                params![learned.entry_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| format!("Read learned entry: {e}"))?;
        if let Some((term, pronunciation)) = entry {
            tx.execute(
                "DELETE FROM dictionary_unreviewed WHERE entry_id = ?1 AND alias = ?2",
                params![learned.entry_id, learned.misspelling],
            )
            .map_err(|e| format!("Clear review of an undone alias: {e}"))?;
            let mut aliases = pronunciation_aliases(&term, pronunciation.as_deref());
            aliases.retain(|alias| normalized(alias) != normalized(&learned.misspelling));
            // A learned entry left without an alias would still correct what
            // sounds like it.
            if learned.addition == Addition::Entry && aliases.is_empty() {
                tx.execute(
                    "DELETE FROM dictionary WHERE id = ?1",
                    params![learned.entry_id],
                )
            } else {
                let aliases = (!aliases.is_empty()).then(|| aliases.join(", "));
                tx.execute(
                    "UPDATE dictionary SET phonetic_code = ?1 WHERE id = ?2",
                    params![aliases, learned.entry_id],
                )
            }
            .map_err(|e| format!("Undo learned alias: {e}"))?;
        }
        tx.execute(
            "INSERT INTO dictionary_suggestions (misspelling, term, misspelling_key, term_key, source, state) VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(misspelling_key, term_key) DO UPDATE SET state = excluded.state",
            params![
                learned.misspelling,
                learned.term,
                normalized(&learned.misspelling),
                normalized(&learned.term),
                POST_PASTE,
                SuggestionState::Dismissed.database_value()
            ],
        )
        .map_err(|e| format!("Remember refused correction: {e}"))?;
        tx.commit()
            .map_err(|e| format!("Commit undo of a learned alias: {e}"))
    }

    /// Saves what the user typed for a term in a transcript word's popover:
    /// each alias joins the ones the term already has, and a term the
    /// dictionary does not hold yet is added, with or without an alias. An
    /// alias the app had already learned counts as reviewed.
    pub fn save_dictionary_alias(&self, term: &str, aliases: Option<&str>) -> Result<(), String> {
        let mut conn = self.conn.acquire()?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Begin alias save: {e}"))?;
        let aliases = pronunciation_aliases(term, aliases);
        if aliases.is_empty() && find_term(&tx, term)?.is_none() {
            tx.execute(
                "INSERT INTO dictionary (term, created_at) VALUES (?1, ?2)",
                params![term.trim(), chrono::Utc::now().to_rfc3339()],
            )
            .map_err(|e| format!("Insert dictionary entry: {e}"))?;
        }
        for alias in &aliases {
            if upsert_alias(&tx, term, alias)?.is_none() {
                mark_alias_reviewed(&tx, term, alias)?;
            }
        }
        tx.commit().map_err(|e| format!("Commit alias save: {e}"))
    }

    pub fn suggest_dictionary_alias(
        &self,
        misspelling: &str,
        term: &str,
        source: DictionaryCorrectionSource<'_>,
    ) -> Result<bool, String> {
        let conn = self.conn.acquire()?;
        if is_known(&conn, misspelling, term)? {
            return Ok(false);
        }
        let inserted = conn.execute(
            "INSERT INTO dictionary_suggestions (misspelling, term, misspelling_key, term_key, source) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(misspelling_key, term_key) DO NOTHING",
            params![misspelling.trim(), term.trim(), normalized(misspelling), normalized(term), source.database_value()])
            .map_err(|e| format!("Insert dictionary suggestion: {e}"))?;
        Ok(inserted != 0)
    }

    pub fn list_dictionary_suggestions(&self) -> Result<Vec<DictionarySuggestion>, String> {
        let conn = self.conn.acquire()?;
        let mut stmt = conn.prepare("SELECT id, misspelling, term FROM dictionary_suggestions WHERE state = ?1 ORDER BY id")
            .map_err(|e| format!("List dictionary suggestions: {e}"))?;
        stmt.query_map(params![SuggestionState::Pending.database_value()], |row| {
            Ok(DictionarySuggestion {
                id: row.get(0)?,
                misspelling: row.get(1)?,
                term: row.get(2)?,
            })
        })
        .map_err(|e| format!("Query dictionary suggestions: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Read dictionary suggestions: {e}"))
    }

    /// Idempotent: retrying a dismissal, or dismissing a row already accepted
    /// and removed by another request, succeeds without creating a new row.
    pub fn dismiss_dictionary_suggestion(&self, id: i64) -> Result<(), String> {
        let conn = self.conn.acquire()?;
        conn.execute(
            "UPDATE dictionary_suggestions SET state = ?1 WHERE id = ?2",
            params![SuggestionState::Dismissed.database_value(), id],
        )
        .map_err(|e| format!("Dismiss dictionary suggestion: {e}"))?;
        Ok(())
    }

    pub fn accept_dictionary_suggestion(&self, id: i64) -> Result<bool, String> {
        let mut conn = self.conn.acquire()?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Begin suggestion acceptance: {e}"))?;
        let pair: Option<(String, String)> = tx
            .query_row(
                "SELECT misspelling, term FROM dictionary_suggestions WHERE id = ?1 AND state = ?2",
                params![id, SuggestionState::Pending.database_value()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| format!("Read suggestion for acceptance: {e}"))?;
        let changed = match pair {
            Some((misspelling, term)) => {
                let changed = upsert_alias(&tx, &term, &misspelling)?.is_some();
                tx.execute(
                    "DELETE FROM dictionary_suggestions WHERE id = ?1",
                    params![id],
                )
                .map_err(|e| format!("Remove accepted suggestion: {e}"))?;
                changed
            }
            None => false,
        };
        tx.commit()
            .map_err(|e| format!("Commit suggestion acceptance: {e}"))?;
        Ok(changed)
    }

    pub fn list_dictionary_entries(&self) -> Result<Vec<DictionaryEntry>, String> {
        let conn = self.conn.acquire()?;
        let mut unreviewed = unreviewed_aliases(&conn)?;
        let mut stmt = conn
            .prepare("SELECT id, term, phonetic_code, category, created_at FROM dictionary ORDER BY term COLLATE NOCASE")
            .map_err(|e| format!("Prepare list dictionary: {e}"))?;
        let entries = stmt
            .query_map([], |row| {
                let id = row.get(0)?;
                Ok(DictionaryEntry {
                    id,
                    term: row.get(1)?,
                    pronunciation: row.get(2)?,
                    category: row.get(3)?,
                    created_at: row.get(4)?,
                    to_review: unreviewed.remove(&id).unwrap_or_default(),
                })
            })
            .map_err(|e| format!("Query dictionary: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Collect dictionary: {e}"))?;
        Ok(entries)
    }

    /// The `phonetic_code` column stores the user's pronunciation spelling
    /// (e.g. "vésix" for "V6") since schema v9; the Soundex code is derived
    /// at filter-build time, never persisted.
    pub fn add_dictionary_entry(
        &self,
        term: &str,
        pronunciation: Option<&str>,
        category: Option<&str>,
    ) -> Result<DictionaryEntry, String> {
        let conn = self.conn.acquire()?;
        let now = chrono::Utc::now().to_rfc3339();
        let pronunciation = pronunciation.map(str::trim).filter(|p| !p.is_empty());

        conn.execute(
            "INSERT INTO dictionary (term, phonetic_code, category, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![term, pronunciation, category, now],
        )
        .map_err(|e| format!("Insert dictionary entry: {e}"))?;

        let id = conn.last_insert_rowid();
        Ok(DictionaryEntry {
            id,
            term: term.to_string(),
            pronunciation: pronunciation.map(String::from),
            category: category.map(String::from),
            created_at: now,
            to_review: Vec::new(),
        })
    }

    /// Saving an entry also reviews it: the user has read and kept its aliases.
    pub fn update_dictionary_entry(
        &self,
        id: i64,
        term: &str,
        pronunciation: Option<&str>,
        category: Option<&str>,
    ) -> Result<(), String> {
        let mut conn = self.conn.acquire()?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Begin dictionary entry update: {e}"))?;
        let pronunciation = pronunciation.map(str::trim).filter(|p| !p.is_empty());

        let updated = tx
            .execute(
                "UPDATE dictionary SET term = ?1, phonetic_code = ?2, category = ?3 WHERE id = ?4",
                params![term, pronunciation, category, id],
            )
            .map_err(|e| format!("Update dictionary entry: {e}"))?;

        if updated == 0 {
            return Err(format!("Dictionary entry {id} not found"));
        }
        mark_reviewed(&tx, id)?;
        tx.commit()
            .map_err(|e| format!("Commit dictionary entry update: {e}"))
    }

    /// Idempotent: an entry already reviewed, or deleted since, is left as is.
    pub fn validate_dictionary_entry(&self, id: i64) -> Result<(), String> {
        let conn = self.conn.acquire()?;
        mark_reviewed(&conn, id)
    }

    /// Closes the home reminder for the aliases waiting now. One learned later
    /// brings it back.
    pub fn dismiss_dictionary_reminder(&self) -> Result<(), String> {
        let conn = self.conn.acquire()?;
        conn.execute(
            "UPDATE dictionary_unreviewed SET reminder_dismissed = 1",
            [],
        )
        .map_err(|e| format!("Dismiss dictionary reminder: {e}"))?;
        Ok(())
    }

    pub fn delete_dictionary_entry(&self, id: i64) -> Result<(), String> {
        let conn = self.conn.acquire()?;
        let deleted = conn
            .execute("DELETE FROM dictionary WHERE id = ?1", params![id])
            .map_err(|e| format!("Delete dictionary entry: {e}"))?;

        if deleted == 0 {
            return Err(format!("Dictionary entry {id} not found"));
        }
        Ok(())
    }

    pub fn clear_dictionary(&self) -> Result<(), String> {
        let conn = self.conn.acquire()?;
        conn.execute("DELETE FROM dictionary", [])
            .map_err(|e| format!("Clear dictionary: {e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::fixtures::test_db;

    const POST_PASTED: DictionaryCorrectionSource<'static> =
        DictionaryCorrectionSource::PostPaste {
            dictation_id: "dictation",
        };

    #[test]
    fn saving_an_alias_for_a_known_term_adds_it_to_the_ones_it_has() {
        let (db, _dir) = test_db();
        let existing = db
            .add_dictionary_entry("Ollama", Some("Olama"), Some("tech"))
            .unwrap();
        db.save_dictionary_alias("ollama", Some("Oh lama")).unwrap();
        db.save_dictionary_alias("Ollama", Some("olama, Ollama, au lama"))
            .unwrap();
        db.save_dictionary_alias("Ollama", None).unwrap();
        let entries = db.list_dictionary_entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, existing.id);
        assert_eq!(entries[0].term, "Ollama");
        assert_eq!(entries[0].category.as_deref(), Some("tech"));
        assert_eq!(
            entries[0].pronunciation.as_deref(),
            Some("Olama, Oh lama, au lama")
        );
    }

    #[test]
    fn saving_an_unknown_term_adds_it_with_or_without_an_alias() {
        let (db, _dir) = test_db();
        db.save_dictionary_alias("Kyutai", Some("  ")).unwrap();
        db.save_dictionary_alias("Parakeet", Some("para kit"))
            .unwrap();
        let entries = db.list_dictionary_entries().unwrap();
        let saved: Vec<(&str, Option<&str>)> = entries
            .iter()
            .map(|entry| (entry.term.as_str(), entry.pronunciation.as_deref()))
            .collect();
        assert_eq!(saved, [("Kyutai", None), ("Parakeet", Some("para kit"))]);
    }

    #[test]
    fn acceptance_merges_only_missing_alias_and_preserves_known_term_metadata() {
        let (db, _dir) = test_db();
        let existing = db
            .add_dictionary_entry("Kubernetes", Some("kubes"), Some("tech"))
            .unwrap();
        db.suggest_dictionary_alias("Kubernetis", "KUBERNETES", POST_PASTED)
            .unwrap();
        let id = db.list_dictionary_suggestions().unwrap()[0].id;
        assert!(db.accept_dictionary_suggestion(id).unwrap());
        assert!(!db.accept_dictionary_suggestion(id).unwrap());
        assert!(
            !db.suggest_dictionary_alias(
                "KUBERNETIS",
                "kubernetes",
                DictionaryCorrectionSource::LiveMeeting
            )
            .unwrap()
        );
        let entries = db.list_dictionary_entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, existing.id);
        assert_eq!(entries[0].term, existing.term);
        assert_eq!(entries[0].category, existing.category);
        assert_eq!(entries[0].created_at, existing.created_at);
        assert_eq!(
            entries[0].pronunciation.as_deref(),
            Some("kubes, Kubernetis")
        );
    }

    #[test]
    fn concurrent_acceptances_are_idempotent_and_merge_aliases_without_loss() {
        let (db, _dir) = test_db();
        let db = std::sync::Arc::new(db);
        for misspelling in ["Kubernetis", "Kubernates"] {
            db.suggest_dictionary_alias(misspelling, "Kubernetes", POST_PASTED)
                .unwrap();
        }
        let pending = db.list_dictionary_suggestions().unwrap();
        let workers = (0..8)
            .map(|index| {
                let db = db.clone();
                let id = pending[index % 2].id;
                std::thread::spawn(move || db.accept_dictionary_suggestion(id).unwrap())
            })
            .collect::<Vec<_>>();
        assert_eq!(
            workers
                .into_iter()
                .map(|worker| u32::from(worker.join().unwrap()))
                .sum::<u32>(),
            2
        );
        let entries = db.list_dictionary_entries().unwrap();
        assert_eq!(entries.len(), 1);
        let aliases = pronunciation_aliases(&entries[0].term, entries[0].pronunciation.as_deref());
        assert_eq!(aliases.len(), 2);
        assert!(aliases.contains(&"Kubernetis".to_string()));
        assert!(aliases.contains(&"Kubernates".to_string()));
        assert!(db.list_dictionary_suggestions().unwrap().is_empty());
    }

    #[test]
    fn failed_acceptance_keeps_pending_pair_and_rolls_back_dictionary_write() {
        let (db, _dir) = test_db();
        db.suggest_dictionary_alias("Kubernetis", "Kubernetes", POST_PASTED)
            .unwrap();
        let pending = db.list_dictionary_suggestions().unwrap();
        db.conn.acquire().unwrap().execute_batch("CREATE TRIGGER fail_accept BEFORE DELETE ON dictionary_suggestions BEGIN SELECT RAISE(ABORT, 'injected failure'); END;").unwrap();
        assert!(db.accept_dictionary_suggestion(pending[0].id).is_err());
        assert_eq!(db.list_dictionary_suggestions().unwrap(), pending);
        assert!(db.list_dictionary_entries().unwrap().is_empty());
    }

    fn corrected(db: &Database, dictated: &str) -> String {
        crate::filter::correct_dictation(db.list_dictionary_entries().unwrap(), dictated)
    }

    #[test]
    fn a_correction_becomes_a_rule_in_its_second_dictation_and_not_before() {
        let (db, dir) = test_db();
        let observe =
            |db: &Database, id: &str| db.observe_correction("Kubernetis", "Kubernetes", id);
        assert_eq!(observe(&db, "first").unwrap(), None);
        assert_eq!(observe(&db, "first").unwrap(), None, "same dictation");
        assert_eq!(corrected(&db, "sur Kubernetis"), "sur Kubernetis");
        drop(db);

        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let learned = db
            .observe_correction("KUBERNETIS", "Kubernetes", "second")
            .unwrap()
            .expect("two dictations had it");
        assert_eq!(learned.term, "Kubernetes");
        assert_eq!(corrected(&db, "sur Kubernetis"), "sur Kubernetes");
        assert_eq!(observe(&db, "third").unwrap(), None, "already known");
        assert_eq!(db.list_dictionary_entries().unwrap().len(), 1);
    }

    #[test]
    fn an_undone_rule_stops_applying_and_is_never_learned_or_suggested_again() {
        let (db, _dir) = test_db();
        let observe = |id: &str| db.observe_correction("Kubernetis", "Kubernetes", id);
        observe("first").unwrap();
        let learned = observe("second").unwrap().unwrap();
        db.undo_learned_alias(&learned).unwrap();
        db.undo_learned_alias(&learned).unwrap();
        assert_eq!(corrected(&db, "sur Kubernetis"), "sur Kubernetis");
        for id in ["third", "fourth", "fifth"] {
            assert_eq!(observe(id).unwrap(), None);
        }
        assert!(
            !db.suggest_dictionary_alias("Kubernetis", "Kubernetes", POST_PASTED)
                .unwrap()
        );
        assert!(db.list_dictionary_entries().unwrap().is_empty());
        assert!(db.list_dictionary_suggestions().unwrap().is_empty());
    }

    #[test]
    fn undoing_an_alias_gives_an_existing_entry_back_as_it_was() {
        let (db, _dir) = test_db();
        db.add_dictionary_entry("Kubernetes", Some("kubes"), Some("tech"))
            .unwrap();
        db.suggest_dictionary_alias("Cubernetis", "kubernetes", POST_PASTED)
            .unwrap();
        db.observe_correction("Cubernetis", "kubernetes", "first")
            .unwrap();
        let learned = db
            .observe_correction("Cubernetis", "kubernetes", "second")
            .unwrap()
            .unwrap();
        assert!(db.list_dictionary_suggestions().unwrap().is_empty());
        let pronunciation = || {
            db.list_dictionary_entries().unwrap()[0]
                .pronunciation
                .clone()
        };
        assert_eq!(pronunciation().as_deref(), Some("kubes, Cubernetis"));
        db.undo_learned_alias(&learned).unwrap();
        assert_eq!(pronunciation().as_deref(), Some("kubes"));
    }

    #[test]
    fn a_term_of_the_dictionary_never_becomes_the_alias_of_another() {
        let (db, _dir) = test_db();
        db.add_dictionary_entry("Kubernetis", None, None).unwrap();
        for id in ["first", "second", "third"] {
            assert_eq!(
                db.observe_correction("Kubernetis", "Kubernetes", id)
                    .unwrap(),
                None
            );
        }
        assert_eq!(db.list_dictionary_entries().unwrap().len(), 1);
    }

    #[test]
    fn v17_migration_preserves_settings_dictionary_and_sidecar_compatibility() {
        let (db, dir) = test_db();
        let existing = db
            .add_dictionary_entry("Kubernetes", Some("kubes"), Some("tech"))
            .unwrap();
        db.set_setting("unrelated", "preserved").unwrap();
        // This fixture downgrades a freshly-created current schema. Remove
        // newer columns too, so it represents an actual v16 database.
        {
            use souffle_schema::sql::{
                column::*,
                table::{DICTATION_ENTRIES, MEETINGS},
            };
            let conn = db.conn.acquire().unwrap();
            for column in [
                COMPACT_TRANSCRIPT,
                COMPACT_MODEL,
                COMPACT_RATE,
                COMPACT_GENERATED_AT,
                COMPACT_IS_STALE,
                COMPACT_SOURCE_SHA256,
                COMPACT_GENERATION_TOKEN,
            ] {
                conn.execute(&format!("ALTER TABLE {MEETINGS} DROP COLUMN {column}"), [])
                    .unwrap();
            }
            for column in [
                RAW_TEXT,
                POLISH_OUTCOME,
                POLISH_REASON,
                POLISH_STYLE,
                POLISH_PROVIDER,
                POLISH_DURATION_MS,
            ] {
                conn.execute(
                    &format!("ALTER TABLE {DICTATION_ENTRIES} DROP COLUMN {column}"),
                    [],
                )
                .unwrap();
            }
            conn.execute("ALTER TABLE snippets DROP COLUMN placement", [])
                .unwrap();
        }
        db.conn
            .acquire()
            .unwrap()
            .execute_batch(
                "DROP TABLE dictionary_unreviewed; DROP TABLE dictionary_suggestions; UPDATE schema_version SET version = 16;",
            )
            .unwrap();
        drop(db);
        let path = dir.path().join("test.db");
        let db = Database::open(&path).unwrap();
        let entries = db.list_dictionary_entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].term, existing.term);
        assert_eq!(entries[0].pronunciation, existing.pronunciation);
        assert_eq!(entries[0].category, existing.category);
        assert_eq!(entries[0].created_at, existing.created_at);
        assert!(entries[0].to_review.is_empty());
        assert_eq!(
            db.get_setting("unrelated").unwrap().as_deref(),
            Some("preserved")
        );
        assert!(db.list_dictionary_suggestions().unwrap().is_empty());
        let sidecar = souffle_mcp::db::McpDb::open(&path).unwrap();
        assert_eq!(
            sidecar.schema_version().unwrap(),
            souffle_schema::SCHEMA_VERSION
        );
    }

    #[test]
    fn v21_migration_counts_corrections_and_keeps_the_dictionary() {
        let (db, dir) = test_db();
        db.add_dictionary_entry("Ollama", Some("olama"), Some("tech"))
            .unwrap();
        db.suggest_dictionary_alias("Kubernetis", "Kubernetes", POST_PASTED)
            .unwrap();
        let entries = |db: &Database| format!("{:?}", db.list_dictionary_entries().unwrap());
        let before = (entries(&db), db.list_dictionary_suggestions().unwrap());
        db.conn
            .acquire()
            .unwrap()
            .execute_batch(
                "DROP TABLE dictionary_unreviewed; DROP TABLE dictionary_observations; UPDATE schema_version SET version = 20;",
            )
            .unwrap();
        drop(db);

        let path = dir.path().join("test.db");
        let db = Database::open(&path).unwrap();
        assert_eq!(
            (entries(&db), db.list_dictionary_suggestions().unwrap()),
            before
        );
        assert_eq!(
            db.observe_correction("Damian", "Damien", "first").unwrap(),
            None
        );
        assert!(
            db.observe_correction("Damian", "Damien", "second")
                .unwrap()
                .is_some()
        );
        assert_eq!(
            souffle_mcp::db::McpDb::open(&path)
                .unwrap()
                .schema_version()
                .unwrap(),
            souffle_schema::SCHEMA_VERSION
        );
    }

    /// The dictionary as a v21 app left it, with a word it learned by itself.
    fn v21_database() -> (std::path::PathBuf, tempfile::TempDir) {
        let (db, dir) = test_db();
        learn(&db, "Kubernetis", "Kubernetes");
        db.conn
            .acquire()
            .unwrap()
            .execute_batch(
                "DROP TABLE dictionary_unreviewed; UPDATE schema_version SET version = 21;",
            )
            .unwrap();
        let path = dir.path().join("test.db");
        (path, dir)
    }

    /// SOU-363 AC9: nothing says where the words already there come from.
    #[test]
    fn v22_migration_counts_the_words_already_there_as_reviewed() {
        let (path, _dir) = v21_database();
        let db = Database::open(&path).unwrap();
        let entries = db.list_dictionary_entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].pronunciation.as_deref(), Some("Kubernetis"));
        assert!(entries[0].to_review.is_empty());
        learn(&db, "Olama", "Ollama");
        assert_eq!(to_review(&db), [("Ollama".into(), vec!["Olama".into()])]);
        assert_eq!(
            souffle_mcp::db::McpDb::open(&path)
                .unwrap()
                .schema_version()
                .unwrap(),
            souffle_schema::SCHEMA_VERSION
        );
    }

    #[test]
    fn a_failed_v22_migration_leaves_a_v21_database() {
        let (path, _dir) = v21_database();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TRIGGER refuse BEFORE UPDATE ON schema_version BEGIN SELECT RAISE(ABORT, 'refused by the test'); END;").unwrap();
        assert!(Database::open(&path).is_err());
        let (tables, version): (i64, i64) = conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM sqlite_master WHERE name = 'dictionary_unreviewed'), (SELECT version FROM schema_version)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((tables, version), (0, 21));
        conn.execute_batch("DROP TRIGGER refuse;").unwrap();
        assert!(Database::open(&path).is_ok());
    }

    /// Makes the correction in two dictations, which teaches it.
    fn learn(db: &Database, misspelling: &str, term: &str) -> LearnedAlias {
        db.observe_correction(misspelling, term, "first").unwrap();
        db.observe_correction(misspelling, term, "second")
            .unwrap()
            .expect("learned after two dictations")
    }

    /// Each word to review, with the aliases to check.
    fn to_review(db: &Database) -> Vec<(String, Vec<String>)> {
        let entries = db.list_dictionary_entries().unwrap().into_iter();
        entries
            .filter(|entry| !entry.to_review.is_empty())
            .map(|entry| {
                let aliases = entry.to_review.into_iter().map(|review| review.alias);
                (entry.term, aliases.collect())
            })
            .collect()
    }

    #[test]
    fn a_learned_word_is_to_review_until_it_is_validated() {
        let (db, _dir) = test_db();
        let learned = learn(&db, "Kubernetis", "Kubernetes");
        assert_eq!(
            to_review(&db),
            [("Kubernetes".into(), vec!["Kubernetis".into()])]
        );
        db.validate_dictionary_entry(learned.entry_id).unwrap();
        db.validate_dictionary_entry(learned.entry_id).unwrap();
        assert!(to_review(&db).is_empty());
        let entries = db.list_dictionary_entries().unwrap();
        assert_eq!(entries[0].pronunciation.as_deref(), Some("Kubernetis"));
    }

    #[test]
    fn a_word_added_or_accepted_by_hand_is_not_to_review() {
        let (db, _dir) = test_db();
        db.add_dictionary_entry("Ollama", Some("Olama"), None)
            .unwrap();
        db.save_dictionary_alias("Parakeet", Some("para kit"))
            .unwrap();
        db.suggest_dictionary_alias("Kubernetis", "Kubernetes", POST_PASTED)
            .unwrap();
        let pending = db.list_dictionary_suggestions().unwrap();
        assert!(db.accept_dictionary_suggestion(pending[0].id).unwrap());
        assert_eq!(db.list_dictionary_entries().unwrap().len(), 3);
        assert!(to_review(&db).is_empty());
    }

    /// SOU-363 AC3: the user typed the same alias in a transcript word's
    /// popover, which answers for this alias and no other.
    #[test]
    fn a_learned_alias_typed_by_hand_is_no_longer_to_review() {
        let (db, _dir) = test_db();
        learn(&db, "Kubernetis", "Kubernetes");
        learn(&db, "Kubernates", "Kubernetes");
        db.save_dictionary_alias("Kubernetes", None).unwrap();
        assert_eq!(to_review(&db)[0].1, ["Kubernetis", "Kubernates"]);
        db.save_dictionary_alias("kubernetes", Some("kubernetis"))
            .unwrap();
        assert_eq!(
            to_review(&db),
            [("Kubernetes".into(), vec!["Kubernates".into()])]
        );
        let entries = db.list_dictionary_entries().unwrap();
        assert_eq!(
            entries[0].pronunciation.as_deref(),
            Some("Kubernetis, Kubernates")
        );
    }

    #[test]
    fn saving_an_edited_word_validates_it_and_a_refused_save_does_not() {
        let (db, _dir) = test_db();
        db.add_dictionary_entry("Ollama", None, None).unwrap();
        let learned = learn(&db, "Kubernetis", "Kubernetes");
        let save = |term| db.update_dictionary_entry(learned.entry_id, term, None, None);
        assert!(save("Ollama").is_err());
        assert_eq!(to_review(&db).len(), 1);
        save("Kubernetes").unwrap();
        assert!(to_review(&db).is_empty());
    }

    /// SOU-363 AC8. Each undo only clears the alias it takes back.
    #[test]
    fn an_alias_learned_for_a_word_typed_by_hand_is_the_one_to_review() {
        let (db, _dir) = test_db();
        db.add_dictionary_entry("Kubernetes", Some("kubes"), None)
            .unwrap();
        let first = learn(&db, "Kubernetis", "Kubernetes");
        let second = learn(&db, "Kubernates", "Kubernetes");
        assert_eq!(
            to_review(&db),
            [(
                "Kubernetes".into(),
                vec!["Kubernetis".into(), "Kubernates".into()]
            )]
        );
        db.undo_learned_alias(&first).unwrap();
        assert_eq!(
            to_review(&db),
            [("Kubernetes".into(), vec!["Kubernates".into()])]
        );
        db.undo_learned_alias(&second).unwrap();
        assert!(to_review(&db).is_empty());
        let entries = db.list_dictionary_entries().unwrap();
        assert_eq!(entries[0].pronunciation.as_deref(), Some("kubes"));
    }

    /// SOU-363 AC6.
    #[test]
    fn a_closed_reminder_stays_closed_until_something_new_is_learned() {
        let (db, dir) = test_db();
        let reminded = |db: &Database| {
            let entries = db.list_dictionary_entries().unwrap();
            let mut aliases = entries.iter().flat_map(|entry| &entry.to_review);
            aliases.any(|review| !review.reminder_dismissed)
        };
        learn(&db, "Kubernetis", "Kubernetes");
        assert!(reminded(&db));
        db.dismiss_dictionary_reminder().unwrap();
        drop(db);

        let db = Database::open(&dir.path().join("test.db")).unwrap();
        db.add_dictionary_entry("Parakeet", None, None).unwrap();
        assert!(!reminded(&db));
        assert_eq!(to_review(&db).len(), 1, "closing it validates nothing");
        learn(&db, "Olama", "Ollama");
        assert!(reminded(&db));
        assert_eq!(to_review(&db).len(), 2);
    }

    #[test]
    fn dictionary_crud() {
        let (db, _dir) = test_db();

        // Add
        let entry = db
            .add_dictionary_entry("Kubernetes", None, Some("tech"))
            .unwrap();
        assert_eq!(entry.term, "Kubernetes");
        assert_eq!(entry.pronunciation, None);
        assert_eq!(entry.category.as_deref(), Some("tech"));

        // List
        let entries = db.list_dictionary_entries().unwrap();
        assert_eq!(entries.len(), 1);

        // Update
        db.update_dictionary_entry(entry.id, "K8s", None, Some("tech"))
            .unwrap();
        let entries = db.list_dictionary_entries().unwrap();
        assert_eq!(entries[0].term, "K8s");

        // Delete
        db.delete_dictionary_entry(entry.id).unwrap();
        let entries = db.list_dictionary_entries().unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn dictionary_clear() {
        let (db, _dir) = test_db();
        db.add_dictionary_entry("Alpha", None, None).unwrap();
        db.add_dictionary_entry("Beta", None, None).unwrap();
        assert_eq!(db.list_dictionary_entries().unwrap().len(), 2);

        db.clear_dictionary().unwrap();
        assert!(db.list_dictionary_entries().unwrap().is_empty());
    }

    #[test]
    fn dictionary_unique_term() {
        let (db, _dir) = test_db();
        db.add_dictionary_entry("Docker", None, None).unwrap();
        let result = db.add_dictionary_entry("Docker", None, None);
        assert!(result.is_err());
    }

    #[test]
    fn dictionary_stores_no_pronunciation_by_default() {
        let (db, _dir) = test_db();
        let entry = db.add_dictionary_entry("Robert", None, None).unwrap();
        assert_eq!(entry.pronunciation, None);
    }

    #[test]
    fn dictionary_pronunciation_stored_verbatim_and_blank_dropped() {
        let (db, _dir) = test_db();
        let entry = db.add_dictionary_entry("V6", Some("vésix"), None).unwrap();
        assert_eq!(entry.pronunciation.as_deref(), Some("vésix"));

        let blank = db.add_dictionary_entry("K8s", Some("   "), None).unwrap();
        assert_eq!(blank.pronunciation, None);
    }
}
