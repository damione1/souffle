//! Data reproducing the states drawn on the design boards, applied on top of the
//! typography fixture when SOU276_MOCKUP=1. French boards, no live services.
use super::{
    audio_ui, ia_ui, lists_ui, live_view, microphone_list, model, model_ui, scroll_bench, strings,
    timeline, transcript, transcript_window, wizard,
};
use slint::{ComponentHandle, Model};
use souffle_lib::audio::{AudioInputDevice, InputPriority, KnownDevice, TransportType};
use souffle_lib::db::dictionary::DictionarySuggestion;
use souffle_lib::db::snippets::SnippetEntry;
use souffle_lib::engine::{Speaker, TranscriptionSegment};
use souffle_lib::filter::{DictionaryEntry, UnreviewedAlias};
use souffle_lib::settings::{AppSettings, SummaryTemplate};
use souffle_lib::snippets::SnippetPlacement;
use souffle_lib::summary::{
    SummaryModelDescriptor, SummaryProviderChoice, SummaryProviderKind, SummaryProvidersStatus,
};
use souffle_lib::transcript::MeetingRecordingSession;
use souffle_slint::*;
use std::{cell::RefCell, rc::Rc};

pub(super) fn apply(window: &MainWindow, surface: &str) {
    // The boards draw the meeting summaries, which sit behind an opt-in.
    window.global::<SummarizationUi>().set_enabled(true);
    window.global::<CompressionUi>().set_model_megabytes(
        (souffle_lib::models::compression::download_bytes() as f64 / 1_000_000.) as f32,
    );
    window.set_dictation_shortcut("⌥ Espace".into());
    window.set_header_model_label(model_ui::selected_model_short_label(&wizard::catalog()).into());
    if surface.starts_with("settings-") {
        settings(window);
        settings_state(window, surface);
    } else if surface.starts_with("onboarding-") {
        wizard::apply(window, surface);
    } else if surface.starts_with("detail") {
        detail(window, surface);
    } else if surface == "meeting" || surface == "dictation" {
        recording(window, surface);
    } else {
        home(window, surface);
        dialogs(window, surface);
    }
}

/// Same path shape as `audio_player::waveform_commands`.
fn waveform(peaks: &[f32]) -> String {
    peaks
        .iter()
        .enumerate()
        .map(|(i, peak)| {
            let ry = (1.5_f32 / 44.0).min(peak / 2.0);
            let start = (1.0 - peak) / 2.0 + ry;
            let side = peak - 2.0 * ry;
            format!(
                "M{i} {start:.3}a0.265 {ry:.3} 0 0 1 0.53 0v{side:.3}a0.265 {ry:.3} 0 0 1 -0.53 0z"
            )
        })
        .collect()
}

fn entry(
    kind: TimelineKind,
    id: &str,
    title: &str,
    duration: &str,
    time: &str,
    has_summary: bool,
) -> HistoryEntry {
    HistoryEntry {
        kind,
        id: id.into(),
        title: title.into(),
        duration_label: duration.into(),
        time_label: time.into(),
        has_summary,
        ..Default::default()
    }
}

fn event(title: &str, range: &str, people: i32, phase: UpcomingPhase) -> UpcomingEvent {
    UpcomingEvent {
        id: title.into(),
        title: title.into(),
        time_range: range.into(),
        participant_count: people,
        phase,
    }
}

fn home(window: &MainWindow, surface: &str) {
    use TimelineKind::{Dictation, File, Meeting};
    // First launch keeps the calendar disconnected and the history empty.
    if surface == "empty" {
        return;
    }
    window.set_settings_calendar_enabled(true);
    window.set_settings_calendar_permission(AccessState::Granted);
    if std::env::var("SOU276_DICTIONARY").as_deref() == Ok("review") {
        window.set_dictionary_reminder_count(2);
    }
    if surface == "search-empty" {
        window.set_search_query("budget 2027".into());
        window.set_kind_filter(TimelineFilter::Meeting);
        window.set_timeline_has_matches(false);
        window.set_timeline_groups(model(Vec::new()));
        return;
    }
    if surface == "search" {
        window.set_search_query("fournisseur".into());
        window.set_timeline_groups(model(search_results()));
        return;
    }
    window.set_upcoming_events(model(vec![
        event(
            "Point produit hebdo",
            "09:00 – 09:30",
            6,
            UpcomingPhase::Past,
        ),
        event(
            "Revue design : écran réunions",
            "10:30 – 11:15",
            4,
            UpcomingPhase::Now,
        ),
        event("1:1 Camille", "14:00 – 14:30", 2, UpcomingPhase::Next),
        event(
            "Comité de pilotage T4",
            "16:00 – 17:00",
            9,
            UpcomingPhase::Later,
        ),
    ]));
    window.set_timeline_groups(model(vec![
        TimelineDayGroup {
            day: TimelineDay::Today,
            entries: model(vec![
                entry(
                    Meeting,
                    "a",
                    "Revue design : écran réunions",
                    "41:12",
                    "10:34",
                    true,
                ),
                HistoryEntry {
                    original: "euh penser à relancer le fournisseur pour euh la facture de mars"
                        .into(),
                    ..entry(
                        Dictation,
                        "b",
                        "Penser à relancer le fournisseur pour la facture de mars",
                        "0:32",
                        "09:48",
                        false,
                    )
                },
                HistoryEntry {
                    text: file_text().into(),
                    ..entry(
                        File,
                        "file",
                        "Entretien client Martin.m4a",
                        "18:27",
                        "09:21",
                        false,
                    )
                },
                entry(Meeting, "c", "Point produit hebdo", "28:05", "09:00", true),
                entry(
                    Dictation,
                    "d",
                    "Idée : afficher le résumé en premier dans la vue lecture",
                    "0:18",
                    "08:12",
                    false,
                ),
            ]),
            ..Default::default()
        },
        TimelineDayGroup {
            day: TimelineDay::Yesterday,
            entries: model(vec![
                entry(Meeting, "e", "Atelier roadmap T1", "1:12:44", "16:20", true),
                entry(
                    Dictation,
                    "f",
                    "Mail à Julien : confirmation du devis",
                    "0:44",
                    "11:05",
                    false,
                ),
                entry(
                    Meeting,
                    "g",
                    "Entretien candidat : développeuse Rust",
                    "52:31",
                    "10:00",
                    false,
                ),
            ]),
            ..Default::default()
        },
    ]));
    if let Some(days) = std::env::var("SOU276_HISTORY_DAYS")
        .ok()
        .and_then(|value| value.parse::<i32>().ok())
    {
        long_history(window, days);
    }
    if surface == "alerts" {
        window.set_mic_stall_visible(true);
        window.set_mic_stall_kind(MicStall::TimedOut);
        window.set_mic_stall_device("MacBook Pro Microphone".into());
        window.set_dictation_recovery_text("Pensez à relancer le fournisseur pour la facture de mars et à confirmer la date du comité avec Camille avant vendredi.".into());
        window.set_meeting_status_message("MEETING_FINALIZATION_TIMEOUT".into());
    }
}

/// What was heard in the audio file of the history: a few sentences, or
/// `SOU276_FILE_WORDS` words.
fn file_text() -> String {
    const TEXT: &str = "Merci d'avoir pris le temps de nous recevoir. On voulait revenir sur \
        la livraison du mois dernier et voir avec vous ce qui a bien marché, et ce qu'on peut \
        simplifier pour la suite. Le premier point, c'est le délai entre la commande et la \
        confirmation : trois jours, c'est trop long pour vos équipes.";
    let wanted = std::env::var("SOU276_FILE_WORDS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok());
    match wanted {
        Some(count) => TEXT
            .split_whitespace()
            .cycle()
            .take(count)
            .collect::<Vec<_>>()
            .join(" "),
        None => TEXT.split_whitespace().collect::<Vec<_>>().join(" "),
    }
}

/// An audio file being transcribed, or one that gave no text.
fn audio_file(window: &MainWindow, surface: &str) {
    let ui = window.global::<FileTranscriptionUi>();
    ui.set_dialog_open(!surface.starts_with("file-home"));
    ui.set_file_name("Entretien client Martin.m4a".into());
    match surface {
        "file-preparing" => ui.set_phase(FileTranscriptionPhase::Preparing),
        "file-running" | "file-home" => {
            ui.set_phase(FileTranscriptionPhase::Running);
            ui.set_progress(0.42);
        }
        "file-error" | "file-home-error" => {
            ui.set_problem(FileTranscriptionProblem::NoSpeech);
        }
        "file-home-text" => window.set_expanded_dictation_id("file".into()),
        "file-home-ready" => {
            window.set_kind_filter(TimelineFilter::Meeting);
            let days = window.get_timeline_groups();
            let days = days.iter().map(|day| TimelineDayGroup {
                entries: model(
                    day.entries
                        .iter()
                        .filter(|entry| entry.kind == TimelineKind::Meeting)
                        .collect(),
                ),
                ..day
            });
            window.set_timeline_groups(model(days.collect()));
            ui.set_ready(true);
        }
        _ => {}
    }
}

/// A search found in a dictation, and in what was said in two meetings.
fn search_results() -> Vec<TimelineDayGroup> {
    use TimelineKind::{Dictation, Meeting};
    vec![
        TimelineDayGroup {
            day: TimelineDay::Today,
            entries: model(vec![
                HistoryEntry {
                    excerpt: "…il faut que Camille rappelle le fournisseur avant vendredi, sinon on décale la livraison…"
                        .into(),
                    ..entry(
                        Meeting,
                        "a",
                        "Revue design : écran réunions",
                        "41:12",
                        "10:34",
                        true,
                    )
                },
                entry(
                    Dictation,
                    "b",
                    "Penser à relancer le fournisseur pour la facture de mars",
                    "",
                    "09:48",
                    false,
                ),
            ]),
            ..Default::default()
        },
        TimelineDayGroup {
            day: TimelineDay::Yesterday,
            entries: model(vec![HistoryEntry {
                excerpt: "Le fournisseur de câbles a répondu.".into(),
                ..entry(
                    Meeting,
                    "e",
                    "Atelier roadmap T1",
                    "1:12:44",
                    "16:20",
                    false,
                )
            }]),
            ..Default::default()
        },
    ]
}

fn long_history_entry((day, index): (i32, i32)) -> HistoryEntry {
    let id = format!("history-{day}-{index}");
    if index % 2 == 0 {
        entry(
            TimelineKind::Meeting,
            &id,
            &format!("Point d'équipe {day}.{index}"),
            "28:05",
            "09:00",
            index % 4 == 0,
        )
    } else {
        entry(
            TimelineKind::Dictation,
            &id,
            "Penser à relancer le fournisseur pour la facture de mars",
            "0:32",
            "09:48",
            false,
        )
    }
}

/// `days` earlier days of six entries each, to load the history list.
fn long_history(window: &MainWindow, days: i32) {
    const ENTRIES_PER_DAY: i32 = 6;
    // The app's page size unless SOU276_HISTORY_PAGE_SIZE gives another.
    let page_size = std::env::var("SOU276_HISTORY_PAGE_SIZE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(timeline::HISTORY_PAGE_SIZE);
    // Fresh models on every call, as `timeline::build_groups` returns them.
    // `keep` is the search: which entries of a day match.
    let show = move |window: &MainWindow, keep: fn(i32) -> bool| {
        let kept = (0..days)
            .flat_map(|day| (0..ENTRIES_PER_DAY).map(move |index| (day, index)))
            .filter(|(_, index)| keep(*index))
            .collect();
        let page = timeline::page_of(kept, timeline::requested_page(window), page_size);
        let groups = page
            .items
            .chunk_by(|(day, _), (next, _)| day == next)
            .map(|entries| {
                let day = entries[0].0;
                TimelineDayGroup {
                    day: TimelineDay::Earlier,
                    weekday: day % 7,
                    day_of_month: 1 + day % 28,
                    month: (day / 28) % 12,
                    entries: model(entries.iter().map(|at| long_history_entry(*at)).collect()),
                }
            })
            .collect();
        timeline::show_page(
            window,
            timeline::HistoryPage {
                groups,
                page: page.page,
                page_count: page.page_count,
                total: page.total,
            },
        );
    };
    if let Some(page) = std::env::var("SOU276_HISTORY_PAGE")
        .ok()
        .and_then(|value| value.parse::<i32>().ok())
    {
        window.set_timeline_page(page);
    }
    show(window, |_| true);
    // The pager of the fixture: the app's does the same after its query.
    let weak = window.as_weak();
    window.on_timeline_page_changed(move |_| {
        if let Some(window) = weak.upgrade() {
            show(&window, |_| true);
        }
    });
    if !scroll_bench::enabled() {
        return;
    }
    let label = format!(
        "history {} entries page size {page_size}",
        days * ENTRIES_PER_DAY
    );
    if std::env::var("SOU276_HISTORY_REFRESH").as_deref() == Ok("1") {
        // What `refresh_timeline` does after a finished recording (the same
        // entries again), after each key of a search that keeps one entry in
        // three and is then cleared, and when the page changes.
        let search = std::env::var("SOU276_HISTORY_REFRESH_SEARCH").as_deref() == Ok("1");
        let paging = std::env::var("SOU276_HISTORY_REFRESH_PAGES").as_deref() == Ok("1");
        let name = if search {
            "searched"
        } else if paging {
            "paged"
        } else {
            "refreshed"
        };
        scroll_bench::start_growth(
            window,
            format!("{label} {name}"),
            40,
            move |window, step| {
                if paging {
                    window.set_timeline_page((step % 2) as i32);
                }
                if search && step % 2 == 0 {
                    show(window, |index| index % 3 == 0);
                } else {
                    show(window, |_| true);
                }
            },
        );
        return;
    }
    // A day is a heading, a card of rows and the gap to the next one.
    let shown_days = days.min(page_size.div_ceil(ENTRIES_PER_DAY as usize) as i32);
    let travel = shown_days as f32 * (ENTRIES_PER_DAY as f32 * 57.0 + 60.0);
    scroll_bench::start(
        window,
        label,
        scroll_bench::View::wheel(520.0, 600.0, travel),
        |_| {},
    );
}

fn release_notes() -> Vec<MarkdownBlock> {
    use MarkdownBlockKind::{Bullet, Heading, Link};
    [
        (Heading, "Nouveau"),
        (Bullet, "Vue lecture des réunions avec résumé en premier"),
        (Bullet, "Lecteur audio persistant et voies Moi / Eux"),
        (Heading, "Corrigé"),
        (Bullet, "Reprise après mise en veille"),
        (Link, "Voir toutes les notes de version"),
    ]
    .into_iter()
    .map(|(kind, text)| MarkdownBlock {
        kind,
        text: text.into(),
        ..Default::default()
    })
    .collect()
}

fn permission_rows(states: [AccessState; 4]) -> Vec<PermissionRow> {
    [
        PermissionKind::Microphone,
        PermissionKind::SystemAudio,
        PermissionKind::Accessibility,
        PermissionKind::Calendar,
    ]
    .into_iter()
    .zip(states)
    .map(|(kind, state)| PermissionRow {
        kind,
        state,
        busy: false,
    })
    .collect()
}

fn dialogs(window: &MainWindow, surface: &str) {
    use AccessState::{Denied, Granted, Unknown};
    if surface == "file" || surface.starts_with("file-") {
        audio_file(window, surface);
    }
    if surface == "permissions" {
        window.set_onboarding_permission_rows(model(permission_rows([
            Granted, Granted, Denied, Unknown,
        ])));
    }
    if surface == "whats-new" {
        window.set_whats_new_version("0.42.0".into());
        window.set_whats_new_content_blocks(model(release_notes()));
    }
    if surface.starts_with("update") {
        window.set_update_available_open(true);
        window.set_update_latest_version("0.43.0".into());
        window.set_update_release_url("https://example.invalid/release".into());
        window.set_update_release_notes_blocks(model(Vec::new()));
        match surface {
            "update-downloading" => window.set_update_phase(UpdatePhase::Downloading),
            "update-failed" => {
                window.set_update_phase(UpdatePhase::Failed);
                window.set_update_error_message(
                    "Échec du téléchargement : connexion interrompue.".into(),
                );
            }
            _ => {
                window.set_update_phase(UpdatePhase::Ready);
                window.set_update_release_notes_blocks(model(release_notes()));
                window.set_update_install_blocked(true);
                window.set_update_install_block_reason(InstallBlockReason::RecordingMeeting);
            }
        }
    }
}

fn paragraph(speaker: SpeakerRole, timestamp: &str, text: &str, tail: &str) -> TranscriptBlock {
    let mut words = transcript::build_words(text);
    if !tail.is_empty() {
        if let Some(last) = words.last_mut() {
            last.trailing_text = format!("{} ", last.trailing_text).into();
        }
        words.extend(
            transcript::build_words(tail)
                .into_iter()
                .map(|word| TranscriptWord {
                    clickable: false,
                    provisional: true,
                    ..word
                }),
        );
    }
    TranscriptBlock {
        has_speaker: true,
        speaker,
        timestamp: timestamp.into(),
        start_label: timestamp.into(),
        text: text.into(),
        words: model(words),
        recording_session_index: -1,
        ..Default::default()
    }
}

fn participant_chip(
    name: &str,
    is_organizer: bool,
    is_current_user: bool,
) -> MeetingParticipantChip {
    MeetingParticipantChip {
        name: name.into(),
        is_organizer,
        is_current_user,
    }
}

/// What the editor offers once opened: participants of earlier meetings.
fn participant_suggestions() -> slint::ModelRc<ParticipantSuggestion> {
    model(vec![
        ParticipantSuggestion {
            name: "Léa Fontaine".into(),
            email: "lea.fontaine@exemple.fr".into(),
        },
        ParticipantSuggestion {
            name: "Hugo Lambert".into(),
            email: "".into(),
        },
    ])
}

fn recording(window: &MainWindow, surface: &str) {
    if surface == "dictation" {
        let block = paragraph(
            SpeakerRole::Me,
            "",
            "Bonjour Camille, je te confirme que le comité aura bien lieu jeudi à seize heures, et je t'envoie l'ordre du jour",
            "avant la fin de la",
        );
        window.set_live_dictation_words(block.words);
        window.set_live_text("Bonjour Camille, je te confirme que le comité aura bien lieu jeudi à seize heures, et je t'envoie l'ordre du jour".into());
        window.set_live_tentative("avant la fin de la".into());
        window.set_settings_auto_paste(true);
        window.set_mic_stall_visible(true);
        window.set_mic_stall_kind(MicStall::Parked);
        window.set_mic_stall_device("MacBook Pro Microphone".into());
        window.set_live_elapsed_offset_seconds(14);
        if let Some(words) = std::env::var("SOU276_DICTATION_WORDS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
        {
            long_dictation(window, words);
        }
    } else {
        window.set_live_transcript_blocks(model(vec![
            paragraph(SpeakerRole::Them, "23:12", "Du coup côté planning, on peut viser la bêta pour mi-décembre si l'équipe valide le périmètre cette semaine.", ""),
            paragraph(SpeakerRole::Me, "23:31", "Oui, je pense que c'est réaliste. Il faut juste figer la liste des réglages avant lundi, sinon on risque de glisser sur la documentation.", ""),
            paragraph(SpeakerRole::Them, "23:49", "D'accord. Je note la décision et je prépare le point pour le comité de jeudi.", "On pourra aussi"),
        ]));
        window.set_live_participants(model(vec![
            participant_chip("Camille Roy", true, false),
            participant_chip("Damien", false, true),
        ]));
        window.set_live_participant_suggestions(participant_suggestions());
        window.set_meeting_idle_banner(MeetingIdleBanner::Silence);
        window.set_meeting_idle_minutes(4);
        window.set_live_elapsed_offset_seconds(24 * 60 + 8);
    }
    window.set_audio_level(0.5);
}

/// A dictation streamed one word at a time through the app's own word
/// publisher: each word is first shown as the engine's pending word, then
/// joins the text.
fn long_dictation(window: &MainWindow, words: usize) {
    const WORDS: [&str; 8] = [
        "Bonjour",
        "Camille,",
        "je",
        "confirme",
        "que",
        "le",
        "comité",
        "commence.",
    ];
    window.set_live_text("".into());
    window.set_live_tentative("".into());
    live_view::push_dictation_words(window);
    scroll_bench::start_growth(
        window,
        format!("dictation {words} words"),
        2 * words,
        |window, step| {
            let word = WORDS[(step / 2) % WORDS.len()];
            if step % 2 == 0 {
                window.set_live_tentative(word.into());
            } else {
                let mut text = window.get_live_text().to_string();
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(word);
                window.set_live_text(text.into());
                window.set_live_tentative("".into());
            }
            live_view::push_dictation_words(window);
        },
    );
}

fn detail(window: &MainWindow, surface: &str) {
    window.set_meeting_detail_title("Revue design : écran réunions".into());
    window.set_meeting_detail_meta(MeetingMeta {
        day: "22".into(),
        month: "11".into(),
        year: "2026".into(),
        hour: "10".into(),
        minute: "34".into(),
        duration: "41:12".into(),
        segments: 128,
        sessions: 2,
    });
    window.set_meeting_detail_model_label("Kyutai STT 1B".into());
    window.set_meeting_detail_participants(model(
        [
            ("Camille Roy", true, false),
            ("Julien Martin", false, false),
            ("Damien", false, true),
            ("Inès Bailly", false, false),
        ]
        .into_iter()
        .map(|(name, is_organizer, is_current_user)| {
            participant_chip(name, is_organizer, is_current_user)
        })
        .collect::<Vec<_>>(),
    ));
    window.set_meeting_detail_participant_suggestions(participant_suggestions());
    window.set_meeting_detail_can_resume(true);
    window.set_meeting_detail_summary_available_models(strings(&["Compte rendu détaillé"]));
    window.set_meeting_detail_summary_available_model_ids(strings(&["detailed"]));
    window.set_meeting_detail_summary_selected_model_id("detailed".into());
    if surface == "detail-empty" {
        window.set_meeting_detail_participants(model(Vec::new()));
        return;
    }

    let peaks = (0..110)
        .map(|i| 0.3 + 0.65 * ((i as f32) * 0.53).sin().abs())
        .collect::<Vec<f32>>();
    window.set_meeting_detail_has_audio(surface != "detail-no-audio");
    window.set_meeting_detail_audio_loading(false);
    window.set_meeting_detail_audio_waveform_commands(waveform(&peaks).into());
    window.set_meeting_detail_audio_waveform_bars(peaks.len() as i32);
    window.set_meeting_detail_audio_progress(0.38);
    window.set_meeting_detail_audio_position_label("15:38".into());
    window.set_meeting_detail_audio_duration_label("41:12".into());

    let mut blocks = vec![
        paragraph(
            SpeakerRole::Them,
            "23:12",
            "Du coup côté planning, on peut viser la bêta pour mi-décembre si l'équipe valide le périmètre cette semaine.",
            "",
        ),
        paragraph(
            SpeakerRole::Me,
            "23:31",
            "Oui, je pense que c'est réaliste. Il faut juste figer la liste des réglages avant lundi.",
            "",
        ),
        TranscriptBlock {
            is_session_break: true,
            ..Default::default()
        },
        paragraph(
            SpeakerRole::Them,
            "24:02",
            "D'accord. Je note la décision et je prépare le point pour le comité de jeudi.",
            "",
        ),
        paragraph(
            SpeakerRole::Me,
            "24:20",
            "Parfait, je m'occupe de la documentation en parallèle.",
            "",
        ),
        paragraph(
            SpeakerRole::Them,
            "24:41",
            "Dernier sujet : l'export des sous-titres, on le garde pour la bêta ?",
            "",
        ),
    ];
    for block in &mut blocks {
        block.recording_session_index = 0;
    }
    window.set_meeting_detail_transcript_segment_count(128);
    window.set_meeting_detail_transcript_blocks(model(blocks));
    window.set_meeting_detail_transcript_preview("Du coup côté planning, on peut viser la bêta pour mi-décembre si l'équipe valide le périmètre cette semaine. Oui, je pense que c'est réaliste. Il faut juste figer la liste des réglages avant lundi, sinon on risque de glisser sur la documentation.".into());
    window.set_meeting_detail_notes("Penser à valider la palette ambre avec l'équipe produit. Camille veut une version compacte du lecteur.".into());
    window.set_meeting_detail_notes_save_state(NotesSaveState::Saved);

    window.set_meeting_detail_summary("".into());
    window.set_meeting_detail_summary_body("".into());
    window.set_meeting_detail_summary_key_points(strings(&[]));
    match surface {
        "detail-no-summary" | "detail-no-audio" => {}
        "detail-error" => {
            window.set_meeting_detail_summary_generation_error(
                "le modèle Ollama n'a pas répondu.".into(),
            );
            window.set_meeting_detail_export_error(
                "Impossible d'exporter l'audio : fichier introuvable.".into(),
            );
            window.set_wake_resume_notice(WakeResumeNotice::Interrupted);
        }
        "detail-loading" => {
            window.set_meeting_detail_summary_is_generating(true);
            window.set_meeting_detail_summary_generation_progress("Génération en cours…".into());
        }
        "detail-no-provider" => {
            window.set_meeting_detail_summary_available_models(strings(&[]));
            window.set_meeting_detail_summary_available_model_ids(strings(&[]));
            window.set_meeting_detail_summary_selected_model_id("".into());
        }
        _ => {
            window.set_meeting_detail_summary(" ".into());
            window.set_meeting_detail_summary_model_label("Apple Intelligence".into());
            window.set_meeting_detail_summary_is_stale(true);
            window.set_meeting_detail_summary_key_points(strings(&[
                "La bêta est visée pour mi-décembre, sous réserve de figer le périmètre des réglages avant lundi.",
                "La vue lecture présente le résumé en premier ; la transcription complète reste accessible en un clic.",
                "Le lecteur audio reste visible pendant le défilement pour naviguer par horodatage.",
            ]));
            window.set_meeting_detail_summary_decisions(strings(&[
                "Figer la liste des réglages lundi",
                "Retenir l'ambre comme teinte unique",
            ]));
            window.set_meeting_detail_summary_action_items(model(
                [
                    ("Préparer le point comité", "Julien"),
                    ("Mettre à jour la documentation", "Inès"),
                ]
                .into_iter()
                .map(|(text, owner)| StructuredActionItem {
                    text: text.into(),
                    owner: owner.into(),
                })
                .collect::<Vec<_>>(),
            ));
            window.set_meeting_detail_summary_open_questions(strings(&[
                "Faut-il un mode compact ?",
                "Export audio dans la bêta ?",
            ]));
        }
    }
    if let Some(lines) = std::env::var("SOU276_COMPACT_LINES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
    {
        let compression = window.global::<CompressionUi>();
        compression.set_has_compact(true);
        compression.set_expanded(true);
        compression.set_lines(model(
            (0..lines)
                .map(|line| CompactLine {
                    text: format!(
                        "Eux [{line}] : bêta visée mi-décembre, périmètre des réglages à figer avant lundi, documentation et captures à suivre."
                    )
                    .into(),
                    seconds: line as f32 * 20.0,
                    timed: line % 3 != 0,
                    session_index: 0,
                })
                .collect(),
        ));
    }
    if surface.starts_with("detail-transcript-long") {
        long_transcript(window, surface);
        correction(window, surface);
    } else if surface == "detail-transcript" {
        window.set_meeting_detail_view(MeetingDetailView::Transcript);
    }
}

/// The paragraph editor over a finished meeting, and what the toolbar offers
/// once a correction is stored.
fn correction(window: &MainWindow, surface: &str) {
    window.set_meeting_detail_correction_undo(match surface {
        "detail-transcript-long-corrected" => CorrectionUndo::Available,
        "detail-transcript-long-undo-refused" => CorrectionUndo::Refused,
        _ => CorrectionUndo::Unavailable,
    });
    window.set_detail_edit_notice(match surface {
        "detail-transcript-long-editor-changed" => ParagraphEditNotice::MeetingChanged,
        "detail-transcript-long-editor-error" => ParagraphEditNotice::SaveFailed,
        _ => ParagraphEditNotice::None,
    });
    window.set_detail_edit_text(
        "Oui, je pense que c'est réaliste. Il faut juste figer la liste des réglages avant lundi."
            .into(),
    );
    window.set_detail_edit_open(surface.starts_with("detail-transcript-long-editor"));
}

const LONG_TRANSCRIPT_PARAGRAPHS: usize = 60;

/// Segments through the real grouper into the real list.
fn long_transcript(window: &MainWindow, surface: &str) {
    const TEXTS: [&str; 3] = [
        "D'accord, je note la décision.",
        "Du coup côté planning, on peut viser la bêta pour mi-décembre si l'équipe valide le périmètre cette semaine, sinon on décale à janvier sans toucher au reste.",
        "Oui, je pense que c'est réaliste. Il faut juste figer la liste des réglages avant lundi, sinon on risque de glisser sur la documentation et sur les captures. Camille relit le guide jeudi matin, Julien prépare les notes de version, et on garde une demi-journée pour les retours de l'équipe support avant d'ouvrir la bêta aux premiers testeurs.",
    ];
    let minutes = std::env::var("SOU276_TRANSCRIPT_MINUTES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok());
    let (segments, sessions) = match minutes {
        Some(minutes) => synthetic_meeting(minutes),
        None => {
            let segments: Vec<TranscriptionSegment> = (0..LONG_TRANSCRIPT_PARAGRAPHS)
                .map(|i| TranscriptionSegment {
                    text: format!("Point {:02}. {}", i + 1, TEXTS[(i * 7 / 3) % TEXTS.len()]),
                    start_time: i as f64 * 20.0,
                    end_time: i as f64 * 20.0 + 10.0,
                    is_final: true,
                    language: None,
                    confidence: None,
                    speaker: Some(if i % 2 == 0 {
                        Speaker::Them
                    } else {
                        Speaker::Me
                    }),
                })
                .collect();
            let half = LONG_TRANSCRIPT_PARAGRAPHS as u64 / 2;
            let sessions: Vec<MeetingRecordingSession> = [(0, half), (half, half * 2)]
                .into_iter()
                .map(|(start, end)| MeetingRecordingSession {
                    id: format!("session-{start}"),
                    started_at: chrono::Utc::now(),
                    ended_at: chrono::Utc::now(),
                    duration_seconds: 600.0,
                    start_segment_index: start,
                    end_segment_index: end,
                })
                .collect();
            (segments, sessions)
        }
    };
    let blocks: Vec<TranscriptBlock> = transcript::build_transcript_rows(&segments, &sessions)
        .into_iter()
        .map(|row| TranscriptBlock {
            can_edit: !row.block.is_session_break,
            ..row.block
        })
        .collect();
    let (block_count, word_count) = (
        blocks.len(),
        blocks
            .iter()
            .map(|block| block.words.row_count())
            .sum::<usize>(),
    );
    let state = Rc::new(RefCell::new(None));
    transcript_window::mount_transcript(window, blocks, &state);
    window.set_meeting_detail_transcript_segment_count(segments.len() as i32);
    // After mounting, which resets the page to the reading view.
    window.set_meeting_detail_view(MeetingDetailView::Transcript);
    if std::env::var("SOU276_TRANSCRIPT_LAYOUT").as_deref() == Ok("text") {
        window.set_meeting_detail_transcript_layout(TranscriptLayout::Text);
    }
    // The list estimates its height from the rows it has laid out, so a
    // position is a share of the travel it reports at that moment.
    let share = match surface {
        "detail-transcript-long-middle" => 0.5,
        "detail-transcript-long-end" => 1.0,
        _ => 0.0,
    };
    if scroll_bench::enabled() {
        let label = format!(
            "{}min {} blocks {block_count} words {word_count}",
            minutes.unwrap_or(0),
            std::env::var("SOU276_TRANSCRIPT_LAYOUT").unwrap_or_else(|_| "chat".into()),
        );
        scroll_bench::start(
            window,
            label,
            scroll_bench::View {
                travel: Box::new(|window| window.get_meeting_detail_transcript_scroll_travel()),
                position: Box::new(|window| -window.get_meeting_detail_transcript_scroll_top()),
                scroll_to: if std::env::var("SOU276_SCROLL_BENCH_WHEEL").as_deref() == Ok("1") {
                    // What a trackpad sends: a distance over the list.
                    Box::new(|window, position| {
                        let delta = position + window.get_meeting_detail_transcript_scroll_top();
                        window.window().dispatch_event(
                            slint::platform::WindowEvent::PointerScrolled {
                                position: slint::LogicalPosition::new(520.0, 600.0),
                                delta_x: 0.0,
                                delta_y: -delta,
                            },
                        );
                    })
                } else {
                    Box::new(|window, position| {
                        window.set_meeting_detail_transcript_scroll_top(-position)
                    })
                },
            },
            |_| {},
        );
        return;
    }
    // The list does not exist before the first frame, and it needs a few
    // frames at the end to replace its estimate with the last rows.
    for delay in [700, 800, 900, 1000] {
        let weak = window.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(delay), move || {
            if let Some(window) = weak.upgrade() {
                let travel = window.get_meeting_detail_transcript_scroll_travel();
                window.set_meeting_detail_transcript_scroll_top(-share * travel);
            }
        });
    }
}

/// A two-lane meeting of `minutes` in two recording sessions, at a speaking
/// rate of about 150 words a minute. Deterministic.
fn synthetic_meeting(minutes: usize) -> (Vec<TranscriptionSegment>, Vec<MeetingRecordingSession>) {
    const SENTENCES: [&str; 10] = [
        "D'accord, je note la décision.",
        "Oui, tout à fait.",
        "Du coup côté planning, on peut viser la bêta pour mi-décembre si l'équipe valide le périmètre cette semaine.",
        "Il faut juste figer la liste des réglages avant lundi, sinon on risque de glisser sur la documentation et sur les captures.",
        "Camille relit le guide jeudi matin, Julien prépare les notes de version, et on garde une demi-journée pour les retours de l'équipe support.",
        "Est-ce que quelqu'un a regardé les chiffres de la semaine dernière ?",
        "Je propose qu'on reprenne ce point après la démonstration, parce que le prototype change pas mal la discussion sur le lecteur audio et sur l'export des sous-titres.",
        "Non, pas encore, mais je peux m'en occuper cet après-midi.",
        "Très bien, alors on avance comme ça et on refait un point vendredi avec les premiers retours des testeurs.",
        "Dernier sujet, la traduction de l'interface : on garde le français et l'anglais pour la bêta, et on ajoute l'espagnol seulement si les textes sont stables d'ici la fin du mois.",
    ];
    let mut seed = 0x9e37_79b9u32;
    let mut next = |bound: u32| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) % bound
    };
    let mut segments = Vec::new();
    let mut time = 0.0f64;
    let mut speaker = Speaker::Them;
    let mut turn_left = 0;
    while time < minutes as f64 * 60.0 {
        if turn_left == 0 {
            turn_left = 1 + next(6);
            speaker = match speaker {
                Speaker::Them => Speaker::Me,
                Speaker::Me => Speaker::Them,
            };
            time += 0.4;
        }
        turn_left -= 1;
        let text = SENTENCES[next(SENTENCES.len() as u32) as usize];
        let duration = text.split_whitespace().count() as f64 / 2.6;
        segments.push(TranscriptionSegment {
            text: text.into(),
            start_time: time,
            end_time: time + duration,
            is_final: true,
            language: None,
            confidence: None,
            speaker: Some(speaker),
        });
        time += duration + if next(5) == 0 { 2.0 } else { 0.3 };
    }
    let half = segments.len() as u64 / 2;
    let sessions = [(0, half), (half, segments.len() as u64)]
        .into_iter()
        .map(|(start, end)| MeetingRecordingSession {
            id: format!("session-{start}"),
            started_at: chrono::Utc::now(),
            ended_at: chrono::Utc::now(),
            duration_seconds: minutes as f64 * 30.0,
            start_segment_index: start,
            end_segment_index: end,
        })
        .collect();
    (segments, sessions)
}

thread_local! {
    static LISTS: RefCell<Option<Rc<lists_ui::SettingsListModels>>> = const { RefCell::new(None) };
}

fn suggestion(id: i64, misspelling: &str, term: &str) -> DictionarySuggestion {
    DictionarySuggestion {
        id,
        misspelling: misspelling.into(),
        term: term.into(),
    }
}

fn dictionary_entry(
    id: i64,
    term: &str,
    pronunciation: &str,
    category: Option<&str>,
) -> DictionaryEntry {
    DictionaryEntry {
        id,
        term: term.into(),
        pronunciation: Some(pronunciation.into()),
        category: category.map(Into::into),
        created_at: String::new(),
        to_review: Vec::new(),
    }
}

fn snippet(id: i64, trigger: &str, expansion: &str) -> SnippetEntry {
    SnippetEntry {
        id,
        trigger: trigger.into(),
        expansion: expansion.into(),
        placement: SnippetPlacement::suggested_for(trigger),
        created_at: String::new(),
    }
}

fn settings(window: &MainWindow) {
    window.set_settings_app_version("0.42.0".into());
    window.set_settings_auto_update_check(true);
    window.set_settings_update_row(UpdateRowStatus::UpToDate);

    // Transcription
    model_ui::populate_options(window, &wizard::catalog(), 15, &[0, 15]);
    window.set_settings_unload_timeout_labels(strings(&["__NEVER__", "15 min"]));
    window.set_settings_unload_timeout_label("15 min".into());
    let lists = lists_ui::SettingsListModels::install(window);
    lists.populate_suggestions(&[suggestion(1, "coubernétisse", "Kubernetes")]);
    lists.populate_dictionary(&[
        dictionary_entry(1, "Kubernetes", "coubernétisse", Some("tech")),
        dictionary_entry(2, "Soufflé", "soufflet", Some("produit")),
    ]);
    // SOU276_DICTIONARY=review: two words learned automatically, one of them
    // an alias of a word typed by hand.
    if std::env::var("SOU276_DICTIONARY").as_deref() == Ok("review") {
        let learned = |entry: DictionaryEntry, alias: &str| DictionaryEntry {
            to_review: vec![UnreviewedAlias {
                alias: alias.into(),
                reminder_dismissed: false,
            }],
            ..entry
        };
        lists.populate_dictionary(&[
            learned(
                dictionary_entry(1, "Kubernetes", "coubernétisse, Kubernetis", Some("tech")),
                "Kubernetis",
            ),
            learned(dictionary_entry(3, "Ollama", "Olama", None), "Olama"),
            dictionary_entry(2, "Soufflé", "soufflet", Some("produit")),
        ]);
    }
    lists.populate_snippets(
        &[snippet(1, "mon adresse", "12 rue des Lilas, 75011 Paris")],
        None,
    );
    // The scroll callbacks only hold weak references.
    LISTS.with(|slot| *slot.borrow_mut() = Some(lists));

    // AI
    let app_settings = AppSettings {
        dictation_polish_enabled: true,
        summary_provider: SummaryProviderChoice::Auto,
        ollama_model: "qwen3:14b".into(),
        summary_templates: [
            ("detailed", "Compte rendu détaillé"),
            ("brief", "Aperçu bref"),
        ]
        .into_iter()
        .map(|(id, name)| SummaryTemplate {
            id: id.into(),
            name: name.into(),
            prompt: "Rédige un compte rendu.".into(),
        })
        .collect(),
        default_summary_template_id: "detailed".into(),
        ..Default::default()
    };
    let status = SummaryProvidersStatus {
        ollama_url: "http://localhost:11434".into(),
        ollama_available: true,
        apple_intelligence_available: false,
        apple_intelligence_is_stub: false,
        apple_intelligence_unavailable_reason: Some(
            souffle_lib::apple_intelligence::AppleIntelligenceUnavailableReason::AppleIntelligenceNotEnabled,
        ),
        recommended_ollama_model: "qwen3:14b".into(),
        models: vec![SummaryModelDescriptor {
            id: "qwen3:14b".into(),
            label: "qwen3:14b".into(),
            provider: SummaryProviderKind::Ollama,
            can_summarize: true,
        }],
    };
    window.set_settings_ollama_url("http://localhost:11434".into());
    ia_ui::populate_intelligence(window, &app_settings, &status);
    ia_ui::populate_dictation_polish(window, &app_settings);
    ia_ui::populate_summary_templates(window, &app_settings, "brief");

    // Audio
    let device = |uid: &str, name: &str, transport, is_default| AudioInputDevice {
        uid: uid.into(),
        name: name.into(),
        transport,
        is_default,
    };
    let devices = vec![
        device(
            "builtin",
            "MacBook Pro Microphone",
            TransportType::BuiltIn,
            true,
        ),
        device("airpods", "AirPods", TransportType::Bluetooth, false),
    ];
    audio_ui::populate_clamshell_picker(window, &devices, None);
    window.set_settings_sample_rate_hz(96_000);
    window.set_settings_sample_rate_high(true);
    // SOU276_MICROPHONES=mixed puts the unplugged row between two connected
    // ones, =connected leaves no unplugged row.
    let rows = std::env::var("SOU276_MICROPHONES").unwrap_or_default();
    let order = if rows == "mixed" {
        ["builtin", "usb", "airpods"]
    } else {
        ["builtin", "airpods", "usb"]
    };
    let mut priority = InputPriority {
        priorities: order.into_iter().map(str::to_owned).collect(),
        known: vec![KnownDevice {
            uid: "usb".into(),
            name: "Shure MV7".into(),
            // Not a whole number of days, as a real last-seen time never is.
            last_seen: chrono::Utc::now().timestamp() - 3 * 86_400 - 74_400,
        }],
    };
    if rows == "connected" {
        priority = microphone_list::remove_known_device(&priority, "usb");
    }
    let list = microphone_list::build_microphone_list(&devices, &priority);
    audio_ui::populate_microphones(window, &list);
    window.set_settings_is_laptop(true);
    window.set_settings_system_audio_supported(true);
    window.set_settings_capture_system_audio(true);
    window.set_settings_meeting_autostop_enabled(true);
    window.set_settings_filler_removal(true);
    window.set_settings_dictionary_correction(true);
    window.set_settings_pause_media_supported(true);
    window.set_settings_pause_media_during_dictation(true);

    // Interface
    window.set_settings_auto_paste(true);
    window.set_settings_paste_delay_ms(150);
    window.set_settings_paste_delay_min(0);
    window.set_settings_paste_delay_max(1000);
    window.set_settings_toggle_shortcut_label("⌥ Espace".into());
    window.set_settings_native_tap_warning_visible(true);
    window.set_settings_feedback_sounds_enabled(true);

    // Meetings
    window.set_settings_calendar_enabled(true);
    window.set_settings_calendar_permission(
        if window.get_settings_tab() == SettingsTab::Meetings {
            AccessState::Granted
        } else {
            AccessState::Unknown
        },
    );
    window.set_settings_calendar_reminder_minutes(5);
    window.set_settings_calendar_reminder_minutes_min(0);
    window.set_settings_calendar_reminder_minutes_max(30);
    window.set_settings_calendars(model(
        [("work", "Travail", true), ("home", "Personnel", false)]
            .into_iter()
            .map(|(id, title, show_header)| CalendarRow {
                id: id.into(),
                title: title.into(),
                source_title: "iCloud".into(),
                selected: true,
                show_header,
            })
            .collect::<Vec<_>>(),
    ));

    // System
    window.set_settings_autostart_enabled(true);
    window.set_settings_meeting_audio_retention(AudioRetention::Keep30d);
    window.set_settings_mcp_exists(true);
    window.set_settings_mcp_claude_desktop_snippet(
        "{\n  \"souffle\": { \"command\": \"souffle-mcp\" }\n}".into(),
    );
    window.set_settings_mcp_claude_code_command("claude mcp add souffle -- souffle-mcp".into());
    command_line(window);
}

/// SOU276_COMMAND=absent|installed|other-copy|gone|broken|taken|unreadable
/// |temporary|other-copy-temporary|busy|error|refused.
fn command_line(window: &MainWindow) {
    let ui = window.global::<CommandLineUi>();
    let wanted = std::env::var("SOU276_COMMAND").unwrap_or_default();
    let (state, detail) = match wanted.as_str() {
        "installed" => (CommandLinkState::Installed, ""),
        "other-copy" | "other-copy-temporary" => (
            CommandLinkState::OtherCopy,
            "/Applications/Soufflé Nightly.app",
        ),
        "gone" => (
            CommandLinkState::Gone,
            "/Applications/Soufflé Nightly 0.22.0.app",
        ),
        "broken" => (CommandLinkState::Broken, "/opt/tools/souffle"),
        "taken" => (CommandLinkState::Taken, ""),
        "unreadable" => (
            CommandLinkState::Unreadable,
            "Permission denied (os error 13)",
        ),
        _ => (CommandLinkState::Absent, ""),
    };
    ui.set_state(state);
    ui.set_detail(detail.into());
    ui.set_temporary(wanted.ends_with("temporary"));
    ui.set_busy(wanted == "busy");
    if wanted == "error" {
        let failed = souffle_slint::failures::UserAction::ChangeCommand;
        ui.set_error(failed.failed("ln: /usr/local/bin/souffle: Read-only file system"));
    }
    if wanted == "refused" {
        let messages = &souffle_lib::i18n::current().strings().messages;
        ui.set_error(messages.command_change_folder.into());
    }
}

const LONG_SUGGESTION_ROWS: i64 = 12;
// The greatest heights of the three lists in `dictionary_section.slint` and
// `snippets_section.slint`.
const DICTIONARY_VIEWPORT_HEIGHT_PX: f32 = 357.0;
const SUGGESTION_VIEWPORT_HEIGHT_PX: f32 = 240.0;
const SNIPPETS_VIEWPORT_HEIGHT_PX: f32 = 406.0;

/// Entries in the long dictionary and snippet lists.
fn long_list_rows() -> i64 {
    std::env::var("SOU276_LIST_ROWS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(30)
}

/// States without an artboard, selected by surface suffix.
fn settings_state(window: &MainWindow, surface: &str) {
    match surface {
        "settings-transcription-long" => long_lists(window, ListPosition::Top),
        "settings-transcription-long-middle" => long_lists(window, ListPosition::Middle),
        "settings-transcription-long-end" => long_lists(window, ListPosition::End),
        "settings-transcription-long-errors" => long_lists(window, ListPosition::Errors),
        "settings-meetings-denied" => {
            window.set_settings_calendar_permission(AccessState::Denied);
        }
        "settings-ai-ollama" => {
            let settings = AppSettings {
                summary_provider: SummaryProviderChoice::Ollama,
                ..Default::default()
            };
            let status = SummaryProvidersStatus {
                ollama_url: "http://localhost:11434".into(),
                ollama_available: true,
                apple_intelligence_available: false,
                apple_intelligence_is_stub: false,
                apple_intelligence_unavailable_reason: None,
                recommended_ollama_model: "qwen3:14b".into(),
                models: Vec::new(),
            };
            ia_ui::populate_intelligence(window, &settings, &status);
        }
        _ => {}
    }
}

#[derive(Clone, Copy, PartialEq)]
enum ListPosition {
    Top,
    Middle,
    End,
    /// Top of the lists with the taller error and editing rows.
    Errors,
}

/// Long lists through the real windowing of `lists_ui.rs`: only the full
/// entry lists and the scroll offsets are set here.
fn long_lists(window: &MainWindow, position: ListPosition) {
    let Some(lists) = LISTS.with(|slot| slot.borrow().clone()) else {
        return;
    };
    if position == ListPosition::Errors {
        window.set_settings_dictionary_delete_error_id(2);
        window.set_settings_dictionary_delete_error("Suppression impossible.".into());
        window.set_settings_snippet_delete_error_id(3);
        window.set_settings_snippet_delete_error("Suppression impossible.".into());
        // A trigger too common to be safe, in the form and in the edited row.
        window.set_settings_new_snippet_trigger_draft("merci".into());
        window.set_settings_edit_snippet_trigger_draft("merci à vous".into());
        window.set_settings_edit_snippet_expansion_draft("Merci {clipboard}, le {date}.".into());
        window
            .global::<SnippetTriggers>()
            .set_edited_placement(SnippetPlacement::Anywhere.into());
    }
    lists.populate_suggestions(
        &(1..=LONG_SUGGESTION_ROWS)
            .map(|i| suggestion(i, &format!("faute {i:02}"), &format!("Correction {i:02}")))
            .collect::<Vec<_>>(),
    );
    lists.populate_dictionary(
        &(1..=long_list_rows())
            .map(|i| {
                dictionary_entry(
                    i,
                    &format!("Terme {i:02}"),
                    &format!("prononciation {i:02}"),
                    (i % 2 == 1).then_some("tech"),
                )
            })
            .collect::<Vec<_>>(),
    );
    lists.populate_snippets(
        &(1..=long_list_rows())
            .map(|i| {
                snippet(
                    i,
                    &format!("extrait {i:02}"),
                    &format!("Texte inséré par l'extrait numéro {i:02}"),
                )
            })
            .collect::<Vec<_>>(),
        (position == ListPosition::Errors).then_some(2),
    );
    if scroll_bench::enabled() {
        let snippets = std::env::var("SOU276_BENCH_LIST").as_deref() == Ok("snippets");
        let view: scroll_bench::View<MainWindow> = if snippets {
            scroll_bench::View {
                travel: Box::new(|window| {
                    window.get_settings_snippets_content_height() - SNIPPETS_VIEWPORT_HEIGHT_PX
                }),
                position: Box::new(|window| -window.get_settings_snippets_scroll_top()),
                scroll_to: Box::new(|window, position| {
                    window.set_settings_snippets_scroll_top(-position)
                }),
            }
        } else {
            scroll_bench::View {
                travel: Box::new(|window| {
                    window.get_settings_dictionary_content_height() - DICTIONARY_VIEWPORT_HEIGHT_PX
                }),
                position: Box::new(|window| -window.get_settings_dictionary_scroll_top()),
                scroll_to: Box::new(|window, position| {
                    window.set_settings_dictionary_scroll_top(-position)
                }),
            }
        };
        let label = format!(
            "{} {} rows",
            if snippets { "snippets" } else { "dictionary" },
            long_list_rows()
        );
        scroll_bench::start(window, label, view, |_| {});
        return;
    }
    let share = match position {
        ListPosition::Middle => 0.5,
        ListPosition::End => 1.0,
        ListPosition::Top | ListPosition::Errors => return,
    };
    // The distance each list can scroll, from the projection's own height.
    let offset = |content: f32, viewport: f32| -(content - viewport).max(0.0) * share;
    window.set_settings_dictionary_suggestion_scroll_top(offset(
        window.get_settings_dictionary_suggestion_content_height(),
        SUGGESTION_VIEWPORT_HEIGHT_PX,
    ));
    window.set_settings_dictionary_scroll_top(offset(
        window.get_settings_dictionary_content_height(),
        DICTIONARY_VIEWPORT_HEIGHT_PX,
    ));
    window.set_settings_snippets_scroll_top(offset(
        window.get_settings_snippets_content_height(),
        SNIPPETS_VIEWPORT_HEIGHT_PX,
    ));
}
