//! Participants a user adds to a meeting by hand, and the names suggested
//! while typing. Suggestions come from the participants of earlier meetings,
//! so no address book access is needed.

use std::collections::HashMap;

use strsim::normalized_damerau_levenshtein;

use crate::db::snippets::fold_trigger;
use crate::transcript::MeetingParticipant;

/// Below this many characters a query only matches by prefix or substring:
/// an edit distance over two letters matches almost anything.
const MIN_FUZZY_CHARS: usize = 3;
/// Similarity a query word needs with a name word to count as a typo of it.
const MIN_FUZZY_SIMILARITY: f64 = 0.6;
const PREFIX_SCORE: f64 = 1.0;
const SUBSTRING_SCORE: f64 = 0.85;
/// Keeps the best typo match under a substring match.
const FUZZY_WEIGHT: f64 = 0.8;

/// A participant seen in earlier meetings.
#[derive(Debug, Clone, PartialEq)]
pub struct KnownParticipant {
    pub name: String,
    pub email: Option<String>,
    /// How many meetings list this participant.
    pub meetings: u32,
    /// Position of the latest meeting listing them, 0 being the most recent.
    pub recency: usize,
}

/// Key two spellings of the same name share: case, accents and repeated
/// spaces are ignored.
pub fn fold_name(name: &str) -> String {
    fold_trigger(name)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Distinct participants of the given meetings, listed from the most recent
/// meeting to the oldest. The most recent spelling of a name wins, and so
/// does the most recent email known for it. The user is left out: added by
/// name, they would lose the mark that says who they are.
pub fn known_participants(
    meetings_newest_first: impl IntoIterator<Item = Vec<MeetingParticipant>>,
) -> Vec<KnownParticipant> {
    let mut known: Vec<KnownParticipant> = Vec::new();
    let mut index_by_key: HashMap<String, usize> = HashMap::new();
    for (recency, participants) in meetings_newest_first.into_iter().enumerate() {
        let mut counted_here: Vec<usize> = Vec::new();
        for participant in participants {
            let key = fold_name(&participant.name);
            if key.is_empty() || participant.is_current_user {
                continue;
            }
            let index = *index_by_key.entry(key).or_insert_with(|| {
                known.push(KnownParticipant {
                    name: participant.name.trim().to_string(),
                    email: None,
                    meetings: 0,
                    recency,
                });
                known.len() - 1
            });
            let entry = &mut known[index];
            if entry.email.is_none() {
                entry.email = participant.email;
            }
            if !counted_here.contains(&index) {
                counted_here.push(index);
                entry.meetings += 1;
            }
        }
    }
    known
}

fn word_score(query_word: &str, name_word: &str) -> f64 {
    if name_word.starts_with(query_word) {
        return PREFIX_SCORE;
    }
    if name_word.contains(query_word) {
        return SUBSTRING_SCORE;
    }
    let query_chars = query_word.chars().count();
    if query_chars < MIN_FUZZY_CHARS {
        return 0.0;
    }
    // A name still being typed is compared with the start of the word too.
    let typed_so_far: String = name_word.chars().take(query_chars + 1).collect();
    let similarity = normalized_damerau_levenshtein(query_word, name_word)
        .max(normalized_damerau_levenshtein(query_word, &typed_so_far));
    if similarity < MIN_FUZZY_SIMILARITY {
        return 0.0;
    }
    similarity * FUZZY_WEIGHT
}

/// How well a folded query matches a folded name, from 0 (no match) to 1.
/// Every word of the query has to match a word of the name.
fn match_score(query: &str, name: &str) -> f64 {
    if name.starts_with(query) {
        return PREFIX_SCORE;
    }
    let mut total = 0.0;
    let mut words = 0;
    for query_word in query.split(' ') {
        let best = name
            .split(' ')
            .map(|name_word| word_score(query_word, name_word))
            .fold(0.0, f64::max);
        if best == 0.0 {
            return 0.0;
        }
        total += best;
        words += 1;
    }
    // A whole-name prefix stays ahead of a first name or last name prefix.
    total / f64::from(words) * 0.95
}

/// The known participants closest to `query`, best match first, then the
/// most frequent, then the most recent. Names already in `present` are left
/// out. An empty query lists the usual participants.
pub fn suggest_participants(
    query: &str,
    known: &[KnownParticipant],
    present: &[MeetingParticipant],
    limit: usize,
) -> Vec<KnownParticipant> {
    let query = fold_name(query);
    let present: Vec<String> = present.iter().map(|p| fold_name(&p.name)).collect();
    let mut scored: Vec<(f64, &KnownParticipant)> = known
        .iter()
        .filter_map(|candidate| {
            let name = fold_name(&candidate.name);
            if present.contains(&name) {
                return None;
            }
            let score = if query.is_empty() {
                PREFIX_SCORE
            } else {
                match_score(&query, &name)
            };
            (score > 0.0).then_some((score, candidate))
        })
        .collect();
    scored.sort_by(|(score_a, a), (score_b, b)| {
        score_b
            .total_cmp(score_a)
            .then(b.meetings.cmp(&a.meetings))
            .then(a.recency.cmp(&b.recency))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(_, candidate)| candidate.clone())
        .collect()
}

/// Adds `name` to the meeting unless it is blank or already there. A name
/// known from earlier meetings takes its usual spelling and email.
pub fn add_participant(
    participants: &mut Vec<MeetingParticipant>,
    name: &str,
    known: &[KnownParticipant],
) -> bool {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let key = fold_name(&name);
    if key.is_empty() || participants.iter().any(|p| fold_name(&p.name) == key) {
        return false;
    }
    let usual = known.iter().find(|k| fold_name(&k.name) == key);
    participants.push(MeetingParticipant {
        name: usual.map_or(name, |k| k.name.clone()),
        email: usual.and_then(|k| k.email.clone()),
        is_organizer: false,
        is_current_user: false,
    });
    true
}

/// Removes the participant at `index`. The name guards against an index
/// taken from a list that changed since it was displayed.
pub fn remove_participant(
    participants: &mut Vec<MeetingParticipant>,
    index: usize,
    name: &str,
) -> bool {
    if participants.get(index).is_none_or(|p| p.name != name) {
        return false;
    }
    participants.remove(index);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn participant(name: &str, email: Option<&str>) -> MeetingParticipant {
        MeetingParticipant {
            name: name.to_string(),
            email: email.map(str::to_string),
            is_organizer: false,
            is_current_user: false,
        }
    }

    fn history() -> Vec<KnownParticipant> {
        known_participants(vec![
            vec![
                participant("Damien Goehrig", None),
                participant("Alice Martin", Some("alice@corp.com")),
            ],
            vec![
                participant("damien goehrig", Some("damien@corp.com")),
                participant("Élodie Durand", None),
            ],
            vec![
                participant("ALICE MARTIN", Some("old@corp.com")),
                participant("Alicia Gomez", None),
                participant("  ", None),
            ],
            vec![participant("Alice Martin", None)],
        ])
    }

    fn names(suggestions: &[KnownParticipant]) -> Vec<&str> {
        suggestions.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn history_merges_spellings_and_keeps_the_latest_name_and_email() {
        let known = history();
        assert_eq!(
            names(&known),
            vec![
                "Damien Goehrig",
                "Alice Martin",
                "Élodie Durand",
                "Alicia Gomez"
            ]
        );
        assert_eq!(known[0].email.as_deref(), Some("damien@corp.com"));
        assert_eq!(known[0].meetings, 2);
        assert_eq!(known[1].email.as_deref(), Some("alice@corp.com"));
        assert_eq!(known[1].meetings, 3);
        assert_eq!(known[3].recency, 2);
    }

    #[test]
    fn a_participant_listed_twice_in_a_meeting_counts_once() {
        let known = known_participants(vec![vec![
            participant("Alice Martin", None),
            participant("alice martin", None),
            MeetingParticipant {
                is_current_user: true,
                ..participant("Moi", None)
            },
        ]]);
        assert_eq!(known.len(), 1);
        assert_eq!(known[0].meetings, 1);
    }

    #[test]
    fn a_typo_without_accents_still_finds_the_name() {
        let known = history();
        assert_eq!(
            names(&suggest_participants("gorig", &known, &[], 5)),
            vec!["Damien Goehrig"]
        );
        assert_eq!(
            names(&suggest_participants("elodie", &known, &[], 5)),
            vec!["Élodie Durand"]
        );
        assert_eq!(
            names(&suggest_participants("damein goe", &known, &[], 5)),
            vec!["Damien Goehrig"]
        );
    }

    #[test]
    fn a_prefix_ranks_first_then_frequency_breaks_ties() {
        let known = history();
        assert_eq!(
            names(&suggest_participants("ali", &known, &[], 5)),
            vec!["Alice Martin", "Alicia Gomez"]
        );
        // "mar" starts a last name: behind nothing here, but it does match.
        assert_eq!(
            names(&suggest_participants("mar", &known, &[], 5)),
            vec!["Alice Martin"]
        );
        assert!(suggest_participants("zzz", &known, &[], 5).is_empty());
        // Two letters never match by edit distance.
        assert!(suggest_participants("xo", &known, &[], 5).is_empty());
    }

    #[test]
    fn an_empty_query_lists_the_usual_participants_not_already_present() {
        let known = history();
        let present = vec![participant("alice martin", None)];
        assert_eq!(
            names(&suggest_participants("", &known, &present, 2)),
            vec!["Damien Goehrig", "Élodie Durand"]
        );
    }

    #[test]
    fn adding_takes_the_usual_spelling_and_refuses_duplicates() {
        let known = history();
        let mut participants = Vec::new();
        assert!(add_participant(
            &mut participants,
            "  alice   martin ",
            &known
        ));
        assert_eq!(
            participants,
            vec![participant("Alice Martin", Some("alice@corp.com"))]
        );
        assert!(!add_participant(&mut participants, "ALICE MARTIN", &known));
        assert!(!add_participant(&mut participants, "   ", &known));
        assert!(add_participant(&mut participants, "Nouvelle Venue", &known));
        assert_eq!(participants[1], participant("Nouvelle Venue", None));
    }

    #[test]
    fn removing_checks_the_name_at_the_index() {
        let mut participants = vec![participant("Alice", None), participant("Bob", None)];
        assert!(!remove_participant(&mut participants, 0, "Bob"));
        assert!(!remove_participant(&mut participants, 5, "Bob"));
        assert!(remove_participant(&mut participants, 1, "Bob"));
        assert_eq!(participants, vec![participant("Alice", None)]);
    }
}
