//! Text shown outside the Slint window: tray menu, recording pill, system
//! notifications and the messages Rust builds itself. The window's own text
//! lives in the gettext catalogues of `souffle-slint/lang`.
//!
//! Each language is one file holding one [`NativeStrings`]. A missing entry
//! does not compile.

use std::sync::atomic::{AtomicUsize, Ordering};

mod de;
mod en;
mod es;
mod fr;
mod it;
mod nl;
mod pl;
#[path = "pt-BR.rs"]
mod pt_br;
mod ru;
mod uk;

/// A language the interface is translated into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiLocale {
    En,
    Fr,
    De,
    Es,
    It,
    PtBr,
    Nl,
    Pl,
    Uk,
    Ru,
}

impl UiLocale {
    pub const ALL: [Self; 10] = [
        Self::En,
        Self::Fr,
        Self::De,
        Self::Es,
        Self::It,
        Self::PtBr,
        Self::Nl,
        Self::Pl,
        Self::Uk,
        Self::Ru,
    ];

    /// The stored setting, which is also the gettext directory name.
    pub fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Fr => "fr",
            Self::De => "de",
            Self::Es => "es",
            Self::It => "it",
            Self::PtBr => "pt-BR",
            Self::Nl => "nl",
            Self::Pl => "pl",
            Self::Uk => "uk",
            Self::Ru => "ru",
        }
    }

    /// The interface language for a language tag such as `fr-CA` or
    /// `pt_PT`: only the language counts, whatever the region or script.
    pub fn from_tag(tag: &str) -> Option<Self> {
        let language = language_subtag(tag);
        Self::ALL.into_iter().find(|locale| {
            let code = locale.code();
            let base = code.split_once('-').map_or(code, |(base, _)| base);
            base.eq_ignore_ascii_case(language)
        })
    }

    /// The language for the saved `locale` setting: English when none is
    /// saved.
    pub fn from_setting(locale: &str) -> Self {
        Self::from_tag(locale).unwrap_or(Self::En)
    }

    /// The language to save on a first launch, from the user's preferred
    /// languages in order. `None` leaves the setting alone: a language is
    /// already saved, or the install was used without one and an upgrade must
    /// not change the language.
    pub fn for_first_launch<S: AsRef<str>>(
        saved: &str,
        used_before: bool,
        preferred: &[S],
    ) -> Option<Self> {
        if used_before || !saved.trim().is_empty() {
            return None;
        }
        Some(Self::from_preferred(preferred))
    }

    /// The first of the user's preferred languages the interface has, English
    /// when it has none of them.
    pub fn from_preferred<S: AsRef<str>>(preferred: &[S]) -> Self {
        preferred
            .iter()
            .find_map(|tag| Self::from_tag(tag.as_ref()))
            .unwrap_or(Self::En)
    }

    pub fn strings(self) -> &'static NativeStrings {
        match self {
            Self::En => &en::STRINGS,
            Self::Fr => &fr::STRINGS,
            Self::De => &de::STRINGS,
            Self::Es => &es::STRINGS,
            Self::It => &it::STRINGS,
            Self::PtBr => &pt_br::STRINGS,
            Self::Nl => &nl::STRINGS,
            Self::Pl => &pl::STRINGS,
            Self::Uk => &uk::STRINGS,
            Self::Ru => &ru::STRINGS,
        }
    }
}

/// `fr` for a tag such as `fr-CA` or `fr_CA`.
fn language_subtag(tag: &str) -> &str {
    let tag = tag.trim();
    tag.split_once(['-', '_', '@', '.'])
        .map_or(tag, |(language, _)| language)
}

/// What the system calls the language of `tag` in the interface language, or
/// its code when it has no name for it.
pub fn language_name(tag: &str, locale: UiLocale) -> String {
    let language = language_subtag(tag);
    #[cfg(target_os = "macos")]
    let name = {
        use objc2_foundation::{NSLocale, NSString};
        NSLocale::localeWithLocaleIdentifier(&NSString::from_str(locale.code()))
            .localizedStringForLanguageCode(&NSString::from_str(language))
            .map(|name| name.to_string())
    };
    #[cfg(not(target_os = "macos"))]
    let name = {
        let _ = locale;
        None
    };
    name.unwrap_or_else(|| language.to_string())
}

/// The languages chosen in the macOS settings, preferred first.
pub fn system_languages() -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        objc2_foundation::NSLocale::preferredLanguages()
            .iter()
            .map(|tag| tag.to_string())
            .collect()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// Index in [`UiLocale::ALL`] of the interface language. Seeded at bootstrap
/// and refreshed by the settings-save effects, so a state transition can
/// relabel the tray and the pill without reading SQLite (SOU-285).
static CURRENT: AtomicUsize = AtomicUsize::new(0);

/// Record the saved `locale` setting for [`current`].
pub fn remember(locale: &str) {
    let locale = UiLocale::from_setting(locale);
    let index = UiLocale::ALL.iter().position(|known| *known == locale);
    CURRENT.store(index.unwrap_or(0), Ordering::Relaxed);
}

/// The locale last passed to [`remember`].
pub fn current() -> UiLocale {
    UiLocale::ALL
        .get(CURRENT.load(Ordering::Relaxed))
        .copied()
        .unwrap_or(UiLocale::En)
}

/// Title and body of a system notification.
#[derive(Debug, PartialEq, Eq)]
pub struct Notice {
    pub title: &'static str,
    pub body: &'static str,
}

/// The forms of a counted text, each holding `{count}`. The variant is the
/// plural rule of the language.
#[derive(Debug, Clone, Copy)]
pub enum Counted {
    /// One, then everything else: English, German, Spanish, Italian, Dutch.
    OneOther {
        one: &'static str,
        other: &'static str,
    },
    /// Zero takes the singular too: French, Brazilian Portuguese.
    ZeroOneOther {
        one: &'static str,
        other: &'static str,
    },
    /// Polish: 1 / 2 to 4, 22 to 24... / 0, 5 to 21, 25...
    Polish {
        one: &'static str,
        few: &'static str,
        many: &'static str,
    },
    /// Ukrainian and Russian: 1, 21, 31... / 2 to 4, 22 to 24... / the rest.
    EastSlavic {
        one: &'static str,
        few: &'static str,
        many: &'static str,
    },
}

impl Counted {
    pub fn form(self, count: usize) -> &'static str {
        let few_ending = matches!(count % 10, 2..=4) && !matches!(count % 100, 12..=14);
        match self {
            Self::OneOther { one, other } => {
                if count == 1 {
                    one
                } else {
                    other
                }
            }
            Self::ZeroOneOther { one, other } => {
                if count <= 1 {
                    one
                } else {
                    other
                }
            }
            Self::Polish { one, few, many } => {
                if count == 1 {
                    one
                } else if few_ending {
                    few
                } else {
                    many
                }
            }
            Self::EastSlavic { one, few, many } => {
                if count % 10 == 1 && count % 100 != 11 {
                    one
                } else if few_ending {
                    few
                } else {
                    many
                }
            }
        }
    }

    pub fn text(self, count: usize) -> String {
        fill(self.form(count), &[("count", &count)])
    }
}

/// Replace each `{name}` of `template` by its value. Values are inserted as
/// they are, even when they hold braces themselves.
pub fn fill(template: &str, values: &[(&str, &dyn std::fmt::Display)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let (before, tail) = rest.split_at(start);
        out.push_str(before);
        let known = tail.find('}').and_then(|end| {
            let (_, value) = values.iter().find(|(name, _)| *name == &tail[1..end])?;
            Some((end, value))
        });
        rest = match known {
            Some((end, value)) => {
                out.push_str(&value.to_string());
                &tail[end + 1..]
            }
            None => {
                out.push('{');
                &tail[1..]
            }
        };
    }
    out.push_str(rest);
    out
}

pub struct NativeStrings {
    pub tray: TrayStrings,
    pub pill: PillStrings,
    pub notifications: NotificationStrings,
    pub messages: MessageStrings,
    pub startup: StartupStrings,
}

/// Menu bar menu, and the notifications its copy item answers with.
pub struct TrayStrings {
    pub start_dictation: &'static str,
    pub stop_dictation: &'static str,
    pub start_meeting: &'static str,
    pub stop_meeting: &'static str,
    pub copy_last_transcription: &'static str,
    /// Pauses the push-to-talk shortcut for one hour.
    pub pause_shortcut: &'static str,
    pub resume_shortcut: &'static str,
    /// Same word as the Settings page of the window.
    pub settings: &'static str,
    pub show_window: &'static str,
    pub quit: &'static str,
    pub copied: Notice,
    pub nothing_to_copy: Notice,
    pub history_unreadable: Notice,
    pub copy_not_verified: Notice,
}

/// Floating recording pill. Each title is one line that is cut when it is too
/// long: `dictating` has 96 pt (about 14 characters), `finalizing` and
/// `reformulating` 104 pt (about 15), `loading`, `loading_listening`,
/// `too_short`, `original_kept` and the reasons of a dictation that failed
/// 380 pt (about 55).
pub struct PillStrings {
    pub dictating: &'static str,
    pub loading: &'static str,
    pub loading_listening: &'static str,
    pub finalizing: &'static str,
    pub reformulating: &'static str,
    pub too_short: &'static str,
    /// A rewrite was due and what was heard went out instead.
    pub original_kept: &'static str,
    /// The next seven say why a dictation is not listening.
    pub model_missing: &'static str,
    pub model_not_ready: &'static str,
    pub model_failed: &'static str,
    pub file_transcribing: &'static str,
    pub microphone_denied: &'static str,
    pub microphone_unavailable: &'static str,
    pub dictation_failed: &'static str,
    /// Holds `{term}`, the word learning just added. Shares its line with
    /// `undo`, a button.
    pub learned: &'static str,
    pub undo: &'static str,
    /// Holds `{style}`, a style as the settings name it, and `{app}`. Shares
    /// its line with `use_style`, a button.
    pub style_offer: &'static str,
    pub use_style: &'static str,
    /// Dictated words when the pill does not show the text itself.
    pub words: Counted,
    /// The rest is only read by VoiceOver.
    pub stop_recording: &'static str,
    pub dictating_a11y: &'static str,
    pub meeting_a11y: &'static str,
    pub loading_a11y: &'static str,
    pub finalizing_a11y: &'static str,
    pub reformulating_a11y: &'static str,
    pub too_short_a11y: &'static str,
    pub original_kept_a11y: &'static str,
    /// Holds `{key}`.
    pub shortcut_a11y: &'static str,
}

/// System notifications. macOS cuts a title after about 40 characters.
pub struct NotificationStrings {
    /// Body, holds `{minutes}`. The title is the event's own.
    pub meeting_starts_soon: &'static str,
    /// Body. The title is the event's own.
    pub meeting_started: &'static str,
    /// Same moment, while an audio file keeps the meeting from being recorded.
    pub meeting_started_during_file: &'static str,
    pub meeting_silent: Notice,
    pub meeting_too_long: Notice,
    /// Said only when the overlay that would say it is hidden.
    pub dictation_during_file: Notice,
    pub paste_not_allowed: Notice,
    pub paste_not_allowed_saved: Notice,
    /// The same two from macOS 27.3, where the permission has another name.
    pub paste_override_missing: Notice,
    pub paste_override_missing_saved: Notice,
    pub paste_unconfirmed: Notice,
    pub paste_no_window: Notice,
    pub paste_failed: Notice,
    pub paste_failed_saved: Notice,
}

/// Messages of the window that Rust builds.
pub struct MessageStrings {
    /// Title of a new meeting, in the date order of the language. Holds
    /// `{day}`, `{month}` and `{year}`, all numbers.
    pub meeting_title: &'static str,
    /// A date, with the placeholders and the order of `meeting_title`.
    pub date: &'static str,
    /// Holds `{version}`.
    pub updated_to: &'static str,
    /// Shown in the update dialog when a release has no notes.
    pub see_release_notes: &'static str,
    pub dictation_copied: &'static str,
    /// Holds `{error}`.
    pub dictation_copy_failed: &'static str,
    /// Prompt of the macOS folder picker.
    pub choose_export_folder: &'static str,
    /// Holds `{error}`.
    pub folder_picker_failed: &'static str,
    /// Holds `{error}`.
    pub folder_picker_interrupted: &'static str,
    /// Holds `{error}`.
    pub export_interrupted: &'static str,
    /// Holds `{error}`.
    pub copy_failed: &'static str,
    /// Holds `{error}`.
    pub meeting_open_failed: &'static str,
    /// Holds `{error}`.
    pub meeting_rename_failed: &'static str,
    /// Holds `{error}`.
    pub history_delete_failed: &'static str,
    /// Holds `{error}`.
    pub notes_save_failed: &'static str,
    /// Holds `{error}`.
    pub participants_save_failed: &'static str,
    /// Holds `{error}`.
    pub dictionary_save_failed: &'static str,
    /// Holds `{error}`.
    pub recording_play_failed: &'static str,
    /// Holds `{error}`.
    pub sample_rate_reset_failed: &'static str,
    /// Holds `{error}`.
    pub folder_open_failed: &'static str,
    /// Holds `{error}`.
    pub page_open_failed: &'static str,
    /// A click on an event that left the list in the meantime.
    pub calendar_event_missing: &'static str,
    /// Holds `{error}`.
    pub command_change_failed: &'static str,
    /// The link, or this app, was no longer what the button was about.
    pub command_change_outdated: &'static str,
    /// `/usr/local/bin` is a link, or belongs to someone else than root.
    pub command_change_folder: &'static str,
    /// Why macOS asks for a password, in its own window.
    pub command_change_prompt: &'static str,
}

/// The alert shown before the app quits because it could not start.
pub struct StartupStrings {
    /// Title of the alert.
    pub failed: &'static str,
    /// One reason per part that can fail to start.
    pub audio: &'static str,
    pub engine: &'static str,
    pub database: &'static str,
    /// Holds `{folder}`.
    pub logs: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(notice: &Notice) -> [(&'static str, &'static [&'static str]); 2] {
        [(notice.title, &[]), (notice.body, &[])]
    }

    fn forms(counted: Counted) -> Vec<&'static str> {
        match counted {
            Counted::OneOther { one, other } | Counted::ZeroOneOther { one, other } => {
                vec![one, other]
            }
            Counted::Polish { one, few, many } | Counted::EastSlavic { one, few, many } => {
                vec![one, few, many]
            }
        }
    }

    /// Every text with the placeholders it must hold. The patterns name
    /// each field, so a new one cannot be left out.
    fn texts(strings: &NativeStrings) -> Vec<(&'static str, &'static [&'static str])> {
        let NativeStrings {
            tray:
                TrayStrings {
                    start_dictation,
                    stop_dictation,
                    start_meeting,
                    stop_meeting,
                    copy_last_transcription,
                    pause_shortcut,
                    resume_shortcut,
                    settings,
                    show_window,
                    quit,
                    copied,
                    nothing_to_copy,
                    history_unreadable,
                    copy_not_verified,
                },
            pill:
                PillStrings {
                    dictating,
                    loading,
                    loading_listening,
                    finalizing,
                    reformulating,
                    too_short,
                    original_kept,
                    model_missing,
                    model_not_ready,
                    model_failed,
                    file_transcribing,
                    microphone_denied,
                    microphone_unavailable,
                    dictation_failed,
                    learned,
                    undo,
                    style_offer,
                    use_style,
                    words,
                    stop_recording,
                    dictating_a11y,
                    meeting_a11y,
                    loading_a11y,
                    finalizing_a11y,
                    reformulating_a11y,
                    too_short_a11y,
                    original_kept_a11y,
                    shortcut_a11y,
                },
            notifications:
                NotificationStrings {
                    meeting_starts_soon,
                    meeting_started,
                    meeting_started_during_file,
                    meeting_silent,
                    meeting_too_long,
                    dictation_during_file,
                    paste_not_allowed,
                    paste_not_allowed_saved,
                    paste_override_missing,
                    paste_override_missing_saved,
                    paste_unconfirmed,
                    paste_no_window,
                    paste_failed,
                    paste_failed_saved,
                },
            messages:
                MessageStrings {
                    meeting_title,
                    date,
                    updated_to,
                    see_release_notes,
                    dictation_copied,
                    dictation_copy_failed,
                    choose_export_folder,
                    folder_picker_failed,
                    folder_picker_interrupted,
                    export_interrupted,
                    copy_failed,
                    meeting_open_failed,
                    meeting_rename_failed,
                    history_delete_failed,
                    notes_save_failed,
                    participants_save_failed,
                    dictionary_save_failed,
                    recording_play_failed,
                    sample_rate_reset_failed,
                    folder_open_failed,
                    page_open_failed,
                    calendar_event_missing,
                    command_change_failed,
                    command_change_outdated,
                    command_change_folder,
                    command_change_prompt,
                },
            startup:
                StartupStrings {
                    failed,
                    audio,
                    engine,
                    database,
                    logs,
                },
        } = strings;
        let mut texts: Vec<(&'static str, &'static [&'static str])> = [
            start_dictation,
            stop_dictation,
            start_meeting,
            stop_meeting,
            copy_last_transcription,
            pause_shortcut,
            resume_shortcut,
            settings,
            show_window,
            quit,
            dictating,
            loading,
            loading_listening,
            finalizing,
            reformulating,
            too_short,
            original_kept,
            model_missing,
            model_not_ready,
            model_failed,
            file_transcribing,
            microphone_denied,
            microphone_unavailable,
            dictation_failed,
            undo,
            use_style,
            stop_recording,
            dictating_a11y,
            meeting_a11y,
            loading_a11y,
            finalizing_a11y,
            reformulating_a11y,
            too_short_a11y,
            original_kept_a11y,
            meeting_started,
            meeting_started_during_file,
            see_release_notes,
            dictation_copied,
            choose_export_folder,
            calendar_event_missing,
            command_change_outdated,
            command_change_folder,
            command_change_prompt,
            failed,
            audio,
            engine,
            database,
        ]
        .into_iter()
        .map(|text| (*text, [].as_slice()))
        .collect();
        for shown in [
            copied,
            nothing_to_copy,
            history_unreadable,
            copy_not_verified,
            meeting_silent,
            meeting_too_long,
            dictation_during_file,
            paste_not_allowed,
            paste_not_allowed_saved,
            paste_override_missing,
            paste_override_missing_saved,
            paste_unconfirmed,
            paste_no_window,
            paste_failed,
            paste_failed_saved,
        ] {
            texts.extend(notice(shown));
        }
        texts.extend(
            forms(*words)
                .into_iter()
                .map(|form| (form, ["count"].as_slice())),
        );
        texts.extend([
            (*learned, ["term"].as_slice()),
            (*style_offer, ["style", "app"].as_slice()),
            (*shortcut_a11y, ["key"].as_slice()),
            (*meeting_starts_soon, ["minutes"].as_slice()),
            (*meeting_title, ["day", "month", "year"].as_slice()),
            (*date, ["day", "month", "year"].as_slice()),
            (*updated_to, ["version"].as_slice()),
            (*dictation_copy_failed, ["error"].as_slice()),
            (*folder_picker_failed, ["error"].as_slice()),
            (*folder_picker_interrupted, ["error"].as_slice()),
            (*export_interrupted, ["error"].as_slice()),
            (*copy_failed, ["error"].as_slice()),
            (*meeting_open_failed, ["error"].as_slice()),
            (*meeting_rename_failed, ["error"].as_slice()),
            (*history_delete_failed, ["error"].as_slice()),
            (*notes_save_failed, ["error"].as_slice()),
            (*participants_save_failed, ["error"].as_slice()),
            (*dictionary_save_failed, ["error"].as_slice()),
            (*recording_play_failed, ["error"].as_slice()),
            (*sample_rate_reset_failed, ["error"].as_slice()),
            (*folder_open_failed, ["error"].as_slice()),
            (*page_open_failed, ["error"].as_slice()),
            (*command_change_failed, ["error"].as_slice()),
            (*logs, ["folder"].as_slice()),
        ]);
        texts
    }

    #[test]
    fn every_language_fills_every_text_with_its_placeholders() {
        for locale in UiLocale::ALL {
            for (text, placeholders) in texts(locale.strings()) {
                assert!(!text.trim().is_empty(), "{locale:?}: empty text");
                assert!(!text.contains('\u{2014}'), "{locale:?}: em-dash in {text}");
                assert_eq!(
                    text.matches('{').count(),
                    placeholders.len(),
                    "{locale:?}: {text}"
                );
                for name in placeholders {
                    assert!(
                        text.contains(&format!("{{{name}}}")),
                        "{locale:?}: {{{name}}} missing in {text}"
                    );
                }
            }
        }
    }

    #[test]
    fn codes_round_trip_and_regional_tags_find_their_language() {
        for locale in UiLocale::ALL {
            assert_eq!(UiLocale::from_tag(locale.code()), Some(locale));
        }
        for (tag, expected) in [
            ("fr-CA", UiLocale::Fr),
            ("en_US", UiLocale::En),
            ("de-AT", UiLocale::De),
            ("es-419", UiLocale::Es),
            ("pt", UiLocale::PtBr),
            ("pt-PT", UiLocale::PtBr),
            ("PT_br", UiLocale::PtBr),
            ("uk-UA", UiLocale::Uk),
            ("ru_RU.UTF-8", UiLocale::Ru),
        ] {
            assert_eq!(UiLocale::from_tag(tag), Some(expected), "{tag}");
        }
        for unknown in ["", "ja", "e", "french"] {
            assert_eq!(UiLocale::from_tag(unknown), None, "{unknown}");
            assert_eq!(UiLocale::from_setting(unknown), UiLocale::En);
        }
    }

    #[test]
    fn first_launch_takes_the_first_supported_preferred_language() {
        for (preferred, expected) in [
            (["de-AT", "en-US"].as_slice(), UiLocale::De),
            (&["pt-PT"], UiLocale::PtBr),
            (&["fr-CA", "en-CA"], UiLocale::Fr),
            (&["ja-JP", "de-DE"], UiLocale::De),
            (&["zh-Hans-CN", "ko-KR", "uk-UA", "ru-UA"], UiLocale::Uk),
            (&["en-GB", "fr-FR"], UiLocale::En),
            (&["ja-JP", "zh-Hant-TW"], UiLocale::En),
            (&[], UiLocale::En),
        ] {
            assert_eq!(
                UiLocale::for_first_launch("", false, preferred),
                Some(expected),
                "{preferred:?}"
            );
        }
    }

    #[test]
    fn first_launch_detection_leaves_existing_users_and_saved_choices_alone() {
        assert_eq!(UiLocale::for_first_launch("", true, &["de-DE"]), None);
        for saved in ["en", "fr"] {
            for used_before in [false, true] {
                assert_eq!(
                    UiLocale::for_first_launch(saved, used_before, &["de-DE"]),
                    None
                );
            }
        }
    }

    #[test]
    fn counts_follow_the_plural_rule_of_the_language() {
        let two = |form: fn(&'static str, &'static str) -> Counted| {
            [0, 1, 2, 21].map(|count| form("one", "other").form(count))
        };
        assert_eq!(
            two(|one, other| Counted::OneOther { one, other }),
            ["other", "one", "other", "other"]
        );
        assert_eq!(
            two(|one, other| Counted::ZeroOneOther { one, other }),
            ["one", "one", "other", "other"]
        );
        let counts = [0, 1, 2, 4, 5, 11, 12, 14, 21, 22, 25, 101, 111, 112, 122];
        let (one, few, many) = ("one", "few", "many");
        assert_eq!(
            counts.map(|count| Counted::Polish { one, few, many }.form(count)),
            [
                many, one, few, few, many, many, many, many, many, few, many, many, many, many, few
            ]
        );
        assert_eq!(
            counts.map(|count| Counted::EastSlavic { one, few, many }.form(count)),
            [
                many, one, few, few, many, many, many, many, one, few, many, one, many, many, few
            ]
        );
    }

    #[test]
    fn every_language_counts_with_its_own_rule() {
        for locale in UiLocale::ALL {
            let words = locale.strings().pill.words;
            let expected = match locale {
                UiLocale::En | UiLocale::De | UiLocale::Es | UiLocale::It | UiLocale::Nl => {
                    matches!(words, Counted::OneOther { .. })
                }
                UiLocale::Fr | UiLocale::PtBr => matches!(words, Counted::ZeroOneOther { .. }),
                UiLocale::Pl => matches!(words, Counted::Polish { .. }),
                UiLocale::Uk | UiLocale::Ru => matches!(words, Counted::EastSlavic { .. }),
            };
            assert!(expected, "{locale:?}: {words:?}");
        }
    }

    #[test]
    fn templates_keep_the_braces_of_their_values() {
        assert_eq!(
            fill("{a} then {b}, {c}", &[("a", &"{b}"), ("b", &2)]),
            "{b} then 2, {c}"
        );
    }
}
