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
use crate::native::bridge::{self, NativeAction};

fn lock_path() -> PathBuf {
    app_data_dir().join("souffle.lock")
}

fn socket_path() -> PathBuf {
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
            for stream in listener.incoming().flatten() {
                if serve_request(stream) == Request::Show {
                    bridge::dispatch(NativeAction::ShowMainWindow);
                }
            }
        })
        .expect("failed to spawn single-instance listener thread");
}

#[derive(Debug, PartialEq, Eq)]
enum Request {
    Show,
    FlushLiveMeeting,
}

/// A second launch writes a show request and hangs up; the MCP sidecar sends a
/// flush request and waits for the reply. Anything else raises the window, as
/// every connection did before the sidecar used this socket.
fn serve_request(mut stream: UnixStream) -> Request {
    let mut request = Vec::new();
    let _ = stream.set_read_timeout(Some(REQUEST_READ_TIMEOUT));
    let _ = (&mut stream)
        .take(FLUSH_LIVE_MEETING_REQUEST.len() as u64 + 1)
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

    #[test]
    fn flush_request_runs_the_handler_and_replies_without_raising_the_window() {
        on_flush_request(|| 3);
        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(FLUSH_LIVE_MEETING_REQUEST).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();

        assert_eq!(serve_request(server), Request::FlushLiveMeeting);
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "3");
    }

    #[test]
    fn any_other_request_raises_the_window() {
        for request in [&b"show"[..], b"", b"flush-live-meeting-and-more"] {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.write_all(request).unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();
            assert_eq!(serve_request(server), Request::Show);
        }
    }
}
