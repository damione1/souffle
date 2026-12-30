//! `souffle dictate start`, `stop` and `cancel`: ask the running app, never
//! open it.

use std::io::{BufRead, BufReader, Error, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use super::AppName;
use super::protocol::{
    Call, Dictated, Ended, ErrorCode, ErrorObject, Message, Request, RequestId, Words, failure,
    request,
};

/// How long the app has to say anything. A dictation then lasts as long as it
/// lasts.
const FIRST_ANSWER_BUDGET: Duration = Duration::from_secs(15);

/// Longest message read. Days of speech stay far below it.
const MAX_LINE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DictationCommand<'a> {
    Dictate(Option<&'a AppName>),
    Stop,
    Cancel,
}

impl DictationCommand<'_> {
    fn call(self) -> Call {
        match self {
            Self::Dictate(app) => Call::Start { app: app.cloned() },
            Self::Stop => Call::Stop,
            Self::Cancel => Call::Cancel,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputFormat {
    /// The text alone, errors on the error output.
    Text,
    /// Every message, on a line each.
    Json,
}

/// One request per connection, so one id is enough.
fn id() -> RequestId {
    RequestId::Number(1.into())
}

/// The app's last line, and the result it holds.
struct Answer {
    line: String,
    outcome: Outcome,
}

enum Outcome {
    Dictated(Words),
    Ended { active: bool },
}

impl Outcome {
    /// `None` when `result` is not what `command` asks for.
    fn read(command: DictationCommand, result: serde_json::Value) -> Option<Self> {
        match command {
            DictationCommand::Dictate(_) => serde_json::from_value(result)
                .ok()
                .map(|Dictated { text }| Self::Dictated(text)),
            DictationCommand::Stop | DictationCommand::Cancel => serde_json::from_value(result)
                .ok()
                .map(|Ended { active }| Self::Ended { active }),
        }
    }
}

/// Returns the exit status.
pub(crate) fn run(
    command: DictationCommand,
    format: OutputFormat,
    socket: &Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let answer = ask(command, socket, |line| match format {
        OutputFormat::Text => Ok(()),
        OutputFormat::Json => print(out, line),
    });
    let printed = answer.and_then(|answer| {
        let line = match format {
            OutputFormat::Json => answer.line,
            OutputFormat::Text => told(answer.outcome, err),
        };
        print(out, &line).map_err(|_| unwritable())
    });
    match printed {
        Ok(()) => 0,
        Err(error) => report(&error, format, out, err),
    }
}

/// For the help of the commands.
pub(crate) fn exit_codes(success: &str, errors: &[ErrorCode]) -> String {
    let mut text = format!("Exit codes:\n  0  {success}");
    for error in errors {
        // The message of a busy app says which of the two it is.
        let explanation = if *error == ErrorCode::Busy {
            "Soufflé is already recording, or transcribing an audio file."
        } else {
            error.explanation()
        };
        text += &format!("\n  {}  {explanation}", error.exit_status());
    }
    text + "\nA wrong command line also ends with 1."
}

/// Also for what the command line parser refuses.
pub(crate) fn report_invalid_arguments(out: &mut dyn Write) -> i32 {
    let error = ErrorObject::new(ErrorCode::Failed, "Invalid arguments.");
    let _ = print(out, &failure(Some(id()), &error));
    error.data.code.exit_status()
}

fn report(
    error: &ErrorObject,
    format: OutputFormat,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    // Nothing is left to do when even this cannot be written.
    let _ = match format {
        OutputFormat::Json => print(out, &failure(Some(id()), error)),
        OutputFormat::Text => writeln!(err, "{}", error.message),
    };
    error.data.code.exit_status()
}

/// What the command prints of a result, without `--json`.
fn told(outcome: Outcome, err: &mut dyn Write) -> String {
    match outcome {
        Outcome::Dictated(Words(mut text)) => {
            text.push('\n');
            text
        }
        Outcome::Ended { active } => {
            if !active {
                let _ = writeln!(err, "No dictation started by a program is in progress.");
            }
            String::new()
        }
    }
}

fn print(out: &mut dyn Write, line: &str) -> std::io::Result<()> {
    out.write_all(line.as_bytes())?;
    out.flush()
}

fn unwritable() -> ErrorObject {
    ErrorObject::new(ErrorCode::Failed, "The output is closed.")
}

fn unreadable() -> ErrorObject {
    ErrorObject::new(ErrorCode::Failed, "Soufflé sent an unreadable answer.")
}

/// Sends the request and hands every notification to `on_line` until the
/// answer.
fn ask(
    command: DictationCommand,
    socket: &Path,
    mut on_line: impl FnMut(&str) -> std::io::Result<()>,
) -> Result<Answer, ErrorObject> {
    let stream = UnixStream::connect(socket).map_err(|error| {
        // No file, or one a Soufflé that is gone left behind.
        if matches!(
            error.kind(),
            ErrorKind::NotFound | ErrorKind::ConnectionRefused
        ) {
            return ErrorCode::NotRunning.into();
        }
        let message = format!("Could not reach Soufflé: {error}.");
        ErrorObject::new(ErrorCode::Failed, message)
    })?;
    let sent = request(&Request {
        id: id(),
        call: command.call(),
    });
    let _ = stream.set_read_timeout(Some(FIRST_ANSWER_BUDGET));
    let mut connection = BufReader::new(stream);
    let mut answered = false;
    // Closing the writing side would read as a program that left.
    if let Err(error) = connection.get_mut().write_all(sent.as_bytes()) {
        return Err(lost(&error, answered));
    }
    loop {
        let mut line = Vec::new();
        let mut bounded = connection.by_ref().take(MAX_LINE_BYTES);
        match bounded.read_until(b'\n', &mut line) {
            Ok(_) if line.ends_with(b"\n") => {}
            // An old version does not say a word.
            Ok(read) if read > 0 && !answered || read as u64 == MAX_LINE_BYTES => {
                return Err(unreadable());
            }
            Ok(_) => return Err(lost(&ErrorKind::UnexpectedEof.into(), answered)),
            Err(error) => return Err(lost(&error, answered)),
        }
        if !answered {
            answered = true;
            // macOS refuses this once the app has closed its side, when what
            // is left to read is already here.
            let _ = connection.get_ref().set_read_timeout(None);
        }
        let message = Message::parse(&line, &id()).ok_or_else(unreadable)?;
        let line = String::from_utf8(line).map_err(|_| unreadable())?;
        match message {
            Message::Error(error) => return Err(error),
            Message::Result(result) => {
                let outcome = Outcome::read(command, result).ok_or_else(unreadable)?;
                return Ok(Answer { line, outcome });
            }
            Message::Notification if matches!(command, DictationCommand::Dictate(_)) => {
                on_line(&line).map_err(|_| unwritable())?;
            }
            Message::Notification => return Err(unreadable()),
        }
    }
}

/// Versions without dictation requests hang up on them without a word, and
/// this version never does.
fn lost(error: &Error, answered: bool) -> ErrorObject {
    if answered {
        return ErrorObject::new(ErrorCode::Failed, "Soufflé quit during the dictation.");
    }
    if matches!(
        error.kind(),
        ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
    ) {
        return ErrorCode::TooOld.into();
    }
    ErrorObject::new(ErrorCode::Failed, "Soufflé does not answer.")
}
