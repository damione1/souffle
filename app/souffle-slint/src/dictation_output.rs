//! Where the text of a finished dictation goes (SOU-432). Every way to stop a
//! dictation meets in `on_stop_requested`, which settles the [`Recipient`];
//! [`destination`] then says what to do with the text of the app in front,
//! whichever way was used.

use souffle_lib::app_events::DictationFailure;
use souffle_lib::dictation_client::{AppName, ClientDictation, ErrorCode};
use souffle_lib::frontmost::{FrontmostApp, FrontmostProcess};
use souffle_lib::settings::{AppSettings, DictionaryLearningMode};

use crate::AppHandle;
use crate::edit_learning::{self, PastedDictation};
use crate::failures::log_safe;
use crate::paste_line::PasteTurn;

/// Who gets the text of one dictation. Settled once, when its end is asked for:
/// a program that leaves stays the recipient, and nothing is ever pasted in its
/// place.
pub(crate) enum Recipient {
    FrontApp(Option<PasteTurn>),
    /// Dropped without an answer, it is told that the dictation failed.
    Program(ClientDictation),
}

impl Recipient {
    /// The app whose style the text is rewritten in: the one its program named,
    /// else the one in front.
    pub(crate) fn style_app<'a>(&'a self, in_front: &'a FrontmostApp) -> Option<&'a str> {
        let named = match self {
            Self::FrontApp(_) => None,
            Self::Program(program) => program.app(),
        };
        named.map(AppName::as_str).or(in_front.name.as_deref())
    }

    /// Returns once this dictation may go out.
    pub(crate) async fn wait_for_turn(&mut self) {
        match self {
            Self::FrontApp(Some(turn)) => turn.wait().await,
            Self::FrontApp(None) | Self::Program(_) => {}
        }
    }

    /// Neither the next dictation nor the program has a text to wait for.
    pub(crate) fn nothing_heard(&mut self) {
        match self {
            Self::FrontApp(turn) => drop(turn.take()),
            Self::Program(program) => program.refuse(ErrorCode::NothingHeard),
        }
    }

    pub(crate) fn interrupted(&self) {
        match self {
            Self::FrontApp(_) => {}
            Self::Program(program) => program.refuse(ErrorCode::Interrupted),
        }
    }

    pub(crate) fn failed(&self, failure: DictationFailure) {
        match self {
            Self::FrontApp(_) => {}
            Self::Program(program) => program.fail(failure),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Destination {
    Clipboard,
    /// Paste, and leave the learning from an earlier paste alone.
    Paste,
    /// Paste, and end the learning from an earlier paste.
    PasteAndStopLearning,
    /// Paste, then learn from what the user corrects there.
    PasteAndLearn,
}

pub(crate) fn destination(
    auto_paste: bool,
    in_front: FrontmostProcess,
    holds_clipboard: bool,
) -> Destination {
    if !auto_paste {
        return Destination::Clipboard;
    }
    // Words of the clipboard must not reach the dictionary, which the rewrite
    // reads.
    if holds_clipboard {
        return Destination::Paste;
    }
    match in_front {
        // Our own fields take a paste, but we never read our own interface.
        FrontmostProcess::Own | FrontmostProcess::Unknown => Destination::PasteAndStopLearning,
        FrontmostProcess::Other(_) => Destination::PasteAndLearn,
    }
}

/// What the end of a dictation does outside Soufflé's own data.
pub(crate) trait DictationOutput: Send + Sync {
    /// Called on the main thread.
    fn frontmost(&self) -> FrontmostApp;
    fn paste(&self, text: String, settings: &AppSettings) -> Result<(), String>;
    fn copy(&self, text: String) -> Result<(), String>;
    fn notify_paste_failed(&self, handle: AppHandle, error: String);
    fn learn(&self, handle: AppHandle, mode: DictionaryLearningMode, dictation: PastedDictation);
    fn stop_learning(&self);
}

pub(crate) struct SystemOutput;

impl DictationOutput for SystemOutput {
    fn frontmost(&self) -> FrontmostApp {
        souffle_lib::frontmost::current()
    }

    fn paste(&self, text: String, settings: &AppSettings) -> Result<(), String> {
        souffle_lib::commands::paste_text(text, settings.paste_delay_ms, settings.paste_method)
    }

    fn copy(&self, text: String) -> Result<(), String> {
        souffle_lib::commands::copy_text(text)
    }

    fn notify_paste_failed(&self, handle: AppHandle, error: String) {
        if let Err(e) = souffle_lib::commands::notify_paste_failed(handle, error, true) {
            tracing::warn!("Paste failure notification failed: {}", log_safe(e));
        }
    }

    fn learn(&self, handle: AppHandle, mode: DictionaryLearningMode, dictation: PastedDictation) {
        edit_learning::schedule(handle, mode, dictation);
    }

    fn stop_learning(&self) {
        edit_learning::cancel_pending();
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum Sent {
        Pasted(String),
        Copied(String),
        PasteFailureNotified(String),
        Learning {
            pasted: String,
            target_app: Option<String>,
        },
        LearningStopped,
    }

    /// Records what would have left for the app in front.
    pub(crate) struct FakeOutput {
        frontmost: FrontmostApp,
        sent: Mutex<Vec<Sent>>,
        paste_error: Mutex<Option<String>>,
    }

    impl FakeOutput {
        pub(crate) fn with(process: FrontmostProcess, name: &str) -> Arc<Self> {
            Arc::new(Self {
                frontmost: FrontmostApp {
                    process,
                    name: Some(name.into()),
                },
                sent: Mutex::default(),
                paste_error: Mutex::default(),
            })
        }

        pub(crate) fn fail_pastes(&self, error: &str) {
            *self.paste_error.lock().unwrap() = Some(error.into());
        }

        pub(crate) fn another_app() -> Arc<Self> {
            Self::with(FrontmostProcess::Other(1), "Notes")
        }

        pub(crate) fn sent(&self) -> Vec<Sent> {
            self.sent.lock().unwrap().clone()
        }

        fn record(&self, sent: Sent) {
            self.sent.lock().unwrap().push(sent);
        }
    }

    impl DictationOutput for FakeOutput {
        fn frontmost(&self) -> FrontmostApp {
            self.frontmost.clone()
        }

        fn paste(&self, text: String, _: &AppSettings) -> Result<(), String> {
            self.record(Sent::Pasted(text));
            self.paste_error.lock().unwrap().clone().map_or(Ok(()), Err)
        }

        fn copy(&self, text: String) -> Result<(), String> {
            self.record(Sent::Copied(text));
            Ok(())
        }

        fn notify_paste_failed(&self, _: AppHandle, error: String) {
            self.record(Sent::PasteFailureNotified(error));
        }

        fn learn(&self, _: AppHandle, _: DictionaryLearningMode, dictation: PastedDictation) {
            self.record(Sent::Learning {
                pasted: dictation.pasted,
                target_app: dictation.target_app,
            });
        }

        fn stop_learning(&self) {
            self.record(Sent::LearningStopped);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Destination, FrontmostProcess, destination};

    #[test]
    fn only_a_paste_into_another_app_is_learned_from() {
        use FrontmostProcess::{Other, Own, Unknown};

        for (auto_paste, in_front, holds_clipboard, expected) in [
            (true, Other(1), false, Destination::PasteAndLearn),
            (true, Other(1), true, Destination::Paste),
            (true, Own, false, Destination::PasteAndStopLearning),
            (true, Own, true, Destination::Paste),
            (true, Unknown, false, Destination::PasteAndStopLearning),
            (false, Other(1), false, Destination::Clipboard),
            (false, Own, false, Destination::Clipboard),
        ] {
            assert_eq!(
                destination(auto_paste, in_front, holds_clipboard),
                expected,
                "{auto_paste} {in_front:?} {holds_clipboard}"
            );
        }
    }
}
