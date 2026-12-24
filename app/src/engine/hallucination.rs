//! Text filter for the credits and sign-offs speech decoders invent on
//! silence. Shared by the batch engines (Whisper, Parakeet and Cohere).
//!
//! The models were trained on subtitled video, so a window that ends in
//! silence tends to be completed with a subtitle credit or a video sign-off.
//! Matching is anchored on whole segments and whole trailing sentences, never
//! on a substring, so speech that merely mentions one of these words is kept.

use super::TranscriptionSegment;

/// Short thanks. People say them alone and the decoder invents them on noise:
/// only its own certainty tells which.
const THANKS: &[&str] = &["thank you", "thank you thank you", "merci"];

/// Subtitle author names. Dropped only when they are the entire segment: in a
/// sentence they are what someone talks about.
const SUBTITLE_AUTHORS: &[&str] = &["amara", "amara org"];

/// Probability of its first word from which a thanks alone was heard. Invented
/// on noise, the first word is one guess among many: up to 0.70 measured on
/// Large V3 Turbo. Spoken in the decoding language without noise, at a normal
/// or a low voice, it is at least 0.81.
const HEARD_WORD_PROBABILITY: f32 = 0.75;

/// Whether the decoder heard the first word of a segment or guessed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FirstWord {
    Heard,
    Guessed,
}

impl FirstWord {
    /// `None` when the decoder gave no word a probability.
    pub fn from_probability(probability: Option<f32>) -> Self {
        if probability.is_some_and(|probability| probability >= HEARD_WORD_PROBABILITY) {
            Self::Heard
        } else {
            Self::Guessed
        }
    }
}

/// Openings of an attribution. A sentence starting with one of these is a
/// credit only when it then names [`ATTRIBUTION_SOURCE`] or holds a name of at
/// most [`MAX_ATTRIBUTION_NAME_WORDS`] words: "Translated by hand, it took
/// two days." is speech. Both spellings of an accented opening are listed
/// because the key keeps accents.
const ATTRIBUTION_OPENINGS: &[&str] = &[
    "sous titres réalisés par",
    "sous titres realises par",
    "subtitles by",
    "subtitles made by",
    "captions by",
    "transcribed by",
    "translated by",
];

const ATTRIBUTION_SOURCE: &str = "amara org";

const MAX_ATTRIBUTION_NAME_WORDS: usize = 2;

/// Video sign-offs. Credits only when alone or when what follows names a
/// video or a channel: followed by anything else they are speech ("Merci
/// d'avoir regardé mon document").
const VIDEO_SIGN_OFFS: &[&str] = &[
    "merci d avoir regardé",
    "merci d avoir regarde",
    "thanks for watching",
    "thank you for watching",
    "please subscribe",
    "like and subscribe",
];

const VIDEO_WORDS: &[&str] = &[
    "vidéo", "video", "vidéos", "videos", "chaîne", "chaine", "channel",
];

/// Invented credits are short. A longer sentence is treated as real speech.
const MAX_CREDIT_WORDS: usize = 12;

/// Full credit forms, matched word for word: as a whole sentence, or at the
/// end of a segment without punctuation in front of them provided they start
/// with a capital letter. `#` stands for a number. A sentence that merely
/// starts with "Sous-titrage" or "Radio-Canada" is speech.
const KNOWN_CREDITS: &[&str] = &[
    "sous titrage société radio canada",
    "sous titrage societe radio canada",
    "sous titrage radio canada",
    "sous titrage st #",
    "sous titrage fr #",
    "sous titres réalisés par la communauté d amara org",
    "sous titres réalisés par amara org",
    "merci d avoir regardé cette vidéo",
    "thanks for watching",
    "thank you for watching",
    "please subscribe",
    "subtitles by the amara org community",
];

/// Lowercase alphanumeric words with the byte offset where each starts.
/// Accents are kept; punctuation and spacing are word separators.
fn words(text: &str) -> Vec<(usize, String)> {
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut in_word = false;
    for (index, ch) in text.char_indices() {
        if ch.is_alphanumeric() {
            if !in_word {
                out.push((index, String::new()));
                in_word = true;
            }
            if let Some((_, word)) = out.last_mut() {
                word.extend(ch.to_lowercase());
            }
        } else {
            in_word = false;
        }
    }
    out
}

fn key(text: &str) -> String {
    words(text)
        .into_iter()
        .map(|(_, word)| word)
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_video_sign_off(key: &str, phrase: &str) -> bool {
    key.strip_prefix(phrase).is_some_and(|rest| {
        rest.is_empty()
            || (rest.starts_with(' ') && rest.split(' ').any(|word| VIDEO_WORDS.contains(&word)))
    })
}

fn word_matches(word: &str, expected: &str) -> bool {
    if expected == "#" {
        word.chars().all(|c| c.is_ascii_digit())
    } else {
        word == expected
    }
}

fn is_known_credit(key: &str) -> bool {
    // Alone only: at the end of a sentence it is where something was found.
    key == ATTRIBUTION_SOURCE
        || KNOWN_CREDITS.iter().any(|credit| {
            let mut expected = credit.split(' ');
            let mut words = key.split(' ');
            loop {
                match (words.next(), expected.next()) {
                    (Some(word), Some(expected)) if word_matches(word, expected) => {}
                    (None, None) => return true,
                    _ => return false,
                }
            }
        })
}

fn is_attribution(key: &str) -> bool {
    ATTRIBUTION_OPENINGS.iter().any(|opening| {
        key.strip_prefix(opening).is_some_and(|rest| {
            rest.is_empty()
                || (rest.starts_with(' ')
                    && (rest.split_whitespace().count() <= MAX_ATTRIBUTION_NAME_WORDS
                        || format!("{rest} ").contains(&format!(" {ATTRIBUTION_SOURCE} "))))
        })
    })
}

/// Whether one sentence, given as its key, is an invented credit.
fn is_credit(key: &str) -> bool {
    key.split(' ').count() <= MAX_CREDIT_WORDS
        && (is_known_credit(key)
            || is_attribution(key)
            || VIDEO_SIGN_OFFS
                .iter()
                .any(|phrase| is_video_sign_off(key, phrase)))
}

/// Whether a segment that is alone in its window was invented.
fn is_invented_alone(text: &str, first_word: FirstWord) -> bool {
    let key = key(text);
    SUBTITLE_AUTHORS.contains(&key.as_str())
        || (THANKS.contains(&key.as_str()) && first_word == FirstWord::Guessed)
}

/// Byte offset where the last sentence of `text` starts, when it has more
/// than one. A terminator only ends a sentence when whitespace follows, so
/// "Amara.org" stays in one piece.
fn last_sentence_start(text: &str) -> Option<usize> {
    let body = text.trim_end();
    let mut start = None;
    let mut after_terminator = false;
    for (index, ch) in body.char_indices() {
        if after_terminator && ch.is_whitespace() {
            start = Some(index);
        }
        after_terminator = matches!(ch, '.' | '!' | '?' | '…');
    }
    start
}

/// Byte offset of a known credit closing `text` without sentence punctuation
/// in front of it. The capital letter requirement keeps a spoken mention in
/// the middle of a sentence.
fn unpunctuated_credit_start(text: &str) -> Option<usize> {
    let words = words(text);
    KNOWN_CREDITS.iter().find_map(|credit| {
        let credit: Vec<&str> = credit.split(' ').collect();
        let first = words.len().checked_sub(credit.len())?;
        let matches = words[first..]
            .iter()
            .zip(&credit)
            .all(|((_, word), expected)| word_matches(word, expected));
        let start = words[first].0;
        let capitalised = text[start..].chars().next().is_some_and(char::is_uppercase);
        (matches && capitalised).then_some(start)
    })
}

/// Remove invented credits from one decoded segment. `None` means nothing
/// but credits was decoded.
fn strip_credits(text: &str) -> Option<String> {
    let mut kept = text.trim_end();
    loop {
        let cut = match last_sentence_start(kept) {
            Some(start) if is_credit(&key(&kept[start..])) => start,
            _ => match unpunctuated_credit_start(kept) {
                Some(start) => start,
                None => break,
            },
        };
        kept = kept[..cut].trim_end_matches(|c: char| c.is_whitespace() || c == ',' || c == '-');
    }
    let kept_key = key(kept);
    // Several sentences left: the last one is speech, so the segment stays.
    let single_sentence = last_sentence_start(kept).is_none();
    if kept_key.is_empty() || (single_sentence && is_credit(&kept_key)) {
        return None;
    }
    Some(if kept.len() == text.trim_end().len() {
        text.to_string()
    } else {
        kept.to_string()
    })
}

fn without_credits(mut segment: TranscriptionSegment) -> Option<TranscriptionSegment> {
    segment.text = strip_credits(&segment.text)?;
    Some(segment)
}

/// Remove the credits from every segment of one decoded window.
pub(super) fn drop_credits(segments: Vec<TranscriptionSegment>) -> Vec<TranscriptionSegment> {
    segments.into_iter().filter_map(without_credits).collect()
}

/// Clean one window decoded by Whisper, which answers noise with a thanks. Next
/// to other words a thanks is ordinary speech, so guessed ones are dropped only
/// when nothing else was decoded in the window.
pub(super) fn drop_hallucinations(
    decoded: Vec<(TranscriptionSegment, FirstWord)>,
) -> Vec<TranscriptionSegment> {
    let kept: Vec<_> = decoded
        .into_iter()
        .filter_map(|(segment, first_word)| Some((without_credits(segment)?, first_word)))
        .collect();
    if kept
        .iter()
        .all(|(segment, first_word)| is_invented_alone(&segment.text, *first_word))
    {
        return Vec::new();
    }
    kept.into_iter().map(|(segment, _)| segment).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(text: &str) -> TranscriptionSegment {
        TranscriptionSegment {
            text: text.into(),
            start_time: 0.0,
            end_time: 1.0,
            is_final: true,
            language: Some("fr".into()),
            confidence: Some(0.9),
            speaker: None,
        }
    }

    /// Texts left from a window whose segments all start with `first_word`.
    fn window(texts: &[&str], first_word: FirstWord) -> Vec<String> {
        drop_hallucinations(
            texts
                .iter()
                .map(|text| (segment(text), first_word))
                .collect(),
        )
        .into_iter()
        .map(|segment| segment.text)
        .collect()
    }

    /// Text left from a window that decoded to this single segment, on a guess.
    fn strip_hallucination(text: &str) -> Option<String> {
        window(&[text], FirstWord::Guessed).pop()
    }

    const CREDITS: &[&str] = &[
        "Sous-titrage Société Radio-Canada",
        "Sous-titrage Radio-Canada",
        "Sous-titrage ST' 501",
        "Sous-titres réalisés par la communauté d'Amara.org",
        "Sous-titres réalisés par Amara.org",
        "Merci d'avoir regardé cette vidéo",
        "Merci d'avoir regardé cette vidéo !",
        "Thanks for watching",
        "Thanks for watching!",
        "Thank you for watching",
        "Thank you for watching.",
        "Please subscribe",
        "Subtitles by the Amara.org community",
        "Subtitles made by the Amara.org community",
        "Sous-titrage FR 2021",
        "Transcribed by ESO",
        "Transcribed by ...",
        "Translated by Releska.",
        "Captions by GetTranscribed",
        "Amara.org",
    ];

    const REAL_SPEECH: &[&str] = &[
        "J'ai parlé à Amara hier",
        "Merci beaucoup à toute l'équipe",
        "Les sous-titres sont prêts",
        "I spoke to Amara yesterday",
        "Thank you for the update.",
        "Please thank you later today",
        "The subtitles are ready",
        "Thank you for joining the call.",
        "On en reparle demain. Merci.",
        "J'ai écouté l'émission sur Radio-Canada hier soir.",
        "Radio-Canada a annoncé ça.",
        "Radio-Canada en parle. C'est intéressant.",
        "Sous-titres en anglais, s'il vous plaît.",
        "Sous-titrage et doublage sont prévus pour mars.",
        "Sous-titrage Radio-Canada en retard.",
        "Translated by hand, it took two days.",
        "Captions by default are off.",
        "Transcribed by the intern last week.",
        "Subtitles by default are in English.",
        "Je l'ai trouvé sur Amara.org.",
        "The file is on Amara.org",
    ];

    #[test]
    fn whole_segment_credits_are_dropped() {
        for text in CREDITS {
            assert_eq!(strip_hallucination(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_thanks_alone_is_kept_when_its_first_word_was_heard() {
        for text in ["Merci.", " Merci !", "Thank you.", "Thank you. Thank you."] {
            assert_eq!(window(&[text], FirstWord::Heard), [text]);
        }
        assert_eq!(
            window(&["Merci.", "Sous-titrage Radio-Canada"], FirstWord::Heard),
            ["Merci."]
        );
    }

    #[test]
    fn a_heard_first_word_does_not_save_a_credit() {
        for text in CREDITS.iter().chain(&["Amara", " Amara.org"]) {
            assert!(window(&[text], FirstWord::Heard).is_empty(), "{text:?}");
        }
    }

    #[test]
    fn a_first_word_is_heard_from_the_measured_probability_up() {
        for (probability, expected) in [
            (Some(0.79), FirstWord::Heard),
            (Some(0.75), FirstWord::Heard),
            (Some(0.70), FirstWord::Guessed),
            (Some(f32::NAN), FirstWord::Guessed),
            (None, FirstWord::Guessed),
        ] {
            assert_eq!(FirstWord::from_probability(probability), expected);
        }
    }

    #[test]
    fn whole_segment_sign_offs_are_dropped() {
        for text in [
            "Thank you.",
            "Thank you. Thank you.",
            ". . Thank you.",
            "Merci.",
            " Amara.org",
        ] {
            assert_eq!(strip_hallucination(text), None, "{text:?}");
        }
    }

    #[test]
    fn real_speech_is_returned_unchanged() {
        for text in REAL_SPEECH {
            assert_eq!(
                strip_hallucination(text).as_deref(),
                Some(*text),
                "{text:?}"
            );
        }
    }

    #[test]
    fn credit_after_a_sentence_is_stripped_and_the_sentence_kept() {
        for credit in CREDITS {
            let text = format!(" Je termine le rapport ce soir. {credit}");
            assert_eq!(
                strip_hallucination(&text).as_deref(),
                Some(" Je termine le rapport ce soir."),
                "{text:?}"
            );
        }
    }

    #[test]
    fn real_speech_after_a_sentence_is_kept() {
        for speech in REAL_SPEECH {
            let text = format!("Je termine le rapport ce soir. {speech}");
            assert_eq!(
                strip_hallucination(&text).as_deref(),
                Some(text.as_str()),
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_credit_is_judged_sentence_by_sentence() {
        let text = "Radio-Canada en parle. Sous-titrage Société Radio-Canada";
        assert_eq!(
            strip_hallucination(text).as_deref(),
            Some("Radio-Canada en parle.")
        );
        let text = "Translated by hand. It took two days.";
        assert_eq!(strip_hallucination(text).as_deref(), Some(text));
    }

    #[test]
    fn repeated_trailing_credits_are_all_stripped() {
        assert_eq!(
            strip_hallucination(
                "On se voit lundi ! Sous-titrage Société Radio-Canada. Merci d'avoir regardé cette vidéo."
            )
            .as_deref(),
            Some("On se voit lundi !")
        );
    }

    #[test]
    fn known_credit_without_punctuation_in_front_is_stripped() {
        assert_eq!(
            strip_hallucination("Je termine le rapport ce soir Sous-titrage Société Radio-Canada")
                .as_deref(),
            Some("Je termine le rapport ce soir")
        );
        assert_eq!(
            strip_hallucination("See you on Monday, Thanks for watching!").as_deref(),
            Some("See you on Monday")
        );
        assert_eq!(
            strip_hallucination("Je termine le rapport ce soir Sous-titrage ST' 501").as_deref(),
            Some("Je termine le rapport ce soir")
        );
    }

    #[test]
    fn credit_words_inside_a_sentence_are_kept() {
        for text in [
            "Le sous-titrage Radio-Canada est en retard",
            "Je lui ai dit thanks for watching",
            "Il faut vérifier le sous-titrage société Radio-Canada",
            "Hier, Radio-Canada a diffusé le reportage. Je l'ai trouvé très bien.",
        ] {
            assert_eq!(strip_hallucination(text).as_deref(), Some(text), "{text:?}");
        }
    }

    #[test]
    fn video_sign_off_about_something_else_is_speech() {
        for text in [
            "Merci d'avoir regardé mon document.",
            "Bien reçu. Merci d'avoir regardé le dossier.",
            "Thank you for watching the kids.",
            "Thanks for watching the dog this weekend.",
            "Please subscribe me to the list.",
        ] {
            assert_eq!(strip_hallucination(text).as_deref(), Some(text), "{text:?}");
        }
        for text in [
            "Merci d'avoir regardé la vidéo",
            "Thanks for watching this video!",
            "Please subscribe to my channel.",
        ] {
            assert_eq!(strip_hallucination(text), None, "{text:?}");
        }
    }

    #[test]
    fn long_sentence_starting_with_a_credit_word_is_kept() {
        let text = "Radio-Canada a annoncé hier soir que le budget de la culture serait réduit de moitié dès janvier.";
        assert_eq!(strip_hallucination(text).as_deref(), Some(text));
    }

    #[test]
    fn segment_made_of_several_credits_is_dropped() {
        assert_eq!(
            strip_hallucination(
                "Sous-titrage FR 2021. Merci d'avoir regardé cette vidéo. Thanks for watching!"
            ),
            None
        );
    }

    #[test]
    fn sign_off_segment_next_to_speech_is_kept() {
        assert_eq!(
            window(&["On en reparle demain.", "Merci."], FirstWord::Guessed),
            ["On en reparle demain.", "Merci."]
        );
    }

    #[test]
    fn window_of_sign_off_segments_only_is_dropped() {
        for texts in [
            &["Thank you.", "Thank you."][..],
            &["Merci.", "Sous-titrage Radio-Canada"],
            &[],
        ] {
            assert!(window(texts, FirstWord::Guessed).is_empty(), "{texts:?}");
        }
    }

    #[test]
    fn every_segment_of_a_window_is_filtered() {
        assert_eq!(
            window(
                &[
                    "Bonjour à tous.",
                    "Sous-titrage Société Radio-Canada",
                    "On commence. Sous-titrage Radio-Canada",
                ],
                FirstWord::Guessed
            ),
            ["Bonjour à tous.", "On commence."]
        );
    }
}
