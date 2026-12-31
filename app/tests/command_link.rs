//! The command as people install it: a link to the binary of a bundle.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use souffle_lib::command_link::{ChangeEnd, CommandAction, CommandLink, CommandState};
use souffle_lib::constants::APP_IDENTIFIER;

/// Its `main` starts like the one of the app.
const BINARY: &str = env!("CARGO_BIN_EXE_souffle-summary-bench");
const IDENTIFIER: &str = "com.souffle.linktest";

struct Installed {
    home: tempfile::TempDir,
}

impl Installed {
    fn new() -> Self {
        // The path of a socket has about 100 bytes at most.
        let home = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let installed = Self { home };
        installed.create_app();
        symlink(installed.binary(), installed.link()).unwrap();
        std::fs::create_dir_all(installed.data()).unwrap();
        installed
    }

    fn create_app(&self) {
        std::fs::create_dir_all(self.contents().join("MacOS")).unwrap();
        std::fs::copy(BINARY, self.binary()).unwrap();
        self.identify(IDENTIFIER);
    }

    fn identify(&self, identifier: &str) {
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleExecutable</key><string>souffle</string><key>CFBundleIdentifier</key><string>{identifier}</string></dict></plist>"#
        );
        std::fs::write(self.contents().join("Info.plist"), plist).unwrap();
    }

    fn contents(&self) -> PathBuf {
        self.binary().ancestors().nth(2).unwrap().to_path_buf()
    }

    fn binary(&self) -> PathBuf {
        self.home
            .path()
            .join("Souffle\u{301} Test.app/Contents/MacOS/souffle")
    }

    fn link(&self) -> PathBuf {
        self.home.path().join("souffle")
    }

    fn data(&self) -> PathBuf {
        self.home
            .path()
            .join("Library/Application Support")
            .join(IDENTIFIER)
    }

    /// With a home of its own, so never the data nor the socket of a real app.
    fn command(&self, program: PathBuf, args: &[&str]) -> Command {
        let mut command = Command::new(program);
        command
            .args(args)
            .env("HOME", self.home.path())
            .env_remove("SOUFFLE_APP_IDENTIFIER")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, program: PathBuf, args: &[&str]) -> Output {
        self.command(program, args).output().unwrap()
    }
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

/// SOU-444. A link to Nightly must not reach the released app.
#[test]
fn a_dictation_command_asks_the_app_it_is_a_link_to() {
    let installed = Installed::new();
    let stop = ["dictate", "stop", "--json"];
    let nobody = installed.run(installed.link(), &stop);
    assert_eq!(nobody.status.code(), Some(3), "{nobody:?}");

    let app = UnixListener::bind(installed.data().join(souffle_schema::SOCKET_FILENAME)).unwrap();
    let answer = concat!(r#"{"jsonrpc":"2.0","id":1,"result":{"active":true}}"#, "\n");
    let app = std::thread::spawn(move || {
        let (mut program, _) = app.accept().unwrap();
        let mut asked = String::new();
        BufReader::new(&program).read_line(&mut asked).unwrap();
        program.write_all(answer.as_bytes()).unwrap();
        asked
    });
    let told = installed.run(installed.link(), &stop);
    assert_eq!(told.status.code(), Some(0), "{told:?}");
    assert_eq!(text(&told.stdout), answer);
    assert!(app.join().unwrap().contains("dictation.stop"));
}

/// SOU-444 AC4, AC6, without a terminal.
#[test]
fn the_link_lists_its_commands_and_refuses_the_others() {
    let installed = Installed::new();
    let listed = installed.run(installed.link(), &[]);
    assert_eq!(listed.status.code(), Some(0), "{listed:?}");
    assert!(text(&listed.stdout).contains("\n  dictate  "));
    assert_eq!(text(&listed.stderr), "");

    let refused = installed.run(installed.link(), &["unknown"]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(text(&refused.stderr).contains("\n  dictate  "));
    assert_eq!(text(&refused.stdout), "");
}

/// SOU-445 AC2, AC6. The app has its real identifier while the link is made,
/// and never while a program runs from it.
#[test]
fn the_link_that_settings_make_runs_the_command_and_outlives_an_update() {
    let installed = Installed::new();
    std::fs::remove_file(installed.link()).unwrap();
    let command = CommandLink::new(installed.link(), installed.binary(), |_| {
        panic!("a password was asked for")
    });
    installed.identify(APP_IDENTIFIER);
    assert_eq!(command.apply(CommandAction::Install), Ok(ChangeEnd::Done));
    assert!(matches!(command.state(), CommandState::Installed(_)));

    for _ in 0..2 {
        installed.identify(IDENTIFIER);
        let listed = installed.run(installed.link(), &[]);
        assert_eq!(listed.status.code(), Some(0), "{listed:?}");
        assert!(text(&listed.stdout).contains("\n  dictate  "));

        std::fs::remove_dir_all(installed.contents()).unwrap();
        installed.create_app();
        installed.identify(APP_IDENTIFIER);
        assert!(matches!(command.state(), CommandState::Installed(_)));
    }
}

#[test]
fn the_link_and_the_path_in_the_bundle_run_the_same_commands() {
    let installed = Installed::new();
    let expected = installed.run(installed.binary(), &["--list-engines", "--json"]);
    assert_eq!(expected.status.code(), Some(0), "{expected:?}");
    assert!(text(&expected.stdout).contains("whisper"));
    for program in [installed.link(), installed.binary()] {
        for command in [
            &["engines", "list", "--json"][..],
            &["--list-engines", "--json"],
        ] {
            let listed = installed.run(program.clone(), command);
            assert_eq!(listed, expected, "{program:?} {command:?}");
        }
    }
}

/// What a wrong command line writes on stdout, whole.
const INVALID: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"Invalid arguments.","data":{"code":"failed"}}}"#,
    "\n"
);

/// SOU-444 AC6. The error output of the second run has lost its reader.
#[test]
fn a_wrong_dictation_command_answers_one_json_line_and_nothing_else() {
    let installed = Installed::new();
    for program in [installed.link(), installed.binary()] {
        for line in [
            &["dictate", "stop", "--app", "X", "--json"][..],
            &["dictate", "unknown", "--json"],
            &["dictate", "start", "--json=true"],
            &["--json", "dictate", "start"],
            &["--json", "dictate"],
        ] {
            let heard = installed.run(program.clone(), line);
            assert_eq!(text(&heard.stdout), INVALID, "{line:?}");
            assert!(text(&heard.stderr).starts_with("error: "), "{heard:?}");
            assert_eq!(heard.status.code(), Some(1), "{line:?}");

            let (reader, writer) = std::io::pipe().unwrap();
            drop(reader);
            let mut unheard = installed.command(program.clone(), line);
            let unheard = unheard.stderr(writer).output().unwrap();
            assert_eq!(text(&unheard.stdout), INVALID, "{line:?}");
            assert_eq!(unheard.status.code(), Some(1), "{line:?}");
        }
    }
}
