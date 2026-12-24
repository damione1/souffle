//! An Apple Intelligence helper ends with the app that started it, however the
//! app goes away and whatever the helper is doing. No model is called.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const HELPER_ARG: &str = "--internal-apple-intelligence-helper";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppEnd {
    Killed,
    Quit,
}

impl AppEnd {
    const ALL: [Self; 2] = [Self::Killed, Self::Quit];

    fn role(self) -> &'static str {
        match self {
            Self::Killed => "app-until-killed",
            Self::Quit => "app-that-quits",
        }
    }
}

fn main() {
    if let Some(code) = souffle_lib::cli::try_run_headless() {
        std::process::exit(code);
    }
    let executable = std::env::current_exe().expect("test executable");
    let role = std::env::args().nth(1);
    if let Some(end) = AppEnd::ALL
        .into_iter()
        .find(|end| role.as_deref() == Some(end.role()))
    {
        return run_as_app(&executable, end);
    }
    for end in AppEnd::ALL {
        helper_ends_with_the_app(&executable, end);
    }
    println!("apple_helper_lifetime: no helper outlives a killed or a quitting app");
}

/// The helper inherits a stdin the test keeps open: like one in the middle of
/// a generation, it cannot learn from its pipe that the app is gone.
// The app ends without waiting for it, which is the case under test.
#[allow(clippy::zombie_processes)]
fn run_as_app(executable: &Path, end: AppEnd) {
    let helper = Command::new(executable)
        .arg(HELPER_ARG)
        .stdin(Stdio::inherit())
        .stdout(Stdio::null())
        .spawn()
        .expect("start helper");
    println!("{}", helper.id());
    match end {
        AppEnd::Killed => std::thread::sleep(Duration::from_secs(60)),
        AppEnd::Quit => {
            std::thread::sleep(Duration::from_millis(300));
            std::process::exit(0);
        }
    }
}

fn helper_ends_with_the_app(executable: &Path, end: AppEnd) {
    let mut app = Command::new(executable)
        .arg(end.role())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start app role");
    let held_open = app.stdin.take();
    let mut line = String::new();
    BufReader::new(app.stdout.take().expect("app stdout"))
        .read_line(&mut line)
        .expect("helper pid");
    let helper: libc::pid_t = line.trim().parse().expect("helper pid");
    assert!(is_running(helper), "the helper never started");

    match end {
        AppEnd::Killed => {
            std::thread::sleep(Duration::from_millis(300));
            app.kill().expect("kill app role");
        }
        AppEnd::Quit => {}
    }
    app.wait().expect("reap app role");

    let gone_by = Instant::now() + Duration::from_secs(5);
    while is_running(helper) && Instant::now() < gone_by {
        std::thread::sleep(Duration::from_millis(20));
    }
    let survived = is_running(helper);
    if survived {
        unsafe { libc::kill(helper, libc::SIGKILL) };
    }
    drop(held_open);
    assert!(!survived, "the helper outlived the app ({end:?})");
}

fn is_running(pid: libc::pid_t) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}
