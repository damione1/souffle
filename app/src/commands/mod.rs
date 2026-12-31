mod audio;
mod calendar;
mod compression;
mod data;
mod diagnostics;
mod dictation;
mod dictionary;
mod file_transcription;
mod focus;
mod mcp;
mod meetings;
mod model;
mod participants;
mod permissions;
mod pill;
mod settings;
mod settings_guard;
mod snippets;
pub(crate) mod transcription;
#[cfg(any(test, feature = "test-support"))]
pub use transcription::meeting_callback_for_test;
pub mod updater;
#[cfg(test)]
mod write_guard_net;

pub use audio::*;
pub use calendar::*;
pub use compression::*;
pub use data::*;
pub use diagnostics::*;
pub use dictation::*;
pub use dictionary::*;
pub use file_transcription::*;
pub use focus::*;
pub use mcp::*;
pub use meetings::*;
pub use model::*;
pub use participants::*;
pub use permissions::*;
pub use pill::*;
pub use settings::*;
pub use settings_guard::{SettingsCaptureError, settings_capture_busy};
pub use snippets::*;
pub use transcription::{
    DictationDrain, announce_dictation_start, clear_sleep_paused_meeting, copy_text,
    dictation_captures_while_loading, dictation_start_finished, finalize_recording_before_quit,
    flush_live_meeting_segments, halt_starting_capture, handle_system_did_wake,
    handle_system_will_sleep, notify_paste_failed, paste_text, peek_sleep_paused_meeting,
    quit_needs_confirmation, resume_meeting_recording, start_meeting_recording,
    start_transcription, start_transcription_loading_model, starting_capture_stop_requested,
    stop_meeting_recording, stop_transcription,
};
pub use updater::*;
