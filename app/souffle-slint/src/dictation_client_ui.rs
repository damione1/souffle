//! Dictations another program asks for over the local socket (SOU-433).
//!
//! They start and end through the handlers of any other dictation, and only
//! their text goes elsewhere: see `Recipient`. A program acts on the
//! dictations programs started, never on the user's own nor on a meeting.

use souffle_lib::dictation_client::{ClientDictation, ClientRequest, ErrorCode};

use crate::{AppHandle, MainWindow, RecordingMode};

/// `NativeAction::DictationClient`.
pub fn requested(window: &MainWindow, handle: &AppHandle, request: ClientRequest) {
    match request {
        ClientRequest::Start(_, program) => start(window, handle, program),
        ClientRequest::Stop(_, reply) => {
            let active = is_recording_for_a_program(window, handle);
            if active {
                stop(window, handle);
            }
            reply.send(active);
        }
        ClientRequest::Cancel(_, reply) => {
            let active = is_recording_for_a_program(window, handle);
            if active {
                window.invoke_cancel_dictation_requested();
            }
            reply.send(active);
        }
        ClientRequest::Left(program) => {
            if handle.dictation_owner.is_current(program) {
                stop(window, handle);
            }
        }
    }
}

fn start(window: &MainWindow, handle: &AppHandle, program: ClientDictation) {
    // Its departure may have come first, with nothing to stop yet.
    if program.has_left() {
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
    if let Err(program) = handle
        .dictation_owner
        .start_for(program, || window.invoke_dictate_requested())
    {
        program.refuse(ErrorCode::Busy);
    }
}

fn is_recording_for_a_program(window: &MainWindow, handle: &AppHandle) -> bool {
    window.get_recording_mode() == RecordingMode::Dictation
        && handle.dictation_owner.current().is_some()
}

/// A second stop would call off the dictation the user already asked for next.
fn stop(window: &MainWindow, handle: &AppHandle) {
    if !handle.next_dictation.is_previous_ending() {
        window.invoke_stop_requested();
    }
}
