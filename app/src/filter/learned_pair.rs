//! Guards on machine-learned misspelling→term pairs.
//!
//! User-typed pronunciations may rewrite any word. A pair inferred from an
//! edit may not: it has to look like a recognition error (phonetically close)
//! of a word the lexicon does not know, not like an ordinary word put in the
//! plural or conjugated.

use strsim::normalized_levenshtein;

use super::lexicon::{fold, is_common_word};

/// Cap on pairs learned from one edit. Beyond this the edit is a rewrite,
/// not a handful of ASR fixes, and nothing is learned from it.
pub(crate) const MAX_LEARNED_PAIRS: usize = 8;

const MIN_TOKEN_LEN: usize = 3;

/// Shortest stem two forms of one word share.
const MIN_STEM_LEN: usize = 3;

/// French and English endings, without accents, that a plural, an agreement
/// or a conjugation adds, removes or swaps. The conjugated ones are those of
/// the verbs in -er, which every new French verb joins. Only reached by words
/// the lexicon does not hold, but it misses many forms of common verbs
/// ("ajouterons").
const INFLECTIONS: [&str; 35] = [
    "", "e", "s", "es", "x", "ee", "ees", "le", "les", "r", "er", "z", "ez", "nt", "ent", "d",
    "ed", "ing", "ons", "ions", "iez", "ais", "ait", "aient", "erai", "eras", "era", "erons",
    "erez", "eront", "erais", "erait", "erions", "eriez", "eraient",
];

/// Same floor as derived phonetic matches in the dictionary filter.
pub(crate) const PHONETIC_SIMILARITY_FLOOR: f64 = 0.65;

/// High-frequency French and English function words that a *derived*
/// phonetic match must never replace. These are exactly the words most
/// likely to collide with a name added to the dictionary purely by
/// coincidence (short, common, phonetically generic). An explicit
/// user-typed pronunciation is the only thing allowed to override this list.
///
/// Extend this list as new false positives get reported; it is intentionally
/// a curated sample of common short words, not an exhaustive stopword corpus.
const PROTECTED_STOPWORDS: &[&str] = &[
    // French
    "dans", "donc", "des", "dont", "doit", "deux", "par", "pour", "pas", "peu", "peut", "plus",
    "avec", "sans", "sous", "sur", "vers", "chez", "mais", "car", "que", "qui", "quoi", "quand",
    "comme", "alors", "aussi", "bien", "bon", "cette", "cet", "ces", "ses", "son", "sa", "ton",
    "leur", "leurs", "nos", "vos", "tout", "tous", "toute", "toutes", "etre", "avoir", "fait",
    "faire", "dit", "dire", "cela", "ceci", "ainsi", "puis", "encore", "toujours", "jamais",
    "rien", "ici", // English
    "the", "then", "than", "this", "that", "these", "those", "with", "from", "have", "been",
    "were", "when", "what", "which", "who", "whom", "where", "there", "their", "they", "them",
    "will", "would", "could", "should", "just", "very", "also", "into", "onto", "over", "under",
    "about", "after", "before",
];

/// Removes accents from common French characters, folding them to their ASCII equivalents.
fn fold_french_diacritics(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'à' | 'â' | 'ä' => 'a',
            'î' | 'ï' => 'i',
            'ô' | 'ö' => 'o',
            'ù' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            _ => c,
        })
        .collect()
}

/// Checks whether a lowercase word is a protected stopword (optionally with accents).
pub(crate) fn is_protected_stopword(word_lower: &str) -> bool {
    let folded = fold_french_diacritics(word_lower);
    PROTECTED_STOPWORDS.contains(&folded.as_str())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WordPlace {
    /// Any word has a capital there, not only a name.
    SentenceStart,
    WithinSentence,
}

/// Whether a misspelling→term pair is close enough to an ASR error to keep.
pub(crate) fn is_learned_pair_acceptable(misspelling: &str, term: &str) -> bool {
    is_placed_pair_acceptable(misspelling, term, WordPlace::WithinSentence)
}

/// Same, for a word whose place in the dictation is known.
pub(crate) fn is_placed_pair_acceptable(misspelling: &str, term: &str, place: WordPlace) -> bool {
    let miss_len = misspelling.chars().count();
    let term_len = term.chars().count();
    if miss_len < MIN_TOKEN_LEN || term_len < MIN_TOKEN_LEN {
        return false;
    }
    if misspelling.eq_ignore_ascii_case(term) {
        return false;
    }
    if !is_one_word(misspelling) || !is_one_word(term) || differ_only_by_digits(misspelling, term) {
        return false;
    }
    if is_common_word(misspelling)
        || is_common_word(term)
        || is_inflection(misspelling, term, place)
    {
        return false;
    }
    let miss_lower = misspelling.to_lowercase();
    let similarity = normalized_levenshtein(&miss_lower, &term.to_lowercase());
    similarity >= PHONETIC_SIMILARITY_FLOOR
}

/// An address, a path or two words run together is no vocabulary, and a comma
/// would split the alias it is stored as.
fn is_one_word(token: &str) -> bool {
    token
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '\'' | '’' | '-' | '.' | '_'))
}

/// Another date, time or version number is another fact, not a better spelling.
fn differ_only_by_digits(misspelling: &str, term: &str) -> bool {
    let letters = |text: &str| {
        text.chars()
            .filter(|c| !c.is_numeric())
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    letters(misspelling) == letters(term)
}

/// Whether both are forms of one word. A term with a capital is a name, which
/// has no plural to agree with: "Kubernete" to "Kubernetes" is a real fix.
fn is_inflection(misspelling: &str, term: &str, place: WordPlace) -> bool {
    let is_name = match place {
        WordPlace::SentenceStart => term.chars().skip(1).any(char::is_uppercase),
        WordPlace::WithinSentence => term.chars().any(char::is_uppercase),
    };
    if is_name {
        return false;
    }
    let (heard, typed) = (fold(misspelling), fold(term));
    if heard == typed {
        // Only accents differ. On the last letter they make another form
        // ("briefé", "briefe"), before it another spelling.
        let ends_in_e_acute = |word: &str| word.to_lowercase().ends_with('é');
        return ends_in_e_acute(misspelling) != ends_in_e_acute(term);
    }
    let shared = heard
        .chars()
        .zip(typed.chars())
        .take_while(|(left, right)| left == right)
        .count();
    let is_ending_after = |stem: usize, word: &str| {
        let ending: String = word.chars().skip(stem).collect();
        INFLECTIONS.contains(&ending.as_str())
    };
    (MIN_STEM_LEN..=shared)
        .any(|stem| is_ending_after(stem, &heard) && is_ending_after(stem, &typed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_a_stopword_source() {
        assert!(!is_learned_pair_acceptable("pour", "Pierre"));
        assert!(!is_learned_pair_acceptable("par", "Pierre"));
        assert!(!is_learned_pair_acceptable("être", "other"));
    }

    #[test]
    fn rejects_an_unrelated_substitution() {
        assert!(!is_learned_pair_acceptable("pense", "crois"));
    }

    #[test]
    fn rejects_an_agreement_a_conjugation_and_ordinary_words() {
        for (heard, typed) in [
            ("rapport", "rapports"),
            ("rapports", "rapport"),
            ("déployer", "déployé"),
            ("envoie", "envoies"),
            ("report", "reports"),
            ("refactorer", "refactoré"),
            ("kubectl", "kubectls"),
            ("deploiment", "déploiement"),
        ] {
            assert!(!is_learned_pair_acceptable(heard, typed), "{heard} {typed}");
        }
    }

    #[test]
    fn rejects_two_forms_of_a_word_the_lexicon_does_not_hold() {
        for (heard, typed) in [
            ("ajouteront", "ajouterons"),
            ("testait", "testais"),
            ("testait", "testaient"),
            ("configurer", "configurait"),
            ("configurée", "configurait"),
            ("optimisait", "optimiserait"),
            ("transactionnel", "transactionnelle"),
            ("transactionnels", "transactionnelles"),
            ("briefé", "briefe"),
            ("paramétré", "paramètre"),
        ] {
            assert!(!is_common_word(heard) && !is_common_word(typed));
            assert!(!is_learned_pair_acceptable(heard, typed), "{heard} {typed}");
            assert!(!is_learned_pair_acceptable(typed, heard), "{typed} {heard}");
        }
    }

    #[test]
    fn rejects_another_number_and_what_is_not_one_word() {
        for (heard, typed) in [
            ("1400", "1500"),
            ("14h30", "14h35"),
            ("GPT4", "GPT5"),
            ("exempel@test.org", "exemple@test.org"),
            ("Olama,puis", "Ollama,puis"),
        ] {
            assert!(!is_learned_pair_acceptable(heard, typed), "{heard} {typed}");
        }
    }

    #[test]
    fn keeps_a_close_asr_misspelling() {
        for (heard, typed) in [
            ("Kubernetis", "Kubernetes"),
            ("Kubernete", "Kubernetes"),
            ("olama", "Ollama"),
            ("Damian", "Damien"),
            ("kubele", "kubelet"),
            ("grafane", "grafana"),
            ("openaï", "openai"),
            ("réfacto", "refacto"),
            ("postgrés", "postgres"),
        ] {
            assert!(is_learned_pair_acceptable(heard, typed), "{heard} {typed}");
        }
    }
}
