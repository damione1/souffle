//! Finds the words a user fixed in a pasted dictation by comparing two
//! readings of the whole field it was pasted into.

use std::collections::HashSet;

use super::learned_pair::{MAX_LEARNED_PAIRS, WordPlace, is_placed_pair_acceptable};
use super::session_terms::{SessionCorrection, tokenize_words};
use super::text_dictionary::elision_len;

/// Longest stretch compared word by word, on either side. A field reworked
/// further than that no longer tells which word replaced which.
const MAX_COMPARED_WORDS: usize = 400;

/// The words the engine produced. A pasted word that is not one of them comes
/// from the rewrite or a snippet, and correcting it teaches nothing about
/// what the engine mishears.
pub struct HeardWords(HashSet<String>);

impl HeardWords {
    pub fn new(heard: &str) -> Self {
        let mut words = HashSet::new();
        for word in tokenize_words(heard) {
            let word = word.to_lowercase();
            words.insert(word[elision_len(&word)..].to_string());
            words.insert(word);
        }
        Self(words)
    }

    fn contains(&self, word: &str) -> bool {
        self.0.contains(&word.to_lowercase())
    }
}

/// What a later reading of the field shows of the dictation.
#[derive(Debug, PartialEq, Eq)]
pub enum ZoneReading {
    /// None of its words is left: the message was sent, or the text deleted.
    Gone,
    /// The words changed in it that are worth learning, often none.
    Present(Vec<SessionCorrection>),
}

/// A field as it was right after the paste, and which of its words are the
/// pasted ones.
pub struct PastedZone {
    words: Vec<FieldWord>,
}

struct FieldWord {
    text: String,
    lower: String,
    /// Its place in the dictation, `None` for a word around the paste.
    pasted: Option<WordPlace>,
}

impl FieldWord {
    /// "l'Olama" corrected to "l'Ollama" is about "Olama".
    fn bare(&self) -> &str {
        &self.text[elision_len(&self.text)..]
    }
}

impl PastedZone {
    /// `None` when the field does not hold the pasted text. A text the field
    /// holds several times is followed everywhere: the words are the same.
    pub fn locate(field: &str, pasted: &str) -> Option<Self> {
        let pasted = pasted_words(pasted);
        let mut words = field_words(field);
        if pasted.is_empty() || pasted.len() > words.len() {
            return None;
        }
        let mut found = false;
        for start in 0..=words.len() - pasted.len() {
            let window = &mut words[start..start + pasted.len()];
            if shows(window, &pasted) {
                for (word, (_, place)) in window.iter_mut().zip(&pasted) {
                    word.pasted = Some(*place);
                }
                found = true;
            }
        }
        found.then_some(Self { words })
    }

    /// `seen` are the corrections of the previous reading: one of them still
    /// counts when words were typed next to it since.
    pub fn read(&self, field: &str, heard: &HeardWords, seen: &[SessionCorrection]) -> ZoneReading {
        let now = field_words(field);
        let same = |(before, after): &(&FieldWord, &FieldWord)| before.lower == after.lower;
        let head = self.words.iter().zip(&now).take_while(same).count();
        let tail = self.words[head..]
            .iter()
            .rev()
            .zip(now[head..].iter().rev())
            .take_while(same)
            .count();
        let before = &self.words[head..self.words.len() - tail];
        let after = &now[head..now.len() - tail];
        if before.len() > MAX_COMPARED_WORDS || after.len() > MAX_COMPARED_WORDS {
            return ZoneReading::Gone;
        }

        let untouched = self.words[..head]
            .iter()
            .chain(&self.words[self.words.len() - tail..]);
        let mut left = untouched.filter(|word| word.pasted.is_some()).count();
        let mut changed = Vec::new();
        for stretch in align(before, after) {
            match stretch {
                Stretch::Kept(word) => left += usize::from(word.pasted.is_some()),
                Stretch::Changed(removed, added) => changed.push((removed, added)),
            }
        }
        let still_there = seen.iter().filter(|pair| {
            changed.iter().any(|(removed, added)| {
                removed.iter().any(|word| word.bare() == pair.misspelling)
                    && added.iter().any(|word| word.bare() == pair.term)
            })
        });
        let mut corrections: Vec<SessionCorrection> = still_there.cloned().collect();
        // With words added or taken away, nothing says which one stands for
        // which.
        let replaced: Vec<_> = changed
            .iter()
            .filter(|(removed, added)| removed.len() == added.len())
            .flat_map(|(removed, added)| removed.iter().zip(*added))
            .filter_map(|(word, typed)| Some((word.pasted?, word, typed)))
            .collect();

        if left == 0 && replaced.is_empty() && corrections.is_empty() {
            return ZoneReading::Gone;
        }
        if replaced.len() > MAX_LEARNED_PAIRS {
            return ZoneReading::Present(Vec::new());
        }
        for (place, word, typed) in replaced {
            let (misspelling, term) = (word.bare(), typed.bare());
            let known = corrections
                .iter()
                .any(|pair| pair.misspelling == misspelling && pair.term == term);
            if !known
                && heard.contains(misspelling)
                && is_placed_pair_acceptable(misspelling, term, place)
            {
                corrections.push(SessionCorrection {
                    misspelling: misspelling.to_string(),
                    term: term.to_string(),
                });
            }
        }
        ZoneReading::Present(corrections)
    }
}

/// The words of the dictation with their place in its own sentences: the
/// engine starts it with a capital, wherever it is pasted.
fn pasted_words(pasted: &str) -> Vec<(String, WordPlace)> {
    let mut words = Vec::new();
    for line in pasted.lines() {
        let mut place = WordPlace::SentenceStart;
        for token in line.split_whitespace() {
            for word in tokenize_words(token) {
                words.push((word, place));
                place = WordPlace::WithinSentence;
            }
            if token.ends_with(['.', '!', '?', '…']) {
                place = WordPlace::SentenceStart;
            }
        }
    }
    words
}

/// Whether `window` holds the pasted words. Nothing puts a space around a
/// paste: the first or the last word can be run into the text it was put
/// against, like "demain.Ensuite" after two dictations in a row.
fn shows(window: &[FieldWord], pasted: &[(String, WordPlace)]) -> bool {
    const PUNCTUATION: [char; 7] = ['.', '!', '?', '…', ',', ';', ':'];
    let last = pasted.len() - 1;
    let words = window.iter().map(|word| word.text.as_str());
    words
        .zip(pasted)
        .enumerate()
        .all(|(index, (word, (text, _)))| {
            let before = word.strip_suffix(text.as_str());
            let after = word.strip_prefix(text.as_str());
            word == text
                || (index == 0 && before.is_some_and(|before| before.ends_with(PUNCTUATION)))
                || (index == last && after.is_some_and(|after| after.starts_with(PUNCTUATION)))
        })
}

fn field_words(field: &str) -> Vec<FieldWord> {
    tokenize_words(field)
        .into_iter()
        .map(|text| FieldWord {
            lower: text.to_lowercase(),
            text,
            pasted: None,
        })
        .collect()
}

enum Stretch<'a> {
    Kept(&'a FieldWord),
    /// The words between two kept ones, before and after the edit.
    Changed(&'a [FieldWord], &'a [FieldWord]),
}

/// Longest common subsequence of the two readings, case aside.
fn align<'a>(before: &'a [FieldWord], after: &'a [FieldWord]) -> Vec<Stretch<'a>> {
    let width = after.len() + 1;
    let mut common = vec![0u16; (before.len() + 1) * width];
    for i in (0..before.len()).rev() {
        for j in (0..after.len()).rev() {
            common[i * width + j] = if before[i].lower == after[j].lower {
                common[(i + 1) * width + j + 1] + 1
            } else {
                common[(i + 1) * width + j].max(common[i * width + j + 1])
            };
        }
    }

    let mut stretches = Vec::new();
    let (mut i, mut j) = (0, 0);
    let (mut from_i, mut from_j) = (0, 0);
    while i < before.len() && j < after.len() {
        if before[i].lower == after[j].lower {
            stretches.push(Stretch::Changed(&before[from_i..i], &after[from_j..j]));
            stretches.push(Stretch::Kept(&before[i]));
            (i, j) = (i + 1, j + 1);
            (from_i, from_j) = (i, j);
        } else if common[(i + 1) * width + j] >= common[i * width + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    stretches.push(Stretch::Changed(&before[from_i..], &after[from_j..]));
    stretches
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corrections(field: &str, pasted: &str, edited: &str) -> Vec<(String, String)> {
        match PastedZone::locate(field, pasted)
            .expect("the paste is in the field")
            .read(edited, &HeardWords::new(pasted), &[])
        {
            ZoneReading::Gone => panic!("the paste is still there"),
            ZoneReading::Present(pairs) => pairs
                .into_iter()
                .map(|pair| (pair.misspelling, pair.term))
                .collect(),
        }
    }

    fn pair(misspelling: &str, term: &str) -> (String, String) {
        (misspelling.to_string(), term.to_string())
    }

    #[test]
    fn a_fix_in_the_middle_of_a_long_document_is_found() {
        let around = "Compte rendu de la semaine. ".repeat(500);
        let pasted = "On passe sur Kubernetis demain.";
        assert_eq!(
            corrections(
                &format!("{around}{pasted} {around}"),
                pasted,
                &format!("{around}Ajout. On passe sur Kubernetes demain. Suite. {around}"),
            ),
            [pair("Kubernetis", "Kubernetes")]
        );
    }

    #[test]
    fn words_outside_the_paste_teach_nothing() {
        assert_eq!(
            corrections(
                "Voir Olama. On passe sur Kubernetis demain",
                "On passe sur Kubernetis demain",
                "Voir Ollama. On passe sur Kubernetis demain, merci",
            ),
            []
        );
    }

    #[test]
    fn a_word_the_engine_did_not_produce_teaches_nothing() {
        let pasted = "Bonjour, on passe sur Kubernetis.";
        let zone = PastedZone::locate(pasted, pasted).unwrap();
        let edited = "Bonjour, on passe sur Kubernetes.";
        assert_eq!(
            zone.read(edited, &HeardWords::new("on passe sur cube"), &[]),
            ZoneReading::Present(Vec::new())
        );
        assert_ne!(
            zone.read(edited, &HeardWords::new("euh on passe sur kubernetis"), &[]),
            ZoneReading::Present(Vec::new())
        );
    }

    #[test]
    fn spaces_and_case_teach_nothing_and_a_repeated_fix_counts_once() {
        let pasted = "sur Kubernetis et Kubernetis";
        assert_eq!(
            corrections(pasted, pasted, "  Sur KUBERNETIS et kubernetis \n"),
            []
        );
        assert_eq!(
            corrections(pasted, pasted, " sur Kubernetes  et Kubernetes\n"),
            [pair("Kubernetis", "Kubernetes")]
        );
    }

    #[test]
    fn an_elision_is_left_out_of_the_pair() {
        for edited in ["lance l’Ollama", "lance Ollama"] {
            assert_eq!(
                corrections("lance l'Olama", "lance l'Olama", edited),
                [pair("Olama", "Ollama")]
            );
        }
    }

    #[test]
    fn the_capital_of_a_first_word_does_not_make_it_a_name() {
        let pasted = "Cliquer sur Kubernete. Paramétrer le reste\nConfigurer Nextcloude";
        assert_eq!(
            corrections(
                pasted,
                pasted,
                "Cliquez sur Kubernetes. Paramétrez le reste\nConfigurez Nextcloud",
            ),
            [
                pair("Kubernete", "Kubernetes"),
                pair("Nextcloude", "Nextcloud")
            ]
        );
    }

    #[test]
    fn a_paste_run_into_the_text_around_it_is_found() {
        for (field, edited) in [
            ("On y va.Voir Olama demain", "On y va.Voir Ollama demain"),
            ("Voir Olama demain.Merci", "Voir Ollama demain.Merci"),
        ] {
            assert_eq!(
                corrections(field, "Voir Olama demain", edited),
                [pair("Olama", "Ollama")]
            );
        }
        assert!(PastedZone::locate("le lendemain", "demain").is_none());
    }

    #[test]
    fn added_words_and_a_rewrite_teach_nothing() {
        let pasted = "alpha bravo Kubernetis delta";
        assert_eq!(
            corrections(pasted, pasted, "alpha bravo Kubernetes cluster delta"),
            []
        );
        let long: Vec<String> = (b'a'..=b'i')
            .map(|c| format!("Kubernetis{}", char::from(c)))
            .collect();
        let long = long.join(" ");
        assert_eq!(
            corrections(&long, &long, &long.replace("netis", "netes")),
            []
        );
    }

    #[test]
    fn a_sent_message_is_gone_and_a_word_being_retyped_is_not() {
        let zone = PastedZone::locate("Kubernetis", "Kubernetis").unwrap();
        let heard = HeardWords::new("Kubernetis");
        assert_eq!(zone.read("", &heard, &[]), ZoneReading::Gone);
        assert_eq!(
            zone.read("Kub", &heard, &[]),
            ZoneReading::Present(Vec::new())
        );
    }

    #[test]
    fn words_typed_next_to_a_correction_seen_before_do_not_hide_it() {
        let pasted = "Kubernetis puis Kubernetis";
        let zone = PastedZone::locate(pasted, pasted).unwrap();
        let heard = HeardWords::new(pasted);
        let fixed = "Kubernetes puis Kubernetes";
        let ZoneReading::Present(seen) = zone.read(fixed, &heard, &[]) else {
            panic!("the paste is still there");
        };
        for (typed, reading) in [
            (
                "un Kubernetes puis un Kubernetes",
                ZoneReading::Present(seen.clone()),
            ),
            (
                "un Kubernetis puis un Kubernetis",
                ZoneReading::Present(Vec::new()),
            ),
            ("Un tout autre message", ZoneReading::Gone),
        ] {
            assert_eq!(zone.read(typed, &heard, &seen), reading, "{typed}");
        }
    }

    #[test]
    fn a_field_without_the_paste_has_no_zone() {
        assert!(PastedZone::locate("autre chose", "Kubernetis").is_none());
        assert!(PastedZone::locate("", "Kubernetis").is_none());
        assert!(PastedZone::locate("autre chose", "...").is_none());
    }
}
