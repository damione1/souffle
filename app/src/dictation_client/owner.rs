use std::sync::Mutex;

use super::{ClientDictation, DictationId, Phase};

#[derive(Debug, Default)]
enum Slot {
    /// The dictation in progress, if any, is the user's own.
    #[default]
    User,
    /// A program asks for the dictation that is about to start.
    Offered(ClientDictation),
    Started(ClientDictation),
}

/// Which program the dictation in progress belongs to. A program is tied to one
/// dictation: every start settles the owner anew, and whatever ends a dictation
/// takes it.
#[derive(Debug, Default)]
pub struct DictationOwner {
    slot: Mutex<Slot>,
}

impl DictationOwner {
    fn with_slot<T>(&self, f: impl FnOnce(&mut Slot) -> T) -> T {
        f(&mut self.slot.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Runs `start`, which reaches [`Self::begin`] if a dictation can start.
    /// Gives the program back if it did not.
    pub fn start_for(
        &self,
        dictation: ClientDictation,
        start: impl FnOnce(),
    ) -> Result<(), ClientDictation> {
        self.with_slot(|slot| *slot = Slot::Offered(dictation));
        start();
        self.with_slot(|slot| match std::mem::take(slot) {
            Slot::Offered(dictation) => Err(dictation),
            taken @ (Slot::User | Slot::Started(_)) => {
                *slot = taken;
                Ok(())
            }
        })
    }

    /// A dictation starts, for the program that asked for it or for the user.
    pub fn begin(&self) -> Option<ClientDictation> {
        let program = self.with_slot(|slot| match std::mem::take(slot) {
            Slot::User | Slot::Started(_) => None,
            Slot::Offered(dictation) => {
                *slot = Slot::Started(dictation.clone());
                Some(dictation)
            }
        });
        if let Some(dictation) = &program {
            dictation.enter(Phase::Loading);
        }
        program
    }

    /// The dictation in progress reaches `phase`.
    pub fn enter(&self, phase: Phase) {
        if let Some(dictation) = self.current() {
            dictation.enter(phase);
        }
    }

    /// The program of the dictation in progress, until its end is asked for.
    pub fn current(&self) -> Option<ClientDictation> {
        self.with_slot(|slot| match slot {
            Slot::User | Slot::Offered(_) => None,
            Slot::Started(dictation) => Some(dictation.clone()),
        })
    }

    pub fn is_current(&self, id: DictationId) -> bool {
        self.current().is_some_and(|dictation| dictation.id() == id)
    }

    /// The dictation ends: its program goes with it.
    pub fn take(&self) -> Option<ClientDictation> {
        self.with_slot(|slot| match std::mem::take(slot) {
            Slot::User | Slot::Offered(_) => None,
            Slot::Started(dictation) => Some(dictation),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::DictationOwner;
    use crate::dictation_client::ClientDictation;

    #[test]
    fn a_program_owns_the_dictation_it_asked_for_and_no_other() {
        let owner = DictationOwner::default();
        let (dictation, _mailbox) = ClientDictation::open(None);
        let id = dictation.id();
        owner
            .start_for(dictation, || assert!(owner.begin().is_some()))
            .unwrap();
        assert!(owner.is_current(id));
        assert!(owner.take().is_some());
        assert!(!owner.is_current(id));
        assert!(owner.take().is_none());
        assert!(owner.begin().is_none(), "the next one is the user's");
    }

    #[test]
    fn a_start_that_does_not_happen_gives_the_program_back() {
        let owner = DictationOwner::default();
        let (dictation, _mailbox) = ClientDictation::open(None);
        let id = dictation.id();
        let refused = owner.start_for(dictation, || {}).unwrap_err();
        assert_eq!(refused.id(), id);
        assert!(owner.begin().is_none());
    }

    #[test]
    fn a_dictation_nobody_ended_leaves_no_owner_to_the_next() {
        let owner = DictationOwner::default();
        let (dictation, _mailbox) = ClientDictation::open(None);
        owner
            .start_for(dictation, || {
                owner.begin();
            })
            .unwrap();
        assert!(owner.begin().is_none());
        assert!(owner.current().is_none());
    }
}
