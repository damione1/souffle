//! `souffle --dictate`, `--dictate-stop` and `--dictate-cancel`: ask the
//! running app, never open it.

use std::io::{BufRead, BufReader, Error, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use super::protocol::{
    Dictated, Ended, ErrorCode, ErrorObject, Method, Request, RequestId, Version, failure, request,
};

/// How long the app has to say anything. A dictation then lasts as long as it
/// lasts.
const FIRST_ANSWER_BUDGET: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DictationCommand {
    Dictate,
    Stop,
    Cancel,
}

impl DictationCommand {
    fn method(self) -> Method {
        match self {
            Self::Dictate => Method::Start,
            Self::Stop => Method::Stop,
            Self::Cancel => Method::Cancel,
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

#[derive(Deserialize)]
struct Incoming {
    result: Option<Value>,
    error: Option<ErrorObject>,
}

/// The app's last line, and the result it holds.
struct Answer {
    line: String,
    result: Value,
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
            OutputFormat::Text => told(command, answer.result, err)?,
        };
        print(out, &line).map_err(|_| unwritable())
    });
    match printed {
        Ok(()) => 0,
        Err(error) => report(&error, format, out, err),
    }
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
fn told(
    command: DictationCommand,
    result: Value,
    err: &mut dyn Write,
) -> Result<String, ErrorObject> {
    match command {
        DictationCommand::Dictate => {
            let Dictated { mut text } = serde_json::from_value(result).map_err(|_| unreadable())?;
            text.push('\n');
            Ok(text)
        }
        DictationCommand::Stop | DictationCommand::Cancel => {
            let Ended { active } = serde_json::from_value(result).map_err(|_| unreadable())?;
            if !active {
                let _ = writeln!(err, "No dictation started by a program is in progress.");
            }
            Ok(String::new())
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
        jsonrpc: Version::V2,
        id: id(),
        method: command.method(),
    });
    let _ = stream.set_read_timeout(Some(FIRST_ANSWER_BUDGET));
    let mut connection = BufReader::new(stream);
    let mut answered = false;
    // Closing the writing side would read as a program that left.
    if let Err(error) = connection.get_mut().write_all(sent.as_bytes()) {
        return Err(lost(&error, answered));
    }
    loop {
        let mut line = String::new();
        match connection.read_line(&mut line) {
            Ok(_) if line.ends_with('\n') => {}
            Ok(_) => return Err(lost(&ErrorKind::UnexpectedEof.into(), answered)),
            Err(error) => return Err(lost(&error, answered)),
        }
        if !answered {
            answered = true;
            // macOS refuses this once the app has closed its side, when what
            // is left to read is already here.
            let _ = connection.get_ref().set_read_timeout(None);
        }
        let incoming: Incoming = serde_json::from_str(&line).map_err(|_| unreadable())?;
        match incoming {
            Incoming {
                error: Some(error), ..
            } => return Err(error),
            Incoming {
                result: Some(result),
                ..
            } => return Ok(Answer { line, result }),
            Incoming {
                result: None,
                error: None,
            } => on_line(&line).map_err(|_| unwritable())?,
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
