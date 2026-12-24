//! Whether a French rewrite still denies what the dictation denied. Speech
//! drops "ne", so a small model reads "personne est venu" as "une personne est
//! venue" and writes the opposite of what was said.

use super::polish::{is_filler_word, normalized_words, split_at_last_self_correction};
use super::polish_fidelity::is_among;

/// Which side of the comparison a text is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// "J'ai plus le temps" may deny: without "ne", "plus" does not tell.
    Dictated,
    Written,
}

/// What "personne" or "quelqu'un" stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Personne {
    Nobody,
    Somebody,
}

/// Words up to the next punctuation mark or conjunction. "N'" is spelled "ne".
struct Clause {
    words: Vec<String>,
}

fn clauses(text: &str) -> Vec<Clause> {
    text.split(['.', '!', '?', '\n', '\r', ',', ';', ':', '(', ')', '…'])
        .flat_map(|part| {
            let words = spelled_out(part);
            words
                .split(|word| matches!(word.as_str(), "et" | "mais" | "puis" | "donc" | "car"))
                .filter(|words| !words.is_empty())
                .map(|words| Clause {
                    words: words.to_vec(),
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

fn spelled_out(text: &str) -> Vec<String> {
    text.split(|ch: char| !ch.is_alphanumeric() && !matches!(ch, '\'' | '’'))
        .flat_map(|token| {
            let elided = token
                .strip_prefix(['n', 'N'])
                .and_then(|rest| rest.strip_prefix(['\'', '’']));
            // Without its accent it would be the article.
            if token.to_lowercase() == "là" {
                return vec!["là".to_string()];
            }
            let mut words = normalized_words(elided.unwrap_or(token));
            if elided.is_some() {
                words.insert(0, "ne".to_string());
            }
            words
        })
        .collect()
}

/// Leaves out what the speaker took back: "il vient pas non attends il vient".
/// A correction that opens a sentence, "ah non attends", takes back the one
/// before.
fn clauses_that_stand(text: &str) -> Vec<Clause> {
    let mut sentences: Vec<Vec<Clause>> = Vec::new();
    for sentence in text.split(['.', '!', '?', '\n', '\r', '…']) {
        let mut standing = sentence;
        if let Some((taken_back, kept)) = split_at_last_self_correction(sentence) {
            if normalized_words(taken_back)
                .iter()
                .all(|word| is_interjection(word))
            {
                sentences.pop();
            }
            standing = kept;
        }
        let standing = clauses(standing);
        if !standing.is_empty() {
            sentences.push(standing);
        }
    }
    sentences.into_iter().flatten().collect()
}

/// Says nothing that a correction could take back.
fn is_interjection(word: &str) -> bool {
    is_filler_word(word)
        || matches!(
            word,
            "ah" | "oh" | "ben" | "bah" | "bon" | "enfin" | "mais" | "non"
        )
}

impl Clause {
    fn word(&self, index: usize) -> &str {
        self.words.get(index).map_or("", String::as_str)
    }

    fn before(&self, index: usize, distance: usize) -> &str {
        index
            .checked_sub(distance)
            .map_or("", |index| self.word(index))
    }

    /// After "un" or "cette", "pas" and "personne" are nouns. One adjective
    /// may stand between: "la même personne".
    fn is_noun(&self, index: usize) -> bool {
        let determiner = if is_adjective(self.before(index, 1)) {
            2
        } else {
            1
        };
        is_determiner(self.before(index, determiner))
            // "Pas une personne" is nobody.
            && !matches!(self.before(index, determiner + 1), "pas" | "ni" | "sans")
    }

    fn personne(&self, index: usize) -> Option<Personne> {
        match self.word(index) {
            "quelqu" => Some(Personne::Somebody),
            "personne" if self.is_noun(index) || matches!(self.before(index, 1), "par" | "en") => {
                Some(Personne::Somebody)
            }
            "personne" => Some(Personne::Nobody),
            _ => None,
        }
    }

    /// Whether the word at `index` denies the words around it.
    fn is_denial(&self, index: usize) -> bool {
        match self.word(index) {
            // "Il la pas vu" is "il l'a pas vu": the noun is masculine.
            "pas" => {
                (!self.is_noun(index) || matches!(self.before(index, 1), "la" | "ma" | "ta" | "sa"))
                    && self.word(index + 1) != "mal"
            }
            "jamais" => self.before(index, 1) != "si",
            "rien" | "aucun" | "aucune" => true,
            "personne" => self.personne(index) == Some(Personne::Nobody),
            _ => false,
        }
    }

    /// Whether the clause denies something, in any wording.
    fn denies(&self, source: Source) -> bool {
        (0..self.words.len()).any(|index| {
            let word = self.word(index);
            word == "ne" || self.is_denial(index) || is_other_denial(word, source)
        })
    }

    fn mentions(&self, word: &str) -> bool {
        let stem = |word: &str| word.trim_end_matches(['e', 's']).to_string();
        is_among(word, &self.words)
            || self
                .words
                .iter()
                .any(|other| !stem(word).is_empty() && stem(other) == stem(word))
    }

    /// "Indisponible" for "pas disponible".
    fn negates_by_prefix(&self, word: &str) -> bool {
        ["in", "im", "ir", "il", "me", "mal"].iter().any(|prefix| {
            self.words
                .iter()
                .any(|other| other.strip_prefix(prefix) == Some(word))
        })
    }

    /// The words the denial at `index` bears on: its verb, or what follows
    /// when the verb only helps ("j'ai rien vu", "c'est pas grave").
    fn denied(&self, index: usize) -> Vec<&str> {
        let before = self.words[..index]
            .iter()
            .rev()
            .map(String::as_str)
            .find(|word| !is_grammar(word));
        // "Y en a pas": nothing more follows, or only the next clause.
        let has_object = self.words[index.saturating_sub(3)..index]
            .iter()
            .any(|word| word == "en");
        let after = self.words[index + 1..]
            .iter()
            .enumerate()
            .take_while(|(distance, word)| !has_object && !is_subject(word, *distance))
            .map(|(_, word)| word.as_str())
            .find(|word| !is_grammar(word) && !is_auxiliary(word) && !is_modal(word));
        let verb = before.filter(|word| !is_auxiliary(word));
        match self.word(index) {
            // They may be the subject of the verb that follows.
            "personne" | "rien" => verb.into_iter().chain(after).collect(),
            "aucun" | "aucune" => after.or(verb).into_iter().collect(),
            // "Dis-lui de pas venir": an infinitive comes after its denial.
            _ if matches!(self.before(index, 1), "ne" | "de" | "pour") => {
                after.into_iter().collect()
            }
            _ => match verb {
                // "Faut pas oublier" may become "il faut penser à".
                Some(verb) if is_modal(verb) && !after.is_some_and(|w| w.starts_with("oubli")) => {
                    after.into_iter().chain([verb]).collect()
                }
                Some(verb) if is_modal(verb) => after.into_iter().collect(),
                Some(verb) => vec![verb],
                None => after.into_iter().collect(),
            },
        }
    }
}

/// Opens another clause, `distance` words after a negation. "Personne nous a
/// appelés" has an object there.
fn is_subject(word: &str, distance: usize) -> bool {
    match word {
        "je" | "j" | "tu" | "il" | "ils" | "elle" | "elles" | "on" => true,
        "nous" | "vous" => distance > 0,
        _ => false,
    }
}

fn is_determiner(word: &str) -> bool {
    word.chars().all(|ch| ch.is_ascii_digit()) && !word.is_empty()
        || matches!(
            word,
            "un" | "une"
                | "le"
                | "la"
                | "les"
                | "l"
                | "ce"
                | "cet"
                | "cette"
                | "ces"
                | "des"
                | "chaque"
                | "quelle"
                | "quelque"
                | "toute"
                | "ma"
                | "ta"
                | "sa"
                | "notre"
                | "votre"
                | "leur"
                | "deux"
                | "trois"
                | "quatre"
                | "cinq"
        )
}

fn is_adjective(word: &str) -> bool {
    matches!(
        word,
        "autre"
            | "belle"
            | "bonne"
            | "derniere"
            | "grande"
            | "jeune"
            | "mauvaise"
            | "meme"
            | "nouvelle"
            | "petite"
            | "premier"
            | "premiere"
            | "seule"
            | "vieille"
    )
}

/// Pronouns, articles and adverbs: they stand next to a negation and do not
/// tell what it denies.
fn is_grammar(word: &str) -> bool {
    word.chars().count() == 1 && word != "a"
        || matches!(
            word,
            "ne" | "je"
                | "tu"
                | "il"
                | "elle"
                | "on"
                | "nous"
                | "vous"
                | "ils"
                | "elles"
                | "me"
                | "te"
                | "se"
                | "le"
                | "la"
                | "les"
                | "lui"
                | "leur"
                | "en"
                | "ce"
                | "de"
                | "du"
                | "des"
                | "un"
                | "une"
                | "au"
                | "aux"
                | "que"
                | "qu"
                | "qui"
                | "si"
                | "mon"
                | "ma"
                | "mes"
                | "ton"
                | "ta"
                | "tes"
                | "son"
                | "sa"
                | "ses"
                | "notre"
                | "votre"
                | "cette"
                | "cet"
                | "ces"
                | "pour"
                | "par"
                | "dans"
                | "avec"
                | "encore"
                | "forcement"
                | "meme"
                | "plus"
                | "tout"
                | "toujours"
                | "tres"
                | "trop"
                | "vraiment"
                | "pas"
                | "rien"
                | "jamais"
                | "aucun"
                | "aucune"
                | "personne"
        )
}

fn is_auxiliary(word: &str) -> bool {
    matches!(
        word,
        "avoir"
            | "etre"
            | "ai"
            | "as"
            | "a"
            | "avons"
            | "avez"
            | "ont"
            | "avais"
            | "avait"
            | "avaient"
            | "aura"
            | "aurait"
            | "suis"
            | "es"
            | "est"
            | "sommes"
            | "etes"
            | "sont"
            | "etais"
            | "etait"
            | "etaient"
            | "ete"
            | "sera"
            | "serait"
    )
}

fn is_modal(word: &str) -> bool {
    matches!(
        word,
        "peux"
            | "peut"
            | "pouvez"
            | "pouvons"
            | "peuvent"
            | "veux"
            | "veut"
            | "voulez"
            | "voulons"
            | "veulent"
            | "dois"
            | "doit"
            | "devez"
            | "devons"
            | "doivent"
            | "faut"
            | "vais"
            | "vas"
            | "va"
            | "allez"
            | "allons"
            | "vont"
    )
}

/// Denies as well, but is not looked for: a rewrite may drop it for good.
fn is_other_denial(word: &str, source: Source) -> bool {
    match word {
        "ni" | "non" | "sans" | "nul" | "nulle" | "guere" | "impossible" | "incapable"
        | "inutile" | "absent" | "absente" | "manque" | "ignore" => true,
        "plus" => source == Source::Dictated,
        _ => false,
    }
}

/// How often `meaning` is said.
fn count(clauses: &[Clause], meaning: Personne) -> usize {
    clauses
        .iter()
        .flat_map(|clause| (0..clause.words.len()).map(|index| clause.personne(index)))
        .filter(|found| *found == Some(meaning))
        .count()
}

/// Whether `other` affirms what a clause of `denying` denies. A word that is
/// gone was reworded, not affirmed: "n'oublie pas de rappeler" may become
/// "veuillez rappeler". What the speaker took back is still in `said`, and may
/// stay next to what replaced it: "il ne vient pas lundi, il vient mardi".
fn affirms_what_was_denied(
    denying: &[Clause],
    other: &[Clause],
    source: Source,
    said: &[Clause],
) -> bool {
    // "Personne, à part Paul, n'est venu" puts the verb in another clause.
    let keeps_nobody = count(other, Personne::Nobody) >= count(denying, Personne::Nobody);
    // "Y en a pas" names nothing to look for.
    let denials = |clause: &Clause| {
        (0..clause.words.len())
            .filter(|index| clause.is_denial(*index))
            .count()
    };
    let wordings = |clause: &Clause| {
        (0..clause.words.len())
            .filter(|index| {
                clause.is_denial(*index) || is_other_denial(clause.word(*index), source)
            })
            .count()
    };
    let loses_a_denial =
        other.iter().map(wordings).sum::<usize>() < denying.iter().map(denials).sum::<usize>();
    denying.iter().any(|clause| {
        (0..clause.words.len())
            .filter(|index| clause.is_denial(*index))
            .filter(|index| !(keeps_nobody && clause.word(*index) == "personne"))
            .any(|index| {
                let words = clause.denied(index);
                if words.is_empty() {
                    return loses_a_denial;
                }
                let names_what_was_taken_back = clause.words.iter().any(|word| {
                    !is_grammar(word)
                        && !is_auxiliary(word)
                        && said.iter().any(|clause| clause.mentions(word))
                        && !other.iter().any(|clause| clause.mentions(word))
                });
                let keeps_both = names_what_was_taken_back
                    && words.iter().any(|word| {
                        said.iter()
                            .any(|clause| clause.mentions(word) && clause.denies(source))
                            && denying.iter().any(|clause| {
                                clause.mentions(word) && !clause.denies(Source::Written)
                            })
                    });
                if keeps_both {
                    return false;
                }
                let denied: Vec<bool> = words
                    .into_iter()
                    .flat_map(|word| {
                        other
                            .iter()
                            .filter(move |clause| clause.mentions(word))
                            .map(move |clause| {
                                clause.denies(source) || clause.negates_by_prefix(word)
                            })
                    })
                    .collect();
                !denied.is_empty() && !denied.contains(&true)
            })
    })
}

/// One long clause of a dictation without punctuation may hold another
/// negation, so "personne" is counted as well.
fn swaps_personne(said: &[Clause], written: &[Clause]) -> bool {
    let nobody = count(said, Personne::Nobody).cmp(&count(written, Personne::Nobody));
    let somebody = count(said, Personne::Somebody).cmp(&count(written, Personne::Somebody));
    nobody.is_ne() && somebody == nobody.reverse()
}

/// Whether the answer turned a denial into an affirmation, or the reverse.
pub(super) fn flips_negation(transcript: &str, answer: &str) -> bool {
    let said = clauses(transcript);
    let standing = clauses_that_stand(transcript);
    let written = clauses(answer);
    // Without punctuation a correction seems to take back all that was said.
    swaps_personne(&said, &written)
        || affirms_what_was_denied(&standing, &written, Source::Written, &[])
        || affirms_what_was_denied(&written, &standing, Source::Dictated, &said)
}

pub(super) fn says_nobody(text: &str) -> bool {
    count(&clauses(text), Personne::Nobody) > 0
}

#[cfg(test)]
mod tests {
    use super::{flips_negation, says_nobody};

    #[test]
    fn personne_is_nobody_unless_something_makes_it_a_noun() {
        for text in [
            "personne est venu",
            "j'ai vu personne hier",
            "y a personne au bureau",
            "aucune personne n'est venue",
            "pas une seule personne est venue",
        ] {
            assert!(says_nobody(text), "{text}");
        }
        for text in [
            "une personne est venue",
            "cette personne est venue",
            "la même personne a rappelé",
            "une seule personne a répondu",
            "l'autre personne attend",
            "1 personne est venue",
            "dix euros par personne",
            "il est venu en personne",
            "les personnes invitées sont là",
        ] {
            assert!(!says_nobody(text), "{text}");
        }
    }

    #[test]
    fn a_negation_may_change_its_wording() {
        for (said, written) in [
            (
                "c'est pas possible de venir demain",
                "Il est impossible de venir demain.",
            ),
            (
                "la salle est pas disponible lundi",
                "La salle est indisponible lundi.",
            ),
            (
                "faut pas oublier d'appeler paul",
                "Il faut penser à appeler Paul.",
            ),
            (
                "j'ai plus le temps de venir",
                "Je n'ai pas le temps de venir.",
            ),
            (
                "j'ai vu personne au bureau",
                "Je n'ai croisé personne au bureau.",
            ),
            (
                "il vient pas non attends il vient demain",
                "Il vient demain.",
            ),
            (
                "si jamais tu passes appelle moi",
                "Si tu passes, appelle-moi.",
            ),
            (
                "y avait pas mal de monde hier",
                "Il y avait beaucoup de monde hier.",
            ),
            ("tu viens demain n'est-ce pas", "Tu viens demain ?"),
            ("fais le premier pas demain", "Fais demain le premier pas."),
        ] {
            assert!(!flips_negation(said, written), "{said} / {written}");
        }
    }

    /// A dictation without punctuation runs one clause into the next.
    #[test]
    fn the_next_clause_says_nothing_of_a_negation() {
        for (said, written) in [
            (
                "il est pas là je le rappelle demain",
                "Il n'est pas là, je le rappelle demain.",
            ),
            (
                "il est pas là marc arrive demain",
                "Il n'est pas là, Marc arrive demain.",
            ),
            (
                "y en a pas on doit en commander",
                "Il n'y en a pas, on doit en commander.",
            ),
            (
                "y en a pas marc doit en commander",
                "Il n'y en a pas, Marc doit en commander.",
            ),
            (
                "c'est pas ça je voulais dire lundi",
                "Ce n'est pas ça, je voulais dire lundi.",
            ),
            (
                "j'en vois aucun tu peux regarder",
                "Je n'en vois aucun, tu peux regarder.",
            ),
            (
                "c'est pas bien marc doit le savoir",
                "Ce n'est pas bien, Marc doit le savoir.",
            ),
            (
                "personne nous a rappelés on attend",
                "Personne ne nous a rappelés, on attend.",
            ),
        ] {
            assert!(!flips_negation(said, written), "{said} / {written}");
        }
        for (said, written) in [
            (
                "il est pas là je le rappelle demain",
                "Il est là, je le rappelle demain.",
            ),
            (
                "y en a pas on doit en commander",
                "Il y en a, on doit en commander.",
            ),
            (
                "c'est pas ça je voulais dire lundi",
                "C'est ça, je voulais dire lundi.",
            ),
            (
                "j'en vois aucun tu peux regarder",
                "J'en vois un, tu peux regarder.",
            ),
            (
                "personne nous a rappelés on attend",
                "On nous a rappelés, on attend.",
            ),
        ] {
            assert!(flips_negation(said, written), "{said} / {written}");
        }
    }

    #[test]
    fn a_negation_elsewhere_does_not_hide_a_flip() {
        for (said, written) in [
            (
                "je l'ai pas vu j'ai pas le temps",
                "Je l'ai vu, je n'ai pas le temps.",
            ),
            (
                "il vient demain mais j'ai rien reçu",
                "Il ne vient pas demain, mais je n'ai rien reçu.",
            ),
            (
                "c'est pas grave j'ai rien cassé",
                "C'est grave, je n'ai rien cassé.",
            ),
            ("il a jamais répondu", "Il a répondu."),
            (
                "personne a appelé j'ai rien raté",
                "Quelqu'un a appelé, je n'ai rien raté.",
            ),
        ] {
            assert!(flips_negation(said, written), "{said} / {written}");
        }
    }
}
