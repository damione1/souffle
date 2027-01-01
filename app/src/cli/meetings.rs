//! `souffle meeting list` and `souffle meeting show`. They read the database
//! through the read-only layer of the MCP server, never through
//! [`crate::db::Database`]: opening that one creates or migrates the file, which
//! another version of the app may be using.

use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use clap::Args;
use souffle_mcp::db::{IncludeSet, McpDb, McpDbError, MeetingSummary};

use crate::engine::collapse_whitespace;
use crate::export;

#[derive(Args, Debug, PartialEq, Eq)]
pub(super) struct Listing {
    /// Only the meetings that started at this date or later
    #[arg(long, value_name = "DATE", value_parser = parse_date)]
    from: Option<DateTime<Utc>>,
    /// Only the meetings that started at this date or earlier
    #[arg(long, value_name = "DATE", value_parser = parse_date)]
    to: Option<DateTime<Utc>>,
    /// Print the N newest meetings only
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    limit: Option<u32>,
    /// Database to read [default: SOUFFLE_DB, then the one of Soufflé]
    #[arg(long, value_name = "PATH")]
    database: Option<PathBuf>,
    /// Print JSON instead of text
    #[arg(long)]
    pub(super) json: bool,
}

#[derive(Args, Debug, PartialEq, Eq)]
pub(super) struct Showing {
    /// The id of the meeting
    id: String,
    /// Database to read [default: SOUFFLE_DB, then the one of Soufflé]
    #[arg(long, value_name = "PATH")]
    database: Option<PathBuf>,
    /// Print JSON instead of Markdown
    #[arg(long)]
    pub(super) json: bool,
}

/// A date alone is midnight, and UTC is assumed without an offset, as in the
/// MCP server.
fn parse_date(raw: &str) -> Result<DateTime<Utc>, String> {
    let midnight = |day: NaiveDate| day.and_time(chrono::NaiveTime::MIN);
    DateTime::parse_from_rfc3339(raw)
        .map(|date| date.to_utc())
        .or_else(|_| {
            NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
                .or_else(|_| NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M"))
                .or_else(|_| NaiveDate::parse_from_str(raw, "%Y-%m-%d").map(midnight))
                .map(|date| date.and_utc())
        })
        .map_err(|_| "expected a date such as 2026-03-09 or 2026-03-09T14:30".to_owned())
}

pub(super) fn list(listing: &Listing) -> i32 {
    let path = super::database_path(listing.database.as_deref());
    print(render_list(&path, listing))
}

pub(super) fn show(showing: &Showing) -> i32 {
    let path = super::database_path(showing.database.as_deref());
    print(render_meeting(&path, showing))
}

fn print(rendered: Result<String, String>) -> i32 {
    let printed = rendered.and_then(|text| {
        let mut out = std::io::stdout().lock();
        out.write_all(text.as_bytes())
            .and_then(|()| out.flush())
            .map_err(|e| format!("Could not print the result: {e}"))
    });
    match printed {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

fn render_list(database: &Path, listing: &Listing) -> Result<String, String> {
    let bound = |date: Option<DateTime<Utc>>| date.map(|date| date.to_rfc3339());
    // SQLite reads a negative limit as none.
    let limit = listing.limit.map_or(-1, i64::from);
    let meetings = McpDb::open(database)
        .and_then(|db| {
            db.list_meetings(
                None,
                bound(listing.from).as_deref(),
                bound(listing.to).as_deref(),
                limit,
            )
        })
        .map_err(explain)?;
    if listing.json {
        return json_line(&meetings);
    }
    Ok(meetings.iter().map(line).collect())
}

fn line(meeting: &MeetingSummary) -> String {
    let started_at = DateTime::parse_from_rfc3339(&meeting.started_at).map_or_else(
        |_| meeting.started_at.clone(),
        |date| date.to_utc().format("%Y-%m-%d %H:%M").to_string(),
    );
    let duration = if meeting.is_ongoing {
        "in progress".to_owned()
    } else {
        export::humanize_duration(meeting.duration_seconds)
    };
    format!(
        "{:<36}  {started_at:<16}  {duration:<11}  {}\n",
        meeting.id,
        collapse_whitespace(&meeting.title)
    )
}

fn render_meeting(database: &Path, showing: &Showing) -> Result<String, String> {
    let db = McpDb::open(database).map_err(explain)?;
    if showing.json {
        let meeting = db.get_meeting(&showing.id, IncludeSet::all());
        return json_line(&meeting.map_err(explain)?);
    }
    db.get_meeting_with(
        &showing.id,
        IncludeSet::all(),
        export::render_paragraph_markdown,
    )
    .map(|meeting| export::render_detail_markdown(&meeting))
    .map_err(explain)
}

fn json_line(value: &impl serde::Serialize) -> Result<String, String> {
    serde_json::to_string(value)
        .map(|json| json + "\n")
        .map_err(|e| e.to_string())
}

/// The messages of the read-only layer are for the user of an MCP client.
fn explain(error: McpDbError) -> String {
    match error {
        McpDbError::NotFound(path) => format!(
            "No database at {}. Open Soufflé once to create it, or give another one with --database.",
            path.display()
        ),
        McpDbError::SchemaTooNew { found, expected } => format!(
            "This database comes from a newer Soufflé: it has version {found}, and this command \
             reads up to version {expected}. Update Soufflé."
        ),
        McpDbError::SchemaUnreadable(reason) => {
            format!("This file is not a database of Soufflé, or it cannot be read: {reason}")
        }
        McpDbError::Open(reason) | McpDbError::Query(reason) => format!(
            "Could not read the database: {reason}. If it comes from an old Soufflé, open the \
             current one once to update it."
        ),
        error @ (McpDbError::MeetingNotFound(_) | McpDbError::NoMeetings | McpDbError::Lock(_)) => {
            error.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::engine::Speaker;
    use crate::test_helpers::fixtures::{sample_meeting, test_db};
    use crate::transcript::{
        MeetingParticipant, MeetingTranscript, StructuredActionItem, StructuredSummary,
    };
    use serde_json::{Value, json};
    use souffle_schema::SCHEMA_VERSION;
    use tempfile::TempDir;

    fn listing() -> Listing {
        Listing {
            from: None,
            to: None,
            limit: None,
            database: None,
            json: false,
        }
    }

    fn showing(id: &str, json: bool) -> Showing {
        Showing {
            id: id.into(),
            database: None,
            json,
        }
    }

    fn meeting_at(id: &str, started_at: &str) -> MeetingTranscript {
        let mut meeting = sample_meeting(id);
        meeting.started_at = started_at.parse().unwrap();
        meeting.ended_at = Some(meeting.started_at + chrono::Duration::seconds(60));
        meeting
    }

    fn full_meeting() -> MeetingTranscript {
        let mut meeting = meeting_at("full", "2026-03-09T14:30:00Z");
        meeting.title = "Garden\nplanning".into();
        meeting.segments[0].speaker = Some(Speaker::Me);
        meeting.segments[1].speaker = Some(Speaker::Them);
        meeting.participants = vec![MeetingParticipant {
            name: "Ada Example".into(),
            email: Some("ada@example.com".into()),
            is_organizer: true,
            is_current_user: false,
        }];
        meeting.notes = Some("Bring seeds".into());
        meeting.summary = Some("We plan a garden.".into());
        meeting.structured_summary = Some(StructuredSummary {
            decisions: vec!["Plant beans".into()],
            action_items: vec![StructuredActionItem {
                text: "Buy soil".into(),
                owner: Some("Ada".into()),
            }],
            open_questions: vec!["When?".into()],
        });
        meeting
    }

    /// A closed database, as Soufflé leaves it.
    fn stored(meetings: &[MeetingTranscript]) -> (PathBuf, TempDir) {
        let (db, dir) = test_db();
        for meeting in meetings {
            db.save_meeting(meeting).unwrap();
        }
        (dir.path().join("test.db"), dir)
    }

    fn ids(path: &Path, listing: Listing) -> Vec<String> {
        let shown = render_list(
            path,
            &Listing {
                json: true,
                ..listing
            },
        );
        let meetings: Vec<Value> = serde_json::from_str(&shown.unwrap()).unwrap();
        meetings
            .iter()
            .map(|meeting| meeting["id"].as_str().unwrap().to_owned())
            .collect()
    }

    fn keys(value: &Value) -> Vec<&str> {
        let mut keys: Vec<_> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    }

    #[test]
    fn a_date_is_a_day_or_a_time_in_utc_without_an_offset() {
        for (raw, expected) in [
            ("2026-03-09", "2026-03-09T00:00:00Z"),
            ("2026-03-09T14:30", "2026-03-09T14:30:00Z"),
            ("2026-03-09T14:30:15", "2026-03-09T14:30:15Z"),
            ("2026-03-09T14:30:00Z", "2026-03-09T14:30:00Z"),
            ("2026-03-09T14:30:00+01:00", "2026-03-09T13:30:00Z"),
        ] {
            assert_eq!(
                parse_date(raw).unwrap(),
                expected.parse::<DateTime<Utc>>().unwrap()
            );
        }
        for raw in ["", "yesterday", "2026-02-30", "09/03/2026", "now"] {
            assert!(parse_date(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn meetings_are_listed_newest_first_within_the_bounds() {
        let (path, _dir) = stored(&[
            meeting_at("b", "2026-03-09T14:30:00Z"),
            meeting_at("c", "2026-03-10T00:00:00Z"),
            meeting_at("a", "2026-03-08T23:59:00Z"),
        ]);
        let date = |raw| Some(parse_date(raw).unwrap());
        assert_eq!(ids(&path, listing()), ["c", "b", "a"]);
        assert_eq!(
            ids(
                &path,
                Listing {
                    limit: Some(2),
                    ..listing()
                }
            ),
            ["c", "b"]
        );
        assert_eq!(
            ids(
                &path,
                Listing {
                    from: date("2026-03-09"),
                    ..listing()
                }
            ),
            ["c", "b"]
        );
        assert_eq!(
            ids(
                &path,
                Listing {
                    to: date("2026-03-09"),
                    ..listing()
                }
            ),
            ["a"]
        );
        // Both bounds are included.
        assert_eq!(
            ids(
                &path,
                Listing {
                    from: date("2026-03-09T15:30:00+01:00"),
                    to: date("2026-03-10"),
                    ..listing()
                }
            ),
            ["c", "b"]
        );
    }

    #[test]
    fn every_meeting_is_listed_without_a_limit() {
        let start: DateTime<Utc> = "2026-01-01T09:00:00Z".parse().unwrap();
        let meetings: Vec<_> = (0..205)
            .map(|n| {
                let date = start + chrono::Duration::hours(n);
                meeting_at(&format!("m{n}"), &date.to_rfc3339())
            })
            .collect();
        let (path, _dir) = stored(&meetings);
        assert_eq!(ids(&path, listing()).len(), 205);
        assert_eq!(render_list(&path, &listing()).unwrap().lines().count(), 205);
        assert_eq!(
            ids(
                &path,
                Listing {
                    limit: Some(203),
                    ..listing()
                }
            )
            .len(),
            203
        );
    }

    #[test]
    fn a_list_has_one_line_per_meeting_and_marks_the_one_in_progress() {
        let mut ongoing = meeting_at("ongoing", "2026-03-10T09:00:00Z");
        ongoing.ended_at = None;
        let (path, _dir) = stored(&[full_meeting(), ongoing]);
        let shown = render_list(&path, &listing()).unwrap();
        let lines: Vec<_> = shown.lines().collect();
        assert_eq!(lines.len(), 2, "{shown}");
        assert!(lines[0].starts_with("ongoing "), "{shown}");
        assert!(lines[0].ends_with("2026-03-10 09:00  in progress  Test Meeting"));
        assert!(lines[1].ends_with("2026-03-09 14:30  1m 0s        Garden planning"));

        let shown = render_list(
            &path,
            &Listing {
                json: true,
                ..listing()
            },
        )
        .unwrap();
        assert_eq!(shown.matches('\n').count(), 1);
        let shown: Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(
            keys(&shown[0]),
            [
                "duration_seconds",
                "ended_at",
                "has_compact",
                "has_notes",
                "has_summary",
                "id",
                "is_ongoing",
                "participants",
                "started_at",
                "title"
            ]
        );
        assert_eq!(shown[0]["is_ongoing"], json!(true));
        assert_eq!(shown[0]["ended_at"], Value::Null);
        assert_eq!(shown[1]["is_ongoing"], json!(false));
        assert_eq!(shown[1]["participants"], json!(["Ada Example"]));
        assert_eq!(shown[1]["has_notes"], json!(true));
        assert_eq!(shown[1]["has_summary"], json!(true));
    }

    #[test]
    fn a_meeting_is_shown_as_the_markdown_the_app_exports() {
        let meeting = full_meeting();
        let (path, _dir) = stored(std::slice::from_ref(&meeting));
        let shown = render_meeting(&path, &showing("full", false)).unwrap();
        assert!(
            shown.contains("- **End:** 2026-03-09 14:31 UTC\n"),
            "{shown}"
        );
        assert!(shown.contains("**Me** [0:00] Hello world"), "{shown}");

        let exported = export::render_meeting(&meeting, export::ExportFormat::Markdown).unwrap();
        let without = |text: &str, label: &str| -> Vec<String> {
            text.lines()
                .filter(|line| !line.starts_with(label))
                .map(String::from)
                .collect()
        };
        assert_eq!(
            without(&shown, "- **End:**"),
            without(&exported, "- **Engine:**")
        );
    }

    #[test]
    fn a_meeting_in_progress_or_edited_is_shown_as_it_is_stored() {
        let mut ongoing = meeting_at("ongoing", "2026-03-10T09:00:00Z");
        ongoing.ended_at = None;
        let mut edited = meeting_at("edited", "2026-03-09T09:00:00Z");
        edited.edited_transcript = Some("My own words".into());
        let (path, _dir) = stored(&[ongoing, edited]);
        let shown = render_meeting(&path, &showing("ongoing", false)).unwrap();
        assert!(shown.contains("- **End:** in progress\n"), "{shown}");
        let shown = render_meeting(&path, &showing("edited", false)).unwrap();
        assert!(
            shown.ends_with("## Transcript\n\nMy own words\n"),
            "{shown}"
        );
    }

    #[test]
    fn a_meeting_in_json_has_the_fields_of_the_mcp_server() {
        let (path, _dir) = stored(&[full_meeting()]);
        let shown = render_meeting(&path, &showing("full", true)).unwrap();
        assert_eq!(shown.matches('\n').count(), 1);
        let shown: Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(
            keys(&shown),
            [
                "compact_transcript",
                "duration_seconds",
                "ended_at",
                "id",
                "is_ongoing",
                "metadata",
                "notes",
                "started_at",
                "structured_summary",
                "summary",
                "title",
                "transcript"
            ]
        );
        assert_eq!(
            keys(&shown["metadata"]),
            [
                "calendar_event_id",
                "participants",
                "segment_count",
                "summary_generated_at",
                "summary_model"
            ]
        );
        assert_eq!(
            shown["transcript"],
            json!("Me: Hello world\n\nThem: second segment")
        );
        assert_eq!(shown["notes"], json!("Bring seeds"));
        assert_eq!(
            shown["structured_summary"]["action_items"][0]["owner"],
            json!("Ada")
        );
        assert_eq!(
            shown["metadata"]["participants"][0]["name"],
            json!("Ada Example")
        );
    }

    #[test]
    fn an_empty_database_has_an_empty_list_and_no_meeting() {
        let (path, _dir) = stored(&[]);
        assert_eq!(render_list(&path, &listing()).unwrap(), "");
        let json = render_list(
            &path,
            &Listing {
                json: true,
                ..listing()
            },
        );
        assert_eq!(json.unwrap(), "[]\n");
        for json in [false, true] {
            assert_eq!(
                render_meeting(&path, &showing("nope", json)).unwrap_err(),
                "Meeting not found: nope"
            );
        }
    }

    #[test]
    fn a_missing_database_is_reported_and_not_created() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("folder/souffle.db");
        for error in [
            render_list(&path, &listing()).unwrap_err(),
            render_meeting(&path, &showing("id", true)).unwrap_err(),
        ] {
            assert!(error.contains(&path.display().to_string()), "{error}");
            assert!(error.contains("--database"), "{error}");
        }
        assert!(!path.parent().unwrap().exists());
    }

    fn version(path: &Path) -> i64 {
        rusqlite::Connection::open(path)
            .unwrap()
            .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
            .unwrap()
    }

    fn change(path: &Path, sql: &str) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(sql).unwrap();
    }

    #[test]
    fn a_newer_database_is_refused_with_what_to_do() {
        let (path, _dir) = stored(&[full_meeting()]);
        let newer = SCHEMA_VERSION + 1;
        change(
            &path,
            &format!("UPDATE schema_version SET version = {newer}"),
        );
        for error in [
            render_list(&path, &listing()).unwrap_err(),
            render_meeting(&path, &showing("full", false)).unwrap_err(),
        ] {
            assert!(error.contains(&newer.to_string()), "{error}");
            assert!(error.contains("Update Soufflé."), "{error}");
            assert!(!error.contains("MCP"), "{error}");
        }
        assert_eq!(version(&path), newer);
    }

    /// Version 17 had no compact transcript.
    #[test]
    fn an_older_database_is_read_and_not_migrated() {
        let (path, _dir) = stored(&[full_meeting()]);
        for column in [
            "compact_transcript",
            "compact_model",
            "compact_rate",
            "compact_generated_at",
            "compact_is_stale",
            "compact_source_sha256",
        ] {
            change(&path, &format!("ALTER TABLE meetings DROP COLUMN {column}"));
        }
        change(&path, "UPDATE schema_version SET version = 17");
        assert_eq!(ids(&path, listing()), ["full"]);
        for json in [false, true] {
            render_meeting(&path, &showing("full", json)).unwrap();
        }
        assert_eq!(version(&path), 17);
    }

    #[test]
    fn another_file_is_not_taken_for_a_database() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "Not a database, only a few invented words.").unwrap();
        let error = render_list(&path, &listing()).unwrap_err();
        assert!(error.contains("not a database of Soufflé"), "{error}");
    }

    /// SQLite may put its own `-wal` and `-shm` files next to the database, as for
    /// any reader. The database itself does not change.
    #[test]
    fn reading_leaves_the_database_as_it_was() {
        let (path, _dir) = stored(&[full_meeting()]);
        let state = || {
            let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
            (std::fs::read(&path).unwrap(), modified)
        };
        let before = state();
        for json in [false, true] {
            render_list(&path, &Listing { json, ..listing() }).unwrap();
            render_meeting(&path, &showing("full", json)).unwrap();
        }
        assert!(before == state());
    }

    #[test]
    fn the_app_can_write_while_its_meetings_are_read() {
        let (db, dir): (Database, TempDir) = test_db();
        let path = dir.path().join("test.db");
        for id in ["one", "two"] {
            db.save_meeting(&sample_meeting(id)).unwrap();
            assert!(ids(&path, listing()).contains(&id.to_owned()));
        }
    }
}
