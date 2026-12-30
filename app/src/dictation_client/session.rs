//! One dictation, between the app that hears it and the program waiting for it.
//!
//! The app only ever writes into a mailbox: no thread of the app waits for a
//! program. The connection's own thread empties it, and a slow program gets the
//! latest partial text instead of every one.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};

use super::app_name::AppName;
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
    /// The program hears no other word.
    hushed: bool,
    /// Why it may not have the text either, even one on its way out.
    lost: Option<ErrorCode>,
    called_off: bool,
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

    fn hush(&mut self) {
        self.hushed = true;
        self.partial_due = false;
    }

    fn lose(&mut self, reason: ErrorCode) {
        self.hush();
        self.lost.get_or_insert(reason);
    }

    fn is_over(&self) -> bool {
        self.left || self.answered
    }
}

pub(super) struct Shared {
    id: DictationId,
    app: Option<AppName>,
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

    /// The first answer wins. No word goes out ahead of an error.
    fn answer(&self, answer: Answer) {
        self.update(|mail| {
            if !mail.answered {
                if answer.is_err() {
                    mail.hush();
                }
                mail.answered = true;
                mail.answer = Some(answer);
            }
        });
    }

    pub(super) fn lose(&self, reason: ErrorCode) {
        self.update(|mail| mail.lose(reason));
    }

    fn lost(&self) -> Option<ErrorCode> {
        self.mail().lost
    }

    /// Nothing more goes out but the refusal, not even an answer that the
    /// connection has not taken yet.
    pub(super) fn withdraw(&self) {
        self.update(|mail| {
            mail.hush();
            mail.lost = Some(ErrorCode::NotAllowed);
            mail.phases_due.clear();
            if !mail.answered || mail.answer.is_some() {
                mail.answered = true;
                mail.answer = Some(Err(ErrorCode::NotAllowed.into()));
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
    pub(super) fn open(app: Option<AppName>) -> (Self, Mailbox) {
        let shared = Arc::new(Shared {
            id: DictationId::next(),
            app,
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

    /// The app the program named, whose style the text is rewritten in.
    pub fn app(&self) -> Option<&AppName> {
        self.shared().app.as_ref()
    }

    /// The program is gone, or has its answer: it no longer waits for this
    /// dictation.
    pub fn is_over(&self) -> bool {
        self.shared().mail().is_over()
    }

    pub fn still_wanted(&self) -> StillWanted {
        StillWanted(Arc::clone(&self.0.0))
    }

    /// The dictation is cancelled: the program hears no other word of it. It is
    /// still answered.
    pub fn hush(&self) {
        self.shared().lose(ErrorCode::Cancelled);
    }

    /// Why the program may no longer have the text, if so.
    pub fn lost(&self) -> Option<ErrorCode> {
        self.shared().lost()
    }

    /// A program cancels the dictation while it starts: it is to be discarded
    /// once it can be stopped.
    pub fn call_off(&self) {
        self.shared().update(|mail| {
            mail.lose(ErrorCode::Cancelled);
            mail.called_off = true;
        });
    }

    pub fn is_called_off(&self) -> bool {
        self.shared().mail().called_off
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
            if mail.hushed || mail.is_over() {
                return;
            }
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

/// For the capture thread, which asks right before it opens the microphone:
/// whether the program may still hear anything of this dictation.
#[derive(Clone)]
pub struct StillWanted(Arc<Shared>);

impl StillWanted {
    pub fn check(&self) -> bool {
        let mail = self.0.mail();
        !mail.hushed && !mail.is_over()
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

    /// Why the program may no longer have the text, if so.
    pub fn lost(&self) -> Option<ErrorCode> {
        self.0.lost()
    }

    pub fn leaver(&self) -> Leaver {
        Leaver(Arc::clone(&self.0))
    }

    pub fn shared(&self) -> Weak<Shared> {
        Arc::downgrade(&self.0)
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
        let (dictation, mailbox) = ClientDictation::open(None);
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
        let (dictation, mailbox) = ClientDictation::open(None);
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
        let (dictation, mailbox) = ClientDictation::open(None);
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
        let (dictation, mailbox) = ClientDictation::open(None);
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
        let (dictation, mailbox) = ClientDictation::open(None);
        dictation.enter(Phase::Loading);
        assert!(!dictation.is_over());
        mailbox.leaver().leave();
        assert!(dictation.is_over());
        dictation.deliver("mardi".into());
        assert_eq!(mailbox.next(), Mailed::Left);
    }

    #[test]
    fn printing_a_dictation_or_its_messages_shows_no_word() {
        let (dictation, mailbox) = ClientDictation::open(Some("secret app".parse().unwrap()));
        dictation.feed().hear(&sample_segment("secret", 0.0, 1.0));
        dictation.deliver("secret".into());
        let (state, partial, answer) = (mailbox.next(), mailbox.next(), mailbox.next());
        assert_eq!(answer, Mailed::Answer(Ok(Words("secret".into()))));
        let printed = format!("{dictation:?} {state:?} {partial:?} {answer:?}");
        assert!(!printed.contains("secret"), "{printed}");
    }

    /// The connection may not have sent the last words yet, and the engine
    /// still has some to give while it drains.
    #[test]
    fn a_hushed_program_hears_no_other_word_and_is_still_answered() {
        let (dictation, mailbox) = ClientDictation::open(None);
        let feed = dictation.feed();
        dictation.enter(Phase::Recording);
        feed.hear(&sample_segment("on se voit", 0.0, 1.0));
        dictation.hush();
        feed.hear(&sample_segment("mardi", 1.0, 2.0));
        dictation.refuse(ErrorCode::Interrupted);
        assert_eq!(mailbox.next(), state(Phase::Recording));
        assert_eq!(
            mailbox.next(),
            Mailed::Answer(Err(ErrorCode::Interrupted.into()))
        );
    }

    #[test]
    fn an_error_is_not_preceded_by_a_word() {
        let (dictation, mailbox) = ClientDictation::open(None);
        dictation.enter(Phase::Recording);
        dictation
            .feed()
            .hear(&sample_segment("on se voit", 0.0, 1.0));
        dictation.refuse(ErrorCode::Failed);
        assert_eq!(mailbox.next(), state(Phase::Recording));
        assert_eq!(
            mailbox.next(),
            Mailed::Answer(Err(ErrorCode::Failed.into()))
        );
    }

    #[test]
    fn a_microphone_is_wanted_while_the_program_can_hear_from_it() {
        type End = fn(&ClientDictation, &Mailbox);
        let ends: [(&str, End); 4] = [
            ("gone", |_, mailbox| mailbox.leaver().leave()),
            ("answered", |dictation, _| {
                dictation.refuse(ErrorCode::Failed)
            }),
            ("asleep", |dictation, _| dictation.hush()),
            ("cancelled", |dictation, _| dictation.call_off()),
        ];
        for (way, end) in ends {
            let (dictation, mailbox) = ClientDictation::open(None);
            let wanted = dictation.still_wanted();
            assert!(wanted.check(), "{way}");
            end(&dictation, &mailbox);
            assert!(!wanted.check(), "{way}");
        }
    }
}
