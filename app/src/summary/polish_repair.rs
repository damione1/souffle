//! Repairs and checks on the answer to a shipped style. The model breaks these
//! rules now and then although its instructions state them.

use std::sync::OnceLock;

use regex::{Captures, Regex};

use super::PolishRejection;
use super::formatters::{apply_post_polish_formatters, has_spoken_line_break, tidy_line_breaks};
use super::polish::{normalized_words, split_at_last_self_correction};
use crate::lid::LanguageCode;

/// What a style may do to the closing of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClosingRule {
    Keep,
    /// A more professional closing may take its place.
    KeepOrReplace,
}

/// `instructed_in` is the language of the dictation, when it is known.
pub(super) fn repair_answer(
    closing: ClosingRule,
    instructed_in: Option<LanguageCode>,
    transcript: &str,
    answer: &str,
) -> Result<String, PolishRejection> {
    // What is empty here was all copied from the prompt: the caller refuses it.
    if answer.trim().is_empty() {
        return Ok(String::new());
    }
    let mut text = answer.to_string();
    if has_spoken_line_break(transcript) {
        text = tidy_line_breaks(&text);
    }
    let Some(language) = instructed_in else {
        return Ok(text);
    };
    match language {
        LanguageCode::Fr => {
            if speaker_took_over_a_verb(transcript, &text) {
                return Err(PolishRejection::ContentDropped);
            }
            text = restore_spoken_hours(transcript, &text)?;
        }
        LanguageCode::En => {}
    }
    restore_closing(closing, language, transcript, &text)
}

/// Words that may stand between "je" and its verb.
fn is_before_verb(word: &str) -> bool {
    matches!(
        word,
        "n" | "ne"
            | "me"
            | "m"
            | "te"
            | "t"
            | "se"
            | "nous"
            | "vous"
            | "le"
            | "la"
            | "l"
            | "les"
            | "lui"
            | "leur"
            | "en"
            | "y"
            | "vais"
    )
}

fn verbs_of_the_speaker(words: &[String]) -> Vec<&str> {
    words
        .iter()
        .enumerate()
        .filter(|(_, word)| matches!(word.as_str(), "je" | "j"))
        .filter_map(|(index, _)| {
            words[index + 1..]
                .iter()
                .map(String::as_str)
                .find(|word| !is_before_verb(word))
        })
        .collect()
}

/// Two forms of one verb, such as "demandez" and "demande".
fn is_same_verb(left: &str, right: &str) -> bool {
    const STEM: usize = 4;
    const ENDING: usize = 3;
    if left == right {
        return true;
    }
    let shared = left
        .chars()
        .zip(right.chars())
        .take_while(|(left, right)| left == right)
        .count();
    let (left, right) = (left.chars().count(), right.chars().count());
    // A shorter word is no verb form to compare: "pour" is not "pourrai".
    left.min(right) > STEM && shared >= STEM && left.max(right) - shared <= ENDING
}

/// "Demande à Julie" came back as "Je demande à Julie": a verb that was said
/// without "je" now has one, so a request became a statement.
fn speaker_took_over_a_verb(transcript: &str, answer: &str) -> bool {
    let said = normalized_words(transcript);
    let answered = normalized_words(answer);
    let already_theirs = verbs_of_the_speaker(&said);
    verbs_of_the_speaker(&answered)
        .into_iter()
        // "Suis en retard" is a dropped "je", not a request.
        .filter(|verb| *verb != "suis")
        .any(|verb| {
            said.iter().any(|word| is_same_verb(word, verb))
                && !already_theirs.iter().any(|own| is_same_verb(own, verb))
        })
}

fn noon_in_digits() -> &'static Regex {
    static NOON: OnceLock<Regex> = OnceLock::new();
    NOON.get_or_init(|| {
        Regex::new(r"(?i)\b12(?:\s?h(?:eures?)?(?:\s?(\d{2}))?|:(\d{2}))\b").expect("noon regex")
    })
}

fn midnight_in_digits() -> &'static Regex {
    static MIDNIGHT: OnceLock<Regex> = OnceLock::new();
    MIDNIGHT.get_or_init(|| {
        Regex::new(r"(?i)\b(?:00?|24)(?:\s?h(?:eures?)?(?:\s?(\d{2}))?|:(\d{2}))\b")
            .expect("midnight regex")
    })
}

/// "midi" and "minuit" that were said stay in words.
fn restore_spoken_hours(transcript: &str, answer: &str) -> Result<String, PolishRejection> {
    let mut text = answer.to_string();
    // "Soixante-douze heures" is no twelve o'clock.
    let said = normalized_words(transcript)
        .join(" ")
        .replace("soixante douze", " ");
    for (word, digits, spelled) in [
        ("midi", noon_in_digits(), &["douze heure"][..]),
        (
            "minuit",
            midnight_in_digits(),
            &["vingt quatre heure", "zero heure"][..],
        ),
    ] {
        let count = |text: &str| {
            normalized_words(&text.to_lowercase().replace("après-midi", " "))
                .iter()
                .filter(|candidate| *candidate == word)
                .count()
        };
        let mut lost = count(transcript).saturating_sub(count(&text));
        if lost == 0 || !digits.is_match(&text) {
            continue;
        }
        // The digits may be another hour, or a length of time, said as such.
        if digits.is_match(transcript) || spelled.iter().any(|hours| said.contains(hours)) {
            return Err(PolishRejection::ContentDropped);
        }
        text = digits
            .replace_all(&text, |found: &Captures| {
                let minutes = found.get(1).or(found.get(2)).map_or("00", |at| at.as_str());
                if lost > 0 && minutes == "00" {
                    lost -= 1;
                    word.to_string()
                } else {
                    found[0].to_string()
                }
            })
            .into_owned();
        // "midi et demi" as "12h30" has no single spelling to go back to.
        if lost > 0 && digits.is_match(&text) {
            return Err(PolishRejection::ContentDropped);
        }
    }
    Ok(text)
}

/// How messages end, as `normalized_words` spells it. A star stands for any
/// ending of the word.
fn closings(language: LanguageCode) -> &'static [&'static str] {
    match language {
        LanguageCode::Fr => &[
            "bisou*",
            "gros bisou*",
            "bise*",
            "grosses bises",
            "je t embrasse",
            "je vous embrasse",
            "cordialement",
            "bien cordialement",
            "amicalement",
            "salutations",
            "sincerement",
            "respectueusement",
            "bien a vous",
            "bien a toi",
            "merci",
            "je vous remercie",
            "je te remercie",
            "salut",
            "ciao",
            "au revoir",
            "a bientot",
            "a demain",
            "a plus",
            "a tout a l heure",
            "a tout de suite",
            "bonne journee",
            "bonne soiree",
            "bonne nuit",
            "bonsoir",
            "bonne fin de journee",
            "bonne fin de semaine",
            "bon week end",
            "bon weekend",
        ],
        LanguageCode::En => &[
            "cheers",
            "thank*",
            "many thanks",
            "regards",
            "best regards",
            "kind regards",
            "sincerely",
            "best wishes",
            "bye",
            "goodbye",
            "see you",
            "take care",
            "talk soon",
            "have a good",
            "have a nice",
            "have a great",
        ],
    }
}

/// How many words `formula` takes at the start of `words`.
fn formula_length(words: &[String], formula: &str) -> Option<usize> {
    let mut length = 0;
    for expected in formula.split(' ') {
        let word = words.get(length)?;
        let found = match expected.strip_suffix('*') {
            Some(stem) => word.starts_with(stem),
            None => word == expected,
        };
        if !found {
            return None;
        }
        length += 1;
    }
    Some(length)
}

fn count_formula(words: &[String], formula: &str) -> usize {
    (0..words.len())
        .filter(|start| formula_length(&words[*start..], formula).is_some())
        .count()
}

/// A closing may go on with a name, as in "bonne soirée Julie".
const MAX_WORDS_AFTER_FORMULA: usize = 2;

/// "Merci de confirmer" asks for something, it closes nothing. "Merci
/// d'avance" does.
fn continues_as_sentence(words: &[String]) -> bool {
    words
        .first()
        .is_some_and(|word| matches!(word.as_str(), "de" | "d" | "pour" | "for" | "to"))
        && !words.starts_with(&["d", "avance"].map(String::from))
}

struct SpokenClosing<'a> {
    text: &'a str,
    formula: &'static str,
    on_its_own_line: bool,
}

/// The last words of the dictation, when a mark sets them apart and they
/// close the message.
fn spoken_closing<'a>(language: LanguageCode, transcript: &'a str) -> Option<SpokenClosing<'a>> {
    let is_mark = |ch: char| matches!(ch, '.' | ',' | ';' | '!' | '?' | '\n');
    let is_edge = |ch: char| is_mark(ch) || ch.is_whitespace();
    let said = transcript.trim_end_matches(is_edge);
    let (before, text) = said.split_at(said.rfind(is_mark)? + 1);
    // "jeudi, non attends, à demain" corrects a day.
    let corrects = split_at_last_self_correction(before)
        .is_some_and(|(_, after)| !after.trim_end_matches(is_edge).contains(is_mark));
    if corrects {
        return None;
    }
    let words = normalized_words(text);
    let formula = closings(language).iter().copied().find(|formula| {
        formula_length(&words, formula).is_some_and(|length| {
            let rest = &words[length..];
            rest.len() <= MAX_WORDS_AFTER_FORMULA && !continues_as_sentence(rest)
        })
    })?;
    let gap = &before[before.trim_end_matches(is_edge).len()..];
    Some(SpokenClosing {
        text: text.trim(),
        formula,
        on_its_own_line: gap.contains('\n'),
    })
}

/// Puts back a closing the model dropped.
fn restore_closing(
    rule: ClosingRule,
    language: LanguageCode,
    transcript: &str,
    answer: &str,
) -> Result<String, PolishRejection> {
    let transcript = apply_post_polish_formatters(transcript);
    let Some(closing) = spoken_closing(language, &transcript) else {
        return Ok(answer.to_string());
    };
    let said = normalized_words(&transcript);
    let answered = normalized_words(answer);
    if count_formula(&answered, closing.formula) >= count_formula(&said, closing.formula) {
        return Ok(answer.to_string());
    }
    let replaced = closings(language)
        .iter()
        .any(|formula| count_formula(&answered, formula) > count_formula(&said, formula));
    if replaced {
        return match rule {
            ClosingRule::Keep => Err(PolishRejection::ContentDropped),
            ClosingRule::KeepOrReplace => Ok(answer.to_string()),
        };
    }
    let answer = answer.trim_end();
    let ends_a_list = answer
        .lines()
        .next_back()
        .is_some_and(|line| line.trim_start().starts_with(['-', '•', '*']));
    let on_its_own_line = closing.on_its_own_line || ends_a_list;
    let separator = if on_its_own_line { '\n' } else { ' ' };
    let starts_sentence = on_its_own_line || answer.ends_with(['.', '!', '?']);
    let mut letters = closing.text.chars();
    let first: String = letters
        .next()
        .map(|first| {
            if starts_sentence {
                first.to_uppercase().collect()
            } else {
                first.to_string()
            }
        })
        .unwrap_or_default();
    Ok(format!("{answer}{separator}{first}{}.", letters.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repair(transcript: &str, answer: &str) -> Result<String, PolishRejection> {
        repair_answer(
            ClosingRule::KeepOrReplace,
            Some(LanguageCode::Fr),
            transcript,
            answer,
        )
    }

    /// AC1
    #[test]
    fn a_request_that_became_a_statement_is_refused() {
        for (said, answer) in [
            (
                "Demande à Julie si elle peut venir jeudi.",
                "Je demande à Julie si elle peut venir jeudi.",
            ),
            (
                "demandez à Julie si elle peut venir",
                "Je vais demander à Julie si elle peut venir.",
            ),
            (
                "Rappelle-moi ce soir, je serai là.",
                "Je vous rappelle ce soir, je serai là.",
            ),
            ("N'oublie pas le contrat.", "Je n'oublie pas le contrat."),
            ("Envoie le devis à Paul.", "J'envoie le devis à Paul."),
        ] {
            assert_eq!(
                repair(said, answer),
                Err(PolishRejection::ContentDropped),
                "{answer}"
            );
        }
    }

    /// AC6
    #[test]
    fn a_change_of_register_or_a_je_that_was_said_is_accepted() {
        for (said, answer) in [
            (
                "merci pour le fichier on se voit pour le point",
                "Je vous remercie pour le fichier. Je pourrai vous voir pour le point.",
            ),
            (
                "je demande à Julie si elle peut venir",
                "Je demande à Julie si elle peut venir.",
            ),
            (
                "désolé pour le retard de ce matin",
                "Je suis désolé pour le retard de ce matin.",
            ),
            (
                "suis en retard de dix minutes",
                "Je suis en retard de 10 minutes.",
            ),
            (
                "ouvre le dossier maintenant stp",
                "Ouvrez le dossier maintenant, s'il vous plaît.",
            ),
        ] {
            assert_eq!(repair(said, answer).as_deref(), Ok(answer));
        }
    }

    /// AC3
    #[test]
    fn noon_and_midnight_go_back_to_words() {
        for (said, answer, expected) in [
            ("avant midi", "Avant 12h00.", "Avant midi."),
            ("avant midi", "Avant 12h.", "Avant midi."),
            (
                "avant midi demain",
                "Avant 12 h demain.",
                "Avant midi demain.",
            ),
            ("vers midi", "Vers 12:00.", "Vers midi."),
            ("vers midi", "Vers 12 heures.", "Vers midi."),
            (
                "de midi à minuit et de huit heures à midi",
                "De 12h à 0h00 et de 8h à 12h.",
                "De midi à minuit et de 8h à midi.",
            ),
        ] {
            assert_eq!(repair(said, answer).as_deref(), Ok(expected), "{answer}");
        }
    }

    /// AC3
    #[test]
    fn noon_with_minutes_in_digits_is_refused() {
        for answer in ["Avant 12h30.", "Avant 12 h 30.", "Avant 12:30."] {
            assert_eq!(
                repair("avant midi et demi", answer),
                Err(PolishRejection::ContentDropped),
                "{answer}"
            );
        }
    }

    /// AC3
    #[test]
    fn a_length_of_time_never_becomes_noon_or_midnight() {
        for (said, answer) in [
            (
                "Réponse sous vingt-quatre heures, avant minuit.",
                "Réponse sous 24 heures, avant 0 h.",
            ),
            (
                "On travaille douze heures, jusqu'à midi.",
                "On travaille 12 heures, jusqu'à 12 h.",
            ),
        ] {
            assert_eq!(
                repair(said, answer),
                Err(PolishRejection::ContentDropped),
                "{answer}"
            );
        }
        assert_eq!(
            repair(
                "Réponse sous soixante-douze heures, avant midi.",
                "Réponse sous 72 heures, avant 12 h.",
            )
            .as_deref(),
            Ok("Réponse sous 72 heures, avant midi.")
        );
        let answer = "La réunion de 12 h 30 est déplacée à 15 h.";
        assert_eq!(
            repair(
                "la réunion de douze heures trente est déplacée à trois heures de l'après-midi",
                answer
            )
            .as_deref(),
            Ok(answer)
        );
    }

    #[test]
    fn hours_said_in_figures_and_a_corrected_noon_stay() {
        for (said, answer) in [
            ("à douze heures", "À 12h."),
            ("cet après-midi à douze heures", "Cet après-midi à 12h."),
            ("à midi non attends à quatorze heures", "À 14h."),
        ] {
            assert_eq!(repair(said, answer).as_deref(), Ok(answer));
        }
    }

    /// AC2
    #[test]
    fn a_dropped_closing_is_put_back() {
        for (said, answer, expected) in [
            (
                "La réunion est déplacée à jeudi, à la ligne, bisous.",
                "La réunion est déplacée à jeudi,\n.",
                "La réunion est déplacée à jeudi,\nBisous.",
            ),
            (
                "la réunion est déplacée à jeudi à la ligne gros bisous",
                "La réunion est déplacée à jeudi.",
                "La réunion est déplacée à jeudi.\nGros bisous.",
            ),
            (
                "Le dossier est prêt. Bonne soirée Julie !",
                "Le dossier est prêt.",
                "Le dossier est prêt. Bonne soirée Julie.",
            ),
            (
                "Merci pour le dossier, il est complet, merci.",
                "Merci pour le dossier, il est complet.",
                "Merci pour le dossier, il est complet. Merci.",
            ),
        ] {
            assert_eq!(repair(said, answer).as_deref(), Ok(expected));
        }
        assert_eq!(
            repair_answer(
                ClosingRule::Keep,
                Some(LanguageCode::En),
                "The meeting is on Thursday, new line, cheers.",
                "The meeting is on Thursday.",
            )
            .as_deref(),
            Ok("The meeting is on Thursday.\nCheers.")
        );
    }

    /// AC2, with the answer of Apple Intelligence for the first.
    #[test]
    fn thanks_in_advance_are_put_back() {
        let said = "Peux-tu m'envoyer le dossier avant jeudi, merci d'avance.";
        assert_eq!(
            repair(said, "- Peux-tu m'envoyer le dossier avant jeudi ?").as_deref(),
            Ok("- Peux-tu m'envoyer le dossier avant jeudi ?\nMerci d'avance.")
        );
        for answer in [
            "Pourriez-vous m'envoyer le dossier avant jeudi ? Merci par avance.",
            "Pourriez-vous m'envoyer le dossier avant jeudi ? Je vous remercie d'avance.",
        ] {
            assert_eq!(repair(said, answer).as_deref(), Ok(answer));
        }
    }

    /// AC2
    #[test]
    fn a_closing_is_no_part_of_the_last_list_item() {
        assert_eq!(
            repair(
                "la réunion est jeudi, il faut prévenir Paul, bisous.",
                "- La réunion est jeudi\n- Il faut prévenir Paul",
            )
            .as_deref(),
            Ok("- La réunion est jeudi\n- Il faut prévenir Paul\nBisous.")
        );
    }

    /// AC2
    #[test]
    fn only_the_email_style_may_replace_a_closing() {
        let said = "C'est fait. Bisous.";
        let answer = "C'est fait. Cordialement.";
        assert_eq!(repair(said, answer).as_deref(), Ok(answer));
        assert_eq!(
            repair_answer(ClosingRule::Keep, Some(LanguageCode::Fr), said, answer),
            Err(PolishRejection::ContentDropped)
        );
    }

    #[test]
    fn what_is_not_a_closing_is_not_added() {
        for (said, answer) in [
            (
                "On se voit jeudi, non attends, à demain.",
                "On se voit demain.",
            ),
            (
                "On se voit jeudi, non, attends, à demain.",
                "On se voit demain.",
            ),
            ("On se voit jeudi, avec Paul.", "On se voit jeudi."),
            (
                "Julie est absente aujourd'hui, elle sera là demain.",
                "Julie est absente aujourd'hui ; elle sera présente demain.",
            ),
            (
                "Le rapport est en retard, il sera bientôt prêt.",
                "Le rapport est en retard, mais il arrive sous peu.",
            ),
            (
                "Le devis est prêt, merci de confirmer.",
                "Le devis est prêt. Veuillez confirmer.",
            ),
            ("bisous", "Bisous."),
            ("Le dossier est prêt, bisous.", ""),
        ] {
            assert_eq!(repair(said, answer).as_deref(), Ok(answer));
        }
    }

    #[test]
    fn the_last_words_of_a_sentence_are_not_a_closing() {
        let answer = "The demo went well, they said goodbye.";
        assert_eq!(
            repair_answer(
                ClosingRule::KeepOrReplace,
                Some(LanguageCode::En),
                "the demo went well, they told us bye",
                answer,
            )
            .as_deref(),
            Ok(answer)
        );
    }
}
