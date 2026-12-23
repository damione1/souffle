pub mod compression;
pub mod dictation;
pub mod dictionary;
pub mod meetings;
pub mod migrate;
pub mod schema;
pub mod search;
pub mod settings;
pub mod snippets;
pub mod timeline;

use std::path::Path;
use std::sync::Mutex;

use rusqlite::Connection;
use rusqlite::config::DbConfig;
use souffle_schema::sql::{column::VERSION, table::SCHEMA_VERSION as VERSION_TABLE};
use tracing::info;

use crate::lock_ext::MutexExt;

/// SQLite database wrapper with interior mutability via Mutex.
pub struct Database {
    conn: Mutex<Connection>,
}

impl Database {
    /// Open (or create) the database at the given path.
    /// Enables WAL mode, foreign keys, and runs schema migrations.
    /// Then migrates any existing JSON data files.
    pub fn open(db_path: &Path) -> Result<Self, String> {
        // Ensure parent directory exists
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("Create db dir: {e}"))?;
        }

        let conn = Connection::open(db_path).map_err(|e| format!("Open database: {e}"))?;
        // Closing a connection folds the write-ahead log into the database
        // and deletes it. Off until the database is known to be sound, so one
        // that does not open keeps both files as they were.
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .map_err(|e| format!("Keep the write-ahead log: {e}"))?;

        // WAL mode — journal_mode PRAGMA returns a result row, must use query_row
        let _: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .map_err(|e| format!("Set WAL mode: {e}"))?;

        // Enable foreign key enforcement (no result row)
        conn.execute_batch("PRAGMA foreign_keys=ON;")
            .map_err(|e| format!("Enable foreign keys: {e}"))?;

        let db = Self {
            conn: Mutex::new(conn),
        };

        db.ensure_schema()?;
        db.conn
            .acquire()?
            .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)
            .map_err(|e| format!("Release the write-ahead log: {e}"))?;

        info!(path = %db_path.display(), "Database opened");

        // Run data migrations from JSON files
        if let Some(app_data_dir) = db_path.parent() {
            if let Err(e) = db.migrate_json_meetings(app_data_dir) {
                tracing::warn!("JSON meeting migration: {e}");
            }
            if let Err(e) = db.migrate_settings_json(app_data_dir) {
                tracing::warn!("Settings migration: {e}");
            }
            if let Err(e) = db.migrate_dictation_json(app_data_dir) {
                tracing::warn!("Dictation migration: {e}");
            }
        }

        Ok(db)
    }

    /// Ensure the database schema is at the current version.
    fn ensure_schema(&self) -> Result<(), String> {
        let mut conn = self.conn.acquire()?;

        // Check if schema_version table exists
        let has_version_table: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name=?1",
                [VERSION_TABLE],
                |row| row.get(0),
            )
            .map_err(|e| format!("Check schema_version: {e}"))?;

        let current_version = if has_version_table {
            conn.query_row(
                &format!("SELECT COALESCE(MAX({VERSION}), 0) FROM {VERSION_TABLE}"),
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|e| format!("Query schema version: {e}"))?
        } else {
            0
        };

        if current_version < schema::SCHEMA_VERSION {
            let update_version_sql = format!("UPDATE {VERSION_TABLE} SET {VERSION} = ?1");
            info!(
                from = current_version,
                to = schema::SCHEMA_VERSION,
                "Applying schema migration"
            );

            if current_version < 1 {
                for sql in schema::schema_v1() {
                    conn.execute_batch(&sql)
                        .map_err(|e| format!("Schema migration v1: {e}"))?;
                }

                conn.execute(&format!("DELETE FROM {VERSION_TABLE}"), [])
                    .map_err(|e| format!("Reset schema version for v1: {e}"))?;
                conn.execute(
                    &format!("INSERT INTO {VERSION_TABLE} ({VERSION}) VALUES (1)"),
                    [],
                )
                .map_err(|e| format!("Insert schema version v1: {e}"))?;
            }

            if current_version < 2 {
                for sql in schema::SCHEMA_V2 {
                    conn.execute_batch(sql)
                        .map_err(|e| format!("Schema migration v2: {e}"))?;
                }

                conn.execute(&update_version_sql, [2])
                    .map_err(|e| format!("Update schema version v2: {e}"))?;
            }

            if current_version < 3 {
                schema::migrate_meetings_to_v3(&mut conn)?;
                conn.execute(&update_version_sql, [3])
                    .map_err(|e| format!("Update schema version v3: {e}"))?;
            }

            if current_version < 4 {
                schema::migrate_text_search_to_v4(&mut conn)?;
                conn.execute(&update_version_sql, [4])
                    .map_err(|e| format!("Update schema version v4: {e}"))?;
            }

            if current_version < 5 {
                conn.execute_batch(schema::CREATE_DICTIONARY)
                    .map_err(|e| format!("Schema migration v5 (dictionary): {e}"))?;
                conn.execute(&update_version_sql, [5])
                    .map_err(|e| format!("Update schema version v5: {e}"))?;
            }

            // Historical ALTER statements below are frozen migration snapshots:
            // they must keep the identifiers that shipped in those versions.
            if current_version < 6 {
                conn.execute("ALTER TABLE meetings ADD COLUMN notes TEXT", [])
                    .map_err(|e| format!("Schema migration v6 (meeting notes): {e}"))?;
                conn.execute(&update_version_sql, [6])
                    .map_err(|e| format!("Update schema version v6: {e}"))?;
            }

            if current_version < 7 {
                conn.execute("ALTER TABLE segments ADD COLUMN speaker TEXT", [])
                    .map_err(|e| format!("Schema migration v7 (segment speaker): {e}"))?;
                conn.execute(&update_version_sql, [7])
                    .map_err(|e| format!("Update schema version v7: {e}"))?;
            }

            if current_version < 8 {
                conn.execute("ALTER TABLE meetings ADD COLUMN calendar_event_id TEXT", [])
                    .map_err(|e| format!("Schema migration v8 (calendar event id): {e}"))?;
                // JSON array of MeetingParticipant
                conn.execute("ALTER TABLE meetings ADD COLUMN participants TEXT", [])
                    .map_err(|e| format!("Schema migration v8 (participants): {e}"))?;
                conn.execute(&update_version_sql, [8])
                    .map_err(|e| format!("Update schema version v8: {e}"))?;
            }

            if current_version < 9 {
                schema::migrate_dictionary_phonetics_to_v9(&conn)?;
                conn.execute(&update_version_sql, [9])
                    .map_err(|e| format!("Update schema version v9: {e}"))?;
            }

            if current_version < 10 {
                schema::migrate_drop_embeddings_to_v10(&conn)?;
                conn.execute(&update_version_sql, [10])
                    .map_err(|e| format!("Update schema version v10: {e}"))?;
            }

            if current_version < 11 {
                schema::migrate_add_structured_summary_to_v11(&conn)?;
                conn.execute(&update_version_sql, [11])
                    .map_err(|e| format!("Update schema version v11: {e}"))?;
            }

            if current_version < 12 {
                schema::migrate_add_speakers_to_v12(&conn)?;
                conn.execute(&update_version_sql, [12])
                    .map_err(|e| format!("Update schema version v12: {e}"))?;
            }

            if current_version < 13 {
                schema::migrate_speaker_embeddings_to_v13(&conn)?;
                conn.execute(&update_version_sql, [13])
                    .map_err(|e| format!("Update schema version v13: {e}"))?;
            }

            if current_version < 14 {
                schema::migrate_model_unload_default_to_v14(&conn)?;
                conn.execute(&update_version_sql, [14])
                    .map_err(|e| format!("Update schema version v14: {e}"))?;
            }

            if current_version < 15 {
                schema::migrate_snippets_to_v15(&conn)?;
                conn.execute(&update_version_sql, [15])
                    .map_err(|e| format!("Update schema version v15: {e}"))?;
            }

            if current_version < 16 {
                // JSON MeetingSystemAudio; NULL on meetings recorded before
                // the leg was tracked, which reads as "unknown", not "fine".
                conn.execute("ALTER TABLE meetings ADD COLUMN system_audio TEXT", [])
                    .map_err(|e| format!("Schema migration v16 (system audio): {e}"))?;
                conn.execute(&update_version_sql, [16])
                    .map_err(|e| format!("Update schema version v16: {e}"))?;
            }

            if current_version < 17 {
                let tx = conn
                    .transaction()
                    .map_err(|e| format!("Begin v17 migration: {e}"))?;
                tx.execute_batch(schema::CREATE_DICTIONARY_SUGGESTIONS)
                    .map_err(|e| format!("Schema migration v17 (dictionary suggestions): {e}"))?;
                tx.execute(&update_version_sql, [17])
                    .map_err(|e| format!("Update schema version v17: {e}"))?;
                tx.commit()
                    .map_err(|e| format!("Commit v17 migration: {e}"))?;
            }

            if current_version < 18 {
                use souffle_schema::sql::{column::*, table::MEETINGS};
                let tx = conn
                    .transaction()
                    .map_err(|e| format!("Begin v18 compression migration: {e}"))?;
                for (column, kind) in [
                    (COMPACT_TRANSCRIPT, "TEXT"),
                    (COMPACT_MODEL, "TEXT"),
                    (COMPACT_RATE, "REAL"),
                    (COMPACT_GENERATED_AT, "TEXT"),
                    (COMPACT_IS_STALE, "INTEGER NOT NULL DEFAULT 0"),
                    (COMPACT_SOURCE_SHA256, "TEXT"),
                    (COMPACT_GENERATION_TOKEN, "TEXT"),
                ] {
                    tx.execute(
                        &format!("ALTER TABLE {MEETINGS} ADD COLUMN {column} {kind}"),
                        [],
                    )
                    .map_err(|e| format!("Compression migration: {e}"))?;
                }
                tx.execute(&update_version_sql, [18])
                    .map_err(|e| format!("Update schema version v18: {e}"))?;
                tx.commit()
                    .map_err(|e| format!("Commit v18 compression migration: {e}"))?;
            }

            if current_version < 19 {
                use souffle_schema::sql::{column::*, table::DICTATION_ENTRIES};
                let tx = conn
                    .transaction()
                    .map_err(|e| format!("Begin v19 dictation rewrite migration: {e}"))?;
                // All NULL on existing rows: what they were heard as is gone,
                // and nothing recorded how their rewrite went.
                for (column, kind) in [
                    (RAW_TEXT, "TEXT"),
                    (POLISH_OUTCOME, "TEXT"),
                    (POLISH_REASON, "TEXT"),
                    (POLISH_STYLE, "TEXT"),
                    (POLISH_PROVIDER, "TEXT"),
                    (POLISH_DURATION_MS, "INTEGER"),
                ] {
                    tx.execute(
                        &format!("ALTER TABLE {DICTATION_ENTRIES} ADD COLUMN {column} {kind}"),
                        [],
                    )
                    .map_err(|e| format!("Dictation rewrite migration: {e}"))?;
                }
                tx.execute(&update_version_sql, [19])
                    .map_err(|e| format!("Update schema version v19: {e}"))?;
                tx.commit()
                    .map_err(|e| format!("Commit v19 dictation rewrite migration: {e}"))?;
            }

            if current_version < 20 {
                let tx = conn
                    .transaction()
                    .map_err(|e| format!("Begin v20 snippet placement migration: {e}"))?;
                schema::migrate_snippets_to_v20(&tx)?;
                tx.execute(&update_version_sql, [20])
                    .map_err(|e| format!("Update schema version v20: {e}"))?;
                tx.commit()
                    .map_err(|e| format!("Commit v20 snippet placement migration: {e}"))?;
            }

            if current_version < 21 {
                conn.execute_batch(schema::CREATE_DICTIONARY_OBSERVATIONS)
                    .map_err(|e| format!("Schema migration v21 (observations): {e}"))?;
                conn.execute(&update_version_sql, [21])
                    .map_err(|e| format!("Update schema version v21: {e}"))?;
            }

            if current_version < 22 {
                let tx = conn
                    .transaction()
                    .map_err(|e| format!("Begin v22 dictionary review migration: {e}"))?;
                // Created empty: nothing recorded where the words already
                // there come from, so they count as reviewed.
                tx.execute_batch(schema::CREATE_DICTIONARY_UNREVIEWED)
                    .map_err(|e| format!("Schema migration v22 (dictionary review): {e}"))?;
                tx.execute(&update_version_sql, [22])
                    .map_err(|e| format!("Update schema version v22: {e}"))?;
                tx.commit()
                    .map_err(|e| format!("Commit v22 dictionary review migration: {e}"))?;
            }
            info!("Schema migration complete");
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: usize = 4096;

    /// A database as a crash leaves it: closed without folding its
    /// write-ahead log back, then damaged in `damage`.
    fn damaged_after_a_crash(
        dir: &Path,
        damage: std::ops::Range<usize>,
    ) -> [std::path::PathBuf; 2] {
        let source = dir.join("source.db");
        drop(Database::open(&source).unwrap());
        let running = Database::open(&source).unwrap();
        running
            .conn
            .acquire()
            .unwrap()
            .execute_batch(&format!(
                "UPDATE {VERSION_TABLE} SET {VERSION} = {VERSION} + 1;
                 UPDATE {VERSION_TABLE} SET {VERSION} = {VERSION} - 1;"
            ))
            .unwrap();

        let files = [dir.join("copy.db"), dir.join("copy.db-wal")];
        std::fs::copy(&source, &files[0]).unwrap();
        std::fs::copy(dir.join("source.db-wal"), &files[1]).unwrap();
        let mut bytes = std::fs::read(&files[0]).unwrap();
        bytes[damage].fill(0xA5);
        std::fs::write(&files[0], bytes).unwrap();
        files
    }

    #[test]
    fn a_database_that_does_not_open_keeps_its_files_as_they_are() {
        for damage in [0..PAGE, 100..PAGE] {
            let dir = tempfile::tempdir().unwrap();
            let files = damaged_after_a_crash(dir.path(), damage.clone());
            let before = files.each_ref().map(|file| std::fs::read(file).unwrap());
            assert!(!before[1].is_empty(), "the test needs a write-ahead log");

            let opened = Database::open(&files[0]);

            assert!(opened.is_err(), "{damage:?} did not stop the database");
            for (file, before) in files.iter().zip(before) {
                let after = std::fs::read(file).ok();
                assert!(after == Some(before), "{damage:?} changed {file:?}");
            }
        }
    }

    #[test]
    fn a_database_that_opens_still_folds_its_log_back_when_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("souffle.db");
        drop(Database::open(&path).unwrap());
        assert!(!dir.path().join("souffle.db-wal").exists());
    }
}
