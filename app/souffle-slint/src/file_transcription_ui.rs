//! The transcription of an audio file chosen from Home: the file comes from the
//! open panel or a drop on the dialog, its progress and its end go to
//! `FileTranscriptionUi`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use slint::winit_030::winit::event::WindowEvent;
use slint::{ComponentHandle, Model};
use souffle_lib::app_events::DictationFailure;
use souffle_lib::commands::{
    FILE_TRANSCRIPTION_RUNNING, FileTranscriptionEvent, FileTranscriptionFailure,
    cancel_file_transcription, start_file_transcription,
};
use souffle_slint::failures::log_safe;

use crate::{
    AppHandle, FileTranscriptionPhase, FileTranscriptionProblem, FileTranscriptionUi, MainWindow,
    TimelineFilter,
};

pub fn wire(window: &MainWindow, handle: &AppHandle) {
    let ui = window.global::<FileTranscriptionUi>();

    let weak = window.as_weak();
    let browse_handle = Arc::clone(handle);
    ui.on_browse_requested(move || {
        let weak = weak.clone();
        let handle = Arc::clone(&browse_handle);
        // The panel runs its own event loop: not from inside a Slint callback.
        let opened = slint::invoke_from_event_loop(move || {
            let chosen = souffle_lib::native::dialog::pick_audio_file();
            let Some(window) = weak.upgrade() else {
                return;
            };
            match chosen {
                Ok(Some(path)) => begin(&window, &handle, path),
                Ok(None) => {}
                Err(error) => {
                    tracing::error!("Audio file panel failed: {}", log_safe(error));
                    show_problem(&window, FileTranscriptionProblem::Failed);
                }
            }
        });
        if let Err(error) = opened {
            tracing::warn!("Audio file panel not opened: {error}");
        }
    });

    let weak = window.as_weak();
    let cancel_handle = Arc::clone(handle);
    ui.on_cancel_requested(move || {
        let accepted = cancel_file_transcription(&cancel_handle);
        if let Some(window) = weak.upgrade() {
            window
                .global::<FileTranscriptionUi>()
                .set_cancelling(accepted);
        }
    });

    let weak = window.as_weak();
    let handle = Arc::clone(handle);
    ui.on_text_requested(move || {
        if let Some(window) = weak.upgrade() {
            show_text(&window, &handle);
        }
    });
}

fn begin(window: &MainWindow, handle: &AppHandle, path: PathBuf) {
    if !is_idle(window) {
        return;
    }
    show_file(window, &path);
    let weak = window.as_weak();
    let events_handle = Arc::clone(handle);
    let started = start_file_transcription(handle, path, move |event| {
        let handle = Arc::clone(&events_handle);
        let shown = weak.upgrade_in_event_loop(move |window| {
            show_event(&window, &handle, event);
        });
        if let Err(error) = shown {
            tracing::warn!("File transcription event not shown: {}", log_safe(error));
        }
    });
    if let Err(failure) = started {
        show_event(window, handle, FileTranscriptionEvent::Ended(Err(failure)));
    }
}

fn show_file(window: &MainWindow, path: &Path) {
    let ui = window.global::<FileTranscriptionUi>();
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    ui.set_file_name(name.as_ref().into());
    ui.set_finished_id("".into());
    ui.set_ready(false);
    ui.set_problem(FileTranscriptionProblem::None);
    ui.set_progress(0.0);
    ui.set_cancelling(false);
    ui.set_phase(FileTranscriptionPhase::Starting);
}

fn is_idle(window: &MainWindow) -> bool {
    window.global::<FileTranscriptionUi>().get_phase() == FileTranscriptionPhase::Idle
}

pub fn show_event(window: &MainWindow, handle: &AppHandle, event: FileTranscriptionEvent) {
    let ui = window.global::<FileTranscriptionUi>();
    match event {
        FileTranscriptionEvent::Preparing => ui.set_phase(FileTranscriptionPhase::Preparing),
        FileTranscriptionEvent::Running => {
            ui.set_phase(FileTranscriptionPhase::Running);
            // The end of the load changes no state that would ask for it.
            crate::refresh_model_runtime(window.as_weak(), Arc::clone(handle));
        }
        FileTranscriptionEvent::Progress(progress) => ui.set_progress(progress),
        FileTranscriptionEvent::Ended(outcome) => {
            ui.set_phase(FileTranscriptionPhase::Idle);
            ui.set_cancelling(false);
            withdraw_refusals(window);
            match outcome {
                Ok(id) => {
                    ui.set_dialog_open(false);
                    ui.set_finished_id(id.into());
                    crate::refresh_timeline(window, handle);
                }
                Err(failure) => show_problem(window, problem(failure)),
            }
        }
    }
}

/// Unfolds the text of the finished file once the history shows it. Until then
/// the card says it is ready: what the user chose to see stays as it is.
pub fn history_shown(window: &MainWindow) {
    let ui = window.global::<FileTranscriptionUi>();
    let id = ui.get_finished_id();
    if id.is_empty() {
        return;
    }
    let shown = window
        .get_timeline_groups()
        .iter()
        .any(|day| day.entries.iter().any(|entry| entry.id == id));
    ui.set_ready(!shown);
    if shown {
        ui.set_finished_id("".into());
        window.set_expanded_dictation_id(id);
    }
}

/// Clears what hides the text of the finished file.
fn show_text(window: &MainWindow, handle: &AppHandle) {
    let ui = window.global::<FileTranscriptionUi>();
    window.set_search_query("".into());
    window.set_date_filter(Default::default());
    window.set_kind_filter(TimelineFilter::All);
    // Newer entries may have pushed it to a later page.
    for page in 0.. {
        window.set_timeline_page(page);
        crate::refresh_timeline(window, handle);
        if !ui.get_ready() || page + 1 >= window.get_timeline_page_count() {
            break;
        }
    }
    ui.set_finished_id("".into());
    ui.set_ready(false);
}

/// What a shortcut was told during the file is no longer true.
fn withdraw_refusals(window: &MainWindow) {
    if window.get_transcription_status_message() == FILE_TRANSCRIPTION_RUNNING {
        window.set_transcription_status_message("".into());
    }
    if window.get_meeting_status_message() == FILE_TRANSCRIPTION_RUNNING {
        window.set_meeting_status_message("".into());
    }
}

fn show_problem(window: &MainWindow, problem: FileTranscriptionProblem) {
    window.global::<FileTranscriptionUi>().set_problem(problem);
}

fn problem(failure: FileTranscriptionFailure) -> FileTranscriptionProblem {
    match failure {
        FileTranscriptionFailure::Cancelled => FileTranscriptionProblem::None,
        FileTranscriptionFailure::Unreadable => FileTranscriptionProblem::Unreadable,
        FileTranscriptionFailure::Empty => FileTranscriptionProblem::Empty,
        FileTranscriptionFailure::NoSpeech => FileTranscriptionProblem::NoSpeech,
        FileTranscriptionFailure::ModelMissing => FileTranscriptionProblem::ModelMissing,
        FileTranscriptionFailure::ModelFailed => FileTranscriptionProblem::ModelFailed,
        FileTranscriptionFailure::NoDetector => FileTranscriptionProblem::NoDetector,
        FileTranscriptionFailure::Busy => FileTranscriptionProblem::Busy,
        FileTranscriptionFailure::Failed => FileTranscriptionProblem::Failed,
        FileTranscriptionFailure::NotSaved => FileTranscriptionProblem::NotSaved,
    }
}

/// macOS sends one event per file: only the first of a drop is taken, the
/// others find it being transcribed.
pub fn window_event(window: &MainWindow, handle: &AppHandle, event: &WindowEvent) {
    if let WindowEvent::DroppedFile(path) = event {
        show_drag(window, false);
        if takes_drop(window) {
            begin(window, handle, path.clone());
        }
    } else if matches!(event, WindowEvent::HoveredFile(_)) {
        show_drag(window, true);
    } else if matches!(event, WindowEvent::HoveredFileCancelled) {
        show_drag(window, false);
    }
}

fn show_drag(window: &MainWindow, over: bool) {
    window
        .global::<FileTranscriptionUi>()
        .set_drag_hovered(over && takes_drop(window));
}

fn takes_drop(window: &MainWindow) -> bool {
    let ui = window.global::<FileTranscriptionUi>();
    ui.get_dialog_open() && is_idle(window)
}

/// Whether an audio file keeps a dictation from starting. Home says so, and
/// `say` tells the pill: a shortcut is pressed from another app.
pub fn refuses_dictation(
    window: &MainWindow,
    handle: &AppHandle,
    say: impl FnOnce(DictationFailure),
) -> bool {
    let refused = is_transcribing(handle);
    if refused {
        window.set_transcription_status_message(FILE_TRANSCRIPTION_RUNNING.into());
        say(DictationFailure::FileTranscribing);
    }
    refused
}

/// Same for a meeting, which Home answers alone.
pub fn refuses_meeting(window: &MainWindow, handle: &AppHandle) -> bool {
    let refused = is_transcribing(handle);
    if refused {
        window.set_meeting_status_message(FILE_TRANSCRIPTION_RUNNING.into());
    }
    refused
}

pub fn is_transcribing(handle: &AppHandle) -> bool {
    handle
        .current_machine_state()
        .is_ok_and(|machine| machine.is_transcribing_file())
}
