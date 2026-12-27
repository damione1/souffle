//! Tells a rewrite of the dictation from an answer to it. A small model obeys a
//! dictated "write a poem" whatever its instructions say, so the words of the
//! answer are compared with the words that were said.

use strsim::normalized_levenshtein;

use super::PolishRejection;
use super::dictation_language::{OpeningWord, opening_word};
use super::polish::{
    gains_negation, is_filler_word, normalized_words, starts_with_self_correction,
};
use super::polish_polarity::{flips_negation, says_nobody};
use crate::filter::learned_pair::PHONETIC_SIMILARITY_FLOOR;
use crate::lid::LanguageCode;

/// How far a shipped style may move away from the words of the dictation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Latitude {
    /// Repairs words, keeps the wording.
    Correct,
    /// May rephrase.
    Rephrase,
}

impl Latitude {
    /// New words an answer may have, whatever its length.
    const FEW: usize = 2;

    fn allows_new_words(self, new: usize, answered: usize) -> bool {
        let percent = match self {
            Self::Correct => 33,
            Self::Rephrase => 60,
        };
        new <= Self::FEW || new * 100 <= answered * percent
    }

    /// New words that stand for no word of the dictation: a greeting may be
    /// one, a list of ingredients is not.
    fn additions(self) -> usize {
        match self {
            Self::Correct => 1,
            Self::Rephrase => 2,
        }
    }
}

/// Shorter words are mostly grammar, which any two texts share.
const MIN_CONTENT_LETTERS: usize = 4;

fn is_content(word: &str) -> bool {
    word.chars().count() >= MIN_CONTENT_LETTERS && !is_filler_word(word)
}

/// Whether numbers were written in digits, as the instructions ask. Those that
/// were spelled are not lost then.
pub(super) fn has_digits(words: &[String]) -> bool {
    words
        .iter()
        .any(|word| word.starts_with(|ch: char| ch.is_ascii_digit()))
}

/// French and English numbers. "Un" and "une" are mostly articles.
pub(super) fn is_spelled_number(word: &str) -> bool {
    matches!(
        word,
        "zero"
            | "deux"
            | "trois"
            | "quatre"
            | "cinq"
            | "six"
            | "sept"
            | "huit"
            | "neuf"
            | "dix"
            | "onze"
            | "douze"
            | "treize"
            | "quatorze"
            | "quinze"
            | "seize"
            | "vingt"
            | "vingts"
            | "trente"
            | "quarante"
            | "cinquante"
            | "soixante"
            | "septante"
            | "huitante"
            | "octante"
            | "nonante"
            | "cent"
            | "cents"
            | "mille"
            | "one"
            | "two"
            | "three"
            | "four"
            | "five"
            | "seven"
            | "eight"
            | "nine"
            | "ten"
            | "eleven"
            | "twelve"
            | "thirteen"
            | "fourteen"
            | "fifteen"
            | "sixteen"
            | "seventeen"
            | "eighteen"
            | "nineteen"
            | "twenty"
            | "thirty"
            | "forty"
            | "fifty"
            | "sixty"
            | "seventy"
            | "eighty"
            | "ninety"
            | "hundred"
            | "thousand"
    )
}

/// `word`, another form of it, or the way it was heard: "GitHub" is among
/// "guite hub".
pub(super) fn is_among(word: &str, words: &[String]) -> bool {
    if words.iter().any(|other| other == word) {
        return true;
    }
    let is_near = |heard: &str| {
        is_content(heard) && normalized_levenshtein(word, heard) >= PHONETIC_SIMILARITY_FLOOR
    };
    is_content(word)
        && (words.iter().any(|heard| is_near(heard))
            || words.windows(2).any(|pair| is_near(&pair.concat())))
}

/// What was said after the last "no wait": the rest may have been taken back.
fn words_that_stand(said: &[String]) -> &[String] {
    (0..said.len())
        .rev()
        .find(|start| starts_with_self_correction(&said[*start..]))
        .map_or(said, |start| &said[start + 2..])
}

/// Refuses an answer that replies to the dictation, or carries it out.
pub(super) fn check_is_rewrite(
    latitude: Latitude,
    language: LanguageCode,
    transcript: &str,
    answer: &str,
) -> Result<(), PolishRejection> {
    let said = normalized_words(transcript);
    let answered = normalized_words(answer);
    if answered.is_empty() {
        return Ok(());
    }
    if language == LanguageCode::Fr && said != answered && flips_negation(transcript, answer) {
        return Err(PolishRejection::ContentDropped);
    }
    let is_rewrite = keeps_opening(
        latitude,
        language,
        transcript,
        &said,
        answer,
        &answered,
        opening_word,
    ) && (said == answered
        || (keeps_the_words(&said, &answered)
            && adds_little(latitude, &said, &answered)
            && keeps_question_and_polarity(language, transcript, &said, answer, &answered)));
    if is_rewrite {
        Ok(())
    } else {
        Err(PolishRejection::NotARewrite)
    }
}

fn keeps_the_words(said: &[String], answered: &[String]) -> bool {
    let in_digits = has_digits(answered);
    let content: Vec<&String> = words_that_stand(said)
        .iter()
        .filter(|word| is_content(word) && !(in_digits && is_spelled_number(word)))
        .collect();
    let kept = content
        .iter()
        .filter(|word| is_among(word, answered))
        .count();
    kept * 2 >= content.len()
}

fn adds_little(latitude: Latitude, said: &[String], answered: &[String]) -> bool {
    let content = answered.iter().filter(|word| is_content(word));
    let (total, new) = content.fold((0, 0), |(total, new), word| {
        (total + 1, new + usize::from(!is_among(word, said)))
    });
    let replaced = said.iter().filter(|word| !is_among(word, answered)).count();
    latitude.allows_new_words(new, total) && new <= replaced + latitude.additions()
}

/// A question that became a statement was answered, and a "not" nobody said is
/// a refusal.
fn keeps_question_and_polarity(
    language: LanguageCode,
    transcript: &str,
    said: &[String],
    answer: &str,
    answered: &[String],
) -> bool {
    let answers_question = transcript.contains('?') && !answer.contains('?');
    let says_nobody = language == LanguageCode::Fr && says_nobody(transcript);
    !answers_question && (says_nobody || !gains_negation(said, answered))
}

/// A request opens on its verb: "Résume" is neither "Veuillez résumer" nor
/// "Je demande", and "Traduis" is not "Traduce".
fn keeps_opening(
    latitude: Latitude,
    language: LanguageCode,
    transcript: &str,
    said: &[String],
    answer: &str,
    answered: &[String],
    read: impl Fn(LanguageCode, &str) -> Option<OpeningWord>,
) -> bool {
    let (Some(opening), Some(new_opening)) = (said.first(), answered.first()) else {
        return true;
    };
    // What opened the dictation may have been taken back.
    if words_that_stand(said).len() < said.len() {
        return true;
    }
    let keeps_wording = match latitude {
        Latitude::Correct => true,
        Latitude::Rephrase => false,
    };
    let is_thanks = |word: &String| word.starts_with("remerci");
    let is_kept = is_among(opening, answered)
        || (!keeps_wording && opening == "merci" && answered.iter().any(is_thanks));
    if keeps_wording && is_kept && is_content(new_opening) && !is_among(new_opening, said) {
        return false;
    }
    let is_speaker = |word: &String| matches!(word.as_str(), "je" | "j");
    if language == LanguageCode::Fr
        && !is_kept
        && is_speaker(new_opening)
        && !said.iter().any(is_speaker)
    {
        return false;
    }
    let Some(spoken) = read(language, transcript).filter(|word| word.is_verb != Some(false)) else {
        return true;
    };
    if spoken.is_verb == Some(true) && keeps_wording && !is_kept && said.contains(new_opening) {
        return false;
    }
    read(language, answer).is_none_or(|written| {
        !is_among(new_opening, std::slice::from_ref(opening)) || is_form_of(&spoken, &written)
    })
}

/// Whether `written` is `spoken` in another spelling or conjugation. Only a
/// verb the system knows can tell: its dictionary form is then another word.
/// Without the system's data only the accent that makes a noun of the verb is
/// refused, "Résume" turned into "Résumé".
fn is_form_of(spoken: &OpeningWord, written: &OpeningWord) -> bool {
    if spoken.text == written.text {
        return true;
    }
    if spoken.text.ends_with('e') && written.text.ends_with('é') {
        return false;
    }
    match &spoken.lemma {
        Some(lemma) if *lemma != spoken.text => written.lemma.as_ref() == Some(lemma),
        Some(_) | None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::{Latitude, OpeningWord, keeps_opening, normalized_words};
    use crate::lid::LanguageCode;

    #[test]
    fn without_grammar_data_only_a_final_accent_is_refused() {
        let without_data = |_: LanguageCode, text: &str| {
            Some(OpeningWord {
                text: text.split(' ').next()?.to_lowercase(),
                is_verb: None,
                lemma: None,
            })
        };
        for (text, answer, kept) in [
            ("Résume ce texte.", "Résumé ce texte.", false),
            ("Résume ce texte.", "Résume ce texte.", true),
            ("Resume ce texte.", "Résume ce texte.", true),
            ("Demandes à Paul.", "Demande à Paul.", true),
            ("Meme si je viens.", "Même si je viens.", true),
            ("Marche de Noël.", "Marché de Noël.", false),
            ("Traduis ce texte.", "Traduce ce texte.", true),
            ("Propose un titre.", "Un titre.", true),
        ] {
            assert_eq!(
                keeps_opening(
                    Latitude::Correct,
                    LanguageCode::Fr,
                    text,
                    &normalized_words(text),
                    answer,
                    &normalized_words(answer),
                    without_data,
                ),
                kept,
                "{text} {answer}"
            );
        }
    }
}
