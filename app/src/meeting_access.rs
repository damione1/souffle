//! The meeting writer owns its id until every DB/audio writer has gone away.
//! Reservations and deletion use the same mutex. It is never held across an
//! await, actor reply, or native/window dispatch. Lock order: access -> machine
//! -> lease phase; DB is acquired only after the permission has been checked.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use crate::lock_ext::MutexExt;
use crate::state_machine::{AppStateMachine, RecordingKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeetingDeleteBlockReason {
    Starting,
    Recording,
    Finalizing,
}

/// The lock a permission read or a deletion found poisoned. Either way the
/// meeting stays protected: callers treat it as a refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PoisonedLock {
    #[error("Lock poisoned: meeting writers")]
    Writers,
    #[error("Lock poisoned: app state")]
    Machine,
    #[error("Lock poisoned: meeting phase")]
    Phase,
}

#[derive(Debug, thiserror::Error)]
pub enum MeetingDeleteError {
    #[error("{}", .0.message())]
    Blocked(MeetingDeleteBlockReason),
    #[error(transparent)]
    Lock(#[from] PoisonedLock),
    #[error("{0}")]
    Failed(String),
}

impl From<MeetingDeleteBlockReason> for MeetingDeleteError {
    fn from(reason: MeetingDeleteBlockReason) -> Self {
        Self::Blocked(reason)
    }
}

/// Why closing the header of a meeting whose start failed did not complete.
#[derive(Debug, thiserror::Error)]
pub enum MeetingRecoveryError {
    #[error("Meeting {0} no longer exists")]
    Missing(String),
    #[error("{0}")]
    Audio(String),
    #[error("{0}")]
    Database(String),
}

impl MeetingDeleteBlockReason {
    pub fn message(self) -> &'static str {
        match self {
            Self::Starting => "This meeting is starting",
            Self::Recording => "This meeting is recording",
            Self::Finalizing => "This meeting is finalizing",
        }
    }
}

#[derive(Debug)]
struct LeaseInner {
    phase: Arc<Mutex<MeetingDeleteBlockReason>>,
}

impl Drop for LeaseInner {
    fn drop(&mut self) {
        permissions_changed();
    }
}

/// Clone only when handing ownership to an actual writer. The registry holds
/// weak references, so the last writer's drop releases the reservation even
/// when a start/stop future is cancelled or a writer unwinds.
#[derive(Debug, Clone)]
pub struct MeetingLease(Arc<LeaseInner>);

impl MeetingLease {
    pub(crate) fn set_phase(&self, phase: MeetingDeleteBlockReason) {
        {
            let mut current = self.0.phase.lock().unwrap_or_else(|p| p.into_inner());
            if *current == phase {
                return;
            }
            *current = phase;
        }
        permissions_changed();
    }
}

struct MeetingWriter {
    owner: Weak<LeaseInner>,
    // Read the phase without upgrading ownership: a permission read must
    // never become the final owner and emit its drop event under our locks.
    phase: Arc<Mutex<MeetingDeleteBlockReason>>,
}

#[derive(Default)]
pub(crate) struct MeetingAccess {
    writers: Mutex<HashMap<String, MeetingWriter>>,
}

impl MeetingAccess {
    pub(crate) fn reserve(&self, id: &str) -> Result<MeetingLease, String> {
        let mut writers = self.writers.acquire()?;
        writers.retain(|_, writer| writer.owner.strong_count() != 0);
        if writers.contains_key(id) {
            return Err("This meeting already has an active writer".into());
        }
        let phase = Arc::new(Mutex::new(MeetingDeleteBlockReason::Starting));
        let lease = MeetingLease(Arc::new(LeaseInner {
            phase: Arc::clone(&phase),
        }));
        writers.insert(
            id.to_string(),
            MeetingWriter {
                owner: Arc::downgrade(&lease.0),
                phase,
            },
        );
        drop(writers);
        permissions_changed();
        Ok(lease)
    }

    pub(crate) fn block(
        &self,
        machine: &Mutex<AppStateMachine>,
        id: &str,
    ) -> Result<Option<MeetingDeleteBlockReason>, PoisonedLock> {
        let writers = lock(&self.writers, PoisonedLock::Writers)?;
        let machine = lock(machine, PoisonedLock::Machine)?;
        blocked_reason(&writers, &machine, id)
    }

    /// A meeting starting or recording, as opposed to one only finalizing.
    pub(crate) fn meeting_in_progress(
        &self,
        machine: &Mutex<AppStateMachine>,
    ) -> Result<bool, PoisonedLock> {
        let writers = lock(&self.writers, PoisonedLock::Writers)?;
        let machine = lock(machine, PoisonedLock::Machine)?;
        if matches!(*machine, AppStateMachine::RecordingMeeting { .. }) {
            return Ok(true);
        }
        for writer in writers
            .values()
            .filter(|writer| writer.owner.strong_count() != 0)
        {
            if *lock(&writer.phase, PoisonedLock::Phase)? != MeetingDeleteBlockReason::Finalizing {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn delete<T>(
        &self,
        machine: &Mutex<AppStateMachine>,
        id: &str,
        action: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, MeetingDeleteError> {
        self.while_released(machine, id, || action().map_err(MeetingDeleteError::Failed))
    }

    /// Run `action` on a meeting no writer owns. Nothing can start or resume
    /// it before `action` returns, so its writes are never lost to a recorder
    /// that read the meeting just before them.
    pub(crate) fn while_released<T, E>(
        &self,
        machine: &Mutex<AppStateMachine>,
        id: &str,
        action: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: From<MeetingDeleteBlockReason> + From<PoisonedLock>,
    {
        let writers = lock(&self.writers, PoisonedLock::Writers)?;
        // Keep both locks until the DB and disk writes have finished. Normal
        // start/resume are protected by their lease before touching either.
        let machine = lock(machine, PoisonedLock::Machine)?;
        let block = blocked_reason(&writers, &machine, id)?;
        guard_action(block, action)?
    }
}

/// Shared early-exit helper for UI handlers and the serialized backend action.
/// No side effect belongs before this call; the reason is also what UI projects.
pub fn guard_action<T>(
    block: Option<MeetingDeleteBlockReason>,
    action: impl FnOnce() -> T,
) -> Result<T, MeetingDeleteBlockReason> {
    match block {
        Some(reason) => Err(reason),
        None => Ok(action()),
    }
}

fn blocked_reason(
    writers: &HashMap<String, MeetingWriter>,
    machine: &AppStateMachine,
    id: &str,
) -> Result<Option<MeetingDeleteBlockReason>, PoisonedLock> {
    let state_reason = match machine {
        AppStateMachine::RecordingMeeting { meeting_id, .. } if meeting_id == id => {
            Some(MeetingDeleteBlockReason::Recording)
        }
        AppStateMachine::Stopping { was_recording, .. } => match was_recording {
            RecordingKind::Meeting { meeting_id } if meeting_id == id => {
                Some(MeetingDeleteBlockReason::Finalizing)
            }
            RecordingKind::Meeting { .. } | RecordingKind::Dictation => None,
        },
        AppStateMachine::Idle
        | AppStateMachine::Downloading { .. }
        | AppStateMachine::Downloaded { .. }
        | AppStateMachine::Loading { .. }
        | AppStateMachine::Ready { .. }
        | AppStateMachine::RecordingDictation { .. }
        | AppStateMachine::RecordingMeeting { .. }
        | AppStateMachine::TranscribingFile { .. }
        | AppStateMachine::Unloading { .. }
        | AppStateMachine::Error { .. } => None,
    };
    if state_reason.is_some() {
        return Ok(state_reason);
    }
    writers
        .get(id)
        .filter(|writer| writer.owner.strong_count() != 0)
        .map(|writer| lock(&writer.phase, PoisonedLock::Phase).map(|phase| *phase))
        .transpose()
}

fn lock<T>(mutex: &Mutex<T>, which: PoisonedLock) -> Result<MutexGuard<'_, T>, PoisonedLock> {
    mutex.lock().map_err(|_| which)
}

fn permissions_changed() {
    crate::native::bridge::dispatch(
        crate::native::bridge::NativeAction::MeetingDeletePermissionsChanged,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::default_transcription_profile;
    use crate::state_machine::ErrorRecovery;

    #[test]
    fn guard_exits_before_the_action_for_every_block_reason() {
        for reason in [
            MeetingDeleteBlockReason::Starting,
            MeetingDeleteBlockReason::Recording,
            MeetingDeleteBlockReason::Finalizing,
        ] {
            let effects = std::cell::Cell::new(0);
            assert_eq!(
                guard_action(Some(reason), || effects.set(effects.get() + 1)),
                Err(reason)
            );
            assert_eq!(effects.get(), 0);
            guard_action(None, || effects.set(effects.get() + 1)).unwrap();
            assert_eq!(effects.get(), 1);
        }
    }

    #[test]
    fn poisoned_writers_refuse_permission_and_delete_before_the_action() {
        let access = Arc::new(MeetingAccess::default());
        let poison = Arc::clone(&access);
        std::thread::spawn(move || {
            let _writers = poison.writers.lock().unwrap();
            panic!("poison the writers lock");
        })
        .join()
        .unwrap_err();
        let machine = Mutex::new(AppStateMachine::Idle);
        assert_eq!(
            access.block(&machine, "meeting"),
            Err(PoisonedLock::Writers)
        );
        assert_eq!(
            access.meeting_in_progress(&machine),
            Err(PoisonedLock::Writers)
        );
        let ran = std::cell::Cell::new(false);
        let result = access.delete(&machine, "meeting", || {
            ran.set(true);
            Ok(())
        });
        assert!(matches!(
            result,
            Err(MeetingDeleteError::Lock(PoisonedLock::Writers))
        ));
        assert!(!ran.get());
    }

    #[test]
    fn only_a_starting_or_recording_meeting_is_in_progress() {
        let p = default_transcription_profile();
        let cases = [
            (AppStateMachine::Idle, false),
            (
                AppStateMachine::RecordingDictation {
                    profile: p.clone(),
                    session_id: 1,
                },
                false,
            ),
            (
                AppStateMachine::Stopping {
                    profile: p.clone(),
                    was_recording: RecordingKind::Meeting {
                        meeting_id: "meeting".into(),
                    },
                },
                false,
            ),
            (
                AppStateMachine::RecordingMeeting {
                    profile: p.clone(),
                    session_id: 1,
                    meeting_id: "meeting".into(),
                },
                true,
            ),
        ];
        for (machine, expected) in cases {
            let access = MeetingAccess::default();
            assert_eq!(
                access.meeting_in_progress(&Mutex::new(machine)).unwrap(),
                expected
            );
        }

        let access = MeetingAccess::default();
        let machine = Mutex::new(AppStateMachine::Ready { profile: p });
        let lease = access.reserve("meeting").unwrap();
        assert!(access.meeting_in_progress(&machine).unwrap());
        lease.set_phase(MeetingDeleteBlockReason::Finalizing);
        assert!(!access.meeting_in_progress(&machine).unwrap());
        drop(lease);
        assert!(!access.meeting_in_progress(&machine).unwrap());
    }

    #[test]
    fn every_state_without_meeting_ownership_allows_delete() {
        let p = default_transcription_profile();
        for machine in [
            AppStateMachine::Idle,
            AppStateMachine::Downloading { profile: p.clone() },
            AppStateMachine::Downloaded { profile: p.clone() },
            AppStateMachine::Loading { profile: p.clone() },
            AppStateMachine::Ready { profile: p.clone() },
            AppStateMachine::RecordingDictation {
                profile: p.clone(),
                session_id: 1,
            },
            AppStateMachine::Stopping {
                profile: p.clone(),
                was_recording: RecordingKind::Dictation,
            },
            AppStateMachine::Unloading {
                profile: p.clone(),
                next_profile: None,
            },
            AppStateMachine::Error {
                source: crate::state_machine::FailureSource::AudioCapture,
                message: "test".into(),
                recovery: ErrorRecovery::RetryFromIdle,
            },
        ] {
            let access = MeetingAccess::default();
            let machine = Mutex::new(machine);
            assert_eq!(access.block(&machine, "old").unwrap(), None);
        }
    }

    #[test]
    fn reservation_and_delete_are_serialized_until_the_disk_action_finishes() {
        let access = Arc::new(MeetingAccess::default());
        let machine = Arc::new(Mutex::new(AppStateMachine::Idle));
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let target = Arc::clone(&access);
        let state = Arc::clone(&machine);
        let delete = std::thread::spawn(move || {
            target.delete(&state, "meeting", || {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(matches!(
            access.writers.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        let (attempt_tx, attempt_rx) = crossbeam_channel::bounded(1);
        let target = Arc::clone(&access);
        let start = std::thread::spawn(move || {
            attempt_tx.send(()).unwrap();
            target.reserve("meeting")
        });
        attempt_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        release_tx.send(()).unwrap();
        delete.join().unwrap().unwrap();
        let lease = start.join().unwrap().unwrap();
        assert_eq!(
            access.block(&machine, "meeting").unwrap(),
            Some(MeetingDeleteBlockReason::Starting)
        );
        assert!(access.delete(&machine, "meeting", || Ok(())).is_err());
        drop(lease);
        access.delete(&machine, "meeting", || Ok(())).unwrap();
    }
}
