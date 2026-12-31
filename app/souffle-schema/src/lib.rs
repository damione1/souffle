//! What the Souffle app and its read-only MCP sidecar must agree on.
//!
//! The sidecar is a separate binary that opens the same SQLite file and
//! depends on neither `souffle` nor `tauri`, so anything it shares with the
//! app used to be restated on its side. This crate is the shared declaration:
//! the on-disk identity, SQL identifiers, schema version, row shapes both
//! processes read, the [`Speaker`]
//! lane tag stored in the `segments` table, and the one piece of rendering
//! logic both processes must agree on, the paragraph grouper in
//! [`paragraphs`].

use serde::{Deserialize, Serialize};

pub mod paragraphs;
pub mod sql;

/// On-disk identities shared by the app and its independently bundled sidecar.
pub const APP_IDENTIFIER: &str = "com.souffle.desktop";
pub const NIGHTLY_APP_IDENTIFIER: &str = "com.souffle.desktop.nightly";
pub const DB_FILENAME: &str = "souffle.db";
/// Unix socket the running app listens on, next to the database.
pub const SOCKET_FILENAME: &str = "souffle.sock";
/// Sent on that socket by the sidecar before it reads an ongoing meeting: the
/// app writes the final segments it still holds in memory, then replies.
pub const FLUSH_LIVE_MEETING_REQUEST: &[u8] = b"flush-live-meeting";

/// Schema version 18 adds versioned, source-bound compact transcripts. The
/// sidecar NULL-projects compact fields for older database schemas.
/// Version 19 keeps the text a dictation was heard as next to the pasted
/// one, with the result of its rewrite. The sidecar reads neither.
/// Version 20 records where in a dictation a voice snippet counts. The
/// sidecar does not read snippets.
/// Version 21 counts the dictations in which a correction was made. The
/// sidecar does not read it.
/// Version 23 stores the speech model of the profiles that relied on the
/// former default. The sidecar does not read settings.
/// Version 24 does the same for the default that followed.
/// Version 25 adds the transcripts of audio files. The sidecar does not read
/// them.
///
/// Both the writer (`db::schema` in the app) and the reader (`souffle-mcp`)
/// build against this number. The sidecar refuses to serve a database whose
/// stored version is higher, because the columns it reads may have moved.
pub const SCHEMA_VERSION: i64 = 25;

/// Who produced a segment in a meeting: the microphone is the local user
/// (`Me`), system audio is everyone else (`Them`). `None` = single-stream
/// session (dictation, or a meeting recorded without system-audio capture).
///
/// Wire and DB encoding is the snake_case variant name, "me" or "them".
///
/// The DB column is free `TEXT` and still holds `spk:<id>` labels from the
/// dropped persistent-speaker feature. [`Speaker::parse`] absorbs those into
/// `None` so old meetings keep loading; that tolerance lives there, not in
/// `Deserialize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Speaker {
    Me,
    Them,
}

impl Speaker {
    /// Wire and DB encoding. Must stay in step with `#[serde(rename_all)]`
    /// above; `speaker_wire_encoding_matches_as_str` in the app proves it does.
    pub fn as_str(self) -> &'static str {
        match self {
            Speaker::Me => "me",
            Speaker::Them => "them",
        }
    }

    /// Plain, non-localized label used by every exporter and by the sidecar.
    pub fn display_name(self) -> &'static str {
        match self {
            Speaker::Me => "Me",
            Speaker::Them => "Them",
        }
    }

    pub fn parse(s: &str) -> Option<Speaker> {
        match s {
            "me" => Some(Speaker::Me),
            "them" => Some(Speaker::Them),
            _ => None,
        }
    }
}

/// A single action item extracted from a meeting summary pass.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, specta::Type, schemars::JsonSchema)]
pub struct StructuredActionItem {
    pub text: String,
    pub owner: Option<String>,
}

/// Typed structured summary: decisions, action items, open questions.
#[derive(
    Debug, Clone, Serialize, Deserialize, PartialEq, specta::Type, schemars::JsonSchema, Default,
)]
pub struct StructuredSummary {
    #[serde(default)]
    pub decisions: Vec<String>,
    #[serde(default)]
    pub action_items: Vec<StructuredActionItem>,
    #[serde(default)]
    pub open_questions: Vec<String>,
}

/// Shared on-disk/wire encoding of a full-text search source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSource {
    Meeting,
    Dictation,
    /// The transcript of an audio file.
    File,
}
impl SearchSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Meeting => "meeting",
            Self::Dictation => "dictation",
            Self::File => "file",
        }
    }
    /// Legacy SQL strings are an open domain: unknown values are omitted.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "meeting" => Some(Self::Meeting),
            "dictation" => Some(Self::Dictation),
            "file" => Some(Self::File),
            _ => None,
        }
    }
}
#[cfg(feature = "sqlite")]
impl rusqlite::ToSql for SearchSource {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(rusqlite::types::ToSqlOutput::from(self.as_str()))
    }
}

/// A lossy, extractive first pass over a meeting. Exact citations use the transcript.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, specta::Type, schemars::JsonSchema)]
pub struct CompactTranscript {
    pub text: String,
    pub model: String,
    pub rate: f32,
    pub generated_at: String,
    pub is_stale: bool,
    pub source_sha256: String,
    pub approx_tokens: usize,
}
impl CompactTranscript {
    /// The pre-session policy could reorder resumed recordings. Preserve its
    /// text for inspection, but never present that derived artifact as current.
    pub fn with_source_policy_freshness(mut self) -> Self {
        if self.model.rsplit(';').next() == Some("mbert-offset-spans-v1") {
            self.is_stale = true;
        }
        self
    }
}
/// Conservative estimate shared by summary budgets and MCP responses.
pub fn estimate_tokens(text: &str) -> usize {
    (text.split_whitespace().count() as f32 * 1.8).ceil() as usize
}

#[cfg(test)]
mod search_source_tests {
    use super::*;
    #[test]
    fn shared_source_keeps_disk_and_json_encodings() {
        for source in [
            SearchSource::Meeting,
            SearchSource::Dictation,
            SearchSource::File,
        ] {
            let wire = serde_json::to_string(&source).unwrap();
            assert_eq!(wire, format!("\"{}\"", source.as_str()));
            assert_eq!(SearchSource::parse(source.as_str()), Some(source));
            assert_eq!(serde_json::from_str::<SearchSource>(&wire).unwrap(), source);
        }
        assert_eq!(SearchSource::parse("unknown"), None);
        assert_eq!(Speaker::parse("spk:legacy"), None);
    }
}
