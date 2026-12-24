use std::collections::HashMap;

use strsim::normalized_levenshtein;

use super::learned_pair::{PHONETIC_SIMILARITY_FLOOR, is_protected_stopword};
use super::lexicon::is_common_word;
use super::soundex::soundex;
use super::{DictionaryEntry, TextFilter, TextFilterKind};

/// Maximum normalized Levenshtein distance for a fuzzy match.
const LEVENSHTEIN_THRESHOLD: f64 = 0.82; // similarity > 0.82 means distance < 0.18

/// Words shorter than this are never corrected: short function words ("va",
/// "de", "on") collide with almost anything phonetically and correcting them
/// does far more harm than good.
const MIN_WORD_LEN: usize = 3;

/// Words shorter than this are never corrected through a Soundex-only match
/// (no strong spelling similarity backing it up). Standard Soundex reduces a
/// word to a first letter plus 3 digits, so short tokens run out of letters
/// to differentiate themselves and collide with many unrelated codes. The
/// Levenshtein spelling-correction path below is unaffected by this floor.
const MIN_PHONETIC_WORD_LEN: usize = 4;

/// French elided forms: they stay in front of the word they introduce, which
/// is matched on its own ("d'Olama" is "d'" then "Olama").
const ELISIONS: [&str; 15] = [
    "c", "d", "j", "l", "m", "n", "s", "t", "qu", "jusqu", "lorsqu", "puisqu", "quoiqu", "presqu",
    "quelqu",
];

/// Replaces what the user dictated by the dictionary's spelling of it.
///
/// A word is first looked up exactly, whatever its case: an alias gives its
/// term, and a term gives its own case. Only a word found neither there nor
/// among ordinary words is then compared with the terms by spelling and sound.
pub struct DictionaryFilter {
    terms: Vec<Term>,
    /// By lowercase first word, longest phrase first.
    phrases: HashMap<String, Vec<Phrase>>,
}

/// Text that stands for a term when dictated exactly.
struct Phrase {
    lower: String,
    term: String,
    gap: WordGap,
}

/// What may stand between two words of a phrase.
#[derive(Clone, Copy)]
enum WordGap {
    Spaces,
    /// An engine may hear a pause inside an alias and write a comma there. A
    /// term's own words are not read across one: "Jean, Pierre" is a list.
    SpacesOrComma,
}

/// Who put a term in front of the filter, which sets how far it reaches.
enum TermOrigin {
    /// A dictionary entry: a close spelling or a close sound is corrected.
    Dictionary,
    /// Typed by the user while correcting this session's transcript; reaches
    /// as far as a dictionary entry.
    SessionCorrection,
    /// Injected for the session (participants, meeting jargon), not chosen
    /// by the user: only a close sound is corrected, so that "Martin" leaves
    /// a word spelled almost like it alone.
    SessionTerm,
}

struct Term {
    text: String,
    lower: String,
    /// The term's own Soundex. None for a term with a digit ("V6", "K8s"),
    /// whose alphabetic code would collide with unrelated short words.
    phonetic_code: Option<String>,
    origin: TermOrigin,
}

impl DictionaryFilter {
    /// `session_terms` are ephemeral additions for one recording session
    /// (participant names, meeting jargon); they match phonetically only.
    pub fn with_session_terms(entries: Vec<DictionaryEntry>, session_terms: &[String]) -> Self {
        Self::with_session_hints(entries, session_terms, &[])
    }

    /// Session terms plus explicit misspelling-to-term pairs from live edits.
    pub fn with_session_hints(
        entries: Vec<DictionaryEntry>,
        session_terms: &[String],
        session_corrections: &[super::session_terms::SessionCorrection],
    ) -> Self {
        let mut filter = Self {
            terms: Vec::with_capacity(entries.len()),
            phrases: HashMap::new(),
        };
        for entry in entries {
            for alias in super::pronunciation_aliases(&entry.term, entry.pronunciation.as_deref()) {
                filter.add_phrase(&alias, &entry.term, WordGap::SpacesOrComma);
            }
            if imposes_its_case(&entry.term) {
                filter.add_phrase(&entry.term, &entry.term, WordGap::Spaces);
            }
            filter.add_term(entry.term, TermOrigin::Dictionary);
        }
        for term in session_terms {
            filter.add_term(term.clone(), TermOrigin::SessionTerm);
        }
        for correction in session_corrections {
            let misspelling = correction.misspelling.trim().to_lowercase();
            if misspelling != correction.term.to_lowercase() && !is_protected_stopword(&misspelling)
            {
                filter.add_phrase(&misspelling, &correction.term, WordGap::Spaces);
            }
            filter.add_term(correction.term.clone(), TermOrigin::SessionCorrection);
        }
        filter.sort_phrases();
        filter
    }

    /// For a finished dictation, which the live filter may have corrected one
    /// word at a time. A phrase is also known the way that left it: when
    /// "boys" is an alias of its own, "fluid boys" reads "fluid Xbox" by now.
    pub fn for_finished_dictation(entries: Vec<DictionaryEntry>) -> Self {
        let mut filter = Self::with_session_terms(entries, &[]);
        let mut corrected: Vec<(String, String, WordGap)> = filter
            .phrases
            .values()
            .flatten()
            .filter(|phrase| phrase.lower.contains(' '))
            .map(|phrase| {
                let words = phrase.lower.split(' ').map(|word| filter.apply(word));
                let spoken = words.collect::<Vec<_>>().join(" ");
                (spoken, phrase.term.clone(), phrase.gap)
            })
            .collect();
        corrected.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        for (spoken, term, gap) in &corrected {
            filter.add_phrase(spoken, term, *gap);
        }
        filter.sort_phrases();
        filter
    }

    /// Longest first; between two of one length, the first added wins.
    fn sort_phrases(&mut self) {
        for phrases in self.phrases.values_mut() {
            phrases.sort_by_key(|phrase| std::cmp::Reverse(phrase.lower.chars().count()));
        }
    }

    /// The first source to bring a term keeps it: the user's entry wins over
    /// the session's variant of the same term.
    fn add_term(&mut self, text: String, origin: TermOrigin) {
        let lower = text.to_lowercase();
        if self.terms.iter().any(|term| term.lower == lower) {
            return;
        }
        let phonetic_code = if text.chars().any(|c| c.is_ascii_digit()) {
            None
        } else {
            soundex(&text)
        };
        self.terms.push(Term {
            text,
            lower,
            phonetic_code,
            origin,
        });
    }

    fn add_phrase(&mut self, spoken: &str, term: &str, gap: WordGap) {
        let lower = spoken
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        if !lower.starts_with(char::is_alphanumeric) {
            return;
        }
        let first_word = lower[..word_end(&lower, 0)].to_string();
        self.phrases.entry(first_word).or_default().push(Phrase {
            lower,
            term: term.to_string(),
            gap,
        });
    }

    /// Writes what replaces the word at `start..end` and returns where the
    /// text resumes, which is past `end` when a phrase of several words matched.
    fn correct_word(&self, text: &str, start: usize, end: usize, corrected: &mut String) -> usize {
        if let Some((term, resume)) = self.phrase_at(text, start, end) {
            push_term(corrected, term);
            return resume;
        }
        let word = &text[start..end];
        let elision = elision_len(word);
        if elision > 0
            && let Some((term, resume)) = self.phrase_at(text, start + elision, end)
        {
            let heard = text[start..resume].to_lowercase();
            if !elision_opens_term(&heard, elision, &term.to_lowercase()) {
                corrected.push_str(&word[..elision]);
            }
            push_term(corrected, term);
            return resume;
        }
        match self.resembling_term(word) {
            Some((kept, term)) => {
                corrected.push_str(&word[..kept]);
                push_term(corrected, term);
            }
            None => corrected.push_str(word),
        }
        end
    }

    /// The term whose alias, or whose own spelling, is dictated at `start`.
    fn phrase_at(&self, text: &str, start: usize, word_end: usize) -> Option<(&str, usize)> {
        if self.phrases.is_empty() {
            return None;
        }
        self.phrases
            .get(&text[start..word_end].to_lowercase())?
            .iter()
            .find_map(|phrase| {
                match_phrase_at(text, start, phrase).map(|resume| (phrase.term.as_str(), resume))
            })
    }

    /// The term a word is close enough to be a recognition error of, and how
    /// many bytes of the word stay in front of it: its elision, unless the
    /// term starts with it. A word that is a term already, or an ordinary
    /// word, is never one.
    fn resembling_term(&self, word: &str) -> Option<(usize, &str)> {
        let elision = elision_len(word);
        let name = HeardWord::new(&word[elision..]);
        if name.length < MIN_WORD_LEN || self.is_term(&name) || is_common_word(&word[elision..]) {
            return None;
        }
        let whole = (elision > 0).then(|| HeardWord::new(word));
        if whole.as_ref().is_some_and(|whole| self.is_term(whole)) {
            return None;
        }

        let mut best: Option<(usize, &str, f64)> = None;
        for term in &self.terms {
            let behind_elision = term.score(&name);
            // "l'ENA" is no "Lena": without an elision of its own, a term
            // must resemble what is behind this one first.
            let (kept, score) = match &whole {
                Some(whole)
                    if (behind_elision.is_some() || elision_len(&term.text) > 0)
                        && elision_opens_term(&whole.lower, elision, &term.lower) =>
                {
                    (0, term.score(whole))
                }
                Some(_) | None => (elision, behind_elision),
            };
            if let Some(score) = score
                && best.is_none_or(|(_, _, best_score)| score > best_score)
            {
                best = Some((kept, &term.text, score));
            }
        }
        best.map(|(kept, term, _)| (kept, term))
    }

    fn is_term(&self, word: &HeardWord) -> bool {
        self.terms.iter().any(|term| term.lower == word.lower)
    }
}

/// A dictated word, as it is compared with every term.
struct HeardWord {
    lower: String,
    length: usize,
    code: Option<String>,
}

impl HeardWord {
    fn new(word: &str) -> Self {
        Self {
            lower: word.to_lowercase(),
            length: word.chars().count(),
            code: soundex(word),
        }
    }
}

impl Term {
    /// How close `word` is, `None` when too far to be a recognition error.
    fn score(&self, word: &HeardWord) -> Option<f64> {
        let similarity = normalized_levenshtein(&word.lower, &self.lower);
        let same_sound = word.code.is_some() && word.code == self.phonetic_code;
        let close_sound = same_sound
            && word.length >= MIN_PHONETIC_WORD_LEN
            && similarity >= PHONETIC_SIMILARITY_FLOOR;
        let accepted = match self.origin {
            TermOrigin::Dictionary | TermOrigin::SessionCorrection => {
                close_sound || similarity >= LEVENSHTEIN_THRESHOLD
            }
            TermOrigin::SessionTerm => close_sound,
        };
        // A shared sound breaks a tie between two close spellings.
        let bonus = if same_sound { 0.1 } else { 0.0 };
        accepted.then_some(similarity + bonus)
    }
}

/// Writes `term`, without the symbol it starts with when the text already has
/// it there: "@damien" read a second time must not become "@@damien".
fn push_term(corrected: &mut String, term: &str) {
    let symbol = term.find(char::is_alphanumeric).unwrap_or(0);
    let written = corrected.ends_with(&term[..symbol]);
    corrected.push_str(if written { &term[symbol..] } else { term });
}

/// A term is written the way the dictionary spells it ("github" becomes
/// "GitHub"), unless it is one ordinary word: an entry "Rose" must not put a
/// capital on every rose.
fn imposes_its_case(term: &str) -> bool {
    term.split_whitespace().nth(1).is_some() || !is_common_word(term)
}

fn is_apostrophe(c: char) -> bool {
    matches!(c, '\'' | '’')
}

/// Whether the word that reaches `rest` goes on into it: letters and digits,
/// or an apostrophe or a hyphen with one right behind ("d'accord", "week-end").
fn continues_word(rest: &str) -> bool {
    let mut chars = rest.chars();
    match chars.next() {
        Some(c) if c.is_alphanumeric() => true,
        Some(c) if is_apostrophe(c) || c == '-' => chars.next().is_some_and(char::is_alphanumeric),
        Some(_) | None => false,
    }
}

/// Where the word starting at `start` ends.
fn word_end(text: &str, start: usize) -> usize {
    let mut end = start;
    while continues_word(&text[end..]) {
        end += text[end..].chars().next().map_or(0, char::len_utf8);
    }
    end
}

/// How many bytes of `word` are a French elision, zero when it has none.
pub(crate) fn elision_len(word: &str) -> usize {
    word.char_indices()
        .find(|(_, c)| is_apostrophe(*c))
        .filter(|(offset, _)| ELISIONS.contains(&word[..*offset].to_lowercase().as_str()))
        .map_or(0, |(offset, apostrophe)| offset + apostrophe.len_utf8())
}

/// Whether the first `elision` bytes of `heard_lower` are how the term itself
/// starts ("N'Diaye" for "Ndiaye", "L'Oreal" for "L'Oréal"), and not a word in
/// front of it ("l'Ollama").
fn elision_opens_term(heard_lower: &str, elision: usize, term_lower: &str) -> bool {
    term_lower.starts_with(heard_lower[..elision].trim_end_matches(is_apostrophe))
        && normalized_levenshtein(heard_lower, term_lower)
            > normalized_levenshtein(&heard_lower[elision..], term_lower)
}

/// Where `phrase` ends when `text` holds it at `start`, whatever the case, as
/// whole words.
fn match_phrase_at(text: &str, start: usize, phrase: &Phrase) -> Option<usize> {
    let mut rest = &text[start..];
    for expected in phrase.lower.chars() {
        rest = if expected == ' ' {
            phrase.gap.skip(rest)?
        } else {
            let mut chars = rest.chars();
            if !char_eq_ignore_case(chars.next()?, expected) {
                return None;
            }
            chars.as_str()
        };
    }
    (!continues_word(rest)).then_some(text.len() - rest.len())
}

impl WordGap {
    /// What follows the gap `rest` starts with, `None` when it starts with
    /// none. A line break always separates.
    fn skip(self, rest: &str) -> Option<&str> {
        let is_space = |c: char| c.is_whitespace() && !matches!(c, '\n' | '\r');
        let spaced = rest.trim_start_matches(is_space);
        let after = match self {
            Self::Spaces => spaced,
            Self::SpacesOrComma => spaced
                .strip_prefix(',')
                .map_or(spaced, |behind| behind.trim_start_matches(is_space)),
        };
        (after.len() < rest.len()).then_some(after)
    }
}

/// Checks if two characters are equal ignoring case.
fn char_eq_ignore_case(text_ch: char, phrase_lower_ch: char) -> bool {
    if text_ch == phrase_lower_ch {
        return true;
    }
    let mut lower = text_ch.to_lowercase();
    lower.next() == Some(phrase_lower_ch) && lower.next().is_none()
}

impl TextFilter for DictionaryFilter {
    fn kind(&self) -> TextFilterKind {
        TextFilterKind::DictionaryCorrection
    }

    fn apply(&self, text: &str) -> String {
        if self.terms.is_empty() {
            return text.to_string();
        }
        let mut corrected = String::with_capacity(text.len());
        let mut copied = 0;
        while let Some(start) = text[copied..]
            .find(char::is_alphanumeric)
            .map(|offset| copied + offset)
        {
            corrected.push_str(&text[copied..start]);
            copied = self.correct_word(text, start, word_end(text, start), &mut corrected);
        }
        corrected.push_str(&text[copied..]);
        corrected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(term: &str) -> DictionaryEntry {
        DictionaryEntry {
            id: 0,
            term: term.to_string(),
            pronunciation: None,
            category: None,
            created_at: String::new(),
            to_review: Vec::new(),
        }
    }

    fn entry_with_pronunciation(term: &str, pronunciation: &str) -> DictionaryEntry {
        DictionaryEntry {
            pronunciation: Some(pronunciation.to_string()),
            ..entry(term)
        }
    }

    #[test]
    fn corrects_close_misspelling() {
        let f = DictionaryFilter::with_session_terms(vec![entry("Kubernetes")], &[]);
        assert_eq!(f.apply("Kubernetis"), "Kubernetes");
    }

    #[test]
    fn preserves_exact_match() {
        let f = DictionaryFilter::with_session_terms(vec![entry("Docker")], &[]);
        assert_eq!(f.apply("Docker is great"), "Docker is great");
    }

    #[test]
    fn soundex_match_for_proper_nouns() {
        let f = DictionaryFilter::with_session_terms(vec![entry("Damien")], &[]);
        // "Damian" has the same Soundex as "Damien" (D550)
        assert_eq!(f.apply("Hello Damian"), "Hello Damien");
    }

    #[test]
    fn preserves_unrelated_words() {
        let f = DictionaryFilter::with_session_terms(vec![entry("Kubernetes")], &[]);
        assert_eq!(f.apply("the quick brown fox"), "the quick brown fox");
    }

    #[test]
    fn empty_dictionary_passthrough() {
        let f = DictionaryFilter::with_session_terms(vec![], &[]);
        assert_eq!(f.apply("hello world"), "hello world");
    }

    #[test]
    fn empty_input() {
        let f = DictionaryFilter::with_session_terms(vec![entry("Test")], &[]);
        assert_eq!(f.apply(""), "");
    }

    #[test]
    fn short_words_are_never_corrected() {
        // "va" collides with "V6" through alphabetic Soundex ("V000" both);
        // the 2-char guard must keep function words untouched.
        let f = DictionaryFilter::with_session_terms(vec![entry("V6")], &[]);
        assert_eq!(f.apply("il va faire"), "il va faire");

        let names = DictionaryFilter::with_session_terms(vec![entry("Damien")], &[]);
        assert_eq!(names.apply("de la part"), "de la part");
    }

    #[test]
    fn digit_terms_get_no_auto_phonetic_matching() {
        let f = DictionaryFilter::with_session_terms(vec![entry("V6")], &[]);
        // "vas" (3 chars, Soundex V000 too) must not become V6 either.
        assert_eq!(f.apply("tu vas bien"), "tu vas bien");
    }

    #[test]
    fn an_alias_replaces_the_exact_word_only() {
        let f = DictionaryFilter::with_session_terms(
            vec![entry_with_pronunciation("V6", "vésix")],
            &[],
        );
        assert_eq!(f.apply("le vésix arrive"), "le V6 arrive");
        assert_eq!(f.apply("le Vésix arrive"), "le V6 arrive");
        // Another word with the alias's Soundex is not the alias.
        assert_eq!(f.apply("le vesix arrive"), "le vesix arrive");
        assert_eq!(f.apply("il va faire"), "il va faire");
        assert_eq!(f.apply("tu vas bien"), "tu vas bien");
    }

    #[test]
    fn blank_pronunciation_falls_back_to_term_soundex() {
        let f = DictionaryFilter::with_session_terms(
            vec![entry_with_pronunciation("Damien", "  ")],
            &[],
        );
        assert_eq!(f.apply("Hello Damian"), "Hello Damien");
    }

    #[test]
    fn session_terms_correct_phonetic_misses_only() {
        let f = DictionaryFilter::with_session_terms(vec![], &["Alice".to_string()]);
        // Same Soundex (A420), similar spelling: corrected.
        assert_eq!(f.apply("bonjour Alyce"), "bonjour Alice");
        assert_eq!(f.apply("bonjour Alice"), "bonjour Alice");
    }

    #[test]
    fn session_terms_never_match_through_levenshtein_alone() {
        // "Mactin" vs "Martin": similarity 0.83 (above the fuzzy threshold)
        // but different Soundex: a user entry rewrites it, a session term
        // must not.
        let f = DictionaryFilter::with_session_terms(vec![], &["Martin".to_string()]);
        assert_eq!(f.apply("le Mactin venu"), "le Mactin venu");

        let user = DictionaryFilter::with_session_terms(vec![entry("Martin")], &[]);
        assert_eq!(user.apply("le Mactin venu"), "le Martin venu");

        // "matin" is just as close, and an ordinary word: neither touches it.
        assert_eq!(f.apply("le matin venu"), "le matin venu");
        assert_eq!(user.apply("le matin venu"), "le matin venu");
    }

    #[test]
    fn session_corrections_rewrite_live_misspellings() {
        use crate::filter::session_terms::SessionCorrection;
        let f = DictionaryFilter::with_session_hints(
            vec![],
            &[],
            &[SessionCorrection {
                misspelling: "Kubernetis".to_string(),
                term: "Kubernetes".to_string(),
            }],
        );
        assert_eq!(f.apply("Kubernetis cluster"), "Kubernetes cluster");
    }

    #[test]
    fn learned_session_correction_does_not_override_stopword_protection() {
        use crate::filter::session_terms::SessionCorrection;
        let f = DictionaryFilter::with_session_hints(
            vec![],
            &[],
            &[SessionCorrection {
                misspelling: "pour".to_string(),
                term: "Pierre".to_string(),
            }],
        );
        assert_eq!(f.apply("par ici"), "par ici");
        assert_eq!(f.apply("pour la revue"), "pour la revue");
    }

    #[test]
    fn user_entry_wins_over_session_duplicate() {
        let f = DictionaryFilter::with_session_terms(
            vec![entry_with_pronunciation("V6", "vésix")],
            &["v6".to_string()],
        );
        assert_eq!(f.apply("le vésix arrive"), "le V6 arrive");
    }

    // ── Overmatch regression: "Dans" -> "Paris" (production report) ──
    //
    // Root cause: standard Soundex keeps the literal first letter, so
    // "Dans" (D520) and "Paris" (P620) never collide; that exact pair
    // cannot reproduce through this filter. The real defect is structural:
    // a *derived* (non-alias) dictionary entry accepted a Soundex match with
    // no similarity floor at all, so any common word sharing a Soundex code
    // with a dictionary name got replaced regardless of how different the
    // spelling was. "Dans" and a "Denis" entry both hash to D520
    // (similarity only 0.6) and reproduce the same class of bug the report
    // describes. These tests pin both the specific reported pair and the
    // general mechanism.

    #[test]
    fn dans_is_never_replaced_by_paris() {
        // Confirms the reported pair does not collide via Soundex, and stays
        // untouched end-to-end regardless.
        assert_ne!(soundex("Dans"), soundex("Paris"));
        let f = DictionaryFilter::with_session_terms(vec![entry("Paris")], &[]);
        assert_eq!(f.apply("Dans la maison"), "Dans la maison");
        assert_eq!(f.apply("dans la maison"), "dans la maison");
    }

    #[test]
    fn stopword_blocks_derived_phonetic_collision() {
        // The actual matching path behind the report: a derived (no
        // pronunciation) dictionary entry whose Soundex organically collides
        // with a common word. "Denis" and "Dans" both hash to D520.
        assert_eq!(soundex("Dans"), soundex("Denis"));
        let f = DictionaryFilter::with_session_terms(vec![entry("Denis")], &[]);
        assert_eq!(f.apply("Dans la maison"), "Dans la maison");

        // Same collision through a session term (e.g. a calendar attendee
        // named "Denis") must be blocked too.
        let session = DictionaryFilter::with_session_terms(vec![], &["Denis".to_string()]);
        assert_eq!(session.apply("Dans la maison"), "Dans la maison");
    }

    #[test]
    fn explicit_alias_overrides_stopword_protection() {
        // An explicit pronunciation is a deliberate user instruction, so it
        // is allowed to touch a protected stopword even though a derived
        // match on the same word would be blocked.
        let f = DictionaryFilter::with_session_terms(
            vec![entry_with_pronunciation("Denis", "dans")],
            &[],
        );
        assert_eq!(f.apply("Dans la maison"), "Denis la maison");
    }

    #[test]
    fn short_word_blocks_soundex_only_match() {
        // "toi" (3 chars, not on the stopword list) meets MIN_WORD_LEN but
        // not MIN_PHONETIC_WORD_LEN; a derived entry relying on Soundex
        // alone must not touch it.
        let f = DictionaryFilter::with_session_terms(vec![entry("Toy")], &[]);
        assert_eq!(soundex("toi"), soundex("Toy"));
        assert_eq!(f.apply("regarde toi"), "regarde toi");
        // Same shape with a word no lexicon knows, so only the floor holds.
        assert_eq!(soundex("tuy"), soundex("Toy"));
        assert_eq!(f.apply("regarde tuy"), "regarde tuy");
    }

    #[test]
    fn legitimate_phonetic_correction_still_fires() {
        // "Delphine" misheard as "Delfine" (soundex match, similarity 0.75):
        // above the new floor, so the correction still applies.
        assert_eq!(soundex("Delphine"), soundex("Delfine"));
        let f = DictionaryFilter::with_session_terms(vec![entry("Delphine")], &[]);
        assert_eq!(f.apply("bonjour Delfine"), "bonjour Delphine");

        // Case of the original word is not preserved by design (the
        // dictionary term's own casing always wins).
        let session = DictionaryFilter::with_session_terms(vec![], &["Delphine".to_string()]);
        assert_eq!(session.apply("bonjour delfine"), "bonjour Delphine");
    }

    #[test]
    fn low_similarity_soundex_match_is_rejected_even_off_stopword_list() {
        // "marche" (to walk) is not on the stopword list, so this isolates
        // the PHONETIC_SIMILARITY_FLOOR guard from stopword protection: the
        // same weak-similarity shape as "dans"/"denis" must still be
        // rejected on its own merits.
        let f = DictionaryFilter::with_session_terms(vec![entry("Mauriac")], &[]);
        assert_eq!(soundex("marche"), soundex("Mauriac"));
        assert!(normalized_levenshtein("marche", "mauriac") < PHONETIC_SIMILARITY_FLOOR);
        assert_eq!(f.apply("il marche vite"), "il marche vite");
        // Same shape with a word no lexicon knows, so only the floor holds.
        assert_eq!(soundex("marchu"), soundex("Mauriac"));
        assert!(normalized_levenshtein("marchu", "mauriac") < PHONETIC_SIMILARITY_FLOOR);
        assert_eq!(f.apply("il marchu vite"), "il marchu vite");
    }

    #[test]
    fn exact_pronunciation_aliases_replace_single_and_multi_word() {
        let f = DictionaryFilter::with_session_terms(
            vec![entry_with_pronunciation("V6", "vésix, vee six")],
            &[],
        );
        assert_eq!(f.apply("le vésix arrive"), "le V6 arrive");
        assert_eq!(f.apply("le vee six arrive"), "le V6 arrive");
        assert_eq!(f.apply("le VEE SIX arrive"), "le V6 arrive");
        assert_eq!(f.apply("le vee   six arrive"), "le V6 arrive");
        assert_eq!(f.apply("dis 'vee six' ici"), "dis 'V6' ici");
        assert_eq!(f.apply("le vesix arrive"), "le vesix arrive");
    }

    #[test]
    fn exact_pronunciation_alias_replaces_multi_word_phrase() {
        let f = DictionaryFilter::with_session_terms(
            vec![entry_with_pronunciation("FluidChoice", "fluid boys")],
            &[],
        );
        assert_eq!(f.apply("fluid boys"), "FluidChoice");
        assert_eq!(f.apply("try fluid boys today"), "try FluidChoice today");
        assert_eq!(f.apply("FLUID BOYS"), "FluidChoice");
    }

    #[test]
    fn exact_alias_ignores_self_equal_and_empty_pieces() {
        let f = DictionaryFilter::with_session_terms(
            vec![entry_with_pronunciation("V6", "V6, , vésix")],
            &[],
        );
        assert_eq!(f.apply("le vésix"), "le V6");
        assert_eq!(f.apply("le V6"), "le V6");
    }

    #[test]
    fn exact_alias_respects_word_boundaries() {
        let f = DictionaryFilter::with_session_terms(
            vec![entry_with_pronunciation("V6", "vee six")],
            &[],
        );
        assert_eq!(f.apply("vee sixteen"), "vee sixteen");
    }

    #[test]
    fn longest_exact_alias_wins_on_overlap() {
        let f = DictionaryFilter::with_session_terms(
            vec![
                entry_with_pronunciation("FluidChoice", "fluid boys"),
                entry_with_pronunciation("Xbox", "boys"),
            ],
            &[],
        );
        assert_eq!(f.apply("fluid boys"), "FluidChoice");
        assert_eq!(f.apply("the boys"), "the Xbox");
    }

    #[test]
    fn session_correction_misspelling_is_exact_even_for_known_term() {
        use crate::filter::session_terms::SessionCorrection;
        let f = DictionaryFilter::with_session_hints(
            vec![entry("Kubernetes")],
            &[],
            &[SessionCorrection {
                misspelling: "kube er neties".to_string(),
                term: "Kubernetes".to_string(),
            }],
        );
        assert_eq!(
            f.apply("the kube er neties cluster"),
            "the Kubernetes cluster"
        );
    }

    #[test]
    fn kyutai_multi_word_alias_limitation() {
        // An alias of several words cannot fire on one word at a time, which
        // is all an engine emitting one word per segment shows this filter.
        // The pass over the finished dictation sees it whole
        // (`filter::correct_dictation`).
        let f = DictionaryFilter::with_session_terms(
            vec![entry_with_pronunciation("FluidChoice", "fluid boys")],
            &[],
        );
        assert_eq!(f.apply("fluid"), "fluid");
        assert_eq!(f.apply("boys"), "boys");
    }

    #[test]
    fn a_term_is_written_with_its_own_case() {
        let f = DictionaryFilter::with_session_terms(
            vec![entry("GitHub"), entry("Visual Studio Code")],
            &[],
        );
        assert_eq!(f.apply("pousse sur github"), "pousse sur GitHub");
        assert_eq!(
            f.apply("GITHUB, puis visual studio code."),
            "GitHub, puis Visual Studio Code."
        );
        assert_eq!(f.apply("mygithub"), "mygithub");
    }

    #[test]
    fn a_term_that_is_an_ordinary_word_keeps_the_dictated_case() {
        let f = DictionaryFilter::with_session_terms(
            vec![entry("Rose"), entry("Orange"), entry("AI")],
            &[],
        );
        assert_eq!(
            f.apply("une rose orange, j'ai fini"),
            "une rose orange, j'ai fini"
        );
        assert_eq!(
            f.apply("Rose travaille chez Orange"),
            "Rose travaille chez Orange"
        );
    }

    #[test]
    fn a_session_term_does_not_impose_its_case() {
        let f = DictionaryFilter::with_session_terms(vec![], &["GitHub".to_string()]);
        assert_eq!(f.apply("pousse sur github"), "pousse sur github");
    }

    #[test]
    fn a_french_elision_stays_in_front_of_the_replaced_word() {
        let f = DictionaryFilter::with_session_terms(
            vec![entry_with_pronunciation("Ollama", "Olama")],
            &[],
        );
        assert_eq!(f.apply("le serveur d'Olama"), "le serveur d'Ollama");
        assert_eq!(f.apply("L’olama et l'ollama"), "L’Ollama et l'Ollama");
        assert_eq!(
            f.apply("qu'Olama, jusqu'à Olama"),
            "qu'Ollama, jusqu'à Ollama"
        );
        // A close spelling is judged on the word behind the elision too.
        assert_eq!(f.apply("l'Ollamma"), "l'Ollama");
    }

    #[test]
    fn an_elision_that_is_part_of_the_name_is_corrected_with_it() {
        for (term, alias, dictated, expected) in [
            ("Ndiaye", None, "avec N'Diaye", "avec Ndiaye"),
            ("Ndiaye", Some("Diaye"), "avec N'Diaye", "avec Ndiaye"),
            ("L'Oréal", None, "chez L'Oreal", "chez L'Oréal"),
            ("L'Oréal", None, "chez L’Oreal", "chez L'Oréal"),
            ("L'Oréal", Some("Oreal"), "chez L'Oreal", "chez L'Oréal"),
            ("D'Angelo", None, "voir D'Angello", "voir D'Angelo"),
        ] {
            let f = DictionaryFilter::with_session_terms(
                vec![DictionaryEntry {
                    pronunciation: alias.map(str::to_string),
                    ..entry(term)
                }],
                &[],
            );
            assert_eq!(f.apply(dictated), expected, "{term}, alias {alias:?}");
            assert_eq!(f.apply(expected), expected, "{term}, alias {alias:?}");
        }
    }

    #[test]
    fn an_elision_in_front_of_another_name_does_not_make_it_the_term() {
        let f = DictionaryFilter::with_session_terms(
            vec![entry("Lena"), entry("Ollama")],
            &["Loïse".to_string(), "D'Angelo".to_string()],
        );
        for dictated in [
            "il a fait l'ENA",
            "dans l'Oise",
            "le serveur d'Ollama",
            "le livre d'Angelo",
        ] {
            assert_eq!(f.apply(dictated), dictated);
        }
    }

    #[test]
    fn an_english_contraction_is_not_an_elision() {
        let f = DictionaryFilter::with_session_terms(
            vec![entry_with_pronunciation("Dawn", "don")],
            &[],
        );
        assert_eq!(f.apply("ask don"), "ask Dawn");
        assert_eq!(f.apply("I don't know"), "I don't know");
    }

    #[test]
    fn a_second_pass_changes_nothing() {
        let f = DictionaryFilter::with_session_terms(
            vec![
                entry("GitHub"),
                entry("Damien"),
                entry_with_pronunciation("Ollama", "Olama"),
                entry_with_pronunciation("V6", "vee six"),
            ],
            &[],
        );
        for dictated in [
            "pousse le vee six de Damian sur github, d'Olama",
            "pousse le vee, six de Damian sur github, d'Olama",
        ] {
            let once = f.apply(dictated);
            assert_eq!(once, "pousse le V6 de Damien sur GitHub, d'Ollama");
            assert_eq!(f.apply(&once), once);
        }
    }

    #[test]
    fn a_comma_between_the_words_of_an_alias_goes_away_with_them() {
        let f = DictionaryFilter::with_session_terms(
            vec![
                entry_with_pronunciation("Visual Studio Code", "vise studio, vis au studio"),
                entry_with_pronunciation("FluidChoice", "fluid boys"),
                entry_with_pronunciation("Xbox", "boys"),
            ],
            &[],
        );
        for (dictated, expected) in [
            (
                "ouvre, vise, studio, maintenant.",
                "ouvre, Visual Studio Code, maintenant.",
            ),
            ("ouvre Vise,studio.", "ouvre Visual Studio Code."),
            ("ouvre vise , studio", "ouvre Visual Studio Code"),
            ("ouvre vis, au, studio", "ouvre Visual Studio Code"),
            ("ouvre vis au, studio", "ouvre Visual Studio Code"),
            ("l'écran d'vise, studio", "l'écran d'Visual Studio Code"),
            ("fluid, boys", "FluidChoice"),
        ] {
            assert_eq!(f.apply(dictated), expected, "{dictated}");
        }
    }

    #[test]
    fn anything_but_one_comma_separates_the_words_of_an_alias() {
        let f = DictionaryFilter::with_session_terms(
            vec![entry_with_pronunciation(
                "Visual Studio Code",
                "vise studio",
            )],
            &[],
        );
        for dictated in [
            "vise. studio",
            "vise? studio",
            "vise ? studio",
            "vise\u{a0}? studio",
            "vise: studio",
            "vise : studio",
            "vise\u{a0}: studio",
            "vise! studio",
            "vise; studio",
            "vise... studio",
            "vise,, studio",
            "vise,. studio",
            "vise\nstudio",
            "vise \n studio",
            "vise,\nstudio",
            "vise\n, studio",
            "vise\r\nstudio",
            "visual\nstudio code",
        ] {
            assert_eq!(f.apply(dictated), dictated, "{dictated:?}");
        }
    }

    #[test]
    fn a_list_without_the_whole_alias_is_left_alone() {
        let f = DictionaryFilter::with_session_terms(
            vec![
                entry_with_pronunciation("Visual Studio Code", "vise studio"),
                entry("Jean Pierre"),
            ],
            &[],
        );
        for dictated in [
            "un viseur, vise, des lentilles, studio",
            "studio, vise",
            "vise, studios",
            "avec Jean, Pierre et Marie",
        ] {
            assert_eq!(f.apply(dictated), dictated);
        }
        assert_eq!(f.apply("avec jean pierre"), "avec Jean Pierre");
    }
}
