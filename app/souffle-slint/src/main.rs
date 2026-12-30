// SOU-187/191: standalone Slint shell backed by the real `AppState` (audio
// thread, engine actor, database) via `souffle_lib::bootstrap::bootstrap()` -
// no webview, no Tauri runtime. AC5 pattern: state and actions cross the
// Rust<->UI boundary as plain Slint properties and callbacks - direct
// in-process function calls, no IPC, no serialization.
//
// The packaged app's stderr goes nowhere: report errors through `tracing`,
// which reaches the log file.
#![deny(clippy::print_stderr)]
use souffle_slint::*;

mod action_guards;
mod app_branch_ui;
mod audio_player;
mod audio_ui;
#[cfg(test)]
mod command_link_tests;
mod command_link_ui;
mod command_shortcut;
mod data_ui;
mod detail_edit;
#[cfg(test)]
mod dictation_client_tests;
mod dictation_client_ui;
mod dictation_output;
mod edit_learning;
#[cfg(test)]
mod failures_tests;
#[cfg(test)]
mod file_transcription_tests;
mod file_transcription_ui;
mod ia_ui;
mod keyboard_layout;
mod lists_ui;
mod live_edit;
mod lost_session_ui;
mod markdown;
mod media_pause_ui;
mod meeting_idle_ui;
mod mic_stall_ui;
mod microphone_list;
mod model_ui;
mod new_meeting;
#[cfg(test)]
mod new_meeting_tests;
#[cfg(test)]
mod next_dictation_tests;
mod next_dictation_ui;
mod onboarding_flags;
mod onboarding_level;
mod onboarding_ui;
mod participants_ui;
mod paste_line;
mod pending_notes;
#[cfg(test)]
mod pending_notes_tests;
mod permissions_ui;
mod quit_shutdown;
mod resumed_meeting;
#[cfg(test)]
mod resumed_meeting_tests;
mod settings_drafts;
mod settings_instrumentation;
mod settings_io;
mod settings_kit;
mod settings_ui;
mod settings_values;
mod shortcut_capture;
mod shortcut_label;
#[cfg(test)]
mod sleep_dictation_tests;
mod sleep_dictation_ui;
mod style_offer_ui;
mod summary;
#[cfg(test)]
mod test_frames;
mod timeline;
mod transcript;
mod transcript_selection;
mod transcript_window;
#[cfg(test)]
mod translation_tests;
mod typography;
#[cfg(test)]
mod ui_feedback_tests;
#[cfg(test)]
mod upcoming_tests;
mod update_ui;
mod wake_resume_ui;
mod window_chrome;

use settings_values::SettingsCache;
use slint::Model;
use souffle_lib::app_events::{DictationFailure, PillHoldKind};
use souffle_lib::audio::AudioInputDevice;
use souffle_lib::calendar::{CalendarEvent, TodayCalendar};
use souffle_lib::command_link::CommandLink;
use souffle_lib::commands::{
    DictationDrain, FILE_TRANSCRIPTION_RUNNING, PolishedDictation, SettingsSaveOutcome,
};
use souffle_lib::db::dictation::DictationRewrite;
use souffle_lib::db::timeline::TimelineScope;
use souffle_lib::dictation_client::{ClientFeed, ErrorCode, Phase};
use souffle_lib::engine::{
    TranscriptionProfileSelection, TranscriptionRuntimePhase, TranscriptionSegment,
};
use souffle_lib::frontmost::FrontmostApp;
use souffle_lib::i18n::{self, UiLocale};
use souffle_lib::lock_ext::MutexExt;
use souffle_lib::native::bridge::{AppView, NativeAction};
use souffle_lib::permissions::{PermState, PermissionKind as DomainPermissionKind};
use souffle_lib::progress::ProgressChannel;
use souffle_lib::settings::{AppSettings, ShortcutSettings};
use souffle_lib::snippets::{DictationText, SnippetContext, SnippetDictation};
use souffle_lib::state::AppState;
use souffle_lib::state_machine::{AppStateMachine, FailureSource};
use souffle_lib::summary::{PolishOutcome, PolishSkip};
use souffle_lib::system_sleep::SleepMark;
use souffle_slint::failures::{RepeatedFailure, UserAction, log_safe};
mod live_transcript;
mod live_view;
use dictation_output::{Destination, DictationOutput, Recipient, destination};
use live_transcript::LiveTranscript;
use live_view::{LiveTranscriptState, push_dictation_words, push_live_blocks};
use next_dictation_ui::PreviousEnding;
use paste_line::PasteLine;
use souffle_lib::transcript::{MeetingCalendarContext, MeetingTranscript};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use transcript_selection::SelectionPoint;
use transcript_window::{TranscriptState, filter_transcript, mount_meeting, unmount_transcript};

/// `AppHandle` was Tauri's cloneable, 'static, `Send`+`Sync` handle used to
/// reach `AppState` from any thread/task. `Arc<AppState>` has exactly the
/// same properties directly, so this alias keeps every `handle: AppHandle`
/// parameter below unchanged, while removing the Tauri dependency itself.
type AppHandle = Arc<AppState>;

/// Notes autosave debounce, matching `NOTES_DEBOUNCE_MS` in
/// features/meeting/controller.svelte.ts.
const NOTES_DEBOUNCE: Duration = Duration::from_millis(800);

const ARCHIVE_EXPORT_POLL: Duration = Duration::from_millis(150);

/// What the shortcut recorder says about a refused key press (#360).
fn rejection_notice(rejection: shortcut_capture::Rejection) -> ShortcutNotice {
    match rejection {
        shortcut_capture::Rejection::MissingModifier => ShortcutNotice::MissingModifier,
        shortcut_capture::Rejection::UnusableKey => ShortcutNotice::UnusableKey,
    }
}

/// What the shortcut recorder says once a binding is saved.
fn saved_notice(swallows_character: bool) -> ShortcutNotice {
    if swallows_character {
        ShortcutNotice::TypesCharacter
    } else {
        ShortcutNotice::None
    }
}

/// Builds and persists one shortcut candidate without exposing rejected
/// values through the cache. `save_shortcuts` writes both bindings together,
/// so mutating the cache before it succeeds would let a later save commit a
/// previously rejected value.
fn persist_shortcut_candidate<E>(
    shortcuts_state: &Rc<RefCell<Option<ShortcutSettings>>>,
    field: ShortcutField,
    value: String,
    persist: impl FnOnce(ShortcutSettings) -> Result<(), E>,
) -> Result<Option<ShortcutSettings>, E> {
    let Some(mut candidate) = shortcuts_state.borrow().clone() else {
        return Ok(None);
    };
    match field {
        ShortcutField::Toggle => candidate.toggle = value,
        ShortcutField::Ptt => candidate.push_to_talk = value,
        ShortcutField::None => return Ok(None),
    }

    persist(candidate.clone())?;
    *shortcuts_state.borrow_mut() = Some(candidate.clone());
    Ok(Some(candidate))
}

/// Shared by the diagnostics and MCP snippet "Copy" buttons - no webview
/// clipboard API to fall back on in this headless shell (see the `arboard`
/// dependency comment in Cargo.toml).
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.set_text(text))
        .map_err(|e| e.to_string())
}

/// Shows why an action of Settings > System failed, in the status line of
/// the data card. Success clears an earlier failure, not an export's result.
fn show_data_action_outcome(window: &MainWindow, action: UserAction, result: Result<(), String>) {
    if result.is_ok() && !window.get_settings_data_export_status_is_error() {
        return;
    }
    window.set_settings_data_export_status_is_error(result.is_err());
    window.set_settings_data_export_status(action.outcome(result));
}

fn messages() -> &'static i18n::MessageStrings {
    &i18n::current().strings().messages
}

fn choose_archive_export_folder() -> Result<Option<String>, String> {
    let messages = messages();
    let output = std::process::Command::new("osascript")
        .args(["-e", "on run argv"])
        .args([
            "-e",
            "POSIX path of (choose folder with prompt (item 1 of argv))",
        ])
        .args(["-e", "end run"])
        .arg(messages.choose_export_folder)
        .output()
        .map_err(|error| i18n::fill(messages.folder_picker_failed, &[("error", &error)]))?;

    if output.status.success() {
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Ok((!path.is_empty()).then_some(path));
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("-128") || stderr.contains("User canceled") {
        Ok(None)
    } else {
        Err(stderr.trim().to_string())
    }
}

fn monitor_archive_export(weak: slint::Weak<MainWindow>, destination: String) {
    let worker = souffle_lib::async_runtime::spawn(async move {
        loop {
            if let Some(progress) = souffle_lib::commands::get_archive_export_progress()
                && progress.finished
            {
                return progress;
            }
            tokio::time::sleep(ARCHIVE_EXPORT_POLL).await;
        }
    });

    slint::spawn_local(async move {
        let result = worker
            .await
            .map_err(|error| i18n::fill(messages().export_interrupted, &[("error", &error)]));
        let Some(window) = weak.upgrade() else {
            return;
        };
        window.set_settings_data_exporting(false);
        match result {
            Ok(progress) => match progress.error {
                Some(error) => {
                    window.set_settings_data_export_status(error.into());
                    window.set_settings_data_export_status_is_error(true);
                }
                None => {
                    window.set_settings_data_export_status(destination.into());
                    window.set_settings_data_export_status_is_error(false);
                }
            },
            Err(error) => {
                tracing::error!("Archive export lost: {}", log_safe(&error));
                window.set_settings_data_export_status(error.into());
                window.set_settings_data_export_status_is_error(true);
            }
        }
    })
    .expect("slint event loop not running");
}

fn log_settings_save_outcome(context: &str, outcome: &SettingsSaveOutcome) {
    let result = match outcome {
        SettingsSaveOutcome::Observed { result, .. } => result,
        SettingsSaveOutcome::Unavailable { result, read_error } => {
            tracing::error!(
                "Settings unreadable after saving {context}: {}",
                log_safe(read_error)
            );
            result
        }
    };
    if let Err(error) = result {
        tracing::error!("Failed to save {context}: {}", log_safe(error));
    }
}

fn settings_save_failure_message(outcome: &SettingsSaveOutcome) -> String {
    let result = match outcome {
        SettingsSaveOutcome::Observed { result, .. }
        | SettingsSaveOutcome::Unavailable { result, .. } => result,
    };
    match result {
        Ok(()) => String::new(),
        Err(error) => error.user_message(),
    }
}

/// SOU-226 AC2: a save-error banner from a previous Settings session must
/// not resurface just because Settings is reopened - only an actual save
/// failure this session should show it. `on_settings_requested` calls this
/// before populating anything else, mirroring the
/// `window.set_settings_save_error("".into())` reset that used to run here
/// before it was dropped, unreplaced, in PR #260 (SOU-201).
fn reset_stale_save_error(window: &MainWindow) {
    window.set_settings_save_error("".into());
    window.set_settings_save_error_unavailable(false);
}

/// SOU-231: shared by `on_close_requested` (hide) and
/// `on_settings_quit_requested` (quit) so the two exit paths cannot drift -
/// captures the window's physical size, converts it to logical pixels
/// (rounding, not truncating, so a fractional scale factor cannot shave ~1px
/// per save), and submits it through the serialized settings worker. FIFO
/// ordering in `SettingsIoCoordinator::run_worker` guarantees this save is
/// processed before a subsequently enqueued quit.
fn capture_and_submit_window_geometry(
    window: &MainWindow,
    io: &Rc<settings_io::SettingsIoCoordinator>,
) {
    let size = window.window().size();
    let scale = window.window().scale_factor();
    let width = (size.width as f32 / scale).round() as u32;
    let height = (size.height as f32 / scale).round() as u32;
    io.submit(
        souffle_lib::commands::SettingsSaveLane::General,
        move |settings| {
            settings.window_width = width;
            settings.window_height = height;
        },
        |_order, outcome| log_settings_save_outcome("the window size", outcome),
    );
}

/// Switches the bundled Slint translation to the given locale. Called from
/// `settings_values.rs` whenever the user changes the language in the
/// Interface settings tab.
pub(crate) fn select_app_locale(window: &MainWindow, locale: AppLocale) {
    let locale_str = settings_ui::locale_from_slint(locale);
    if let Err(e) = slint::select_bundled_translation(locale_str) {
        tracing::error!("Interface language not applied: {}", log_safe(e));
    } else {
        window.global::<SettingsOptions>().invoke_localize();
        tracing::debug!("Interface language: {locale_str}");
    }
}

fn settle_onboarding_completion(
    outcome: &SettingsSaveOutcome,
    committed: impl FnOnce(),
    retained: impl FnOnce(String),
) {
    match settings_values::save_outcome_commit_status(outcome) {
        settings_values::SettingsCommitStatus::Committed => committed(),
        settings_values::SettingsCommitStatus::NotCommitted => {
            retained(settings_save_failure_message(outcome))
        }
    }
}

fn should_clear_committed_summary_add_draft(
    submitted_revision: u64,
    latest_revision: u64,
    submitted: &str,
    current: &str,
) -> bool {
    submitted_revision == latest_revision && submitted == current
}

fn clear_committed_summary_add_draft(
    window: &MainWindow,
    submitted_revision: u64,
    latest_revision: u64,
    submitted: &str,
) {
    if should_clear_committed_summary_add_draft(
        submitted_revision,
        latest_revision,
        submitted,
        window.get_settings_new_summary_template_draft().as_str(),
    ) {
        window.set_settings_new_summary_template_draft("".into());
    }
}

fn prime_summary_template_editor(
    window: &MainWindow,
    settings: &AppSettings,
    editing: &Rc<RefCell<String>>,
    drafts: &Rc<settings_drafts::SettingsDraftController>,
) {
    let current = editing.borrow().clone();
    let editing_id = settings_drafts::summary_editing_id(&current, settings);
    *editing.borrow_mut() = editing_id.clone();
    ia_ui::populate_summary_templates(window, settings, &editing_id);
    drafts.reapply_summary_template(window, &editing_id);
}

fn wire_summary_template_edit_callbacks(
    window: &MainWindow,
    settings_state: SettingsCache,
    editing: Rc<RefCell<String>>,
    drafts: Rc<settings_drafts::SettingsDraftController>,
) {
    let weak = window.as_weak();
    let settings_state_for_name = settings_state;
    let editing_for_name = editing.clone();
    let drafts_for_name = drafts.clone();
    window.on_settings_summary_template_name_changed(move |text| {
        let editing_id = editing_for_name.borrow().clone();
        if editing_id.is_empty() {
            return;
        }
        let weak = weak.clone();
        let settings_state = settings_state_for_name.clone();
        drafts_for_name.edit_summary_name(editing_id.clone(), text.to_string(), move |result| {
            match result {
                settings_drafts::DraftFlushResult::Committed => {
                    if let Some(window) = weak.upgrade() {
                        let guard = settings_state.borrow();
                        if let Some(settings) = guard.as_ref() {
                            ia_ui::populate_summary_templates(&window, settings, &editing_id);
                        }
                    }
                }
                settings_drafts::DraftFlushResult::NothingPending
                | settings_drafts::DraftFlushResult::RetainedAfterFailure => {}
            }
        });
    });

    let editing_for_prompt = editing;
    let drafts_for_prompt = drafts;
    window.on_settings_summary_template_prompt_changed(move |text| {
        let editing_id = editing_for_prompt.borrow().clone();
        if !editing_id.is_empty() {
            drafts_for_prompt.edit_summary_prompt(editing_id, text.to_string());
        }
    });
}

/// Re-reads the history from the database and rebuilds the Timeline model.
/// Without a search only the page on screen is read, with the kind and day
/// filters applied by the query, so every page holds a full page of entries
/// and the total counts the whole filtered history. A search matches titles
/// and texts across the whole filtered history, the chosen day included, and
/// pages through its matches. Reads the current filters and search straight off
/// the window (already the source of truth via its in-out properties) rather
/// than threading them through as parameters.
fn refresh_timeline(window: &MainWindow, tauri_handle: &AppHandle) {
    settings_kit::refresh_calendar_today(window);
    let scope = timeline_scope(window);
    let search_query = window.get_search_query().to_string();
    if search_query.trim().is_empty() {
        TIMELINE_SEARCH_GENERATION.fetch_add(1, Ordering::AcqRel);
        let db = &tauri_handle.db;
        let page = history_page(db, &scope, timeline::requested_page(window));
        window.set_timeline_has_matches(!page.groups.is_empty());
        timeline::show_page(window, page);
        file_transcription_ui::history_shown(window);
        window.set_timeline_is_empty(history_is_empty(db));
    } else {
        search_timeline(window, tauri_handle, scope, search_query);
    }
}

fn history_is_empty(db: &souffle_lib::db::Database) -> bool {
    db.count_timeline(&TimelineScope::default()).map_or_else(
        |e| {
            tracing::error!("Failed to count the history: {}", log_safe(e));
            true
        },
        |count| count == 0,
    )
}

/// A search reads the whole filtered history, so it runs off the UI thread,
/// which then reads nothing itself: it would wait for the search to release
/// the database. Typing fast starts several searches: a replaced one stops,
/// and only the newest one may write the window.
static TIMELINE_SEARCH_GENERATION: AtomicU64 = AtomicU64::new(0);

fn search_timeline(
    window: &MainWindow,
    tauri_handle: &AppHandle,
    scope: TimelineScope,
    search_query: String,
) {
    let generation = TIMELINE_SEARCH_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let is_current = move || TIMELINE_SEARCH_GENERATION.load(Ordering::Acquire) == generation;
    let requested = timeline::requested_page(window);
    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    souffle_lib::async_runtime::spawn_blocking(move || {
        let db = &handle.db;
        let found = match timeline::search_page(db, &scope, &search_query, requested, is_current) {
            Ok(Some(found)) => found,
            Ok(None) => return,
            Err(e) => {
                tracing::error!("Failed to search the history: {}", log_safe(e));
                timeline::page_of(Vec::new(), 0, timeline::HISTORY_PAGE_SIZE)
            }
        };
        let is_empty = history_is_empty(db);
        let _ = slint::invoke_from_event_loop(move || {
            if !is_current() {
                return;
            }
            if let Some(window) = weak.upgrade() {
                window.set_timeline_has_matches(found.total > 0);
                timeline::show_found(&window, found);
                file_transcription_ui::history_shown(&window);
                window.set_timeline_is_empty(is_empty);
            }
        });
    });
}

/// The part of the history the window's kind and day filters keep.
fn timeline_scope(window: &MainWindow) -> TimelineScope {
    let date = window.get_date_filter();
    let day = u32::try_from(date.month)
        .ok()
        .zip(u32::try_from(date.day).ok())
        .and_then(|(month, day)| chrono::NaiveDate::from_ymd_opt(date.year, month, day))
        .filter(|_| date.year > 0);
    TimelineScope {
        source: timeline::timeline_source(window.get_kind_filter()),
        during: day.map(timeline::day_span),
    }
}

/// Page `requested` of the history, or its last page when it no longer
/// reaches that far, read from the database alone.
fn history_page(
    db: &souffle_lib::db::Database,
    scope: &TimelineScope,
    requested: usize,
) -> timeline::HistoryPage {
    let size = timeline::HISTORY_PAGE_SIZE;
    let total = db.count_timeline(scope).unwrap_or_else(|e| {
        tracing::error!("Failed to count the history: {}", log_safe(e));
        0
    });
    let (page, page_count) = timeline::page_bounds(total, requested, size);
    let items = db
        .list_timeline(scope, page * size, Some(size))
        .unwrap_or_else(|e| {
            tracing::error!("Failed to list the history: {}", log_safe(e));
            Vec::new()
        });
    timeline::HistoryPage {
        groups: timeline::build_groups(&items),
        page,
        page_count,
        total,
    }
}

/// system-audio.ts's `liveSystemAudioState`: no snapshot yet means the
/// capture thread has not decided (mic still opening, tap still probing),
/// which is not the same as the tap having failed.
fn live_system_audio(
    status: Option<&souffle_lib::app_events::SystemAudioStatus>,
) -> LiveSystemAudio {
    match status {
        None => LiveSystemAudio::Pending,
        Some(s) if s.active => LiveSystemAudio::Active,
        Some(_) => LiveSystemAudio::Unavailable,
    }
}

/// Display name of the summary model `id` from the loaded catalogue, like
/// MeetingSummarySection.svelte's `generatedWithLabel`: the catalogue label
/// ("Apple Intelligence") when the id is listed, else the id itself.
fn summary_model_label(window: &MainWindow, id: &str) -> slint::SharedString {
    let ids = window.get_meeting_detail_summary_available_model_ids();
    let labels = window.get_meeting_detail_summary_available_models();
    (0..ids.row_count())
        .find(|&i| ids.row_data(i).as_deref() == Some(id))
        .and_then(|i| labels.row_data(i))
        .unwrap_or_else(|| id.into())
}

/// Parts of the meta line in MeetingHeaderSection.svelte (date, duration,
/// segment count, session count) for the completed-meeting case. Only the
/// values: the wording and date order are @tr() patterns in
/// meeting_detail.slint, so they follow the UI locale (SOU-246).
fn meeting_meta(meeting: &MeetingTranscript) -> MeetingMeta {
    let at = meeting.started_at.with_timezone(&chrono::Local);
    MeetingMeta {
        day: at.format("%d").to_string().into(),
        month: at.format("%m").to_string().into(),
        year: at.format("%Y").to_string().into(),
        hour: at.format("%H").to_string().into(),
        minute: at.format("%M").to_string().into(),
        duration: timeline::format_duration(meeting.duration_seconds).into(),
        segments: meeting.segments.len() as i32,
        sessions: meeting.recording_sessions.len() as i32,
    }
}

/// Mirrors `souffle_lib::export::ExportFormat` at the UI boundary
/// (`types.slint`'s `MeetingExportFormat`) - exhaustive, no `_ =>` arm, per
/// the closed-set callback contract. Only Slint -> Rust is ever
/// needed: the Export menu never displays a format read back from Rust.
fn export_format_from_slint(format: MeetingExportFormat) -> souffle_lib::export::ExportFormat {
    match format {
        MeetingExportFormat::Markdown => souffle_lib::export::ExportFormat::Markdown,
        MeetingExportFormat::Json => souffle_lib::export::ExportFormat::Json,
        MeetingExportFormat::Srt => souffle_lib::export::ExportFormat::Srt,
        MeetingExportFormat::Vtt => souffle_lib::export::ExportFormat::Vtt,
    }
}

/// How long after its last recording session stopped a meeting still offers
/// "Resume": long enough to pick up a meeting stopped too early, short
/// enough that an old meeting does not grow an unrelated tail.
const MEETING_RESUME_WINDOW_SECS: i64 = 60 * 60;

/// Whether the detail view offers to resume this meeting. An interrupted
/// meeting (no `ended_at`) always can; a stopped one can for
/// [`MEETING_RESUME_WINDOW_SECS`] after it stopped, or for as long as it is
/// the meeting the Mac's sleep stopped (SOU-295: however long the sleep).
fn meeting_can_resume(
    ended_at: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
    stopped_by_sleep: bool,
) -> bool {
    if stopped_by_sleep {
        return true;
    }
    match ended_at {
        None => true,
        Some(ended) => now.signed_duration_since(ended).num_seconds() <= MEETING_RESUME_WINDOW_SECS,
    }
}

/// Whether `meeting_id` is the meeting the Mac's sleep stopped and nothing
/// resumed or dismissed since (SOU-295).
fn stopped_by_sleep(handle: &AppHandle, meeting_id: &str) -> bool {
    handle.peek_sleep_paused_meeting().as_deref() == Some(meeting_id)
}

/// Loads a meeting and pushes it into MeetingDetail's properties - mirrors
/// `controller.svelte.ts`'s `openMeeting`/`loadMeeting` effect. The notes are
/// left out: a summary that arrives comes through here while the user may be
/// typing, and only [`open_meeting_detail`] fills them.
fn populate_meeting_detail(window: &MainWindow, handle: &AppHandle, meeting: &MeetingTranscript) {
    compression_ui::populate(window, meeting);
    window.set_active_meeting_id(meeting.id.clone().into());
    window.set_meeting_detail_title(meeting.title.clone().into());
    window.set_meeting_detail_meta(meeting_meta(meeting));
    window.set_meeting_detail_model_label(meeting.transcription_profile.model_label.clone().into());
    window.set_meeting_detail_can_resume(meeting_can_resume(
        meeting.ended_at,
        chrono::Utc::now(),
        stopped_by_sleep(handle, &meeting.id),
    ));
    window.set_meeting_detail_resume_error("".into());
    window.set_meeting_detail_delete_error("".into());
    window.set_meeting_detail_export_error("".into());
    window.set_meeting_detail_audio_export_error("".into());
    participants_ui::show_detail(window, &meeting.participants);
    window.set_meeting_detail_transcript_segment_count(meeting.segments.len() as i32);

    let summary_text = meeting.summary.clone().unwrap_or_default();
    let key_points: Vec<slint::SharedString> = summary::extract_key_points(&summary_text)
        .into_iter()
        .map(Into::into)
        .collect();
    window.set_meeting_detail_summary_body(summary::body_without_key_points(&summary_text).into());
    window.set_meeting_detail_summary(summary_text.into());
    window.set_meeting_detail_summary_is_stale(meeting.summary_is_stale);
    window.set_meeting_detail_summary_model_label(summary_model_label(
        window,
        meeting.summary_model.as_deref().unwrap_or_default(),
    ));
    window.set_meeting_detail_summary_key_points(
        std::rc::Rc::new(slint::VecModel::from(key_points)).into(),
    );
    let structured = meeting.structured_summary.clone().unwrap_or_default();
    let decisions: Vec<slint::SharedString> =
        structured.decisions.into_iter().map(Into::into).collect();
    let action_items: Vec<StructuredActionItem> = structured
        .action_items
        .into_iter()
        .map(|item| StructuredActionItem {
            text: item.text.into(),
            owner: item.owner.unwrap_or_default().into(),
        })
        .collect();
    let open_questions: Vec<slint::SharedString> = structured
        .open_questions
        .into_iter()
        .map(Into::into)
        .collect();
    window.set_meeting_detail_summary_decisions(
        std::rc::Rc::new(slint::VecModel::from(decisions)).into(),
    );
    window.set_meeting_detail_summary_action_items(
        std::rc::Rc::new(slint::VecModel::from(action_items)).into(),
    );
    window.set_meeting_detail_summary_open_questions(
        std::rc::Rc::new(slint::VecModel::from(open_questions)).into(),
    );
    summary_jobs::project(window, &meeting.id);
}

fn load_meeting_summary_models(window_weak: slint::Weak<MainWindow>, state: Arc<AppState>) {
    souffle_lib::async_runtime::spawn(async move {
        if let Ok(settings) = souffle_lib::settings::AppSettings::load(&state.db) {
            let providers = souffle_lib::summary::check_providers(&settings.ollama_url).await;
            let mut labels = vec![];
            let mut ids = vec![];
            for m in &providers.models {
                labels.push(m.label.clone().into());
                ids.push(m.id.clone().into());
            }

            let default_id =
                match souffle_lib::summary::choose_summary_model(&settings, &providers.models) {
                    Ok(id) => id,
                    Err(_) => "".to_string(),
                };
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    w.set_meeting_detail_summary_available_models(
                        std::rc::Rc::new(slint::VecModel::from(labels)).into(),
                    );
                    w.set_meeting_detail_summary_available_model_ids(
                        std::rc::Rc::new(slint::VecModel::from(ids)).into(),
                    );
                    // The meeting was populated before the catalogue arrived, so
                    // its "generated with" label may still be a raw id.
                    let shown = w.get_meeting_detail_summary_model_label();
                    w.set_meeting_detail_summary_model_label(summary_model_label(&w, &shown));

                    // Don't overwrite if the user already selected something else while this loaded,
                    // or if it's already set to a valid choice.
                    let current = w.get_meeting_detail_summary_selected_model_id();
                    if current.is_empty() {
                        w.set_meeting_detail_summary_selected_model_id(default_id.into());
                    }
                }
            });
        }
    });
}

/// Stops and drops any currently loaded audio player/progress timer -
/// dropping `AudioPlayer` stops its `cpal` stream. Called before loading a
/// different meeting's audio and when leaving MeetingDetail, so switching
/// meetings never leaves a stale stream playing in the background.
fn stop_audio_player(
    player: &Rc<RefCell<Option<audio_player::AudioPlayer>>>,
    progress_timer: &Rc<RefCell<Option<slint::Timer>>>,
) {
    AUDIO_LOAD_GENERATION.fetch_add(1, Ordering::Relaxed);
    *progress_timer.borrow_mut() = None;
    *player.borrow_mut() = None;
}

fn wire_meeting_detail_delete(
    window: &MainWindow,
    handle: AppHandle,
    player: Rc<RefCell<Option<audio_player::AudioPlayer>>>,
    progress_timer: Rc<RefCell<Option<slint::Timer>>>,
    transcript_state: Rc<RefCell<Option<TranscriptState>>>,
) {
    let weak = window.as_weak();
    window.on_meeting_detail_delete(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let id = window.get_active_meeting_id().to_string();
        if id.is_empty() {
            return;
        }
        match action_guards::delete_from_handler(&handle, &id) {
            Ok(()) => {
                pending_notes::discard(&id);
                stop_audio_player(&player, &progress_timer);
                wake_resume_ui::detail_closed(&window, &handle, &id);
                if stopped_by_sleep(&handle, &id) {
                    handle.clear_sleep_paused_meeting();
                }
                unmount_transcript(&window, &transcript_state);
                window.set_meeting_detail_delete_error("".into());
                window.set_active_meeting_id("".into());
                refresh_timeline(&window, &handle);
            }
            Err(souffle_lib::meeting_access::MeetingDeleteError::Blocked(_)) => {}
            Err(error) => {
                tracing::error!("Failed to delete a meeting: {}", log_safe(&error));
                window.set_meeting_detail_delete_error(error.to_string().into());
            }
        }
    });
}

fn wire_meeting_detail_rename(window: &MainWindow, handle: AppHandle) {
    let weak = window.as_weak();
    window.on_meeting_detail_rename(move |new_title| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let id = window.get_active_meeting_id().to_string();
        let state = Arc::clone(&handle);
        let renamed = souffle_lib::commands::rename_meeting(state, id, new_title.to_string());
        if renamed.is_ok() {
            window.set_meeting_detail_title(new_title);
            refresh_timeline(&window, &handle);
        }
        window.set_meeting_detail_export_error(UserAction::RenameMeeting.outcome(renamed));
    });
}

fn wire_timeline_item_removed(window: &MainWindow, handle: AppHandle) {
    let weak = window.as_weak();
    window.on_timeline_item_removed(move |kind, id| {
        let result = match kind {
            TimelineKind::Dictation => {
                souffle_lib::commands::delete_dictation_entry(Arc::clone(&handle), id.to_string())
            }
            TimelineKind::File => {
                souffle_lib::commands::delete_file_transcript(Arc::clone(&handle), id.to_string())
            }
            TimelineKind::Meeting => match action_guards::delete_from_handler(&handle, &id) {
                Ok(()) => Ok(()),
                Err(souffle_lib::meeting_access::MeetingDeleteError::Blocked(_)) => return,
                Err(error) => Err(error.to_string()),
            },
        };
        let Some(window) = weak.upgrade() else {
            return;
        };
        if let Err(error) = result {
            window.set_meeting_status_message(UserAction::DeleteHistoryItem.failed(error));
        } else {
            window.set_meeting_status_message("".into());
            if kind != TimelineKind::Meeting && window.get_expanded_dictation_id() == id {
                window.set_expanded_dictation_id("".into());
            }
            refresh_timeline(&window, &handle);
        }
    });
}

/// SOU-284: the open meeting's player, released while the window is closed
/// (the decoded recording is ~11.5 MB per minute) and reloaded, paused at
/// the same place, when it is shown again. Set once by `wire_callbacks`.
struct MeetingAudioParking {
    player: Rc<RefCell<Option<audio_player::AudioPlayer>>>,
    progress_timer: Rc<RefCell<Option<slint::Timer>>>,
    parked: RefCell<Option<audio_player::ParkedPosition>>,
}

/// Window closed (hidden): remember where the open meeting's player stood,
/// then drop it - its buffer, output stream and progress timer. A load still
/// in flight is abandoned and resumes from the first session's start.
fn release_meeting_audio_on_hide(window: &MainWindow) {
    let Some(parking) = MEETING_AUDIO_PARKING.with(|slot| slot.borrow().clone()) else {
        return;
    };
    let meeting_id = window.get_active_meeting_id().to_string();
    let loaded = parking
        .player
        .borrow()
        .as_ref()
        .map(|p| (p.session_index(), p.position_seconds()));
    let (session_index, seconds) = match loaded {
        Some(position) => position,
        None if window.get_meeting_detail_audio_loading() => (0, 0.0),
        None => return,
    };
    stop_audio_player(&parking.player, &parking.progress_timer);
    // An abandoned load returns before clearing its own flag (the generation
    // moved on): clear it here, or the re-show would read it as a newer load
    // in flight and never restore, leaving the spinner stuck.
    window.set_meeting_detail_audio_loading(false);
    if meeting_id.is_empty() {
        return;
    }
    // It was maybe playing: the button reads Play again.
    window.set_meeting_detail_audio_is_playing(false);
    *parking.parked.borrow_mut() = Some(audio_player::ParkedPosition {
        meeting_id,
        session_index,
        seconds,
    });
}

/// Window shown: reload the player released by the last close, paused at
/// its position, if that meeting is still the one open and nothing has
/// loaded audio since (a meeting stopped from the pill while hidden opens
/// its own detail and player).
fn restore_meeting_audio_on_show(window: &MainWindow) {
    let Some(parking) = MEETING_AUDIO_PARKING.with(|slot| slot.borrow().clone()) else {
        return;
    };
    let Some(parked) = parking.parked.borrow_mut().take() else {
        return;
    };
    if parking.player.borrow().is_some()
        || window.get_meeting_detail_audio_loading()
        || window.get_active_meeting_id().as_str() != parked.meeting_id
    {
        return;
    }
    let sessions = souffle_lib::commands::get_meeting_audio(parked.meeting_id.clone())
        .inspect_err(|e| tracing::error!("Failed to list meeting audio: {}", log_safe(e)))
        .unwrap_or_default();
    let Some((session_index, path, seconds)) = audio_player::plan_resume(&sessions, &parked) else {
        reset_meeting_audio_labels(window);
        window.set_meeting_detail_has_audio(false);
        return;
    };
    load_session_audio(
        window,
        session_index,
        std::path::PathBuf::from(path),
        SessionAudioStart {
            seconds,
            request: AudioRequest::Page,
        },
        &parking.player,
        &parking.progress_timer,
        window.as_weak(),
    );
}

/// Reflects the player's position/playing state into the window - what the
/// progress tick does, and what a seek or pause does directly now that the
/// tick only runs during playback (SOU-284).
fn project_audio_position(window: &MainWindow, p: &audio_player::AudioPlayer) {
    window.set_meeting_detail_audio_progress(p.progress());
    window.set_meeting_detail_audio_position_seconds(p.position_seconds() as f32);
    window.set_meeting_detail_audio_session_index(p.session_index() as i32);
    window.set_meeting_detail_audio_position_label(
        timeline::format_duration(p.position_seconds()).into(),
    );
    window.set_meeting_detail_audio_is_playing(p.is_playing());
}

/// Repeatedly (150ms) reflects the loaded player's real position/playing
/// state into the window's properties - mirrors the `<audio>` element's
/// `timeupdate` event that `MeetingAudioPlayerSection.svelte` listens to.
///
/// SOU-284: runs only while playing. Started by the play paths (the
/// play/pause button, a session load that resumes playback), stopped by
/// pause, and by its own tick once the track has run out: `fill_buffer`
/// can only clear `playing`, so the tick also calls `pause()` to stop the
/// output unit. Stopping from inside the callback is fine; the `Timer`
/// itself stays in `progress_timer` (never dropped from its own callback).
fn start_audio_progress_timer(
    weak: slint::Weak<MainWindow>,
    player: Rc<RefCell<Option<audio_player::AudioPlayer>>>,
    progress_timer: &Rc<RefCell<Option<slint::Timer>>>,
) {
    let timer_slot = Rc::downgrade(progress_timer);
    let mut slot = progress_timer.borrow_mut();
    let timer = slot.get_or_insert_with(slint::Timer::default);
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(150),
        move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let guard = player.borrow();
            let Some(p) = guard.as_ref() else {
                return;
            };
            if !p.is_playing() {
                // End of track: stop the output unit too.
                p.pause();
                if let Some(slot) = timer_slot.upgrade()
                    && let Some(timer) = slot.borrow().as_ref()
                {
                    timer.stop();
                }
            }
            project_audio_position(&window, p);
        },
    );
}

fn stop_audio_progress_timer(progress_timer: &Rc<RefCell<Option<slint::Timer>>>) {
    if let Some(timer) = progress_timer.borrow().as_ref() {
        timer.stop();
    }
}

fn spawn_settings_load_stage<T: Send + 'static>(
    weak: slint::Weak<MainWindow>,
    settings_io: Rc<settings_io::SettingsIoCoordinator>,
    token: settings_io::SettingsLoadToken,
    label: &'static str,
    worker: tokio::task::JoinHandle<Result<T, String>>,
    publish: impl FnOnce(&MainWindow, T) + 'static,
) {
    slint::spawn_local(async move {
        let result = match worker.await {
            Ok(result) => result,
            Err(error) => Err(format!("Failed to join {label} worker: {error}")),
        };
        if !settings_io.accepts_load(token) {
            return;
        }
        match result {
            Ok(value) => {
                if let Some(window) = weak.upgrade() {
                    publish(&window, value);
                }
            }
            Err(error) => tracing::error!("Failed to load {label}: {}", log_safe(error)),
        }
    })
    .expect("slint event loop not running");
}

/// Populates the calendar picker without prompting - mirrors
/// `loadCalendars()`'s own guard (only queries EventKit when the
/// integration is already on, which implies access was granted before).
fn load_calendars_if_enabled(
    window: &MainWindow,
    settings_state: &SettingsCache,
    settings_io: Rc<settings_io::SettingsIoCoordinator>,
) {
    let Some(token) = settings_io.current_load_token() else {
        return;
    };
    let (enabled, selected_ids) = {
        let guard = settings_state.borrow();
        match guard.as_ref() {
            Some(settings) => (
                settings.calendar_integration_enabled,
                settings.calendar_selected_ids.clone(),
            ),
            None => return,
        }
    };
    if !enabled {
        settings_ui::populate_calendars(
            window,
            &[],
            &[],
            souffle_lib::calendar::authorization_state(),
        );
        return;
    }
    let weak = window.as_weak();
    let worker = souffle_lib::async_runtime::spawn_blocking(souffle_lib::calendar::list_calendars);
    slint::spawn_local(async move {
        let result = worker.await;
        if !settings_io.accepts_load(token) {
            return;
        }
        let Some(window) = weak.upgrade() else {
            return;
        };
        match result {
            Ok(Ok(calendars)) => settings_ui::populate_calendars(
                &window,
                &calendars,
                &selected_ids,
                PermState::Granted,
            ),
            Ok(Err(_)) | Err(_) => {
                settings_ui::populate_calendars(&window, &[], &selected_ids, PermState::Denied)
            }
        }
    })
    .expect("slint event loop not running");
}

/// Today's meetings as last read from the calendar, and the timer that moves
/// their rows from "up next" to "in progress" to over.
#[derive(Default)]
struct Upcoming {
    events: Rc<RefCell<Vec<CalendarEvent>>>,
    timer: slint::Timer,
}

thread_local! {
    // UI thread only. The timer needs an owner that outlives `wire_callbacks`:
    // a dropped `slint::Timer` never fires.
    static UPCOMING: Upcoming = Upcoming::default();
}

const UPCOMING_REFRESH: Duration = Duration::from_secs(30);

/// Shows what `refresh_upcoming` or the reminder task read, unless it is
/// outdated. Nothing else fills or empties the list.
fn show_today(
    window: &MainWindow,
    handle: &AppHandle,
    today: &TodayCalendar,
    cache: &Rc<RefCell<Vec<CalendarEvent>>>,
) {
    if !handle.today.accept(today) {
        return;
    }
    window.set_settings_calendar_permission(settings_ui::perm_state_to_slint(today.permission));
    *cache.borrow_mut() = today.events.clone();
    timeline::refresh_upcoming_rows(window, &today.events, chrono::Utc::now());
}

/// Port of calendar/controller.svelte.ts `refresh()`. EventKit stays off
/// the UI thread (`list_todays_calendar_events` is spawn_blocking inside).
/// The saved setting tells whether the calendar is on: the window can lag.
fn refresh_upcoming(
    window: &MainWindow,
    handle: &AppHandle,
    cache: Rc<RefCell<Vec<CalendarEvent>>>,
) {
    let handle = handle.clone();
    let weak = window.as_weak();
    slint::spawn_local(async move {
        match souffle_lib::commands::list_todays_calendar_events(handle.clone()).await {
            Ok(today) => {
                if let Some(window) = weak.upgrade() {
                    show_today(&window, &handle, &today, &cache);
                }
            }
            Err(e) => tracing::warn!("Failed to load today's calendar: {}", log_safe(e)),
        }
    })
    .expect("slint event loop not running");
}

async fn start_meeting_from_event(
    handle: AppHandle,
    weak: slint::Weak<MainWindow>,
    event: CalendarEvent,
    live_state: LiveTranscriptState,
) -> Result<(), String> {
    ensure_model_ready(&handle).await?;
    let title = event.title.clone();
    let context = MeetingCalendarContext {
        event_id: event.id.clone(),
        participants: event.participants.clone(),
        description: event.description.clone(),
    };
    // Off the UI thread, like `start_meeting` (SOU-258).
    souffle_lib::commands::start_meeting_recording(
        handle,
        title,
        Some(context),
        live_segment_channel(weak, live_state),
    )
    .await
}

/// Runs the real `check_summary_providers()` network/availability check and
/// repopulates the whole IA tab from the result - shared by settings-open
/// and the "Retry" button, since both need the same round trip. `slint::
/// spawn_local`, not `souffle_lib::async_runtime::spawn`: this closes over
/// `Rc<RefCell<..>>` state, which is not `Send`.
struct SummaryRefreshState {
    generation: Cell<u64>,
    url_edited: Cell<bool>,
    status: Rc<RefCell<Option<souffle_lib::summary::SummaryProvidersStatus>>>,
}

impl SummaryRefreshState {
    fn new(status: Rc<RefCell<Option<souffle_lib::summary::SummaryProvidersStatus>>>) -> Self {
        Self {
            generation: Cell::new(0),
            url_edited: Cell::new(false),
            status,
        }
    }

    fn begin_session(&self) {
        let _ = self.invalidate();
        self.url_edited.set(false);
    }

    fn mark_url_edited(&self) -> u64 {
        self.url_edited.set(true);
        self.invalidate()
    }

    fn project_url_if_pristine(&self, window: &MainWindow, url: &str) {
        if !self.url_edited.get() {
            window.set_settings_ollama_url(url.into());
        }
    }

    fn begin(&self) -> u64 {
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        generation
    }

    fn invalidate(&self) -> u64 {
        self.begin()
    }

    fn accepts(&self, generation: u64) -> bool {
        self.generation.get() == generation
    }
}

fn summary_refresh_after_settings_response(order: settings_io::SettingsResponseOrder) -> bool {
    match order {
        settings_io::SettingsResponseOrder::LatestVisible
        | settings_io::SettingsResponseOrder::Intermediate => true,
        settings_io::SettingsResponseOrder::LatestHidden
        | settings_io::SettingsResponseOrder::Stale => false,
    }
}

fn refresh_summary_providers(
    weak: slint::Weak<MainWindow>,
    handle: AppHandle,
    settings_state: SettingsCache,
    refresh_state: Rc<SummaryRefreshState>,
    summary_template_editing: Rc<RefCell<String>>,
    settings_drafts: Rc<settings_drafts::SettingsDraftController>,
    settings_io: Rc<settings_io::SettingsIoCoordinator>,
) {
    let Some(token) = settings_io.current_load_token() else {
        return;
    };
    let generation = refresh_state.begin();
    if let Some(window) = weak.upgrade() {
        window.set_settings_ollama_checking(true);
        window.set_settings_summary_refresh_error("".into());
    }
    slint::spawn_local(async move {
        let handle_for_check = handle.clone();
        // `check_summary_providers` awaits a reqwest call, which needs an
        // ambient Tokio reactor; `slint::spawn_local`'s own executor (the
        // Slint event loop) isn't one, so awaiting it directly here panics
        // with "there is no reactor running" the first time Settings opens.
        // Route it through the global Tokio runtime instead, same as
        // `load_model_in_background` does for its own blocking work.
        let status = souffle_lib::async_runtime::spawn(async move {
            let state = Arc::clone(&handle_for_check);
            souffle_lib::commands::check_summary_providers(state).await
        })
        .await
        .map_err(|e| format!("Join check_summary_providers task: {e}"))
        .and_then(|r| r);
        if !settings_io.accepts_load(token) || !refresh_state.accepts(generation) {
            return;
        }
        let Some(window) = weak.upgrade() else {
            return;
        };
        window.set_settings_ollama_checking(false);
        let status = match status {
            Ok(status) => status,
            Err(error) => {
                tracing::error!(
                    "Failed to check the summary providers: {}",
                    log_safe(&error)
                );
                window.set_settings_summary_refresh_error(error.into());
                return;
            }
        };
        let guard = settings_state.borrow();
        let Some(settings) = guard.as_ref() else {
            return;
        };
        ia_ui::populate_intelligence(&window, settings, &status);
        ia_ui::populate_dictation_polish(&window, settings);
        let displayed_polish_id = window.get_settings_active_dictation_polish_id();
        settings_drafts.reapply_polish_prompt(&window, displayed_polish_id.as_str());
        let current_editing_id = summary_template_editing.borrow().clone();
        let editing_id = settings_drafts::summary_editing_id(&current_editing_id, settings);
        *summary_template_editing.borrow_mut() = editing_id.clone();
        ia_ui::populate_summary_templates(&window, settings, &editing_id);
        settings_drafts.reapply_summary_template(&window, &editing_id);
        drop(guard);
        *refresh_state.status.borrow_mut() = Some(status);
    })
    .expect("slint event loop not running");
}

thread_local! {
    // UI-owned shutdown failures outlive asynchronous model snapshots. Only
    // another explicit Quit attempt clears this higher-priority diagnostic.
    static QUIT_FAILURE: RefCell<Option<slint::SharedString>> = const { RefCell::new(None) };
}

fn project_model_error(window: &MainWindow, message: slint::SharedString) {
    thread_local! {
        // An engine in error is projected again on every runtime refresh.
        static FAILURE: RepeatedFailure = RepeatedFailure::default();
    }
    let status = if message.is_empty() {
        Ok(())
    } else {
        Err(&message)
    };
    if let Some(error) = FAILURE.with(|failure| failure.news(&status)) {
        tracing::error!("Transcription model error: {error}");
    }
    QUIT_FAILURE.with(|failure| {
        window.set_settings_model_error_message(
            failure.borrow().as_ref().unwrap_or(&message).clone(),
        );
    });
}

fn project_model_machine_error(
    window: &MainWindow,
    machine: Result<souffle_lib::state_machine::AppStateMachine, String>,
) {
    if let Ok(machine) = &machine {
        window.set_settings_backend_capture_busy(machine.is_recording());
        update_ui::refresh_install_block(
            window,
            souffle_lib::commands::install_blocked_reason(machine),
        );
    }
    if let Ok(souffle_lib::state_machine::AppStateMachine::Error { message, .. }) = machine {
        project_model_error(window, message.into());
    }
}

fn retain_quit_failure(window: &MainWindow, message: String) {
    QUIT_FAILURE.with(|failure| *failure.borrow_mut() = Some(message.into()));
    project_model_error(window, "".into());
}

fn clear_quit_failure(window: &MainWindow) {
    QUIT_FAILURE.with(|failure| *failure.borrow_mut() = None);
    project_model_error(window, "".into());
}

/// Pushes the model picker's option list + current status - AC2's own
/// state (download/load) is read via `get_model_status`, never
/// reimplemented; this only formats what it returns.
fn load_transcription_model_state(
    window: &MainWindow,
    handle: &AppHandle,
    settings_state: &SettingsCache,
    model_options_state: &Rc<RefCell<Vec<model_ui::FlatModelOption>>>,
    settings_io: Rc<settings_io::SettingsIoCoordinator>,
) {
    let Some(token) = settings_io.current_load_token() else {
        return;
    };
    let model_revision = MODEL_SELECTION_REVISION.load(Ordering::Acquire);
    let unload_timeout_minutes = settings_state
        .borrow()
        .as_ref()
        .map(|s| s.model_unload_timeout_minutes)
        .unwrap_or(0);
    let unload_timeout_options =
        souffle_lib::settings::SettingsOptions::current().model_unload_timeout_minutes;
    let weak = window.as_weak();
    let model_options_state = model_options_state.clone();
    let worker_handle = handle.clone();
    let worker = souffle_lib::async_runtime::spawn_blocking(move || {
        let catalog = souffle_lib::commands::get_transcription_catalog(worker_handle.clone())?;
        let status = souffle_lib::commands::get_model_status(
            worker_handle.clone(),
            model_ui::selected_profile(&catalog),
        )?;
        let machine = worker_handle.current_machine_state();
        Ok::<_, String>((catalog, status, machine))
    });
    slint::spawn_local(async move {
        let result = match worker.await {
            Ok(result) => result,
            Err(error) => Err(format!("Failed to join model state worker: {error}")),
        };
        if !settings_io.accepts_load(token)
            || MODEL_SELECTION_REVISION.load(Ordering::Acquire) != model_revision
        {
            return;
        }
        let Some(window) = weak.upgrade() else {
            return;
        };
        match result {
            Ok((catalog, status, machine)) => {
                model_ui::populate_options(
                    &window,
                    &catalog,
                    unload_timeout_minutes,
                    &unload_timeout_options,
                );
                window
                    .set_header_model_label(model_ui::selected_model_short_label(&catalog).into());
                *model_options_state.borrow_mut() =
                    model_ui::list_available_model_options(&catalog);
                model_ui::populate_runtime(&window, status.phase);
                project_model_machine_error(&window, machine);
            }
            Err(error) => project_model_error(&window, error.into()),
        }
    })
    .expect("slint event loop not running");
}

/// Only this projection writes the main window's model phase. Opening Settings,
/// startup and native transitions all read the same backend snapshot, including
/// background loads and idle unloads. No poll timer or optimistic ready flag.
/// Every state transition asks for a runtime refresh, and each refresh reads the
/// status on its own blocking thread. Two transitions back to back (a model
/// swap does Unload then UnloadComplete) can finish out of order, and the
/// stale "Unloading" read used to land last and freeze the header and the
/// Dictate / Meeting buttons. Only the newest refresh may write the window.
static MODEL_REFRESH_GENERATION: AtomicU64 = AtomicU64::new(0);

fn begin_model_refresh() -> u64 {
    MODEL_REFRESH_GENERATION.fetch_add(1, Ordering::AcqRel) + 1
}

fn is_latest_model_refresh(generation: u64) -> bool {
    MODEL_REFRESH_GENERATION.load(Ordering::Acquire) == generation
}

fn refresh_model_runtime(weak: slint::Weak<MainWindow>, handle: AppHandle) {
    let generation = begin_model_refresh();
    let worker_handle = handle.clone();
    let worker = souffle_lib::async_runtime::spawn_blocking(move || {
        let catalog = souffle_lib::commands::get_transcription_catalog(worker_handle.clone())?;
        let status = souffle_lib::commands::get_model_status(
            worker_handle.clone(),
            model_ui::selected_profile(&catalog),
        )?;
        Ok::<_, String>((catalog, status, worker_handle.current_machine_state()))
    });
    slint::spawn_local(async move {
        let result = worker
            .await
            .map_err(|error| format!("Failed to join model refresh worker: {error}"))
            .and_then(|result| result);
        if !is_latest_model_refresh(generation) {
            return;
        }
        let Some(window) = weak.upgrade() else {
            return;
        };
        match result {
            Ok((catalog, status, machine)) => {
                window
                    .set_header_model_label(model_ui::selected_model_short_label(&catalog).into());
                model_ui::populate_runtime(&window, status.phase);
                project_model_machine_error(&window, machine);
            }
            Err(error) => project_model_error(&window, error.into()),
        }
    })
    .expect("slint event loop not running");
}

/// Reuse the selected-profile transition used by Settings after first-run
/// onboarding has made its choices. A configured installation never needs to
/// reselect its model just to warm the engine on a new process launch.
fn initialize_model_at_startup(
    window: &MainWindow,
    handle: AppHandle,
    onboarding_open: bool,
    catalog: &souffle_lib::engine::TranscriptionCatalog,
    phase: TranscriptionRuntimePhase,
) {
    window.set_header_model_label(model_ui::selected_model_short_label(catalog).into());
    model_ui::populate_runtime(window, phase);
    if onboarding_open {
        return;
    }
    start_model_transition(
        window.as_weak(),
        handle,
        model_ui::selected_profile(catalog),
    );
}

fn project_model_selection_snapshot(
    window: &MainWindow,
    settings: &AppSettings,
    model_options_state: &Rc<RefCell<Vec<model_ui::FlatModelOption>>>,
) -> Result<TranscriptionProfileSelection, String> {
    let catalog = souffle_lib::commands::transcription_catalog_from_settings(settings)?;
    let unload_timeout_options =
        souffle_lib::settings::SettingsOptions::current().model_unload_timeout_minutes;
    model_ui::populate_options(
        window,
        &catalog,
        settings.model_unload_timeout_minutes,
        &unload_timeout_options,
    );
    window.set_header_model_label(model_ui::selected_model_short_label(&catalog).into());
    *model_options_state.borrow_mut() = model_ui::list_available_model_options(&catalog);
    Ok(model_ui::selected_profile(&catalog))
}

fn settle_model_selection_save(
    outcome: &SettingsSaveOutcome,
    fallback: &Option<AppSettings>,
    requested: TranscriptionProfileSelection,
    project_canonical: impl FnOnce(&AppSettings) -> Result<TranscriptionProfileSelection, String>,
    committed: impl FnOnce(TranscriptionProfileSelection),
) -> Result<(), String> {
    match (
        outcome,
        settings_values::save_outcome_commit_status(outcome),
    ) {
        (
            SettingsSaveOutcome::Observed { settings, .. },
            settings_values::SettingsCommitStatus::Committed,
        ) => committed(project_canonical(settings)?),
        (
            SettingsSaveOutcome::Observed { settings, .. },
            settings_values::SettingsCommitStatus::NotCommitted,
        ) => {
            project_canonical(settings)?;
        }
        (
            SettingsSaveOutcome::Unavailable { .. },
            settings_values::SettingsCommitStatus::Committed,
        ) => committed(requested),
        (
            SettingsSaveOutcome::Unavailable { .. },
            settings_values::SettingsCommitStatus::NotCommitted,
        ) => {
            if let Some(settings) = fallback {
                project_canonical(settings)?;
            }
        }
    }
    Ok(())
}

/// Orders the asynchronous steps of the microphone list refreshes, which
/// overlap freely: Settings opening, a list edit, a device plugged in.
#[derive(Default)]
struct AudioDeviceLoadState {
    load: Cell<u64>,
    rate_request: Cell<u64>,
    /// The microphone whose sample rate the page shows; the reset targets it.
    rate_device: RefCell<Option<String>>,
    reload_pending: Cell<bool>,
    reload_again: Cell<bool>,
}

impl AudioDeviceLoadState {
    fn begin_load(&self) -> u64 {
        let load = self.load.get().wrapping_add(1);
        self.load.set(load);
        load
    }

    fn is_latest_load(&self, load: u64) -> bool {
        self.load.get() == load
    }

    /// Starts a rate reading for `uid`. The flag tells whether the rate on
    /// screen belongs to another microphone and must be cleared meanwhile.
    fn begin_rate_reading(&self, uid: Option<&str>) -> (u64, bool) {
        let request = self.rate_request.get().wrapping_add(1);
        self.rate_request.set(request);
        let mut shown = self.rate_device.borrow_mut();
        let changed = shown.as_deref() != uid;
        *shown = uid.map(String::from);
        (request, changed)
    }

    fn accepts_rate_reading(&self, request: u64) -> bool {
        self.rate_request.get() == request
    }

    fn rate_device(&self) -> Option<String> {
        self.rate_device.borrow().clone()
    }

    /// Whether a finished reset of `uid` may publish its rate. Accepting it
    /// retires any reading started before the reset.
    fn accepts_rate_reset(&self, uid: &str) -> bool {
        if self.rate_device.borrow().as_deref() != Some(uid) {
            return false;
        }
        self.rate_request
            .set(self.rate_request.get().wrapping_add(1));
        true
    }
}

fn audio_device_load_configuration(
    settings_state: &SettingsCache,
) -> Option<(Option<String>, souffle_lib::audio::InputPriority)> {
    let settings = settings_state.borrow();
    let settings = settings.as_ref()?;
    Some((
        settings.clamshell_audio_device.clone(),
        settings.input_priority.clone(),
    ))
}

/// Rebuilds the clamshell picker and the microphone order from the connected
/// devices, then reads the sample rate of the microphone a capture would use.
fn load_audio_devices(
    window: &MainWindow,
    settings_state: &SettingsCache,
    audio_devices_state: &Rc<RefCell<Vec<AudioInputDevice>>>,
    load_state: &Rc<AudioDeviceLoadState>,
    settings_io: Rc<settings_io::SettingsIoCoordinator>,
) {
    let Some(token) = settings_io.current_load_token() else {
        return;
    };
    let load = load_state.begin_load();
    let weak = window.as_weak();
    let devices_state = audio_devices_state.clone();
    let settings_state = settings_state.clone();
    let load_state = load_state.clone();
    let worker = souffle_lib::async_runtime::spawn_blocking(|| {
        (
            souffle_lib::commands::list_audio_devices(),
            souffle_lib::commands::is_clamshell(),
        )
    });
    slint::spawn_local(async move {
        let (devices, lid_closed) = match worker.await {
            Ok((Ok(devices), lid_closed)) => (devices, lid_closed),
            Ok((Err(error), lid_closed)) => {
                tracing::error!("Failed to list audio devices: {}", log_safe(error));
                (Vec::new(), lid_closed)
            }
            Err(error) => {
                tracing::error!("Failed to join audio device worker: {}", log_safe(error));
                (Vec::new(), false)
            }
        };
        if !settings_io.accepts_load(token) || !load_state.is_latest_load(load) {
            return;
        }
        // Read the settings only after the CoreAudio wait: a save may have
        // settled while the worker was blocked.
        let Some((clamshell, priority)) = audio_device_load_configuration(&settings_state) else {
            return;
        };
        let Some(window) = weak.upgrade() else {
            return;
        };
        audio_ui::populate_clamshell_picker(&window, &devices, clamshell.as_deref());
        let list = microphone_list::build_microphone_list(&devices, &priority);
        audio_ui::populate_microphones(&window, &list);
        let rate_uid = souffle_lib::commands::resolve_capture_device(
            &devices,
            clamshell.as_deref(),
            lid_closed,
            &priority,
        );
        *devices_state.borrow_mut() = devices;
        let (request, rate_device_changed) = load_state.begin_rate_reading(rate_uid.as_deref());
        // Kept while the same microphone is re-read, so the alert does not
        // flicker on every device event.
        if rate_device_changed {
            project_sample_rate(&window, None);
        }
        drop(window);
        let Some(uid) = rate_uid else {
            return;
        };
        let rate = souffle_lib::commands::get_input_sample_rate(uid).await;
        if !settings_io.accepts_load(token) || !load_state.accepts_rate_reading(request) {
            return;
        }
        if let Some(window) = weak.upgrade() {
            project_sample_rate(&window, rate.ok());
        }
    })
    .expect("slint event loop not running");
}

fn project_sample_rate(window: &MainWindow, hz: Option<u32>) {
    window
        .set_settings_sample_rate_hz(hz.and_then(|hz| i32::try_from(hz).ok()).unwrap_or_default());
    window.set_settings_sample_rate_high(hz.is_some_and(audio_ui::sample_rate_blocks_conferencing));
    window.set_settings_sample_rate_error("".into());
}

/// A microphone was plugged in or removed. The input-route thread stored the
/// known devices outside the Settings worker, so its snapshot is re-read
/// first: the list would otherwise be rebuilt, and the next save written,
/// from a copy that predates the event. Bursts collapse into one more pass.
fn reload_input_devices(
    weak: slint::Weak<MainWindow>,
    settings_state: SettingsCache,
    audio_devices_state: Rc<RefCell<Vec<AudioInputDevice>>>,
    load_state: Rc<AudioDeviceLoadState>,
    settings_io: Rc<settings_io::SettingsIoCoordinator>,
) {
    if load_state.reload_pending.replace(true) {
        load_state.reload_again.set(true);
        return;
    }
    let io = settings_io.clone();
    settings_io.reload_stored_snapshot(move |_order, _outcome| {
        load_state.reload_pending.set(false);
        if let Some(window) = weak.upgrade() {
            load_audio_devices(
                &window,
                &settings_state,
                &audio_devices_state,
                &load_state,
                io.clone(),
            );
        }
        if load_state.reload_again.replace(false) {
            reload_input_devices(weak, settings_state, audio_devices_state, load_state, io);
        }
    });
}

/// Bumped by every [`stop_audio_player`] (UI thread only). A background
/// audio load (SOU-258) installs its player only if the generation it
/// started under is still current - i.e. the user has not left the detail
/// or opened another meeting in the meantime.
static AUDIO_LOAD_GENERATION: AtomicU64 = AtomicU64::new(0);

fn apply_waveform_summary(
    window: &MainWindow,
    summary: &souffle_lib::audio::recorder::WaveformSummary,
) {
    window.set_meeting_detail_audio_waveform_commands(
        audio_player::waveform_commands(&summary.peaks).into(),
    );
    window.set_meeting_detail_audio_waveform_bars(summary.peaks.len() as i32);
    let lane = |peaks: Option<&Vec<f32>>, lane| {
        peaks
            .map(|peaks| audio_player::lane_commands(peaks, lane))
            .unwrap_or_default()
            .into()
    };
    let lanes = summary.lanes.as_ref();
    window.set_meeting_detail_audio_two_lanes(lanes.is_some());
    window.set_meeting_detail_audio_lane_me_commands(lane(
        lanes.map(|lanes| &lanes.me),
        audio_player::WaveformLane::Me,
    ));
    window.set_meeting_detail_audio_lane_them_commands(lane(
        lanes.map(|lanes| &lanes.them),
        audio_player::WaveformLane::Them,
    ));
    window.set_meeting_detail_audio_duration_label(
        timeline::format_duration(summary.duration_seconds).into(),
    );
}

/// Loads (decodes + opens a paused output stream for) the first recorded
/// session of `meeting_id`, if any - mirrors `getMeetingAudio` populating
/// `MeetingAudioPlayerSection`. A meeting resumed after being stopped has
/// one file per recording session: a transcript paragraph of another
/// session swaps the player to that session's file (SOU-251, see
/// `meeting_detail_transcript_paragraph_clicked`).
///
/// SOU-258: only the file listing and the cached waveform summary run here,
/// on the UI thread. Decoding, resampling and opening the output stream
/// took 3 s for a 12 s meeting on a Bluetooth output and 24 s for a 6 min
/// one (debug build), all while the window was frozen; they now run on a
/// blocking worker and the player is installed when ready, the section
/// showing a loading state until then.
fn load_meeting_audio(
    window: &MainWindow,
    meeting_id: &str,
    player: &Rc<RefCell<Option<audio_player::AudioPlayer>>>,
    progress_timer: &Rc<RefCell<Option<slint::Timer>>>,
    weak: slint::Weak<MainWindow>,
) {
    let sessions = souffle_lib::commands::get_meeting_audio(meeting_id.to_string())
        .inspect_err(|e| tracing::error!("Failed to list meeting audio: {}", log_safe(e)))
        .unwrap_or_default();
    let Some(session) = sessions.first() else {
        reset_meeting_audio_labels(window);
        window.set_meeting_detail_has_audio(false);
        window.set_meeting_detail_audio_loading(false);
        return;
    };
    load_session_audio(
        window,
        session.session_index,
        std::path::PathBuf::from(&session.path),
        SessionAudioStart {
            seconds: 0.0,
            request: AudioRequest::Page,
        },
        player,
        progress_timer,
        weak,
    );
}

fn reset_meeting_audio_labels(window: &MainWindow) {
    window.set_meeting_detail_audio_waveform_commands("".into());
    window.set_meeting_detail_audio_waveform_bars(0);
    window.set_meeting_detail_audio_two_lanes(false);
    window.set_meeting_detail_audio_lane_me_commands("".into());
    window.set_meeting_detail_audio_lane_them_commands("".into());
    window.set_meeting_detail_audio_duration_label("".into());
    window.set_meeting_detail_audio_position_label(timeline::format_duration(0.0).into());
    window.set_meeting_detail_audio_progress(0.0);
    window.set_meeting_detail_audio_position_seconds(0.0);
    window.set_meeting_detail_audio_session_index(-1);
    window.set_meeting_detail_audio_is_playing(false);
}

/// Where a freshly loaded session starts, and who asked for it.
struct SessionAudioStart {
    seconds: f64,
    request: AudioRequest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioRequest {
    /// The meeting's page, as it opens or shows again.
    Page,
    /// A click on a paragraph, which keeps playing if it already was.
    Paragraph { play: bool },
}

/// A recording session that did not load leaves the page without a player.
fn settle_failed_audio(window: &MainWindow, request: AudioRequest, error: String) {
    match request {
        AudioRequest::Paragraph { .. } => {
            window.set_meeting_detail_audio_export_error(UserAction::PlayRecording.failed(error))
        }
        AudioRequest::Page => {
            tracing::error!("Failed to load meeting audio: {}", log_safe(error));
        }
    }
    window.set_meeting_detail_has_audio(false);
}

/// Loads one recording session's file into the player, off the UI thread
/// (see `load_meeting_audio`), then applies `start`. The caller has already
/// stopped any previous player.
fn load_session_audio(
    window: &MainWindow,
    session_index: usize,
    path: std::path::PathBuf,
    start: SessionAudioStart,
    player: &Rc<RefCell<Option<audio_player::AudioPlayer>>>,
    progress_timer: &Rc<RefCell<Option<slint::Timer>>>,
    weak: slint::Weak<MainWindow>,
) {
    reset_meeting_audio_labels(window);
    window.set_meeting_detail_has_audio(true);
    window.set_meeting_detail_audio_loading(true);
    if let Some(summary) = audio_player::cached_summary(&path) {
        apply_waveform_summary(window, &summary);
    }

    let generation = AUDIO_LOAD_GENERATION.load(Ordering::Relaxed);
    let player = player.clone();
    let progress_timer = progress_timer.clone();
    slint::spawn_local(async move {
        let result = souffle_lib::async_runtime::spawn_blocking(move || {
            audio_player::load(session_index, &path, || {
                AUDIO_LOAD_GENERATION.load(Ordering::Relaxed) == generation
            })
        })
        .await
        .unwrap_or_else(|e| Err(format!("Meeting audio load task failed: {e}")));
        if AUDIO_LOAD_GENERATION.load(Ordering::Relaxed) != generation {
            // Left the detail or opened another meeting while decoding:
            // dropping the stale player here closes its stream.
            return;
        }
        let Some(window) = weak.upgrade() else {
            return;
        };
        window.set_meeting_detail_audio_loading(false);
        match result {
            Ok((loaded, summary)) => {
                apply_waveform_summary(&window, &summary);
                window.set_meeting_detail_audio_duration_label(
                    timeline::format_duration(loaded.duration_seconds()).into(),
                );
                loaded.seek_to_seconds(start.seconds);
                if start.request == (AudioRequest::Paragraph { play: true })
                    && let Err(e) = loaded.play()
                {
                    window
                        .set_meeting_detail_audio_export_error(UserAction::PlayRecording.failed(e));
                }
                project_audio_position(&window, &loaded);
                let playing = loaded.is_playing();
                *player.borrow_mut() = Some(loaded);
                if playing {
                    start_audio_progress_timer(weak.clone(), player.clone(), &progress_timer);
                }
            }
            Err(e) => settle_failed_audio(&window, start.request, e),
        }
    })
    .expect("slint event loop not running");
}

/// Opens a meeting in MeetingDetail: fetches the meeting, stops whatever audio
/// was previously loaded, and populates header/notes/transcript/audio. One
/// that cannot be read leaves the meeting already open as it is.
/// Shared by "open from Timeline" and "just stopped this meeting recording",
/// the latter of which must land the user on the meeting they just
/// finished, not back on the Timeline.
#[allow(clippy::too_many_arguments)]
fn open_meeting_detail(
    window: &MainWindow,
    handle: &AppHandle,
    meeting_id: &str,
    player: &Rc<RefCell<Option<audio_player::AudioPlayer>>>,
    progress_timer: &Rc<RefCell<Option<slint::Timer>>>,
    transcript_state: &Rc<RefCell<Option<TranscriptState>>>,
    weak: slint::Weak<MainWindow>,
) {
    let unsaved_notes = pending_notes::flush(window).err();
    let state = Arc::clone(handle);
    let meeting = match souffle_lib::commands::get_meeting(state, meeting_id.to_string()) {
        Ok(meeting) => meeting,
        Err(e) => {
            show_meeting_failure(window, UserAction::OpenMeeting.failed(e));
            refresh_timeline(window, handle);
            return;
        }
    };
    stop_audio_player(player, progress_timer);
    unmount_transcript(window, transcript_state);
    participants_ui::close_detail_editor(window);
    populate_meeting_detail(window, handle, &meeting);
    window.set_meeting_detail_notes(meeting.notes.clone().unwrap_or_default().into());
    window.set_meeting_detail_notes_save_state(NotesSaveState::Idle);
    if let Some(message) = unsaved_notes {
        window.set_meeting_detail_export_error(message);
    }
    load_meeting_audio(window, &meeting.id, player, progress_timer, weak.clone());
    mount_meeting(window, &meeting, transcript_state);
    load_meeting_summary_models(weak.clone(), handle.clone());
}

/// Shows why a meeting did not open or stop where the user is: on the page of
/// the open meeting, which hides Home, or on Home.
fn show_meeting_failure(window: &MainWindow, message: slint::SharedString) {
    if window.get_active_meeting_id().is_empty() {
        window.set_meeting_status_message(message);
    } else {
        window.set_meeting_detail_resume_error(message);
    }
}

/// Mirrors `ensureModelLoaded` in transcription/runtime.ts: ready is a no-op,
/// load_required loads it, download_required is refused rather than
/// triggering a real (multi-GB, network-bound) download from here - that
/// flow belongs to SOU-190 (onboarding/dialogs), not this ticket.
async fn ensure_model_ready(handle: &AppHandle) -> Result<(), String> {
    let Some(selection) = model_load_required(handle).await? else {
        return Ok(());
    };
    let worker_handle = handle.clone();
    souffle_lib::async_runtime::spawn_blocking(move || {
        souffle_lib::commands::load_model(worker_handle, selection)
    })
    .await
    .map_err(|error| format!("Join ensure_model_ready task: {error}"))?
}

/// The model a recording must load before it can start, `None` when the
/// selected one is ready. Any other state refuses the recording.
async fn model_load_required(
    handle: &AppHandle,
) -> Result<Option<souffle_lib::engine::TranscriptionProfileSelection>, String> {
    let worker_handle = handle.clone();
    souffle_lib::async_runtime::spawn_blocking(move || {
        if let failure @ souffle_lib::state_machine::AppStateMachine::Error {
            source: souffle_lib::state_machine::FailureSource::AudioCapture,
            ..
        } = worker_handle.current_machine_state()?
        {
            // Probe the capture worker before recovering. A dead worker keeps
            // its original diagnostic; a live one can start a new session.
            worker_handle
                .audio_cmd_sender
                .send(souffle_lib::state::AudioCommand::Stop)
                .map_err(|_| failure.inactive_recording_error())?;
            souffle_lib::commands::recover_state(worker_handle.clone())?;
        }
        // Recompute after recovery: the selected profile may differ from the
        // retained model, or recovery may require a download/load first.
        let catalog = souffle_lib::commands::get_transcription_catalog(worker_handle.clone())?;
        let selection = model_ui::selected_profile(&catalog);
        let status =
            souffle_lib::commands::get_model_status(worker_handle.clone(), selection.clone())?;
        match status.phase {
            TranscriptionRuntimePhase::Ready => Ok(None),
            TranscriptionRuntimePhase::LoadRequired => Ok(Some(selection)),
            TranscriptionRuntimePhase::DownloadRequired => Err(MODEL_NOT_DOWNLOADED.into()),
            TranscriptionRuntimePhase::Downloading
            | TranscriptionRuntimePhase::Loading
            | TranscriptionRuntimePhase::Unloading => Err(MODEL_PREPARING.into()),
            TranscriptionRuntimePhase::Failed => Err(MODEL_ERROR.into()),
            TranscriptionRuntimePhase::AudioFailed => {
                // A concurrent new audio failure retains its own diagnostic.
                Err(worker_handle
                    .current_machine_state()?
                    .inactive_recording_error())
            }
        }
    })
    .await
    .map_err(|error| format!("Join model_load_required task: {error}"))?
}

/// Marshal actor segments onto Slint, retaining the originating session's
/// generation even when publication waits until after stop/new-session.
fn live_segment_channel(
    weak: slint::Weak<MainWindow>,
    live_state: LiveTranscriptState,
) -> ProgressChannel<TranscriptionSegment> {
    let generation = live_state.lock().unwrap().generation();
    ProgressChannel::new(move |segment: TranscriptionSegment| {
        let weak = weak.clone();
        let live_state = live_state.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            live_view::apply_live_segment_for_generation(
                &window,
                &live_state,
                generation,
                &segment,
            );
        });
    })
}

/// The recording view, and the program that asked for this dictation if one did.
fn dictation_segment_channel(
    weak: slint::Weak<MainWindow>,
    live_state: LiveTranscriptState,
    program: Option<ClientFeed>,
) -> ProgressChannel<TranscriptionSegment> {
    let view = live_segment_channel(weak, live_state);
    let Some(program) = program else {
        return view;
    };
    ProgressChannel::new(move |segment| {
        program.hear(&segment);
        view.send(segment);
    })
}

#[derive(Debug, PartialEq, Eq)]
struct DictationTextBuffers {
    live: String,
    tentative: String,
    recovery: String,
}

fn reset_live_buffers(mut buffers: DictationTextBuffers) -> DictationTextBuffers {
    buffers.live.clear();
    buffers.tentative.clear();
    buffers
}

fn merge_recovery_text(existing: &str, incoming: &str) -> String {
    match (existing.trim(), incoming.trim()) {
        ("", incoming) => incoming.to_string(),
        (existing, "") => existing.to_string(),
        (existing, incoming) => format!("{existing}\n\n——\n\n{incoming}"),
    }
}

fn clear_live_transcript(window: &MainWindow, live_state: &LiveTranscriptState) {
    window.set_live_edit_open(false);
    window.set_live_edit_busy(false);
    let buffers = reset_live_buffers(DictationTextBuffers {
        live: window.get_live_text().to_string(),
        tentative: window.get_live_tentative().to_string(),
        recovery: window.get_dictation_recovery_text().to_string(),
    });
    window.set_live_text(buffers.live.into());
    window.set_live_tentative(buffers.tentative.into());
    window.set_dictation_recovery_text(buffers.recovery.into());
    push_dictation_words(window);

    {
        let mut live = live_state.lock().unwrap();
        live.clear();
    }
    push_live_blocks(window, live_state);
}

/// Saves a dictionary alias from a transcript word's popover - the
/// post-meeting transcript and the live meeting view share it (SOU-223,
/// SOU-256 AC5). A blank term is ignored, a blank pronunciation stored as
/// none. Returns the message to show.
fn save_dictionary_alias(
    handle: &AppHandle,
    term: &str,
    pronunciation: &str,
) -> slint::SharedString {
    let term = term.trim().to_string();
    if term.is_empty() {
        return slint::SharedString::default();
    }
    let pronunciation = pronunciation.trim();
    let pronunciation = (!pronunciation.is_empty()).then(|| pronunciation.to_string());
    UserAction::SaveDictionaryEntry.outcome(
        souffle_lib::commands::save_dictionary_alias(Arc::clone(handle), term, pronunciation)
            .map(|_| ()),
    )
}

/// Cmd+C on a transcript selection, live or finished. Returns the message to
/// show.
fn copy_transcript_selection(
    blocks: &slint::ModelRc<TranscriptBlock>,
    start: SelectionPoint,
    end: SelectionPoint,
) -> slint::SharedString {
    let copied = transcript_selection::selection_text(blocks, start, end)
        .map_or(Ok(()), souffle_lib::commands::copy_text);
    UserAction::Copy.outcome(copied)
}

/// SOU-258: shows the recording view on the click, before the session
/// exists. A meeting's diarized engine reset takes seconds and the start
/// command only returns once it is done; the view says "Starting…" until
/// [`settle_recording_start`] runs, instead of the window freezing on the
/// Home page. SOU-260: capture already runs meanwhile, and the transcript of
/// what is said during "Starting…" arrives once the engine catches up, after
/// this clear; the clock counts from here, like the audio.
fn show_recording_starting(
    window: &MainWindow,
    live_state: &LiveTranscriptState,
    mode: RecordingMode,
    pending_stop: &AtomicBool,
    autosave: LiveNotesAutosave,
) {
    show_recording_starting_with_cancel(
        window,
        live_state,
        mode,
        pending_stop,
        autosave,
        edit_learning::cancel_pending,
    );
}

fn show_recording_starting_with_cancel(
    window: &MainWindow,
    live_state: &LiveTranscriptState,
    mode: RecordingMode,
    pending_stop: &AtomicBool,
    autosave: LiveNotesAutosave,
    cancel_learning: impl FnOnce(),
) {
    // A previous dictation's delayed AX read must be invalidated before the
    // recording view changes, for meeting, dictation and resume starts alike.
    cancel_learning();
    pending_stop.store(false, Ordering::Release);
    window.set_recording_stop_pending(false);
    clear_live_transcript(window, live_state);
    window.set_live_elapsed_offset_seconds(0);
    if mode == RecordingMode::Meeting {
        window.set_live_notes("".into());
        participants_ui::clear_live(window);
    }
    window.set_recording_starting(true);
    window.set_recording_mode(mode);
    window.set_audio_level(0.0);
    arm_recording_timers(window, autosave);
}

/// Ends the "Starting…" state: a failed start goes back to where the user
/// clicked (the error is shown there, as before), a successful one leaves
/// the recording view live.
fn settle_recording_start(window: &MainWindow, result: Result<(), String>) -> Result<(), String> {
    window.set_recording_starting(false);
    if let Err(error) = &result {
        tracing::error!("Recording did not start: {}", log_safe(error));
        window.set_recording_stop_pending(false);
        set_recording_idle(window);
    }
    result
}

/// SOU-281: the polls that only mean something while a recording is on
/// screen - the RecordingView level meter, the live "Audio système" label,
/// the live meeting notes autosave and (SOU-294) the meeting auto-stop. They
/// used to run for the whole life of the process, waking the main thread ~20
/// times a second at rest. Held together so they start and stop as one
/// unit; fields are only kept alive, never read.
struct RecordingTimers {
    _audio_level: slint::Timer,
    _system_audio: slint::Timer,
    _live_notes: slint::Timer,
    _meeting_idle: slint::Timer,
}

/// Saves the live notes of the meeting being recorded, given the last
/// `(meeting_id, notes)` pair saved; the only part of the recording timers
/// that needs the backend (see [`live_notes_autosave`]).
type LiveNotesAutosave = Box<dyn Fn(&MainWindow, &RefCell<Option<(String, String)>>)>;

thread_local! {
    // The UI-thread slot of the recording timers. Every path back to Idle
    // runs in an `upgrade_in_event_loop` closure, which must be `Send` and so
    // cannot carry an `Rc` slot; the timers are UI-thread only anyway.
    static RECORDING_TIMERS: RefCell<Option<RecordingTimers>> = const { RefCell::new(None) };
}

fn recording_timers_armed() -> bool {
    RECORDING_TIMERS.with(|slot| slot.borrow().is_some())
}

/// Starts the recording timers, unless they already run.
fn arm_recording_timers(window: &MainWindow, autosave: LiveNotesAutosave) {
    if recording_timers_armed() {
        return;
    }
    let timers = start_recording_timers(window, autosave);
    RECORDING_TIMERS.with(|slot| *slot.borrow_mut() = Some(timers));
}

/// Every return of the UI to Idle goes through here, so the recording
/// timers stop with the recording. Never called from one of those timers'
/// own callbacks (a `slint::Timer` must not be dropped from inside itself).
/// SOU-296: dictations stopped but still being polished. A counter, not a
/// flag: a second dictation can be stopped while the first one polishes.
static DICTATIONS_FINALIZING: AtomicUsize = AtomicUsize::new(0);

fn sync_dictation_finalizing(window: &MainWindow) {
    window.set_dictation_finalizing(DICTATIONS_FINALIZING.load(Ordering::Acquire) > 0);
}

fn set_recording_idle(window: &MainWindow) {
    window.set_recording_mode(RecordingMode::Idle);
    window.set_live_export_error("".into());
    let timers = RECORDING_TIMERS.with(|slot| slot.borrow_mut().take());
    drop(timers);
    window.set_live_system_audio(LiveSystemAudio::Pending);
    window.set_audio_level(0.0);
    meeting_idle_ui::reset(window);
    wake_resume_ui::recording_ended(window);
}

fn start_recording_timers(window: &MainWindow, autosave: LiveNotesAutosave) -> RecordingTimers {
    // Capture publishes its normalized RMS at ~15 Hz. Polling the lock-free
    // value on Slint's event loop keeps rendering single-threaded while the
    // native pill and the main window display the exact same signal.
    let audio_level = slint::Timer::default();
    let weak = window.as_weak();
    audio_level.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(66),
        move || {
            // SOU-282: a hidden window's tree is never dirtied at 15 Hz; the
            // first tick after it shows again catches the level up.
            if let Some(window) = weak.upgrade()
                && window.get_window_visible()
            {
                window.set_audio_level(souffle_lib::pill::current_rms());
            }
        },
    );

    // The live "Audio système" label and the mic-only banner of a meeting
    // being recorded. The capture thread only publishes a snapshot (the
    // Tauri UI read the same one through `get_system_audio_status` after a
    // reload), so poll it while a meeting records. This used to be
    // `settings-system-audio-supported && settings-capture-system-audio`,
    // i.e. what Settings asked for, not what the tap did - and the first flag
    // is only filled in once the Settings panel has been opened, so a meeting
    // started straight from Home always claimed system audio was unavailable.
    let system_audio = slint::Timer::default();
    let weak = window.as_weak();
    system_audio.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(500),
        move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let live = match window.get_recording_mode() {
                RecordingMode::Meeting if window.get_recording_starting() => {
                    LiveSystemAudio::Pending
                }
                RecordingMode::Meeting => {
                    live_system_audio(souffle_lib::commands::get_system_audio_status().as_ref())
                }
                RecordingMode::Idle | RecordingMode::Dictation => LiveSystemAudio::Pending,
            };
            window.set_live_system_audio(live);
        },
    );

    // A fresh "last saved" per recording: dropping the timers forgets it.
    let saved_live_notes: RefCell<Option<(String, String)>> = RefCell::new(None);
    let live_notes = slint::Timer::default();
    let weak = window.as_weak();
    live_notes.start(slint::TimerMode::Repeated, NOTES_DEBOUNCE, move || {
        if let Some(window) = weak.upgrade() {
            autosave(&window, &saved_live_notes);
        }
    });

    // SOU-294: the meeting auto-stop, on the live idle signal the actor
    // publishes (re-signaled every 30 s at most, so 1 s is plenty).
    let meeting_idle = slint::Timer::default();
    let weak = window.as_weak();
    meeting_idle.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(1),
        move || {
            if let Some(window) = weak.upgrade() {
                meeting_idle_ui::poll(&window);
            }
        },
    );

    RecordingTimers {
        _audio_level: audio_level,
        _system_audio: system_audio,
        _live_notes: live_notes,
        _meeting_idle: meeting_idle,
    }
}

/// The id of the meeting being recorded, when one is.
fn recording_meeting_id(handle: &AppHandle) -> Option<String> {
    match handle.current_machine_state() {
        Ok(souffle_lib::state_machine::AppStateMachine::RecordingMeeting {
            meeting_id, ..
        }) => Some(meeting_id),
        Ok(souffle_lib::state_machine::AppStateMachine::Idle)
        | Ok(souffle_lib::state_machine::AppStateMachine::Downloading { .. })
        | Ok(souffle_lib::state_machine::AppStateMachine::Downloaded { .. })
        | Ok(souffle_lib::state_machine::AppStateMachine::Loading { .. })
        | Ok(souffle_lib::state_machine::AppStateMachine::Ready { .. })
        | Ok(souffle_lib::state_machine::AppStateMachine::RecordingDictation { .. })
        | Ok(souffle_lib::state_machine::AppStateMachine::Stopping { .. })
        | Ok(souffle_lib::state_machine::AppStateMachine::TranscribingFile { .. })
        | Ok(souffle_lib::state_machine::AppStateMachine::Unloading { .. })
        | Ok(souffle_lib::state_machine::AppStateMachine::Error { .. })
        | Err(_) => None,
    }
}

/// The live meeting notes autosave: saves the notes field whenever it
/// differs from what was last saved for the meeting being recorded.
fn live_notes_autosave(handle: AppHandle) -> LiveNotesAutosave {
    let failure = RepeatedFailure::default();
    Box::new(move |window, saved_live_notes| {
        let Some(meeting_id) = recording_meeting_id(&handle) else {
            *saved_live_notes.borrow_mut() = None;
            return;
        };
        let notes = window.get_live_notes().to_string();
        if saved_live_notes.borrow().as_ref() == Some(&(meeting_id.clone(), notes.clone())) {
            return;
        }
        let saved = souffle_lib::commands::save_meeting_notes(
            Arc::clone(&handle),
            meeting_id.clone(),
            Some(notes.clone()),
        );
        if let Some(error) = failure.news(&saved) {
            tracing::error!("Failed to autosave live meeting notes: {error}");
        }
        if saved.is_ok() {
            *saved_live_notes.borrow_mut() = Some((meeting_id, notes));
        }
    })
}

/// A stop that arrived during the start (e.g. a push-to-talk key released
/// before the engine was ready) is honoured now that there is a session.
fn replay_pending_stop(window: &MainWindow, pending_stop: &AtomicBool) {
    if pending_stop.swap(false, Ordering::AcqRel) {
        window.invoke_stop_requested();
    }
}

/// The start succeeded: applies what happened to the session meanwhile, while
/// the view still belonged to the start.
fn recording_started(window: &MainWindow, handle: &AppHandle, pending_stop: &AtomicBool) {
    replay_pending_stop(window, pending_stop);
    lost_session_ui::state_changed(window, handle);
}

/// Anchors the live elapsed clock to the real recording start time (AC6,
/// SOU-022): seeds the view's offset from the accumulator's
/// `session_started_at` wall clock, so the toolbar chrono neither drifts
/// with a free-running tick counter nor restarts at 0:00 when a resumed
/// meeting recreates the view. No accumulator (dictation, or a start that
/// lost the race) leaves the offset untouched.
fn anchor_live_elapsed_offset(window: &MainWindow, handle: &AppHandle) {
    let Ok(guard) = handle.meeting_accumulator.acquire() else {
        return;
    };
    let Some(accumulator) = guard.as_ref() else {
        return;
    };
    let secs = chrono::Utc::now()
        .signed_duration_since(accumulator.session_started_at)
        .num_seconds()
        .max(0);
    window.set_live_elapsed_offset_seconds(secs as i32);
}

/// Pushes each `OllamaPullProgress` update into the settings window's
/// pull-status properties - same `Channel` + `invoke_from_event_loop`
/// pattern as `live_segment_channel`, for the real download triggered by
/// "Download recommended model" in the IA tab.
fn ollama_pull_channel(
    weak: slint::Weak<MainWindow>,
) -> ProgressChannel<souffle_lib::summary::OllamaPullProgress> {
    ProgressChannel::new(move |progress: souffle_lib::summary::OllamaPullProgress| {
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let status = if let Some(total) = progress.total_bytes.filter(|t| *t > 0) {
                format!(
                    "{} \u{b7} {:.0}%",
                    progress.status,
                    (progress.downloaded_bytes as f64 / total as f64) * 100.0
                )
            } else {
                progress.status.clone()
            };
            window.set_settings_ollama_pull_status(status.into());
            if let Some(error) = progress.error {
                window.set_settings_ollama_pull_error(error.into());
            }
        });
    })
}

// Invalidate delayed native status reads as soon as the user picks a different
// model, before its asynchronous Settings save has completed. Checking only
// durable Settings would still accept the previous profile during that save.
static MODEL_SELECTION_REVISION: AtomicU64 = AtomicU64::new(0);

fn invalidate_model_selection() -> u64 {
    begin_model_refresh();
    MODEL_SELECTION_REVISION.fetch_add(1, Ordering::AcqRel) + 1
}

#[derive(Clone)]
struct ModelTransition {
    revision: u64,
    selection: TranscriptionProfileSelection,
}

impl ModelTransition {
    fn begin(selection: TranscriptionProfileSelection) -> Self {
        Self {
            revision: invalidate_model_selection(),
            selection,
        }
    }

    fn is_current(&self) -> bool {
        MODEL_SELECTION_REVISION.load(Ordering::Acquire) == self.revision
    }

    // Worker-only: verify all three profile IDs against canonical Settings,
    // including saves whose subsequent snapshot could not be read by the UI.
    fn is_selected(&self, handle: &AppHandle) -> Result<bool, String> {
        if !self.is_current() {
            return Ok(false);
        }
        let settings = AppSettings::load(&handle.db)?;
        Ok(self.is_current() && model_selection_matches_settings(&self.selection, &settings))
    }
}

fn model_selection_matches_settings(
    selection: &TranscriptionProfileSelection,
    settings: &AppSettings,
) -> bool {
    selection.engine_id == settings.transcription_engine_id
        && selection.model_id == settings.transcription_model_id
        && selection.backend_id == settings.transcription_backend_id
}

/// A native status query may outlive a new model selection. Check both before
/// starting its work and after it returns, including when the old work failed.
fn run_current_model_task<T>(
    is_current: impl Fn() -> Result<bool, String>,
    task: impl FnOnce() -> Result<T, String>,
) -> Result<Option<T>, String> {
    if !is_current()? {
        return Ok(None);
    }
    let result = task();
    if !is_current()? {
        return Ok(None);
    }
    result.map(Some)
}

fn read_model_transition_status(
    handle: &AppHandle,
    transition: &ModelTransition,
) -> Result<Option<souffle_lib::engine::TranscriptionRuntimeStatus>, String> {
    run_current_model_task(
        || transition.is_selected(handle),
        || {
            // An explicit retry recovers the canonical machine, not a local busy flag.
            if let Ok(souffle_lib::state_machine::AppStateMachine::Error { .. }) =
                handle.current_machine_state()
            {
                souffle_lib::commands::recover_state(handle.clone())?;
            }
            souffle_lib::commands::get_model_status(handle.clone(), transition.selection.clone())
        },
    )
}

/// Drives one model transition (AC2): reads the real `get_model_status`,
/// then either does nothing (Ready), loads in the background (LoadRequired),
/// or starts a real tracked download that itself triggers the load once
/// `DownloadStatus::Complete` arrives (DownloadRequired) - mirrors
/// `selectModelOption()`'s `refreshRuntimeStatus()` branch, using the same
/// commands, never a client-side re-derivation of the state machine.
fn start_model_transition(
    weak: slint::Weak<MainWindow>,
    handle: AppHandle,
    selection: TranscriptionProfileSelection,
) {
    let transition = ModelTransition::begin(selection);
    let worker_handle = handle.clone();
    let worker_transition = transition.clone();
    let worker = souffle_lib::async_runtime::spawn_blocking(move || {
        read_model_transition_status(&worker_handle, &worker_transition)
    });
    slint::spawn_local(async move {
        let result = worker
            .await
            .map_err(|error| format!("Join model status task: {error}"))
            .and_then(|result| result);
        if !transition.is_current() {
            return;
        }
        let Some(window) = weak.upgrade() else {
            return;
        };
        let status = match result {
            Ok(Some(status)) => status,
            Ok(None) => return,
            Err(error) => {
                project_model_error(&window, error.into());
                return;
            }
        };
        project_model_error(&window, "".into());
        refresh_model_runtime(weak.clone(), handle.clone());
        match status.phase {
            TranscriptionRuntimePhase::Ready => {}
            TranscriptionRuntimePhase::LoadRequired => {
                load_model_in_background(weak, handle, transition);
            }
            TranscriptionRuntimePhase::DownloadRequired => {
                window.set_settings_model_download_progress_label("".into());
                window.set_settings_model_download_progress_fraction(0.0);
                let channel =
                    model_download_channel(weak.clone(), handle.clone(), transition.clone());
                drop(window);
                let worker_transition = transition.clone();
                let result = souffle_lib::async_runtime::spawn_blocking(move || {
                    run_current_model_task(
                        || worker_transition.is_selected(&handle),
                        || {
                            souffle_lib::commands::download_model(
                                handle.clone(),
                                worker_transition.selection.clone(),
                                channel,
                            )
                        },
                    )
                })
                .await
                .map_err(|error| format!("Join model download task: {error}"))
                .and_then(|result| result);
                if transition.is_current()
                    && let Err(error) = result
                    && let Some(window) = weak.upgrade()
                {
                    project_model_error(&window, error.into());
                }
            }
            // A startup load and a settings-open action can overlap. Observing an
            // in-flight operation never starts a second one.
            TranscriptionRuntimePhase::Downloading
            | TranscriptionRuntimePhase::Loading
            | TranscriptionRuntimePhase::Unloading
            | TranscriptionRuntimePhase::Failed
            | TranscriptionRuntimePhase::AudioFailed => {}
        }
    })
    .expect("slint event loop not running");
}

/// Off the Slint event-loop thread (weights loading takes seconds) - same
/// `spawn_blocking` + await pattern `ensure_model_ready` already uses for
/// the recording flow's own load step.
fn load_model_in_background(
    weak: slint::Weak<MainWindow>,
    handle: AppHandle,
    transition: ModelTransition,
) {
    slint::spawn_local(async move {
        let handle_for_load = handle.clone();
        let transition_for_load = transition.clone();
        let result = souffle_lib::async_runtime::spawn_blocking(move || {
            run_current_model_task(
                || transition_for_load.is_selected(&handle_for_load),
                || {
                    let result = souffle_lib::commands::load_model(
                        handle_for_load.clone(),
                        transition_for_load.selection.clone(),
                    );
                    if let Err(error) = result {
                        let phase = souffle_lib::commands::get_model_status(
                            handle_for_load.clone(),
                            transition_for_load.selection.clone(),
                        )
                        .map(|status| status.phase);
                        if !phase.is_ok_and(model_ui::load_is_already_in_progress_or_ready) {
                            return Err(error);
                        }
                    }
                    Ok(())
                },
            )
        })
        .await
        .map_err(|e| format!("Join load_model task: {e}"))
        .and_then(|r| r);
        if !transition.is_current() || matches!(result, Ok(None)) {
            return;
        }
        if let Some(window) = weak.upgrade() {
            refresh_model_runtime(weak.clone(), handle.clone());
            if let Err(e) = result {
                project_model_error(&window, e.into());
            }
        }
    })
    .expect("slint event loop not running");
}

/// Pushes `DownloadProgress` updates into the model tab's progress
/// properties, and triggers the load step itself once the download
/// reports `Complete` - same `Channel` + `invoke_from_event_loop` pattern
/// as `live_segment_channel`/`ollama_pull_channel`.
fn model_download_channel(
    weak: slint::Weak<MainWindow>,
    handle: AppHandle,
    transition: ModelTransition,
) -> ProgressChannel<souffle_lib::models::DownloadProgress> {
    let load_started = Arc::new(AtomicBool::new(false));
    ProgressChannel::new(move |progress: souffle_lib::models::DownloadProgress| {
        let weak = weak.clone();
        let handle = handle.clone();
        let transition = transition.clone();
        let load_started = Arc::clone(&load_started);
        let _ = slint::invoke_from_event_loop(move || {
            if !transition.is_current() {
                return;
            }
            let Some(window) = weak.upgrade() else {
                return;
            };
            match &progress.status {
                souffle_lib::models::DownloadStatus::Starting
                | souffle_lib::models::DownloadStatus::Downloading => {
                    let fraction = progress
                        .total_bytes
                        .filter(|total| *total > 0)
                        .map(|total| progress.downloaded_bytes as f32 / total as f32)
                        .unwrap_or(0.0);
                    window.set_settings_model_download_progress_fraction(fraction);
                    window
                        .set_settings_model_download_progress_label(progress.file.as_str().into());
                }
                souffle_lib::models::DownloadStatus::Complete => {
                    let globally_complete = model_ui::download_is_globally_complete(&progress);
                    if globally_complete && !load_started.swap(true, Ordering::AcqRel) {
                        load_model_in_background(weak.clone(), handle.clone(), transition.clone());
                    } else {
                        window.set_settings_model_download_progress_label(
                            format!("{} / {}", progress.completed_files, progress.total_files)
                                .into(),
                        );
                    }
                }
                souffle_lib::models::DownloadStatus::Error(e) => {
                    refresh_model_runtime(weak.clone(), handle.clone());
                    project_model_error(&window, e.as_str().into());
                }
            }
        });
    })
}

/// Runs `f` on the real Slint/OS main thread and returns its result.
///
/// Found the hard way (milestone 4): arming the Escape-cancels-dictation
/// binding (`dictation_cancel::sync`) registers a global hot key, which
/// needs a thread with a live run loop; a background tokio worker thread
/// (where a plain `souffle_lib::async_runtime::spawn`ed task runs) has none,
/// and the call hangs forever - confirmed by bisecting with temporary
/// eprintln!s, not guessed. The real OS main thread (Slint's own, via
/// `window.run()`) does have one.
///
/// Keep `f` short: the UI is frozen while it runs. SOU-258 measured the
/// old use - the whole recording start in `block_on` here - at 6.1 s for a
/// meeting and 0.27 s for a dictation (debug build); only the hot-key arm
/// is left.
async fn run_on_main_thread<F, T>(f: F) -> T
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    slint::invoke_from_event_loop(move || {
        let _ = tx.send(f());
    })
    .expect("Slint event loop is gone");
    rx.await.expect("main-thread task dropped its result")
}

/// One dictation's hold on the native HUD, from the shortcut to the paste
/// (SOU-326): the pill shows before the session exists, says what it waits
/// for, and only hides when this is dropped, whichever way the dictation
/// ends. Only used from worker tasks (see `commands::pill_hold_begin`).
struct DictationHud {
    handle: AppHandle,
    hold: u64,
    /// When the shortcut started the take.
    started: Instant,
    /// When the user first asked to stop it.
    stop_requested: OnceLock<Instant>,
}

impl DictationHud {
    fn show(handle: &AppHandle, kind: PillHoldKind) -> Option<Self> {
        match souffle_lib::commands::pill_hold_begin(handle, kind) {
            Ok(hold) => Some(Self {
                handle: handle.clone(),
                hold,
                started: Instant::now(),
                stop_requested: OnceLock::new(),
            }),
            Err(error) => {
                tracing::warn!("Failed to show the dictation HUD: {}", log_safe(error));
                None
            }
        }
    }

    fn set(&self, kind: PillHoldKind) {
        if let Err(error) = souffle_lib::commands::pill_hold_update(&self.handle, self.hold, kind) {
            tracing::warn!("Failed to update the dictation HUD: {}", log_safe(error));
        }
    }

    /// Marks the user's stop. Only the first one counts: a stop pressed
    /// while the model loads is replayed once it has.
    fn stop_requested(&self) {
        self.stop_requested.get_or_init(Instant::now);
    }

    /// How long the user held the take, from the shortcut to the stop.
    fn take_duration(&self) -> Duration {
        self.stop_requested
            .get_or_init(Instant::now)
            .saturating_duration_since(self.started)
    }
}

/// A take under this is too short for any words (SOU-034).
const DICTATION_TOO_SHORT: Duration = Duration::from_millis(500);
/// How long the pill keeps the "too short" nudge before it goes.
const DICTATION_TOO_SHORT_NUDGE: Duration = Duration::from_secs(2);
/// How long the pill says the rewrite did not land, once the text is pasted.
const DICTATION_ORIGINAL_KEPT_NOTICE: Duration = Duration::from_secs(3);

/// Whether the pill nudges the user after a take: it was too short and
/// nothing was heard. Words heard in a short take are still pasted.
fn dictation_too_short(take: Duration, raw_text: &str) -> bool {
    take < DICTATION_TOO_SHORT && raw_text.trim().is_empty()
}

impl Drop for DictationHud {
    fn drop(&mut self) {
        if let Err(error) = souffle_lib::commands::pill_hold_end(&self.handle, self.hold) {
            tracing::warn!("Failed to release the dictation HUD: {}", log_safe(error));
        }
    }
}

/// The HUD of the dictation in progress, shared by its start, its stop and
/// its cancel, which run in different tasks.
type DictationHudSlot = Arc<Mutex<Option<DictationHud>>>;

fn put_dictation_hud(slot: &DictationHudSlot, hud: Option<DictationHud>) {
    let previous = std::mem::replace(
        &mut *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()),
        hud,
    );
    drop(previous);
}

fn take_dictation_hud(slot: &DictationHudSlot) -> Option<DictationHud> {
    slot.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

/// Shows the HUD of a starting dictation. A stop that already landed (a
/// shortcut released during the model lookup) makes it say "finalizing"
/// rather than invite speech. The stop handler records the stop before it
/// locks the slot and this reads it under the lock, so whichever comes
/// first the HUD ends on "finalizing".
fn show_dictation_start_hud(slot: &DictationHudSlot, handle: &AppHandle, start: PillHoldKind) {
    let mut slot = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let kind = if souffle_lib::commands::starting_capture_stop_requested(handle) {
        PillHoldKind::Finalizing
    } else {
        start
    };
    let previous = std::mem::replace(&mut *slot, DictationHud::show(handle, kind));
    drop(previous);
}

/// What the HUD says while a dictation starts: nothing special on a loaded
/// model; on an unloaded one, whether the user can already speak.
fn dictation_start_hold(loads_model: bool, captures_while_loading: bool) -> PillHoldKind {
    match (loads_model, captures_while_loading) {
        (false, _) => PillHoldKind::Starting,
        (true, true) => PillHoldKind::LoadingModelListening,
        (true, false) => PillHoldKind::LoadingModel,
    }
}

/// Status codes `error_labels.slint` translates.
const MODEL_NOT_DOWNLOADED: &str = "MODEL_NOT_DOWNLOADED";
const MODEL_PREPARING: &str = "MODEL_PREPARING";
const MODEL_ERROR: &str = "MODEL_ERROR";
const MICROPHONE_DENIED: &str = "MICROPHONE_DENIED";

/// What the pill says of a dictation start that ended on `error`, which Home
/// shows in full. A failure that is not one of our codes left its source in
/// the machine.
fn dictation_start_failure(error: &str, machine: &AppStateMachine) -> DictationFailure {
    use souffle_lib::audio::capture::CAPTURE_WORKER_GONE;
    match error {
        MODEL_NOT_DOWNLOADED => DictationFailure::ModelMissing,
        MODEL_PREPARING => DictationFailure::ModelNotReady,
        MODEL_ERROR => DictationFailure::ModelFailed,
        FILE_TRANSCRIPTION_RUNNING => DictationFailure::FileTranscribing,
        MICROPHONE_DENIED => DictationFailure::MicrophoneDenied,
        CAPTURE_WORKER_GONE => DictationFailure::MicrophoneUnavailable,
        _ => match machine {
            AppStateMachine::Error { source, .. } => match source {
                FailureSource::Model => DictationFailure::ModelFailed,
                FailureSource::AudioCapture => DictationFailure::MicrophoneUnavailable,
            },
            AppStateMachine::Idle
            | AppStateMachine::Downloading { .. }
            | AppStateMachine::Downloaded { .. }
            | AppStateMachine::Loading { .. }
            | AppStateMachine::Ready { .. }
            | AppStateMachine::RecordingDictation { .. }
            | AppStateMachine::RecordingMeeting { .. }
            | AppStateMachine::Stopping { .. }
            | AppStateMachine::TranscribingFile { .. }
            | AppStateMachine::Unloading { .. } => DictationFailure::Unknown,
        },
    }
}

/// Whether a dictation that ends with `heard` never had its microphone: the
/// device still does not answer, and the user stopped before the capture gave
/// up on it.
fn microphone_never_answered(
    before_stop: &AppStateMachine,
    heard: &str,
    stalled: Option<&souffle_lib::audio::capture::MicStallNotice>,
) -> bool {
    matches!(before_stop, AppStateMachine::RecordingDictation { .. })
        && heard.trim().is_empty()
        && stalled.is_some()
}

fn say_dictation_failed(handle: &AppHandle, failure: DictationFailure) {
    if let Err(error) = souffle_lib::commands::pill_dictation_failed(handle, failure) {
        tracing::warn!("Failed to say why a dictation failed: {}", log_safe(error));
    }
}

/// Starts a dictation. Whatever keeps it from starting is also said on the
/// pill: a shortcut is pressed from another app, where Home goes unseen.
async fn start_dictation(
    handle: AppHandle,
    weak: slint::Weak<MainWindow>,
    live_state: LiveTranscriptState,
    hud: DictationHudSlot,
    program: Option<ClientFeed>,
) -> Result<(), String> {
    let started = start_dictation_session(
        Arc::clone(&handle),
        weak,
        live_state,
        Arc::clone(&hud),
        program,
    )
    .await;
    report_dictation_start(
        started,
        || handle.current_machine_state(),
        |failure| {
            say_dictation_failed(&handle, failure);
            // The reason holds the pill now, releasing the start leaves it.
            put_dictation_hud(&hud, None);
        },
    )
}

fn report_dictation_start(
    started: Result<(), String>,
    machine: impl FnOnce() -> Result<AppStateMachine, String>,
    say: impl FnOnce(DictationFailure),
) -> Result<(), String> {
    if let Err(error) = &started {
        say(machine().map_or(DictationFailure::Unknown, |machine| {
            dictation_start_failure(error, &machine)
        }));
    }
    started
}

async fn start_dictation_session(
    handle: AppHandle,
    weak: slint::Weak<MainWindow>,
    live_state: LiveTranscriptState,
    hud: DictationHudSlot,
    program: Option<ClientFeed>,
) -> Result<(), String> {
    edit_learning::cancel_pending();
    let load = model_load_required(&handle).await?;
    // Under test, macOS would answer for the terminal.
    if !cfg!(test) && souffle_lib::commands::microphone_refused().await? {
        return Err(MICROPHONE_DENIED.into());
    }
    let captures_while_loading = load.as_ref().is_some_and(|selection| {
        souffle_lib::commands::dictation_captures_while_loading(&handle, selection)
    });
    show_dictation_start_hud(
        &hud,
        &handle,
        dictation_start_hold(load.is_some(), captures_while_loading),
    );
    // Off the UI thread (SOU-258): the engine start (~250 ms of VAD setup,
    // seconds when the model has to load first) used to run inside
    // `block_on` on the main thread. Only the Escape-cancel binding needs
    // the main thread - the global hot-key registration is AppKit/Carbon
    // work - so it is armed there right after, as
    // `start_transcription(.., true)` did inline.
    let channel = dictation_segment_channel(weak, live_state, program);
    match load {
        None => {
            souffle_lib::commands::start_transcription(Arc::clone(&handle), channel, false).await
        }
        Some(selection) => {
            souffle_lib::commands::start_transcription_loading_model(
                Arc::clone(&handle),
                selection,
                channel,
                false,
            )
            .await
        }
    }?;
    run_on_main_thread(move || {
        souffle_lib::dictation_cancel::set_wanted(true);
        if let Ok(machine) = handle.current_machine_state() {
            souffle_lib::dictation_cancel::sync(&handle, &machine);
        }
    })
    .await;
    Ok(())
}

async fn start_meeting(
    handle: AppHandle,
    weak: slint::Weak<MainWindow>,
    live_state: LiveTranscriptState,
) -> Result<(), String> {
    ensure_model_ready(&handle).await?;
    let title = default_meeting_title(messages(), chrono::Local::now().date_naive());
    // Off the UI thread (SOU-258): the diarized engine reset alone takes
    // seconds, and it used to run in `block_on` on the main thread. A
    // meeting start touches no main-thread-only API (no Escape binding;
    // pill/tray hop to the main queue themselves), which
    // `resume_meeting_recording` has always relied on from a worker too.
    souffle_lib::commands::start_meeting_recording(
        handle,
        title,
        None,
        live_segment_channel(weak, live_state),
    )
    .await
}

fn default_meeting_title(messages: &i18n::MessageStrings, day: chrono::NaiveDate) -> String {
    use chrono::Datelike;
    i18n::fill(
        messages.meeting_title,
        &[
            ("day", &day.day()),
            ("month", &day.month()),
            ("year", &day.year()),
        ],
    )
}

async fn stop_dictation(handle: AppHandle) -> Result<DictationDrain, String> {
    souffle_lib::commands::stop_transcription(handle).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DictationEndIntent {
    Finalize,
    Cancel,
    /// The Mac went to sleep since the dictation was asked for.
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DictationTranscriptDisposition {
    Clear,
    RetainForRecovery,
}

fn dictation_transcript_disposition(
    intent: DictationEndIntent,
    succeeded: bool,
) -> DictationTranscriptDisposition {
    match intent {
        DictationEndIntent::Finalize if succeeded => DictationTranscriptDisposition::Clear,
        DictationEndIntent::Finalize => DictationTranscriptDisposition::RetainForRecovery,
        DictationEndIntent::Cancel => DictationTranscriptDisposition::Clear,
        DictationEndIntent::Interrupted => DictationTranscriptDisposition::RetainForRecovery,
    }
}

/// A meeting that failed to stop, or whose session died: its recording view
/// closes all the same, once the notes typed since the last autosave are saved.
/// The page it was resumed from is read again: it shows the meeting as it was
/// before, and editing those older notes would erase the newer ones.
fn settle_failed_stop(window: &MainWindow, handle: &AppHandle, mut error: String) {
    tracing::error!("Failed to stop meeting: {}", log_safe(&error));
    let page = window.get_active_meeting_id();
    let mut unsaved_on_page = None;
    if let Some(meeting_id) = handle.take_lost_meeting() {
        let notes = window.get_live_notes();
        let on_page = page == meeting_id.as_str();
        match souffle_lib::commands::save_meeting_notes(
            Arc::clone(handle),
            meeting_id,
            Some(notes.to_string()),
        ) {
            Ok(()) => window.set_live_notes("".into()),
            Err(e) => {
                error = format!("{error} {}", UserAction::SaveNotes.failed(e));
                unsaved_on_page = on_page.then_some(notes);
            }
        }
    }
    set_recording_idle(window);
    if !page.is_empty() {
        window.invoke_timeline_item_opened(TimelineKind::Meeting, page);
    }
    if let Some(notes) = unsaved_on_page {
        window.set_meeting_detail_notes(notes);
    }
    show_meeting_failure(window, error.into());
    refresh_timeline(window, handle);
}

/// A dictation whose session ended: its recording view closes, and what was
/// heard stays in an editable recovery card if it did not end well.
fn settle_stopped_dictation(
    window: &MainWindow,
    live_state: &LiveTranscriptState,
    intent: DictationEndIntent,
    stopped: Result<(), String>,
) {
    let disposition = dictation_transcript_disposition(intent, stopped.is_ok());
    match stopped {
        Ok(()) => window.set_transcription_status_message("".into()),
        Err(e) => {
            tracing::error!("Failed to stop dictation: {}", log_safe(&e));
            window.set_transcription_status_message(e.into());
        }
    }
    if disposition == DictationTranscriptDisposition::RetainForRecovery {
        let recovery = merge_recovery_text(
            &window.get_dictation_recovery_text(),
            &window.get_live_text(),
        );
        window.set_dictation_recovery_text(recovery.into());
    }
    clear_live_transcript(window, live_state);
    set_recording_idle(window);
}

/// The end of a stop, as one main-thread turn: the view closes and a dictation
/// asked for meanwhile starts, or `say` tells why it does not.
fn settle_ended_dictation(
    window: &MainWindow,
    handle: &AppHandle,
    live_state: &LiveTranscriptState,
    intent: DictationEndIntent,
    stopped: Result<(), String>,
    microphone_silent: bool,
    say: impl FnOnce(DictationFailure),
) {
    let ending = match &stopped {
        Ok(()) if microphone_silent => PreviousEnding::AlreadyExplained,
        Ok(()) => PreviousEnding::Well,
        Err(error) => failed_ending(handle, error),
    };
    settle_stopped_dictation(window, live_state, intent, stopped);
    next_dictation_ui::previous_ended(window, handle, ending, say);
}

fn failed_ending(handle: &AppHandle, error: &str) -> PreviousEnding {
    PreviousEnding::Failed(dictation_failure(handle, error))
}

fn dictation_failure(handle: &AppHandle, error: &str) -> DictationFailure {
    handle
        .current_machine_state()
        .map_or(DictationFailure::Unknown, |machine| {
            dictation_start_failure(error, &machine)
        })
}

/// [`say_dictation_failed`] from the main thread, where the pill is not held.
fn say_dictation_failed_later(handle: AppHandle) -> impl FnOnce(DictationFailure) {
    move |failure| {
        souffle_lib::async_runtime::spawn(async move { say_dictation_failed(&handle, failure) });
    }
}

/// The hold key went up before its dictation could start: nothing was heard,
/// and the pill says so.
fn say_released_too_soon(handle: AppHandle) {
    souffle_lib::async_runtime::spawn(async move {
        let nudge = DictationHud::show(&handle, PillHoldKind::TooShort);
        tokio::time::sleep(DICTATION_TOO_SHORT_NUDGE).await;
        drop(nudge);
    });
}

async fn stop_meeting(handle: AppHandle) -> Result<String, String> {
    souffle_lib::commands::stop_meeting_recording(handle).await
}

async fn wait_for_meeting_finalization(handle: &AppHandle, meeting_id: &str) -> Result<(), String> {
    use souffle_lib::state_machine::RecordingKind;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let machine = handle.current_machine_state()?;
        match machine {
            AppStateMachine::Stopping {
                was_recording: RecordingKind::Meeting { meeting_id: active },
                ..
            } if active == meeting_id => {}
            // The meeting gave the machine back. Since then a file took it, or
            // the engine was found lost.
            AppStateMachine::Ready { .. }
            | AppStateMachine::TranscribingFile { .. }
            | AppStateMachine::Downloaded { .. } => {
                return Ok(());
            }
            AppStateMachine::Error { message, .. } => return Err(message),
            AppStateMachine::Idle
            | AppStateMachine::Downloading { .. }
            | AppStateMachine::Loading { .. }
            | AppStateMachine::RecordingDictation { .. }
            | AppStateMachine::RecordingMeeting { .. }
            | AppStateMachine::Stopping {
                was_recording: RecordingKind::Dictation,
                ..
            }
            | AppStateMachine::Stopping {
                was_recording: RecordingKind::Meeting { .. },
                ..
            }
            | AppStateMachine::Unloading { .. } => {
                return Err("MEETING_FINALIZATION_UNEXPECTED_STATE".into());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("MEETING_FINALIZATION_TIMEOUT".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn read_live_dictation_text(weak: slint::Weak<MainWindow>) -> String {
    run_on_main_thread(move || {
        weak.upgrade()
            .map(|window| window.get_live_text().trim().to_string())
            .unwrap_or_default()
    })
    .await
}

/// Status code `error_labels.slint` translates and marks as solved by a
/// permission, so its alert opens the permissions check.
const PASTE_ACCESSIBILITY_MISSING: &str = "PASTE_ACCESSIBILITY_MISSING";
/// Status codes `idle_view.slint` translates for any other paste failure.
const PASTE_FAILED_COPIED: &str = "PASTE_FAILED_COPIED";
const PASTE_AND_COPY_FAILED: &str = "PASTE_AND_COPY_FAILED";

/// Why a finished dictation still needs the user: the banner text (or a code
/// the view translates), plus the raw paste error when the paste is what
/// failed, which also goes out as a system notification.
#[derive(Debug, PartialEq, Eq)]
struct DictationFinalizeError {
    status: String,
    paste_error: Option<String>,
}

impl From<String> for DictationFinalizeError {
    fn from(status: String) -> Self {
        Self {
            status,
            paste_error: None,
        }
    }
}

/// When Accessibility is the cause the clipboard layer has already copied
/// the text, and the banner offers the repair. Any other paste failure
/// still needs the copy here.
fn paste_failure(
    paste_error: String,
    copy: impl FnOnce() -> Result<(), String>,
) -> DictationFinalizeError {
    let status = if paste_error == souffle_lib::clipboard::ACCESSIBILITY_STALE_ERROR {
        PASTE_ACCESSIBILITY_MISSING.to_string()
    } else {
        tracing::error!("Dictation paste failed: {}", log_safe(&paste_error));
        match copy() {
            Ok(()) => PASTE_FAILED_COPIED.to_string(),
            Err(copy_error) => {
                tracing::error!("Dictation fallback copy failed: {}", log_safe(copy_error));
                PASTE_AND_COPY_FAILED.to_string()
            }
        }
    };
    DictationFinalizeError {
        status,
        paste_error: Some(paste_error),
    }
}

/// A dictation whose text is final, ready to go out.
struct SettledDictation {
    entry_id: String,
    /// The same dictation before its rewrite.
    heard: String,
    text: DictationText,
    outcome: PolishOutcome,
    settings: AppSettings,
}

/// Where a finalized dictation went.
#[derive(Debug, PartialEq, Eq)]
enum DictationDelivery {
    NothingDictated,
    Inserted(PolishOutcome),
    /// To the program that asked for the dictation.
    HandedOver(PolishOutcome),
    /// The Mac slept meanwhile: the text is the user's to place.
    Withheld,
}

/// Persist raw text before the optional network polish, then insert the final
/// text using the exact settings-owned paste contract, or hand it to the program
/// that asked for it. A polish failure never loses the raw dictation; insertion
/// failures remain visible to the caller.
async fn finalize_dictation(
    handle: AppHandle,
    raw_text: String,
    target: FrontmostApp,
    hud: Option<&DictationHud>,
    mut recipient: Recipient,
    started: SleepMark,
    output: &dyn DictationOutput,
) -> Result<DictationDelivery, DictationFinalizeError> {
    let raw_text = raw_text.trim().to_string();
    if raw_text.is_empty() {
        return Ok(DictationDelivery::NothingDictated);
    }
    let style_app = recipient.style_app(&target).map(str::to_owned);
    let settled = settle_dictation(&handle, raw_text, style_app, hud).await?;

    recipient.wait_for_turn().await;
    if handle.system_sleep.slept_since(started) {
        recipient.interrupted();
        return Ok(DictationDelivery::Withheld);
    }
    match recipient {
        // The turn is held until this text is out, whichever way.
        Recipient::FrontApp(_turn) => {
            insert_dictation(handle, settled, target, output).map(DictationDelivery::Inserted)
        }
        Recipient::Program(program) => {
            program.deliver(settled.text.pasted);
            Ok(DictationDelivery::HandedOver(settled.outcome))
        }
    }
}

fn insert_dictation(
    handle: AppHandle,
    dictation: SettledDictation,
    target: FrontmostApp,
    output: &dyn DictationOutput,
) -> Result<PolishOutcome, DictationFinalizeError> {
    let SettledDictation {
        entry_id,
        heard,
        text,
        outcome,
        settings,
    } = dictation;
    let destination = destination(settings.auto_paste, target.process, text.holds_clipboard());
    match destination {
        Destination::Clipboard => output.copy(text.pasted.clone())?,
        Destination::Paste | Destination::PasteAndStopLearning | Destination::PasteAndLearn => {
            if let Err(error) = output.paste(text.pasted.clone(), &settings) {
                return Err(paste_failure(error, || output.copy(text.pasted)));
            }
        }
    }
    match destination {
        Destination::Clipboard | Destination::Paste => {}
        Destination::PasteAndStopLearning => output.stop_learning(),
        Destination::PasteAndLearn => output.learn(
            handle,
            settings.dictionary_learning_mode,
            edit_learning::PastedDictation {
                entry_id,
                pasted: text.pasted,
                heard,
                target_app: target.name,
            },
        ),
    }
    Ok(outcome)
}

/// Save `raw_text` as heard, then rewrite it and expand its snippets.
async fn settle_dictation(
    handle: &AppHandle,
    raw_text: String,
    focused_app: Option<String>,
    hud: Option<&DictationHud>,
) -> Result<SettledDictation, String> {
    let raw_text = souffle_lib::commands::correct_dictation_text(Arc::clone(handle), raw_text);

    let entry_id =
        souffle_lib::commands::add_dictation_entry(Arc::clone(handle), raw_text.clone())?;
    let settings = souffle_lib::commands::get_stored_settings(Arc::clone(handle))?;
    // Voice snippets: only what was said around them is rewritten. An
    // unreadable snippet store must not block the dictation from finishing.
    let snippets = souffle_lib::commands::list_snippets(Arc::clone(handle)).unwrap_or_else(|e| {
        tracing::error!("Failed to load snippets: {}", log_safe(e));
        Vec::new()
    });
    let context = SnippetContext::live(i18n::current());
    let (text, rewrite) = match SnippetDictation::find(&raw_text, &snippets, &context) {
        None => {
            let polished =
                polish_dictation_text(handle, &settings, &raw_text, focused_app, hud).await;
            (
                DictationText::without_clipboard(polished.text),
                polished.rewrite,
            )
        }
        Some(dictation) => match dictation.text_to_rewrite() {
            Some(masked) => {
                let polished =
                    polish_dictation_text(handle, &settings, &masked, focused_app, hud).await;
                dictation.restore(&polished.text, polished.rewrite)
            }
            None => (
                dictation.as_heard(),
                DictationRewrite::without_attempt(PolishOutcome::Skipped(PolishSkip::Snippet)),
            ),
        },
    };
    let outcome = rewrite.outcome;
    // The user is waiting for the paste. What was heard is already saved, or
    // the entry was deleted during the rewrite.
    if let Err(error) = souffle_lib::commands::finish_dictation_entry(
        Arc::clone(handle),
        entry_id.clone(),
        raw_text.clone(),
        text.recorded.clone(),
        rewrite,
    ) {
        tracing::error!("Failed to record a dictation rewrite: {}", log_safe(error));
    }
    Ok(SettledDictation {
        entry_id,
        heard: raw_text,
        text,
        outcome,
        settings,
    })
}

/// Run the optional LLM polish over `raw_text`, which comes back as heard
/// when the rewrite does not land.
async fn polish_dictation_text(
    handle: &AppHandle,
    settings: &AppSettings,
    raw_text: &str,
    focused_app: Option<String>,
    hud: Option<&DictationHud>,
) -> PolishedDictation {
    // The HUD only says "reformulating" when a polish actually runs:
    // polish_dictation returns immediately (skipped) when it does not apply
    // to the focused app or to this text. It keeps saying so until the paste,
    // when it hides.
    if souffle_lib::summary::early_polish_dictation_result(
        settings,
        raw_text,
        focused_app.as_deref(),
    )
    .is_none()
        && let Some(hud) = hud
    {
        hud.set(PillHoldKind::Polishing);
    }
    souffle_lib::commands::polish_dictation(Arc::clone(handle), raw_text.to_string(), focused_app)
        .await
}

/// All mutable state the onboarding wizard needs across its 4 steps, in one
/// place rather than a dozen separate `Rc<RefCell<..>>`s - unlike
/// `wire_callbacks`'s per-field caches, this state is only ever touched
/// while the wizard is open, so bundling it doesn't create the same
/// cross-feature borrow-conflict risk.
#[derive(Default)]
struct OnboardingState {
    steps: Vec<OnboardingStep>,
    step_index: usize,
    recovery_only: bool,
    devices: Vec<AudioInputDevice>,
    selected_device: String,
    model_options: Vec<model_ui::FlatModelOption>,
    selected_model_index: Option<usize>,
    /// The app proposed the model and nobody picked one.
    model_follows_language: bool,
    toggle_shortcut: String,
    pending_modifier: Option<String>,
    level: onboarding_level::LevelMonitor,
}

impl OnboardingState {
    fn preselect_model(
        &mut self,
        catalog: &souffle_lib::engine::TranscriptionCatalog,
        settings: &AppSettings,
    ) {
        self.model_options = model_ui::list_available_model_options(catalog);
        self.selected_model_index = self.model_options.iter().position(|option| {
            option.engine_id == catalog.selected_engine_id
                && option.model_id == catalog.selected_model_id
        });
        self.model_follows_language = settings.transcription_model_suggested && !self.recovery_only;
        self.follow_language(UiLocale::from_setting(&settings.locale));
    }

    fn follow_language(&mut self, locale: UiLocale) {
        if self.model_follows_language
            && let Some(index) = model_ui::recommended_index(&self.model_options, locale)
        {
            self.selected_model_index = Some(index);
        }
    }

    fn pick_model(&mut self, index: usize) {
        self.selected_model_index = Some(index);
        self.model_follows_language = false;
    }
}

/// The microphone the wizard preselects: the top of the preference order, or
/// the automatic entry when nothing is ranked yet.
fn preferred_microphone(settings: &AppSettings) -> String {
    settings
        .input_priority
        .priorities
        .first()
        .cloned()
        .unwrap_or_default()
}

fn project_startup_settings(
    window: &MainWindow,
    settings: &AppSettings,
    onboarding: &Rc<RefCell<OnboardingState>>,
) -> bool {
    let dark = settings_ui::resolve_dark(settings.theme);
    window.global::<Theme>().set_dark(dark);
    window.set_settings_calendar_enabled(settings.calendar_integration_enabled);
    let locale = settings_ui::locale_to_slint(settings.locale.as_str());
    window.set_settings_locale(locale);
    select_app_locale(window, locale);
    let mut onboarding = onboarding.borrow_mut();
    onboarding.selected_device = preferred_microphone(settings);
    dark
}

struct StartupRuntimeSnapshot {
    settings: AppSettings,
    catalog: souffle_lib::engine::TranscriptionCatalog,
    model_phase: TranscriptionRuntimePhase,
    setup_flags: onboarding_flags::SetupFlags,
    devices: Vec<AudioInputDevice>,
    shortcuts: ShortcutSettings,
    /// The login item as macOS reports it, read only for the wizard's switch.
    login_item_enabled: bool,
}

fn load_startup_runtime_snapshot(
    handle: AppHandle,
    settings: AppSettings,
) -> Result<StartupRuntimeSnapshot, String> {
    let catalog = souffle_lib::commands::transcription_catalog_from_settings(&settings)?;
    let model_phase = souffle_lib::commands::get_model_status(
        handle.clone(),
        model_ui::selected_profile(&catalog),
    )
    .map(|status| status.phase)
    .unwrap_or(TranscriptionRuntimePhase::DownloadRequired);
    let setup_flags = onboarding_flags::read_setup_flags();
    let should_show = onboarding_flags::decide_show_setup_wizard(model_phase, setup_flags);
    let login_item_enabled = should_show
        && souffle_lib::commands::get_settings(handle.clone())
            .is_ok_and(|settings| settings.autostart_enabled);
    let shortcuts = souffle_lib::commands::get_shortcuts(handle).unwrap_or_default();
    let devices = if should_show {
        souffle_lib::commands::list_audio_devices().unwrap_or_default()
    } else {
        Vec::new()
    };
    Ok(StartupRuntimeSnapshot {
        settings,
        catalog,
        model_phase,
        setup_flags,
        devices,
        shortcuts,
        login_item_enabled,
    })
}

fn initialize_onboarding(
    window: &MainWindow,
    startup: &StartupRuntimeSnapshot,
    handle: &AppHandle,
    ob: &Rc<RefCell<OnboardingState>>,
    permissions: &Rc<permissions_ui::PermissionController>,
) -> bool {
    let should_show =
        onboarding_flags::decide_show_setup_wizard(startup.model_phase, startup.setup_flags);
    if !should_show {
        return false;
    }

    let mut guard = ob.borrow_mut();
    guard.steps = onboarding_flags::wizard_steps(startup.setup_flags);
    guard.recovery_only = startup.setup_flags.setup_done;
    guard.devices = startup.devices.clone();
    guard.selected_device = preferred_microphone(&startup.settings);
    guard.preselect_model(&startup.catalog, &startup.settings);
    model_ui::wire_model_details(window, &guard.model_options);
    guard.toggle_shortcut = startup.shortcuts.toggle.clone();
    drop(guard);

    window.set_onboarding_autostart_enabled(startup.login_item_enabled);
    window.set_onboarding_open(true);
    show_onboarding_step(window, handle, ob, permissions);
    permissions.sync_activity();
    true
}

/// Renders whatever step `ob.step_index` currently points at - shared by
/// wizard-open, "Back", and every successful "Continue"/transition.
fn show_onboarding_step(
    window: &MainWindow,
    handle: &AppHandle,
    ob: &Rc<RefCell<OnboardingState>>,
    permissions: &Rc<permissions_ui::PermissionController>,
) {
    let (step, step_index, step_count) = {
        let guard = ob.borrow();
        let Some(step) = guard.steps.get(guard.step_index).copied() else {
            // `wizard_steps` never returns an empty list and `step_index`
            // is clamped by advance/back, so this is a programming error,
            // not a state to render.
            tracing::error!(
                "Onboarding step index {} out of range ({} steps)",
                guard.step_index,
                guard.steps.len()
            );
            return;
        };
        (step, guard.step_index as i32, guard.steps.len() as i32)
    };
    let model_revision = invalidate_model_selection();
    window.set_onboarding_step(step);
    window.set_onboarding_step_index(step_index);
    window.set_onboarding_step_count(step_count);
    {
        let mut guard = ob.borrow_mut();
        let uid = guard.selected_device.clone();
        guard
            .level
            .sync(window, step == OnboardingStep::Microphone, &uid);
    }
    window.set_onboarding_busy(false);
    window.set_onboarding_continue_enabled(true);
    // Otherwise an error from a previous step (e.g. a failed download)
    // stays pinned to the banner forever, since nothing else clears it.
    window.set_onboarding_status_message("".into());
    window.set_onboarding_autostart_failed(false);

    match step {
        OnboardingStep::Permissions => {
            permissions.project();
        }
        OnboardingStep::Microphone => {
            let guard = ob.borrow();
            let mut labels: Vec<slint::SharedString> = vec![audio_ui::AUTOMATIC_LABEL.into()];
            window
                .set_onboarding_default_device_index(audio_ui::default_input_index(&guard.devices));
            labels.extend(
                guard
                    .devices
                    .iter()
                    .map(|device| device.name.as_str().into()),
            );
            window.set_onboarding_device_ids(slint::VecModel::from_slice(
                &std::iter::once(slint::SharedString::default())
                    .chain(guard.devices.iter().map(|d| d.uid.as_str().into()))
                    .collect::<Vec<_>>(),
            ));
            window.set_onboarding_device_labels(
                std::rc::Rc::new(slint::VecModel::from(labels)).into(),
            );
            let selected_index = guard
                .devices
                .iter()
                .position(|d| d.uid == guard.selected_device)
                .map_or(0, |index| index + 1);
            window.set_onboarding_selected_device_index(
                i32::try_from(selected_index).expect("device index fits Slint"),
            );
        }
        OnboardingStep::Model => {
            let guard = ob.borrow();
            let labels: Vec<slint::SharedString> = guard
                .model_options
                .iter()
                .map(|o| o.label.as_str().into())
                .collect();
            window.set_onboarding_model_ids(slint::VecModel::from_slice(
                &guard
                    .model_options
                    .iter()
                    .map(|o| o.key().into())
                    .collect::<Vec<_>>(),
            ));
            window.set_onboarding_model_labels(
                std::rc::Rc::new(slint::VecModel::from(labels)).into(),
            );
            let selected_index = guard.selected_model_index.unwrap_or(0);
            window.set_onboarding_selected_model_index(
                i32::try_from(selected_index).expect("model index fits Slint"),
            );
            let selection = guard
                .model_options
                .get(selected_index)
                .map(|o| o.selection());
            drop(guard);
            window.set_onboarding_model_phase(ModelPhase::Pick);
            window.set_onboarding_model_needs_download(false);
            let Some(selection) = selection else {
                return;
            };
            let transition = ModelTransition {
                revision: model_revision,
                selection,
            };
            let worker_handle = handle.clone();
            let worker_selection = transition.selection.clone();
            let worker = souffle_lib::async_runtime::spawn_blocking(move || {
                souffle_lib::commands::get_model_status(worker_handle, worker_selection)
            });
            let weak = window.as_weak();
            slint::spawn_local(async move {
                let result = worker.await;
                if !transition.is_current() {
                    return;
                }
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if !window.get_onboarding_open()
                    || window.get_onboarding_step() != OnboardingStep::Model
                {
                    return;
                }
                // LoadRequired stays Pick until Continue starts the real load.
                let phase = result.ok().and_then(Result::ok).map(|s| s.phase);
                window.set_onboarding_model_needs_download(model_ui::needs_download(phase));
                let model_phase = match phase {
                    Some(TranscriptionRuntimePhase::Ready) => ModelPhase::Ready,
                    Some(TranscriptionRuntimePhase::Downloading) => ModelPhase::Downloading,
                    Some(TranscriptionRuntimePhase::Loading)
                    | Some(TranscriptionRuntimePhase::Unloading) => ModelPhase::Loading,
                    Some(TranscriptionRuntimePhase::DownloadRequired)
                    | Some(TranscriptionRuntimePhase::LoadRequired)
                    | Some(TranscriptionRuntimePhase::Failed)
                    | Some(TranscriptionRuntimePhase::AudioFailed)
                    | None => ModelPhase::Pick,
                };
                window.set_onboarding_model_phase(model_phase);
            })
            .expect("slint event loop not running");
        }
        OnboardingStep::Shortcut => {
            let guard = ob.borrow();
            shortcut_label::project(
                window,
                shortcut_label::LabelSlot::OnboardingToggle,
                &guard.toggle_shortcut,
            );
            window.set_onboarding_accessibility_granted(
                permissions.status().accessibility == PermState::Granted,
            );
        }
    }
}

/// Sets up the whole onboarding overlay: decides whether to show it at
/// startup (`decide_show_setup_wizard`, never a hardcoded "first launch"
/// flag), then wires every step's callbacks. Model download/load reuse the
/// same commands `wire_callbacks`'s Settings-tab model selector calls
/// (`get_model_status`/`download_model`/`load_model`); shortcut capture
/// reuses `shortcut_capture.rs` the same way the Interface tab does.
fn wire_onboarding_callbacks(
    window: &MainWindow,
    tauri_handle: AppHandle,
    settings_io: Rc<settings_io::SettingsIoCoordinator>,
    permissions: Rc<permissions_ui::PermissionController>,
) -> Rc<RefCell<OnboardingState>> {
    let ob: Rc<RefCell<OnboardingState>> = Rc::new(RefCell::new(OnboardingState::default()));

    let weak = window.as_weak();
    let settings_io_for_locale = settings_io.clone();
    let ob_for_locale = ob.clone();
    window.on_onboarding_locale_changed(move |locale| {
        // Every step before the model one: the choice is shown there, and
        // saved with its Continue.
        ob_for_locale.borrow_mut().follow_language(locale.into());
        if let Some(window) = weak.upgrade() {
            window.set_settings_locale(locale);
            select_app_locale(&window, locale);
        }
        let locale_value = settings_ui::locale_from_slint(locale).to_string();
        settings_io_for_locale.submit(
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.locale = locale_value,
            |_, outcome| log_settings_save_outcome("onboarding locale", outcome),
        );
    });

    let permissions_for_grant = permissions.clone();
    window.on_onboarding_grant_requested(move |slint_kind| {
        let kind = settings_ui::permission_kind_from_slint(slint_kind);
        permissions_for_grant.request(kind);
    });

    let permissions_for_hint = permissions.clone();
    window.on_onboarding_hint_action_requested(move |slint_kind| {
        permissions_for_hint.open_settings(settings_ui::permission_kind_from_slint(slint_kind));
    });

    let permissions_for_repair = permissions.clone();
    window.on_onboarding_repair_requested(move || {
        permissions_for_repair.repair_accessibility();
    });

    let ob_for_device = ob.clone();
    let weak = window.as_weak();
    window.on_onboarding_device_changed(move |index| {
        let Ok(position) = usize::try_from(index) else {
            return;
        };
        let mut guard = ob_for_device.borrow_mut();
        let uid = if position == 0 {
            String::new()
        } else if let Some(device) = guard.devices.get(position - 1) {
            device.uid.clone()
        } else {
            return;
        };
        guard.selected_device = uid.clone();
        if let Some(window) = weak.upgrade() {
            window.set_onboarding_selected_device_index(index);
            guard.level.sync(&window, true, &uid);
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let ob_for_refresh = ob.clone();
    let permissions_for_device_refresh = permissions.clone();
    window.on_onboarding_refresh_devices_requested(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        {
            let mut guard = ob_for_refresh.borrow_mut();
            guard.devices = souffle_lib::commands::list_audio_devices().unwrap_or_default();
            guard.level.stop(&window);
        }
        show_onboarding_step(
            &window,
            &handle,
            &ob_for_refresh,
            &permissions_for_device_refresh,
        );
    });

    let ob_for_model_pick = ob.clone();
    let settings_io_for_model_pick = settings_io.clone();
    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let permissions_for_model_pick = permissions.clone();
    window.on_onboarding_model_picked(move |index| {
        let Ok(position) = usize::try_from(index) else {
            return;
        };
        let mut guard = ob_for_model_pick.borrow_mut();
        if position >= guard.model_options.len() {
            return;
        }
        guard.pick_model(position);
        let TranscriptionProfileSelection {
            engine_id,
            model_id,
            backend_id,
        } = guard.model_options[position].selection();
        drop(guard);
        // Kept if the wizard is closed before its Continue, like the language.
        settings_io_for_model_pick.submit(
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| {
                settings.transcription_engine_id = engine_id;
                settings.transcription_model_id = model_id;
                settings.transcription_backend_id = backend_id;
                settings.transcription_model_suggested = false;
            },
            |_, outcome| log_settings_save_outcome("onboarding model choice", outcome),
        );
        if let Some(window) = weak.upgrade() {
            window.set_onboarding_selected_model_index(index);
            show_onboarding_step(
                &window,
                &handle,
                &ob_for_model_pick,
                &permissions_for_model_pick,
            );
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let ob_for_shortcut_record = ob.clone();
    window.on_onboarding_shortcut_record_requested(move || {
        let _ = &handle;
        let _ = &ob_for_shortcut_record;
        if let Some(window) = weak.upgrade() {
            window.set_onboarding_shortcut_recording(true);
            window.set_onboarding_shortcut_error("".into());
            window.set_onboarding_shortcut_notice(ShortcutNotice::None);
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let ob_for_capture = ob.clone();
    window.on_onboarding_shortcut_captured(move |_text, ctrl, shift, alt, meta| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !settings_capture_action_allowed(&handle) {
            return;
        }
        let Some(key) = shortcut_capture::take_pressed_key() else {
            return;
        };
        let modifiers = shortcut_capture::Modifiers::from_slint(ctrl, shift, alt, meta);
        match shortcut_capture::classify(key, modifiers) {
            shortcut_capture::Capture::Modifier(name) => {
                ob_for_capture.borrow_mut().pending_modifier = Some(name.to_string());
            }
            shortcut_capture::Capture::Rejected(rejection) => {
                ob_for_capture.borrow_mut().pending_modifier = None;
                window.set_onboarding_shortcut_error("".into());
                window.set_onboarding_shortcut_notice(rejection_notice(rejection));
            }
            shortcut_capture::Capture::Save {
                accelerator,
                swallows_character,
            } => {
                ob_for_capture.borrow_mut().pending_modifier = None;
                if apply_onboarding_shortcut(&handle, &window, &ob_for_capture, accelerator) {
                    window.set_onboarding_shortcut_notice(saved_notice(swallows_character));
                }
            }
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let ob_for_release = ob.clone();
    window.on_onboarding_shortcut_released(move |_text, _ctrl, _shift, _alt, _meta| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !settings_capture_action_allowed(&handle) {
            return;
        }
        let Some(name) =
            shortcut_capture::take_pressed_key().and_then(shortcut_capture::released_modifier)
        else {
            return;
        };
        let mut pending = ob_for_release.borrow_mut();
        if pending.pending_modifier.as_deref() != Some(name) {
            return;
        }
        pending.pending_modifier = None;
        drop(pending);
        apply_onboarding_shortcut(&handle, &window, &ob_for_release, name.to_string());
    });

    let weak = window.as_weak();
    let ob_for_clear = ob.clone();
    let handle = tauri_handle.clone();
    window.on_onboarding_shortcut_cleared(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !settings_capture_action_allowed(&handle) {
            return;
        }
        apply_onboarding_shortcut(&handle, &window, &ob_for_clear, String::new());
    });

    let weak = window.as_weak();
    let ob_for_cancel = ob.clone();
    window.on_onboarding_shortcut_cancelled(move || {
        ob_for_cancel.borrow_mut().pending_modifier = None;
        if let Some(window) = weak.upgrade() {
            window.set_onboarding_shortcut_recording(false);
            window.set_onboarding_shortcut_error("".into());
            window.set_onboarding_shortcut_notice(ShortcutNotice::None);
        }
    });

    let weak = window.as_weak();
    let settings_io_for_autostart = settings_io.clone();
    window.on_onboarding_autostart_changed(move |enabled| {
        if let Some(window) = weak.upgrade() {
            submit_onboarding_autostart(&window, &settings_io_for_autostart, enabled);
        }
    });

    let permissions_for_accessibility_review = permissions.clone();
    window.on_onboarding_review_accessibility_requested(move || {
        permissions_for_accessibility_review.open_settings(DomainPermissionKind::Accessibility);
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let ob_for_back = ob.clone();
    let permissions_for_back = permissions.clone();
    window.on_onboarding_back_requested(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut guard = ob_for_back.borrow_mut();
        if guard.step_index > 0 {
            guard.step_index -= 1;
        }
        drop(guard);
        show_onboarding_step(&window, &handle, &ob_for_back, &permissions_for_back);
        permissions_for_back.sync_activity();
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let ob_for_continue = ob.clone();
    let permissions_for_continue = permissions.clone();
    let settings_io_for_continue = settings_io.clone();
    window.on_onboarding_continue_requested(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        match window.get_onboarding_step() {
            OnboardingStep::Permissions => {
                onboarding_flags::mark_permissions_done();
                advance_onboarding_step(
                    &window,
                    &handle,
                    &ob_for_continue,
                    &permissions_for_continue,
                );
            }
            OnboardingStep::Microphone => {
                let uid = ob_for_continue.borrow().selected_device.clone();
                // The automatic entry leaves the preference order as it is.
                if uid.is_empty() {
                    advance_onboarding_step(
                        &window,
                        &handle,
                        &ob_for_continue,
                        &permissions_for_continue,
                    );
                    return;
                }
                window.set_onboarding_busy(true);
                window.set_onboarding_continue_enabled(false);
                let completion_weak = weak.clone();
                let retained_weak = weak.clone();
                let completion_handle = handle.clone();
                let completion_ob = ob_for_continue.clone();
                let completion_permissions = permissions_for_continue.clone();
                settings_io_for_continue.submit(
                    souffle_lib::commands::SettingsSaveLane::General,
                    move |settings| settings.input_priority.promote(&uid),
                    move |_, outcome| {
                        log_settings_save_outcome("onboarding microphone", outcome);
                        settle_onboarding_completion(
                            outcome,
                            move || {
                                if let Some(window) = completion_weak.upgrade() {
                                    advance_onboarding_step(
                                        &window,
                                        &completion_handle,
                                        &completion_ob,
                                        &completion_permissions,
                                    );
                                }
                            },
                            move |message| {
                                if let Some(window) = retained_weak.upgrade() {
                                    window.set_onboarding_busy(false);
                                    window.set_onboarding_continue_enabled(true);
                                    window.set_onboarding_status_message(message.into());
                                }
                            },
                        );
                    },
                );
            }
            OnboardingStep::Model => {
                let phase = window.get_onboarding_model_phase();
                if phase == ModelPhase::Ready {
                    advance_onboarding_step(
                        &window,
                        &handle,
                        &ob_for_continue,
                        &permissions_for_continue,
                    );
                    return;
                }
                let selection = {
                    let guard = ob_for_continue.borrow();
                    guard
                        .selected_model_index
                        .and_then(|i| guard.model_options.get(i))
                        .map(|o| {
                            (
                                o.engine_id.clone(),
                                o.model_id.clone(),
                                o.backend_id.clone(),
                                o.selection(),
                            )
                        })
                };
                let Some((engine_id, model_id, backend_id, selection)) = selection else {
                    return;
                };
                let suggested = ob_for_continue.borrow().model_follows_language;
                let transition = ModelTransition::begin(selection);
                window.set_onboarding_busy(true);
                window.set_onboarding_continue_enabled(false);
                let completion_weak = weak.clone();
                let retained_weak = weak.clone();
                let completion_handle = handle.clone();
                settings_io_for_continue.submit(
                    souffle_lib::commands::SettingsSaveLane::General,
                    move |settings| {
                        settings.transcription_engine_id = engine_id;
                        settings.transcription_model_id = model_id;
                        settings.transcription_backend_id = backend_id;
                        settings.transcription_model_suggested = suggested;
                    },
                    move |_, outcome| {
                        if !transition.is_current() {
                            return;
                        }
                        log_settings_save_outcome("onboarding model", outcome);
                        settle_onboarding_completion(
                            outcome,
                            move || {
                                start_onboarding_model_transition(
                                    completion_weak,
                                    completion_handle,
                                    transition,
                                );
                            },
                            move |message| {
                                if let Some(window) = retained_weak.upgrade() {
                                    window.set_onboarding_busy(false);
                                    window.set_onboarding_continue_enabled(true);
                                    window.set_onboarding_status_message(message.into());
                                }
                            },
                        );
                    },
                );
            }
            OnboardingStep::Shortcut => {
                let recovery_only = ob_for_continue.borrow().recovery_only;
                window.set_onboarding_autostart_failed(false);
                window.set_onboarding_busy(true);
                window.set_onboarding_continue_enabled(false);
                let completion_weak = weak.clone();
                let completion_permissions = permissions_for_continue.clone();
                settings_io_for_continue.submit(
                    souffle_lib::commands::SettingsSaveLane::General,
                    move |settings| {
                        settings.transcription_model_suggested = false;
                        settings.auto_paste = onboarding_flags::decide_auto_paste_on_finish(
                            recovery_only,
                            settings.auto_paste,
                            // A grant this process has not caught up with is
                            // still the user's yes: the relaunch the wizard
                            // offers makes it effective (SOU-329).
                            souffle_lib::permissions::accessibility_allowed_by_tcc(),
                        );
                    },
                    move |_, outcome| {
                        log_settings_save_outcome("onboarding completion", outcome);
                        let retained_weak = completion_weak.clone();
                        settle_onboarding_completion(
                            outcome,
                            move || {
                                onboarding_flags::mark_setup_complete();
                                if let Some(window) = completion_weak.upgrade() {
                                    window.set_onboarding_busy(false);
                                    window.set_onboarding_open(false);
                                }
                                completion_permissions.sync_activity();
                            },
                            move |message| {
                                if let Some(window) = retained_weak.upgrade() {
                                    window.set_onboarding_busy(false);
                                    window.set_onboarding_continue_enabled(true);
                                    window.set_onboarding_status_message(message.into());
                                }
                            },
                        );
                    },
                );
            }
        }
    });

    ob
}

/// Applies the wizard's launch-at-login switch through the same lane as the
/// Settings switch. The wizard stays busy until macOS has answered, and the
/// switch then shows the real state, so a refusal cannot pass unnoticed.
fn submit_onboarding_autostart(
    window: &MainWindow,
    settings_io: &Rc<settings_io::SettingsIoCoordinator>,
    enabled: bool,
) {
    window.set_onboarding_autostart_enabled(enabled);
    window.set_onboarding_autostart_failed(false);
    window.set_onboarding_busy(true);
    window.set_onboarding_continue_enabled(false);
    let weak = window.as_weak();
    settings_io.submit(
        souffle_lib::commands::SettingsSaveLane::Autostart,
        move |settings| settings.autostart_enabled = enabled,
        move |_, outcome| {
            log_settings_save_outcome("onboarding launch at login", outcome);
            let Some(window) = weak.upgrade() else {
                return;
            };
            let applied = match outcome {
                SettingsSaveOutcome::Observed { settings, .. } => settings.autostart_enabled,
                SettingsSaveOutcome::Unavailable { result: Ok(()), .. } => enabled,
                SettingsSaveOutcome::Unavailable { result: Err(_), .. } => !enabled,
            };
            window.set_onboarding_autostart_enabled(applied);
            window.set_onboarding_autostart_failed(applied != enabled);
            window.set_onboarding_busy(false);
            window.set_onboarding_continue_enabled(true);
        },
    );
}

/// Advances to the next step, stopping/starting the permissions poll timer
/// as the wizard enters/leaves that step.
fn advance_onboarding_step(
    window: &MainWindow,
    handle: &AppHandle,
    ob: &Rc<RefCell<OnboardingState>>,
    permissions: &Rc<permissions_ui::PermissionController>,
) {
    {
        let mut guard = ob.borrow_mut();
        if guard.step_index + 1 < guard.steps.len() {
            guard.step_index += 1;
        }
    }
    show_onboarding_step(window, handle, ob, permissions);
    permissions.sync_activity();
}

/// Saves the onboarding toggle binding; true when it was saved.
fn apply_onboarding_shortcut(
    handle: &AppHandle,
    window: &MainWindow,
    ob: &Rc<RefCell<OnboardingState>>,
    value: String,
) -> bool {
    window.set_onboarding_shortcut_recording(false);
    ob.borrow_mut().toggle_shortcut = value.clone();
    let state = Arc::clone(handle);
    let mut shortcuts = souffle_lib::commands::get_shortcuts(state).unwrap_or_default();
    shortcuts.toggle = value;
    let state = Arc::clone(handle);
    match souffle_lib::commands::save_shortcuts(state, shortcuts) {
        Ok(()) => {
            window.set_onboarding_shortcut_error("".into());
            window.set_onboarding_shortcut_notice(ShortcutNotice::None);
            let guard = ob.borrow();
            shortcut_label::project(
                window,
                shortcut_label::LabelSlot::OnboardingToggle,
                &guard.toggle_shortcut,
            );
            true
        }
        Err(e) => {
            tracing::error!("Failed to save the onboarding shortcut: {}", log_safe(&e));
            window.set_onboarding_shortcut_error(e.to_string().into());
            false
        }
    }
}

/// Onboarding-scoped mirror of `start_model_transition` - same commands,
/// separate `onboarding-*` window properties so this never touches the
/// Settings tab's model state (the two overlays are never open together,
/// but nothing here assumes that).
fn start_onboarding_model_transition(
    weak: slint::Weak<MainWindow>,
    handle: AppHandle,
    transition: ModelTransition,
) {
    let worker_handle = handle.clone();
    let worker_transition = transition.clone();
    let worker = souffle_lib::async_runtime::spawn_blocking(move || {
        read_model_transition_status(&worker_handle, &worker_transition)
    });
    slint::spawn_local(async move {
        let result = worker
            .await
            .map_err(|error| format!("Join onboarding model status task: {error}"))
            .and_then(|result| result);
        if !transition.is_current() {
            return;
        }
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !window.get_onboarding_open() || window.get_onboarding_step() != OnboardingStep::Model {
            return;
        }
        let status = match result {
            Ok(Some(status)) => status,
            Ok(None) => return,
            Err(error) => {
                tracing::error!("Onboarding model status unavailable: {}", log_safe(&error));
                window.set_onboarding_busy(false);
                window.set_onboarding_continue_enabled(true);
                window.set_onboarding_status_message(error.into());
                return;
            }
        };
        // Clear any error left over from a previous attempt in this same step.
        window.set_onboarding_status_message("".into());
        match status.phase {
            TranscriptionRuntimePhase::Ready => {
                window.set_onboarding_model_phase(ModelPhase::Ready);
                window.set_onboarding_busy(false);
                window.set_onboarding_continue_enabled(true);
            }
            TranscriptionRuntimePhase::LoadRequired => {
                window.set_onboarding_model_phase(ModelPhase::Loading);
                drop(window);
                let worker_handle = handle.clone();
                let worker_transition = transition.clone();
                let result = souffle_lib::async_runtime::spawn_blocking(move || {
                    run_current_model_task(
                        || worker_transition.is_selected(&worker_handle),
                        || {
                            souffle_lib::commands::load_model(
                                worker_handle.clone(),
                                worker_transition.selection.clone(),
                            )
                        },
                    )
                })
                .await
                .map_err(|e| format!("Join load_model task: {e}"))
                .and_then(|r| r);
                if !transition.is_current() || matches!(result, Ok(None)) {
                    return;
                }
                if let Some(window) = weak.upgrade() {
                    window.set_onboarding_busy(false);
                    window.set_onboarding_continue_enabled(true);
                    match result {
                        Ok(Some(())) => window.set_onboarding_model_phase(ModelPhase::Ready),
                        Ok(None) => {}
                        Err(e) => {
                            tracing::error!("Onboarding model did not load: {}", log_safe(&e));
                            window.set_onboarding_status_message(e.into());
                        }
                    }
                }
            }
            TranscriptionRuntimePhase::DownloadRequired => {
                window.set_onboarding_model_phase(ModelPhase::Downloading);
                window.set_onboarding_download_progress_label("".into());
                window.set_onboarding_download_progress_fraction(0.0);
                let channel = onboarding_model_download_channel(
                    weak.clone(),
                    handle.clone(),
                    transition.clone(),
                );
                drop(window);
                let worker_transition = transition.clone();
                let result = souffle_lib::async_runtime::spawn_blocking(move || {
                    run_current_model_task(
                        || worker_transition.is_selected(&handle),
                        || {
                            souffle_lib::commands::download_model(
                                handle.clone(),
                                worker_transition.selection.clone(),
                                channel,
                            )
                        },
                    )
                })
                .await
                .map_err(|error| format!("Join onboarding model download task: {error}"))
                .and_then(|result| result);
                if transition.is_current()
                    && let Err(error) = result
                    && let Some(window) = weak.upgrade()
                {
                    tracing::error!("Onboarding model download failed: {}", log_safe(&error));
                    window.set_onboarding_busy(false);
                    window.set_onboarding_continue_enabled(true);
                    window.set_onboarding_status_message(error.into());
                }
            }
            TranscriptionRuntimePhase::Downloading => {
                window.set_onboarding_model_phase(ModelPhase::Downloading);
            }
            TranscriptionRuntimePhase::Loading | TranscriptionRuntimePhase::Unloading => {
                window.set_onboarding_model_phase(ModelPhase::Loading);
            }
            TranscriptionRuntimePhase::Failed => {
                window.set_onboarding_busy(false);
                window.set_onboarding_continue_enabled(true);
                window.set_onboarding_status_message(MODEL_ERROR.into());
            }
            TranscriptionRuntimePhase::AudioFailed => {
                window.set_onboarding_busy(false);
                window.set_onboarding_continue_enabled(true);
                if let Ok(machine) = handle.current_machine_state() {
                    window.set_onboarding_status_message(machine.inactive_recording_error().into());
                }
            }
        }
    })
    .expect("slint event loop not running");
}

fn onboarding_model_download_channel(
    weak: slint::Weak<MainWindow>,
    handle: AppHandle,
    transition: ModelTransition,
) -> ProgressChannel<souffle_lib::models::DownloadProgress> {
    let load_started = Arc::new(AtomicBool::new(false));
    ProgressChannel::new(move |progress: souffle_lib::models::DownloadProgress| {
        let weak = weak.clone();
        let handle = handle.clone();
        let transition = transition.clone();
        let load_started = Arc::clone(&load_started);
        let _ = slint::invoke_from_event_loop(move || {
            if !transition.is_current() {
                return;
            }
            let Some(window) = weak.upgrade() else {
                return;
            };
            match &progress.status {
                souffle_lib::models::DownloadStatus::Starting
                | souffle_lib::models::DownloadStatus::Downloading => {
                    let fraction = progress
                        .total_bytes
                        .filter(|total| *total > 0)
                        .map(|total| progress.downloaded_bytes as f32 / total as f32)
                        .unwrap_or(0.0);
                    window.set_onboarding_download_progress_fraction(fraction);
                    window.set_onboarding_download_progress_label(progress.file.as_str().into());
                }
                souffle_lib::models::DownloadStatus::Complete => {
                    let globally_complete = model_ui::download_is_globally_complete(&progress);
                    if globally_complete && !load_started.swap(true, Ordering::AcqRel) {
                        window.set_onboarding_model_phase(ModelPhase::Loading);
                        start_onboarding_model_transition(
                            weak.clone(),
                            handle.clone(),
                            transition.clone(),
                        );
                    } else if !globally_complete {
                        window.set_onboarding_download_progress_label(
                            format!("{} / {}", progress.completed_files, progress.total_files)
                                .into(),
                        );
                    }
                }
                souffle_lib::models::DownloadStatus::Error(e) => {
                    tracing::error!("Onboarding model file not downloaded: {}", log_safe(e));
                    window.set_onboarding_busy(false);
                    window.set_onboarding_continue_enabled(true);
                    window.set_onboarding_status_message(e.as_str().into());
                }
            }
        });
    })
}

/// "What's New" (a version bump since the last launch) + the automatic
/// "Update Available" startup check - port of `bootstrap.ts`'s
/// `whatsNew`/auto-check logic. Never stacks either dialog on top of the
/// onboarding wizard (`onboarding_open`), matching `bootstrap.ts`'s own
/// "never stacks on the wizard" comment.
fn wire_update_dialogs(
    window: &MainWindow,
    tauri_handle: AppHandle,
    settings_io: Rc<settings_io::SettingsIoCoordinator>,
    settings_drafts: Rc<settings_drafts::SettingsDraftController>,
) {
    let settings_io_for_dismiss = settings_io.clone();
    window.on_whats_new_dismissed(move || {
        let version = souffle_lib::commands::get_app_version().version;
        settings_io_for_dismiss.submit(
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.last_seen_version = version,
            |_, outcome| log_settings_save_outcome("dismiss what's new", outcome),
        );
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let settings_drafts_for_download = settings_drafts.clone();
    window.on_update_download_requested(move || {
        if let Some(window) = weak.upgrade() {
            // The dialog keeps its explicit "Install and restart" step.
            start_update_download(
                &window,
                handle.clone(),
                settings_drafts_for_download.clone(),
                false,
            );
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let settings_drafts_for_install = settings_drafts.clone();
    window.on_update_install_requested(move || {
        if let Some(window) = weak.upgrade() {
            request_update_install(&window, &handle, &settings_drafts_for_install);
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    window.on_update_install_permission_refresh_requested(move || {
        if let Some(window) = weak.upgrade() {
            let blocked = update_ui::install_block_for_display(
                souffle_lib::commands::get_update_install_block(handle.clone()),
            );
            update_ui::refresh_install_block(&window, blocked);
        }
    });

    // Settings > "Mises à jour": one button that walks check -> download ->
    // install and restart. Rust decides what the click means from the row
    // (`update_ui::update_row_click`); Slint only renders it.
    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let settings_drafts_for_row = settings_drafts.clone();
    window.on_settings_update_action_requested(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        match update_ui::update_row_click(&update_ui::current_update_row()) {
            update_ui::UpdateRowClick::Check => start_update_check(&window),
            update_ui::UpdateRowClick::Download => start_update_download(
                &window,
                handle.clone(),
                settings_drafts_for_row.clone(),
                true,
            ),
            update_ui::UpdateRowClick::Install { version } => {
                // Re-read: a recording or model load may have started or
                // ended since the package became ready.
                let blocked = update_ui::install_block_for_display(
                    souffle_lib::commands::get_update_install_block(Arc::clone(&handle)),
                );
                match blocked {
                    Some(reason) => update_ui::set_update_row(
                        &window,
                        update_ui::UpdateRow::Ready {
                            version,
                            blocked: Some(reason),
                        },
                    ),
                    None => request_update_install(&window, &handle, &settings_drafts_for_row),
                }
            }
            update_ui::UpdateRowClick::Ignore => {}
        }
    });

    let weak = window.as_weak();
    window.on_update_open_release_requested(move || {
        if let Some(window) = weak.upgrade() {
            let url = window.get_update_release_url().to_string();
            if !url.is_empty()
                && let Err(e) = souffle_lib::commands::open_release_page(url)
            {
                window.set_update_error_message(UserAction::OpenWebPage.failed(e));
            }
        }
    });

    window.on_update_dismiss_requested(move || {});

    // Only `https://github.com/...` links are ever emitted by real content
    // (whole-line links from `check_for_updates`/`whatsNewFallback`), same
    // constraint `open_release_page` enforces server-side - mirrors the
    // Svelte version's own comment on why this restriction exists.
    let weak = window.as_weak();
    window.on_whats_new_link_clicked(move |url| {
        if url.starts_with("https://github.com/")
            && let Err(e) = souffle_lib::commands::open_release_page(url.to_string())
            && let Some(window) = weak.upgrade()
        {
            window.set_meeting_status_message(UserAction::OpenWebPage.failed(e));
        }
    });
    let weak = window.as_weak();
    window.on_update_link_clicked(move |url| {
        if url.starts_with("https://github.com/")
            && let Err(e) = souffle_lib::commands::open_release_page(url.to_string())
            && let Some(window) = weak.upgrade()
        {
            window.set_update_error_message(UserAction::OpenWebPage.failed(e));
        }
    });
}

/// The release the update surfaces are about: the row's, or the one the
/// Update Available dialog was opened for when Settings never checked.
fn update_row_version(window: &MainWindow) -> String {
    update_ui::current_update_row()
        .version()
        .map(str::to_owned)
        .unwrap_or_else(|| window.get_update_latest_version().to_string())
}

/// Settings > "Mises à jour" check. The download state is read too, so a
/// download the dialog already started or finished is not forgotten.
fn start_update_check(window: &MainWindow) {
    update_ui::set_update_row(window, update_ui::UpdateRow::Checking);
    let weak = window.as_weak();
    slint::spawn_local(async move {
        let result = souffle_lib::commands::check_for_updates().await;
        if let Some(window) = weak.upgrade() {
            settle_update_check(&window, result);
        }
    })
    .expect("slint event loop not running");
}

fn settle_update_check(
    window: &MainWindow,
    result: Result<souffle_lib::update_check::UpdateCheckResult, String>,
) {
    let row = match souffle_lib::commands::get_update_download_status() {
        Ok(download) => update_ui::update_row_from_check(result, &download),
        Err(error) => update_ui::UpdateRow::CheckFailed { error },
    };
    if let update_ui::UpdateRow::CheckFailed { error } = &row {
        tracing::error!("Update check failed: {}", log_safe(error));
    }
    update_ui::set_update_row(window, row);
}

/// How often the Settings row re-reads download progress.
const UPDATE_PROGRESS_POLL: Duration = Duration::from_millis(250);

/// Download and verify the update, for both the Update Available dialog and
/// the Settings row; both surfaces are projected from the result, so they
/// never disagree. `install_when_ready`: the row's one-click flow installs as
/// soon as an unblocked package is ready, the dialog keeps its own
/// "Install and restart" step.
fn start_update_download(
    window: &MainWindow,
    handle: AppHandle,
    settings_drafts: Rc<settings_drafts::SettingsDraftController>,
    install_when_ready: bool,
) {
    let version = update_row_version(window);
    window.set_update_phase(UpdatePhase::Downloading);
    window.set_update_error_message("".into());
    update_ui::set_update_row(
        window,
        update_ui::UpdateRow::Downloading {
            version: version.clone(),
            percent: None,
        },
    );

    // `download_update` reports progress only through the shared status;
    // poll it while the download runs. Moved into the task below, which
    // stops it once the download settles.
    let progress = slint::Timer::default();
    let weak = window.as_weak();
    progress.start(
        slint::TimerMode::Repeated,
        UPDATE_PROGRESS_POLL,
        move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let Ok(status) = souffle_lib::commands::get_update_download_status() else {
                return;
            };
            if let Some(row) =
                update_ui::update_row_with_progress(&update_ui::current_update_row(), &status)
            {
                update_ui::set_update_row(&window, row);
            }
        },
    );

    let weak = window.as_weak();
    slint::spawn_local(async move {
        // `download_update` awaits a `reqwest` fetch, which needs an
        // ambient Tokio reactor that `slint::spawn_local`'s own executor
        // doesn't provide - route it through the global Tokio runtime
        // (see `refresh_summary_providers`'s identical fix).
        let result = souffle_lib::async_runtime::spawn(souffle_lib::commands::download_update())
            .await
            .map_err(|e| format!("Join download_update task: {e}"))
            .and_then(|r| r);
        progress.stop();
        let Some(window) = weak.upgrade() else {
            return;
        };
        // `download_update` only returns once the pipeline has settled
        // (Ready, Failed, or Idle after a cancel), so its own phase is
        // the truth - not a guess derived from `error.is_none()`.
        match &result {
            Ok(status) => {
                window.set_update_phase(update_ui::update_phase_to_slint(status.phase));
                window.set_update_error_message(status.error.clone().unwrap_or_default().into());
            }
            Err(e) => {
                tracing::error!("Update download failed: {}", log_safe(e));
                window.set_update_phase(UpdatePhase::Failed);
                window.set_update_error_message(e.as_str().into());
            }
        }
        let blocked = update_ui::install_block_for_display(
            souffle_lib::commands::get_update_install_block(Arc::clone(&handle)),
        );
        update_ui::project_install_block(&window, blocked);
        let row = update_ui::update_row_from_download(
            version,
            result.as_ref().map_err(String::as_str),
            blocked,
        );
        let install = install_when_ready && update_ui::should_auto_install(&row);
        update_ui::set_update_row(&window, row);
        if install {
            request_update_install(&window, &handle, &settings_drafts);
        }
    })
    .expect("slint event loop not running");
}

/// "Install and restart", for both the dialog and the Settings row.
///
/// SOU-226 AC1: routed through the same flush barrier as native quit
/// (`SettingsDraftController::flush_before_exit`) instead of calling
/// `install_update` directly - a pending/retained Settings draft is written
/// (or its failure surfaced, reopening Settings) before the process exits as
/// part of the relaunch. The barrier hides the window, so a refused or
/// failed install shows it again: an error on a hidden window is the
/// "nothing happens" this flow must never do.
fn request_update_install(
    window: &MainWindow,
    handle: &AppHandle,
    settings_drafts: &Rc<settings_drafts::SettingsDraftController>,
) {
    // Refuse before the draft flush, window hide or Installing projection.
    let blocked = update_ui::install_block_for_display(
        souffle_lib::commands::get_update_install_block(handle.clone()),
    );
    if blocked.is_some() {
        update_ui::project_install_block(window, blocked);
        return;
    }
    let weak = window.as_weak();
    let handle = handle.clone();
    let install: Rc<dyn Fn()> = Rc::new(move || {
        let weak = weak.clone();
        let handle = handle.clone();
        let Some(window) = weak.upgrade() else {
            return;
        };
        let version = update_row_version(&window);
        update_ui::set_update_row(
            &window,
            update_ui::UpdateRow::Installing {
                version: version.clone(),
            },
        );
        slint::spawn_local(async move {
            // On success the process restarts itself and this never returns.
            let Err(error) = souffle_lib::commands::install_update(Arc::clone(&handle)).await
            else {
                return;
            };
            let Some(window) = weak.upgrade() else {
                return;
            };
            tracing::error!("Update not installed: {}", log_safe(&error));
            let _ = show_main_window(&window);
            window.set_update_error_message(error.as_str().into());
            let status = souffle_lib::commands::get_update_download_status();
            if let Ok(status) = &status {
                window.set_update_phase(update_ui::update_phase_to_slint(status.phase));
            }
            let blocked = update_ui::install_block_for_display(
                souffle_lib::commands::get_update_install_block(Arc::clone(&handle)),
            );
            update_ui::project_install_block(&window, blocked);
            // A refusal (still recording) leaves the package ready: the row
            // shows why. A failed swap marked the download failed: the row
            // shows the error and offers a retry.
            let row = update_ui::update_row_from_download(
                version,
                status.as_ref().map_err(String::as_str),
                blocked,
            );
            update_ui::set_update_row(&window, row);
        })
        .expect("slint event loop not running");
    });
    settings_drafts.flush_before_exit(install);
}

fn apply_startup_update_dialogs(
    window: &MainWindow,
    tauri_handle: AppHandle,
    onboarding_open: bool,
    settings: AppSettings,
    settings_io: Rc<settings_io::SettingsIoCoordinator>,
) {
    if onboarding_open {
        return;
    }

    let handle = tauri_handle;
    let weak = window.as_weak();
    let app_version = souffle_lib::commands::get_app_version();
    let current_version = app_version.version.clone();
    let setup_done = onboarding_flags::read_setup_flags().setup_done;

    if app_version.is_local_build {
        // No release notes to show for a local checkout build.
    } else if !setup_done || settings.last_seen_version.is_empty() {
        // First launch / unfinished setup: stamp silently so the changelog
        // never stacks on the wizard and doesn't pop right after it either.
        if settings.last_seen_version != current_version {
            let version = current_version.clone();
            settings_io.submit(
                souffle_lib::commands::SettingsSaveLane::General,
                move |settings| settings.last_seen_version = version,
                |_, outcome| log_settings_save_outcome("startup version stamp", outcome),
            );
        }
    } else if settings.last_seen_version != current_version {
        window.set_whats_new_version(current_version.clone().into());
        let blocks = markdown::render_blocks(&i18n::fill(
            messages().updated_to,
            &[("version", &current_version)],
        ));
        window.set_whats_new_content_blocks(std::rc::Rc::new(slint::VecModel::from(blocks)).into());
        window.set_whats_new_open(true);
    }

    if settings.auto_update_check_enabled && !window.get_whats_new_open() {
        slint::spawn_local(async move {
            let Ok(result) = souffle_lib::commands::check_for_updates().await else {
                return;
            };
            let Some(window) = weak.upgrade() else {
                return;
            };
            if result.update_available && result.check_error.is_none() {
                let latest_version = result.latest_version.unwrap_or_default();
                update_ui::announce_update(&window, latest_version.clone());
                window.set_update_latest_version(latest_version.into());
                let notes = result
                    .release_notes
                    .unwrap_or_else(|| messages().see_release_notes.to_string());
                let blocks = markdown::render_blocks(&notes);
                window.set_update_release_notes_blocks(
                    std::rc::Rc::new(slint::VecModel::from(blocks)).into(),
                );
                window.set_update_release_url(result.release_url.unwrap_or_default().into());
                window.set_update_phase(UpdatePhase::Idle);
                let state = Arc::clone(&handle);
                let blocked = update_ui::install_block_for_display(
                    souffle_lib::commands::get_update_install_block(state),
                );
                update_ui::project_install_block(&window, blocked);
                window.set_update_available_open(true);
            }
        })
        .expect("slint event loop not running");
    }
}

fn settings_capture_action_allowed(state: &souffle_lib::state::AppState) -> bool {
    matches!(
        souffle_lib::commands::settings_capture_busy(state),
        Ok(false)
    )
}

/// Milestone 3 wires the real Timeline (this function); milestones 4-6 wire
/// dictate/meeting start and opening a meeting's detail. Until then those
/// two callbacks only log - no fabricated state change on click.
#[allow(clippy::too_many_arguments)]
fn wire_callbacks(
    window: &MainWindow,
    tauri_handle: AppHandle,
    permissions: Rc<permissions_ui::PermissionController>,
    settings_state: SettingsCache,
    settings_io: Rc<settings_io::SettingsIoCoordinator>,
    settings_drafts: Rc<settings_drafts::SettingsDraftController>,
    live_state: LiveTranscriptState,
    dictation_output: Arc<dyn DictationOutput>,
) {
    let lists_models = lists_ui::SettingsListModels::install(window);
    let app_branches = app_branch_ui::register(
        window,
        settings_io.clone(),
        settings_state.clone(),
        settings_drafts.clone(),
    );
    live_edit::wire_callbacks(window, tauri_handle.clone(), live_state.clone());

    // Shared with load_meeting_audio/stop_audio_player/open_meeting_detail
    // and the play-pause/seek callbacks below - one loaded player at a
    // time, for whichever meeting is currently open in MeetingDetail.
    let player: Rc<RefCell<Option<audio_player::AudioPlayer>>> = Rc::new(RefCell::new(None));
    let progress_timer: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));
    MEETING_AUDIO_PARKING.with(|slot| {
        *slot.borrow_mut() = Some(Rc::new(MeetingAudioParking {
            player: player.clone(),
            progress_timer: progress_timer.clone(),
            parked: RefCell::new(None),
        }));
    });
    // Same sharing pattern, for the transcript list (AC15).
    let transcript_state: Rc<RefCell<Option<TranscriptState>>> = Rc::new(RefCell::new(None));
    let weak = window.as_weak();
    let transcript_state_for_search = transcript_state.clone();
    window.on_transcript_search_changed(move |query| {
        if let Some(window) = weak.upgrade() {
            filter_transcript(&window, &transcript_state_for_search, &query);
        }
    });
    detail_edit::wire_callbacks(window, tauri_handle.clone(), transcript_state.clone());
    let upcoming_cache = UPCOMING.with(|upcoming| Rc::clone(&upcoming.events));

    // SOU-258: a stop (PTT release, tray, shortcut) that lands while a start
    // is still in flight is replayed once the start settles, not dropped.
    let pending_stop = Arc::new(AtomicBool::new(false));

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let live_state_dict = live_state.clone();
    let pending_stop_dict = Arc::clone(&pending_stop);
    let dictation_hud: DictationHudSlot = Arc::new(Mutex::new(None));
    let dictation_hud_for_start = Arc::clone(&dictation_hud);
    let dictation_started = Rc::new(Cell::new(tauri_handle.system_sleep.mark()));
    let dictation_started_for_stop = Rc::clone(&dictation_started);
    // Escape landed while the dictation was starting: the stop replayed once
    // it has started discards it.
    let discard_start = Rc::new(Cell::new(false));
    let discard_start_for_stop = Rc::clone(&discard_start);
    let discard_start_for_cancel = Rc::clone(&discard_start);
    window.on_dictate_requested(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if window.get_recording_mode() != RecordingMode::Idle
            || file_transcription_ui::refuses_dictation(
                &window,
                &handle,
                say_dictation_failed_later(Arc::clone(&handle)),
            )
        {
            return;
        }
        let program = handle.dictation_owner.begin();
        dictation_started.set(handle.system_sleep.mark());
        discard_start.set(false);
        let style_app = match program.as_ref().and_then(|program| program.app()) {
            Some(app) => Some(app.as_str().to_owned()),
            None => souffle_lib::commands::frontmost_app_name().unwrap_or(None),
        };
        let program = program.map(|program| program.feed());
        show_recording_starting(
            &window,
            &live_state_dict,
            RecordingMode::Dictation,
            &pending_stop_dict,
            live_notes_autosave(handle.clone()),
        );
        souffle_lib::commands::announce_dictation_start(&handle);
        let weak = weak.clone();
        let prewarm_handle = Arc::clone(&handle);
        let handle = handle.clone();
        let live_state = live_state_dict.clone();
        let pending_stop = Arc::clone(&pending_stop_dict);
        let hud = Arc::clone(&dictation_hud_for_start);
        souffle_lib::async_runtime::spawn(async move {
            let result =
                start_dictation(handle.clone(), weak.clone(), live_state, hud, program).await;
            souffle_lib::commands::dictation_start_finished(&handle);
            if let Err(e) = weak.upgrade_in_event_loop(move |window| {
                match settle_recording_start(&window, result) {
                    Ok(()) => {
                        handle.dictation_owner.enter(Phase::Recording);
                        recording_started(&window, &handle, &pending_stop);
                    }
                    Err(e) => {
                        if let Some(program) = handle.dictation_owner.take() {
                            program.fail(dictation_failure(&handle, &e));
                        }
                        window.set_transcription_status_message(e.into());
                        next_dictation_ui::previous_ended(
                            &window,
                            &handle,
                            PreviousEnding::AlreadyExplained,
                            say_dictation_failed_later(Arc::clone(&handle)),
                        );
                    }
                }
            }) {
                tracing::warn!("upgrade_in_event_loop failed (dictate): {}", log_safe(e));
            }
        });
        // Beside the start, never before it: the microphone comes first.
        souffle_lib::async_runtime::spawn(souffle_lib::commands::prewarm_dictation_polish(
            prewarm_handle,
            style_app,
        ));
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let live_state_req = live_state.clone();
    let pending_stop_meeting = Arc::clone(&pending_stop);
    window.on_meeting_requested(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if window.get_recording_mode() != RecordingMode::Idle {
            // Someone who asks for a meeting no longer wants the dictation.
            next_dictation_ui::cancel(&handle);
            return;
        }
        if file_transcription_ui::refuses_meeting(&window, &handle) {
            return;
        }
        new_meeting::begin(&window, &live_state_req, &pending_stop_meeting, &handle);
        let weak = weak.clone();
        let handle = handle.clone();
        let live_state = live_state_req.clone();
        let pending_stop = Arc::clone(&pending_stop_meeting);
        souffle_lib::async_runtime::spawn(async move {
            let handle_for_accumulator = handle.clone();
            let result = start_meeting(handle, weak.clone(), live_state).await;
            if let Err(e) = weak.upgrade_in_event_loop(move |window| {
                new_meeting::settle(&window, &handle_for_accumulator, &pending_stop, result);
            }) {
                tracing::warn!("upgrade_in_event_loop failed (meeting): {}", log_safe(e));
            }
        });
    });

    let weak = window.as_weak();
    window.on_meeting_idle_keep_recording(move || {
        if let Some(window) = weak.upgrade() {
            meeting_idle_ui::keep_recording(&window);
        }
    });

    let weak = window.as_weak();
    window.on_wake_resume_notice_dismissed(move || {
        if let Some(window) = weak.upgrade() {
            wake_resume_ui::dismiss_notice(&window);
        }
    });

    let stop_in_flight = Arc::new(AtomicBool::new(false));
    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let stop_in_flight_for_request = Arc::clone(&stop_in_flight);
    let value_stop = live_state.clone();
    let pending_stop_for_request = Arc::clone(&pending_stop);
    let handle_for_stop_request = tauri_handle.clone();
    let dictation_hud_for_stop = Arc::clone(&dictation_hud);
    let paste_line = PasteLine::default();
    window.on_stop_requested(move || {
        // The session does not exist yet: stopping now would fail and
        // leave the start to complete into a recording nobody asked for.
        // Capture is already running (SOU-260), so it stops here, at the
        // user's stop; the session itself is stopped once the engine is
        // ready and has transcribed what was captured until now.
        if let Some(current) = weak.upgrade()
            && current.get_recording_starting()
        {
            souffle_lib::commands::halt_starting_capture(&handle_for_stop_request);
            pending_stop_for_request.store(true, Ordering::Release);
            current.set_recording_stop_pending(true);
            if current.get_recording_mode() == RecordingMode::Dictation {
                next_dictation_ui::cancel(&handle_for_stop_request);
                handle_for_stop_request.next_dictation.previous_is_ending();
                if !discard_start_for_stop.get() {
                    handle_for_stop_request
                        .dictation_owner
                        .enter(Phase::Finalizing);
                }
                // The HUD stops inviting the user to speak right away, and
                // stays up while the model finishes loading and what was
                // said is transcribed (SOU-326).
                let hud = Arc::clone(&dictation_hud_for_stop);
                souffle_lib::async_runtime::spawn(async move {
                    let slot = hud.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(hud) = slot.as_ref() {
                        hud.stop_requested();
                        hud.set(PillHoldKind::Finalizing);
                    }
                });
            }
            return;
        }
        let called_off = handle_for_stop_request
            .dictation_owner
            .current()
            .is_some_and(|program| program.is_called_off());
        if (discard_start_for_stop.take() || called_off)
            && let Some(current) = weak.upgrade()
            && current.get_recording_mode() == RecordingMode::Dictation
        {
            current.invoke_cancel_dictation_requested();
            return;
        }
        if stop_in_flight_for_request.swap(true, Ordering::AcqRel) {
            next_dictation_ui::cancel(&handle_for_stop_request);
            return;
        }
        let Some(current) = weak.upgrade() else {
            stop_in_flight_for_request.store(false, Ordering::Release);
            return;
        };
        let mode = current.get_recording_mode();
        let mut recipient = Recipient::FrontApp(None);
        if mode == RecordingMode::Dictation {
            handle.next_dictation.previous_is_ending();
            recipient = match handle.dictation_owner.take() {
                Some(program) => {
                    program.enter(Phase::Finalizing);
                    Recipient::Program(program)
                }
                None => Recipient::FrontApp(Some(paste_line.join())),
            };
        }
        let stopped_by_sleep = (mode == RecordingMode::Meeting)
            .then(|| wake_resume_ui::refuse(&handle))
            .flatten();
        let started = dictation_started_for_stop.get();
        let target = dictation_output.frontmost();
        let output = Arc::clone(&dictation_output);
        let weak = weak.clone();
        let handle = handle.clone();
        let stop_in_flight = Arc::clone(&stop_in_flight_for_request);
        let live_state_for_closure = value_stop.clone();
        let dictation_hud = Arc::clone(&dictation_hud_for_stop);
        souffle_lib::async_runtime::spawn(async move {
            let handle_for_refresh = handle.clone();
            if mode == RecordingMode::Meeting {
                let stopping = stop_meeting(handle.clone()).await;
                let stopped = match stopping.or_else(|error| stopped_by_sleep.ok_or(error)) {
                    Ok(meeting_id) => {
                        let finalized = wait_for_meeting_finalization(&handle, &meeting_id).await;
                        Ok((meeting_id, finalized))
                    }
                    Err(error) => Err(error),
                };
                // Send-safe on purpose: this closure cannot capture the
                // Rc<RefCell<AudioPlayer>> player state (Rc isn't Send, and
                // upgrade_in_event_loop requires it) - re-invoking the
                // already-registered timeline-item-opened callback (which
                // does capture it, as a plain same-thread closure) reuses
                // the real open-meeting path instead of duplicating it.
                if let Err(e) = weak.upgrade_in_event_loop(move |window| {
                    let value = live_state_for_closure.clone();
                    clear_live_transcript(&window, &value);
                    let ended = stopped.and_then(|(meeting_id, finalized)| {
                        // The notes can be edited until the view closes.
                        souffle_lib::commands::save_meeting_notes(
                            handle,
                            meeting_id.clone(),
                            Some(window.get_live_notes().to_string()),
                        )?;
                        finalized.map(|()| meeting_id)
                    });
                    match ended {
                        // A stopped meeting recording lands the user back on
                        // that meeting's detail, not the Timeline - they
                        // were just looking at it live.
                        Ok(meeting_id) => {
                            window.set_live_notes("".into());
                            set_recording_idle(&window);
                            window.invoke_timeline_item_opened(
                                TimelineKind::Meeting,
                                meeting_id.into(),
                            );
                        }
                        Err(e) => settle_failed_stop(&window, &handle_for_refresh, e),
                    }
                }) {
                    tracing::warn!(
                        "upgrade_in_event_loop failed (stop meeting): {}",
                        log_safe(e)
                    );
                }
            } else {
                // SOU-296: once the engine has stopped, the recording is
                // over. The polish that follows can take several seconds, so
                // the window leaves the recording view now instead of
                // looking frozen on a recording that already ended.
                // The HUD is another matter (SOU-326): it stays up, saying
                // "finalizing" under the last words, until the text is
                // pasted or the dictation fails, when `hud` is dropped.
                let hud = take_dictation_hud(&dictation_hud);
                let take = hud.as_ref().map(DictationHud::take_duration);
                if let Some(hud) = &hud {
                    hud.set(PillHoldKind::Finalizing);
                }
                let before_stop = handle.current_machine_state();
                let stopped = stop_dictation(handle.clone()).await;
                let drain_failed = stopped == Ok(DictationDrain::Failed);
                let stopped = stopped.map(|_| ());
                let raw_text = match stopped {
                    Ok(()) => read_live_dictation_text(weak.clone()).await,
                    Err(_) => String::new(),
                };
                let intent = sleep_dictation_ui::end_intent(&handle, started);
                let interrupted = intent == DictationEndIntent::Interrupted;
                if interrupted {
                    sleep_dictation_ui::keep_in_history(&handle, &raw_text);
                }
                let microphone_silent = !interrupted
                    && before_stop.is_ok_and(|machine| {
                        microphone_never_answered(
                            &machine,
                            &raw_text,
                            souffle_lib::commands::get_mic_stall_notice().as_ref(),
                        )
                    });
                let too_short = stopped.is_ok()
                    && take.is_some_and(|take| dictation_too_short(take, &raw_text));
                let finalizing = !interrupted
                    && stopped.is_ok()
                    && !raw_text.trim().is_empty()
                    && souffle_lib::commands::get_stored_settings(Arc::clone(&handle)).is_ok_and(
                        |settings| {
                            souffle_lib::summary::dictation_polish_applies(
                                &settings,
                                recipient.style_app(&target),
                            )
                        },
                    );
                if finalizing {
                    DICTATIONS_FINALIZING.fetch_add(1, Ordering::AcqRel);
                }
                let stop_failed = stopped.is_err();
                let live_state = live_state_for_closure.clone();
                let refresh_handle = handle_for_refresh.clone();
                if let Err(e) = weak.upgrade_in_event_loop(move |window| {
                    // The next dictation may start and stop while this one is
                    // still being polished; its stop must not be swallowed.
                    stop_in_flight.store(false, Ordering::Release);
                    settle_ended_dictation(
                        &window,
                        &refresh_handle,
                        &live_state,
                        intent,
                        stopped,
                        microphone_silent,
                        say_dictation_failed_later(Arc::clone(&refresh_handle)),
                    );
                    sync_dictation_finalizing(&window);
                    refresh_timeline(&window, &refresh_handle);
                }) {
                    tracing::warn!(
                        "upgrade_in_event_loop failed (stop dictation): {}",
                        log_safe(e)
                    );
                }
                if microphone_silent {
                    recipient.failed(DictationFailure::MicrophoneUnavailable);
                    say_dictation_failed(&handle, DictationFailure::MicrophoneUnavailable);
                    return;
                }
                // A program could not tell a truncated text from a whole one. The
                // words heard still go to the history below.
                if drain_failed {
                    recipient.failed(DictationFailure::Unknown);
                }
                if interrupted {
                    recipient.interrupted();
                    return;
                }
                if stop_failed {
                    recipient.failed(DictationFailure::Unknown);
                    return;
                }
                // Before the nudge below, which nobody has to wait for.
                if raw_text.trim().is_empty() {
                    recipient.nothing_heard();
                }
                if too_short && let Some(hud) = &hud {
                    hud.set(PillHoldKind::TooShort);
                    tokio::time::sleep(DICTATION_TOO_SHORT_NUDGE).await;
                }
                let notify_handle = Arc::clone(&handle);
                let result = finalize_dictation(
                    handle,
                    raw_text.clone(),
                    target.clone(),
                    hud.as_ref(),
                    recipient,
                    started,
                    &*output,
                )
                .await;
                // The pill hides now, unless it has to say that the rewrite
                // did not land.
                let notice = hud.filter(|_| {
                    matches!(
                        &result,
                        Ok(DictationDelivery::Inserted(outcome) | DictationDelivery::HandedOver(outcome))
                            if outcome.kept_original_after_attempt()
                    )
                });
                if let Some(hud) = &notice {
                    hud.set(PillHoldKind::OriginalKept);
                }
                if let Ok(DictationDelivery::Inserted(outcome)) = &result {
                    style_offer_ui::schedule(
                        weak.clone(),
                        Arc::clone(&notify_handle),
                        target.name,
                        *outcome,
                    );
                }
                // A shortcut dictation runs from another app, where the
                // banner below goes unseen (SOU-053). The notification only
                // informs: its action buttons are unreliable on macOS.
                if let Err(DictationFinalizeError {
                    paste_error: Some(error),
                    ..
                }) = &result
                    && let Err(e) = souffle_lib::commands::notify_paste_failed(
                        notify_handle,
                        error.clone(),
                        true,
                    )
                {
                    tracing::warn!("Paste failure notification failed: {}", log_safe(e));
                }
                if finalizing {
                    DICTATIONS_FINALIZING.fetch_sub(1, Ordering::AcqRel);
                }
                if let Err(e) = weak.upgrade_in_event_loop(move |window| {
                    sync_dictation_finalizing(&window);
                    let undelivered = match result {
                        Ok(
                            DictationDelivery::NothingDictated
                            | DictationDelivery::Inserted(_)
                            | DictationDelivery::HandedOver(_),
                        ) => false,
                        Ok(DictationDelivery::Withheld) => true,
                        Err(e) => {
                            tracing::error!(
                                "Failed to finalize dictation: {}",
                                log_safe(&e.status)
                            );
                            window.set_transcription_status_message(e.status.into());
                            true
                        }
                    };
                    if undelivered {
                        let recovery =
                            merge_recovery_text(&window.get_dictation_recovery_text(), &raw_text);
                        window.set_dictation_recovery_text(recovery.into());
                    }
                    refresh_timeline(&window, &handle_for_refresh);
                }) {
                    tracing::warn!(
                        "upgrade_in_event_loop failed (finalize dictation): {}",
                        log_safe(e)
                    );
                }
                if let Some(hud) = notice {
                    tokio::time::sleep(DICTATION_ORIGINAL_KEPT_NOTICE).await;
                    drop(hud);
                }
                return;
            }
            stop_in_flight.store(false, Ordering::Release);
        });
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let stop_in_flight_for_cancel = Arc::clone(&stop_in_flight);
    let value_cancel = live_state.clone();
    let dictation_hud_for_cancel = Arc::clone(&dictation_hud);
    window.on_cancel_dictation_requested(move || {
        if let Some(program) = handle.dictation_owner.current() {
            program.hush();
        }
        if let Some(current) = weak.upgrade()
            && current.get_recording_starting()
            && current.get_recording_mode() == RecordingMode::Dictation
        {
            discard_start_for_cancel.set(true);
            current.invoke_stop_requested();
            return;
        }
        if stop_in_flight_for_cancel.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(current) = weak.upgrade() else {
            stop_in_flight_for_cancel.store(false, Ordering::Release);
            return;
        };
        if current.get_recording_mode() != RecordingMode::Dictation {
            stop_in_flight_for_cancel.store(false, Ordering::Release);
            return;
        }
        handle.next_dictation.previous_is_ending();
        let program = handle.dictation_owner.take();
        let weak = weak.clone();
        let handle = handle.clone();
        let stop_in_flight = Arc::clone(&stop_in_flight_for_cancel);
        let live_state_for_closure = value_cancel.clone();
        let dictation_hud = Arc::clone(&dictation_hud_for_cancel);
        souffle_lib::async_runtime::spawn(async move {
            // A cancelled dictation pastes nothing: the HUD goes with the
            // recording.
            drop(take_dictation_hud(&dictation_hud));
            let result = stop_dictation(Arc::clone(&handle)).await.map(|_| ());
            if let Err(error) = weak.upgrade_in_event_loop(move |window| {
                stop_in_flight.store(false, Ordering::Release);
                let ending = match &result {
                    Ok(()) => PreviousEnding::Well,
                    Err(error) => failed_ending(&handle, error),
                };
                match dictation_transcript_disposition(DictationEndIntent::Cancel, result.is_ok()) {
                    DictationTranscriptDisposition::Clear => {
                        let value = live_state_for_closure.clone();
                        clear_live_transcript(&window, &value);
                    }
                    DictationTranscriptDisposition::RetainForRecovery => {}
                }
                set_recording_idle(&window);
                if let Some(program) = program {
                    program.refuse(ErrorCode::Cancelled);
                }
                match result {
                    Ok(()) => window.set_transcription_status_message("".into()),
                    Err(error) => {
                        tracing::error!("Failed to cancel dictation cleanly: {}", log_safe(&error));
                        window.set_transcription_status_message(error.into());
                    }
                }
                next_dictation_ui::previous_ended(
                    &window,
                    &handle,
                    ending,
                    say_dictation_failed_later(Arc::clone(&handle)),
                );
            }) {
                tracing::warn!(
                    "upgrade_in_event_loop failed (cancel dictation): {}",
                    log_safe(error)
                );
            }
        });
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    window.on_filter_changed(move |kind| {
        if let Some(window) = weak.upgrade() {
            window.set_kind_filter(kind);
            refresh_timeline(&window, &handle);
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    window.on_date_filter_changed(move || {
        if let Some(window) = weak.upgrade() {
            refresh_timeline(&window, &handle);
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    window.on_search_changed(move |_query| {
        if let Some(window) = weak.upgrade() {
            refresh_timeline(&window, &handle);
        }
    });

    // The window already moved to the page: only its rows are missing.
    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    window.on_timeline_page_changed(move |_page| {
        if let Some(window) = weak.upgrade() {
            refresh_timeline(&window, &handle);
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let player_for_open = player.clone();
    let progress_timer_for_open = progress_timer.clone();
    let transcript_state_for_open = transcript_state.clone();
    window.on_timeline_item_opened(move |kind, id| {
        if kind != TimelineKind::Meeting {
            return;
        }
        let Some(window) = weak.upgrade() else {
            return;
        };
        open_meeting_detail(
            &window,
            &handle,
            &id,
            &player_for_open,
            &progress_timer_for_open,
            &transcript_state_for_open,
            weak.clone(),
        );
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let player_for_back = player.clone();
    let progress_timer_for_back = progress_timer.clone();
    let transcript_state_for_back = transcript_state.clone();
    window.on_meeting_detail_back(move || {
        if let Some(window) = weak.upgrade() {
            let id = window.get_active_meeting_id().to_string();
            wake_resume_ui::detail_closed(&window, &handle, &id);
            window.set_active_meeting_id("".into());
            // Home, on screen from here, shows a failure.
            let _ = pending_notes::flush(&window);
            // Port of HomeView.svelte's `$effect` that refreshes whenever
            // `showMeetingDetail` goes false - stopping a meeting lands the
            // user on its detail view without a refresh (deliberately, see
            // that stop-meeting handler's comment), so the Timeline is
            // stale until whatever closes the detail view refreshes it.
            // Without this, a just-finished meeting doesn't appear until
            // the next unrelated refresh (filter change, search, restart).
            refresh_timeline(&window, &handle);
            unmount_transcript(&window, &transcript_state_for_back);
        }
        stop_audio_player(&player_for_back, &progress_timer_for_back);
    });

    wire_meeting_detail_delete(
        window,
        tauri_handle.clone(),
        player.clone(),
        progress_timer.clone(),
        transcript_state.clone(),
    );

    let weak = window.as_weak();
    window.on_meeting_detail_copy_summary(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let summary = window.get_meeting_detail_summary().to_string();
        window.set_meeting_detail_export_error(
            UserAction::Copy.outcome(souffle_lib::commands::copy_text(summary)),
        );
    });

    let weak_resume = window.as_weak();
    let handle_resume = tauri_handle.clone();
    let live_state_res = live_state.clone();
    let pending_stop_resume = Arc::clone(&pending_stop);
    window.on_meeting_detail_resume(move || {
        let Some(window) = weak_resume.upgrade() else {
            return;
        };
        if window.get_recording_mode() != RecordingMode::Idle {
            return;
        }
        window.set_meeting_detail_resume_error("".into());
        // The live notes start from the stored ones.
        if pending_notes::flush(&window).is_err() {
            return;
        }
        let id = window.get_active_meeting_id().to_string();
        let state = handle_resume.clone();
        wake_resume_ui::resume_requested(&window, &id);
        // The detail view may have stayed open past the resume window:
        // re-check against the stored end before resuming. A meeting the
        // sleep stopped is exempt (SOU-295).
        let meeting = match state.db.load_meeting(&id) {
            Ok(meeting) => meeting,
            // Its notes are unknown, and the recording would store a blank
            // field over them.
            Err(e) => {
                show_meeting_failure(&window, UserAction::OpenMeeting.failed(e));
                return;
            }
        };
        if !meeting_can_resume(
            meeting.ended_at,
            chrono::Utc::now(),
            stopped_by_sleep(&state, &id),
        ) {
            window.set_meeting_detail_can_resume(false);
            return;
        }
        // Same path as a new meeting (SOU-258): the recording view shows on
        // the click, and a failed resume returns to the detail with its
        // error.
        let resuming = resumed_meeting::begin(
            &window,
            &live_state_res,
            &pending_stop_resume,
            &state,
            &meeting,
        );
        let channel = live_segment_channel(weak_resume.clone(), live_state_res.clone());
        let weak = weak_resume.clone();
        let pending_stop = Arc::clone(&pending_stop_resume);
        souffle_lib::async_runtime::spawn(async move {
            // Like a new meeting, and like the Tauri resume: an unloaded
            // model (e.g. unloaded while the Mac slept) is loaded first.
            let result = match ensure_model_ready(&state).await {
                Ok(()) => {
                    souffle_lib::commands::resume_meeting_recording(state.clone(), id, channel)
                        .await
                }
                Err(e) => Err(e),
            };
            if let Err(e) = weak.upgrade_in_event_loop(move |window| {
                resumed_meeting::settle(&window, &state, &pending_stop, &resuming, result);
            }) {
                tracing::warn!(
                    "upgrade_in_event_loop failed (meeting resume): {}",
                    log_safe(e)
                );
            }
        });
    });

    let weak_sum = window.as_weak();
    let handle_sum = tauri_handle.clone();
    let summary_jobs = summary_jobs::SummaryJobs::shared();
    window.on_meeting_detail_summarize(move || {
        let Some(window) = weak_sum.upgrade() else {
            return;
        };
        if !window.global::<SummarizationUi>().get_enabled() {
            return;
        }
        let id = window.get_active_meeting_id().to_string();
        if id.is_empty() || !action_guards::meeting_released(&handle_sum, &id) {
            return;
        }
        let generation = summary_jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .begin(&id);
        let Some(generation) = generation else {
            summary_jobs::project(&window, &id);
            return;
        };
        summary_jobs::project(&window, &id);
        let selected_model = window
            .get_meeting_detail_summary_selected_model_id()
            .to_string();
        let state = handle_sum.clone();
        let jobs = summary_jobs.clone();
        let progress_jobs = jobs.clone();
        let progress_id = id.clone();
        let weak_progress = weak_sum.clone();
        let channel =
            ProgressChannel::new(move |progress: souffle_lib::summary::SummarizeProgress| {
                if !progress_jobs
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .progress(&progress_id, generation, progress)
                {
                    return;
                }
                let weak = weak_progress.clone();
                let id = progress_id.clone();
                let jobs = progress_jobs.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let current = jobs
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get(&id)
                        .is_some_and(|job| job.generation() == generation);
                    if current
                        && let Some(w) = weak.upgrade()
                        && w.get_active_meeting_id().as_str() == id
                    {
                        summary_jobs::project(&w, &id);
                    }
                });
            });
        let weak = weak_sum.clone();
        souffle_lib::async_runtime::spawn(async move {
            let result = souffle_lib::commands::summarize_meeting_typed(
                state.clone(),
                id.clone(),
                selected_model,
                None,
                channel,
            )
            .await;
            // Record terminal state even while another meeting is visible.
            if !jobs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .complete(&id, generation, result)
            {
                return;
            }
            let meeting = state.db.load_meeting(&id);
            let _ = slint::invoke_from_event_loop(move || {
                let current = jobs
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&id)
                    .is_some_and(|job| job.generation() == generation);
                if current
                    && let Some(w) = weak.upgrade()
                    && w.get_active_meeting_id().as_str() == id
                {
                    if let Ok(meeting) = meeting {
                        populate_meeting_detail(&w, &state, &meeting);
                    } else {
                        summary_jobs::project(&w, &id);
                    }
                }
            });
        });
    });

    // Whole-meeting export (SOU-195-slice): the native save panel needs the
    // main thread's run loop (`native::dialog::pick_save_path`'s own
    // precondition), so the whole command runs through `run_on_main_thread`
    // per its doc comment - same recipe `start_dictation`/`start_meeting`
    // already use for a main-thread-only command. Cancel is a no-op on the
    // Rust side already; nothing to distinguish here from a real save.
    let weak_export = window.as_weak();
    let handle_export = tauri_handle.clone();
    window.on_meeting_detail_export_requested(move |format| {
        let Some(window) = weak_export.upgrade() else {
            return;
        };
        let id = window.get_active_meeting_id().to_string();
        if !action_guards::meeting_released(&handle_export, &id) {
            return;
        }
        window.set_meeting_detail_export_error("".into());
        let handle = handle_export.clone();
        let weak_for_done = weak_export.clone();
        slint::spawn_local(async move {
            let result = run_on_main_thread(move || {
                souffle_lib::async_runtime::block_on(async move {
                    souffle_lib::commands::save_meeting_export(
                        handle,
                        id,
                        export_format_from_slint(format),
                    )
                    .await
                })
            })
            .await;
            if let (Some(window), Err(e)) = (weak_for_done.upgrade(), result) {
                tracing::error!("Meeting export failed: {}", log_safe(&e));
                window.set_meeting_detail_export_error(e.into());
            }
        })
        .expect("slint event loop not running");
    });

    let weak_export_audio = window.as_weak();
    let handle_export_audio = tauri_handle.clone();
    window.on_meeting_detail_export_audio_requested(move || {
        let Some(window) = weak_export_audio.upgrade() else {
            return;
        };
        let id = window.get_active_meeting_id().to_string();
        if !action_guards::meeting_released(&handle_export_audio, &id) {
            return;
        }
        window.set_meeting_detail_audio_export_error("".into());
        let handle = handle_export_audio.clone();
        let weak_for_done = weak_export_audio.clone();
        slint::spawn_local(async move {
            let result = run_on_main_thread(move || {
                souffle_lib::async_runtime::block_on(async move {
                    souffle_lib::commands::save_meeting_audio_export(handle, id).await
                })
            })
            .await;
            if let (Some(window), Err(e)) = (weak_for_done.upgrade(), result) {
                tracing::error!("Meeting audio export failed: {}", log_safe(&e));
                window.set_meeting_detail_audio_export_error(e.into());
            }
        })
        .expect("slint event loop not running");
    });

    // SOU-157: the meeting being recorded exports what it holds so far, its
    // notes saved first since the autosave only runs on a debounce.
    let weak_live_export = window.as_weak();
    let handle_live_export = tauri_handle.clone();
    window.on_live_export_requested(move |format| {
        let Some(window) = weak_live_export.upgrade() else {
            return;
        };
        let Ok(souffle_lib::state_machine::AppStateMachine::RecordingMeeting {
            meeting_id, ..
        }) = handle_live_export.current_machine_state()
        else {
            return;
        };
        window.set_live_export_error("".into());
        if let Err(e) = souffle_lib::commands::save_meeting_notes(
            Arc::clone(&handle_live_export),
            meeting_id.clone(),
            Some(window.get_live_notes().to_string()),
        ) {
            tracing::error!("Live meeting export failed: {}", log_safe(&e));
            window.set_live_export_error(e.into());
            return;
        }
        let handle = handle_live_export.clone();
        let weak_for_done = weak_live_export.clone();
        slint::spawn_local(async move {
            let result = run_on_main_thread(move || {
                souffle_lib::async_runtime::block_on(async move {
                    souffle_lib::commands::save_meeting_export(
                        handle,
                        meeting_id,
                        export_format_from_slint(format),
                    )
                    .await
                })
            })
            .await;
            if let (Some(window), Err(e)) = (weak_for_done.upgrade(), result) {
                tracing::error!("Live meeting export failed: {}", log_safe(&e));
                window.set_live_export_error(e.into());
            }
        })
        .expect("slint event loop not running");
    });

    let weak_copy = window.as_weak();
    let handle_copy = tauri_handle.clone();
    window.on_meeting_detail_copy_transcript_requested(move || {
        let Some(window) = weak_copy.upgrade() else {
            return;
        };
        let id = window.get_active_meeting_id().to_string();
        let copied =
            souffle_lib::commands::get_meeting(handle_copy.clone(), id).and_then(|meeting| {
                souffle_lib::commands::copy_text(souffle_lib::export::render_transcript_plain_text(
                    &meeting,
                ))
            });
        window.set_meeting_detail_export_error(UserAction::Copy.outcome(copied));
    });

    let weak = window.as_weak();
    let player_for_play = player.clone();
    let progress_timer_for_play = progress_timer.clone();
    window.on_meeting_detail_audio_play_pause_requested(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let guard = player_for_play.borrow();
        let Some(p) = guard.as_ref() else {
            return;
        };
        if p.is_playing() {
            p.pause();
            stop_audio_progress_timer(&progress_timer_for_play);
        } else {
            let started = p.play();
            if started.is_ok() {
                start_audio_progress_timer(
                    weak.clone(),
                    player_for_play.clone(),
                    &progress_timer_for_play,
                );
            }
            window
                .set_meeting_detail_audio_export_error(UserAction::PlayRecording.outcome(started));
        }
        project_audio_position(&window, p);
    });

    // SOU-284: no tick while paused, so a seek projects its own position.
    let weak = window.as_weak();
    let player_for_seek = player.clone();
    window.on_meeting_detail_audio_seek_requested(move |fraction| {
        if let Some(p) = player_for_seek.borrow().as_ref() {
            p.seek_to(fraction);
            if let Some(window) = weak.upgrade() {
                project_audio_position(&window, p);
            }
        }
    });

    let weak = window.as_weak();
    let player_for_paragraph = player.clone();
    let progress_timer_for_paragraph = progress_timer.clone();
    window.on_meeting_detail_transcript_paragraph_clicked(move |session_index, start_time| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        // SOU-251: a resumed meeting has one file per recording session;
        // the paragraph's session decides which one plays.
        let (loaded_session, was_playing) = match player_for_paragraph.borrow().as_ref() {
            Some(p) => (Some(p.session_index()), p.is_playing()),
            None => return,
        };
        let sessions =
            souffle_lib::commands::get_meeting_audio(window.get_active_meeting_id().to_string())
                .inspect_err(|e| tracing::error!("Failed to list meeting audio: {}", log_safe(e)))
                .unwrap_or_default();
        match audio_player::plan_paragraph_seek(
            &sessions,
            loaded_session,
            session_index,
            f64::from(start_time),
        ) {
            audio_player::ParagraphSeek::InLoaded { seconds } => {
                if let Some(p) = player_for_paragraph.borrow().as_ref() {
                    p.seek_to_seconds(seconds);
                    project_audio_position(&window, p);
                }
            }
            audio_player::ParagraphSeek::LoadSession {
                session_index,
                path,
                seconds,
            } => {
                stop_audio_player(&player_for_paragraph, &progress_timer_for_paragraph);
                load_session_audio(
                    &window,
                    session_index,
                    std::path::PathBuf::from(path),
                    SessionAudioStart {
                        seconds,
                        request: AudioRequest::Paragraph { play: was_playing },
                    },
                    &player_for_paragraph,
                    &progress_timer_for_paragraph,
                    weak.clone(),
                );
            }
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    window.on_meeting_detail_transcript_alias_save_requested(move |term, pronunciation| {
        let message = save_dictionary_alias(&handle, &term, &pronunciation);
        if let Some(window) = weak.upgrade() {
            window.set_meeting_detail_export_error(message);
        }
    });
    // SOU-256 AC5: the live meeting view's word click saves the same way.
    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    window.on_live_transcript_alias_save_requested(move |term, pronunciation| {
        let message = save_dictionary_alias(&handle, &term, &pronunciation);
        if let Some(window) = weak.upgrade() {
            window.set_live_export_error(message);
        }
    });

    let weak = window.as_weak();
    window.on_live_transcript_copy_selection_requested(
        move |start_block, start_word, start_character, end_block, end_word, end_character| {
            if let Some(window) = weak.upgrade() {
                window.set_live_export_error(copy_transcript_selection(
                    &window.get_live_transcript_blocks(),
                    SelectionPoint::from_ui(start_block, start_word, start_character),
                    SelectionPoint::from_ui(end_block, end_word, end_character),
                ));
            }
        },
    );
    let weak = window.as_weak();
    window.on_meeting_detail_transcript_copy_selection_requested(
        move |start_block, start_word, start_character, end_block, end_word, end_character| {
            if let Some(window) = weak.upgrade() {
                window.set_meeting_detail_export_error(copy_transcript_selection(
                    &window.get_meeting_detail_transcript_blocks(),
                    SelectionPoint::from_ui(start_block, start_word, start_character),
                    SelectionPoint::from_ui(end_block, end_word, end_character),
                ));
            }
        },
    );

    window_chrome::wire(window);
    file_transcription_ui::wire(window, &tauri_handle);
    participants_ui::wire(window, &tauri_handle);

    wire_meeting_detail_rename(window, tauri_handle.clone());

    pending_notes::wire(window, tauri_handle.clone());

    wire_timeline_item_removed(window, tauri_handle.clone());

    let weak = window.as_weak();
    window.on_timeline_item_copy_requested(move |text| {
        if let Err(e) = souffle_lib::commands::copy_text(text.to_string())
            && let Some(window) = weak.upgrade()
        {
            window.set_transcription_status_message(UserAction::CopyDictation.failed(e));
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let upcoming_for_start = upcoming_cache.clone();
    let live_state_cal = live_state.clone();
    let pending_stop_cal = Arc::clone(&pending_stop);
    window.on_calendar_event_start_requested(move |occurrence_id| {
        let event = upcoming_for_start
            .borrow()
            .iter()
            .find(|event| timeline::occurrence_key(event) == occurrence_id.as_str())
            .cloned();
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Some(event) = event else {
            tracing::error!("Calendar start: the event is no longer listed");
            window.set_meeting_status_message(messages().calendar_event_missing.into());
            return;
        };
        if window.get_recording_mode() != RecordingMode::Idle
            || file_transcription_ui::refuses_meeting(&window, &handle)
        {
            return;
        }
        new_meeting::begin(&window, &live_state_cal, &pending_stop_cal, &handle);
        let weak = weak.clone();
        let handle = handle.clone();
        let live_state = live_state_cal.clone();
        let pending_stop = Arc::clone(&pending_stop_cal);
        souffle_lib::async_runtime::spawn(async move {
            let handle_for_accumulator = handle.clone();
            let result = start_meeting_from_event(handle, weak.clone(), event, live_state).await;
            if let Err(e) = weak.upgrade_in_event_loop(move |window| {
                new_meeting::settle(&window, &handle_for_accumulator, &pending_stop, result);
            }) {
                tracing::warn!(
                    "upgrade_in_event_loop failed (calendar start): {}",
                    log_safe(e)
                );
            }
        });
    });

    {
        let weak = window.as_weak();
        let cache = upcoming_cache.clone();
        UPCOMING.with(|upcoming| {
            upcoming
                .timer
                .start(slint::TimerMode::Repeated, UPCOMING_REFRESH, move || {
                    if let Some(window) = weak.upgrade() {
                        timeline::refresh_upcoming_rows(
                            &window,
                            &cache.borrow(),
                            chrono::Utc::now(),
                        );
                    }
                });
        });
    }

    // SOU-188: Settings shell. `settings_state` caches the full `AppSettings`
    // struct while the sheet is open, since `save_settings` always writes
    // the whole object back (matching `saveSettings()` in
    // controller.svelte.ts) - every field-level callback below mutates this
    // cache and re-saves it, it never redeclares state on the Slint side.
    // `settings_drafts` itself is constructed by the caller and shared with
    // `wire_update_dialogs` (SOU-226) so the updater's "Install and restart"
    // flushes through the same controller instance as quit, rather than a
    // second one that could drift out of sync.
    let settings_drafts_for_quit = settings_drafts.clone();
    wire_quit(
        window,
        tauri_handle.clone(),
        settings_io.clone(),
        Rc::new(move || settings_drafts_for_quit.request_quit()),
    );
    // Not part of `AppSettings` (see `get_shortcuts`/`save_shortcuts`), so it
    // gets its own cache next to `settings_state` rather than folding into it.
    let shortcuts_state: Rc<RefCell<Option<ShortcutSettings>>> = Rc::new(RefCell::new(None));
    // The modifier text (e.g. "MetaLeft") of a bare modifier key press still
    // waiting to see whether it is released alone (-> commit) or followed by
    // a real key (-> that combo wins instead) - mirrors `modifierDownEvent`
    // in controller.svelte.ts's `handleKeyDown`/`handleKeyUp`.
    let pending_modifier: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    // Cached so the clamshell picker and microphone list callbacks don't
    // each re-query CoreAudio.
    let audio_devices_state: Rc<RefCell<Vec<AudioInputDevice>>> = Rc::new(RefCell::new(Vec::new()));
    let audio_device_load_state = Rc::new(AudioDeviceLoadState::default());
    // Cached so the model picker/download button don't each re-query Ollama.
    let summary_status_state: Rc<RefCell<Option<souffle_lib::summary::SummaryProvidersStatus>>> =
        Rc::new(RefCell::new(None));
    let summary_refresh_state = Rc::new(SummaryRefreshState::new(summary_status_state.clone()));
    let settings_values = settings_values::SettingsValueController::new(
        window,
        settings_state.clone(),
        settings_io.clone(),
        audio_devices_state.clone(),
        summary_status_state.clone(),
    );
    settings_values::wire(window, settings_values.clone());
    compression_ui::install_for_app(window, tauri_handle.clone());

    // Which summary template's name/prompt are shown in the edit fields -
    // mirrors `editingTemplateId` in controller.svelte.ts (local UI state,
    // not part of `AppSettings`).
    let summary_template_editing: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
    let summary_template_add_revision = Rc::new(Cell::new(0_u64));
    // Cached so a model switch resolves the clicked label without re-querying
    // the catalog (a pure static list, but avoids an extra command round trip
    // on every pick).
    let model_options_state: Rc<RefCell<Vec<model_ui::FlatModelOption>>> =
        Rc::new(RefCell::new(Vec::new()));
    let snippets_list_state: Rc<RefCell<Vec<souffle_lib::db::snippets::SnippetEntry>>> =
        Rc::new(RefCell::new(Vec::new()));
    // Which snippet is shown as an inline edit form - mirrors `editingId` in
    // SnippetsSettingsSection.svelte (local UI state, not persisted).
    let snippet_editing: Rc<RefCell<Option<i64>>> = Rc::new(RefCell::new(None));

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let settings_state_for_open = settings_state.clone();
    let shortcuts_state_for_open = shortcuts_state.clone();
    let audio_devices_state_for_open = audio_devices_state.clone();
    let audio_device_load_for_open = audio_device_load_state.clone();
    let summary_refresh_state_for_open = summary_refresh_state.clone();
    let summary_template_editing_for_open = summary_template_editing.clone();
    let model_options_state_for_open = model_options_state.clone();
    let snippets_list_state_for_open = snippets_list_state.clone();
    let snippet_editing_for_open = snippet_editing.clone();
    let settings_drafts_for_open = settings_drafts.clone();
    let settings_io_for_open = settings_io.clone();
    let settings_values_for_open = settings_values.clone();
    let permissions_for_open = permissions.clone();
    let lists_models_for_open = lists_models.clone();
    window.on_settings_requested(move || {
        settings_instrumentation::handler(settings_instrumentation::SettingsScenario::Open);
        let Some(window) = weak.upgrade() else {
            return;
        };
        reset_stale_save_error(&window);
        summary_refresh_state_for_open.begin_session();
        let token = settings_io_for_open.begin_open();
        if let Some(settings) = settings_state_for_open.known_snapshot() {
            summary_refresh_state_for_open.project_url_if_pristine(&window, &settings.ollama_url);
            ia_ui::project_explicit_engine(&window, settings.summary_provider);
            settings_ui::populate(&window, &settings);
            data_ui::populate(&window, &settings);
            settings_values_for_open.observe_loaded(&settings);
            prime_summary_template_editor(
                &window,
                &settings,
                &summary_template_editing_for_open,
                &settings_drafts_for_open,
            );
        }
        window.set_settings_open(true);
        window.set_settings_model_delete_error("".into());
        permissions_for_open.sync_activity();
        drop(window);

        let core_weak = weak.clone();
        let core_handle = handle.clone();
        let core_io = settings_io_for_open.clone();
        let core_state = settings_state_for_open.clone();
        let core_devices = audio_devices_state_for_open.clone();
        let core_device_load = audio_device_load_for_open.clone();
        let core_summary_refresh = summary_refresh_state_for_open.clone();
        let core_editing = summary_template_editing_for_open.clone();
        let core_models = model_options_state_for_open.clone();
        let core_drafts = settings_drafts_for_open.clone();
        let core_values = settings_values_for_open.clone();
        let finish_core_io = core_io.clone();
        let finish_core = Rc::new(move |settings: AppSettings| {
            if !finish_core_io.accepts_load(token) {
                return;
            }
            let Some(window) = core_weak.upgrade() else {
                return;
            };
            core_summary_refresh.project_url_if_pristine(&window, &settings.ollama_url);
            let current_editing_id = core_editing.borrow().clone();
            let editing_id = settings_drafts::summary_editing_id(&current_editing_id, &settings);
            *core_editing.borrow_mut() = editing_id;
            settings_ui::populate(&window, &settings);
            data_ui::populate(&window, &settings);
            core_values.observe_loaded(&settings);
            load_calendars_if_enabled(&window, &core_state, finish_core_io.clone());
            load_audio_devices(
                &window,
                &core_state,
                &core_devices,
                &core_device_load,
                finish_core_io.clone(),
            );
            refresh_summary_providers(
                core_weak.clone(),
                core_handle.clone(),
                core_state.clone(),
                core_summary_refresh.clone(),
                core_editing.clone(),
                core_drafts.clone(),
                finish_core_io.clone(),
            );
            load_transcription_model_state(
                &window,
                &core_handle,
                &core_state,
                &core_models,
                finish_core_io.clone(),
            );
        });
        core_io.load_effective_snapshot(token, move |settings| finish_core(settings));

        let stats_handle = handle.clone();
        spawn_settings_load_stage(
            weak.clone(),
            settings_io_for_open.clone(),
            token,
            "Settings data stats",
            souffle_lib::async_runtime::spawn_blocking(move || {
                souffle_lib::commands::get_data_stats(stats_handle)
            }),
            |window, stats| data_ui::populate_stats(window, &stats),
        );
        spawn_settings_load_stage(
            weak.clone(),
            settings_io_for_open.clone(),
            token,
            "Settings MCP setup",
            souffle_lib::async_runtime::spawn_blocking(souffle_lib::commands::get_mcp_setup_info),
            |window, info| data_ui::populate_mcp(window, &info),
        );
        spawn_settings_load_stage(
            weak.clone(),
            settings_io_for_open.clone(),
            token,
            "Settings platform capabilities",
            souffle_lib::async_runtime::spawn_blocking(|| {
                Ok::<_, String>((
                    souffle_lib::commands::is_laptop(),
                    souffle_lib::commands::get_system_audio_support(),
                ))
            }),
            |window, (is_laptop, system_audio_supported)| {
                settings_ui::populate_platform_capabilities(
                    window,
                    is_laptop,
                    system_audio_supported,
                );
            },
        );
        let shortcuts_handle = handle.clone();
        let shortcuts_state = shortcuts_state_for_open.clone();
        spawn_settings_load_stage(
            weak.clone(),
            settings_io_for_open.clone(),
            token,
            "Settings shortcuts",
            souffle_lib::async_runtime::spawn_blocking(move || {
                souffle_lib::commands::get_shortcuts(shortcuts_handle).map(|shortcuts| {
                    let natives = souffle_lib::commands::get_native_shortcuts();
                    let tap = souffle_lib::commands::get_modifier_tap_status()
                        .map(|status| status.installed);
                    (shortcuts, natives, tap)
                })
            }),
            move |window, (shortcuts, natives, tap)| {
                settings_ui::populate_shortcuts(window, &shortcuts, &natives, tap);
                *shortcuts_state.borrow_mut() = Some(shortcuts);
            },
        );
        let dictionary_handle = handle.clone();
        let dictionary_revision = lists_models_for_open.dictionary_revision();
        spawn_settings_load_stage(
            weak.clone(),
            settings_io_for_open.clone(),
            token,
            "Settings dictionary",
            souffle_lib::async_runtime::spawn_blocking(move || {
                let entries = souffle_lib::commands::list_dictionary(dictionary_handle.clone())?;
                let suggestions =
                    souffle_lib::commands::list_dictionary_suggestions(dictionary_handle)?;
                Ok((entries, suggestions))
            }),
            {
                let lists_models = lists_models_for_open.clone();
                move |_window, (entries, suggestions)| {
                    lists_models.populate_dictionary_snapshot(
                        dictionary_revision,
                        &entries,
                        &suggestions,
                    );
                }
            },
        );
        let snippets_handle = handle.clone();
        let snippets_state = snippets_list_state_for_open.clone();
        let snippet_editing = snippet_editing_for_open.clone();
        spawn_settings_load_stage(
            weak.clone(),
            settings_io_for_open.clone(),
            token,
            "Settings snippets",
            souffle_lib::async_runtime::spawn_blocking(move || {
                souffle_lib::commands::list_snippets(snippets_handle)
            }),
            {
                let lists_models = lists_models_for_open.clone();
                move |_window, entries| {
                    let editing = *snippet_editing.borrow();
                    lists_models.populate_snippets(&entries, editing);
                    *snippets_state.borrow_mut() = entries;
                }
            },
        );
    });

    let weak = window.as_weak();
    let settings_drafts_for_close = settings_drafts.clone();
    let upcoming_for_close = upcoming_cache.clone();
    let handle_for_close = tauri_handle.clone();
    let settings_io_for_close = settings_io.clone();
    let settings_state_for_close = settings_state.clone();
    let permissions_for_close = permissions.clone();
    window.on_settings_closed(move || {
        permissions_for_close.sync_activity();
        let close_token = settings_io_for_close.close();
        let weak = weak.clone();
        let upcoming = upcoming_for_close.clone();
        let handle = handle_for_close.clone();
        let io = settings_io_for_close.clone();
        let settings_state = settings_state_for_close.clone();
        let permissions = permissions_for_close.clone();
        settings_drafts_for_close.flush_explicit(move |result| {
            if !io.accepts_close(close_token) {
                return;
            }
            match result {
                settings_drafts::DraftFlushResult::RetainedAfterFailure => {
                    io.begin_open();
                    if let Some(window) = weak.upgrade() {
                        window.set_settings_open(true);
                    }
                    permissions.sync_activity();
                }
                settings_drafts::DraftFlushResult::NothingPending
                | settings_drafts::DraftFlushResult::Committed => {
                    if let Some(window) = weak.upgrade() {
                        window.set_settings_recording_field(ShortcutField::None);
                        window.set_settings_shortcut_error("".into());
                        window.set_settings_shortcut_notice(ShortcutNotice::None);
                        // A switch still being saved at the close told nothing.
                        if let Some(settings) = settings_state.known_snapshot() {
                            window.set_settings_calendar_enabled(
                                settings.calendar_integration_enabled,
                            );
                        }
                        refresh_upcoming(&window, &handle, upcoming);
                    }
                }
            }
        });
    });

    window.on_settings_instrument_input(settings_instrumentation::input);
    let weak = window.as_weak();
    window.on_settings_tab_changed(move || {
        settings_instrumentation::handler(settings_instrumentation::SettingsScenario::Tab);
        settings_instrumentation::snapshot_without_persistence(
            settings_instrumentation::SettingsScenario::Tab,
        );
        if let Some(window) = weak.upgrade() {
            window.window().request_redraw();
        }
    });

    fn save_settings_field(
        io: &Rc<settings_io::SettingsIoCoordinator>,
        lane: souffle_lib::commands::SettingsSaveLane,
        mutate: impl FnOnce(&mut AppSettings) + Send + 'static,
    ) {
        save_settings_field_then(io, lane, mutate, |_, _| {});
    }

    fn save_settings_field_then(
        io: &Rc<settings_io::SettingsIoCoordinator>,
        lane: souffle_lib::commands::SettingsSaveLane,
        mutate: impl FnOnce(&mut AppSettings) + Send + 'static,
        completion: impl FnOnce(settings_io::SettingsResponseOrder, &SettingsSaveOutcome) + 'static,
    ) {
        io.submit(lane, mutate, move |order, outcome| {
            log_settings_save_outcome("settings", outcome);
            completion(order, outcome);
        });
    }

    // Builds a candidate with `value` under `field` ("toggle" or "ptt"),
    // saves the whole thing (this also re-registers the global shortcut and
    // syncs the native modifier tap), then commits the cache/projection only
    // on success. The recording UI state is cleared regardless of outcome.
    // True when the binding was saved.
    fn apply_shortcut(
        handle: &AppHandle,
        shortcuts_state: &Rc<RefCell<Option<ShortcutSettings>>>,
        window: &MainWindow,
        field: ShortcutField,
        value: String,
    ) -> bool {
        if !settings_capture_action_allowed(handle) {
            return false;
        }
        let state = Arc::clone(handle);
        match persist_shortcut_candidate(shortcuts_state, field, value, move |candidate| {
            souffle_lib::commands::save_shortcuts(state, candidate)
        }) {
            Ok(Some(shortcuts)) => {
                window.set_settings_recording_field(ShortcutField::None);
                window.set_settings_shortcut_error("".into());
                window.set_settings_shortcut_notice(ShortcutNotice::None);
                let natives = souffle_lib::commands::get_native_shortcuts();
                let tap_installed =
                    souffle_lib::commands::get_modifier_tap_status().map(|s| s.installed);
                settings_ui::populate_shortcuts(window, &shortcuts, &natives, tap_installed);
                true
            }
            Ok(None) => false,
            Err(e) => {
                tracing::error!("Failed to save a shortcut: {}", log_safe(&e));
                window.set_settings_shortcut_error_kind(settings_ui::capture_error_to_slint(&e));
                window.set_settings_shortcut_error(e.to_string().into());
                false
            }
        }
    }

    let weak = window.as_weak();
    let settings_io_for_autostart = settings_io.clone();
    window.on_settings_autostart_changed(move |enabled| {
        save_settings_field(
            &settings_io_for_autostart,
            souffle_lib::commands::SettingsSaveLane::Autostart,
            move |settings| settings.autostart_enabled = enabled,
        );
        if let Some(window) = weak.upgrade() {
            window.set_settings_autostart_enabled(enabled);
        }
    });

    dictation_client_ui::wire_switch(window, &tauri_handle, &settings_io);

    let weak = window.as_weak();
    let settings_io_for_logging = settings_io.clone();
    window.on_settings_detailed_logging_changed(move |enabled| {
        save_settings_field(
            &settings_io_for_logging,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.detailed_logging = enabled,
        );
        if let Some(window) = weak.upgrade() {
            window.set_settings_detailed_logging(enabled);
        }
    });

    let weak = window.as_weak();
    let settings_io_for_auto_paste = settings_io.clone();
    window.on_settings_auto_paste_changed(move |enabled| {
        save_settings_field(
            &settings_io_for_auto_paste,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.auto_paste = enabled,
        );
        if let Some(window) = weak.upgrade() {
            window.set_settings_auto_paste(enabled);
        }
    });

    let weak = window.as_weak();
    let settings_io_for_pill_hidden = settings_io.clone();
    window.on_settings_pill_hidden_changed(move |hidden| {
        save_settings_field(
            &settings_io_for_pill_hidden,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.pill_hidden = hidden,
        );
        if let Some(window) = weak.upgrade() {
            window.set_settings_pill_hidden(hidden);
        }
    });

    let weak = window.as_weak();
    let settings_io_for_pill_echo = settings_io.clone();
    window.on_settings_pill_echo_changed(move |echo| {
        save_settings_field(
            &settings_io_for_pill_echo,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.pill_echo = echo,
        );
        if let Some(window) = weak.upgrade() {
            window.set_settings_pill_echo(echo);
        }
    });

    let weak = window.as_weak();
    let settings_io_for_feedback_enabled = settings_io.clone();
    window.on_settings_feedback_sounds_enabled_changed(move |enabled| {
        save_settings_field(
            &settings_io_for_feedback_enabled,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.feedback_sounds_enabled = enabled,
        );
        if let Some(window) = weak.upgrade() {
            window.set_settings_feedback_sounds_enabled(enabled);
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let settings_io_for_calendar_enabled = settings_io.clone();
    let settings_state_for_calendar_enabled = settings_state.clone();
    let upcoming_for_enable = upcoming_cache.clone();
    window.on_settings_calendar_enabled_changed(move |enabled| {
        if !enabled {
            let weak = weak.clone();
            let handle = handle.clone();
            let upcoming = upcoming_for_enable.clone();
            save_settings_field_then(
                &settings_io_for_calendar_enabled,
                souffle_lib::commands::SettingsSaveLane::General,
                |settings| settings.calendar_integration_enabled = false,
                move |order, outcome| {
                    if !order.publishes_to_open_window() {
                        return;
                    }
                    if let SettingsSaveOutcome::Observed { settings, .. } = outcome
                        && let Some(window) = weak.upgrade()
                    {
                        let enabled = settings.calendar_integration_enabled;
                        window.set_settings_calendar_enabled(enabled);
                        if !enabled {
                            settings_ui::populate_calendars(
                                &window,
                                &[],
                                &[],
                                souffle_lib::calendar::authorization_state(),
                            );
                            refresh_upcoming(&window, &handle, upcoming);
                        }
                    }
                },
            );
            return;
        }
        let handle = handle.clone();
        let settings_io = settings_io_for_calendar_enabled.clone();
        let settings_state = settings_state_for_calendar_enabled.clone();
        let upcoming_for_enable = upcoming_for_enable.clone();
        let weak = weak.clone();
        // Not `souffle_lib::async_runtime::spawn`: this closes over an
        // `Rc<RefCell<..>>`, which is not `Send`. `request_permission`
        // blocks on the native TCC prompt internally (off its own thread via
        // `spawn_blocking`), so awaiting it on Slint's single-threaded local
        // executor is exactly what it's for.
        slint::spawn_local(async move {
            let permission =
                souffle_lib::commands::request_permission(DomainPermissionKind::Calendar)
                    .await
                    .unwrap_or(PermState::Denied);
            let Some(window) = weak.upgrade() else {
                return;
            };
            if permission != PermState::Granted {
                window.set_settings_calendar_enabled(false);
                settings_ui::populate_calendars(&window, &[], &[], permission);
                return;
            }
            let weak = window.as_weak();
            let publication_io = settings_io.clone();
            save_settings_field_then(
                &settings_io,
                souffle_lib::commands::SettingsSaveLane::General,
                |settings| settings.calendar_integration_enabled = true,
                move |order, outcome| {
                    if !order.publishes_to_open_window() {
                        return;
                    }
                    let SettingsSaveOutcome::Observed { settings, .. } = outcome else {
                        return;
                    };
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    let enabled = settings.calendar_integration_enabled;
                    window.set_settings_calendar_enabled(enabled);
                    if !enabled {
                        settings_ui::populate_calendars(
                            &window,
                            &[],
                            &[],
                            souffle_lib::calendar::authorization_state(),
                        );
                        refresh_upcoming(&window, &handle, upcoming_for_enable);
                        return;
                    }
                    load_calendars_if_enabled(&window, &settings_state, publication_io);
                    refresh_upcoming(&window, &handle, upcoming_for_enable);
                },
            );
        })
        .expect("slint event loop not running");
    });

    let weak = window.as_weak();
    let settings_io_for_calendar_toggle = settings_io.clone();
    let settings_state_for_calendar_toggle = settings_state.clone();
    window.on_settings_calendar_toggled(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let model = window.get_settings_calendars();
        let all_ids: Vec<String> = (0..model.row_count())
            .filter_map(|i| model.row_data(i))
            .map(|row| row.id.to_string())
            .collect();
        let id_string = id.to_string();
        let weak = weak.clone();
        let settings_state = settings_state_for_calendar_toggle.clone();
        let publication_io = settings_io_for_calendar_toggle.clone();
        save_settings_field_then(
            &settings_io_for_calendar_toggle,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| {
                let effective = if settings.calendar_selected_ids.is_empty() {
                    all_ids.clone()
                } else {
                    settings.calendar_selected_ids.clone()
                };
                let mut next = effective.clone();
                if let Some(pos) = next.iter().position(|existing| existing == &id_string) {
                    next.remove(pos);
                } else {
                    next.push(id_string.clone());
                }
                if next.is_empty() {
                    // Mirrors `toggleCalendarSelected()`: the last checked
                    // calendar cannot be unchecked.
                    return;
                }
                settings.calendar_selected_ids = if next.len() == all_ids.len() {
                    Vec::new()
                } else {
                    next
                };
            },
            move |order, outcome| {
                if !order.publishes_to_open_window() {
                    return;
                }
                let SettingsSaveOutcome::Observed { .. } = outcome else {
                    return;
                };
                let Some(window) = weak.upgrade() else {
                    return;
                };
                load_calendars_if_enabled(&window, &settings_state, publication_io);
            },
        );
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let settings_io_for_only_with_others = settings_io.clone();
    let upcoming_for_only_with_others = upcoming_cache.clone();
    window.on_settings_calendar_only_with_others_changed(move |enabled| {
        let weak = weak.clone();
        let handle = handle.clone();
        let upcoming = upcoming_for_only_with_others.clone();
        save_settings_field_then(
            &settings_io_for_only_with_others,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.calendar_only_with_others = enabled,
            move |order, outcome| {
                if !order.publishes_to_open_window() {
                    return;
                }
                if let SettingsSaveOutcome::Observed { settings, .. } = outcome
                    && let Some(window) = weak.upgrade()
                {
                    window
                        .set_settings_calendar_only_with_others(settings.calendar_only_with_others);
                    refresh_upcoming(&window, &handle, upcoming);
                }
            },
        );
    });

    window.on_settings_calendar_open_system_settings_requested(move || {
        souffle_lib::commands::open_calendar_settings();
    });

    let weak = window.as_weak();
    let settings_state_for_devices_changed = settings_state.clone();
    let audio_devices_state_for_devices_changed = audio_devices_state.clone();
    let audio_device_load_for_devices_changed = audio_device_load_state.clone();
    let settings_io_for_devices_changed = settings_io.clone();
    INPUT_DEVICES_CHANGED.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            reload_input_devices(
                weak.clone(),
                settings_state_for_devices_changed.clone(),
                audio_devices_state_for_devices_changed.clone(),
                audio_device_load_for_devices_changed.clone(),
                settings_io_for_devices_changed.clone(),
            );
        }));
    });

    let weak = window.as_weak();
    let settings_io_for_system_audio = settings_io.clone();
    window.on_settings_capture_system_audio_changed(move |enabled| {
        save_settings_field(
            &settings_io_for_system_audio,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.capture_system_audio = enabled,
        );
        if let Some(window) = weak.upgrade() {
            window.set_settings_capture_system_audio(enabled);
        }
    });

    let weak = window.as_weak();
    let settings_io_for_autostop_enabled = settings_io.clone();
    window.on_settings_meeting_autostop_enabled_changed(move |enabled| {
        save_settings_field(
            &settings_io_for_autostop_enabled,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.meeting_autostop_enabled = enabled,
        );
        if let Some(window) = weak.upgrade() {
            window.set_settings_meeting_autostop_enabled(enabled);
        }
    });

    let weak = window.as_weak();
    let settings_io_for_filler = settings_io.clone();
    window.on_settings_filler_removal_changed(move |enabled| {
        save_settings_field(
            &settings_io_for_filler,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.filler_removal = enabled,
        );
        if let Some(window) = weak.upgrade() {
            window.set_settings_filler_removal(enabled);
        }
    });

    let weak = window.as_weak();
    let settings_io_for_dictionary = settings_io.clone();
    window.on_settings_dictionary_correction_changed(move |enabled| {
        save_settings_field(
            &settings_io_for_dictionary,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.dictionary_correction = enabled,
        );
        if let Some(window) = weak.upgrade() {
            window.set_settings_dictionary_correction(enabled);
        }
    });

    media_pause_ui::install(window, &settings_io);

    let weak = window.as_weak();
    let settings_state_for_move = settings_state.clone();
    let audio_devices_state_for_move = audio_devices_state.clone();
    let audio_device_load_for_move = audio_device_load_state.clone();
    let settings_io_for_move = settings_io.clone();
    window.on_settings_move_device_requested(move |uid, direction| {
        let devices = audio_devices_state_for_move.borrow().clone();
        let uid = uid.to_string();
        let weak = weak.clone();
        let state = settings_state_for_move.clone();
        let device_state = audio_devices_state_for_move.clone();
        let load_state = audio_device_load_for_move.clone();
        let publication_io = settings_io_for_move.clone();
        save_settings_field_then(
            &settings_io_for_move,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| {
                let list =
                    microphone_list::build_microphone_list(&devices, &settings.input_priority);
                if let Some(next) = microphone_list::reorder_microphone_list(&list, &uid, direction)
                {
                    settings.input_priority.priorities = next;
                }
            },
            move |order, _outcome| {
                if !order.publishes_to_open_window() {
                    return;
                }
                if let Some(window) = weak.upgrade() {
                    load_audio_devices(&window, &state, &device_state, &load_state, publication_io);
                }
            },
        );
    });

    let weak = window.as_weak();
    let settings_state_for_remove = settings_state.clone();
    let audio_devices_state_for_remove = audio_devices_state.clone();
    let audio_device_load_for_remove = audio_device_load_state.clone();
    let settings_io_for_remove = settings_io.clone();
    window.on_settings_remove_device_requested(move |uid| {
        let uid = uid.to_string();
        let weak = weak.clone();
        let state = settings_state_for_remove.clone();
        let devices = audio_devices_state_for_remove.clone();
        let load_state = audio_device_load_for_remove.clone();
        let publication_io = settings_io_for_remove.clone();
        save_settings_field_then(
            &settings_io_for_remove,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| {
                settings.input_priority =
                    microphone_list::remove_known_device(&settings.input_priority, &uid);
                if settings.clamshell_audio_device.as_deref() == Some(uid.as_str()) {
                    settings.clamshell_audio_device = None;
                }
            },
            move |order, _outcome| {
                if !order.publishes_to_open_window() {
                    return;
                }
                if let Some(window) = weak.upgrade() {
                    load_audio_devices(&window, &state, &devices, &load_state, publication_io);
                }
            },
        );
    });

    let weak = window.as_weak();
    let audio_device_load_for_reset_rate = audio_device_load_state;
    let handle_for_reset_rate = tauri_handle.clone();
    window.on_settings_reset_sample_rate_requested(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !settings_capture_action_allowed(&handle_for_reset_rate) {
            return;
        }
        // The write goes to the microphone whose rate the alert shows.
        let Some(uid) = audio_device_load_for_reset_rate.rate_device() else {
            return;
        };
        window.set_settings_resetting_sample_rate(true);
        window.set_settings_sample_rate_error("".into());
        let weak = weak.clone();
        let load_state = audio_device_load_for_reset_rate.clone();
        let state = handle_for_reset_rate.clone();
        slint::spawn_local(async move {
            let result = souffle_lib::commands::reset_input_sample_rate(state, uid.clone()).await;
            let Some(window) = weak.upgrade() else {
                return;
            };
            window.set_settings_resetting_sample_rate(false);
            match result {
                Ok(hz) => {
                    if load_state.accepts_rate_reset(&uid) {
                        project_sample_rate(&window, Some(hz));
                    }
                }
                Err(e) => {
                    window.set_settings_sample_rate_error(UserAction::ResetSampleRate.failed(e));
                }
            }
        })
        .expect("slint event loop not running");
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    window.on_settings_data_export_requested(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        window.set_settings_data_exporting(true);
        window.set_settings_data_export_status("".into());
        window.set_settings_data_export_status_is_error(false);
        let weak = weak.clone();
        let state = Arc::clone(&handle);
        let picker = souffle_lib::async_runtime::spawn_blocking(choose_archive_export_folder);
        slint::spawn_local(async move {
            let selection = picker
                .await
                .map_err(|error| {
                    i18n::fill(messages().folder_picker_interrupted, &[("error", &error)])
                })
                .and_then(|result| result);
            let Some(window) = weak.upgrade() else {
                return;
            };
            let directory = match selection {
                Ok(Some(directory)) => directory,
                Ok(None) => {
                    window.set_settings_data_exporting(false);
                    return;
                }
                Err(error) => {
                    tracing::error!("Archive export folder not chosen: {}", log_safe(&error));
                    window.set_settings_data_exporting(false);
                    window.set_settings_data_export_status(error.into());
                    window.set_settings_data_export_status_is_error(true);
                    return;
                }
            };

            match souffle_lib::commands::export_archive(state, directory.clone()) {
                Ok(()) => {
                    window.set_settings_data_export_status(directory.clone().into());
                    monitor_archive_export(weak, directory);
                }
                Err(error) => {
                    tracing::error!("Archive export did not start: {}", log_safe(&error));
                    window.set_settings_data_exporting(false);
                    window.set_settings_data_export_status(error.into());
                    window.set_settings_data_export_status_is_error(true);
                }
            }
        })
        .expect("slint event loop not running");
    });

    let weak = window.as_weak();
    window.on_settings_data_reveal_requested(move || {
        let revealed = souffle_lib::commands::reveal_data_dir();
        if let Some(window) = weak.upgrade() {
            show_data_action_outcome(&window, UserAction::OpenDataFolder, revealed);
        }
    });

    let weak = window.as_weak();
    window.on_settings_mcp_copy_desktop_snippet_requested(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let copied = copy_to_clipboard(&window.get_settings_mcp_claude_desktop_snippet());
        show_data_action_outcome(&window, UserAction::Copy, copied);
    });

    let weak = window.as_weak();
    window.on_settings_mcp_copy_code_command_requested(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let copied = copy_to_clipboard(&window.get_settings_mcp_claude_code_command());
        show_data_action_outcome(&window, UserAction::Copy, copied);
    });

    let weak = window.as_weak();
    let settings_io_for_auto_update = settings_io.clone();
    window.on_settings_auto_update_check_changed(move |enabled| {
        save_settings_field(
            &settings_io_for_auto_update,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.auto_update_check_enabled = enabled,
        );
        if let Some(window) = weak.upgrade() {
            window.set_settings_auto_update_check(enabled);
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let settings_io_for_provider = settings_io.clone();
    let settings_state_for_provider = settings_state.clone();
    let summary_refresh_state_for_provider = summary_refresh_state.clone();
    let summary_template_editing_for_provider = summary_template_editing.clone();
    let settings_drafts_for_provider = settings_drafts.clone();
    window.on_settings_summary_provider_changed(move |value| {
        let submitted_generation = summary_refresh_state_for_provider.invalidate();
        let provider = ia_ui::summary_provider_from_slint(value);
        if let Some(window) = weak.upgrade() {
            ia_ui::project_explicit_engine(&window, provider);
        }
        let weak = weak.clone();
        let handle = handle.clone();
        let state = settings_state_for_provider.clone();
        let refresh = summary_refresh_state_for_provider.clone();
        let editing = summary_template_editing_for_provider.clone();
        let drafts = settings_drafts_for_provider.clone();
        let io = settings_io_for_provider.clone();
        save_settings_field_then(
            &settings_io_for_provider,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.summary_provider = provider,
            move |order, _outcome| {
                if !summary_refresh_after_settings_response(order)
                    || !refresh.accepts(submitted_generation)
                {
                    return;
                }
                refresh_summary_providers(weak, handle, state, refresh, editing, drafts, io);
            },
        );
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let settings_io_for_ollama_url = settings_io.clone();
    let settings_state_for_ollama_url = settings_state.clone();
    let summary_refresh_state_for_ollama_url = summary_refresh_state.clone();
    let summary_template_editing_for_ollama_url = summary_template_editing.clone();
    let settings_drafts_for_ollama_url = settings_drafts.clone();
    window.on_settings_ollama_url_changed(move |value| {
        let submitted_generation = summary_refresh_state_for_ollama_url.mark_url_edited();
        // Keep the draft on the window while the engine card is unmounted
        // and mounted again by the summaries and polish switches.
        if let Some(window) = weak.upgrade() {
            window.set_settings_ollama_url(value.clone());
        }
        let value = value.to_string();
        let weak = weak.clone();
        let handle = handle.clone();
        let state = settings_state_for_ollama_url.clone();
        let refresh = summary_refresh_state_for_ollama_url.clone();
        let editing = summary_template_editing_for_ollama_url.clone();
        let drafts = settings_drafts_for_ollama_url.clone();
        let io = settings_io_for_ollama_url.clone();
        save_settings_field_then(
            &settings_io_for_ollama_url,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.ollama_url = value,
            move |order, _outcome| {
                if !summary_refresh_after_settings_response(order)
                    || !refresh.accepts(submitted_generation)
                {
                    return;
                }
                refresh_summary_providers(weak, handle, state, refresh, editing, drafts, io);
            },
        );
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let settings_state_for_retry = settings_state.clone();
    let summary_refresh_state_for_retry = summary_refresh_state.clone();
    let summary_template_editing_for_retry = summary_template_editing.clone();
    let settings_drafts_for_retry = settings_drafts.clone();
    let settings_io_for_retry = settings_io.clone();
    window.on_settings_summary_providers_retry_requested(move || {
        refresh_summary_providers(
            weak.clone(),
            handle.clone(),
            settings_state_for_retry.clone(),
            summary_refresh_state_for_retry.clone(),
            summary_template_editing_for_retry.clone(),
            settings_drafts_for_retry.clone(),
            settings_io_for_retry.clone(),
        );
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let settings_state_for_pull = settings_state.clone();
    let summary_refresh_state_for_pull = summary_refresh_state.clone();
    let summary_template_editing_for_pull = summary_template_editing.clone();
    let settings_drafts_for_pull = settings_drafts.clone();
    let settings_io_for_pull = settings_io.clone();
    window.on_settings_download_recommended_ollama_model_requested(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        window.set_settings_ollama_pulling(true);
        window.set_settings_ollama_pull_error("".into());
        let channel = ollama_pull_channel(weak.clone());
        let weak = weak.clone();
        let handle = handle.clone();
        let settings_state_for_pull = settings_state_for_pull.clone();
        let summary_refresh_state_for_pull = summary_refresh_state_for_pull.clone();
        let summary_template_editing_for_pull = summary_template_editing_for_pull.clone();
        let settings_drafts_for_pull = settings_drafts_for_pull.clone();
        let settings_io_for_pull = settings_io_for_pull.clone();
        slint::spawn_local(async move {
            let state = Arc::clone(&handle);
            // Same reactor requirement as `refresh_summary_providers`/
            // `download_update`: the pull streams over `reqwest`.
            let result = souffle_lib::async_runtime::spawn(
                souffle_lib::commands::pull_recommended_ollama_model(state, channel),
            )
            .await
            .map_err(|e| format!("Join pull_recommended_ollama_model task: {e}"))
            .and_then(|r| r);
            let Some(window) = weak.upgrade() else {
                return;
            };
            window.set_settings_ollama_pulling(false);
            match result {
                Ok(_) => refresh_summary_providers(
                    weak,
                    handle,
                    settings_state_for_pull,
                    summary_refresh_state_for_pull,
                    summary_template_editing_for_pull,
                    settings_drafts_for_pull,
                    settings_io_for_pull,
                ),
                Err(e) => {
                    tracing::error!("Summary model download failed: {}", log_safe(&e));
                    window.set_settings_ollama_pull_error(e.into());
                }
            }
        })
        .expect("slint event loop not running");
    });

    window.on_settings_open_apple_intelligence_settings_requested(move || {
        souffle_lib::commands::open_apple_intelligence_settings();
    });
    window.on_settings_open_system_settings_requested(move |pane| {
        souffle_lib::commands::open_system_settings(pane.into());
    });

    app_branch_ui::wire_polish_routing_callbacks(window, app_branches);

    let weak = window.as_weak();
    let settings_io_for_template_default = settings_io.clone();
    let settings_state_for_template_default = settings_state.clone();
    let summary_template_editing_for_default = summary_template_editing.clone();
    let settings_drafts_for_template_default = settings_drafts.clone();
    window.on_settings_summary_template_default_changed(move |template_id| {
        let template_id = template_id.to_string();
        let valid = settings_state_for_template_default
            .borrow()
            .as_ref()
            .is_some_and(|settings| {
                ia_ui::contains_summary_template_id(&settings.summary_templates, &template_id)
            });
        if !valid {
            return;
        }
        let weak = weak.clone();
        let state = settings_state_for_template_default.clone();
        let editing = summary_template_editing_for_default.clone();
        let drafts = settings_drafts_for_template_default.clone();
        save_settings_field_then(
            &settings_io_for_template_default,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.default_summary_template_id = template_id,
            move |order, _outcome| {
                if !order.publishes_to_open_window() {
                    return;
                }
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let guard = state.borrow();
                if let Some(settings) = guard.as_ref() {
                    let editing_id = editing.borrow().clone();
                    ia_ui::populate_summary_templates(&window, settings, &editing_id);
                    let editing_id = if editing_id.is_empty() {
                        settings.default_summary_template_id.as_str()
                    } else {
                        editing_id.as_str()
                    };
                    drafts.reapply_summary_template(&window, editing_id);
                }
            },
        );
    });

    let weak = window.as_weak();
    let settings_state_for_edit_target = settings_state.clone();
    let summary_template_editing_for_edit_target = summary_template_editing.clone();
    let settings_drafts_for_edit_target = settings_drafts.clone();
    window.on_settings_summary_template_edit_target_changed(move |template_id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let template_id = template_id.to_string();
        let guard = settings_state_for_edit_target.borrow();
        let Some(settings) = guard.as_ref() else {
            return;
        };
        if !ia_ui::contains_summary_template_id(&settings.summary_templates, &template_id) {
            return;
        }
        *summary_template_editing_for_edit_target.borrow_mut() = template_id.clone();
        ia_ui::populate_summary_templates(&window, settings, &template_id);
        settings_drafts_for_edit_target.reapply_summary_template(&window, &template_id);
    });

    let weak = window.as_weak();
    let settings_io_for_template_delete = settings_io.clone();
    let settings_state_for_template_delete = settings_state.clone();
    let summary_template_editing_for_delete = summary_template_editing.clone();
    let settings_drafts_for_template_delete = settings_drafts.clone();
    window.on_settings_summary_template_delete_requested(move || {
        let mut editing_id = summary_template_editing_for_delete.borrow().clone();
        if editing_id.is_empty() {
            editing_id = settings_state_for_template_delete
                .borrow()
                .as_ref()
                .map(|s| s.default_summary_template_id.clone())
                .unwrap_or_default();
        }
        if editing_id.is_empty() || ia_ui::is_builtin_summary_template(&editing_id) {
            return;
        }
        let weak = weak.clone();
        let io = settings_io_for_template_delete.clone();
        let state = settings_state_for_template_delete.clone();
        let editing = summary_template_editing_for_delete.clone();
        let drafts = settings_drafts_for_template_delete.clone();
        settings_drafts_for_template_delete.flush_explicit(move |flush| {
            if flush == settings_drafts::DraftFlushResult::RetainedAfterFailure {
                if let Some(window) = weak.upgrade() {
                    drafts.reapply_summary_template(&window, &editing_id);
                }
                return;
            }
            let editing_for_mutation = editing_id.clone();
            let editing_for_completion = editing_id.clone();
            save_settings_field_then(
                &io,
                souffle_lib::commands::SettingsSaveLane::General,
                move |settings| {
                    settings
                        .summary_templates
                        .retain(|template| template.id != editing_for_mutation);
                    if settings.default_summary_template_id == editing_for_mutation {
                        settings.default_summary_template_id = settings
                            .summary_templates
                            .first()
                            .map(|template| template.id.clone())
                            .unwrap_or_else(|| "default".to_string());
                    }
                },
                move |order, outcome| match settings_drafts::settle_settings_submission(
                    editing_for_completion,
                    outcome,
                ) {
                    settings_drafts::SettingsSubmission::Committed => {
                        let current = editing.borrow().clone();
                        drafts.discard_summary_template(&current);
                        *editing.borrow_mut() = String::new();
                        if order.publishes_to_open_window()
                            && let Some(window) = weak.upgrade()
                            && let Some(settings) = state.borrow().as_ref()
                        {
                            ia_ui::populate_summary_templates(&window, settings, "");
                        }
                    }
                    settings_drafts::SettingsSubmission::Retained(editing_id) => {
                        *editing.borrow_mut() = editing_id.clone();
                        if order.publishes_to_open_window()
                            && let Some(window) = weak.upgrade()
                        {
                            drafts.reapply_summary_template(&window, &editing_id);
                        }
                    }
                },
            );
        });
    });

    wire_summary_template_edit_callbacks(
        window,
        settings_state.clone(),
        summary_template_editing.clone(),
        settings_drafts.clone(),
    );

    let weak = window.as_weak();
    let settings_io_for_template_add = settings_io.clone();
    let settings_state_for_template_add = settings_state.clone();
    let summary_template_editing_for_add = summary_template_editing.clone();
    let summary_template_add_revision_for_add = summary_template_add_revision.clone();
    window.on_settings_summary_template_add_requested(move |name| {
        let draft = name.to_string();
        let persisted_name = draft.trim().to_string();
        if persisted_name.is_empty() {
            return;
        }
        let new_id = uuid::Uuid::new_v4().to_string();
        let new_id_for_editing = new_id.clone();
        let weak = weak.clone();
        let state = settings_state_for_template_add.clone();
        let editing = summary_template_editing_for_add.clone();
        let submitted_revision = summary_template_add_revision_for_add.get().wrapping_add(1);
        summary_template_add_revision_for_add.set(submitted_revision);
        let latest_revision = summary_template_add_revision_for_add.clone();
        let submitted_draft = draft.clone();
        save_settings_field_then(
            &settings_io_for_template_add,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| {
                let base_prompt = settings
                    .summary_templates
                    .iter()
                    .find(|template| template.id == "default")
                    .map(|template| template.prompt.clone())
                    .unwrap_or_default();
                settings
                    .summary_templates
                    .push(souffle_lib::settings::SummaryTemplate {
                        id: new_id,
                        name: persisted_name,
                        prompt: base_prompt,
                    });
            },
            move |order, outcome| match settings_drafts::settle_settings_submission(draft, outcome)
            {
                settings_drafts::SettingsSubmission::Committed => {
                    *editing.borrow_mut() = new_id_for_editing.clone();
                    if let Some(window) = weak.upgrade() {
                        clear_committed_summary_add_draft(
                            &window,
                            submitted_revision,
                            latest_revision.get(),
                            &submitted_draft,
                        );
                        if !order.publishes_to_open_window() {
                            return;
                        }
                        let guard = state.borrow();
                        if let Some(settings) = guard.as_ref() {
                            ia_ui::populate_summary_templates(
                                &window,
                                settings,
                                &new_id_for_editing,
                            );
                        }
                    }
                }
                settings_drafts::SettingsSubmission::Retained(name) => {
                    if order.publishes_to_open_window()
                        && let Some(window) = weak.upgrade()
                    {
                        window.set_settings_new_summary_template_draft(name.into());
                    }
                }
            },
        );
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let settings_io_for_model = settings_io.clone();
    let model_options_state_for_model = model_options_state.clone();
    let settings_state_for_model = settings_state.clone();
    let model_selection_revision = Rc::new(Cell::new(0_u64));
    let revision_for_model = model_selection_revision.clone();
    window.on_settings_model_changed(move |label| {
        let Some(_window) = weak.upgrade() else {
            return;
        };
        if !settings_capture_action_allowed(&handle) {
            return;
        }
        let Some(option) = model_ui::find_option(&model_options_state_for_model.borrow(), &label)
            .map(|o| {
                (
                    o.engine_id.clone(),
                    o.model_id.clone(),
                    o.backend_id.clone(),
                    o.selection(),
                )
            })
        else {
            return;
        };
        let (engine_id, model_id, backend_id, selection) = option;
        invalidate_model_selection();
        let revision = revision_for_model.get().wrapping_add(1);
        revision_for_model.set(revision);
        let latest_revision = revision_for_model.clone();
        let weak_for_completion = weak.clone();
        let handle_for_completion = handle.clone();
        let options_for_completion = model_options_state_for_model.clone();
        let cache_for_completion = settings_state_for_model.clone();
        save_settings_field_then(
            &settings_io_for_model,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| {
                settings.transcription_engine_id = engine_id;
                settings.transcription_model_id = model_id;
                settings.transcription_backend_id = backend_id;
                settings.transcription_model_suggested = false;
            },
            move |_, outcome| {
                if revision != latest_revision.get() {
                    return;
                }
                let fallback = cache_for_completion.borrow().clone();
                let Some(window) = weak_for_completion.upgrade() else {
                    return;
                };
                if let Err(error) = settle_model_selection_save(
                    outcome,
                    &fallback,
                    selection,
                    |settings| {
                        project_model_selection_snapshot(&window, settings, &options_for_completion)
                    },
                    |selection| {
                        start_model_transition(
                            weak_for_completion.clone(),
                            handle_for_completion,
                            selection,
                        );
                    },
                ) {
                    project_model_error(&window, error.into());
                }
            },
        );
    });

    // Delete the selected model's files. The permission check stays on this
    // thread so a refusal is immediate; the command itself unloads a loaded
    // model through the engine actor, so it runs on a worker.
    // `commands::model::delete_model` is the sole guard against deleting a
    // recording or mid-transition model; a refusal is projected as received
    // rather than re-deciding the state machine in the UI.
    let weak_delete_model = window.as_weak();
    let handle_delete_model = tauri_handle.clone();
    let deleting_model = Rc::new(Cell::new(false));
    window.on_settings_delete_model_requested(move || {
        let Some(window) = weak_delete_model.upgrade() else {
            return;
        };
        if deleting_model.get() {
            return;
        }
        let handle = handle_delete_model.clone();
        let catalog = match souffle_lib::commands::get_transcription_catalog(handle.clone()) {
            Ok(catalog) => catalog,
            Err(e) => {
                settings_ui::project_model_deletion_error(&window, &e.into());
                return;
            }
        };
        let selection = model_ui::selected_profile(&catalog);
        if let Err(error) = souffle_lib::commands::can_delete_model(&handle, &selection) {
            settings_ui::project_model_deletion_error(&window, &error);
            return;
        }
        deleting_model.set(true);
        window.set_settings_model_deleting(true);
        window.set_settings_model_delete_error("".into());
        let worker_handle = handle.clone();
        let worker = souffle_lib::async_runtime::spawn_blocking(move || {
            souffle_lib::commands::delete_model(worker_handle, selection)
        });
        let weak = weak_delete_model.clone();
        let deleting = deleting_model.clone();
        slint::spawn_local(async move {
            let result = worker
                .await
                .map_err(|error| format!("Join model deletion task: {error}").into())
                .and_then(|result| result);
            deleting.set(false);
            let Some(window) = weak.upgrade() else {
                return;
            };
            window.set_settings_model_deleting(false);
            if let Err(error) = result {
                settings_ui::project_model_deletion_error(&window, &error);
            }
            refresh_model_runtime(weak, handle);
        })
        .expect("slint event loop not running");
    });

    let weak = window.as_weak();
    let settings_io_for_learn = settings_io.clone();
    window.on_settings_dictionary_learning_mode_changed(move |mode| {
        let backend_mode = settings_ui::dictionary_learning_from_slint(mode);
        edit_learning::cancel_pending();
        save_settings_field(
            &settings_io_for_learn,
            souffle_lib::commands::SettingsSaveLane::General,
            move |settings| settings.dictionary_learning_mode = backend_mode,
        );
        if let Some(window) = weak.upgrade() {
            window.set_settings_dictionary_learning_mode(mode);
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let models = lists_models.clone();
    window.on_settings_dictionary_suggestion_accept_requested(move |id| {
        lists_ui::mutate_dictionary_suggestion(
            weak.clone(),
            handle.clone(),
            models.clone(),
            id as i64,
            true,
        );
    });
    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let models = lists_models.clone();
    window.on_settings_dictionary_suggestion_dismiss_requested(move |id| {
        lists_ui::mutate_dictionary_suggestion(
            weak.clone(),
            handle.clone(),
            models.clone(),
            id as i64,
            false,
        );
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let lists_models_0 = lists_models.clone();
    window.on_settings_dictionary_add_requested(move |term, pronunciation, category| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let state = Arc::clone(&handle);
        let draft = lists_ui::DictionaryDraft {
            term: term.to_string(),
            pronunciation: pronunciation.to_string(),
            category: category.to_string(),
        };
        let result =
            lists_ui::submit_dictionary_add(draft, move |term, pronunciation, category| {
                souffle_lib::commands::add_dictionary_entry(state, term, pronunciation, category)
            });
        match result {
            lists_ui::ListMutation::Committed(_) => {
                window.set_settings_dictionary_add_error("".into());
                window.set_settings_new_dictionary_term_draft("".into());
                window.set_settings_new_dictionary_pronunciation_draft("".into());
                window.set_settings_new_dictionary_category_draft("".into());
                let state = Arc::clone(&handle);
                match souffle_lib::commands::list_dictionary(state) {
                    Ok(entries) => lists_models_0.populate_dictionary(&entries),
                    Err(e) => tracing::error!("Failed to reload dictionary: {}", log_safe(e)),
                }
            }
            lists_ui::ListMutation::Rejected { draft, error } => {
                window.set_settings_new_dictionary_term_draft(draft.term.into());
                window.set_settings_new_dictionary_pronunciation_draft(draft.pronunciation.into());
                window.set_settings_new_dictionary_category_draft(draft.category.into());
                window.set_settings_dictionary_add_error(error.into());
            }
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let lists_models_1 = lists_models.clone();
    window.on_settings_dictionary_delete_requested(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let state = Arc::clone(&handle);
        let result = lists_ui::submit_dictionary_delete(id as i64, move |id| {
            souffle_lib::commands::delete_dictionary_entry(state, id)
        });
        match result {
            lists_ui::ListMutation::Committed(()) => {
                window.set_settings_dictionary_delete_error("".into());
                let state = Arc::clone(&handle);
                match souffle_lib::commands::list_dictionary(state) {
                    Ok(entries) => lists_models_1.populate_dictionary(&entries),
                    Err(e) => tracing::error!("Failed to reload dictionary: {}", log_safe(e)),
                }
            }
            lists_ui::ListMutation::Rejected { draft: id, error } => {
                window.set_settings_dictionary_delete_error_id(id as i32);
                window.set_settings_dictionary_delete_error(error.into());
            }
        }
    });
    lists_ui::connect_dictionary_editing(window, tauri_handle.clone(), lists_models.clone());
    lists_ui::connect_dictionary_reload(window, tauri_handle.clone(), lists_models.clone());
    lists_ui::connect_dictionary_review(window, tauri_handle.clone(), lists_models.clone());

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let snippets_list_state_for_add = snippets_list_state.clone();
    let lists_models_2 = lists_models.clone();
    window.on_settings_snippet_add_requested(move |trigger, expansion, placement| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let state = Arc::clone(&handle);
        let draft = lists_ui::SnippetDraft {
            trigger: trigger.to_string(),
            expansion: expansion.to_string(),
            placement: placement.into(),
        };
        let result = lists_ui::submit_snippet_add(draft, move |trigger, expansion, placement| {
            souffle_lib::commands::add_snippet(state, trigger, expansion, placement)
        });
        match result {
            lists_ui::ListMutation::Committed(_) => {
                window.set_settings_snippet_add_error("".into());
                window.set_settings_new_snippet_trigger_draft("".into());
                window.set_settings_new_snippet_expansion_draft("".into());
                window
                    .global::<SnippetTriggers>()
                    .set_new_choice(SnippetPlacementChoice::Suggested);
                let state = Arc::clone(&handle);
                match souffle_lib::commands::list_snippets(state) {
                    Ok(entries) => {
                        lists_models_2.populate_snippets(&entries, None);
                        *snippets_list_state_for_add.borrow_mut() = entries;
                    }
                    Err(e) => tracing::error!("Failed to reload snippets: {}", log_safe(e)),
                }
            }
            lists_ui::ListMutation::Rejected { draft, error } => {
                window.set_settings_new_snippet_trigger_draft(draft.trigger.into());
                window.set_settings_new_snippet_expansion_draft(draft.expansion.into());
                window.set_settings_snippet_add_error(error.into());
            }
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let snippets_list_state_for_delete = snippets_list_state.clone();
    let snippet_editing_for_delete = snippet_editing.clone();
    let lists_models_3 = lists_models.clone();
    window.on_settings_snippet_delete_requested(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let state = Arc::clone(&handle);
        let result = lists_ui::submit_snippet_delete(id as i64, move |id| {
            souffle_lib::commands::delete_snippet(state, id)
        });
        match result {
            lists_ui::ListMutation::Committed(()) => {
                window.set_settings_snippet_delete_error("".into());
                let state = Arc::clone(&handle);
                match souffle_lib::commands::list_snippets(state) {
                    Ok(entries) => {
                        let editing = *snippet_editing_for_delete.borrow();
                        lists_models_3.populate_snippets(&entries, editing);
                        *snippets_list_state_for_delete.borrow_mut() = entries;
                    }
                    Err(e) => tracing::error!("Failed to reload snippets: {}", log_safe(e)),
                }
            }
            lists_ui::ListMutation::Rejected { draft: id, error } => {
                window.set_settings_snippet_delete_error_id(id as i32);
                window.set_settings_snippet_delete_error(error.into());
            }
        }
    });

    let weak = window.as_weak();
    let snippets_list_state_for_edit = snippets_list_state.clone();
    let snippet_editing_for_edit = snippet_editing.clone();
    let lists_models_4 = lists_models.clone();
    window.on_settings_snippet_edit_requested(move |id| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let id = id as i64;
        let entries = snippets_list_state_for_edit.borrow();
        let Some(entry) = entries.iter().find(|e| e.id == id) else {
            return;
        };
        window.set_settings_edit_snippet_trigger_draft(entry.trigger.as_str().into());
        window.set_settings_edit_snippet_expansion_draft(entry.expansion.as_str().into());
        window
            .global::<SnippetTriggers>()
            .set_edited_placement(entry.placement.into());
        window.set_settings_snippet_update_error("".into());
        *snippet_editing_for_edit.borrow_mut() = Some(id);
        lists_models_4.populate_snippets(&entries, Some(id));
    });

    let weak = window.as_weak();
    let snippets_list_state_for_cancel = snippets_list_state.clone();
    let snippet_editing_for_cancel = snippet_editing.clone();
    let lists_models_5 = lists_models.clone();
    window.on_settings_snippet_cancel_edit_requested(move || {
        *snippet_editing_for_cancel.borrow_mut() = None;
        if let Some(_window) = weak.upgrade() {
            let entries = snippets_list_state_for_cancel.borrow();
            lists_models_5.populate_snippets(&entries, None);
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let snippets_list_state_for_save = snippets_list_state.clone();
    let snippet_editing_for_save = snippet_editing.clone();
    let lists_models_6 = lists_models.clone();
    window.on_settings_snippet_save_edit_requested(move |id, trigger, expansion, placement| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let state = Arc::clone(&handle);
        let draft = lists_ui::SnippetDraft {
            trigger: trigger.to_string(),
            expansion: expansion.to_string(),
            placement: placement.into(),
        };
        let result =
            lists_ui::submit_snippet_update(draft, move |trigger, expansion, placement| {
                souffle_lib::commands::update_snippet(
                    state, id as i64, trigger, expansion, placement,
                )
            });
        match result {
            lists_ui::ListMutation::Committed(()) => {
                window.set_settings_snippet_update_error("".into());
                window.set_settings_edit_snippet_trigger_draft("".into());
                window.set_settings_edit_snippet_expansion_draft("".into());
                *snippet_editing_for_save.borrow_mut() = None;
                let state = Arc::clone(&handle);
                match souffle_lib::commands::list_snippets(state) {
                    Ok(entries) => {
                        lists_models_6.populate_snippets(&entries, None);
                        *snippets_list_state_for_save.borrow_mut() = entries;
                    }
                    Err(e) => tracing::error!("Failed to reload snippets: {}", log_safe(e)),
                }
            }
            lists_ui::ListMutation::Rejected { draft, error } => {
                window.set_settings_edit_snippet_trigger_draft(draft.trigger.into());
                window.set_settings_edit_snippet_expansion_draft(draft.expansion.into());
                window.set_settings_snippet_update_error(error.into());
            }
        }
    });

    let weak = window.as_weak();
    let handle_for_shortcut_record = tauri_handle.clone();
    window.on_settings_shortcut_record_requested(move |field| {
        if !settings_capture_action_allowed(&handle_for_shortcut_record) {
            return;
        }
        if let Some(window) = weak.upgrade() {
            window.set_settings_recording_field(field);
            window.set_settings_shortcut_error("".into());
            window.set_settings_shortcut_notice(ShortcutNotice::None);
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let shortcuts_state_for_capture = shortcuts_state.clone();
    let pending_modifier_for_capture = pending_modifier.clone();
    window.on_settings_shortcut_captured(move |field, _text, ctrl, shift, alt, meta| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !settings_capture_action_allowed(&handle) {
            return;
        }
        let Some(key) = shortcut_capture::take_pressed_key() else {
            return;
        };
        let modifiers = shortcut_capture::Modifiers::from_slint(ctrl, shift, alt, meta);
        match shortcut_capture::classify(key, modifiers) {
            shortcut_capture::Capture::Modifier(name) => {
                // Wait for the matching key-released event (see
                // `on_settings_shortcut_released`) instead of committing now -
                // a real key pressed while this is still held wins instead.
                *pending_modifier_for_capture.borrow_mut() = Some(name.to_string());
            }
            shortcut_capture::Capture::Rejected(rejection) => {
                // Recording stays on so the user can press another key.
                *pending_modifier_for_capture.borrow_mut() = None;
                window.set_settings_shortcut_error("".into());
                window.set_settings_shortcut_notice(rejection_notice(rejection));
            }
            shortcut_capture::Capture::Save {
                accelerator,
                swallows_character,
            } => {
                *pending_modifier_for_capture.borrow_mut() = None;
                if apply_shortcut(
                    &handle,
                    &shortcuts_state_for_capture,
                    &window,
                    field,
                    accelerator,
                ) {
                    window.set_settings_shortcut_notice(saved_notice(swallows_character));
                }
            }
        }
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let shortcuts_state_for_release = shortcuts_state.clone();
    let pending_modifier_for_release = pending_modifier.clone();
    window.on_settings_shortcut_released(move |field, _text, _ctrl, _shift, _alt, _meta| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !settings_capture_action_allowed(&handle) {
            return;
        }
        let Some(name) =
            shortcut_capture::take_pressed_key().and_then(shortcut_capture::released_modifier)
        else {
            return;
        };
        let mut pending = pending_modifier_for_release.borrow_mut();
        if pending.as_deref() != Some(name) {
            return;
        }
        *pending = None;
        drop(pending);
        apply_shortcut(
            &handle,
            &shortcuts_state_for_release,
            &window,
            field,
            name.to_string(),
        );
    });

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    let shortcuts_state_for_clear = shortcuts_state.clone();
    let pending_modifier_for_clear = pending_modifier.clone();
    window.on_settings_shortcut_cleared(move |field| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if !settings_capture_action_allowed(&handle) {
            return;
        }
        *pending_modifier_for_clear.borrow_mut() = None;
        apply_shortcut(
            &handle,
            &shortcuts_state_for_clear,
            &window,
            field,
            String::new(),
        );
    });

    wire_settings_capture_cancel(window, pending_modifier);

    let permissions_for_dialog = permissions.clone();
    window.on_permissions_dialog_changed(move || permissions_for_dialog.sync_activity());

    let weak = window.as_weak();
    let handle = tauri_handle.clone();
    window.on_settings_copy_diagnostics_requested(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        window.set_settings_copying_diagnostics(true);
        let state = Arc::clone(&handle);
        let weak = weak.clone();
        let worker = souffle_lib::async_runtime::spawn_blocking(move || {
            souffle_lib::commands::get_diagnostics_text(state)
        });
        slint::spawn_local(async move {
            let text = worker
                .await
                .map_err(|error| format!("Join diagnostics worker: {error}"))
                .and_then(|result| result);
            let Some(window) = weak.upgrade() else {
                return;
            };
            window.set_settings_copying_diagnostics(false);
            let copied = text.and_then(|text| copy_to_clipboard(&text));
            show_data_action_outcome(&window, UserAction::Copy, copied);
        })
        .expect("slint event loop not running");
    });

    let weak = window.as_weak();
    window.on_dismiss_transcription_status(move || {
        if let Some(window) = weak.upgrade() {
            window.set_transcription_status_message("".into());
        }
    });
    let weak = window.as_weak();
    window.on_copy_dictation_recovery(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let text = window.get_dictation_recovery_text().to_string();
        if text.trim().is_empty() {
            return;
        }
        match souffle_lib::commands::copy_text(text) {
            Ok(()) => {
                window.set_dictation_recovery_text("".into());
                window.set_transcription_status_message(messages().dictation_copied.into());
            }
            Err(error) => {
                window.set_transcription_status_message(UserAction::CopyDictation.failed(error));
            }
        }
    });
    let weak = window.as_weak();
    window.on_discard_dictation_recovery(move || {
        if let Some(window) = weak.upgrade() {
            window.set_dictation_recovery_text("".into());
            window.set_transcription_status_message("".into());
        }
    });
    let weak = window.as_weak();
    window.on_dismiss_meeting_status(move || {
        if let Some(window) = weak.upgrade() {
            window.set_meeting_status_message("".into());
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupPresentationState {
    Loading { pending_navigation: Option<AppView> },
    Ready,
}

struct StartupPresentationGate {
    state: Mutex<StartupPresentationState>,
}

impl StartupPresentationGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(StartupPresentationState::Loading {
                pending_navigation: None,
            }),
        }
    }

    /// Returns true once presentation is ready. While startup is loading,
    /// retain only the latest navigation request; the initial completion will
    /// show the window exactly once after projecting either observed settings
    /// or the explicit fallback.
    fn dispatch_or_defer(&self, navigation: Option<AppView>) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        match *state {
            StartupPresentationState::Loading {
                ref mut pending_navigation,
            } => {
                if let Some(navigation) = navigation {
                    *pending_navigation = Some(navigation);
                }
                false
            }
            StartupPresentationState::Ready => true,
        }
    }

    fn finish(&self) -> Option<AppView> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        match *state {
            StartupPresentationState::Loading { pending_navigation } => {
                *state = StartupPresentationState::Ready;
                pending_navigation
            }
            StartupPresentationState::Ready => None,
        }
    }
}

fn finish_startup_presentation(window: &MainWindow, gate: &StartupPresentationGate) {
    match gate.finish() {
        Some(AppView::Home) => {
            if window.get_settings_open() {
                window.invoke_close_settings();
            }
        }
        Some(AppView::Settings) if !window.get_settings_open() => {
            window.invoke_settings_requested();
        }
        Some(AppView::Settings) => {}
        None => {}
    }
    show_main_window(window).expect("failed to show Slint window");
}

/// Handles a [`souffle_lib::native::bridge::NativeAction`] on the Slint main
/// thread by invoking the same window callbacks a button click would (SOU-191).
fn dispatch_native_action(
    window: &MainWindow,
    handle: &AppHandle,
    startup_gate: &StartupPresentationGate,
    action: NativeAction,
) {
    match action {
        NativeAction::RefreshRuntime => {
            action_guards::refresh(window);
            refresh_model_runtime(window.as_weak(), handle.clone());
            wake_resume_ui::state_changed(window, handle);
            lost_session_ui::state_changed(window, handle);
            participants_ui::state_changed(window, handle);
        }
        NativeAction::MeetingDeletePermissionsChanged => action_guards::refresh(window),
        NativeAction::SystemWillSleep => sleep_dictation_ui::system_will_sleep(window),
        NativeAction::SystemWokeUp => wake_resume_ui::system_woke(window, handle),
        NativeAction::ToggleDictation => match window.get_recording_mode() {
            RecordingMode::Idle => window.invoke_dictate_requested(),
            RecordingMode::Dictation => next_dictation_ui::toggled(window, handle),
            // A meeting owns the recording session (SOU-044): the toggle
            // shortcut must not start dictation on top of it.
            RecordingMode::Meeting => {}
        },
        NativeAction::PttStart => match window.get_recording_mode() {
            RecordingMode::Idle => window.invoke_dictate_requested(),
            RecordingMode::Dictation => next_dictation_ui::hold_pressed(handle),
            RecordingMode::Meeting => {}
        },
        NativeAction::PttStop => {
            if next_dictation_ui::cancel(handle) {
                say_released_too_soon(Arc::clone(handle));
            } else if window.get_recording_mode() == RecordingMode::Dictation {
                window.invoke_stop_requested();
            }
        }
        NativeAction::CancelDictation => {
            if !next_dictation_ui::cancel(handle)
                && window.get_recording_mode() == RecordingMode::Dictation
            {
                window.invoke_cancel_dictation_requested();
            }
        }
        NativeAction::StopMeeting => {
            if window.get_recording_mode() == RecordingMode::Meeting {
                window.invoke_stop_requested();
            }
        }
        NativeAction::StopDictation => {
            if !next_dictation_ui::cancel(handle)
                && window.get_recording_mode() == RecordingMode::Dictation
            {
                window.invoke_stop_requested();
            }
        }
        NativeAction::DictationClient(request) => {
            dictation_client_ui::requested(window, handle, request);
        }
        NativeAction::EnableAppRule(rule) => {
            window.invoke_settings_app_branch_enabled(rule.0.into(), true);
        }
        NativeAction::Navigate(AppView::Home) => {
            if !startup_gate.dispatch_or_defer(Some(AppView::Home)) {
                return;
            }
            if window.get_settings_open() {
                window.invoke_close_settings();
            }
        }
        NativeAction::Navigate(AppView::Settings) => {
            if !startup_gate.dispatch_or_defer(Some(AppView::Settings)) {
                return;
            }
            if !window.get_settings_open() {
                window.invoke_settings_requested();
            }
        }
        NativeAction::ShowMainWindow => {
            if !startup_gate.dispatch_or_defer(None) {
                return;
            }
            let _ = show_main_window(window);
        }
        NativeAction::Quit => window.invoke_settings_quit_requested(),
        NativeAction::QuitFailed(message) => {
            retain_quit_failure(window, message);
            if !window.get_settings_open() {
                window.invoke_settings_requested();
            }
            window.set_settings_tab(SettingsTab::Transcription);
            window.invoke_settings_tab_changed();
            let _ = show_main_window(window);
        }
        NativeAction::InputDevicesChanged => INPUT_DEVICES_CHANGED.with(|slot| {
            if let Some(reload) = slot.borrow().as_ref() {
                reload();
            }
        }),
        NativeAction::DictionaryChanged => window.invoke_settings_dictionary_reload_requested(),
        NativeAction::TodayCalendarRead(today) => {
            let cache = UPCOMING.with(|upcoming| Rc::clone(&upcoming.events));
            show_today(window, handle, &today, &cache);
        }
        NativeAction::MicStallChanged => MIC_STALL_BANNER.with(|slot| {
            if let Some(banner) = slot.borrow().as_ref() {
                banner.borrow_mut().project(
                    window,
                    souffle_lib::commands::get_mic_stall_notice().as_ref(),
                );
            }
        }),
        NativeAction::UpdateAvailable {
            latest_version,
            release_notes,
            release_url,
        } => {
            // The Settings row learns about it even when no dialog opens.
            update_ui::announce_update(window, latest_version.clone());
            if window.get_whats_new_open() || window.get_update_available_open() {
                return;
            }
            window.set_update_latest_version(latest_version.into());
            let notes = release_notes.unwrap_or_else(|| messages().see_release_notes.to_string());
            let blocks = markdown::render_blocks(&notes);
            window.set_update_release_notes_blocks(
                std::rc::Rc::new(slint::VecModel::from(blocks)).into(),
            );
            window.set_update_release_url(release_url.unwrap_or_default().into());
            window.set_update_phase(UpdatePhase::Idle);
            let blocked = update_ui::install_block_for_display(
                souffle_lib::commands::get_update_install_block(Arc::clone(handle)),
            );
            update_ui::project_install_block(window, blocked);
            window.set_update_available_open(true);
        }
    }
}

/// Receives actions from native OS surfaces (global shortcuts, tray menu,
/// pill HUD stop button, a second app launch, the background update
/// checker) that have no window of their own to act through, and forwards
/// each to the Slint main thread (SOU-191). Replaces the pre-191
/// `tauri_specta::Event::emit` calls those surfaces used to make, which had
/// no listener once the Svelte webview was removed.
fn spawn_native_action_receiver(
    weak: slint::Weak<MainWindow>,
    handle: AppHandle,
    startup_gate: Arc<StartupPresentationGate>,
) {
    let (tx, rx) = crossbeam_channel::unbounded();
    souffle_lib::native::bridge::set_sink(tx);
    souffle_lib::calendar::scheduler::spawn(handle.clone());
    std::thread::Builder::new()
        .name("native-action-receiver".into())
        .spawn(move || {
            for action in rx {
                let weak = weak.clone();
                let handle = handle.clone();
                let startup_gate = Arc::clone(&startup_gate);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(window) = weak.upgrade() {
                        dispatch_native_action(&window, &handle, &startup_gate, action);
                    }
                });
            }
        })
        .expect("failed to spawn native action receiver thread");
}

fn main() {
    if let Some(code) = souffle_lib::cli::try_run_headless() {
        std::process::exit(code);
    }
    if !souffle_lib::bootstrap::acquire_single_instance() {
        return;
    }

    // Before bootstrap opens (and creates) the database: an install upgraded
    // from the Tauri app must not replay the first setup (SOU-310). The data
    // dir rename has to happen first; bootstrap repeats it as a no-op.
    souffle_lib::constants::migrate_legacy_data_dir();
    onboarding_flags::adopt_pre_slint_install();

    // Real bootstrap (audio thread, engine actor, DB). Must run before
    // Slint's own window/event loop; `handle` is the same `Arc<AppState>`
    // every command below takes.
    let handle: AppHandle =
        souffle_lib::bootstrap::bootstrap(onboarding_flags::read_setup_flags().used_before());

    let initial_settings =
        souffle_lib::settings::AppSettings::load_read_only(&handle.db).unwrap_or_default();
    let initial_width = initial_settings.window_width as f64;
    let initial_height = initial_settings.window_height as f64;

    // Native equivalent of Tauri's `titleBarStyle: "overlay"` + `hiddenTitle:
    // true`: keep the traffic lights but remove the native title bar strip
    // and let AppHeader (main_window.slint) draw one continuous dark header
    // with the lights inline, instead of stacking a second "Soufflé" title
    // bar on top of it. Must run before `MainWindow::new()` - it configures
    // the window attributes winit uses to create the NSWindow.
    #[cfg(target_os = "macos")]
    {
        let selector = slint::BackendSelector::new()
            .renderer_name("skia".into())
            .with_winit_window_attributes_hook(move |attrs| {
                window_chrome::window_attributes(attrs, initial_width, initial_height)
            });
        // `require_metal()` exists only as evidence for the opt-in Settings
        // instrumentation (SOU-210): it proves the measured surface really is
        // Metal. Outside the gate the backend selection must stay exactly what
        // it was before, so an environment without a Metal context (VM, CI,
        // remote session) keeps whatever fallback Skia can offer instead of
        // panicking at startup (SOU-230).
        let selector = if settings_instrumentation::enabled() {
            selector.require_metal()
        } else {
            selector
        };
        selector.select().expect("failed to select winit backend");
    }

    let window = crate::settings_kit::new_window().expect("failed to create Slint window");
    compression_ui::populate_settings(&window, &initial_settings);
    typography::initialize(&window).expect("Inter renderer font resolution failed");
    action_guards::install(&window, &handle);
    settings_instrumentation::install(&window);

    // Close hides; it must not destroy. The pill + tray keep the process
    // alive, so a destroyed main window leaves Soufflé in the Dock and menu
    // bar with no window to bring back (mirrors the pre-191 Tauri
    // `CloseRequested` -> `prevent_close` + `hide` behavior).

    let startup_gate = Arc::new(StartupPresentationGate::new());
    spawn_native_action_receiver(window.as_weak(), handle.clone(), Arc::clone(&startup_gate));

    #[cfg(target_os = "macos")]
    souffle_lib::native::termination::install(
        objc2::MainThreadMarker::new().expect("UI must start on main"),
    )
    .expect("could not install safe native quit routing");
    #[cfg(target_os = "macos")]
    souffle_lib::native::reopen::install(
        objc2::MainThreadMarker::new().expect("UI must start on main"),
    )
    .expect("could not install Dock reopen handling");

    window.set_settings_app_version(souffle_lib::commands::get_app_version().version.into());

    // Startup Settings are loaded through the same serialized worker as every
    // later save. Creating the Slint item tree never performs a database or
    // ServiceManagement read on the UI thread.
    let settings_state = SettingsCache::new(&window);
    let settings_io =
        settings_io::SettingsIoCoordinator::new(handle.clone(), settings_state.clone());

    let live_state: LiveTranscriptState = Arc::new(Mutex::new(LiveTranscript::new()));

    let window_activity = WindowActivity::new();
    wire_main_window_close(&window, settings_io.clone());
    let permissions =
        permissions_ui::PermissionController::new(&window, window_activity.visible_cell());
    wire_window_activity(&window, &window_activity, &permissions, Arc::clone(&handle));

    refresh_timeline(&window, &handle);
    let onboarding_state = wire_onboarding_callbacks(
        &window,
        handle.clone(),
        settings_io.clone(),
        permissions.clone(),
    );
    // Constructed once and shared: `wire_update_dialogs`'s "Install and
    // restart" and `wire_callbacks`'s native quit both flush drafts through
    // this same `SettingsDraftController` instance (SOU-226 - see the
    // ticket's "Zones à risque" against a second, divergent flush path).
    let quit_handle = handle.clone();
    let settings_drafts = settings_drafts::SettingsDraftController::new_with_quit(
        &window,
        settings_io.clone(),
        Rc::new(move || quit_after_finalizing_recording(&quit_handle)),
    );
    wire_update_dialogs(
        &window,
        handle.clone(),
        settings_io.clone(),
        settings_drafts.clone(),
    );
    let mic_stall_banner = wire_mic_stall_banner(&window, handle.clone(), settings_drafts.clone());
    wire_accessibility_relaunch(&window, handle.clone(), settings_drafts.clone());
    MIC_STALL_BANNER.with(|slot| *slot.borrow_mut() = Some(mic_stall_banner));
    wire_callbacks(
        &window,
        handle.clone(),
        permissions.clone(),
        settings_state,
        settings_io.clone(),
        settings_drafts,
        live_state,
        Arc::new(dictation_output::SystemOutput),
    );
    let double_click = Duration::from_secs_f64(objc2_app_kit::NSEvent::doubleClickInterval());
    command_link_ui::wire(&window, CommandLink::of_this_app(), double_click);
    // The home reminder counts the words to review.
    window.invoke_settings_dictionary_reload_requested();
    let startup_app_handle = handle.clone();

    let weak = window.as_weak();
    let startup_io = settings_io.clone();
    let startup_gate_for_completion = Arc::clone(&startup_gate);
    settings_io.load_startup_snapshot(move |snapshot| match snapshot {
        settings_io::SettingsSnapshotResult::Observed(settings) => {
            let worker_handle = startup_app_handle.clone();
            let worker = souffle_lib::async_runtime::spawn_blocking(move || {
                load_startup_runtime_snapshot(worker_handle, *settings)
            });
            let weak = weak.clone();
            let startup_app_handle = startup_app_handle.clone();
            let onboarding_state = onboarding_state.clone();
            let permissions = permissions.clone();
            let startup_io = startup_io.clone();
            let startup_gate = Arc::clone(&startup_gate_for_completion);
            slint::spawn_local(async move {
                let result = worker
                    .await
                    .map_err(|error| format!("Failed to join startup worker: {error}"))
                    .and_then(|result| result);
                let Some(window) = weak.upgrade() else {
                    return;
                };
                match result {
                    Ok(startup) => {
                        let dark =
                            project_startup_settings(&window, &startup.settings, &onboarding_state);
                        souffle_lib::native::appearance::apply_resolved(dark);
                        shortcut_label::project(
                            &window,
                            shortcut_label::LabelSlot::DictationHint,
                            &startup.shortcuts.toggle,
                        );
                        souffle_lib::pill::set_shortcut_chip_label(shortcut_label::format(
                            &startup.shortcuts.push_to_talk,
                        ));
                        let unload_timeout_options =
                            souffle_lib::settings::SettingsOptions::current()
                                .model_unload_timeout_minutes;
                        model_ui::populate_options(
                            &window,
                            &startup.catalog,
                            startup.settings.model_unload_timeout_minutes,
                            &unload_timeout_options,
                        );
                        let onboarding_open = initialize_onboarding(
                            &window,
                            &startup,
                            &startup_app_handle,
                            &onboarding_state,
                            &permissions,
                        );
                        initialize_model_at_startup(
                            &window,
                            startup_app_handle.clone(),
                            onboarding_open,
                            &startup.catalog,
                            startup.model_phase,
                        );
                        apply_startup_update_dialogs(
                            &window,
                            startup_app_handle,
                            onboarding_open,
                            startup.settings,
                            startup_io,
                        );
                    }
                    Err(error) => {
                        tracing::error!(
                            "Startup runtime snapshot is unavailable: {}",
                            log_safe(&error)
                        );
                        project_model_error(&window, error.into());
                    }
                }
                finish_startup_presentation(&window, &startup_gate);
            })
            .expect("slint event loop not running");
        }
        settings_io::SettingsSnapshotResult::Unavailable => {
            tracing::error!("Startup Settings snapshot is unavailable; using UI defaults");
            let Some(window) = weak.upgrade() else {
                return;
            };
            finish_startup_presentation(&window, &startup_gate_for_completion);
        }
    });

    // The first window is deliberately shown only after the async startup
    // snapshot is projected, and closing it hides rather than destroys it.
    // Keep the native tray/shortcut process alive across both intervals.
    slint::run_event_loop_until_quit().expect("event loop failed");
}

type VisibilityListener = Box<dyn Fn(bool)>;

/// SOU-282: whether the main window is on screen - not closed (hidden by
/// `on_close_requested`) and not fully covered (winit `Occluded`). Drives the
/// `window-visible` property (the waveform tick) and the permission poll.
/// `visible` is the same cell the permission controller reads.
struct WindowActivity {
    visible: Rc<Cell<bool>>,
    listeners: RefCell<Vec<VisibilityListener>>,
}

impl WindowActivity {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            visible: Rc::new(Cell::new(true)),
            listeners: RefCell::new(Vec::new()),
        })
    }

    fn visible_cell(&self) -> Rc<Cell<bool>> {
        Rc::clone(&self.visible)
    }

    fn subscribe(&self, listener: impl Fn(bool) + 'static) {
        self.listeners.borrow_mut().push(Box::new(listener));
    }

    /// Records a visibility change and notifies every listener; a repeat of
    /// the current value (winit re-sending `Occluded`, a `show()` of a window
    /// already shown) notifies nobody.
    fn set_visible(&self, visible: bool) {
        if self.visible.replace(visible) == visible {
            return;
        }
        for listener in self.listeners.borrow().iter() {
            listener(visible);
        }
    }
}

/// Wires the single winit window-event handler (Slint keeps only one):
/// `Occluded` updates the visibility, `Focused(true)` refreshes the
/// permission rows as soon as the user comes back from System Settings, and
/// Command presses are re-texted for Slint's shortcuts.
fn wire_window_activity(
    window: &MainWindow,
    activity: &Rc<WindowActivity>,
    permissions: &Rc<permissions_ui::PermissionController>,
    handle: AppHandle,
) {
    use slint::winit_030::{
        EventResult, WinitWindowAccessor,
        winit::{event::WindowEvent, keyboard::ModifiersState},
    };

    let weak = window.as_weak();
    activity.subscribe(move |visible| {
        if let Some(window) = weak.upgrade() {
            window.set_window_visible(visible);
        }
    });
    let weak_permissions = Rc::downgrade(permissions);
    activity.subscribe(move |_| {
        if let Some(permissions) = weak_permissions.upgrade() {
            permissions.sync_activity();
        }
    });
    // SOU-284: back on screen after a close (`show_main_window`, from the
    // menu bar or a Dock click): reload the audio parked on close.
    // An occlusion alone parks nothing, so its end is a no-op here.
    let weak = window.as_weak();
    activity.subscribe(move |visible| {
        if visible && let Some(window) = weak.upgrade() {
            restore_meeting_audio_on_show(&window);
        }
    });

    let weak_activity = Rc::downgrade(activity);
    let weak_permissions = Rc::downgrade(permissions);
    let weak_window = window.as_weak();
    let modifiers = std::cell::Cell::new(ModifiersState::empty());
    window.window().on_winit_window_event(move |_, event| {
        if let Some(window) = weak_window.upgrade() {
            file_transcription_ui::window_event(&window, &handle, event);
        }
        if let WindowEvent::ModifiersChanged(changed) = event {
            modifiers.set(changed.state());
        }
        // #360: the shortcut recorder reads the physical key of this event,
        // which Slint's `KeyEvent` does not carry.
        if let WindowEvent::KeyboardInput { event, .. } = event {
            shortcut_capture::observe_key_event(event);
            if let Some(text) = command_shortcut::replacement(event, modifiers.get()) {
                let text = slint::SharedString::from(text);
                if let Some(window) = weak_window.upgrade() {
                    window.window().dispatch_event(if event.repeat {
                        slint::platform::WindowEvent::KeyPressRepeated { text }
                    } else {
                        slint::platform::WindowEvent::KeyPressed { text }
                    });
                }
                return EventResult::PreventDefault;
            }
        }
        if let WindowEvent::Occluded(occluded) = event
            && let Some(activity) = weak_activity.upgrade()
        {
            activity.set_visible(!occluded);
        }
        if matches!(event, WindowEvent::Focused(true))
            && let Some(permissions) = weak_permissions.upgrade()
        {
            permissions.refresh();
        }
        // #360: a keyboard layout switched while the app was in the
        // background changes what the shortcut labels should say.
        if matches!(event, WindowEvent::Focused(true))
            && let Some(window) = weak_window.upgrade()
        {
            shortcut_label::refresh(&window);
        }
        EventResult::Propagate
    });
    WINDOW_ACTIVITY.with(|slot| *slot.borrow_mut() = Some(Rc::clone(activity)));
    wire_unusable_key_monitor(window);
}

/// Caps Lock and Fn/Globe only produce a `flagsChanged` event that winit
/// does not turn into a key press, so the recorder's `FocusScope` never
/// hears about them and pressing one used to do nothing. An AppKit local
/// monitor (this app's own events, no permission involved) sees that event
/// first and shows "can't be used" while a recorder is listening (#360).
/// The event itself is passed on untouched.
fn wire_unusable_key_monitor(window: &MainWindow) {
    use std::ptr::NonNull;

    use objc2_app_kit::{NSEvent, NSEventMask};

    let weak = window.as_weak();
    let handler = block2::RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
        // SAFETY: AppKit hands the monitor a valid event for the duration of
        // the call.
        let key_code = unsafe { event.as_ref() }.keyCode();
        if shortcut_capture::is_unusable_flags_key(key_code)
            && let Some(window) = weak.upgrade()
        {
            if window.get_settings_recording_field() != ShortcutField::None {
                window.set_settings_shortcut_error("".into());
                window.set_settings_shortcut_notice(ShortcutNotice::UnusableKey);
            }
            if window.get_onboarding_shortcut_recording() {
                window.set_onboarding_shortcut_error("".into());
                window.set_onboarding_shortcut_notice(ShortcutNotice::UnusableKey);
            }
        }
        event.as_ptr()
    });
    // SAFETY: the block takes one `NSEvent*` and returns that same valid
    // event, as `addLocalMonitorForEventsMatchingMask:handler:` requires.
    // Local monitors run on the main thread, inside `-[NSApplication
    // sendEvent:]`, so the Slint window is only touched from its own
    // thread. AppKit keeps the monitor (and its copy of the block) until
    // `removeMonitor:`; it is meant to live as long as the app, so the
    // returned token is deliberately leaked, like `power.rs`'s observers.
    let monitor = unsafe {
        NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::FlagsChanged, &handler)
    };
    std::mem::forget(monitor);
}

fn wire_settings_capture_cancel(
    window: &MainWindow,
    pending_modifier: Rc<RefCell<Option<String>>>,
) {
    let weak = window.as_weak();
    window.on_settings_shortcut_cancelled(move || {
        *pending_modifier.borrow_mut() = None;
        if let Some(window) = weak.upgrade() {
            window.set_settings_recording_field(ShortcutField::None);
            window.set_settings_shortcut_error("".into());
            window.set_settings_shortcut_notice(ShortcutNotice::None);
        }
    });
}

fn wire_main_window_close(window: &MainWindow, io_close: Rc<settings_io::SettingsIoCoordinator>) {
    let weak_close = window.as_weak();
    window.window().on_close_requested(move || {
        if let Some(w) = weak_close.upgrade() {
            capture_and_submit_window_geometry(&w, &io_close);
            // SOU-284: release the open meeting's decoded audio and output.
            release_meeting_audio_on_hide(&w);
            w.invoke_cancel_settings_capture();
        }
        // SOU-282: hidden, so the waveform tick and the permission poll stop.
        set_main_window_visible(false);
        slint::CloseRequestResponse::HideWindow
    });
}

/// Shows the main window and marks it visible: winit does not reliably send
/// `Occluded(false)` when a hidden window comes back. Every `window.show()`
/// goes through here.
pub(crate) fn show_main_window(window: &MainWindow) -> Result<(), slint::PlatformError> {
    action_guards::refresh(window);
    let shown = window.show();
    if shown.is_ok() {
        set_main_window_visible(true);
    }
    shown
}

fn set_main_window_visible(visible: bool) {
    let activity = WINDOW_ACTIVITY.with(|slot| slot.borrow().clone());
    if let Some(activity) = activity {
        activity.set_visible(visible);
    }
}

thread_local! {
    // Set once in `main()` by `wire_window_activity`, before the first
    // `show_main_window`.
    static WINDOW_ACTIVITY: RefCell<Option<Rc<WindowActivity>>> = const { RefCell::new(None) };
    // SOU-284: set once by `wire_callbacks`, before the first
    // `show_main_window`.
    static MEETING_AUDIO_PARKING: RefCell<Option<Rc<MeetingAudioParking>>> =
        const { RefCell::new(None) };
    // The banner `dispatch_native_action` projects on each
    // `NativeAction::MicStallChanged`. Set once in `main()` before the event
    // loop runs, so no action is dispatched before it exists.
    static MIC_STALL_BANNER: RefCell<Option<Rc<RefCell<mic_stall_ui::MicStallBanner>>>> =
        const { RefCell::new(None) };
    // Run on each `NativeAction::InputDevicesChanged`. Set once by the
    // Settings wiring.
    static INPUT_DEVICES_CHANGED: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
}

/// Quit (tray, Cmd+Q, Dock) asks first while a meeting is starting or
/// recording (SOU-090 decision 3), before the draft flush hides the window.
/// The machine is read and released before any window operation.
fn wire_quit(
    window: &MainWindow,
    handle: AppHandle,
    settings_io: Rc<settings_io::SettingsIoCoordinator>,
    quit: Rc<dyn Fn()>,
) {
    let weak = window.as_weak();
    let quit_now: Rc<dyn Fn()> = Rc::new(move || {
        if let Some(w) = weak.upgrade() {
            clear_quit_failure(&w);
            capture_and_submit_window_geometry(&w, &settings_io);
        }
        quit();
    });
    let weak = window.as_weak();
    let confirmed = Rc::clone(&quit_now);
    window.on_settings_quit_requested(move || {
        if souffle_lib::commands::quit_needs_confirmation(&handle)
            && let Some(w) = weak.upgrade()
        {
            w.set_quit_confirmation_open(true);
            let _ = show_main_window(&w);
            return;
        }
        quit_now();
    });
    window.on_quit_confirmed(move || confirmed());
}

/// SOU-126 AC5: name a microphone stuck inside CoreAudio and offer to
/// relaunch. The capture thread publishes a snapshot and dispatches
/// `NativeAction::MicStallChanged` whenever it records or clears one
/// (SOU-281: pushed, not polled - a stall is written by a failed open, while
/// the UI is already back to Idle). The snapshot is projected once here for
/// whatever was recorded before the window existed.
///
/// "Restart" goes through the same flush barrier and recording
/// finalization as Quit, after arranging for the bundle to be reopened once
/// this process is gone (`native::relaunch`).
fn wire_mic_stall_banner(
    window: &MainWindow,
    handle: AppHandle,
    settings_drafts: Rc<settings_drafts::SettingsDraftController>,
) -> Rc<RefCell<mic_stall_ui::MicStallBanner>> {
    let banner = Rc::new(RefCell::new(mic_stall_ui::MicStallBanner::default()));

    let dismiss_banner = Rc::clone(&banner);
    let weak = window.as_weak();
    window.on_mic_stall_dismissed(move || {
        let notice = souffle_lib::commands::get_mic_stall_notice();
        let mut banner = dismiss_banner.borrow_mut();
        banner.dismiss(notice.as_ref());
        if let Some(window) = weak.upgrade() {
            banner.project(&window, notice.as_ref());
        }
    });

    window.on_mic_stall_restart_requested(move || {
        relaunch_after_flush(handle.clone(), &settings_drafts);
    });

    banner.borrow_mut().project(
        window,
        souffle_lib::commands::get_mic_stall_notice().as_ref(),
    );
    banner
}

/// Restart through the same flush barrier and recording finalization as
/// Quit, after arranging for the bundle to be reopened once this process is
/// gone (`native::relaunch`).
fn relaunch_after_flush(
    handle: AppHandle,
    settings_drafts: &Rc<settings_drafts::SettingsDraftController>,
) {
    let restart: Rc<dyn Fn()> = Rc::new(move || {
        if let Err(e) = souffle_lib::native::relaunch::relaunch_after_exit() {
            // Quitting anyway: the user asked to leave this process, and
            // reopening by hand works just the same.
            tracing::error!("Could not schedule the relaunch: {}", log_safe(e));
        }
        quit_after_finalizing_recording(&handle);
    });
    settings_drafts.flush_before_exit(restart);
}

/// A process that missed its Accessibility grant only sees it after a
/// relaunch (SOU-329), offered from the Permissions surfaces.
fn wire_accessibility_relaunch(
    window: &MainWindow,
    handle: AppHandle,
    settings_drafts: Rc<settings_drafts::SettingsDraftController>,
) {
    window.on_onboarding_relaunch_requested(move || {
        relaunch_after_flush(handle.clone(), &settings_drafts);
    });
}

/// How long a quit waits for an active recording to finish saving. A
/// meeting's segments are saved as they come, so past this the next launch
/// recovers it anyway; this only buys the complete, finalized save.
const QUIT_FINALIZE_BUDGET: Duration = Duration::from_secs(20);
const QUIT_ENGINE_SHUTDOWN_BUDGET: Duration = Duration::from_secs(20);
static QUIT_FINALIZATION_STARTED: AtomicBool = AtomicBool::new(false);
static QUIT_ENGINE_SHUTDOWN: Mutex<quit_shutdown::EngineShutdown> =
    Mutex::new(quit_shutdown::EngineShutdown::new());

/// Terminal action of the app's Quit (tray menu, Settings), SOU-260 AC4:
/// stop and save whatever is recording, then exit. Runs on a worker while
/// the event loop keeps pumping: the stop path hops to the main queue
/// synchronously (tray, pill), which would hang if the main thread waited
/// here. The window is already hidden by the settings flush before this.
fn quit_after_finalizing_recording(handle: &AppHandle) {
    if QUIT_FINALIZATION_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let handle = handle.clone();
    let spawned = std::thread::Builder::new()
        .name("quit-finalize".into())
        .spawn(move || {
            souffle_lib::commands::finalize_recording_before_quit(&handle, QUIT_FINALIZE_BUDGET);
            let actor = Arc::clone(&handle.engine_actor);
            let cleanup = QUIT_ENGINE_SHUTDOWN
                .lock()
                .map_err(|error| format!("Engine shutdown coordinator lock failed: {error}"))
                .and_then(|mut shutdown| {
                    shutdown.wait(QUIT_ENGINE_SHUTDOWN_BUDGET, move || actor.shutdown())
                });
            if let Err(error) = cleanup {
                tracing::error!(
                    "Could not release the transcription engine before quit: {}",
                    log_safe(&error)
                );
                QUIT_FINALIZATION_STARTED.store(false, Ordering::Release);
                souffle_lib::native::bridge::dispatch(NativeAction::QuitFailed(error));
                return;
            }
            std::process::exit(0);
        });
    if let Err(e) = spawned {
        tracing::error!(
            "Could not finalize the recording before quit: {}",
            log_safe(&e)
        );
        QUIT_FINALIZATION_STARTED.store(false, Ordering::Release);
        souffle_lib::native::bridge::dispatch(NativeAction::QuitFailed(format!(
            "Could not finalize the recording before quit: {e}"
        )));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AudioDeviceLoadState, DictationEndIntent, DictationTextBuffers,
        DictationTranscriptDisposition, MainWindow, OnboardingState, SettingsCache,
        StartupPresentationGate, SummaryRefreshState, Theme, TimelineDayGroup, TimelineKind,
        TranscriptState, clear_committed_summary_add_draft, dictation_transcript_disposition,
        finish_startup_presentation, merge_recovery_text, model_selection_matches_settings,
        persist_shortcut_candidate, prime_summary_template_editor,
        project_model_selection_snapshot, project_startup_settings, reset_live_buffers,
        reset_stale_save_error, run_current_model_task, settle_model_selection_save,
        settle_onboarding_completion, should_clear_committed_summary_add_draft,
        wire_meeting_detail_delete, wire_summary_template_edit_callbacks,
        wire_timeline_item_removed,
    };
    use super::{
        DICTATIONS_FINALIZING, LiveNotesAutosave, LiveSystemAudio, LiveTranscript,
        LiveTranscriptState, RecordingMode, ShortcutField, TranscriptionRuntimePhase,
        WindowActivity, begin_model_refresh, is_latest_model_refresh, meeting_can_resume,
        recording_timers_armed, replay_pending_stop, set_recording_idle, settle_recording_start,
        show_recording_starting, show_recording_starting_with_cancel, sync_dictation_finalizing,
    };
    use crate::model_ui;
    use crate::settings_drafts::SettingsDraftController;
    use crate::settings_io::SettingsIoCoordinator;
    use slint::platform::{Platform, WindowAdapter, software_renderer::MinimalSoftwareWindow};
    use slint::{ComponentHandle, Model};
    use souffle_lib::commands::{SettingsSaveError, SettingsSaveOutcome};
    use souffle_lib::i18n::UiLocale;
    use souffle_lib::settings::{AppSettings, ShortcutSettings};
    use souffle_lib::state::AppState;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    struct TestPlatform;

    thread_local! {
        static TEST_SOFTWARE_WINDOW: RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { RefCell::new(None) };
    }

    impl Platform for TestPlatform {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            let window = MinimalSoftwareWindow::new(Default::default());
            TEST_SOFTWARE_WINDOW.with(|slot| *slot.borrow_mut() = Some(window.clone()));
            Ok(window)
        }
    }

    fn test_window() -> MainWindow {
        let _ = slint::platform::set_platform(Box::new(TestPlatform));
        crate::settings_kit::new_window().unwrap()
    }

    #[test]
    fn expanded_compact_preview_keeps_long_rows_readable_at_narrow_and_wide_sizes() {
        use i_slint_backend_testing::ElementHandle;
        let window = test_window();
        window.set_active_meeting_id("preview-fixture".into());
        window.global::<super::SummarizationUi>().set_enabled(true);
        let ui = window.global::<super::CompressionUi>();
        ui.set_meeting_id("preview-fixture".into());
        ui.set_has_compact(true);
        ui.set_has_source(true);
        ui.set_expanded(true);
        use super::{CompressionFailureReason as C, SummaryFailureReason as S};
        let reasons = [
            C::Cancelled,
            C::InterruptedByRecording,
            C::CaptureBusy,
            C::RuntimeBusy,
            C::SourceChanged,
            C::Deleted,
            C::Ongoing,
            C::EmptyTranscript,
            C::ModelUnavailable,
            C::AlreadyRunning,
            C::ModelBusy,
            C::ModelRemoval,
            C::ModelPreparation,
            C::ModelValidation,
            C::Inference,
            C::Database,
            C::Runtime,
        ];
        let summary_reasons = [
            S::Database,
            S::EmptyTranscript,
            S::Provider,
            S::Generation,
            S::MeetingInUse,
        ];
        slint::select_bundled_translation("fr").unwrap();
        let french: Vec<_> = reasons
            .iter()
            .map(|reason| ui.invoke_failure_text(*reason, "external diagnostic".into()))
            .chain(summary_reasons.iter().map(|reason| {
                ui.invoke_summary_failure_text(*reason, "external diagnostic".into())
            }))
            .collect();
        slint::select_bundled_translation("en").unwrap();
        let english: Vec<_> = reasons
            .iter()
            .map(|reason| ui.invoke_failure_text(*reason, "external diagnostic".into()))
            .chain(summary_reasons.iter().map(|reason| {
                ui.invoke_summary_failure_text(*reason, "external diagnostic".into())
            }))
            .collect();
        assert!(
            french
                .iter()
                .zip(&english)
                .all(|(fr, en)| !fr.is_empty() && !en.is_empty() && fr != en),
            "every owned failure explanation must translate"
        );

        ui.set_lines(
            Rc::new(slint::VecModel::from(vec![
                super::CompactLine {
                    text: format!(
                        "[0:12] Me: {}FINAL TIMED FACT",
                        "Long timed source paragraph. ".repeat(90)
                    )
                    .into(),
                    timed: true,
                    seconds: 12.,
                    session_index: 1,
                },
                super::CompactLine {
                    text: format!(
                        "{}FINAL EDITED FACT",
                        "Long edited source paragraph. ".repeat(90)
                    )
                    .into(),
                    timed: false,
                    ..Default::default()
                },
            ]))
            .into(),
        );
        crate::typography::initialize(&window).unwrap();
        let adapter = TEST_SOFTWARE_WINDOW
            .with(|slot| slot.borrow().clone())
            .unwrap();
        for width in [720, 1200] {
            window
                .window()
                .set_size(slint::PhysicalSize::new(width, 2400));
            for _ in 0..3 {
                slint::platform::update_timers_and_animations();
                crate::test_frames::draw(&adapter);
            }
            let rows: Vec<_> =
                ElementHandle::find_by_element_id(&window, "CompactLine::row-text").collect();
            assert!(!rows.is_empty(), "compact rows must be rendered");
            for row in rows {
                assert!(
                    row.size().height > 72.,
                    "expanded long rows must grow instead of clipping, width {width}: {:?}",
                    row.size()
                );
            }
        }
    }

    #[test]
    fn update_install_controls_follow_live_capture_and_model_transitions() {
        use crate::update_ui::{self, UpdateRow};
        use i_slint_backend_testing::ElementHandle;
        use souffle_lib::engine::default_transcription_profile;
        use souffle_lib::state_machine::AppStateMachine;
        let window = test_window();
        window.set_settings_open(true);
        window.set_settings_tab(super::SettingsTab::System);
        window
            .window()
            .set_size(slint::PhysicalSize::new(1200, 4000));
        update_ui::set_update_row(
            &window,
            UpdateRow::Ready {
                version: "fixture".into(),
                blocked: None,
            },
        );
        crate::typography::initialize(&window).unwrap();
        let adapter = TEST_SOFTWARE_WINDOW
            .with(|slot| slot.borrow().clone())
            .unwrap();
        for _ in 0..3 {
            slint::platform::update_timers_and_animations();
            crate::test_frames::draw(&adapter);
        }
        let button = ElementHandle::find_by_element_id(&window, "AboutSection::update-button")
            .next()
            .expect("Settings update action");
        assert_eq!(button.accessible_enabled(), Some(true));
        for machine in [
            AppStateMachine::RecordingDictation {
                profile: default_transcription_profile(),
                session_id: 1,
            },
            AppStateMachine::Loading {
                profile: default_transcription_profile(),
            },
        ] {
            super::project_model_machine_error(&window, Ok(machine));
            assert_eq!(button.accessible_enabled(), Some(false));
            assert!(window.get_current_update_install_blocked());
        }
        super::project_model_machine_error(
            &window,
            Ok(AppStateMachine::Ready {
                profile: default_transcription_profile(),
            }),
        );
        assert_eq!(button.accessible_enabled(), Some(true));
        window.set_recording_starting(true);
        assert_eq!(button.accessible_enabled(), Some(false));
        assert_eq!(
            window.get_current_update_install_block_reason(),
            super::InstallBlockReason::Starting
        );
        window.set_recording_starting(false);
        window.set_recording_mode(RecordingMode::Meeting);
        assert_eq!(button.accessible_enabled(), Some(false));
        assert_eq!(
            window.get_current_update_install_block_reason(),
            super::InstallBlockReason::RecordingMeeting
        );
        window.set_recording_mode(RecordingMode::Idle);
        assert_eq!(button.accessible_enabled(), Some(true));
        update_ui::set_update_row(&window, UpdateRow::Unchecked);
    }

    #[test]
    fn transient_install_permission_refresh_runs_only_for_a_visible_refusal() {
        std::thread::spawn(|| {
            i_slint_backend_testing::init_no_event_loop();
            let window = MainWindow::new().unwrap();
            let reads = Rc::new(Cell::new(0));
            let count = reads.clone();
            window.on_update_install_permission_refresh_requested(move || {
                count.set(count.get() + 1);
            });
            let tick = || {
                slint::platform::update_timers_and_animations();
                i_slint_backend_testing::mock_elapsed_time(Duration::from_secs(1));
            };
            window.set_update_phase(super::UpdatePhase::Ready);
            crate::update_ui::project_install_block(
                &window,
                Some(souffle_lib::commands::InstallBlockReason::RuntimeBusy),
            );
            tick();
            assert_eq!(reads.get(), 0, "closed surfaces do not poll");
            window.set_update_available_open(true);
            tick();
            assert_eq!(reads.get(), 1, "visible dialog retries its refusal");
            window.set_window_visible(false);
            tick();
            assert_eq!(reads.get(), 1, "hidden window does not poll");
            window.set_window_visible(true);
            window.set_update_phase(super::UpdatePhase::Downloading);
            tick();
            assert_eq!(reads.get(), 1, "download has no install control to retry");
            window.set_update_available_open(false);
            window.set_settings_open(true);
            window.set_settings_tab(super::SettingsTab::System);
            crate::update_ui::set_update_row(
                &window,
                crate::update_ui::UpdateRow::Ready {
                    version: "fixture".into(),
                    blocked: Some(souffle_lib::commands::InstallBlockReason::RuntimeBusy),
                },
            );
            tick();
            assert_eq!(reads.get(), 2, "visible Settings row retries its refusal");
            window.set_settings_tab(super::SettingsTab::Audio);
            tick();
            assert_eq!(reads.get(), 2, "other Settings tabs do not poll");
            window.set_settings_tab(super::SettingsTab::System);
            crate::update_ui::refresh_install_block(&window, None);
            tick();
            assert_eq!(reads.get(), 2, "permission recovery stops polling");
        })
        .join()
        .unwrap();
    }

    #[test]
    fn settings_callbacks_refuse_against_authority_with_stale_idle_projection() {
        use crate::update_ui;
        use souffle_lib::engine::default_transcription_profile;
        use souffle_lib::state::AppState;
        use souffle_lib::state_machine::{AppStateMachine, RecordingKind};
        let window = test_window();
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(souffle_lib::db::Database::open(&dir.path().join("fixture.db")).unwrap());
        let initial = AppSettings::default();
        initial.save(&db).unwrap();
        ShortcutSettings::default().save(&db).unwrap();
        let before = db.get_all_settings().unwrap();
        let (audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let actor = souffle_lib::pipeline::EngineActorHandle::spawn(
            audio_rx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(|_| Err("No engine needed by guard fixture".into())),
        )
        .unwrap();
        let (command_tx, command_rx) = crossbeam_channel::unbounded();
        let state = Arc::new(AppState::new(
            command_tx,
            Arc::new(actor),
            db.clone(),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ));
        let cache = SettingsCache::with_observed(&window, initial.clone());
        let saves = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let saves_worker = saves.clone();
        let io = SettingsIoCoordinator::with_functions(
            cache.clone(),
            || Ok(AppSettings::default()),
            || Ok(AppSettings::default()),
            move |settings| {
                saves_worker.fetch_add(1, Ordering::SeqCst);
                SettingsSaveOutcome::Observed {
                    settings: Box::new(settings),
                    result: Ok(()),
                }
            },
            |_| panic!("guarded action must not save autostart"),
        );
        let drafts = SettingsDraftController::new(&window, io.clone());
        let permissions =
            crate::permissions_ui::PermissionController::new(&window, Rc::new(Cell::new(false)));
        super::wire_callbacks(
            &window,
            state.clone(),
            permissions,
            cache.clone(),
            io.clone(),
            drafts.clone(),
            Arc::new(Mutex::new(LiveTranscript::new())),
            crate::dictation_output::fake::FakeOutput::another_app(),
        );
        super::wire_update_dialogs(&window, state.clone(), io.clone(), drafts);
        let profile = default_transcription_profile();
        for machine in [
            AppStateMachine::RecordingDictation {
                profile: profile.clone(),
                session_id: 1,
            },
            AppStateMachine::RecordingMeeting {
                profile: profile.clone(),
                session_id: 1,
                meeting_id: "fixture".into(),
            },
            AppStateMachine::Stopping {
                profile: profile.clone(),
                was_recording: RecordingKind::Dictation,
            },
            AppStateMachine::Ready { profile },
        ] {
            let starting = !machine.is_recording();
            *state.machine.lock().unwrap() = machine;
            if starting {
                state.capture_start.begin(1);
            }
            window.set_recording_mode(RecordingMode::Idle);
            window.set_settings_backend_capture_busy(false);
            window.set_settings_recording_field(ShortcutField::Toggle);
            window.set_settings_shortcut_error("retained error".into());
            window.set_settings_shortcut_notice(super::ShortcutNotice::TypesCharacter);
            window.set_settings_selected_model_label("retained selection".into());
            window.invoke_settings_shortcut_record_requested(ShortcutField::Ptt);
            window.invoke_settings_shortcut_captured(
                ShortcutField::Toggle,
                "x".into(),
                false,
                false,
                false,
                false,
            );
            window.invoke_settings_shortcut_released(
                ShortcutField::Toggle,
                "x".into(),
                false,
                false,
                false,
                false,
            );
            window.invoke_settings_shortcut_cleared(ShortcutField::Toggle);
            window.invoke_settings_reset_sample_rate_requested();
            window.invoke_settings_model_changed("rejected model".into());
            window.invoke_update_install_requested();
            window.invoke_settings_delete_model_requested();
            assert!(
                !window.get_settings_model_delete_error().is_empty(),
                "deletion refusal stays visible"
            );
            assert_eq!(
                window.get_settings_model_delete_error_kind(),
                super::ModelDeletionError::ActiveModel
            );
            // A refusal comes before the command, which would resolve the
            // real model directory: no state of this fixture may reach it.
            assert!(!window.get_settings_model_deleting());
            assert_eq!(window.get_settings_recording_field(), ShortcutField::Toggle);
            assert_eq!(window.get_settings_shortcut_error(), "retained error");
            assert_eq!(
                window.get_settings_shortcut_notice(),
                super::ShortcutNotice::TypesCharacter
            );
            assert_eq!(
                window.get_settings_selected_model_label(),
                "retained selection"
            );
            assert!(!window.get_settings_resetting_sample_rate());
            assert!(io.is_idle_for_test(), "no save/exit flush was queued");
            assert_eq!(saves.load(Ordering::SeqCst), 0);
            assert_eq!(db.get_all_settings().unwrap(), before);
            assert!(
                command_rx.try_recv().is_err(),
                "no audio command on refusal"
            );
            assert_eq!(cache.borrow().as_ref().unwrap(), &initial);
            state.capture_start.abandon(1);
        }
        for machine in [
            AppStateMachine::Downloading {
                profile: default_transcription_profile(),
            },
            AppStateMachine::Loading {
                profile: default_transcription_profile(),
            },
            AppStateMachine::Unloading {
                profile: default_transcription_profile(),
                next_profile: None,
            },
        ] {
            *state.machine.lock().unwrap() = machine;
            window.invoke_settings_delete_model_requested();
            assert_eq!(
                window.get_settings_model_delete_error_kind(),
                super::ModelDeletionError::TransitionBusy
            );
            assert!(!window.get_settings_model_deleting());
            assert_eq!(db.get_all_settings().unwrap(), before);
        }

        // Exercise real UI callbacks with the authority held by another
        // thread. The bounded release makes a regression fail, never hang.
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker_state = state.clone();
        let worker = std::thread::spawn(move || {
            let mut machine = worker_state.machine.lock().unwrap();
            *machine = AppStateMachine::Idle;
            held_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(1)).is_ok()
        });
        held_rx.recv().unwrap();
        window.invoke_settings_shortcut_record_requested(ShortcutField::Ptt);
        window.invoke_settings_shortcut_cleared(ShortcutField::Toggle);
        window.invoke_settings_reset_sample_rate_requested();
        window.invoke_settings_model_changed("rejected model".into());
        window.invoke_update_install_requested();
        window.invoke_settings_delete_model_requested();
        update_ui::set_update_row(
            &window,
            update_ui::UpdateRow::Ready {
                version: "fixture".into(),
                blocked: None,
            },
        );
        window.set_settings_open(true);
        window.set_settings_tab(super::SettingsTab::System);
        window.invoke_settings_update_action_requested();
        assert_eq!(
            window.get_settings_update_block_reason(),
            super::InstallBlockReason::RuntimeBusy
        );
        assert!(window.get_settings_update_blocked());
        let _ = release_tx.send(());
        assert!(
            worker.join().unwrap(),
            "UI callbacks must finish while the machine is locked"
        );
        assert_eq!(window.get_settings_recording_field(), ShortcutField::Toggle);
        assert_eq!(
            window.get_settings_model_delete_error_kind(),
            super::ModelDeletionError::TransitionBusy
        );
        assert!(!window.get_settings_model_deleting());
        assert!(!window.get_settings_resetting_sample_rate());
        assert!(io.is_idle_for_test());
        assert_eq!(db.get_all_settings().unwrap(), before);
        assert!(command_rx.try_recv().is_err());

        // Releasing a transient lock emits no machine transition. The visible
        // refusal must clear itself, without a second click or Settings reopen.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while (window.get_settings_update_blocked() || window.get_update_install_blocked())
            && std::time::Instant::now() < deadline
        {
            slint::platform::update_timers_and_animations();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!window.get_settings_update_blocked());
        assert!(!window.get_update_install_blocked());
        assert_eq!(db.get_all_settings().unwrap(), before);
        assert!(command_rx.try_recv().is_err());
        drop(audio_tx);
    }

    #[test]
    fn quit_failure_survives_late_model_error_projection_until_another_quit_attempt() {
        use souffle_lib::state_machine::{AppStateMachine, ErrorRecovery, FailureSource};

        let window = test_window();
        super::clear_quit_failure(&window);
        // A refresh worker has already read the former recording failure;
        // its UI continuation will arrive after the Quit failure is shown.
        let snapshot = std::thread::spawn(|| {
            Ok(AppStateMachine::Error {
                source: FailureSource::AudioCapture,
                message: "Previous microphone failure".into(),
                recovery: ErrorRecovery::RetryFromIdle,
            })
        })
        .join()
        .unwrap();
        let shutdown_error = "Could not quit: the transcription engine is still shutting down";
        super::retain_quit_failure(&window, shutdown_error.into());
        super::project_model_machine_error(&window, snapshot);
        assert_eq!(window.get_settings_model_error_message(), shutdown_error);

        // Both failed worker results and successful model transitions use the
        // same projection; neither an error nor a clear may erase QuitFailed.
        super::project_model_error(&window, "Model refresh failed".into());
        assert_eq!(window.get_settings_model_error_message(), shutdown_error);
        super::project_model_error(&window, "".into());
        model_ui::populate_runtime(&window, TranscriptionRuntimePhase::Ready);
        super::project_model_machine_error(&window, Ok(AppStateMachine::Idle));
        assert_eq!(window.get_settings_model_error_message(), shutdown_error);

        // The explicit retry releases the priority; normal model errors are
        // visible again and a later shutdown failure can replace them.
        super::clear_quit_failure(&window);
        assert!(window.get_settings_model_error_message().is_empty());
        super::project_model_error(&window, "New model failure".into());
        assert_eq!(
            window.get_settings_model_error_message(),
            "New model failure"
        );
        super::retain_quit_failure(&window, "Native cleanup failed".into());
        super::project_model_error(&window, "".into());
        assert_eq!(
            window.get_settings_model_error_message(),
            "Native cleanup failed"
        );
        super::clear_quit_failure(&window);
    }

    #[test]
    fn final_meeting_writer_release_reenables_delete_without_user_input() {
        use i_slint_backend_testing::ElementRoot;
        use souffle_lib::native::bridge::{NativeAction, set_sink};

        let window = test_window();
        window
            .window()
            .set_size(slint::PhysicalSize::new(1040, 1280));
        crate::typography::initialize(&window).unwrap();
        let adapter = TEST_SOFTWARE_WINDOW
            .with(|slot| slot.borrow().clone())
            .unwrap();
        let settle = || {
            for _ in 0..3 {
                slint::platform::update_timers_and_animations();
                crate::test_frames::draw(&adapter);
            }
        };
        let directory = tempfile::tempdir().unwrap();
        let db = Arc::new(
            souffle_lib::db::Database::open(&directory.path().join("fixture.db")).unwrap(),
        );
        let (audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let mock = Mutex::new(Some(souffle_lib::engine::mock::MockEngine::new()));
        let actor = Arc::new(
            souffle_lib::pipeline::EngineActorHandle::spawn(
                audio_rx,
                Arc::new(AtomicU64::new(0)),
                Arc::new(Mutex::new(None)),
                Box::new(move |_| {
                    let engine: Box<dyn souffle_lib::engine::TranscriptionEngine> =
                        Box::new(mock.lock().unwrap().take().unwrap());
                    Ok(engine)
                }),
            )
            .unwrap(),
        );
        let profile = souffle_lib::engine::default_transcription_profile();
        actor
            .load_model(profile.clone(), directory.path().to_path_buf())
            .unwrap();
        let (commands_tx, commands_rx) = crossbeam_channel::unbounded();
        let mut state = AppState::new(
            commands_tx,
            Arc::clone(&actor),
            db,
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        );
        state.recordings_root = directory.path().join("recordings");
        *state.machine.lock().unwrap() = souffle_lib::state_machine::AppStateMachine::Ready {
            profile: profile.clone(),
        };
        let state = Arc::new(state);
        super::action_guards::install(&window, &state);
        souffle_lib::async_runtime::block_on(souffle_lib::commands::start_meeting_recording(
            Arc::clone(&state),
            "Last writer fixture".into(),
            None,
            souffle_lib::progress::ProgressChannel::new(|_| {}),
        ))
        .unwrap();
        let (meeting_id, last_writer) = {
            let accumulator = state.meeting_accumulator.lock().unwrap();
            let meeting = accumulator.as_ref().unwrap();
            (meeting.id.clone(), meeting.write_lease.clone().unwrap())
        };
        let souffle_lib::state_machine::AppStateMachine::RecordingMeeting { session_id, .. } =
            state.current_machine_state().unwrap()
        else {
            panic!("fixture must be recording");
        };
        audio_tx
            .send(souffle_lib::audio::AudioMessage::EndOfStream { session_id })
            .unwrap();
        actor.stop_session(Duration::from_secs(5)).unwrap();
        state.meeting_accumulator.lock().unwrap().take();
        commands_rx.try_iter().for_each(drop);
        *state.machine.lock().unwrap() =
            souffle_lib::state_machine::AppStateMachine::Ready { profile };

        window.set_active_meeting_id(meeting_id.into());
        super::action_guards::refresh(&window);
        settle();
        let delete = window
            .root_element()
            .query_descendants()
            .match_predicate(|element| {
                element.accessible_label().is_some_and(|label| {
                    label == "Supprimer la réunion" || label == "Delete meeting"
                })
            })
            .find_first()
            .expect("detail delete action");
        assert_eq!(delete.accessible_enabled(), Some(false));
        let (events_tx, events_rx) = crossbeam_channel::unbounded();
        set_sink(events_tx);
        std::thread::spawn(move || drop(last_writer))
            .join()
            .unwrap();
        let notification =
            std::iter::from_fn(|| events_rx.recv_timeout(Duration::from_secs(5)).ok())
                .find(|action| *action == NativeAction::MeetingDeletePermissionsChanged)
                .expect("final writer release must notify the UI");
        super::dispatch_native_action(
            &window,
            &state,
            &StartupPresentationGate::new(),
            notification,
        );
        settle();
        assert_eq!(delete.accessible_enabled(), Some(true));
    }

    #[test]
    fn quit_during_a_meeting_waits_for_confirmation() {
        let window = test_window();
        let directory = tempfile::tempdir().unwrap();
        let db = Arc::new(
            souffle_lib::db::Database::open(&directory.path().join("fixture.db")).unwrap(),
        );
        let (_audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let actor = souffle_lib::pipeline::EngineActorHandle::spawn(
            audio_rx,
            Arc::new(AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(|_| Err("No engine in quit fixture".into())),
        )
        .unwrap();
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        let state = Arc::new(AppState::new(
            cmd_tx,
            Arc::new(actor),
            db,
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ));
        let cache = SettingsCache::with_observed(&window, AppSettings::default());
        let io = SettingsIoCoordinator::with_functions(
            cache,
            || Ok(AppSettings::default()),
            || Ok(AppSettings::default()),
            |settings| SettingsSaveOutcome::Observed {
                settings: Box::new(settings),
                result: Ok(()),
            },
            |_| panic!("quit must not save autostart"),
        );
        let quits = Rc::new(Cell::new(0));
        let counted = quits.clone();
        super::wire_quit(
            &window,
            Arc::clone(&state),
            io,
            Rc::new(move || counted.set(counted.get() + 1)),
        );

        *state.machine.lock().unwrap() =
            souffle_lib::state_machine::AppStateMachine::RecordingMeeting {
                profile: souffle_lib::engine::default_transcription_profile(),
                session_id: 1,
                meeting_id: "active".into(),
            };
        window.invoke_settings_quit_requested();
        assert_eq!(quits.get(), 0);
        assert!(window.get_quit_confirmation_open());
        window.invoke_settings_quit_requested();
        assert_eq!(quits.get(), 0, "a second Quit must not bypass the dialog");

        use i_slint_backend_testing::ElementRoot;
        let press = |labels: [&'static str; 2]| {
            slint::platform::update_timers_and_animations();
            let button = window
                .root_element()
                .query_descendants()
                .match_predicate(move |element| {
                    element
                        .accessible_label()
                        .is_some_and(|label| labels.contains(&label.as_str()))
                })
                .find_first()
                .expect("quit confirmation action");
            assert_eq!(button.accessible_enabled(), Some(true));
            button.invoke_accessible_default_action();
        };
        press(["Continuer l'enregistrement", "Keep recording"]);
        assert!(!window.get_quit_confirmation_open());
        assert_eq!(quits.get(), 0, "cancelling keeps the meeting recording");

        window.invoke_settings_quit_requested();
        press(["Arrêter et quitter", "Stop and quit"]);
        assert!(!window.get_quit_confirmation_open());
        assert_eq!(quits.get(), 1);

        *state.machine.lock().unwrap() =
            souffle_lib::state_machine::AppStateMachine::RecordingDictation {
                profile: souffle_lib::engine::default_transcription_profile(),
                session_id: 2,
            };
        window.invoke_settings_quit_requested();
        assert_eq!(quits.get(), 2);
        assert!(!window.get_quit_confirmation_open());
    }

    #[test]
    fn forbidden_delete_callbacks_preserve_player_timer_model_and_navigation() {
        let window = test_window();
        let directory = tempfile::tempdir().unwrap();
        let db = Arc::new(
            souffle_lib::db::Database::open(&directory.path().join("fixture.db")).unwrap(),
        );
        let (_audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let actor = souffle_lib::pipeline::EngineActorHandle::spawn(
            audio_rx,
            Arc::new(AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(|_| Err("No engine in delete handler fixture".into())),
        )
        .unwrap();
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        let mut state = AppState::new(
            cmd_tx,
            Arc::new(actor),
            db,
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        );
        state.recordings_root = directory.path().join("recordings");
        let state = Arc::new(state);
        let player = Rc::new(RefCell::new(None));
        let timer = Rc::new(RefCell::new(Some(slint::Timer::default())));
        let transcript = Rc::new(RefCell::new(Some(TranscriptState::default())));
        wire_meeting_detail_delete(
            &window,
            Arc::clone(&state),
            player.clone(),
            timer.clone(),
            transcript.clone(),
        );
        wire_timeline_item_removed(&window, Arc::clone(&state));
        let model = Rc::new(slint::VecModel::from(vec![TimelineDayGroup::default()]));
        window.set_timeline_groups(slint::ModelRc::from(model.clone()));
        window.set_active_meeting_id("active".into());
        window.set_meeting_detail_title("Existing title".into());
        window.set_meeting_detail_delete_error("Existing error".into());
        window.set_expanded_dictation_id("existing-dictation".into());
        // Borrowing these cells makes an attempted stop/drop fail immediately,
        // even with no hardware-backed AudioPlayer loaded in this fixture.
        let _player_borrow = player.borrow();
        let _timer_borrow = timer.borrow();
        let _transcript_borrow = transcript.borrow();
        for machine in [
            souffle_lib::state_machine::AppStateMachine::RecordingMeeting {
                profile: souffle_lib::engine::default_transcription_profile(),
                session_id: 1,
                meeting_id: "active".into(),
            },
            souffle_lib::state_machine::AppStateMachine::Stopping {
                profile: souffle_lib::engine::default_transcription_profile(),
                was_recording: souffle_lib::state_machine::RecordingKind::Meeting {
                    meeting_id: "active".into(),
                },
            },
        ] {
            *state.machine.lock().unwrap() = machine;
            window.invoke_meeting_detail_delete();
            window.invoke_timeline_item_removed(TimelineKind::Meeting, "active".into());
            assert_eq!(window.get_active_meeting_id(), "active");
            assert_eq!(window.get_meeting_detail_title(), "Existing title");
            assert_eq!(window.get_meeting_detail_delete_error(), "Existing error");
            assert_eq!(window.get_expanded_dictation_id(), "existing-dictation");
            let actual = window.get_timeline_groups();
            assert!(std::ptr::eq(
                model.as_ref(),
                actual
                    .as_any()
                    .downcast_ref::<slint::VecModel<TimelineDayGroup>>()
                    .unwrap()
            ));
            // A refresh keeps the model and changes its rows.
            assert_eq!(model.row_count(), 1);
            assert!(timer.borrow().is_some());
            assert!(transcript.borrow().is_some());
        }
    }

    #[test]
    fn a_meeting_can_be_resumed_for_an_hour_after_it_stopped() {
        let now = chrono::Utc::now();
        let minutes_ago = |m| Some(now - chrono::Duration::minutes(m));

        // Interrupted (never stopped): always resumable.
        assert!(meeting_can_resume(None, now, false));
        assert!(meeting_can_resume(minutes_ago(0), now, false));
        assert!(meeting_can_resume(minutes_ago(59), now, false));
        assert!(meeting_can_resume(minutes_ago(60), now, false));
        assert!(!meeting_can_resume(minutes_ago(61), now, false));
        assert!(!meeting_can_resume(minutes_ago(24 * 60), now, false));
    }

    // SOU-295: a night asleep must not take away the resume of the meeting
    // the sleep stopped.
    #[test]
    fn the_meeting_the_sleep_stopped_stays_resumable_past_the_hour() {
        let now = chrono::Utc::now();
        let overnight = Some(now - chrono::Duration::hours(9));
        assert!(!meeting_can_resume(overnight, now, false));
        assert!(meeting_can_resume(overnight, now, true));
    }

    #[test]
    fn a_rejected_shortcut_is_not_committed_by_the_next_successful_save() {
        let initial = ShortcutSettings {
            toggle: "CommandOrControl+Space".into(),
            push_to_talk: "".into(),
        };
        let cache = Rc::new(RefCell::new(Some(initial.clone())));

        assert_eq!(
            persist_shortcut_candidate(
                &cache,
                ShortcutField::Toggle,
                "CommandOrControl+Shift+Space".into(),
                |_| Err("registration failed".into()),
            ),
            Err("registration failed".to_string())
        );
        assert_eq!(cache.borrow().as_ref(), Some(&initial));

        let persisted: Rc<RefCell<Option<ShortcutSettings>>> = Rc::default();
        let persisted_sink = persisted.clone();
        let committed = persist_shortcut_candidate(
            &cache,
            ShortcutField::Ptt,
            "Alt+Space".into(),
            move |candidate| {
                *persisted_sink.borrow_mut() = Some(candidate);
                Ok::<(), String>(())
            },
        )
        .unwrap()
        .expect("cached shortcuts disappeared");

        assert_eq!(committed.toggle, initial.toggle);
        assert_eq!(committed.push_to_talk, "Alt+Space");
        assert_eq!(persisted.borrow().as_ref(), Some(&committed));
        assert_eq!(cache.borrow().as_ref(), Some(&committed));
    }

    // SOU-296: the idle view shows "Reformulation…" while at least one
    // stopped dictation is still being polished, and only then.
    #[test]
    fn the_idle_view_shows_finalizing_until_the_last_polish_ends() {
        let window = test_window();
        let before = DICTATIONS_FINALIZING.load(Ordering::Acquire);
        assert_eq!(before, 0);

        DICTATIONS_FINALIZING.fetch_add(2, Ordering::AcqRel);
        sync_dictation_finalizing(&window);
        assert!(window.get_dictation_finalizing());

        DICTATIONS_FINALIZING.fetch_sub(1, Ordering::AcqRel);
        sync_dictation_finalizing(&window);
        assert!(window.get_dictation_finalizing());

        DICTATIONS_FINALIZING.fetch_sub(1, Ordering::AcqRel);
        sync_dictation_finalizing(&window);
        assert!(!window.get_dictation_finalizing());
    }

    // SOU-307: an older runtime refresh that finishes after a newer one must
    // not write its stale phase (idle unload: Unloading read landing last).
    #[test]
    fn only_the_newest_model_refresh_may_write_the_window() {
        let first = begin_model_refresh();
        let second = begin_model_refresh();

        assert!(!is_latest_model_refresh(first));
        assert!(is_latest_model_refresh(second));
    }

    #[test]
    fn late_model_status_and_error_cannot_publish_after_a_new_pick() {
        for response in [
            Ok(TranscriptionRuntimePhase::LoadRequired),
            Err("old error".into()),
        ] {
            let revision = Cell::new(1);
            let result = run_current_model_task(
                || Ok(revision.get() == 1),
                || {
                    // The native check completes after the UI has accepted a
                    // new pick, even if its Settings save is still pending.
                    revision.set(2);
                    response
                },
            );
            assert_eq!(result, Ok(None));
        }

        let started = Cell::new(false);
        let result = run_current_model_task(
            || Ok(false),
            || {
                started.set(true);
                Ok(())
            },
        );
        assert_eq!(result, Ok(None));
        assert!(!started.get(), "an obsolete download/load must not start");

        // A current failure still reaches the UI; the guard is not an error sink.
        assert_eq!(
            run_current_model_task(|| Ok(true), || Err::<(), _>("current error".into())),
            Err("current error".into())
        );
    }

    #[test]
    fn model_transition_checks_all_profile_ids_and_late_canonical_changes() {
        let settings = AppSettings::default();
        let selection = souffle_lib::engine::TranscriptionProfileSelection {
            engine_id: settings.transcription_engine_id.clone(),
            model_id: settings.transcription_model_id.clone(),
            backend_id: settings.transcription_backend_id.clone(),
        };
        assert!(model_selection_matches_settings(&selection, &settings));

        let mut other_engine = settings.clone();
        other_engine.transcription_engine_id.push_str("-other");
        let mut other_model = settings.clone();
        other_model.transcription_model_id.push_str("-other");
        let mut other_backend = settings.clone();
        other_backend.transcription_backend_id.push_str("-other");
        for changed in [other_engine, other_model, other_backend] {
            assert!(!model_selection_matches_settings(&selection, &changed));
            let canonical = RefCell::new(settings.clone());
            let result = run_current_model_task(
                || {
                    Ok(model_selection_matches_settings(
                        &selection,
                        &canonical.borrow(),
                    ))
                },
                || {
                    *canonical.borrow_mut() = changed;
                    Ok(TranscriptionRuntimePhase::Ready)
                },
            );
            assert_eq!(result, Ok(None));
        }
    }

    #[test]
    fn the_hud_only_invites_to_speak_when_capture_runs_during_the_load() {
        use souffle_lib::app_events::PillHoldKind;
        assert_eq!(
            super::dictation_start_hold(false, false),
            PillHoldKind::Starting,
            "a loaded model shows no loading message"
        );
        assert_eq!(
            super::dictation_start_hold(true, true),
            PillHoldKind::LoadingModelListening
        );
        assert_eq!(
            super::dictation_start_hold(true, false),
            PillHoldKind::LoadingModel
        );
    }

    /// SOU-039: a take shorter than half a second that heard nothing gets
    /// the pill's nudge; any heard word is pasted instead.
    #[test]
    fn only_a_short_take_with_nothing_heard_is_too_short() {
        use super::{DICTATION_TOO_SHORT, dictation_too_short};
        let short = DICTATION_TOO_SHORT - Duration::from_millis(1);
        assert!(dictation_too_short(Duration::from_millis(300), ""));
        assert!(dictation_too_short(short, "  \n"));
        assert!(!dictation_too_short(short, "Oui"));
        assert!(!dictation_too_short(DICTATION_TOO_SHORT, ""));
        assert!(!dictation_too_short(Duration::from_secs(4), ""));
    }

    /// SOU-355 AC1, AC4: every refused start reaches the pill with its own
    /// reason, and Home and the log still get the error itself.
    #[test]
    fn a_dictation_that_cannot_start_gives_the_pill_its_reason_and_home_the_error() {
        use souffle_lib::app_events::DictationFailure as Failure;
        use souffle_lib::state_machine::{AppStateMachine, ErrorRecovery, FailureSource};

        let failed = |source| AppStateMachine::Error {
            source,
            message: "raw diagnostic".into(),
            recovery: ErrorRecovery::RetryFromIdle,
        };
        for (error, machine, expected) in [
            (
                "MODEL_NOT_DOWNLOADED",
                AppStateMachine::Idle,
                Failure::ModelMissing,
            ),
            (
                "MODEL_PREPARING",
                AppStateMachine::Idle,
                Failure::ModelNotReady,
            ),
            ("MODEL_ERROR", AppStateMachine::Idle, Failure::ModelFailed),
            (
                "MICROPHONE_DENIED",
                AppStateMachine::Idle,
                Failure::MicrophoneDenied,
            ),
            (
                "AUDIO_CAPTURE_GONE",
                AppStateMachine::Idle,
                Failure::MicrophoneUnavailable,
            ),
            (
                "raw diagnostic",
                failed(FailureSource::Model),
                Failure::ModelFailed,
            ),
            (
                "raw diagnostic",
                failed(FailureSource::AudioCapture),
                Failure::MicrophoneUnavailable,
            ),
            ("raw diagnostic", AppStateMachine::Idle, Failure::Unknown),
        ] {
            let said = Cell::new(None);
            let result = super::report_dictation_start(
                Err(error.into()),
                || Ok(machine),
                |failure| said.set(Some(failure)),
            );
            assert_eq!(said.get(), Some(expected), "{error}");
            assert_eq!(result, Err(error.to_string()));
        }
        assert_eq!(
            super::report_dictation_start(
                Ok(()),
                || panic!("a start that worked is not looked into"),
                |_| panic!("a start that worked has no reason to give"),
            ),
            Ok(())
        );
    }

    /// SOU-355 AC1: push-to-talk released before the capture gave up on a
    /// stuck microphone. A failed session said its reason already.
    #[test]
    fn a_take_whose_microphone_never_answered_is_not_silently_empty() {
        use souffle_lib::audio::capture::{MicStallKind, MicStallNotice};
        use souffle_lib::state_machine::AppStateMachine;

        let dictating = AppStateMachine::RecordingDictation {
            profile: Default::default(),
            session_id: 1,
        };
        let stalled = MicStallNotice {
            kind: MicStallKind::TimedOut,
            device_name: "Dock Mic".into(),
        };
        let silent = super::microphone_never_answered;
        assert!(silent(&dictating, " ", Some(&stalled)));
        assert!(!silent(&dictating, "Oui", Some(&stalled)));
        assert!(!silent(&dictating, "", None));
        assert!(!silent(&AppStateMachine::Idle, "", Some(&stalled)));
    }

    fn participants_fixture() -> (Arc<AppState>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(souffle_lib::db::Database::open(&dir.path().join("fixture.db")).unwrap());
        let started_at: chrono::DateTime<chrono::Utc> = "2026-03-02T10:00:00Z".parse().unwrap();
        let meeting = |id: &str, participants| souffle_lib::transcript::MeetingTranscript {
            id: id.into(),
            title: "Réunion".into(),
            started_at,
            ended_at: Some(started_at),
            duration_seconds: 90.,
            transcription_profile: Default::default(),
            recording_sessions: vec![],
            segments: vec![],
            summary: Some("Résumé".into()),
            summary_is_stale: false,
            summary_model: None,
            summary_generated_at: None,
            structured_summary: None,
            compact_transcript: None,
            edited_transcript: None,
            notes: None,
            calendar_event_id: None,
            participants,
            system_audio: None,
        };
        db.save_meeting(&meeting(
            "earlier",
            vec![souffle_lib::transcript::MeetingParticipant {
                name: "Damien Goehrig".into(),
                email: Some("damien@corp.com".into()),
                is_organizer: true,
                is_current_user: false,
            }],
        ))
        .unwrap();
        db.save_meeting(&meeting("opened", vec![])).unwrap();
        let (_audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let actor = souffle_lib::pipeline::EngineActorHandle::spawn(
            audio_rx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(|_| Err("No engine needed by participants fixture".into())),
        )
        .unwrap();
        let (command_tx, _command_rx) = crossbeam_channel::unbounded();
        let state = Arc::new(AppState::new(
            command_tx,
            Arc::new(actor),
            db,
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ));
        (state, dir)
    }

    // SOU-316 AC2/AC3/AC4: the detail's editor suggests a name from an
    // earlier meeting despite the typo, adds it or a free name, removes one,
    // and each change is in the database.
    #[test]
    fn the_detail_participants_editor_suggests_adds_and_removes() {
        let window = test_window();
        let (state, _dir) = participants_fixture();
        crate::participants_ui::wire(&window, &state);
        window.set_active_meeting_id("opened".into());
        window.set_meeting_detail_summary("Résumé".into());
        window.set_meeting_detail_participants_editing(true);
        crate::participants_ui::show_detail(&window, &[]);
        assert!(window.get_meeting_detail_participants_editing());
        crate::participants_ui::close_detail_editor(&window);
        assert!(!window.get_meeting_detail_participants_editing());

        window.invoke_meeting_detail_participant_query_changed("gorig".into());
        let suggestions = window.get_meeting_detail_participant_suggestions();
        assert_eq!(suggestions.row_count(), 1);
        let suggestion = suggestions.row_data(0).unwrap();
        assert_eq!(suggestion.name, "Damien Goehrig");
        assert_eq!(suggestion.email, "damien@corp.com");

        window.invoke_meeting_detail_participant_add_requested(suggestion.name);
        window.invoke_meeting_detail_participant_add_requested("Nouvelle Venue".into());
        let shown = window.get_meeting_detail_participants();
        assert_eq!(shown.row_count(), 2);
        assert_eq!(shown.row_data(1).unwrap().name, "Nouvelle Venue");
        assert!(window.get_meeting_detail_summary_is_stale());

        window.invoke_meeting_detail_participant_remove_requested(0, "Damien Goehrig".into());
        let stored = state.db.load_meeting("opened").unwrap();
        assert_eq!(stored.participants.len(), 1);
        assert_eq!(stored.participants[0].name, "Nouvelle Venue");
        assert!(stored.summary_is_stale);
        assert_eq!(window.get_meeting_detail_participants().row_count(), 1);
    }

    // SOU-316 AC3: in the window itself, the editor opens on its button,
    // typing asks for suggestions, and a click on one adds it and empties
    // the field for the next name.
    #[test]
    fn a_clicked_suggestion_is_added_and_the_field_is_emptied() {
        use i_slint_backend_testing::ElementHandle;
        let window = test_window();
        let (state, _dir) = participants_fixture();
        crate::participants_ui::wire(&window, &state);
        window.set_active_meeting_id("opened".into());
        crate::participants_ui::show_detail(&window, &[]);
        crate::typography::initialize(&window).unwrap();
        let adapter = TEST_SOFTWARE_WINDOW
            .with(|slot| slot.borrow().clone())
            .unwrap();
        window
            .window()
            .set_size(slint::PhysicalSize::new(1040, 1200));
        let render = || {
            for _ in 0..3 {
                slint::platform::update_timers_and_animations();
                crate::test_frames::draw(&adapter);
            }
        };
        let element = |id: &str| {
            render();
            ElementHandle::find_by_element_id(&window, id)
                .next()
                .unwrap_or_else(|| panic!("no element {id}"))
        };

        element("ParticipantsEditor::add-button").invoke_accessible_default_action();
        assert!(window.get_meeting_detail_participants_editing());
        element("ParticipantsEditor::field").set_accessible_value("gorig");
        assert_eq!(
            window
                .get_meeting_detail_participant_suggestions()
                .row_count(),
            1
        );

        render();
        ElementHandle::find_by_accessible_label(&window, "Damien Goehrig · damien@corp.com")
            .next()
            .expect("the suggestion is offered")
            .invoke_accessible_default_action();
        let shown = window.get_meeting_detail_participants();
        assert_eq!(shown.row_count(), 1);
        assert_eq!(shown.row_data(0).unwrap().name, "Damien Goehrig");
        assert_eq!(
            element("ParticipantsEditor::field").accessible_value(),
            Some("".into())
        );
        assert_eq!(
            window
                .get_meeting_detail_participant_suggestions()
                .row_count(),
            0
        );

        ElementHandle::find_by_element_type_name(&window, "KitChip")
            .next()
            .expect("the participant can be removed")
            .invoke_accessible_default_action();
        assert_eq!(window.get_meeting_detail_participants().row_count(), 0);
    }

    // SOU-316 AC1: the live editor shows the participants of the meeting
    // being recorded and adds to its accumulator, which the stop saves.
    #[test]
    fn the_live_participants_editor_follows_the_meeting_being_recorded() {
        use souffle_lib::engine::default_transcription_profile;
        let window = test_window();
        let (state, _dir) = participants_fixture();
        crate::participants_ui::wire(&window, &state);
        window.invoke_live_participant_add_requested("Personne".into());
        assert_eq!(window.get_live_participants().row_count(), 0);

        *state.machine.lock().unwrap() =
            souffle_lib::state_machine::AppStateMachine::RecordingMeeting {
                profile: default_transcription_profile(),
                session_id: 1,
                meeting_id: "opened".into(),
            };
        *state.meeting_accumulator.lock().unwrap() = Some(souffle_lib::state::MeetingAccumulator {
            write_lease: None,
            id: "opened".into(),
            title: "Réunion".into(),
            existing_segments: vec![],
            new_segments: vec![],
            recording_sessions: vec![],
            session_started_at: chrono::Utc::now(),
            transcription_profile: default_transcription_profile(),
            summary: None,
            summary_is_stale: false,
            summary_model: None,
            summary_generated_at: None,
            structured_summary: None,
            notes: None,
            calendar_event_id: None,
            participants: vec![souffle_lib::transcript::MeetingParticipant {
                name: "Alice Martin".into(),
                email: None,
                is_organizer: true,
                is_current_user: false,
            }],
            persisted_new_count: 0,
        });
        crate::participants_ui::state_changed(&window, &state);
        assert_eq!(window.get_live_participants().row_count(), 1);

        window.invoke_live_participant_add_requested("damien goehrig".into());
        let live = window.get_live_participants();
        assert_eq!(live.row_count(), 2);
        assert_eq!(live.row_data(1).unwrap().name, "Damien Goehrig");
        let accumulator = state.meeting_accumulator.lock().unwrap();
        assert_eq!(accumulator.as_ref().unwrap().participants.len(), 2);
        drop(accumulator);

        crate::participants_ui::clear_live(&window);
        assert_eq!(window.get_live_participants().row_count(), 0);
    }

    // SOU-258 AC1/AC3: the recording view is up on the click, in its
    // "starting" state, before the start command has returned.
    #[test]
    fn a_start_shows_the_recording_view_at_once_in_its_starting_state() {
        let window = test_window();
        let live_state: LiveTranscriptState = Arc::new(Mutex::new(LiveTranscript::new()));
        let pending_stop = std::sync::atomic::AtomicBool::new(true);
        window.set_live_notes("previous meeting".into());
        window.set_live_elapsed_offset_seconds(42);
        window.set_recording_stop_pending(true);

        show_recording_starting(
            &window,
            &live_state,
            RecordingMode::Meeting,
            &pending_stop,
            no_autosave(),
        );

        assert_eq!(window.get_recording_mode(), RecordingMode::Meeting);
        assert!(window.get_recording_starting());
        assert_eq!(window.get_live_notes(), "");
        assert_eq!(window.get_live_elapsed_offset_seconds(), 0);
        // A stale deferred stop from an earlier start never leaks into this one.
        assert!(!pending_stop.load(std::sync::atomic::Ordering::Acquire));
        assert!(!window.get_recording_stop_pending());
    }

    #[test]
    fn recording_start_cancels_learning_before_changing_the_view() {
        let window = test_window();
        let live_state: LiveTranscriptState = Arc::new(Mutex::new(LiveTranscript::new()));
        let pending_stop = std::sync::atomic::AtomicBool::new(false);
        window.set_live_notes("old recording".into());
        let generation = std::sync::atomic::AtomicU64::new(1);

        show_recording_starting_with_cancel(
            &window,
            &live_state,
            RecordingMode::Meeting,
            &pending_stop,
            no_autosave(),
            || {
                assert!(!window.get_recording_starting());
                assert_eq!(window.get_live_notes(), "old recording");
                generation.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            },
        );

        assert_eq!(generation.load(std::sync::atomic::Ordering::Acquire), 2);
        assert!(window.get_recording_starting());
    }

    #[test]
    fn a_failed_start_returns_to_idle_and_a_successful_one_stays_live() {
        let window = test_window();
        let live_state: LiveTranscriptState = Arc::new(Mutex::new(LiveTranscript::new()));
        let pending_stop = std::sync::atomic::AtomicBool::new(false);

        show_recording_starting(
            &window,
            &live_state,
            RecordingMode::Dictation,
            &pending_stop,
            no_autosave(),
        );
        // A Stop clicked during the start dims the button (SOU-258)...
        window.set_recording_stop_pending(true);
        assert_eq!(
            settle_recording_start(&window, Err("Model not loaded".into())),
            Err("Model not loaded".to_string())
        );
        assert_eq!(window.get_recording_mode(), RecordingMode::Idle);
        assert!(!window.get_recording_starting());
        // ...and a failed start never leaves it dimmed for the next one.
        assert!(!window.get_recording_stop_pending());

        show_recording_starting(
            &window,
            &live_state,
            RecordingMode::Dictation,
            &pending_stop,
            no_autosave(),
        );
        assert_eq!(settle_recording_start(&window, Ok(())), Ok(()));
        assert_eq!(window.get_recording_mode(), RecordingMode::Dictation);
        assert!(!window.get_recording_starting());
    }

    fn no_autosave() -> LiveNotesAutosave {
        Box::new(|_, _| {})
    }

    // SOU-281 AC1/AC2: the level meter, system-audio label and notes
    // autosave timers exist only between a start and the return to Idle,
    // failed start included, and the Idle view keeps no stale level/label.
    #[test]
    fn recording_timers_run_only_while_a_recording_is_on_screen() {
        let window = test_window();
        let live_state: LiveTranscriptState = Arc::new(Mutex::new(LiveTranscript::new()));
        let pending_stop = std::sync::atomic::AtomicBool::new(false);
        assert!(!recording_timers_armed());

        window.set_audio_level(0.7);
        show_recording_starting(
            &window,
            &live_state,
            RecordingMode::Meeting,
            &pending_stop,
            no_autosave(),
        );
        assert!(recording_timers_armed());
        // A new recording's meter starts from silence, not the last level.
        assert_eq!(window.get_audio_level(), 0.0);

        assert!(settle_recording_start(&window, Err("Model not loaded".into())).is_err());
        assert!(!recording_timers_armed());

        show_recording_starting(
            &window,
            &live_state,
            RecordingMode::Meeting,
            &pending_stop,
            no_autosave(),
        );
        assert_eq!(settle_recording_start(&window, Ok(())), Ok(()));
        assert!(recording_timers_armed());
        window.set_audio_level(0.4);
        window.set_live_system_audio(LiveSystemAudio::Active);

        set_recording_idle(&window);
        assert!(!recording_timers_armed());
        assert_eq!(window.get_recording_mode(), RecordingMode::Idle);
        assert_eq!(window.get_audio_level(), 0.0);
        assert_eq!(window.get_live_system_audio(), LiveSystemAudio::Pending);
    }

    // SOU-282: listeners (the `window-visible` property, the permission
    // poll) hear each real visibility change once; repeats of the current
    // value - winit re-sending `Occluded`, a show of a shown window - are
    // dropped. The shared cell follows every change.
    #[test]
    fn window_activity_notifies_only_real_visibility_changes() {
        let activity = WindowActivity::new();
        let cell = activity.visible_cell();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&seen);
        activity.subscribe(move |visible| sink.borrow_mut().push(visible));

        assert!(cell.get());
        activity.set_visible(true);
        activity.set_visible(false);
        activity.set_visible(false);
        assert!(!cell.get());
        activity.set_visible(true);
        assert!(cell.get());
        assert_eq!(*seen.borrow(), vec![false, true]);
    }

    // A push-to-talk release (or tray Stop) during the start is replayed
    // once, after the session exists - not lost, and not replayed twice.
    #[test]
    fn a_stop_during_the_start_is_replayed_once_the_start_settles() {
        let window = test_window();
        let stops = Rc::new(Cell::new(0));
        let counter = stops.clone();
        window.on_stop_requested(move || counter.set(counter.get() + 1));
        let pending_stop = std::sync::atomic::AtomicBool::new(false);

        replay_pending_stop(&window, &pending_stop);
        assert_eq!(stops.get(), 0);

        pending_stop.store(true, std::sync::atomic::Ordering::Release);
        replay_pending_stop(&window, &pending_stop);
        replay_pending_stop(&window, &pending_stop);
        assert_eq!(stops.get(), 1);
    }

    #[test]
    fn closing_settings_cancels_the_pending_modifier_before_a_same_turn_reopen() {
        let window = test_window();
        let modifier = Rc::new(RefCell::new(Some("Shift".to_owned())));
        super::wire_settings_capture_cancel(&window, modifier.clone());
        let weak = window.as_weak();
        window.on_settings_closed(move || {
            let window = weak.unwrap();
            assert_eq!(window.get_settings_recording_field(), ShortcutField::None);
            assert_eq!(
                window
                    .global::<slint_kit::ui::KitFieldService>()
                    .get_shortcut_session(),
                0
            );
            window.set_settings_open(true);
        });
        window.set_settings_open(true);
        window.set_settings_recording_field(ShortcutField::Toggle);
        let fields = window.global::<slint_kit::ui::KitFieldService>();
        let ticket = fields.invoke_begin_shortcut_session();
        window.invoke_close_settings();
        assert!(window.get_settings_open());
        assert!(modifier.borrow().is_none());
        assert_ne!(ticket, fields.invoke_begin_shortcut_session());
    }

    // SOU-226 AC2: a save-error banner from a closed Settings session must
    // not resurface just because Settings is reopened without any new save
    // attempt.
    #[test]
    fn reopening_settings_clears_a_stale_save_error_banner() {
        let window = test_window();
        window.set_settings_save_error("previous session's error".into());
        window.set_settings_save_error_unavailable(true);

        reset_stale_save_error(&window);

        assert_eq!(window.get_settings_save_error(), "");
        assert!(!window.get_settings_save_error_unavailable());
    }

    // SOU-231 AC2/AC3: the shared geometry-capture helper converts the
    // physical size to logical pixels by rounding (a 2x scale over an odd
    // physical size would truncate to 500x300 instead of 501x301) and the
    // rounded value is what actually reaches the settings save.
    #[test]
    fn accepted_window_close_saves_geometry_and_expires_capture_across_immediate_show() {
        let window = test_window();
        let cache = SettingsCache::with_observed(&window, AppSettings::default());
        let durable = Arc::new(Mutex::new(AppSettings::default()));
        let save_state = Arc::clone(&durable);
        let io = SettingsIoCoordinator::with_functions(
            cache,
            || Ok(AppSettings::default()),
            || Ok(AppSettings::default()),
            move |settings| {
                *save_state.lock().unwrap() = settings.clone();
                SettingsSaveOutcome::Observed {
                    settings: Box::new(settings),
                    result: Ok(()),
                }
            },
            |settings| SettingsSaveOutcome::Observed {
                settings: Box::new(settings),
                result: Ok(()),
            },
        );
        window
            .window()
            .dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor: 2.0 });
        window
            .window()
            .set_size(slint::PhysicalSize::new(1001, 601));

        window.show().unwrap();
        super::wire_main_window_close(&window, io.clone());
        let fields = window.global::<slint_kit::ui::KitFieldService>();
        let ticket = fields.invoke_begin_shortcut_session();
        assert!(ticket > 0);
        window
            .window()
            .dispatch_event(slint::platform::WindowEvent::CloseRequested);
        assert!(!window.window().is_visible());
        super::show_main_window(&window).unwrap();
        assert!(window.window().is_visible());
        assert_eq!(fields.get_shortcut_session(), 0);
        assert_ne!(fields.invoke_begin_shortcut_session(), ticket);

        let deadline = Instant::now() + Duration::from_secs(1);
        while !io.is_idle_for_test() {
            io.drain_for_test();
            assert!(Instant::now() < deadline, "geometry save did not settle");
            std::thread::yield_now();
        }
        let saved = durable.lock().unwrap();
        assert_eq!(saved.window_width, 501, "1001px / 2.0 must round to 501");
        assert_eq!(saved.window_height, 301, "601px / 2.0 must round to 301");
    }

    #[test]
    fn summary_refresh_accepts_only_the_latest_generation() {
        let state = SummaryRefreshState::new(Rc::new(RefCell::new(None)));
        let url_a = state.begin();
        let url_b = state.begin();

        assert!(!state.accepts(url_a));
        assert!(state.accepts(url_b));

        let _ = state.invalidate();
        assert!(!state.accepts(url_b));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn final_executable_can_resolve_the_swift_concurrency_runtime() {
        // A linker argument emitted by souffle_lib's build script does not
        // reach this binary. Inspect the linked executable, not a source string:
        // losing this rpath made FoundationModels abort on TaskPriority metadata.
        let output = std::process::Command::new("/usr/bin/otool")
            .arg("-l")
            .arg(std::env::current_exe().expect("test executable"))
            .output()
            .expect("inspect Mach-O load commands");
        assert!(output.status.success());
        let commands = String::from_utf8(output.stdout).expect("Mach-O command text");
        assert!(commands.split("Load command ").any(|command| {
            command.contains("cmd LC_RPATH") && command.contains("path /usr/lib/swift (offset ")
        }));
    }

    #[test]
    fn failed_finalization_retains_text_but_cancel_always_discards_it() {
        assert_eq!(
            dictation_transcript_disposition(DictationEndIntent::Finalize, true),
            DictationTranscriptDisposition::Clear
        );
        assert_eq!(
            dictation_transcript_disposition(DictationEndIntent::Finalize, false),
            DictationTranscriptDisposition::RetainForRecovery
        );
        assert_eq!(
            dictation_transcript_disposition(DictationEndIntent::Cancel, true),
            DictationTranscriptDisposition::Clear
        );
        assert_eq!(
            dictation_transcript_disposition(DictationEndIntent::Cancel, false),
            DictationTranscriptDisposition::Clear
        );
        for succeeded in [true, false] {
            assert_eq!(
                dictation_transcript_disposition(DictationEndIntent::Interrupted, succeeded),
                DictationTranscriptDisposition::RetainForRecovery
            );
        }
    }

    #[test]
    fn every_live_reset_preserves_the_independent_recovery_buffer() {
        // me/them speaker buffers were moved to LiveTranscript (SOU-237);
        // DictationTextBuffers now only holds the dictation-path flat buffers.
        let reset = reset_live_buffers(DictationTextBuffers {
            live: "new live dictation".into(),
            tentative: "partial".into(),
            recovery: "older recoverable draft".into(),
        });
        assert!(reset.live.is_empty());
        assert!(reset.tentative.is_empty());
        assert_eq!(reset.recovery, "older recoverable draft");
        assert_eq!(
            merge_recovery_text(&reset.recovery, "second failed dictation"),
            "older recoverable draft\n\n——\n\nsecond failed dictation"
        );
    }

    #[test]
    fn onboarding_finishes_only_after_a_committed_settings_outcome() {
        let committed = Rc::new(Cell::new(false));
        let retained_message = Rc::new(RefCell::new(None));
        let committed_flag = committed.clone();
        let retained = retained_message.clone();
        settle_onboarding_completion(
            &SettingsSaveOutcome::Observed {
                settings: Box::new(AppSettings::default()),
                result: Err(SettingsSaveError::NotCommitted {
                    message: "database unavailable".into(),
                }),
            },
            move || committed_flag.set(true),
            move |message| *retained.borrow_mut() = Some(message),
        );
        assert!(!committed.get());
        assert_eq!(
            retained_message.borrow().as_deref(),
            Some("database unavailable")
        );

        let committed = Rc::new(Cell::new(false));
        let retained = Rc::new(Cell::new(false));
        let committed_flag = committed.clone();
        let retained_flag = retained.clone();
        settle_onboarding_completion(
            &SettingsSaveOutcome::Observed {
                settings: Box::new(AppSettings::default()),
                result: Ok(()),
            },
            move || committed_flag.set(true),
            move |_| retained_flag.set(true),
        );
        assert!(committed.get());
        assert!(!retained.get());
    }

    #[test]
    fn the_onboarding_launch_at_login_switch_shows_what_macos_applied() {
        let window = test_window();
        let cache = SettingsCache::with_observed(&window, AppSettings::default());
        // macOS accepts the first request, refuses the second (the login item
        // stays registered) and leaves the third waiting for approval.
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let requested = std::sync::Arc::new(Mutex::new(Vec::new()));
        let requested_worker = requested.clone();
        let io = SettingsIoCoordinator::with_functions(
            cache,
            || Ok(AppSettings::default()),
            || Ok(AppSettings::default()),
            |_| panic!("launch at login must use the autostart lane"),
            move |mut settings| {
                requested_worker
                    .lock()
                    .unwrap()
                    .push(settings.autostart_enabled);
                let (registered, result) = match calls.fetch_add(1, Ordering::SeqCst) {
                    0 => (true, Ok(())),
                    1 => (
                        true,
                        Err(SettingsSaveError::EffectFailedAfterCommit {
                            cause: souffle_lib::commands::SettingsEffectFailure::Autostart {
                                message: "injected ServiceManagement failure".into(),
                            },
                        }),
                    ),
                    _ => (false, Ok(())),
                };
                settings.autostart_enabled = registered;
                SettingsSaveOutcome::Observed {
                    settings: Box::new(settings),
                    result,
                }
            },
        );
        assert!(!window.get_onboarding_autostart_enabled());

        for (enabled, shown, failed) in [
            (true, true, false),
            (false, true, true),
            (true, false, true),
        ] {
            crate::submit_onboarding_autostart(&window, &io, enabled);
            assert!(window.get_onboarding_busy());
            assert!(!window.get_onboarding_continue_enabled());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !io.is_idle_for_test() {
                assert!(std::time::Instant::now() < deadline, "save timed out");
                io.drain_one_for_test();
                std::thread::yield_now();
            }
            assert_eq!(window.get_onboarding_autostart_enabled(), shown);
            assert_eq!(window.get_onboarding_autostart_failed(), failed);
            assert!(!window.get_onboarding_busy());
            assert!(window.get_onboarding_continue_enabled());
        }
        assert_eq!(*requested.lock().unwrap(), [true, false, true]);
    }

    #[test]
    fn committed_summary_add_clears_only_the_matching_latest_draft() {
        assert!(should_clear_committed_summary_add_draft(
            7, 7, "Team", "Team"
        ));
        assert!(!should_clear_committed_summary_add_draft(
            7, 8, "Team", "Team"
        ));
        assert!(!should_clear_committed_summary_add_draft(
            7,
            7,
            "Team",
            "Newer draft"
        ));
    }

    #[test]
    fn startup_projection_uses_the_observed_snapshot_before_first_show() {
        let window = test_window();
        window.global::<Theme>().set_dark(true);
        let onboarding = Rc::new(RefCell::new(OnboardingState::default()));
        let settings = AppSettings {
            theme: souffle_lib::settings::Theme::Light,
            locale: "fr".into(),
            input_priority: souffle_lib::audio::InputPriority {
                priorities: vec!["mic-1".into(), "mic-2".into()],
                known: Vec::new(),
            },
            calendar_integration_enabled: true,
            ..AppSettings::default()
        };

        let dark = project_startup_settings(&window, &settings, &onboarding);

        assert!(!dark);
        assert!(!window.global::<Theme>().get_dark());
        assert!(window.get_settings_calendar_enabled());
        // locale is now projected via slint::select_bundled_translation at startup;
        // the window property is set later by settings_ui::populate()
        let onboarding = onboarding.borrow();
        assert_eq!(onboarding.selected_device, "mic-1");
    }

    #[test]
    fn first_show_stays_gated_until_success_or_failure_fallback_is_ready() {
        for snapshot in [
            crate::settings_io::SettingsSnapshotResult::Observed(Box::default()),
            crate::settings_io::SettingsSnapshotResult::Unavailable,
        ] {
            let window = test_window();
            let gate = StartupPresentationGate::new();
            assert!(!gate.dispatch_or_defer(None));
            assert!(!window.window().is_visible());

            match snapshot {
                crate::settings_io::SettingsSnapshotResult::Observed(_) => {}
                crate::settings_io::SettingsSnapshotResult::Unavailable => {}
            }
            finish_startup_presentation(&window, &gate);

            assert!(window.window().is_visible());
            assert!(gate.dispatch_or_defer(None));
        }
    }

    fn wizard_on(settings: &AppSettings, recovery_only: bool) -> OnboardingState {
        let catalog = souffle_lib::commands::transcription_catalog_from_settings(settings).unwrap();
        let mut onboarding = OnboardingState {
            recovery_only,
            ..OnboardingState::default()
        };
        onboarding.preselect_model(&catalog, settings);
        onboarding
    }

    fn preselected(onboarding: &OnboardingState) -> &str {
        &onboarding.model_options[onboarding.selected_model_index.unwrap()].model_id
    }

    // SOU-427 AC1, AC4
    #[test]
    fn the_wizard_proposes_the_model_of_the_language_until_one_is_picked() {
        let settings = AppSettings {
            transcription_model_suggested: true,
            ..AppSettings::default()
        };
        let mut onboarding = wizard_on(&settings, false);
        for locale in UiLocale::ALL {
            onboarding.follow_language(locale);
            let expected = souffle_lib::engine::recommended_transcription_profile(
                &souffle_lib::engine::transcription_engine_catalog(),
                locale,
            );
            assert_eq!(preselected(&onboarding), expected.model_id, "{locale:?}");
        }

        let picked = onboarding
            .model_options
            .iter()
            .position(|option| option.model_id == souffle_lib::engine::WHISPER_MODEL_TURBO_ID)
            .unwrap();
        onboarding.pick_model(picked);
        for locale in UiLocale::ALL {
            onboarding.follow_language(locale);
            assert_eq!(onboarding.selected_model_index, Some(picked), "{locale:?}");
        }
    }

    // SOU-427: a language saved without its model, by a wizard that was closed.
    #[test]
    fn a_wizard_closed_after_a_language_change_reopens_on_the_model_of_that_language() {
        let settings = AppSettings {
            locale: "ru".into(),
            transcription_model_suggested: true,
            ..AppSettings::default()
        };
        assert_eq!(
            preselected(&wizard_on(&settings, false)),
            souffle_lib::engine::GIGAAM_MODEL_V4_E2E_RNNT_ID
        );
    }

    // SOU-427 AC6
    #[test]
    fn the_wizard_keeps_a_model_nobody_proposed() {
        let saved = AppSettings {
            transcription_engine_id: souffle_lib::engine::WHISPER_ENGINE_ID.into(),
            transcription_model_id: souffle_lib::engine::WHISPER_MODEL_TURBO_ID.into(),
            transcription_backend_id: souffle_lib::engine::WHISPER_RS_BACKEND_ID.into(),
            ..AppSettings::default()
        };
        let proposed = AppSettings {
            transcription_model_suggested: true,
            ..saved.clone()
        };
        for mut onboarding in [wizard_on(&saved, false), wizard_on(&proposed, true)] {
            assert_eq!(preselected(&onboarding), saved.transcription_model_id);
            onboarding.follow_language(UiLocale::Ru);
            assert_eq!(preselected(&onboarding), saved.transcription_model_id);
        }
    }

    #[test]
    fn rejected_model_save_restores_both_labels_without_starting_transition() {
        let window = test_window();
        let previous = AppSettings::default();
        let previous_catalog =
            souffle_lib::commands::transcription_catalog_from_settings(&previous).unwrap();
        let expected_header = model_ui::selected_model_short_label(&previous_catalog);
        let expected_picker = model_ui::list_available_model_options(&previous_catalog)
            .into_iter()
            .find(|option| {
                option.engine_id == previous_catalog.selected_engine_id
                    && option.model_id == previous_catalog.selected_model_id
            })
            .map(|option| option.label)
            .expect("default selection is in the catalogue");
        window.set_header_model_label("Optimistic".into());
        window.set_settings_selected_model_label("Optimistic".into());
        let options = Rc::new(RefCell::new(Vec::new()));
        let transition_started = Rc::new(Cell::new(false));
        let transition_for_callback = transition_started.clone();
        let outcome = SettingsSaveOutcome::Observed {
            settings: Box::new(previous),
            result: Err(SettingsSaveError::Rejected {
                message: "model rejected".into(),
            }),
        };

        settle_model_selection_save(
            &outcome,
            &None,
            souffle_lib::engine::TranscriptionProfileSelection {
                engine_id: "optimistic".into(),
                model_id: "optimistic".into(),
                backend_id: "optimistic".into(),
            },
            |settings| project_model_selection_snapshot(&window, settings, &options),
            move |_| transition_for_callback.set(true),
        )
        .unwrap();

        assert!(!transition_started.get());
        assert_eq!(window.get_header_model_label().as_str(), expected_header);
        assert_eq!(
            window.get_settings_selected_model_label().as_str(),
            expected_picker
        );
    }

    #[test]
    fn committed_unavailable_model_save_starts_the_submitted_not_cached_selection() {
        let old = AppSettings::default();
        let requested = souffle_lib::engine::TranscriptionProfileSelection {
            engine_id: "engine-b".into(),
            model_id: "model-b".into(),
            backend_id: "backend-b".into(),
        };
        let started = Rc::new(RefCell::new(None));
        let started_for_callback = started.clone();
        let projected = Rc::new(Cell::new(false));
        let projected_for_callback = projected.clone();
        let outcome = SettingsSaveOutcome::Unavailable {
            result: Ok(()),
            read_error: "controlled reread failure".into(),
        };

        settle_model_selection_save(
            &outcome,
            &Some(old),
            requested.clone(),
            move |_| {
                projected_for_callback.set(true);
                Ok(souffle_lib::engine::TranscriptionProfileSelection::default())
            },
            move |selection| *started_for_callback.borrow_mut() = Some(selection),
        )
        .unwrap();

        assert!(!projected.get());
        assert_eq!(started.borrow().as_ref(), Some(&requested));
    }

    #[test]
    fn an_overtaken_microphone_refresh_publishes_neither_its_list_nor_its_rate() {
        let state = AudioDeviceLoadState::default();
        let first = state.begin_load();
        let (first_reading, _) = state.begin_rate_reading(Some("mic-a"));
        let second = state.begin_load();
        assert!(!state.is_latest_load(first));
        assert!(state.is_latest_load(second));

        let (second_reading, _) = state.begin_rate_reading(Some("mic-a"));
        assert!(!state.accepts_rate_reading(first_reading));
        assert!(state.accepts_rate_reading(second_reading));
    }

    #[test]
    fn the_shown_rate_is_cleared_only_when_the_microphone_changes() {
        let state = AudioDeviceLoadState::default();
        assert!(state.begin_rate_reading(Some("mic-a")).1);
        assert!(!state.begin_rate_reading(Some("mic-a")).1);
        assert!(state.begin_rate_reading(Some("mic-b")).1);
        assert_eq!(state.rate_device().as_deref(), Some("mic-b"));
        assert!(state.begin_rate_reading(None).1);
        assert_eq!(state.rate_device(), None);
    }

    #[test]
    fn a_rate_reset_publishes_only_for_the_microphone_still_shown() {
        let state = AudioDeviceLoadState::default();
        let (reading, _) = state.begin_rate_reading(Some("mic-a"));
        assert!(state.accepts_rate_reset("mic-a"));
        assert!(
            !state.accepts_rate_reading(reading),
            "a reading older than the reset must not overwrite its rate"
        );

        state.begin_rate_reading(Some("mic-b"));
        assert!(!state.accepts_rate_reset("mic-a"));
    }

    #[test]
    fn summary_editor_callbacks_accept_drafts_while_core_refresh_is_blocked() {
        let window = test_window();
        let initial = AppSettings::default();
        let template_id = initial.default_summary_template_id.clone();
        let durable = Arc::new(Mutex::new(initial.clone()));
        let cache = SettingsCache::with_observed(&window, initial.clone());
        let (refresh_started_tx, refresh_started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_refresh_tx, release_refresh_rx) = std::sync::mpsc::sync_channel(1);
        let release_refresh_rx = Arc::new(Mutex::new(release_refresh_rx));
        let load_general_state = Arc::clone(&durable);
        let load_effective_state = Arc::clone(&durable);
        let save_state = Arc::clone(&durable);
        let io = SettingsIoCoordinator::with_functions(
            cache.clone(),
            move || Ok(load_general_state.lock().unwrap().clone()),
            move || {
                refresh_started_tx.send(()).unwrap();
                release_refresh_rx.lock().unwrap().recv().unwrap();
                Ok(load_effective_state.lock().unwrap().clone())
            },
            move |settings| {
                *save_state.lock().unwrap() = settings.clone();
                SettingsSaveOutcome::Observed {
                    settings: Box::new(settings),
                    result: Ok(()),
                }
            },
            |settings| SettingsSaveOutcome::Observed {
                settings: Box::new(settings),
                result: Ok(()),
            },
        );
        let drafts = SettingsDraftController::new(&window, io.clone());
        let editing = Rc::new(RefCell::new(String::new()));
        prime_summary_template_editor(&window, &initial, &editing, &drafts);
        wire_summary_template_edit_callbacks(&window, cache, editing.clone(), drafts);

        let token = io.begin_open();
        io.load_effective_snapshot(token, |_| {});
        refresh_started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("controlled core refresh started");
        assert_eq!(editing.borrow().as_str(), template_id);

        window.invoke_settings_summary_template_prompt_changed("Prompt before core".into());
        window.invoke_settings_summary_template_name_changed("Name before core".into());
        release_refresh_tx.send(()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(1);
        while !io.is_idle_for_test() {
            io.drain_for_test();
            assert!(Instant::now() < deadline, "draft save did not settle");
            std::thread::yield_now();
        }
        let durable = durable.lock().unwrap();
        let template = durable
            .summary_templates
            .iter()
            .find(|template| template.id == template_id)
            .expect("edited template remains durable");
        assert_eq!(template.name, "Name before core");
        assert_eq!(template.prompt, "Prompt before core");
    }

    fn assert_add_draft_settlement_after_close(newer_draft: Option<&str>) {
        let window = test_window();
        let initial = AppSettings::default();
        let cache = SettingsCache::with_observed(&window, initial.clone());
        let (save_started_tx, save_started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_save_tx, release_save_rx) = std::sync::mpsc::sync_channel(1);
        let release_save_rx = Arc::new(Mutex::new(release_save_rx));
        let io = SettingsIoCoordinator::with_functions(
            cache,
            {
                let initial = initial.clone();
                move || Ok(initial.clone())
            },
            {
                let initial = initial.clone();
                move || Ok(initial.clone())
            },
            move |settings| {
                save_started_tx.send(()).unwrap();
                release_save_rx.lock().unwrap().recv().unwrap();
                SettingsSaveOutcome::Observed {
                    settings: Box::new(settings),
                    result: Ok(()),
                }
            },
            |settings| SettingsSaveOutcome::Observed {
                settings: Box::new(settings),
                result: Ok(()),
            },
        );
        io.begin_open();
        window.set_settings_new_summary_template_draft("Team".into());
        let latest_revision = Rc::new(Cell::new(1_u64));
        let weak = window.as_weak();
        let latest_for_completion = latest_revision.clone();
        io.submit(
            souffle_lib::commands::SettingsSaveLane::General,
            |_| {},
            move |_order, outcome| {
                if super::settings_values::save_outcome_commit_status(outcome)
                    == super::settings_values::SettingsCommitStatus::Committed
                    && let Some(window) = weak.upgrade()
                {
                    clear_committed_summary_add_draft(
                        &window,
                        1,
                        latest_for_completion.get(),
                        "Team",
                    );
                }
            },
        );
        save_started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("controlled template add started");
        let close_token = io.close();
        io.barrier(|_, _| {});
        if let Some(newer) = newer_draft {
            latest_revision.set(2);
            window.set_settings_new_summary_template_draft(newer.into());
        }
        release_save_tx.send(()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(1);
        while !io.is_idle_for_test() {
            io.drain_for_test();
            assert!(Instant::now() < deadline, "close barrier did not settle");
            std::thread::yield_now();
        }
        assert!(io.accepts_close(close_token));
        io.begin_open();
        assert_eq!(
            window.get_settings_new_summary_template_draft().as_str(),
            newer_draft.unwrap_or_default()
        );
    }

    #[test]
    fn committed_add_clears_after_close_but_preserves_a_newer_draft() {
        assert_add_draft_settlement_after_close(None);
        assert_add_draft_settlement_after_close(Some("Newer draft"));
    }

    #[test]
    fn a_history_page_is_one_full_query_page_across_both_kinds() {
        use slint::Model;
        use souffle_lib::db::search::SearchSource;
        use souffle_lib::db::timeline::TimelineScope;

        let dir = tempfile::tempdir().unwrap();
        let db = souffle_lib::db::Database::open(&dir.path().join("history.db")).unwrap();
        for index in 0..40 {
            let at = format!("2026-03-0{}T{:02}:00:00Z", 1 + index / 20, index % 20);
            db.add_dictation_entry(&format!("d{index:02}"), "dictée", &at)
                .unwrap();
        }
        let started_at = "2026-03-02T23:30:00Z".parse().unwrap();
        db.save_meeting(&souffle_lib::transcript::MeetingTranscript {
            id: "m".into(),
            title: "Réunion".into(),
            started_at,
            ended_at: Some(started_at),
            duration_seconds: 90.,
            transcription_profile: Default::default(),
            recording_sessions: vec![],
            segments: vec![],
            summary: None,
            summary_is_stale: false,
            summary_model: None,
            summary_generated_at: None,
            structured_summary: None,
            compact_transcript: None,
            edited_transcript: None,
            notes: None,
            calendar_event_id: None,
            participants: vec![],
            system_audio: None,
        })
        .unwrap();

        let entries = |page: &super::timeline::HistoryPage| -> usize {
            page.groups
                .iter()
                .map(|group| group.entries.row_count())
                .sum()
        };
        let first = super::history_page(&db, &TimelineScope::default(), 0);
        assert_eq!((first.page, first.page_count, first.total), (0, 2, 41));
        assert_eq!(entries(&first), super::timeline::HISTORY_PAGE_SIZE);
        let top = first.groups[0].entries.row_data(0).unwrap();
        assert_eq!((top.kind, top.id.as_str()), (TimelineKind::Meeting, "m"));

        let past_the_end = super::history_page(&db, &TimelineScope::default(), 7);
        assert_eq!(past_the_end.page, 1);
        assert_eq!(entries(&past_the_end), 11);

        let meetings = TimelineScope {
            source: Some(SearchSource::Meeting),
            during: None,
        };
        let meetings = super::history_page(&db, &meetings, 0);
        assert_eq!((meetings.total, entries(&meetings)), (1, 1));

        let second_day = TimelineScope {
            source: None,
            during: Some((
                "2026-03-02T00:00:00Z".parse().unwrap(),
                "2026-03-03T00:00:00Z".parse().unwrap(),
            )),
        };
        let day = super::history_page(&db, &second_day, 0);
        assert_eq!((day.page, day.page_count, day.total), (0, 1, 21));
        assert_eq!(entries(&day), 21);
        let day_dictations = TimelineScope {
            source: Some(SearchSource::Dictation),
            ..second_day
        };
        let day_dictations = super::history_page(&db, &day_dictations, 0);
        assert_eq!((day_dictations.total, entries(&day_dictations)), (20, 20));
    }
}

#[cfg(test)]
mod live_system_audio_tests {
    use super::{LiveSystemAudio, live_system_audio};
    use souffle_lib::app_events::{SystemAudioReason, SystemAudioStatus};

    fn status(active: bool, reason_code: Option<SystemAudioReason>) -> SystemAudioStatus {
        SystemAudioStatus {
            active,
            reason: None,
            reason_code,
            samples: 0,
            signal_samples: 0,
        }
    }

    #[test]
    fn no_snapshot_is_pending_not_unavailable() {
        assert_eq!(live_system_audio(None), LiveSystemAudio::Pending);
    }

    #[test]
    fn active_tap_is_active_even_before_any_signal() {
        // Nobody has spoken yet at the top of a meeting: zero signal on a
        // live tap is not a warning (system-audio.ts, SOU-119).
        assert_eq!(
            live_system_audio(Some(&status(true, None))),
            LiveSystemAudio::Active
        );
    }

    #[test]
    fn inactive_tap_is_unavailable_whatever_the_reason() {
        for reason in [
            None,
            Some(SystemAudioReason::PermissionDenied),
            Some(SystemAudioReason::Disabled),
            Some(SystemAudioReason::Unsupported),
        ] {
            assert_eq!(
                live_system_audio(Some(&status(false, reason))),
                LiveSystemAudio::Unavailable
            );
        }
    }
}

#[cfg(test)]
mod paste_failure_tests {
    use super::{
        DictationFinalizeError, PASTE_ACCESSIBILITY_MISSING, PASTE_AND_COPY_FAILED,
        PASTE_FAILED_COPIED, paste_failure,
    };
    use souffle_lib::clipboard::ACCESSIBILITY_STALE_ERROR;

    // SOU-329: the cause survives to the banner (which then offers the
    // repair) and to the notification, and the text is not copied twice.
    #[test]
    fn an_accessibility_refusal_notifies_and_offers_the_repair() {
        let failure = paste_failure(ACCESSIBILITY_STALE_ERROR.to_string(), || {
            panic!("the clipboard layer already copied the text")
        });
        assert_eq!(
            failure,
            DictationFinalizeError {
                status: PASTE_ACCESSIBILITY_MISSING.to_string(),
                paste_error: Some(ACCESSIBILITY_STALE_ERROR.to_string()),
            }
        );
    }

    #[test]
    fn any_other_paste_failure_copies_here_and_still_notifies() {
        let copied = std::cell::Cell::new(false);
        let failure = paste_failure("Key press Meta: boom".to_string(), || {
            copied.set(true);
            Ok(())
        });
        assert!(copied.get());
        assert_eq!(
            failure,
            DictationFinalizeError {
                status: PASTE_FAILED_COPIED.to_string(),
                paste_error: Some("Key press Meta: boom".to_string()),
            }
        );

        let failure = paste_failure(
            format!("{ACCESSIBILITY_STALE_ERROR} (no pasteboard)"),
            || Err("still no pasteboard".into()),
        );
        assert_eq!(
            failure.status, PASTE_AND_COPY_FAILED,
            "a failed fallback copy is a different problem"
        );
    }

    #[test]
    fn a_failure_before_the_paste_sends_no_notification() {
        let failure = DictationFinalizeError::from("Database locked".to_string());
        assert_eq!(failure.paste_error, None);
    }
}
