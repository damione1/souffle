use souffle_schema::sql::{
    column::{
        CALENDAR_EVENT_ID, CONFIDENCE, CONTENT, DURATION_SECONDS, EDITED_TRANSCRIPT, END_TIME,
        ENDED_AT, ID, IS_FINAL, LANGUAGE, MEETING_ID, NOTES, PARTICIPANTS, RECORDING_SESSIONS,
        SORT_ORDER, SOURCE_ID, SOURCE_TYPE, SPEAKER, START_TIME, STARTED_AT, STRUCTURED_SUMMARY,
        SUMMARY, SUMMARY_GENERATED_AT, SUMMARY_IS_STALE, SUMMARY_MODEL, SYSTEM_AUDIO, TEXT, TITLE,
        TRANSCRIPTION_PROFILE,
    },
    table::{MEETINGS, SEGMENTS, TEXT_SEARCH},
};

use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};

use crate::app_events::MeetingSystemAudio;
use crate::engine::{Speaker, TranscriptionProfile, TranscriptionSegment};
use crate::lock_ext::MutexExt;
use crate::paragraph_correction::{CorrectionError, ParagraphCorrection};
use crate::participants::{KnownParticipant, known_participants};

use super::search::SearchSource;
use crate::transcript::{
    MeetingListItem, MeetingParticipant, MeetingRecordingSession, MeetingTranscript,
    StructuredSummary,
};

use super::Database;
use super::compression::{
    fingerprint, invalidate_changed, invalidation_snapshot, read_compact, write_compact,
};

fn meeting_fts_text(edited_transcript: Option<&str>, segment_text: String) -> String {
    edited_transcript
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .unwrap_or(segment_text)
}

fn reindex_meeting_fts(tx: &rusqlite::Transaction<'_>, id: &str, text: &str) -> Result<(), String> {
    tx.execute(
        &format!("DELETE FROM {TEXT_SEARCH} WHERE {SOURCE_TYPE} = ?1 AND {SOURCE_ID} = ?2"),
        params![SearchSource::Meeting, id],
    )
    .map_err(|e| format!("Delete FTS: {e}"))?;
    if !text.is_empty() {
        tx.execute(
            &format!("INSERT INTO {TEXT_SEARCH} ({CONTENT}, {SOURCE_TYPE}, {SOURCE_ID}) VALUES (?1, ?2, ?3)"),
            params![text, SearchSource::Meeting, id],
        )
        .map_err(|e| format!("Insert FTS: {e}"))?;
    }
    Ok(())
}

fn joined_segment_text(tx: &rusqlite::Transaction<'_>, meeting_id: &str) -> Result<String, String> {
    let mut stmt = tx
        .prepare(&format!(
            "SELECT {TEXT} FROM {SEGMENTS} WHERE {MEETING_ID} = ?1 ORDER BY {SORT_ORDER}"
        ))
        .map_err(|e| format!("Prepare segments: {e}"))?;
    stmt.query_map(params![meeting_id], |row| row.get::<_, String>(0))
        .map_err(|e| format!("Query segments: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map(|texts| texts.join(" "))
        .map_err(|e| format!("Collect segments: {e}"))
}

/// Rebuild a meeting's FTS row from its segments, unless an edited transcript
/// owns the index.
fn reindex_segment_fts(tx: &rusqlite::Transaction<'_>, meeting_id: &str) -> Result<(), String> {
    let edited_transcript: Option<String> = tx
        .query_row(
            &format!("SELECT {EDITED_TRANSCRIPT} FROM {MEETINGS} WHERE {ID} = ?1"),
            params![meeting_id],
            |row| row.get(0),
        )
        .map_err(|e| format!("Query edited_transcript: {e}"))?;
    if edited_transcript.is_some_and(|t| !t.is_empty()) {
        return Ok(());
    }
    let full_text = joined_segment_text(tx, meeting_id)?;
    reindex_meeting_fts(tx, meeting_id, &full_text)
}

impl Database {
    /// Save a meeting with all its segments in a single transaction.
    /// Also indexes the full text for FTS5 search.
    pub fn save_meeting(&self, meeting: &MeetingTranscript) -> Result<(), String> {
        let mut conn = self.conn.acquire()?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Transaction: {e}"))?;
        let compact_before = invalidation_snapshot(&tx, &meeting.id)?;
        let had_compact = read_compact(&tx, &meeting.id)?.is_some();

        tx.execute(
            &format!(
                "INSERT INTO {MEETINGS} (
                {ID},
                {TITLE},
                {STARTED_AT},
                {ENDED_AT},
                {DURATION_SECONDS},
                {TRANSCRIPTION_PROFILE},
                {RECORDING_SESSIONS},
                {SUMMARY},
                {SUMMARY_IS_STALE},
                {SUMMARY_MODEL},
                {SUMMARY_GENERATED_AT},
                {EDITED_TRANSCRIPT},
                {NOTES},
                {CALENDAR_EVENT_ID},
                {PARTICIPANTS},
                {STRUCTURED_SUMMARY},
                {SYSTEM_AUDIO}
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17) ON CONFLICT({ID}) DO UPDATE SET {TITLE}=excluded.{TITLE}, {STARTED_AT}=excluded.{STARTED_AT}, {ENDED_AT}=excluded.{ENDED_AT}, {DURATION_SECONDS}=excluded.{DURATION_SECONDS}, {TRANSCRIPTION_PROFILE}=excluded.{TRANSCRIPTION_PROFILE}, {RECORDING_SESSIONS}=excluded.{RECORDING_SESSIONS}, {SUMMARY}=excluded.{SUMMARY}, {SUMMARY_IS_STALE}=excluded.{SUMMARY_IS_STALE}, {SUMMARY_MODEL}=excluded.{SUMMARY_MODEL}, {SUMMARY_GENERATED_AT}=excluded.{SUMMARY_GENERATED_AT}, {EDITED_TRANSCRIPT}=excluded.{EDITED_TRANSCRIPT}, {NOTES}=excluded.{NOTES}, {CALENDAR_EVENT_ID}=excluded.{CALENDAR_EVENT_ID}, {PARTICIPANTS}=excluded.{PARTICIPANTS}, {STRUCTURED_SUMMARY}=excluded.{STRUCTURED_SUMMARY}, {SYSTEM_AUDIO}=excluded.{SYSTEM_AUDIO}"
            ),
            params![
                meeting.id,
                meeting.title,
                meeting.started_at.to_rfc3339(),
                meeting.ended_at.map(|dt| dt.to_rfc3339()),
                meeting.duration_seconds,
                serde_json::to_string(&meeting.transcription_profile)
                    .map_err(|e| format!("Serialize profile: {e}"))?,
                serde_json::to_string(&meeting.recording_sessions)
                    .map_err(|e| format!("Serialize recording sessions: {e}"))?,
                meeting.summary,
                i32::from(meeting.summary_is_stale),
                meeting.summary_model,
                meeting.summary_generated_at.map(|dt| dt.to_rfc3339()),
                meeting.edited_transcript,
                meeting.notes,
                meeting.calendar_event_id,
                serialize_participants(&meeting.participants)?,
                serialize_structured_summary(meeting.structured_summary.as_ref())?,
                serialize_system_audio(meeting.system_audio.as_ref())?,
            ],
        )
        .map_err(|e| format!("Insert meeting: {e}"))?;

        tx.execute(
            &format!("DELETE FROM {SEGMENTS} WHERE {MEETING_ID} = ?1"),
            params![meeting.id],
        )
        .map_err(|e| format!("Delete segments: {e}"))?;

        let insert_segment_sql = format!(
            "INSERT INTO {SEGMENTS} ({MEETING_ID}, {TEXT}, {START_TIME}, {END_TIME}, {IS_FINAL}, {LANGUAGE}, {CONFIDENCE}, {SORT_ORDER}, {SPEAKER})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
        );
        for (i, seg) in meeting.segments.iter().enumerate() {
            tx.execute(
                &insert_segment_sql,
                params![
                    meeting.id,
                    seg.text,
                    seg.start_time,
                    seg.end_time,
                    seg.is_final as i32,
                    seg.language,
                    seg.confidence,
                    i as i64,
                    seg.speaker.map(Speaker::as_str),
                ],
            )
            .map_err(|e| format!("Insert segment: {e}"))?;
        }

        let full_text = meeting_fts_text(
            meeting.edited_transcript.as_deref(),
            meeting
                .segments
                .iter()
                .map(|segment| segment.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        );
        reindex_meeting_fts(&tx, &meeting.id, &full_text)?;

        invalidate_changed(&tx, &meeting.id, compact_before)?;
        if !had_compact && let Some(compact) = &meeting.compact_transcript {
            let mut compact = compact.clone();
            compact.is_stale |=
                Some(compact.source_sha256.clone()) != fingerprint(&tx, &meeting.id)?;
            write_compact(&tx, &meeting.id, &compact)?;
        }
        tx.commit().map_err(|e| format!("Commit: {e}"))?;
        Ok(())
    }

    /// Write only the `meetings` header row (no segments, no FTS), creating it
    /// if absent or refreshing the header fields if it exists. Used at the start
    /// of a recording so segment rows have a valid FK target and a crash leaves
    /// a row with `ended_at IS NULL` for recovery to finalize.
    ///
    /// On resume (conflict) `ended_at` is reset to NULL and `edited_transcript`
    /// is deliberately left untouched so a user's edits survive re-recording.
    pub fn upsert_meeting_header(&self, meeting: &MeetingTranscript) -> Result<(), String> {
        let mut conn = self.conn.acquire()?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let before = invalidation_snapshot(&tx, &meeting.id)?;
        tx.execute(
            &format!(
                "INSERT INTO {MEETINGS} (
                {ID}, {TITLE}, {STARTED_AT}, {ENDED_AT}, {DURATION_SECONDS},
                {TRANSCRIPTION_PROFILE}, {RECORDING_SESSIONS}, {SUMMARY},
                {SUMMARY_IS_STALE}, {SUMMARY_MODEL}, {SUMMARY_GENERATED_AT},
                {EDITED_TRANSCRIPT}, {NOTES}, {CALENDAR_EVENT_ID}, {PARTICIPANTS},
                {STRUCTURED_SUMMARY}
             ) VALUES (?1, ?2, ?3, NULL, 0, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?10, ?11, ?12, ?13)
             ON CONFLICT({ID}) DO UPDATE SET
                {TITLE} = excluded.{TITLE},
                {STARTED_AT} = excluded.{STARTED_AT},
                {ENDED_AT} = NULL,
                {TRANSCRIPTION_PROFILE} = excluded.{TRANSCRIPTION_PROFILE},
                {RECORDING_SESSIONS} = excluded.{RECORDING_SESSIONS},
                {SUMMARY} = excluded.{SUMMARY},
                {SUMMARY_IS_STALE} = excluded.{SUMMARY_IS_STALE},
                {SUMMARY_MODEL} = excluded.{SUMMARY_MODEL},
                {SUMMARY_GENERATED_AT} = excluded.{SUMMARY_GENERATED_AT},
                {NOTES} = excluded.{NOTES},
                {CALENDAR_EVENT_ID} = excluded.{CALENDAR_EVENT_ID},
                {PARTICIPANTS} = excluded.{PARTICIPANTS},
                {STRUCTURED_SUMMARY} = excluded.{STRUCTURED_SUMMARY}"
            ),
            params![
                meeting.id,
                meeting.title,
                meeting.started_at.to_rfc3339(),
                serde_json::to_string(&meeting.transcription_profile)
                    .map_err(|e| format!("Serialize profile: {e}"))?,
                serde_json::to_string(&meeting.recording_sessions)
                    .map_err(|e| format!("Serialize recording sessions: {e}"))?,
                meeting.summary,
                i32::from(meeting.summary_is_stale),
                meeting.summary_model,
                meeting.summary_generated_at.map(|dt| dt.to_rfc3339()),
                meeting.notes,
                meeting.calendar_event_id,
                serialize_participants(&meeting.participants)?,
                serialize_structured_summary(meeting.structured_summary.as_ref())?,
            ],
        )
        .map_err(|e| format!("Upsert meeting header: {e}"))?;
        invalidate_changed(&tx, &meeting.id, before)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Append a batch of segments to an existing meeting in one transaction,
    /// numbering them `start_sort_order..`. Append-only (no DELETE) so it is safe
    /// to call repeatedly during a live meeting for crash durability. Also
    /// reindexes the meeting for FTS so a live meeting is searchable after each
    /// flush.
    pub fn append_segments(
        &self,
        meeting_id: &str,
        segments: &[TranscriptionSegment],
        start_sort_order: i64,
    ) -> Result<(), String> {
        if segments.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.acquire()?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Transaction: {e}"))?;
        let compact_before = invalidation_snapshot(&tx, meeting_id)?;
        let insert_segment_sql = format!(
            "INSERT INTO {SEGMENTS} ({MEETING_ID}, {TEXT}, {START_TIME}, {END_TIME}, {IS_FINAL}, {LANGUAGE}, {CONFIDENCE}, {SORT_ORDER}, {SPEAKER})
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"
        );
        for (i, seg) in segments.iter().enumerate() {
            tx.execute(
                &insert_segment_sql,
                params![
                    meeting_id,
                    seg.text,
                    seg.start_time,
                    seg.end_time,
                    seg.is_final as i32,
                    seg.language,
                    seg.confidence,
                    start_sort_order + i as i64,
                    seg.speaker.map(Speaker::as_str),
                ],
            )
            .map_err(|e| format!("Append segment: {e}"))?;
        }
        reindex_segment_fts(&tx, meeting_id)?;
        invalidate_changed(&tx, meeting_id, compact_before)?;
        tx.commit().map_err(|e| format!("Commit: {e}"))?;
        Ok(())
    }

    /// Patch segment text for segments already flushed during a live meeting.
    /// `updates` pairs `(sort_order, new_text)`.
    pub fn update_segment_texts(
        &self,
        meeting_id: &str,
        updates: &[(i64, String)],
    ) -> Result<(), String> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.acquire()?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Transaction: {e}"))?;
        let compact_before = invalidation_snapshot(&tx, meeting_id)?;
        let update_segment_sql = format!(
            "UPDATE {SEGMENTS} SET {TEXT} = ?3 WHERE {MEETING_ID} = ?1 AND {SORT_ORDER} = ?2"
        );
        for (sort_order, text) in updates {
            tx.execute(&update_segment_sql, params![meeting_id, sort_order, text])
                .map_err(|e| format!("Update segment text: {e}"))?;
        }
        reindex_segment_fts(&tx, meeting_id)?;
        invalidate_changed(&tx, meeting_id, compact_before)?;
        tx.commit().map_err(|e| format!("Commit: {e}"))?;
        Ok(())
    }

    /// Store a corrected paragraph of a finished meeting, only if the meeting
    /// is still the one the correction was written for. The segments, the
    /// search index, the summary and the compact version move together.
    pub fn store_correction(
        &self,
        correction: &ParagraphCorrection,
    ) -> Result<(), CorrectionError> {
        let database = |e: rusqlite::Error| CorrectionError::Database(format!("Correction: {e}"));
        let id = correction.meeting_id.as_str();
        let mut conn = self.conn.acquire().map_err(CorrectionError::Database)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(database)?;
        let header: Option<(Option<String>, Option<String>)> = tx
            .query_row(
                &format!("SELECT {ENDED_AT}, {EDITED_TRANSCRIPT} FROM {MEETINGS} WHERE {ID} = ?1"),
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(database)?;
        let (ended_at, edited_transcript) = header.ok_or(CorrectionError::Missing)?;
        if edited_transcript.is_some_and(|text| !text.is_empty()) {
            return Err(CorrectionError::EditedAsWhole);
        }
        // A resumed meeting has no end, then another one.
        let ended_at = ended_at
            .as_deref()
            .map(parse_datetime)
            .transpose()
            .map_err(CorrectionError::Database)?;
        if ended_at != Some(correction.ended_at) {
            return Err(CorrectionError::Changed);
        }
        let compact_before = invalidation_snapshot(&tx, id).map_err(CorrectionError::Database)?;
        let stored: Vec<(i64, String)> = tx
            .prepare(&format!(
                "SELECT {ID}, {TEXT} FROM {SEGMENTS} WHERE {MEETING_ID} = ?1 ORDER BY {SORT_ORDER}"
            ))
            .map_err(database)?
            .query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(database)?
            .collect::<Result<_, _>>()
            .map_err(database)?;
        for change in &correction.changes {
            let Some((segment, _)) = stored
                .get(change.position)
                .filter(|(_, text)| *text == change.before)
            else {
                return Err(CorrectionError::Changed);
            };
            if change.after != change.before {
                tx.execute(
                    &format!("UPDATE {SEGMENTS} SET {TEXT} = ?2 WHERE {ID} = ?1"),
                    params![segment, change.after],
                )
                .map_err(database)?;
            }
        }
        tx.execute(
            &format!(
                "UPDATE {MEETINGS} SET {SUMMARY_IS_STALE} = 1
                 WHERE {ID} = ?1 AND {SUMMARY} IS NOT NULL"
            ),
            [id],
        )
        .map_err(database)?;
        reindex_segment_fts(&tx, id).map_err(CorrectionError::Database)?;
        invalidate_changed(&tx, id, compact_before).map_err(CorrectionError::Database)?;
        tx.commit().map_err(database)
    }

    /// Finalize meetings left with `ended_at IS NULL` by a crash mid-recording.
    ///
    /// A meeting is "header + N recording sessions", not "header + segments":
    /// segment timestamps are relative to whichever session produced them, so
    /// only the segments beyond the last *closed* session belong to the one
    /// that crashed. Empty shells (a started meeting with no persisted
    /// segments, never finished) are deleted unless audio was already recorded
    /// for them, in which case the header is kept so `get_meeting_audio` can
    /// still find it: a finalized header with no transcript is more useful
    /// than an orphaned `.ogg` no `meetings` row points to. Notes keep a
    /// meeting too: they exist nowhere else. Everything else gets its crashed
    /// session closed off and `ended_at`/`duration_seconds`
    /// recomputed from the full session list, then is rewritten (which also
    /// rebuilds FTS). Returns the number of meetings salvaged. This global
    /// recovery runs at startup before runtime actions are available. Runtime
    /// recovery must target only the ID whose writer reservation it owns.
    pub fn recover_unfinished_meetings(&self) -> Result<usize, String> {
        self.recover_unfinished_meetings_with(&|id| {
            crate::audio::recorder::list_session_files(id)
                .map(|files| !files.is_empty())
                .map_err(|e| format!("List session files for {id}: {e}"))
        })
    }

    /// The body of [`Self::recover_unfinished_meetings`], with the "does this
    /// meeting have audio on disk" check injected so tests can exercise the
    /// empty-shell branches without touching the real recordings directory.
    fn recover_unfinished_meetings_with(
        &self,
        has_recorded_audio: &dyn Fn(&str) -> Result<bool, String>,
    ) -> Result<usize, String> {
        let ids: Vec<String> = {
            let conn = self.conn.acquire()?;
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {ID} FROM {MEETINGS} WHERE {ENDED_AT} IS NULL"
                ))
                .map_err(|e| format!("Prepare unfinished: {e}"))?;
            stmt.query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| format!("Query unfinished: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("Collect unfinished: {e}"))?
        };

        let mut recovered = 0;
        for id in ids {
            recovered += self.recover_unfinished_meeting_with(&id, has_recorded_audio)?;
        }
        Ok(recovered)
    }

    /// Recover one ID. Runtime callers must own its writer reservation before
    /// this load and retain it through the final save/delete. Audio lookup is
    /// injected so runtime uses its AppState root and startup keeps its root.
    pub(crate) fn recover_unfinished_meeting_with(
        &self,
        id: &str,
        has_recorded_audio: &dyn Fn(&str) -> Result<bool, String>,
    ) -> Result<usize, String> {
        let mut meeting = self.load_meeting(id)?;
        if meeting.ended_at.is_some() {
            return Ok(0);
        }
        let closed_segment_count = meeting
            .recording_sessions
            .last()
            .map(|s| s.end_segment_index);
        let total_segment_count = meeting.segments.len() as u64;
        // Finished once, then resumed for nothing: it gets its end back below,
        // even if nothing was ever said in it.
        let was_finished = closed_segment_count == Some(total_segment_count);
        if meeting.segments.is_empty() && !was_finished {
            let has_notes = meeting
                .notes
                .as_deref()
                .is_some_and(|notes| !notes.trim().is_empty());
            if !has_recorded_audio(id)? && !has_notes {
                self.delete_meeting(id)?;
                return Ok(0);
            }
            meeting.ended_at = Some(meeting.started_at);
            self.save_meeting(&meeting)?;
            return Ok(1);
        }

        let closed_segment_count = closed_segment_count.unwrap_or(0);
        if total_segment_count > closed_segment_count {
            let crashed_segments = &meeting.segments[closed_segment_count as usize..];
            let crashed_duration = crashed_segments
                .iter()
                .map(|s| s.end_time)
                .fold(0.0_f64, f64::max);
            // The gap between sessions (time spent stopped before the
            // resume that crashed) isn't recorded anywhere, so the best
            // available start is where the previous session left off.
            let crashed_started_at = meeting
                .recording_sessions
                .last()
                .map(|s| s.ended_at)
                .unwrap_or(meeting.started_at);
            let crashed_ended_at = crashed_started_at
                + chrono::Duration::milliseconds((crashed_duration * 1000.0) as i64);
            meeting
                .recording_sessions
                .push(MeetingRecordingSession::completed(
                    format!("{id}-recovered"),
                    crashed_started_at,
                    crashed_ended_at,
                    closed_segment_count,
                    total_segment_count,
                ));
        }

        meeting.duration_seconds = meeting
            .recording_sessions
            .iter()
            .map(|s| s.duration_seconds)
            .sum();
        meeting.ended_at = meeting.recording_sessions.last().map(|s| s.ended_at);

        self.save_meeting(&meeting)?;
        Ok(1)
    }

    /// Load a full meeting with segments by ID.
    pub fn load_meeting(&self, id: &str) -> Result<MeetingTranscript, String> {
        let conn = self.conn.acquire()?;

        // `rusqlite::Error` is a foreign `#[non_exhaustive]` enum: listing its
        // variants here would be neither possible nor useful.
        #[allow(clippy::wildcard_enum_match_arm)]
        let meeting = conn
            .query_row(
                &format!(
                    "SELECT
                    {ID},
                    {TITLE},
                    {STARTED_AT},
                    {ENDED_AT},
                    {DURATION_SECONDS},
                    {TRANSCRIPTION_PROFILE},
                    {RECORDING_SESSIONS},
                    {SUMMARY},
                    {SUMMARY_IS_STALE},
                    {SUMMARY_MODEL},
                    {SUMMARY_GENERATED_AT},
                    {EDITED_TRANSCRIPT},
                    {NOTES},
                    {CALENDAR_EVENT_ID},
                    {PARTICIPANTS},
                    {STRUCTURED_SUMMARY},
                    {SYSTEM_AUDIO}
                 FROM {MEETINGS}
                 WHERE {ID} = ?1"
                ),
                params![id],
                |row| {
                    Ok(MeetingRow {
                        id: row.get(0)?,
                        title: row.get(1)?,
                        started_at: row.get(2)?,
                        ended_at: row.get(3)?,
                        duration_seconds: row.get(4)?,
                        transcription_profile: row.get(5)?,
                        recording_sessions: row.get(6)?,
                        summary: row.get(7)?,
                        summary_is_stale: row.get::<_, i32>(8)? != 0,
                        summary_model: row.get(9)?,
                        summary_generated_at: row.get(10)?,
                        edited_transcript: row.get(11)?,
                        notes: row.get(12)?,
                        calendar_event_id: row.get(13)?,
                        participants: row.get(14)?,
                        structured_summary: row.get(15)?,
                        system_audio: row.get(16)?,
                    })
                },
            )
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => format!("Meeting not found: {id}"),
                _ => format!("Query: {e}"),
            })?;

        let mut stmt = conn
            .prepare(
                &format!("SELECT {TEXT}, {START_TIME}, {END_TIME}, {IS_FINAL}, {LANGUAGE}, {CONFIDENCE}, {SPEAKER}
                 FROM {SEGMENTS} WHERE {MEETING_ID} = ?1 ORDER BY {SORT_ORDER}"),
            )
            .map_err(|e| format!("Prepare: {e}"))?;

        let segments = stmt
            .query_map(params![id], |row| {
                Ok(TranscriptionSegment {
                    text: row.get(0)?,
                    start_time: row.get(1)?,
                    end_time: row.get(2)?,
                    is_final: row.get::<_, i32>(3)? != 0,
                    language: row.get(4)?,
                    confidence: row.get(5)?,
                    speaker: row
                        .get::<_, Option<String>>(6)?
                        .as_deref()
                        .and_then(Speaker::parse),
                })
            })
            .map_err(|e| format!("Query segments: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Collect segments: {e}"))?;
        drop(stmt);
        let compact_transcript = read_compact(&conn, id)?;
        drop(conn);

        let transcription_profile = meeting.transcription_profile()?;
        let recording_sessions = meeting.recording_sessions()?;
        let participants = meeting.participants()?;
        let structured_summary = meeting.structured_summary()?;
        let system_audio = meeting.system_audio()?;
        let started_at = parse_datetime(&meeting.started_at)?;
        let ended_at = meeting
            .ended_at
            .as_deref()
            .map(parse_datetime)
            .transpose()?;
        let summary_generated_at = meeting
            .summary_generated_at
            .as_deref()
            .map(parse_datetime)
            .transpose()?;

        Ok(MeetingTranscript {
            id: meeting.id,
            title: meeting.title,
            started_at,
            ended_at,
            duration_seconds: meeting.duration_seconds,
            transcription_profile,
            recording_sessions,
            segments,
            summary: meeting.summary,
            summary_is_stale: meeting.summary_is_stale,
            summary_model: meeting.summary_model,
            summary_generated_at,
            edited_transcript: meeting.edited_transcript,
            compact_transcript,
            notes: meeting.notes,
            calendar_event_id: meeting.calendar_event_id,
            participants,
            structured_summary,
            system_audio,
        })
    }

    /// The system-audio verdict already stored for this meeting, if any.
    /// Read before an authoritative save so a resumed meeting can keep the
    /// worst verdict of its sessions rather than the last one (SOU-119).
    pub fn meeting_system_audio(&self, id: &str) -> Result<Option<MeetingSystemAudio>, String> {
        let conn = self.conn.acquire()?;
        // `rusqlite::Error` is a foreign `#[non_exhaustive]` enum: listing its
        // variants here would be neither possible nor useful.
        #[allow(clippy::wildcard_enum_match_arm)]
        let raw: Option<String> = conn
            .query_row(
                &format!("SELECT {SYSTEM_AUDIO} FROM {MEETINGS} WHERE {ID} = ?1"),
                params![id],
                |row| row.get(0),
            )
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                _ => Err(format!("Query system audio: {e}")),
            })?;
        Ok(parse_system_audio(raw.as_deref()))
    }

    pub fn save_meeting_notes(&self, id: &str, notes: Option<&str>) -> Result<(), String> {
        let conn = self.conn.acquire()?;
        let updated = conn
            .execute(
                &format!(
                    "UPDATE {MEETINGS}
             SET {NOTES} = ?1,
                 {SUMMARY_IS_STALE} = CASE
                   WHEN {SUMMARY} IS NOT NULL AND {NOTES} IS DISTINCT FROM ?1 THEN 1
                   ELSE {SUMMARY_IS_STALE}
                 END
             WHERE {ID} = ?2"
                ),
                params![notes, id],
            )
            .map_err(|e| format!("Update meeting notes: {e}"))?;
        if updated == 0 {
            return Err("This meeting no longer exists".into());
        }
        Ok(())
    }

    /// List all meetings (lightweight, no segments).
    pub fn list_meetings(&self) -> Result<Vec<MeetingListItem>, String> {
        let conn = self.conn.acquire()?;

        let mut stmt = conn
            .prepare(
                &format!("SELECT {ID}, {TITLE}, {STARTED_AT}, {DURATION_SECONDS}, {SUMMARY} IS NOT NULL, {SUMMARY_IS_STALE}
                 FROM {MEETINGS} ORDER BY {STARTED_AT} DESC"),
            )
            .map_err(|e| format!("Prepare: {e}"))?;

        let items = stmt
            .query_map([], |row| {
                Ok(MeetingListItem {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    started_at: row.get::<_, String>(2).and_then(|value| {
                        DateTime::parse_from_rfc3339(&value)
                            .map(|dt| dt.with_timezone(&Utc))
                            .map_err(|e| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    2,
                                    rusqlite::types::Type::Text,
                                    Box::new(e),
                                )
                            })
                    })?,
                    duration_seconds: row.get(3)?,
                    has_summary: row.get(4)?,
                    summary_is_stale: row.get::<_, i32>(5)? != 0,
                })
            })
            .map_err(|e| format!("Query: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Collect: {e}"))?;

        Ok(items)
    }

    /// Delete a meeting and its segments (CASCADE handles segments).
    pub fn delete_meeting(&self, id: &str) -> Result<(), String> {
        let conn = self.conn.acquire()?;

        conn.execute(
            &format!("DELETE FROM {TEXT_SEARCH} WHERE {SOURCE_TYPE} = ?1 AND {SOURCE_ID} = ?2"),
            params![SearchSource::Meeting, id],
        )
        .map_err(|e| format!("Delete FTS: {e}"))?;

        conn.execute(
            &format!("DELETE FROM {MEETINGS} WHERE {ID} = ?1"),
            params![id],
        )
        .map_err(|e| format!("Delete meeting: {e}"))?;

        Ok(())
    }

    /// Update meeting summary fields and structured summary.
    ///
    /// The effective-source hash and notes are snapshots taken
    /// when summarization started. If either changed during generation, the
    /// new summary is still stored but `summary_is_stale` stays set so an
    /// older summary cannot be marked fresh.
    pub fn update_meeting_summary(
        &self,
        id: &str,
        summary: &str,
        structured_summary: Option<&StructuredSummary>,
        model: &str,
        generated_from_source: &str,
        generated_from_notes: Option<&str>,
    ) -> Result<(), String> {
        let mut conn = self.conn.acquire()?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| format!("Begin summary update: {e}"))?;
        let current_source = super::compression::fingerprint(&tx, id)?;
        let current_notes: Option<Option<String>> = tx
            .query_row(
                &format!("SELECT {NOTES} FROM {MEETINGS} WHERE {ID}=?1"),
                [id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let stale = current_source.as_deref() != Some(generated_from_source)
            || current_notes.as_ref().map(|notes| notes.as_deref()) != Some(generated_from_notes);
        let now = Utc::now().to_rfc3339();

        tx.execute(
            &format!(
                "UPDATE {MEETINGS}
             SET {SUMMARY} = ?1, {SUMMARY_MODEL} = ?2, {SUMMARY_GENERATED_AT} = ?3,
                 {STRUCTURED_SUMMARY} = ?4,
                 {SUMMARY_IS_STALE} = ?5
             WHERE {ID} = ?6"
            ),
            params![
                summary,
                model,
                now,
                serialize_structured_summary(structured_summary)?,
                stale,
                id
            ],
        )
        .map_err(|e| format!("Update summary: {e}"))?;

        tx.commit()
            .map_err(|e| format!("Commit summary update: {e}"))
    }

    /// The participants of a meeting, without loading its transcript.
    pub fn meeting_participants(&self, id: &str) -> Result<Vec<MeetingParticipant>, String> {
        let conn = self.conn.acquire()?;
        let raw: Option<String> = conn
            .query_row(
                &format!("SELECT {PARTICIPANTS} FROM {MEETINGS} WHERE {ID} = ?1"),
                [id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("Load meeting participants: {e}"))?
            .ok_or_else(|| format!("Meeting not found: {id}"))?;
        parse_participants(raw.as_deref())
    }

    /// Replace the participants of a meeting. They feed the summary prompt
    /// and the compact transcript, so a change marks both as stale.
    pub fn update_meeting_participants(
        &self,
        id: &str,
        participants: &[MeetingParticipant],
    ) -> Result<(), String> {
        let serialized = serialize_participants(participants)?;
        let mut conn = self.conn.acquire()?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Transaction: {e}"))?;
        let compact_before = invalidation_snapshot(&tx, id)?;

        tx.execute(
            &format!(
                "UPDATE {MEETINGS}
             SET {PARTICIPANTS} = ?1,
                 {SUMMARY_IS_STALE} = CASE
                   WHEN {SUMMARY} IS NOT NULL AND {PARTICIPANTS} IS DISTINCT FROM ?1 THEN 1
                   ELSE {SUMMARY_IS_STALE}
                 END
             WHERE {ID} = ?2"
            ),
            params![serialized, id],
        )
        .map_err(|e| format!("Update meeting participants: {e}"))?;

        invalidate_changed(&tx, id, compact_before)?;
        tx.commit().map_err(|e| format!("Commit: {e}"))
    }

    /// Distinct participants of every meeting, most recent meeting first.
    /// A row whose participants cannot be read is skipped: one bad row must
    /// not empty the suggestions.
    pub fn known_participants(&self) -> Result<Vec<KnownParticipant>, String> {
        let conn = self.conn.acquire()?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {PARTICIPANTS} FROM {MEETINGS}
                 WHERE {PARTICIPANTS} IS NOT NULL
                 ORDER BY {STARTED_AT} DESC"
            ))
            .map_err(|e| format!("Prepare known participants: {e}"))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| format!("Query known participants: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Read known participants: {e}"))?;
        Ok(known_participants(
            rows.iter()
                .filter_map(|raw| parse_participants(Some(raw)).ok()),
        ))
    }

    /// Save an edited transcript for a meeting.
    pub fn update_meeting_title(&self, id: &str, title: &str) -> Result<(), String> {
        let conn = self.conn.acquire()?;
        conn.execute(
            &format!("UPDATE {MEETINGS} SET {TITLE} = ?1 WHERE {ID} = ?2"),
            params![title, id],
        )
        .map_err(|e| format!("Update meeting title: {e}"))?;
        Ok(())
    }

    pub fn save_edited_transcript(
        &self,
        id: &str,
        edited_transcript: Option<&str>,
    ) -> Result<(), String> {
        let mut conn = self.conn.acquire()?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("Transaction: {e}"))?;
        let compact_before = invalidation_snapshot(&tx, id)?;

        tx.execute(
            &format!(
                "UPDATE {MEETINGS}
             SET {EDITED_TRANSCRIPT} = ?1,
                 {SUMMARY_IS_STALE} = CASE
                   WHEN {SUMMARY} IS NOT NULL AND {EDITED_TRANSCRIPT} IS DISTINCT FROM ?1 THEN 1
                   ELSE {SUMMARY_IS_STALE}
                 END
             WHERE {ID} = ?2"
            ),
            params![edited_transcript, id],
        )
        .map_err(|e| format!("Update edited transcript: {e}"))?;

        let text_to_index = meeting_fts_text(edited_transcript, joined_segment_text(&tx, id)?);
        reindex_meeting_fts(&tx, id, &text_to_index)?;

        invalidate_changed(&tx, id, compact_before)?;
        tx.commit().map_err(|e| format!("Commit: {e}"))?;

        Ok(())
    }

    /// Load the edited transcript for a meeting.
    pub fn load_edited_transcript(&self, id: &str) -> Result<Option<String>, String> {
        let conn = self.conn.acquire()?;
        conn.query_row(
            &format!("SELECT {EDITED_TRANSCRIPT} FROM {MEETINGS} WHERE {ID} = ?1"),
            params![id],
            |row| row.get(0),
        )
        .map_err(|e| format!("Load edited transcript: {e}"))
    }

    /// Check if a meeting with the given ID exists.
    pub fn meeting_exists(&self, id: &str) -> Result<bool, String> {
        let conn = self.conn.acquire()?;
        let count: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM {MEETINGS} WHERE {ID} = ?1"),
                params![id],
                |row| row.get(0),
            )
            .map_err(|e| format!("Query: {e}"))?;
        Ok(count > 0)
    }

    /// Total number of meetings, for the Settings > Data stats line.
    pub fn count_meetings(&self) -> Result<u32, String> {
        let conn = self.conn.acquire()?;
        let count: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {MEETINGS}"), [], |row| {
                row.get(0)
            })
            .map_err(|e| format!("Count meetings: {e}"))?;
        Ok(count.max(0) as u32)
    }

    /// Test-only: insert a `meetings` row with an unparseable
    /// `transcription_profile`, so `load_meeting` fails on it. Lets the
    /// archive export tests exercise the "skip one bad meeting, keep going"
    /// path without a hand-rolled fake `Database`.
    #[cfg(test)]
    pub fn insert_corrupt_meeting_for_test(
        &self,
        id: &str,
        started_at: &str,
    ) -> Result<(), String> {
        let conn = self.conn.acquire()?;
        conn.execute(
            "INSERT INTO meetings (
                id, title, started_at, ended_at, duration_seconds,
                transcription_profile, recording_sessions, summary,
                summary_is_stale, summary_model, summary_generated_at,
                edited_transcript, notes, calendar_event_id, participants
             ) VALUES (?1, 'Corrupt Meeting', ?2, NULL, 0, 'not-json', '[]', NULL, 0, NULL, NULL, NULL, NULL, NULL, NULL)",
            params![id, started_at],
        )
        .map_err(|e| format!("Insert corrupt meeting: {e}"))?;
        Ok(())
    }
}

struct MeetingRow {
    id: String,
    title: String,
    started_at: String,
    ended_at: Option<String>,
    duration_seconds: f64,
    transcription_profile: String,
    recording_sessions: String,
    summary: Option<String>,
    summary_is_stale: bool,
    summary_model: Option<String>,
    summary_generated_at: Option<String>,
    edited_transcript: Option<String>,
    notes: Option<String>,
    calendar_event_id: Option<String>,
    participants: Option<String>,
    structured_summary: Option<String>,
    system_audio: Option<String>,
}

impl MeetingRow {
    fn transcription_profile(&self) -> Result<TranscriptionProfile, String> {
        serde_json::from_str(&self.transcription_profile)
            .map_err(|e| format!("Deserialize transcription profile: {e}"))
    }

    fn recording_sessions(&self) -> Result<Vec<MeetingRecordingSession>, String> {
        serde_json::from_str(&self.recording_sessions)
            .map_err(|e| format!("Deserialize recording sessions: {e}"))
    }

    /// NULL (pre-v8 rows) means no participants.
    fn participants(&self) -> Result<Vec<MeetingParticipant>, String> {
        parse_participants(self.participants.as_deref())
    }

    fn structured_summary(&self) -> Result<Option<StructuredSummary>, String> {
        match self.structured_summary.as_deref() {
            Some(raw) => serde_json::from_str(raw)
                .map(Some)
                .map_err(|e| format!("Deserialize structured summary: {e}")),
            None => Ok(None),
        }
    }

    /// NULL (pre-v16 rows, and meetings saved by a path that had nothing to
    /// report) means the system-audio leg was not tracked. An unreadable
    /// value is treated the same way: a Homebrew rollback that does not know
    /// a newer `reason_code` must not make the meeting unopenable.
    fn system_audio(&self) -> Result<Option<MeetingSystemAudio>, String> {
        Ok(parse_system_audio(self.system_audio.as_deref()))
    }
}

/// The system-audio verdict persists as JSON; nothing to report stores NULL.
/// Unknown or corrupt JSON is dropped rather than failing the load: a
/// rollback that does not know a newer `reason_code` must still open the
/// meeting (SOU-119).
fn parse_system_audio(raw: Option<&str>) -> Option<MeetingSystemAudio> {
    let raw = raw?;
    match serde_json::from_str(raw) {
        Ok(audio) => Some(audio),
        Err(error) => {
            tracing::warn!(%error, "Ignoring unreadable system-audio verdict");
            None
        }
    }
}

/// The system-audio verdict persists as JSON; nothing to report stores NULL.
fn serialize_system_audio(audio: Option<&MeetingSystemAudio>) -> Result<Option<String>, String> {
    audio
        .map(|a| serde_json::to_string(a).map_err(|e| format!("Serialize system audio: {e}")))
        .transpose()
}

fn parse_participants(raw: Option<&str>) -> Result<Vec<MeetingParticipant>, String> {
    match raw {
        Some(raw) => {
            serde_json::from_str(raw).map_err(|e| format!("Deserialize participants: {e}"))
        }
        None => Ok(Vec::new()),
    }
}

/// Participants persist as a JSON array; an empty list stores NULL so pre-v8
/// and participant-less rows look identical.
fn serialize_participants(participants: &[MeetingParticipant]) -> Result<Option<String>, String> {
    if participants.is_empty() {
        return Ok(None);
    }
    serde_json::to_string(participants)
        .map(Some)
        .map_err(|e| format!("Serialize participants: {e}"))
}

fn serialize_structured_summary(
    structured_summary: Option<&StructuredSummary>,
) -> Result<Option<String>, String> {
    match structured_summary {
        Some(value) => serde_json::to_string(value)
            .map(Some)
            .map_err(|e| format!("Serialize structured summary: {e}")),
        None => Ok(None),
    }
}

fn parse_datetime(value: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(value)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| format!("Parse datetime '{value}': {e}"))
}

#[cfg(test)]
mod tests {
    use rusqlite::params;

    use crate::app_events::{MeetingSystemAudio, SystemAudioReason};
    use crate::engine::TranscriptionProfile;
    use crate::lock_ext::MutexExt;
    use crate::test_helpers::fixtures::{sample_meeting, test_db};

    fn degraded(reason_code: SystemAudioReason, samples: u64) -> MeetingSystemAudio {
        MeetingSystemAudio {
            active: reason_code == SystemAudioReason::Silent,
            reason: None,
            reason_code: Some(reason_code),
            samples,
            signal_samples: 0,
        }
    }

    /// SOU-119 AC4: a meeting that came out mic-only carries the reason, so
    /// reopening it days later still answers "why".
    #[test]
    fn degraded_system_audio_survives_the_save() {
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m-degraded");
        meeting.system_audio = Some(MeetingSystemAudio {
            active: false,
            reason: Some("permission denied".into()),
            reason_code: Some(SystemAudioReason::PermissionDenied),
            samples: 0,
            signal_samples: 0,
        });
        db.save_meeting(&meeting).unwrap();

        let loaded = db.load_meeting("m-degraded").unwrap();
        let audio = loaded.system_audio.expect("verdict must round-trip");
        assert!(!audio.active);
        assert_eq!(audio.reason_code, Some(SystemAudioReason::PermissionDenied));
        assert_eq!(audio.reason.as_deref(), Some("permission denied"));
        assert!(audio.degraded());
    }

    /// AC8 again, on the persisted side: a tap that ran all session carrying
    /// silence is a different row from one that never delivered a frame.
    #[test]
    fn a_silent_leg_is_persisted_apart_from_a_missing_one() {
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m-silent");
        meeting.system_audio = Some(degraded(SystemAudioReason::Silent, 48_000 * 600));
        db.save_meeting(&meeting).unwrap();

        let audio = db
            .load_meeting("m-silent")
            .unwrap()
            .system_audio
            .expect("verdict must round-trip");
        assert!(audio.active, "the tap was up, unlike a probe failure");
        assert!(audio.samples > 0, "and it delivered frames, all silent");
        assert_eq!(audio.signal_samples, 0);
        assert_eq!(audio.reason_code, Some(SystemAudioReason::Silent));
        assert!(audio.degraded());
    }

    /// Meetings recorded before v16 have no column value, and that must load
    /// as "unknown" rather than fail.
    #[test]
    fn meeting_without_system_audio_loads_as_unknown() {
        let (db, _dir) = test_db();
        let meeting = sample_meeting("m-legacy");
        db.save_meeting(&meeting).unwrap();

        assert!(db.load_meeting("m-legacy").unwrap().system_audio.is_none());
        assert!(db.meeting_system_audio("m-legacy").unwrap().is_none());
        assert!(
            db.meeting_system_audio("no-such-meeting")
                .unwrap()
                .is_none(),
            "a missing meeting is not an error here"
        );
    }

    /// A Homebrew rollback that does not know a newer `reason_code` must
    /// still open the meeting. The verdict is dropped, not the row.
    #[test]
    fn an_unreadable_verdict_does_not_hide_the_meeting() {
        let (db, _dir) = test_db();
        db.save_meeting(&sample_meeting("m-future")).unwrap();

        {
            let conn = db.conn.acquire().unwrap();
            conn.execute(
                "UPDATE meetings SET system_audio = ?1 WHERE id = 'm-future'",
                params![
                    r#"{"active":false,"reason":null,"reason_code":"from_the_future","samples":0,"signal_samples":0}"#
                ],
            )
            .unwrap();
        }

        let loaded = db
            .load_meeting("m-future")
            .expect("an unknown reason_code must not hide the meeting");
        assert!(loaded.system_audio.is_none());
        assert!(db.meeting_system_audio("m-future").unwrap().is_none());
    }

    /// SOU-119: the verdict a resume must merge against is read back by id.
    #[test]
    fn the_stored_verdict_is_readable_on_its_own() {
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m-resume");
        meeting.system_audio = Some(degraded(SystemAudioReason::ProbeFailed, 0));
        db.save_meeting(&meeting).unwrap();

        let previous = db
            .meeting_system_audio("m-resume")
            .unwrap()
            .expect("verdict must be readable without the segments");
        assert_eq!(previous.reason_code, Some(SystemAudioReason::ProbeFailed));

        // What the stop path then does with it: the healthy resume that
        // follows must not erase the hour recorded mic only.
        let mut resumed = sample_meeting("m-resume");
        resumed.system_audio = crate::app_events::worse_system_audio(
            Some(previous),
            Some(MeetingSystemAudio {
                active: true,
                reason: None,
                reason_code: None,
                samples: 96_000,
                signal_samples: 96_000,
            }),
        );
        db.save_meeting(&resumed).unwrap();

        let kept = db
            .load_meeting("m-resume")
            .unwrap()
            .system_audio
            .expect("verdict must survive the resume");
        assert_eq!(kept.reason_code, Some(SystemAudioReason::ProbeFailed));
    }

    #[test]
    fn save_and_load_meeting() {
        let (db, _dir) = test_db();
        let meeting = sample_meeting("m1");
        db.save_meeting(&meeting).unwrap();

        let loaded = db.load_meeting("m1").unwrap();
        assert_eq!(loaded.id, "m1");
        assert_eq!(loaded.title, "Test Meeting");
        assert_eq!(loaded.segments.len(), 2);
        assert_eq!(loaded.recording_sessions.len(), 1);
        assert_eq!(loaded.recording_sessions[0].start_segment_index, 0);
        assert_eq!(loaded.recording_sessions[0].end_segment_index, 2);
        assert_eq!(loaded.segments[0].text, "Hello world");
        assert_eq!(loaded.segments[1].text, "second segment");
        assert_eq!(
            loaded.transcription_profile,
            TranscriptionProfile::default()
        );
    }

    #[test]
    fn meeting_notes_round_trip() {
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m1");
        meeting.notes = Some("remember the budget question".to_string());
        db.save_meeting(&meeting).unwrap();

        assert_eq!(
            db.load_meeting("m1").unwrap().notes.as_deref(),
            Some("remember the budget question")
        );

        db.save_meeting_notes("m1", Some("updated notes")).unwrap();
        assert_eq!(
            db.load_meeting("m1").unwrap().notes.as_deref(),
            Some("updated notes")
        );

        db.save_meeting_notes("m1", None).unwrap();
        assert_eq!(db.load_meeting("m1").unwrap().notes, None);
    }

    #[test]
    fn structured_summary_round_trip() {
        use crate::transcript::{StructuredActionItem, StructuredSummary};
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m-structured");
        meeting.structured_summary = Some(StructuredSummary {
            decisions: vec!["Ship the feature".to_string()],
            action_items: vec![StructuredActionItem {
                text: "Open PR".to_string(),
                owner: Some("Damien".to_string()),
            }],
            open_questions: vec!["When is Xcode 26 on CI?".to_string()],
        });
        db.save_meeting(&meeting).unwrap();
        let loaded = db.load_meeting("m-structured").unwrap();
        assert_eq!(loaded.structured_summary, meeting.structured_summary);
    }

    #[test]
    fn participants_round_trip_and_survive_resume() {
        use crate::transcript::MeetingParticipant;
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m1");
        meeting.calendar_event_id = Some("evt-42".to_string());
        meeting.participants = vec![MeetingParticipant {
            name: "Alice Martin".to_string(),
            email: Some("alice@corp.com".to_string()),
            is_organizer: true,
            is_current_user: false,
        }];
        db.save_meeting(&meeting).unwrap();

        let loaded = db.load_meeting("m1").unwrap();
        assert_eq!(loaded.calendar_event_id.as_deref(), Some("evt-42"));
        assert_eq!(loaded.participants, meeting.participants);

        // Resume path reuses upsert_meeting_header with the loaded meeting.
        let mut header = loaded.clone();
        header.ended_at = None;
        db.upsert_meeting_header(&header).unwrap();
        let resumed = db.load_meeting("m1").unwrap();
        assert_eq!(resumed.participants, meeting.participants);
        assert_eq!(resumed.calendar_event_id.as_deref(), Some("evt-42"));
    }

    fn manual_participant(name: &str) -> crate::transcript::MeetingParticipant {
        crate::transcript::MeetingParticipant {
            name: name.to_string(),
            email: None,
            is_organizer: false,
            is_current_user: false,
        }
    }

    #[test]
    fn edited_participants_persist_and_survive_resume() {
        let (db, _dir) = test_db();
        db.save_meeting(&sample_meeting("m1")).unwrap();

        let added = vec![
            manual_participant("Alice Martin"),
            manual_participant("Bob"),
        ];
        db.update_meeting_participants("m1", &added).unwrap();
        assert_eq!(db.meeting_participants("m1").unwrap(), added);
        assert_eq!(db.load_meeting("m1").unwrap().participants, added);

        let mut header = db.load_meeting("m1").unwrap();
        header.ended_at = None;
        db.upsert_meeting_header(&header).unwrap();
        assert_eq!(db.load_meeting("m1").unwrap().participants, added);

        db.update_meeting_participants("m1", &[]).unwrap();
        assert!(db.meeting_participants("m1").unwrap().is_empty());
        assert!(db.meeting_participants("missing").is_err());
    }

    #[test]
    fn changing_participants_marks_an_existing_summary_stale() {
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m1");
        meeting.summary = Some("summary".to_string());
        meeting.participants = vec![manual_participant("Alice Martin")];
        db.save_meeting(&meeting).unwrap();

        db.update_meeting_participants("m1", &meeting.participants)
            .unwrap();
        assert!(!db.load_meeting("m1").unwrap().summary_is_stale);

        db.update_meeting_participants("m1", &[manual_participant("Bob")])
            .unwrap();
        assert!(db.load_meeting("m1").unwrap().summary_is_stale);
    }

    #[test]
    fn known_participants_come_from_every_meeting_newest_first() {
        let (db, _dir) = test_db();
        let mut older = sample_meeting("older");
        older.started_at -= chrono::Duration::days(2);
        older.participants = vec![
            manual_participant("alice martin"),
            manual_participant("Bob"),
        ];
        db.save_meeting(&older).unwrap();
        let mut newer = sample_meeting("newer");
        newer.participants = vec![manual_participant("Alice Martin")];
        db.save_meeting(&newer).unwrap();
        db.save_meeting(&sample_meeting("nobody")).unwrap();
        db.conn
            .acquire()
            .unwrap()
            .execute(
                "UPDATE meetings SET participants = 'not-json' WHERE id = 'nobody'",
                [],
            )
            .unwrap();

        let known = db.known_participants().unwrap();
        let names: Vec<&str> = known.iter().map(|k| k.name.as_str()).collect();
        assert_eq!(names, vec!["Alice Martin", "Bob"]);
        assert_eq!(known[0].meetings, 2);
    }

    /// Resume reuses upsert_meeting_header; the system-audio verdict of the
    /// previous session must still be there to merge against.
    #[test]
    fn upsert_meeting_header_leaves_the_system_audio_verdict() {
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m-header");
        meeting.system_audio = Some(degraded(SystemAudioReason::ProbeFailed, 0));
        db.save_meeting(&meeting).unwrap();

        let mut header = db.load_meeting("m-header").unwrap();
        header.ended_at = None;
        db.upsert_meeting_header(&header).unwrap();

        let resumed = db.load_meeting("m-header").unwrap();
        assert_eq!(
            resumed.system_audio.and_then(|a| a.reason_code),
            Some(SystemAudioReason::ProbeFailed)
        );
    }

    #[test]
    fn list_meetings() {
        let (db, _dir) = test_db();
        let first = sample_meeting("m1");
        let mut second = sample_meeting("m2");
        second.summary = Some("Fresh summary".to_string());
        second.summary_is_stale = true;

        db.save_meeting(&first).unwrap();
        db.save_meeting(&second).unwrap();

        let list = db.list_meetings().unwrap();
        assert_eq!(list.len(), 2);
        assert!(
            list.iter()
                .any(|item| item.id == "m2" && item.summary_is_stale)
        );
    }

    #[test]
    fn count_reflects_saved_meetings() {
        let (db, _dir) = test_db();
        assert_eq!(db.count_meetings().unwrap(), 0);

        db.save_meeting(&sample_meeting("m1")).unwrap();
        db.save_meeting(&sample_meeting("m2")).unwrap();
        assert_eq!(db.count_meetings().unwrap(), 2);

        db.delete_meeting("m1").unwrap();
        assert_eq!(db.count_meetings().unwrap(), 1);
    }

    #[test]
    fn delete_meeting_cascades() {
        let (db, _dir) = test_db();
        db.save_meeting(&sample_meeting("m1")).unwrap();
        assert!(db.meeting_exists("m1").unwrap());

        db.delete_meeting("m1").unwrap();
        assert!(!db.meeting_exists("m1").unwrap());
    }

    #[test]
    fn update_summary() {
        use crate::transcript::StructuredSummary;
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m1");
        meeting.summary_is_stale = true;
        db.save_meeting(&meeting).unwrap();
        db.update_meeting_summary(
            "m1",
            "Summary text",
            Some(&StructuredSummary {
                decisions: vec!["Go".to_string()],
                action_items: vec![],
                open_questions: vec![],
            }),
            "qwen2.5",
            &crate::summary::compress::CompressionInput::from_meeting(&meeting).source_sha256,
            None,
        )
        .unwrap();

        let loaded = db.load_meeting("m1").unwrap();
        assert!(!loaded.summary_is_stale);
        assert_eq!(loaded.summary.as_deref(), Some("Summary text"));
        assert_eq!(loaded.summary_model.as_deref(), Some("qwen2.5"));
        assert!(loaded.summary_generated_at.is_some());
        assert_eq!(loaded.structured_summary.unwrap().decisions, vec!["Go"]);
    }

    #[test]
    fn update_summary_prose_only_clears_structured() {
        use crate::transcript::StructuredSummary;
        let (db, _dir) = test_db();
        db.save_meeting(&sample_meeting("m1")).unwrap();
        db.update_meeting_summary(
            "m1",
            "First pass",
            Some(&StructuredSummary {
                decisions: vec!["Old".to_string()],
                action_items: vec![],
                open_questions: vec![],
            }),
            "qwen2.5",
            &crate::summary::compress::CompressionInput::from_meeting(
                &db.load_meeting("m1").unwrap(),
            )
            .source_sha256,
            None,
        )
        .unwrap();
        db.update_meeting_summary(
            "m1",
            "Prose only after extract fail",
            None,
            "qwen2.5",
            &crate::summary::compress::CompressionInput::from_meeting(
                &db.load_meeting("m1").unwrap(),
            )
            .source_sha256,
            None,
        )
        .unwrap();

        let loaded = db.load_meeting("m1").unwrap();
        assert_eq!(
            loaded.summary.as_deref(),
            Some("Prose only after extract fail")
        );
        assert!(loaded.structured_summary.is_none());
    }

    #[test]
    fn append_segments_persists_incrementally() {
        use crate::engine::TranscriptionSegment;
        let (db, _dir) = test_db();
        let mut header = sample_meeting("live");
        header.segments.clear();
        header.ended_at = None;
        db.upsert_meeting_header(&header).unwrap();

        let seg = |t: &str, i: f64| TranscriptionSegment {
            text: t.to_string(),
            start_time: i,
            end_time: i + 1.0,
            is_final: true,
            language: None,
            confidence: None,
            speaker: None,
        };

        db.append_segments("live", &[seg("one", 0.0), seg("two", 1.0)], 0)
            .unwrap();
        db.append_segments("live", &[seg("three", 2.0)], 2).unwrap();

        let loaded = db.load_meeting("live").unwrap();
        assert_eq!(loaded.segments.len(), 3);
        assert_eq!(loaded.segments[0].text, "one");
        assert_eq!(loaded.segments[2].text, "three");
        assert!(loaded.ended_at.is_none(), "still in progress");

        let hits = db.search_text("three", 10).unwrap();
        assert_eq!(hits.len(), 1, "a live meeting is searchable after a flush");
        assert_eq!(hits[0].source_id, "live");
        assert_eq!(db.search_text("one", 10).unwrap().len(), 1);
    }

    #[test]
    fn recover_unfinished_finalizes_and_prunes() {
        use crate::engine::TranscriptionSegment;
        let (db, _dir) = test_db();

        // A meeting with live-appended segments but no ended_at (crash).
        let mut crashed = sample_meeting("crashed");
        crashed.segments.clear();
        crashed.ended_at = None;
        crashed.recording_sessions.clear();
        db.upsert_meeting_header(&crashed).unwrap();
        db.append_segments(
            "crashed",
            &[TranscriptionSegment {
                text: "salvage me".to_string(),
                start_time: 0.0,
                end_time: 12.0,
                is_final: true,
                language: None,
                confidence: None,
                speaker: None,
            }],
            0,
        )
        .unwrap();

        // An empty shell (started, no segments, crash) — should be pruned.
        let mut empty = sample_meeting("empty");
        empty.segments.clear();
        empty.ended_at = None;
        db.upsert_meeting_header(&empty).unwrap();

        let recovered = db.recover_unfinished_meetings_with(&|_| Ok(false)).unwrap();
        assert_eq!(recovered, 1);

        let salvaged = db.load_meeting("crashed").unwrap();
        assert!(salvaged.ended_at.is_some());
        assert_eq!(salvaged.duration_seconds, 12.0);
        assert_eq!(salvaged.recording_sessions.len(), 1);
        assert_eq!(salvaged.segments.len(), 1);

        assert!(!db.meeting_exists("empty").unwrap(), "empty shell pruned");
    }

    #[test]
    fn recover_unfinished_closes_resumed_session_without_clobbering_first() {
        use crate::engine::TranscriptionSegment;
        use crate::transcript::MeetingRecordingSession;

        let (db, _dir) = test_db();

        let seg = |t: &str, i: f64| TranscriptionSegment {
            text: t.to_string(),
            start_time: i,
            end_time: i + 1.0,
            is_final: true,
            language: None,
            confidence: None,
            speaker: None,
        };

        let started_at = chrono::Utc::now();
        let first_session_ended_at = started_at + chrono::Duration::seconds(300);

        // A resumed meeting: one session already closed (5 segments), then a
        // second session started and crashed before it was ever closed.
        let mut resumed = sample_meeting("resumed");
        resumed.started_at = started_at;
        resumed.segments.clear();
        resumed.ended_at = None;
        resumed.recording_sessions = vec![MeetingRecordingSession::completed(
            "resumed-session-0".to_string(),
            started_at,
            first_session_ended_at,
            0,
            5,
        )];
        db.upsert_meeting_header(&resumed).unwrap();

        let first_session_segments: Vec<TranscriptionSegment> = (0..5)
            .map(|i| seg(&format!("closed{i}"), i as f64))
            .collect();
        db.append_segments("resumed", &first_session_segments, 0)
            .unwrap();

        // The resumed session's clock restarts near zero (segment timestamps
        // are relative to their own session), and it crashes 3 seconds in.
        let crashed_session_segments = vec![
            seg("resumed0", 0.0),
            seg("resumed1", 1.0),
            seg("resumed2", 2.0),
        ];
        db.append_segments("resumed", &crashed_session_segments, 5)
            .unwrap();

        let recovered = db.recover_unfinished_meetings_with(&|_| Ok(false)).unwrap();
        assert_eq!(recovered, 1);

        let salvaged = db.load_meeting("resumed").unwrap();
        assert_eq!(
            salvaged.recording_sessions.len(),
            2,
            "the crashed session must be closed, not merged into the first"
        );

        let first = &salvaged.recording_sessions[0];
        assert_eq!(
            first.end_segment_index, 5,
            "first session must be untouched"
        );

        let last = &salvaged.recording_sessions[1];
        assert_eq!(last.start_segment_index, 5);
        assert_eq!(
            last.end_segment_index, 8,
            "must cover only the new segments"
        );
        assert_eq!(
            last.started_at, first_session_ended_at,
            "with no gap information, the new session starts where the previous one ended"
        );

        let expected_duration = first.duration_seconds + last.duration_seconds;
        assert_eq!(
            salvaged.duration_seconds, expected_duration,
            "duration must be the sum of session durations, not max(end_time) across all segments"
        );
        assert_eq!(salvaged.ended_at, Some(last.ended_at));
    }

    #[test]
    fn recover_unfinished_keeps_meeting_when_audio_recorded_but_no_segments() {
        let (db, _dir) = test_db();
        let id = "empty-shell-with-audio";

        // Crash before the first segment flush: audio was recorded, but no
        // segments ever made it to the DB.
        let mut shell = sample_meeting(id);
        shell.segments.clear();
        shell.ended_at = None;
        db.upsert_meeting_header(&shell).unwrap();

        let recovered = db
            .recover_unfinished_meetings_with(&|meeting_id| Ok(meeting_id == id))
            .unwrap();
        assert_eq!(recovered, 1);
        assert!(
            db.meeting_exists(id).unwrap(),
            "a meeting with recorded audio must survive so get_meeting_audio can still find it"
        );

        let salvaged = db.load_meeting(id).unwrap();
        assert!(
            salvaged.ended_at.is_some(),
            "must be finalized, not left unfinished forever"
        );
    }

    #[test]
    fn recover_unfinished_prunes_empty_shell_without_audio() {
        let (db, _dir) = test_db();
        let id = "empty-shell-no-audio";

        let mut shell = sample_meeting(id);
        shell.segments.clear();
        shell.ended_at = None;
        db.upsert_meeting_header(&shell).unwrap();

        let recovered = db.recover_unfinished_meetings_with(&|_| Ok(false)).unwrap();
        assert_eq!(recovered, 0, "a pruned shell is not a salvaged meeting");
        assert!(!db.meeting_exists(id).unwrap(), "empty shell pruned");
    }

    /// SOU-397: a crash before the first words, or a resume that fails.
    #[test]
    fn recover_unfinished_keeps_a_meeting_that_only_has_notes() {
        let (db, _dir) = test_db();
        let no_audio = |_: &str| Ok(false);
        for (id, notes) in [("typed", Some("call Camille")), ("blank", Some("  \n"))] {
            let mut shell = sample_meeting(id);
            shell.segments.clear();
            shell.ended_at = None;
            shell.notes = notes.map(str::to_string);
            db.upsert_meeting_header(&shell).unwrap();
        }

        assert_eq!(db.recover_unfinished_meetings_with(&no_audio).unwrap(), 1);
        assert!(!db.meeting_exists("blank").unwrap(), "nothing was typed");
        let kept = db.load_meeting("typed").unwrap();
        assert_eq!(kept.notes.as_deref(), Some("call Camille"));
        assert!(kept.ended_at.is_some(), "it is over");

        let mut resumed = kept;
        resumed.ended_at = None;
        db.upsert_meeting_header(&resumed).unwrap();
        assert_eq!(
            db.recover_unfinished_meeting_with("typed", &no_audio)
                .unwrap(),
            1
        );
        let kept = db.load_meeting("typed").unwrap();
        assert_eq!(kept.notes.as_deref(), Some("call Camille"));
        assert!(kept.ended_at.is_some());
    }

    #[test]
    fn upsert_header_preserves_edited_transcript_on_resume() {
        let (db, _dir) = test_db();
        db.save_meeting(&sample_meeting("m1")).unwrap();
        db.save_edited_transcript("m1", Some("my edits")).unwrap();

        // Resume reuses upsert_meeting_header — edits must survive.
        let mut header = sample_meeting("m1");
        header.ended_at = None;
        db.upsert_meeting_header(&header).unwrap();

        let loaded = db.load_meeting("m1").unwrap();
        assert_eq!(loaded.edited_transcript.as_deref(), Some("my edits"));
        assert!(loaded.ended_at.is_none());
    }

    #[test]
    fn load_nonexistent_meeting_returns_error() {
        let (db, _dir) = test_db();
        assert!(db.load_meeting("nonexistent").is_err());
    }

    #[test]
    fn save_and_load_edited_transcript() {
        let (db, _dir) = test_db();
        db.save_meeting(&sample_meeting("m1")).unwrap();

        // Initially no edited transcript
        let edited = db.load_edited_transcript("m1").unwrap();
        assert!(edited.is_none());

        // Save edited transcript
        db.save_edited_transcript("m1", Some("Edited version of transcript"))
            .unwrap();
        let edited = db.load_edited_transcript("m1").unwrap();
        assert_eq!(edited.as_deref(), Some("Edited version of transcript"));

        // Verify load_meeting also returns it
        let meeting = db.load_meeting("m1").unwrap();
        assert_eq!(
            meeting.edited_transcript.as_deref(),
            Some("Edited version of transcript")
        );

        // Clear edited transcript
        db.save_edited_transcript("m1", None).unwrap();
        let edited = db.load_edited_transcript("m1").unwrap();
        assert!(edited.is_none());
    }

    #[test]
    fn save_edited_transcript_marks_summary_stale_when_summary_exists() {
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m1");
        meeting.summary = Some("budget recap".to_string());
        db.save_meeting(&meeting).unwrap();
        assert!(!db.load_meeting("m1").unwrap().summary_is_stale);

        db.save_edited_transcript("m1", Some("forecast recap"))
            .unwrap();
        let loaded = db.load_meeting("m1").unwrap();
        assert_eq!(loaded.edited_transcript.as_deref(), Some("forecast recap"));
        assert!(loaded.summary_is_stale);
    }

    #[test]
    fn save_edited_transcript_does_not_mark_stale_without_summary() {
        let (db, _dir) = test_db();
        db.save_meeting(&sample_meeting("m1")).unwrap();

        db.save_edited_transcript("m1", Some("corrigé")).unwrap();
        let loaded = db.load_meeting("m1").unwrap();
        assert_eq!(loaded.edited_transcript.as_deref(), Some("corrigé"));
        assert!(!loaded.summary_is_stale);
    }

    #[test]
    fn save_meeting_notes_refuses_a_meeting_that_no_longer_exists() {
        let (db, _dir) = test_db();
        assert!(
            db.save_meeting_notes("gone", Some("remember this"))
                .is_err()
        );
        assert!(!db.meeting_exists("gone").unwrap());
    }

    #[test]
    fn save_meeting_notes_marks_summary_stale_when_summary_exists() {
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m1");
        meeting.summary = Some("budget recap".to_string());
        db.save_meeting(&meeting).unwrap();
        assert!(!db.load_meeting("m1").unwrap().summary_is_stale);

        db.save_meeting_notes("m1", Some("décision : on ship vendredi"))
            .unwrap();
        let loaded = db.load_meeting("m1").unwrap();
        assert_eq!(loaded.notes.as_deref(), Some("décision : on ship vendredi"));
        assert!(loaded.summary_is_stale);
    }

    #[test]
    fn save_meeting_notes_does_not_mark_stale_without_summary() {
        let (db, _dir) = test_db();
        db.save_meeting(&sample_meeting("m1")).unwrap();

        db.save_meeting_notes("m1", Some("remember this")).unwrap();
        assert!(!db.load_meeting("m1").unwrap().summary_is_stale);
    }

    #[test]
    fn save_same_edited_transcript_does_not_mark_stale() {
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m1");
        meeting.summary = Some("budget recap".to_string());
        meeting.edited_transcript = Some("forecast recap".to_string());
        db.save_meeting(&meeting).unwrap();
        assert!(!db.load_meeting("m1").unwrap().summary_is_stale);

        db.save_edited_transcript("m1", Some("forecast recap"))
            .unwrap();
        assert!(
            !db.load_meeting("m1").unwrap().summary_is_stale,
            "re-saving the same transcript must not invalidate a fresh summary"
        );
    }

    #[test]
    fn save_same_meeting_notes_does_not_mark_stale() {
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m1");
        meeting.summary = Some("budget recap".to_string());
        meeting.notes = Some("remember this".to_string());
        db.save_meeting(&meeting).unwrap();
        assert!(!db.load_meeting("m1").unwrap().summary_is_stale);

        db.save_meeting_notes("m1", Some("remember this")).unwrap();
        assert!(
            !db.load_meeting("m1").unwrap().summary_is_stale,
            "re-saving the same notes must not invalidate a fresh summary"
        );
    }

    #[test]
    fn update_summary_clears_stale_when_transcript_matches_generation_snapshot() {
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m1");
        meeting.summary = Some("old".to_string());
        db.save_meeting(&meeting).unwrap();
        db.save_edited_transcript("m1", Some("corrigé")).unwrap();
        assert!(db.load_meeting("m1").unwrap().summary_is_stale);

        db.update_meeting_summary(
            "m1",
            "fresh from corrigé",
            None,
            "qwen2.5",
            &crate::summary::compress::CompressionInput::from_meeting(
                &db.load_meeting("m1").unwrap(),
            )
            .source_sha256,
            None,
        )
        .unwrap();
        let loaded = db.load_meeting("m1").unwrap();
        assert_eq!(loaded.summary.as_deref(), Some("fresh from corrigé"));
        assert!(!loaded.summary_is_stale);
    }

    #[test]
    fn update_summary_keeps_stale_when_transcript_changed_during_generation() {
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m1");
        meeting.summary = Some("old".to_string());
        db.save_meeting(&meeting).unwrap();

        // Generation started from the unedited segments.
        let snapshot =
            crate::summary::compress::CompressionInput::from_meeting(&meeting).source_sha256;
        db.save_edited_transcript("m1", Some("corrigé")).unwrap();
        db.update_meeting_summary(
            "m1",
            "summary of the old transcript",
            None,
            "qwen2.5",
            &snapshot,
            None,
        )
        .unwrap();

        let loaded = db.load_meeting("m1").unwrap();
        assert_eq!(
            loaded.summary.as_deref(),
            Some("summary of the old transcript")
        );
        assert!(
            loaded.summary_is_stale,
            "an older summary must not be marked fresh after an edit during generation"
        );
    }

    #[test]
    fn update_summary_detects_raw_and_session_mutations_and_never_resurrects_deletion() {
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("source-race");
        db.save_meeting(&meeting).unwrap();
        let original =
            crate::summary::compress::CompressionInput::from_meeting(&meeting).source_sha256;
        meeting.segments[0].text = "Changed raw decision".into();
        db.save_meeting(&meeting).unwrap();
        db.update_meeting_summary(
            &meeting.id,
            "Old source summary",
            None,
            "test",
            &original,
            None,
        )
        .unwrap();
        assert!(db.load_meeting(&meeting.id).unwrap().summary_is_stale);
        let current = crate::summary::compress::CompressionInput::from_meeting(
            &db.load_meeting(&meeting.id).unwrap(),
        )
        .source_sha256;
        meeting.ended_at = None;
        db.save_meeting(&meeting).unwrap();
        db.update_meeting_summary(&meeting.id, "Before resume", None, "test", &current, None)
            .unwrap();
        assert!(db.load_meeting(&meeting.id).unwrap().summary_is_stale);
        db.delete_meeting(&meeting.id).unwrap();
        db.update_meeting_summary(&meeting.id, "Late result", None, "test", &current, None)
            .unwrap();
        assert!(!db.meeting_exists(&meeting.id).unwrap());
    }

    #[test]
    fn update_summary_keeps_stale_when_notes_changed_during_generation() {
        let (db, _dir) = test_db();
        let mut meeting = sample_meeting("m1");
        meeting.summary = Some("old".to_string());
        db.save_meeting(&meeting).unwrap();

        let notes_snapshot = meeting.notes.clone();
        db.save_meeting_notes("m1", Some("décision : on ship vendredi"))
            .unwrap();
        db.update_meeting_summary(
            "m1",
            "summary of the old notes",
            None,
            "qwen2.5",
            &crate::summary::compress::CompressionInput::from_meeting(&meeting).source_sha256,
            notes_snapshot.as_deref(),
        )
        .unwrap();

        let loaded = db.load_meeting("m1").unwrap();
        assert_eq!(loaded.summary.as_deref(), Some("summary of the old notes"));
        assert!(
            loaded.summary_is_stale,
            "an older summary must not be marked fresh after a notes edit during generation"
        );
    }

    #[test]
    fn recover_unfinished_preserves_shell_when_audio_check_fails() {
        let (db, _dir) = test_db();
        let id = "empty-shell-io-error";

        let mut shell = sample_meeting(id);
        shell.segments.clear();
        shell.ended_at = None;
        db.upsert_meeting_header(&shell).unwrap();

        let err = db
            .recover_unfinished_meetings_with(&|_| Err("simulated IO error".to_string()))
            .unwrap_err();
        assert_eq!(err, "simulated IO error");

        assert!(
            db.meeting_exists(id).unwrap(),
            "empty shell must be preserved if we cannot determine if it has audio"
        );
    }
}
