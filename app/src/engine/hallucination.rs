//! Text filter for the credits and sign-offs speech decoders invent on
//! silence. Shared by the batch engines (Whisper and Parakeet).
//!
//! The models were trained on subtitled video, so a window that ends in
//! silence tends to be completed with a subtitle credit or a video sign-off.
//! Matching is anchored on whole segments and whole trailing sentences, never
//! on a substring, so speech that merely mentions one of these words is kept.

use super::TranscriptionSegment;

/// Short sign-offs. Dropped only when they are the entire segment: as the
/// tail of a longer segment they are ordinary speech ("... merci.").
const SIGN_OFFS: &[&str] = &[
    "thank you",
    "thank you thank you",
    "merci",
    "amara",
    "amara org",
];

/// A segment or trailing sentence starting with one of these is a credit.
/// Both spellings of an accented prefix are listed because the key keeps
/// accents.
const CREDIT_PREFIXES: &[&str] = &[
    "sous titrage",
    "sous titres",
    "subtitles by",
    "subtitles made",
    "captions by",
    "transcribed by",
    "translated by",
    "amara org",
    "radio canada",
];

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

/// Invented credits are short. A longer sentence that happens to start with
/// one of the prefixes is treated as real speech.
const MAX_CREDIT_WORDS: usize = 12;

/// Credits recognised at the end of a segment even without punctuation in
/// front of them, provided they start with a capital letter.
const KNOWN_CREDITS: &[&str] = &[
    "sous titrage société radio canada",
    "sous titrage radio canada",
    "sous titrage st 501",
    "sous titres réalisés par la communauté d amara org",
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

fn starts_with_words(key: &str, prefix: &str) -> bool {
    key.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

fn is_video_sign_off(key: &str, phrase: &str) -> bool {
    key.strip_prefix(phrase).is_some_and(|rest| {
        rest.is_empty()
            || (rest.starts_with(' ') && rest.split(' ').any(|word| VIDEO_WORDS.contains(&word)))
    })
}

fn is_credit(key: &str) -> bool {
    key.split(' ').count() <= MAX_CREDIT_WORDS
        && (CREDIT_PREFIXES
            .iter()
            .any(|prefix| starts_with_words(key, prefix))
            || VIDEO_SIGN_OFFS
                .iter()
                .any(|phrase| is_video_sign_off(key, phrase)))
}

fn is_sign_off(text: &str) -> bool {
    SIGN_OFFS.contains(&key(text).as_str())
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
            .all(|((_, word), expected)| word == *expected);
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
    if kept_key.is_empty() || is_credit(&kept_key) {
        return None;
    }
    Some(if kept.len() == text.trim_end().len() {
        text.to_string()
    } else {
        kept.to_string()
    })
}

/// Clean one decoded window. Credits are removed from every segment. A short
/// sign-off is ordinary speech next to other words, so sign-off segments are
/// dropped only when nothing else was decoded in the window.
pub(super) fn drop_hallucinations(
    segments: Vec<TranscriptionSegment>,
) -> Vec<TranscriptionSegment> {
    let kept: Vec<TranscriptionSegment> = segments
        .into_iter()
        .filter_map(|mut segment| {
            segment.text = strip_credits(&segment.text)?;
            Some(segment)
        })
        .collect();
    if kept.iter().all(|segment| is_sign_off(&segment.text)) {
        return Vec::new();
    }
    kept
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

    /// Text left from a window that decoded to this single segment.
    fn strip_hallucination(text: &str) -> Option<String> {
        drop_hallucinations(vec![segment(text)])
            .pop()
            .map(|segment| segment.text)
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
    ];

    #[test]
    fn whole_segment_credits_are_dropped() {
        for text in CREDITS {
            assert_eq!(strip_hallucination(text), None, "{text:?}");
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
        let kept = drop_hallucinations(vec![segment("On en reparle demain."), segment("Merci.")]);
        let texts: Vec<&str> = kept.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["On en reparle demain.", "Merci."]);
    }

    #[test]
    fn window_of_sign_off_segments_only_is_dropped() {
        assert!(drop_hallucinations(vec![segment("Thank you."), segment("Thank you.")]).is_empty());
        assert!(
            drop_hallucinations(vec![
                segment("Merci."),
                segment("Sous-titrage Radio-Canada")
            ])
            .is_empty()
        );
        assert!(drop_hallucinations(Vec::new()).is_empty());
    }

    #[test]
    fn every_segment_of_a_window_is_filtered() {
        let kept = drop_hallucinations(vec![
            segment("Bonjour à tous."),
            segment("Sous-titrage Société Radio-Canada"),
            segment("On commence. Sous-titrage Radio-Canada"),
        ]);
        let texts: Vec<&str> = kept.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["Bonjour à tous.", "On commence."]);
    }
}
