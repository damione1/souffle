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
                migration_step(&mut conn, 1, |tx| {
                    for sql in schema::schema_v1() {
                        tx.execute_batch(&sql)
                            .map_err(|e| format!("Schema migration v1: {e}"))?;
                    }

                    tx.execute(&format!("DELETE FROM {VERSION_TABLE}"), [])
                        .map_err(|e| format!("Reset schema version for v1: {e}"))?;
                    tx.execute(
                        &format!("INSERT INTO {VERSION_TABLE} ({VERSION}) VALUES (0)"),
                        [],
                    )
                    .map_err(|e| format!("Insert schema version row: {e}"))?;
                    Ok(())
                })?;
            }

            if current_version < 2 {
                migration_step(&mut conn, 2, |tx| {
                    for sql in schema::SCHEMA_V2 {
                        tx.execute_batch(sql)
                            .map_err(|e| format!("Schema migration v2: {e}"))?;
                    }
                    Ok(())
                })?;
            }

            if current_version < 3 {
                // SQLite ignores this pragma inside a transaction, so it has
                // to surround the step.
                conn.execute_batch("PRAGMA foreign_keys=OFF;")
                    .map_err(|e| format!("Disable foreign keys for v3 migration: {e}"))?;
                let migrated = migration_step(&mut conn, 3, schema::migrate_meetings_to_v3);
                let foreign_keys = conn
                    .execute_batch("PRAGMA foreign_keys=ON;")
                    .map_err(|e| format!("Re-enable foreign keys after v3 migration: {e}"));
                migrated?;
                foreign_keys?;
            }

            if current_version < 4 {
                migration_step(&mut conn, 4, schema::migrate_text_search_to_v4)?;
            }

            if current_version < 5 {
                migration_step(&mut conn, 5, |tx| {
                    tx.execute_batch(schema::CREATE_DICTIONARY)
                        .map_err(|e| format!("Schema migration v5 (dictionary): {e}"))
                })?;
            }

            // Historical ALTER statements below are frozen migration snapshots:
            // they must keep the identifiers that shipped in those versions.
            if current_version < 6 {
                migration_step(&mut conn, 6, |tx| {
                    tx.execute_batch("ALTER TABLE meetings ADD COLUMN notes TEXT")
                        .map_err(|e| format!("Schema migration v6 (meeting notes): {e}"))
                })?;
            }

            if current_version < 7 {
                migration_step(&mut conn, 7, |tx| {
                    tx.execute_batch("ALTER TABLE segments ADD COLUMN speaker TEXT")
                        .map_err(|e| format!("Schema migration v7 (segment speaker): {e}"))
                })?;
            }

            if current_version < 8 {
                migration_step(&mut conn, 8, |tx| {
                    tx.execute_batch("ALTER TABLE meetings ADD COLUMN calendar_event_id TEXT")
                        .map_err(|e| format!("Schema migration v8 (calendar event id): {e}"))?;
                    // JSON array of MeetingParticipant
                    tx.execute_batch("ALTER TABLE meetings ADD COLUMN participants TEXT")
                        .map_err(|e| format!("Schema migration v8 (participants): {e}"))
                })?;
            }

            if current_version < 9 {
                migration_step(&mut conn, 9, schema::migrate_dictionary_phonetics_to_v9)?;
            }

            if current_version < 10 {
                migration_step(&mut conn, 10, schema::migrate_drop_embeddings_to_v10)?;
            }

            if current_version < 11 {
                migration_step(&mut conn, 11, schema::migrate_add_structured_summary_to_v11)?;
            }

            if current_version < 12 {
                migration_step(&mut conn, 12, schema::migrate_add_speakers_to_v12)?;
            }

            if current_version < 13 {
                migration_step(&mut conn, 13, schema::migrate_speaker_embeddings_to_v13)?;
            }

            if current_version < 14 {
                migration_step(&mut conn, 14, schema::migrate_model_unload_default_to_v14)?;
            }

            if current_version < 15 {
                migration_step(&mut conn, 15, schema::migrate_snippets_to_v15)?;
            }

            if current_version < 16 {
                // JSON MeetingSystemAudio; NULL on meetings recorded before
                // the leg was tracked, which reads as "unknown", not "fine".
                migration_step(&mut conn, 16, |tx| {
                    tx.execute_batch("ALTER TABLE meetings ADD COLUMN system_audio TEXT")
                        .map_err(|e| format!("Schema migration v16 (system audio): {e}"))
                })?;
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
                migration_step(&mut conn, 21, |tx| {
                    tx.execute_batch(schema::CREATE_DICTIONARY_OBSERVATIONS)
                        .map_err(|e| format!("Schema migration v21 (observations): {e}"))
                })?;
            }
            info!("Schema migration complete");
        }

        Ok(())
    }
}

/// Applies one step and records its version in the same transaction, so a step
/// that fails or is interrupted leaves the database at the previous version.
fn migration_step(
    conn: &mut Connection,
    version: i64,
    apply: impl FnOnce(&Connection) -> Result<(), String>,
) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|e| format!("Begin v{version} migration: {e}"))?;
    apply(&tx)?;
    tx.execute(
        &format!("UPDATE {VERSION_TABLE} SET {VERSION} = ?1"),
        [version],
    )
    .map_err(|e| format!("Update schema version v{version}: {e}"))?;
    tx.commit()
        .map_err(|e| format!("Commit v{version} migration: {e}"))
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

    /// What step `.0` changes, as a query that is true once it ran. `.1` puts
    /// in place the rows a step needs to have something to change.
    const STEPS: [(i64, &str, &str); schema::SCHEMA_VERSION as usize] = [
        (1, "", "SELECT COUNT(*) FROM pragma_table_info('meetings')"),
        (
            2,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('meetings') WHERE name='transcription_profile'",
        ),
        (
            3,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('meetings') WHERE name='recording_sessions'",
        ),
        (
            4,
            "",
            "SELECT COUNT(*) FROM sqlite_master WHERE name='text_search' AND sql NOT LIKE '%content=%'",
        ),
        (
            5,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('dictionary')",
        ),
        (
            6,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('meetings') WHERE name='notes'",
        ),
        (
            7,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('segments') WHERE name='speaker'",
        ),
        (
            8,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('meetings') WHERE name IN ('calendar_event_id', 'participants')",
        ),
        (
            9,
            "INSERT INTO dictionary (term, phonetic_code, created_at) VALUES ('Robert', 'R163', '2026-01-01T00:00:00Z')",
            "SELECT COUNT(*) FROM dictionary WHERE phonetic_code IS NULL",
        ),
        (
            10,
            "",
            "SELECT COUNT(*) = 0 FROM pragma_table_info('embeddings')",
        ),
        (
            11,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('meetings') WHERE name='structured_summary'",
        ),
        (12, "", "SELECT COUNT(*) FROM pragma_table_info('speakers')"),
        (
            13,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('speaker_embeddings')",
        ),
        (
            14,
            "INSERT INTO settings (key, value) VALUES ('model_unload_timeout_minutes', '0')",
            "SELECT COUNT(*) FROM settings WHERE value='60'",
        ),
        (15, "", "SELECT COUNT(*) FROM pragma_table_info('snippets')"),
        (
            16,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('meetings') WHERE name='system_audio'",
        ),
        (
            17,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('dictionary_suggestions')",
        ),
        (
            18,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('meetings') WHERE name LIKE 'compact_%'",
        ),
        (
            19,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('dictation_entries') WHERE name='raw_text'",
        ),
        (
            20,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('snippets') WHERE name='placement'",
        ),
        (
            21,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('dictionary_observations')",
        ),
    ];

    /// Makes the step to `version` fail once all its changes are written.
    fn fail_step(conn: &Connection, version: i64) {
        conn.execute_batch(&format!(
            "CREATE TRIGGER fail_insert BEFORE INSERT ON {VERSION_TABLE}
             WHEN NEW.{VERSION} = {version} BEGIN SELECT RAISE(ABORT, 'step stopped'); END;
             CREATE TRIGGER fail_update BEFORE UPDATE ON {VERSION_TABLE}
             WHEN NEW.{VERSION} = {version} BEGIN SELECT RAISE(ABORT, 'step stopped'); END;"
        ))
        .unwrap();
    }

    fn let_steps_pass(conn: &Connection) {
        conn.execute_batch("DROP TRIGGER fail_insert; DROP TRIGGER fail_update;")
            .unwrap();
    }

    fn stored_version(conn: &Connection) -> i64 {
        conn.query_row(
            &format!("SELECT COALESCE(MAX({VERSION}), 0) FROM {VERSION_TABLE}"),
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn stored_schema(path: &Path) -> Vec<(String, String, Option<String>)> {
        let conn = Connection::open(path).unwrap();
        let mut stmt = conn
            .prepare("SELECT type, name, sql FROM sqlite_master ORDER BY type, name")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn a_failed_migration_step_leaves_no_trace_and_the_next_open_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh.db");
        drop(Database::open(&fresh).unwrap());
        let fresh_schema = stored_schema(&fresh);

        let mut problems = Vec::new();
        for (version, seed, applied) in STEPS {
            let path = dir.path().join(format!("v{version}.db"));
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&schema::create_schema_version())
                .unwrap();
            if !seed.is_empty() {
                // Stop one step earlier, where the seeded table exists.
                fail_step(&conn, version - 1);
                assert!(Database::open(&path).is_err());
                conn.execute_batch(seed).unwrap();
                let_steps_pass(&conn);
            }
            fail_step(&conn, version);
            drop(conn);

            let error = Database::open(&path).err().unwrap_or_default();
            assert!(error.contains("step stopped"), "v{version}: {error}");
            let conn = Connection::open(&path).unwrap();
            assert_eq!(stored_version(&conn), version - 1);
            if conn.query_row(applied, [], |row| row.get(0)).unwrap() {
                problems.push(format!("v{version} left changes behind"));
            }
            let_steps_pass(&conn);
            drop(conn);

            match Database::open(&path) {
                Err(e) => problems.push(format!("v{version} does not resume: {e}")),
                Ok(db) => {
                    let conn = db.conn.acquire().unwrap();
                    assert_eq!(stored_version(&conn), schema::SCHEMA_VERSION);
                    assert!(
                        conn.query_row(applied, [], |row| row.get::<_, bool>(0))
                            .unwrap()
                    );
                    let foreign_keys: bool = conn
                        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
                        .unwrap();
                    assert!(foreign_keys, "v{version} left foreign keys off");
                    drop(conn);
                    drop(db);
                    assert_eq!(stored_schema(&path), fresh_schema, "v{version}");
                }
            }
        }
        assert!(problems.is_empty(), "{problems:#?}");
    }
}
