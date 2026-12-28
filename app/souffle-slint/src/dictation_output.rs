//! Where the text of a finished dictation goes (SOU-432). Every way to stop a
//! dictation meets in `on_stop_requested`; only the app in front at that moment
//! and the settings change what follows, and [`destination`] says how.

use souffle_lib::frontmost::{FrontmostApp, FrontmostProcess};
use souffle_lib::settings::{AppSettings, DictionaryLearningMode};

use crate::AppHandle;
use crate::edit_learning::{self, PastedDictation};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Destination {
    Clipboard,
    Paste,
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
    match in_front {
        // Our own fields take a paste, but we never read our own interface.
        FrontmostProcess::Own | FrontmostProcess::Unknown => Destination::Paste,
        // Words of the clipboard must not reach the dictionary, which the
        // rewrite reads.
        FrontmostProcess::Other(_) if holds_clipboard => Destination::Paste,
        FrontmostProcess::Other(_) => Destination::PasteAndLearn,
    }
}

/// What the end of a dictation does outside Soufflé's own data.
pub(crate) trait DictationOutput: Send + Sync {
    /// Called on the main thread.
    fn frontmost(&self) -> FrontmostApp;
    fn paste(&self, text: String, settings: &AppSettings) -> Result<(), String>;
    fn copy(&self, text: String) -> Result<(), String>;
    fn learn(&self, handle: AppHandle, mode: DictionaryLearningMode, dictation: PastedDictation);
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

    fn learn(&self, handle: AppHandle, mode: DictionaryLearningMode, dictation: PastedDictation) {
        edit_learning::schedule(handle, mode, dictation);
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
        Learning {
            pasted: String,
            target_app: Option<String>,
        },
    }

    /// Records what would have left for the app in front.
    pub(crate) struct FakeOutput {
        frontmost: FrontmostApp,
        sent: Mutex<Vec<Sent>>,
    }

    impl FakeOutput {
        pub(crate) fn with(process: FrontmostProcess, name: &str) -> Arc<Self> {
            Arc::new(Self {
                frontmost: FrontmostApp {
                    process,
                    name: Some(name.into()),
                },
                sent: Mutex::default(),
            })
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
            Ok(())
        }

        fn copy(&self, text: String) -> Result<(), String> {
            self.record(Sent::Copied(text));
            Ok(())
        }

        fn learn(&self, _: AppHandle, _: DictionaryLearningMode, dictation: PastedDictation) {
            self.record(Sent::Learning {
                pasted: dictation.pasted,
                target_app: dictation.target_app,
            });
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
            (true, Own, false, Destination::Paste),
            (true, Unknown, false, Destination::Paste),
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
