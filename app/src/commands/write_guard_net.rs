//! Every public command is either guarded by the state machine, an exempt
//! write with its justification, or read-only. A new command that fits none of
//! these lists fails the tests, so a write cannot skip the machine unnoticed.
//! The guard check is textual: a guarded command must mention the machine, the
//! capture start gate or the meeting ownership registry, directly or through a
//! command helper. Whether it does so before its effect is for review to judge.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Commands that consult the state machine before writing.
const GUARDED: &[&str] = &[
    "can_delete_model",
    "correct_meeting_paragraph",
    "delete_meeting",
    "delete_model",
    "download_model",
    "ensure_meeting_released",
    "export_meeting_audio_to_file",
    "export_meeting_to_file",
    "finalize_recording_before_quit",
    "halt_starting_capture",
    "handle_system_will_sleep",
    "install_update",
    "load_model",
    "recover_state",
    "register_shortcuts",
    "reset_input_sample_rate",
    "resume_meeting_recording",
    "save_edited_transcript",
    "save_meeting_audio_export",
    "save_meeting_export",
    "save_settings_observed_in_lane",
    "save_shortcuts",
    "start_file_transcription",
    "start_meeting_recording",
    "start_transcription",
    "start_transcription_loading_model",
    "stop_meeting_recording",
    "stop_transcription",
    "summarize_meeting",
    "summarize_meeting_typed",
    "summarize_meeting_with_settings",
    "undo_paragraph_correction",
];

/// Writes that deliberately skip the machine, with the reason they are safe.
const EXEMPT_WRITES: &[(&str, &str)] = &[
    (
        "accept_dictionary_suggestion",
        "dictionary catalog: the running pipeline keeps its snapshot, the next one rereads it",
    ),
    (
        "add_dictation_entry",
        "dictation history is independent of the audio lifecycle",
    ),
    (
        "add_dictionary_entry",
        "dictionary catalog: the running pipeline keeps its snapshot, the next one rereads it",
    ),
    (
        "add_meeting_participant",
        "participants of a live meeting are editable by design, accumulator and database stay in sync",
    ),
    (
        "add_session_correction",
        "live meeting correction, refused when no meeting accumulator exists",
    ),
    (
        "add_snippet",
        "snippet catalog is independent of the audio lifecycle",
    ),
    (
        "announce_dictation_start",
        "pill visibility only, no capture or persisted state",
    ),
    (
        "apply_live_paragraph_edit",
        "edits the live meeting itself, validated against the accumulator under live_edit_lock",
    ),
    (
        "apply_live_paragraph_edit_checked",
        "edits the live meeting itself, validated against the accumulator under live_edit_lock",
    ),
    (
        "cancel_file_transcription",
        "ends its own job, which gives the machine back itself",
    ),
    (
        "cancel_update_download",
        "update download is independent of capture; install is the guarded step",
    ),
    (
        "claim_style_proposal",
        "one bookkeeping key of the settings store, no preference and no capture state",
    ),
    (
        "clear_dictation_history",
        "dictation history is independent of the audio lifecycle",
    ),
    (
        "clear_dictionary",
        "dictionary catalog: the running pipeline keeps its snapshot, the next one rereads it",
    ),
    (
        "clear_sleep_paused_meeting",
        "dismisses the resume notice, no capture or persisted state",
    ),
    (
        "copy_text",
        "clipboard only, independent of the audio lifecycle",
    ),
    (
        "debug_record_system_audio",
        "bounded debug capture on its own tap, not exposed in the UI",
    ),
    (
        "delete_dictation_entry",
        "dictation history is independent of the audio lifecycle",
    ),
    (
        "delete_dictionary_entry",
        "dictionary catalog: the running pipeline keeps its snapshot, the next one rereads it",
    ),
    (
        "delete_file_transcript",
        "history of finished file transcriptions, independent of the audio lifecycle",
    ),
    (
        "delete_snippet",
        "snippet catalog is independent of the audio lifecycle",
    ),
    (
        "dictation_start_finished",
        "pill visibility only, no capture or persisted state",
    ),
    (
        "dismiss_dictionary_reminder",
        "marks a home reminder as read, no dictionary rule and no capture state",
    ),
    (
        "dismiss_dictionary_suggestion",
        "local suggestion queue, never rewrites a transcript",
    ),
    (
        "download_update",
        "update download is independent of capture; install is the guarded step",
    ),
    (
        "export_archive",
        "immediate export by product decision (SOU-090), a live meeting is exported as stored so far",
    ),
    (
        "finish_dictation_entry",
        "dictation history is independent of the audio lifecycle",
    ),
    (
        "flush_live_meeting_segments",
        "persists the live meeting's own finals, a no-op without an accumulator, serialized with the stop save by meeting_flush_lock",
    ),
    (
        "generate_compact_transcript",
        "derived cache keyed by the source transcript hash, a stale cache is never served",
    ),
    (
        "generate_compact_transcript_native",
        "derived cache keyed by the source transcript hash, a stale cache is never served",
    ),
    (
        "generate_compact_transcript_ready",
        "derived cache keyed by the source transcript hash, a stale cache is never served",
    ),
    (
        "handle_input_route_change",
        "microphone hot swap is allowed while recording (SOU-090)",
    ),
    (
        "learn_from_edit",
        "dictionary catalog: the running pipeline keeps its snapshot, the next one rereads it",
    ),
    ("notify_paste_failed", "user notification only"),
    (
        "paste_text",
        "clipboard and accessibility paste, intent is checked by the orchestrator",
    ),
    (
        "pill_announce_learned",
        "pill visibility only, a recording keeps the pill; its undo touches the dictionary catalog",
    ),
    (
        "pill_dictation_failed",
        "pill visibility lock, no capture or persisted state",
    ),
    (
        "pill_hold_begin",
        "pill visibility lock, no capture or persisted state",
    ),
    (
        "pill_hold_end",
        "pill visibility lock, no capture or persisted state",
    ),
    (
        "pill_hold_update",
        "pill visibility lock, no capture or persisted state",
    ),
    (
        "pill_offer_style",
        "pill visibility only, a recording keeps the pill; a yes goes through the settings writer",
    ),
    (
        "polish_dictation",
        "post-processing of a finished dictation, settings snapshot taken at call time",
    ),
    (
        "prewarm_dictation_polish",
        "loads the rewrite model for a dictation, no capture or persisted state",
    ),
    (
        "prime_input_route_snapshot",
        "boot-time device bookkeeping before any capture",
    ),
    (
        "pull_recommended_ollama_model",
        "summary model download, separate from the transcription model and capture",
    ),
    (
        "remove_meeting_participant",
        "participants of a live meeting are editable by design, accumulator and database stay in sync",
    ),
    (
        "rename_meeting",
        "title and notes of a live meeting are editable by design, accumulator and database stay in sync",
    ),
    (
        "repair_accessibility_permission",
        "TCC permission repair, independent of the engine state",
    ),
    (
        "request_permission",
        "TCC permission request, independent of the engine state",
    ),
    (
        "save_dictionary_alias",
        "dictionary catalog: the running pipeline keeps its snapshot, the next one rereads it",
    ),
    (
        "save_meeting_notes",
        "title and notes of a live meeting are editable by design, accumulator and database stay in sync",
    ),
    (
        "test_transcribe_wav",
        "debug entry, the engine actor refuses it while a recording session is active",
    ),
    (
        "undo_learned_alias",
        "dictionary catalog: the running pipeline keeps its snapshot, the next one rereads it",
    ),
    (
        "update_dictionary_entry",
        "dictionary catalog: the running pipeline keeps its snapshot, the next one rereads it",
    ),
    (
        "update_snippet",
        "snippet catalog is independent of the audio lifecycle",
    ),
    (
        "validate_dictionary_entry",
        "clears a review mark, the rules a running pipeline uses do not change",
    ),
];

/// Reads, probes, pure predicates, notices and system panel openers.
const READ_ONLY: &[&str] = &[
    "check_for_updates",
    "check_summary_providers",
    "correct_dictation_text",
    "dictation_captures_while_loading",
    "export_meeting_audio_filename",
    "export_meeting_filename",
    "export_meeting_preview",
    "frontmost_app_name",
    "get_app_version",
    "get_archive_export_progress",
    "get_data_stats",
    "get_default_settings",
    "get_diagnostics_bundle",
    "get_diagnostics_text",
    "get_download_progress",
    "get_input_sample_rate",
    "get_machine_state",
    "get_mcp_setup_info",
    "get_meeting",
    "get_meeting_audio",
    "get_meeting_delete_block",
    "get_mic_stall_notice",
    "get_model_status",
    "get_modifier_tap_status",
    "get_native_shortcuts",
    "get_permission_status",
    "get_release_notes_for_version",
    "get_settings",
    "get_settings_options",
    "get_shortcuts",
    "get_stored_settings",
    "get_system_audio_status",
    "get_system_audio_support",
    "get_transcription_catalog",
    "get_update_download_status",
    "get_update_install_block",
    "handle_system_did_wake",
    "install_blocked_reason",
    "is_clamshell",
    "is_laptop",
    "list_audio_devices",
    "list_calendars",
    "list_dictation_entries",
    "list_dictionary",
    "list_dictionary_suggestions",
    "list_meetings",
    "list_snippets",
    "list_todays_calendar_events",
    "meeting_callback_for_test",
    "meeting_participants",
    "microphone_refused",
    "open_apple_intelligence_settings",
    "open_calendar_settings",
    "open_permission_settings",
    "open_release_page",
    "open_system_settings",
    "peek_sleep_paused_meeting",
    "quit_needs_confirmation",
    "read_selected_text",
    "resolve_capture_device",
    "resolve_mcp_binary_path",
    "reveal_data_dir",
    "search_text",
    "settings_capture_busy",
    "starting_capture_stop_requested",
    "suggest_meeting_participants",
    "transcription_catalog_from_settings",
];

const GUARD_MARKERS: &[&str] = &[
    "machine",
    "capture_start",
    "meeting_access",
    "apply_transition",
];

/// How many command helpers deep a guard may sit below the public command.
const MAX_HELPER_DEPTH: usize = 3;

struct Commands {
    public: BTreeSet<String>,
    bodies: BTreeMap<String, String>,
}

fn commands() -> Commands {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/commands");
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .expect("read commands dir")
        .map(|entry| entry.expect("commands dir entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
        .filter(|path| !path.ends_with("write_guard_net.rs"))
        .collect();
    paths.sort();
    let mut public = BTreeSet::new();
    let mut bodies = BTreeMap::new();
    for path in paths {
        let source = std::fs::read_to_string(&path).expect("read command source");
        for line in source.lines() {
            let signature = line
                .strip_prefix("pub fn ")
                .or_else(|| line.strip_prefix("pub async fn "));
            if let Some(name) = signature.map(identifier) {
                public.insert(name.to_string());
            }
        }
        collect_bodies(&without_test_items(&source), &mut bodies);
    }
    Commands { public, bodies }
}

fn identifier(text: &str) -> &str {
    let end = text
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(text.len());
    &text[..end]
}

/// Index one past the brace that closes the block opening at `open`.
fn block_end(text: &str, open: usize) -> usize {
    let mut depth = 0usize;
    for (offset, c) in text[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return open + offset + 1;
                }
            }
            _ => {}
        }
    }
    text.len()
}

/// Drops `#[cfg(test)]` items so a test helper never counts as a guard.
fn without_test_items(source: &str) -> String {
    let mut kept = String::new();
    let mut rest = source;
    while let Some(at) = rest.find("#[cfg(test)]") {
        kept.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = match rest.find(['{', ';']) {
            Some(open) if rest.as_bytes()[open] == b'{' => block_end(rest, open),
            Some(semicolon) => semicolon + 1,
            None => rest.len(),
        };
        rest = &rest[end..];
    }
    kept.push_str(rest);
    kept
}

/// Maps every `fn` of the source, methods included, to its body.
fn collect_bodies(source: &str, bodies: &mut BTreeMap<String, String>) {
    let mut rest = source;
    while let Some(at) = rest.find("fn ") {
        let preceded = !ends_with_identifier(&rest[..at]);
        rest = &rest[at + 3..];
        let name = identifier(rest);
        if !preceded || name.is_empty() {
            continue;
        }
        let Some(open) = rest.find(['{', ';']) else {
            break;
        };
        if rest.as_bytes()[open] == b';' {
            continue;
        }
        let close = block_end(rest, open);
        bodies
            .entry(name.to_string())
            .or_insert_with(|| rest[..close].to_string());
    }
}

fn ends_with_identifier(text: &str) -> bool {
    text.chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A free call to `helper`, not a method or a longer name ending the same way.
fn calls(body: &str, helper: &str) -> bool {
    let call = format!("{helper}(");
    body.match_indices(&call).any(|(at, _)| {
        let before = &body[..at];
        !ends_with_identifier(before) && !before.ends_with('.')
    })
}

fn reaches_guard(commands: &Commands, name: &str, depth: usize) -> bool {
    let Some(body) = commands.bodies.get(name) else {
        return false;
    };
    if GUARD_MARKERS.iter().any(|marker| body.contains(marker)) {
        return true;
    }
    depth < MAX_HELPER_DEPTH
        && commands
            .bodies
            .keys()
            .filter(|helper| helper.as_str() != name && calls(body, helper))
            .any(|helper| reaches_guard(commands, helper, depth + 1))
}

fn classified() -> BTreeMap<&'static str, usize> {
    let mut counts = BTreeMap::new();
    let names = GUARDED
        .iter()
        .chain(EXEMPT_WRITES.iter().map(|(name, _)| name))
        .chain(READ_ONLY);
    for name in names {
        *counts.entry(*name).or_insert(0) += 1;
    }
    counts
}

#[test]
fn every_public_command_is_guarded_exempt_or_read_only() {
    let classified = classified();
    let unclassified: Vec<_> = commands()
        .public
        .into_iter()
        .filter(|name| !classified.contains_key(name.as_str()))
        .collect();
    assert!(
        unclassified.is_empty(),
        "new commands must consult the state machine and join GUARDED, or be listed in \
         EXEMPT_WRITES with a justification, or in READ_ONLY: {unclassified:?}"
    );
}

#[test]
fn classification_lists_are_disjoint_and_current() {
    let public = commands().public;
    let classified = classified();
    let duplicated: Vec<_> = classified.iter().filter(|(_, n)| **n > 1).collect();
    assert!(duplicated.is_empty(), "classified twice: {duplicated:?}");
    let stale: Vec<_> = classified
        .keys()
        .filter(|name| !public.contains(**name))
        .collect();
    assert!(stale.is_empty(), "no longer public commands: {stale:?}");
}

#[test]
fn guarded_commands_reach_the_state_machine() {
    let commands = commands();
    let unguarded: Vec<_> = GUARDED
        .iter()
        .filter(|name| !reaches_guard(&commands, name, 0))
        .collect();
    assert!(
        unguarded.is_empty(),
        "GUARDED commands that never consult the machine: {unguarded:?}"
    );
}

#[test]
fn exempt_writes_are_justified() {
    let unjustified: Vec<_> = EXEMPT_WRITES
        .iter()
        .filter(|(_, reason)| reason.trim().is_empty())
        .map(|(name, _)| name)
        .collect();
    assert!(
        unjustified.is_empty(),
        "exemptions without reason: {unjustified:?}"
    );
}
