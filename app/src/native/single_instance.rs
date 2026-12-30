//! Native replacement for `tauri-plugin-single-instance` (SOU-191).
//!
//! An advisory `flock` on a file under the app data directory decides who is
//! primary; a Unix domain socket next to it lets a second launch wake the
//! first instance's window instead of just exiting silently. No Objective-C
//! needed: `NSDistributedNotificationCenter` would also work but pulls in
//! more uncertain FFI surface for no real benefit over a local socket, since
//! both processes are always the same user on the same machine.

use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use souffle_schema::{FLUSH_LIVE_MEETING_REQUEST, SOCKET_FILENAME};
use tracing::warn;

use crate::constants::app_data_dir;
use crate::dictation_client::place::Place;
use crate::dictation_client::server::{self, DictationServer, Host};
use crate::native::bridge::{self, NativeAction};

fn lock_path() -> PathBuf {
    app_data_dir().join("souffle.lock")
}

pub(crate) fn socket_path() -> PathBuf {
    app_data_dir().join(SOCKET_FILENAME)
}

/// How long a client has to say what it wants. The MCP sidecar waits two
/// seconds for its reply.
const REQUEST_READ_BUDGET: Duration = Duration::from_millis(500);
/// Clients that have not said yet what they want.
const MAX_UNREAD: usize = 32;
/// Flushes running, or waiting for the one that holds the database.
const MAX_FLUSHES: usize = 8;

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
    let listener = match bind(&socket_path()) {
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
            let reception = Box::leak(Box::new(Reception::new(&DICTATION_SERVER, || {
                bridge::dispatch(NativeAction::ShowMainWindow);
            })));
            reception.listen(&listener);
        })
        .expect("failed to spawn single-instance listener thread");
}

/// Only this user's programs reach the socket.
fn bind(path: &Path) -> std::io::Result<UnixListener> {
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// The user a client runs as.
fn user_of(stream: &UnixStream) -> Option<libc::uid_t> {
    let (mut user, mut group) = (0, 0);
    // SAFETY: the descriptor is open for as long as `stream` is borrowed, and
    // both pointers are to live variables.
    let read = unsafe { libc::getpeereid(stream.as_raw_fd(), &raw mut user, &raw mut group) };
    (read == 0).then_some(user)
}

type Work = Box<dyn FnOnce() + Send>;

fn spawn(work: Work) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("single-instance-client".into())
        .spawn(work)
        .map(drop)
}

/// Serves each client on a thread of its own, so that none waits for another.
struct Reception {
    dictations: &'static DictationServer,
    show: Box<dyn Fn() + Send + Sync>,
    flush: FlushHandler,
    unread: AtomicUsize,
    flushing: AtomicUsize,
    /// The only user served.
    user: libc::uid_t,
    spawn: fn(Work) -> std::io::Result<()>,
}

impl Reception {
    fn new(dictations: &'static DictationServer, show: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            dictations,
            show: Box::new(show),
            flush: Box::new(|| FLUSH_HANDLER.get().map_or(0, |flush| flush())),
            unread: AtomicUsize::new(0),
            flushing: AtomicUsize::new(0),
            // SAFETY: it has no precondition and cannot fail.
            user: unsafe { libc::geteuid() },
            spawn,
        }
    }

    fn listen(&'static self, listener: &UnixListener) {
        for stream in listener.incoming().flatten() {
            if user_of(&stream) == Some(self.user) {
                self.receive(stream);
            }
        }
    }

    /// Returns at once, unless clients that have yet to write hold every place:
    /// this one's request is then read here, for as long as any other's.
    fn receive(&'static self, stream: UnixStream) {
        let stream = Arc::new(stream);
        let place = Place::take(&self.unread, MAX_UNREAD);
        let already_read = place.is_none().then(|| Request::read(&stream));
        let client = Arc::clone(&stream);
        let served = (self.spawn)(Box::new(move || {
            let request = already_read.unwrap_or_else(|| Request::read(&client));
            drop(place);
            self.serve(&client, request);
        }));
        if let Err(error) = served {
            warn!("Could not serve a client on a thread of its own: {error}");
            match already_read.unwrap_or_else(|| Request::read(&stream)) {
                Request::Show => (self.show)(),
                Request::FlushLiveMeeting => {}
                Request::Dictation(_) => server::refuse(&stream),
            }
        }
    }

    fn serve(&'static self, mut stream: &UnixStream, request: Request) {
        match request {
            Request::Show => (self.show)(),
            Request::FlushLiveMeeting => {
                // Without an answer, the sidecar reads what is already saved.
                let Some(_place) = Place::take(&self.flushing, MAX_FLUSHES) else {
                    return;
                };
                let written = (self.flush)();
                let _ = stream.write_all(written.to_string().as_bytes());
            }
            Request::Dictation(first) => self.dictations.serve(stream, first),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    Show,
    FlushLiveMeeting,
    /// Its first byte. The rest is still to be read.
    Dictation(u8),
}

impl Request {
    fn read(stream: &UnixStream) -> Self {
        Self::from(&opening(stream)[..])
    }
}

/// A second launch writes a show request and hangs up; the MCP sidecar sends a
/// flush request and waits for the reply; a JSON object is about a dictation.
/// Anything else raises the window, as every connection did before the sidecar
/// used this socket.
impl From<&[u8]> for Request {
    fn from(opening: &[u8]) -> Self {
        match opening {
            [first, ..] if server::opens_request(*first) => Self::Dictation(*first),
            FLUSH_LIVE_MEETING_REQUEST => Self::FlushLiveMeeting,
            _ => Self::Show,
        }
    }
}

/// Enough of what the client writes to tell its request: one byte when that
/// byte begins a JSON object, or else one more than a flush request.
fn opening(mut stream: &UnixStream) -> Vec<u8> {
    let deadline = Instant::now() + REQUEST_READ_BUDGET;
    let mut opening = Vec::new();
    let mut byte = [0];
    while opening.len() <= FLUSH_LIVE_MEETING_REQUEST.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        // macOS refuses this once the client has hung up. What it wrote is
        // then read at once.
        let _ = stream.set_read_timeout(Some(left));
        match stream.read(&mut byte) {
            Ok(1..) => opening.push(byte[0]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Ok(0) | Err(_) => break,
        }
        if opening.first().copied().is_some_and(server::opens_request) {
            break;
        }
    }
    opening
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

    const PATIENCE: Duration = Duration::from_secs(10);
    const START: &[u8] = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"dictation.start\"}\n";

    /// What the app writes to `client` before it hangs up.
    fn told(mut client: UnixStream) -> String {
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        reply
    }

    #[test]
    fn a_flush_request_runs_the_handler_and_replies_without_raising_the_window() {
        let socket = Socket::with(server(true).0);
        socket.assert_flushes();
        assert!(socket.shown.is_empty());
    }

    #[test]
    fn any_other_request_raises_the_window() {
        let socket = Socket::with(server(true).0);
        for request in [
            &b"show"[..],
            b"",
            b"f",
            b"flush-live-meeting-and-more",
            b"flush-live-meetinG",
        ] {
            drop(socket.sending(request));
            socket.assert_shown();
        }
    }

    /// SOU-433 AC6: a dictation keeps its connection open for minutes.
    #[test]
    fn a_long_dictation_leaves_the_flush_and_the_second_launch_as_they_were() {
        let (dictations, submitted) = server(true);
        let socket = Socket::with(dictations);
        let program = socket.sending(START);
        let dictation = dictation(&submitted);

        socket.assert_flushes();
        drop(socket.sending(b"show"));
        socket.assert_shown();

        assert!(!dictation.is_over());
        dictation.deliver("mardi".into());
        assert!(told(program).contains("mardi"));
        assert!(socket.shown.is_empty());
    }

    /// Each of them would hold the others up for as long as it may stay silent.
    #[test]
    fn silent_clients_delay_neither_the_flush_nor_the_second_launch() {
        let socket = Socket::with(server(true).0);
        let connected = Instant::now();
        let silent: Vec<_> = (0..10)
            .map(|client| socket.sending(if client % 2 == 0 { b"" } else { b"flush" }))
            .collect();
        socket.assert_flushes();
        drop(socket.sending(b"show"));
        socket.assert_shown();
        assert!(connected.elapsed() < 4 * REQUEST_READ_BUDGET);
        drop(silent);
    }

    #[test]
    fn a_client_that_writes_slowly_is_not_given_more_time() {
        let socket = Socket::with(server(true).0);
        let mut slow = socket.sending(b"");
        let connected = Instant::now();
        std::thread::spawn(move || {
            for byte in FLUSH_LIVE_MEETING_REQUEST {
                std::thread::sleep(REQUEST_READ_BUDGET / 2);
                if slow.write_all(&[*byte]).is_err() {
                    break;
                }
            }
        });
        socket.assert_shown();
        assert!(connected.elapsed() < 4 * REQUEST_READ_BUDGET);
    }

    #[test]
    fn space_before_a_request_does_not_raise_the_window() {
        let (dictations, submitted) = server(true);
        let socket = Socket::with(dictations);
        for space in [&b" "[..], b"\t", b"\r\n", b"\n"] {
            let program = socket.sending(&[space, START].concat());
            dictation(&submitted).deliver("mardi".into());
            assert!(told(program).contains("mardi"), "{space:?}");
        }
        assert!(told(socket.sending(b"\n")).contains("failed"));
        assert!(socket.shown.is_empty());
    }

    /// The accept thread serves it, and runs no flush: the sidecar then reads
    /// what is already saved.
    #[test]
    fn a_client_no_thread_can_serve_is_not_kept_waiting() {
        let (dictations, submitted) = server(true);
        let (show, shown) = unbounded();
        let reception: &'static Reception = Box::leak(Box::new(Reception {
            spawn: |_| Err(ErrorKind::WouldBlock.into()),
            flush: Box::new(|| panic!("a flush on the accept thread")),
            ..Reception::new(dictations, move || show.send(()).unwrap())
        }));
        for (request, reply, raises) in [
            (FLUSH_LIVE_MEETING_REQUEST, "", false),
            (b"show", "", true),
            (START, "\"failed\"", false),
            (b"", "", true),
        ] {
            let (mut client, app) = UnixStream::pair().unwrap();
            client.write_all(request).unwrap();
            reception.receive(app);
            let told = told(client);
            assert!(told.contains(reply) && told.is_empty() == reply.is_empty());
            assert_eq!(shown.try_recv().is_ok(), raises, "{request:?}");
        }
        assert!(submitted.is_empty());
    }

    /// Flushes that wait for `release`, and a word for each that began.
    fn paused_flush() -> (FlushHandler, Receiver<()>, crossbeam_channel::Sender<()>) {
        let (begin, begun) = unbounded();
        let (release, released) = unbounded::<()>();
        let flush = move || {
            begin.send(()).unwrap();
            let _ = released.recv();
            3
        };
        (Box::new(flush), begun, release)
    }

    /// A database that does not answer holds every flush up.
    #[test]
    fn flushes_wait_in_a_limited_number_and_hold_nobody_up() {
        let (flush, begun, release) = paused_flush();
        let socket =
            Socket::received_by(server(true).0, |reception| Reception { flush, ..reception });
        let waiting: Vec<_> = (0..MAX_FLUSHES)
            .map(|_| {
                let client = socket.sending(FLUSH_LIVE_MEETING_REQUEST);
                begun.recv_timeout(PATIENCE).unwrap();
                client
            })
            .collect();
        assert_eq!(told(socket.sending(FLUSH_LIVE_MEETING_REQUEST)), "");
        assert!(begun.is_empty());
        drop(socket.sending(b"show"));
        socket.assert_shown();

        drop(release);
        for client in waiting {
            assert_eq!(told(client), "3");
        }
        assert_eq!(told(socket.sending(FLUSH_LIVE_MEETING_REQUEST)), "3");
        assert!(socket.shown.is_empty());
    }

    /// As when silent clients hold them all.
    #[test]
    fn with_no_place_left_every_client_is_still_served_for_what_it_asks() {
        let (dictations, submitted) = server(true);
        let (flush, begun, release) = paused_flush();
        let socket = Socket::received_by(dictations, |reception| Reception {
            flush,
            unread: AtomicUsize::new(MAX_UNREAD),
            ..reception
        });
        let flushing = socket.sending(FLUSH_LIVE_MEETING_REQUEST);
        begun.recv_timeout(PATIENCE).unwrap();
        drop(socket.sending(b"show"));
        socket.assert_shown();

        let in_two_parts = |request: &[u8], cut: usize| {
            let mut client = socket.sending(&request[..cut]);
            std::thread::sleep(REQUEST_READ_BUDGET / 5);
            client.write_all(&request[cut..]).unwrap();
            client
        };
        let split_flush = in_two_parts(FLUSH_LIVE_MEETING_REQUEST, 6);
        let late_program = in_two_parts(START, 0);
        dictation(&submitted).deliver("mardi".into());
        assert!(told(late_program).contains("mardi"));
        drop(release);
        assert_eq!(told(flushing), "3");
        assert_eq!(told(split_flush), "3");
        assert!(socket.shown.is_empty());

        drop(in_two_parts(b"show", 2));
        socket.assert_shown();
    }

    #[test]
    fn a_program_of_another_user_is_not_served() {
        let (dictations, submitted) = server(true);
        let socket = Socket::received_by(dictations, |reception| Reception {
            user: reception.user + 1,
            ..reception
        });
        for request in [FLUSH_LIVE_MEETING_REQUEST, b"show", START] {
            assert_eq!(told(socket.sending(request)), "");
        }
        assert!(submitted.is_empty());
        assert!(socket.shown.is_empty());
    }

    #[test]
    fn only_the_user_may_connect_to_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        // As left behind by an app that is gone.
        drop(UnixListener::bind(&path).unwrap());
        let _listener = bind(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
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
            let listener = bind(&path).unwrap();
            let (show, shown) = unbounded();
            std::thread::spawn(move || serve(listener, show));
            Self {
                path,
                shown,
                _dir: dir,
            }
        }

        fn with(dictations: &'static DictationServer) -> Self {
            Self::received_by(dictations, |reception| reception)
        }

        fn received_by(
            dictations: &'static DictationServer,
            change: impl FnOnce(Reception) -> Reception + Send + 'static,
        ) -> Self {
            Self::served_by(move |listener, show| {
                let reception = Reception::new(dictations, move || show.send(()).unwrap());
                let reception: &'static Reception = Box::leak(Box::new(change(reception)));
                reception.listen(&listener);
            })
        }

        /// A client that has sent `request` and stays connected.
        fn sending(&self, request: &[u8]) -> UnixStream {
            let mut client = UnixStream::connect(&self.path).unwrap();
            // Before the app can close its side: macOS refuses it afterwards.
            client.set_read_timeout(Some(PATIENCE)).unwrap();
            // The app may have nothing to do with it.
            let _ = client.write_all(request);
            client
        }

        fn assert_flushes(&self) {
            on_flush_request(|| 3);
            let client = self.sending(FLUSH_LIVE_MEETING_REQUEST);
            client.shutdown(std::net::Shutdown::Write).unwrap();
            assert_eq!(told(client), "3");
        }

        fn assert_shown(&self) {
            self.shown
                .recv_timeout(PATIENCE)
                .expect("the window is raised");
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

    const EVERY_COMMAND: [DictationCommand<'static>; 3] = [
        DictationCommand::Dictate(None),
        DictationCommand::Stop,
        DictationCommand::Cancel,
    ];
    const EVERY_FORMAT: [OutputFormat; 2] = [OutputFormat::Text, OutputFormat::Json];

    /// SOU-433 AC1.
    #[test]
    fn the_command_names_its_app_and_prints_the_final_text_alone() {
        let (dictations, submitted) = server(true);
        let socket = Socket::with(dictations);
        std::thread::spawn(move || {
            let dictation = dictation(&submitted);
            assert_eq!(dictation.app().unwrap().as_str(), "Herdr");
            dictation.enter(Phase::Loading);
            dictation
                .feed()
                .hear(&sample_segment("on se voit", 0.0, 1.0));
            dictation.deliver("On se voit mardi.".into());
        });
        let app = "Herdr".parse().unwrap();
        let ran = socket.command(DictationCommand::Dictate(Some(&app)), OutputFormat::Text);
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
            let command = DictationCommand::Dictate(None);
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
                let ran = socket.command(DictationCommand::Dictate(None), format);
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
            let ran = socket.command(DictationCommand::Dictate(None), format);
            ran.assert_failed(format, "failed", 1);
        }
    }

    /// Answers every command with `line`, as another program could.
    fn assert_unreadable(line: &[u8], commands: &[DictationCommand]) {
        let line = line.to_vec();
        let socket = Socket::served_by(move |listener, _| {
            for mut stream in listener.incoming().flatten() {
                BufReader::new(&stream)
                    .read_line(&mut String::new())
                    .unwrap();
                // The command hangs up on an endless line.
                let _ = stream.write_all(&line);
            }
        });
        for command in commands {
            for format in EVERY_FORMAT {
                socket
                    .command(*command, format)
                    .assert_failed(format, "failed", 1);
            }
        }
    }

    #[test]
    fn an_answer_that_is_not_one_is_a_failure() {
        let text = json!({"text": "mardi"});
        let ended = json!({"active": true});
        let error = json!({"code": -32006, "message": "", "data": {"code": "busy"}});
        for answer in [
            json!({}),
            json!([]),
            json!({"result": {}}),
            json!({"jsonrpc": "2.0"}),
            json!({"jsonrpc": "2.0", "id": 1, "result": {}}),
            json!({"jsonrpc": "2.0", "id": 1, "result": null}),
            json!({"jsonrpc": "2.0", "id": 1, "result": "mardi"}),
            json!({"jsonrpc": "2.0", "id": 1, "error": {}}),
            json!({"jsonrpc": "2.0", "id": 1, "error": {"code": 1, "message": ""}}),
            json!({"jsonrpc": "2.0", "id": 2, "error": error}),
            json!({"jsonrpc": "2.0", "error": error}),
            json!({"id": 1, "error": error}),
        ] {
            assert_unreadable(format!("{answer}\n").as_bytes(), &EVERY_COMMAND);
        }
        for (result, commands) in [(&text, &EVERY_COMMAND[..1]), (&ended, &EVERY_COMMAND[1..])] {
            for answer in [
                json!({"id": 1, "result": result}),
                json!({"jsonrpc": "1.0", "id": 1, "result": result}),
                json!({"jsonrpc": "2.0", "result": result}),
                json!({"jsonrpc": "2.0", "id": null, "result": result}),
                json!({"jsonrpc": "2.0", "id": "1", "result": result}),
                json!({"jsonrpc": "2.0", "id": 1, "result": result, "error": error}),
                json!({"jsonrpc": "2.0", "id": 1, "result": result, "method": "dictation.state"}),
            ] {
                assert_unreadable(format!("{answer}\n").as_bytes(), commands);
            }
        }
        let answers =
            |result| format!("{}\n", json!({"jsonrpc": "2.0", "id": 1, "result": result}));
        assert_unreadable(answers(&text).as_bytes(), &EVERY_COMMAND[1..]);
        assert_unreadable(answers(&ended).as_bytes(), &EVERY_COMMAND[..1]);
    }

    #[test]
    fn an_answer_without_its_named_field_or_its_version_is_a_failure() {
        for (result, fields, commands) in [
            (
                json!({"text": "mardi"}),
                json!(["mardi"]),
                &EVERY_COMMAND[..1],
            ),
            (json!({"active": true}), json!([true]), &EVERY_COMMAND[1..]),
        ] {
            for answer in [
                json!({"jsonrpc": "2.0", "id": 1, "result": fields}),
                json!({"jsonrpc": {"2.0": null}, "id": 1, "result": result}),
            ] {
                assert_unreadable(format!("{answer}\n").as_bytes(), commands);
            }
        }
    }

    /// The other side then says nothing more, and stays there.
    #[test]
    fn a_message_that_is_no_news_of_the_dictation_does_not_keep_the_command_waiting() {
        let news = json!({
            "jsonrpc": "2.0", "method": "dictation.state", "params": {"state": "loading"},
        });
        let with = |field: &str, value: Value| {
            let mut message = news.clone();
            message[field] = value;
            message
        };
        let partial = |params: Value| json!({"jsonrpc": "2.0", "method": "dictation.partial", "params": params});
        for (message, command) in [
            (
                with("method", json!("meeting.state")),
                DictationCommand::Dictate(None),
            ),
            (
                with("params", json!({"state": "paused"})),
                DictationCommand::Dictate(None),
            ),
            (
                with("params", json!(["loading"])),
                DictationCommand::Dictate(None),
            ),
            (with("params", Value::Null), DictationCommand::Dictate(None)),
            (
                with("jsonrpc", json!({"2.0": null})),
                DictationCommand::Dictate(None),
            ),
            (partial(json!(7)), DictationCommand::Dictate(None)),
            (
                partial(json!(["on", "se"])),
                DictationCommand::Dictate(None),
            ),
            (
                partial(json!({"confirmed": "on"})),
                DictationCommand::Dictate(None),
            ),
            (news.clone(), DictationCommand::Stop),
            (news.clone(), DictationCommand::Cancel),
        ] {
            let sent = format!("{message}\n");
            let socket = Socket::served_by(move |listener, _| {
                let (mut stream, _) = listener.accept().unwrap();
                stream.write_all(sent.as_bytes()).unwrap();
                let _ = stream.read_to_end(&mut Vec::new());
            });
            let (end, ended) = unbounded();
            let path = socket.path.clone();
            std::thread::spawn(move || end.send(Ran::on(&path, command, OutputFormat::Json)));
            let ran = ended.recv_timeout(PATIENCE);
            let ran = ran.unwrap_or_else(|_| panic!("still waiting after {message}"));
            ran.assert_failed(OutputFormat::Json, "failed", 1);
        }
    }

    #[test]
    fn a_line_that_is_not_text_or_never_ends_is_a_failure() {
        assert_unreadable(b"mardi\n", &EVERY_COMMAND);
        assert_unreadable(b"{\"jsonrpc\":\"2.0\",\"id\"", &EVERY_COMMAND);
        let result = |text: &[u8]| {
            let (before, after) = (
                &b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"text\":\""[..],
                b"\"}}\n",
            );
            [before, text, after].concat()
        };
        assert_unreadable(&result(b"\xff"), &EVERY_COMMAND[..1]);
        assert_unreadable(&result(&vec![b'a'; 16 << 20]), &EVERY_COMMAND[..1]);
    }

    #[test]
    fn a_stop_is_silent_unless_there_was_nothing_to_stop() {
        let (dictations, submitted) = server(true);
        let socket = Socket::with(dictations);
        for active in [true, false] {
            for format in EVERY_FORMAT {
                let submitted = submitted.clone();
                let app = std::thread::spawn(move || match submitted.recv().unwrap() {
                    ClientRequest::Stop(_, reply) => reply.answer(|| Ok(active)),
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

    /// `souffle dictate start --json | head -1`.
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
            let command = DictationCommand::Dictate(None);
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
