//! Correcting one paragraph of a finished meeting. A paragraph is a run of
//! stored segments; a correction moves words between them and never touches
//! their number, times or speakers, so audio and exports stay tied to the text.

use chrono::{DateTime, Utc};

use crate::meeting_access::{MeetingDeleteBlockReason, PoisonedLock};

/// A segment as the paragraph showed it, by its place in the meeting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentText {
    pub position: usize,
    pub text: String,
}

/// The paragraph as it was stored when the user opened it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParagraphSnapshot {
    pub meeting_id: String,
    pub ended_at: DateTime<Utc>,
    pub segments: Vec<SegmentText>,
}

/// What the user typed, holding at least one word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorrectedText(String);

impl CorrectedText {
    pub fn parse(typed: &str) -> Option<Self> {
        let words: Vec<&str> = words(typed).collect();
        (!words.is_empty()).then(|| Self(words.join(" ")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentChange {
    pub position: usize,
    pub before: String,
    pub after: String,
}

/// A correction and all that is needed to take it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParagraphCorrection {
    pub meeting_id: String,
    pub ended_at: DateTime<Utc>,
    pub changes: Vec<SegmentChange>,
}

impl ParagraphCorrection {
    pub(crate) fn reversed(&self) -> Self {
        Self {
            meeting_id: self.meeting_id.clone(),
            ended_at: self.ended_at,
            changes: self
                .changes
                .iter()
                .map(|change| SegmentChange {
                    position: change.position,
                    before: change.after.clone(),
                    after: change.before.clone(),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CorrectionOutcome {
    Unchanged,
    Saved(ParagraphCorrection),
}

/// Why a correction was not stored. The stored meeting is untouched.
#[derive(Debug, thiserror::Error)]
pub enum CorrectionError {
    #[error("{}", .0.message())]
    InUse(MeetingDeleteBlockReason),
    #[error("This meeting no longer exists")]
    Missing,
    #[error("This meeting changed since the paragraph was opened")]
    Changed,
    /// Exports and search read the edited transcript, not the segments.
    #[error("This meeting has an edited transcript")]
    EditedAsWhole,
    #[error(transparent)]
    Lock(#[from] PoisonedLock),
    #[error("{0}")]
    Database(String),
}

impl From<MeetingDeleteBlockReason> for CorrectionError {
    fn from(reason: MeetingDeleteBlockReason) -> Self {
        Self::InUse(reason)
    }
}

impl ParagraphSnapshot {
    /// One change per segment of the paragraph, untouched ones included: the
    /// store checks them all before it writes any.
    pub fn corrected(&self, corrected: &CorrectedText) -> ParagraphCorrection {
        let after = redistribute(&self.segments, corrected);
        ParagraphCorrection {
            meeting_id: self.meeting_id.clone(),
            ended_at: self.ended_at,
            changes: self
                .segments
                .iter()
                .zip(after)
                .map(|(segment, after)| SegmentChange {
                    position: segment.position,
                    before: segment.text.clone(),
                    after,
                })
                .collect(),
        }
    }
}

/// French puts a no-break space before "?" or "!": it belongs to the word.
/// Alone, it is not one.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() && !matches!(c, '\u{a0}' | '\u{202f}'))
        .filter(|word| !word.trim().is_empty())
}

/// Each segment's text once the paragraph reads as `corrected`. A word that
/// was kept stays in the segment that said it, so its timestamp still holds.
fn redistribute(segments: &[SegmentText], corrected: &CorrectedText) -> Vec<String> {
    let before: Vec<(usize, &str)> = segments
        .iter()
        .enumerate()
        .flat_map(|(segment, stored)| words(&stored.text).map(move |word| (segment, word)))
        .collect();
    let after: Vec<&str> = words(&corrected.0).collect();
    let mut texts: Vec<Vec<&str>> = vec![Vec::new(); segments.len()];
    for (word, segment) in after.iter().zip(owners(&before, &after)) {
        texts[segment].push(word);
    }
    segments
        .iter()
        .zip(texts)
        .map(|(stored, after)| {
            if words(&stored.text).eq(after.iter().copied()) {
                stored.text.clone()
            } else {
                after.join(" ")
            }
        })
        .collect()
}

/// The segment of each word of `after`: its own when it was kept, spread over
/// the segments of the words it replaces, or that of the word before it.
fn owners(before: &[(usize, &str)], after: &[&str]) -> Vec<usize> {
    let mut owners = Vec::with_capacity(after.len());
    let (mut old, mut new) = (0, 0);
    let end = (before.len(), after.len());
    for (kept_old, kept_new) in kept_words(before, after).into_iter().chain([end]) {
        let (replaced, typed) = (kept_old - old, kept_new - new);
        for offset in 0..typed {
            let word = if replaced == 0 {
                old.saturating_sub(1)
            } else {
                old + offset * replaced / typed
            };
            owners.push(before.get(word).map_or(0, |(segment, _)| *segment));
        }
        if let Some((segment, _)) = before.get(kept_old) {
            owners.push(*segment);
        }
        (old, new) = (kept_old + 1, kept_new + 1);
    }
    owners
}

/// The longest common subsequence, as places in `before` and `after`.
fn kept_words(before: &[(usize, &str)], after: &[&str]) -> Vec<(usize, usize)> {
    let width = after.len() + 1;
    let same = |old: usize, new: usize| before[old].1 == after[new];
    let mut longest = vec![0u32; (before.len() + 1) * width];
    for old in (0..before.len()).rev() {
        for new in (0..after.len()).rev() {
            longest[old * width + new] = if same(old, new) {
                longest[(old + 1) * width + new + 1] + 1
            } else {
                longest[(old + 1) * width + new].max(longest[old * width + new + 1])
            };
        }
    }
    let mut kept = Vec::new();
    let (mut old, mut new) = (0, 0);
    while old < before.len() && new < after.len() {
        if same(old, new) {
            kept.push((old, new));
            (old, new) = (old + 1, new + 1);
        } else if longest[(old + 1) * width + new] >= longest[old * width + new + 1] {
            old += 1;
        } else {
            new += 1;
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(segments: &[&str], typed: &str) -> Vec<String> {
        let snapshot = ParagraphSnapshot {
            meeting_id: "m1".into(),
            ended_at: Utc::now(),
            segments: segments
                .iter()
                .enumerate()
                .map(|(position, text)| SegmentText {
                    position,
                    text: text.to_string(),
                })
                .collect(),
        };
        snapshot
            .corrected(&CorrectedText::parse(typed).unwrap())
            .changes
            .into_iter()
            .map(|change| change.after)
            .collect()
    }

    const HEARD: [&str; 3] = ["Bonjour à tous", "on commence par le bugdet", "de mars."];

    #[test]
    fn a_word_is_replaced_in_the_segment_that_said_it() {
        assert_eq!(
            after(&HEARD, "Bonjour à tous on commence par le budget de mars."),
            ["Bonjour à tous", "on commence par le budget", "de mars."]
        );
        assert_eq!(
            after(&HEARD, "Bonsoir à tous on commence par le budget de mai."),
            ["Bonsoir à tous", "on commence par le budget", "de mai."],
            "corrections far apart leave the words between them in place"
        );
    }

    #[test]
    fn added_words_follow_the_word_before_them() {
        assert_eq!(
            after(
                &HEARD,
                "Alors bonjour à tous on commence par le bugdet prévisionnel de mars."
            ),
            [
                "Alors bonjour à tous",
                "on commence par le bugdet prévisionnel",
                "de mars."
            ]
        );
    }

    #[test]
    fn removed_words_can_empty_a_segment_but_never_drop_it() {
        assert_eq!(
            after(&HEARD, "Bonjour à tous de mars."),
            ["Bonjour à tous", "", "de mars."]
        );
    }

    #[test]
    fn a_rewritten_paragraph_is_spread_over_all_its_segments() {
        assert_eq!(
            after(&["un deux", "trois quatre"], "alpha bravo charlie delta"),
            ["alpha bravo", "charlie delta"]
        );
        assert_eq!(after(&["un deux", "trois quatre"], "alpha"), ["alpha", ""]);
    }

    #[test]
    fn an_untouched_segment_keeps_its_exact_text() {
        assert_eq!(
            after(
                &[" Bonjour  à tous", "le bugdet"],
                "Bonjour à tous le budget"
            ),
            [" Bonjour  à tous", "le budget"]
        );
    }

    #[test]
    fn a_no_break_space_stays_inside_its_word() {
        assert_eq!(
            after(&["tu viens", "demain ?"], "tu viens lundi\u{a0}?"),
            ["tu viens", "lundi\u{a0}?"]
        );
    }

    #[test]
    fn blank_text_is_not_a_correction() {
        assert_eq!(CorrectedText::parse(" \n\t "), None);
        assert_eq!(
            CorrectedText::parse(" deux \n mots "),
            Some(CorrectedText("deux mots".into()))
        );
    }

    /// Renderers trim it, so it would hide the paragraph.
    #[test]
    fn a_no_break_space_alone_is_not_a_word() {
        assert_eq!(CorrectedText::parse("\u{a0}"), None);
        assert_eq!(CorrectedText::parse(" \u{202f}\n\u{a0} "), None);
        assert_eq!(after(&["un", "deux"], "un \u{a0} deux"), ["un", "deux"]);
    }
}
