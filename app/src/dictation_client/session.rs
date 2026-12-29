//! One dictation, between the app that hears it and the program waiting for it.
//!
//! The app only ever writes into a mailbox: no thread of the app waits for a
//! program. The connection's own thread empties it, and a slow program gets the
//! latest partial text instead of every one.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use super::protocol::{ErrorCode, ErrorObject, Notification, Phase, Words};
use crate::app_events::DictationFailure;
use crate::engine::TranscriptionSegment;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DictationId(u64);

impl DictationId {
    fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

pub(super) type Answer = Result<Words, ErrorObject>;

#[derive(Default)]
struct Mail {
    phase: Option<Phase>,
    phases_due: VecDeque<Phase>,
    confirmed: String,
    provisional: String,
    partial_due: bool,
    answer: Option<Answer>,
    /// Stays set once the connection has taken the answer.
    answered: bool,
    left: bool,
}

impl Mail {
    /// A phase already passed is not said again: a stop during the start is
    /// "finalizing" from then on.
    fn enter(&mut self, phase: Phase) {
        if self.phase.is_none_or(|current| current < phase) {
            self.phase = Some(phase);
            self.phases_due.push_back(phase);
        }
    }
}

struct Shared {
    id: DictationId,
    mail: Mutex<Mail>,
    changed: Condvar,
}

impl Shared {
    fn mail(&self) -> MutexGuard<'_, Mail> {
        self.mail.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn update(&self, change: impl FnOnce(&mut Mail)) {
        change(&mut self.mail());
        self.changed.notify_all();
    }

    /// The first answer wins.
    fn answer(&self, answer: Answer) {
        self.update(|mail| {
            if !mail.answered {
                mail.answered = true;
                mail.answer = Some(answer);
            }
        });
    }
}

/// The app's side. The program is always answered: dropping the last clone
/// without an answer reports a failure.
#[derive(Clone)]
pub struct ClientDictation(Arc<Unanswered>);

struct Unanswered(Arc<Shared>);

impl Drop for Unanswered {
    fn drop(&mut self) {
        self.0.answer(Err(ErrorCode::Failed.into()));
    }
}

impl ClientDictation {
    pub(super) fn open() -> (Self, Mailbox) {
        let shared = Arc::new(Shared {
            id: DictationId::next(),
            mail: Mutex::default(),
            changed: Condvar::new(),
        });
        (
            Self(Arc::new(Unanswered(Arc::clone(&shared)))),
            Mailbox(shared),
        )
    }

    fn shared(&self) -> &Shared {
        &self.0.0
    }

    pub fn id(&self) -> DictationId {
        self.shared().id
    }

    /// The program is gone: nobody waits for this dictation.
    pub fn has_left(&self) -> bool {
        self.shared().mail().left
    }

    pub fn enter(&self, phase: Phase) {
        self.shared().update(|mail| mail.enter(phase));
    }

    pub fn deliver(&self, text: String) {
        self.shared().answer(Ok(Words(text)));
    }

    pub fn refuse(&self, code: ErrorCode) {
        self.shared().answer(Err(code.into()));
    }

    pub fn fail(&self, failure: DictationFailure) {
        self.shared().answer(Err(failure.into()));
    }

    /// For the engine: it does not keep the program waiting once the app has
    /// let go of the dictation.
    pub fn feed(&self) -> ClientFeed {
        ClientFeed(Arc::clone(&self.0.0))
    }
}

impl PartialEq for ClientDictation {
    fn eq(&self, other: &Self) -> bool {
        self.id() == other.id()
    }
}

/// No dictated text here: actions get printed.
impl std::fmt::Debug for ClientDictation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ClientDictation({})", self.id().0)
    }
}

/// Takes the words of one dictation in as the engine gives them.
pub struct ClientFeed(Arc<Shared>);

impl ClientFeed {
    /// Joins confirmed segments as the recording view does.
    pub fn hear(&self, segment: &TranscriptionSegment) {
        let text = segment.text.trim();
        self.0.update(|mail| {
            if segment.is_final {
                mail.provisional.clear();
                if !text.is_empty() {
                    if !mail.confirmed.is_empty() {
                        mail.confirmed.push(' ');
                    }
                    mail.confirmed.push_str(text);
                }
            } else {
                mail.provisional = text.into();
            }
            mail.enter(Phase::Recording);
            mail.partial_due = true;
        });
    }
}

/// The connection's side.
pub(super) struct Mailbox(Arc<Shared>);

#[derive(Debug, PartialEq)]
pub(super) enum Mailed {
    Notification(Notification),
    Answer(Answer),
    /// The program left before its answer.
    Left,
}

impl Mailbox {
    pub fn id(&self) -> DictationId {
        self.0.id
    }

    /// Waits for what the program has to be told next.
    pub fn next(&self) -> Mailed {
        let mut mail = self.0.mail();
        loop {
            if mail.left {
                return Mailed::Left;
            }
            if let Some(state) = mail.phases_due.pop_front() {
                return Mailed::Notification(Notification::State { state });
            }
            if std::mem::take(&mut mail.partial_due) {
                return Mailed::Notification(Notification::Partial {
                    confirmed: Words(mail.confirmed.clone()),
                    provisional: Words(mail.provisional.clone()),
                });
            }
            if let Some(answer) = mail.answer.take() {
                return Mailed::Answer(answer);
            }
            mail = self
                .0
                .changed
                .wait(mail)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    pub fn leaver(&self) -> Leaver {
        Leaver(Arc::clone(&self.0))
    }
}

/// Says that the program is gone.
pub(super) struct Leaver(Arc<Shared>);

impl Leaver {
    pub fn leave(&self) {
        self.0.update(|mail| mail.left = true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::fixtures::sample_segment;

    fn provisional(text: &str) -> TranscriptionSegment {
        TranscriptionSegment {
            is_final: false,
            ..sample_segment(text, 0.0, 1.0)
        }
    }

    fn state(state: Phase) -> Mailed {
        Mailed::Notification(Notification::State { state })
    }

    fn partial(confirmed: &str, provisional: &str) -> Mailed {
        Mailed::Notification(Notification::Partial {
            confirmed: Words(confirmed.into()),
            provisional: Words(provisional.into()),
        })
    }

    #[test]
    fn a_program_hears_of_each_phase_once_and_in_order() {
        let (dictation, mailbox) = ClientDictation::open();
        dictation.enter(Phase::Loading);
        dictation.enter(Phase::Finalizing);
        dictation.enter(Phase::Recording);
        dictation.enter(Phase::Finalizing);
        dictation.deliver("mardi".into());
        assert_eq!(mailbox.next(), state(Phase::Loading));
        assert_eq!(mailbox.next(), state(Phase::Finalizing));
        assert_eq!(mailbox.next(), Mailed::Answer(Ok(Words("mardi".into()))));
    }

    #[test]
    fn a_slow_program_gets_the_latest_words_only() {
        let (dictation, mailbox) = ClientDictation::open();
        let feed = dictation.feed();
        feed.hear(&provisional("on"));
        feed.hear(&sample_segment(" on se ", 0.0, 1.0));
        feed.hear(&sample_segment("voit", 1.0, 2.0));
        feed.hear(&provisional("mar"));
        assert_eq!(mailbox.next(), state(Phase::Recording));
        assert_eq!(mailbox.next(), partial("on se voit", "mar"));
        feed.hear(&sample_segment("mardi", 2.0, 3.0));
        assert_eq!(mailbox.next(), partial("on se voit mardi", ""));
    }

    #[test]
    fn the_first_answer_is_the_only_one() {
        let (dictation, mailbox) = ClientDictation::open();
        dictation.refuse(ErrorCode::NothingHeard);
        dictation.deliver("late".into());
        drop(dictation);
        assert_eq!(
            mailbox.next(),
            Mailed::Answer(Err(ErrorCode::NothingHeard.into()))
        );
    }

    #[test]
    fn a_dictation_the_app_drops_is_a_failure_even_while_the_engine_listens() {
        let (dictation, mailbox) = ClientDictation::open();
        let other = dictation.clone();
        let feed = dictation.feed();
        drop(dictation);
        assert!(!other.shared().mail().answered);
        drop(other);
        assert_eq!(
            mailbox.next(),
            Mailed::Answer(Err(ErrorCode::Failed.into()))
        );
        drop(feed);
    }

    #[test]
    fn a_program_that_left_is_told_nothing_more() {
        let (dictation, mailbox) = ClientDictation::open();
        dictation.enter(Phase::Loading);
        assert!(!dictation.has_left());
        mailbox.leaver().leave();
        assert!(dictation.has_left());
        dictation.deliver("mardi".into());
        assert_eq!(mailbox.next(), Mailed::Left);
    }

    #[test]
    fn printing_a_dictation_or_its_messages_shows_no_word() {
        let (dictation, mailbox) = ClientDictation::open();
        dictation.feed().hear(&sample_segment("secret", 0.0, 1.0));
        dictation.deliver("secret".into());
        let (state, partial, answer) = (mailbox.next(), mailbox.next(), mailbox.next());
        assert_eq!(answer, Mailed::Answer(Ok(Words("secret".into()))));
        let printed = format!("{dictation:?} {state:?} {partial:?} {answer:?}");
        assert!(!printed.contains("secret"), "{printed}");
    }
}
