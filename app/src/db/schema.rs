use souffle_schema::sql::{
    column::{
        CONFIDENCE, CONTENT, DURATION_SECONDS, EDITED_TRANSCRIPT, END_TIME, ENDED_AT, FILE_NAME,
        ID, IS_FINAL, LANGUAGE, MEETING_ID, RECORDING_SESSIONS, SORT_ORDER, SOURCE_ID, SOURCE_TYPE,
        START_TIME, STARTED_AT, SUMMARY, SUMMARY_GENERATED_AT, SUMMARY_IS_STALE, SUMMARY_MODEL,
        TEXT, TIMESTAMP, TITLE, TRANSCRIPTION_PROFILE, VERSION,
    },
    table::{
        DICTATION_ENTRIES, FILE_TRANSCRIPTS, MEETINGS, SCHEMA_VERSION as VERSION_TABLE, SEGMENTS,
        TEXT_SEARCH,
    },
};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};

use crate::engine::TranscriptionProfile;
use crate::transcript::{legacy_recording_session, resolve_legacy_transcription_profile};

/// Declared in `souffle-schema` so the read-only MCP sidecar builds against
/// the same number and can refuse a database that has moved past it.
pub use souffle_schema::SCHEMA_VERSION;

pub fn create_schema_version() -> String {
    format!(
        "
    CREATE TABLE IF NOT EXISTS {VERSION_TABLE} (
        {VERSION} INTEGER NOT NULL
    );
"
    )
}

// Historical V1 snapshot: identifiers below must keep their original spelling.
pub const CREATE_MEETINGS_V1: &str = "
    CREATE TABLE IF NOT EXISTS meetings (
        id TEXT PRIMARY KEY,
        title TEXT NOT NULL,
        started_at TEXT NOT NULL,
        ended_at TEXT,
        duration_seconds REAL NOT NULL,
        engine TEXT NOT NULL,
        summary TEXT,
        summary_model TEXT,
        summary_generated_at TEXT,
        edited_transcript TEXT
    );
";

pub fn create_meetings_v3() -> String {
    format!(
        "
    CREATE TABLE IF NOT EXISTS {MEETINGS} (
        {ID} TEXT PRIMARY KEY,
        {TITLE} TEXT NOT NULL,
        {STARTED_AT} TEXT NOT NULL,
        {ENDED_AT} TEXT,
        {DURATION_SECONDS} REAL NOT NULL,
        {TRANSCRIPTION_PROFILE} TEXT NOT NULL,
        {RECORDING_SESSIONS} TEXT NOT NULL,
        {SUMMARY} TEXT,
        {SUMMARY_IS_STALE} INTEGER NOT NULL DEFAULT 0,
        {SUMMARY_MODEL} TEXT,
        {SUMMARY_GENERATED_AT} TEXT,
        {EDITED_TRANSCRIPT} TEXT
    );
"
    )
}

pub fn create_segments() -> String {
    format!(
        "
    CREATE TABLE IF NOT EXISTS {SEGMENTS} (
        {ID} INTEGER PRIMARY KEY AUTOINCREMENT,
        {MEETING_ID} TEXT NOT NULL REFERENCES {MEETINGS}({ID}) ON DELETE CASCADE,
        {TEXT} TEXT NOT NULL,
        {START_TIME} REAL NOT NULL,
        {END_TIME} REAL NOT NULL,
        {IS_FINAL} INTEGER NOT NULL DEFAULT 1,
        {LANGUAGE} TEXT,
        {CONFIDENCE} REAL,
        {SORT_ORDER} INTEGER NOT NULL
    );
"
    )
}

pub fn create_segments_index() -> String {
    format!(
        "
    CREATE INDEX IF NOT EXISTS idx_segments_meeting ON {SEGMENTS}({MEETING_ID});
"
    )
}

pub fn create_dictation_entries() -> String {
    format!(
        "
    CREATE TABLE IF NOT EXISTS {DICTATION_ENTRIES} (
        {ID} TEXT PRIMARY KEY,
        {TEXT} TEXT NOT NULL,
        {TIMESTAMP} TEXT NOT NULL
    );
"
    )
}

/// The text of the audio files the user had transcribed. The audio is not kept.
pub fn create_file_transcripts() -> String {
    format!(
        "
    CREATE TABLE IF NOT EXISTS {FILE_TRANSCRIPTS} (
        {ID} TEXT PRIMARY KEY,
        {FILE_NAME} TEXT NOT NULL,
        {DURATION_SECONDS} REAL NOT NULL,
        {TEXT} TEXT NOT NULL,
        {TIMESTAMP} TEXT NOT NULL
    );
"
    )
}

pub const CREATE_SETTINGS: &str = "
    CREATE TABLE IF NOT EXISTS settings (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );
";

/// FTS5 table — content-storing (v4+). Enables snippet()/highlight().
pub fn create_text_search() -> String {
    format!(
        "
    CREATE VIRTUAL TABLE IF NOT EXISTS {TEXT_SEARCH} USING fts5(
        {CONTENT}, {SOURCE_TYPE}, {SOURCE_ID}
    );
"
    )
}

/// Legacy contentless FTS5 table (v1-v3). Kept for v1 schema creation path
/// so that fresh databases go straight to v4 migration which recreates it.
pub const CREATE_TEXT_SEARCH_V1: &str = "
    CREATE VIRTUAL TABLE IF NOT EXISTS text_search USING fts5(
        content, source_type, source_id, content=''
    );
";

pub const CREATE_EMBEDDINGS: &str = "
    CREATE TABLE IF NOT EXISTS embeddings (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
        chunk_text TEXT NOT NULL,
        embedding BLOB NOT NULL,
        model_name TEXT NOT NULL,
        dimensions INTEGER NOT NULL,
        created_at TEXT NOT NULL
    );
";

pub const CREATE_EMBEDDINGS_INDEX: &str = "
    CREATE INDEX IF NOT EXISTS idx_embeddings_meeting ON embeddings(meeting_id);
";

pub const CREATE_DICTIONARY: &str = "
    CREATE TABLE IF NOT EXISTS dictionary (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        term TEXT NOT NULL COLLATE NOCASE,
        phonetic_code TEXT,
        category TEXT,
        created_at TEXT NOT NULL,
        UNIQUE(term)
    );
";

/// Only word pairs and their origin; never the AX field or meeting transcript.
pub const CREATE_DICTIONARY_SUGGESTIONS: &str = "
    CREATE TABLE IF NOT EXISTS dictionary_suggestions (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        misspelling TEXT NOT NULL,
        term TEXT NOT NULL,
        misspelling_key TEXT NOT NULL,
        term_key TEXT NOT NULL,
        source INTEGER NOT NULL CHECK(source IN (0, 1)),
        state INTEGER NOT NULL DEFAULT 0 CHECK(state IN (0, 1)),
        UNIQUE(misspelling_key, term_key)
    );
";

/// One row per dictation in which the user made the correction, until there are
/// enough of them to learn it. Only the word pair, never the text around it.
pub const CREATE_DICTIONARY_OBSERVATIONS: &str = "
    CREATE TABLE IF NOT EXISTS dictionary_observations (
        misspelling_key TEXT NOT NULL,
        term_key TEXT NOT NULL,
        dictation_id TEXT NOT NULL,
        PRIMARY KEY (misspelling_key, term_key, dictation_id)
    );
";

/// Aliases that automatic learning added and the user has not checked yet. A
/// word is to be reviewed while it has a row here. `reminder_dismissed` is set
/// on the rows the home reminder was closed for.
pub const CREATE_DICTIONARY_UNREVIEWED: &str = "
    CREATE TABLE IF NOT EXISTS dictionary_unreviewed (
        entry_id INTEGER NOT NULL REFERENCES dictionary(id) ON DELETE CASCADE,
        alias TEXT NOT NULL,
        reminder_dismissed INTEGER NOT NULL DEFAULT 0 CHECK(reminder_dismissed IN (0, 1)),
        PRIMARY KEY (entry_id, alias)
    );
";

/// Voice snippets (SOU-035). `trigger_key` is the case- and accent-folded
/// form of `trigger` (see `db::snippets::fold_trigger`); uniqueness lives on
/// it so two spellings of one trigger never coexist.
pub const CREATE_SNIPPETS: &str = "
    CREATE TABLE IF NOT EXISTS snippets (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        trigger TEXT NOT NULL,
        trigger_key TEXT NOT NULL UNIQUE,
        expansion TEXT NOT NULL,
        created_at TEXT NOT NULL
    );
";

/// Leftover unused table from the dropped persistent-speaker feature.
/// The v12/v13 migrations that created it stay in the chain so existing
/// databases keep upgrading cleanly; nothing in the app reads or writes
/// these rows anymore. Leftover `spk:<id>` segment labels parse as unlabeled.
pub const CREATE_SPEAKERS: &str = "
    CREATE TABLE IF NOT EXISTS speakers (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        centroid BLOB,
        embedding_count INTEGER NOT NULL DEFAULT 0,
        created_at TEXT NOT NULL,
        last_seen_at TEXT NOT NULL,
        is_me INTEGER NOT NULL DEFAULT 0
    );
";

/// Leftover unused table from the dropped persistent-speaker feature
/// (see `CREATE_SPEAKERS`). Kept so the v13 migration still applies.
pub const CREATE_SPEAKER_EMBEDDINGS: &str = "
    CREATE TABLE IF NOT EXISTS speaker_embeddings (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        speaker_id INTEGER NOT NULL,
        meeting_id TEXT,
        embedding BLOB NOT NULL,
        speech_seconds REAL NOT NULL,
        created_at TEXT NOT NULL
    );
";

pub const CREATE_SPEAKER_EMBEDDINGS_INDEX: &str = "
    CREATE INDEX IF NOT EXISTS idx_speaker_embeddings_speaker ON speaker_embeddings(speaker_id);
";

/// Leftover unused index from the dropped persistent-speaker feature
/// (see `CREATE_SPEAKERS`). Kept so the v13 migration still applies.
pub const CREATE_SPEAKERS_IS_ME_INDEX: &str = "
    CREATE UNIQUE INDEX IF NOT EXISTS idx_speakers_is_me ON speakers(is_me) WHERE is_me = 1;
";

/// All schema creation statements in order
pub fn schema_v1() -> [String; 9] {
    [
        create_schema_version(),
        CREATE_MEETINGS_V1.to_owned(),
        create_segments(),
        create_segments_index(),
        create_dictation_entries(),
        CREATE_SETTINGS.to_owned(),
        CREATE_TEXT_SEARCH_V1.to_owned(),
        CREATE_EMBEDDINGS.to_owned(),
        CREATE_EMBEDDINGS_INDEX.to_owned(),
    ]
}

// Historical migrations (V2–V16) keep literal identifiers and encodings. They
// describe old disk layouts, so changing a live contract must not rewrite them.
pub const SCHEMA_V2: &[&str] = &["ALTER TABLE meetings ADD COLUMN transcription_profile TEXT;"];

struct LegacyMeetingRow {
    id: String,
    title: String,
    started_at: String,
    ended_at: Option<String>,
    duration_seconds: f64,
    engine: String,
    transcription_profile: Option<String>,
    summary: Option<String>,
    summary_model: Option<String>,
    summary_generated_at: Option<String>,
    edited_transcript: Option<String>,
}

/// The caller turns foreign keys off around this step.
pub fn migrate_meetings_to_v3(tx: &Connection) -> Result<(), String> {
    tx.execute_batch(
        "
            DROP TABLE IF EXISTS meetings_legacy;
            DROP TABLE IF EXISTS segments_legacy;
            DROP TABLE IF EXISTS embeddings_legacy;
            ALTER TABLE meetings RENAME TO meetings_legacy;
            ALTER TABLE segments RENAME TO segments_legacy;
            ALTER TABLE embeddings RENAME TO embeddings_legacy;
            DROP INDEX IF EXISTS idx_segments_meeting;
            DROP INDEX IF EXISTS idx_embeddings_meeting;
            ",
    )
    .map_err(|e| format!("Rename meetings table for v3 migration: {e}"))?;

    tx.execute_batch(&create_meetings_v3())
        .map_err(|e| format!("Create v3 meetings table: {e}"))?;
    tx.execute_batch(&create_segments())
        .map_err(|e| format!("Create v3 segments table: {e}"))?;
    tx.execute_batch(&create_segments_index())
        .map_err(|e| format!("Create v3 segments index: {e}"))?;
    tx.execute_batch(CREATE_EMBEDDINGS)
        .map_err(|e| format!("Create v3 embeddings table: {e}"))?;
    tx.execute_batch(CREATE_EMBEDDINGS_INDEX)
        .map_err(|e| format!("Create v3 embeddings index: {e}"))?;

    let mut stmt = tx
            .prepare(
                "SELECT id, title, started_at, ended_at, duration_seconds, engine, transcription_profile, summary, summary_model, summary_generated_at, edited_transcript
                 FROM meetings_legacy",
            )
            .map_err(|e| format!("Prepare legacy meetings query: {e}"))?;

    let legacy_rows = stmt
        .query_map([], |row| {
            Ok(LegacyMeetingRow {
                id: row.get(0)?,
                title: row.get(1)?,
                started_at: row.get(2)?,
                ended_at: row.get(3)?,
                duration_seconds: row.get(4)?,
                engine: row.get(5)?,
                transcription_profile: row.get(6)?,
                summary: row.get(7)?,
                summary_model: row.get(8)?,
                summary_generated_at: row.get(9)?,
                edited_transcript: row.get(10)?,
            })
        })
        .map_err(|e| format!("Query legacy meetings: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Collect legacy meetings: {e}"))?;
    drop(stmt);

    for row in legacy_rows {
        let transcription_profile = row
            .transcription_profile
            .as_deref()
            .map(serde_json::from_str::<TranscriptionProfile>)
            .transpose()
            .map_err(|e| {
                format!(
                    "Deserialize legacy transcription profile for '{}': {e}",
                    row.id
                )
            })?;
        let transcription_profile =
            resolve_legacy_transcription_profile(transcription_profile, Some(&row.engine))?;

        let started_at = parse_datetime(&row.started_at)?;
        let ended_at = row.ended_at.as_deref().map(parse_datetime).transpose()?;
        let segment_count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM segments_legacy WHERE meeting_id = ?1",
                params![row.id],
                |segment_row| segment_row.get(0),
            )
            .map_err(|e| format!("Count segments for '{}': {e}", row.id))?;
        let recording_sessions = vec![legacy_recording_session(
            &row.id,
            started_at,
            ended_at,
            row.duration_seconds,
            segment_count.max(0) as usize,
        )];

        tx.execute(
                "INSERT INTO meetings (id, title, started_at, ended_at, duration_seconds, transcription_profile, recording_sessions, summary, summary_is_stale, summary_model, summary_generated_at, edited_transcript)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    row.id,
                    row.title,
                    row.started_at,
                    row.ended_at,
                    row.duration_seconds,
                    serde_json::to_string(&transcription_profile)
                        .map_err(|e| format!("Serialize migrated transcription profile: {e}"))?,
                    serde_json::to_string(&recording_sessions)
                        .map_err(|e| format!("Serialize migrated recording sessions: {e}"))?,
                    row.summary,
                    0,
                    row.summary_model,
                    row.summary_generated_at,
                    row.edited_transcript,
                ],
            )
            .map_err(|e| format!("Insert migrated meeting: {e}"))?;
    }

    tx.execute(
            "INSERT INTO segments (id, meeting_id, text, start_time, end_time, is_final, language, confidence, sort_order)
             SELECT id, meeting_id, text, start_time, end_time, is_final, language, confidence, sort_order
             FROM segments_legacy",
            [],
        )
        .map_err(|e| format!("Copy legacy segments: {e}"))?;

    tx.execute(
            "INSERT INTO embeddings (id, meeting_id, chunk_text, embedding, model_name, dimensions, created_at)
             SELECT id, meeting_id, chunk_text, embedding, model_name, dimensions, created_at
             FROM embeddings_legacy",
            [],
        )
        .map_err(|e| format!("Copy legacy embeddings: {e}"))?;

    tx.execute_batch(
        "
            DROP TABLE meetings_legacy;
            DROP TABLE segments_legacy;
            DROP TABLE embeddings_legacy;
            ",
    )
    .map_err(|e| format!("Drop legacy tables after v3 migration: {e}"))?;

    Ok(())
}

/// Migrate FTS5 text_search from contentless (content='') to content-storing.
/// Drops the old table, recreates with stored content, and re-indexes all
/// existing meetings and dictation entries.
pub fn migrate_text_search_to_v4(tx: &Connection) -> Result<(), String> {
    // Drop the contentless FTS5 table and recreate as content-storing
    tx.execute_batch("DROP TABLE IF EXISTS text_search;")
        .map_err(|e| format!("Drop contentless text_search: {e}"))?;

    tx.execute_batch(&create_text_search())
        .map_err(|e| format!("Create content-storing text_search: {e}"))?;

    // The two source_type literals below stay literals on purpose: a past
    // migration writes what it wrote at the time, and must not follow a later
    // rename of `db::search::SearchSource`.
    // Re-index all meetings: concatenate segment texts per meeting
    tx.execute_batch(
        "INSERT INTO text_search (content, source_type, source_id)
         SELECT GROUP_CONCAT(s.text, ' '), 'meeting', m.id
         FROM meetings m
         JOIN segments s ON s.meeting_id = m.id
         GROUP BY m.id
         HAVING GROUP_CONCAT(s.text, ' ') != ''",
    )
    .map_err(|e| format!("Re-index meetings in FTS: {e}"))?;

    // Re-index all dictation entries
    tx.execute_batch(
        "INSERT INTO text_search (content, source_type, source_id)
         SELECT text, 'dictation', id
         FROM dictation_entries
         WHERE text != ''",
    )
    .map_err(|e| format!("Re-index dictation in FTS: {e}"))?;

    Ok(())
}

/// v9: `dictionary.phonetic_code` becomes a user-facing pronunciation
/// spelling. Until now the app auto-filled it with the term's Soundex code;
/// those derived values are cleared (kept only if a caller stored something
/// other than the auto value). The Soundex is recomputed at filter build.
pub fn migrate_dictionary_phonetics_to_v9(conn: &Connection) -> Result<(), String> {
    let auto_derived: Vec<i64> = {
        let mut stmt = conn
            .prepare(
                "SELECT id, term, phonetic_code FROM dictionary WHERE phonetic_code IS NOT NULL",
            )
            .map_err(|e| format!("Prepare v9 dictionary scan: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| format!("Query v9 dictionary scan: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Collect v9 dictionary scan: {e}"))?;
        rows.into_iter()
            .filter(|(_, term, code)| {
                crate::filter::soundex::soundex(term).as_deref() == Some(code)
            })
            .map(|(id, _, _)| id)
            .collect()
    };
    for id in auto_derived {
        conn.execute(
            "UPDATE dictionary SET phonetic_code = NULL WHERE id = ?1",
            params![id],
        )
        .map_err(|e| format!("Clear auto phonetic code (id {id}): {e}"))?;
    }
    Ok(())
}

pub fn migrate_drop_embeddings_to_v10(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS embeddings;
         DROP INDEX IF EXISTS idx_embeddings_meeting;",
    )
    .map_err(|e| format!("Drop embeddings table and index: {e}"))?;

    Ok(())
}

pub fn migrate_add_structured_summary_to_v11(conn: &Connection) -> Result<(), String> {
    conn.execute(
        "ALTER TABLE meetings ADD COLUMN structured_summary TEXT",
        [],
    )
    .map_err(|e| format!("Add structured_summary column: {e}"))?;
    Ok(())
}

/// v12: `speakers` table for persistent, cross-meeting speaker identities.
/// `segments.speaker` values of the form `spk:<id>` reference this table;
/// existing "me"/"them" segments are untouched.
pub fn migrate_add_speakers_to_v12(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(CREATE_SPEAKERS)
        .map_err(|e| format!("Create speakers table: {e}"))?;
    Ok(())
}

/// v13: multi-embedding speaker matching replaces the single running-mean
/// centroid. Every historical match attempt under the old thresholds
/// (0.65 similarity floor, 0.03 margin) failed in practice, so `speakers`
/// rows that no segment ever ended up referencing are purged first: they
/// are pure duplicate-name clutter, not identities worth carrying forward.
/// Surviving speakers with a centroid get it seeded as their first
/// `speaker_embeddings` row, so an existing enrollment isn't lost outright
/// even though the matcher will accumulate fresher, more representative
/// embeddings over time. Also adds `speakers.is_me`, guarded by a column
/// check: a database that just went through the v12 step above already has
/// it (`CREATE_SPEAKERS` includes it), so the `ALTER TABLE` only fires for
/// databases that were already at v12 before this column existed. Finally
/// creates `CREATE_SPEAKERS_IS_ME_INDEX`: this is also where a fresh
/// database picks it up, since `ensure_schema` runs every versioned step in
/// order starting from 0 rather than jumping straight to the latest schema.
/// Correct the old "never unload the transcription model" default.
///
/// `model_unload_timeout_minutes` shipped as 0, and `AppSettings::save` writes
/// every key, so an install that has saved settings once carries an explicit 0
/// that the app wrote from its own default rather than one the user picked.
/// Only an exact 0 is rewritten, so a stored 5, 15 or 60 was necessarily chosen
/// and survives. This runs once, as a migration, which is also how a Never
/// selected after the upgrade stays put: the schema version has already moved
/// past this step by then.
///
/// A user who had deliberately selected Never does lose it, once. That is the
/// accepted cost of the correction: the stored value cannot distinguish the
/// two cases.
pub fn migrate_model_unload_default_to_v14(conn: &Connection) -> Result<(), String> {
    conn.execute(
        "UPDATE settings SET value = '60' WHERE key = 'model_unload_timeout_minutes' AND value = '0'",
        [],
    )
    .map_err(|e| format!("Correct never-unload default: {e}"))?;
    Ok(())
}

/// Kyutai 1B was the default until this version, so a profile with no usable
/// model stored was running on it and stays on it. The lists are those of
/// that time and must not follow the catalogue.
pub fn keep_kyutai_in_v23(conn: &Connection) -> Result<(), String> {
    const KEYS: [&str; 3] = [
        "transcription_engine_id",
        "transcription_model_id",
        "transcription_backend_id",
    ];
    const KYUTAI_1B: [&str; 3] = ["kyutai", "stt-1b-en_fr", "candle"];
    const OTHER_MODELS: [[&str; 3]; 4] = [
        ["kyutai", "stt-2.6b-en", "candle"],
        ["whisper", "turbo", "whisper-rs"],
        ["parakeet", "parakeet-tdt-0.6b-v3", "onnx-ort"],
        ["apple-speech", "system-locale", "speech-analyzer"],
    ];

    let mut stored = KYUTAI_1B.map(String::from);
    for (key, id) in KEYS.into_iter().zip(&mut stored) {
        let row = conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                row.get::<_, String>(0)
            })
            .optional()
            .map_err(|e| format!("Read the stored model: {e}"))?;
        if let Some(value) = row.and_then(|row| serde_json::from_str::<String>(&row).ok())
            && !value.trim().is_empty()
        {
            *id = value.trim().to_string();
        }
    }
    let model = OTHER_MODELS
        .into_iter()
        .find(|model| stored == *model)
        .unwrap_or(KYUTAI_1B);
    for (key, id) in KEYS.into_iter().zip(model) {
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
            params![key, format!("\"{id}\"")],
        )
        .map_err(|e| format!("Keep the model of an existing profile: {e}"))?;
    }
    Ok(())
}

/// Whisper Turbo was the default until this version, so what a profile relied
/// on without storing it is stored now, resolved as that version did it. Rows
/// it could not read are left alone: it loaded no model with them either. A
/// missing row meant the default, an empty one the first choice of the engine.
/// The list is the catalogue of that time, that first choice first, and must
/// not follow the current one.
pub fn keep_whisper_in_v24(conn: &Connection) -> Result<(), String> {
    const KEYS: [&str; 3] = [
        "transcription_engine_id",
        "transcription_model_id",
        "transcription_backend_id",
    ];
    const WHISPER_TURBO: [&str; 3] = ["whisper", "turbo", "whisper-rs"];
    const MODELS: [[&str; 3]; 9] = [
        WHISPER_TURBO,
        ["whisper", "turbo-q5", "whisper-rs"],
        ["kyutai", "stt-1b-en_fr", "candle"],
        ["kyutai", "stt-2.6b-en", "candle"],
        ["parakeet", "parakeet-tdt-0.6b-v3", "onnx-ort"],
        ["parakeet", "parakeet-ultra", "onnx-ort"],
        ["cohere", "transcribe-2.0-nano", "onnx-ort"],
        ["gigaam", "gigaam-v4-e2e-rnnt", "onnx-ort"],
        ["apple-speech", "system-locale", "speech-analyzer"],
    ];

    let mut stored = WHISPER_TURBO.map(String::from);
    for (key, id) in KEYS.into_iter().zip(&mut stored) {
        let row = conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                row.get::<_, String>(0)
            })
            .optional()
            .map_err(|e| format!("Read the stored model: {e}"))?;
        if let Some(row) = row {
            let Ok(value) = serde_json::from_str::<String>(&row) else {
                return Ok(());
            };
            *id = value.trim().to_string();
        }
    }
    if stored[0].is_empty() {
        stored[0] = WHISPER_TURBO[0].to_string();
    }
    let model = MODELS
        .into_iter()
        .find(|model| {
            stored
                .iter()
                .zip(model)
                .all(|(id, known)| id.is_empty() || id == known)
        })
        .unwrap_or(WHISPER_TURBO);
    for (key, id) in KEYS.into_iter().zip(model) {
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
            params![key, format!("\"{id}\"")],
        )
        .map_err(|e| format!("Keep the model of an existing profile: {e}"))?;
    }
    Ok(())
}

pub fn migrate_snippets_to_v15(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(CREATE_SNIPPETS)
        .map_err(|e| format!("Create snippets table: {e}"))?;
    Ok(())
}

/// Where a trigger counts. Existing ones only ever counted at the start.
pub fn migrate_snippets_to_v20(conn: &Connection) -> Result<(), String> {
    conn.execute(
        "ALTER TABLE snippets ADD COLUMN placement TEXT NOT NULL DEFAULT 'start'
         CHECK (placement IN ('start', 'anywhere'))",
        [],
    )
    .map_err(|e| format!("Snippet placement migration: {e}"))?;
    Ok(())
}

pub fn migrate_speaker_embeddings_to_v13(conn: &Connection) -> Result<(), String> {
    conn.execute(
        "DELETE FROM speakers WHERE id NOT IN (
            SELECT DISTINCT CAST(substr(speaker, 5) AS INTEGER)
            FROM segments WHERE speaker LIKE 'spk:%'
        )",
        [],
    )
    .map_err(|e| format!("Purge orphaned speakers: {e}"))?;

    if !speakers_has_is_me_column(conn)? {
        conn.execute(
            "ALTER TABLE speakers ADD COLUMN is_me INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(|e| format!("Add is_me column: {e}"))?;
    }

    conn.execute_batch(CREATE_SPEAKER_EMBEDDINGS)
        .map_err(|e| format!("Create speaker_embeddings table: {e}"))?;
    conn.execute_batch(CREATE_SPEAKER_EMBEDDINGS_INDEX)
        .map_err(|e| format!("Create speaker_embeddings index: {e}"))?;
    conn.execute_batch(CREATE_SPEAKERS_IS_ME_INDEX)
        .map_err(|e| format!("Create speakers is_me unique index: {e}"))?;

    conn.execute(
        "INSERT INTO speaker_embeddings (speaker_id, meeting_id, embedding, speech_seconds, created_at)
         SELECT id, NULL, centroid, 0.0, last_seen_at FROM speakers WHERE centroid IS NOT NULL",
        [],
    )
    .map_err(|e| format!("Seed speaker_embeddings from centroids: {e}"))?;

    Ok(())
}

fn speakers_has_is_me_column(conn: &Connection) -> Result<bool, String> {
    let mut stmt = conn
        .prepare("PRAGMA table_info(speakers)")
        .map_err(|e| format!("Prepare speakers table_info: {e}"))?;
    let has_column = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| format!("Query speakers table_info: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Collect speakers table_info: {e}"))?
        .iter()
        .any(|name| name == "is_me");
    Ok(has_column)
}

fn parse_datetime(value: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(value)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| format!("Parse datetime '{value}': {e}"))
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, params};

    use super::{
        CREATE_EMBEDDINGS, CREATE_EMBEDDINGS_INDEX, CREATE_MEETINGS_V1, CREATE_SETTINGS,
        CREATE_TEXT_SEARCH_V1, SCHEMA_V2, create_dictation_entries, create_schema_version,
        create_segments, create_segments_index,
    };
    use crate::db::Database;
    use tempfile::TempDir;

    #[test]
    fn fresh_db_creation() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");
        let db = Database::open(&db_path).unwrap();
        // Verify tables exist by doing basic operations
        db.get_all_settings().unwrap();
        db.list_meetings().unwrap();
        db.list_dictation_entries(10).unwrap();
    }

    #[test]
    fn idempotent_schema_rerun() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");
        // Open twice — second open should not fail
        let _db1 = Database::open(&db_path).unwrap();
        let db2 = Database::open(&db_path).unwrap();
        db2.get_all_settings().unwrap();
    }

    #[test]
    fn fresh_db_no_embeddings_table() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");
        let db = Database::open(&db_path).unwrap();

        let conn = db.conn.lock().unwrap();
        let table_exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='embeddings'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            !table_exists,
            "Fresh database should not have embeddings table in schema v10"
        );

        let index_exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='index' AND name='idx_embeddings_meeting'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            !index_exists,
            "Fresh database should not have idx_embeddings_meeting index in schema v10"
        );
    }

    #[test]
    fn v9_embeddings_migrate_to_v10_schema() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");

        // Minimal v9-era fixture: only the tables the v10 step touches, plus a
        // v3-shaped meetings table to mirror a real v9 database.
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(&create_schema_version()).unwrap();
        conn.execute_batch(&super::create_meetings_v3()).unwrap();
        conn.execute_batch(&create_segments()).unwrap();
        conn.execute_batch(&create_segments_index()).unwrap();
        // A real v9 database has already been through the v7 migration.
        conn.execute("ALTER TABLE segments ADD COLUMN speaker TEXT", [])
            .unwrap();
        conn.execute_batch(&create_dictation_entries()).unwrap();
        conn.execute_batch(CREATE_SETTINGS).unwrap();
        conn.execute_batch(&super::create_text_search()).unwrap();
        conn.execute_batch(CREATE_EMBEDDINGS).unwrap();
        conn.execute_batch(CREATE_EMBEDDINGS_INDEX).unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (9)", [])
            .unwrap();
        conn.execute(
            "INSERT INTO meetings (id, title, started_at, ended_at, duration_seconds, transcription_profile, recording_sessions, summary, summary_is_stale, summary_model, summary_generated_at, edited_transcript)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                "test-meeting",
                "Test Meeting",
                "2026-03-01T10:00:00Z",
                "2026-03-01T10:10:00Z",
                600.0,
                r#"{"engine_id":"parakeet","engine_label":"Parakeet","model_id":"parakeet-tdt-0.6b-v2","model_label":"Parakeet TDT 0.6B v2","backend_id":"ort","backend_label":"ONNX Runtime"}"#,
                "[]",
                None::<String>,
                0,
                None::<String>,
                None::<String>,
                None::<String>,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO embeddings (meeting_id, chunk_text, embedding, model_name, dimensions, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "test-meeting",
                "Sample chunk",
                vec![0u8; 512],
                "test-model",
                512,
                "2026-03-01T10:00:00Z",
            ],
        )
        .unwrap();
        drop(conn);

        let db = Database::open(&db_path).unwrap();

        let conn = db.conn.lock().unwrap();
        let table_exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='embeddings'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            !table_exists,
            "v9 database with embeddings should have table dropped after v10 migration"
        );

        let index_exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='index' AND name='idx_embeddings_meeting'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            !index_exists,
            "v9 database should have idx_embeddings_meeting dropped after v10 migration"
        );

        let meeting_exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='meetings'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            meeting_exists,
            "meetings table should still exist after v10 migration"
        );
    }

    #[test]
    fn v10_migrate_to_v11_adds_structured_summary_column() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(&create_schema_version()).unwrap();
        conn.execute_batch(&super::create_meetings_v3()).unwrap();
        conn.execute_batch(&create_segments()).unwrap();
        conn.execute_batch(&create_segments_index()).unwrap();
        // A real v10 database has already been through the v7 migration.
        conn.execute("ALTER TABLE segments ADD COLUMN speaker TEXT", [])
            .unwrap();
        conn.execute_batch(&create_dictation_entries()).unwrap();
        conn.execute_batch(CREATE_SETTINGS).unwrap();
        conn.execute_batch(&super::create_text_search()).unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (10)", [])
            .unwrap();
        drop(conn);

        let db = Database::open(&db_path).unwrap();
        let conn = db.conn.lock().unwrap();
        let columns: Vec<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(meetings)").unwrap();
            stmt.query_map([], |row| row.get(1))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert!(
            columns.iter().any(|column| column == "structured_summary"),
            "v11 migration should add structured_summary column"
        );
    }

    #[test]
    fn v14_migrate_to_v15_adds_snippets_table() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(&create_schema_version()).unwrap();
        conn.execute_batch(CREATE_SETTINGS).unwrap();
        // Every real v14 database has a meetings and a dictation table, and
        // later migrations alter them.
        conn.execute_batch(&super::create_meetings_v3()).unwrap();
        conn.execute_batch(&create_dictation_entries()).unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (14)", [])
            .unwrap();
        drop(conn);

        let db = Database::open(&db_path).unwrap();
        let conn = db.conn.lock().unwrap();
        let table_exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='snippets'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(table_exists, "v15 migration should add snippets table");

        let has_trigger_key: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('snippets') WHERE name = 'trigger_key'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            has_trigger_key,
            "v15 snippets table should carry the folded trigger_key column"
        );
    }

    /// SOU-333: a dictation written before both versions were kept stays
    /// readable and searchable, with nothing invented for its rewrite.
    #[test]
    fn v18_migrate_to_v19_keeps_dictations_and_adds_rewrite_columns() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(&create_schema_version()).unwrap();
        conn.execute_batch(CREATE_SETTINGS).unwrap();
        conn.execute_batch(&create_dictation_entries()).unwrap();
        conn.execute_batch(&super::create_text_search()).unwrap();
        // Every real v18 database has the snippets a later migration alters.
        conn.execute_batch(super::CREATE_SNIPPETS).unwrap();
        conn.execute(
            "INSERT INTO dictation_entries (id, text, timestamp)
             VALUES ('old', 'Phrase d''avant la migration', '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO text_search (content, source_type, source_id)
             VALUES ('Phrase d''avant la migration', 'dictation', 'old')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (18)", [])
            .unwrap();
        drop(conn);

        let db = Database::open(&db_path).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            let stored: (String, String) = conn
                .query_row(
                    "SELECT text, timestamp FROM dictation_entries WHERE id = 'old'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                stored,
                (
                    "Phrase d'avant la migration".to_string(),
                    "2026-01-01T00:00:00Z".to_string()
                )
            );
            for column in [
                "raw_text",
                "polish_outcome",
                "polish_reason",
                "polish_style",
                "polish_provider",
                "polish_duration_ms",
            ] {
                let value: Option<String> = conn
                    .query_row(
                        &format!("SELECT {column} FROM dictation_entries WHERE id = 'old'"),
                        [],
                        |row| row.get(0),
                    )
                    .unwrap_or_else(|e| panic!("v19 must add {column}: {e}"));
                assert_eq!(value, None, "{column} of an old row stays NULL");
            }
            let version: i64 = conn
                .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(version, super::SCHEMA_VERSION);
        }
        assert_eq!(db.search_text("migration", 20).unwrap().len(), 1);
    }

    /// SOU-338 AC5: a snippet saved before the choice existed keeps its text
    /// and still only counts at the start.
    #[test]
    fn v19_migrate_to_v20_keeps_snippets_counting_at_the_start() {
        use crate::snippets::SnippetPlacement;

        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(&create_schema_version()).unwrap();
        conn.execute_batch(CREATE_SETTINGS).unwrap();
        conn.execute_batch(super::CREATE_SNIPPETS).unwrap();
        conn.execute(
            "INSERT INTO snippets (trigger, trigger_key, expansion, created_at)
             VALUES ('Signature été', 'signature ete', '  Bien à vous,' || char(10), '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (19)", [])
            .unwrap();
        drop(conn);

        let db = Database::open(&db_path).unwrap();
        let snippets = db.list_snippets().unwrap();
        assert_eq!(snippets.len(), 1);
        assert_eq!(snippets[0].trigger, "Signature été");
        assert_eq!(snippets[0].expansion, "  Bien à vous,\n");
        assert_eq!(snippets[0].created_at, "2026-01-01T00:00:00Z");
        assert_eq!(snippets[0].placement, SnippetPlacement::Start);
        assert!(
            db.add_snippet("SIGNATURE ETE", "x", SnippetPlacement::Anywhere)
                .is_err()
        );
    }

    /// SOU-119: the verdict column is added by a plain ALTER, and existing
    /// meetings keep their row with a NULL value. No value is computed from
    /// the table, which is how the v3 migration went wrong (SOU-076).
    #[test]
    fn v15_migrate_to_v16_adds_system_audio_column() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(&create_schema_version()).unwrap();
        conn.execute_batch(CREATE_SETTINGS).unwrap();
        conn.execute_batch(&super::create_meetings_v3()).unwrap();
        conn.execute_batch(&create_dictation_entries()).unwrap();
        // Every real v15 database has the snippets a later migration alters.
        conn.execute_batch(super::CREATE_SNIPPETS).unwrap();
        conn.execute(
            "INSERT INTO meetings (
                id, title, started_at, ended_at, duration_seconds,
                transcription_profile, recording_sessions, summary_is_stale
             ) VALUES ('old', 'Before v16', '2026-01-01T00:00:00Z', NULL, 12.0, '{}', '[]', 0)",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (15)", [])
            .unwrap();
        drop(conn);

        let db = Database::open(&db_path).unwrap();
        let conn = db.conn.lock().unwrap();
        let has_column: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('meetings') WHERE name = 'system_audio'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(has_column, "v16 migration should add system_audio column");

        let value: Option<String> = conn
            .query_row(
                "SELECT system_audio FROM meetings WHERE id = 'old'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            value.is_none(),
            "a pre-v16 meeting must stay unknown, not be given an invented verdict"
        );
    }

    #[test]
    fn v11_migrate_to_v12_adds_speakers_table() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");

        // Minimal v11-era fixture: meetings v3 shape plus the structured_summary
        // column v11 added, no speakers table yet.
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(&create_schema_version()).unwrap();
        conn.execute_batch(&super::create_meetings_v3()).unwrap();
        conn.execute(
            "ALTER TABLE meetings ADD COLUMN structured_summary TEXT",
            [],
        )
        .unwrap();
        conn.execute_batch(&create_segments()).unwrap();
        conn.execute_batch(&create_segments_index()).unwrap();
        // A real v11 database has already been through the v7 migration.
        conn.execute("ALTER TABLE segments ADD COLUMN speaker TEXT", [])
            .unwrap();
        conn.execute_batch(&create_dictation_entries()).unwrap();
        conn.execute_batch(CREATE_SETTINGS).unwrap();
        conn.execute_batch(&super::create_text_search()).unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (11)", [])
            .unwrap();
        drop(conn);

        let db = Database::open(&db_path).unwrap();

        let conn = db.conn.lock().unwrap();
        let table_exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='speakers'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            table_exists,
            "v12 migration should create the speakers table"
        );

        let columns: Vec<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(speakers)").unwrap();
            stmt.query_map([], |row| row.get(1))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        for expected in [
            "id",
            "name",
            "centroid",
            "embedding_count",
            "created_at",
            "last_seen_at",
        ] {
            assert!(
                columns.iter().any(|column| column == expected),
                "speakers table should have column {expected}"
            );
        }
    }

    #[test]
    fn v14_corrects_only_a_stored_never_unload() {
        let dir = TempDir::new().unwrap();
        let conn = Connection::open(dir.path().join("test.db")).unwrap();
        conn.execute_batch(CREATE_SETTINGS).unwrap();
        for (key, value) in [
            ("model_unload_timeout_minutes", "0"),
            ("other_setting", "0"),
        ] {
            conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)",
                rusqlite::params![key, value],
            )
            .unwrap();
        }

        super::migrate_model_unload_default_to_v14(&conn).unwrap();

        let corrected: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'model_unload_timeout_minutes'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(corrected, "60");

        let untouched: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'other_setting'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(untouched, "0", "the migration must key on the setting name");
    }

    #[test]
    fn v14_leaves_a_chosen_unload_timeout_alone() {
        for chosen in ["5", "15", "60"] {
            let dir = TempDir::new().unwrap();
            let conn = Connection::open(dir.path().join("test.db")).unwrap();
            conn.execute_batch(CREATE_SETTINGS).unwrap();
            conn.execute(
                "INSERT INTO settings (key, value) VALUES ('model_unload_timeout_minutes', ?1)",
                rusqlite::params![chosen],
            )
            .unwrap();

            super::migrate_model_unload_default_to_v14(&conn).unwrap();

            let value: String = conn
                .query_row(
                    "SELECT value FROM settings WHERE key = 'model_unload_timeout_minutes'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(value, chosen);
        }
    }

    #[test]
    fn v12_migrate_to_v13_purges_orphans_and_seeds_embeddings() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");

        // Minimal v12-era fixture: meetings v3 shape with structured_summary,
        // segments referencing one of two speakers, and the v12 speakers
        // table (with a centroid) but no speaker_embeddings table yet.
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(&create_schema_version()).unwrap();
        conn.execute_batch(&super::create_meetings_v3()).unwrap();
        conn.execute(
            "ALTER TABLE meetings ADD COLUMN structured_summary TEXT",
            [],
        )
        .unwrap();
        conn.execute_batch(&create_segments()).unwrap();
        conn.execute_batch(&create_segments_index()).unwrap();
        // A real v12 database has already been through the v7 migration.
        conn.execute("ALTER TABLE segments ADD COLUMN speaker TEXT", [])
            .unwrap();
        conn.execute_batch(&create_dictation_entries()).unwrap();
        conn.execute_batch(CREATE_SETTINGS).unwrap();
        conn.execute_batch(&super::create_text_search()).unwrap();
        conn.execute_batch(super::CREATE_SPEAKERS).unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (12)", [])
            .unwrap();

        conn.execute(
            "INSERT INTO meetings (id, title, started_at, ended_at, duration_seconds, transcription_profile, recording_sessions, summary, summary_is_stale, summary_model, summary_generated_at, edited_transcript)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                "m1",
                "Meeting",
                "2026-03-01T10:00:00Z",
                "2026-03-01T10:10:00Z",
                600.0,
                r#"{"engine_id":"parakeet","engine_label":"Parakeet","model_id":"parakeet-tdt-0.6b-v2","model_label":"Parakeet TDT 0.6B v2","backend_id":"ort","backend_label":"ONNX Runtime"}"#,
                "[]",
                None::<String>,
                0,
                None::<String>,
                None::<String>,
                None::<String>,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO segments (meeting_id, text, start_time, end_time, is_final, language, confidence, sort_order, speaker)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params!["m1", "Hello", 0.0, 1.0, 1, Some("en"), None::<f32>, 0, "spk:1"],
        )
        .unwrap();

        let now = "2026-03-01T10:00:00Z";
        // Speaker 1 is referenced by a segment and has a centroid: it must
        // survive and get that centroid seeded as an embedding.
        conn.execute(
            "INSERT INTO speakers (id, name, centroid, embedding_count, created_at, last_seen_at) VALUES (1, 'Alice', ?1, 3, ?2, ?2)",
            params![vec![0u8; 1024], now],
        )
        .unwrap();
        // Speaker 2 has no segment referencing it: orphaned, must be purged.
        conn.execute(
            "INSERT INTO speakers (id, name, centroid, embedding_count, created_at, last_seen_at) VALUES (2, 'Orphan', NULL, 0, ?1, ?1)",
            params![now],
        )
        .unwrap();
        drop(conn);

        let db = Database::open(&db_path).unwrap();
        let conn = db.conn.lock().unwrap();

        let speaker_ids: Vec<i64> = {
            let mut stmt = conn.prepare("SELECT id FROM speakers ORDER BY id").unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            speaker_ids,
            vec![1],
            "orphaned speaker 2 must be purged, referenced speaker 1 kept"
        );

        let table_exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='speaker_embeddings'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            table_exists,
            "v13 migration should create speaker_embeddings"
        );

        let seeded_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM speaker_embeddings WHERE speaker_id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            seeded_count, 1,
            "surviving speaker with a centroid should get one seeded embedding"
        );

        let is_me: i64 = conn
            .query_row("SELECT is_me FROM speakers WHERE id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(is_me, 0, "is_me should default to 0");
    }

    #[test]
    fn v12_speakers_without_is_me_column_migrate_to_v13_add_it() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");

        // A real v12 database predating this column: the speakers table has
        // the pre-v13 shape (no is_me), unlike super::CREATE_SPEAKERS which
        // already includes it.
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(&create_schema_version()).unwrap();
        conn.execute_batch(&super::create_meetings_v3()).unwrap();
        conn.execute(
            "ALTER TABLE meetings ADD COLUMN structured_summary TEXT",
            [],
        )
        .unwrap();
        conn.execute_batch(&create_segments()).unwrap();
        conn.execute_batch(&create_segments_index()).unwrap();
        conn.execute("ALTER TABLE segments ADD COLUMN speaker TEXT", [])
            .unwrap();
        conn.execute_batch(&create_dictation_entries()).unwrap();
        conn.execute_batch(CREATE_SETTINGS).unwrap();
        conn.execute_batch(&super::create_text_search()).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS speakers (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                centroid BLOB,
                embedding_count INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                last_seen_at TEXT NOT NULL
            );",
        )
        .unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (12)", [])
            .unwrap();

        let now = "2026-03-01T10:00:00Z";
        conn.execute(
            "INSERT INTO speakers (id, name, centroid, embedding_count, created_at, last_seen_at) VALUES (1, 'Alice', NULL, 0, ?1, ?1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO meetings (id, title, started_at, ended_at, duration_seconds, transcription_profile, recording_sessions, summary, summary_is_stale, summary_model, summary_generated_at, edited_transcript)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                "m1",
                "Meeting",
                now,
                now,
                600.0,
                r#"{"engine_id":"parakeet","engine_label":"Parakeet","model_id":"parakeet-tdt-0.6b-v2","model_label":"Parakeet TDT 0.6B v2","backend_id":"ort","backend_label":"ONNX Runtime"}"#,
                "[]",
                None::<String>,
                0,
                None::<String>,
                None::<String>,
                None::<String>,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO segments (meeting_id, text, start_time, end_time, is_final, language, confidence, sort_order, speaker)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params!["m1", "Hello", 0.0, 1.0, 1, Some("en"), None::<f32>, 0, "spk:1"],
        )
        .unwrap();
        drop(conn);

        let db = Database::open(&db_path).unwrap();
        let conn = db.conn.lock().unwrap();

        let columns: Vec<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(speakers)").unwrap();
            stmt.query_map([], |row| row.get(1))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert!(
            columns.iter().any(|column| column == "is_me"),
            "v13 migration should add is_me to a v12 speakers table missing it"
        );

        let is_me: i64 = conn
            .query_row("SELECT is_me FROM speakers WHERE id = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(is_me, 0, "is_me should default to 0 for existing rows");
    }

    #[test]
    fn v2_meetings_migrate_to_v3_schema() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("test.db");

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(&create_schema_version()).unwrap();
        conn.execute_batch(CREATE_MEETINGS_V1).unwrap();
        conn.execute_batch(&create_segments()).unwrap();
        conn.execute_batch(&create_segments_index()).unwrap();
        conn.execute_batch(&create_dictation_entries()).unwrap();
        conn.execute_batch(CREATE_SETTINGS).unwrap();
        conn.execute_batch(CREATE_TEXT_SEARCH_V1).unwrap();
        conn.execute_batch(CREATE_EMBEDDINGS).unwrap();
        conn.execute_batch(CREATE_EMBEDDINGS_INDEX).unwrap();
        conn.execute_batch(SCHEMA_V2[0]).unwrap();
        conn.execute("INSERT INTO schema_version (version) VALUES (2)", [])
            .unwrap();
        conn.execute(
            "INSERT INTO meetings (id, title, started_at, ended_at, duration_seconds, engine, transcription_profile, summary, summary_model, summary_generated_at, edited_transcript)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                "legacy-meeting",
                "Legacy Meeting",
                "2026-03-01T10:00:00Z",
                "2026-03-01T10:10:00Z",
                600.0,
                "Custom Engine",
                None::<String>,
                Some("Old summary"),
                Some("qwen"),
                Some("2026-03-01T10:11:00Z"),
                None::<String>,
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO segments (meeting_id, text, start_time, end_time, is_final, language, confidence, sort_order)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params!["legacy-meeting", "Hello", 0.0, 1.0, 1, Some("en"), None::<f32>, 0],
        )
        .unwrap();
        drop(conn);

        let db = Database::open(&db_path).unwrap();
        let meeting = db.load_meeting("legacy-meeting").unwrap();
        assert_eq!(meeting.transcription_profile.engine_label, "Custom Engine");
        assert_eq!(meeting.recording_sessions.len(), 1);
        assert_eq!(meeting.recording_sessions[0].end_segment_index, 1);
        assert!(!meeting.summary_is_stale);
        // v8 chain ran on the same open: pre-v8 rows read back cleanly.
        assert_eq!(meeting.calendar_event_id, None);
        assert!(meeting.participants.is_empty());

        let conn = db.conn.lock().unwrap();
        let columns: Vec<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(meetings)").unwrap();
            stmt.query_map([], |row| row.get(1))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert!(!columns.iter().any(|column| column == "engine"));
        assert!(columns.iter().any(|column| column == "recording_sessions"));
        assert!(columns.iter().any(|column| column == "summary_is_stale"));
        assert!(columns.iter().any(|column| column == "calendar_event_id"));
        assert!(columns.iter().any(|column| column == "participants"));
    }

    /// What step `.0` changes, as a query that is true once it ran. `.1` puts
    /// in place what a step needs to have something to change.
    const STEPS: [(i64, &str, &str); super::SCHEMA_VERSION as usize] = [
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
        (
            22,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('dictionary_unreviewed')",
        ),
        (
            23,
            "PRAGMA user_version = 0",
            "SELECT COUNT(*) FROM settings WHERE key='transcription_engine_id' AND value='\"kyutai\"'",
        ),
        (
            24,
            "PRAGMA user_version = 0; UPDATE schema_version SET version = 23",
            "SELECT COUNT(*) FROM settings WHERE key='transcription_engine_id' AND value='\"whisper\"'",
        ),
        (
            25,
            "",
            "SELECT COUNT(*) FROM pragma_table_info('file_transcripts')",
        ),
    ];

    /// Makes the step to `version` fail once all its changes are written.
    fn fail_step(conn: &Connection, version: i64) {
        conn.execute_batch(&format!(
            "CREATE TRIGGER fail_insert BEFORE INSERT ON schema_version
             WHEN NEW.version = {version} BEGIN SELECT RAISE(ABORT, 'step stopped'); END;
             CREATE TRIGGER fail_update BEFORE UPDATE ON schema_version
             WHEN NEW.version = {version} BEGIN SELECT RAISE(ABORT, 'step stopped'); END;"
        ))
        .unwrap();
    }

    fn let_steps_pass(conn: &Connection) {
        conn.execute_batch("DROP TRIGGER fail_insert; DROP TRIGGER fail_update;")
            .unwrap();
    }

    fn stored_version(conn: &Connection) -> i64 {
        conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn stored_schema(path: &std::path::Path) -> Vec<(String, String, Option<String>)> {
        let conn = Connection::open(path).unwrap();
        let mut stmt = conn
            .prepare("SELECT type, name, sql FROM sqlite_master ORDER BY type, name")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    const KYUTAI_1B: [&str; 3] = ["kyutai", "stt-1b-en_fr", "candle"];
    const WHISPER_TURBO: [&str; 3] = ["whisper", "turbo", "whisper-rs"];
    const COHERE_NANO: [&str; 3] = ["cohere", "transcribe-2.0-nano", "onnx-ort"];
    const MODEL_KEYS: [&str; 3] = [
        "transcription_engine_id",
        "transcription_model_id",
        "transcription_backend_id",
    ];

    fn selected_model(db: &Database) -> [String; 3] {
        let settings = crate::settings::AppSettings::load_read_only(db).unwrap();
        [
            settings.transcription_engine_id,
            settings.transcription_model_id,
            settings.transcription_backend_id,
        ]
    }

    /// The database of an app at `version` that stored `rows` as its model.
    fn older_database(path: &std::path::Path, version: i64, rows: [Option<&str>; 3]) {
        let db = Database::open(path).unwrap();
        for (key, value) in MODEL_KEYS.into_iter().zip(rows) {
            match value {
                Some(value) => db
                    .set_setting(key, &serde_json::to_string(value).unwrap())
                    .unwrap(),
                None => db.delete_setting(key).unwrap(),
            }
        }
        db.conn
            .lock()
            .unwrap()
            .execute_batch(&format!(
                "UPDATE schema_version SET version = {version}; PRAGMA user_version = 0;"
            ))
            .unwrap();
    }

    // SOU-427: the default of a new profile no language has decided for.
    #[test]
    fn a_new_profile_starts_on_nano_and_stays_there() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.db");
        for _ in 0..2 {
            assert_eq!(selected_model(&Database::open(&path).unwrap()), COHERE_NANO);
        }
    }

    // A first launch interrupted while the database was created leaves no
    // model to keep.
    #[test]
    fn a_new_profile_interrupted_at_any_step_still_starts_on_nano() {
        for version in 1..=super::SCHEMA_VERSION {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("test.db");
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&create_schema_version()).unwrap();
            fail_step(&conn, version);
            assert!(Database::open(&path).is_err(), "v{version}");
            let_steps_pass(&conn);
            for _ in 0..2 {
                assert_eq!(
                    selected_model(&Database::open(&path).unwrap()),
                    COHERE_NANO,
                    "v{version}"
                );
            }
        }
    }

    // SOU-371 AC2, AC3
    #[test]
    fn an_existing_profile_keeps_the_model_it_used() {
        let english = ["kyutai", "stt-2.6b-en", "candle"];
        let parakeet = ["parakeet", "parakeet-tdt-0.6b-v3", "onnx-ort"];
        let cases = [
            ([None; 3], KYUTAI_1B),
            ([Some(""); 3], KYUTAI_1B),
            ([Some(" "), None, None], KYUTAI_1B),
            ([Some("kyutai"), None, None], KYUTAI_1B),
            ([Some("retired-engine"), None, None], KYUTAI_1B),
            (
                [Some("whisper"), Some("turbo"), Some("ctranslate2")],
                KYUTAI_1B,
            ),
            (KYUTAI_1B.map(Some), KYUTAI_1B),
            ([Some("kyutai"), Some("stt-2.6b-en"), None], english),
            (english.map(Some), english),
            (parakeet.map(Some), parakeet),
            (WHISPER_TURBO.map(Some), WHISPER_TURBO),
        ];
        for (rows, expected) in cases {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("test.db");
            older_database(&path, 22, rows);
            for _ in 0..2 {
                assert_eq!(
                    selected_model(&Database::open(&path).unwrap()),
                    expected,
                    "{rows:?}"
                );
            }
        }
    }

    #[test]
    fn a_v24_history_is_unchanged_and_takes_audio_files() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.db");
        let history = |db: &Database| {
            let read = |text: &str| {
                let found = db.search_text(text, 10).unwrap();
                found
                    .into_iter()
                    .map(|hit| hit.source_id)
                    .collect::<Vec<_>>()
            };
            (
                serde_json::to_value(db.load_meeting("m1").unwrap()).unwrap(),
                format!("{:?}", db.list_dictation_entries(10).unwrap()),
                read("segment"),
                read("fournisseur"),
                db.get_all_settings().unwrap(),
            )
        };
        let before = {
            let db = Database::open(&path).unwrap();
            db.save_meeting(&crate::test_helpers::fixtures::sample_meeting("m1"))
                .unwrap();
            db.add_dictation_entry("d1", "relancer le fournisseur", "2026-12-01T09:00:00Z")
                .unwrap();
            let before = history(&db);
            db.conn
                .lock()
                .unwrap()
                .execute_batch(
                    "DROP TABLE file_transcripts; UPDATE schema_version SET version = 24;
                     PRAGMA user_version = 24;",
                )
                .unwrap();
            before
        };
        assert_eq!((before.2.len(), before.3.len()), (1, 1));

        let db = Database::open(&path).unwrap();
        assert_eq!(
            stored_version(&db.conn.lock().unwrap()),
            super::SCHEMA_VERSION
        );
        assert_eq!(history(&db), before);
        let transcript = crate::db::file_transcripts::FileTranscript {
            id: "f1".into(),
            file_name: "Entretien.m4a".into(),
            duration_seconds: 61.0,
            text: "bonjour".into(),
            timestamp: "2026-12-02T09:00:00Z".into(),
        };
        db.add_file_transcript(&transcript, || true).unwrap();
        assert_eq!(db.list_file_transcripts().unwrap().len(), 1);
        assert_eq!(history(&db), before);
    }

    // SOU-427 AC6: what v23 ran on, including what it made of missing,
    // partial and unreadable rows.
    #[test]
    fn a_v23_profile_keeps_the_model_it_ran_on() {
        let english = ["kyutai", "stt-2.6b-en", "candle"];
        let q5 = ["whisper", "turbo-q5", "whisper-rs"];
        let ultra = ["parakeet", "parakeet-ultra", "onnx-ort"];
        let v3 = ["parakeet", "parakeet-tdt-0.6b-v3", "onnx-ort"];
        let gigaam = ["gigaam", "gigaam-v4-e2e-rnnt", "onnx-ort"];
        let mut cases = vec![
            ([None; 3], WHISPER_TURBO),
            ([Some(""); 3], WHISPER_TURBO),
            ([Some(" "), None, None], WHISPER_TURBO),
            ([Some(""), Some("turbo-q5"), Some("")], q5),
            ([None, Some("turbo-q5"), None], q5),
            ([Some("whisper"), None, None], WHISPER_TURBO),
            ([Some(" whisper "), Some(" turbo-q5 "), None], q5),
            ([Some("kyutai"), Some(""), Some("")], KYUTAI_1B),
            ([Some("parakeet"), Some(""), Some("")], v3),
            ([Some("parakeet"), Some("parakeet-ultra"), Some("")], ultra),
            ([Some("cohere"), Some(""), Some("")], COHERE_NANO),
            ([Some("gigaam"), Some(""), Some("")], gigaam),
            ([Some("kyutai"), None, None], WHISPER_TURBO),
            ([Some("parakeet"), None, None], WHISPER_TURBO),
            (
                [Some("parakeet"), Some("parakeet-ultra"), None],
                WHISPER_TURBO,
            ),
            ([Some("cohere"), None, None], WHISPER_TURBO),
            ([Some("gigaam"), None, Some("")], WHISPER_TURBO),
            ([Some("retired-engine"), None, None], WHISPER_TURBO),
            ([Some("parakeet"), Some("turbo"), None], WHISPER_TURBO),
            (
                [Some("whisper"), Some("turbo-q5"), Some("ctranslate2")],
                WHISPER_TURBO,
            ),
        ];
        for model in [
            KYUTAI_1B,
            english,
            WHISPER_TURBO,
            q5,
            ultra,
            v3,
            COHERE_NANO,
            gigaam,
        ] {
            cases.push((model.map(Some), model));
        }
        for (rows, expected) in cases {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("test.db");
            older_database(&path, 23, rows);
            for _ in 0..2 {
                let db = Database::open(&path).unwrap();
                assert_eq!(selected_model(&db), expected, "{rows:?}");
                for (key, value) in MODEL_KEYS.into_iter().zip(expected) {
                    let stored = db.get_setting(key).unwrap();
                    assert_eq!(stored, Some(format!("\"{value}\"")), "{rows:?}");
                }
            }
        }
    }

    #[test]
    fn a_v23_profile_with_an_unreadable_model_is_left_alone() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.db");
        older_database(&path, 23, [None; 3]);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "INSERT INTO settings (key, value) VALUES ('transcription_engine_id', 'whisper')",
                [],
            )
            .unwrap();
        let db = Database::open(&path).unwrap();
        assert!(crate::settings::AppSettings::load(&db).is_err());
        assert_eq!(
            MODEL_KEYS.map(|key| db.get_setting(key).unwrap()),
            [Some("whisper".into()), None, None]
        );
    }

    // SOU-371 AC2: whether this Mac can run it is not decided here.
    #[test]
    fn an_existing_profile_on_apple_speech_keeps_its_rows() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("test.db");
        let apple = ["apple-speech", "system-locale", "speech-analyzer"];
        for version in [22, 23] {
            older_database(&path, version, apple.map(Some));
            let db = Database::open(&path).unwrap();
            for (key, value) in MODEL_KEYS.into_iter().zip(apple) {
                assert_eq!(db.get_setting(key).unwrap(), Some(format!("\"{value}\"")));
            }
        }
    }

    // SOU-371 AC2: a profile older than the database has no version to tell
    // it from a new one, only the files it left.
    #[test]
    fn a_profile_older_than_the_database_stays_on_kyutai() {
        for (file, content) in [
            ("settings.json", r#"{"auto_paste":true}"#),
            ("dictation_history.json", r#"{"entries":[]}"#),
            ("meetings/notes.txt", ""),
        ] {
            let dir = TempDir::new().unwrap();
            let file = dir.path().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, content).unwrap();
            let path = dir.path().join("test.db");
            for _ in 0..2 {
                assert_eq!(
                    selected_model(&Database::open(&path).unwrap()),
                    KYUTAI_1B,
                    "{file:?}"
                );
            }
        }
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
            conn.execute_batch(&super::create_schema_version()).unwrap();
            if !seed.is_empty() {
                // Stop one step earlier, where the seeded table exists.
                fail_step(&conn, version - 1);
                assert!(Database::open(&path).is_err());
                let_steps_pass(&conn);
                conn.execute_batch(seed).unwrap();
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
                    let conn = db.conn.lock().unwrap();
                    assert_eq!(stored_version(&conn), super::SCHEMA_VERSION);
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
