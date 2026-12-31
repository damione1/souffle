//! Engine actor: a single thread that owns the transcription engine outright.
//!
//! Engine creation, model load/unload, session inference, swap, and drop all
//! happen on this one thread, driven by `EngineCommand`s. This keeps every
//! Metal/ObjC and native-library teardown on the same thread and removes the
//! shared `Arc<Mutex<Box<dyn TranscriptionEngine>>>` that previously smeared
//! the engine lifecycle across command and inference threads.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use tracing::{debug, error, info, warn};

use crate::app_events::MeetingIdleReason;
use crate::audio::{AudioChunk, AudioMessage};
use crate::engine::{
    AudioInputRequirements, SilenceHandling, Speaker, TranscriptionEngine, TranscriptionProfile,
    TranscriptionSegment,
};
use crate::filter::{
    AudioFilterChain, DictionaryEntry, PipelineConfig, SharedVadEngine, TextFilterChain,
    build_audio_filters, build_text_filters, load_vad_engine, session_terms::SessionCorrection,
};
use crate::i18n::UiLocale;
use crate::platform::with_autorelease_pool;
use crate::state::AppState;

use super::health::{SessionHealth, StallAction, StallRecovery};
use super::idle::{
    MeetingIdleConfig, MeetingIdleMonitor, clear_live_meeting_idle, publish_live_meeting_idle,
    publish_meeting_speech,
};
use super::{SegmentCallback, StepEndCallback};

mod file;
pub use file::{FileEvent, FileFailure, FileJob};

/// Creates engines ON the actor thread. Production uses `crate::engine::create_engine`;
/// tests inject factories that produce mock engines.
pub type EngineFactory =
    Box<dyn Fn(&TranscriptionProfile) -> Result<Box<dyn TranscriptionEngine>, String> + Send>;

/// Audio/gain requirements of the loaded engine, returned to the command layer
/// so it can configure audio capture.
#[derive(Debug, Clone)]
pub struct EngineInfo {
    pub audio: AudioInputRequirements,
    pub mic_gain: f32,
    pub supports_diarization: bool,
}

/// Per-session statistics returned when a session stops.
#[derive(Debug, Clone, Default)]
pub struct SessionSummary {
    pub frames_processed: u64,
    pub skipped_chunks: u64,
    /// Chunks the capture callback dropped because the channel was full.
    pub dropped_chunks: u64,
    /// Frames the engine failed on while it listened, and whose words are
    /// missing.
    pub failed_frames: u64,
    /// The engine failed on some of the audio left at the stop, and its words
    /// are missing.
    pub last_pass_failed: bool,
    /// The capture never said that it was over: the end of its audio may be
    /// missing.
    pub end_marker_missing: bool,
}

impl SessionSummary {
    /// Whether the engine got through all that the microphone heard.
    pub fn is_complete(&self) -> bool {
        self.dropped_chunks == 0
            && self.failed_frames == 0
            && !self.last_pass_failed
            && !self.end_marker_missing
    }
}

/// Snapshot of settings the actor needs to build filter chains for a session.
pub struct SessionConfig {
    pub pipeline_config: PipelineConfig,
    pub dictionary_entries: Vec<DictionaryEntry>,
    /// Ephemeral correction terms for this session only (participant names,
    /// meeting jargon); never persisted to the user's dictionary.
    pub session_terms: Vec<String>,
    /// Explicit misspelling-to-term pairs from live transcript edits.
    pub session_corrections: Vec<SessionCorrection>,
    /// Diarized meeting: run a second engine so the mic (Me) and system audio
    /// (Them) legs are transcribed separately and segments are speaker-tagged.
    pub diarize: bool,
    /// Dictation session: engines may trade decode time for a cleaner end of
    /// sentence. Meetings keep the engine's default decoding.
    pub dictation: bool,
    /// Meeting-only auto-stop detection (silence + max duration). `None` for
    /// dictation sessions, where "meeting is over" doesn't apply.
    pub idle_config: Option<MeetingIdleConfig>,
    /// Called after the segments of one engine step have all reached the
    /// segment callback, so a consumer can treat them as one batch.
    pub on_step_end: Option<StepEndCallback>,
}

pub enum EngineCommand {
    /// Give the actor the shared `AppState` so it can fail the state machine
    /// on mid-session fatalities (`abort_active_session`). Sent once in setup.
    AttachApp(Arc<AppState>),
    LoadModel {
        profile: TranscriptionProfile,
        model_dir: crate::engine::ModelLocation,
        reply: Sender<Result<EngineInfo, String>>,
    },
    UnloadModel {
        reply: Sender<Result<(), String>>,
    },
    StartSession {
        session_id: u64,
        config: SessionConfig,
        on_segment: SegmentCallback,
        reply: Sender<Result<EngineInfo, String>>,
        handoff: Arc<AtomicU8>,
    },
    StopSession {
        reply: Sender<Result<SessionSummary, String>>,
    },
    DebugTranscribe {
        samples: Vec<f32>,
        reply: Sender<Result<Vec<TranscriptionSegment>, String>>,
    },
    TranscribeFile {
        job: Box<FileJob>,
        events: Sender<FileEvent>,
    },
    /// Reconfigure the idle-unload timeout. `None` disables it. Fire-and-forget.
    SetUnloadTimeout(Option<Duration>),
    /// Register a live transcript correction for the active session's filter
    /// chain. Replies once the dictionary filter has been rebuilt.
    AddSessionCorrection {
        correction: SessionCorrection,
        reply: Sender<Result<(), String>>,
    },
    Shutdown,
}

/// Handle owned by `AppState`. All methods are synchronous command/reply
/// round-trips with the actor thread.
pub struct EngineActorHandle {
    cmd_tx: Sender<EngineCommand>,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Audio/gain requirements of the engine currently loaded on the actor,
    /// kept by the actor itself (set on load, cleared on unload). SOU-260:
    /// capture starts before the engine reset that `start_session` replies
    /// after, so the capture rate has to be known without asking the busy
    /// actor. The requirements are a property of the loaded engine, not of
    /// the session mode, so they cannot change between load and start.
    engine_info: Arc<Mutex<Option<EngineInfo>>>,
    /// See [`EngineActorHandle::remembered_engine_info`].
    remembered_info: Arc<Mutex<Option<(TranscriptionProfile, EngineInfo)>>>,
    /// See [`EngineActorHandle::delete_engine_input_capture_after_sessions`].
    engine_input_capture: Arc<OnceLock<PathBuf>>,
    /// Set at shutdown: a file being transcribed ends without waiting for its
    /// caller to cancel it.
    stopping: Arc<AtomicBool>,
}

/// A `StartSession` that has been handed to the actor but not answered yet.
/// SOU-260: the command layer starts capture between sending the command
/// and waiting for its reply, so the reset runs while audio is buffered.
pub struct PendingSessionStart {
    reply: Receiver<Result<EngineInfo, String>>,
    handoff: Arc<AtomicU8>,
}

const START_WAITING: u8 = 0;
const START_CLAIMED: u8 = 1;
const START_ABANDONED: u8 = 2;

impl PendingSessionStart {
    /// Wait until the engine is reset and the session loop is about to read
    /// audio, or `timeout` runs out.
    pub fn wait(self, timeout: Duration) -> Result<EngineInfo, String> {
        match self.reply.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => {
                match self.handoff.compare_exchange(
                    START_WAITING,
                    START_ABANDONED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => Err("Engine actor reply timeout".to_string()),
                    // The actor won the ownership race immediately before the
                    // timeout. Its buffered send cannot block, so receive the
                    // committed result instead of reporting a false timeout.
                    Err(START_CLAIMED) => self
                        .reply
                        .recv()
                        .map_err(|_| "Engine actor disconnected".to_string())?,
                    Err(START_ABANDONED) => Err("Engine actor reply timeout".to_string()),
                    Err(state) => unreachable!("invalid session-start handoff state {state}"),
                }
            }
            Err(RecvTimeoutError::Disconnected) => Err("Engine actor disconnected".to_string()),
        }
    }
}

impl Drop for PendingSessionStart {
    fn drop(&mut self) {
        let _ = self.handoff.compare_exchange(
            START_WAITING,
            START_ABANDONED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

impl EngineActorHandle {
    /// Spawn the actor thread. It owns the audio receiver and (eventually) the engine.
    /// `dropped_counter` is shared with the audio capture callback for health reporting.
    /// `audio_gone_reason` is shared with the audio capture thread: when the
    /// audio channel disconnects, the actor logs the panic left there.
    pub fn spawn(
        audio_rx: impl Into<crate::audio::capture::AudioReceiver>,
        dropped_counter: Arc<AtomicU64>,
        audio_gone_reason: Arc<Mutex<Option<String>>>,
        factory: EngineFactory,
    ) -> Result<Self, String> {
        let audio_rx = audio_rx.into();
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<EngineCommand>();
        let engine_info = Arc::new(Mutex::new(None));
        let actor_engine_info = Arc::clone(&engine_info);
        let remembered_info = Arc::new(Mutex::new(None));
        let actor_remembered_info = Arc::clone(&remembered_info);
        let engine_input_capture = Arc::new(OnceLock::new());
        let actor_engine_input_capture = Arc::clone(&engine_input_capture);
        let stopping = Arc::new(AtomicBool::new(false));
        let actor_stopping = Arc::clone(&stopping);

        let handle = std::thread::Builder::new()
            .name("engine-actor".into())
            .spawn(move || {
                crate::thread_qos::set_current_thread_qos(
                    crate::thread_qos::ThreadQos::UserInitiated,
                );
                EngineActor {
                    cmd_rx,
                    audio_rx,
                    factory,
                    engine: None,
                    app: None,
                    dropped_counter,
                    audio_gone_reason,
                    unload_timeout: None,
                    idle_since: None,
                    state_fresh_for: None,
                    engine_info: actor_engine_info,
                    remembered_info: actor_remembered_info,
                    vad_engine: None,
                    engine_input_capture: actor_engine_input_capture,
                    stopping: actor_stopping,
                }
                .run();
            })
            .map_err(|e| format!("Failed to spawn engine actor thread: {e}"))?;

        Ok(Self {
            cmd_tx,
            handle: Mutex::new(Some(handle)),
            engine_info,
            remembered_info,
            engine_input_capture,
            stopping,
        })
    }

    /// Have the actor delete the engine input capture at `path` each time a
    /// session ends, however it ends. Only the app sets it: an actor without
    /// a path (CLI, tests) never touches the file. The first call wins.
    pub fn delete_engine_input_capture_after_sessions(&self, path: PathBuf) {
        let _ = self.engine_input_capture.set(path);
    }

    /// Requirements of the loaded engine, `None` when no model is loaded.
    /// Answered without a round-trip, so it works while the actor is busy
    /// resetting the engine for a session (SOU-260).
    pub fn loaded_engine_info(&self) -> Option<EngineInfo> {
        self.engine_info.lock().ok().and_then(|info| info.clone())
    }

    /// Requirements `profile` had the last time it was loaded in this
    /// process, kept after it is unloaded. SOU-326: a dictation that finds
    /// its model unloaded starts capture at this rate while the model loads
    /// again. `None` when another profile, or none, was loaded last: the
    /// caller then falls back on `crate::engine::declared_capture`.
    pub fn remembered_engine_info(&self, profile: &TranscriptionProfile) -> Option<EngineInfo> {
        let remembered = self.remembered_info.lock().ok()?;
        remembered
            .as_ref()
            .filter(|(loaded, _)| loaded == profile)
            .map(|(_, info)| info.clone())
    }

    fn request<T>(
        &self,
        make: impl FnOnce(Sender<Result<T, String>>) -> EngineCommand,
        timeout: Option<Duration>,
    ) -> Result<T, String> {
        let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
        self.cmd_tx
            .send(make(reply_tx))
            .map_err(|_| "Engine actor disconnected".to_string())?;
        match timeout {
            Some(t) => reply_rx
                .recv_timeout(t)
                .map_err(|_| "Engine actor reply timeout".to_string())?,
            None => reply_rx
                .recv()
                .map_err(|_| "Engine actor disconnected".to_string())?,
        }
    }

    /// Fire-and-forget: hand the actor the shared `AppState`.
    pub fn attach_app(&self, app: Arc<AppState>) {
        let _ = self.cmd_tx.send(EngineCommand::AttachApp(app));
    }

    /// Load (or swap to) a model. Blocks for the duration of the load —
    /// model loads legitimately take tens of seconds.
    pub fn load_model(
        &self,
        profile: TranscriptionProfile,
        model_dir: impl Into<crate::engine::ModelLocation>,
    ) -> Result<EngineInfo, String> {
        self.request(
            |reply| EngineCommand::LoadModel {
                profile,
                model_dir: model_dir.into(),
                reply,
            },
            Some(Duration::from_secs(300)), // 5 minute timeout for model loading
        )
    }

    pub fn unload_model(&self) -> Result<(), String> {
        self.request(
            |reply| EngineCommand::UnloadModel { reply },
            Some(Duration::from_secs(60)), // 1 minute timeout for unloading
        )
    }

    /// Reconfigure the idle-unload timeout; `0` disables it. Fire-and-forget:
    /// the actor picks it up on its next loop iteration.
    pub fn set_unload_timeout(&self, minutes: u32) {
        let duration = (minutes > 0).then(|| Duration::from_secs(u64::from(minutes) * 60));
        let _ = self.cmd_tx.send(EngineCommand::SetUnloadTimeout(duration));
    }

    /// Test-only: set the idle-unload timeout directly as a `Duration`, so
    /// tests don't have to wait out real minutes.
    #[cfg(test)]
    pub fn set_unload_timeout_for_test(&self, duration: Duration) {
        let _ = self
            .cmd_tx
            .send(EngineCommand::SetUnloadTimeout(Some(duration)));
    }

    /// Start a transcription session and wait for the engine to be ready.
    /// Replies once the engine state is reset and filter chains are built.
    pub fn start_session(
        &self,
        session_id: u64,
        config: SessionConfig,
        on_segment: SegmentCallback,
    ) -> Result<EngineInfo, String> {
        self.begin_session(session_id, config, on_segment)?
            .wait(Duration::from_secs(60)) // 1 minute timeout for setup
    }

    /// Hand a session to the actor without waiting for it (SOU-260).
    ///
    /// Audio for `session_id` may be captured as soon as this returns: the
    /// actor keeps every chunk of this session that reaches it before or
    /// during the engine reset, in order, and feeds that backlog to the
    /// engine as fast as it runs before it gets to live audio. The command
    /// must be sent before capture starts so the actor never mistakes the
    /// first chunks for a previous session's leftovers.
    pub fn begin_session(
        &self,
        session_id: u64,
        config: SessionConfig,
        on_segment: SegmentCallback,
    ) -> Result<PendingSessionStart, String> {
        let (reply, reply_rx) = crossbeam_channel::bounded(1);
        let handoff = Arc::new(AtomicU8::new(START_WAITING));
        self.cmd_tx
            .send(EngineCommand::StartSession {
                session_id,
                config,
                on_segment,
                reply,
                handoff: Arc::clone(&handoff),
            })
            .map_err(|_| "Engine actor disconnected".to_string())?;
        Ok(PendingSessionStart {
            reply: reply_rx,
            handoff,
        })
    }

    /// Stop the active session: the actor drains buffered audio, flushes the
    /// engine, and replies with session stats. The timeout is a last-resort
    /// safety net — callers must complete their state transition even on Err.
    pub fn stop_session(&self, timeout: Duration) -> Result<SessionSummary, String> {
        self.request(|reply| EngineCommand::StopSession { reply }, Some(timeout))
    }

    /// Transcribe one audio file, loading its model first if it has to. The
    /// events stop without `Ended` when the actor is gone.
    pub fn transcribe_file(&self, job: FileJob) -> Receiver<FileEvent> {
        let (events, received) = crossbeam_channel::unbounded();
        let _ = self.cmd_tx.send(EngineCommand::TranscribeFile {
            job: Box::new(job),
            events,
        });
        received
    }

    /// Feed raw samples through reset + transcribe, for diagnostics.
    pub fn debug_transcribe(&self, samples: Vec<f32>) -> Result<Vec<TranscriptionSegment>, String> {
        self.request(
            |reply| EngineCommand::DebugTranscribe { samples, reply },
            Some(Duration::from_secs(60)), // 1 minute timeout for debug transcribe
        )
    }

    /// Register a live transcript correction so later STT output of the same
    /// misspelling is rewritten for the rest of this recording session.
    pub fn add_session_correction(&self, correction: SessionCorrection) -> Result<(), String> {
        self.request(
            |reply| EngineCommand::AddSessionCorrection { correction, reply },
            Some(Duration::from_secs(5)), // 5 second timeout for light dict operations
        )
    }

    /// Shut down the actor thread: unloads and drops the engine on the actor
    /// thread, then joins. Idempotent.
    pub fn shutdown(&self) -> Result<(), String> {
        // A concurrent caller must wait for destruction too, not merely see
        // that another caller took the handle. This mutex is only the thread
        // handle; the actor never acquires it while processing shutdown.
        let mut guard = self
            .handle
            .lock()
            .map_err(|e| format!("Lock poisoned: {e}"))?;
        if let Some(handle) = guard.take() {
            self.stopping.store(true, Ordering::Release);
            let _ = self.cmd_tx.send(EngineCommand::Shutdown);
            handle
                .join()
                .map_err(|_| "Engine actor thread panicked during shutdown".to_string())?;
            info!("Transcription engine released; actor shutdown completed");
        }
        Ok(())
    }
}

impl Drop for EngineActorHandle {
    fn drop(&mut self) {
        if let Err(e) = self.shutdown() {
            warn!("Engine actor drop failed: {e}");
        }
    }
}

/// The actor itself — only ever touched by its own thread.
struct EngineActor {
    cmd_rx: Receiver<EngineCommand>,
    audio_rx: crate::audio::capture::AudioReceiver,
    factory: EngineFactory,
    engine: Option<Box<dyn TranscriptionEngine>>,
    app: Option<Arc<AppState>>,
    dropped_counter: Arc<AtomicU64>,
    /// The panic that ended the audio capture thread. Read (and cleared) when
    /// the audio channel disconnects, for the log only: the user is told to
    /// restart the app, the only way to get the thread back.
    audio_gone_reason: Arc<Mutex<Option<String>>>,
    /// Idle-unload timeout; `None` means "never unload". Reconfigured via
    /// `EngineCommand::SetUnloadTimeout`.
    unload_timeout: Option<Duration>,
    /// When the engine last became idle (loaded, no session active). `None`
    /// while a session is running or no engine is loaded.
    idle_since: Option<Instant>,
    /// Diarize mode the engine's streaming state is currently reset/fresh
    /// for (`Some(false)` = single-stream, `Some(true)` = diarized), or
    /// `None` if the state is stale and needs a reset before the next
    /// session. Set by the idle pre-warm after a session ends and by the
    /// initial load; cleared as soon as a session starts consuming it.
    state_fresh_for: Option<bool>,
    /// Shared with [`EngineActorHandle::loaded_engine_info`].
    engine_info: Arc<Mutex<Option<EngineInfo>>>,
    /// Shared with [`EngineActorHandle::remembered_engine_info`].
    remembered_info: Arc<Mutex<Option<(TranscriptionProfile, EngineInfo)>>>,
    /// Silero VAD session kept across dictations, keyed by the model path
    /// and source sample rate it was built for (SOU-286). Rebuilding it cost
    /// 190-290 ms per dictation; it is released with the model so an
    /// auto-unload still returns its memory.
    vad_engine: Option<(PathBuf, u32, SharedVadEngine)>,
    /// Shared with [`EngineActorHandle::delete_engine_input_capture_after_sessions`].
    engine_input_capture: Arc<OnceLock<PathBuf>>,
    /// Set by [`EngineActorHandle::shutdown`]: a file does not hold it back.
    stopping: Arc<AtomicBool>,
}

/// Mutable filter state for an active session; rebuilt when live corrections arrive.
struct LiveFilterState {
    pipeline_config: PipelineConfig,
    dictionary_entries: Vec<DictionaryEntry>,
    session_terms: Vec<String>,
    session_corrections: Vec<SessionCorrection>,
}

impl LiveFilterState {
    fn rebuild_chain(&self) -> TextFilterChain {
        build_text_filters(
            &self.pipeline_config,
            self.dictionary_entries.clone(),
            &self.session_terms,
            &self.session_corrections,
        )
    }

    fn register_correction(&mut self, correction: SessionCorrection) {
        if self.session_corrections.iter().any(|existing| {
            existing
                .misspelling
                .eq_ignore_ascii_case(&correction.misspelling)
        }) {
            return;
        }
        self.session_corrections.push(correction);
    }
}

/// Outcome of an active session loop.
enum SessionEnd {
    /// Session stopped normally; reply sender for the summary.
    Stopped(Sender<Result<SessionSummary, String>>, SessionSummary),
    /// Session never started — error already reported on the setup reply.
    SetupFailed,
    /// Session aborted mid-recording (e.g. repeated engine failures).
    Aborted(crate::state_machine::FailureSource, String),
    /// Shutdown requested mid-session.
    Shutdown,
    /// Audio channel disconnected — nothing more can ever be transcribed.
    AudioGone,
}

impl EngineActor {
    fn run(mut self) {
        info!("Engine actor started");
        let mut session_count: u32 = 0;

        loop {
            // While the engine is loaded, idle, and an unload timeout is
            // configured, wait only until the deadline instead of blocking
            // forever. Everything else (an active session, no engine, no
            // timeout) keeps the original plain `recv()`.
            let cmd = if let Some(deadline) = self.idle_deadline() {
                let now = Instant::now();
                if now >= deadline {
                    self.handle_idle_timeout();
                    continue;
                }
                match self.cmd_rx.recv_timeout(deadline - now) {
                    Ok(cmd) => cmd,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => {
                        warn!("Engine actor command channel disconnected, exiting");
                        break;
                    }
                }
            } else {
                match self.cmd_rx.recv() {
                    Ok(cmd) => cmd,
                    Err(_) => {
                        warn!("Engine actor command channel disconnected, exiting");
                        break;
                    }
                }
            };

            match cmd {
                EngineCommand::AttachApp(app) => {
                    self.app = Some(app);
                }
                EngineCommand::LoadModel {
                    profile,
                    model_dir,
                    reply,
                } => {
                    let result = with_autorelease_pool(|| self.handle_load(&profile, &model_dir));
                    let _ = reply.send(result);
                }
                EngineCommand::UnloadModel { reply } => {
                    with_autorelease_pool(|| self.drop_engine());
                    let _ = reply.send(Ok(()));
                }
                EngineCommand::StartSession {
                    session_id,
                    config,
                    on_segment,
                    reply,
                    handoff,
                } => {
                    session_count += 1;
                    info!(
                        "Inference session {session_count} starting (audio session {session_id})"
                    );
                    self.idle_since = None;
                    let mut pending_unload_timeout: Option<Option<Duration>> = None;
                    let end = with_autorelease_pool(|| {
                        self.handle_session(
                            session_id,
                            config,
                            on_segment,
                            reply,
                            handoff,
                            &mut pending_unload_timeout,
                        )
                    });
                    // Before the stop reply and on every way out of a
                    // session, so the excerpt never outlives it.
                    if let Some(path) = self.engine_input_capture.get() {
                        crate::debug::remove_engine_input_capture(path);
                    }
                    // A SetUnloadTimeout received mid-session was consumed by
                    // the session loop's command drain; apply it now instead
                    // of losing it.
                    if let Some(duration) = pending_unload_timeout {
                        self.unload_timeout = duration;
                    }
                    // Whether the session actually reached the engine (so its
                    // state needs pre-warming back to dictation-ready before
                    // the next start_session). Setup failures never touched
                    // audio, so there's nothing to re-warm.
                    let mut ran = true;
                    match end {
                        SessionEnd::Stopped(done, summary) => {
                            let _ = done.send(Ok(summary));
                            info!("Inference session {session_count} ended");
                        }
                        SessionEnd::SetupFailed => {
                            warn!("Inference session {session_count} failed during setup");
                            ran = false;
                        }
                        SessionEnd::Aborted(source, message) => {
                            error!("Inference session {session_count} aborted: {message}");
                            self.handle_session_abort(source, message);
                        }
                        SessionEnd::Shutdown => break,
                        SessionEnd::AudioGone => {
                            // The audio thread vanished mid-session. Rather than
                            // kill the actor (which would silently swallow every
                            // future command), salvage the meeting and tell the
                            // user to restart. The actor stays alive.
                            let reason = self
                                .audio_gone_reason
                                .lock()
                                .ok()
                                .and_then(|mut guard| guard.take())
                                .unwrap_or_else(|| {
                                    "Audio capture stopped unexpectedly".to_string()
                                });
                            error!("Audio channel disconnected mid-session: {reason}");
                            self.handle_session_abort(
                                crate::state_machine::FailureSource::AudioCapture,
                                crate::audio::capture::CAPTURE_WORKER_GONE.to_string(),
                            );
                        }
                    }
                    // Pre-warm AFTER the stop reply above so stop latency is
                    // unchanged; the caller is already unblocked by now.
                    // Skip it when a command is already queued (typically the
                    // next StartSession, pressed right after stop): that
                    // command must not wait behind the pre-warm, and a start
                    // resets the state through its own path anyway since
                    // `state_fresh_for` is still `None` here.
                    if ran && self.cmd_rx.is_empty() {
                        self.prewarm_single_stream();
                    }
                    if self.engine.is_some() {
                        self.idle_since = Some(Instant::now());
                    }
                }
                EngineCommand::StopSession { reply } => {
                    // Already idle — stop is idempotent.
                    let _ = reply.send(Ok(SessionSummary::default()));
                }
                EngineCommand::DebugTranscribe { samples, reply } => {
                    let result = with_autorelease_pool(|| self.handle_debug_transcribe(&samples));
                    let _ = reply.send(result);
                    if self.engine.is_some() {
                        self.idle_since = Some(Instant::now());
                    }
                }
                EngineCommand::TranscribeFile { job, events } => self.handle_file(*job, &events),
                EngineCommand::SetUnloadTimeout(duration) => {
                    self.unload_timeout = duration;
                }
                EngineCommand::AddSessionCorrection { reply, .. } => {
                    let _ = reply.send(Err("No active recording session".into()));
                }
                EngineCommand::Shutdown => break,
            }
        }

        // Unload + drop the engine on this thread before exiting. whisper.cpp's
        // Metal residency sets and Candle's Metal objects must be released here,
        // not from a static destructor at process exit.
        with_autorelease_pool(|| self.drop_engine());
        info!("Engine actor shut down cleanly");
    }

    /// A session died mid-recording: let `AppState` stop audio capture,
    /// salvage any in-progress meeting, and fail the state machine so the UI
    /// leaves the recording state. Without this, the old pipeline died
    /// silently and the app looked like it "just stopped transcribing".
    fn handle_session_abort(
        &mut self,
        source: crate::state_machine::FailureSource,
        message: String,
    ) {
        if let Some(app) = &self.app {
            app.abort_active_session(source, message);
        }
        // Drain whatever audio is still queued (including the EndOfStream the
        // audio thread sends on Stop) so nothing stale leaks into the next session.
        self.drain_audio_queue();
    }

    fn drop_engine(&mut self) {
        if let Some(mut engine) = self.engine.take() {
            if let Err(e) = catch_engine(|| engine.unload_model()) {
                warn!("Engine unload failed: {e}");
            }
            drop(engine);
        }
        self.vad_engine = None;
        self.idle_since = None;
        self.state_fresh_for = None;
        self.publish_engine_info(None);
    }

    /// Silero engine for a single-stream session: the cached one when it was
    /// built for the same model path and sample rate, otherwise a newly
    /// loaded one that replaces the cache. `None` without a model path or when the load
    /// failed (the filter chain then retries and logs on its own).
    fn shared_vad_engine(
        &mut self,
        config: &PipelineConfig,
        sample_rate: u32,
    ) -> Option<SharedVadEngine> {
        let model_path = config.vad_model_path.as_ref()?;
        if let Some((cached_path, cached_rate, engine)) = &self.vad_engine
            && cached_path == model_path
            && *cached_rate == sample_rate
        {
            return Some(Arc::clone(engine));
        }
        self.vad_engine = None;
        match load_vad_engine(model_path) {
            Ok(engine) => {
                self.vad_engine = Some((model_path.clone(), sample_rate, Arc::clone(&engine)));
                Some(engine)
            }
            Err(e) => {
                warn!("Failed to load shared Silero VAD engine: {e}");
                None
            }
        }
    }

    fn publish_engine_info(&self, info: Option<EngineInfo>) {
        if let Ok(mut slot) = self.engine_info.lock() {
            *slot = info;
        }
    }

    /// Deadline at which the currently loaded, idle model should be
    /// unloaded, or `None` if no unload is scheduled: no engine loaded, no
    /// timeout configured, or a session is active (which clears `idle_since`).
    fn idle_deadline(&self) -> Option<Instant> {
        self.engine.as_ref()?;
        let timeout = self.unload_timeout?;
        let idle_since = self.idle_since?;
        Some(idle_since + timeout)
    }

    /// Unload the model after it has sat idle past the configured timeout,
    /// and tell `AppState` so the state machine (and therefore the frontend)
    /// reflects reality: the next recording start must reload through the
    /// normal load flow instead of finding a silently-vanished engine.
    fn handle_idle_timeout(&mut self) {
        info!(
            timeout = ?self.unload_timeout,
            "Unloading idle transcription model to reclaim memory"
        );
        with_autorelease_pool(|| self.drop_engine());
        if let Some(app) = &self.app {
            app.unload_idle_model();
        }
    }

    fn handle_load(
        &mut self,
        profile: &TranscriptionProfile,
        model_dir: &crate::engine::ModelLocation,
    ) -> Result<EngineInfo, String> {
        // Swap = unload + drop old, then create + load new — all sequential,
        // all on this thread.
        self.drop_engine();

        let mut engine = (self.factory)(profile)?;
        match model_dir {
            crate::engine::ModelLocation::Files(path) => engine.load_model(path),
            crate::engine::ModelLocation::SystemSpeech { locale } => {
                engine.load_system_assets(locale)
            }
        }
        .map_err(|e| e.to_string())?;
        let info = EngineInfo {
            audio: engine.audio_requirements(),
            mic_gain: engine.mic_gain(),
            supports_diarization: engine.supports_diarization(),
        };
        self.engine = Some(engine);
        self.publish_engine_info(Some(info.clone()));
        if let Ok(mut remembered) = self.remembered_info.lock() {
            *remembered = Some((profile.clone(), info.clone()));
        }
        // No session is active right after a load: start the idle clock.
        self.idle_since = Some(Instant::now());
        // build_loaded_model always constructs single-stream (batch size 1)
        // state, so the freshly loaded engine is already pre-warmed for a
        // dictation start with no extra reset needed.
        self.state_fresh_for = Some(false);
        Ok(info)
    }

    fn handle_debug_transcribe(
        &mut self,
        samples: &[f32],
    ) -> Result<Vec<TranscriptionSegment>, String> {
        let engine = self.engine.as_mut().ok_or("No model loaded")?;
        engine.reset_state().map_err(|e| e.to_string())?;
        let result = engine.transcribe(samples, None).map_err(|e| e.to_string());
        // Debug transcribe resets and then feeds arbitrary audio outside the
        // normal session lifecycle; don't let a stale freshness claim skip a
        // real reset on the next session start.
        self.state_fresh_for = None;
        result
    }

    /// After a session ends, reset the engine to single-stream (dictation)
    /// state while idle, so the next `start_session` for dictation can skip
    /// the reset entirely. Meeting starts (diarize=true) still pay the reset
    /// cost, same as today, since they begin from an explicit UI click.
    fn prewarm_single_stream(&mut self) {
        if self.state_fresh_for == Some(false) {
            return; // already fresh for single-stream
        }
        let Some(engine) = self.engine.as_mut() else {
            return;
        };
        engine.set_diarization(false);
        let start = Instant::now();
        match catch_engine(|| engine.reset_state()) {
            Ok(()) => {
                info!(
                    duration_ms = start.elapsed().as_millis(),
                    "Pre-warmed engine state for dictation while idle"
                );
                self.state_fresh_for = Some(false);
            }
            Err(e) => {
                warn!("Idle pre-warm reset_state failed, dropping the engine: {e}");
                self.drop_engine();
                if let Some(app) = &self.app {
                    app.unload_idle_model();
                }
            }
        }
    }

    /// Prepare and run one transcription session. Replies on `reply` once the
    /// engine is reset and filters are built (success), or with the error.
    fn handle_session(
        &mut self,
        session_id: u64,
        config: SessionConfig,
        on_segment: SegmentCallback,
        reply: Sender<Result<EngineInfo, String>>,
        handoff: Arc<AtomicU8>,
        pending_unload_timeout: &mut Option<Option<Duration>>,
    ) -> SessionEnd {
        let session_start = Instant::now();
        // Chunks the capture thread drops from here on belong to this
        // session, including any lost while the reset below runs (SOU-260:
        // capture is already running by then). Zeroed here rather than when
        // the health tracker starts, after the reset, so those count.
        self.dropped_counter
            .store(0, std::sync::atomic::Ordering::Relaxed);
        // Clear stale audio left over from previous sessions before
        // resetting, but keep this session's: capture starts right after
        // this command was sent (SOU-260), so its first chunks may already
        // be queued.
        let (preroll, drained) = take_session_backlog(&self.audio_rx, session_id);
        if drained > 0 && crate::debug::transcription_debug_enabled() {
            debug!(drained, "Cleared stale audio chunks before session start");
        }

        let Some(engine) = self.engine.as_mut() else {
            let _ = reply.send(Err("No model loaded".into()));
            return SessionEnd::SetupFailed;
        };

        // Diarize only if requested AND the engine can run two batched lanes.
        // Otherwise the meeting falls back to a single mixed stream.
        let diarize = config.diarize && engine.supports_diarization();

        engine.set_diarization(diarize);
        engine.set_dictation_decoding(config.dictation);
        engine.set_input_capture(true);
        let on_step_end = config.on_step_end;

        // The idle pre-warm (see `prewarm_single_stream`) keeps the engine
        // state reset for dictation between sessions; skip the reset here
        // (a soft KV clear for Kyutai, but a full model rebuild on the order
        // of seconds when the lane count changes) when
        // the requested mode already matches what's pre-warmed. A diarized
        // meeting start always pays the reset: `prewarm_single_stream` only
        // ever leaves the engine fresh for single-stream (batch size 1), so
        // a diarized session must never take the skip path even if
        // `state_fresh_for` ever changed shape. This is checked explicitly
        // (`!diarize`) rather than relying on `state_fresh_for` never
        // being `Some(true)`, so a future pre-warm change can't silently let
        // a meeting reuse single-stream state and produce a session that
        // decodes with the wrong batch layout.
        let can_skip_reset = !diarize && self.state_fresh_for == Some(false);
        if can_skip_reset {
            info!(
                session_id,
                diarize, "Engine state pre-warmed, skipping reset_state"
            );
        } else {
            let reset_start = Instant::now();
            // Reset rebuilds streaming state with the right batch size (2 when
            // diarized, 1 otherwise).
            if let Err(e) = engine.reset_state() {
                let _ = reply.send(Err(format!("State reset: {e}")));
                self.state_fresh_for = None;
                return SessionEnd::SetupFailed;
            }
            info!(
                session_id,
                diarize,
                duration_ms = reset_start.elapsed().as_millis(),
                "Engine reset_state completed"
            );
        }
        // The session is about to consume this state; it stops being fresh
        // the moment real audio flows. Re-established once the session ends.
        self.state_fresh_for = None;

        let info = EngineInfo {
            audio: engine.audio_requirements(),
            mic_gain: engine.mic_gain(),
            supports_diarization: engine.supports_diarization(),
        };
        let sample_rate = info.audio.sample_rate_hz;

        // Filter chains are built on this thread so ONNX Runtime (Silero VAD)
        // initialization shares the thread with engine Metal work. The chain
        // is shared behind an RwLock so live transcript edits can register
        // session corrections mid-recording.
        let filter_state = Rc::new(RefCell::new(LiveFilterState {
            pipeline_config: config.pipeline_config.clone(),
            dictionary_entries: config.dictionary_entries,
            session_terms: config.session_terms,
            session_corrections: config.session_corrections,
        }));
        let text_filters = Rc::new(RefCell::new(filter_state.borrow().rebuild_chain()));

        let mut health = SessionHealth::start(session_id, Arc::clone(&self.dropped_counter));
        let idle_monitor = config
            .idle_config
            .map(|idle_config| MeetingIdleMonitor::new(idle_config, Instant::now()));
        // Resolved before borrowing the engine: it may load and cache the
        // Silero session on `self`. Diarized mode runs without Silero.
        // The "Audio filter chain built" timer covers that load too.
        let filters_start = Instant::now();
        let shared_vad = if diarize {
            None
        } else {
            self.shared_vad_engine(&config.pipeline_config, sample_rate)
        };
        let engine = self.engine.as_mut().expect("engine present: checked above");

        // No Silero VAD in diarized mode: the two lanes must step together
        // every frame to stay aligned in the batch, so we can't drop a silent
        // frame from one side. Kyutai handles pauses internally; batch engines
        // classify their retained windows with independent source VAD state.
        let mut mode: Box<dyn SessionMode> = if diarize {
            Box::new(DiarizedMode::new())
        } else {
            let audio_filters =
                build_audio_filters(&config.pipeline_config, sample_rate, shared_vad);
            info!(
                session_id,
                duration_ms = filters_start.elapsed().as_millis(),
                "Audio filter chain built"
            );
            Box::new(SingleMode::for_engine(audio_filters, engine.as_ref()))
        };

        // Capture already started while setup ran (SOU-260). Claiming this
        // handoff transfers ownership of the prepared session to the caller.
        // Timeout/drop races this compare-and-swap, while the buffered reply
        // keeps the actor free to process an early stop or shutdown.
        if handoff
            .compare_exchange(
                START_WAITING,
                START_CLAIMED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            warn!(
                session_id,
                "Session start caller disappeared before setup completed; abandoning session"
            );
            return SessionEnd::SetupFailed;
        }
        if reply.send(Ok(info)).is_err() {
            warn!(
                session_id,
                "Session start caller disappeared before setup completed; abandoning session"
            );
            return SessionEnd::SetupFailed;
        }
        info!(
            session_id,
            duration_ms = session_start.elapsed().as_millis(),
            "start_session setup completed"
        );

        let mut audio = SessionAudio::new(&self.audio_rx, preroll);
        // A meeting's idle state is its own: never show the last meeting's
        // banner, nor keep one after this meeting ends.
        let publishes_idle = idle_monitor.is_some();
        if publishes_idle {
            clear_live_meeting_idle();
        }
        let end = run_session_loop(
            &self.cmd_rx,
            &mut audio,
            engine.as_mut(),
            &on_segment,
            on_step_end.as_ref(),
            session_id,
            &text_filters,
            &filter_state,
            &mut health,
            self.app.as_ref(),
            mode.as_mut(),
            pending_unload_timeout,
            idle_monitor,
        );
        if publishes_idle {
            clear_live_meeting_idle();
        }
        end
    }

    fn drain_audio_queue(&self) -> usize {
        let mut drained = 0usize;
        while self.audio_rx.try_recv().is_ok() {
            drained += 1;
        }
        drained
    }
}

/// Split what is queued on `audio_rx` into this session's messages (kept, in
/// order) and anything older (dropped, counted). SOU-260: capture of a new
/// session starts while the actor is still setting it up, so a blanket
/// drain here would throw away the first words the user said.
fn take_session_backlog(
    audio_rx: &Receiver<AudioMessage>,
    session_id: u64,
) -> (VecDeque<AudioMessage>, usize) {
    let mut kept = VecDeque::new();
    let mut dropped = 0usize;
    while let Ok(message) = audio_rx.try_recv() {
        let own = match &message {
            AudioMessage::Chunk(_)
            | AudioMessage::DiarizedPair { .. }
            | AudioMessage::EndOfStream { .. }
            | AudioMessage::SessionFailed { .. } => message.session_id() == session_id,
        };
        if own {
            kept.push_back(message);
        } else {
            dropped += 1;
        }
    }
    (kept, dropped)
}

/// A session's audio source: what [`take_session_backlog`] kept at setup,
/// then the live channel. Everything reaches the session loop in capture
/// order: the pre-roll was taken off the head of the same FIFO.
///
/// SOU-260: capture runs from the click while the engine resets (seconds
/// for a diarized Kyutai rebuild). The audio captured meanwhile waits in
/// the channel, and the loop works through it as fast as the engine goes
/// (much faster than real time), then carries on with live audio: the
/// handoff is the same queue, so no sample is skipped or repeated at the
/// boundary. Audio is never sped up, only fed faster; engine timestamps
/// count samples, so they stay relative to the first captured one.
struct SessionAudio<'a> {
    rx: &'a Receiver<AudioMessage>,
    preroll: VecDeque<AudioMessage>,
    catch_up: Option<CatchUp>,
}

/// Measures how long the session took to work through the audio queued
/// while it was being set up.
struct CatchUp {
    started: Instant,
    backlog_messages: usize,
    /// Samples fed while catching up, on one lane (the mic lane of a
    /// diarized session: both lanes carry the same span of time).
    samples: u64,
}

/// A backlog this small is ordinary jitter, not a startup backlog.
const CATCH_UP_MIN_BACKLOG: usize = 8;

impl<'a> SessionAudio<'a> {
    fn new(rx: &'a Receiver<AudioMessage>, preroll: VecDeque<AudioMessage>) -> Self {
        let backlog_messages = preroll.len() + rx.len();
        Self {
            rx,
            preroll,
            catch_up: (backlog_messages >= CATCH_UP_MIN_BACKLOG).then(|| CatchUp {
                started: Instant::now(),
                backlog_messages,
                samples: 0,
            }),
        }
    }

    /// Messages waiting, pre-roll included.
    fn len(&self) -> usize {
        self.preroll.len() + self.rx.len()
    }

    fn recv_timeout(&mut self, timeout: Duration) -> Result<AudioMessage, RecvTimeoutError> {
        if let Some(message) = self.preroll.pop_front() {
            return Ok(message);
        }
        self.rx.recv_timeout(timeout)
    }

    fn try_recv(&mut self) -> Option<AudioMessage> {
        self.preroll.pop_front().or_else(|| self.rx.try_recv().ok())
    }

    /// Call after a chunk of `samples` went through the engine. Logs once,
    /// the first time nothing is left waiting: the session is live.
    fn note_fed(&mut self, samples: usize, session_id: u64, samples_per_second: u32) {
        let Some(catch_up) = self.catch_up.as_mut() else {
            return;
        };
        catch_up.samples += samples as u64;
        if !self.preroll.is_empty() || !self.rx.is_empty() {
            return;
        }
        let elapsed = catch_up.started.elapsed();
        let fed_audio_ms = catch_up.samples * 1000 / u64::from(samples_per_second.max(1));
        let speed = fed_audio_ms as f64 / (elapsed.as_millis().max(1) as f64);
        info!(
            session_id,
            backlog_chunks = catch_up.backlog_messages,
            fed_audio_ms,
            catch_up_ms = elapsed.as_millis() as u64,
            speed = format!("{speed:.1}x"),
            "Caught up with live audio after the engine start"
        );
        self.catch_up = None;
    }
}

/// How long stop waits for the audio thread's EndOfStream marker before
/// draining anyway, counted from the last audio the session received. Only
/// reached if the audio thread died mid-session: a session still working
/// through a startup backlog (SOU-260) keeps receiving audio, and its
/// marker is queued behind it.
const EOS_WAIT: Duration = Duration::from_secs(5);

/// Abort the session after this many consecutive transcribe failures
/// (~2 seconds of audio at Kyutai's 80ms frames).
const MAX_CONSECUTIVE_FRAME_ERRORS: u32 = 25;

/// A session's audio buffering and engine-stepping strategy. The generic loop
/// (`run_session_loop`) owns everything session-lifecycle-shaped (commands,
/// stop sequencing, health, heartbeat, the error-streak abort); a mode only
/// knows how to buffer chunks and turn a buffered frame into engine calls.
trait SessionMode {
    /// Buffer a chunk's samples (single buffer, or routed by `chunk.speaker`).
    fn ingest(&mut self, chunk: AudioChunk);

    /// An indivisible ingress transition: no engine readiness check between lanes.
    fn ingest_pair(&mut self, me: Vec<f32>, them: Vec<f32>);

    /// True while a full engine frame can be drained from the buffer(s).
    fn frame_ready(&self, chunk_size: usize) -> bool;

    /// Feed any audio the mode withheld during the live loop (see the lookback
    /// ring in `SingleMode`) before the stop path feeds anything newer, so the
    /// engine's stream stays in chronological order. Called once at session
    /// end, before any of `finish_frame`/`finish_tail` reach the engine.
    /// Default no-op: `DiarizedMode` withholds nothing.
    fn drain_withheld(
        &mut self,
        _engine: &mut dyn TranscriptionEngine,
    ) -> Result<Vec<TranscriptionSegment>, String> {
        Ok(Vec::new())
    }

    /// Drain one frame and run the engine on it. `Ok(None)` means the frame
    /// was VAD-skipped (single mode only): frame/health counters still
    /// advance, but the consecutive-error streak does not move. The caller
    /// wraps this call in `catch_unwind`.
    fn step(
        &mut self,
        engine: &mut dyn TranscriptionEngine,
        chunk_size: usize,
    ) -> Result<Option<Vec<TranscriptionSegment>>, String>;

    /// Drain and transcribe one full frame unconditionally (no VAD gating):
    /// used at session end, where every buffered frame must still reach the
    /// engine even if VAD would otherwise have gated it.
    fn finish_frame(
        &mut self,
        engine: &mut dyn TranscriptionEngine,
        chunk_size: usize,
    ) -> Result<Vec<TranscriptionSegment>, String>;

    /// Feed whatever partial tail(s) remain (less than a full frame) through
    /// the engine at session end.
    fn finish_tail(
        &mut self,
        engine: &mut dyn TranscriptionEngine,
    ) -> Result<Vec<TranscriptionSegment>, String>;

    /// Emit the periodic heartbeat log line with mode-specific fields.
    fn log_heartbeat(
        &self,
        session_id: u64,
        frames_processed: u64,
        segments_emitted: u64,
        audio_backlog: usize,
    );

    /// Message used when the stall ladder aborts the session. Override when
    /// the stall is an input-starvation, not a wedged engine.
    fn stall_abort_message(&self) -> String {
        "The transcription engine stopped responding; the recording so far was saved.".to_string()
    }
}

/// How much recently gated audio `SingleMode` keeps on hand so it can be
/// replayed once speech resumes. Silero's own hangover (`HANGOVER_FRAMES`,
/// 450ms) already keeps feeding audio live for a while after speech actually
/// stops, so a soft trailing word is normally caught by that, not by this
/// ring. What the ring actually buys back is the `ONSET_FRAMES` clip
/// (~60ms) at the start of the word that resumes speech, plus whatever gets
/// gated after the hangover has run out. ~4 frames at Kyutai's 80ms chunk size.
const VAD_LOOKBACK_SECONDS: f64 = 0.3;

/// Convert a hold duration into engine-frame counts.
///
/// Engines may impose a retention floor separately from their delivery hop
/// (batch engines retain the former 5 s drain/lookback budget).
fn vad_hold_frames(hold_seconds: f64, sample_rate: u32, chunk_size_samples: u32) -> usize {
    if sample_rate == 0 || chunk_size_samples == 0 {
        return 1;
    }
    let chunk_seconds = f64::from(chunk_size_samples) / f64::from(sample_rate);
    (hold_seconds / chunk_seconds).ceil().max(1.0) as usize
}

/// Single mixed-stream session: one buffer gated by the configured audio
/// filter chain (Silero VAD when enabled).
struct SingleMode {
    buffer: Vec<f32>,
    audio_filters: AudioFilterChain,
    /// Frames gated at capture time (window expired, or the `tail_drained`
    /// latch fired). This no longer means "never reached the engine": a
    /// frame counted here may later also be counted in `vad_replayed` once
    /// the ring replays it. Audio lost for good is `vad_skipped -
    /// vad_replayed`, and `vad_evicted` is the part of that loss the ring
    /// could not even hold long enough to attempt.
    vad_skipped: u64,
    /// Frames still fed to the engine after VAD gated them, to drain the
    /// engine's emission delay once speech stops (counted separately from
    /// `vad_skipped` so the health counters stay meaningful).
    vad_drained: u64,
    /// Gated frames recovered from `lookback` and fed once speech resumes
    /// (counted separately from `vad_skipped`/`vad_drained`: a replayed frame
    /// was gated once, at capture time, and must not also be double-counted
    /// as if it had been fed live).
    vad_replayed: u64,
    /// Gated frames evicted from `lookback` before they could be replayed,
    /// because a longer gated stretch than `lookback_frames` pushed them out.
    /// This is audio genuinely lost forever, not just delayed.
    vad_evicted: u64,
    /// How many consecutive VAD-negative frames to keep feeding the engine
    /// after the last VAD-positive frame, before actually gating. Sized to
    /// the engine's emission delay so a trailing word/punctuation still
    /// surfaces during a pause instead of waiting for the next utterance.
    drain_window_frames: usize,
    /// Consecutive VAD-negative frames seen since the last VAD-positive one.
    frames_since_speech: usize,
    /// Latched true once the engine reports `tail_drained()` during the
    /// current silence run, so gating starts immediately instead of waiting
    /// out the rest of `drain_window_frames`. Reset on the next VAD-positive
    /// frame so the next pause drains again.
    ///
    /// This is an advisory early exit, bounded by `frames_since_speech`: a
    /// stale `true` (e.g. left over across an engine `reset_state()` or a
    /// soft context refresh, neither of which reconciles this field with the
    /// engine's own `vad_pause_streak`) costs at most one pause cycle of the
    /// optimization. It is never load-bearing for correctness, since gating
    /// still only starts after real silence, never before.
    tail_drained: bool,
    /// Most recently gated frames, oldest first, kept in case they hold the
    /// onset of a word Silero missed or a soft trailing word it scored below
    /// threshold. Replayed into the engine (in order, ahead of the frame that
    /// resumed speech) as soon as speech is seen again, then cleared: a frame
    /// only ever sits here between being gated and being replayed or evicted,
    /// so it can never reach the engine twice.
    lookback: VecDeque<Vec<f32>>,
    /// Bound on `lookback`'s length. Oldest frame is evicted once full.
    lookback_frames: usize,
    /// Cumulative audio time (seconds) evicted from the lookback ring.
    /// Added to engine-reported timestamps so they stay aligned with the .ogg file.
    eviction_offset_seconds: f64,
    sample_rate: u32,
}

impl SingleMode {
    fn for_engine(audio_filters: AudioFilterChain, engine: &dyn TranscriptionEngine) -> Self {
        let audio = engine.audio_requirements();
        let hold_frames =
            |seconds| vad_hold_frames(seconds, audio.sample_rate_hz, audio.chunk_size_samples);
        // Bounded window (in engine frames) to keep feeding the engine
        // after VAD gates speech, so the emission-delayed tail word
        // drains instead of staying stuck behind the next utterance.
        let drain_window_frames = hold_frames(
            (engine.emission_delay_seconds() + 0.5).max(engine.minimum_vad_hold_seconds()),
        );
        let lookback_frames =
            hold_frames(VAD_LOOKBACK_SECONDS.max(engine.minimum_vad_hold_seconds()));
        Self::new(
            audio_filters,
            drain_window_frames,
            lookback_frames,
            audio.sample_rate_hz,
        )
    }

    fn new(
        audio_filters: AudioFilterChain,
        drain_window_frames: usize,
        lookback_frames: usize,
        sample_rate: u32,
    ) -> Self {
        Self {
            buffer: Vec::new(),
            audio_filters,
            vad_skipped: 0,
            vad_drained: 0,
            vad_replayed: 0,
            vad_evicted: 0,
            drain_window_frames,
            frames_since_speech: 0,
            tail_drained: false,
            lookback: VecDeque::new(),
            lookback_frames,
            eviction_offset_seconds: 0.0,
            sample_rate,
        }
    }

    /// Buffer a gated frame, evicting the oldest once `lookback_frames` is reached.
    fn push_lookback(&mut self, frame: Vec<f32>) {
        if self.lookback_frames == 0 {
            return;
        }
        if self.lookback.len() >= self.lookback_frames {
            let evicted = self.lookback.pop_front().unwrap();
            let duration = evicted.len() as f64 / self.sample_rate as f64;
            self.eviction_offset_seconds += duration;
            self.vad_evicted += 1;

            if self.vad_evicted == 1 {
                tracing::warn!(
                    "VAD eviction: first frame lost ({}s total so far). Transcript clock correction active.",
                    self.eviction_offset_seconds
                );
            }
        }
        self.lookback.push_back(frame);
    }

    /// Feed every buffered lookback frame to the engine, oldest first, and
    /// clear the ring. Called right before a frame that reached the engine
    /// anyway (speech resuming, or session end), so the replayed frames land
    /// in front of it in the engine's stream.
    fn drain_lookback(
        &mut self,
        engine: &mut dyn TranscriptionEngine,
    ) -> Result<Vec<TranscriptionSegment>, String> {
        let mut segments = Vec::new();
        while let Some(frame) = self.lookback.pop_front() {
            segments.extend(engine.transcribe(&frame, None).map_err(|e| e.to_string())?);
            self.vad_replayed += 1;
        }
        Ok(segments)
    }

    fn apply_eviction_offset(
        &self,
        mut segments: Vec<TranscriptionSegment>,
    ) -> Vec<TranscriptionSegment> {
        if self.eviction_offset_seconds > 0.0 {
            for seg in &mut segments {
                seg.start_time += self.eviction_offset_seconds;
                seg.end_time += self.eviction_offset_seconds;
            }
        }
        segments
    }
}

fn ingest_message(mode: &mut dyn SessionMode, message: AudioMessage) {
    match message {
        AudioMessage::Chunk(chunk) => mode.ingest(chunk),
        AudioMessage::DiarizedPair { me, them, .. } => mode.ingest_pair(me, them),
        AudioMessage::EndOfStream { .. } | AudioMessage::SessionFailed { .. } => {
            unreachable!("control message is not audio")
        }
    }
}

impl SessionMode for SingleMode {
    fn ingest_pair(&mut self, me: Vec<f32>, them: Vec<f32>) {
        // Same additive/clipped mix as MeetingMixer. Missing suffix samples
        // are silence: simultaneous lanes occupy max(len), never len + len.
        self.buffer.extend((0..me.len().max(them.len())).map(|i| {
            (me.get(i).copied().unwrap_or(0.0) + them.get(i).copied().unwrap_or(0.0))
                .clamp(-1.0, 1.0)
        }));
    }

    fn ingest(&mut self, chunk: AudioChunk) {
        self.buffer.extend_from_slice(&chunk.samples);
    }

    fn frame_ready(&self, chunk_size: usize) -> bool {
        self.buffer.len() >= chunk_size
    }

    fn drain_withheld(
        &mut self,
        engine: &mut dyn TranscriptionEngine,
    ) -> Result<Vec<TranscriptionSegment>, String> {
        let segments = catch_engine(|| self.drain_lookback(engine))?;
        Ok(self.apply_eviction_offset(segments))
    }

    fn step(
        &mut self,
        engine: &mut dyn TranscriptionEngine,
        chunk_size: usize,
    ) -> Result<Option<Vec<TranscriptionSegment>>, String> {
        let frame: Vec<f32> = self.buffer.drain(..chunk_size).collect();
        if self.frame_ready(chunk_size) || !self.lookback.is_empty() {
            engine.set_preview_enabled(false);
        }
        let speech = self.audio_filters.process(&frame);
        let may_gate = match engine.silence_handling() {
            SilenceHandling::Gate => true,
            SilenceHandling::Continuous => false,
        };
        let mut segments = Vec::new();
        if speech {
            self.frames_since_speech = 0;
            self.tail_drained = false;
            if !self.lookback.is_empty() {
                segments.extend(self.drain_lookback(engine)?);
            }
        } else {
            self.frames_since_speech += 1;
            if may_gate
                && (self.tail_drained || self.frames_since_speech > self.drain_window_frames)
            {
                self.vad_skipped += 1;
                self.push_lookback(frame);
                return Ok(None); // Gated: buffered in the lookback ring instead of dropped.
            }
            self.vad_drained += 1;
        }
        segments.extend(engine.transcribe(&frame, None).map_err(|e| e.to_string())?);
        if !speech {
            // Checked after feeding this frame: the engine's pause streak
            // only advances once it has processed the silence, so the tail
            // word (if any) is already out before we start latching drained.
            let was_drained = self.tail_drained;
            self.tail_drained = engine.tail_drained();
            if self.tail_drained && !was_drained && crate::debug::transcription_debug_enabled() {
                // Logged once, on the transition, not on every gated frame
                // that follows: this is what makes the punctuation-latency
                // win (or lack of one) readable from a real dictation log,
                // by comparing frames_since_speech to drain_window_frames.
                debug!(
                    frames_since_speech = self.frames_since_speech,
                    drain_window_frames = self.drain_window_frames,
                    "VAD drain window cut short: engine reports tail drained"
                );
            }
        }
        Ok(Some(self.apply_eviction_offset(segments)))
    }

    fn finish_frame(
        &mut self,
        engine: &mut dyn TranscriptionEngine,
        chunk_size: usize,
    ) -> Result<Vec<TranscriptionSegment>, String> {
        let frame: Vec<f32> = self.buffer.drain(..chunk_size).collect();
        let segments = catch_engine(|| engine.transcribe(&frame, None))?;
        Ok(self.apply_eviction_offset(segments))
    }

    fn finish_tail(
        &mut self,
        engine: &mut dyn TranscriptionEngine,
    ) -> Result<Vec<TranscriptionSegment>, String> {
        if self.buffer.is_empty() {
            return Ok(Vec::new());
        }
        let segments = catch_engine(|| engine.transcribe(&self.buffer, None))?;
        self.buffer.clear();
        Ok(self.apply_eviction_offset(segments))
    }

    fn log_heartbeat(
        &self,
        session_id: u64,
        frames_processed: u64,
        segments_emitted: u64,
        audio_backlog: usize,
    ) {
        info!(
            session_id,
            transcribed_frames = frames_processed,
            vad_skipped = self.vad_skipped,
            vad_drained = self.vad_drained,
            vad_replayed = self.vad_replayed,
            vad_evicted = self.vad_evicted,
            segments_emitted,
            audio_backlog,
            "Session heartbeat"
        );
    }
}

/// How many full frames one diarized lane may lead the other before we treat
/// the trailing lane as silent and pad it. ~480 ms at 80 ms/frame — enough
/// for capture jitter, short enough that a dead mic does not stall the live
/// lane (and the stall watchdog) for tens of seconds.
const DIARIZE_LAG_TOLERANCE_FRAMES: usize = 6;

/// Diarized session: mic (Me) and system audio (Them) buffered separately and
/// stepped together into one batched `transcribe_dual` call, so the two lanes
/// stay frame-aligned. No Silero VAD: a silent frame can't be dropped from
/// just one side without breaking that alignment (Kyutai's own semantic VAD
/// handles pauses).
struct DiarizedMode {
    me_buf: Vec<f32>,
    them_buf: Vec<f32>,
    /// Samples ingested per lane this session, including those not yet stepped.
    me_samples_received: u64,
    them_samples_received: u64,
    /// Once a lane falls behind by more than [`DIARIZE_LAG_TOLERANCE_FRAMES`],
    /// keep padding it with silence until it receives audio again.
    pad_me: bool,
    pad_them: bool,
}

impl DiarizedMode {
    /// Creates a new `DiarizedMode` session with empty buffers and no padding armed.
    fn new() -> Self {
        Self {
            me_buf: Vec::new(),
            them_buf: Vec::new(),
            me_samples_received: 0,
            them_samples_received: 0,
            pad_me: false,
            pad_them: false,
        }
    }

    /// Returns a mutable reference to the buffer for the given speaker.
    /// Untagged audio (shouldn't happen in diarized mode) goes to the mic (Me).
    /// Every variant is named on purpose: a third speaker must pick a buffer
    /// here rather than land in the microphone lane by default.
    fn buf_for(&mut self, speaker: Option<Speaker>) -> &mut Vec<f32> {
        match speaker {
            Some(Speaker::Them) => &mut self.them_buf,
            Some(Speaker::Me) | None => &mut self.me_buf,
        }
    }

    /// Calculates the number of full `chunk_size` frames in the buffer.
    fn full_frames(buf: &[f32], chunk_size: usize) -> usize {
        buf.len().checked_div(chunk_size).unwrap_or(0)
    }

    /// Takes one full `chunk_size` frame from the buffer if available.
    /// If the buffer has fewer than `chunk_size` samples, it drains whatever
    /// is available, places them at the start of the returned frame, and
    /// zero-pads the remainder to maintain strict frame alignment.
    fn take_frame_or_silence(buf: &mut Vec<f32>, chunk_size: usize) -> Vec<f32> {
        if buf.len() >= chunk_size {
            buf.drain(..chunk_size).collect()
        } else {
            let mut frame = std::mem::take(buf);
            frame.resize(chunk_size, 0.0);
            frame
        }
    }

    /// Checks if either lane has fallen behind by more than `DIARIZE_LAG_TOLERANCE_FRAMES`
    /// full frames compared to the other. If so, and the lagging lane is completely empty
    /// of full frames, arms padding for the lagging lane.
    fn arm_padding(&mut self, chunk_size: usize) {
        let me_n = Self::full_frames(&self.me_buf, chunk_size);
        let them_n = Self::full_frames(&self.them_buf, chunk_size);
        if them_n > DIARIZE_LAG_TOLERANCE_FRAMES && me_n == 0 {
            self.pad_me = true;
        }
        if me_n > DIARIZE_LAG_TOLERANCE_FRAMES && them_n == 0 {
            self.pad_them = true;
        }
    }
}

impl SessionMode for DiarizedMode {
    fn ingest_pair(&mut self, me: Vec<f32>, them: Vec<f32>) {
        self.me_samples_received = self.me_samples_received.saturating_add(me.len() as u64);
        self.them_samples_received = self.them_samples_received.saturating_add(them.len() as u64);
        self.pad_me = false;
        self.pad_them = false;
        self.me_buf.extend(me);
        self.them_buf.extend(them);
    }

    fn ingest(&mut self, chunk: AudioChunk) {
        let n = chunk.samples.len() as u64;
        match chunk.speaker {
            Some(Speaker::Them) => {
                self.them_samples_received = self.them_samples_received.saturating_add(n);
                self.pad_them = false;
            }
            _ => {
                self.me_samples_received = self.me_samples_received.saturating_add(n);
                self.pad_me = false;
            }
        }
        self.buf_for(chunk.speaker)
            .extend_from_slice(&chunk.samples);
    }

    fn frame_ready(&self, chunk_size: usize) -> bool {
        let me_n = Self::full_frames(&self.me_buf, chunk_size);
        let them_n = Self::full_frames(&self.them_buf, chunk_size);
        if me_n >= 1 && them_n >= 1 {
            return true;
        }
        if them_n >= 1 && (self.pad_me || them_n > DIARIZE_LAG_TOLERANCE_FRAMES) {
            return true;
        }
        if me_n >= 1 && (self.pad_them || me_n > DIARIZE_LAG_TOLERANCE_FRAMES) {
            return true;
        }
        false
    }

    fn step(
        &mut self,
        engine: &mut dyn TranscriptionEngine,
        chunk_size: usize,
    ) -> Result<Option<Vec<TranscriptionSegment>>, String> {
        self.arm_padding(chunk_size);
        let me_frame = Self::take_frame_or_silence(&mut self.me_buf, chunk_size);
        let them_frame = Self::take_frame_or_silence(&mut self.them_buf, chunk_size);
        if self.frame_ready(chunk_size) {
            engine.set_preview_enabled(false);
        }
        engine
            .transcribe_dual(&me_frame, &them_frame)
            .map(Some)
            .map_err(|e| e.to_string())
    }

    fn finish_frame(
        &mut self,
        engine: &mut dyn TranscriptionEngine,
        chunk_size: usize,
    ) -> Result<Vec<TranscriptionSegment>, String> {
        self.arm_padding(chunk_size);
        let me_frame = Self::take_frame_or_silence(&mut self.me_buf, chunk_size);
        let them_frame = Self::take_frame_or_silence(&mut self.them_buf, chunk_size);
        catch_engine(|| engine.transcribe_dual(&me_frame, &them_frame))
    }

    fn finish_tail(
        &mut self,
        engine: &mut dyn TranscriptionEngine,
    ) -> Result<Vec<TranscriptionSegment>, String> {
        if self.me_buf.is_empty() && self.them_buf.is_empty() {
            return Ok(Vec::new());
        }
        // transcribe_dual zero-pads the shorter lane internally.
        let me_tail = std::mem::take(&mut self.me_buf);
        let them_tail = std::mem::take(&mut self.them_buf);
        catch_engine(|| engine.transcribe_dual(&me_tail, &them_tail))
    }

    fn log_heartbeat(
        &self,
        session_id: u64,
        frames_processed: u64,
        segments_emitted: u64,
        audio_backlog: usize,
    ) {
        info!(
            session_id,
            transcribed_frames = frames_processed,
            segments_emitted,
            audio_backlog,
            me_buf = self.me_buf.len(),
            them_buf = self.them_buf.len(),
            me_samples_received = self.me_samples_received,
            them_samples_received = self.them_samples_received,
            pad_me = self.pad_me,
            pad_them = self.pad_them,
            "Diarized session heartbeat"
        );
    }

    fn stall_abort_message(&self) -> String {
        if self.pad_me {
            "Microphone input stopped; system audio was still arriving. \
             The recording so far was saved."
                .to_string()
        } else if self.pad_them {
            "System audio stopped; the microphone was still arriving. \
             The recording so far was saved."
                .to_string()
        } else {
            "The transcription engine stopped responding; the recording so far was saved."
                .to_string()
        }
    }
}

/// Process audio frames while the session is active. Owns command handling,
/// health/heartbeat, the EOS-wait stop sequencing, and the consecutive-error
/// abort logic; `mode` decides how audio is buffered and stepped through the
/// engine (single stream + VAD, or paired diarized lanes).
#[allow(clippy::too_many_arguments)]
fn run_session_loop(
    cmd_rx: &Receiver<EngineCommand>,
    audio: &mut SessionAudio<'_>,
    engine: &mut dyn TranscriptionEngine,
    on_segment: &SegmentCallback,
    on_step_end: Option<&StepEndCallback>,
    session_id: u64,
    text_filters: &Rc<RefCell<TextFilterChain>>,
    filter_state: &Rc<RefCell<LiveFilterState>>,
    health: &mut SessionHealth,
    app: Option<&Arc<AppState>>,
    mode: &mut dyn SessionMode,
    pending_unload_timeout: &mut Option<Option<Duration>>,
    mut idle_monitor: Option<MeetingIdleMonitor>,
) -> SessionEnd {
    let chunk_size = engine.audio_requirements().chunk_size_samples as usize;
    let mut summary = SessionSummary::default();
    let mut eos_received = false;
    let mut consecutive_errors: u32 = 0;
    // Drives the stall recovery ladder (in-place reset, then give up) from
    // continuous stalled health snapshots. See `StallRecovery` for the
    // known limitation: an engine call that blocks forever never returns
    // control here, so this only covers "loop alive, no frames" stalls.
    let mut stall_recovery = StallRecovery::new();
    // Stop request waiting for this session's EndOfStream marker.
    let mut pending_stop: Option<(Sender<Result<SessionSummary, String>>, Instant)> = None;

    // Always-on diagnostics: a session that silently stops transcribing (engine
    // emits nothing, or VAD gates everything) looks identical to "still
    // recording" from the UI. This heartbeat makes the failure mode legible in
    // the log without the verbose debug setting.
    let mut segments_emitted: u64 = 0;
    let mut last_heartbeat = Instant::now();
    const HEARTBEAT: Duration = Duration::from_secs(30);

    loop {
        // Periodic health snapshot to the frontend, and to the stall
        // recovery ladder.
        if let Some(snapshot) = health.tick(audio.len()) {
            let action = stall_recovery.on_snapshot(snapshot.status, Instant::now());
            match action {
                Some(StallAction::Reset) => attempt_stall_recovery_reset(engine, session_id),
                Some(StallAction::Abort) => {
                    let message = mode.stall_abort_message();
                    if let Some((reply, _)) = pending_stop.take() {
                        let _ = reply.send(Err(message.clone()));
                    }
                    return SessionEnd::Aborted(
                        crate::state_machine::FailureSource::Model,
                        message,
                    );
                }
                None => {}
            }
        }

        // Meeting-only: has the meeting probably ended (silence / max duration)?
        // The recording view polls the published signal and stops the meeting
        // (SOU-294); the OS notification only goes out on the first crossing.
        if let Some(monitor) = idle_monitor.as_mut()
            && let Some(signal) = monitor.tick(Instant::now())
        {
            publish_live_meeting_idle(signal);
            if signal.first
                && let Some(app) = app
            {
                notify_meeting_idle(app, signal.reason);
            }
        }

        if last_heartbeat.elapsed() >= HEARTBEAT {
            last_heartbeat = Instant::now();
            mode.log_heartbeat(
                session_id,
                summary.frames_processed,
                segments_emitted,
                audio.len(),
            );
            if let Some(stats) = engine.context_window_stats() {
                info!(
                    session_id,
                    context_frames = stats.context_frames,
                    frames_since_refresh = stats.frames_since_refresh,
                    refresh_count = stats.refresh_count,
                    "ASR context window heartbeat"
                );
            }
        }

        // Check for commands (non-blocking)
        match cmd_rx.try_recv() {
            Ok(EngineCommand::AttachApp(_)) => {}
            Ok(EngineCommand::StopSession { reply }) => {
                if crate::debug::transcription_debug_enabled() {
                    debug!("Stopping ({} frames processed)", summary.frames_processed);
                }
                if eos_received {
                    summary.dropped_chunks = health.dropped_chunks();
                    if let Err((source, error)) = finish_session(
                        audio,
                        engine,
                        on_segment,
                        on_step_end,
                        session_id,
                        text_filters,
                        mode,
                        &mut summary,
                    ) {
                        let _ = reply.send(Err(error.clone()));
                        return SessionEnd::Aborted(source, error);
                    }
                    return SessionEnd::Stopped(reply, summary);
                }
                // All audio up to the stream drop is still in flight —
                // keep consuming until EndOfStream arrives.
                pending_stop = Some((reply, Instant::now()));
            }
            Ok(EngineCommand::Shutdown) => return SessionEnd::Shutdown,
            Ok(EngineCommand::LoadModel { reply, .. }) => {
                let _ = reply.send(Err("Recording session active".into()));
            }
            Ok(EngineCommand::UnloadModel { reply }) => {
                let _ = reply.send(Err("Recording session active".into()));
            }
            Ok(EngineCommand::StartSession { reply, .. }) => {
                let _ = reply.send(Err("Recording session active".into()));
            }
            Ok(EngineCommand::DebugTranscribe { reply, .. }) => {
                let _ = reply.send(Err("Recording session active".into()));
            }
            Ok(EngineCommand::TranscribeFile { events, .. }) => {
                let busy = FileFailure::Engine("Recording session active".into());
                let _ = events.send(FileEvent::Ended(Err(busy)));
            }
            // No reply channel to report "busy" on; remember the latest
            // value and let the caller apply it once the session ends,
            // rather than silently dropping the setting change.
            Ok(EngineCommand::SetUnloadTimeout(duration)) => {
                *pending_unload_timeout = Some(duration);
            }
            Ok(EngineCommand::AddSessionCorrection { correction, reply }) => {
                {
                    let mut state = filter_state.borrow_mut();
                    state.register_correction(correction);
                    *text_filters.borrow_mut() = state.rebuild_chain();
                }
                let _ = reply.send(Ok(()));
            }
            Err(_) => {}
        }

        // Safety net: if stop was requested but EndOfStream never arrives
        // (audio thread died), drain what we have and finish anyway.
        if let Some((_, requested_at)) = &pending_stop
            && requested_at.elapsed() > EOS_WAIT
        {
            warn!("End-of-stream marker never arrived; finishing session anyway");
            let (reply, _) = pending_stop.take().expect("pending_stop checked above");
            summary.end_marker_missing = true;
            summary.dropped_chunks = health.dropped_chunks();
            if let Err((source, error)) = finish_session(
                audio,
                engine,
                on_segment,
                on_step_end,
                session_id,
                text_filters,
                mode,
                &mut summary,
            ) {
                let _ = reply.send(Err(error.clone()));
                return SessionEnd::Aborted(source, error);
            }
            return SessionEnd::Stopped(reply, summary);
        }

        // Read audio with short timeout so command checks stay responsive
        match audio.recv_timeout(Duration::from_millis(50)) {
            Ok(AudioMessage::SessionFailed {
                session_id: failed_id,
                reason,
            }) => {
                if failed_id != session_id {
                    continue;
                }
                summary.dropped_chunks = health.dropped_chunks();
                if let Err((_, error)) = finish_session(
                    audio,
                    engine,
                    on_segment,
                    on_step_end,
                    session_id,
                    text_filters,
                    mode,
                    &mut summary,
                ) {
                    warn!("Finalization after capture failure also failed: {error}");
                }
                if let Some((reply, _)) = pending_stop.take() {
                    let _ = reply.send(Err(reason.clone()));
                }
                return SessionEnd::Aborted(
                    crate::state_machine::FailureSource::AudioCapture,
                    reason,
                );
            }
            Ok(AudioMessage::EndOfStream { session_id: eos_id }) => {
                if eos_id != session_id {
                    continue; // stale marker from a previous session
                }
                eos_received = true;
                if let Some((reply, _)) = pending_stop.take() {
                    summary.dropped_chunks = health.dropped_chunks();
                    if let Err((source, error)) = finish_session(
                        audio,
                        engine,
                        on_segment,
                        on_step_end,
                        session_id,
                        text_filters,
                        mode,
                        &mut summary,
                    ) {
                        let _ = reply.send(Err(error.clone()));
                        return SessionEnd::Aborted(source, error);
                    }
                    return SessionEnd::Stopped(reply, summary);
                }
            }
            Ok(message @ (AudioMessage::Chunk(_) | AudioMessage::DiarizedPair { .. })) => {
                if message.session_id() != session_id {
                    summary.skipped_chunks += 1;
                    if crate::debug::transcription_debug_enabled()
                        && (summary.skipped_chunks <= 5
                            || summary.skipped_chunks.is_multiple_of(25))
                    {
                        debug!(
                            "Ignoring stale audio chunk from session {} while expecting {}",
                            message.session_id(),
                            session_id
                        );
                    }
                    continue;
                }

                let (captured_at, lane_samples) = match &message {
                    AudioMessage::Chunk(chunk) => (
                        chunk.captured_at,
                        if chunk.speaker == Some(Speaker::Them) {
                            0
                        } else {
                            chunk.samples.len()
                        },
                    ),
                    AudioMessage::DiarizedPair {
                        captured_at, me, ..
                    } => (*captured_at, me.len()),
                    AudioMessage::EndOfStream { .. } | AudioMessage::SessionFailed { .. } => {
                        unreachable!("handled above")
                    }
                };
                health.note_chunk(captured_at);
                // Audio is still arriving, so the audio thread is alive: the
                // EndOfStream a stop waits for is queued behind it.
                if let Some((_, requested_at)) = pending_stop.as_mut() {
                    *requested_at = Instant::now();
                }
                ingest_message(mode, message);

                // Process complete engine-sized frames
                while mode.frame_ready(chunk_size) {
                    engine.set_preview_enabled(
                        pending_stop.is_none() && cmd_rx.is_empty() && audio.len() == 0,
                    );
                    // A panic in the engine (candle/whisper/Metal) must not
                    // abort the whole app: catch it and treat it like a frame
                    // error so the streak logic below can recover or abort the
                    // session cleanly.
                    let step_result: Result<Option<Vec<TranscriptionSegment>>, String> =
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            mode.step(engine, chunk_size)
                        })) {
                            Ok(inner) => inner,
                            Err(_) => Err("engine panicked during transcribe".to_string()),
                        };
                    match step_result {
                        Ok(None) => {
                            // VAD-skipped frame (single mode only).
                            summary.frames_processed += 1;
                            health.note_frame();
                            continue;
                        }
                        Ok(Some(segments)) => {
                            if !engine.buffered_only() {
                                consecutive_errors = 0;
                            }
                            for seg in segments {
                                if crate::debug::transcription_debug_enabled() {
                                    debug!(target: crate::logging::TRANSCRIPT_TARGET, "Segment: {:?} final={}", seg.text, seg.is_final);
                                }
                                segments_emitted += 1;
                                if emit_filtered(engine, text_filters, seg, on_segment)
                                    && let Some(monitor) = idle_monitor.as_mut()
                                    && monitor.note_segment(Instant::now())
                                {
                                    publish_meeting_speech();
                                }
                            }
                            step_ended(on_step_end);
                        }
                        Err(e) => {
                            // A lone failure is skipped (and surfaced); a streak
                            // means the engine is broken — abort instead of
                            // silently eating audio for the rest of the session.
                            consecutive_errors += 1;
                            summary.failed_frames += 1;
                            error!("Transcribe error (frame skipped): {e}");
                            if consecutive_errors >= MAX_CONSECUTIVE_FRAME_ERRORS {
                                if let Some((reply, _)) = pending_stop.take() {
                                    let _ = reply.send(Err(format!("Session aborted: {e}")));
                                }
                                return SessionEnd::Aborted(
                                    crate::state_machine::FailureSource::Model,
                                    format!(
                                        "Transcription failed {MAX_CONSECUTIVE_FRAME_ERRORS} frames in a row: {e}"
                                    ),
                                );
                            }
                        }
                    }
                    summary.frames_processed += 1;
                    health.note_frame();
                    if crate::debug::transcription_debug_enabled()
                        && summary.frames_processed.is_multiple_of(50)
                    {
                        let frame_duration =
                            chunk_size as f64 / engine.audio_requirements().sample_rate_hz as f64;
                        debug!(
                            "Processed {} frames ({:.1}s)",
                            summary.frames_processed,
                            summary.frames_processed as f64 * frame_duration,
                        );
                    }
                }
                audio.note_fed(
                    lane_samples,
                    session_id,
                    engine.audio_requirements().sample_rate_hz,
                );
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                return SessionEnd::AudioGone;
            }
        }
    }
}

/// Drain remaining audio, run every buffered frame through the engine (no VAD
/// gating: everything already captured must reach the engine), feed the
/// tail(s), and flush. Every stage's segments go through `emit_filtered`.
#[allow(clippy::too_many_arguments)]
fn finish_session(
    audio: &mut SessionAudio<'_>,
    engine: &mut dyn TranscriptionEngine,
    on_segment: &SegmentCallback,
    on_step_end: Option<&StepEndCallback>,
    session_id: u64,
    text_filters: &Rc<RefCell<TextFilterChain>>,
    mode: &mut dyn SessionMode,
    summary: &mut SessionSummary,
) -> Result<(), (crate::state_machine::FailureSource, String)> {
    let chunk_size = engine.audio_requirements().chunk_size_samples as usize;
    engine.set_preview_enabled(false);

    // Collect anything still queued (normally nothing — EndOfStream is the
    // last message — but the EOS-timeout path can leave chunks behind).
    let mut drained = 0usize;
    let mut capture_failure = None;
    while let Some(msg) = audio.try_recv() {
        match msg {
            message @ (AudioMessage::Chunk(_) | AudioMessage::DiarizedPair { .. })
                if message.session_id() == session_id =>
            {
                ingest_message(mode, message);
                drained += 1;
            }
            AudioMessage::Chunk(_) | AudioMessage::DiarizedPair { .. } => {
                summary.skipped_chunks += 1
            }
            AudioMessage::SessionFailed {
                session_id: failed_id,
                reason,
            } => {
                if failed_id == session_id {
                    capture_failure.get_or_insert(reason);
                }
            }
            AudioMessage::EndOfStream { session_id: eos_id } => {
                // The engine took longer than the wait to get here.
                if eos_id == session_id {
                    summary.end_marker_missing = false;
                }
            }
        }
    }
    if drained > 0 && crate::debug::transcription_debug_enabled() {
        debug!("Drained {drained} remaining audio chunks on stop");
    }

    // Feed anything the mode withheld during the live loop (the lookback ring
    // in SingleMode) before any of the audio just drained above, so older
    // withheld audio doesn't land behind newer audio in the engine's stream.
    match mode.drain_withheld(engine) {
        Ok(segments) => {
            emit_step(engine, text_filters, segments, on_segment, on_step_end);
        }
        Err(e) => {
            error!("Transcribe error draining withheld audio: {e}");
            summary.last_pass_failed = true;
        }
    }

    // Process all buffered audio through the engine (frame by frame).
    while mode.frame_ready(chunk_size) {
        match mode.finish_frame(engine, chunk_size) {
            Ok(segments) => {
                for seg in segments {
                    if crate::debug::transcription_debug_enabled() {
                        debug!(target: crate::logging::TRANSCRIPT_TARGET, "Drain segment: {:?} final={}", seg.text, seg.is_final);
                    }
                    emit_filtered(engine, text_filters, seg, on_segment);
                }
                step_ended(on_step_end);
            }
            Err(e) => {
                error!("Transcribe error during drain: {e}");
                summary.last_pass_failed = true;
                break;
            }
        }
        summary.frames_processed += 1;
    }
    // Process any remaining partial tail(s).
    match mode.finish_tail(engine) {
        Ok(segments) => {
            emit_step(engine, text_filters, segments, on_segment, on_step_end);
        }
        Err(e) => {
            error!("Transcribe error on partial frame: {e}");
            summary.last_pass_failed = true;
        }
    }

    // Flush engine (e.g. feeds silence to extract remaining buffered tokens)
    match catch_engine(|| engine.flush()) {
        Ok(segments) => {
            if crate::debug::transcription_debug_enabled() {
                debug!("Flush: {} segments", segments.len());
            }
            emit_step(engine, text_filters, segments, on_segment, on_step_end);
            match capture_failure {
                Some(reason) => Err((crate::state_machine::FailureSource::AudioCapture, reason)),
                None => Ok(()),
            }
        }
        Err(e) => {
            error!("Flush error: {e}");
            // Preserve the failure signal while recovering already decoded
            // words through a separate, inference-free stop-only path.
            match catch_engine(|| {
                Ok::<_, crate::engine::EngineError>(engine.salvage_pending_after_flush_error())
            }) {
                Ok(segments) => {
                    emit_step(engine, text_filters, segments, on_segment, on_step_end);
                }
                Err(salvage_error) => {
                    error!("Pending-word salvage error after flush failed: {salvage_error}")
                }
            }
            match capture_failure {
                Some(reason) => Err((crate::state_machine::FailureSource::AudioCapture, reason)),
                None => Err((crate::state_machine::FailureSource::Model, e)),
            }
        }
    }
}

/// Attempt an in-place engine reset as part of stall recovery. The session
/// is still live when this fires, so it must go through
/// `reset_state_preserving_timeline` and not the plain `reset_state` used at
/// session boundaries: the latter would silently rewind every timestamp
/// after the reset to 0 (SOU-002). Broken out of `run_session_loop` so this
/// one branch can be unit tested directly against a mock engine, without
/// driving the real `SessionHealth`/`StallRecovery` timing (30+ real
/// seconds) through the full session loop.
fn attempt_stall_recovery_reset(engine: &mut dyn TranscriptionEngine, session_id: u64) {
    warn!(
        "Session {session_id} stalled for 30s with no frames processed; \
         attempting in-place engine reset"
    );
    // Match the panic protection already used for engine calls in this loop
    // (mode.step / catch_engine below): a broken engine must not take the
    // actor thread down while we try to recover it.
    match catch_engine(|| engine.reset_state_preserving_timeline()) {
        Ok(()) => info!("Session {session_id}: stall recovery reset succeeded"),
        Err(e) => warn!("Session {session_id}: stall recovery reset failed: {e}"),
    }
}

/// Run a fallible engine call, converting a panic into an `Err` so a bug in the
/// engine/Metal/candle path degrades to a logged error instead of unwinding out
/// of the actor thread (or, under abort, taking down the whole process).
fn catch_engine<T, E: std::string::ToString>(
    f: impl FnOnce() -> Result<T, E>,
) -> Result<T, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(inner) => inner.map_err(|e| e.to_string()),
        Err(_) => Err("engine panicked".to_string()),
    }
}

fn step_ended(on_step_end: Option<&StepEndCallback>) {
    if let Some(on_step_end) = on_step_end {
        on_step_end();
    }
}

/// Emit the segments of one engine step, then mark the end of the step.
fn emit_step(
    engine: &dyn TranscriptionEngine,
    text_filters: &Rc<RefCell<TextFilterChain>>,
    segments: Vec<TranscriptionSegment>,
    on_segment: &SegmentCallback,
    on_step_end: Option<&StepEndCallback>,
) {
    for seg in segments {
        emit_filtered(engine, text_filters, seg, on_segment);
    }
    step_ended(on_step_end);
}

/// Normalize engine-specific tokens, then apply text filter chain before
/// emitting. Returns whether the filtered text was non-empty (i.e. an actual
/// segment reached `on_segment`), which the meeting idle monitor uses as its
/// speech-activity signal.
fn emit_filtered(
    engine: &dyn TranscriptionEngine,
    text_filters: &Rc<RefCell<TextFilterChain>>,
    mut segment: TranscriptionSegment,
    on_segment: &SegmentCallback,
) -> bool {
    // Step 1: engine-specific normalization (strip [_TT_], ▁, etc.)
    segment.text = engine.normalize_text(&segment.text);
    // Step 2: shared text filter chain (filler, dictionary, whitespace)
    segment.text = text_filters
        .borrow()
        .apply_in(&segment.text, segment.language.as_deref());
    if segment.text.is_empty() {
        // An empty revisable hypothesis retracts the previous preview. It
        // is live-only and must not count as speech for idle monitoring.
        if !segment.is_final {
            on_segment(segment);
        }
        return false;
    }
    on_segment(segment);
    true
}

/// System notification for the first crossing of an idle signal only;
/// re-signals (throttled webview convergence) must not spam the OS.
/// Informational only: no action buttons, matching the calendar reminder's
/// notification (action buttons/click callbacks are unreliable on macOS).
fn notify_meeting_idle(app: &Arc<AppState>, reason: MeetingIdleReason) {
    let db = &app.db;
    let locale = crate::settings::AppSettings::load(db)
        .map(|settings| UiLocale::from_setting(&settings.locale))
        .unwrap_or(UiLocale::En);
    let strings = &locale.strings().notifications;
    let notice = match reason {
        MeetingIdleReason::Silence => &strings.meeting_silent,
        MeetingIdleReason::MaxDuration => &strings.meeting_too_long,
    };

    crate::native::notifications::notify(notice.title, notice.body);
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crossbeam_channel::{Sender, unbounded};

    use crate::audio::{AudioChunk, AudioMessage};
    use crate::constants::MIMI_FRAME_SIZE;
    use crate::engine::mock::MockEngine;
    use crate::engine::{Speaker, TranscriptionSegment, default_transcription_profile};
    use crate::filter::PipelineConfig;

    use super::{
        DIARIZE_LAG_TOLERANCE_FRAMES, DiarizedMode, EngineActorHandle, SessionConfig, SessionMode,
        SessionSummary, SingleMode, TextFilterChain, attempt_stall_recovery_reset, finish_session,
    };

    /// Helper: create a disabled filter config for tests (no VAD, no text filters).
    fn noop_filter_config() -> PipelineConfig {
        PipelineConfig {
            vad_model_path: None,
            filler_removal_enabled: false,
            dictionary_correction_enabled: false,
            ui_locale: crate::i18n::UiLocale::En,
        }
    }

    pub(super) fn session_config() -> SessionConfig {
        SessionConfig {
            pipeline_config: noop_filter_config(),
            dictionary_entries: vec![],
            session_terms: vec![],
            session_corrections: vec![],
            diarize: false,
            dictation: false,
            idle_config: None,
            on_step_end: None,
        }
    }

    /// Helper: create a TranscriptionSegment with the given text.
    fn seg(text: &str) -> TranscriptionSegment {
        TranscriptionSegment {
            text: text.to_string(),
            start_time: 0.0,
            end_time: 0.0,
            is_final: false,
            language: None,
            confidence: None,
            speaker: None,
        }
    }

    /// Helper: create a chunk message with MIMI_FRAME_SIZE samples for the given session.
    fn audio_chunk(session_id: u64) -> AudioMessage {
        AudioMessage::Chunk(AudioChunk {
            queue_permit: None,
            session_id,
            samples: vec![0.0f32; MIMI_FRAME_SIZE],
            captured_at: std::time::Instant::now(),
            speaker: None,
        })
    }

    fn end_of_stream(session_id: u64) -> AudioMessage {
        AudioMessage::EndOfStream { session_id }
    }

    #[test]
    fn capture_failure_flushes_both_buffered_tails_and_preserves_capture_cause() {
        use super::{LiveFilterState, SessionAudio, SessionEnd, run_session_loop};
        use crate::pipeline::health::SessionHealth;
        use std::collections::VecDeque;
        use std::sync::atomic::AtomicU64;

        for failure_during_drain in [false, true] {
            let (audio_tx, audio_rx) = unbounded();
            let (cmd_tx, cmd_rx) = unbounded();
            let mut engine = MockEngine::new().with_flush_response(Err(
                crate::engine::EngineError::InferenceError("secondary flush failure".into()),
            ));
            let mut salvage = seg("pending decoded word");
            salvage.is_final = true;
            engine.salvage_segments.push(salvage);
            let fed = engine.fed_dual_handle();
            let (collected, callback) = collecting_callback();
            let filters = Rc::new(RefCell::new(TextFilterChain::new(vec![])));
            let state = Rc::new(RefCell::new(LiveFilterState {
                pipeline_config: noop_filter_config(),
                dictionary_entries: vec![],
                session_terms: vec![],
                session_corrections: vec![],
            }));
            let me = vec![0.5; 11];
            let them = vec![0.25; 11];
            audio_tx
                .send(AudioMessage::DiarizedPair {
                    session_id: 1,
                    captured_at: Instant::now(),
                    me: me.clone(),
                    them: them.clone(),
                    queue_permit: None,
                })
                .unwrap();
            audio_tx
                .send(AudioMessage::SessionFailed {
                    session_id: 1,
                    reason: "webcam disappeared".into(),
                })
                .unwrap();
            let mut audio = SessionAudio::new(&audio_rx, VecDeque::new());
            let mut mode = DiarizedMode::new();
            let expected = Err((
                crate::state_machine::FailureSource::AudioCapture,
                "webcam disappeared".into(),
            ));
            if failure_during_drain {
                assert_eq!(
                    finish_session(
                        &mut audio,
                        &mut engine,
                        &callback,
                        None,
                        1,
                        &filters,
                        &mut mode,
                        &mut SessionSummary::default(),
                    ),
                    expected
                );
            } else {
                let (reply, stop_rx) = crossbeam_channel::bounded(1);
                cmd_tx
                    .send(super::EngineCommand::StopSession { reply })
                    .unwrap();
                let end = run_session_loop(
                    &cmd_rx,
                    &mut audio,
                    &mut engine,
                    &callback,
                    None,
                    1,
                    &filters,
                    &state,
                    &mut SessionHealth::start(1, Arc::new(AtomicU64::new(0))),
                    None,
                    &mut mode,
                    &mut None,
                    None,
                );
                match end {
                    SessionEnd::Aborted(source, reason) => {
                        assert_eq!(Err((source, reason)), expected)
                    }
                    SessionEnd::Stopped(..)
                    | SessionEnd::SetupFailed
                    | SessionEnd::Shutdown
                    | SessionEnd::AudioGone => {
                        panic!("capture failure must remain the abort cause")
                    }
                }
                assert_eq!(stop_rx.recv().unwrap().unwrap_err(), "webcam disappeared");
            }
            assert_eq!(*fed.lock().unwrap(), [(me, them)]);
            let texts: Vec<_> = collected
                .lock()
                .unwrap()
                .iter()
                .map(|segment| segment.text.clone())
                .collect();
            assert_eq!(texts, ["me-speaks", "them-speaks", "pending decoded word"]);
            assert!(engine.flush_responses.is_empty());
        }
    }

    #[test]
    fn capture_failure_survives_setup_answers_stop_and_allows_next_session() {
        use super::{EngineCommand, LiveFilterState, SessionAudio, SessionEnd, run_session_loop};
        use crate::pipeline::health::SessionHealth;
        let (audio_tx, audio_rx) = crossbeam_channel::bounded(4);
        let (cmd_tx, cmd_rx) = unbounded();
        let mut engine = MockEngine::new();
        let (collected, callback) = collecting_callback();
        let state = Rc::new(RefCell::new(LiveFilterState {
            pipeline_config: noop_filter_config(),
            dictionary_entries: vec![],
            session_terms: vec![],
            session_corrections: vec![],
        }));
        let filters = Rc::new(RefCell::new(TextFilterChain::new(vec![])));
        let drops = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut timeout = None;

        // Failure arrived while ASR was preparing: keep it in session preroll.
        audio_tx
            .send(AudioMessage::SessionFailed {
                session_id: 1,
                reason: "webcam gone".into(),
            })
            .unwrap();
        let (backlog, discarded) = super::take_session_backlog(&audio_rx, 1);
        assert_eq!((backlog.len(), discarded), (1, 0));
        let mut audio = SessionAudio::new(&audio_rx, backlog);
        let (stop_tx, stop_rx) = crossbeam_channel::bounded(1);
        cmd_tx
            .send(EngineCommand::StopSession { reply: stop_tx })
            .unwrap();
        let end = run_session_loop(
            &cmd_rx,
            &mut audio,
            &mut engine,
            &callback,
            None,
            1,
            &filters,
            &state,
            &mut SessionHealth::start(1, drops.clone()),
            None,
            &mut DiarizedMode::new(),
            &mut timeout,
            None,
        );
        match end {
            SessionEnd::Aborted(crate::state_machine::FailureSource::AudioCapture, reason) => {
                assert_eq!(reason, "webcam gone")
            }
            SessionEnd::Aborted(crate::state_machine::FailureSource::Model, _)
            | SessionEnd::Stopped(..)
            | SessionEnd::SetupFailed
            | SessionEnd::Shutdown
            | SessionEnd::AudioGone => {
                panic!("failure must reach the actor's visible session-abort path")
            }
        }
        assert_eq!(
            stop_rx
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .unwrap_err(),
            "webcam gone"
        );

        // Same channel and engine stay usable. A late old failure cannot abort
        // the next session; Me/Them still enter the real session loop.
        audio_tx
            .send(AudioMessage::SessionFailed {
                session_id: 1,
                reason: "stale failure".into(),
            })
            .unwrap();
        audio_tx
            .send(AudioMessage::DiarizedPair {
                session_id: 2,
                captured_at: Instant::now(),
                me: vec![0.5; MIMI_FRAME_SIZE],
                them: vec![0.0; MIMI_FRAME_SIZE],
                queue_permit: None,
            })
            .unwrap();
        audio_tx.send(end_of_stream(2)).unwrap();
        let mut audio = SessionAudio::new(&audio_rx, std::collections::VecDeque::new());
        let (stop_tx, _stop_rx) = crossbeam_channel::bounded(1);
        cmd_tx
            .send(EngineCommand::StopSession { reply: stop_tx })
            .unwrap();
        let end = run_session_loop(
            &cmd_rx,
            &mut audio,
            &mut engine,
            &callback,
            None,
            2,
            &filters,
            &state,
            &mut SessionHealth::start(2, drops),
            None,
            &mut DiarizedMode::new(),
            &mut timeout,
            None,
        );
        match end {
            SessionEnd::Stopped(_, summary) => assert!(summary.frames_processed > 0),
            SessionEnd::Aborted(
                crate::state_machine::FailureSource::AudioCapture
                | crate::state_machine::FailureSource::Model,
                reason,
            ) => panic!("next session unexpectedly aborted: {reason}"),
            SessionEnd::SetupFailed | SessionEnd::Shutdown | SessionEnd::AudioGone => {
                panic!("capture channel must remain usable")
            }
        }
        assert!(
            collected
                .lock()
                .unwrap()
                .iter()
                .any(|segment| segment.text == "me-speaks")
        );

        audio_tx
            .send(AudioMessage::SessionFailed {
                session_id: 2,
                reason: "failure during stop drain".into(),
            })
            .unwrap();
        let mut audio = SessionAudio::new(&audio_rx, std::collections::VecDeque::new());
        assert_eq!(
            finish_session(
                &mut audio,
                &mut engine,
                &callback,
                None,
                2,
                &filters,
                &mut DiarizedMode::new(),
                &mut SessionSummary::default()
            ),
            Err((
                crate::state_machine::FailureSource::AudioCapture,
                "failure during stop drain".into()
            ))
        );
    }

    /// Spawn an actor whose factory hands out the given pre-configured mock
    /// (built on the actor thread, mirroring how production uses create_engine).
    fn spawn_with_mock(mock: MockEngine) -> (EngineActorHandle, Sender<AudioMessage>) {
        let (audio_tx, audio_rx) = unbounded();
        let cell = Mutex::new(Some(mock));
        let actor = EngineActorHandle::spawn(
            audio_rx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(move |_profile| {
                cell.lock()
                    .unwrap()
                    .take()
                    .map(|m| Box::new(m) as Box<dyn crate::engine::TranscriptionEngine>)
                    .ok_or_else(|| "mock engine already taken".to_string())
            }),
        )
        .expect("spawn actor");
        actor
            .load_model(default_transcription_profile(), PathBuf::from("/tmp"))
            .expect("load mock model");
        (actor, audio_tx)
    }

    fn collecting_callback() -> (
        Arc<Mutex<Vec<TranscriptionSegment>>>,
        super::SegmentCallback,
    ) {
        let collected: Arc<Mutex<Vec<TranscriptionSegment>>> = Arc::new(Mutex::new(Vec::new()));
        let cb_ref = Arc::clone(&collected);
        let cb: super::SegmentCallback = Box::new(move |s| {
            cb_ref.lock().unwrap().push(s);
        });
        (collected, cb)
    }

    #[test]
    fn slow_preview_coalesces_backlog_and_stop_preserves_every_sample() {
        use crate::engine::{AudioInputRequirements, EngineError, TranscriptionEngine};
        struct SlowEngine {
            inner: MockEngine,
            entered: Sender<()>,
            release: crossbeam_channel::Receiver<()>,
            enabled: bool,
            calls: Arc<Mutex<Vec<bool>>>,
        }
        impl TranscriptionEngine for SlowEngine {
            fn load_model(&mut self, p: &std::path::Path) -> Result<(), EngineError> {
                self.inner.load_model(p)
            }
            fn unload_model(&mut self) -> Result<(), EngineError> {
                self.inner.unload_model()
            }
            fn reset_state(&mut self) -> Result<(), EngineError> {
                self.inner.reset_state()
            }
            fn audio_requirements(&self) -> AudioInputRequirements {
                self.inner.audio_requirements()
            }
            fn flush(&mut self) -> Result<Vec<TranscriptionSegment>, EngineError> {
                self.inner.flush()
            }
            fn set_preview_enabled(&mut self, enabled: bool) {
                self.enabled = enabled;
            }
            fn transcribe(
                &mut self,
                pcm: &[f32],
                lang: Option<&str>,
            ) -> Result<Vec<TranscriptionSegment>, EngineError> {
                let first = self.calls.lock().unwrap().is_empty();
                self.calls.lock().unwrap().push(self.enabled);
                if first {
                    self.entered.send(()).unwrap();
                    self.release.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                self.inner.transcribe(pcm, lang)
            }
        }
        let inner = MockEngine::new();
        let fed = inner.fed_audio_handle();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let cell = Mutex::new(Some(SlowEngine {
            inner,
            entered: entered_tx,
            release: release_rx,
            enabled: false,
            calls: calls.clone(),
        }));
        let (tx, rx) = unbounded();
        let actor = EngineActorHandle::spawn(
            rx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(move |_| Ok(Box::new(cell.lock().unwrap().take().unwrap()))),
        )
        .unwrap();
        actor
            .load_model(default_transcription_profile(), PathBuf::from("/tmp"))
            .unwrap();
        actor
            .start_session(273, session_config(), Box::new(|_| {}))
            .unwrap();
        let mut expected = Vec::new();
        for index in 0..41 {
            let samples = vec![
                index as f32;
                if index == 40 {
                    MIMI_FRAME_SIZE / 3
                } else {
                    MIMI_FRAME_SIZE
                }
            ];
            expected.extend_from_slice(&samples);
            tx.send(AudioMessage::Chunk(AudioChunk {
                queue_permit: None,
                session_id: 273,
                samples,
                captured_at: Instant::now(),
                speaker: None,
            }))
            .unwrap();
            if index == 0 {
                entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }
        tx.send(end_of_stream(273)).unwrap();
        release_tx.send(()).unwrap();
        let summary = actor.stop_session(Duration::from_secs(5)).unwrap();
        assert_eq!(summary.dropped_chunks, 0);
        assert_eq!(
            *fed.lock().unwrap(),
            expected,
            "slow preview cannot drop or reorder final PCM"
        );
        let calls = calls.lock().unwrap();
        assert!(calls[0], "live frame allows optional work");
        assert!(
            calls[1..].iter().all(|enabled| !enabled),
            "backlog/stop must not queue previews: {calls:?}"
        );
        actor.shutdown().unwrap();
    }

    #[test]
    fn slow_dual_preview_coalesces_backlog_and_stop_preserves_both_sources() {
        use crate::engine::{AudioInputRequirements, EngineError, TranscriptionEngine};
        struct SlowEngine {
            inner: MockEngine,
            entered: Sender<()>,
            release: crossbeam_channel::Receiver<()>,
            enabled: bool,
            calls: Arc<Mutex<Vec<bool>>>,
        }
        impl TranscriptionEngine for SlowEngine {
            fn load_model(&mut self, p: &std::path::Path) -> Result<(), EngineError> {
                self.inner.load_model(p)
            }
            fn unload_model(&mut self) -> Result<(), EngineError> {
                self.inner.unload_model()
            }
            fn reset_state(&mut self) -> Result<(), EngineError> {
                self.inner.reset_state()
            }
            fn audio_requirements(&self) -> AudioInputRequirements {
                self.inner.audio_requirements()
            }
            fn flush(&mut self) -> Result<Vec<TranscriptionSegment>, EngineError> {
                self.inner.flush()
            }
            fn set_preview_enabled(&mut self, enabled: bool) {
                self.enabled = enabled;
            }
            fn supports_diarization(&self) -> bool {
                true
            }
            fn set_diarization(&mut self, enabled: bool) {
                self.inner.set_diarization(enabled);
            }
            fn transcribe(
                &mut self,
                _: &[f32],
                _: Option<&str>,
            ) -> Result<Vec<TranscriptionSegment>, EngineError> {
                panic!("dual source fell back to mixture")
            }
            fn transcribe_dual(
                &mut self,
                me: &[f32],
                them: &[f32],
            ) -> Result<Vec<TranscriptionSegment>, EngineError> {
                let first = self.calls.lock().unwrap().is_empty();
                self.calls.lock().unwrap().push(self.enabled);
                if first {
                    self.entered.send(()).unwrap();
                    self.release.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                self.inner.transcribe_dual(me, them)
            }
        }
        let inner = MockEngine::new();
        let fed = inner.fed_dual_handle();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let cell = Mutex::new(Some(SlowEngine {
            inner,
            entered: entered_tx,
            release: release_rx,
            enabled: false,
            calls: calls.clone(),
        }));
        let (tx, rx) = unbounded();
        let actor = EngineActorHandle::spawn(
            rx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(move |_| Ok(Box::new(cell.lock().unwrap().take().unwrap()))),
        )
        .unwrap();
        actor
            .load_model(default_transcription_profile(), PathBuf::from("/tmp"))
            .unwrap();
        actor
            .start_session(
                273,
                {
                    let mut c = session_config();
                    c.diarize = true;
                    c
                },
                Box::new(|_| {}),
            )
            .unwrap();
        let mut expected = Vec::new();
        for index in 0..41 {
            let samples = vec![
                index as f32;
                if index == 40 {
                    MIMI_FRAME_SIZE / 3
                } else {
                    MIMI_FRAME_SIZE
                }
            ];
            let system: Vec<_> = samples.iter().map(|s| s + 100.0).collect();
            expected.push((samples.clone(), system.clone()));
            tx.send(AudioMessage::DiarizedPair {
                queue_permit: None,
                session_id: 273,
                me: samples,
                them: system,
                captured_at: Instant::now(),
            })
            .unwrap();
            if index == 0 {
                entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }
        tx.send(end_of_stream(273)).unwrap();
        release_tx.send(()).unwrap();
        let summary = actor.stop_session(Duration::from_secs(5)).unwrap();
        assert_eq!(summary.dropped_chunks, 0);
        assert_eq!(
            *fed.lock().unwrap(),
            expected,
            "slow preview cannot drop or reorder either source PCM"
        );
        let calls = calls.lock().unwrap();
        assert!(calls[0], "live frame allows optional work");
        assert!(
            calls[1..].iter().all(|enabled| !enabled),
            "backlog/stop must not queue previews: {calls:?}"
        );
        actor.shutdown().unwrap();
    }

    #[test]
    fn a_dictionary_replacement_keeps_every_segment_and_its_timestamps() {
        use crate::filter::{DictionaryEntry, PipelineConfig, build_text_filters};
        let entry = |term: &str, aliases: Option<&str>| DictionaryEntry {
            id: 0,
            term: term.to_string(),
            pronunciation: aliases.map(str::to_string),
            category: None,
            created_at: String::new(),
            to_review: Vec::new(),
        };
        let config = PipelineConfig {
            vad_model_path: None,
            filler_removal_enabled: false,
            dictionary_correction_enabled: true,
            ui_locale: crate::i18n::UiLocale::En,
        };
        let filters = Rc::new(RefCell::new(build_text_filters(
            &config,
            vec![
                entry("GitHub", None),
                entry("Ollama", Some("Olama")),
                entry("V6", Some("vee six")),
            ],
            &[],
            &[],
        )));
        let engine = MockEngine::new();
        let (collected, callback) = collecting_callback();
        for (text, start_time, end_time) in [
            ("pousse sur github", 0.0, 1.4),
            ("le serveur d'Olama", 1.4, 2.9),
            ("vee", 3.1, 3.4),
            ("six", 3.4, 3.8),
        ] {
            let segment = TranscriptionSegment {
                start_time,
                end_time,
                is_final: true,
                ..seg(text)
            };
            assert!(super::emit_filtered(&engine, &filters, segment, &callback));
        }
        let emitted: Vec<(String, f64, f64)> = collected
            .lock()
            .unwrap()
            .iter()
            .map(|segment| (segment.text.clone(), segment.start_time, segment.end_time))
            .collect();
        // Replaced inside its own segment; an alias spread over two segments
        // is left as it is, so no segment is merged or retimed.
        assert_eq!(
            emitted,
            [
                ("pousse sur GitHub".to_string(), 0.0, 1.4),
                ("le serveur d'Ollama".to_string(), 1.4, 2.9),
                ("vee".to_string(), 3.1, 3.4),
                ("six".to_string(), 3.4, 3.8),
            ]
        );
    }

    #[test]
    fn empty_preview_withdrawal_is_published_without_counting_as_speech() {
        let engine = MockEngine::new();
        let (collected, callback) = collecting_callback();
        let filters = Rc::new(RefCell::new(TextFilterChain::new(vec![])));
        let mut empty = seg("");
        assert!(!super::emit_filtered(
            &engine,
            &filters,
            empty.clone(),
            &callback
        ));
        assert_eq!(collected.lock().unwrap().len(), 1);
        empty.is_final = true;
        assert!(!super::emit_filtered(&engine, &filters, empty, &callback));
        assert_eq!(
            collected.lock().unwrap().len(),
            1,
            "empty final must not reach persistence"
        );
    }

    #[test]
    fn actor_shutdown_is_idempotent() {
        let (actor, _audio_tx) = spawn_with_mock(MockEngine::new());
        actor.shutdown().expect("first shutdown");
        actor.shutdown().expect("second shutdown");
    }

    #[test]
    fn concurrent_shutdown_waits_for_actor_resources_to_be_released() {
        let (cmd_tx, cmd_rx) = unbounded();
        let (entered_tx, entered_rx) = unbounded();
        let (release_tx, release_rx) = unbounded();
        let worker = std::thread::spawn(move || {
            assert!(matches!(
                cmd_rx.recv().unwrap(),
                super::EngineCommand::Shutdown
            ));
            entered_tx.send(()).unwrap();
            // Model destruction may take time. No caller may exit the process
            // while this thread still owns its native resources.
            release_rx.recv().unwrap();
        });
        let actor = Arc::new(EngineActorHandle {
            cmd_tx,
            handle: Mutex::new(Some(worker)),
            engine_info: Arc::new(Mutex::new(None)),
            remembered_info: Arc::new(Mutex::new(None)),
            engine_input_capture: Arc::new(std::sync::OnceLock::new()),
            stopping: Arc::default(),
        });
        let first_actor = Arc::clone(&actor);
        let first = std::thread::spawn(move || first_actor.shutdown().unwrap());
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let second_actor = Arc::clone(&actor);
        let (started_tx, started_rx) = unbounded();
        let (done_tx, done_rx) = unbounded();
        let second = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            second_actor.shutdown().unwrap();
            done_tx.send(()).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let early = done_rx.recv_timeout(Duration::from_millis(200));
        release_tx.send(()).unwrap();
        first.join().unwrap();
        second.join().unwrap();
        assert!(
            early.is_err(),
            "shutdown returned while actor resources were still alive"
        );
    }

    #[test]
    #[ignore = "requires installed Whisper weights; exercises GPU cleanup in a subprocess"]
    fn loaded_whisper_actor_shuts_down_before_process_exit() {
        const CHILD: &str = "SOUFFLE_QUIT_GPU_CHILD";
        const MODEL: &str = "SOUFFLE_QUIT_GPU_MODEL_DIR";
        if std::env::var_os(CHILD).is_some() {
            let model = PathBuf::from(std::env::var_os(MODEL).expect("set model directory"));
            let (_audio_tx, audio_rx) = unbounded();
            let actor = EngineActorHandle::spawn(
                audio_rx,
                Arc::new(std::sync::atomic::AtomicU64::new(0)),
                Arc::new(Mutex::new(None)),
                Box::new(|_profile| Ok(Box::new(crate::engine::whisper::WhisperEngine::new()))),
            )
            .unwrap();
            let profile = crate::engine::resolve_transcription_profile(
                Some("whisper"),
                Some("turbo"),
                Some("whisper-rs"),
            )
            .unwrap();
            actor.load_model(profile, model).unwrap();
            actor.shutdown().unwrap();
            // Intentionally bypass Rust Drop just like the app's terminal quit.
            // GGML's static Metal destructor must now find no live resources.
            std::process::exit(0);
        }
        assert!(
            std::env::var_os(MODEL).is_some(),
            "set {MODEL} to installed weights"
        );
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "pipeline::actor::tests::loaded_whisper_actor_shuts_down_before_process_exit",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "GPU cleanup child failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    fn queued_pair_calls(me: Vec<f32>, them: Vec<f32>) -> Vec<(Vec<f32>, Vec<f32>)> {
        let (tx, rx) = unbounded();
        let dropped = std::sync::atomic::AtomicU64::new(0);
        let budget = crate::audio::capture::AudioQueueBudget::new(
            crate::audio::capture::AUDIO_QUEUE_CAPACITY,
        );
        let chunk = |samples, speaker| AudioChunk {
            queue_permit: None,
            session_id: 271,
            samples,
            captured_at: Instant::now(),
            speaker: Some(speaker),
        };
        assert!(crate::audio::capture::offer_chunk_pair(
            &tx,
            chunk(me.clone(), Speaker::Me),
            chunk(them.clone(), Speaker::Them),
            &dropped,
            &budget
        ));
        tx.send(end_of_stream(271)).unwrap();
        let mock = MockEngine::new();
        let fed = mock.fed_dual_handle();
        let cell = Mutex::new(Some(mock));
        let actor = EngineActorHandle::spawn(
            rx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(move |_| Ok(Box::new(cell.lock().unwrap().take().unwrap()))),
        )
        .unwrap();
        actor
            .load_model(default_transcription_profile(), PathBuf::from("/tmp"))
            .unwrap();
        actor
            .start_session(271, diarized_config(), Box::new(|_| {}))
            .unwrap();
        actor.stop_session(Duration::from_secs(2)).unwrap();

        let calls = fed.lock().unwrap().clone();
        actor.shutdown().unwrap();
        calls
    }

    #[test]
    fn diarized_bursts_queued_before_actor_stay_aligned() {
        for frames in [1, 6, 7, 10] {
            for tail in [0, 137] {
                let me: Vec<f32> = (1..=frames * MIMI_FRAME_SIZE + tail)
                    .map(|n| n as f32)
                    .collect();
                let them: Vec<f32> = me.iter().map(|n| -*n).collect();
                let calls = queued_pair_calls(me.clone(), them.clone());
                assert_eq!(
                    calls.len(),
                    frames + usize::from(tail > 0),
                    "burst {frames} tail {tail}"
                );
                assert_eq!(
                    calls
                        .iter()
                        .flat_map(|(m, _)| m.clone())
                        .collect::<Vec<_>>(),
                    me
                );
                assert_eq!(
                    calls
                        .iter()
                        .flat_map(|(_, t)| t.clone())
                        .collect::<Vec<_>>(),
                    them
                );
            }
        }
    }

    #[test]
    fn meeting_mixer_burst_reaches_actor_with_both_lanes_exact() {
        use ringbuf::{
            HeapRb,
            traits::{Producer, Split},
        };
        let (mut mic, mic_rx) = HeapRb::<f32>::new(24000).split();
        let (mut tap, tap_rx) = HeapRb::<f32>::new(24000).split();
        let mut mixer =
            crate::audio::mixer::MeetingMixer::new(mic_rx, 24000, 1, 1.0, tap_rx, 24000, 24000);
        let len = 10 * MIMI_FRAME_SIZE + 137;
        assert_eq!(mic.push_slice(&vec![0.25; len]), len);
        assert_eq!(tap.push_slice(&vec![0.5; len]), len);
        let (me, them) = mixer.tick_split();
        assert!(me.len() >= 7 * MIMI_FRAME_SIZE);
        assert_eq!(me.len(), them.len());
        let calls = queued_pair_calls(me.clone(), them.clone());
        assert_eq!(
            calls
                .iter()
                .flat_map(|(m, _)| m.clone())
                .collect::<Vec<_>>(),
            me
        );
        assert_eq!(
            calls
                .iter()
                .flat_map(|(_, t)| t.clone())
                .collect::<Vec<_>>(),
            them
        );
    }

    #[test]
    fn atomic_pairs_survive_stop_during_reset_and_session_changes() {
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let mock = MockEngine::new().with_reset_barrier(entered_tx, release_rx);
        let fed = mock.fed_dual_handle();
        let (actor, tx) = spawn_with_mock(mock);
        let budget = crate::audio::capture::AudioQueueBudget::new(20);
        let dropped = std::sync::atomic::AtomicU64::new(0);
        for session_id in [1, 2] {
            let pending = actor
                .begin_session(session_id, diarized_config(), Box::new(|_| {}))
                .unwrap();
            entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
            let chunk = |n| AudioChunk {
                queue_permit: None,
                session_id,
                captured_at: Instant::now(),
                speaker: None,
                samples: vec![n; 7 * MIMI_FRAME_SIZE + 137],
            };
            assert!(crate::audio::capture::offer_chunk_pair(
                &tx,
                chunk(session_id as f32),
                chunk(-(session_id as f32)),
                &dropped,
                &budget
            ));
            tx.send(end_of_stream(session_id)).unwrap();
            let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
            actor
                .cmd_tx
                .send(super::EngineCommand::StopSession { reply: reply_tx })
                .unwrap();
            release_tx.send(()).unwrap();
            reply_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap();
            pending.wait(Duration::from_secs(1)).unwrap();
            // A stale pair and marker must be discarded before the next session.
            assert!(crate::audio::capture::offer_chunk_pair(
                &tx,
                chunk(99.0),
                chunk(-99.0),
                &dropped,
                &budget
            ));
            tx.send(end_of_stream(session_id)).unwrap();
        }
        let calls = fed.lock().unwrap();
        assert_eq!(calls.len(), 16);
        for (index, (me, them)) in calls.iter().enumerate() {
            let value = (index / 8 + 1) as f32;
            assert!(me.iter().all(|sample| *sample == value));
            assert!(them.iter().all(|sample| *sample == -value));
            assert_eq!(me.len(), if index % 8 == 7 { 137 } else { MIMI_FRAME_SIZE });
        }
        actor.shutdown().unwrap();
    }

    #[test]
    fn atomic_pairs_twenty_deterministic_reset_stop_orderings() {
        for schedule in 0..20 {
            let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
            let (release_tx, release_rx) = crossbeam_channel::bounded(1);
            let mock = MockEngine::new().with_reset_barrier(entered_tx, release_rx);
            let fed = mock.fed_dual_handle();
            let (actor, tx) = spawn_with_mock(mock);
            let pending = actor
                .begin_session(1, diarized_config(), Box::new(|_| {}))
                .unwrap();
            entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
            let budget = crate::audio::capture::AudioQueueBudget::new(4);
            let dropped = std::sync::atomic::AtomicU64::new(0);
            let samples: Vec<f32> = (0..10 * MIMI_FRAME_SIZE + 137).map(|i| i as f32).collect();
            let split = 1 + schedule * 997;
            let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
            let mut stop = Some(reply_tx);
            // Twenty fixed schedules combine distinct split points with stop
            // queued before first pair, between pairs, before EOS or after EOS.
            for position in 0..4 {
                if position == schedule % 4 {
                    actor
                        .cmd_tx
                        .send(super::EngineCommand::StopSession {
                            reply: stop.take().unwrap(),
                        })
                        .unwrap();
                }
                if position < 2 {
                    let range = if position == 0 {
                        0..split
                    } else {
                        split..samples.len()
                    };
                    let chunk = |values| AudioChunk {
                        queue_permit: None,
                        session_id: 1,
                        samples: values,
                        captured_at: Instant::now(),
                        speaker: None,
                    };
                    let me = samples[range].to_vec();
                    let them = me.iter().map(|v| -*v).collect();
                    assert!(crate::audio::capture::offer_chunk_pair(
                        &tx,
                        chunk(me),
                        chunk(them),
                        &dropped,
                        &budget
                    ));
                } else if position == 2 {
                    tx.send(end_of_stream(1)).unwrap();
                }
            }
            release_tx.send(()).unwrap();
            pending.wait(Duration::from_secs(1)).unwrap();
            reply_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap();
            let calls = fed.lock().unwrap();
            assert_eq!(calls.len(), 11, "schedule {schedule}");
            assert_eq!(
                calls
                    .iter()
                    .flat_map(|(me, _)| me.iter().copied())
                    .collect::<Vec<_>>(),
                samples
            );
            assert_eq!(
                calls
                    .iter()
                    .flat_map(|(_, them)| them.iter().copied())
                    .collect::<Vec<_>>(),
                samples.iter().map(|v| -*v).collect::<Vec<_>>()
            );
            drop(calls);
            actor.shutdown().unwrap();
        }
    }

    /// A non-silent chunk tagged with its source, so the mock's transcribe_dual
    /// emits a segment for that lane.
    fn audio_chunk_from(session_id: u64, speaker: Option<Speaker>) -> AudioMessage {
        AudioMessage::Chunk(AudioChunk {
            queue_permit: None,
            session_id,
            samples: vec![0.5f32; MIMI_FRAME_SIZE],
            captured_at: std::time::Instant::now(),
            speaker,
        })
    }

    #[test]
    fn engine_is_told_at_each_start_whether_the_session_is_a_dictation() {
        let mock = MockEngine::new();
        let decoding = mock.dictation_decoding_handle();
        let (actor, audio_tx) = spawn_with_mock(mock);

        for (session_id, dictation) in [(1, true), (2, false)] {
            let cfg = SessionConfig {
                dictation,
                ..session_config()
            };
            actor
                .start_session(session_id, cfg, Box::new(|_| {}))
                .expect("start session");
            audio_tx.send(end_of_stream(session_id)).unwrap();
            actor
                .stop_session(Duration::from_secs(2))
                .expect("stop session");
        }

        assert_eq!(*decoding.lock().unwrap(), [true, false]);
    }

    #[test]
    fn diarized_session_tags_segments_by_source() {
        // One batched engine (MockEngine reports supports_diarization() = true).
        let (actor, audio_tx) = spawn_with_mock(MockEngine::new());

        let (collected, cb) = collecting_callback();
        let cfg = SessionConfig {
            pipeline_config: noop_filter_config(),
            dictionary_entries: vec![],
            session_terms: vec![],
            session_corrections: vec![],
            diarize: true,
            dictation: false,
            idle_config: None,
            on_step_end: None,
        };
        actor.start_session(1, cfg, cb).expect("start diarized");

        for _ in 0..3 {
            audio_tx
                .send(audio_chunk_from(1, Some(Speaker::Me)))
                .unwrap();
            audio_tx
                .send(audio_chunk_from(1, Some(Speaker::Them)))
                .unwrap();
        }
        audio_tx.send(end_of_stream(1)).unwrap();
        actor
            .stop_session(Duration::from_secs(2))
            .expect("stop diarized");

        let segments = collected.lock().unwrap();
        assert!(
            segments
                .iter()
                .any(|s| s.speaker == Some(Speaker::Me) && s.text == "me-speaks"),
            "expected a Me segment, got: {:?}",
            segments
                .iter()
                .map(|s| (&s.text, s.speaker))
                .collect::<Vec<_>>()
        );
        assert!(
            segments
                .iter()
                .any(|s| s.speaker == Some(Speaker::Them) && s.text == "them-speaks"),
            "expected a Them segment, got: {:?}",
            segments
                .iter()
                .map(|s| (&s.text, s.speaker))
                .collect::<Vec<_>>()
        );
    }

    fn diarized_lane_chunk(speaker: Speaker) -> AudioChunk {
        AudioChunk {
            queue_permit: None,
            session_id: 1,
            samples: vec![0.5f32; MIMI_FRAME_SIZE],
            captured_at: Instant::now(),
            speaker: Some(speaker),
        }
    }

    fn step_while_ready(mode: &mut DiarizedMode, engine: &mut MockEngine) -> usize {
        let mut steps = 0;
        while mode.frame_ready(MIMI_FRAME_SIZE) {
            mode.step(engine, MIMI_FRAME_SIZE).unwrap();
            steps += 1;
        }
        steps
    }

    #[test]
    fn diarized_mode_pads_a_silent_mic_instead_of_waiting() {
        let mut mode = DiarizedMode::new();
        let mut engine = MockEngine::new();
        for _ in 0..10 {
            mode.ingest(diarized_lane_chunk(Speaker::Them));
        }
        let steps = step_while_ready(&mut mode, &mut engine);
        assert_eq!(
            steps, 10,
            "ten Them frames and no Me must produce ten dual steps, not wait forever"
        );
        assert!(mode.me_buf.is_empty());
        assert!(mode.them_buf.is_empty());
        assert_eq!(
            mode.stall_abort_message(),
            "Microphone input stopped; system audio was still arriving. \
             The recording so far was saved."
        );
    }

    #[test]
    fn diarized_mode_pads_a_silent_system_lane_instead_of_waiting() {
        let mut mode = DiarizedMode::new();
        let mut engine = MockEngine::new();
        for _ in 0..10 {
            mode.ingest(diarized_lane_chunk(Speaker::Me));
        }
        let steps = step_while_ready(&mut mode, &mut engine);
        assert_eq!(steps, 10);
        assert_eq!(
            mode.stall_abort_message(),
            "System audio stopped; the microphone was still arriving. \
             The recording so far was saved."
        );
    }

    #[test]
    fn diarized_mode_waits_out_normal_lane_jitter() {
        let mut mode = DiarizedMode::new();
        let mut engine = MockEngine::new();
        for _ in 0..DIARIZE_LAG_TOLERANCE_FRAMES {
            mode.ingest(diarized_lane_chunk(Speaker::Them));
        }
        assert!(
            !mode.frame_ready(MIMI_FRAME_SIZE),
            "a lead of {DIARIZE_LAG_TOLERANCE_FRAMES} frames is still jitter, not a dead lane"
        );
        assert_eq!(step_while_ready(&mut mode, &mut engine), 0);
        mode.ingest(diarized_lane_chunk(Speaker::Me));
        assert!(mode.frame_ready(MIMI_FRAME_SIZE));
        assert_eq!(step_while_ready(&mut mode, &mut engine), 1);
        assert_eq!(
            mode.them_buf.len(),
            DIARIZE_LAG_TOLERANCE_FRAMES.saturating_sub(1) * MIMI_FRAME_SIZE
        );
    }

    #[test]
    fn diarized_session_transcribes_system_audio_when_mic_is_silent() {
        let (actor, audio_tx) = spawn_with_mock(MockEngine::new());
        let (collected, cb) = collecting_callback();
        let cfg = SessionConfig {
            pipeline_config: noop_filter_config(),
            dictionary_entries: vec![],
            session_terms: vec![],
            session_corrections: vec![],
            diarize: true,
            dictation: false,
            idle_config: None,
            on_step_end: None,
        };
        actor.start_session(1, cfg, cb).expect("start diarized");

        for _ in 0..10 {
            audio_tx
                .send(audio_chunk_from(1, Some(Speaker::Them)))
                .unwrap();
        }
        audio_tx.send(end_of_stream(1)).unwrap();
        actor
            .stop_session(Duration::from_secs(2))
            .expect("stop diarized");

        let segments = collected.lock().unwrap();
        let them = segments
            .iter()
            .filter(|s| s.speaker == Some(Speaker::Them) && s.text == "them-speaks")
            .count();
        assert!(
            them >= 10,
            "expected at least 10 Them segments from a silent mic, got {them}: {:?}",
            segments
                .iter()
                .map(|s| (&s.text, s.speaker))
                .collect::<Vec<_>>()
        );
        assert!(
            !segments.iter().any(|s| s.speaker == Some(Speaker::Me)),
            "padded mic frames must not emit Me speech"
        );
    }

    #[test]
    fn diarized_mode_preserves_partial_buffer_when_padding_begins() {
        let mut mode = DiarizedMode::new();
        let mut engine = MockEngine::new();

        // Push a partial frame to the mic lane
        let partial_samples = MIMI_FRAME_SIZE / 2;
        mode.me_buf.extend(vec![0.5f32; partial_samples]);

        // Push enough them frames to trigger lag tolerance padding on me
        for _ in 0..DIARIZE_LAG_TOLERANCE_FRAMES + 1 {
            mode.ingest(diarized_lane_chunk(Speaker::Them));
        }

        assert!(mode.frame_ready(MIMI_FRAME_SIZE));

        mode.step(&mut engine, MIMI_FRAME_SIZE).unwrap();

        // The partial samples should have been drained and padded
        assert!(
            mode.me_buf.is_empty(),
            "partial me buffer should be completely drained"
        );
        assert_eq!(
            mode.them_buf.len(),
            DIARIZE_LAG_TOLERANCE_FRAMES * MIMI_FRAME_SIZE,
            "one them frame consumed, remaining should be left"
        );

        assert_eq!(engine.dual_calls.len(), 1);

        let (me_frame, them_frame) = &engine.dual_calls[0];
        assert_eq!(me_frame.len(), MIMI_FRAME_SIZE);
        assert_eq!(me_frame[0..partial_samples], vec![0.5f32; partial_samples]);
        assert_eq!(
            me_frame[partial_samples..],
            vec![0.0f32; MIMI_FRAME_SIZE - partial_samples]
        );

        assert_eq!(them_frame.len(), MIMI_FRAME_SIZE);
    }

    #[test]
    fn actor_processes_audio_frames() {
        let mock = MockEngine::new().with_transcribe_response(Ok(vec![seg("hello")]), 3);
        let (actor, audio_tx) = spawn_with_mock(mock);

        let (collected, cb) = collecting_callback();
        actor.start_session(1, session_config(), cb).expect("start");

        for _ in 0..3 {
            audio_tx.send(audio_chunk(1)).unwrap();
        }
        audio_tx.send(end_of_stream(1)).unwrap();

        actor
            .stop_session(Duration::from_secs(2))
            .expect("stop session");

        let segments = collected.lock().unwrap();
        assert!(
            segments.iter().any(|s| s.text == "hello"),
            "Expected at least one 'hello' segment, got: {:?}",
            segments.iter().map(|s| &s.text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn actor_start_stop_cycle() {
        let (actor, audio_tx) = spawn_with_mock(MockEngine::new());

        actor
            .start_session(1, session_config(), Box::new(|_| {}))
            .expect("start");
        audio_tx.send(audio_chunk(1)).unwrap();
        audio_tx.send(end_of_stream(1)).unwrap();

        actor
            .stop_session(Duration::from_secs(2))
            .expect("stop should complete");
    }

    #[test]
    fn actor_flush_on_stop() {
        let mock = MockEngine::new().with_flush_response(Ok(vec![seg("flushed")]));
        let (actor, audio_tx) = spawn_with_mock(mock);

        let (collected, cb) = collecting_callback();
        actor.start_session(1, session_config(), cb).expect("start");
        audio_tx.send(end_of_stream(1)).unwrap();

        actor.stop_session(Duration::from_secs(2)).expect("stop");

        let segments = collected.lock().unwrap();
        assert!(
            segments.iter().any(|s| s.text == "flushed"),
            "Expected flush segment 'flushed', got: {:?}",
            segments.iter().map(|s| &s.text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn single_mode_pair_mixes_aligned_samples_without_stretching_time() {
        for (me, them, expected) in [
            (vec![0.2, 0.4], vec![0.3, -0.1], vec![0.5, 0.3]),
            (vec![0.2], vec![0.3, 0.7], vec![0.5, 0.7]),
            (vec![0.2, 0.7], vec![0.3], vec![0.5, 0.7]),
            (vec![], vec![0.7], vec![0.7]),
            (vec![0.7], vec![], vec![0.7]),
            (vec![0.8, -0.8], vec![0.8, -0.8], vec![1.0, -1.0]),
            (vec![], vec![], vec![]),
        ] {
            let chain = crate::filter::AudioFilterChain::new(vec![]);
            let mut mode = SingleMode::new(chain, 0, 0, 24000);
            mode.ingest_pair(me, them);
            assert_eq!(mode.buffer.len(), expected.len());
            for (actual, wanted) in mode.buffer.iter().zip(expected) {
                assert!((*actual - wanted).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn finish_session_emits_salvage_after_flush_error_exactly_once() {
        let mut engine = MockEngine::new();
        for _ in 0..2 {
            engine
                .flush_responses
                .push_back(Err(crate::engine::EngineError::InferenceError(
                    "invalid reset".into(),
                )));
        }
        let mut recovered = seg("pending");
        recovered.is_final = true;
        recovered.end_time = recovered.start_time;
        engine.salvage_segments.push(recovered);
        let fed = engine.fed_dual_handle();
        let (_tx, rx) = unbounded::<AudioMessage>();
        let (collected, cb) = collecting_callback();
        let filters = Rc::new(RefCell::new(TextFilterChain::new(vec![])));
        let mut audio = super::SessionAudio::new(&rx, std::collections::VecDeque::new());
        let mut mode = DiarizedMode::new();
        let mut summary = SessionSummary::default();
        for _ in 0..2 {
            assert!(
                finish_session(
                    &mut audio,
                    &mut engine,
                    &cb,
                    None,
                    1,
                    &filters,
                    &mut mode,
                    &mut summary,
                )
                .is_err()
            );
        }
        let segments = collected.lock().unwrap();
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "pending");
        assert!(segments[0].is_final);
        assert!(fed.lock().unwrap().is_empty());
        assert!(engine.flush_responses.is_empty()); // Both flushes still failed.
    }

    #[test]
    fn actor_stop_reports_flush_failure_after_emitting_salvage() {
        let mut mock = MockEngine::new().with_flush_response(Err(
            crate::engine::EngineError::InferenceError("invalid reset".into()),
        ));
        let mut recovered = seg("salvaged");
        recovered.is_final = true;
        mock.salvage_segments.push(recovered);
        let (actor, tx) = spawn_with_mock(mock);
        let (collected, callback) = collecting_callback();
        actor.start_session(1, session_config(), callback).unwrap();
        tx.send(end_of_stream(1)).unwrap();
        let error = actor.stop_session(Duration::from_secs(2)).unwrap_err();
        assert!(error.contains("invalid reset"));
        assert_eq!(
            collected
                .lock()
                .unwrap()
                .iter()
                .map(|s| s.text.clone())
                .collect::<Vec<_>>(),
            ["salvaged"]
        );
        actor.shutdown().unwrap();
    }

    #[test]
    fn the_step_end_follows_the_segments_of_each_engine_step() {
        // SOU-084: a consumer that batches by engine step must get the end of
        // every step, including those of the final pass.
        let mut closed = seg("closed");
        closed.is_final = true;
        let mock = MockEngine::new()
            .with_transcribe_response(Ok(vec![closed, seg("opened")]), 3)
            .with_flush_response(Ok(vec![seg("flushed")]));
        let (actor, audio_tx) = spawn_with_mock(mock);

        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let segment_events = Arc::clone(&events);
        let step_events = Arc::clone(&events);
        let cfg = SessionConfig {
            on_step_end: Some(Box::new(move || {
                step_events.lock().unwrap().push("END".into());
            })),
            ..session_config()
        };
        actor
            .start_session(
                1,
                cfg,
                Box::new(move |s| segment_events.lock().unwrap().push(s.text)),
            )
            .expect("start");
        for _ in 0..3 {
            audio_tx.send(audio_chunk(1)).unwrap();
        }
        audio_tx.send(end_of_stream(1)).unwrap();
        actor.stop_session(Duration::from_secs(2)).expect("stop");

        let events = events.lock().unwrap();
        let steps: Vec<&[String]> = events
            .split(|event| event == "END")
            .filter(|step| !step.is_empty())
            .collect();
        assert_eq!(
            steps,
            [
                &["closed".to_string(), "opened".to_string()][..],
                &["closed".to_string(), "opened".to_string()][..],
                &["closed".to_string(), "opened".to_string()][..],
                &["flushed".to_string()][..],
            ],
            "{events:?}"
        );
        assert_eq!(events.last().map(String::as_str), Some("END"));
    }

    #[test]
    fn actor_drains_all_audio_sent_before_stop() {
        let mock = MockEngine::new().with_transcribe_response(Ok(vec![seg("drained")]), 5);
        let (actor, audio_tx) = spawn_with_mock(mock);

        let (collected, cb) = collecting_callback();
        actor.start_session(1, session_config(), cb).expect("start");

        // Send multiple chunks then EndOfStream, then immediately stop.
        // Stop waits for EndOfStream, so every chunk must be transcribed —
        // deterministically, without sleeps.
        for _ in 0..5 {
            audio_tx.send(audio_chunk(1)).unwrap();
        }
        audio_tx.send(end_of_stream(1)).unwrap();

        let summary = actor.stop_session(Duration::from_secs(2)).expect("stop");
        assert_eq!(summary.frames_processed, 5);

        let segments = collected.lock().unwrap();
        let drained_count = segments.iter().filter(|s| s.text == "drained").count();
        assert_eq!(
            drained_count, 5,
            "All chunks sent before EndOfStream must be transcribed"
        );
    }

    #[test]
    fn actor_stop_before_audio_waits_for_end_of_stream() {
        let mock = MockEngine::new().with_transcribe_response(Ok(vec![seg("late")]), 2);
        let (actor, audio_tx) = spawn_with_mock(mock);

        let (collected, cb) = collecting_callback();
        actor.start_session(1, session_config(), cb).expect("start");

        // Request stop on a separate thread BEFORE any audio arrives, then
        // deliver audio + EndOfStream. The stop must wait and still process it.
        let stopper = {
            let audio_tx = audio_tx.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                audio_tx.send(audio_chunk(1)).unwrap();
                audio_tx.send(audio_chunk(1)).unwrap();
                audio_tx.send(end_of_stream(1)).unwrap();
            })
        };

        let summary = actor.stop_session(Duration::from_secs(3)).expect("stop");
        stopper.join().unwrap();

        assert_eq!(summary.frames_processed, 2);
        let segments = collected.lock().unwrap();
        assert_eq!(segments.iter().filter(|s| s.text == "late").count(), 2);
    }

    /// Both markers come late to the engine. Only the first says that nothing
    /// is missing.
    #[test]
    fn the_end_is_missing_only_if_its_marker_never_reaches_the_queue() {
        for marked in [true, false] {
            let mock = MockEngine::new().with_transcribe_response(Ok(vec![seg("slow")]), 1);
            let (actor, audio_tx) = spawn_with_mock(mock);
            let slow_step: super::SegmentCallback = Box::new(|_| {
                std::thread::sleep(super::EOS_WAIT + Duration::from_millis(100));
            });
            actor
                .start_session(1, session_config(), slow_step)
                .expect("start");
            let microphone = std::thread::spawn(move || {
                // The stop is already waiting for the marker.
                std::thread::sleep(Duration::from_millis(100));
                audio_tx.send(audio_chunk(1)).unwrap();
                audio_tx
                    .send(end_of_stream(if marked { 1 } else { 9 }))
                    .unwrap();
                audio_tx
            });
            let summary = actor.stop_session(super::EOS_WAIT * 4).expect("stop");
            drop(microphone.join().unwrap());
            assert_eq!(summary.frames_processed, 1);
            assert_eq!(summary.end_marker_missing, !marked);
            assert_eq!(summary.is_complete(), marked);
        }
    }

    /// The session goes on and ends well: only the summary tells.
    #[test]
    fn a_lone_frame_the_engine_fails_on_is_in_the_summary() {
        for stopping in [false, true] {
            let mock = MockEngine::new()
                .with_transcribe_response(
                    Err(crate::engine::EngineError::InferenceError("lost".into())),
                    1,
                )
                .with_transcribe_response(Ok(vec![seg("after")]), 1);
            let (actor, audio_tx) = spawn_with_mock(mock);
            let (collected, cb) = collecting_callback();
            actor.start_session(1, session_config(), cb).expect("start");

            let (reply, stopped) = crossbeam_channel::bounded(1);
            let stop = || {
                actor
                    .cmd_tx
                    .send(super::EngineCommand::StopSession { reply })
                    .unwrap();
                // Commands are taken in order: this answer says that the stop
                // now waits for the end of the audio.
                let busy = actor.debug_transcribe(vec![]).unwrap_err();
                assert_eq!(busy, "Recording session active");
            };
            let speak = || {
                audio_tx.send(audio_chunk(1)).unwrap();
                audio_tx.send(audio_chunk(1)).unwrap();
                assert!(wait_for(
                    || !collected.lock().unwrap().is_empty(),
                    Duration::from_secs(5)
                ));
            };
            if stopping {
                stop();
                speak();
            } else {
                speak();
                stop();
            }
            audio_tx.send(end_of_stream(1)).unwrap();

            let summary = stopped
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .expect("the session ends well");
            assert_eq!(summary.failed_frames, 1, "stopping: {stopping}");
            assert!(!summary.is_complete(), "stopping: {stopping}");
            assert!(!summary.last_pass_failed);
            assert_eq!(summary.frames_processed, 2);
            let texts: Vec<_> = collected
                .lock()
                .unwrap()
                .iter()
                .map(|s| s.text.clone())
                .collect();
            assert_eq!(texts, ["after"]);
        }
    }

    #[test]
    fn actor_multiple_sessions() {
        let mock = MockEngine::new()
            .with_transcribe_response(Ok(vec![seg("s1")]), 2)
            .with_transcribe_response(Ok(vec![seg("s2")]), 2)
            .with_flush_response(Ok(vec![]))
            .with_flush_response(Ok(vec![]));
        let (actor, audio_tx) = spawn_with_mock(mock);

        // --- Session 1 ---
        let (collected1, cb1) = collecting_callback();
        actor
            .start_session(1, session_config(), cb1)
            .expect("start session 1");
        audio_tx.send(audio_chunk(1)).unwrap();
        audio_tx.send(end_of_stream(1)).unwrap();
        actor
            .stop_session(Duration::from_secs(2))
            .expect("stop session 1");

        // --- Session 2 ---
        let (collected2, cb2) = collecting_callback();
        actor
            .start_session(2, session_config(), cb2)
            .expect("start session 2");
        audio_tx.send(audio_chunk(2)).unwrap();
        audio_tx.send(end_of_stream(2)).unwrap();
        actor
            .stop_session(Duration::from_secs(2))
            .expect("stop session 2");

        assert!(
            !collected1.lock().unwrap().is_empty(),
            "Session 1 should have produced segments"
        );
        assert!(
            !collected2.lock().unwrap().is_empty(),
            "Session 2 should have produced segments"
        );
    }

    #[test]
    fn actor_ignores_stale_session_audio() {
        let mock = MockEngine::new()
            .with_transcribe_response(Ok(vec![seg("fresh")]), 3)
            .with_flush_response(Ok(vec![]));
        let (actor, audio_tx) = spawn_with_mock(mock);

        let (collected, cb) = collecting_callback();
        actor.start_session(2, session_config(), cb).expect("start");

        // Stale chunks (session_id=1), then one valid chunk (session_id=2)
        for _ in 0..3 {
            audio_tx.send(audio_chunk(1)).unwrap();
        }
        audio_tx.send(audio_chunk(2)).unwrap();
        audio_tx.send(end_of_stream(2)).unwrap();

        let summary = actor.stop_session(Duration::from_secs(2)).expect("stop");
        assert_eq!(summary.skipped_chunks, 3, "stale chunks should be counted");

        let segments = collected.lock().unwrap();
        let fresh_count = segments.iter().filter(|s| s.text == "fresh").count();
        assert_eq!(
            fresh_count, 1,
            "Expected exactly 1 segment from session-2 audio, got {fresh_count} (stale audio should be ignored)"
        );
    }

    #[test]
    fn actor_start_without_model_fails() {
        let (audio_tx, audio_rx) = unbounded::<AudioMessage>();
        let _keep = audio_tx;
        let actor = EngineActorHandle::spawn(
            audio_rx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(|_| Err("no engine in this test".into())),
        )
        .expect("spawn");

        let err = actor
            .start_session(1, session_config(), Box::new(|_| {}))
            .expect_err("start without model must fail");
        assert!(err.contains("No model loaded"), "got: {err}");
    }

    #[test]
    fn actor_aborts_after_consecutive_errors_and_recovers() {
        let mock = MockEngine::new().with_transcribe_response(
            Err(crate::engine::EngineError::InferenceError(
                "gpu lost".into(),
            )),
            super::MAX_CONSECUTIVE_FRAME_ERRORS as usize,
        );
        assert_abort_and_recovery(mock);
    }

    #[test]
    fn buffering_between_failed_inferences_does_not_clear_the_error_streak() {
        let mut mock =
            MockEngine::new().with_silence_handling(crate::engine::SilenceHandling::Continuous);
        mock.buffered_only = true;
        for _ in 0..super::MAX_CONSECUTIVE_FRAME_ERRORS {
            mock.transcribe_responses
                .extend([Ok(vec![]), Ok(vec![]), Ok(vec![])]);
            mock.transcribe_responses
                .push_back(Err(crate::engine::EngineError::InferenceError(
                    "failed step".into(),
                )));
        }
        assert_abort_and_recovery(mock);
    }

    fn assert_abort_and_recovery(mock: MockEngine) {
        let frames = mock.transcribe_responses.len();
        let (actor, audio_tx) = spawn_with_mock(mock);

        actor
            .start_session(1, session_config(), Box::new(|_| {}))
            .expect("start");
        for _ in 0..frames {
            audio_tx.send(audio_chunk(1)).unwrap();
        }
        audio_tx.send(end_of_stream(1)).unwrap();

        // Depending on timing, stop either lands after the abort (idle →
        // default summary) or while aborting (Err mentioning the abort).
        match actor.stop_session(Duration::from_secs(3)) {
            Ok(summary) => assert_eq!(summary.frames_processed, 0),
            Err(e) => assert!(e.contains("aborted"), "unexpected error: {e}"),
        }

        // The actor must remain usable: a new session starts and stops cleanly
        // (the mock's error queue is exhausted, so transcribe returns Ok).
        actor
            .start_session(2, session_config(), Box::new(|_| {}))
            .expect("recover with a new session");
        audio_tx.send(audio_chunk(2)).unwrap();
        audio_tx.send(end_of_stream(2)).unwrap();
        actor
            .stop_session(Duration::from_secs(2))
            .expect("stop recovered session");
    }

    fn planted_engine_input_capture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("capture.wav");
        std::fs::write(&path, b"audio").expect("plant capture");
        (dir, path)
    }

    #[test]
    fn engine_input_capture_is_deleted_before_the_stop_reply() {
        let (actor, audio_tx) = spawn_with_mock(MockEngine::new());
        let (_dir, path) = planted_engine_input_capture();
        actor.delete_engine_input_capture_after_sessions(path.clone());

        actor
            .start_session(1, session_config(), Box::new(|_| {}))
            .expect("start");
        assert!(path.exists(), "the capture lives while the session runs");
        audio_tx.send(audio_chunk(1)).unwrap();
        audio_tx.send(end_of_stream(1)).unwrap();
        actor.stop_session(Duration::from_secs(2)).expect("stop");

        assert!(!path.exists());
    }

    #[test]
    fn engine_input_capture_is_deleted_when_a_session_aborts() {
        let mock = MockEngine::new().with_transcribe_response(
            Err(crate::engine::EngineError::InferenceError(
                "gpu lost".into(),
            )),
            super::MAX_CONSECUTIVE_FRAME_ERRORS as usize,
        );
        let (actor, audio_tx) = spawn_with_mock(mock);
        let (_dir, path) = planted_engine_input_capture();
        actor.delete_engine_input_capture_after_sessions(path.clone());

        actor
            .start_session(1, session_config(), Box::new(|_| {}))
            .expect("start");
        for _ in 0..super::MAX_CONSECUTIVE_FRAME_ERRORS {
            audio_tx.send(audio_chunk(1)).unwrap();
        }

        assert!(wait_for(|| !path.exists(), Duration::from_secs(3)));
    }

    #[test]
    fn engine_input_capture_is_deleted_when_a_session_fails_to_start() {
        let (actor, _audio_tx) = spawn_with_mock(MockEngine::new());
        actor.unload_model().expect("unload");
        let (_dir, path) = planted_engine_input_capture();
        actor.delete_engine_input_capture_after_sessions(path.clone());

        actor
            .start_session(1, session_config(), Box::new(|_| {}))
            .expect_err("no model loaded");

        assert!(wait_for(|| !path.exists(), Duration::from_secs(3)));
    }

    #[test]
    fn engine_input_capture_is_deleted_when_the_app_quits_mid_session() {
        let (actor, _audio_tx) = spawn_with_mock(MockEngine::new());
        let (_dir, path) = planted_engine_input_capture();
        actor.delete_engine_input_capture_after_sessions(path.clone());

        actor
            .start_session(1, session_config(), Box::new(|_| {}))
            .expect("start");
        actor.shutdown().expect("shutdown");

        assert!(!path.exists());
    }

    #[test]
    fn an_actor_without_a_capture_path_deletes_nothing() {
        let (actor, audio_tx) = spawn_with_mock(MockEngine::new());
        let (_dir, path) = planted_engine_input_capture();

        actor
            .start_session(1, session_config(), Box::new(|_| {}))
            .expect("start");
        audio_tx.send(audio_chunk(1)).unwrap();
        audio_tx.send(end_of_stream(1)).unwrap();
        actor.stop_session(Duration::from_secs(2)).expect("stop");

        assert!(path.exists());
    }

    #[test]
    fn actor_stop_while_idle_is_ok() {
        let (actor, _audio_tx) = spawn_with_mock(MockEngine::new());
        actor
            .stop_session(Duration::from_secs(2))
            .expect("stop while idle should be idempotent");
    }

    /// Poll `cond` until it's true or `timeout` elapses, so idle-unload tests
    /// don't rely on a single fixed sleep racing the actor thread.
    fn wait_for(cond: impl Fn() -> bool, timeout: Duration) -> bool {
        let start = Instant::now();
        loop {
            if cond() {
                return true;
            }
            if start.elapsed() >= timeout {
                return cond();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn idle_timeout_unloads_engine_after_inactivity() {
        let mock = MockEngine::new();
        let unload_count = mock.unload_count_handle();
        // spawn_with_mock's initial load_model call already starts the idle
        // clock, so configuring a tiny timeout is enough to trigger unload.
        let (actor, _audio_tx) = spawn_with_mock(mock);

        actor.set_unload_timeout_for_test(Duration::from_millis(50));

        assert!(
            wait_for(
                || unload_count.load(Ordering::SeqCst) >= 1,
                Duration::from_secs(2)
            ),
            "engine should unload once the idle timeout elapses"
        );
    }

    #[test]
    fn idle_timeout_set_during_session_applies_after_it_ends() {
        let mock = MockEngine::new();
        let unload_count = mock.unload_count_handle();
        let (actor, audio_tx) = spawn_with_mock(mock);

        actor
            .start_session(1, session_config(), Box::new(|_| {}))
            .expect("start");
        // Sent while a session is active: must not be dropped, only deferred.
        actor.set_unload_timeout_for_test(Duration::from_millis(50));
        audio_tx.send(end_of_stream(1)).unwrap();
        actor.stop_session(Duration::from_secs(2)).expect("stop");

        assert!(
            wait_for(
                || unload_count.load(Ordering::SeqCst) >= 1,
                Duration::from_secs(2)
            ),
            "timeout set mid-session must still apply once the session ends"
        );
    }

    #[test]
    fn a_model_unloaded_during_an_error_is_reloaded_by_the_next_attempt() {
        use crate::engine::TranscriptionRuntimePhase;
        use crate::state_machine::{AppStateMachine, FailureSource, StateAction};

        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (audio_tx, audio_rx) = unbounded();
        let actor = Arc::new(
            EngineActorHandle::spawn(
                audio_rx,
                Arc::new(std::sync::atomic::AtomicU64::new(0)),
                Arc::new(Mutex::new(None)),
                Box::new(|_| Ok(Box::new(MockEngine::new()))),
            )
            .unwrap(),
        );
        let profile = default_transcription_profile();
        actor
            .load_model(profile.clone(), PathBuf::from("/tmp"))
            .unwrap();
        let (db, _dir) = crate::test_helpers::fixtures::test_db();
        let (commands, _commands_rx) = unbounded();
        let state = Arc::new(crate::state::AppState::new(
            commands,
            Arc::clone(&actor),
            Arc::new(db),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        ));
        *state.machine.lock().unwrap() = AppStateMachine::RecordingMeeting {
            profile: profile.clone(),
            session_id: 1,
            meeting_id: "fixture".into(),
        };
        actor.attach_app(Arc::clone(&state));

        actor
            .start_session(1, session_config(), Box::new(|_| {}))
            .unwrap();
        actor.set_unload_timeout_for_test(Duration::from_millis(50));
        audio_tx
            .send(AudioMessage::SessionFailed {
                session_id: 1,
                reason: "microphone lost".into(),
            })
            .unwrap();
        assert!(wait_for(
            || actor.loaded_engine_info().is_none(),
            Duration::from_secs(5)
        ));
        // The actor answers only once the idle unload has told the app.
        actor.stop_session(Duration::from_secs(5)).unwrap();

        match state.current_machine_state().unwrap() {
            AppStateMachine::Error {
                source, message, ..
            } => {
                assert_eq!(source, FailureSource::AudioCapture);
                assert_eq!(message, "microphone lost");
            }
            AppStateMachine::Idle
            | AppStateMachine::Downloading { .. }
            | AppStateMachine::Downloaded { .. }
            | AppStateMachine::Loading { .. }
            | AppStateMachine::Ready { .. }
            | AppStateMachine::RecordingDictation { .. }
            | AppStateMachine::RecordingMeeting { .. }
            | AppStateMachine::Stopping { .. }
            | AppStateMachine::TranscribingFile { .. }
            | AppStateMachine::Unloading { .. } => panic!("the failure must stay visible"),
        }

        let retried = state.apply_transition(StateAction::Recover).unwrap();
        assert_eq!(
            retried.runtime_phase(&profile, true),
            TranscriptionRuntimePhase::LoadRequired
        );
        assert!(!retried.is_model_ready());

        state
            .apply_transition(StateAction::StartLoad {
                profile: profile.clone(),
            })
            .unwrap();
        actor.set_unload_timeout(0);
        actor.load_model(profile, PathBuf::from("/tmp")).unwrap();
        assert!(
            state
                .apply_transition(StateAction::LoadComplete)
                .unwrap()
                .is_model_ready()
        );
        actor
            .start_session(2, session_config(), Box::new(|_| {}))
            .unwrap();
        audio_tx.send(end_of_stream(2)).unwrap();
        actor.stop_session(Duration::from_secs(5)).unwrap();
        actor.shutdown().unwrap();
    }

    #[test]
    fn unload_timeout_disabled_by_default_never_unloads() {
        let mock = MockEngine::new();
        let unload_count = mock.unload_count_handle();
        let (actor, _audio_tx) = spawn_with_mock(mock);

        // 0 minutes == disabled; explicit, matching the default setting.
        actor.set_unload_timeout(0);

        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            unload_count.load(Ordering::SeqCst),
            0,
            "a disabled (0 minute) timeout must never unload the model"
        );
    }

    // Idle-monitor wiring: the monitor's own behavior (signal cadence, re-arm,
    // max duration) is covered exhaustively in `pipeline::idle`'s unit tests,
    // which run on bare `Instant`s with no thread involved. These tests only
    // verify the actor accepts `idle_config` and runs a session to completion
    // without panicking. There is no `AppHandle` in these tests (`AttachApp`
    // is never sent), so the event-emission path can't be observed here.
    #[test]
    fn session_with_idle_config_runs_to_completion() {
        let mock = MockEngine::new().with_transcribe_response(Ok(vec![seg("hello")]), 3);
        let (actor, audio_tx) = spawn_with_mock(mock);

        let cfg = SessionConfig {
            idle_config: Some(super::MeetingIdleConfig {
                silence_threshold: Some(Duration::from_millis(50)),
                max_duration: None,
            }),
            ..session_config()
        };
        let (collected, cb) = collecting_callback();
        actor
            .start_session(1, cfg, cb)
            .expect("start with idle config");

        // Give the actor loop a few ticks past the silence threshold with no
        // segments arriving, then confirm it is still alive and stops cleanly.
        std::thread::sleep(Duration::from_millis(120));
        for _ in 0..3 {
            audio_tx.send(audio_chunk(1)).unwrap();
        }
        audio_tx.send(end_of_stream(1)).unwrap();

        actor
            .stop_session(Duration::from_secs(2))
            .expect("stop session with idle config");
        assert!(
            collected.lock().unwrap().iter().any(|s| s.text == "hello"),
            "session should keep transcribing normally alongside idle tracking"
        );
    }

    #[test]
    fn session_with_idle_config_and_active_speech_never_stalls() {
        // A tiny max_duration alongside a segment stream: the actor must keep
        // draining audio and stop normally even once max-duration has crossed.
        let mock = MockEngine::new().with_transcribe_response(Ok(vec![seg("hi")]), 5);
        let (actor, audio_tx) = spawn_with_mock(mock);

        let cfg = SessionConfig {
            idle_config: Some(super::MeetingIdleConfig {
                silence_threshold: None,
                max_duration: Some(Duration::from_millis(10)),
            }),
            ..session_config()
        };
        let (collected, cb) = collecting_callback();
        actor
            .start_session(1, cfg, cb)
            .expect("start with idle config");

        std::thread::sleep(Duration::from_millis(50));
        for _ in 0..5 {
            audio_tx.send(audio_chunk(1)).unwrap();
        }
        audio_tx.send(end_of_stream(1)).unwrap();

        let summary = actor
            .stop_session(Duration::from_secs(2))
            .expect("stop session with max-duration idle config");
        assert_eq!(summary.frames_processed, 5);
        assert!(collected.lock().unwrap().iter().any(|s| s.text == "hi"));
    }

    /// Test-only VAD stand-in whose speech/silence decision is toggled from
    /// outside, so the drain-window logic can be exercised deterministically
    /// without a real Silero model.
    struct ToggleVad(Arc<std::sync::atomic::AtomicBool>);

    impl crate::filter::AudioFilter for ToggleVad {
        fn kind(&self) -> crate::filter::AudioFilterKind {
            crate::filter::AudioFilterKind::SileroVad
        }
        fn process(&mut self, _audio: &[f32]) -> bool {
            self.0.load(Ordering::SeqCst)
        }
        fn reset(&mut self) {}
    }

    /// `MockEngine` defaults `tail_drained()` to false (no schedule set),
    /// matching the trait's default for engines with no such signal
    /// (Whisper, Parakeet). This also exercises the fallback: without the
    /// signal, `SingleMode` runs the full `drain_window_frames` bound.
    #[test]
    fn single_mode_drain_window_feeds_engine_then_gates() {
        use std::sync::atomic::AtomicBool;

        let chunk_size = MIMI_FRAME_SIZE;
        let make_frame = || AudioChunk {
            queue_permit: None,
            session_id: 1,
            samples: vec![0.0f32; chunk_size],
            captured_at: Instant::now(),
            speaker: None,
        };

        let speech = Arc::new(AtomicBool::new(true));
        let chain =
            crate::filter::AudioFilterChain::new(vec![Box::new(ToggleVad(Arc::clone(&speech)))]);
        let drain_window = 3;
        // Lookback disabled: this test is about the window/gating mechanics,
        // covered separately by the `single_mode_lookback_*` tests below.
        let mut mode = SingleMode::new(chain, drain_window, 0, 16000);
        let mut engine = MockEngine::new();

        // Speech: fed and counted as transcribed, not skipped.
        mode.ingest(make_frame());
        assert!(matches!(mode.step(&mut engine, chunk_size), Ok(Some(_))));

        // Speech stops: the drain window still feeds the next `drain_window`
        // frames to the engine so the emission-delayed tail word can surface.
        speech.store(false, Ordering::SeqCst);
        for i in 0..drain_window {
            mode.ingest(make_frame());
            let result = mode.step(&mut engine, chunk_size);
            assert!(
                matches!(result, Ok(Some(_))),
                "frame {i} within the drain window should still reach the engine"
            );
        }
        assert_eq!(mode.vad_drained, drain_window as u64);
        assert_eq!(mode.vad_skipped, 0);

        // Beyond the window: now genuinely gated.
        mode.ingest(make_frame());
        let result = mode.step(&mut engine, chunk_size);
        assert!(
            matches!(result, Ok(None)),
            "frame past the drain window should be VAD-gated"
        );
        assert_eq!(mode.vad_skipped, 1);

        // Speech resumes: the drain-window counter resets.
        speech.store(true, Ordering::SeqCst);
        mode.ingest(make_frame());
        assert!(matches!(mode.step(&mut engine, chunk_size), Ok(Some(_))));
    }

    #[test]
    fn continuous_engine_keeps_delayed_results_on_source_time_through_pause_and_stop() {
        use crate::engine::{SilenceHandling, TranscriptionEngine};
        use crate::filter::AudioFilterChain;
        use std::sync::atomic::AtomicBool;
        let speech = Arc::new(AtomicBool::new(true));
        let chain = AudioFilterChain::new(vec![Box::new(ToggleVad(Arc::clone(&speech)))]);
        let mut mode = SingleMode::new(chain, 3, 5, 16000);
        let mut engine = MockEngine::new().with_silence_handling(SilenceHandling::Continuous);
        let fed = engine.fed_audio_handle();
        let chunk_size = MIMI_FRAME_SIZE;
        let old_result = TranscriptionSegment {
            text: "before the pause".into(),
            start_time: 0.01,
            end_time: 0.05,
            is_final: true,
            speaker: None,
            language: None,
            confidence: None,
        };
        // Far beyond both the drain window and lookback: a final for the
        // initial utterance arrives only after a long pause.
        for frame in 0..100 {
            if frame == 1 {
                speech.store(false, Ordering::SeqCst);
            }
            if frame == 99 {
                engine
                    .transcribe_responses
                    .push_back(Ok(vec![old_result.clone()]));
            }
            mode.ingest(AudioChunk {
                queue_permit: None,
                session_id: 1,
                samples: vec![0.0; chunk_size],
                captured_at: Instant::now(),
                speaker: None,
            });
            let result = mode.step(&mut engine, chunk_size).unwrap().unwrap();
            if frame == 99 {
                assert_eq!((result[0].start_time, result[0].end_time), (0.01, 0.05));
            }
        }
        assert_eq!(fed.lock().unwrap().len(), 100 * chunk_size);
        assert_eq!(mode.vad_skipped, 0);
        assert_eq!(mode.eviction_offset_seconds, 0.0);
        assert!(mode.drain_withheld(&mut engine).unwrap().is_empty());
        assert!(mode.finish_tail(&mut engine).unwrap().is_empty());
        engine.flush_responses.push_back(Ok(vec![old_result]));
        let at_stop = engine.flush().unwrap();
        assert_eq!((at_stop[0].start_time, at_stop[0].end_time), (0.01, 0.05));
    }

    #[test]
    fn continuous_dual_engine_keeps_delayed_finals_on_both_source_clocks() {
        use crate::engine::{SilenceHandling, TranscriptionEngine};
        let mut mode = DiarizedMode::new();
        let mut engine = MockEngine::new().with_silence_handling(SilenceHandling::Continuous);
        let fed = engine.fed_dual_handle();
        let chunk_size = MIMI_FRAME_SIZE;
        let finals: Vec<_> = [Speaker::Me, Speaker::Them]
            .into_iter()
            .map(|speaker| TranscriptionSegment {
                text: format!("{speaker:?} before the pause"),
                start_time: 0.01,
                end_time: 0.05,
                is_final: true,
                speaker: Some(speaker),
                language: None,
                confidence: None,
            })
            .collect();
        for frame in 0..100 {
            if frame == 99 {
                engine
                    .dual_transcribe_responses
                    .push_back(Ok(finals.clone()));
            }
            mode.ingest_pair(vec![0.0; chunk_size], vec![0.0; chunk_size]);
            let result = mode.step(&mut engine, chunk_size).unwrap().unwrap();
            if frame == 99 {
                assert_eq!(result.len(), 2);
                for (segment, speaker) in result.iter().zip([Speaker::Me, Speaker::Them]) {
                    assert_eq!(segment.speaker, Some(speaker));
                    assert_eq!((segment.start_time, segment.end_time), (0.01, 0.05));
                }
            }
        }
        let fed = fed.lock().unwrap();
        assert_eq!(fed.len(), 100);
        assert!(
            fed.iter()
                .all(|(me, them)| me.len() == chunk_size && them.len() == chunk_size)
        );
        assert!(mode.finish_tail(&mut engine).unwrap().is_empty());
        engine.flush_responses.push_back(Ok(finals));
        for segment in engine.flush().unwrap() {
            assert_eq!((segment.start_time, segment.end_time), (0.01, 0.05));
        }
    }

    #[test]
    fn single_mode_tail_drained_signal_ends_window_early() {
        use std::sync::atomic::AtomicBool;

        let chunk_size = MIMI_FRAME_SIZE;
        let make_frame = || AudioChunk {
            queue_permit: None,
            session_id: 1,
            samples: vec![0.0f32; chunk_size],
            captured_at: Instant::now(),
            speaker: None,
        };

        let speech = Arc::new(AtomicBool::new(true));
        let chain =
            crate::filter::AudioFilterChain::new(vec![Box::new(ToggleVad(Arc::clone(&speech)))]);
        // Window is generous (5 frames); the engine reports drained after the
        // 3rd silent frame, well before the window would otherwise expire.
        let drain_window = 5;
        // Lookback disabled: this test is about the tail_drained latch,
        // covered separately by the `single_mode_lookback_*` tests below.
        let mut mode = SingleMode::new(chain, drain_window, 0, 16000);
        let mut engine = MockEngine::new().with_tail_drained_schedule([false, false, false, true]);

        // Speech: fed (consumes the first schedule slot, irrelevant while speaking).
        mode.ingest(make_frame());
        assert!(matches!(mode.step(&mut engine, chunk_size), Ok(Some(_))));

        speech.store(false, Ordering::SeqCst);

        // Silent frames 1 and 2: engine not yet drained, both still reach it.
        for i in 0..2 {
            mode.ingest(make_frame());
            assert!(
                matches!(mode.step(&mut engine, chunk_size), Ok(Some(_))),
                "silent frame {i} before the drained signal should still be fed"
            );
        }
        assert_eq!(mode.vad_drained, 2);
        assert_eq!(mode.vad_skipped, 0);

        // Silent frame 3: still fed (the engine reports drained only after
        // processing it), which is what surfaces the emission-delayed tail word.
        mode.ingest(make_frame());
        assert!(matches!(mode.step(&mut engine, chunk_size), Ok(Some(_))));
        assert_eq!(mode.vad_drained, 3);

        // Silent frame 4: the latch is now armed, so this is gated immediately,
        // two frames short of the 5-frame window.
        mode.ingest(make_frame());
        assert!(matches!(mode.step(&mut engine, chunk_size), Ok(None)));
        assert_eq!(mode.vad_skipped, 1);
        assert_eq!(mode.vad_drained, 3, "fewer frames fed than the full window");

        // Speech resumes: the drained latch resets, so a second pause drains again.
        speech.store(true, Ordering::SeqCst);
        mode.ingest(make_frame());
        assert!(matches!(mode.step(&mut engine, chunk_size), Ok(Some(_))));
    }

    /// Every other test above zeroes one knob to isolate the other
    /// (`lookback_frames = 0` for the latch tests, `drain_window_frames = 0`
    /// for the lookback tests). This is the shape that actually ships: both
    /// knobs at their production values for the Kyutai 1b model
    /// (`drain_window_frames = 13`, `lookback_frames = 4`), proving the
    /// interaction the design exists for: a frame gated because the
    /// `tail_drained` latch fired, well before the window would have expired
    /// on its own, still lands in the ring and is replayed on speech resume.
    #[test]
    fn single_mode_tail_drained_latch_gates_into_lookback_at_production_values() {
        use std::sync::atomic::AtomicBool;

        let chunk_size = MIMI_FRAME_SIZE;
        let make_frame = || AudioChunk {
            queue_permit: None,
            session_id: 1,
            samples: vec![0.0f32; chunk_size],
            captured_at: Instant::now(),
            speaker: None,
        };

        let speech = Arc::new(AtomicBool::new(true));
        let chain =
            crate::filter::AudioFilterChain::new(vec![Box::new(ToggleVad(Arc::clone(&speech)))]);
        let drain_window_frames = 13;
        let lookback_frames = 4;
        let mut mode = SingleMode::new(chain, drain_window_frames, lookback_frames, 16000);
        // Reports drained after the 3rd silent frame, far short of the
        // 13-frame window.
        let mut engine = MockEngine::new().with_tail_drained_schedule([false, false, false, true]);

        mode.ingest(make_frame());
        mode.step(&mut engine, chunk_size).unwrap();

        speech.store(false, Ordering::SeqCst);
        for _ in 0..3 {
            mode.ingest(make_frame());
            assert!(matches!(mode.step(&mut engine, chunk_size), Ok(Some(_))));
        }
        assert!(
            mode.tail_drained,
            "latch should have armed on the 3rd silent frame"
        );
        assert_eq!(mode.vad_drained, 3);

        // The 4th silent frame is gated by the latch, not by the window:
        // only 4 of the 13 window frames have elapsed at this point.
        mode.ingest(make_frame());
        assert!(matches!(mode.step(&mut engine, chunk_size), Ok(None)));
        assert_eq!(mode.frames_since_speech, 4);
        assert!(
            mode.frames_since_speech < mode.drain_window_frames,
            "gated well before the window would have expired on its own"
        );
        assert_eq!(
            mode.lookback.len(),
            1,
            "the latch-gated frame must land in the ring, not be dropped"
        );

        // Speech resumes: the ring replays the latch-gated frame instead of
        // losing it.
        speech.store(true, Ordering::SeqCst);
        mode.ingest(make_frame());
        mode.step(&mut engine, chunk_size).unwrap();
        assert_eq!(mode.vad_replayed, 1);
        assert!(mode.lookback.is_empty());
    }

    #[test]
    fn vad_hold_frames_covers_lookback_for_kyutai_and_batch() {
        // Kyutai: 1920 @ 24 kHz = 80 ms → 0.3 s ≈ 4 frames.
        let kyutai = super::vad_hold_frames(super::VAD_LOOKBACK_SECONDS, 24_000, 1_920);
        assert_eq!(kyutai, 4);
        assert!((kyutai as f64) * (1_920.0 / 24_000.0) >= super::VAD_LOOKBACK_SECONDS);

        // Whisper/Parakeet: 80_000 @ 16 kHz = 5 s. One frame covers 0.3 s
        // but the ring is 5 s, not 0.3 s — point 2 of SOU-067.
        let batch = super::vad_hold_frames(super::VAD_LOOKBACK_SECONDS, 16_000, 80_000);
        assert_eq!(batch, 1);
        assert!((batch as f64) * (80_000.0 / 16_000.0) >= super::VAD_LOOKBACK_SECONDS);
        assert_eq!(
            super::vad_hold_frames(0.5, 16_000, 80_000),
            1,
            "0.5 s drain on a 5 s chunk is still one frame"
        );
        for engine in [
            Box::new(crate::engine::whisper::WhisperEngine::new())
                as Box<dyn crate::engine::TranscriptionEngine>,
            Box::new(crate::engine::parakeet::ParakeetEngine::new()),
            Box::new(crate::engine::cohere::CohereEngine::new()),
        ] {
            let req = engine.audio_requirements();
            let frames = super::vad_hold_frames(
                engine.minimum_vad_hold_seconds(),
                req.sample_rate_hz,
                req.chunk_size_samples,
            );
            assert_eq!(frames, 50);
            assert_eq!(
                frames as u32 * req.chunk_size_samples,
                80_000,
                "preview delivery must not shrink VAD retention"
            );
        }
    }

    #[test]
    fn single_mode_lookback_replays_gated_frames_before_speech_resumes() {
        use std::sync::atomic::AtomicBool;

        let chunk_size = MIMI_FRAME_SIZE;
        let make_frame = || AudioChunk {
            queue_permit: None,
            session_id: 1,
            samples: vec![0.0f32; chunk_size],
            captured_at: Instant::now(),
            speaker: None,
        };

        let speech = Arc::new(AtomicBool::new(true));
        let chain =
            crate::filter::AudioFilterChain::new(vec![Box::new(ToggleVad(Arc::clone(&speech)))]);
        // No drain window: a silent frame is gated (buffered in the lookback
        // ring) the instant speech stops, isolating the lookback behavior.
        let mut mode = SingleMode::new(chain, 0, 4, 16000);
        let mut engine = MockEngine::new();
        engine
            .transcribe_responses
            .push_back(Ok(vec![seg("initial")]));
        engine
            .transcribe_responses
            .push_back(Ok(vec![seg("gated1")]));
        engine
            .transcribe_responses
            .push_back(Ok(vec![seg("gated2")]));
        engine
            .transcribe_responses
            .push_back(Ok(vec![seg("resumed")]));

        // Speech: fed normally.
        mode.ingest(make_frame());
        let result = mode.step(&mut engine, chunk_size).unwrap().unwrap();
        assert_eq!(result[0].text, "initial");

        // Speech stops: both frames are gated (buffered, not fed).
        speech.store(false, Ordering::SeqCst);
        mode.ingest(make_frame());
        assert!(matches!(mode.step(&mut engine, chunk_size), Ok(None)));
        mode.ingest(make_frame());
        assert!(matches!(mode.step(&mut engine, chunk_size), Ok(None)));
        assert_eq!(mode.lookback.len(), 2);

        // Speech resumes: the two gated frames are replayed, in order, ahead
        // of the frame that resumed speech, and none of their segments are lost.
        speech.store(true, Ordering::SeqCst);
        mode.ingest(make_frame());
        let result = mode.step(&mut engine, chunk_size).unwrap().unwrap();
        let texts: Vec<&str> = result.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["gated1", "gated2", "resumed"]);
        assert_eq!(mode.vad_replayed, 2);
        assert!(mode.lookback.is_empty());
    }

    #[test]
    fn single_mode_lookback_is_bounded() {
        use std::sync::atomic::AtomicBool;

        let chunk_size = MIMI_FRAME_SIZE;
        let make_frame = || AudioChunk {
            queue_permit: None,
            session_id: 1,
            samples: vec![0.0f32; chunk_size],
            captured_at: Instant::now(),
            speaker: None,
        };

        let speech = Arc::new(AtomicBool::new(true));
        let chain =
            crate::filter::AudioFilterChain::new(vec![Box::new(ToggleVad(Arc::clone(&speech)))]);
        let mut mode = SingleMode::new(chain, 0, 2, 16000);
        let mut engine = MockEngine::new();

        mode.ingest(make_frame());
        mode.step(&mut engine, chunk_size).unwrap();

        // Gate 3 frames into a ring that only holds 2: the oldest is evicted.
        speech.store(false, Ordering::SeqCst);
        for _ in 0..3 {
            mode.ingest(make_frame());
            assert!(matches!(mode.step(&mut engine, chunk_size), Ok(None)));
        }
        assert_eq!(mode.lookback.len(), 2, "ring must not grow past its bound");

        // Only the 2 retained frames are replayed, not the evicted one.
        speech.store(true, Ordering::SeqCst);
        mode.ingest(make_frame());
        mode.step(&mut engine, chunk_size).unwrap();
        assert_eq!(mode.vad_replayed, 2);
    }

    #[test]
    fn single_mode_lookback_does_not_double_feed() {
        use std::sync::atomic::AtomicBool;

        let chunk_size = MIMI_FRAME_SIZE;
        let make_frame = || AudioChunk {
            queue_permit: None,
            session_id: 1,
            samples: vec![0.0f32; chunk_size],
            captured_at: Instant::now(),
            speaker: None,
        };

        let speech = Arc::new(AtomicBool::new(true));
        let chain =
            crate::filter::AudioFilterChain::new(vec![Box::new(ToggleVad(Arc::clone(&speech)))]);
        let mut mode = SingleMode::new(chain, 0, 4, 16000);
        let mut engine = MockEngine::new();

        mode.ingest(make_frame());
        mode.step(&mut engine, chunk_size).unwrap();

        speech.store(false, Ordering::SeqCst);
        mode.ingest(make_frame());
        mode.step(&mut engine, chunk_size).unwrap();
        mode.ingest(make_frame());
        mode.step(&mut engine, chunk_size).unwrap();

        speech.store(true, Ordering::SeqCst);
        mode.ingest(make_frame());
        mode.step(&mut engine, chunk_size).unwrap();
        assert_eq!(mode.vad_replayed, 2);
        assert!(mode.lookback.is_empty());

        // A further speech frame must not replay anything: the ring was
        // already cleared, so nothing sits behind it to be fed twice.
        mode.ingest(make_frame());
        mode.step(&mut engine, chunk_size).unwrap();
        assert_eq!(
            mode.vad_replayed, 2,
            "already-replayed frames must not be fed again"
        );
    }

    #[test]
    fn single_mode_finish_tail_leaves_the_ring_to_drain_withheld() {
        use std::sync::atomic::AtomicBool;

        let chunk_size = MIMI_FRAME_SIZE;
        let make_frame = || AudioChunk {
            queue_permit: None,
            session_id: 1,
            samples: vec![0.0f32; chunk_size],
            captured_at: Instant::now(),
            speaker: None,
        };

        let speech = Arc::new(AtomicBool::new(true));
        let chain =
            crate::filter::AudioFilterChain::new(vec![Box::new(ToggleVad(Arc::clone(&speech)))]);
        let mut mode = SingleMode::new(chain, 0, 4, 16000);
        let mut engine = MockEngine::new();
        engine
            .transcribe_responses
            .push_back(Ok(vec![seg("initial")]));

        mode.ingest(make_frame());
        mode.step(&mut engine, chunk_size).unwrap();

        // Gated at session end: does not call the engine at all (that is the
        // whole point of withholding it), so it consumes no queued response
        // here. It is replayed later, on demand, by drain_withheld.
        speech.store(false, Ordering::SeqCst);
        mode.ingest(make_frame());
        assert!(matches!(mode.step(&mut engine, chunk_size), Ok(None)));
        assert_eq!(mode.lookback.len(), 1);

        // A partial tail (less than a full frame) left over at session end.
        mode.ingest(AudioChunk {
            queue_permit: None,
            session_id: 1,
            samples: vec![0.0f32; chunk_size / 2],
            captured_at: Instant::now(),
            speaker: None,
        });
        engine.transcribe_responses.push_back(Ok(vec![seg("tail")]));

        // finish_tail only feeds the partial buffer; the ring is
        // drain_withheld's job.
        let tail_segments = mode.finish_tail(&mut engine).unwrap();
        let tail_texts: Vec<&str> = tail_segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(tail_texts, ["tail"]);
        assert_eq!(
            mode.lookback.len(),
            1,
            "finish_tail must not touch the ring"
        );

        // drain_withheld is what actually drains it.
        engine
            .transcribe_responses
            .push_back(Ok(vec![seg("gated")]));
        let withheld_segments = mode.drain_withheld(&mut engine).unwrap();
        let withheld_texts: Vec<&str> = withheld_segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(withheld_texts, ["gated"]);
        assert!(mode.lookback.is_empty());
    }

    /// The end of a session with audio in each of the places a stop can leave
    /// some, which the engine is given in the order of `responses`: withheld,
    /// buffered, less than a frame. Returns the words heard.
    fn finish_with_audio_left(
        responses: [Result<&str, &str>; 3],
    ) -> (Result<SessionSummary, String>, Vec<String>) {
        use std::sync::atomic::AtomicBool;

        let chunk_size = MIMI_FRAME_SIZE;
        let make_chunk = |samples: usize| AudioChunk {
            queue_permit: None,
            session_id: 1,
            samples: vec![0.0f32; samples],
            captured_at: Instant::now(),
            speaker: None,
        };

        // Gate one frame during the live loop: it becomes older audio sitting
        // in the lookback ring, withheld from the engine.
        let speech = Arc::new(AtomicBool::new(false));
        let chain =
            crate::filter::AudioFilterChain::new(vec![Box::new(ToggleVad(Arc::clone(&speech)))]);
        let mut mode = SingleMode::new(chain, 0, 4, 16000);
        let mut engine = MockEngine::new();
        engine
            .transcribe_responses
            .extend(responses.map(|response| {
                response
                    .map(|text| vec![seg(text)])
                    .map_err(|error| crate::engine::EngineError::InferenceError(error.into()))
            }));

        mode.ingest(make_chunk(chunk_size));
        assert!(matches!(mode.step(&mut engine, chunk_size), Ok(None)));
        assert_eq!(mode.lookback.len(), 1);

        // Audio that arrived but was never stepped before stop: a full frame
        // (for the finish_frame loop) plus a partial tail. Both are newer
        // than the gated frame above.
        mode.ingest(make_chunk(chunk_size));
        mode.ingest(make_chunk(chunk_size / 2));

        let (_audio_tx, audio_rx) = unbounded::<AudioMessage>();
        let (collected, cb) = collecting_callback();
        let text_filters = Rc::new(RefCell::new(TextFilterChain::new(vec![])));
        let mut summary = SessionSummary::default();

        let mut audio = super::SessionAudio::new(&audio_rx, std::collections::VecDeque::new());
        let finished = finish_session(
            &mut audio,
            &mut engine,
            &cb,
            None,
            1,
            &text_filters,
            &mut mode,
            &mut summary,
        );

        let texts = collected
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.text.clone())
            .collect();
        (
            finished.map(|()| summary).map_err(|(_, error)| error),
            texts,
        )
    }

    #[test]
    fn finish_session_drains_withheld_audio_before_buffered_frames() {
        let (finished, texts) =
            finish_with_audio_left([Ok("withheld"), Ok("buffered"), Ok("tail")]);
        assert!(!finished.unwrap().last_pass_failed);
        assert_eq!(
            texts,
            ["withheld", "buffered", "tail"],
            "withheld audio from the lookback ring must reach the engine \
             before newer buffered audio, not after it"
        );
    }

    /// The session still ends well: only the summary tells.
    #[test]
    fn a_failure_on_any_audio_left_at_the_stop_is_in_the_summary() {
        for (place, responses, heard) in [
            (
                "withheld",
                [Err("lost"), Ok("buffered"), Ok("tail")],
                ["buffered", "tail"],
            ),
            (
                "buffered",
                [Ok("withheld"), Err("lost"), Ok("tail")],
                ["withheld", "tail"],
            ),
            (
                "less than a frame",
                [Ok("withheld"), Ok("buffered"), Err("lost")],
                ["withheld", "buffered"],
            ),
        ] {
            let (finished, texts) = finish_with_audio_left(responses);
            assert!(finished.unwrap().last_pass_failed, "{place}");
            assert_eq!(texts, heard, "{place}");
        }
    }

    #[test]
    fn start_session_skips_reset_when_prewarmed_and_resets_on_mode_change() {
        let mock = MockEngine::new();
        let reset_count = mock.reset_state_count_handle();
        let (actor, audio_tx) = spawn_with_mock(mock);

        // load_model alone builds fresh single-stream state; no reset needed yet.
        assert_eq!(reset_count.load(Ordering::SeqCst), 0);

        actor
            .start_session(1, session_config(), Box::new(|_| {}))
            .expect("start dictation 1");
        assert_eq!(
            reset_count.load(Ordering::SeqCst),
            0,
            "pre-warmed single-stream state must skip reset_state on start"
        );
        audio_tx.send(end_of_stream(1)).unwrap();
        actor.stop_session(Duration::from_secs(2)).expect("stop 1");

        // The idle pre-warm runs on the actor thread AFTER the stop reply
        // (so it never adds to stop latency), so poll for it instead of
        // asserting immediately.
        assert!(
            wait_for(
                || reset_count.load(Ordering::SeqCst) >= 1,
                Duration::from_secs(2)
            ),
            "session end should pre-warm single-stream state"
        );

        actor
            .start_session(2, session_config(), Box::new(|_| {}))
            .expect("start dictation 2");
        assert_eq!(
            reset_count.load(Ordering::SeqCst),
            1,
            "second dictation start should reuse the pre-warmed state"
        );
        audio_tx.send(end_of_stream(2)).unwrap();
        actor.stop_session(Duration::from_secs(2)).expect("stop 2");
        assert!(
            wait_for(
                || reset_count.load(Ordering::SeqCst) >= 2,
                Duration::from_secs(2)
            ),
            "second session end should pre-warm again"
        );

        // A diarized start after a single-stream pre-warm must still pay the reset.
        let diarized_cfg = SessionConfig {
            diarize: true,
            ..session_config()
        };
        actor
            .start_session(3, diarized_cfg, Box::new(|_| {}))
            .expect("start diarized");
        assert_eq!(
            reset_count.load(Ordering::SeqCst),
            3,
            "diarize mode change must pay the reset even when pre-warmed"
        );
        audio_tx.send(end_of_stream(3)).unwrap();
        actor
            .stop_session(Duration::from_secs(2))
            .expect("stop diarized");
        assert!(
            wait_for(
                || reset_count.load(Ordering::SeqCst) >= 4,
                Duration::from_secs(2)
            ),
            "post-session pre-warm resets back to single-stream"
        );
    }

    #[test]
    fn queued_start_after_stop_skips_the_idle_prewarm() {
        let mock = MockEngine::new();
        let reset_count = mock.reset_state_count_handle();
        let (actor, audio_tx) = spawn_with_mock(mock);

        actor
            .start_session(1, session_config(), Box::new(|_| {}))
            .expect("start dictation");
        assert_eq!(reset_count.load(Ordering::SeqCst), 0);

        // Let the session consume its EndOfStream first, so the stop below
        // finishes on the first command check instead of waiting for EOS
        // (a waiting session would answer the queued start "busy").
        audio_tx.send(end_of_stream(1)).unwrap();
        assert!(
            wait_for(|| audio_tx.is_empty(), Duration::from_secs(2)),
            "session should drain its EndOfStream"
        );

        // Stop and the next start are both queued before the actor handles
        // the stop, like a hotkey pressed right after the previous dictation.
        let (stop_reply, stop_rx) =
            crossbeam_channel::bounded::<Result<super::SessionSummary, String>>(1);
        actor
            .cmd_tx
            .send(super::EngineCommand::StopSession { reply: stop_reply })
            .unwrap();
        let diarized_cfg = SessionConfig {
            diarize: true,
            ..session_config()
        };
        let pending = actor
            .begin_session(2, diarized_cfg, Box::new(|_| {}))
            .expect("queue diarized start");
        stop_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("stop reply")
            .expect("stop ok");
        pending
            .wait(Duration::from_secs(2))
            .expect("diarized start");

        // Only the start's own reset ran: the pre-warm (which would have
        // been a second reset here) must not delay a start already queued.
        assert_eq!(
            reset_count.load(Ordering::SeqCst),
            1,
            "a queued start must not wait behind the idle pre-warm"
        );
        audio_tx.send(end_of_stream(2)).unwrap();
        actor.stop_session(Duration::from_secs(2)).expect("stop 2");
    }

    // Driving the stall-recovery ladder end to end through `run_session_loop`
    // would need `SessionHealth` to observe ~35s of continuous real elapsed
    // time (5s STALL_THRESHOLD + 30s RESET_AFTER), since it reads
    // `Instant::now()` internally with no seam for a fake clock. That is
    // impractical for a unit test, so this instead calls the extracted
    // `attempt_stall_recovery_reset` directly: it is exactly the code
    // `run_session_loop` runs once `StallRecovery` (already unit tested
    // against synthetic `Instant`s in `pipeline::health`) decides to reset,
    // so this covers the actual wiring bug this ticket is about: that stall
    // recovery calls the timeline-preserving reset, not the plain one.
    #[test]
    fn stall_recovery_reset_calls_the_timeline_preserving_variant() {
        let mut mock = MockEngine::new();
        let reset_count = mock.reset_state_count_handle();
        let preserving_count = mock.reset_state_preserving_count_handle();

        attempt_stall_recovery_reset(&mut mock, 1);

        assert_eq!(
            preserving_count.load(Ordering::SeqCst),
            1,
            "stall recovery must call reset_state_preserving_timeline"
        );
        assert_eq!(
            reset_count.load(Ordering::SeqCst),
            0,
            "stall recovery must not call the plain reset_state, which rewinds the timeline"
        );
    }

    struct MockVadFilter {
        call_count: usize,
    }
    impl crate::filter::AudioFilter for MockVadFilter {
        fn kind(&self) -> crate::filter::AudioFilterKind {
            crate::filter::AudioFilterKind::SileroVad
        }
        fn process(&mut self, _audio: &[f32]) -> bool {
            self.call_count += 1;
            self.call_count == 1
        }
        fn reset(&mut self) {
            self.call_count = 0;
        }
    }

    #[test]
    fn single_mode_vad_aggregation_test_sou_067() {
        let chunk_size = MIMI_FRAME_SIZE;
        let chain =
            crate::filter::AudioFilterChain::new(vec![Box::new(MockVadFilter { call_count: 0 })]);
        let mut mode = SingleMode::new(chain, 0, 4, 16000);
        let mut engine = MockEngine::new();
        engine
            .transcribe_responses
            .push_back(Ok(vec![seg("speech")]));

        mode.ingest(AudioChunk {
            queue_permit: None,
            session_id: 1,
            samples: vec![0.0f32; chunk_size],
            captured_at: Instant::now(),
            speaker: None,
        });

        let segments = mode.step(&mut engine, chunk_size).unwrap();
        assert!(segments.is_some());
        assert_eq!(segments.unwrap()[0].text, "speech");
    }

    /// The noise of a room can hide a pause from the window cutter. A word said
    /// before it must be final before the gate closes: from then on the silence
    /// that is dropped is added to the time of whatever comes out.
    #[test]
    fn a_word_said_before_a_long_noisy_pause_keeps_its_time() {
        use crate::engine::TranscriptionEngine;
        use crate::engine::mock::BatchSourceDecoder;

        let tone = |amplitude: f32| -> Vec<f32> {
            (0..1600)
                .map(|i| (i as f32 * 0.4).sin() * amplitude)
                .collect()
        };
        let word = tone(0.03);
        let noise = [&tone(0.003)[..800], &tone(0.01)[..800]].concat();
        for engine in [
            Box::new(crate::engine::whisper::WhisperEngine::new()) as Box<dyn TranscriptionEngine>,
            Box::new(crate::engine::parakeet::ParakeetEngine::new()),
            Box::new(crate::engine::cohere::CohereEngine::new()),
        ] {
            let speech = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let chain = crate::filter::AudioFilterChain::new(vec![Box::new(ToggleVad(
                Arc::clone(&speech),
            ))]);
            let mut mode = SingleMode::for_engine(chain, engine.as_ref());
            let mut decoder = BatchSourceDecoder::mono(Instant::now());
            decoder.set_preview_enabled(false);
            let mut finals = Vec::new();
            for (frames, said, samples) in
                [(10, true, &word), (600, false, &noise), (70, true, &word)]
            {
                speech.store(said, Ordering::SeqCst);
                for _ in 0..frames {
                    mode.ingest(AudioChunk {
                        queue_permit: None,
                        session_id: 1,
                        samples: samples.clone(),
                        captured_at: Instant::now(),
                        speaker: None,
                    });
                    finals.extend(mode.step(&mut decoder, 1600).unwrap().unwrap_or_default());
                }
            }
            assert!(mode.vad_evicted > 0, "the pause outlasts what is replayed");
            assert_eq!(finals[0].start_time, 0.0);
        }
    }

    #[test]
    fn single_mode_eviction_offsets_emitted_segments() {
        let chunk_size = 16000 * 5;
        let sample_rate = 16000;

        let speech = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let chain =
            crate::filter::AudioFilterChain::new(vec![Box::new(ToggleVad(Arc::clone(&speech)))]);

        let mut mode = SingleMode::new(chain, 0, 1, sample_rate);
        let mut engine = MockEngine::new();

        let make_frame = || AudioChunk {
            queue_permit: None,
            session_id: 1,
            samples: vec![0.0f32; chunk_size],
            captured_at: Instant::now(),
            speaker: None,
        };

        mode.ingest(make_frame());
        assert!(matches!(mode.step(&mut engine, chunk_size), Ok(None)));
        assert_eq!(mode.vad_skipped, 1);
        assert_eq!(mode.vad_evicted, 0);

        mode.ingest(make_frame());
        assert!(matches!(mode.step(&mut engine, chunk_size), Ok(None)));
        assert_eq!(mode.vad_skipped, 2);
        assert_eq!(mode.vad_evicted, 1);
        assert_eq!(mode.eviction_offset_seconds, 5.0);

        speech.store(true, Ordering::SeqCst);

        let mut replayed = seg("replayed");
        replayed.start_time = 1.0;
        replayed.end_time = 2.0;
        engine.transcribe_responses.push_back(Ok(vec![replayed]));

        let mut live = seg("live");
        live.start_time = 5.0;
        live.end_time = 6.0;
        engine.transcribe_responses.push_back(Ok(vec![live]));

        mode.ingest(make_frame());
        let segments = mode.step(&mut engine, chunk_size).unwrap().unwrap();

        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].text, "replayed");
        assert_eq!(segments[0].start_time, 6.0);
        assert_eq!(segments[0].end_time, 7.0);

        assert_eq!(segments[1].text, "live");
        assert_eq!(segments[1].start_time, 10.0);
        assert_eq!(segments[1].end_time, 11.0);
    }

    // ---- SOU-260: capture from the click, buffered through the engine start ----

    /// A chunk whose samples are the sequence numbers `first+1 ..= first+len`
    /// (never 0, so zero padding can't pass for audio), signed per lane.
    fn numbered_chunk(
        session_id: u64,
        first: usize,
        len: usize,
        speaker: Option<Speaker>,
    ) -> AudioMessage {
        let sign = if speaker == Some(Speaker::Them) {
            -1.0
        } else {
            1.0
        };
        AudioMessage::Chunk(AudioChunk {
            queue_permit: None,
            session_id,
            samples: (first..first + len)
                .map(|i| sign * (i + 1) as f32)
                .collect(),
            captured_at: Instant::now(),
            speaker,
        })
    }

    fn numbered(len: usize) -> Vec<f32> {
        (0..len).map(|i| (i + 1) as f32).collect()
    }

    /// Chunk size of a 20 ms meeting tick at 24 kHz, not a divisor of the
    /// engine frame, so frames straddle chunks and the handoff.
    const TICK: usize = 480;
    const RESET: Duration = Duration::from_millis(300);

    fn diarized_config() -> SessionConfig {
        SessionConfig {
            diarize: true,
            ..session_config()
        }
    }

    #[test]
    fn audio_captured_during_the_engine_reset_reaches_the_engine_sample_exact() {
        let mock = MockEngine::new().with_reset_delay(RESET);
        let fed = mock.fed_audio_handle();
        let (actor, audio_tx) = spawn_with_mock(mock);
        // The freshly loaded engine is pre-warmed for dictation; make this
        // start pay a real reset, like a start right after a meeting does.
        actor.debug_transcribe(Vec::new()).expect("stale the state");
        fed.lock().unwrap().clear();

        // Leftovers of an earlier session are still queued: never fed.
        audio_tx.send(numbered_chunk(1, 0, TICK, None)).unwrap();
        audio_tx.send(end_of_stream(1)).unwrap();

        let (_collected, cb) = collecting_callback();
        let pending = actor.begin_session(2, session_config(), cb).expect("begin");
        // Capture starts right away: these land while the engine resets.
        let buffered = 25;
        for n in 0..buffered {
            audio_tx
                .send(numbered_chunk(2, n * TICK, TICK, None))
                .unwrap();
        }
        let started = Instant::now();
        pending.wait(Duration::from_secs(5)).expect("engine ready");
        assert!(
            started.elapsed() >= RESET / 2,
            "the chunks above were queued before the engine was ready"
        );
        // Live audio after the handoff, then the stop.
        let total = 50;
        for n in buffered..total {
            audio_tx
                .send(numbered_chunk(2, n * TICK, TICK, None))
                .unwrap();
        }
        audio_tx.send(end_of_stream(2)).unwrap();
        actor.stop_session(Duration::from_secs(5)).expect("stop");

        assert_eq!(
            *fed.lock().unwrap(),
            numbered(total * TICK),
            "every sample exactly once, in capture order, across the handoff"
        );
    }

    #[test]
    fn a_timed_out_start_never_becomes_an_orphaned_active_session() {
        let mock = MockEngine::new().with_reset_delay(RESET);
        let (actor, audio_tx) = spawn_with_mock(mock);
        let (_first_collected, first_callback) = collecting_callback();

        let first = actor
            .begin_session(1, diarized_config(), first_callback)
            .expect("begin first session");
        assert_eq!(
            first
                .wait(Duration::from_millis(25))
                .expect_err("the deliberately slow reset must outlive the caller"),
            "Engine actor reply timeout"
        );

        // Queue the next start while the actor is still finishing the reset.
        // It must return to the command loop and accept this command instead
        // of entering an ownerless session loop first.
        let (_second_collected, second_callback) = collecting_callback();
        let second = actor
            .begin_session(2, diarized_config(), second_callback)
            .expect("begin second session")
            .wait(Duration::from_secs(2));

        // Keep both the pre-fix failure and the fixed path bounded so a
        // failing assertion cannot leave the actor thread parked in-session.
        let active_session_id = if second.is_ok() { 2 } else { 1 };
        audio_tx.send(end_of_stream(active_session_id)).unwrap();
        actor
            .stop_session(Duration::from_secs(2))
            .expect("stop whichever session became active");

        assert!(
            second.is_ok(),
            "the timed-out start became an orphan and rejected the next start: {second:?}"
        );
    }

    #[test]
    fn a_retained_start_reply_does_not_block_an_early_stop() {
        let mock = MockEngine::new().with_reset_delay(RESET);
        let (actor, audio_tx) = spawn_with_mock(mock);
        let (_collected, callback) = collecting_callback();

        let pending = actor
            .begin_session(1, diarized_config(), callback)
            .expect("begin session");
        audio_tx.send(end_of_stream(1)).unwrap();

        // Deliberately retain `pending` without receiving its reply. Once the
        // reset finishes, the actor must still enter its command loop and
        // process this stop instead of blocking on reply delivery.
        actor
            .stop_session(Duration::from_secs(2))
            .expect("stop while start reply remains buffered");
        pending
            .wait(Duration::from_secs(1))
            .expect("the retained start result remains available");
    }

    #[test]
    fn both_lanes_captured_during_the_reset_stay_aligned_from_the_first_sample() {
        let mock = MockEngine::new().with_reset_delay(RESET);
        let fed = mock.fed_dual_handle();
        let (actor, audio_tx) = spawn_with_mock(mock);

        let (_collected, cb) = collecting_callback();
        let pending = actor
            .begin_session(1, diarized_config(), cb)
            .expect("begin");
        let ticks = 40;
        for n in 0..ticks {
            if n == ticks / 2 {
                pending_wait_once(&pending);
            }
            audio_tx
                .send(numbered_chunk(1, n * TICK, TICK, Some(Speaker::Me)))
                .unwrap();
            audio_tx
                .send(numbered_chunk(1, n * TICK, TICK, Some(Speaker::Them)))
                .unwrap();
        }
        audio_tx.send(end_of_stream(1)).unwrap();
        drop(pending);
        actor.stop_session(Duration::from_secs(5)).expect("stop");

        let pairs = fed.lock().unwrap();
        let me: Vec<f32> = pairs.iter().flat_map(|(me, _)| me.clone()).collect();
        let them: Vec<f32> = pairs.iter().flat_map(|(_, them)| them.clone()).collect();
        assert_eq!(me, numbered(ticks * TICK));
        assert_eq!(
            them,
            numbered(ticks * TICK)
                .iter()
                .map(|s| -s)
                .collect::<Vec<_>>()
        );
        for (me, them) in pairs.iter() {
            assert_eq!(me.len(), them.len());
            assert!(
                me.iter().zip(them).all(|(m, t)| *m == -*t),
                "each engine frame pairs the same instant on both lanes, so \
                 Me and Them timestamps share one origin: the first sample"
            );
        }
    }

    /// Waits on the reply without consuming it: the test only needs to know
    /// the engine is ready before it sends the second half.
    fn pending_wait_once(pending: &super::PendingSessionStart) {
        let reply = pending
            .reply
            .recv_timeout(Duration::from_secs(5))
            .expect("engine ready");
        assert!(reply.is_ok());
    }

    #[test]
    fn a_stop_during_the_start_transcribes_what_was_captured_without_waiting_out_eos() {
        let mock = MockEngine::new().with_reset_delay(RESET);
        let fed = mock.fed_dual_handle();
        let (actor, audio_tx) = spawn_with_mock(mock);

        let (_collected, cb) = collecting_callback();
        let pending = actor
            .begin_session(1, diarized_config(), cb)
            .expect("begin");
        // The user spoke, then stopped while "Starting…": capture already
        // ended, its EndOfStream is queued behind the audio.
        let ticks = 12;
        for n in 0..ticks {
            audio_tx
                .send(numbered_chunk(1, n * TICK, TICK, Some(Speaker::Me)))
                .unwrap();
            audio_tx
                .send(numbered_chunk(1, n * TICK, TICK, Some(Speaker::Them)))
                .unwrap();
        }
        audio_tx.send(end_of_stream(1)).unwrap();
        pending.wait(Duration::from_secs(5)).expect("engine ready");

        // The replayed stop.
        let stopping = Instant::now();
        actor.stop_session(Duration::from_secs(5)).expect("stop");
        assert!(
            stopping.elapsed() < Duration::from_secs(2),
            "the marker was already queued: no EOS_WAIT timeout"
        );
        let me: Vec<f32> = fed
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(me, _)| me.clone())
            .collect();
        assert_eq!(&me[..ticks * TICK], numbered(ticks * TICK).as_slice());
        assert!(
            me[ticks * TICK..].iter().all(|s| *s == 0.0),
            "only padding after"
        );
    }

    #[test]
    fn a_session_backlog_keeps_its_own_messages_in_order_and_drops_the_rest() {
        let (tx, rx) = unbounded();
        tx.send(numbered_chunk(1, 0, 4, None)).unwrap();
        tx.send(numbered_chunk(2, 0, 4, None)).unwrap();
        tx.send(end_of_stream(1)).unwrap();
        tx.send(numbered_chunk(2, 4, 4, None)).unwrap();
        tx.send(end_of_stream(2)).unwrap();

        let (kept, dropped) = super::take_session_backlog(&rx, 2);

        assert_eq!(dropped, 2);
        let kept: Vec<String> = kept
            .iter()
            .map(|m| match m {
                AudioMessage::Chunk(c) => format!("chunk {}", c.samples[0]),
                AudioMessage::DiarizedPair { me, .. } => format!("pair {}", me[0]),
                AudioMessage::EndOfStream { session_id } => format!("eos {session_id}"),
                AudioMessage::SessionFailed { session_id, reason } => {
                    format!("failed {session_id}: {reason}")
                }
            })
            .collect();
        assert_eq!(kept, vec!["chunk 1", "chunk 5", "eos 2"]);
    }

    #[test]
    fn the_loaded_engine_info_is_known_without_asking_the_busy_actor() {
        let (actor, _audio_tx) = spawn_with_mock(MockEngine::new());
        let info = actor.loaded_engine_info().expect("loaded");
        assert_eq!(info.audio.sample_rate_hz, crate::constants::SAMPLE_RATE);
        actor.unload_model().expect("unload");
        assert!(actor.loaded_engine_info().is_none());
    }

    // ---- SOU-326: capture from the shortcut, buffered through the model load ----

    #[test]
    fn the_requirements_of_an_unloaded_model_are_remembered_for_its_profile() {
        let (actor, _audio_tx) = spawn_with_mock(MockEngine::new());
        let profile = default_transcription_profile();
        actor.unload_model().expect("unload");

        let remembered = actor
            .remembered_engine_info(&profile)
            .expect("known from the last load");
        assert_eq!(
            remembered.audio.sample_rate_hz,
            crate::constants::SAMPLE_RATE
        );
        let other = crate::engine::TranscriptionProfile {
            model_id: "another-model".into(),
            ..profile
        };
        assert!(
            actor.remembered_engine_info(&other).is_none(),
            "another model may want another capture rate"
        );
    }

    #[test]
    fn audio_captured_while_the_model_loads_reaches_the_engine_sample_exact() {
        const LOAD: Duration = Duration::from_millis(300);
        let reloaded = MockEngine::new();
        let fed = reloaded.fed_audio_handle();
        let engines = Mutex::new(std::collections::VecDeque::from([
            (Duration::ZERO, MockEngine::new()),
            (LOAD, reloaded),
        ]));
        let (audio_tx, audio_rx) = unbounded();
        let actor = Arc::new(
            EngineActorHandle::spawn(
                audio_rx,
                Arc::new(std::sync::atomic::AtomicU64::new(0)),
                Arc::new(Mutex::new(None)),
                Box::new(move |_profile| {
                    let (delay, engine) = engines
                        .lock()
                        .unwrap()
                        .pop_front()
                        .ok_or_else(|| "no engine left".to_string())?;
                    std::thread::sleep(delay);
                    Ok(Box::new(engine) as Box<dyn crate::engine::TranscriptionEngine>)
                }),
            )
            .expect("spawn actor"),
        );
        let profile = default_transcription_profile();
        actor
            .load_model(profile.clone(), PathBuf::from("/tmp"))
            .expect("first load");
        // The idle timeout unloaded it; a previous session left audio behind.
        actor.unload_model().expect("unload");
        audio_tx.send(numbered_chunk(1, 0, TICK, None)).unwrap();
        audio_tx.send(end_of_stream(1)).unwrap();

        // The shortcut: capture runs from here, the model only starts loading.
        let loading = {
            let actor = Arc::clone(&actor);
            std::thread::spawn(move || actor.load_model(profile, PathBuf::from("/tmp")))
        };
        let buffered = 25;
        for n in 0..buffered {
            audio_tx
                .send(numbered_chunk(2, n * TICK, TICK, None))
                .unwrap();
        }
        assert!(!loading.is_finished(), "said while the model was loading");
        loading.join().unwrap().expect("reload");
        let (_collected, cb) = collecting_callback();
        actor
            .start_session(2, session_config(), cb)
            .expect("session");
        let total = 50;
        for n in buffered..total {
            audio_tx
                .send(numbered_chunk(2, n * TICK, TICK, None))
                .unwrap();
        }
        audio_tx.send(end_of_stream(2)).unwrap();
        actor.stop_session(Duration::from_secs(5)).expect("stop");

        assert_eq!(
            *fed.lock().unwrap(),
            numbered(total * TICK),
            "every sample exactly once, in capture order, across the load"
        );
    }
}
