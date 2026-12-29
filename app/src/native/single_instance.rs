//! Native replacement for `tauri-plugin-single-instance` (SOU-191).
//!
//! An advisory `flock` on a file under the app data directory decides who is
//! primary; a Unix domain socket next to it lets a second launch wake the
//! first instance's window instead of just exiting silently. No Objective-C
//! needed: `NSDistributedNotificationCenter` would also work but pulls in
//! more uncertain FFI surface for no real benefit over a local socket, since
//! both processes are always the same user on the same machine.

use std::io::{Read, Write};
use std::os::fd::IntoRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use souffle_schema::{FLUSH_LIVE_MEETING_REQUEST, SOCKET_FILENAME};
use tracing::warn;

use crate::constants::app_data_dir;
use crate::dictation_client::server::{DictationServer, Host};
use crate::native::bridge::{self, NativeAction};

fn lock_path() -> PathBuf {
    app_data_dir().join("souffle.lock")
}

pub(crate) fn socket_path() -> PathBuf {
    app_data_dir().join(SOCKET_FILENAME)
}

/// Longest wait for a client to finish writing its request.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_millis(500);

type FlushHandler = Box<dyn Fn() -> usize + Send + Sync>;

static FLUSH_HANDLER: OnceLock<FlushHandler> = OnceLock::new();

/// Answer the MCP sidecar's live-meeting flush requests with `handler`, which
/// returns how many segments it wrote. Set once, after startup.
pub fn on_flush_request(handler: impl Fn() -> usize + Send + Sync + 'static) {
    let _ = FLUSH_HANDLER.set(Box::new(handler));
}

static DICTATION_SERVER: DictationServer = DictationServer::new();

/// Answer the programs that ask for a dictation through `host`. Set once,
/// after startup.
pub(crate) fn on_dictation_request(host: Host) {
    DICTATION_SERVER.set_host(host);
}

/// Try to become the primary instance. Returns `true` if this process should
/// continue starting up normally, `false` if another instance is already
/// running (in which case it has already been asked to show its window, and
/// the caller should exit immediately without doing any further startup
/// work — no audio thread, no engine actor, no database open).
pub fn acquire_or_notify_existing() -> bool {
    let lock_file = match std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path())
    {
        Ok(f) => f,
        Err(e) => {
            warn!("Single-instance lock file could not be opened: {e}; continuing anyway");
            return true;
        }
    };

    let fd = lock_file.into_raw_fd();
    let locked = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0;

    if locked {
        // Leak the fd deliberately: the lock must live for the process
        // lifetime, and there is no natural owner to hold it otherwise.
        start_socket_listener();
        true
    } else {
        notify_existing_instance();
        false
    }
}

fn start_socket_listener() {
    let path = socket_path();
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            warn!(
                "Single-instance socket bind failed: {e}; second launches will not raise this window"
            );
            return;
        }
    };
    std::thread::Builder::new()
        .name("single-instance-listener".into())
        .spawn(move || {
            listen(&listener, &DICTATION_SERVER, || {
                bridge::dispatch(NativeAction::ShowMainWindow);
            });
        })
        .expect("failed to spawn single-instance listener thread");
}

fn listen(listener: &UnixListener, dictations: &'static DictationServer, show: impl Fn()) {
    for stream in listener.incoming().flatten() {
        match serve_request(stream, dictations) {
            Request::Show => show(),
            Request::FlushLiveMeeting | Request::Dictation => {}
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Request {
    Show,
    FlushLiveMeeting,
    /// Now served on a thread of its own.
    Dictation,
}

/// A second launch writes a show request and hangs up; the MCP sidecar sends a
/// flush request and waits for the reply; a JSON object is about a dictation.
/// Anything else raises the window, as every connection did before the sidecar
/// used this socket.
fn serve_request(mut stream: UnixStream, dictations: &'static DictationServer) -> Request {
    let mut request = Vec::new();
    let _ = stream.set_read_timeout(Some(REQUEST_READ_TIMEOUT));
    let _ = (&mut stream).take(1).read_to_end(&mut request);
    if let [first @ b'{'] = request[..] {
        dictations.serve(stream, first);
        return Request::Dictation;
    }
    let _ = (&mut stream)
        .take(FLUSH_LIVE_MEETING_REQUEST.len() as u64)
        .read_to_end(&mut request);
    if request != FLUSH_LIVE_MEETING_REQUEST {
        return Request::Show;
    }
    let written = FLUSH_HANDLER.get().map_or(0, |flush| flush());
    let _ = stream.write_all(written.to_string().as_bytes());
    Request::FlushLiveMeeting
}

fn notify_existing_instance() {
    match UnixStream::connect(socket_path()) {
        Ok(mut stream) => {
            let _ = stream.write_all(b"show");
        }
        Err(e) => warn!("Could not reach the running Soufflé instance: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dictation_client::command::{DictationCommand, OutputFormat, run};
    use crate::dictation_client::server::tests::{dictation, server};
    use crate::dictation_client::{ClientRequest, ErrorCode, Phase};
    use crate::test_helpers::fixtures::sample_segment;
    use crossbeam_channel::{Receiver, unbounded};
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader};

    fn assert_flushes(dictations: &'static DictationServer) {
        on_flush_request(|| 3);
        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(FLUSH_LIVE_MEETING_REQUEST).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();

        assert_eq!(serve_request(server, dictations), Request::FlushLiveMeeting);
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "3");
    }

    #[test]
    fn flush_request_runs_the_handler_and_replies_without_raising_the_window() {
        assert_flushes(server(true).0);
    }

    #[test]
    fn any_other_request_raises_the_window() {
        let dictations = server(true).0;
        for request in [&b"show"[..], b"", b"flush-live-meeting-and-more"] {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.write_all(request).unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();
            assert_eq!(serve_request(server, dictations), Request::Show);
        }
    }

    /// SOU-433 AC6: a dictation keeps its connection open for minutes.
    #[test]
    fn a_long_dictation_leaves_the_flush_and_the_second_launch_as_they_were() {
        let (dictations, submitted) = server(true);
        let (mut program, app) = UnixStream::pair().unwrap();
        program
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"dictation.start\"}\n")
            .unwrap();
        assert_eq!(serve_request(app, dictations), Request::Dictation);
        let dictation = dictation(&submitted);

        assert_flushes(dictations);
        let (mut launch, app) = UnixStream::pair().unwrap();
        launch.write_all(b"show").unwrap();
        drop(launch);
        assert_eq!(serve_request(app, dictations), Request::Show);

        assert!(!dictation.has_left());
        dictation.deliver("mardi".into());
        let mut answer = String::new();
        program.read_to_string(&mut answer).unwrap();
        assert!(answer.contains("mardi"));
    }

    /// A socket of the test's own, and the command run against it.
    struct Socket {
        path: PathBuf,
        shown: Receiver<()>,
        _dir: tempfile::TempDir,
    }

    impl Socket {
        fn served_by(
            serve: impl FnOnce(UnixListener, crossbeam_channel::Sender<()>) + Send + 'static,
        ) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("s");
            let listener = UnixListener::bind(&path).unwrap();
            let (show, shown) = unbounded();
            std::thread::spawn(move || serve(listener, show));
            Self {
                path,
                shown,
                _dir: dir,
            }
        }

        fn with(dictations: &'static DictationServer) -> Self {
            Self::served_by(move |listener, show| {
                listen(&listener, dictations, || show.send(()).unwrap());
            })
        }

        fn command(&self, command: DictationCommand, format: OutputFormat) -> Ran {
            Ran::on(&self.path, command, format)
        }
    }

    struct Ran {
        status: i32,
        out: String,
        err: String,
    }

    impl Ran {
        fn on(path: &std::path::Path, command: DictationCommand, format: OutputFormat) -> Self {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let status = run(command, format, path, &mut out, &mut err);
            Self {
                status,
                out: String::from_utf8(out).unwrap(),
                err: String::from_utf8(err).unwrap(),
            }
        }

        fn lines(&self) -> Vec<Value> {
            let lines = self.out.lines();
            lines
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }

        /// The error a program reads, and the exit status that goes with it.
        fn assert_failed(&self, format: OutputFormat, code: &str, status: i32) {
            assert_eq!(self.status, status, "{code}");
            match format {
                OutputFormat::Json => {
                    let lines = self.lines();
                    assert_eq!(lines.last().unwrap()["error"]["data"]["code"], code);
                    assert_eq!(self.err, "");
                }
                OutputFormat::Text => {
                    assert_eq!(self.out, "");
                    assert_ne!(self.err, "", "{code} is explained");
                }
            }
        }
    }

    const EVERY_COMMAND: [DictationCommand; 3] = [
        DictationCommand::Dictate,
        DictationCommand::Stop,
        DictationCommand::Cancel,
    ];
    const EVERY_FORMAT: [OutputFormat; 2] = [OutputFormat::Text, OutputFormat::Json];

    /// SOU-433 AC1.
    #[test]
    fn the_command_prints_the_final_text_alone() {
        let (dictations, submitted) = server(true);
        let socket = Socket::with(dictations);
        std::thread::spawn(move || {
            let dictation = dictation(&submitted);
            dictation.enter(Phase::Loading);
            dictation
                .feed()
                .hear(&sample_segment("on se voit", 0.0, 1.0));
            dictation.deliver("On se voit mardi.".into());
        });
        let ran = socket.command(DictationCommand::Dictate, OutputFormat::Text);
        assert_eq!((ran.status, ran.out.as_str()), (0, "On se voit mardi.\n"));
        assert_eq!(ran.err, "");
        assert!(socket.shown.is_empty());
    }

    /// SOU-433 AC2: each message is out before the next one exists.
    #[test]
    fn the_command_prints_each_message_as_it_arrives() {
        struct Lines(crossbeam_channel::Sender<Value>, Vec<u8>);
        impl Write for Lines {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.1.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                let line = std::mem::take(&mut self.1);
                self.0.send(serde_json::from_slice(&line).unwrap()).unwrap();
                Ok(())
            }
        }
        let (dictations, submitted) = server(true);
        let socket = Socket::with(dictations);
        let (sent, printed) = unbounded();
        let path = socket.path.clone();
        let command = std::thread::spawn(move || {
            let mut out = Lines(sent, Vec::new());
            let command = DictationCommand::Dictate;
            run(
                command,
                OutputFormat::Json,
                &path,
                &mut out,
                &mut Vec::new(),
            )
        });
        let next = || printed.recv_timeout(Duration::from_secs(10)).unwrap();
        let state = |state: &str| json!({"jsonrpc": "2.0", "method": "dictation.state", "params": {"state": state}});

        let dictation = dictation(&submitted);
        let feed = dictation.feed();
        dictation.enter(Phase::Loading);
        assert_eq!(next(), state("loading"));
        dictation.enter(Phase::Recording);
        assert_eq!(next(), state("recording"));
        let mut provisional = sample_segment("on se", 0.0, 1.0);
        provisional.is_final = false;
        feed.hear(&provisional);
        assert_eq!(
            next()["params"],
            json!({"confirmed": "", "provisional": "on se"})
        );
        feed.hear(&sample_segment("on se voit", 0.0, 1.0));
        assert_eq!(
            next()["params"],
            json!({"confirmed": "on se voit", "provisional": ""})
        );
        dictation.enter(Phase::Finalizing);
        assert_eq!(next(), state("finalizing"));
        dictation.deliver("On se voit.".into());
        assert_eq!(next()["result"]["text"], "On se voit.");
        assert_eq!(command.join().unwrap(), 0);
    }

    /// SOU-433 AC5: closed, before or after it left a socket behind.
    #[test]
    fn a_closed_app_is_not_opened() {
        let dir = tempfile::tempdir().unwrap();
        let never_opened = dir.path().join("none");
        let left_behind = dir.path().join("stale");
        drop(UnixListener::bind(&left_behind).unwrap());
        assert!(left_behind.exists());
        for path in [never_opened, left_behind] {
            for command in EVERY_COMMAND {
                for format in EVERY_FORMAT {
                    Ran::on(&path, command, format).assert_failed(format, "not_running", 3);
                }
            }
        }
    }

    /// SOU-433 AC5: v0.23.1 reads twenty bytes, raises its window and hangs up.
    #[test]
    fn an_app_that_hangs_up_without_a_word_is_too_old() {
        let socket = Socket::served_by(|listener, _| {
            for stream in listener.incoming().flatten() {
                let mut request = Vec::new();
                let _ = stream
                    .take(FLUSH_LIVE_MEETING_REQUEST.len() as u64 + 1)
                    .read_to_end(&mut request);
            }
        });
        for command in EVERY_COMMAND {
            for format in EVERY_FORMAT {
                let ran = socket.command(command, format);
                ran.assert_failed(format, "too_old", 4);
            }
        }
    }

    /// SOU-433 AC5.
    #[test]
    fn a_program_without_permission_is_told_where_to_ask_for_it() {
        let (dictations, submitted) = server(false);
        let socket = Socket::with(dictations);
        for command in EVERY_COMMAND {
            for format in EVERY_FORMAT {
                let ran = socket.command(command, format);
                ran.assert_failed(format, "not_allowed", 5);
                assert!(format!("{}{}", ran.out, ran.err).contains("Settings, System"));
            }
        }
        assert!(submitted.is_empty());
        assert!(socket.shown.is_empty());
    }

    #[test]
    fn every_refusal_of_the_app_has_its_exit_status() {
        let (dictations, submitted) = server(true);
        let socket = Socket::with(dictations);
        for (code, name, status) in [
            (ErrorCode::Failed, "failed", 1),
            (ErrorCode::Busy, "busy", 6),
            (ErrorCode::Cancelled, "cancelled", 7),
            (ErrorCode::NothingHeard, "nothing_heard", 8),
            (ErrorCode::Interrupted, "interrupted", 9),
        ] {
            for format in EVERY_FORMAT {
                let submitted = submitted.clone();
                let app = std::thread::spawn(move || dictation(&submitted).refuse(code));
                let ran = socket.command(DictationCommand::Dictate, format);
                ran.assert_failed(format, name, status);
                app.join().unwrap();
            }
        }
        assert!(socket.shown.is_empty());
    }

    #[test]
    fn an_app_that_quits_during_the_dictation_is_not_taken_for_an_old_one() {
        for format in EVERY_FORMAT {
            let socket = Socket::served_by(|listener, _| {
                let (mut stream, _) = listener.accept().unwrap();
                // As the app does. A command still writing would take the
                // closed connection for an old version.
                BufReader::new(&stream)
                    .read_line(&mut String::new())
                    .unwrap();
                stream
                    .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"dictation.state\",\"params\":{\"state\":\"loading\"}}\n")
                    .unwrap();
            });
            let ran = socket.command(DictationCommand::Dictate, format);
            ran.assert_failed(format, "failed", 1);
        }
    }

    #[test]
    fn a_stop_is_silent_unless_there_was_nothing_to_stop() {
        let (dictations, submitted) = server(true);
        let socket = Socket::with(dictations);
        for active in [true, false] {
            for format in EVERY_FORMAT {
                let submitted = submitted.clone();
                let app = std::thread::spawn(move || match submitted.recv().unwrap() {
                    ClientRequest::Stop(_, reply) => reply.send(active),
                    other @ (ClientRequest::Start(..)
                    | ClientRequest::Cancel(..)
                    | ClientRequest::Left(_)) => panic!("not a stop: {other:?}"),
                });
                let ran = socket.command(DictationCommand::Stop, format);
                app.join().unwrap();
                assert_eq!(ran.status, 0);
                match format {
                    OutputFormat::Json => {
                        assert_eq!(ran.lines()[0]["result"], json!({"active": active}));
                    }
                    OutputFormat::Text => {
                        assert_eq!(ran.out, "");
                        assert_eq!(ran.err.is_empty(), active);
                    }
                }
            }
        }
    }

    /// `souffle --dictate --json | head -1`.
    #[test]
    fn a_closed_output_ends_the_command_and_lets_the_app_know() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (dictations, submitted) = server(true);
        let socket = Socket::with(dictations);
        let path = socket.path.clone();
        let command = std::thread::spawn(move || {
            let command = DictationCommand::Dictate;
            run(
                command,
                OutputFormat::Json,
                &path,
                &mut Closed,
                &mut Vec::new(),
            )
        });
        let dictation = dictation(&submitted);
        dictation.enter(Phase::Loading);
        assert_eq!(command.join().unwrap(), 1);
        assert_eq!(
            submitted.recv_timeout(Duration::from_secs(10)).unwrap(),
            ClientRequest::Left(dictation.id())
        );
    }
}
