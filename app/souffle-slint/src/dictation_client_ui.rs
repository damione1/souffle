//! Dictations another program asks for over the local socket (SOU-433).
//!
//! They start and end through the handlers of any other dictation, and only
//! their text goes elsewhere: see `Recipient`. A program acts on the
//! dictations programs started, never on the user's own nor on a meeting.

use std::rc::Rc;

use slint::ComponentHandle;
use souffle_lib::app_events::DictationFailure;
use souffle_lib::commands::{SettingsSaveLane, SettingsSaveOutcome};
use souffle_lib::dictation_client::{ClientDictation, ClientRequest, ErrorCode, Permit};

use crate::settings_io::SettingsIoCoordinator;
use crate::{AppHandle, MainWindow, RecordingMode, file_transcription_ui};

/// `NativeAction::DictationClient`.
pub fn requested(window: &MainWindow, handle: &AppHandle, request: ClientRequest) {
    match request {
        ClientRequest::Start(_, program) => start(window, handle, program),
        ClientRequest::Stop(permit, reply) => {
            reply.answer(|| end(window, handle, &permit, |_| stop(window, handle)))
        }
        ClientRequest::Cancel(permit, reply) => reply.answer(|| {
            end(window, handle, &permit, |program| {
                cancel(window, handle, program);
            })
        }),
        // Needs no permit: it only closes the microphone.
        ClientRequest::Left(program) => {
            if handle.dictation_owner.is_current(program) {
                stop(window, handle);
            }
        }
    }
}

fn start(window: &MainWindow, handle: &AppHandle, program: ClientDictation) {
    // It left, or the user switched the setting off, before the app got here.
    if program.is_over() {
        return;
    }
    // The Mac went to sleep before the app got here: the capture thread would
    // open no microphone.
    if let Some(reason) = program.lost() {
        program.refuse(reason);
        return;
    }
    let recording = window.get_recording_mode() != RecordingMode::Idle
        || handle
            .current_machine_state()
            .is_ok_and(|machine| machine.is_recording());
    if recording {
        program.refuse(ErrorCode::Busy);
        return;
    }
    // Before the handler, which would tell the user, who asked for nothing.
    if file_transcription_ui::is_transcribing(handle) {
        program.fail(DictationFailure::FileTranscribing);
        return;
    }
    if let Err(program) = handle
        .dictation_owner
        .start_for(program, || window.invoke_dictate_requested())
    {
        program.refuse(ErrorCode::Busy);
    }
}

fn end(
    window: &MainWindow,
    handle: &AppHandle,
    permit: &Permit,
    end: impl FnOnce(&ClientDictation),
) -> Result<bool, ErrorCode> {
    if !permit.is_valid() {
        return Err(ErrorCode::NotAllowed);
    }
    let program = in_progress(window, handle);
    if let Some(program) = &program {
        end(program);
    }
    Ok(program.is_some())
}

/// The program of the dictation in progress, unless it is the user's own.
fn in_progress(window: &MainWindow, handle: &AppHandle) -> Option<ClientDictation> {
    handle
        .dictation_owner
        .current()
        .filter(|_| window.get_recording_mode() == RecordingMode::Dictation)
}

/// A second stop would call off the dictation the user already asked for next.
fn stop(window: &MainWindow, handle: &AppHandle) {
    if !handle.next_dictation.is_previous_ending() {
        window.invoke_stop_requested();
    }
}

/// Likewise when the dictation still has to start before it can stop: that stop
/// then discards it.
fn cancel(window: &MainWindow, handle: &AppHandle, program: &ClientDictation) {
    program.call_off();
    if !handle.next_dictation.is_previous_ending() {
        window.invoke_cancel_dictation_requested();
    }
}

/// No program may dictate from here on.
fn withdraw(window: &MainWindow, handle: &AppHandle) {
    handle.dictation_clients.withdraw();
    if in_progress(window, handle).is_some() {
        stop(window, handle);
    }
}

/// What the switch shows after a save is what was read back.
fn reads_back_on(outcome: &SettingsSaveOutcome) -> bool {
    match outcome {
        SettingsSaveOutcome::Observed { settings, .. } => settings.external_dictation_enabled,
        SettingsSaveOutcome::Unavailable { .. } => false,
    }
}

/// The switch in Settings. Off counts at once, and stays off until the app quits
/// even if it cannot be saved. On counts once it is saved and read back.
/// Otherwise the switch returns to off, and programs are refused.
pub fn wire_switch(window: &MainWindow, handle: &AppHandle, io: &Rc<SettingsIoCoordinator>) {
    let (weak, handle, io) = (window.as_weak(), handle.clone(), Rc::clone(io));
    window.on_settings_external_dictation_enabled_changed(move |enabled| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let consent = enabled.then(|| handle.dictation_clients.consent());
        if !enabled {
            withdraw(&window, &handle);
        }
        window.set_settings_external_dictation_enabled(enabled);
        window.set_settings_external_dictation_withdrawn(!enabled);
        let (weak, handle) = (weak.clone(), handle.clone());
        io.submit(
            SettingsSaveLane::General,
            move |settings| settings.external_dictation_enabled = enabled,
            move |_, outcome| {
                crate::log_settings_save_outcome("settings", outcome);
                let Some(window) = weak.upgrade() else {
                    return;
                };
                if let Some(consent) = consent {
                    if reads_back_on(outcome) {
                        consent.saved();
                    } else if consent.stands() {
                        withdraw(&window, &handle);
                    }
                }
                window.set_settings_external_dictation_withdrawn(
                    handle.dictation_clients.is_withdrawn(),
                );
            },
        );
    });
}
