//! Ask the running app to write an ongoing meeting's last final segments to
//! the database before the sidecar reads it. The app keeps up to a batch of
//! them in memory between incremental flushes. The request goes over the
//! app's local Unix socket; when the app is not running it fails at once and
//! the read serves what is already on disk.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use souffle_schema::{FLUSH_LIVE_MEETING_REQUEST, SOCKET_FILENAME};

/// Longest wait for the app's reply. The flush is one small SQLite append.
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

/// The app's socket, next to the database it writes.
pub fn app_socket_path(db_path: &Path) -> Option<PathBuf> {
    Some(db_path.parent()?.join(SOCKET_FILENAME))
}

/// Ask the app to flush and wait for its reply. Returns how many segments it
/// wrote, or `None` when the app could not be reached or did not answer.
pub fn request_flush(socket: &Path) -> Option<usize> {
    let mut stream = UnixStream::connect(socket).ok()?;
    stream.set_read_timeout(Some(REPLY_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(REPLY_TIMEOUT)).ok()?;
    stream.write_all(FLUSH_LIVE_MEETING_REQUEST).ok()?;
    stream.shutdown(std::net::Shutdown::Write).ok()?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).ok()?;
    reply.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn sends_the_flush_request_and_reads_the_count() {
        let dir = tempfile::tempdir().unwrap();
        let socket = app_socket_path(&dir.path().join("souffle.db")).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        let app = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            stream.read_to_end(&mut request).unwrap();
            stream.write_all(b"7").unwrap();
            request
        });

        assert_eq!(request_flush(&socket), Some(7));
        assert_eq!(app.join().unwrap(), FLUSH_LIVE_MEETING_REQUEST);
    }

    #[test]
    fn an_absent_app_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(request_flush(&dir.path().join(SOCKET_FILENAME)), None);
    }
}
