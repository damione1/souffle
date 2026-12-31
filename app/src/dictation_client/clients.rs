use std::sync::{Arc, Mutex, MutexGuard, Weak};

use tracing::warn;

use super::place::Place;
use super::session::{ClientDictation, Mailbox, Shared};
use super::{AppName, ErrorCode};
use crate::db::Database;

/// Whether other programs may dictate, and the dictations they have open.
#[derive(Default)]
pub struct DictationClients(Arc<Mutex<Access>>);

#[derive(Default)]
struct Access {
    /// The user switched the setting off, whatever the database says: saving
    /// takes time, and can fail.
    withdrawn: bool,
    /// How many times they did. A permit given before the last one is void.
    withdrawals: u64,
    /// Every dictation a program may still wait for, wherever it is in the app.
    dictations: Vec<Weak<Shared>>,
}

fn locked(access: &Mutex<Access>) -> MutexGuard<'_, Access> {
    access.lock().unwrap_or_else(|p| p.into_inner())
}

impl DictationClients {
    /// `None` when the setting is off, and when it cannot be read.
    pub fn permit(&self, db: &Database) -> Option<Permit> {
        let withdrawals = {
            let access = locked(&self.0);
            (!access.withdrawn).then_some(access.withdrawals)?
        };
        match crate::settings::external_dictation_enabled(db) {
            Ok(true) => Some(Permit {
                access: Arc::clone(&self.0),
                withdrawals,
                place: None,
            }),
            Ok(false) => None,
            Err(error) => {
                warn!("Refused another program's dictation, its setting is unreadable: {error}");
                None
            }
        }
    }

    /// The user switched the setting off. From here no permit is valid, and
    /// every program still waiting is refused. Ending the dictation in progress
    /// is up to the interface.
    pub fn withdraw(&self) {
        let dictations = {
            let mut access = locked(&self.0);
            access.withdrawn = true;
            access.withdrawals += 1;
            std::mem::take(&mut access.dictations)
        };
        for dictation in dictations.iter().filter_map(Weak::upgrade) {
            dictation.withdraw();
        }
    }

    pub fn is_withdrawn(&self) -> bool {
        locked(&self.0).withdrawn
    }

    /// The user switched the setting on.
    pub fn consent(&self) -> Consent {
        Consent {
            access: Arc::clone(&self.0),
            withdrawals: locked(&self.0).withdrawals,
        }
    }

    /// The Mac goes to sleep: no program gets another word of the dictation it
    /// interrupts.
    pub fn hush(&self) {
        let dictations = locked(&self.0).dictations.clone();
        for dictation in dictations.iter().filter_map(Weak::upgrade) {
            dictation.lose(ErrorCode::Interrupted);
        }
    }
}

/// Counts once it is saved, unless the user took it back meanwhile.
#[must_use]
pub struct Consent {
    access: Arc<Mutex<Access>>,
    withdrawals: u64,
}

impl Consent {
    /// The user has not taken it back.
    pub fn stands(&self) -> bool {
        locked(&self.access).withdrawals == self.withdrawals
    }

    pub fn saved(self) {
        let mut access = locked(&self.access);
        if access.withdrawals == self.withdrawals {
            access.withdrawn = false;
        }
    }
}

/// Proof that the user lets other programs dictate, for one request. Void as
/// soon as they no longer do.
#[derive(Clone)]
pub struct Permit {
    access: Arc<Mutex<Access>>,
    withdrawals: u64,
    /// A request keeps its connection's place until the interface is done with
    /// it, even if its program gave up.
    place: Option<Place>,
}

impl Permit {
    pub fn is_valid(&self) -> bool {
        locked(&self.access).withdrawals == self.withdrawals
    }

    pub(super) fn holding(mut self, place: Place) -> Self {
        self.place = Some(place);
        self
    }

    /// `None` once the permit is void.
    pub(super) fn open(&self, app: Option<AppName>) -> Option<(ClientDictation, Mailbox)> {
        let mut access = locked(&self.access);
        if access.withdrawals != self.withdrawals {
            return None;
        }
        let (dictation, mailbox) = ClientDictation::open(app);
        access.dictations.retain(|open| open.strong_count() > 0);
        access.dictations.push(mailbox.shared());
        Some((dictation, mailbox))
    }
}

impl PartialEq for Permit {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.access, &other.access) && self.withdrawals == other.withdrawals
    }
}

impl std::fmt::Debug for Permit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Permit({})", self.withdrawals)
    }
}

#[cfg(test)]
pub(super) fn granted() -> Permit {
    Permit {
        access: Arc::default(),
        withdrawals: 0,
        place: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dictation_client::Phase;
    use crate::dictation_client::session::Mailed;
    use crate::settings::AppSettings;
    use crate::test_helpers::fixtures::{sample_segment, test_db};

    fn store(db: &Database, enabled: bool) {
        AppSettings {
            external_dictation_enabled: enabled,
            ..AppSettings::default()
        }
        .save(db)
        .unwrap();
    }

    /// AC7: a new install, and an update from a version without the setting,
    /// both have no such key.
    #[test]
    fn nothing_is_permitted_until_the_user_switches_it_on() {
        let (db, _dir) = test_db();
        let clients = DictationClients::default();
        assert_eq!(clients.permit(&db), None);
        store(&db, true);
        assert!(clients.permit(&db).is_some());
        store(&db, false);
        assert_eq!(clients.permit(&db), None);
    }

    #[test]
    fn an_unreadable_setting_permits_nothing() {
        let (db, _dir) = test_db();
        for value in ["maybe", "1", "\"true\"", ""] {
            db.set_setting("external_dictation_enabled", value).unwrap();
            assert_eq!(DictationClients::default().permit(&db), None, "{value}");
        }
    }

    /// The app reads its settings all at once: its switch then shows off.
    #[test]
    fn settings_the_app_cannot_read_permit_nothing() {
        let (db, _dir) = test_db();
        store(&db, true);
        db.set_setting("theme", "{").unwrap();
        assert!(AppSettings::load(&db).is_err());
        assert_eq!(DictationClients::default().permit(&db), None);
    }

    /// Before the switch is saved, and even if it never is.
    #[test]
    fn switching_it_off_voids_what_was_permitted_at_once() {
        let (db, _dir) = test_db();
        store(&db, true);
        let clients = DictationClients::default();
        let permit = clients.permit(&db).unwrap();
        assert!(permit.is_valid());

        clients.withdraw();
        assert!(!permit.is_valid());
        assert!(permit.open(None).is_none());
        assert_eq!(clients.permit(&db), None, "the database still says yes");

        clients.consent().saved();
        assert!(clients.permit(&db).is_some());
        assert!(!permit.is_valid(), "an old permit does not come back");
    }

    #[test]
    fn a_yes_taken_back_before_it_was_saved_does_not_count() {
        let (db, _dir) = test_db();
        store(&db, true);
        let clients = DictationClients::default();
        clients.withdraw();
        let consent = clients.consent();
        clients.withdraw();
        consent.saved();
        assert!(clients.is_withdrawn());
        assert_eq!(clients.permit(&db), None);
    }

    /// The text may already wait for the program to read it.
    #[test]
    fn switching_it_off_refuses_every_program_still_waiting() {
        let (db, _dir) = test_db();
        store(&db, true);
        let clients = DictationClients::default();
        let (queued, queued_mailbox) = clients.permit(&db).unwrap().open(None).unwrap();
        let (heard, heard_mailbox) = clients.permit(&db).unwrap().open(None).unwrap();
        heard.enter(Phase::Loading);
        heard.feed().hear(&sample_segment("on se voit", 0.0, 1.0));
        let (ended, ended_mailbox) = clients.permit(&db).unwrap().open(None).unwrap();
        ended.deliver("mardi".into());

        clients.withdraw();
        heard.feed().hear(&sample_segment("mardi", 1.0, 2.0));
        heard.deliver("on se voit mardi".into());
        for (dictation, mailbox) in [
            (queued, queued_mailbox),
            (heard, heard_mailbox),
            (ended, ended_mailbox),
        ] {
            assert!(dictation.is_over());
            assert_eq!(
                mailbox.next(),
                Mailed::Answer(Err(ErrorCode::NotAllowed.into()))
            );
        }
    }
}
