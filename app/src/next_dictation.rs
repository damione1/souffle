//! The dictation asked for while the previous one is still ending (SOU-389).
//!
//! From the stop until the last words are read, no dictation can start. A
//! press made meanwhile waits here, and the interface starts it in the same
//! main-thread turn that ends the previous dictation. One slot, never a list
//! of key events: replaying a press whose key was released would open the
//! microphone for nobody.

use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Slot {
    /// No dictation is ending: a press starts or stops one the normal way.
    #[default]
    Closed,
    /// A dictation is ending and nobody asked for the next one.
    Open,
    /// The next dictation starts once the previous one has ended.
    Queued,
}

#[derive(Debug, Default)]
pub struct NextDictation {
    slot: Mutex<Slot>,
}

impl NextDictation {
    fn with_slot<T>(&self, f: impl FnOnce(&mut Slot) -> T) -> T {
        f(&mut self.slot.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// The user stopped or cancelled a dictation. A stop made during its start
    /// is replayed later: that second call keeps a press made in between.
    pub fn previous_is_ending(&self) {
        self.with_slot(|slot| {
            *slot = match *slot {
                Slot::Closed | Slot::Open => Slot::Open,
                Slot::Queued => Slot::Queued,
            }
        });
    }

    /// Ask for the next dictation. `false` when none is ending.
    pub fn press(&self) -> bool {
        self.with_slot(|slot| match *slot {
            Slot::Closed => false,
            Slot::Open | Slot::Queued => {
                *slot = Slot::Queued;
                true
            }
        })
    }

    /// Forget the press that waits, if any, and answer whether one did.
    pub fn cancel(&self) -> bool {
        self.with_slot(|slot| match *slot {
            Slot::Closed | Slot::Open => false,
            Slot::Queued => {
                *slot = Slot::Open;
                true
            }
        })
    }

    /// The previous dictation has ended, or the app quits. Answers whether a
    /// press was waiting: it is the caller's now.
    pub fn close(&self) -> bool {
        self.with_slot(|slot| std::mem::take(slot) == Slot::Queued)
    }

    pub fn is_queued(&self) -> bool {
        self.with_slot(|slot| *slot == Slot::Queued)
    }

    /// A dictation is ending, whether or not another one waits.
    pub fn is_previous_ending(&self) -> bool {
        self.with_slot(|slot| *slot != Slot::Closed)
    }
}

#[cfg(test)]
mod tests {
    use super::NextDictation;

    #[test]
    fn a_press_waits_only_while_a_dictation_is_ending() {
        let next = NextDictation::default();
        assert!(!next.press());
        assert!(!next.close());

        next.previous_is_ending();
        assert!(!next.is_queued());
        assert!(next.press());
        assert!(next.close());
        assert!(!next.close(), "a press starts one dictation, not two");
        assert!(!next.press());
    }

    #[test]
    fn many_presses_are_one_start_and_one_cancel_forgets_them() {
        let next = NextDictation::default();
        next.previous_is_ending();
        assert!(next.press());
        assert!(next.press());
        assert!(next.cancel());
        assert!(!next.cancel());
        assert!(!next.close());
    }

    #[test]
    fn a_stop_replayed_after_the_start_keeps_the_press_made_in_between() {
        let next = NextDictation::default();
        next.previous_is_ending();
        assert!(next.press());
        next.previous_is_ending();
        assert!(next.close());
    }
}
