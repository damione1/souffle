//! SOU-276: real UI / native HUD typography fixture. No bootstrap, DB,
//! recording, network, permissions or user preferences are accessed.
//! SOU276_SURFACE=home|settings-{transcription,ai,audio,interface,meetings,system}
//! |onboarding-{permissions,microphone,model,shortcut}[-<state>] (typography_qa/wizard.rs)|detail|meeting|dictation
//! |permissions|update|whats-new|specimen|hud-{dictation,meeting,polishing,loading,finalizing,learned,style-offer}[-compact]
//! |empty|error|loading|detail-{empty,error,loading}
//! |alerts|search|search-empty|detail-{transcript,no-summary,no-provider,no-audio}|update-{downloading,failed}
//! |file[-preparing|-running|-error]|file-home[-text|-ready|-error] (with SOU276_MOCKUP=1)
//! |live-editor[-error|-loading]|settings-suggestions[-empty|-error|-loading]
//! |detail-transcript-long-{editor[-changed|-error],corrected,undo-refused} (with SOU276_MOCKUP=1)
//! SOU276_LANG=<bundled language>, SOU276_DARK=0|1, SOU276_WIDTH=680|1040, SOU276_HEIGHT=820.
//! SOU276_MOCKUP=1 applies the design board data (typography_qa/mockup.rs).
//! SOU276_MODEL=<model id> selects that transcription model, with SOU276_MOCKUP=1.
//! SOU276_INPUT="click:520,40;key:right" replays pointer clicks and keys
//! (left, right, tab, escape, enter) before the snapshot, one every 400 ms;
//! "drag:80,200,300,260" drags between two points; "wait:0" skips a slot.
//! SOU276_SNAPSHOT=<png path> renders the settled window to a file and exits
//! (see capture_mockup_surfaces.sh; use SLINT_SCALE_FACTOR=1 to match the mockups).
//!
//! Load, with SOU276_MOCKUP=1: SOU276_TRANSCRIPT_MINUTES=<n> (a synthetic
//! meeting on detail-transcript-long, SOU276_TRANSCRIPT_LAYOUT=text for the
//! text layout), SOU276_LIST_ROWS=<n> (settings-transcription-long),
//! SOU276_HISTORY_DAYS=<n> (home), SOU276_COMPACT_LINES=<n> (detail),
//! SOU276_FILE_WORDS=<n> (file-home-text),
//! SOU276_DICTATION_WORDS=<n> (dictation, streamed).
//! SOU276_COMMAND=<state> (settings-system, the command line section).
//! SOU276_DESKTOP=1 (settings-audio on a Mac without a lid).
//! SOU276_SCROLL_BENCH=1 scrolls that list and prints the cost of each step
//! (typography_qa/scroll_bench.rs): SOU276_SCROLL_BENCH_FRAMES=<steps a pass>,
//! SOU276_SCROLL_BENCH_INTERVAL_MS=<ms>, SOU276_SCROLL_BENCH_WHEEL=1 (wheel
//! events instead of the scroll position), SOU276_BENCH_LIST=snippets,
//! SOU276_HISTORY_REFRESH=1 (refresh the history instead of scrolling it,
//! SOU276_HISTORY_REFRESH_SEARCH=1 to alternate a search and its clearing,
//! SOU276_HISTORY_REFRESH_PAGES=1 to alternate two pages).
//! SOU276_HISTORY_PAGE_SIZE=<n> and SOU276_HISTORY_PAGE=<n> override the page.
use souffle_lib::i18n::UiLocale;
use souffle_slint::*;
#[allow(dead_code)]
#[path = "../src/audio_ui.rs"]
mod audio_ui;
#[allow(dead_code)]
#[path = "../src/ia_ui.rs"]
mod ia_ui;
#[allow(dead_code)]
#[path = "../src/lists_ui.rs"]
mod lists_ui;
#[allow(dead_code)]
#[path = "../src/live_transcript.rs"]
mod live_transcript;
#[allow(dead_code)]
#[path = "../src/live_view.rs"]
mod live_view;
#[allow(dead_code)]
#[path = "../src/microphone_list.rs"]
mod microphone_list;
#[allow(dead_code)]
#[path = "../src/model_ui.rs"]
mod model_ui;
#[allow(dead_code)]
#[path = "../src/settings_kit.rs"]
mod settings_kit;
#[allow(dead_code)]
#[path = "../src/timeline.rs"]
mod timeline;
#[allow(dead_code)]
#[path = "../src/transcript.rs"]
mod transcript;
#[allow(dead_code)]
#[path = "../src/transcript_window.rs"]
mod transcript_window;
#[path = "../src/typography.rs"]
mod typography;
// The app rule projection needs the live settings I/O stack.
mod app_branch_ui {
    pub(crate) fn populate(_: &super::MainWindow, _: &souffle_lib::settings::AppSettings) {}
}
#[path = "typography_qa/mockup.rs"]
mod mockup;
#[path = "typography_qa/scroll_bench.rs"]
mod scroll_bench;
#[path = "typography_qa/wizard.rs"]
mod wizard;
use slint::winit_030::WinitWindowAccessor;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::ffi::CString;

unsafe extern "C" {
    fn pill_panel_create();
    fn pill_panel_set_visible(visible: i32);
    fn pill_panel_set_capture_excluded(excluded: i32);
    fn pill_panel_set_mode(
        mode: i32,
        title: *const std::ffi::c_char,
        stop: *const std::ffi::c_char,
        a11y: *const std::ffi::c_char,
    );
    fn pill_panel_set_live_text(text: *const std::ffi::c_char, provisional: i32);
    fn pill_typography_verify() -> i32;
    fn pill_typography_register(bytes: *const u8, count: usize, index: i32) -> i32;
}
fn strings(values: &[&str]) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        values
            .iter()
            .map(|value| SharedString::from(*value))
            .collect::<Vec<_>>(),
    ))
}
fn model<T: Clone + 'static>(values: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(values))
}
fn remove_fixture_suggestion(window: &MainWindow, id: i32) {
    let rows = window.get_settings_dictionary_suggestions();
    let remaining = (0..rows.row_count())
        .filter_map(|index| rows.row_data(index))
        .filter(|row| row.id != id)
        .collect::<Vec<_>>();
    window.set_settings_dictionary_suggestion_count(remaining.len() as i32);
    window.set_settings_dictionary_suggestion_content_height(remaining.len() as f32 * 52.0);
    window.set_settings_dictionary_suggestions(model(remaining));
}
fn save_png(window: &MainWindow, path: &std::path::Path) {
    let frame = window.window().take_snapshot().unwrap();
    image::save_buffer(
        path,
        frame.as_bytes(),
        frame.width(),
        frame.height(),
        image::ExtendedColorType::Rgba8,
    )
    .unwrap();
}
/// One step of SOU276_INPUT, dispatched through the window like real input.
fn replay(window: &MainWindow, step: &str) {
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    let (kind, value) = step.split_once(':').expect("kind:value");
    let events = match kind {
        "click" => {
            let (x, y) = value.split_once(',').expect("click:x,y");
            let position =
                slint::LogicalPosition::new(x.parse().expect("x"), y.parse().expect("y"));
            let button = PointerEventButton::Left;
            vec![
                WindowEvent::PointerMoved { position },
                WindowEvent::PointerPressed { position, button },
                WindowEvent::PointerReleased { position, button },
                // Leave the target so the capture shows no hover.
                WindowEvent::PointerExited,
            ]
        }
        "drag" => {
            let points: Vec<f32> = value
                .split(',')
                .map(|value| value.parse().expect("drag:x,y,x,y"))
                .collect();
            let [from_x, from_y, to_x, to_y] = points[..] else {
                panic!("drag:x,y,x,y");
            };
            let at = |share: f32| {
                slint::LogicalPosition::new(
                    from_x + (to_x - from_x) * share,
                    from_y + (to_y - from_y) * share,
                )
            };
            let button = PointerEventButton::Left;
            let mut events = vec![
                WindowEvent::PointerMoved { position: at(0.0) },
                WindowEvent::PointerPressed {
                    position: at(0.0),
                    button,
                },
            ];
            events.extend((1..=20).map(|step| WindowEvent::PointerMoved {
                position: at(step as f32 / 20.0),
            }));
            events.push(WindowEvent::PointerReleased {
                position: at(1.0),
                button,
            });
            events
        }
        // Skips a slot, to let a simulated download finish.
        "wait" => Vec::new(),
        "key" => {
            let key = match value {
                "left" => Key::LeftArrow,
                "right" => Key::RightArrow,
                "tab" => Key::Tab,
                "escape" => Key::Escape,
                "enter" => Key::Return,
                other => panic!("unknown key {other}"),
            };
            vec![
                WindowEvent::KeyPressed { text: key.into() },
                WindowEvent::KeyReleased { text: key.into() },
            ]
        }
        other => panic!("unknown input {other}"),
    };
    for event in events {
        window.window().dispatch_event(event);
    }
}
fn main() {
    let lang = std::env::var("SOU276_LANG").unwrap_or_else(|_| "fr".into());
    let dark = std::env::var("SOU276_DARK").as_deref() != Ok("0");
    let surface = std::env::var("SOU276_SURFACE").unwrap_or_else(|_| "home".into());
    let width = std::env::var("SOU276_WIDTH")
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
        .unwrap_or(1040.);
    let height = std::env::var("SOU276_HEIGHT")
        .ok()
        .and_then(|value| value.parse::<f32>().ok())
        .unwrap_or(820.);
    let snapshot = std::env::var_os("SOU276_SNAPSHOT").map(std::path::PathBuf::from);
    slint::BackendSelector::new()
        .renderer_name("skia".into())
        .require_metal()
        .select()
        .unwrap();
    souffle_lib::native::appearance::apply_resolved(dark);
    let window = settings_kit::new_window().unwrap();
    slint::select_bundled_translation(&lang).unwrap();
    souffle_lib::i18n::remember(&lang);
    window.global::<SettingsOptions>().invoke_localize();
    let proof = typography::initialize(&window).unwrap();
    for row in proof {
        println!("Skia {row}");
    }
    if std::env::var("SOU276_FAIL_REGISTRATION").as_deref() == Ok("1") {
        // Test-only failure injection at the FFI boundary; never a product env.
        assert_ne!(
            unsafe { pill_typography_register(b"broken".as_ptr(), 6, 0) },
            0
        );
        assert_ne!(unsafe { pill_typography_verify() }, 0);
        println!("invalid native registration rejected before layout");
        return;
    }
    souffle_lib::pill::register_fonts().unwrap();
    assert_eq!(unsafe { pill_typography_verify() }, 0);
    println!(
        "QA sha={} profile={} surface={surface} locale={lang} dark={dark} size={width}x{height} renderer=Skia/Metal no-bootstrap no-DB no-network",
        env!("SOUFFLE_BUILD_GIT_SHA"),
        env!("SOUFFLE_BUILD_PROFILE")
    );
    window
        .window()
        .set_size(slint::LogicalSize::new(width, height));
    window.global::<Theme>().set_dark(dark);
    window.set_settings_theme(if dark {
        AppTheme::Dark
    } else {
        AppTheme::Light
    });
    window.set_settings_locale(UiLocale::from_setting(&lang).into());
    window.set_dictation_shortcut("⌘ ⌥ ⇧ D".into());
    window.set_header_model_label("Apple Speech & Inter".into());
    window.set_model_runtime_phase(TranscriptionPhase::Ready);
    window.set_settings_selected_model_label("Apple Speech Français & English".into());
    window.set_settings_model_labels(strings(&[
        "Apple Speech Français & English",
        "Whisper Large V3 Turbo",
    ]));
    window.set_settings_summary_model_labels(strings(&[
        "Apple Intelligence",
        "Local — Inter & français",
    ]));
    window.set_settings_app_version("SOU-276 QA".into());
    window.set_settings_open(surface.starts_with("settings-"));
    window.set_settings_tab(match surface.as_str() {
        "settings-ai" | "settings-ai-ollama" => SettingsTab::Ai,
        "settings-audio" => SettingsTab::Audio,
        "settings-interface" => SettingsTab::Interface,
        "settings-meetings" | "settings-meetings-denied" => SettingsTab::Meetings,
        "settings-system" => SettingsTab::System,
        _ => SettingsTab::Transcription,
    });
    window.set_settings_dictionary_learning_options(model(
        souffle_lib::settings::DictionaryLearningMode::ALL
            .into_iter()
            .map(|mode| DictionaryLearningOption {
                mode: match mode {
                    souffle_lib::settings::DictionaryLearningMode::Disabled => {
                        DictionaryLearningMode::Disabled
                    }
                    souffle_lib::settings::DictionaryLearningMode::Suggestions => {
                        DictionaryLearningMode::Suggestions
                    }
                    souffle_lib::settings::DictionaryLearningMode::Automatic => {
                        DictionaryLearningMode::Automatic
                    }
                },
            })
            .collect(),
    ));
    window.set_settings_dictionary_learning_mode(DictionaryLearningMode::Suggestions);
    let weak = window.as_weak();
    window.on_settings_dictionary_learning_mode_changed(move |mode| {
        if let Some(window) = weak.upgrade() {
            window.set_settings_dictionary_learning_mode(mode);
            println!("dictionary learning action accepted: {mode:?}");
        }
    });
    if surface.starts_with("settings-suggestions") {
        let rows = if surface == "settings-suggestions-empty" {
            Vec::new()
        } else {
            vec![
                DictionarySuggestionRow {
                    id: 1,
                    misspelling: "oeufs & equipe".into(),
                    term: "œufs & Équipe".into(),
                },
                DictionarySuggestionRow {
                    id: 2,
                    misspelling: "Kubernetis".into(),
                    term: "Kubernetes — accès ⌘ ⌥ ⇧".into(),
                },
            ]
        };
        window.set_settings_dictionary_suggestion_count(rows.len() as i32);
        window.set_settings_dictionary_suggestion_content_height(rows.len() as f32 * 52.0);
        window.set_settings_dictionary_suggestions(model(rows));
        window.set_settings_dictionary_suggestion_busy(surface == "settings-suggestions-loading");
        if surface == "settings-suggestions-error" {
            window.set_settings_dictionary_suggestion_error(if lang == "en" {
                "Correction failed & unavailable — try again.".into()
            } else {
                "Échec de correction & accès refusé — réessayez.".into()
            });
        }
    }
    let weak = window.as_weak();
    window.on_settings_dictionary_suggestion_accept_requested(move |id| {
        if let Some(window) = weak.upgrade() {
            remove_fixture_suggestion(&window, id);
            println!("dictionary suggestion accept action: {id}");
        }
    });
    let weak = window.as_weak();
    window.on_settings_dictionary_suggestion_dismiss_requested(move |id| {
        if let Some(window) = weak.upgrade() {
            remove_fixture_suggestion(&window, id);
            println!("dictionary suggestion dismiss action: {id}");
        }
    });
    let weak = window.as_weak();
    window.on_settings_theme_changed(move |theme| {
        if let Some(window) = weak.upgrade() {
            window.global::<Theme>().set_dark(match theme {
                AppTheme::Dark => true,
                AppTheme::Light => false,
                AppTheme::System => false,
            });
            window.set_settings_theme(theme);
            souffle_lib::native::appearance::apply_resolved(window.global::<Theme>().get_dark());
            println!("theme action accepted: {theme:?}");
        }
    });
    window.on_stop_requested(|| println!("stop action accepted"));
    window.set_timeline_is_empty(false);
    window.set_timeline_groups(model(vec![TimelineDayGroup {
        day: TimelineDay::Today,
        entries: model(vec![HistoryEntry {
            id: "fixture".into(),
            kind: TimelineKind::Meeting,
            title: "Équipe & « œufs » — accès ⌘ ⌥ ⇧".into(),
            time_label: "09:10".into(),
            duration_label: "00:09".into(),
            has_summary: true,
            ..Default::default()
        }]),
        ..Default::default()
    }]));
    if surface == "empty" {
        window.set_timeline_is_empty(true);
        window.set_timeline_groups(model(Vec::new()));
    }
    if surface == "error" {
        window.set_model_runtime_phase(TranscriptionPhase::Failed);
        window.set_transcription_status_message("MODEL_ERROR".into());
    }
    if surface == "loading" {
        window.set_model_runtime_phase(TranscriptionPhase::Loading);
        window.set_transcription_status_message("MODEL_PREPARING".into());
    }
    window.set_onboarding_open(surface.starts_with("onboarding-"));
    window.set_onboarding_step(wizard::step_for(&surface));
    window.set_onboarding_step_count(4);
    window.set_onboarding_permission_rows(model(vec![
        PermissionRow {
            kind: PermissionKind::Microphone,
            state: AccessState::Granted,
            busy: false,
        },
        PermissionRow {
            kind: PermissionKind::SystemAudio,
            state: AccessState::Denied,
            busy: false,
        },
        PermissionRow {
            kind: PermissionKind::Accessibility,
            state: AccessState::Denied,
            busy: false,
        },
    ]));
    window.set_onboarding_device_labels(strings(&["Microphone — Équipe & USB"]));
    window.set_onboarding_selected_device_index(0);
    window.set_onboarding_model_labels(strings(&[
        "Apple Speech Français & English",
        "Whisper Large V3 Turbo",
    ]));
    window.set_onboarding_selected_model_index(0);
    window.set_onboarding_toggle_shortcut_label("⌘ ⌥ ⇧ D".into());
    let text = "Équipe & œufs : « Bonjour ! » é è ê ë à ç Œ É ’ … € 0123456789. La dernière ligne reste lisible & accessible.";
    let blocks = model(vec![TranscriptBlock {
        can_edit: surface.starts_with("live-editor") || surface == "meeting",
        has_speaker: true,
        speaker: SpeakerRole::Me,
        timestamp: "00:09".into(),
        text: text.into(),
        words: model(
            text.split_inclusive(' ')
                .map(|word| TranscriptWord {
                    text: word.trim_end().into(),
                    trailing_text: if word.ends_with(' ') {
                        " ".into()
                    } else {
                        "".into()
                    },
                    clickable: true,
                    provisional: false,
                })
                .collect(),
        ),
        ..Default::default()
    }]);
    if surface.starts_with("detail") {
        window.set_active_meeting_id("fixture".into());
        window.set_meeting_detail_title("Équipe & français — œ Œ €".into());
        window.set_meeting_detail_meta(MeetingMeta {
            day: "5".into(),
            month: "10".into(),
            year: "2026".into(),
            hour: "09".into(),
            minute: "10".into(),
            duration: "00:09".into(),
            segments: 2,
            sessions: 1,
        });
        window.set_meeting_detail_transcript_blocks(blocks.clone());
        window.set_meeting_detail_transcript_segment_count(1);
        let summary =
            format!("# Résumé & décisions\n\n{text}\n\n- Dernière ligne : accès clavier & ⌘ ⌥ ⇧");
        window.set_meeting_detail_summary_body(summary.as_str().into());
        window.set_meeting_detail_summary(summary.into());
        window.set_meeting_detail_summary_key_points(strings(&[text]));
        window.set_meeting_detail_notes(text.into());
        if surface == "detail-empty" {
            window.set_meeting_detail_transcript_blocks(model(Vec::new()));
            window.set_meeting_detail_transcript_segment_count(0);
            window.set_meeting_detail_summary("".into());
            window.set_meeting_detail_summary_key_points(strings(&[]));
            window.set_meeting_detail_notes("".into());
        }
        if surface == "detail-error" {
            window.set_meeting_detail_summary("".into());
            window.set_meeting_detail_summary_generation_error(
                "Échec & accès refusé : réessayez.".into(),
            );
            window.set_meeting_detail_export_error("Échec & accès refusé : réessayez.".into());
        }
        if surface == "detail-loading" {
            window.set_meeting_detail_summary("".into());
            window.set_meeting_detail_summary_is_generating(true);
            window.set_meeting_detail_summary_generation_progress(
                "Préparation & dernière ligne…".into(),
            );
            window.set_meeting_detail_has_audio(true);
            window.set_meeting_detail_audio_loading(true);
        }
    }
    if surface == "meeting" || surface == "dictation" || surface.starts_with("live-editor") {
        window.set_recording_mode(if surface != "dictation" {
            RecordingMode::Meeting
        } else {
            RecordingMode::Dictation
        });
        window.set_live_system_audio(LiveSystemAudio::Active);
        window.set_live_transcript_empty(false);
        window.set_live_transcript_blocks(blocks);
        window.set_live_text(text.into());
        window.set_live_dictation_words(model(
            text.split_whitespace()
                .map(|word| TranscriptWord {
                    text: word.into(),
                    trailing_text: " ".into(),
                    clickable: true,
                    provisional: false,
                })
                .collect(),
        ));
        window.set_live_elapsed_offset_seconds(9);
    }
    if surface.starts_with("live-editor") {
        window.set_live_edit_text(text.into());
        window.set_live_edit_open(true);
        window.set_live_edit_busy(surface == "live-editor-loading");
        window.set_live_edit_failed(surface == "live-editor-error");
    }
    let weak = window.as_weak();
    window.on_live_paragraph_edit_requested(move |row| {
        if let Some(window) = weak.upgrade() {
            window.set_live_edit_text(window.get_live_text());
            window.set_live_edit_open(true);
            println!("live paragraph edit requested: {row}");
        }
    });
    let weak = window.as_weak();
    window.on_live_paragraph_edit_cancelled(move || {
        if let Some(window) = weak.upgrade() {
            window.set_live_edit_open(false);
            println!("live paragraph edit cancelled");
        }
    });
    let weak = window.as_weak();
    window.on_live_paragraph_edit_saved(move |text| {
        if let Some(window) = weak.upgrade() {
            window.set_live_edit_text(text.clone());
            window.set_live_edit_open(false);
            println!("live paragraph edit save action: {text}");
        }
    });
    if surface == "permissions" {
        window.set_settings_permissions_dialog_open(true);
    }
    if surface == "update" {
        window.set_update_available_open(true);
        window.set_update_latest_version("4.1 & Inter".into());
        window.set_update_release_notes_blocks(model(vec![MarkdownBlock {
            kind: MarkdownBlockKind::Paragraph,
            text: text.into(),
            ..Default::default()
        }]));
    }
    if surface == "whats-new" {
        window.set_whats_new_open(true);
        window.set_whats_new_version("4.1".into());
        window.set_whats_new_content_blocks(model(vec![MarkdownBlock {
            kind: MarkdownBlockKind::Paragraph,
            text: text.into(),
            ..Default::default()
        }]));
    }
    if std::env::var("SOU276_MOCKUP").as_deref() == Ok("1") {
        mockup::apply(&window, &surface);
    }
    if surface == "specimen" {
        let specimen = TypographySpecimen::new().unwrap();
        specimen.set_foreground(window.global::<Theme>().get_text_primary().into());
        specimen
            .window()
            .set_size(slint::LogicalSize::new(1040., 780.));
        specimen.set_canvas(window.global::<Theme>().get_canvas().into());
        specimen.run().unwrap();
    } else {
        if surface.starts_with("hud-") {
            use souffle_lib::pill::PillPanelMode;
            let mode = if surface.starts_with("hud-meeting") {
                PillPanelMode::Meeting
            } else if surface.starts_with("hud-polishing") {
                PillPanelMode::Polishing
            } else if surface.starts_with("hud-loading") {
                PillPanelMode::Loading
            } else if surface.starts_with("hud-finalizing") {
                PillPanelMode::Finalizing
            } else if surface.starts_with("hud-notice") {
                PillPanelMode::Notice
            } else if surface.starts_with("hud-learned") {
                PillPanelMode::Learned
            } else if surface.starts_with("hud-style-offer") {
                PillPanelMode::StyleOffer
            } else {
                PillPanelMode::Dictation
            };
            let strings = &UiLocale::from_setting(&lang).strings().pill;
            let learned = souffle_lib::i18n::fill(strings.learned, &[("term", &"Kubernetes")]);
            let style = window
                .global::<PickerLabels>()
                .invoke_display("__PROFESSIONAL_EMAIL__".into());
            let style_offer = souffle_lib::i18n::fill(
                strings.style_offer,
                &[("style", &style), ("app", &"Mail")],
            );
            let title = CString::new(match mode {
                PillPanelMode::Dictation => strings.dictating,
                PillPanelMode::Meeting => "",
                PillPanelMode::Polishing => strings.reformulating,
                PillPanelMode::Loading => strings.loading_listening,
                PillPanelMode::Finalizing => strings.finalizing,
                PillPanelMode::Notice => strings.too_short,
                PillPanelMode::Learned => &learned,
                PillPanelMode::StyleOffer => &style_offer,
            })
            .unwrap();
            let a11y = CString::new(match mode {
                PillPanelMode::Dictation => strings.dictating_a11y,
                PillPanelMode::Meeting => strings.meeting_a11y,
                PillPanelMode::Polishing => strings.reformulating_a11y,
                PillPanelMode::Loading => strings.loading_listening,
                PillPanelMode::Finalizing => strings.finalizing_a11y,
                PillPanelMode::Notice => strings.too_short_a11y,
                PillPanelMode::Learned => &learned,
                PillPanelMode::StyleOffer => &style_offer,
            })
            .unwrap();
            let stop = CString::new(match mode {
                PillPanelMode::Learned => strings.undo,
                PillPanelMode::StyleOffer => strings.use_style,
                PillPanelMode::Dictation
                | PillPanelMode::Meeting
                | PillPanelMode::Polishing
                | PillPanelMode::Loading
                | PillPanelMode::Finalizing
                | PillPanelMode::Notice => strings.stop_recording,
            })
            .unwrap();
            let live = CString::new(match mode {
                PillPanelMode::Dictation | PillPanelMode::Finalizing
                    if !surface.ends_with("-compact") =>
                {
                    format!("{text} {text} {text} Dernière ligne récente & conservée.")
                }
                PillPanelMode::Dictation
                | PillPanelMode::Meeting
                | PillPanelMode::Polishing
                | PillPanelMode::Loading
                | PillPanelMode::Finalizing
                | PillPanelMode::Notice
                | PillPanelMode::Learned
                | PillPanelMode::StyleOffer => String::new(),
            })
            .unwrap();
            unsafe {
                pill_panel_create();
                pill_panel_set_capture_excluded(0);
                pill_panel_set_mode(mode as i32, title.as_ptr(), stop.as_ptr(), a11y.as_ptr());
                pill_panel_set_live_text(live.as_ptr(), 0);
                pill_panel_set_visible(1);
            }
        }
        let clickable = snapshot.is_none() || std::env::var_os("SOU276_INPUT").is_some();
        let _wizard =
            (clickable && surface.starts_with("onboarding-")).then(|| wizard::interactive(&window));
        // The real app loads the settings before it opens them.
        let weak = window.as_weak();
        window.on_settings_requested(move || weak.unwrap().set_settings_open(true));
        let steps: Vec<String> = std::env::var("SOU276_INPUT")
            .map(|input| input.split_terminator(';').map(str::to_owned).collect())
            .unwrap_or_default();
        for (index, step) in steps.into_iter().enumerate() {
            let weak = window.as_weak();
            slint::Timer::single_shot(
                std::time::Duration::from_millis(800 + 400 * index as u64),
                move || replay(&weak.unwrap(), &step),
            );
        }
        let unclamp = slint::Timer::default();
        let capture = slint::Timer::default();
        if let Some(path) = snapshot {
            // macOS clamps a shown window to the screen height and the settings
            // boards are taller. Raising the minimum size lifts that clamp.
            let weak = window.as_weak();
            unclamp.start(
                slint::TimerMode::SingleShot,
                std::time::Duration::from_millis(300),
                move || {
                    let window = weak.unwrap();
                    window.window().with_winit_window(|winit| {
                        let size = slint::winit_030::winit::dpi::PhysicalSize::new(
                            width as u32,
                            height as u32,
                        );
                        winit.set_min_inner_size(Some(size));
                    });
                    window
                        .window()
                        .set_size(slint::LogicalSize::new(width, height));
                },
            );
            let weak = window.as_weak();
            capture.start(
                slint::TimerMode::SingleShot,
                std::time::Duration::from_millis(
                    std::env::var("SOU276_SNAPSHOT_DELAY_MS")
                        .ok()
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(1500),
                ),
                move || {
                    save_png(&weak.unwrap(), &path);
                    slint::quit_event_loop().unwrap();
                },
            );
        }
        window.run().unwrap();
    }
}
