//! Common French and English words, compiled in. The dictionary filter uses
//! them to tell an ordinary word from a recognition error. Both lists are
//! read whatever the language spoken: a dictation mixes the two, and a word
//! common in either is not a misheard name.
//!
//! Sources, licences and changes: `app/resources/lexicon/NOTICE.md`.

use std::cmp::Ordering;

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use super::learned_pair::is_protected_stopword;

/// One folded word per line, in byte order. Built by `scripts/build_lexicon.py`.
const FRENCH: &str = include_str!("../../resources/lexicon/common-words-fr.txt");
const ENGLISH: &str = include_str!("../../resources/lexicon/common-words-en.txt");

/// Whether `word` is an ordinary French or English word. A compound
/// ("rendez-vous", "server's") is one when each of its parts is.
pub(crate) fn is_common_word(word: &str) -> bool {
    let folded = fold(word);
    if is_listed(&folded) {
        return true;
    }
    let mut parts = folded
        .split(['\'', '-'])
        .filter(|part| part.chars().count() > 1)
        .peekable();
    folded.contains(['\'', '-']) && parts.peek().is_some() && parts.all(is_listed)
}

fn is_listed(folded: &str) -> bool {
    is_protected_stopword(folded) || contains(FRENCH, folded) || contains(ENGLISH, folded)
}

/// The form the lists are stored in: lowercase, no accent, ligatures spelled
/// out. Must stay the fold of `scripts/build_lexicon.py`.
pub(super) fn fold(word: &str) -> String {
    let mut folded = String::with_capacity(word.len());
    for c in word.nfd().filter(|c| !is_combining_mark(*c)) {
        match c {
            'œ' | 'Œ' => folded.push_str("oe"),
            'æ' | 'Æ' => folded.push_str("ae"),
            '’' => folded.push('\''),
            other => folded.extend(other.to_lowercase()),
        }
    }
    folded
}

/// Binary search over the lines of `list`, without an index to build or keep.
fn contains(list: &str, word: &str) -> bool {
    let bytes = list.as_bytes();
    let (mut low, mut high) = (0, bytes.len());
    while low < high {
        let middle = low + (high - low) / 2;
        let start = bytes[..middle]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |newline| newline + 1);
        let end = bytes[start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |newline| start + newline);
        match bytes[start..end].cmp(word.as_bytes()) {
            Ordering::Equal => return true,
            Ordering::Less => low = end + 1,
            Ordering::Greater => high = start,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_word_is_found_and_the_lists_are_in_byte_order() {
        for list in [FRENCH, ENGLISH] {
            let words: Vec<&str> = list.lines().collect();
            assert!(
                words
                    .windows(2)
                    .all(|pair| pair[0].as_bytes() < pair[1].as_bytes()),
                "the list must be sorted and without duplicates"
            );
            let missing: Vec<&&str> = words.iter().filter(|word| !contains(list, word)).collect();
            assert!(missing.is_empty(), "not found: {missing:?}");
            for absent in ["", "a'", "zzzzzz", "kubernetes"] {
                assert!(!contains(list, absent), "{absent:?}");
            }
        }
    }

    #[test]
    fn the_embedded_lists_stay_small() {
        assert!(
            FRENCH.len() + ENGLISH.len() < 1_100_000,
            "{} + {} bytes",
            FRENCH.len(),
            ENGLISH.len()
        );
    }

    #[test]
    fn ordinary_words_of_both_languages_are_common_whatever_their_case_and_accents() {
        for word in [
            "matin",
            "Déploie",
            "antérieur",
            "CŒUR",
            "cloud",
            "Friday",
            "rendez-vous",
            "server's",
            "aujourd'hui",
            "aujourd’hui",
            "don't",
            "dans",
        ] {
            assert!(is_common_word(word), "{word}");
        }
    }

    #[test]
    fn names_and_misspellings_are_not_common() {
        for word in [
            "Damien",
            "Damian",
            "Kubernetis",
            "GitHub",
            "Olama",
            "Antropic",
            "Delfine",
            "olama-kubernetis",
            "x-y",
        ] {
            assert!(!is_common_word(word), "{word}");
        }
    }
}
