//! What a failure of the interface leaves behind: a log line without private
//! text, and the message shown when the user asked for the action.

use std::cell::RefCell;
use std::fmt::Display;

use slint::SharedString;
use souffle_lib::i18n::{self, MessageStrings};

const REMOVED: &str = "[removed]";

/// An error as the log may hold it. Errors repeat their input: parsers and
/// SQLite quote the stored text, a crashed task the text it was reading (on
/// several lines), file errors the path.
pub fn log_safe(error: impl Display) -> String {
    let error = error.to_string();
    let mut rest = error.lines().next().unwrap_or_default();
    let mut safe = String::with_capacity(rest.len());
    while let Some(c) = rest.chars().next() {
        rest = if matches!(c, '"' | '`') {
            safe.push_str(REMOVED);
            after_quotation(rest, c)
        } else if c == '/' && opens_path(&safe, rest) {
            safe.push_str(REMOVED);
            after_path(rest)
        } else {
            safe.push(c);
            &rest[c.len_utf8()..]
        };
    }
    safe
}

/// Up to the last `quote`, as the quoted text may hold some itself. Nothing
/// is kept of a quotation left open.
fn after_quotation(text: &str, quote: char) -> &str {
    match text.rfind(quote) {
        Some(end) if end > 0 => &text[end + quote.len_utf8()..],
        Some(_) | None => "",
    }
}

/// A path may hold spaces, so nothing tells where it ends but the error code
/// of the system.
fn after_path(text: &str) -> &str {
    text.rfind("(os error ").map_or("", |code| &text[code..])
}

/// Whether the `/` starting `rest` opens a path, not a URL or a separator.
fn opens_path(before: &str, rest: &str) -> bool {
    !before.ends_with(char::is_alphanumeric)
        && !before.ends_with(":/")
        && rest[1..].starts_with(|c: char| !c.is_whitespace() && c != '/')
}

/// A failure met again on every timer tick or binding evaluation, logged when
/// it starts and when its cause changes.
#[derive(Default)]
pub struct RepeatedFailure(RefCell<Option<String>>);

impl RepeatedFailure {
    /// The error to log, if `result` brings a new one.
    pub fn news<T, E: Display>(&self, result: &Result<T, E>) -> Option<String> {
        let current = result.as_ref().err().map(log_safe);
        let previous = self.0.replace(current.clone());
        current.filter(|error| previous.as_ref() != Some(error))
    }
}

/// An action the user asked for, whose failure must be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserAction {
    Copy,
    CopyDictation,
    OpenMeeting,
    RenameMeeting,
    DeleteHistoryItem,
    SaveNotes,
    EditParticipants,
    SaveDictionaryEntry,
    PlayRecording,
    ResetSampleRate,
    OpenDataFolder,
    OpenWebPage,
    ChangeCommand,
}

impl UserAction {
    fn message(self, messages: &MessageStrings) -> &'static str {
        match self {
            Self::Copy => messages.copy_failed,
            Self::CopyDictation => messages.dictation_copy_failed,
            Self::OpenMeeting => messages.meeting_open_failed,
            Self::RenameMeeting => messages.meeting_rename_failed,
            Self::DeleteHistoryItem => messages.history_delete_failed,
            Self::SaveNotes => messages.notes_save_failed,
            Self::EditParticipants => messages.participants_save_failed,
            Self::SaveDictionaryEntry => messages.dictionary_save_failed,
            Self::PlayRecording => messages.recording_play_failed,
            Self::ResetSampleRate => messages.sample_rate_reset_failed,
            Self::OpenDataFolder => messages.folder_open_failed,
            Self::OpenWebPage => messages.page_open_failed,
            Self::ChangeCommand => messages.command_change_failed,
        }
    }

    /// Logs the failure and gives the message to show.
    pub fn failed(self, error: impl Display) -> SharedString {
        tracing::error!("{self:?} failed: {}", log_safe(&error));
        let message = self.message(&i18n::current().strings().messages);
        i18n::fill(message, &[("error", &error)]).into()
    }

    /// The message to show after the action: empty when it worked, which
    /// clears the one of an earlier failure.
    pub fn outcome(self, result: Result<(), String>) -> SharedString {
        result.map_or_else(|error| self.failed(error), |()| SharedString::default())
    }
}
