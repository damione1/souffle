//! rmcp `ServerHandler` implementation: wires the MCP tool/resource surface
//! onto the read-only [`McpDb`] data layer in `db`.

use std::path::PathBuf;
use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::{
    Implementation, ListResourceTemplatesResult, ListResourcesResult, PaginatedRequestParams,
    ReadResourceRequestParams, ReadResourceResult, Resource, ResourceContents, ServerCapabilities,
    ServerInfo,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::db::{
    DictationSummary, IncludeSet, McpDb, MeetingDetail, MeetingSearchHit, MeetingSection,
    MeetingSummary,
};

const RESOURCE_URI_PREFIX: &str = "souffle://meeting/";

/// Number of meetings surfaced as individual `souffle://meeting/{id}`
/// resources. `list_resources` has no server-side pagination cursor of its
/// own here, so this caps the response instead of dumping the entire
/// history; `list_meetings`/`search_meetings` remain the tools for browsing
/// beyond this.
const MAX_LISTED_RESOURCES: i64 = 200;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListMeetingsArgs {
    /// Optional full-text filter on transcript text (FTS5 syntax); titles,
    /// notes and summaries are not searched. When omitted or blank, lists
    /// meetings newest first with no text filter.
    #[serde(default)]
    pub query: Option<String>,
    /// Inclusive lower bound on the meeting start time (ISO 8601 date or
    /// date-time; UTC when no offset is given). A date alone means midnight.
    #[serde(default)]
    pub from: Option<String>,
    /// Inclusive upper bound on the meeting start time (ISO 8601 date or
    /// date-time; UTC when no offset is given). A date alone means midnight,
    /// so it excludes meetings started later that day: pass the next day.
    #[serde(default)]
    pub to: Option<String>,
    /// Maximum number of meetings to return (default 20, capped at 200).
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetMeetingArgs {
    /// Meeting id, as returned by `list_meetings` or `search_meetings`.
    pub id: String,
    /// Which sections to include: any of "transcript", "summary", "notes",
    /// "metadata", "compact". Omit (or leave empty) to include everything.
    #[serde(default)]
    pub include: Option<Vec<MeetingSection>>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct LatestMeetingArgs {
    /// Which sections to include: any of "transcript", "summary", "notes",
    /// "metadata", "compact". Omit (or leave empty) to include everything.
    /// summary: overview; compact: lossy economical first pass; transcript:
    /// exact citations.
    #[serde(default)]
    pub include: Option<Vec<MeetingSection>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchMeetingsArgs {
    /// Full-text search query on transcript text (FTS5 syntax). A blank query
    /// returns no results.
    pub query: String,
    /// Maximum number of hits to return (default 20, capped at 200).
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListDictationsArgs {
    /// Maximum number of entries to return (default 20, capped at 200).
    #[serde(default)]
    pub limit: Option<u32>,
}

// The MCP spec requires a tool's structured output schema to be a JSON
// object at the root, so list-returning tools wrap their `Vec<T>` in a
// single-field struct rather than returning the array directly.

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MeetingListResult {
    pub meetings: Vec<MeetingSummary>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MeetingSearchResults {
    pub results: Vec<MeetingSearchHit>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DictationListResult {
    pub entries: Vec<DictationSummary>,
}

fn clamp_limit(limit: Option<u32>, default: i64) -> i64 {
    limit.map(|l| l as i64).unwrap_or(default).clamp(1, 200)
}

#[derive(Clone)]
pub struct SouffleMcpServer {
    db: Arc<McpDb>,
    app_socket: Option<PathBuf>,
    tool_router: ToolRouter<Self>,
}

impl SouffleMcpServer {
    /// Ask the app listening on `socket` to save an ongoing meeting's last
    /// segments before each meeting read.
    pub fn with_app_socket(mut self, socket: Option<PathBuf>) -> Self {
        self.app_socket = socket;
        self
    }

    fn flush_live_meeting(&self) {
        if let Some(socket) = &self.app_socket
            && self.db.has_ongoing_meeting().unwrap_or(false)
        {
            crate::live::request_flush(socket);
        }
    }
}

#[tool_router]
impl SouffleMcpServer {
    pub fn new(db: McpDb) -> Self {
        Self {
            db: Arc::new(db),
            app_socket: None,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        title = "List meetings",
        description = "List meetings, newest first, with an optional full-text query and date range filter. Ongoing meetings are listed live (ended_at: null, is_ongoing: true); the query matches their text saved so far, which can lack up to ~15 recent segments.",
        annotations(
            title = "List meetings",
            read_only_hint = true,
            destructive_hint = false
        )
    )]
    async fn list_meetings(
        &self,
        Parameters(args): Parameters<ListMeetingsArgs>,
    ) -> Result<Json<MeetingListResult>, String> {
        let limit = clamp_limit(args.limit, 20);
        self.db
            .list_meetings(
                args.query.as_deref(),
                args.from.as_deref(),
                args.to.as_deref(),
                limit,
            )
            .map(|meetings| Json(MeetingListResult { meetings }))
            .map_err(|e| e.to_string())
    }

    #[tool(
        title = "Get a meeting",
        description = "Get a meeting by id. Use summary for an overview, compact for a lossy economical first pass (check is_stale), transcript for exact citations. Includes notes and metadata. Ongoing meetings are readable live (ended_at: null, is_ongoing: true): the running app first saves every finished segment, so only the words still being transcribed are missing.",
        annotations(
            title = "Get a meeting",
            read_only_hint = true,
            destructive_hint = false
        )
    )]
    async fn get_meeting(
        &self,
        Parameters(args): Parameters<GetMeetingArgs>,
    ) -> Result<Json<MeetingDetail>, String> {
        let include = IncludeSet::from_sections(args.include.as_deref());
        self.flush_live_meeting();
        self.db
            .get_meeting(&args.id, include)
            .map(Json)
            .map_err(|e| e.to_string())
    }

    #[tool(
        title = "Search meeting transcripts",
        description = "Full-text search across meeting transcripts (not titles, notes or summaries), returning matched snippets ranked by relevance. Ongoing meetings are searchable live on their text saved so far: up to ~15 recent segments can be missing until the next save or a get_meeting / get_latest_meeting read.",
        annotations(
            title = "Search meeting transcripts",
            read_only_hint = true,
            destructive_hint = false
        )
    )]
    async fn search_meetings(
        &self,
        Parameters(args): Parameters<SearchMeetingsArgs>,
    ) -> Result<Json<MeetingSearchResults>, String> {
        let limit = clamp_limit(args.limit, 20);
        self.db
            .search_meetings(&args.query, limit)
            .map(|results| Json(MeetingSearchResults { results }))
            .map_err(|e| e.to_string())
    }

    #[tool(
        title = "Get the latest meeting",
        description = "Get the latest meeting; optional include selects summary (overview), compact (lossy economical first pass), transcript (exact citations), notes or metadata. Ongoing meetings are readable live (ended_at: null, is_ongoing: true): the running app first saves every finished segment, so only the words still being transcribed are missing.",
        annotations(
            title = "Get the latest meeting",
            read_only_hint = true,
            destructive_hint = false
        )
    )]
    async fn get_latest_meeting(
        &self,
        Parameters(args): Parameters<LatestMeetingArgs>,
    ) -> Result<Json<MeetingDetail>, String> {
        self.flush_live_meeting();
        self.db
            .latest_meeting(IncludeSet::from_sections(args.include.as_deref()))
            .map(Json)
            .map_err(|e| e.to_string())
    }

    #[tool(
        title = "List dictations",
        description = "List dictation history entries, newest first.",
        annotations(
            title = "List dictations",
            read_only_hint = true,
            destructive_hint = false
        )
    )]
    async fn list_dictations(
        &self,
        Parameters(args): Parameters<ListDictationsArgs>,
    ) -> Result<Json<DictationListResult>, String> {
        let limit = clamp_limit(args.limit, 20);
        self.db
            .list_dictations(limit)
            .map(|entries| Json(DictationListResult { entries }))
            .map_err(|e| e.to_string())
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for SouffleMcpServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_server_info(Implementation::from_build_env())
        .with_instructions(
            "Read-only access to Souffle meeting transcripts, summaries, notes, and dictation \
             history, stored locally in the user's Souffle app. Ongoing meetings are readable live \
             (with ended_at: null / is_ongoing: true): reading one first asks the running app to \
             save every finished segment. Search covers the text saved so far, which can lack up to \
             ~15 recent segments. Tools: \
             list_meetings (browse/filter), get_meeting (fetch one meeting by id), search_meetings \
             (full-text search), get_latest_meeting (most recent), list_dictations (dictation history). \
             Also exposes meetings as souffle://meeting/{id} resources: markdown with the title, \
             start time, summary, decisions, action items, open questions and transcript."
                .to_string(),
        )
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let meetings = self
            .db
            .list_meetings(None, None, None, MAX_LISTED_RESOURCES)
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        let resources = meetings
            .into_iter()
            .map(|m| Resource::new(format!("{RESOURCE_URI_PREFIX}{}", m.id), m.title))
            .collect();

        Ok(ListResourcesResult {
            resources,
            next_cursor: None,
            meta: None,
        })
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        Ok(ListResourceTemplatesResult {
            next_cursor: None,
            resource_templates: Vec::new(),
            meta: None,
        })
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResult, McpError> {
        let uri = request.uri.as_str();
        let Some(id) = uri.strip_prefix(RESOURCE_URI_PREFIX) else {
            return Err(McpError::resource_not_found(
                "resource_not_found",
                Some(json!({ "uri": uri })),
            ));
        };

        self.flush_live_meeting();
        let meeting = self.db.get_meeting(id, IncludeSet::all()).map_err(|e| {
            McpError::resource_not_found(e.to_string(), Some(json!({ "uri": uri })))
        })?;

        Ok(ReadResourceResult::new(vec![ResourceContents::text(
            render_meeting_resource(&meeting),
            request.uri.clone(),
        )]))
    }
}

fn render_meeting_resource(meeting: &MeetingDetail) -> String {
    let mut out = format!("# {}\n\n{}\n", meeting.title, meeting.started_at);

    if let Some(summary) = meeting.summary.as_deref().filter(|s| !s.trim().is_empty()) {
        out.push_str("\n## Summary\n\n");
        out.push_str(summary);
        out.push('\n');
    }

    if let Some(structured) = meeting.structured_summary.as_ref() {
        if !structured.decisions.is_empty() {
            out.push_str("\n## Decisions\n\n");
            for decision in &structured.decisions {
                out.push_str("- ");
                out.push_str(decision);
                out.push('\n');
            }
        }
        if !structured.action_items.is_empty() {
            out.push_str("\n## Action Items\n\n");
            for item in &structured.action_items {
                out.push_str("- ");
                if let Some(owner) = item.owner.as_deref().filter(|o| !o.is_empty()) {
                    out.push_str(owner);
                    out.push_str(": ");
                }
                out.push_str(&item.text);
                out.push('\n');
            }
        }
        if !structured.open_questions.is_empty() {
            out.push_str("\n## Open Questions\n\n");
            for question in &structured.open_questions {
                out.push_str("- ");
                out.push_str(question);
                out.push('\n');
            }
        }
    }

    let transcript = meeting.transcript.as_deref().unwrap_or("(no transcript)");
    out.push_str("\n## Transcript\n\n");
    out.push_str(transcript);
    out
}

#[cfg(test)]
mod section_contract_tests {
    use super::*;
    #[test]
    fn unknown_include_is_rejected_and_omitted_or_empty_stays_all() {
        assert!(
            serde_json::from_value::<GetMeetingArgs>(json!({"id":"m1","include":["transcipt"]}))
                .is_err()
        );
        for value in [json!({"id":"m1"}), json!({"id":"m1","include":[]})] {
            let args: GetMeetingArgs = serde_json::from_value(value).unwrap();
            assert_eq!(
                IncludeSet::from_sections(args.include.as_deref()),
                IncludeSet::all()
            );
        }
        let args: GetMeetingArgs = serde_json::from_value(
            json!({"id":"m1","include":["transcript","summary","notes","metadata","compact"]}),
        )
        .unwrap();
        assert_eq!(
            IncludeSet::from_sections(args.include.as_deref()),
            IncludeSet::all()
        );
        for (name, section) in [
            ("compact", MeetingSection::Compact),
            ("transcript", MeetingSection::Transcript),
            ("summary", MeetingSection::Summary),
            ("notes", MeetingSection::Notes),
            ("metadata", MeetingSection::Metadata),
        ] {
            let args: GetMeetingArgs =
                serde_json::from_value(json!({"id":"m1","include":[name]})).unwrap();
            assert_eq!(args.include, Some(vec![section]));
            let include = IncludeSet::from_sections(args.include.as_deref());
            assert_eq!(
                usize::from(include.compact)
                    + usize::from(include.transcript)
                    + usize::from(include.summary)
                    + usize::from(include.notes)
                    + usize::from(include.metadata),
                1
            );
        }
    }
    #[test]
    fn mcp_schema_enumerates_exact_meeting_sections() {
        let schema = serde_json::to_value(schemars::schema_for!(GetMeetingArgs)).unwrap();
        assert_eq!(
            schema["$defs"]["MeetingSection"]["enum"],
            json!(["compact", "transcript", "summary", "notes", "metadata"])
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_has_a_title_and_is_marked_read_only() {
        let tools = SouffleMcpServer::tool_router().list_all();
        assert_eq!(tools.len(), 5);
        for tool in tools {
            let annotations = tool.annotations.expect("annotations");
            assert!(tool.title.is_some(), "{} has no title", tool.name);
            assert_eq!(annotations.title, tool.title, "{}", tool.name);
            assert_eq!(annotations.read_only_hint, Some(true), "{}", tool.name);
            assert_eq!(annotations.destructive_hint, Some(false), "{}", tool.name);
        }
    }
}
