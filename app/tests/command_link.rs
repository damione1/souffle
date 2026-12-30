//! The command as people install it: a link to the binary of a bundle.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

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

/// Plays the dictation `$CASE` says, and writes in `$DIR/calls` what it is asked.
const FAKE: &str = r#"#!/bin/sh
echo "$*" >> "$DIR/calls"
state() { echo '{"jsonrpc":"2.0","method":"dictation.state","params":{"state":"'"$1"'"}}'; }
case "$2 $CASE" in
"stop "*)
    [ -e "$DIR/recording" ] || echo "too early" >> "$DIR/calls"
    touch "$DIR/stopped" ;;
"start refused") echo '{"error":"busy"}'; exit 6 ;;
"start "*)
    state loading; sleep 0.8; touch "$DIR/recording"; state recording
    [ "$CASE" = late ] && { echo '{"error":"interrupted"}'; exit 9; }
    for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30; do
        [ -e "$DIR/stopped" ] && { state finalizing; echo '{"text":"See you"}'; exit 0; }
        sleep 0.1
    done
    exit 99 ;;
esac
"#;

/// The help is copied as it is, by people and by AI agents.
#[test]
fn the_background_steps_of_the_help_work_in_sh_and_zsh() {
    use std::os::unix::fs::PermissionsExt;
    let installed = Installed::new();
    let help = installed.run(installed.link(), &["dictate", "start", "--help"]);
    let help = text(&help.stdout);
    let (_, steps) = help.split_once("\nIn the background").unwrap();
    let (steps, _) = steps.split_once("\n\n").unwrap();
    let mut script: String = steps
        .lines()
        .filter_map(|line| match line.strip_prefix("  ") {
            Some(step) => Some(format!("{step}\n")),
            None => line
                .starts_with("Someone speaks.")
                .then(|| "sleep 0.3\n".into()),
        })
        .collect();
    assert_eq!(script.matches("sleep 0.3").count(), 1, "{script}");
    script += "exit $code\n";

    for shell in ["/bin/sh", "/bin/zsh"] {
        for (case, calls, code, answer) in [
            (
                "normal",
                "dictate start --json\ndictate stop\n",
                0,
                r#"{"text":"See you"}"#,
            ),
            (
                "refused",
                "dictate start --json\n",
                6,
                r#"{"error":"busy"}"#,
            ),
            (
                "late",
                "dictate start --json\n",
                9,
                r#"{"error":"interrupted"}"#,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let fake = dir.path().join("souffle");
            std::fs::write(&fake, FAKE).unwrap();
            std::fs::set_permissions(&fake, PermissionsExt::from_mode(0o755)).unwrap();
            let mut running = Command::new(shell)
                .args(["-c", &script])
                .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
                .env("DIR", dir.path())
                .env("CASE", case)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            // Wrong steps can wait forever.
            let deadline = Instant::now() + Duration::from_secs(20);
            while running.try_wait().unwrap().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = running.kill();
            let ran = running.wait_with_output().unwrap();
            let asked = std::fs::read_to_string(dir.path().join("calls")).unwrap();
            assert_eq!(asked, calls, "{shell} {case}");
            assert_eq!(ran.status.code(), Some(code), "{shell} {case}: {ran:?}");
            assert_eq!(text(&ran.stdout), format!("{answer}\n"), "{shell} {case}");
            assert_eq!(text(&ran.stderr), "", "{shell} {case}");
        }
    }
}
