//! Serves the programs that ask for a dictation, each on the thread of its
//! connection, which stays open for the whole dictation.
//!
//! A connection carries one request. Whatever the program does, it holds
//! bounded memory, one of a few places, and no thread of the app.

use std::io::{Error, ErrorKind, Read, Result, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::OnceLock;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use tracing::warn;

use super::place::Place;
use super::protocol::{
    BadRequest, Call, Dictated, Ended, ErrorCode, ErrorObject, Notification, Request, RequestId,
    failure, notification, success,
};
use super::session::Mailed;
use super::{AppName, ClientReply, ClientRequest, Permit};

/// Longest request, and most a program may send after it.
const MAX_REQUEST_BYTES: usize = 4096;
const MAX_CONNECTIONS: usize = 8;
/// How long a program has to send its request.
const REQUEST_BUDGET: Duration = Duration::from_secs(2);
/// How long the interface has to answer a stop or a cancel.
const REPLY_BUDGET: Duration = Duration::from_secs(5);
/// How long a program has to read one message. Past it, it counts as gone.
const WRITE_BUDGET: Duration = Duration::from_secs(5);
/// Written at once, so the budget is checked between two waits.
const WRITE_CHUNK: usize = 4096;

/// The app behind the socket.
pub struct Host {
    permit: Box<dyn Fn() -> Option<Permit> + Send + Sync>,
    submit: Box<dyn Fn(ClientRequest) + Send + Sync>,
}

impl Host {
    /// `permit` is asked for every request, before `submit` hands it to the
    /// interface.
    pub fn new(
        permit: impl Fn() -> Option<Permit> + Send + Sync + 'static,
        submit: impl Fn(ClientRequest) + Send + Sync + 'static,
    ) -> Self {
        Self {
            permit: Box::new(permit),
            submit: Box::new(submit),
        }
    }
}

pub struct DictationServer {
    /// Set once the app has started: the socket listens before that.
    host: OnceLock<Host>,
    /// Programs connected, and requests the interface has not got to yet.
    places_taken: AtomicUsize,
    reply_budget: Duration,
}

impl Default for DictationServer {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether a request may begin with `byte`. JSON allows space before a value.
pub(crate) const fn opens_request(byte: u8) -> bool {
    byte == b'{' || is_space(byte)
}

const fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

impl DictationServer {
    pub const fn new() -> Self {
        Self {
            host: OnceLock::new(),
            places_taken: AtomicUsize::new(0),
            reply_budget: REPLY_BUDGET,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn giving_up_after(reply_budget: Duration) -> Self {
        Self {
            reply_budget,
            ..Self::new()
        }
    }

    pub fn set_host(&self, host: Host) {
        let _ = self.host.set(host);
    }

    /// Returns once the program has its answer or is gone. `first` is the byte
    /// already read from `stream`.
    pub fn serve(&'static self, stream: &UnixStream, first: u8) {
        let Some(place) = Place::take(&self.places_taken, MAX_CONNECTIONS) else {
            return refuse(stream);
        };
        // Every way out has told the program why: it reads a silent close as a
        // version that knows nothing of dictations.
        let _ = self.answer(stream, first, place.clone());
        let _ = stream.shutdown(Shutdown::Both);
        drop(place);
    }

    /// A program's connection to this server, which has sent `sent`.
    #[cfg(feature = "test-support")]
    pub fn connect(&'static self, sent: &[u8]) -> UnixStream {
        let (mut program, app) = UnixStream::pair().expect("a pair of sockets");
        program.write_all(&sent[1..]).expect("room for a request");
        let first = sent[0];
        std::thread::spawn(move || self.serve(&app, first));
        program
    }

    fn answer(&self, stream: &UnixStream, first: u8, place: Place) -> Result<()> {
        let request = read_request(stream, first).and_then(|line| Request::parse(&line));
        let Request { id, call } = match request {
            Ok(request) => request,
            Err(BadRequest { id, error }) => return send(stream, &failure(id, &error)),
        };
        // Before the setting is read, which may take a while.
        let deadline = Instant::now() + self.reply_budget;
        let Some(host) = self.host.get() else {
            let error = ErrorObject::new(ErrorCode::Failed, "Soufflé is still starting.");
            return send(stream, &failure(Some(id), &error));
        };
        let Some(permit) = (host.permit)() else {
            return send(stream, &failure(Some(id), &ErrorCode::NotAllowed.into()));
        };
        let permit = permit.holding(place);
        let end = |request: fn(Permit, ClientReply) -> ClientRequest| {
            let (reply, awaited) = ClientReply::open(deadline);
            (host.submit)(request(permit.clone(), reply));
            awaited.wait(self.reply_budget)
        };
        let ended = match call {
            Call::Start { app } => return host.dictate(stream, id, permit, app),
            Call::Stop => end(ClientRequest::Stop),
            Call::Cancel => end(ClientRequest::Cancel),
        };
        match ended {
            Ok(active) => send(stream, &success(id, Ended { active })),
            Err(code) => send(stream, &failure(Some(id), &code.into())),
        }
    }
}

/// For a program that finds no place.
pub(crate) fn refuse(stream: &UnixStream) {
    let error = ErrorObject::new(
        ErrorCode::Failed,
        "Too many programs are connected to Soufflé.",
    );
    // A few bytes into an empty buffer: this does not wait.
    let _ = send(stream, &failure(None, &error));
}

impl Host {
    /// Relays one dictation to its program until it is answered or gone.
    fn dictate(
        &self,
        stream: &UnixStream,
        id: RequestId,
        permit: Permit,
        app: Option<AppName>,
    ) -> Result<()> {
        let Some((dictation, mailbox)) = permit.open(app) else {
            return send(stream, &failure(Some(id), &ErrorCode::NotAllowed.into()));
        };
        let watched = stream.try_clone().and_then(|connection| {
            let leaver = mailbox.leaver();
            std::thread::Builder::new()
                .name("dictation-client-watch".into())
                .spawn(move || {
                    wait_for_hang_up(&connection);
                    leaver.leave();
                })
        });
        if let Err(error) = watched {
            warn!("Could not watch a program's connection: {error}");
            return send(stream, &failure(Some(id), &ErrorCode::Failed.into()));
        }
        (self.submit)(ClientRequest::Start(permit, dictation));
        let send_words = |line: &str| send_unless(stream, line, || mailbox.lost());
        loop {
            match mailbox.next() {
                Mailed::Notification(message) => {
                    let line = notification(&message);
                    let sent = match message {
                        Notification::State { .. } => send(stream, &line),
                        Notification::Partial { .. } => send_words(&line).map(drop),
                    };
                    if sent.is_err() {
                        mailbox.leaver().leave();
                    }
                }
                Mailed::Answer(Ok(text)) => {
                    let line = success(id.clone(), Dictated { text });
                    return match send_words(&line)? {
                        None => Ok(()),
                        Some(reason) => send(stream, &failure(Some(id), &reason.into())),
                    };
                }
                Mailed::Answer(Err(error)) => return send(stream, &failure(Some(id), &error)),
                Mailed::Left => {
                    (self.submit)(ClientRequest::Left(mailbox.id()));
                    return Ok(());
                }
            }
        }
    }
}

/// macOS refuses to set a timeout on a connection the other side has closed.
/// Reading or writing then returns at once, so the refusal is ignored below.
fn read_request(mut stream: &UnixStream, first: u8) -> std::result::Result<Vec<u8>, BadRequest> {
    let bad = |message: &str| BadRequest {
        id: None,
        error: ErrorObject::new(ErrorCode::Failed, message),
    };
    let deadline = Instant::now() + REQUEST_BUDGET;
    let mut line = vec![first];
    let mut skipped = 0;
    let mut chunk = [0; 512];
    loop {
        let space = line.iter().take_while(|byte| is_space(**byte)).count();
        line.drain(..space);
        skipped += space;
        let end = line.iter().position(|byte| *byte == b'\n');
        if skipped + end.unwrap_or(line.len()) > MAX_REQUEST_BYTES {
            return Err(bad("The request is too long."));
        }
        if let Some(end) = end {
            line.truncate(end);
            return Ok(line);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(bad("The request did not end in time."));
        }
        let _ = stream.set_read_timeout(Some(left));
        match stream.read(&mut chunk) {
            Ok(0) => return Err(bad("The request does not end with a new line.")),
            Ok(read) => line.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return Err(bad("The request did not end in time.")),
        }
    }
}

/// Returns once the program has closed its side, or sends what no program has
/// a reason to send.
fn wait_for_hang_up(mut stream: &UnixStream) {
    let _ = stream.set_read_timeout(None);
    let mut unexpected = 0;
    let mut chunk = [0; 512];
    while unexpected <= MAX_REQUEST_BYTES {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(read) => unexpected += read,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

fn send(stream: &UnixStream, line: &str) -> Result<()> {
    send_unless(stream, line, || None).map(drop)
}

/// Writes `line`, or returns the reason `lost` gives not to begin. A reason
/// that comes later cuts the line short, which is an error. Only the chunk being
/// written by then can still go out.
fn send_unless(
    mut stream: &UnixStream,
    line: &str,
    lost: impl Fn() -> Option<ErrorCode>,
) -> Result<Option<ErrorCode>> {
    let deadline = Instant::now() + WRITE_BUDGET;
    let mut rest = line.as_bytes();
    while !rest.is_empty() {
        if let Some(reason) = lost() {
            if rest.len() == line.len() {
                return Ok(Some(reason));
            }
            return Err(ErrorKind::PermissionDenied.into());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        let _ = stream.set_write_timeout(Some(left));
        match stream.write(&rest[..rest.len().min(WRITE_CHUNK)]) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(written) => rest = &rest[written..],
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(Error::from(error.kind())),
        }
    }
    Ok(None)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::dictation_client::{ClientDictation, DictationClients, Phase, clients};
    use crate::test_helpers::fixtures::{sample_segment, test_db};
    use crossbeam_channel::{Receiver, unbounded};
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    const PATIENCE: Duration = Duration::from_secs(10);

    /// A server whose requests reach the test instead of the interface.
    pub(crate) fn server(allowed: bool) -> (&'static DictationServer, Receiver<ClientRequest>) {
        hosted(DictationServer::new(), allowed)
    }

    fn hosted(
        server: DictationServer,
        allowed: bool,
    ) -> (&'static DictationServer, Receiver<ClientRequest>) {
        let (submit, submitted) = unbounded();
        server.set_host(Host::new(
            move || allowed.then(clients::granted),
            move |request| submit.send(request).unwrap(),
        ));
        (Box::leak(Box::new(server)), submitted)
    }

    pub(crate) fn dictation(submitted: &Receiver<ClientRequest>) -> ClientDictation {
        match submitted.recv_timeout(PATIENCE).unwrap() {
            ClientRequest::Start(_, dictation) => dictation,
            other @ (ClientRequest::Stop(..)
            | ClientRequest::Cancel(..)
            | ClientRequest::Left(_)) => panic!("not a start: {other:?}"),
        }
    }

    fn request(method: &str) -> String {
        let mut line = json!({"jsonrpc": "2.0", "id": 1, "method": method}).to_string();
        line.push('\n');
        line
    }

    fn start_for(app: &Value) -> String {
        let start = json!({
            "jsonrpc": "2.0", "id": 1, "method": "dictation.start", "params": {"app": app},
        });
        format!("{start}\n")
    }

    /// A program connected to `server`, which has sent `sent`.
    fn program(server: &'static DictationServer, sent: &[u8]) -> BufReader<UnixStream> {
        let (mut program, app) = UnixStream::pair().unwrap();
        // Before the server can close its side: macOS refuses it afterwards.
        program.set_read_timeout(Some(PATIENCE)).unwrap();
        program.write_all(&sent[1..]).unwrap();
        let first = sent[0];
        std::thread::spawn(move || server.serve(&app, first));
        BufReader::new(program)
    }

    fn next(program: &mut BufReader<UnixStream>) -> Value {
        let mut line = String::new();
        program.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn assert_closed(program: &mut BufReader<UnixStream>) {
        let mut rest = Vec::new();
        program.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"");
    }

    #[test]
    fn a_program_follows_its_dictation_and_receives_the_text() {
        let (server, submitted) = server(true);
        let mut program = program(server, request("dictation.start").as_bytes());
        let dictation = dictation(&submitted);

        for (phase, name) in [(Phase::Loading, "loading"), (Phase::Recording, "recording")] {
            dictation.enter(phase);
            let state = next(&mut program);
            assert_eq!(state["method"], "dictation.state");
            assert_eq!(state["params"], json!({"state": name}));
        }
        let feed = dictation.feed();
        feed.hear(&sample_segment("on se voit", 0.0, 1.0));
        let partial = next(&mut program);
        assert_eq!(partial["method"], "dictation.partial");
        assert_eq!(
            partial["params"],
            json!({"confirmed": "on se voit", "provisional": ""})
        );
        dictation.deliver("On se voit.".into());
        assert_eq!(
            next(&mut program),
            json!({"jsonrpc": "2.0", "id": 1, "result": {"text": "On se voit."}})
        );
        assert_closed(&mut program);
        assert!(
            submitted.is_empty(),
            "a program that was answered did not leave"
        );
    }

    /// SOU-438 AC5: only the interface opens the microphone.
    #[test]
    fn a_start_with_an_invalid_name_does_not_reach_the_app() {
        let (server, submitted) = server(true);
        for name in [json!(""), json!("a".repeat(101)), json!(7)] {
            let mut program = program(server, start_for(&name).as_bytes());
            let refusal = next(&mut program);
            assert_eq!(refusal["error"]["data"]["code"], "failed", "{name}");
            assert_closed(&mut program);
        }
        assert!(submitted.is_empty());
        let _program = program(server, start_for(&json!("Herdr")).as_bytes());
        let dictation = dictation(&submitted);
        assert_eq!(dictation.app().unwrap().as_str(), "Herdr");
    }

    /// AC7, on the setting itself: nothing reaches the interface, which alone
    /// opens the microphone. SOU-438 AC6: whatever name the program gives.
    #[test]
    fn no_request_reaches_the_app_while_the_setting_is_off() {
        let (db, _dir) = test_db();
        let (submit, submitted) = unbounded();
        let server: &'static DictationServer = Box::leak(Box::new(DictationServer::new()));
        server.set_host(Host::new(
            move || DictationClients::default().permit(&db),
            move |request| submit.send(request).unwrap(),
        ));
        for request in [
            request("dictation.start"),
            start_for(&json!("Soufflé")),
            request("dictation.stop"),
            request("dictation.cancel"),
        ] {
            let mut program = program(server, request.as_bytes());
            let refusal = next(&mut program);
            assert_eq!(refusal["error"]["data"]["code"], "not_allowed", "{request}");
            assert_closed(&mut program);
        }
        assert!(submitted.is_empty());
    }

    #[test]
    fn a_program_that_hangs_up_is_reported_once() {
        let (server, submitted) = server(true);
        let program = program(server, request("dictation.start").as_bytes());
        let dictation = dictation(&submitted);
        dictation.enter(Phase::Loading);
        drop(program);
        assert_eq!(
            submitted.recv_timeout(PATIENCE).unwrap(),
            ClientRequest::Left(dictation.id())
        );
        assert!(dictation.is_over());
        dictation.deliver("mardi".into());
        assert!(submitted.recv_timeout(Duration::from_millis(50)).is_err());
    }

    #[test]
    fn a_program_that_stops_reading_counts_as_gone_and_never_slows_the_engine() {
        let (server, submitted) = server(true);
        let _program = program(server, request("dictation.start").as_bytes());
        let dictation = dictation(&submitted);
        let feed = dictation.feed();
        let word = "anticonstitutionnellement ".repeat(4000);
        let heard = Instant::now();
        for _ in 0..20 {
            feed.hear(&sample_segment(&word, 0.0, 1.0));
        }
        assert!(heard.elapsed() < WRITE_BUDGET, "the engine waited");
        assert_eq!(
            submitted.recv_timeout(WRITE_BUDGET + PATIENCE).unwrap(),
            ClientRequest::Left(dictation.id())
        );
    }

    #[test]
    fn a_stop_and_a_cancel_say_whether_a_dictation_was_in_progress() {
        let (server, submitted) = server(true);
        for active in [true, false] {
            let mut stop = program(server, request("dictation.stop").as_bytes());
            let ClientRequest::Stop(_, reply) = submitted.recv_timeout(PATIENCE).unwrap() else {
                panic!("not a stop");
            };
            reply.answer(|| Ok(active));
            assert_eq!(next(&mut stop)["result"], json!({"active": active}));

            let mut cancel = program(server, request("dictation.cancel").as_bytes());
            let ClientRequest::Cancel(_, reply) = submitted.recv_timeout(PATIENCE).unwrap() else {
                panic!("not a cancel");
            };
            reply.answer(|| Ok(active));
            assert_eq!(next(&mut cancel)["result"], json!({"active": active}));
        }
    }

    #[test]
    fn a_request_the_app_loses_is_a_failure() {
        let (server, submitted) = server(true);
        for method in ["dictation.start", "dictation.stop", "dictation.cancel"] {
            let mut program = program(server, request(method).as_bytes());
            drop(submitted.recv_timeout(PATIENCE).unwrap());
            assert_eq!(
                next(&mut program)["error"]["data"]["code"],
                "failed",
                "{method}"
            );
        }
    }

    #[test]
    fn a_request_made_before_the_app_has_started_is_answered() {
        let server: &'static DictationServer = Box::leak(Box::new(DictationServer::new()));
        let mut program = program(server, request("dictation.start").as_bytes());
        assert_eq!(next(&mut program)["error"]["data"]["code"], "failed");
    }

    #[test]
    fn a_bad_request_is_answered_and_reaches_nobody() {
        let (server, submitted) = server(true);
        // Under what the connection holds, or the test would wait on itself.
        let endless = vec![b'{'; MAX_REQUEST_BYTES + 512];
        let mut long = request("dictation.start").into_bytes();
        long.splice(1..1, vec![b' '; MAX_REQUEST_BYTES]);
        for (sent, says) in [
            (&b"{}\n"[..], "Invalid"),
            (b"{\"jsonrpc\"\n", "not JSON"),
            (&endless[..], "too long"),
            (&long[..], "too long"),
        ] {
            let mut program = program(server, sent);
            let answer = next(&mut program);
            assert_eq!(answer["error"]["data"]["code"], "failed");
            let message = answer["error"]["message"].as_str().unwrap();
            assert!(message.contains(says), "{message}");
        }
        assert!(submitted.is_empty());
    }

    /// All it may hold but its end, which comes in a later read.
    #[test]
    fn a_request_just_too_long_is_refused_however_it_arrives() {
        let (server, submitted) = server(true);
        let mut sent = request("dictation.start").trim_end().as_bytes().to_vec();
        sent.resize(MAX_REQUEST_BYTES, b' ');
        let mut program = program(server, &sent);
        std::thread::sleep(Duration::from_millis(50));
        program.get_mut().write_all(b"  \n").unwrap();
        let answer = next(&mut program);
        let message = answer["error"]["message"].as_str().unwrap();
        assert!(message.contains("too long"), "{message}");
        assert!(submitted.is_empty());
    }

    #[test]
    fn space_before_a_request_counts_in_its_length_however_it_arrives() {
        let (server, submitted) = server(true);
        let sent = request("dictation.start");
        let room = MAX_REQUEST_BYTES - sent.trim_end().len();
        for first_part in [1, room / 2, room] {
            for (space, fits) in [(room, true), (room + 1, false)] {
                let mut program = program(server, &vec![b' '; first_part]);
                std::thread::sleep(Duration::from_millis(50));
                let mut rest = vec![b' '; space - first_part];
                rest.extend_from_slice(sent.as_bytes());
                program.get_mut().write_all(&rest).unwrap();
                if fits {
                    dictation(&submitted).refuse(ErrorCode::Busy);
                }
                let answer = next(&mut program);
                let code = if fits { "busy" } else { "failed" };
                assert_eq!(
                    answer["error"]["data"]["code"], code,
                    "{space} {first_part}"
                );
                assert!(submitted.is_empty());
            }
        }
    }

    /// Reading the setting took all the time the program had.
    #[test]
    fn a_stop_or_a_cancel_the_app_takes_too_late_does_nothing() {
        for method in ["dictation.stop", "dictation.cancel"] {
            let budget = Duration::from_millis(50);
            let server: &'static DictationServer =
                Box::leak(Box::new(DictationServer::giving_up_after(budget)));
            let (acted, has_acted) = unbounded();
            server.set_host(Host::new(
                move || {
                    std::thread::sleep(2 * budget);
                    Some(clients::granted())
                },
                move |request| match request {
                    ClientRequest::Stop(_, reply) | ClientRequest::Cancel(_, reply) => {
                        reply.answer(|| {
                            acted.send(()).unwrap();
                            Ok(true)
                        });
                    }
                    other @ (ClientRequest::Start(..) | ClientRequest::Left(_)) => {
                        panic!("not an end: {other:?}")
                    }
                },
            ));
            let answer = next(&mut program(server, request(method).as_bytes()));
            assert!(has_acted.is_empty(), "{method}");
            assert_eq!(answer["error"]["data"]["code"], "failed", "{method}");
        }
    }

    type Loss = fn(&DictationClients, &ClientDictation);

    /// The ways a program loses its right to the text, each with what it is
    /// told.
    const LOSSES: [(&str, Loss); 3] = [
        ("not_allowed", |clients, _| clients.withdraw()),
        ("interrupted", |clients, _| clients.hush()),
        ("cancelled", |_, dictation| dictation.call_off()),
    ];

    /// A server that lets programs in as the app does, and one of its
    /// dictations.
    fn dictating() -> (
        BufReader<UnixStream>,
        ClientDictation,
        Arc<DictationClients>,
    ) {
        let (db, dir) = test_db();
        db.set_setting("external_dictation_enabled", "true")
            .unwrap();
        let clients = Arc::new(DictationClients::default());
        let registry = Arc::clone(&clients);
        let (submit, submitted) = unbounded();
        let server: &'static DictationServer = Box::leak(Box::new(DictationServer::new()));
        server.set_host(Host::new(
            move || {
                let _dir = &dir;
                registry.permit(&db)
            },
            // The test no longer listens once it has its dictation.
            move |request| {
                let _ = submit.send(request);
            },
        ));
        let program = program(server, request("dictation.start").as_bytes());
        (program, dictation(&submitted), clients)
    }

    #[test]
    fn a_text_on_its_way_out_stops_once_the_program_may_no_longer_have_it() {
        let text = "on se voit mardi ".repeat(1 << 16);
        for (code, lose) in LOSSES {
            for partial in [true, false] {
                let (mut program, dictation, clients) = dictating();
                if partial {
                    dictation.feed().hear(&sample_segment(&text, 0.0, 1.0));
                    assert_eq!(next(&mut program)["method"], "dictation.state");
                } else {
                    dictation.deliver(text.clone());
                }
                // It has begun, and waits for the program to read the rest.
                assert!(!program.fill_buf().unwrap().is_empty());
                lose(&clients, &dictation);
                let mut received = Vec::new();
                program.read_to_end(&mut received).unwrap();
                assert!(
                    received.len() < text.len() / 2 && !received.contains(&b'\n'),
                    "{code}, partial: {partial}, {} bytes",
                    received.len()
                );
            }
        }
    }

    #[test]
    fn a_text_not_sent_yet_gives_way_to_the_reason_the_program_lost_it() {
        for (code, lose) in LOSSES {
            let (mut program, dictation, clients) = dictating();
            lose(&clients, &dictation);
            dictation.deliver("mardi".into());
            assert_eq!(next(&mut program)["error"]["data"]["code"], code);
            assert_closed(&mut program);
        }
    }

    /// Words are missing, whatever else happened.
    #[test]
    fn a_failure_is_told_as_such_to_a_program_the_sleep_interrupted() {
        let (mut program, dictation, clients) = dictating();
        clients.hush();
        dictation.refuse(ErrorCode::Failed);
        assert_eq!(next(&mut program)["error"]["data"]["code"], "failed");
    }

    #[test]
    fn a_request_that_never_ends_frees_its_connection() {
        let (server, submitted) = server(true);
        let mut program = program(server, b"{\"jsonrpc\":");
        assert_eq!(next(&mut program)["error"]["data"]["code"], "failed");
        assert_closed(&mut program);
        assert!(submitted.is_empty());
    }

    #[test]
    fn only_so_many_programs_connect_at_once_and_each_frees_its_place() {
        let (server, submitted) = server(true);
        let programs: Vec<_> = (0..MAX_CONNECTIONS)
            .map(|_| program(server, request("dictation.start").as_bytes()))
            .collect();
        let dictations: Vec<_> = programs.iter().map(|_| dictation(&submitted)).collect();

        let mut refused = program(server, request("dictation.start").as_bytes());
        assert_eq!(next(&mut refused)["error"]["data"]["code"], "failed");
        assert_closed(&mut refused);

        drop(programs);
        drop(dictations);
        assert_every_place_is_freed(server);
    }

    fn assert_every_place_is_freed(server: &DictationServer) {
        let deadline = Instant::now() + PATIENCE;
        while server.places_taken.load(Ordering::Acquire) > 0 {
            assert!(Instant::now() < deadline, "a place is never freed");
            std::thread::yield_now();
        }
    }

    /// While the interface is stuck, programs that ask again and again do not
    /// pile up work for it.
    #[test]
    fn a_request_given_up_keeps_its_place_until_the_app_gets_to_it() {
        let hasty = DictationServer::giving_up_after(Duration::ZERO);
        let (server, submitted) = hosted(hasty, true);
        let failed = |program: &mut BufReader<UnixStream>| {
            assert_eq!(next(program)["error"]["data"]["code"], "failed");
            assert_closed(program);
        };
        for method in ["dictation.stop", "dictation.cancel"]
            .into_iter()
            .cycle()
            .take(3 * MAX_CONNECTIONS)
        {
            failed(&mut program(server, request(method).as_bytes()));
        }
        let queued: Vec<_> = submitted.try_iter().collect();
        assert_eq!(queued.len(), MAX_CONNECTIONS);

        for request in queued {
            match request {
                ClientRequest::Stop(_, reply) | ClientRequest::Cancel(_, reply) => {
                    reply.answer(|| panic!("a request given up still acts"));
                }
                ClientRequest::Start(..) | ClientRequest::Left(_) => panic!("not asked for"),
            }
        }
        assert_every_place_is_freed(server);
    }

    #[test]
    fn space_may_come_before_a_request() {
        let (server, submitted) = server(true);
        for space in [" ", "\t", "\r\n", "\n \n"] {
            let sent = format!("{space}{}", request("dictation.start"));
            let mut program = program(server, sent.as_bytes());
            dictation(&submitted).deliver("mardi".into());
            assert_eq!(next(&mut program)["result"]["text"], "mardi", "{space:?}");
        }
        let mut blank = program(server, b" \n");
        assert_eq!(next(&mut blank)["error"]["data"]["code"], "failed");
    }
}
