//! Follows the field a dictation was pasted into, to learn the words the user
//! fixes there.
//!
//! Nothing read here is logged or stored: a reading lives in memory until the
//! next one, and only the corrected pairs come out.

use std::collections::HashSet;
use std::time::Duration;

use crate::filter::pasted_zone::{HeardWords, PastedZone, ZoneReading};
use crate::filter::session_terms::SessionCorrection;

/// How long after the paste a correction is still looked for.
pub const TRACK_FOR: Duration = Duration::from_secs(60);
/// Time between two readings of the field.
pub const READ_EVERY: Duration = Duration::from_millis(750);
/// ⌘V is asynchronous: a slow app shows the pasted text a while after it.
const PASTE_SHOWS_WITHIN: Duration = Duration::from_secs(5);
/// A text left alone this long is done being edited, and its corrections are
/// reported without waiting for the end.
const SETTLED_AFTER: Duration = Duration::from_secs(5);
/// Readings in a row the app may fail to answer before it is left alone.
const MAX_MISSED_READS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldFocus {
    Here,
    /// Another field or another app has the focus.
    Elsewhere,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldSecurity {
    /// A password field.
    Secure,
    NotSecure,
    /// The app did not say, so the field is handled as if it were secure.
    Unknown,
}

/// The field the dictation was pasted into, as Accessibility shows it.
pub trait PastedField {
    fn focus(&self) -> FieldFocus;
    fn security(&self) -> FieldSecurity;
    /// The whole text of the field. Only called on a field that is not secure.
    fn text(&self) -> Option<String>;
}

/// One look at the field. No `Debug`: it would print what the user wrote.
pub enum FieldRead {
    Text(String),
    Left,
    Secure,
    Unreadable,
}

pub fn read_field(field: &impl PastedField) -> FieldRead {
    match field.focus() {
        FieldFocus::Elsewhere => return FieldRead::Left,
        FieldFocus::Unknown => return FieldRead::Unreadable,
        FieldFocus::Here => {}
    }
    match field.security() {
        FieldSecurity::Secure => FieldRead::Secure,
        FieldSecurity::Unknown => FieldRead::Unreadable,
        FieldSecurity::NotSecure => field.text().map_or(FieldRead::Unreadable, FieldRead::Text),
    }
}

/// Reports to `learn` the corrections made to `pasted`, each once.
/// `next_reading` waits for the next look and tells how long after the paste
/// it was taken; it answers `None` once another dictation has started. What
/// had already been read twice is still reported then.
pub fn track_corrections(
    pasted: String,
    heard: &str,
    mut next_reading: impl FnMut() -> Option<(Duration, FieldRead)>,
    mut learn: impl FnMut(Vec<SessionCorrection>),
) {
    let mut tracker = EditTracker::new(pasted, heard);
    while let Some((at, reading)) = next_reading() {
        let tracking = tracker.observe(at, reading);
        let settled = std::mem::take(&mut tracker.settled);
        if !settled.is_empty() {
            learn(settled);
        }
        match tracking {
            Tracking::Watching => {}
            Tracking::Over => break,
        }
    }
    tracker.settle();
    if !tracker.settled.is_empty() {
        learn(tracker.settled);
    }
}

enum Tracking {
    Watching,
    Over,
}

struct EditTracker {
    pasted: String,
    heard: HeardWords,
    zone: Option<PastedZone>,
    last: Option<LastText>,
    /// Corrections of the last text read twice in a row, less those a newer one
    /// no longer shows. A text read once may hold a word the user is still
    /// typing.
    stable: Vec<SessionCorrection>,
    settled: Vec<SessionCorrection>,
    reported: HashSet<(String, String)>,
    missed: u32,
}

struct LastText {
    text: String,
    since: Duration,
    corrections: Vec<SessionCorrection>,
}

impl EditTracker {
    fn new(pasted: String, heard: &str) -> Self {
        Self {
            pasted,
            heard: HeardWords::new(heard),
            zone: None,
            last: None,
            stable: Vec::new(),
            settled: Vec::new(),
            reported: HashSet::new(),
            missed: 0,
        }
    }

    fn observe(&mut self, at: Duration, reading: FieldRead) -> Tracking {
        match reading {
            FieldRead::Left | FieldRead::Secure => return Tracking::Over,
            FieldRead::Unreadable => {
                self.missed += 1;
                if self.missed >= MAX_MISSED_READS {
                    return Tracking::Over;
                }
            }
            FieldRead::Text(text) => {
                self.missed = 0;
                match &self.zone {
                    Some(zone) => {
                        let unchanged = self.last.as_ref().is_some_and(|last| last.text == text);
                        if unchanged {
                            self.read_again(at);
                        } else {
                            let seen = self.last.as_ref().map(|last| last.corrections.as_slice());
                            let zone = zone.read(&text, &self.heard, seen.unwrap_or_default());
                            self.read_new(at, text, zone);
                        }
                    }
                    None => {
                        self.zone = PastedZone::locate(&text, &self.pasted);
                        if self.zone.is_none() && at >= PASTE_SHOWS_WITHIN {
                            return Tracking::Over;
                        }
                    }
                }
            }
        }
        if at >= TRACK_FOR {
            Tracking::Over
        } else {
            Tracking::Watching
        }
    }

    fn read_new(&mut self, at: Duration, text: String, zone: ZoneReading) {
        let corrections = match zone {
            ZoneReading::Present(corrections) => {
                // The user went on after a pause, and finished the word or
                // put it back.
                self.stable.retain(|pair| corrections.contains(pair));
                corrections
            }
            // The message was sent: what it said just before is final.
            ZoneReading::Gone => {
                self.settle();
                Vec::new()
            }
        };
        self.last = Some(LastText {
            text,
            since: at,
            corrections,
        });
    }

    fn read_again(&mut self, at: Duration) {
        let Some(last) = &self.last else {
            return;
        };
        self.stable.clone_from(&last.corrections);
        if at.saturating_sub(last.since) >= SETTLED_AFTER {
            self.settle();
        }
    }

    fn settle(&mut self) {
        for correction in self.stable.drain(..) {
            let key = (
                correction.misspelling.to_lowercase(),
                correction.term.to_lowercase(),
            );
            if self.reported.insert(key) {
                self.settled.push(correction);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASTED: &str = "On passe sur Kubernetis demain";
    const FIXED: &str = "On passe sur Kubernetes demain";

    fn text(text: &str) -> FieldRead {
        FieldRead::Text(text.to_string())
    }

    /// Plays `readings` (seconds after the paste, what the field shows) and
    /// returns what was reported, with how many readings had been taken.
    fn track(readings: Vec<(u64, FieldRead)>) -> Vec<(usize, String, String)> {
        let taken = std::cell::Cell::new(0);
        let mut readings = readings.into_iter();
        let mut learned = Vec::new();
        track_corrections(
            PASTED.to_string(),
            "on passe sur kubernetis demain",
            || {
                let (at, reading) = readings.next()?;
                taken.set(taken.get() + 1);
                Some((Duration::from_secs(at), reading))
            },
            |corrections| {
                learned.extend(
                    corrections
                        .into_iter()
                        .map(|pair| (taken.get(), pair.misspelling, pair.term)),
                );
            },
        );
        learned
    }

    fn kubernetes_after(readings: usize) -> Vec<(usize, String, String)> {
        vec![(readings, "Kubernetis".into(), "Kubernetes".into())]
    }

    #[test]
    fn a_correction_made_20_seconds_later_in_a_long_document_is_seen() {
        let around = "Compte rendu de la semaine. ".repeat(300);
        let document = |dictation: &str| text(&format!("{around}{dictation}. {around}"));
        let mut readings: Vec<_> = (1..20).map(|at| (at, document(PASTED))).collect();
        readings.extend((20..30).map(|at| (at, document(FIXED))));
        assert_eq!(track(readings), kubernetes_after(25), "5 s after the fix");
    }

    #[test]
    fn a_half_typed_word_is_never_reported() {
        let typing = ["Kub", "Kuberne", "Kubernete", "Kubernetes"];
        let mut readings = vec![(1, text(PASTED))];
        readings.extend(
            (2..)
                .zip(typing)
                .map(|(at, word)| (at, text(&PASTED.replace("Kubernetis", word)))),
        );
        assert_eq!(track(readings), [], "every text was read once");

        assert_eq!(
            track(vec![
                (1, text(PASTED)),
                (2, text("On passe sur Kubernete demain")),
                (3, text("On passe sur Kubernete demain")),
                (4, text(FIXED)),
                (5, text(FIXED)),
                (6, FieldRead::Left),
            ]),
            kubernetes_after(6),
            "a pause inside the word is replaced by the finished one"
        );
    }

    #[test]
    fn the_next_dictation_a_sent_message_and_another_field_keep_what_was_stable() {
        let fixed = || vec![(1, text(PASTED)), (2, text(FIXED)), (3, text(FIXED))];
        assert_eq!(track(fixed()), kubernetes_after(3), "next dictation");
        for end in [text(""), FieldRead::Left] {
            let mut readings = fixed();
            readings.push((4, end));
            readings.push((5, text("Un tout autre message sans rapport")));
            readings.push((6, text("Un tout autre message sans rapport")));
            assert_eq!(track(readings), kubernetes_after(4));
        }
    }

    #[test]
    fn a_correction_taken_back_is_not_reported() {
        assert_eq!(
            track(vec![
                (1, text(PASTED)),
                (2, text(FIXED)),
                (3, text(FIXED)),
                (4, text(PASTED)),
                (5, text(PASTED)),
            ]),
            []
        );
    }

    #[test]
    fn a_pair_the_newest_text_no_longer_shows_is_not_reported_at_the_end() {
        let paused_in_the_word = "On passe sur Kubernete demain";
        for (paused, then) in [(paused_in_the_word, FIXED), (FIXED, PASTED)] {
            for end in [Some(text("")), Some(FieldRead::Left), None] {
                let mut readings = vec![
                    (1, text(PASTED)),
                    (2, text(paused)),
                    (3, text(paused)),
                    (4, text(then)),
                ];
                readings.extend(end.map(|end| (5, end)));
                assert_eq!(track(readings), [], "{paused:?} then {then:?}");
            }
        }
    }

    #[test]
    fn a_fix_in_a_stable_text_is_kept_when_words_are_typed_next_to_it() {
        for typed in [
            "On passe sur Kubernetes demain matin",
            "On passe sur Kubernetes en prod demain",
            "On passe sur un Kubernetes",
        ] {
            for (fixed, then, is_stable) in [
                (vec![FIXED, FIXED], vec![typed], true),
                (vec![FIXED], vec![typed, typed], true),
                (vec![FIXED], vec![typed], false),
            ] {
                let shown = [vec![PASTED], fixed, then, vec![""]].concat();
                let expected = if is_stable {
                    kubernetes_after(shown.len())
                } else {
                    Vec::new()
                };
                let readings = (1..).zip(shown.iter().copied().map(text)).collect();
                assert_eq!(track(readings), expected, "{shown:?}");
            }
        }
    }

    #[test]
    fn tracking_ends_at_60_seconds_or_when_the_paste_or_the_app_does_not_answer() {
        let reads = |reading: fn() -> FieldRead| {
            let count = std::cell::Cell::new(0);
            track_corrections(
                PASTED.to_string(),
                PASTED,
                || {
                    count.set(count.get() + 1);
                    Some((Duration::from_secs(count.get()), reading()))
                },
                |_| panic!("nothing was corrected"),
            );
            count.get()
        };
        assert_eq!(reads(|| text(PASTED)), TRACK_FOR.as_secs());
        assert_eq!(reads(|| text("autre")), PASTE_SHOWS_WITHIN.as_secs());
        assert_eq!(reads(|| FieldRead::Unreadable), u64::from(MAX_MISSED_READS));
        assert_eq!(reads(|| FieldRead::Secure), 1);
        assert_eq!(reads(|| FieldRead::Left), 1);
    }

    struct FakeField {
        focus: FieldFocus,
        security: FieldSecurity,
        text_requests: std::cell::Cell<u32>,
    }

    impl PastedField for FakeField {
        fn focus(&self) -> FieldFocus {
            self.focus
        }
        fn security(&self) -> FieldSecurity {
            self.security
        }
        fn text(&self) -> Option<String> {
            self.text_requests.set(self.text_requests.get() + 1);
            Some("hunter2".into())
        }
    }

    #[test]
    fn the_text_of_a_secure_or_unknown_field_is_never_requested() {
        for (focus, security, requests) in [
            (FieldFocus::Here, FieldSecurity::NotSecure, 1),
            (FieldFocus::Here, FieldSecurity::Secure, 0),
            (FieldFocus::Here, FieldSecurity::Unknown, 0),
            (FieldFocus::Elsewhere, FieldSecurity::NotSecure, 0),
            (FieldFocus::Unknown, FieldSecurity::NotSecure, 0),
        ] {
            let field = FakeField {
                focus,
                security,
                text_requests: std::cell::Cell::new(0),
            };
            let reading = read_field(&field);
            assert_eq!(
                field.text_requests.get(),
                requests,
                "{focus:?} {security:?}"
            );
            assert_eq!(matches!(reading, FieldRead::Text(_)), requests == 1);
        }
    }
}
