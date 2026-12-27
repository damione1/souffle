//! ONNX Runtime environment shared by every ort consumer (Silero VAD,
//! Parakeet engine).
//!
//! ort uses the `load-dynamic` feature so ONNX Runtime is dlopen'ed from the
//! bundled dylib instead of statically linked. This keeps its protobuf
//! symbols isolated from sentencepiece's statically-linked copy — two static
//! protobufs in one process corrupt each other's descriptor pools (SIGABRT in
//! TrainerSpec::SharedDtor). Never link onnxruntime statically in this app.

use std::path::PathBuf;
use std::sync::OnceLock;

use ort::environment::Environment;

const ORT_DYLIB_FILENAME: &str = "libonnxruntime.dylib";

/// Why no ONNX Runtime session can be created in this process.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OrtUnavailable {
    #[error("ONNX Runtime library ({}) not found", ORT_DYLIB_FILENAME)]
    LibraryNotFound,
    #[error("ONNX Runtime library could not be loaded: {0}")]
    LibraryRejected(String),
    #[error("ONNX Runtime environment could not be created: {0}")]
    EnvironmentFailed(String),
}

/// Search for a bundled resource file in standard locations
/// (next to the binary in dev, in the .app bundle when packaged).
/// The ONNX Runtime dylib ships in Contents/Frameworks rather than
/// Resources so the bundler code-signs it; notarization rejects unsigned
/// Mach-O files anywhere in the bundle.
pub fn resolve_resource(filename: &str) -> Option<PathBuf> {
    let candidates: Vec<PathBuf> = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.to_path_buf()))
        .map(|bin_dir| {
            vec![
                bin_dir.join("../Frameworks").join(filename),
                bin_dir.join("resources").join(filename),
                bin_dir.join("../Resources/resources").join(filename),
                PathBuf::from("resources").join(filename),
            ]
        })
        .unwrap_or_default();

    candidates.into_iter().find(|path| path.exists())
}

/// The ONNX Runtime environment of this process, created from the bundled
/// dylib (load-dynamic mode) on first use. Every session (VAD filter,
/// Parakeet, Cohere) is built in it: ONNX Runtime allows one environment per process.
/// The first outcome is kept, so a failed load is reported to every caller.
pub fn environment() -> Result<Environment, OrtUnavailable> {
    static ENVIRONMENT: OnceLock<Result<Environment, OrtUnavailable>> = OnceLock::new();
    ENVIRONMENT
        .get_or_init(|| {
            let loaded = load_environment();
            if let Err(error) = &loaded {
                tracing::warn!(%error, "VAD and ONNX engines will be unavailable");
            }
            loaded
        })
        .clone()
}

fn load_environment() -> Result<Environment, OrtUnavailable> {
    let dylib_path = resolve_resource(ORT_DYLIB_FILENAME).ok_or(OrtUnavailable::LibraryNotFound)?;
    tracing::info!(path = %dylib_path.display(), "Loading ONNX Runtime dylib");
    ort::init_from(&dylib_path)
        .map_err(|error| OrtUnavailable::LibraryRejected(error.to_string()))?
        .build()
        .map_err(|error| OrtUnavailable::EnvironmentFailed(error.to_string()))
}

/// Load ONNX Runtime ahead of the first session that needs it.
/// Safe to call multiple times — only the first call does anything.
pub fn ensure_ort_initialized() {
    let _ = environment();
}

/// How long a test waits for [`ensure_ort_initialized`] before failing. A
/// healthy load takes well under a second; the CI hang (SOU-132) never
/// returns, so anything past this is reported as a stalled initialization.
#[cfg(test)]
pub(crate) const TEST_ORT_INIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Test-only entry point: every test that builds an ort session goes through
/// here first, so the bundled dylib is loaded once by `environment` above,
/// under a deadline (SOU-132).
///
/// Panics, naming the step, when the initialization does not return within
/// [`TEST_ORT_INIT_TIMEOUT`], instead of holding the test runner forever.
#[cfg(test)]
pub(crate) fn ensure_ort_initialized_for_test() {
    if let Err(stalled) = run_within(
        "ort_runtime::ensure_ort_initialized (ort::init_from bundled libonnxruntime.dylib)",
        TEST_ORT_INIT_TIMEOUT,
        ensure_ort_initialized,
    ) {
        panic!("{stalled}");
    }
}

/// A step that did not return within its deadline.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct StepTimedOut {
    pub step: &'static str,
    pub timeout: std::time::Duration,
}

#[cfg(test)]
impl std::fmt::Display for StepTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} did not return within {:?} (stalled initialization, see SOU-132)",
            self.step, self.timeout
        )
    }
}

/// Run `f` on a helper thread and wait at most `timeout` for it. On timeout
/// the helper thread is left detached (it cannot be cancelled); the caller
/// gets an error naming `step`.
#[cfg(test)]
pub(crate) fn run_within<T, F>(
    step: &'static str,
    timeout: std::time::Duration,
    f: F,
) -> Result<T, StepTimedOut>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name(format!("bounded: {step}"))
        .spawn(move || {
            // The receiver is gone once the caller timed out; nothing to report.
            let _ = tx.send(f());
        })
        .expect("spawn bounded step thread");
    match rx.recv_timeout(timeout) {
        Ok(value) => Ok(value),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(StepTimedOut { step, timeout }),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            panic!("{step} panicked before returning")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// ort refuses a library older than the API level it was built for, so
    /// this fails when the `api-NN` feature and the bundled dylib drift apart.
    #[test]
    fn bundled_library_is_accepted_by_this_ort_release() {
        if resolve_resource(ORT_DYLIB_FILENAME).is_none() {
            eprintln!("skipping: bundled ONNX Runtime not found");
            return;
        }
        ensure_ort_initialized_for_test();
        assert_eq!(environment().map(drop), Ok(()));
        assert_eq!(environment().map(drop), Ok(()), "later callers share it");
    }

    #[test]
    fn run_within_returns_the_value_of_a_step_that_finishes() {
        let value = run_within("quick step", Duration::from_secs(5), || 42)
            .expect("quick step must finish");
        assert_eq!(value, 42);
    }

    #[test]
    fn run_within_names_the_step_that_stalls() {
        // The step blocks until `release` is dropped, i.e. after the deadline.
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let stalled = run_within("stuck init", Duration::from_millis(50), move || {
            let _ = blocked.recv();
        })
        .expect_err("a step that never returns must time out");
        drop(release);
        assert_eq!(stalled.step, "stuck init");
        assert!(stalled.to_string().contains("stuck init did not return"));
    }
}
