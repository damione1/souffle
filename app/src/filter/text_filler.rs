use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::{TextFilter, TextFilterKind};
use crate::i18n::UiLocale;

/// Filler word pattern: English + French fillers, case-insensitive, word-boundary.
/// Some are ordinary words elsewhere, see [`is_word_in`]. The marks against it
/// come along: they never belong to the next word.
static FILLER_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(uh+|um+|euh+|heu+|hm+|hmm+|hum+|ah+|hein)\b([,.…!?]*)")
        .expect("filler regex must compile")
});

/// Frequent German words that are not English, French or Portuguese ones.
static GERMAN_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(uhr|und|nicht|ich|wir|uns|ein|eine|einen|einem|auf|für|auch|wenn|kann|können|haben|sind|noch|schon|oder|aber|wie|zum|zur|geht|heute|morgen|treffen|kümmern)\b",
    )
    .expect("German regex must compile")
});

/// Frequent Portuguese words that are not English, French or German ones.
static PORTUGUESE_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(não|uma|você|vocês|também|são|isso|muito|então|ele|ela|nós|meu|minha|tenho|temos|preciso|quero|vou|vamos|reunião|hoje|amanhã|obrigado|obrigada)\b",
    )
    .expect("Portuguese regex must compile")
});

/// Whether a filler is an ordinary word of the language: German "um" (at,
/// around), "Heu" (hay) and Portuguese "um" (a, one), or the first name Hein.
fn is_word_in(filler: &str, locale: UiLocale) -> bool {
    match locale {
        UiLocale::De => filler.eq_ignore_ascii_case("um") || matches!(filler, "Heu" | "Hein"),
        UiLocale::PtBr => filler.eq_ignore_ascii_case("um"),
        UiLocale::Nl => filler == "Hein",
        UiLocale::En
        | UiLocale::Fr
        | UiLocale::Es
        | UiLocale::It
        | UiLocale::Pl
        | UiLocale::Uk
        | UiLocale::Ru => false,
    }
}

fn is_word_in_any(filler: &str, languages: &[Option<UiLocale>]) -> bool {
    languages
        .iter()
        .flatten()
        .any(|locale| is_word_in(filler, *locale))
}

/// Marks left side by side by a removed hesitation. A dot against the next
/// word belongs to it, as in ".NET"; an ellipsis does not.
static MARK_RUN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[,.…!?]+(?:\s+[,.…!?]+)*\s+(?:(?:\.{2,}|…)\b|[,.…!?]+\B)")
        .expect("mark run regex must compile")
});

static LEADING_MARKS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:[,;…]|\.{2,}|\.(?:\s|$))\s*)+").expect("leading marks regex must compile")
});

/// Whether what stands between two words closes a sentence. Pauses written
/// "..." or "…" do not.
pub(crate) fn ends_sentence(gap: &str) -> bool {
    gap.replace("...", "").contains(['.', '!', '?'])
}

/// The one mark of a run to keep: the end of a sentence, else a pause, else a
/// comma.
fn strongest_mark(run: &str) -> &str {
    let marks = || run.split_whitespace();
    marks()
        .find(|mark| ends_sentence(mark))
        .or_else(|| marks().find(|mark| mark.contains(['.', '…'])))
        .or_else(|| marks().next())
        .unwrap_or_default()
}

pub struct FillerRemovalFilter {
    ui_locale: UiLocale,
}

impl FillerRemovalFilter {
    pub fn new(ui_locale: UiLocale) -> Self {
        Self { ui_locale }
    }

    /// The languages `text` may be in. The engines report the language late,
    /// or not at all, so a language counts as soon as one of the clues names it.
    fn languages(&self, text: &str, language: Option<&str>) -> [Option<UiLocale>; 4] {
        [
            Some(self.ui_locale),
            language.and_then(UiLocale::from_tag),
            GERMAN_TEXT.is_match(text).then_some(UiLocale::De),
            PORTUGUESE_TEXT.is_match(text).then_some(UiLocale::PtBr),
        ]
    }

    /// Whether `word` of `text` is a hesitation.
    pub(crate) fn is_hesitation(&self, word: &str, text: &str) -> bool {
        FILLER_PATTERN
            .find(word)
            .is_some_and(|filler| filler.as_str() == word)
            && !is_word_in_any(word, &self.languages(text, None))
    }
}

impl TextFilter for FillerRemovalFilter {
    fn kind(&self) -> TextFilterKind {
        TextFilterKind::FillerRemoval
    }

    fn apply(&self, text: &str) -> String {
        self.apply_in(text, None)
    }

    fn apply_in(&self, text: &str, language: Option<&str>) -> String {
        if !FILLER_PATTERN.is_match(text) {
            return text.to_string();
        }
        let languages = self.languages(text, language);
        let replaced = FILLER_PATTERN.replace_all(text, |found: &Captures| {
            let (marks, next) = (&found[2], text[found.get_match().end()..].chars().next());
            if is_word_in_any(&found[1], &languages) {
                found[0].to_string()
            } else if next.is_some_and(char::is_alphanumeric) {
                format!(" {marks} ")
            } else {
                format!(" {marks}")
            }
        });
        if replaced == text {
            return text.to_string();
        }

        let collapsed = crate::engine::collapse_whitespace(&replaced);
        let joined = MARK_RUN.replace_all(&collapsed, |run: &Captures| {
            let mark = strongest_mark(&run[0]);
            if collapsed[run.get_match().end()..].starts_with(char::is_alphanumeric) {
                format!("{mark} ")
            } else {
                mark.to_string()
            }
        });
        LEADING_MARKS.replace(&joined, "").trim().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_english_fillers() {
        let f = FillerRemovalFilter::new(UiLocale::En);
        assert_eq!(f.apply("uh so um I think"), "so I think");
    }

    #[test]
    fn removes_french_fillers() {
        let f = FillerRemovalFilter::new(UiLocale::En);
        assert_eq!(f.apply("euh je pense que hein"), "je pense que");
        assert_eq!(f.apply("hum je crois"), "je crois");
        assert_eq!(f.apply("heu oui"), "oui");
    }

    #[test]
    fn case_insensitive() {
        let f = FillerRemovalFilter::new(UiLocale::En);
        assert_eq!(f.apply("UH so UM I think"), "so I think");
    }

    #[test]
    fn preserves_normal_text() {
        let f = FillerRemovalFilter::new(UiLocale::En);
        assert_eq!(f.apply("the umbrella is useful"), "the umbrella is useful");
        // No fillers, so punctuation is untouched
        assert_eq!(f.apply(","), ",");
    }

    #[test]
    fn handles_repeated_fillers() {
        let f = FillerRemovalFilter::new(UiLocale::En);
        assert_eq!(f.apply("umm uhhh so hmm yeah"), "so yeah");
    }

    #[test]
    fn empty_input() {
        let f = FillerRemovalFilter::new(UiLocale::En);
        assert_eq!(f.apply(""), "");
    }

    #[test]
    fn only_fillers_returns_empty() {
        let f = FillerRemovalFilter::new(UiLocale::En);
        assert_eq!(f.apply("uh um hmm"), "");
        assert_eq!(f.apply("euh,"), "");
    }

    #[test]
    fn orphan_punctuation_cleanup() {
        let f = FillerRemovalFilter::new(UiLocale::En);
        assert_eq!(
            f.apply("Euh, je pense que, euh, c'est bon."),
            "je pense que, c'est bon."
        );
        assert_eq!(f.apply("So, um, I think"), "So, I think");
    }

    /// SOU-353 AC1 and AC3.
    #[test]
    fn a_hesitation_between_two_pauses_leaves_a_pause() {
        let f = FillerRemovalFilter::new(UiLocale::Fr);
        for (dictated, expected) in [
            (
                "Je pense que... euh... c'est bon.",
                "Je pense que... c'est bon.",
            ),
            ("Je pense que… euh… c'est bon.", "Je pense que… c'est bon."),
            (
                "Je pense que… euh... c'est bon.",
                "Je pense que… c'est bon.",
            ),
            (
                "Je pense que...euh...c'est bon.",
                "Je pense que... c'est bon.",
            ),
            ("Je pense que…euh…c'est bon.", "Je pense que… c'est bon."),
            (
                "Je pense que... euh... hum... c'est bon.",
                "Je pense que... c'est bon.",
            ),
            (
                "Je pense que... euh, c'est bon.",
                "Je pense que... c'est bon.",
            ),
            (
                "Je pense que, euh... c'est bon.",
                "Je pense que... c'est bon.",
            ),
            (
                "Je pense que... euh c'est bon.",
                "Je pense que... c'est bon.",
            ),
            (
                "Attends... c'est bon, euh, oui.",
                "Attends... c'est bon, oui.",
            ),
            (
                "Je pense que... euh ...c'est bon.",
                "Je pense que... c'est bon.",
            ),
            ("Euh... c'est bon.", "c'est bon."),
            ("Euh… c'est bon.", "c'est bon."),
            ("euh...", ""),
            ("euh…", ""),
        ] {
            assert_eq!(f.apply(dictated), expected, "{dictated}");
        }
    }

    /// SOU-353 AC2.
    #[test]
    fn a_hesitation_next_to_the_end_of_a_sentence_leaves_one_end() {
        let f = FillerRemovalFilter::new(UiLocale::Fr);
        for (dictated, expected) in [
            ("C'est fini. Euh. Je pars.", "C'est fini. Je pars."),
            ("C'est fini.Euh.Je pars.", "C'est fini. Je pars."),
            ("C'est fini. Euh... Je pars.", "C'est fini. Je pars."),
            ("C'est fini. Euh… Je pars.", "C'est fini. Je pars."),
            ("C'est fini... euh. Je pars.", "C'est fini. Je pars."),
            ("C'est fini… euh. Je pars.", "C'est fini. Je pars."),
            ("C'est fini ! Euh. Je pars.", "C'est fini ! Je pars."),
            ("C'est fini ? Euh... Oui.", "C'est fini ? Oui."),
            ("(C'est fini. Euh.) Je pars.", "(C'est fini.) Je pars."),
        ] {
            assert_eq!(f.apply(dictated), expected, "{dictated}");
        }
    }

    #[test]
    fn a_name_that_starts_with_a_dot_keeps_it() {
        let f = FillerRemovalFilter::new(UiLocale::Fr);
        for (dictated, expected) in [
            ("On code, euh, .NET ici.", "On code, .NET ici."),
            ("Euh, .NET est prêt.", ".NET est prêt."),
            (
                "C'est fini. Euh .NET est prêt.",
                "C'est fini. .NET est prêt.",
            ),
            (".NET, euh, est prêt.", ".NET, est prêt."),
        ] {
            assert_eq!(f.apply(dictated), expected, "{dictated}");
        }
    }

    #[test]
    fn keeps_german_and_portuguese_words_whatever_names_the_language() {
        let english = FillerRemovalFilter::new(UiLocale::En);
        for text in [
            "Wir treffen uns um 10 Uhr",
            "Um zehn Uhr geht es los",
            "Ich habe das Heu und Hein gesehen",
            "Preciso de um documento",
            "Vamos marcar uma reunião com um cliente",
        ] {
            assert_eq!(english.apply(text), text);
        }
        for (language, text) in [
            ("de", "um zehn"),
            ("de-DE", "Um was?"),
            ("pt", "um carro"),
            ("pt-BR", "Um momento"),
        ] {
            assert_eq!(english.apply_in(text, Some(language)), text);
            let localized = FillerRemovalFilter::new(UiLocale::from_setting(language));
            assert_eq!(localized.apply(text), text);
        }
        assert_eq!(
            FillerRemovalFilter::new(UiLocale::Nl).apply("Hein belt morgen"),
            "Hein belt morgen"
        );
    }

    #[test]
    fn still_removes_hesitations_from_german_and_portuguese() {
        let german = FillerRemovalFilter::new(UiLocale::De);
        assert_eq!(german.apply("umm, ich komme um zehn"), "ich komme um zehn");
        assert_eq!(german.apply("ähm hm ja"), "ähm ja");
        let portuguese = FillerRemovalFilter::new(UiLocale::PtBr);
        assert_eq!(portuguese.apply("uh um dia, hein"), "um dia,");
    }

    #[test]
    fn a_known_english_or_french_text_loses_its_fillers() {
        let f = FillerRemovalFilter::new(UiLocale::En);
        assert_eq!(f.apply_in("um I think", Some("en")), "I think");
        assert_eq!(f.apply_in("um je pense, hein", Some("fr")), "je pense,");
    }

    #[test]
    fn leaves_the_words_of_the_other_interface_languages_alone() {
        for text in [
            "Mañana hay una reunión a las diez",
            "Domani abbiamo una riunione alle dieci",
            "Morgen hebben we om tien uur een vergadering",
            "Jutro o dziesiątej mamy spotkanie",
            "Завтра о десятій у нас зустріч",
            "Завтра в десять у нас встреча, ум хорошо",
        ] {
            assert_eq!(FillerRemovalFilter::new(UiLocale::En).apply(text), text);
        }
    }
}
