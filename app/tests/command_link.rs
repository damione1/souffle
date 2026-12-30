//! The command as people install it: a link to the binary of a bundle.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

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
        let contents = installed.binary();
        let contents = contents.ancestors().nth(2).unwrap();
        std::fs::create_dir_all(contents.join("MacOS")).unwrap();
        std::fs::copy(BINARY, installed.binary()).unwrap();
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleExecutable</key><string>souffle</string><key>CFBundleIdentifier</key><string>{IDENTIFIER}</string></dict></plist>"#
        );
        std::fs::write(contents.join("Info.plist"), plist).unwrap();
        symlink(installed.binary(), installed.link()).unwrap();
        std::fs::create_dir_all(installed.data()).unwrap();
        installed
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
    fn run(&self, program: PathBuf, args: &[&str]) -> Output {
        Command::new(program)
            .args(args)
            .env("HOME", self.home.path())
            .env_remove("SOUFFLE_APP_IDENTIFIER")
            .stdin(Stdio::null())
            .output()
            .unwrap()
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
