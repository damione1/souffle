//! SOU-445: the command in Settings, in a temporary folder that stands for
//! `/usr/local/bin`, with a fake in place of the prompt of macOS.

use std::cell::Cell;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementRoot};
use slint::ComponentHandle;
use souffle_lib::command_link::{ChangeEnd, CommandLink};
use souffle_lib::constants::{APP_IDENTIFIER, NIGHTLY_APP_IDENTIFIER};

use crate::ui_feedback_tests::{
    alone, click, labelled, main_window, press, run_events, settle, settle_until, tap,
};
use crate::{CommandLineUi, CommandLinkState, MainWindow, SettingsTab, command_link_ui};

const INSTALL: [&str; 2] = ["Install the command", "Installer la commande"];
const REPLACE: [&str; 2] = ["Replace", "Remplacer"];
const UNINSTALL: [&str; 2] = ["Uninstall", "Désinstaller"];
const ALLOW: [&str; 2] = [
    "Let other programs start a dictation",
    "Autoriser d'autres programmes à lancer une dictée",
];

const DOUBLE_CLICK: Duration = Duration::from_millis(500);

/// How the user, or macOS, answers the prompt.
enum Answer {
    Agree,
    End(ChangeEnd),
    Fail(&'static str),
}

struct Mac {
    root: tempfile::TempDir,
    asked: Arc<AtomicUsize>,
    answers: Sender<Answer>,
    window: MainWindow,
}

impl Mac {
    /// Settings are closed, and the command comes from the app at `place`.
    fn new(place: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("bin");
        std::fs::create_dir(&folder).unwrap();
        let program = app(root.path(), place, APP_IDENTIFIER);
        let window = main_window();
        window.set_onboarding_open(false);
        window.set_settings_tab(SettingsTab::System);

        let asked = Arc::new(AtomicUsize::new(0));
        let (answers, answer) = channel();
        let answer = Mutex::new(answer);
        let count = Arc::clone(&asked);
        protect(&folder, true);
        let link = folder.join("souffle");
        let command = CommandLink::new(link, program, move |change| {
            count.fetch_add(1, Ordering::SeqCst);
            match answer.lock().unwrap().recv().unwrap() {
                Answer::Agree => {
                    protect(&folder, false);
                    let ended = change.run();
                    protect(&folder, true);
                    ended
                }
                Answer::End(end) => Ok(end),
                Answer::Fail(why) => Err(why.into()),
            }
        });
        command_link_ui::wire(&window, command, DOUBLE_CLICK);
        Self {
            root,
            asked,
            answers,
            window,
        }
    }

    fn path(&self) -> PathBuf {
        self.root.path().join("bin/souffle")
    }

    /// Something other than Settings changes the disk.
    fn put(&self, change: impl FnOnce(&Path)) {
        let folder = self.root.path().join("bin");
        protect(&folder, false);
        let _ = std::fs::remove_file(self.path());
        change(&self.path());
        protect(&folder, true);
    }

    fn open_settings(&self) {
        self.window.invoke_settings_requested();
        settle();
    }

    fn ui(&self) -> CommandLineUi<'_> {
        self.window.global::<CommandLineUi>()
    }

    fn shows(&self, state: CommandLinkState) {
        settle_until(&format!("{state:?}"), || {
            self.ui().get_state() == state && !self.ui().get_busy()
        });
    }

    /// The enabled button with one of these labels.
    fn button(&self, labels: &[&str]) -> Option<ElementHandle> {
        let labels = labels.iter().map(ToString::to_string).collect::<Vec<_>>();
        self.window
            .root_element()
            .query_descendants()
            .match_predicate(move |element| {
                element.accessible_role() == Some(AccessibleRole::Button)
                    && element.accessible_enabled() == Some(true)
                    && element
                        .accessible_label()
                        .is_some_and(|label| labels.iter().any(|wanted| label == wanted.as_str()))
            })
            .find_first()
    }

    /// Whether the page shows this text, whole.
    fn reads(&self, text: &str) -> bool {
        let text = text.to_string();
        self.window
            .root_element()
            .query_descendants()
            .match_predicate(move |element| {
                element
                    .accessible_label()
                    .is_some_and(|label| label == text.as_str())
            })
            .find_first()
            .is_some()
    }

    fn has_no_button(&self) -> bool {
        [INSTALL, REPLACE, UNINSTALL]
            .iter()
            .all(|labels| self.button(labels).is_none())
    }

    fn click(&self, labels: &[&str]) {
        let button = self.button(labels);
        click(
            &self.window,
            &button.unwrap_or_else(|| panic!("no {labels:?}")),
        );
    }

    fn wait_for_the_prompt(&self, count: usize) {
        settle_until("the prompt is open", || {
            self.asked.load(Ordering::SeqCst) == count
        });
    }
}

impl Drop for Mac {
    fn drop(&mut self) {
        protect(&self.root.path().join("bin"), false);
    }
}

fn protect(folder: &Path, protected: bool) {
    let mode = if protected { 0o555 } else { 0o755 };
    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Creates an app, and returns its program.
fn app(root: &Path, place: &str, identifier: &str) -> PathBuf {
    let contents = root.join(place).join("Contents");
    std::fs::create_dir_all(contents.join("MacOS")).unwrap();
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleExecutable</key><string>souffle</string><key>CFBundleIdentifier</key><string>{identifier}</string></dict></plist>"#
    );
    std::fs::write(contents.join("Info.plist"), plist).unwrap();
    let program = contents.join("MacOS/souffle");
    std::fs::write(&program, "").unwrap();
    protect(&program, false);
    program
}

/// AC1, AC2, AC5, AC8, AC9.
#[test]
fn one_prompt_installs_the_command_while_settings_stay_usable() {
    alone(|| {
        let mac = Mac::new("Soufflé.app");
        let window = &mac.window;
        let toggled = Rc::new(Cell::new(0));
        let count = Rc::clone(&toggled);
        window.on_settings_external_dictation_enabled_changed(move |_| count.set(count.get() + 1));
        mac.open_settings();
        mac.shows(CommandLinkState::Absent);
        let switch = labelled(window, AccessibleRole::Switch, &ALLOW);
        let install = mac.button(&INSTALL).unwrap();
        assert!(install.absolute_position().y < switch.absolute_position().y);

        click(window, &install);
        mac.wait_for_the_prompt(1);
        assert!(mac.has_no_button());
        click(window, &install);
        // Whatever the button shows, one change runs at a time.
        mac.ui().invoke_action_requested(mac.ui().invoke_action());
        assert_eq!(toggled.get(), 0);
        click(window, &labelled(window, AccessibleRole::Switch, &ALLOW));
        assert_eq!(toggled.get(), 1, "Settings are frozen");

        press(window, slint::platform::Key::Escape);
        assert!(!window.get_settings_open());
        mac.open_settings();
        assert!(mac.has_no_button());
        assert_eq!(mac.ui().get_state(), CommandLinkState::Absent);
        assert!(mac.path().symlink_metadata().is_err());

        mac.answers.send(Answer::Agree).unwrap();
        mac.shows(CommandLinkState::Installed);
        assert!(mac.path().is_symlink());
        assert_eq!(mac.asked.load(Ordering::SeqCst), 1);
        assert_eq!(toggled.get(), 1, "the permission changed with the command");

        mac.click(&UNINSTALL);
        mac.wait_for_the_prompt(2);
        mac.answers.send(Answer::Agree).unwrap();
        mac.shows(CommandLinkState::Absent);
        assert!(mac.button(&INSTALL).is_some());
        assert!(mac.path().symlink_metadata().is_err());
    });
}

/// AC2, where no password is needed: the change is over before the second click.
#[test]
fn a_double_click_installs_the_command_once() {
    alone(|| {
        let mac = Mac::new("Soufflé.app");
        protect(&mac.root.path().join("bin"), false);
        mac.open_settings();
        mac.shows(CommandLinkState::Absent);
        let install = mac.button(&INSTALL).unwrap();
        tap(&mac.window, &install);
        let deadline = Instant::now() + Duration::from_secs(10);
        while mac.ui().get_state() != CommandLinkState::Installed {
            assert!(Instant::now() < deadline, "never installed");
            std::thread::yield_now();
            run_events();
        }
        tap(&mac.window, &install);
        mac.shows(CommandLinkState::Installed);
        assert!(mac.path().is_symlink());
        assert_eq!(mac.asked.load(Ordering::SeqCst), 0);

        // A click of its own.
        click(&mac.window, &install);
        mac.shows(CommandLinkState::Absent);
        assert!(mac.path().symlink_metadata().is_err());
    });
}

/// AC3.
#[test]
fn a_closed_prompt_says_nothing_and_a_failure_says_why() {
    alone(|| {
        let mac = Mac::new("Soufflé.app");
        mac.open_settings();
        mac.shows(CommandLinkState::Absent);
        mac.click(&INSTALL);
        mac.answers.send(Answer::Fail("the disk is full")).unwrap();
        mac.shows(CommandLinkState::Absent);
        let said = mac.ui().get_error();
        assert!(said.contains("the disk is full"), "{said}");

        mac.click(&INSTALL);
        mac.wait_for_the_prompt(2);
        assert_eq!(mac.ui().get_error(), "");
        mac.answers.send(Answer::End(ChangeEnd::Cancelled)).unwrap();
        mac.shows(CommandLinkState::Absent);
        assert_eq!(mac.ui().get_error(), "");
        assert!(mac.button(&INSTALL).is_some());
        assert!(mac.path().symlink_metadata().is_err());

        mac.click(&INSTALL);
        mac.answers
            .send(Answer::End(ChangeEnd::FolderRefused))
            .unwrap();
        mac.wait_for_the_prompt(3);
        mac.shows(CommandLinkState::Absent);
        let said = mac.ui().get_error();
        assert!(said.starts_with("/usr/local/bin "), "{said}");
        assert!(mac.reads(&said));

        // Taken by something else during the prompt.
        mac.click(&INSTALL);
        mac.wait_for_the_prompt(4);
        mac.put(|path| std::fs::write(path, "mine").unwrap());
        mac.answers.send(Answer::Agree).unwrap();
        mac.shows(CommandLinkState::Taken);
        assert_ne!(mac.ui().get_error(), "");
        assert_eq!(std::fs::read_to_string(mac.path()).unwrap(), "mine");
    });
}

/// AC4, and the state follows the disk each time the page shows.
#[test]
fn the_page_reads_the_disk_each_time_it_shows() {
    alone(|| {
        let mac = Mac::new("Soufflé.app");
        let nightly = app(mac.root.path(), "Nightly.app", NIGHTLY_APP_IDENTIFIER);
        mac.put(|path| symlink(&nightly, path).unwrap());
        mac.open_settings();
        mac.shows(CommandLinkState::OtherCopy);
        assert!(mac.ui().get_detail().ends_with("/Nightly.app"));
        assert!(mac.button(&REPLACE).is_some());

        std::fs::remove_dir_all(mac.root.path().join("Nightly.app")).unwrap();
        press(&mac.window, slint::platform::Key::Escape);
        mac.open_settings();
        mac.shows(CommandLinkState::Gone);
        assert!(mac.ui().get_detail().ends_with("/Nightly.app"));
        assert!(mac.reads(&mac.ui().invoke_description()));
        assert!(mac.button(&REPLACE).is_some());

        mac.put(|path| std::fs::write(path, "mine").unwrap());
        mac.window.set_settings_tab(SettingsTab::Audio);
        settle();
        mac.window.set_settings_tab(SettingsTab::System);
        mac.shows(CommandLinkState::Taken);
        assert!(mac.reads(&mac.ui().invoke_description()));
        assert!(mac.has_no_button());

        mac.put(|path| symlink("/gone/souffle", path).unwrap());
        press(&mac.window, slint::platform::Key::Escape);
        mac.open_settings();
        mac.shows(CommandLinkState::Broken);
        assert_eq!(mac.ui().get_detail(), "/gone/souffle");
        assert!(mac.has_no_button());
        assert_eq!(mac.asked.load(Ordering::SeqCst), 0);
    });
}

/// AC7.
#[test]
fn a_temporary_copy_offers_no_installation_and_says_why() {
    alone(|| {
        let mac = Mac::new("AppTranslocation/1A2B/d/Soufflé.app");
        mac.open_settings();
        mac.shows(CommandLinkState::Absent);
        assert!(mac.ui().get_temporary());
        assert!(mac.has_no_button());
        let said = mac.ui().invoke_description();
        assert!(said.contains("Applications"), "{said}");
        assert!(mac.reads(&said));

        let link = |target: PathBuf| mac.put(|path| symlink(target, path).unwrap());
        link(app(mac.root.path(), "Nightly.app", NIGHTLY_APP_IDENTIFIER));
        press(&mac.window, slint::platform::Key::Escape);
        mac.open_settings();
        mac.shows(CommandLinkState::OtherCopy);
        assert!(mac.has_no_button());
        link("/Gone.app/Contents/MacOS/souffle".into());
        press(&mac.window, slint::platform::Key::Escape);
        mac.open_settings();
        mac.shows(CommandLinkState::Gone);
        assert!(mac.has_no_button());
    });
}

#[test]
fn the_window_can_go_during_the_prompt() {
    alone(|| {
        let mac = Mac::new("Soufflé.app");
        mac.open_settings();
        mac.shows(CommandLinkState::Absent);
        mac.click(&INSTALL);
        mac.wait_for_the_prompt(1);
        mac.window.hide().unwrap();
        mac.answers.send(Answer::Agree).unwrap();
        mac.shows(CommandLinkState::Installed);
        mac.window.show().unwrap();
        settle();
        assert!(mac.button(&UNINSTALL).is_some());
    });
}
