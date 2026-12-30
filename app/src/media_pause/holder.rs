//! The process that holds one pause: `osascript` running `holder.js`.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

#[cfg(feature = "private-media")]
pub(super) const SCRIPT: Option<&str> = Some(include_str!("holder.js"));
#[cfg(not(feature = "private-media"))]
pub(super) const SCRIPT: Option<&str> = None;

/// About 50 ms in practice.
const READ_LIMIT: Duration = Duration::from_secs(3);
/// Above what the script allows itself, so only a process its own alarm
/// failed to end is killed.
const EXIT_LIMIT: Duration = Duration::from_secs(10);

pub(super) fn command() -> Option<Command> {
    SCRIPT.map(running)
}

/// The script travels inside the signed binary, and nothing from outside
/// reaches it.
pub(super) fn running(script: &str) -> Command {
    let mut command = Command::new("/usr/bin/osascript");
    command
        .args(["-l", "JavaScript", "-e", script])
        .env_clear()
        .current_dir("/");
    command
}

pub(super) struct Holder {
    process: Child,
    orders: ChildStdin,
    /// The process that plays.
    pub(super) player: i32,
}

impl Holder {
    /// Reads what plays. `Ok(None)` when nothing does.
    pub(super) fn start(mut command: Command) -> Result<Option<Self>, String> {
        let mut process = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            // launchd ends the group of an app that dies.
            .process_group(0)
            .spawn()
            .map_err(|error| format!("start: {error}"))?;
        let answer = read_line(&mut process);
        let orders = process.stdin.take();
        match (answer, orders) {
            (Ok(line), Some(orders)) if !line.is_empty() => match line.trim().parse() {
                Ok(player) if player > 0 => Ok(Some(Self {
                    process,
                    orders,
                    player,
                })),
                Ok(_) | Err(_) => {
                    end(process);
                    Err("unexpected answer".into())
                }
            },
            (Ok(_), orders) => {
                drop(orders);
                match exit_within(process, READ_LIMIT) {
                    Some(status) if status.success() => Ok(None),
                    Some(status) => Err(status.to_string()),
                    None => Err("no answer and no end".into()),
                }
            }
            (Err(error), _) => {
                end(process);
                Err(error)
            }
        }
    }

    /// `false` once it gave up what it was to hold.
    pub(super) fn is_running(&mut self) -> bool {
        matches!(self.process.try_wait(), Ok(None))
    }

    pub(super) fn order(&mut self, order: &str) {
        // A holder that is gone shows when it is waited for.
        let _ = writeln!(self.orders, "{order}");
    }

    /// Closes its input and waits for it to act on it, so that the next
    /// reading sees the result. It is never killed before its own alarm: it
    /// may be the only one that knows what to resume.
    pub(super) fn finish(self) {
        let Self {
            process, orders, ..
        } = self;
        drop(orders);
        exit_within(process, EXIT_LIMIT);
    }
}

/// How it ended, or `None` when it had to be killed.
fn exit_within(mut process: Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        match process.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    tracing::warn!("Media holder did not end by itself");
    end(process);
    None
}

fn end(mut process: Child) {
    let _ = process.kill();
    let _ = process.wait();
}

fn read_line(process: &mut Child) -> Result<String, String> {
    let stdout = process.stdout.take().ok_or("no output")?;
    let (answered, answer) = crossbeam_channel::bounded(1);
    std::thread::Builder::new()
        .name("media-pause-read".into())
        .spawn(move || {
            let mut line = String::new();
            let read = BufReader::new(stdout).read_line(&mut line);
            let _ = answered.send(read.map(|_| line));
        })
        .map_err(|error| format!("reader: {error}"))?;
    match answer.recv_timeout(READ_LIMIT) {
        Ok(read) => read.map_err(|error| error.to_string()),
        Err(_) => Err("no answer in time".into()),
    }
}
