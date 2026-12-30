use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::{Arc, Mutex};

use super::*;

/// A folder that stands for the Mac: apps, and the folder of the command.
struct Mac(tempfile::TempDir);

/// How macOS spells an accent on some disks, and what a shell would act on.
const TRAPS: &str = "Souffle\u{301} \"it's\" $(id) `id` \\ &.app";

impl Mac {
    fn new() -> Self {
        let mac = Self(tempfile::tempdir().unwrap());
        std::fs::create_dir_all(mac.folder()).unwrap();
        mac
    }

    fn folder(&self) -> PathBuf {
        self.0.path().join("usr local/bin")
    }

    fn path(&self) -> PathBuf {
        self.folder().join("souffle")
    }

    /// Installs or updates an app, and returns its program.
    fn app(&self, name: &str, identifier: &str) -> PathBuf {
        let contents = self.0.path().join(name).join("Contents");
        let _ = std::fs::remove_dir_all(&contents);
        std::fs::create_dir_all(contents.join("MacOS")).unwrap();
        for program in ["souffle", "souffle-mcp"] {
            let program = contents.join("MacOS").join(program);
            std::fs::write(&program, "").unwrap();
            set_mode(&program, 0o755);
        }
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleExecutable</key><string>souffle</string><key>CFBundleIdentifier</key><string>{identifier}</string></dict></plist>"#
        );
        std::fs::write(contents.join("Info.plist"), plist).unwrap();
        contents.join("MacOS/souffle")
    }

    fn souffle(&self) -> PathBuf {
        self.app(TRAPS, APP_IDENTIFIER)
    }

    fn nightly(&self) -> PathBuf {
        self.app("Soufflé Nightly.app", NIGHTLY_APP_IDENTIFIER)
    }

    fn link_to(&self, target: impl AsRef<Path>) {
        let _ = std::fs::remove_file(self.path());
        symlink(target, self.path()).unwrap();
    }

    /// Moves a folder, and leaves a link to it at its place.
    fn redirect(&self, folder: &str) {
        let (from, to) = (self.0.path().join(folder), self.0.path().join("elsewhere"));
        std::fs::rename(&from, &to).unwrap();
        symlink(&to, &from).unwrap();
    }

    /// The command of an app that may write in the folder.
    fn command(&self, program: &Path) -> CommandLink {
        CommandLink::new(self.path(), program.into(), |_| {
            panic!("a password was asked for")
        })
    }

    /// The command of an app that may not. `meanwhile` happens while the
    /// password is asked for, then the change runs as it does for root.
    fn guarded(
        &self,
        program: &Path,
        meanwhile: impl Fn() + Send + Sync + 'static,
    ) -> (CommandLink, Arc<Mutex<usize>>) {
        let folder = self.folder();
        set_mode(&folder, 0o555);
        let asked = Arc::new(Mutex::new(0));
        let count = Arc::clone(&asked);
        let command = CommandLink::new(self.path(), program.into(), move |change| {
            *count.lock().unwrap() += 1;
            set_mode(&folder, 0o755);
            meanwhile();
            let ended = change.run_in_shell(&as_root());
            set_mode(&folder, 0o555);
            ended
        });
        (command, asked)
    }
}

/// What a folder holds, down to the text of its files and links.
fn content(folder: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        let kind = path.symlink_metadata().unwrap().file_type();
        if kind.is_symlink() {
            found.push(format!("{path:?} -> {:?}", path.read_link().unwrap()));
        } else if kind.is_dir() {
            found.push(format!("{path:?}/"));
            found.extend(content(&path));
        } else {
            let text = std::fs::read_to_string(&path).unwrap();
            found.push(format!("{path:?}: {text}"));
        }
    }
    found.sort();
    found
}

impl Drop for Mac {
    fn drop(&mut self) {
        set_mode(&self.folder(), 0o755);
    }
}

fn set_mode(folder: &Path, mode: u32) {
    let _ = std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode));
}

const ACTIONS: [CommandAction; 3] = [
    CommandAction::Install,
    CommandAction::Replace,
    CommandAction::Uninstall,
];

type Put = Box<dyn Fn() + Send + Sync>;

/// Puts at the path what is not a link to a Soufflé, one kind after the other.
fn others(mac: &Mac) -> Vec<(&'static str, Put)> {
    let path = mac.path();
    let root = mac.0.path().to_path_buf();
    let link = |target: PathBuf| {
        let path = path.clone();
        Box::new(move || symlink(&target, &path).unwrap()) as Put
    };
    let folder = root.join("some folder");
    std::fs::create_dir_all(&folder).unwrap();
    let program = root.join("souffle");
    std::fs::write(&program, "").unwrap();
    // Only the identifier tells them apart from a Soufflé.
    let namesake = mac.app("other/Soufflé.app", "com.example.souffle");
    let probe = mac.app("probe/Soufflé.app", "com.souffle.dev.aec-probe");
    let sidecar = mac.nightly().with_file_name("souffle-mcp");
    let (file_at, folder_at) = (path.clone(), path.clone());
    vec![
        (
            "a file",
            Box::new(move || std::fs::write(&file_at, "mine").unwrap()),
        ),
        (
            "a folder",
            Box::new(move || {
                std::fs::create_dir(&folder_at).unwrap();
                std::fs::write(folder_at.join("kept"), "mine").unwrap();
            }),
        ),
        ("a link to a folder", link(folder)),
        ("a link to a program", link(program)),
        ("a link to another app", link(namesake)),
        ("a link to a tool of ours", link(probe)),
        ("a link to the MCP server", link(sidecar)),
        ("a link to a bundle", link(root.join("Soufflé Nightly.app"))),
        (
            "a broken link to the MCP server",
            link(root.join("Gone.app/Contents/MacOS/souffle-mcp")),
        ),
        (
            "a broken link to no bundle",
            link(root.join("gone/Contents/MacOS/souffle")),
        ),
        (
            "a broken link from here",
            link("Gone.app/Contents/MacOS/souffle".into()),
        ),
    ]
}

fn clear(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_dir_all(path);
}

#[test]
fn the_state_is_what_the_disk_holds() {
    let mac = Mac::new();
    let (souffle, nightly) = (mac.souffle(), mac.nightly());
    let command = mac.command(&souffle);
    assert_eq!(command.state(), CommandState::Absent);

    mac.link_to(&souffle);
    let CommandState::Installed(link) = command.state() else {
        panic!("{:?}", command.state());
    };
    assert_eq!(link.text, souffle);

    mac.link_to(&nightly);
    let CommandState::OtherCopy(link) = command.state() else {
        panic!("{:?}", command.state());
    };
    assert_eq!(link.app().file_name().unwrap(), "Soufflé Nightly.app");
    assert!(matches!(
        mac.command(&nightly).state(),
        CommandState::Installed(_)
    ));

    clear(&mac.path());
    for (what, put) in others(&mac) {
        put();
        let state = command.state();
        if what.starts_with("a broken link") {
            assert!(matches!(state, CommandState::Broken(_)), "{state:?}");
        } else {
            assert_eq!(state, CommandState::Taken, "{what}");
        }
        clear(&mac.path());
    }

    set_mode(&mac.folder(), 0o000);
    let state = command.state();
    assert!(matches!(state, CommandState::Unreadable(_)), "{state:?}");
}

#[test]
fn a_link_is_ours_however_it_spells_the_path() {
    let mac = Mac::new();
    let program = mac.souffle();
    let command = mac.command(&program);
    let relative = Path::new("../..").join(program.strip_prefix(mac.0.path()).unwrap());
    let composed = program.to_str().unwrap().replace("e\u{301}", "\u{e9}");
    let through_a_link = mac.0.path().join("alias");
    symlink(&program, &through_a_link).unwrap();
    for target in [relative, composed.into(), through_a_link] {
        mac.link_to(&target);
        let state = command.state();
        assert!(matches!(state, CommandState::Installed(_)), "{target:?}");
        assert_eq!(
            command.apply(CommandAction::Uninstall),
            Ok(ChangeEnd::Done),
            "{target:?}"
        );
        assert_eq!(command.state(), CommandState::Absent);
    }
    assert!(program.exists());
}

/// AC2, AC5, without a password then with one.
#[test]
fn the_command_is_installed_replaced_and_uninstalled() {
    for guarded in [false, true] {
        let mac = Mac::new();
        let (souffle, nightly) = (mac.souffle(), mac.nightly());
        let (command, asked) = if guarded {
            mac.guarded(&souffle, || {})
        } else {
            (mac.command(&souffle), Arc::default())
        };
        let done = Ok(ChangeEnd::Done);
        assert_eq!(command.apply(CommandAction::Install), done);
        assert_eq!(mac.path().read_link().unwrap(), souffle);
        assert!(matches!(command.state(), CommandState::Installed(_)));

        assert_eq!(command.apply(CommandAction::Uninstall), done);
        assert_eq!(command.state(), CommandState::Absent);

        set_mode(&mac.folder(), 0o755);
        mac.link_to(&nightly);
        if guarded {
            set_mode(&mac.folder(), 0o555);
        }
        assert_eq!(command.apply(CommandAction::Replace), done);
        assert_eq!(mac.path().read_link().unwrap(), souffle);
        assert!(souffle.exists() && nightly.exists());
        assert_eq!(*asked.lock().unwrap(), if guarded { 3 } else { 0 });
    }
}

/// People move and delete apps. Only the text of the link still names them.
#[test]
fn a_dead_link_to_a_souffle_is_replaced() {
    for guarded in [false, true] {
        let mac = Mac::new();
        let souffle = mac.souffle();
        let gone = mac.0.path().join("Soufflé Nightly 3.app");
        mac.link_to(gone.join("Contents/MacOS/souffle"));
        let command = if guarded {
            mac.guarded(&souffle, || {}).0
        } else {
            mac.command(&souffle)
        };
        let CommandState::Gone(link) = command.state() else {
            panic!("{:?}", command.state());
        };
        assert_eq!(link.app(), gone);
        assert_eq!(command.apply(CommandAction::Replace), Ok(ChangeEnd::Done));
        assert_eq!(mac.path().read_link().unwrap(), souffle);
    }
}

#[test]
fn a_missing_folder_is_created_for_everyone() {
    for missing in ["usr local/bin", "usr local"] {
        for with_rights in [false, true] {
            let mac = Mac::new();
            std::fs::remove_dir_all(mac.0.path().join(missing)).unwrap();
            let command = mac.command(&mac.souffle());
            let state = command.state();
            assert_eq!(state, CommandState::Absent);
            let ended = if with_rights {
                let (_, change) = command.change(&state).unwrap();
                change.run_in_shell(&as_root())
            } else {
                command.apply(CommandAction::Install)
            };
            assert_eq!(ended, Ok(ChangeEnd::Done), "{missing}, {with_rights}");
            assert!(matches!(command.state(), CommandState::Installed(_)));
            let mode = mac.folder().metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
    }
}

/// The disk changed after the page was read.
#[test]
fn a_click_that_no_longer_fits_the_disk_does_nothing() {
    let mac = Mac::new();
    let (souffle, nightly) = (mac.souffle(), mac.nightly());
    let gone = mac.0.path().join("Gone.app/Contents/MacOS/souffle");
    let command = mac.command(&souffle);
    for (target, fitting) in [
        (None, CommandAction::Install),
        (Some(&nightly), CommandAction::Replace),
        (Some(&gone), CommandAction::Replace),
        (Some(&souffle), CommandAction::Uninstall),
    ] {
        clear(&mac.path());
        if let Some(target) = target {
            mac.link_to(target);
        }
        let before = content(&mac.folder());
        for action in ACTIONS.into_iter().filter(|action| *action != fitting) {
            let ended = command.apply(action);
            assert_eq!(ended, Ok(ChangeEnd::Outdated), "{action:?}, {target:?}");
            assert_eq!(content(&mac.folder()), before);
        }
    }
}

/// AC4, AC5.
#[test]
fn what_is_not_a_link_to_souffle_is_left_alone() {
    let mac = Mac::new();
    let command = mac.command(&mac.souffle());
    for (what, put) in others(&mac) {
        put();
        let before = content(&mac.folder());
        for action in ACTIONS {
            let ended = command.apply(action);
            assert_eq!(ended, Ok(ChangeEnd::Outdated), "{action:?} on {what}");
        }
        assert_eq!(content(&mac.folder()), before, "{what}");
        clear(&mac.path());
    }
}

/// AC4, AC5: the step that runs with rights trusts nothing seen before.
#[test]
fn what_took_the_path_during_the_password_is_left_alone() {
    let mac = Mac::new();
    let (souffle, nightly) = (mac.souffle(), mac.nightly());
    for action in ACTIONS {
        for (what, put) in others(&mac) {
            let path = mac.path();
            clear(&path);
            match action {
                CommandAction::Install => {}
                CommandAction::Replace => mac.link_to(&nightly),
                CommandAction::Uninstall => mac.link_to(&souffle),
            }
            let put_there = Arc::new(Mutex::new(Vec::new()));
            let (folder, seen) = (mac.folder(), Arc::clone(&put_there));
            let (command, asked) = mac.guarded(&souffle, move || {
                clear(&path);
                put();
                *seen.lock().unwrap() = content(&folder);
            });
            let ended = command.apply(action);
            assert_eq!(ended, Ok(ChangeEnd::Outdated), "{action:?}, {what}");
            assert_eq!(*asked.lock().unwrap(), 1);
            let put_there = put_there.lock().unwrap();
            assert!(!put_there.is_empty());
            assert_eq!(content(&mac.folder()), *put_there, "{action:?}, {what}");
            set_mode(&mac.folder(), 0o755);
        }
    }
}

/// AC2: a link that leads nowhere is not an installation.
#[test]
fn an_app_that_left_during_the_password_is_not_linked() {
    let leaves: [fn(&Path); 3] = [
        |program| std::fs::remove_file(program).unwrap(),
        |program| set_mode(program, 0o644),
        |program| {
            std::fs::remove_file(program).unwrap();
            std::fs::create_dir(program).unwrap();
        },
    ];
    for action in [CommandAction::Install, CommandAction::Replace] {
        for (how, leave) in leaves.into_iter().enumerate() {
            let mac = Mac::new();
            let (souffle, nightly) = (mac.souffle(), mac.nightly());
            if action == CommandAction::Replace {
                mac.link_to(&nightly);
            }
            let before = content(&mac.folder());
            let program = souffle.clone();
            let (command, asked) = mac.guarded(&souffle, move || leave(&program));
            let ended = command.apply(action);
            assert_eq!(ended, Ok(ChangeEnd::Outdated), "{action:?}, {how}");
            assert_eq!(*asked.lock().unwrap(), 1);
            assert_eq!(content(&mac.folder()), before, "{action:?}, {how}");
        }
    }
}

/// The user agrees to a change in `/usr/local/bin`, not where a link leads.
#[test]
fn rights_are_only_used_in_a_folder_of_root() {
    let refused = Ok(ChangeEnd::FolderRefused);
    for folder in ["usr local", "usr local/bin"] {
        for action in ACTIONS {
            let mac = Mac::new();
            let (souffle, nightly) = (mac.souffle(), mac.nightly());
            match action {
                CommandAction::Install => {}
                CommandAction::Replace => mac.link_to(&nightly),
                CommandAction::Uninstall => mac.link_to(&souffle),
            }
            mac.redirect(folder);
            let before = content(&mac.folder());
            let (command, asked) = mac.guarded(&souffle, || {});
            assert_eq!(command.apply(action), refused, "{action:?}, {folder}");
            assert_eq!(*asked.lock().unwrap(), 1);
            assert_eq!(content(&mac.folder()), before, "{action:?}, {folder}");

            // The rights of the user are enough here, and stay enough.
            set_mode(&mac.folder(), 0o755);
            let ended = mac.command(&souffle).apply(action);
            assert_eq!(ended, Ok(ChangeEnd::Done), "{action:?}, {folder}");
        }
    }

    // A real folder, of someone else than who runs the change.
    let mac = Mac::new();
    let foreign = "/usr/share/man/souffle".into();
    let command = CommandLink::new(foreign, mac.souffle(), |change| {
        change.run_in_shell(&as_root())
    });
    assert_eq!(command.apply(CommandAction::Install), refused);
}

/// AC3.
#[test]
fn closing_the_password_window_changes_nothing() {
    let mac = Mac::new();
    let (souffle, nightly) = (mac.souffle(), mac.nightly());
    for (action, target) in [
        (CommandAction::Install, None),
        (CommandAction::Replace, Some(&nightly)),
        (CommandAction::Uninstall, Some(&souffle)),
    ] {
        set_mode(&mac.folder(), 0o755);
        clear(&mac.path());
        if let Some(target) = target {
            mac.link_to(target);
        }
        set_mode(&mac.folder(), 0o555);
        let before = content(&mac.folder());
        let command = CommandLink::new(mac.path(), souffle.clone(), |change| {
            change.run_script(&ask_with("error number -128"))
        });
        assert_eq!(command.apply(action), Ok(ChangeEnd::Cancelled));
        assert_eq!(content(&mac.folder()), before);
    }
}

const UNPRIVILEGED: &str = "do shell script command";

/// `ASK` with `instead` in place of the one line that no test may run: it
/// opens a window of macOS.
fn ask_with(instead: &str) -> String {
    let privileged = format!("{UNPRIVILEGED} with prompt reason with administrator privileges");
    assert_eq!(ASK.matches(&privileged).count(), 1);
    let ask = ASK.replace(&privileged, instead);
    assert!(!ask.contains("privileges"));
    ask
}

/// The same script without the rights, and so without a window.
#[test]
fn osascript_passes_every_path_as_it_is() {
    let mac = Mac::new();
    let (souffle, nightly) = (mac.souffle(), mac.nightly());
    let folder = mac.folder();
    set_mode(&folder, 0o555);
    let command = CommandLink::new(mac.path(), souffle.clone(), move |change| {
        set_mode(&folder, 0o755);
        let ended = change.run_script(&ask_with(UNPRIVILEGED));
        set_mode(&folder, 0o555);
        ended
    });
    let done = Ok(ChangeEnd::Done);
    assert_eq!(command.apply(CommandAction::Install), done);
    assert_eq!(mac.path().read_link().unwrap(), souffle);
    assert_eq!(command.apply(CommandAction::Uninstall), done);
    assert_eq!(command.state(), CommandState::Absent);

    // Seen as a link to Nightly, then taken by a file.
    set_mode(&mac.folder(), 0o755);
    mac.link_to(&nightly);
    let state = command.state();
    let (_, change) = command.change(&state).unwrap();
    clear(&mac.path());
    std::fs::write(mac.path(), "mine").unwrap();
    let ended = change.run_script(&ask_with(UNPRIVILEGED));
    assert_eq!(ended, Ok(ChangeEnd::Outdated));
    assert_eq!(std::fs::read_to_string(mac.path()).unwrap(), "mine");

    mac.redirect("usr local/bin");
    let ended = change.run_script(&ask_with(UNPRIVILEGED));
    assert_eq!(ended, Ok(ChangeEnd::FolderRefused));
}

#[test]
fn a_failure_says_why() {
    let mac = Mac::new();
    set_mode(&mac.folder(), 0o555);
    let command = CommandLink::new(mac.path(), mac.souffle(), |change| change.run());
    let error = command.apply(CommandAction::Install).unwrap_err();
    assert!(error.contains("Permission denied"), "{error}");
    let command = CommandLink::new(mac.path(), mac.souffle(), |change| {
        change.run_script(&ask_with(UNPRIVILEGED))
    });
    let error = command.apply(CommandAction::Install).unwrap_err();
    assert!(error.contains("Permission denied"), "{error}");
    assert_eq!(command.state(), CommandState::Absent);
}

/// AC6.
#[test]
fn the_link_outlives_an_update_of_the_app() {
    let mac = Mac::new();
    let command = mac.command(&mac.souffle());
    assert_eq!(command.apply(CommandAction::Install), Ok(ChangeEnd::Done));
    let app = mac.0.path().join(TRAPS);
    std::fs::rename(&app, mac.0.path().join("previous.app")).unwrap();
    assert!(matches!(command.state(), CommandState::Gone(_)));
    let updated = mac.souffle();
    assert!(matches!(command.state(), CommandState::Installed(_)));
    assert_eq!(
        mac.path().canonicalize().unwrap(),
        updated.canonicalize().unwrap()
    );
}

/// AC7.
#[test]
fn an_app_that_does_not_stay_there_is_not_installed() {
    let mac = Mac::new();
    let settled = mac.souffle();
    assert!(lasts(&settled));
    // The system volume is read-only, as a disk image is.
    let system = Path::new("/System/Library/CoreServices/Finder.app/Contents/MacOS/Finder");
    assert!(system.exists() && !lasts(system));
    let translocated = mac.app("AppTranslocation/1A2B/d/Soufflé.app", APP_IDENTIFIER);
    let bare = mac.0.path().join("target/debug/souffle-slint");
    for program in [&translocated, &bare] {
        let command = mac.command(program);
        assert!(!command.can_link(), "{program:?}");
        let ended = command.apply(CommandAction::Install);
        assert_eq!(ended, Ok(ChangeEnd::Outdated), "{program:?}");
        assert_eq!(command.state(), CommandState::Absent);

        mac.link_to(&settled);
        let ended = command.apply(CommandAction::Replace);
        assert_eq!(ended, Ok(ChangeEnd::Outdated), "{program:?}");
        assert_eq!(mac.path().read_link().unwrap(), settled);
        clear(&mac.path());
    }
}
