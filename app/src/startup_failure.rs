//! The end of an app that cannot start: the error goes to the log file, an
//! alert says why, then the process exits with an error code.

use std::path::Path;

use crate::i18n::{self, UiLocale};
use crate::logging;

/// A part the app cannot run without, with the error that stopped it.
#[derive(Debug)]
pub(crate) enum StartupFailure {
    Audio(String),
    Engine(String),
    Database(String),
}

#[derive(Debug, PartialEq, Eq)]
struct StartupAlert {
    title: &'static str,
    body: String,
    button: &'static str,
}

impl StartupFailure {
    pub(crate) fn show_and_exit(self) -> ! {
        self.exit_after(|alert| {
            crate::native::dialog::show_critical_alert(alert.title, &alert.body, alert.button)
        })
    }

    fn exit_after(self, show: impl FnOnce(&StartupAlert) -> Result<(), String>) -> ! {
        match &self {
            Self::Audio(e) => tracing::error!("Fatal: audio capture did not start: {e}"),
            Self::Engine(e) => tracing::error!("Fatal: engine did not start: {e}"),
            Self::Database(e) => tracing::error!("Fatal: Failed to open database: {e}"),
        }
        // Before the alert: it sends the user to the log, and may stay open
        // until the process is killed.
        logging::close();
        // The saved language is in the database, which is not open.
        let locale = UiLocale::from_preferred(&i18n::system_languages());
        if let Err(e) = show(&self.alert(locale, &logging::log_dir())) {
            eprintln!("{e}");
        }
        std::process::exit(1)
    }

    fn alert(&self, locale: UiLocale, log_dir: &Path) -> StartupAlert {
        let strings = locale.strings();
        let startup = &strings.startup;
        let reason = match self {
            Self::Audio(_) => startup.audio,
            Self::Engine(_) => startup.engine,
            Self::Database(_) => startup.database,
        };
        let logs = i18n::fill(startup.logs, &[("folder", &log_dir.display())]);
        StartupAlert {
            title: startup.failed,
            body: format!("{reason}\n\n{logs}"),
            button: strings.tray.quit,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::process::Command;

    use super::*;
    use crate::constants::{DB_FILENAME, app_data_dir};
    use crate::db::Database;

    const CHILD: &str = "SOUFFLE_TEST_STARTUP_FAILURE";
    const TEST_IDENTIFIER: &str = "com.souffle.startup-failure-test";
    const DAMAGED: &[u8] = b"not a database, and nobody may touch it";

    #[test]
    fn the_alert_gives_the_reason_and_the_log_folder_in_every_language() {
        let folder = Path::new("/Users/someone/logs");
        let mut bodies = HashSet::new();
        for locale in UiLocale::ALL {
            let startup = &locale.strings().startup;
            for (failure, reason) in [
                (StartupFailure::Audio("os error 35".into()), startup.audio),
                (StartupFailure::Engine("os error 35".into()), startup.engine),
                (
                    StartupFailure::Database("os error 35".into()),
                    startup.database,
                ),
            ] {
                let alert = failure.alert(locale, folder);
                assert_eq!(alert.title, startup.failed);
                assert_eq!(alert.button, locale.strings().tray.quit);
                assert!(alert.body.starts_with(reason), "{locale:?}: {alert:?}");
                assert!(alert.body.ends_with("/Users/someone/logs"), "{alert:?}");
                assert!(!alert.body.contains("os error"), "{alert:?}");
                assert!(bodies.insert(alert.body), "{locale:?}: {failure:?} repeats");
            }
        }
    }

    /// Runs in a process of its own, whose home is a temporary folder.
    fn fail_to_start(part: &str) -> ! {
        logging::init();
        let failure = match part {
            "audio" => StartupFailure::Audio("no thread left".into()),
            "engine" => StartupFailure::Engine("no thread left".into()),
            "database" => match Database::open(&app_data_dir().join(DB_FILENAME)) {
                Ok(_) => panic!("a damaged database opened"),
                Err(e) => StartupFailure::Database(e),
            },
            other => panic!("unknown part {other}"),
        };
        failure.exit_after(|alert| {
            println!("SHOWN {}", alert.title);
            println!("LOG {}", logged());
            Ok(())
        })
    }

    fn logged() -> String {
        std::fs::read_dir(logging::log_dir())
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect()
    }

    #[test]
    fn a_failed_start_logs_then_shows_an_alert_then_exits_with_an_error() {
        if let Ok(part) = std::env::var(CHILD) {
            fail_to_start(&part);
        }
        for (part, line) in [
            (
                "audio",
                "Fatal: audio capture did not start: no thread left",
            ),
            ("engine", "Fatal: engine did not start: no thread left"),
            ("database", "Fatal: Failed to open database: "),
        ] {
            let home = tempfile::tempdir().unwrap();
            let data = home
                .path()
                .join("Library/Application Support")
                .join(TEST_IDENTIFIER);
            std::fs::create_dir_all(&data).unwrap();
            std::fs::write(data.join(DB_FILENAME), DAMAGED).unwrap();

            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "startup_failure::tests::a_failed_start_logs_then_shows_an_alert_then_exits_with_an_error",
                    "--nocapture",
                ])
                .env(CHILD, part)
                .env("HOME", home.path())
                .env("SOUFFLE_APP_IDENTIFIER", TEST_IDENTIFIER)
                .env_remove("SOUFFLE_LOG")
                .output()
                .unwrap();

            let stdout = String::from_utf8_lossy(&output.stdout);
            assert_eq!(output.status.code(), Some(1), "{part}: {output:?}");
            let shown = stdout.split_once("SHOWN ").expect("no alert was shown").1;
            assert!(shown.contains(line), "{part}, log when shown: {shown}");
            assert_eq!(std::fs::read(data.join(DB_FILENAME)).unwrap(), DAMAGED);
        }
    }
}
