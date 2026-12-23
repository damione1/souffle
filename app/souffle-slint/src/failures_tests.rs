//! SOU-342: a failure of the interface reaches the log without private text,
//! and the user sees a message. Every database is a temporary file.
use crate::settings_io::SettingsIoCoordinator;
use crate::settings_values::{SettingsCache, SettingsValueController};
use crate::{AppHandle, AudioRequest, CompressionUi, MainWindow, TimelineKind};
use slint::platform::{Platform, WindowAdapter, software_renderer::MinimalSoftwareWindow};
use slint::{ComponentHandle, Model};
use souffle_lib::commands::SummaryCommandError;
use souffle_lib::engine::TranscriptionSegment;
use souffle_lib::state::AppState;
use souffle_lib::state_machine::AppStateMachine;
use souffle_lib::summary::compress::{CompressionError, CompressionService};
use souffle_slint::failures::{RepeatedFailure, log_safe};
use souffle_slint::summary_jobs::SummaryJobs;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, AtomicU64};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing_subscriber::layer::SubscriberExt;

pub(crate) const MEETING: &str = "m1";

struct TestPlatform;

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(MinimalSoftwareWindow::new(Default::default()))
    }
}

pub(crate) struct Fixture {
    pub(crate) window: MainWindow,
    pub(crate) state: AppHandle,
    directory: tempfile::TempDir,
}

impl Fixture {
    /// A window on a database holding one meeting.
    pub(crate) fn new() -> Self {
        let _ = slint::platform::set_platform(Box::new(TestPlatform));
        let window = crate::settings_kit::new_window().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let db = souffle_lib::db::Database::open(&directory.path().join("fixture.db")).unwrap();
        let (_audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let actor = souffle_lib::pipeline::EngineActorHandle::spawn(
            audio_rx,
            Arc::new(AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(|_| Err("No engine in this fixture".into())),
        )
        .unwrap();
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        let mut state = AppState::new(
            cmd_tx,
            Arc::new(actor),
            Arc::new(db),
            Arc::new(AtomicU32::new(0)),
        );
        state.recordings_root = directory.path().join("recordings");
        state.compression = Arc::new(CompressionService::new(directory.path().join("no-model")));
        let fixture = Self {
            window,
            state: Arc::new(state),
            directory,
        };
        let profile =
            serde_json::to_string(&souffle_lib::engine::default_transcription_profile()).unwrap();
        fixture.sql(&format!(
            "INSERT INTO meetings (id, title, started_at, duration_seconds,
                                   transcription_profile, recording_sessions, summary_is_stale)
             VALUES ('{MEETING}', 'Before', '2026-03-01T10:00:00Z', 12, '{profile}', '[]', 0)"
        ));
        fixture
    }

    pub(crate) fn sql(&self, sql: &str) {
        rusqlite::Connection::open(self.directory.path().join("fixture.db"))
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }

    pub(crate) fn refuse(&self, change: &str, table: &str) {
        self.sql(&format!(
            "CREATE TRIGGER refuse_{change}_{table} BEFORE {change} ON {table}
             BEGIN SELECT RAISE(ABORT, 'refused by the test'); END"
        ));
    }

    /// What `run` writes to a log file under the level filter of the app.
    fn logged(&self, run: impl FnOnce(&Self)) -> String {
        let path = self.directory.path().join("souffle.log");
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new(
                souffle_lib::logging::filter_directive(false),
            ))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(Mutex::new(std::fs::File::create(&path).unwrap())),
            );
        tracing::subscriber::with_default(subscriber, || run(self));
        std::fs::read_to_string(path).unwrap()
    }
}

/// The stored text comes back in the error of the parser that refuses it.
#[test]
fn a_meeting_that_cannot_be_opened_is_logged_without_its_text_and_shown() {
    let fixture = Fixture::new();
    fixture.sql("UPDATE meetings SET participants = '\"Camille wants the quote\"'");

    let log = fixture.logged(|fixture| {
        crate::open_meeting_detail(
            &fixture.window,
            &fixture.state,
            MEETING,
            &Rc::default(),
            &Rc::default(),
            &Rc::default(),
            fixture.window.as_weak(),
        );
    });

    assert!(
        log.contains("ERROR souffle_slint::failures: OpenMeeting failed"),
        "{log}"
    );
    assert!(log.contains("Deserialize participants"), "{log}");
    assert!(!log.contains("Camille"), "{log}");
    let message = fixture.window.get_meeting_status_message();
    assert!(message.contains("Deserialize participants"), "{message}");
    assert!(
        !fixture.window.get_timeline_is_empty(),
        "a meeting just recorded is listed even if its page does not open"
    );
}

/// Home is hidden behind an open meeting, which must not be emptied for
/// another that cannot be shown.
#[test]
fn a_meeting_that_cannot_be_opened_leaves_the_open_one_in_place() {
    let fixture = Fixture::new();
    let window = &fixture.window;
    let transcript = Rc::default();
    let mut open = fixture.state.db.load_meeting(MEETING).unwrap();
    open.segments = vec![TranscriptionSegment {
        text: "Bonjour".into(),
        start_time: 0.0,
        end_time: 1.0,
        is_final: true,
        language: None,
        confidence: None,
        speaker: None,
    }];
    window.set_active_meeting_id("open".into());
    crate::transcript_window::mount_meeting(window, &open, &transcript);
    let blocks = || window.get_meeting_detail_transcript_blocks().row_count();
    assert_eq!(blocks(), 1);
    fixture.sql("UPDATE meetings SET participants = 'unreadable'");

    crate::open_meeting_detail(
        window,
        &fixture.state,
        MEETING,
        &Rc::default(),
        &Rc::default(),
        &transcript,
        window.as_weak(),
    );

    assert_eq!(blocks(), 1);
    assert_eq!(window.get_active_meeting_id(), "open");
    let message = window.get_meeting_detail_resume_error();
    assert!(message.contains("Deserialize participants"), "{message}");
    assert_eq!(window.get_meeting_status_message(), "");
}

#[test]
fn a_meeting_that_cannot_be_stopped_says_so_where_the_user_lands() {
    let fixture = Fixture::new();
    let window = &fixture.window;
    let failed = "MEETING_FINALIZATION_TIMEOUT";

    crate::settle_failed_stop(window, &fixture.state, failed.into());
    assert_eq!(window.get_meeting_status_message(), failed);

    // Resumed from its page, which shows again under the recording.
    window.set_meeting_status_message("".into());
    window.set_active_meeting_id(MEETING.into());
    crate::settle_failed_stop(window, &fixture.state, failed.into());
    assert_eq!(window.get_meeting_detail_resume_error(), failed);
    assert_eq!(window.get_meeting_status_message(), "");
}

#[test]
fn a_recording_the_user_asked_for_says_why_it_does_not_load() {
    let fixture = Fixture::new();
    let window = &fixture.window;
    for (request, shown) in [
        (AudioRequest::Page, false),
        (AudioRequest::Paragraph { play: false }, true),
        (AudioRequest::Paragraph { play: true }, true),
    ] {
        window.set_meeting_detail_has_audio(true);
        window.set_meeting_detail_audio_export_error("".into());
        let log = fixture.logged(|_| {
            crate::settle_failed_audio(window, request, "truncated file".into());
        });
        let message = window.get_meeting_detail_audio_export_error();
        assert_eq!(message.contains("truncated file"), shown, "{request:?}");
        assert!(log.contains("truncated file"), "{request:?}: {log}");
        assert!(!window.get_meeting_detail_has_audio());
    }
}

#[test]
fn a_failed_action_shows_a_message_until_it_works() {
    let fixture = Fixture::new();
    let window = &fixture.window;
    window.set_active_meeting_id(MEETING.into());
    window.set_meeting_detail_title("Before".into());
    crate::wire_meeting_detail_rename(window, Arc::clone(&fixture.state));
    crate::participants_ui::wire(window, &fixture.state);
    crate::wire_timeline_item_removed(window, Arc::clone(&fixture.state));

    fixture.refuse("UPDATE", "meetings");
    fixture.refuse("DELETE", "meetings");
    fixture.refuse("INSERT", "dictionary");
    let log = fixture.logged(|fixture| {
        window.invoke_meeting_detail_rename("Private title".into());
        assert!(window.get_meeting_detail_export_error().contains("refused"));
        assert_eq!(window.get_meeting_detail_title(), "Before");

        window.set_meeting_detail_export_error("".into());
        window.invoke_meeting_detail_participant_add_requested("Private name".into());
        assert!(window.get_meeting_detail_export_error().contains("refused"));

        window.invoke_timeline_item_removed(TimelineKind::Meeting, MEETING.into());
        assert!(window.get_meeting_status_message().contains("refused"));

        let message = crate::save_dictionary_alias(&fixture.state, "Private term", "private alias");
        assert!(message.contains("refused"), "{message}");
    });
    for action in [
        "RenameMeeting",
        "EditParticipants",
        "DeleteHistoryItem",
        "SaveDictionaryEntry",
    ] {
        assert!(log.contains(&format!("{action} failed")), "{action}: {log}");
    }
    assert!(!log.to_lowercase().contains("private"), "{log}");

    fixture.sql("DROP TRIGGER refuse_UPDATE_meetings");
    window.invoke_meeting_detail_rename("After".into());
    assert_eq!(window.get_meeting_detail_title(), "After");
    assert_eq!(window.get_meeting_detail_export_error(), "");

    fixture.sql("DROP TRIGGER refuse_DELETE_meetings");
    window.invoke_timeline_item_removed(TimelineKind::Meeting, MEETING.into());
    assert!(window.get_timeline_is_empty());
    assert_eq!(window.get_meeting_status_message(), "");
}

/// Reading that it failed is not enough to find out why the next day.
#[test]
fn a_setting_that_cannot_be_saved_is_logged() {
    let fixture = Fixture::new();
    let window = &fixture.window;
    let cache = SettingsCache::with_observed(window, Default::default());
    let io = SettingsIoCoordinator::new(Arc::clone(&fixture.state), cache.clone());
    let controller =
        SettingsValueController::new(window, cache, Rc::clone(&io), Rc::default(), Rc::default());
    crate::settings_values::wire(window, controller);
    fixture.refuse("INSERT", "settings");

    let log = fixture.logged(|_| {
        window.invoke_settings_paste_delay_changed(200);
        crate::capture_and_submit_window_geometry(window, &io);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !io.is_idle_for_test() {
            assert!(Instant::now() < deadline, "no answer from the worker");
            io.drain_for_test();
            std::thread::sleep(Duration::from_millis(2));
        }
    });

    let shown = window.get_settings_save_error();
    assert!(shown.contains("refused"), "{shown}");
    for saved in ["settings", "the window size"] {
        assert!(log.contains(&format!("Failed to save {saved}:")), "{log}");
    }
}

#[test]
fn a_summary_that_fails_is_logged() {
    let log = Fixture::new().logged(|_| {
        let mut jobs = SummaryJobs::default();
        let generation = jobs.begin(MEETING).unwrap();
        let error = SummaryCommandError::Generation {
            detail: "Ollama error: 500".into(),
        };
        assert!(jobs.complete(MEETING, generation, Err(error)));
    });
    assert!(
        log.contains("Summary generation failed: Ollama error: 500"),
        "{log}"
    );
}

#[test]
fn an_update_check_that_fails_is_logged_and_shown() {
    let fixture = Fixture::new();
    let log = fixture.logged(|fixture| {
        crate::settle_update_check(&fixture.window, Err("no network".into()));
    });
    assert_eq!(
        crate::update_ui::current_update_row(),
        crate::update_ui::UpdateRow::CheckFailed {
            error: "no network".into()
        }
    );
    assert!(log.contains("no network"), "{log}");
}

/// The page reads the state of the compression again every 300 ms.
#[test]
fn a_compression_that_fails_is_logged_once() {
    let fixture = Fixture::new();
    let window = &fixture.window;
    let compression = &fixture.state.compression;
    window.set_active_meeting_id(MEETING.into());
    window
        .global::<CompressionUi>()
        .set_meeting_id(MEETING.into());
    // The meeting of the fixture has not ended.
    let failed = souffle_lib::async_runtime::block_on(
        souffle_lib::commands::generate_compact_transcript_native(
            Arc::clone(&fixture.state),
            MEETING.into(),
            true,
        ),
    );
    assert_eq!(failed, Err(CompressionError::Ongoing));
    let _running = compression.start_job("another");
    drop(compression.remove_model());
    assert_eq!(compression.model_error(), Some(CompressionError::ModelBusy));

    let log = fixture.logged(|fixture| {
        let _poll = crate::compression_ui::install(window, Arc::clone(&fixture.state));
        for _ in 0..2 {
            std::thread::sleep(Duration::from_millis(310));
            slint::platform::update_timers_and_animations();
        }
    });

    let ui = window.global::<CompressionUi>();
    assert_ne!(ui.get_job_error(), "");
    assert_ne!(ui.get_model_error(), "");
    for error in [CompressionError::Ongoing, CompressionError::ModelBusy] {
        assert_eq!(log.matches(&error.to_string()).count(), 1, "{log}");
    }
}

/// The autosave runs every second for as long as the meeting lasts.
#[test]
fn an_autosave_that_keeps_failing_is_logged_once() {
    let fixture = Fixture::new();
    fixture.refuse("UPDATE", "meetings");
    *fixture.state.machine.lock().unwrap() = AppStateMachine::RecordingMeeting {
        profile: souffle_lib::engine::default_transcription_profile(),
        session_id: 1,
        meeting_id: MEETING.into(),
    };
    fixture.window.set_live_notes("Private note".into());

    let log = fixture.logged(|fixture| {
        let autosave = crate::live_notes_autosave(Arc::clone(&fixture.state));
        let saved = RefCell::new(None);
        for _ in 0..3 {
            autosave(&fixture.window, &saved);
        }
    });

    assert_eq!(log.matches("Failed to autosave").count(), 1, "{log}");
    assert!(!log.contains("Private note"), "{log}");
}

/// SOU-333: the user waits for the paste, not for the history, whose entry can
/// be deleted while its rewrite runs.
#[test]
fn a_dictation_goes_out_when_the_history_cannot_take_its_rewrite() {
    for failure in [
        "CREATE TRIGGER deleted AFTER INSERT ON dictation_entries
         BEGIN DELETE FROM dictation_entries WHERE id = NEW.id; END",
        "CREATE TRIGGER refused BEFORE UPDATE ON dictation_entries
         BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
    ] {
        let fixture = Fixture::new();
        let settings = souffle_lib::settings::AppSettings {
            dictation_polish_enabled: false,
            ..Default::default()
        };
        settings.save(&fixture.state.db).unwrap();
        fixture.sql(failure);

        let mut settled = None;
        let log = fixture.logged(|fixture| {
            settled = Some(souffle_lib::async_runtime::block_on(
                crate::settle_dictation(&fixture.state, "on se voit mardi".into(), None, None),
            ));
        });

        let settled = settled.unwrap().expect("the text goes out");
        assert_eq!(settled.text.pasted, "on se voit mardi");
        assert!(log.contains("Failed to record a dictation"), "{log}");
        assert!(!log.contains("mardi"), "{log}");
    }
}

#[test]
fn a_repeated_failure_is_news_when_it_starts_and_when_its_cause_changes() {
    let failure = RepeatedFailure::default();
    let failed = |cause: &'static str| failure.news(&Err::<(), _>(cause));
    assert_eq!(failed("busy").as_deref(), Some("busy"));
    assert_eq!(failed("busy"), None);
    assert_eq!(failed("full").as_deref(), Some("full"));
    assert_eq!(failure.news(&Ok::<_, String>(())), None);
    assert_eq!(failed("full").as_deref(), Some("full"));
}

#[test]
fn a_logged_error_keeps_its_cause_and_loses_the_text_it_repeats() {
    let parser = serde_json::from_str::<Vec<u8>>(r#""he said \"hello\" to me""#).unwrap_err();
    for (error, logged) in [
        (
            parser.to_string(),
            "invalid type: string [removed], expected a sequence at line 1 column 25",
        ),
        (
            "unknown variant `my `own` words`, expected `a`".into(),
            "unknown variant [removed]",
        ),
        (
            "fts5: syntax error near \"my words\"".into(),
            "fts5: syntax error near [removed]",
        ),
        (
            "task 3 panicked with message \"byte 2 is inside 'é' of my words".into(),
            "task 3 panicked with message [removed]",
        ),
        ("byte 2 of\nmy words".into(), "byte 2 of"),
        (
            "Write /Users/camille/My notes/a.md: Permission denied (os error 13)".into(),
            "Write [removed](os error 13)",
        ),
        (
            "Invalid destination:~/My notes".into(),
            "Invalid destination:~[removed]",
        ),
        (
            "url (http://127.0.0.1:11434/api/tags)".into(),
            "url (http://127.0.0.1:11434/api/tags)",
        ),
        (
            "Unknown model 'a' / 'b' and/or c".into(),
            "Unknown model 'a' / 'b' and/or c",
        ),
    ] {
        assert_eq!(log_safe(&error), logged);
    }
}
