//! Voice snippets in a dictation: where a spoken trigger counts, what its text
//! becomes, and how that text stays out of the rewrite.
//!
//! The rewrite sees a marker in place of each snippet. When it loses or
//! repeats one, the dictation goes out as heard, with its snippets.

use std::cmp::Reverse;

use chrono::{Local, NaiveDateTime};
use serde::{Deserialize, Serialize};
use unicode_normalization::char::is_combining_mark;

use crate::db::dictation::DictationRewrite;
use crate::db::snippets::{SnippetEntry, fold_trigger};
use crate::filter::text_filler::{FillerRemovalFilter, ends_sentence};
use crate::i18n::{self, UiLocale};
use crate::summary::{PolishOutcome, PolishRejection};

/// Where in a dictation a trigger counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnippetPlacement {
    Start,
    Anywhere,
}

impl SnippetPlacement {
    pub const ALL: [Self; 2] = [Self::Start, Self::Anywhere];

    /// Stored spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Anywhere => "anywhere",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|placement| placement.as_str() == value)
    }

    /// What a new snippet starts with: one word alone is too likely to be
    /// said for itself in the middle of a sentence.
    pub fn suggested_for(trigger: &str) -> Self {
        let words = trigger
            .split_whitespace()
            .filter(|word| word.chars().any(char::is_alphanumeric))
            .count();
        if words >= 2 {
            Self::Anywhere
        } else {
            Self::Start
        }
    }
}

/// Greetings, answers and small words said all the time, next to the
/// function words of `lid`. A sample per language, not a corpus.
const EVERYDAY_WORDS: [&str; 10] = [
    // English
    "hello hi hey ok okay yes no thanks thank please so well now today tomorrow good me my we he \
     she it be do go of to in on at or if as an",
    // French
    "salut bonsoir accord ça si quand moi toi lui leur voici suis ai avons avez aujourd hui qu",
    // German
    "hallo ja nein danke bitte gut und der die das ich wir sie es ist ein eine mit auf für nicht \
     auch heute morgen",
    // Spanish
    "hola gracias sí por favor vale el los las una que con para bueno hoy mañana",
    // Italian
    "ciao grazie sì per favore va bene lo gli di che oggi domani",
    // Brazilian Portuguese
    "olá oi obrigado obrigada sim não os um uma em com hoje amanhã bom",
    // Dutch
    "hoi nee dank je bedankt alsjeblieft goed het een van niet vandaag",
    // Polish
    "cześć tak nie dzięki dziękuję proszę dobrze na jest dziś jutro",
    // Ukrainian
    "привіт так ні дякую будь ласка добре та це сьогодні",
    // Russian
    "привет да нет спасибо пожалуйста хорошо на это сегодня завтра",
];

/// Whether a trigger is made only of words said all the time: it would often
/// go out when it was not meant. Advice for the settings, never a refusal.
pub fn is_too_common(trigger: &str) -> bool {
    let words = lexemes(trigger);
    !words.is_empty()
        && words.iter().all(|word| {
            let mut chars = word.key.chars();
            let one_letter =
                chars.next().is_some_and(char::is_alphabetic) && chars.next().is_none();
            one_letter
                || crate::lid::stopwords()
                    .chain(EVERYDAY_WORDS.into_iter().flat_map(str::split_whitespace))
                    .any(|common| fold_trigger(common) == word.key)
        })
}

/// A word or a symbol of a text: what a trigger is compared on. Punctuation
/// is left out, the engine adds and drops it freely.
struct Lexeme {
    key: String,
    start: usize,
    end: usize,
}

fn is_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '.' | ','
            | ';'
            | ':'
            | '!'
            | '?'
            | '¡'
            | '¿'
            | '…'
            | '\''
            | '’'
            | '‘'
            | '"'
            | '“'
            | '”'
            | '„'
            | '«'
            | '»'
            | '('
            | ')'
            | '['
            | ']'
            | '{'
            | '}'
            | '/'
            | '_'
            | '-'
            | '\u{2010}'..='\u{2015}'
    )
}

fn lexemes(text: &str) -> Vec<Lexeme> {
    let is_word_char = |ch: char| ch.is_alphanumeric() || is_combining_mark(ch);
    let mut found = Vec::new();
    let mut rest = text.char_indices().peekable();
    while let Some((start, first)) = rest.next() {
        if first.is_whitespace() || is_punctuation(first) {
            continue;
        }
        let mut end = start + first.len_utf8();
        if is_word_char(first) {
            while let Some((at, ch)) = rest.next_if(|(_, ch)| is_word_char(*ch)) {
                end = at + ch.len_utf8();
            }
        }
        let key = fold_trigger(&text[start..end]);
        if !key.is_empty() {
            found.push(Lexeme { key, start, end });
        }
    }
    found
}

/// Whether `text[start..end]` is only a part of a hyphenated word, as "mail"
/// in "e-mail".
fn is_inside_compound(text: &str, start: usize, end: usize) -> bool {
    let joins = |ch: Option<char>| matches!(ch, Some('-' | '_' | '\u{2010}' | '\u{2011}'));
    let in_word = |ch: Option<char>| ch.is_some_and(char::is_alphanumeric);
    let mut before = text[..start].chars().rev();
    let mut after = text[end..].chars();
    (joins(before.next()) && in_word(before.next()))
        || (joins(after.next()) && in_word(after.next()))
}

struct TriggerWord {
    key: String,
    /// The trigger itself has the end of a sentence before this word, as in
    /// "M. Dupont".
    after_sentence_end: bool,
}

struct Trigger<'a> {
    snippet: &'a SnippetEntry,
    words: Vec<TriggerWord>,
    /// Punctuation the trigger was saved with after its last word.
    tail: &'a str,
}

struct SpokenTrigger<'a> {
    snippet: &'a SnippetEntry,
    /// Bytes of the dictation the snippet stands for.
    start: usize,
    end: usize,
    /// Words of the dictation the snippet stands for.
    first_word: usize,
    next_word: usize,
}

impl<'a> Trigger<'a> {
    fn of(snippet: &'a SnippetEntry) -> Option<Self> {
        let words = lexemes(&snippet.trigger);
        let tail = snippet.trigger[words.last()?.end..].trim();
        let ends = std::iter::once(false).chain(
            words
                .windows(2)
                .map(|pair| ends_sentence(&snippet.trigger[pair[0].end..pair[1].start])),
        );
        Some(Self {
            snippet,
            tail,
            words: ends
                .zip(&words)
                .map(|(after_sentence_end, word)| TriggerWord {
                    key: word.key.clone(),
                    after_sentence_end,
                })
                .collect(),
        })
    }

    fn length(&self) -> usize {
        self.words
            .iter()
            .map(|word| word.key.chars().count() + 1)
            .sum()
    }

    fn said_at(
        &self,
        text: &str,
        words: &[Lexeme],
        hesitations: &[bool],
        first_word: usize,
    ) -> Option<SpokenTrigger<'a>> {
        let start = words.get(first_word)?.start;
        let mut end = start;
        let mut at = first_word;
        for (index, expected) in self.words.iter().enumerate() {
            while index > 0 && hesitations.get(at) == Some(&true) && words[at].key != expected.key {
                at += 1;
            }
            let word = words.get(at).filter(|word| word.key == expected.key)?;
            if index > 0 && !expected.after_sentence_end && ends_sentence(&text[end..word.start]) {
                return None;
            }
            end = word.end;
            at += 1;
        }
        // Only a symbol at either end of a trigger can touch a word: "C++11".
        let in_word = |ch: Option<char>| ch.is_some_and(char::is_alphanumeric);
        if in_word(text[..start].chars().next_back()) || in_word(text[end..].chars().next()) {
            return None;
        }
        if self.snippet.placement == SnippetPlacement::Anywhere
            && is_inside_compound(text, start, end)
        {
            return None;
        }
        let after = &text[end..];
        let spaces = after.len() - after.trim_start().len();
        if !self.tail.is_empty() && after[spaces..].starts_with(self.tail) {
            end += spaces + self.tail.len();
        }
        Some(SpokenTrigger {
            snippet: self.snippet,
            start,
            end,
            first_word,
            next_word: at,
        })
    }
}

/// The triggers said in `text`, in order. The longest one wins where several
/// begin on the same word.
fn spoken_triggers<'a>(
    text: &str,
    words: &[Lexeme],
    hesitations: &[bool],
    snippets: &'a [SnippetEntry],
) -> Vec<SpokenTrigger<'a>> {
    let mut triggers: Vec<Trigger> = snippets.iter().filter_map(Trigger::of).collect();
    // Stable, so triggers of one length keep the list order.
    triggers.sort_by_key(|trigger| Reverse(trigger.length()));

    let mut spoken = Vec::new();
    let mut at_start = true;
    let mut at = 0;
    while at < words.len() {
        let found = triggers
            .iter()
            .filter(|trigger| match trigger.snippet.placement {
                SnippetPlacement::Start => at_start,
                SnippetPlacement::Anywhere => true,
            })
            .find_map(|trigger| trigger.said_at(text, words, hesitations, at));
        match found {
            Some(trigger) => {
                at_start = false;
                at = trigger.next_word;
                spoken.push(trigger);
            }
            None => {
                at_start &= hesitations[at];
                at += 1;
            }
        }
    }
    spoken
}

/// What the clipboard variable is called between braces.
const CLIPBOARD: &str = "clipboard";

/// Where the variables of a snippet take their value.
pub struct SnippetContext {
    pub locale: UiLocale,
    pub now: NaiveDateTime,
    /// The text of the clipboard, when it holds some. Only read for a
    /// snippet that asks for it.
    pub clipboard: fn() -> Option<String>,
}

impl SnippetContext {
    pub fn live(locale: UiLocale) -> Self {
        Self {
            locale,
            now: Local::now().naive_local(),
            clipboard: crate::clipboard::text,
        }
    }

    /// Braces around anything else than a variable stay as they were written.
    fn expand(&self, expansion: &str) -> DictationText {
        let date = i18n::fill(
            self.locale.strings().messages.date,
            &[
                ("day", &self.now.format("%d")),
                ("month", &self.now.format("%m")),
                ("year", &self.now.format("%Y")),
            ],
        );
        let time = self.now.format("%H:%M");
        let recorded = i18n::fill(expansion, &[("date", &date), ("time", &time)]);
        if !recorded.contains(&format!("{{{CLIPBOARD}}}")) {
            return DictationText::without_clipboard(recorded);
        }
        let held = (self.clipboard)().unwrap_or_default();
        DictationText {
            pasted: i18n::fill(
                expansion,
                &[("date", &date), ("time", &time), (CLIPBOARD, &held)],
            ),
            recorded,
        }
    }
}

/// A finished dictation. Never `Debug`: it can hold the clipboard.
#[derive(Default)]
pub struct DictationText {
    pub pasted: String,
    /// What the history keeps: `pasted`, with `{clipboard}` left in place of
    /// what the clipboard held.
    pub recorded: String,
}

impl DictationText {
    pub fn without_clipboard(text: String) -> Self {
        Self {
            recorded: text.clone(),
            pasted: text,
        }
    }

    pub fn holds_clipboard(&self) -> bool {
        self.pasted != self.recorded
    }

    fn push(&mut self, text: &str) {
        self.pasted.push_str(text);
        self.recorded.push_str(text);
    }

    fn push_snippet(&mut self, snippet: &Self) {
        self.pasted.push_str(&snippet.pasted);
        self.recorded.push_str(&snippet.recorded);
    }
}

enum Part {
    Spoken(String),
    Snippet(DictationText),
}

/// Stands for a snippet in the text to rewrite, with its rank after it.
const MARKER: &str = "SNIPPET";

/// Punctuation kept against the snippet, without the space the engine or
/// French typography puts before it.
const ATTACHED_PUNCTUATION: [char; 6] = ['.', ',', '!', '?', ':', ';'];

fn after_snippet(rest: &str) -> String {
    let trimmed = rest.trim_start();
    if trimmed.len() == rest.len() || trimmed.starts_with(ATTACHED_PUNCTUATION) {
        trimmed.to_string()
    } else {
        format!(" {trimmed}")
    }
}

/// A dictation in which at least one trigger was said.
pub struct SnippetDictation {
    parts: Vec<Part>,
    said_alone: bool,
}

impl SnippetDictation {
    /// `None` when no trigger is said in `text`.
    pub fn find(text: &str, snippets: &[SnippetEntry], context: &SnippetContext) -> Option<Self> {
        let text = text.trim();
        let words = lexemes(text);
        let fillers = FillerRemovalFilter::new(context.locale);
        let hesitations: Vec<bool> = words
            .iter()
            .map(|word| fillers.is_hesitation(&text[word.start..word.end], text))
            .collect();
        let spoken = spoken_triggers(text, &words, &hesitations, snippets);
        let first = spoken.first()?;

        let only_hesitations = |from: usize, to: usize| hesitations[from..to].iter().all(|h| *h);
        let mut said_alone = true;
        let mut heard_until = 0;
        for trigger in &spoken {
            said_alone &= only_hesitations(heard_until, trigger.first_word);
            heard_until = trigger.next_word;
        }
        said_alone &= only_hesitations(heard_until, words.len());

        let mut parts = Vec::new();
        let hesitates_first = first.first_word > 0 && only_hesitations(0, first.first_word);
        if !said_alone && !hesitates_first {
            parts.push(Part::Spoken(text[..first.start].to_string()));
        }
        for (rank, trigger) in spoken.iter().enumerate() {
            parts.push(Part::Snippet(context.expand(&trigger.snippet.expansion)));
            let after = match spoken.get(rank + 1) {
                Some(next) if said_alone && next.first_word > trigger.next_word => " ".to_string(),
                Some(next) => after_snippet(&text[trigger.end..next.start]),
                None if said_alone => String::new(),
                None => after_snippet(&text[trigger.end..]),
            };
            parts.push(Part::Spoken(after));
        }
        Some(Self { parts, said_alone })
    }

    /// The dictation with a marker for each snippet, or `None` when nothing
    /// was said around them.
    pub fn text_to_rewrite(&self) -> Option<String> {
        if self.said_alone {
            return None;
        }
        let mut text = String::new();
        let mut rank = 0;
        for part in &self.parts {
            match part {
                Part::Spoken(spoken) => text.push_str(spoken),
                Part::Snippet(_) => {
                    rank += 1;
                    text.push_str(&format!("{MARKER}{rank}"));
                }
            }
        }
        Some(text)
    }

    /// The dictation as heard, with its snippets.
    pub fn as_heard(&self) -> DictationText {
        let mut text = DictationText::default();
        for part in &self.parts {
            match part {
                Part::Spoken(spoken) => text.push(spoken),
                Part::Snippet(snippet) => text.push_snippet(snippet),
            }
        }
        text
    }

    /// Put the snippets back in `text`, what [`Self::text_to_rewrite`]
    /// became.
    pub fn restore(
        &self,
        text: &str,
        rewrite: DictationRewrite,
    ) -> (DictationText, DictationRewrite) {
        if let Some(text) = self.replace_markers(text) {
            return (text, rewrite);
        }
        let outcome = match rewrite.outcome {
            PolishOutcome::Changed | PolishOutcome::Unchanged => {
                PolishOutcome::Rejected(PolishRejection::SnippetAltered)
            }
            kept @ (PolishOutcome::Rejected(_)
            | PolishOutcome::Error(_)
            | PolishOutcome::TimedOut
            | PolishOutcome::Skipped(_)) => kept,
        };
        (self.as_heard(), DictationRewrite { outcome, ..rewrite })
    }

    /// `None` unless every marker is there exactly once.
    fn replace_markers(&self, rewritten: &str) -> Option<DictationText> {
        let mut waiting: Vec<Option<&DictationText>> = self
            .parts
            .iter()
            .filter_map(|part| match part {
                Part::Spoken(_) => None,
                Part::Snippet(snippet) => Some(Some(snippet)),
            })
            .collect();
        let mut text = DictationText::default();
        let mut rest = rewritten;
        while let Some(at) = rest.find(MARKER) {
            let (before, marked) = rest.split_at(at);
            let after = &marked[MARKER.len()..];
            let unranked = after.trim_start_matches(|ch: char| ch.is_ascii_digit());
            let rank: usize = after[..after.len() - unranked.len()].parse().ok()?;
            if before.ends_with(char::is_alphanumeric)
                || unranked.starts_with(char::is_alphanumeric)
            {
                return None;
            }
            text.push(before);
            text.push_snippet(waiting.get_mut(rank.checked_sub(1)?)?.take()?);
            rest = unranked;
        }
        text.push(rest);
        waiting.iter().all(Option::is_none).then_some(text)
    }
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;
    use crate::summary::PolishSkip;

    fn snippet(trigger: &str, expansion: &str, placement: SnippetPlacement) -> SnippetEntry {
        SnippetEntry {
            id: 1,
            trigger: trigger.to_string(),
            expansion: expansion.to_string(),
            placement,
            created_at: String::new(),
        }
    }

    fn anywhere(trigger: &str, expansion: &str) -> SnippetEntry {
        snippet(trigger, expansion, SnippetPlacement::Anywhere)
    }

    fn at_start(trigger: &str, expansion: &str) -> SnippetEntry {
        snippet(trigger, expansion, SnippetPlacement::Start)
    }

    fn context(locale: UiLocale, clipboard: fn() -> Option<String>) -> SnippetContext {
        SnippetContext {
            locale,
            now: NaiveDate::from_ymd_opt(2026, 3, 7)
                .and_then(|day| day.and_hms_opt(9, 5, 0))
                .expect("a valid time"),
            clipboard,
        }
    }

    fn find(text: &str, snippets: &[SnippetEntry]) -> Option<SnippetDictation> {
        SnippetDictation::find(text, snippets, &context(UiLocale::Fr, || None))
    }

    /// What is pasted when nothing is rewritten.
    fn heard(text: &str, snippets: &[SnippetEntry]) -> Option<String> {
        find(text, snippets).map(|dictation| dictation.as_heard().pasted)
    }

    fn restored(
        dictation: &SnippetDictation,
        text: &str,
        outcome: PolishOutcome,
    ) -> (DictationText, PolishOutcome) {
        let (text, rewrite) = dictation.restore(text, DictationRewrite::without_attempt(outcome));
        (text, rewrite.outcome)
    }

    /// SOU-338 AC1.
    #[test]
    fn a_trigger_inside_a_sentence_is_replaced_at_word_boundaries() {
        let snippets = [anywhere("mon adresse", "12 rue des Lilas")];
        for (text, expected) in [
            (
                "Livrez à mon adresse avant midi.",
                Some("Livrez à 12 rue des Lilas avant midi."),
            ),
            ("Voici Mon Adresse.", Some("Voici 12 rue des Lilas.")),
            ("Voici mon, adresse ?", Some("Voici 12 rue des Lilas?")),
            ("Voici mon euh adresse", Some("Voici 12 rue des Lilas")),
            (
                "(mon adresse) reste ici",
                Some("(12 rue des Lilas) reste ici"),
            ),
            ("Voici mon adressement", None),
            ("Voici timon adresse", None),
            ("C'est le mon. Adresse inconnue.", None),
        ] {
            assert_eq!(heard(text, &snippets).as_deref(), expected, "{text}");
        }
        let mail = [anywhere("mail pro", "damien@example.com")];
        assert_eq!(heard("Envoie un e-mail pro", &mail), None);
        assert_eq!(heard("Un mail pro-forma", &mail), None);
    }

    #[test]
    fn a_hesitation_between_two_pauses_does_not_split_a_trigger() {
        let snippets = [anywhere("mon adresse", "12 rue des Lilas")];
        for (text, expected) in [
            (
                "Voici mon... euh... adresse.",
                Some("Voici 12 rue des Lilas."),
            ),
            ("Voici mon..., adresse.", Some("Voici 12 rue des Lilas.")),
            ("C'est le mon... euh. Adresse inconnue.", None),
        ] {
            assert_eq!(heard(text, &snippets).as_deref(), expected, "{text}");
        }
    }

    /// SOU-353 AC4: the live text has lost its hesitations when the triggers
    /// are looked for.
    #[test]
    fn a_trigger_cut_by_a_hesitation_is_replaced_after_the_filler_filter() {
        use crate::filter::{PipelineConfig, build_text_filters};
        let config = PipelineConfig {
            vad_model_path: None,
            filler_removal_enabled: true,
            dictionary_correction_enabled: false,
            ui_locale: UiLocale::Fr,
        };
        let chain = build_text_filters(&config, vec![], &[], &[]);
        let snippets = [anywhere("mon adresse", "12 rue des Lilas")];
        for (dictated, expected) in [
            (
                "Voici mon... euh... adresse.",
                Some("Voici 12 rue des Lilas."),
            ),
            ("Voici mon… euh… adresse.", Some("Voici 12 rue des Lilas.")),
            ("C'est le mon. Euh. Adresse inconnue.", None),
        ] {
            let word_by_word = dictated
                .split(' ')
                .map(|word| chain.apply(word))
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            for live in [chain.apply(dictated), word_by_word] {
                assert_eq!(heard(&live, &snippets).as_deref(), expected, "{live}");
            }
        }
    }

    #[test]
    fn every_trigger_of_a_dictation_is_replaced_and_the_longest_wins() {
        let snippets = [
            anywhere("mon adresse", "COURTE"),
            anywhere("mon adresse pro", "LONGUE"),
            at_start("note", "NOTE :"),
        ];
        assert_eq!(
            heard("Note mon adresse pro et mon adresse, note bien", &snippets).as_deref(),
            Some("NOTE : LONGUE et COURTE, note bien")
        );
    }

    /// SOU-338 AC2.
    #[test]
    fn a_trigger_said_alone_pastes_only_its_text() {
        for placement in SnippetPlacement::ALL {
            let snippets = [snippet("signature", "Cordialement,\nDamien", placement)];
            for text in [
                "euh, signature.",
                "Signature",
                "Signature, hum…",
                "« signature ».",
            ] {
                let dictation = find(text, &snippets).expect(text);
                assert_eq!(
                    dictation.as_heard().pasted,
                    "Cordialement,\nDamien",
                    "{text}"
                );
                assert_eq!(dictation.text_to_rewrite(), None, "{text}");
            }
        }
        let two = [anywhere("un un", "A"), anywhere("deux deux", "B")];
        assert_eq!(
            heard("un un, euh, deux deux.", &two).as_deref(),
            Some("A B")
        );
    }

    #[test]
    fn punctuation_inside_a_trigger_or_its_dictation_does_not_block_it() {
        let snippets = [at_start("signature, mail.", "S")];
        for text in [
            "Signature mail et voilà",
            "Signature : mail, et voilà",
            "Hum, signature mail et voilà",
        ] {
            let pasted = heard(text, &snippets).expect(text);
            assert!(
                pasted.starts_with('S') && pasted.ends_with("et voilà"),
                "{pasted}"
            );
        }
        assert_eq!(
            heard("M. Dupont est là", &[at_start("m. dupont", "X")]).as_deref(),
            Some("X est là")
        );
        assert_eq!(
            heard("C'est C++ ici", &[anywhere("c++", "Rust")]).as_deref(),
            Some("C'est Rust ici")
        );
        assert_eq!(heard("C'est C++11 ici", &[anywhere("c++", "Rust")]), None);
        assert_eq!(heard("C++11 ici", &[at_start("c++", "Rust")]), None);
    }

    /// "Um" is a hesitation in English and a word in German.
    #[test]
    fn a_word_of_the_language_before_a_trigger_is_not_a_hesitation() {
        let snippets = [at_start("Rückruf", "R")];
        let german = context(UiLocale::De, || None);
        assert!(SnippetDictation::find("Um Rückruf bitten wir", &snippets, &german).is_none());
        assert!(SnippetDictation::find("Hm, Rückruf bitte", &snippets, &german).is_some());
    }

    /// SOU-338 AC3: the rewrite never sees the snippet, and what it does to
    /// the rest leaves the snippet as it was saved.
    #[test]
    fn the_rest_is_rewritten_around_a_snippet_pasted_as_saved() {
        let expansion = "  12 rue des lilas ,\n75011 paris {bat A}\n";
        let dictation = find(
            "euh envoie sa à mon adresse avan midi",
            &[anywhere("mon adresse", expansion)],
        )
        .unwrap();
        let sent = dictation.text_to_rewrite().unwrap();
        assert_eq!(sent, "euh envoie sa à SNIPPET1 avan midi");

        let (text, outcome) = restored(
            &dictation,
            "Envoie ça à SNIPPET1 avant midi.",
            PolishOutcome::Changed,
        );
        assert_eq!(text.pasted, format!("Envoie ça à {expansion} avant midi."));
        assert_eq!(outcome, PolishOutcome::Changed);
    }

    #[test]
    fn an_altered_marker_keeps_the_dictation_as_heard_with_its_snippets() {
        let dictation = find(
            "de mon adresse à ma ville",
            &[
                anywhere("mon adresse", "SNIPPET2"),
                anywhere("ma ville", "Paris"),
            ],
        )
        .unwrap();
        for altered in [
            "De SNIPPET1 à la ville",
            "De SNIPPET1 à SNIPPET1 et SNIPPET2",
            "De SNIPPET1 à SNIPPET2 et SNIPPET3",
            "De Snippet1 à SNIPPET2",
            "De SNIPPET à SNIPPET2",
            "De SNIPPET1 à SNIPPET21",
            "De SNIPPET1s à SNIPPET2",
        ] {
            let (text, outcome) = restored(&dictation, altered, PolishOutcome::Changed);
            assert_eq!(text.pasted, "de SNIPPET2 à Paris", "{altered}");
            assert_eq!(
                outcome,
                PolishOutcome::Rejected(PolishRejection::SnippetAltered),
                "{altered}"
            );
        }
        let (text, _) = restored(&dictation, "SNIPPET2 : SNIPPET1", PolishOutcome::Changed);
        assert_eq!(text.pasted, "Paris : SNIPPET2");
    }

    /// The rewrite answers with its input when it did not land: the markers
    /// must not go out, and the reason stays.
    #[test]
    fn a_rewrite_that_did_not_land_keeps_its_reason_and_the_snippets() {
        let snippets = [anywhere("mon adresse", "12 rue des Lilas")];
        for outcome in [
            PolishOutcome::TimedOut,
            PolishOutcome::Skipped(PolishSkip::Disabled),
            PolishOutcome::Skipped(PolishSkip::UncertainLanguage),
            PolishOutcome::Skipped(PolishSkip::TooShort),
            PolishOutcome::Rejected(PolishRejection::ContentDropped),
        ] {
            for said in ["voici mon adresse", "SNIPPET1 puis mon adresse"] {
                let dictation = find(said, &snippets).unwrap();
                let sent = dictation.text_to_rewrite().unwrap();
                let (text, kept) = restored(&dictation, &sent, outcome);
                assert_eq!(text.pasted, said.replace("mon adresse", "12 rue des Lilas"));
                assert_eq!(kept, outcome);
            }
        }
    }

    #[test]
    fn variables_take_the_date_and_time_of_the_dictation() {
        let snippets = [at_start("horodatage", "{date} {time} {Date}")];
        for (locale, expected) in [
            (UiLocale::Fr, "07/03/2026 09:05 {Date}"),
            (UiLocale::En, "03/07/2026 09:05 {Date}"),
            (UiLocale::De, "07.03.2026 09:05 {Date}"),
        ] {
            let dictation =
                SnippetDictation::find("horodatage", &snippets, &context(locale, || None)).unwrap();
            assert_eq!(dictation.as_heard().pasted, expected);
        }
    }

    /// SOU-338 AC4.
    #[test]
    fn an_unknown_variable_or_an_empty_clipboard_still_pastes() {
        let snippets = [at_start("lien", "[{clipboard}] {name} {} {")];
        assert_eq!(heard("lien", &snippets).as_deref(), Some("[] {name} {} {"));
        assert_eq!(
            heard("lien", &[at_start("lien", "{clipboard}")]).as_deref(),
            Some("")
        );
    }

    /// The clipboard goes to the paste and nowhere else, and is not read for
    /// a snippet that does not ask for it.
    #[test]
    fn the_clipboard_stays_out_of_the_rewrite_and_of_the_history() {
        let held = context(UiLocale::Fr, || Some("secret {date}".to_string()));
        let snippets = [anywhere("mon lien", "<{clipboard}>")];
        let dictation = SnippetDictation::find("Regarde mon lien vite", &snippets, &held).unwrap();
        assert_eq!(
            dictation.text_to_rewrite().as_deref(),
            Some("Regarde SNIPPET1 vite")
        );
        for text in [
            dictation.as_heard(),
            restored(
                &dictation,
                "Regarde SNIPPET1 vite",
                PolishOutcome::Unchanged,
            )
            .0,
        ] {
            assert_eq!(text.pasted, "Regarde <secret {date}> vite");
            assert_eq!(text.recorded, "Regarde <{clipboard}> vite");
            assert!(text.holds_clipboard());
        }

        let unread = context(UiLocale::Fr, || panic!("the clipboard was read"));
        let plain = [anywhere("mon lien", "https://example.com")];
        let dictation = SnippetDictation::find("mon lien", &plain, &unread).unwrap();
        assert!(!dictation.as_heard().holds_clipboard());
    }

    #[test]
    fn a_new_trigger_of_two_words_counts_anywhere() {
        for (trigger, expected) in [
            ("signature", SnippetPlacement::Start),
            ("  signature. ", SnippetPlacement::Start),
            ("signature !", SnippetPlacement::Start),
            ("signature mail", SnippetPlacement::Anywhere),
            ("mon adresse pro", SnippetPlacement::Anywhere),
        ] {
            assert_eq!(
                SnippetPlacement::suggested_for(trigger),
                expected,
                "{trigger}"
            );
        }
    }

    #[test]
    fn only_a_trigger_made_of_everyday_words_is_too_common() {
        for trigger in [
            "merci",
            "Merci !",
            "c'est",
            "et vous",
            "OK",
            "danke",
            "дякую",
        ] {
            assert!(is_too_common(trigger), "{trigger}");
        }
        for trigger in ["", "?", "signature", "mon adresse", "brb", "@"] {
            assert!(!is_too_common(trigger), "{trigger}");
        }
    }

    /// SOU-338 AC5: snippets saved before the placement existed.
    mod saved_before_placement {
        use super::{SnippetEntry, at_start, heard as apply_snippet};

        fn snippet(id: i64, trigger: &str, expansion: &str) -> SnippetEntry {
            SnippetEntry {
                id,
                ..at_start(trigger, expansion)
            }
        }

        fn signature() -> SnippetEntry {
            snippet(1, "signature mail", "Cordialement,\nDamien")
        }

        #[test]
        fn apply_snippet_returns_none_without_a_match() {
            assert_eq!(apply_snippet("Signature mail", &[]), None);
            assert_eq!(apply_snippet("Bonjour à tous", &[signature()]), None);
            // This trigger only counts at the start of the transcript.
            assert_eq!(
                apply_snippet("Ma signature mail est prête", &[signature()]),
                None
            );
        }

        #[test]
        fn apply_snippet_keeps_the_rest_of_the_transcript() {
            assert_eq!(
                apply_snippet("Signature mail, et à bientôt.", &[signature()]).as_deref(),
                Some("Cordialement,\nDamien, et à bientôt.")
            );
            assert_eq!(
                apply_snippet("Signature mail et à bientôt", &[signature()]).as_deref(),
                Some("Cordialement,\nDamien et à bientôt")
            );
            assert_eq!(
                apply_snippet("Signature mail", &[signature()]).as_deref(),
                Some("Cordialement,\nDamien")
            );
        }

        #[test]
        fn apply_snippet_requires_a_word_boundary_after_the_trigger() {
            let brb = [snippet(2, "brb", "be right back")];
            assert_eq!(apply_snippet("brbx", &brb), None);
            assert_eq!(apply_snippet("brb2", &brb), None);
            assert_eq!(
                apply_snippet("brb, see you", &brb).as_deref(),
                Some("be right back, see you")
            );
            assert_eq!(
                apply_snippet("brb.", &brb).as_deref(),
                Some("be right back")
            );
        }

        #[test]
        fn apply_snippet_prefers_the_longest_trigger_regardless_of_order() {
            let short = snippet(1, "signature", "SHORT");
            let long = snippet(2, "signature mail", "LONG");
            let forward = [short.clone(), long.clone()];
            let backward = [long, short];
            assert_eq!(
                apply_snippet("Signature mail pro", &forward).as_deref(),
                Some("LONG pro")
            );
            assert_eq!(
                apply_snippet("Signature mail pro", &backward).as_deref(),
                Some("LONG pro")
            );
            assert_eq!(
                apply_snippet("Signature pro", &backward).as_deref(),
                Some("SHORT pro")
            );
        }

        #[test]
        fn apply_snippet_matches_case_and_accent_insensitively() {
            let resume = [snippet(1, "resume", "Résumé de la réunion :")];
            let cafe = [snippet(2, "Café", "Café de la Paix")];
            assert_eq!(
                apply_snippet("Résumé bonjour", &resume).as_deref(),
                Some("Résumé de la réunion : bonjour")
            );
            assert_eq!(
                apply_snippet("RÉSUMÉ", &resume).as_deref(),
                Some("Résumé de la réunion :")
            );
            assert_eq!(
                apply_snippet("cafe demain", &cafe).as_deref(),
                Some("Café de la Paix demain")
            );
        }

        #[test]
        fn apply_snippet_cuts_the_remainder_at_the_matched_prefix_on_decomposed_input() {
            // "résumé bonjour" in NFD: a `trigger.len()` slice would leave the
            // last accent in the remainder.
            let resume = [snippet(1, "resume", "R")];
            assert_eq!(
                apply_snippet("re\u{301}sume\u{301} bonjour", &resume).as_deref(),
                Some("R bonjour")
            );
            // Mirror case: a decomposed trigger against precomposed text.
            let decomposed_trigger = [snippet(2, "re\u{301}sume\u{301}", "R")];
            assert_eq!(
                apply_snippet("Résumé bonjour", &decomposed_trigger).as_deref(),
                Some("R bonjour")
            );
        }

        #[test]
        fn apply_snippet_ignores_blank_triggers() {
            assert_eq!(apply_snippet("hello", &[snippet(1, "   ", "X")]), None);
        }
    }
}
