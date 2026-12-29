use tracing::warn;

use crate::db::Database;

/// Proof that the user lets other programs drive a dictation. Read again for
/// every request, so switching the setting off applies to the next one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Permit(());

impl Permit {
    /// `None` when the setting is off, and when it cannot be read.
    pub fn read(db: &Database) -> Option<Self> {
        match crate::settings::external_dictation_enabled(db) {
            Ok(true) => Some(Self(())),
            Ok(false) => None,
            Err(error) => {
                warn!("Refused another program's dictation, its setting is unreadable: {error}");
                None
            }
        }
    }
}

#[cfg(test)]
pub(super) fn granted() -> Permit {
    Permit(())
}

#[cfg(test)]
mod tests {
    use super::Permit;
    use crate::settings::AppSettings;
    use crate::test_helpers::fixtures::test_db;

    /// AC7: a new install, and an update from a version without the setting,
    /// both have no such key.
    #[test]
    fn nothing_is_permitted_until_the_user_switches_it_on() {
        let (db, _dir) = test_db();
        assert_eq!(Permit::read(&db), None);

        AppSettings {
            external_dictation_enabled: true,
            ..AppSettings::default()
        }
        .save(&db)
        .unwrap();
        assert!(Permit::read(&db).is_some());

        AppSettings::default().save(&db).unwrap();
        assert_eq!(Permit::read(&db), None);
    }

    #[test]
    fn an_unreadable_setting_permits_nothing() {
        let (db, _dir) = test_db();
        for value in ["maybe", "1", "\"true\"", ""] {
            db.set_setting("external_dictation_enabled", value).unwrap();
            assert_eq!(Permit::read(&db), None, "{value}");
        }
    }
}
