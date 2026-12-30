//! SOU-435: an audio file transcribed from Home, through the real window.
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementRoot};
use slint::ComponentHandle;
use slint::platform::Key;
use slint::winit_030::winit::event::WindowEvent;
use souffle_lib::app_events::DictationFailure;
use souffle_lib::commands::{
    FILE_TRANSCRIPTION_RUNNING, FileTranscriptionEvent, FileTranscriptionFailure,
};
use souffle_lib::i18n::UiLocale;
use souffle_lib::native::bridge::NativeAction;
use souffle_lib::state_machine::AppStateMachine;

use crate::file_transcription_ui::{self, show_event};
use crate::ui_feedback_tests::{
    alone, click, count_labelled, labelled, main_window, press, rings, settle, settle_until,
    state_in, surrounds,
};
use crate::{
    AppHandle, FileTranscriptionPhase, FileTranscriptionProblem, FileTranscriptionUi, MainWindow,
    RecordingMode, SettingsTab, TimelineFilter, TimelineKind,
};

struct Home {
    window: MainWindow,
    state: AppHandle,
    dir: tempfile::TempDir,
}

impl Home {
    /// The real callbacks, on a loaded model.
    fn ready() -> Self {
        let window = main_window();
        slint::select_bundled_translation("en").expect("bundled translation");
        let dir = tempfile::tempdir().unwrap();
        let state = state_in(dir.path());
        let cache =
            crate::settings_values::SettingsCache::with_observed(&window, Default::default());
        let io = crate::settings_io::SettingsIoCoordinator::new(Arc::clone(&state), cache.clone());
        let live: crate::LiveTranscriptState =
            Arc::new(Mutex::new(crate::live_transcript::LiveTranscript::new()));
        let drafts = crate::settings_drafts::SettingsDraftController::new(&window, Rc::clone(&io));
        crate::wire_callbacks(
            &window,
            Arc::clone(&state),
            crate::permissions_ui::PermissionController::new(&window, Rc::default()),
            cache,
            io,
            drafts,
            live,
            crate::dictation_output::fake::FakeOutput::another_app(),
        );
        let profile = souffle_lib::engine::default_transcription_profile();
        *state.machine.lock().unwrap() = AppStateMachine::Ready { profile };
        window.set_model_runtime_phase(crate::TranscriptionPhase::Ready);
        settle();
        Self { window, state, dir }
    }

    fn ui(&self) -> FileTranscriptionUi<'_> {
        self.window.global::<FileTranscriptionUi>()
    }

    fn button(&self, label: &str) -> ElementHandle {
        labelled(&self.window, AccessibleRole::Button, &[label])
    }

    fn transcribing(&self) {
        let profile = souffle_lib::engine::default_transcription_profile();
        *self.state.machine.lock().unwrap() = AppStateMachine::TranscribingFile { profile };
        self.ui().set_file_name("Interview.m4a".into());
        self.ui().set_progress(0.42);
        self.ui().set_phase(FileTranscriptionPhase::Running);
        settle();
    }

    fn add_transcript(&self) {
        self.state
            .db
            .add_file_transcript(
                &souffle_lib::db::file_transcripts::FileTranscript {
                    id: "f1".into(),
                    file_name: "Interview.m4a".into(),
                    duration_seconds: 61.0,
                    text: "hello from the file".into(),
                    timestamp: chrono::Utc::now().to_rfc3339(),
                },
                || true,
            )
            .unwrap();
    }

    /// The transcription of a file ends while the user looks at the history.
    fn finishes(&self) {
        self.add_transcript();
        self.transcribing();
        let profile = souffle_lib::engine::default_transcription_profile();
        *self.state.machine.lock().unwrap() = AppStateMachine::Ready { profile };
        let ended = FileTranscriptionEvent::Ended(Ok("f1".into()));
        show_event(&self.window, &self.state, ended);
        settle();
    }

    fn count(&self, role: AccessibleRole, label: &str) -> usize {
        count_labelled(&self.window, role, label)
    }

    fn events(&self, events: &[WindowEvent]) {
        for event in events {
            file_transcription_ui::window_event(&self.window, &self.state, event);
        }
        settle();
    }

    fn event(&self, event: WindowEvent) {
        self.events(&[event]);
    }

    /// The drop of a file which holds no sound.
    fn dropped(&self, name: &str) -> WindowEvent {
        let path = self.dir.path().join(name);
        std::fs::write(&path, "not a sound").unwrap();
        WindowEvent::DroppedFile(path)
    }

    fn act(&self, action: NativeAction) {
        let gate = crate::StartupPresentationGate::new();
        crate::dispatch_native_action(&self.window, &self.state, &gate, action);
        settle();
    }
}

#[test]
fn the_keyboard_alone_opens_the_dialog_asks_for_a_file_and_closes() {
    let home = Home::ready();
    let asked = Rc::new(Cell::new(0));
    let count = Rc::clone(&asked);
    home.ui()
        .on_browse_requested(move || count.set(count.get() + 1));
    let card = home.button("Transcribe a file");
    for _ in 0..30 {
        if rings(&home.window)
            .iter()
            .any(|ring| surrounds(ring, &card))
        {
            break;
        }
        press(&home.window, Key::Tab);
    }
    press(&home.window, Key::Return);
    assert!(home.ui().get_dialog_open(), "Tab never reached the card");

    let area = home.button("Drop an audio file here or click to choose one");
    for _ in 0..5 {
        if rings(&home.window)
            .iter()
            .any(|ring| surrounds(ring, &area))
        {
            break;
        }
        press(&home.window, Key::Tab);
    }
    press(&home.window, Key::Return);
    assert_eq!(asked.get(), 1);

    press(&home.window, Key::Escape);
    assert!(!home.ui().get_dialog_open());
}

#[test]
fn a_click_on_the_area_asks_for_a_file() {
    let home = Home::ready();
    let asked = Rc::new(Cell::new(0));
    let count = Rc::clone(&asked);
    home.ui()
        .on_browse_requested(move || count.set(count.get() + 1));
    click(&home.window, &home.button("Transcribe a file"));
    click(
        &home.window,
        &home.button("Drop an audio file here or click to choose one"),
    );
    assert_eq!(asked.get(), 1);
}

#[test]
fn everything_that_records_is_disabled_during_a_file_and_comes_back_after_it() {
    let home = Home::ready();
    let now = chrono::Utc::now();
    let event = souffle_lib::calendar::CalendarEvent {
        id: "weekly".into(),
        title: "Weekly".into(),
        start: now + chrono::Duration::minutes(5),
        end: now + chrono::Duration::minutes(35),
        calendar_id: "work".into(),
        calendar_title: "Work".into(),
        participants: vec![],
        location: None,
        url: None,
        description: None,
    };
    let rows = crate::timeline::upcoming_rows(&[event], now);
    home.window
        .set_upcoming_events(Rc::new(slint::VecModel::from(rows)).into());
    home.window.set_settings_calendar_enabled(true);
    settle();
    let recording = || {
        ["Start dictation", "Start meeting", "Start transcription"]
            .map(|label| home.button(label).accessible_enabled())
    };
    assert_eq!(recording(), [Some(true); 3]);

    home.transcribing();
    assert_eq!(recording(), [Some(false); 3]);
    // Its progress and its cancel button stay in reach without the dialog.
    assert_eq!(
        home.button("Transcribing Interview.m4a, 42%")
            .accessible_enabled(),
        Some(true)
    );
    let cancelled = Rc::new(Cell::new(false));
    let seen = Rc::clone(&cancelled);
    home.ui().on_cancel_requested(move || seen.set(true));
    click(&home.window, &home.button("Cancel transcription"));
    assert!(cancelled.get());
    assert!(!home.ui().get_dialog_open(), "the card took the click");

    let profile = souffle_lib::engine::default_transcription_profile();
    *home.state.machine.lock().unwrap() = AppStateMachine::Ready { profile };
    let ended = FileTranscriptionEvent::Ended(Err(FileTranscriptionFailure::Cancelled));
    show_event(&home.window, &home.state, ended);
    settle();
    assert_eq!(recording(), [Some(true); 3]);
    assert_eq!(home.ui().get_problem(), FileTranscriptionProblem::None);
}

#[test]
fn a_shortcut_pressed_during_a_file_says_why_nothing_starts() {
    let home = Home::ready();
    home.transcribing();
    for action in [NativeAction::ToggleDictation, NativeAction::PttStart] {
        home.window.set_transcription_status_message("".into());
        home.act(action);
        assert_eq!(home.window.get_recording_mode(), RecordingMode::Idle);
        assert!(!home.window.get_recording_starting());
        assert_eq!(
            home.window.get_transcription_status_message(),
            FILE_TRANSCRIPTION_RUNNING
        );
    }
    let told = RefCell::new(None);
    assert!(file_transcription_ui::refuses_dictation(
        &home.window,
        &home.state,
        |failure| *told.borrow_mut() = Some(failure),
    ));
    assert_eq!(told.take(), Some(DictationFailure::FileTranscribing));

    home.window.invoke_meeting_requested();
    assert_eq!(home.window.get_recording_mode(), RecordingMode::Idle);
    assert_eq!(
        home.window.get_meeting_status_message(),
        FILE_TRANSCRIPTION_RUNNING
    );

    let ended = FileTranscriptionEvent::Ended(Err(FileTranscriptionFailure::NoSpeech));
    show_event(&home.window, &home.state, ended);
    assert_eq!(home.window.get_transcription_status_message(), "");
    assert_eq!(home.window.get_meeting_status_message(), "");
}

#[test]
fn every_language_says_why_nothing_starts() {
    let window = main_window();
    window.set_transcription_status_message(FILE_TRANSCRIPTION_RUNNING.into());
    let mut texts = std::collections::HashSet::new();
    for locale in UiLocale::ALL {
        crate::ui_feedback_tests::show_locale(&window, locale);
        assert_eq!(
            count_labelled(&window, AccessibleRole::Text, FILE_TRANSCRIPTION_RUNNING),
            0,
            "{locale:?} shows the code"
        );
        assert!(texts.insert(locale.strings().pill.file_transcribing));
    }
    slint::select_bundled_translation("fr").expect("bundled translation");
}

#[test]
fn a_drop_counts_only_on_the_open_dialog() {
    let home = Home::ready();
    let over = || WindowEvent::HoveredFile("note.wav".into());
    home.event(over());
    assert!(!home.ui().get_drag_hovered());
    home.event(home.dropped("closed.wav"));
    assert_eq!(home.ui().get_phase(), FileTranscriptionPhase::Idle);

    home.ui().invoke_open_dialog();
    home.event(over());
    assert!(home.ui().get_drag_hovered());
    home.event(WindowEvent::HoveredFileCancelled);
    assert!(!home.ui().get_drag_hovered());

    home.transcribing();
    home.event(home.dropped("second.wav"));
    assert_eq!(home.ui().get_file_name(), "Interview.m4a");
}

/// Until the state refuses recordings, a shortcut still starts one.
#[test]
fn home_does_not_announce_a_file_before_recordings_are_refused() {
    alone(|| {
        let home = Home::ready();
        home.ui().invoke_open_dialog();
        let drop = home.dropped("Interview.wav");
        file_transcription_ui::window_event(&home.window, &home.state, &drop);
        assert!(!home.ui().get_active());
        let area = "Drop an audio file here or click to choose one";
        assert_eq!(home.count(AccessibleRole::Button, area), 0);
        assert_eq!(
            home.count(AccessibleRole::ProgressIndicator, "Interview.wav"),
            1,
            "the dialog does not say that it took the file"
        );

        let problem = || home.ui().get_problem() != FileTranscriptionProblem::None;
        settle_until("the file is refused", problem);
    });
}

/// Two dropped at once: the first is taken. It holds no sound, and the dialog
/// says so and takes another one.
#[test]
fn a_dropped_file_that_is_not_audio_is_explained_in_the_dialog() {
    alone(|| {
        let home = Home::ready();
        home.ui().invoke_open_dialog();
        home.events(&[home.dropped("Interview.wav"), home.dropped("other.wav")]);
        let problem = || home.ui().get_problem() != FileTranscriptionProblem::None;
        settle_until("the file is refused", problem);
        assert!(!home.ui().get_active());
        assert_eq!(home.ui().get_file_name(), "Interview.wav");
        assert_eq!(
            home.ui().get_problem(),
            FileTranscriptionProblem::Unreadable
        );
        assert!(home.ui().get_dialog_open());
        assert_eq!(home.state.db.list_file_transcripts().unwrap(), []);
        assert_eq!(
            home.button("Drop an audio file here or click to choose one")
                .accessible_enabled(),
            Some(true)
        );
    });
}

/// AC9: the kind of entries is chosen in a list, from the keyboard too.
#[test]
fn the_history_filter_is_a_list_the_keyboard_opens_and_that_keeps_its_choice() {
    let home = Home::ready();
    home.add_transcript();
    let now = chrono::Utc::now().to_rfc3339();
    home.state
        .db
        .add_dictation_entry("d1", "a dictation", &now)
        .unwrap();
    crate::refresh_timeline(&home.window, &home.state);
    settle();
    let filter = || {
        labelled(
            &home.window,
            AccessibleRole::Combobox,
            &["Filter the history"],
        )
    };
    let rows = || {
        ["Interview.m4a", "a dictation"]
            .map(|title| count_labelled(&home.window, AccessibleRole::Text, title))
    };
    assert_eq!(filter().accessible_value().as_deref(), Some("All"));
    assert_eq!(rows(), [1, 1]);

    for _ in 0..30 {
        if rings(&home.window)
            .iter()
            .any(|ring| surrounds(ring, &filter()))
        {
            break;
        }
        press(&home.window, Key::Tab);
    }
    press(&home.window, Key::Return);
    let options = ["All", "Meetings", "Dictations", "Files"];
    for option in options {
        labelled(&home.window, AccessibleRole::ListItem, &[option]);
    }
    let list = labelled(&home.window, AccessibleRole::List, &["Filter the history"]);
    assert_eq!(
        list.size().width,
        filter().size().width,
        "the list ends with its field"
    );
    press(&home.window, Key::End);
    press(&home.window, Key::Return);
    assert_eq!(filter().accessible_value().as_deref(), Some("Files"));
    assert_eq!(rows(), [1, 0]);

    home.window.set_settings_open(true);
    settle();
    home.window.set_settings_open(false);
    settle();
    assert_eq!(filter().accessible_value().as_deref(), Some("Files"));
    assert_eq!(rows(), [1, 0]);
}

#[test]
fn a_finished_file_closes_the_dialog_and_shows_its_text() {
    let home = Home::ready();
    home.add_transcript();
    home.ui().invoke_open_dialog();
    home.transcribing();
    show_event(
        &home.window,
        &home.state,
        FileTranscriptionEvent::Ended(Ok("f1".into())),
    );
    settle();
    assert!(!home.ui().get_dialog_open());
    assert_eq!(
        count_labelled(&home.window, AccessibleRole::Text, "hello from the file"),
        1
    );

    home.window
        .invoke_timeline_item_removed(TimelineKind::File, "f1".into());
    settle();
    assert_eq!(home.state.db.list_file_transcripts().unwrap(), []);
    assert_eq!(home.window.get_expanded_dictation_id(), "");
}

const READY: &str = "Show the text of Interview.m4a";

#[derive(Debug, Clone, Copy)]
enum Hides {
    Search,
    Day,
    Kind,
    Page,
}

impl Hides {
    fn apply(self, home: &Home) {
        let window = &home.window;
        match self {
            Self::Search => {
                window.set_search_query("budget".into());
                window.invoke_search_changed("budget".into());
            }
            Self::Day => {
                window.set_date_filter(slint_kit::ui::CivilDateView {
                    year: 2024,
                    month: 2,
                    day: 1,
                });
                window.invoke_date_filter_changed();
            }
            Self::Kind => window.invoke_filter_changed(TimelineFilter::Dictation),
            Self::Page => {
                window.set_timeline_page(1);
                window.invoke_timeline_page_changed(1);
            }
        }
    }

    fn still_applies(self, home: &Home) -> bool {
        let window = &home.window;
        match self {
            Self::Search => window.get_search_query() == "budget",
            Self::Day => window.get_date_filter().year == 2024,
            Self::Kind => window.get_kind_filter() == TimelineFilter::Dictation,
            Self::Page => window.get_timeline_page() == 1,
        }
    }
}

#[test]
fn a_text_the_history_hides_is_announced_by_the_card_which_shows_it() {
    alone(|| {
        for hides in [Hides::Search, Hides::Day, Hides::Kind, Hides::Page] {
            let home = Home::ready();
            for minute in 0..40 {
                let at = format!("2024-02-01T10:{minute:02}:00Z");
                let text = format!("budget {minute}");
                let db = &home.state.db;
                db.add_dictation_entry(&format!("d{minute}"), &text, &at)
                    .unwrap();
            }
            crate::refresh_timeline(&home.window, &home.state);
            settle();
            hides.apply(&home);
            home.window.set_expanded_dictation_id("d3".into());
            settle();

            home.finishes();
            settle_until("the card says the text is ready", || {
                home.count(AccessibleRole::Button, READY) == 1
            });
            assert_eq!(home.count(AccessibleRole::Text, "Interview.m4a"), 1);
            assert!(hides.still_applies(&home), "{hides:?} is reset by surprise");
            assert_eq!(home.window.get_expanded_dictation_id(), "d3");

            click(&home.window, &home.button(READY));
            assert!(!hides.still_applies(&home), "{hides:?}");
            assert_eq!(
                home.count(AccessibleRole::Text, "hello from the file"),
                1,
                "{hides:?}"
            );
            assert!(!home.ui().get_dialog_open());
            home.button("Transcribe a file");
        }
    });
}

#[test]
fn a_text_the_history_comes_to_show_leaves_the_card() {
    let home = Home::ready();
    Hides::Kind.apply(&home);
    home.finishes();
    home.button(READY);

    home.window.invoke_filter_changed(TimelineFilter::File);
    settle();
    home.button("Transcribe a file");
    assert_eq!(home.count(AccessibleRole::Text, "hello from the file"), 1);
    assert_eq!(home.window.get_kind_filter(), TimelineFilter::File);
}

/// The card would show the name of the second file and open the first text.
#[test]
fn another_file_that_fails_withdraws_the_text_that_was_ready() {
    alone(|| {
        let home = Home::ready();
        Hides::Kind.apply(&home);
        home.finishes();
        home.button(READY);

        home.ui().invoke_open_dialog();
        home.event(home.dropped("Notes.wav"));
        let problem = || home.ui().get_problem() != FileTranscriptionProblem::None;
        settle_until("the file is refused", problem);
        home.ui().set_dialog_open(false);
        settle();

        click(&home.window, &home.button("Transcribe a file"));
        assert!(home.ui().get_dialog_open());
        assert!(Hides::Kind.still_applies(&home));
        assert_eq!(home.window.get_expanded_dictation_id(), "");
    });
}

/// The engine of the test has no model: the window learns it only by asking.
#[test]
fn the_model_is_looked_at_again_when_the_file_runs() {
    let home = Home::ready();
    home.transcribing();
    show_event(&home.window, &home.state, FileTranscriptionEvent::Running);
    settle_until("the model is looked at again", || {
        home.window.get_model_runtime_phase() == crate::TranscriptionPhase::Loading
    });
}

/// A search answers later than the file ends.
#[test]
fn a_text_the_search_finds_is_unfolded_and_not_announced() {
    alone(|| {
        let home = Home::ready();
        home.window.set_search_query("hello".into());
        home.finishes();
        settle_until("the text is unfolded", || {
            assert_eq!(home.count(AccessibleRole::Button, READY), 0);
            home.window.get_expanded_dictation_id() == "f1"
        });
        home.button("Transcribe a file");
        assert_eq!(home.window.get_search_query(), "hello");
    });
}

#[test]
fn settings_count_the_transcripts_of_files() {
    let window = main_window();
    slint::select_bundled_translation("en").expect("bundled translation");
    window.set_settings_open(true);
    window.set_settings_tab(SettingsTab::System);
    for (files, expected) in [
        (0, "1 meeting · 2 dictations · 0 file transcripts"),
        (1, "1 meeting · 2 dictations · 1 file transcript"),
        (5, "1 meeting · 2 dictations · 5 file transcripts"),
    ] {
        crate::data_ui::populate_stats(
            &window,
            &souffle_lib::archive::DataStats {
                db_size_bytes: 4096,
                meeting_count: 1,
                dictation_count: 2,
                file_count: files,
                recordings_size_bytes: 0,
            },
        );
        settle();
        let shown = window
            .root_element()
            .query_descendants()
            .match_predicate(|element| {
                element
                    .accessible_label()
                    .is_some_and(|text| text.contains("1 meeting"))
            })
            .find_first()
            .and_then(|line| line.accessible_label())
            .unwrap_or_default();
        assert!(shown.ends_with(expected), "{shown}");
    }
}

#[test]
fn every_failure_has_its_own_message() {
    let home = Home::ready();
    let mut messages = std::collections::HashSet::new();
    for failure in [
        FileTranscriptionFailure::Unreadable,
        FileTranscriptionFailure::Empty,
        FileTranscriptionFailure::NoSpeech,
        FileTranscriptionFailure::ModelMissing,
        FileTranscriptionFailure::ModelFailed,
        FileTranscriptionFailure::NoDetector,
        FileTranscriptionFailure::Busy,
        FileTranscriptionFailure::Failed,
        FileTranscriptionFailure::NotSaved,
    ] {
        home.transcribing();
        show_event(
            &home.window,
            &home.state,
            FileTranscriptionEvent::Ended(Err(failure)),
        );
        settle();
        assert_eq!(home.ui().get_phase(), FileTranscriptionPhase::Idle);
        let message = home.ui().invoke_problem_message(home.ui().get_problem());
        assert!(!message.is_empty(), "{failure:?}");
        assert_eq!(
            count_labelled(&home.window, AccessibleRole::Text, &message),
            1,
            "{failure:?} is not on Home"
        );
        assert!(messages.insert(message), "{failure:?} repeats another one");
    }
}
