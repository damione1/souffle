use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use crossbeam_channel::Sender;
use tracing::{info, warn};
use uuid::Uuid;

use crate::app_events::SystemAudioReason;
use crate::audio::start_gate::CaptureStartGate;
use crate::constants::STOP_REPLY_TIMEOUT_SECS;
use crate::db::Database;
use crate::engine::TranscriptionSegment;
use crate::lock_ext::MutexExt;
use crate::pipeline::{EngineActorHandle, SegmentCallback, SessionConfig};
use crate::progress::ProgressChannel;
use crate::settings::AppSettings;
use crate::state::{AppState, AudioCommand, MeetingAccumulator};
use crate::state_machine::{AppStateMachine, StateAction};
use crate::transcript::{MeetingCalendarContext, MeetingTranscript};

/// Flush accumulated meeting segments to the DB once this many have piled up
/// since the last flush. Segments are word-level, so this is a few seconds of
/// speech — the upper bound on what a crash can lose.
const MEETING_FLUSH_THRESHOLD: usize = 16;

/// Silence after which a meeting is signalled as probably over. The recording
/// view then adds its own grace period before stopping.
const AUTOSTOP_SILENCE: Duration = Duration::from_secs(10 * 60);
/// Longest meeting session auto-stop lets run.
const AUTOSTOP_SESSION_CAP: Duration = Duration::from_secs(4 * 60 * 60);

/// Build a header-only transcript (no segments) for `upsert_meeting_header`.
/// `started_at` follows the first recording session on resume, else this
/// session's start — matching `MeetingAccumulator::into_transcript`.
fn meeting_header(acc: &MeetingAccumulator) -> MeetingTranscript {
    let started_at = acc
        .recording_sessions
        .first()
        .map(|s| s.started_at)
        .unwrap_or(acc.session_started_at);
    MeetingTranscript {
        id: acc.id.clone(),
        title: acc.title.clone(),
        started_at,
        ended_at: None,
        duration_seconds: 0.0,
        transcription_profile: acc.transcription_profile.clone(),
        recording_sessions: acc.recording_sessions.clone(),
        segments: Vec::new(),
        summary: acc.summary.clone(),
        compact_transcript: None,
        summary_is_stale: acc.summary_is_stale,
        summary_model: acc.summary_model.clone(),
        summary_generated_at: acc.summary_generated_at,
        structured_summary: acc.structured_summary.clone(),
        edited_transcript: None,
        notes: acc.notes.clone(),
        calendar_event_id: acc.calendar_event_id.clone(),
        participants: acc.participants.clone(),
        // The header is written at session start and never carries the
        // verdict; the authoritative save at stop does (SOU-119).
        system_audio: None,
    }
}

/// The per-segment callback for meetings: stream to the frontend, accumulate in
/// memory, and periodically flush a batch to the DB for crash durability. Runs
/// on the engine-actor thread (not the realtime audio callback), so the batched
/// DB write is acceptable. The accumulator lock is dropped before the write.
fn build_meeting_on_segment(
    channel: ProgressChannel<TranscriptionSegment>,
    accumulator: Arc<Mutex<Option<MeetingAccumulator>>>,
    db: Arc<Database>,
    flush_lock: Arc<Mutex<()>>,
    write_lease: Option<crate::meeting_access::MeetingLease>,
) -> SegmentCallback {
    Box::new(move |seg| {
        // This callback may outlive the accumulator (abort/stop/timeout).
        let _writer = &write_lease;
        channel.send(seg.clone());

        // Tentatives are live-UI only. Persisting them would write a row
        // that the later final then duplicates.
        if !seg.is_final {
            return;
        }

        {
            let Ok(mut guard) = accumulator.lock() else {
                return;
            };
            let Some(meeting) = guard.as_mut() else {
                return;
            };
            meeting.new_segments.push(seg);
        }
        let Ok(_flushing) = flush_lock.lock() else {
            return;
        };
        persist_unflushed_segments(&accumulator, &db, MEETING_FLUSH_THRESHOLD);
    })
}

/// Append the final segments not yet in the DB once at least `min_pending`
/// have piled up, and return how many were written. The caller must hold the
/// meeting flush lock: it makes this the only writer advancing
/// `persisted_new_count`, so a failed batch can be rolled back and retried,
/// and it keeps a stop from saving the meeting between the slice and the
/// append. The accumulator lock is dropped before the write.
fn persist_unflushed_segments(
    accumulator: &Mutex<Option<MeetingAccumulator>>,
    db: &Database,
    min_pending: usize,
) -> usize {
    let (id, segments, start, advanced_to, batch_lease) = {
        let Ok(mut guard) = accumulator.lock() else {
            return 0;
        };
        let Some(meeting) = guard.as_mut() else {
            return 0;
        };
        let unpersisted = meeting.new_segments.len() - meeting.persisted_new_count;
        if unpersisted == 0 || unpersisted < min_pending {
            return 0;
        }
        let start = (meeting.existing_segments.len() + meeting.persisted_new_count) as i64;
        let slice = meeting.new_segments[meeting.persisted_new_count..].to_vec();
        meeting.persisted_new_count = meeting.new_segments.len();
        (
            meeting.id.clone(),
            slice,
            start,
            meeting.persisted_new_count,
            meeting.write_lease.clone(),
        )
    };

    let written = match db.append_segments(&id, &segments, start) {
        Ok(()) => segments.len(),
        Err(e) => {
            warn!("Incremental meeting segment flush failed: {e}");
            // Roll the counter back so this batch is retried on the next flush
            // instead of being permanently skipped, which would otherwise widen
            // the crash-loss window beyond one batch. The flush lock keeps any
            // other writer from advancing persisted_new_count meanwhile; the
            // equality check below only guards against the accumulator having
            // been taken (and possibly replaced) by a concurrent stop.
            if let Ok(mut guard) = accumulator.lock()
                && let Some(meeting) = guard.as_mut()
                && meeting.id == id
                && meeting.persisted_new_count == advanced_to
            {
                meeting.persisted_new_count -= segments.len();
            }
            0
        }
    };
    drop(batch_lease);
    written
}

/// Write every final segment of the ongoing meeting that is still only in
/// memory, so a reader of the database (the MCP sidecar) sees the transcript
/// so far. Tentative text is never persisted. Returns how many segments were
/// written; 0 when no meeting is recording.
pub fn flush_live_meeting_segments(state: &AppState) -> usize {
    let Ok(_flushing) = state.meeting_flush_lock.lock() else {
        return 0;
    };
    persist_unflushed_segments(&state.meeting_accumulator, &state.db, 1)
}

/// Exercise the shipped callback from cross-crate UI/persistence tests.
#[cfg(any(test, feature = "test-support"))]
pub fn meeting_callback_for_test(
    channel: ProgressChannel<TranscriptionSegment>,
    accumulator: Arc<Mutex<Option<MeetingAccumulator>>>,
    db: Arc<Database>,
) -> SegmentCallback {
    build_meeting_on_segment(channel, accumulator, db, Arc::new(Mutex::new(())), None)
}

/// Set up and launch a meeting recording (new or resumed). Persists the header
/// up front, stores the accumulator, then starts the engine session off-thread.
async fn launch_meeting(
    state: &Arc<AppState>,
    accumulator: MeetingAccumulator,
    event_description: Option<String>,
    channel: ProgressChannel<TranscriptionSegment>,
) -> Result<u64, String> {
    let session_id = next_audio_session_id(state)?;
    let meeting_id = accumulator.id.clone();

    // Session-scoped transcription hints: participant names plus distinctive
    // jargon from the event title/description. Never persisted.
    let participant_names: Vec<String> = accumulator
        .participants
        .iter()
        .map(|p| p.name.clone())
        .collect();
    let session_terms = crate::filter::session_terms::derive_session_terms(
        &participant_names,
        &[
            accumulator.title.as_str(),
            event_description.as_deref().unwrap_or(""),
        ],
    );

    // The on-disk file index a recorder should write to, if recording is on.
    let recording_target = RecordingTarget {
        path: {
            let directory = state.recordings_root.join(&accumulator.id);
            crate::audio::recorder::next_session_path_in(&directory)
                .map_err(|e| format!("Determine session index: {e}"))?
        },
        write_lease: accumulator.write_lease.clone(),
    };

    // Persist the header before any segments so a crash leaves a recoverable
    // row (ended_at IS NULL) and segment FK targets exist.
    state
        .db
        .upsert_meeting_header(&meeting_header(&accumulator))?;

    let write_lease = accumulator.write_lease.clone();
    {
        let mut acc = state.meeting_accumulator.acquire()?;
        *acc = Some(accumulator);
    }

    let on_segment = build_meeting_on_segment(
        channel,
        Arc::clone(&state.meeting_accumulator),
        Arc::clone(&state.db),
        Arc::clone(&state.meeting_flush_lock),
        write_lease.clone(),
    );

    let pipeline_state = Arc::clone(state);
    let acc = Arc::clone(&state.meeting_accumulator);
    state.compression.recording_started();
    state.capture_start.begin(session_id);
    let res = crate::async_runtime::spawn_blocking(move || {
        start_pipeline_blocking(
            &pipeline_state.engine_actor,
            &pipeline_state.audio_cmd_sender,
            &pipeline_state.db,
            &pipeline_state.capture_start,
            pipeline_state.vad_model_path.clone(),
            pipeline_state.aec_diagnostic,
            session_id,
            PipelineMode::Meeting,
            session_terms,
            Some(recording_target),
            on_segment,
        )
    })
    .await
    .map_err(|e| format!("Join start task: {e}"))
    .and_then(|res| res);

    match res {
        // The session's clock starts with its audio (SOU-260 AC3): the
        // live chrono anchors on this, and the saved duration runs from it.
        Ok(capture_started_at) => {
            if let Ok(mut guard) = acc.lock()
                && let Some(meeting) = guard.as_mut()
            {
                meeting.session_started_at = capture_started_at;
            }
        }
        Err(error) => {
            state.capture_start.abandon(session_id);
            if let Ok(mut acc) = acc.lock() {
                *acc = None;
            }
            if let Err(e) = state.recover_failed_meeting_start(&meeting_id, write_lease.as_ref()) {
                warn!("Meeting recovery after failed start failed: {e}");
            }
            return Err(error);
        }
    }

    // Any recording successfully starting now (whether the user resumed by hand
    // or started something new) makes a stale sleep-paused bookkeeping entry
    // meaningless: clear it so a later wake never misreports an
    // already-handled meeting as needing a resume prompt.
    state.clear_sleep_paused_meeting();

    if let Some(lease) = &write_lease {
        lease.set_phase(crate::meeting_access::MeetingDeleteBlockReason::Recording);
    }

    Ok(session_id)
}

fn next_audio_session_id(state: &AppState) -> Result<u64, String> {
    let mut guard = state.next_audio_session_id.acquire()?;
    *guard += 1;
    Ok(*guard)
}

fn current_active_profile(state: &AppState) -> Result<crate::engine::TranscriptionProfile, String> {
    state
        .current_machine_state()?
        .active_profile()
        .cloned()
        .ok_or_else(|| "No active transcription profile".to_string())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PipelineMode {
    Dictation,
    Meeting,
}

/// Identifies where a meeting recording session's audio file belongs, if
/// the retention setting turns out to be on. Resolved before the session
/// starts (`launch_meeting` knows the meeting id and picks the next free
/// on-disk session index); whether to actually record is decided inside
/// `start_pipeline_blocking` once settings are loaded.
struct RecordingTarget {
    path: std::path::PathBuf,
    write_lease: Option<crate::meeting_access::MeetingLease>,
}

/// What a starting session intends to do about system audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SystemAudioPlan {
    /// Probe the tap and run the leg if it comes up.
    Attempt,
    /// No leg at all, for the given reason. Dictation carries no reason: it
    /// has no system-audio leg to report on in the first place.
    Skip(Option<SystemAudioReason>),
}

/// Apply the plan: a skipped leg is stored right here, before the capture
/// thread is asked for anything, so the "we never even tried" case is as
/// visible as a failure. Returns whether to attempt the tap.
fn apply_system_audio_plan(plan: SystemAudioPlan) -> bool {
    if let SystemAudioPlan::Skip(Some(reason_code)) = plan {
        crate::audio::capture::emit_system_audio_status(false, Some(reason_code), None);
    }
    plan == SystemAudioPlan::Attempt
}

/// Report the outcome of the system-audio probe, then hand back the tap. A
/// failure goes through the shared helper, which stores the snapshot for a
/// later `get_system_audio_status` read (SOU-119). Generic over the tap so
/// the reporting can be tested without CoreAudio.
#[cfg(target_os = "macos")]
fn report_probe_outcome<T>(outcome: Result<T, String>) -> Option<T> {
    match outcome {
        Ok(tap) => Some(tap),
        Err(reason) => {
            tracing::warn!("System audio tap probe failed, downgrading to mic only: {reason}");
            crate::audio::capture::emit_system_audio_status(
                false,
                Some(crate::audio::system_tap::failure_reason(&reason)),
                Some(reason),
            );
            None
        }
    }
}

/// Decide whether the session even tries to capture system audio. A skipped
/// leg still owes the user a reason, otherwise a disabled setting looks
/// exactly like a healthy session (SOU-119).
fn system_audio_plan(
    mode: PipelineMode,
    setting_enabled: bool,
    platform_supported: bool,
) -> SystemAudioPlan {
    if mode != PipelineMode::Meeting {
        return SystemAudioPlan::Skip(None);
    }
    if !platform_supported {
        return SystemAudioPlan::Skip(Some(SystemAudioReason::Unsupported));
    }
    if !setting_enabled {
        return SystemAudioPlan::Skip(Some(SystemAudioReason::Disabled));
    }
    SystemAudioPlan::Attempt
}

/// Capture + diarize after the system-audio tap probe. A failed tap must not
/// leave the actor in dual-lane mode (SOU-082).
fn capture_and_diarize_after_probe(
    capture_requested: bool,
    tap_alive: bool,
    supports_diarization: bool,
) -> (bool, bool) {
    let capture = capture_requested && tap_alive;
    let diarize = capture && supports_diarization;
    (capture, diarize)
}

/// Blocking core of starting a recording session, run via `spawn_blocking` so
/// the long crossbeam reply wait (engine reset + filter-chain build) never
/// blocks the Tauri command thread / window event loop. Preconditions and
/// session-id allocation are done on the command thread before this runs.
///
/// Returns when capture started: the origin of the session's audio file and
/// transcript timestamps, and so of its duration (SOU-260).
#[allow(clippy::too_many_arguments)]
fn start_pipeline_blocking(
    engine_actor: &EngineActorHandle,
    audio_cmd_sender: &Sender<AudioCommand>,
    db: &Database,
    capture_start: &CaptureStartGate,
    vad_model_path: Option<std::path::PathBuf>,
    aec_diagnostic: bool,
    session_id: u64,
    mode: PipelineMode,
    session_terms: Vec<String>,
    recording_target: Option<RecordingTarget>,
    on_segment: SegmentCallback,
) -> Result<chrono::DateTime<chrono::Utc>, String> {
    // Snapshot settings and dictionary; the actor builds filter chains on its
    // own thread to keep ONNX/Metal work off the command thread.
    let settings = crate::settings::AppSettings::load(db)?;

    // Zero the tallies before the first status of this session is built, so
    // a previous meeting's samples cannot be read as this one's (SOU-119).
    crate::audio::capture::begin_system_audio_session(session_id);
    let capture_system_audio = apply_system_audio_plan(system_audio_plan(
        mode,
        settings.capture_system_audio,
        crate::platform::system_audio_capture_supported(),
    ));

    // SOU-082: learn whether a tap will come up *before* committing the
    // engine to dual-lane diarization. The probe must not stay alive across
    // the microphone open: a live process-tap aggregate held while cpal
    // builds/plays the AUHAL input stream is what wedged the built-in mic
    // for a full `MIC_OPEN_TIMEOUT` in meeting repros (system audio fine,
    // dictation-without-tap fine). Drop the probe; `start_meeting` opens
    // the mic first, then spawns the real tap.
    #[cfg(target_os = "macos")]
    let tap_alive = if capture_system_audio {
        use ringbuf::traits::Split;
        let (tap_prod, _tap_cons) =
            ringbuf::HeapRb::<f32>::new(crate::audio::mixer::MIX_RATE as usize * 2).split();
        let probe =
            crate::audio::system_tap::spawn_tap(tap_prod, std::time::Duration::from_secs(5));
        match report_probe_outcome(probe) {
            Some(tap) => {
                // Capture opens the mic right after this now (SOU-260), so
                // the probe's aggregate must really be gone first.
                if !tap.stop_and_wait(std::time::Duration::from_secs(1)) {
                    warn!("System audio probe teardown still running after 1 s");
                }
                true
            }
            None => false,
        }
    } else {
        true
    };
    #[cfg(not(target_os = "macos"))]
    let tap_alive = true;

    let info = engine_actor
        .loaded_engine_info()
        .ok_or_else(|| "No model loaded".to_string())?;
    let (actual_capture_system_audio, diarize) =
        capture_and_diarize_after_probe(capture_system_audio, tap_alive, info.supports_diarization);

    // Auto-stop detection only applies to meetings: dictation sessions are
    // short and user-driven, so "meeting is over" doesn't apply. This is a
    // session-start snapshot; a setting changed mid-meeting only takes effect
    // on the next meeting.
    let idle_config = (mode == PipelineMode::Meeting && settings.meeting_autostop_enabled)
        .then_some(crate::pipeline::MeetingIdleConfig {
            silence_threshold: Some(AUTOSTOP_SILENCE),
            max_duration: Some(AUTOSTOP_SESSION_CAP),
        });

    let config = SessionConfig {
        pipeline_config: settings.pipeline_config(vad_model_path),
        dictionary_entries: db.list_dictionary_entries()?,
        session_terms,
        session_corrections: vec![],
        diarize,
        dictation: mode == PipelineMode::Dictation,
        idle_config,
    };

    // SOU-260: capture starts now, not once the engine is ready, so the
    // capture rate comes from the engine as it was loaded rather than from
    // the session reply (it is a property of the engine, not of the mode).

    // Recording is opt-in and meeting-only; resolve the actual path only
    // once the retention setting is known (a `RecordingTarget` just means
    // "this session's audio would live here if recording is on").
    let record_path = if mode == PipelineMode::Meeting
        && settings.meeting_audio_retention != crate::settings::MeetingAudioRetention::Off
    {
        recording_target.as_ref().map(|target| target.path.clone())
    } else {
        None
    };
    let diagnostic_start_confirmation = aec_diagnostic && record_path.is_some();

    // SOU-260: hand the session to the actor, start capture, and only then
    // wait for the engine. The reset (seconds for a diarized Kyutai rebuild,
    // ~200 ms of VAD setup for dictation) runs while the first words are
    // captured into the capture-to-engine queue; the actor then feeds that
    // backlog faster than real time until it reaches live audio. The
    // command goes first so the actor already expects this session's
    // chunks when they arrive.
    let pending = engine_actor.begin_session(session_id, config, on_segment)?;
    let capture_started_at = chrono::Utc::now();
    let started = start_session_capture(
        capture_start,
        audio_cmd_sender,
        session_id,
        &info,
        CaptureLegs {
            capture_system_audio: actual_capture_system_audio,
            diarize,
            record_path,
            meeting_audio_diagnostic: aec_diagnostic,
            meeting_lease: recording_target
                .as_ref()
                .and_then(|t| t.write_lease.clone()),
        },
    );

    let ready = started.and_then(|()| engine_actor_ready(pending, &info));
    finish_capture_start(
        ready,
        audio_cmd_sender,
        session_id,
        diagnostic_start_confirmation,
    )?;
    Ok(capture_started_at)
}

/// What a session captures besides the microphone. A dictation has none of it.
#[derive(Default)]
struct CaptureLegs {
    capture_system_audio: bool,
    diarize: bool,
    record_path: Option<std::path::PathBuf>,
    meeting_audio_diagnostic: bool,
    meeting_lease: Option<crate::meeting_access::MeetingLease>,
}

/// Ask the audio thread to capture `session_id` for an engine with the
/// requirements `info`, through the start gate so a stop that already
/// landed ends capture right after it began.
fn start_session_capture(
    capture_start: &CaptureStartGate,
    audio_cmd_sender: &Sender<AudioCommand>,
    session_id: u64,
    info: &crate::pipeline::EngineInfo,
    legs: CaptureLegs,
) -> Result<(), String> {
    capture_start.start_capture(
        session_id,
        || {
            audio_cmd_sender
                .send(AudioCommand::Start {
                    session_id,
                    target_sample_rate: info.audio.sample_rate_hz,
                    mic_gain: info.mic_gain,
                    capture_system_audio: legs.capture_system_audio,
                    diarize: legs.diarize,
                    record_path: legs.record_path,
                    meeting_audio_diagnostic: legs.meeting_audio_diagnostic,
                    meeting_lease: legs.meeting_lease,
                    // No pre-spawned tap: start_meeting opens the mic first,
                    // then the tap (see the disposable probe in
                    // `start_pipeline_blocking`).
                    #[cfg(target_os = "macos")]
                    tap: None,
                    #[cfg(target_os = "macos")]
                    tap_cons: None,
                })
                .map_err(|e| format!("Audio start: {e}"))
        },
        // Stopped during the start: the actor still gets everything up to
        // here, then the EndOfStream the replayed stop waits for.
        || {
            let _ = audio_cmd_sender.send(AudioCommand::Stop);
        },
    )
}

/// Blocking core of starting a dictation whose model was unloaded (SOU-326).
///
/// The same buffering as a start on a loaded engine (SOU-260), begun
/// earlier: capture starts first, at the rate `expected` the model had when
/// it was last loaded, then `load` runs, then the session is handed to the
/// actor. Nothing reads the capture-to-engine queue while the actor loads,
/// so what is said meanwhile waits there in order, and the session claims
/// it as its backlog once it starts.
#[allow(clippy::too_many_arguments)]
fn start_dictation_loading_blocking(
    engine_actor: &EngineActorHandle,
    audio_cmd_sender: &Sender<AudioCommand>,
    db: &Database,
    capture_start: &CaptureStartGate,
    vad_model_path: Option<std::path::PathBuf>,
    session_id: u64,
    expected: &crate::pipeline::EngineInfo,
    load: impl FnOnce() -> Result<(), String>,
    on_segment: SegmentCallback,
) -> Result<(), String> {
    crate::audio::capture::begin_system_audio_session(session_id);
    let started = start_session_capture(
        capture_start,
        audio_cmd_sender,
        session_id,
        expected,
        CaptureLegs::default(),
    );
    let ready = started.and_then(|()| load()).and_then(|()| {
        let settings = crate::settings::AppSettings::load(db)?;
        let config = SessionConfig {
            pipeline_config: settings.pipeline_config(vad_model_path),
            dictionary_entries: db.list_dictionary_entries()?,
            session_terms: Vec::new(),
            session_corrections: vec![],
            diarize: false,
            dictation: true,
            idle_config: None,
        };
        let pending = engine_actor.begin_session(session_id, config, on_segment)?;
        engine_actor_ready(pending, expected)
    });
    finish_capture_start(ready, audio_cmd_sender, session_id, false)
}

/// Capture may already have stopped while the engine was starting. Its raw
/// diagnostic stays private until this keyed result reaches the audio owner.
fn finish_capture_start(
    ready: Result<(), String>,
    audio_cmd_sender: &Sender<AudioCommand>,
    session_id: u64,
    diagnostic_start_confirmation: bool,
) -> Result<(), String> {
    let ready = ready.and_then(|()| {
        if diagnostic_start_confirmation {
            audio_cmd_sender
                .send(AudioCommand::ConfirmStart { session_id })
                .map_err(|e| format!("Audio start confirmation: {e}"))
        } else {
            Ok(())
        }
    });
    if ready.is_err() {
        discard_capture(audio_cmd_sender, session_id);
    }
    ready
}

/// Wait for the engine to be ready for the session capture already feeds.
fn engine_actor_ready(
    pending: crate::pipeline::PendingSessionStart,
    captured: &crate::pipeline::EngineInfo,
) -> Result<(), String> {
    let ready = pending.wait(Duration::from_secs(60))?;
    if ready.audio.sample_rate_hz != captured.audio.sample_rate_hz {
        // Cannot happen with a single engine per load; if it ever does, the
        // captured audio is at the wrong rate and must not be transcribed.
        return Err(format!(
            "Engine expects {} Hz but capture started at {} Hz",
            ready.audio.sample_rate_hz, captured.audio.sample_rate_hz
        ));
    }
    Ok(())
}

/// A start that failed after capture began: stop capture and delete the
/// audio file it started, before the caller cleans up the meeting row
/// (recovery keeps a meeting that has audio on disk).
fn discard_capture(audio_cmd_sender: &Sender<AudioCommand>, session_id: u64) {
    let (done, done_rx) = crossbeam_channel::bounded(1);
    if audio_cmd_sender
        .send(AudioCommand::Discard { session_id, done })
        .is_err()
    {
        return;
    }
    if done_rx.recv_timeout(Duration::from_secs(3)).is_err() {
        warn!("Audio thread did not confirm the discard of a failed start");
    }
}

/// Blocking core of stopping a recording session, run via `spawn_blocking`.
/// Stops audio capture (which emits an EndOfStream marker once its stream is
/// dropped and the resampler flushed), then asks the actor to stop — the actor
/// finishes when that marker arrives, so the drain is event-ordered, not timed.
fn stop_pipeline_blocking(
    engine_actor: &EngineActorHandle,
    audio_cmd_sender: &Sender<AudioCommand>,
) -> Result<(), String> {
    // Audio thread drops the cpal stream, flushes the resampler tail, and
    // sends EndOfStream as the final message of this session.
    audio_cmd_sender
        .send(AudioCommand::Stop)
        .map_err(|e| format!("Audio stop: {e}"))?;

    // The actor drains everything up to EndOfStream and flushes the engine.
    // The timeout is last-resort safety; callers complete state transitions
    // even when this errors.
    // The actor may still be working through audio buffered while the engine
    // started (SOU-260), up to the queue's cap, before it reaches the end.
    let summary = engine_actor.stop_session(Duration::from_secs(
        STOP_REPLY_TIMEOUT_SECS + crate::audio::capture::AUDIO_BACKLOG_CAP_SECONDS,
    ))?;
    if crate::debug::transcription_debug_enabled() {
        tracing::debug!(
            frames = summary.frames_processed,
            skipped = summary.skipped_chunks,
            "Session stopped"
        );
    }

    Ok(())
}

/// Running accumulation for the pill's live-text preview: the cumulative
/// final-segment text (mirrors the frontend's own transcript join logic).
#[derive(Default)]
struct DictationLiveTextState {
    accumulated: String,
}

/// Confirmed text plus the current pending word, for the pill preview only.
/// Does not mutate `accumulated`, so paste still uses confirmed finals.
fn dictation_live_preview(accumulated: &str, tentative: &str) -> String {
    if tentative.is_empty() {
        accumulated.to_string()
    } else if accumulated.is_empty() {
        tentative.to_string()
    } else if accumulated.ends_with(' ') || tentative.starts_with(' ') {
        format!("{accumulated}{tentative}")
    } else {
        format!("{accumulated} {tentative}")
    }
}

/// The per-segment callback for dictation: forward every segment to the main
/// window's channel as before, and additionally accumulate final segments'
/// text to emit a throttled `DictationLiveText` sample (LiveSessionCard) and
/// push the same tail to the native HUD. Meetings do not go through this
/// path — their own `build_meeting_on_segment` never touches live text.
fn build_dictation_on_segment(
    channel: ProgressChannel<crate::engine::TranscriptionSegment>,
) -> SegmentCallback {
    let live_text = Mutex::new(DictationLiveTextState::default());
    Box::new(move |seg| {
        let is_final = seg.is_final;
        let text = seg.text.clone();
        channel.send(seg);

        let Ok(mut state) = live_text.lock() else {
            return;
        };
        if !is_final {
            let preview = dictation_live_preview(&state.accumulated, &text);
            drop(state);
            if crate::pill::live_echo() {
                let tail = crate::pill::live_text_tail(&preview, crate::pill::LIVE_TEXT_MAX_CHARS);
                crate::pill::push_live_text_with_provisional(&tail, &text);
            } else {
                crate::pill::push_live_text(&crate::pill::hud_live_text(&preview));
            }
            return;
        }
        if !state.accumulated.is_empty()
            && !state.accumulated.ends_with(' ')
            && !text.starts_with(' ')
        {
            state.accumulated.push(' ');
        }
        state.accumulated.push_str(&text);
        let shown = crate::pill::hud_live_text(&state.accumulated);
        drop(state);
        crate::pill::offer_live_text(shown);
    })
}

/// Start streaming transcription.
///
/// `async` + `spawn_blocking`: the engine-reset reply can take 0.5–2s, so the
/// blocking wait runs off-thread and the window never freezes.
///
/// `cancel_on_escape` arms the transient Escape binding for toggle dictation
/// (SOU-117). Push-to-talk passes false: releasing the PTT key is its cancel.
pub async fn start_transcription(
    state: Arc<AppState>,
    channel: ProgressChannel<crate::engine::TranscriptionSegment>,
    cancel_on_escape: bool,
) -> Result<(), String> {
    info!("Starting streaming transcription");

    let machine = state.current_machine_state()?;
    if !machine.is_model_ready() {
        return Err("Model not loaded".into());
    }
    if machine.active_profile().is_none() {
        return Err("No active transcription profile".into());
    }
    if machine.is_recording() {
        return Err("Already recording".into());
    }
    let session_id = next_audio_session_id(&state)?;
    state.compression.recording_started();
    state.capture_start.begin(session_id);
    crate::pill::reset_live_text();

    let on_segment: SegmentCallback = build_dictation_on_segment(channel);

    let pipeline_state = Arc::clone(&state);
    let started = crate::async_runtime::spawn_blocking(move || {
        start_pipeline_blocking(
            &pipeline_state.engine_actor,
            &pipeline_state.audio_cmd_sender,
            &pipeline_state.db,
            &pipeline_state.capture_start,
            pipeline_state.vad_model_path.clone(),
            pipeline_state.aec_diagnostic,
            session_id,
            PipelineMode::Dictation,
            Vec::new(),
            None,
            on_segment,
        )
    })
    .await
    .map_err(|e| format!("Join start task: {e}"))
    .and_then(|res| res);
    if let Err(error) = started {
        state.capture_start.abandon(session_id);
        return Err(error);
    }

    dictation_session_started(&state, session_id, cancel_on_escape)?;
    play_dictation_start_feedback(&state);

    info!("Streaming transcription active");
    Ok(())
}

/// The engine answered for `session_id`: the machine records, and a stop
/// goes the normal way from here.
fn dictation_session_started(
    state: &AppState,
    session_id: u64,
    cancel_on_escape: bool,
) -> Result<(), String> {
    state.apply_transition(StateAction::StartDictation { session_id })?;
    state.capture_start.settle(session_id);
    crate::dictation_cancel::set_wanted(cancel_on_escape);
    if let Ok(machine) = state.current_machine_state() {
        crate::dictation_cancel::sync(state, &machine);
    }
    Ok(())
}

fn play_dictation_start_feedback(state: &AppState) {
    if let Ok(settings) = AppSettings::load(&state.db) {
        crate::audio::feedback::play_dictation_feedback(
            &settings,
            crate::audio::feedback::DictationFeedbackKind::Start,
        );
    }
}

/// Capture requirements of `profile` while its model is not loaded: what it
/// had at its last load in this process, else what its engine declares
/// without loading (first load after launch or after a model switch).
/// `None` when the engine only learns them by loading (Apple Speech).
fn capture_requirements_before_load(
    engine_actor: &EngineActorHandle,
    profile: &crate::engine::TranscriptionProfile,
) -> Option<crate::pipeline::EngineInfo> {
    engine_actor.remembered_engine_info(profile).or_else(|| {
        crate::engine::declared_capture(profile).map(|declared| crate::pipeline::EngineInfo {
            audio: declared.audio,
            mic_gain: declared.mic_gain,
            supports_diarization: declared.supports_diarization,
        })
    })
}

/// Whether a dictation started now would be captured while `selection`
/// loads (SOU-326). Otherwise the start loads first and captures after.
pub fn dictation_captures_while_loading(
    state: &AppState,
    selection: &crate::engine::TranscriptionProfileSelection,
) -> bool {
    crate::engine::resolve_transcription_selection(selection).is_ok_and(|profile| {
        capture_requirements_before_load(&state.engine_actor, &profile).is_some()
    })
}

/// Start a dictation whose model is not loaded (SOU-326), typically after
/// the idle timeout unloaded it. Capture starts at once and the model loads
/// meanwhile: what is said during the load is transcribed once the engine
/// is ready, and a stop during the load ends capture there and then
/// (`halt_starting_capture`), to be replayed by the caller once this
/// returns. When the engine cannot tell its capture requirements before
/// loading (see [`capture_requirements_before_load`]), the model loads first.
pub async fn start_transcription_loading_model(
    state: Arc<AppState>,
    selection: crate::engine::TranscriptionProfileSelection,
    channel: ProgressChannel<crate::engine::TranscriptionSegment>,
    cancel_on_escape: bool,
) -> Result<(), String> {
    let profile = crate::engine::resolve_transcription_selection(&selection)?;
    let Some(expected) = capture_requirements_before_load(&state.engine_actor, &profile) else {
        let load_state = Arc::clone(&state);
        crate::async_runtime::spawn_blocking(move || {
            crate::commands::load_model(load_state, selection)
        })
        .await
        .map_err(|e| format!("Join load task: {e}"))??;
        return start_transcription(state, channel, cancel_on_escape).await;
    };
    info!("Starting streaming transcription while the model loads");

    if state.current_machine_state()?.is_recording() {
        return Err("Already recording".into());
    }
    let session_id = next_audio_session_id(&state)?;
    state.compression.recording_started();
    state.capture_start.begin(session_id);
    crate::pill::reset_live_text();
    // The cue means "listening": it plays when capture starts, not once the
    // model has loaded and the user is mid-sentence. Already stopped (a
    // release before the gate opened): nothing will be listened to.
    if !state.capture_start.stop_requested() {
        play_dictation_start_feedback(&state);
    }

    let on_segment: SegmentCallback = build_dictation_on_segment(channel);
    let pipeline_state = Arc::clone(&state);
    let started = crate::async_runtime::spawn_blocking(move || {
        let load_state = Arc::clone(&pipeline_state);
        start_dictation_loading_blocking(
            &pipeline_state.engine_actor,
            &pipeline_state.audio_cmd_sender,
            &pipeline_state.db,
            &pipeline_state.capture_start,
            pipeline_state.vad_model_path.clone(),
            session_id,
            &expected,
            move || crate::commands::load_model(load_state, selection),
            on_segment,
        )
    })
    .await
    .map_err(|e| format!("Join start task: {e}"))
    .and_then(|res| res);
    if let Err(error) = started {
        state.capture_start.abandon(session_id);
        return Err(error);
    }

    dictation_session_started(&state, session_id, cancel_on_escape)?;
    info!("Streaming transcription active");
    Ok(())
}

/// Stop streaming transcription.
///
/// Awaits the drain so the frontend's assembled transcript (used for clipboard
/// and dictation history) is complete before this resolves. The drain runs in
/// `spawn_blocking`, so awaiting it does not freeze the window.
pub async fn stop_transcription(state: Arc<AppState>) -> Result<(), String> {
    let current_state = state.current_machine_state()?;
    let is_dictation = matches!(current_state, AppStateMachine::RecordingDictation { .. });
    let is_stopping_dictation = matches!(
        current_state,
        AppStateMachine::Stopping {
            was_recording: crate::state_machine::RecordingKind::Dictation,
            ..
        }
    );

    if !current_state.is_recording() {
        return Err(current_state.inactive_recording_error());
    }
    if is_stopping_dictation {
        return Err("Already stopping".into());
    }
    if !is_dictation {
        // A meeting (or anything else recording) is not this command's to
        // stop: symmetric with stop_meeting_recording refusing a dictation.
        return Err("Not dictating".into());
    }

    // Transition to Stopping
    state.apply_transition(StateAction::StopRecording)?;
    // A stop during the start already stopped capture (SOU-260); nothing
    // else to do with it for a dictation.
    let _ = state.capture_start.take_halted_at();

    let actor = Arc::clone(&state.engine_actor);
    let audio = state.audio_cmd_sender.clone();
    // Pipeline stop can fail (e.g. drain timeout) but we MUST complete the
    // state transition — otherwise the machine stays stuck in Stopping.
    let stop_result =
        crate::async_runtime::spawn_blocking(move || stop_pipeline_blocking(&actor, &audio))
            .await
            .map_err(|e| format!("Join stop task: {e}"))?;
    if let Err(e) = stop_result {
        warn!("Pipeline stop failed: {e}");
    }

    // Transition to Ready even if pipeline stop failed
    state.apply_transition(StateAction::StopComplete)?;

    // The last words of the final pass may have been held back by the
    // live-text throttle: show them now if the pill is still up for the
    // paste (SOU-326).
    crate::pill::flush_live_text();

    if is_dictation && let Ok(settings) = AppSettings::load(&state.db) {
        crate::audio::feedback::play_dictation_feedback(
            &settings,
            crate::audio::feedback::DictationFeedbackKind::Stop,
        );
    }

    info!("Streaming transcription stopped");
    Ok(())
}

/// Start meeting recording with live transcription.
pub async fn start_meeting_recording(
    state: Arc<AppState>,
    title: String,
    calendar: Option<MeetingCalendarContext>,
    channel: ProgressChannel<crate::engine::TranscriptionSegment>,
) -> Result<(), String> {
    // The title is not logged: started from a calendar event it is the event
    // title, which routinely carries a client or a colleague's name.
    info!("Starting meeting recording");

    let machine = state.current_machine_state()?;
    if !machine.is_model_ready() {
        return Err("Model not loaded".into());
    }
    if machine.is_recording() {
        return Err("Already recording".into());
    }
    // The machine only flips to recording_meeting AFTER the (possibly slow)
    // session launch, so the is_recording() check above races a second start.
    // The accumulator is set at the very start of launch_meeting, so its
    // presence is the reliable "a meeting is already starting" signal — without
    // this, a concurrent start's failure path orphans the live accumulator.
    if state.meeting_accumulator.acquire()?.is_some() {
        return Err("A meeting is already starting or recording".into());
    }

    let meeting_id = Uuid::new_v4().to_string();
    let (calendar_event_id, participants, event_description) = match calendar {
        Some(context) => (
            Some(context.event_id),
            context.participants,
            context.description,
        ),
        None => (None, Vec::new(), None),
    };
    let accumulator = MeetingAccumulator {
        write_lease: Some(state.meeting_access.reserve(&meeting_id)?),
        id: meeting_id.clone(),
        title,
        existing_segments: Vec::new(),
        new_segments: Vec::new(),
        recording_sessions: Vec::new(),
        session_started_at: chrono::Utc::now(),
        transcription_profile: current_active_profile(&state)?,
        summary: None,
        summary_is_stale: false,
        summary_model: None,
        summary_generated_at: None,
        structured_summary: None,
        notes: None,
        calendar_event_id,
        participants,
        persisted_new_count: 0,
    };

    let session_id = launch_meeting(&state, accumulator, event_description, channel).await?;

    state.apply_transition(StateAction::StartMeeting {
        session_id,
        meeting_id,
    })?;
    state.capture_start.settle(session_id);

    info!("Meeting recording started");
    Ok(())
}

/// Resume recording on an existing meeting and append new transcript segments.
pub async fn resume_meeting_recording(
    state: Arc<AppState>,
    meeting_id: String,
    channel: ProgressChannel<crate::engine::TranscriptionSegment>,
) -> Result<(), String> {
    info!(meeting_id = %meeting_id, "Resuming meeting recording");

    let machine = state.current_machine_state()?;
    if !machine.is_model_ready() {
        return Err("Model not loaded".into());
    }
    if machine.is_recording() {
        return Err("Already recording".into());
    }
    // See start_meeting_recording: a live accumulator means a start is already
    // in flight, so reject before launch can orphan it.
    if state.meeting_accumulator.acquire()?.is_some() {
        return Err("A meeting is already starting or recording".into());
    }

    // Reserve before loading: otherwise delete can land between this read
    // and launch's header upsert, which would resurrect the deleted meeting.
    let write_lease = state.meeting_access.reserve(&meeting_id)?;
    let meeting = state.db.load_meeting(&meeting_id)?;
    let active_profile = current_active_profile(&state)?;
    if active_profile != meeting.transcription_profile {
        return Err(format!(
            "Active transcription profile '{}' / '{}' does not match this meeting's profile '{}' / '{}'",
            active_profile.engine_label,
            active_profile.model_label,
            meeting.transcription_profile.engine_label,
            meeting.transcription_profile.model_label,
        ));
    }

    let accumulator = MeetingAccumulator {
        write_lease: Some(write_lease),
        id: meeting.id.clone(),
        title: meeting.title,
        existing_segments: meeting.segments,
        new_segments: Vec::new(),
        recording_sessions: meeting.recording_sessions,
        session_started_at: chrono::Utc::now(),
        transcription_profile: meeting.transcription_profile,
        summary: meeting.summary,
        summary_is_stale: meeting.summary_is_stale,
        summary_model: meeting.summary_model,
        summary_generated_at: meeting.summary_generated_at,
        structured_summary: meeting.structured_summary,
        notes: meeting.notes,
        calendar_event_id: meeting.calendar_event_id,
        participants: meeting.participants,
        persisted_new_count: 0,
    };

    let session_id = launch_meeting(&state, accumulator, None, channel).await?;

    state.apply_transition(StateAction::StartMeeting {
        session_id,
        meeting_id: meeting_id.clone(),
    })?;
    state.capture_start.settle(session_id);

    info!(meeting_id = %meeting_id, "Meeting recording resumed");
    Ok(())
}

/// Stop meeting recording and save transcript.
///
/// Decoupled stop: transitions to Stopping, returns the (already-known) meeting
/// id immediately, and drains + saves in the background. Segments were persisted
/// incrementally during the meeting, so the detail view can render right away
/// and reconcile when the `MeetingFinalized` event fires.
pub async fn stop_meeting_recording(state: Arc<AppState>) -> Result<String, String> {
    let machine = state.current_machine_state()?;
    if !machine.is_recording() {
        return Err(machine.inactive_recording_error());
    }
    if !matches!(
        machine,
        crate::state_machine::AppStateMachine::RecordingMeeting { .. }
    ) {
        return Err("Meeting recording is not active".into());
    }

    // Peek the id (without taking the accumulator) so we can return it now.
    let meeting_id = state
        .meeting_accumulator
        .acquire()?
        .as_ref()
        .map(|m| m.id.clone())
        .ok_or("No meeting accumulator")?;

    // Transition to Stopping immediately so the UI can show "Finalizing…".
    if let Some(lease) = state
        .meeting_accumulator
        .acquire()?
        .as_ref()
        .and_then(|m| m.write_lease.as_ref())
    {
        lease.set_phase(crate::meeting_access::MeetingDeleteBlockReason::Finalizing);
    }
    state.apply_transition(StateAction::StopRecording)?;
    // The meeting ends when its capture does: when the user asked, not once
    // the engine has worked through what was buffered (SOU-260 AC3). A stop
    // clicked during the start stopped capture back then.
    let ended_at = state
        .capture_start
        .take_halted_at()
        .unwrap_or_else(chrono::Utc::now);

    // Finish off-thread: drain the engine, save the authoritative transcript,
    // then complete the transition. `state` is `Arc<AppState>` (owned,
    // 'static), so the background task just clones it directly.
    let state = Arc::clone(&state);
    crate::async_runtime::spawn_blocking(move || {
        // Only the fallible drain+save is guarded: if it panics (e.g. an engine
        // or DB driver bug), the transition and event emit below still must run
        // so the machine never gets stuck in Stopping. Segments already flushed
        // incrementally during the meeting are not lost even if this panics.
        let drain_and_save = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // Read before stopping the pipeline: the capture thread clears the
            // session snapshot on its way out, and this is the only chance to
            // put the reason on the meeting itself (SOU-119).
            let system_audio = crate::audio::capture::session_system_audio();
            match &system_audio {
                // The one line a support log was missing: why this meeting
                // came out mic only (SOU-119).
                Some(audio) if audio.degraded() => warn!(
                    active = audio.active,
                    samples = audio.samples,
                    reason_code = ?audio.reason_code,
                    reason = audio.reason.as_deref().unwrap_or("none"),
                    "Meeting recorded without the system-audio leg"
                ),
                Some(audio) => info!(samples = audio.samples, "System-audio leg healthy"),
                None => {}
            }
            let pipeline_err =
                stop_pipeline_blocking(&state.engine_actor, &state.audio_cmd_sender).err();

            // Authoritative full save from the in-memory accumulator (overwrites the
            // incrementally-persisted rows with the complete, finalized transcript).
            // The flush lock keeps an on-demand flush from appending after it.
            let _flushing = state.meeting_flush_lock.lock();
            if let Ok(mut guard) = state.meeting_accumulator.lock()
                && let Some(meeting) = guard.take()
            {
                let write_lease = meeting.write_lease.clone();
                if let Some(lease) = &write_lease {
                    lease.set_phase(crate::meeting_access::MeetingDeleteBlockReason::Finalizing);
                }
                let mut transcript = meeting.into_transcript(ended_at);
                // A meeting can be resumed, and each session gets its own
                // verdict: keep the one that explains the most missing
                // system audio, so a healthy 30s resume does not erase the
                // hour recorded mic only (SOU-119).
                transcript.system_audio = crate::app_events::worse_system_audio(
                    state
                        .db
                        .meeting_system_audio(&transcript.id)
                        .unwrap_or(None),
                    system_audio,
                );
                if let Err(e) = state.db.save_meeting(&transcript) {
                    tracing::error!(id = %transcript.id, "Failed to save meeting: {e}");
                } else {
                    info!(
                        id = %transcript.id,
                        duration = transcript.duration_seconds,
                        sessions = transcript.recording_sessions.len(),
                        "Meeting recording saved"
                    );
                }
                drop(write_lease);
            }

            pipeline_err
        }));

        let pipeline_err = match drain_and_save {
            Ok(pipeline_err) => pipeline_err,
            Err(_) => {
                tracing::error!("Meeting stop task panicked during drain/save");
                None
            }
        };

        // Always complete the transition, even if drain/save failed or panicked,
        // so the machine never gets stuck in Stopping.
        if let Err(e) = state.apply_transition(StateAction::StopComplete) {
            warn!("Failed to complete stop transition: {e}");
        }
        if let Some(err) = pipeline_err {
            warn!("Pipeline stop failed (meeting saved anyway): {err}");
        }
    });

    Ok(meeting_id)
}

/// A stop that landed while a recording is still starting (SOU-260): stop
/// the microphone (and system audio) now, so nothing after the user's stop
/// is recorded. What was captured until then is kept and transcribed once
/// the engine is ready; the UI then replays the stop to end the session
/// (SOU-258). Returns `false` when no start is in flight, in which case the
/// caller stops the normal way. Quick: one lock and a channel send, fine on
/// the UI thread.
pub fn halt_starting_capture(state: &AppState) -> bool {
    let halted = state.capture_start.halt(|| {
        let _ = state.audio_cmd_sender.send(AudioCommand::Stop);
    });
    if halted {
        info!("Stop during the recording start: capture stopped, the engine will catch up");
    }
    halted
}

/// The user asked for a dictation and the start path is about to run: a
/// stop that lands before that path opens the capture gate (it first looks
/// up the model) is kept for it, instead of leaving the microphone open
/// until the stop is replayed (SOU-045). Pair with
/// [`dictation_start_finished`]. Quick, fine on the UI thread.
pub fn announce_dictation_start(state: &AppState) {
    state.capture_start.announce();
}

/// The announced dictation start returned, whatever its result.
pub fn dictation_start_finished(state: &AppState) {
    state.capture_start.withdraw_announcement();
}

/// Whether the start in flight was already stopped by the user: its HUD
/// says so instead of inviting speech.
pub fn starting_capture_stop_requested(state: &AppState) -> bool {
    state.capture_start.stop_requested()
}

/// Quit asks first while a meeting is starting or recording, since quitting
/// stops it. A dictation or a meeting already finalizing is only waited for.
pub fn quit_needs_confirmation(state: &AppState) -> bool {
    state
        .meeting_access
        .meeting_in_progress(&state.machine)
        .unwrap_or_else(|error| {
            warn!("Cannot check for a meeting before quit: {error}");
            true
        })
}

/// SOU-260 AC4: end whatever is recording before the app quits, the way a
/// stop would: a meeting is drained and saved, a dictation is drained. A
/// start still in flight has its capture stopped at once, then is waited
/// for so what was said during it is transcribed too. Everything is
/// bounded by `budget`; past it, the quit goes on and the next launch
/// recovers the meeting from its incrementally saved segments, as before.
///
/// Blocking. Must not run on the UI thread (the stop path hops to the main
/// queue for the pill and tray); `main` calls it from a worker, then exits.
pub fn finalize_recording_before_quit(state: &Arc<AppState>, budget: Duration) {
    let deadline = std::time::Instant::now() + budget;
    let wait_while = |busy: &dyn Fn() -> bool| {
        while busy() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    halt_starting_capture(state);
    wait_while(&|| state.capture_start.start_in_flight());

    // Each stop runs on a thread of its own and is waited for below, against
    // the deadline: a dictation stop blocks for the whole drain (up to its
    // reply timeout, well past `budget`), and quit must not wait that long.
    let stop_off_thread = |stop: fn(Arc<AppState>) -> Result<(), String>| {
        let state = Arc::clone(state);
        std::thread::Builder::new()
            .name("quit-stop".into())
            .spawn(move || {
                if let Err(e) = stop(state) {
                    warn!("Stopping the recording before quit failed: {e}");
                }
            })
            .map(|_| ())
            .map_err(|e| format!("Spawn quit stop: {e}"))
    };
    let result = match state.current_machine_state() {
        Ok(AppStateMachine::RecordingMeeting { .. }) => {
            info!("Quit during a meeting recording: finalizing it first");
            stop_off_thread(|state| {
                crate::async_runtime::block_on(stop_meeting_recording(state)).map(|_| ())
            })
        }
        Ok(AppStateMachine::RecordingDictation { .. }) => {
            info!("Quit during a dictation: stopping it first");
            stop_off_thread(|state| crate::async_runtime::block_on(stop_transcription(state)))
        }
        Ok(
            AppStateMachine::Idle
            | AppStateMachine::Downloading { .. }
            | AppStateMachine::Downloaded { .. }
            | AppStateMachine::Loading { .. }
            | AppStateMachine::Ready { .. }
            | AppStateMachine::Stopping { .. }
            | AppStateMachine::Unloading { .. }
            | AppStateMachine::Error { .. },
        ) => Ok(()),
        Err(e) => Err(e),
    };
    if let Err(e) = result {
        warn!("Stopping the recording before quit failed: {e}");
    }

    // Wait for the stop to be taken, then for its drain and save.
    let unfinished = || {
        matches!(
            state.current_machine_state(),
            Ok(AppStateMachine::Stopping { .. }
                | AppStateMachine::RecordingMeeting { .. }
                | AppStateMachine::RecordingDictation { .. })
        )
    };
    wait_while(&unfinished);
    if unfinished() {
        warn!("Quit before the recording finished saving; the next launch recovers it");
    }
}

/// Insert dictation text into the active app (clipboard paste or simulated typing).
pub fn paste_text(
    text: String,
    delay_ms: u64,
    method: crate::settings::PasteMethod,
) -> Result<(), String> {
    // The insertion path left no trace at all, so afterwards a paste that
    // was never requested, one that failed, and one the target app dropped
    // all read the same: nothing in the log.
    info!(
        ?method,
        chars = text.chars().count(),
        delay_ms,
        "Inserting dictation"
    );
    let started = std::time::Instant::now();
    let result = crate::clipboard::paste_text(&text, delay_ms, method);
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match &result {
        Ok(()) => info!(elapsed_ms, "Dictation inserted"),
        Err(e) => warn!(elapsed_ms, error = %e, "Dictation insert failed"),
    }
    result
}

/// Write text to the pasteboard without pasting. Cancels a pending clipboard
/// restore so a failed ⌘V cannot wipe the transcription 400 ms later.
pub fn copy_text(text: String) -> Result<(), String> {
    crate::clipboard::copy_text(&text)
}

/// Pure decision: notification text for a failed paste, split out from
/// `notify_paste_failed` so it's testable without a live AppHandle (mirrors
/// `copy_notification_text` in `tray.rs`).
fn paste_failure_notification_text(
    french: bool,
    error: &str,
    saved_to_history: bool,
) -> (&'static str, &'static str) {
    let accessibility_copied = error == crate::clipboard::ACCESSIBILITY_STALE_ERROR;
    match (french, accessibility_copied, saved_to_history) {
        (false, true, true) => (
            "Copied. Press ⌘V",
            "Accessibility permission is needed to paste automatically. Your dictation was saved to history.",
        ),
        (false, true, false) => (
            "Copied. Press ⌘V",
            "Accessibility permission is needed to paste automatically.",
        ),
        (true, true, true) => (
            "Copié. Appuyez sur ⌘V",
            "L'autorisation Accessibilité est nécessaire pour coller automatiquement. Votre dictée a été enregistrée dans l'historique.",
        ),
        (true, true, false) => (
            "Copié. Appuyez sur ⌘V",
            "L'autorisation Accessibilité est nécessaire pour coller automatiquement.",
        ),
        (false, false, true) => (
            "Paste failed",
            "The last dictation couldn't be pasted automatically. It was saved to history.",
        ),
        (false, false, false) => (
            "Paste failed",
            "The last dictation couldn't be pasted automatically.",
        ),
        (true, false, true) => (
            "Collage échoué",
            "La dernière dictée n'a pas pu être collée automatiquement. Elle a été enregistrée dans l'historique.",
        ),
        (true, false, false) => (
            "Collage échoué",
            "La dernière dictée n'a pas pu être collée automatiquement.",
        ),
    }
}

/// Called by the frontend when a shortcut-triggered dictation fails to
/// paste. A shortcut dictation is by definition run from another app, so
/// Soufflé's window is usually not what the user is looking at: the in-app
/// status banner alone would go unseen (SOU-053). Informational only,
/// matching the calendar reminder and meeting-idle notifications: action
/// buttons and click callbacks are unreliable on macOS with the
/// notification plugin.
pub fn notify_paste_failed(
    state: Arc<AppState>,
    error: String,
    saved_to_history: bool,
) -> Result<(), String> {
    let french = AppSettings::load(&state.db)
        .map(|settings| settings.locale.starts_with("fr"))
        .unwrap_or(false);

    let (title, body) = paste_failure_notification_text(french, &error, saved_to_history);
    crate::native::notifications::notify(title, body);
    Ok(())
}

/// Called from the `NSWorkspace` will-sleep observer (installed in `power.rs`
/// during setup) on the main thread. If a meeting recording is active, stop
/// it through the exact same path a user-initiated stop takes — segments are
/// already persisted incrementally, so the background drain+save loses
/// nothing — and remember its id so the frontend can offer to resume after
/// wake. A dictation session is just stopped the normal way too; it's
/// ephemeral, and the existing stop path already saves the partial
/// transcript to history.
///
/// Must not block: the drain runs in a spawned task, not inline, since this
/// fires from the AppKit notification callback on the main thread.
pub fn handle_system_will_sleep(state: &Arc<AppState>) {
    let Ok(machine) = state.current_machine_state() else {
        return;
    };
    if !machine.is_recording() {
        return;
    }

    let meeting_id = match &machine {
        AppStateMachine::RecordingMeeting { meeting_id, .. } => Some(meeting_id.clone()),
        AppStateMachine::Idle
        | AppStateMachine::Downloading { .. }
        | AppStateMachine::Downloaded { .. }
        | AppStateMachine::Loading { .. }
        | AppStateMachine::Ready { .. }
        | AppStateMachine::RecordingDictation { .. }
        | AppStateMachine::Stopping { .. }
        | AppStateMachine::Unloading { .. }
        | AppStateMachine::Error { .. } => None,
    };
    if let Some(id) = &meeting_id {
        state.set_sleep_paused_meeting(id.clone());
    }

    info!("System will sleep: stopping the active recording session");
    let state = Arc::clone(state);
    let is_meeting = meeting_id.is_some();
    crate::async_runtime::spawn(async move {
        // `Stopping` also satisfies `is_recording()`, so a sleep landing
        // right as a user-initiated stop is already in flight harmlessly
        // no-ops here (the command below rejects a non-matching state).
        let result = if is_meeting {
            stop_meeting_recording(state).await.map(|_| ())
        } else {
            stop_transcription(state).await
        };
        if let Err(e) = result {
            warn!("Sleep-triggered stop failed: {e}");
        }
    });
}

/// Called from the `NSWorkspace` did-wake observer on the main thread.
/// Just tells the UI (SOU-295): resuming a paused meeting needs the UI's
/// segment channel, so the backend cannot resume on its own. The UI then
/// reads `peek_sleep_paused_meeting`.
pub fn handle_system_did_wake() {
    info!("System woke up");
    crate::native::bridge::dispatch(crate::native::bridge::NativeAction::SystemWokeUp);
}

/// Return the meeting id paused by the system-sleep handler, if any, without
/// clearing it. The frontend calls this on `SystemWokeUp` (and again on
/// webview visibility change, belt and braces) to decide whether to
/// offer/auto-start a resume. Non-destructive because the sleep-triggered
/// stop may still be draining when wake fires: the frontend needs to be
/// able to check again once it finishes, rather than have the first check
/// burn the id before a resume was actually attempted.
pub fn peek_sleep_paused_meeting(state: Arc<AppState>) -> Option<String> {
    state.peek_sleep_paused_meeting()
}

/// Clear the meeting id paused by the system-sleep handler. The frontend
/// calls this after a resume actually starts, or after the user explicitly
/// declines to resume. `launch_meeting` also clears it unconditionally on
/// every recording start, so a resume that goes through the normal start
/// path never needs this to avoid re-offering the same meeting later.
pub fn clear_sleep_paused_meeting(state: Arc<AppState>) {
    state.clear_sleep_paused_meeting();
}

#[cfg(test)]
mod failed_start_recovery {
    use crate::meeting_access::{MeetingDeleteBlockReason, MeetingRecoveryError};
    use crate::state::AppState;
    use crate::state_machine::AppStateMachine;
    use crate::test_helpers::fixtures::{sample_meeting, test_db};
    use std::sync::{Arc, Mutex};

    fn fixture(with_segments: bool) -> (Arc<AppState>, tempfile::TempDir) {
        let (db, dir) = test_db();
        let (_audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let actor = crate::pipeline::EngineActorHandle::spawn(
            audio_rx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(|_| Err("No engine in failed-start recovery fixture".into())),
        )
        .unwrap();
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        let mut state = AppState::new(
            cmd_tx,
            Arc::new(actor),
            Arc::new(db),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        );
        state.recordings_root = dir.path().join("recordings");
        *state.machine.lock().unwrap() = AppStateMachine::Ready {
            profile: crate::engine::default_transcription_profile(),
        };
        for id in ["A", "B"] {
            let mut meeting = sample_meeting(id);
            meeting.ended_at = None;
            if !with_segments {
                meeting.segments.clear();
                meeting.recording_sessions.clear();
            }
            state.db.save_meeting(&meeting).unwrap();
            let recorder = crate::audio::recorder::MeetingRecorder::start(
                state.recordings_root.join(id).join("0.ogg"),
                48_000,
                1,
                opus::Channels::Mono,
            )
            .unwrap();
            recorder.push(&vec![0.1; 960]);
            drop(recorder);
            assert!(state.has_recorded_audio(id).unwrap());
        }
        (Arc::new(state), dir)
    }

    #[test]
    fn failed_resume_recovers_only_its_owned_meeting() {
        let (state, _dir) = fixture(true);
        let before_b = serde_json::to_value(state.db.load_meeting("B").unwrap()).unwrap();
        let result = crate::async_runtime::block_on(super::resume_meeting_recording(
            Arc::clone(&state),
            "A".into(),
            crate::progress::ProgressChannel::new(|_| {}),
        ));
        assert!(result.is_err(), "fixture has no loaded engine");
        assert!(state.db.load_meeting("A").unwrap().ended_at.is_some());
        assert_eq!(
            serde_json::to_value(state.db.load_meeting("B").unwrap()).unwrap(),
            before_b,
            "runtime recovery must not mutate an unowned meeting"
        );
        assert_eq!(
            crate::commands::get_meeting_delete_block(&state, "A").unwrap(),
            None
        );
    }

    #[test]
    fn recovery_does_not_resurrect_an_unowned_meeting_deleted_after_load() {
        let (state, _dir) = fixture(false);
        let lease = state.meeting_access.reserve("A").unwrap();
        lease.set_phase(MeetingDeleteBlockReason::Finalizing);
        let (loaded_tx, loaded_rx) = crossbeam_channel::unbounded();
        let (release_tx, release_rx) = crossbeam_channel::unbounded();
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        let handle = Arc::clone(&state);
        let writer = std::thread::spawn(move || {
            let result = handle.recover_failed_meeting_start_with("A", Some(&lease), &|id| {
                // This existing audio-check seam is after load and before
                // save; remember real fixture audio before any deletion.
                let has_audio = handle.has_recorded_audio(id)?;
                loaded_tx.send(id.to_string()).unwrap();
                release_rx.recv().unwrap();
                Ok(has_audio)
            });
            drop(lease);
            done_tx.send(result).unwrap();
        });
        let mut loaded_unowned = false;
        let result = loop {
            crossbeam_channel::select! {
                recv(loaded_rx) -> id => {
                    let Ok(id) = id else { break done_rx.recv().unwrap(); };
                    if id == "B" {
                        loaded_unowned = true;
                        crate::commands::delete_meeting(Arc::clone(&state), id).unwrap();
                    }
                    release_tx.send(()).unwrap();
                }
                recv(done_rx) -> result => break result.unwrap(),
            }
        };
        writer.join().unwrap();
        result.unwrap();
        if !loaded_unowned {
            crate::commands::delete_meeting(Arc::clone(&state), "B".into()).unwrap();
        }
        assert!(
            !state.db.meeting_exists("B").unwrap(),
            "recovery recreated B after its deletion was authorized"
        );
        assert!(!loaded_unowned, "runtime recovery loaded an unowned ID");
    }

    #[test]
    fn recovery_owns_target_through_audio_only_save_then_releases_lease() {
        let (state, _dir) = fixture(false);
        let before = serde_json::to_value(state.db.load_meeting("A").unwrap()).unwrap();
        let audio_path = state.recordings_root.join("A/0.ogg");
        let audio = std::fs::read(&audio_path).unwrap();
        let lease = state.meeting_access.reserve("A").unwrap();
        lease.set_phase(MeetingDeleteBlockReason::Finalizing);
        let (loaded_tx, loaded_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let handle = Arc::clone(&state);
        let writer = std::thread::spawn(move || {
            let result = handle.recover_failed_meeting_start_with("A", Some(&lease), &|id| {
                assert_eq!(id, "A", "runtime must not inspect another ID");
                let has_audio = handle.has_recorded_audio(id)?;
                loaded_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(has_audio)
            });
            drop(lease);
            result
        });
        loaded_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let delete_a = crate::commands::delete_meeting(Arc::clone(&state), "A".into());
        let resume_a = crate::async_runtime::block_on(super::resume_meeting_recording(
            Arc::clone(&state),
            "A".into(),
            crate::progress::ProgressChannel::new(|_| {}),
        ));
        let delete_b = crate::commands::delete_meeting(Arc::clone(&state), "B".into());
        let during = serde_json::to_value(state.db.load_meeting("A").unwrap()).unwrap();
        let during_audio = std::fs::read(&audio_path).unwrap();
        release_tx.send(()).unwrap();
        assert_eq!(writer.join().unwrap().unwrap(), 1);
        assert!(delete_a.is_err());
        assert!(resume_a.is_err());
        delete_b.unwrap();
        assert_eq!(during, before);
        assert_eq!(during_audio, audio);
        assert!(!state.db.meeting_exists("B").unwrap());
        assert!(!state.recordings_root.join("B").exists());
        let recovered = state.db.load_meeting("A").unwrap();
        assert!(
            recovered.ended_at.is_some(),
            "audio-only header is preserved"
        );
        assert!(recovered.segments.is_empty());
        assert_eq!(std::fs::read(&audio_path).unwrap(), audio);
        assert_eq!(
            crate::commands::get_meeting_delete_block(&state, "A").unwrap(),
            None
        );
        crate::commands::delete_meeting(Arc::clone(&state), "A".into()).unwrap();
        assert!(!state.db.meeting_exists("A").unwrap());
        assert!(!audio_path.exists());
    }

    #[test]
    fn deleted_target_is_not_recreated_by_late_recovery_or_resume() {
        let (state, _dir) = fixture(false);
        let before_b = serde_json::to_value(state.db.load_meeting("B").unwrap()).unwrap();
        crate::commands::delete_meeting(Arc::clone(&state), "A".into()).unwrap();
        let lease = state.meeting_access.reserve("A").unwrap();
        let result = state.recover_failed_meeting_start("A", Some(&lease));
        drop(lease);
        assert!(
            matches!(result, Err(MeetingRecoveryError::Missing(ref id)) if id == "A"),
            "recovery must not upsert a deleted header; got {result:?}"
        );
        let resume = crate::async_runtime::block_on(super::resume_meeting_recording(
            Arc::clone(&state),
            "A".into(),
            crate::progress::ProgressChannel::new(|_| {}),
        ));
        assert!(resume.is_err());
        assert!(!state.db.meeting_exists("A").unwrap());
        assert!(!state.recordings_root.join("A").exists());
        assert_eq!(
            crate::commands::get_meeting_delete_block(&state, "A").unwrap(),
            None
        );
        assert_eq!(
            serde_json::to_value(state.db.load_meeting("B").unwrap()).unwrap(),
            before_b
        );
    }

    #[test]
    fn recovery_keeps_the_reservation_until_the_last_writer_drops() {
        let (state, _dir) = fixture(false);
        let lease = state.meeting_access.reserve("A").unwrap();
        let writer = lease.clone();
        assert_eq!(
            state
                .recover_failed_meeting_start("A", Some(&lease))
                .unwrap(),
            1
        );
        drop(lease);
        assert_eq!(
            crate::commands::get_meeting_delete_block(&state, "A").unwrap(),
            Some(MeetingDeleteBlockReason::Finalizing)
        );
        assert!(matches!(
            crate::commands::delete_meeting(Arc::clone(&state), "A".into()),
            Err(crate::meeting_access::MeetingDeleteError::Blocked(
                MeetingDeleteBlockReason::Finalizing
            ))
        ));
        drop(writer);
        assert_eq!(
            crate::commands::get_meeting_delete_block(&state, "A").unwrap(),
            None
        );
    }

    #[test]
    fn failed_audio_probe_is_reported_apart_from_database_errors() {
        let (state, _dir) = fixture(false);
        let before = serde_json::to_value(state.db.load_meeting("A").unwrap()).unwrap();
        let lease = state.meeting_access.reserve("A").unwrap();
        let result =
            state.recover_failed_meeting_start_with("A", Some(&lease), &|_| Err("probe".into()));
        assert!(matches!(result, Err(MeetingRecoveryError::Audio(ref e)) if e == "probe"));
        assert_eq!(
            serde_json::to_value(state.db.load_meeting("A").unwrap()).unwrap(),
            before
        );
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    use super::report_probe_outcome;
    use super::{
        MEETING_FLUSH_THRESHOLD, PipelineMode, SystemAudioPlan, SystemAudioReason,
        apply_system_audio_plan, build_meeting_on_segment, capture_and_diarize_after_probe,
        dictation_live_preview, meeting_header, paste_failure_notification_text,
        persist_unflushed_segments, system_audio_plan,
    };
    use crate::engine::{TranscriptionSegment, default_transcription_profile};
    use crate::progress::ProgressChannel;
    use crate::state::MeetingAccumulator;
    use crate::test_helpers::fixtures::test_db;
    use chrono::Utc;
    use std::sync::{Arc, Mutex};

    fn test_segment(text: &str, is_final: bool) -> TranscriptionSegment {
        TranscriptionSegment {
            text: text.to_string(),
            start_time: 0.0,
            end_time: 0.0,
            is_final,
            language: None,
            confidence: None,
            speaker: None,
        }
    }

    #[test]
    fn build_meeting_on_segment_rolls_back_persisted_count_on_flush_failure() {
        // No upsert_meeting_header call for this id: the meetings row does not
        // exist, so append_segments fails on the segments.meeting_id foreign
        // key, exercising the same failure the fix guards against.
        let (db, _dir) = test_db();
        let db = Arc::new(db);

        let accumulator = Arc::new(Mutex::new(Some(MeetingAccumulator {
            write_lease: None,
            id: "missing-meeting".to_string(),
            title: "Ghost".to_string(),
            existing_segments: Vec::new(),
            new_segments: Vec::new(),
            recording_sessions: Vec::new(),
            session_started_at: Utc::now(),
            transcription_profile: default_transcription_profile(),
            summary: None,
            summary_is_stale: false,
            summary_model: None,
            summary_generated_at: None,
            structured_summary: None,
            notes: None,
            calendar_event_id: None,
            participants: Vec::new(),
            persisted_new_count: 0,
        })));

        let channel: ProgressChannel<TranscriptionSegment> = ProgressChannel::new(|_| {});
        let on_segment = build_meeting_on_segment(
            channel,
            Arc::clone(&accumulator),
            db,
            Arc::new(Mutex::new(())),
            None,
        );

        for i in 0..MEETING_FLUSH_THRESHOLD {
            on_segment(TranscriptionSegment {
                text: format!("segment {i}"),
                start_time: i as f64,
                end_time: i as f64 + 1.0,
                is_final: true,
                language: None,
                confidence: None,
                speaker: None,
            });
        }

        let guard = accumulator.lock().unwrap();
        let meeting = guard.as_ref().unwrap();
        assert_eq!(meeting.new_segments.len(), MEETING_FLUSH_THRESHOLD);
        assert_eq!(
            meeting.persisted_new_count, 0,
            "flush failed (FK violation) so the batch must be retried, not lost"
        );
    }

    #[test]
    fn build_meeting_on_segment_skips_non_finals_for_persistence() {
        let (db, _dir) = test_db();
        let db = Arc::new(db);

        let accumulator = Arc::new(Mutex::new(Some(MeetingAccumulator {
            write_lease: None,
            id: "live-only".to_string(),
            title: "Live".to_string(),
            existing_segments: Vec::new(),
            new_segments: Vec::new(),
            recording_sessions: Vec::new(),
            session_started_at: Utc::now(),
            transcription_profile: default_transcription_profile(),
            summary: None,
            summary_is_stale: false,
            summary_model: None,
            summary_generated_at: None,
            structured_summary: None,
            notes: None,
            calendar_event_id: None,
            participants: Vec::new(),
            persisted_new_count: 0,
        })));

        let channel: ProgressChannel<TranscriptionSegment> = ProgressChannel::new(|_| {});
        let on_segment = build_meeting_on_segment(
            channel,
            Arc::clone(&accumulator),
            db,
            Arc::new(Mutex::new(())),
            None,
        );

        on_segment(test_segment("pending", false));
        on_segment(test_segment("hello", true));
        on_segment(test_segment("world", false));

        let guard = accumulator.lock().unwrap();
        let meeting = guard.as_ref().unwrap();
        assert_eq!(meeting.new_segments.len(), 1);
        assert_eq!(meeting.new_segments[0].text, "hello");
        assert!(meeting.new_segments[0].is_final);
        assert_eq!(meeting.persisted_new_count, 0);
    }

    fn live_accumulator(id: &str) -> MeetingAccumulator {
        MeetingAccumulator {
            write_lease: None,
            id: id.to_string(),
            title: "Live".to_string(),
            existing_segments: Vec::new(),
            new_segments: Vec::new(),
            recording_sessions: Vec::new(),
            session_started_at: Utc::now(),
            transcription_profile: default_transcription_profile(),
            summary: None,
            summary_is_stale: false,
            summary_model: None,
            summary_generated_at: None,
            structured_summary: None,
            notes: None,
            calendar_event_id: None,
            participants: Vec::new(),
            persisted_new_count: 0,
        }
    }

    fn timed_segment(i: usize, is_final: bool) -> TranscriptionSegment {
        TranscriptionSegment {
            text: format!("segment {i}"),
            start_time: i as f64,
            end_time: i as f64 + 0.5,
            is_final,
            language: None,
            confidence: None,
            speaker: None,
        }
    }

    #[test]
    fn on_demand_flush_persists_the_unflushed_finals_once() {
        let (db, _dir) = test_db();
        let db = Arc::new(db);
        let accumulator = live_accumulator("live-flush");
        db.upsert_meeting_header(&meeting_header(&accumulator))
            .unwrap();
        let accumulator = Arc::new(Mutex::new(Some(accumulator)));
        let channel: ProgressChannel<TranscriptionSegment> = ProgressChannel::new(|_| {});
        let on_segment = build_meeting_on_segment(
            channel,
            Arc::clone(&accumulator),
            Arc::clone(&db),
            Arc::new(Mutex::new(())),
            None,
        );

        for i in 0..3 {
            on_segment(timed_segment(i, true));
        }
        on_segment(timed_segment(3, false));
        assert!(db.load_meeting("live-flush").unwrap().segments.is_empty());

        assert_eq!(persist_unflushed_segments(&accumulator, &db, 1), 3);
        let flushed = db.load_meeting("live-flush").unwrap().segments;
        assert_eq!(
            flushed.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(),
            ["segment 0", "segment 1", "segment 2"],
            "finals only, the tentative stays out"
        );
        {
            let guard = accumulator.lock().unwrap();
            let meeting = guard.as_ref().unwrap();
            assert_eq!(meeting.persisted_new_count, meeting.new_segments.len());
        }
        assert_eq!(persist_unflushed_segments(&accumulator, &db, 1), 0);

        for i in 3..3 + MEETING_FLUSH_THRESHOLD {
            on_segment(timed_segment(i, true));
        }
        let segments = db.load_meeting("live-flush").unwrap().segments;
        assert_eq!(
            segments.len(),
            3 + MEETING_FLUSH_THRESHOLD,
            "no duplicate rows"
        );
        for (i, segment) in segments.iter().enumerate() {
            assert_eq!(segment.text, format!("segment {i}"));
            assert_eq!(segment.start_time, i as f64, "timestamps kept as recorded");
        }
    }

    #[test]
    fn on_demand_flush_failure_is_retried() {
        let (db, _dir) = test_db();
        let accumulator = Mutex::new(Some(live_accumulator("missing-meeting")));
        accumulator
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .new_segments
            .push(timed_segment(0, true));

        assert_eq!(persist_unflushed_segments(&accumulator, &db, 1), 0);
        assert_eq!(
            accumulator
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .persisted_new_count,
            0
        );
    }

    #[test]
    fn dictation_live_preview_joins_confirmed_and_tentative() {
        assert_eq!(dictation_live_preview("", "hello"), "hello");
        assert_eq!(dictation_live_preview("hello", ""), "hello");
        assert_eq!(dictation_live_preview("hello", "world"), "hello world");
        assert_eq!(dictation_live_preview("hello ", "world"), "hello world");
        assert_eq!(dictation_live_preview("hello", " world"), "hello world");
    }

    #[test]
    fn paste_failure_notification_mentions_accessibility_when_that_is_the_cause() {
        let (title, body) = paste_failure_notification_text(
            false,
            crate::clipboard::ACCESSIBILITY_STALE_ERROR,
            true,
        );
        assert_eq!(title, "Copied. Press ⌘V");
        assert!(body.contains("Accessibility permission"));
        assert!(body.contains("saved to history"));

        let (title_not_saved, body_not_saved) = paste_failure_notification_text(
            false,
            crate::clipboard::ACCESSIBILITY_STALE_ERROR,
            false,
        );
        assert_eq!(title_not_saved, "Copied. Press ⌘V");
        assert!(body_not_saved.contains("Accessibility permission"));
        assert!(!body_not_saved.contains("saved to history"));
    }

    #[test]
    fn paste_failure_notification_falls_back_to_a_generic_message() {
        let (title, body) =
            paste_failure_notification_text(false, "Enigo init: some OS error", true);
        assert_eq!(title, "Paste failed");
        assert!(!body.contains("Accessibility permission"));
        assert!(body.contains("saved to history"));

        let (title_not_saved, body_not_saved) =
            paste_failure_notification_text(false, "Enigo init: some OS error", false);
        assert_eq!(title_not_saved, "Paste failed");
        assert!(!body_not_saved.contains("Accessibility permission"));
        assert!(!body_not_saved.contains("saved to history"));
    }

    #[test]
    fn paste_failure_notification_does_not_claim_copied_when_copy_failed() {
        let copy_failed = format!(
            "{} (no pasteboard)",
            crate::clipboard::ACCESSIBILITY_STALE_ERROR
        );
        let (title, body) = paste_failure_notification_text(false, &copy_failed, true);
        assert_eq!(title, "Paste failed");
        assert!(!body.contains("Copied"));
        assert!(body.contains("saved to history"));
    }

    #[test]
    fn paste_failure_notification_is_localized_to_french() {
        let (title, body) = paste_failure_notification_text(
            true,
            crate::clipboard::ACCESSIBILITY_STALE_ERROR,
            true,
        );
        assert_eq!(title, "Copié. Appuyez sur ⌘V");
        assert!(body.contains("Accessibilité"));
        assert!(body.contains("l'historique"));

        let (title_not_saved, body_not_saved) = paste_failure_notification_text(
            true,
            crate::clipboard::ACCESSIBILITY_STALE_ERROR,
            false,
        );
        assert_eq!(title_not_saved, "Copié. Appuyez sur ⌘V");
        assert!(body_not_saved.contains("Accessibilité"));
        assert!(!body_not_saved.contains("l'historique"));
    }

    #[test]
    fn tap_probe_failure_downgrades_to_single_stream() {
        assert_eq!(
            capture_and_diarize_after_probe(true, false, true),
            (false, false)
        );
        assert_eq!(
            capture_and_diarize_after_probe(true, true, true),
            (true, true)
        );
        assert_eq!(
            capture_and_diarize_after_probe(true, true, false),
            (true, false)
        );
        assert_eq!(
            capture_and_diarize_after_probe(false, true, true),
            (false, false)
        );
    }

    /// SOU-119 AC1/AC2: the defect was here, in the caller, not in the
    /// helper: this path emitted `SystemAudioStatus` straight on the
    /// AppHandle and stored nothing, so a webview that reloaded right after
    /// found `None`. `report_probe_outcome` is the whole failure branch of
    /// the probe, generic only so it can run without CoreAudio.
    #[cfg(target_os = "macos")]
    #[test]
    fn probe_failure_is_stored_for_a_reloaded_webview() {
        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        crate::audio::capture::status_test_support::reset();

        let outcome = report_probe_outcome::<()>(Err(
            "AudioHardwareCreateProcessTap failed (560227702)".into(),
        ));

        assert!(outcome.is_none());
        let stored = crate::commands::get_system_audio_status().expect("status must be stored");
        assert!(!stored.active);
        assert_eq!(
            stored.reason_code,
            Some(SystemAudioReason::ProbeFailed),
            "CreateProcessTap is not a verified permission denial"
        );
        assert!(stored.reason.is_some(), "the raw detail is kept too");
    }

    /// SOU-119 AC3: the same, for the branch that used to emit nothing at
    /// all. `apply_system_audio_plan` is what `start_pipeline_blocking` runs
    /// before it touches the capture thread.
    #[test]
    fn a_skipped_leg_is_emitted_and_stored_before_capture_starts() {
        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        crate::audio::capture::status_test_support::reset();

        let attempt =
            apply_system_audio_plan(system_audio_plan(PipelineMode::Meeting, false, true));

        assert!(!attempt, "nothing to attempt with the setting off");
        let stored = crate::commands::get_system_audio_status().expect("status must be stored");
        assert!(!stored.active);
        assert_eq!(stored.reason_code, Some(SystemAudioReason::Disabled));
    }

    /// Dictation has no system-audio leg: storing a status for it would show
    /// up on the meeting screen of whatever runs next.
    #[test]
    fn a_dictation_session_stores_no_system_audio_status() {
        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        crate::audio::capture::status_test_support::reset();

        let attempt =
            apply_system_audio_plan(system_audio_plan(PipelineMode::Dictation, true, true));

        assert!(!attempt);
        assert!(crate::commands::get_system_audio_status().is_none());
    }

    #[test]
    fn an_attempted_leg_stores_nothing_yet() {
        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        crate::audio::capture::status_test_support::reset();

        let attempt = apply_system_audio_plan(system_audio_plan(PipelineMode::Meeting, true, true));

        assert!(attempt, "the probe decides from here");
        assert!(
            crate::commands::get_system_audio_status().is_none(),
            "the probe or the capture thread reports the outcome, not the plan"
        );
    }

    /// SOU-119 AC3: the two "we never even tried" cases each carry their own
    /// reason instead of leaving the status at `None`.
    #[test]
    fn skipped_system_audio_names_why_it_was_skipped() {
        assert_eq!(
            system_audio_plan(PipelineMode::Meeting, false, true),
            SystemAudioPlan::Skip(Some(SystemAudioReason::Disabled))
        );
        assert_eq!(
            system_audio_plan(PipelineMode::Meeting, true, false),
            SystemAudioPlan::Skip(Some(SystemAudioReason::Unsupported)),
            "an unsupported platform must not be reported as a disabled setting"
        );
    }

    #[test]
    fn meeting_with_the_setting_on_attempts_the_tap() {
        assert_eq!(
            system_audio_plan(PipelineMode::Meeting, true, true),
            SystemAudioPlan::Attempt
        );
    }

    /// Dictation has no system-audio leg, so it must not store a status that
    /// would then show up on the next meeting.
    #[test]
    fn dictation_reports_no_system_audio_reason() {
        assert_eq!(
            system_audio_plan(PipelineMode::Dictation, true, true),
            SystemAudioPlan::Skip(None)
        );
        assert_eq!(
            system_audio_plan(PipelineMode::Dictation, false, false),
            SystemAudioPlan::Skip(None)
        );
    }

    /// SOU-260: capture is asked to start while the engine is still being
    /// reset, not after. Stop can precede readiness; only an effectively
    /// enabled diagnostic then receives the successful-start confirmation.
    #[test]
    fn capture_starts_before_the_engine_is_ready() {
        use crate::audio::start_gate::CaptureStartGate;
        use crate::engine::mock::MockEngine;
        use crate::state::AudioCommand;
        use std::time::{Duration, Instant};

        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        for (mode, diagnostic) in [
            (PipelineMode::Dictation, true),
            (PipelineMode::Meeting, false),
            (PipelineMode::Meeting, true),
        ] {
            let (db, _dir) = test_db();
            crate::settings::AppSettings {
                meeting_audio_retention: crate::settings::MeetingAudioRetention::Keep7d,
                capture_system_audio: false,
                ..Default::default()
            }
            .save(&db)
            .unwrap();
            let (recording_target, expect_confirmation) = match mode {
                PipelineMode::Dictation => (None, false),
                PipelineMode::Meeting => (
                    Some(super::RecordingTarget {
                        path: std::env::temp_dir().join("start-confirmation-test/0.ogg"),
                        write_lease: None,
                    }),
                    diagnostic,
                ),
            };
            let (_audio_tx, audio_rx) = crossbeam_channel::unbounded();
            let reset = Duration::from_millis(400);
            let mock = Mutex::new(Some(MockEngine::new().with_reset_delay(reset)));
            let actor = crate::pipeline::EngineActorHandle::spawn(
                audio_rx,
                Arc::new(std::sync::atomic::AtomicU64::new(0)),
                Arc::new(Mutex::new(None)),
                Box::new(move |_| {
                    mock.lock()
                        .unwrap()
                        .take()
                        .map(|m| Box::new(m) as Box<dyn crate::engine::TranscriptionEngine>)
                        .ok_or_else(|| "taken".to_string())
                }),
            )
            .unwrap();
            actor
                .load_model(
                    default_transcription_profile(),
                    std::path::PathBuf::from("/tmp"),
                )
                .unwrap();
            // Make the next start pay a real reset.
            actor.debug_transcribe(Vec::new()).unwrap();

            let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<AudioCommand>();
            let gate = CaptureStartGate::new();
            gate.begin(7);
            let clicked = Instant::now();
            let result = std::thread::scope(|scope| {
                let start = scope.spawn(|| {
                    super::start_pipeline_blocking(
                        &actor,
                        &cmd_tx,
                        &db,
                        &gate,
                        None,
                        diagnostic,
                        7,
                        mode,
                        Vec::new(),
                        recording_target,
                        Box::new(|_| {}),
                    )
                });
                let first = cmd_rx
                    .recv_timeout(reset)
                    .expect("capture is started before the engine reset ends");
                let capture_after = clicked.elapsed();
                assert!(matches!(first, AudioCommand::Start { session_id: 7, .. }));
                assert!(
                    capture_after < reset,
                    "capture asked after {capture_after:?}, the reset takes {reset:?}"
                );
                assert!(!start.is_finished(), "the engine is still resetting");
                assert!(gate.halt(|| {
                    cmd_tx.send(AudioCommand::Stop).unwrap();
                }));
                assert!(matches!(cmd_rx.recv().unwrap(), AudioCommand::Stop));
                assert!(cmd_rx.is_empty(), "no confirmation before engine readiness");
                start.join().unwrap()
            });
            assert!(result.is_ok(), "{result:?}");
            if expect_confirmation {
                assert!(matches!(
                    cmd_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
                    AudioCommand::ConfirmStart { session_id: 7 }
                ));
            } else {
                assert!(cmd_rx.is_empty(), "inactive diagnostic adds no command");
            }
            assert!(clicked.elapsed() >= reset);
            let _ = actor.stop_session(Duration::from_secs(1));
        }
    }

    #[test]
    fn failed_engine_readiness_discards_by_session_without_confirmation() {
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let result = std::thread::scope(|scope| {
            let failed_start = scope.spawn(|| {
                super::finish_capture_start(Err("engine start failed".into()), &cmd_tx, 7, true)
            });
            match cmd_rx
                .recv_timeout(std::time::Duration::from_secs(1))
                .unwrap()
            {
                crate::state::AudioCommand::Discard { session_id, done } => {
                    assert_eq!(session_id, 7);
                    done.send(()).unwrap();
                }
                crate::state::AudioCommand::Start { .. }
                | crate::state::AudioCommand::ConfirmStart { .. }
                | crate::state::AudioCommand::Stop
                | crate::state::AudioCommand::SetClamshellDevice(_)
                | crate::state::AudioCommand::SetInputPolicy { .. }
                | crate::state::AudioCommand::RefreshInputRoute => panic!("expected keyed discard"),
            }
            failed_start.join().unwrap()
        });
        assert_eq!(result, Err("engine start failed".into()));
        assert!(cmd_rx.is_empty());
    }

    // ---- SOU-326: a dictation started while its model is unloaded ----

    const LOAD: std::time::Duration = std::time::Duration::from_millis(400);
    /// 20 ms of audio at the mock engine's 24 kHz: not a divisor of its
    /// frame, so frames straddle chunks.
    const TICK: usize = 480;

    /// An actor whose model was loaded once, then unloaded by the idle
    /// timeout. Loading it again takes [`LOAD`]; the returned log is what
    /// that reloaded engine is fed.
    fn actor_with_unloaded_model() -> (
        crate::pipeline::EngineActorHandle,
        crossbeam_channel::Sender<crate::audio::AudioMessage>,
        Arc<Mutex<Vec<f32>>>,
    ) {
        use crate::engine::mock::MockEngine;
        let reloaded = MockEngine::new();
        let fed = reloaded.fed_audio_handle();
        let engines = Mutex::new(std::collections::VecDeque::from([
            (std::time::Duration::ZERO, MockEngine::new()),
            (LOAD, reloaded),
        ]));
        let (audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let actor = crate::pipeline::EngineActorHandle::spawn(
            audio_rx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(move |_| {
                let (delay, engine) = engines
                    .lock()
                    .unwrap()
                    .pop_front()
                    .ok_or_else(|| "no engine left".to_string())?;
                std::thread::sleep(delay);
                Ok(Box::new(engine) as Box<dyn crate::engine::TranscriptionEngine>)
            }),
        )
        .unwrap();
        load_mock_model(&actor).unwrap();
        actor.unload_model().unwrap();
        (actor, audio_tx, fed)
    }

    fn load_mock_model(actor: &crate::pipeline::EngineActorHandle) -> Result<(), String> {
        actor
            .load_model(
                default_transcription_profile(),
                std::path::PathBuf::from("/tmp"),
            )
            .map(|_| ())
    }

    /// Chunk `index` of session 7: its samples are their own position in
    /// the recording, counted from 1 so padding cannot pass for audio.
    fn spoken_chunk(index: usize) -> crate::audio::AudioMessage {
        crate::audio::AudioMessage::Chunk(crate::audio::AudioChunk {
            queue_permit: None,
            session_id: 7,
            samples: (index * TICK..(index + 1) * TICK)
                .map(|sample| (sample + 1) as f32)
                .collect(),
            captured_at: std::time::Instant::now(),
            speaker: None,
        })
    }

    fn spoken(chunks: usize) -> Vec<f32> {
        (0..chunks * TICK)
            .map(|sample| (sample + 1) as f32)
            .collect()
    }

    #[test]
    fn a_dictation_on_an_unloaded_model_is_captured_from_the_shortcut() {
        use crate::audio::start_gate::CaptureStartGate;
        use crate::state::AudioCommand;
        use std::time::{Duration, Instant};

        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        let (db, _dir) = test_db();
        let (actor, audio_tx, fed) = actor_with_unloaded_model();
        let expected = actor
            .remembered_engine_info(&default_transcription_profile())
            .expect("requirements of the model the idle timeout unloaded");
        assert!(actor.loaded_engine_info().is_none());

        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<AudioCommand>();
        let gate = CaptureStartGate::new();
        gate.begin(7);
        let pressed = Instant::now();
        let result = std::thread::scope(|scope| {
            let start = scope.spawn(|| {
                super::start_dictation_loading_blocking(
                    &actor,
                    &cmd_tx,
                    &db,
                    &gate,
                    None,
                    7,
                    &expected,
                    || load_mock_model(&actor),
                    Box::new(|_| {}),
                )
            });
            let first = cmd_rx
                .recv_timeout(LOAD)
                .expect("capture is started before the model has loaded");
            assert!(matches!(
                first,
                AudioCommand::Start {
                    session_id: 7,
                    target_sample_rate: crate::constants::SAMPLE_RATE,
                    capture_system_audio: false,
                    diarize: false,
                    record_path: None,
                    ..
                }
            ));
            assert!(pressed.elapsed() < LOAD);
            // Said while the model loads: nothing reads the queue yet.
            for index in 0..25 {
                audio_tx.send(spoken_chunk(index)).unwrap();
            }
            assert!(!start.is_finished(), "the model is still loading");
            start.join().unwrap()
        });
        assert!(result.is_ok(), "{result:?}");
        assert!(pressed.elapsed() >= LOAD);
        assert!(actor.loaded_engine_info().is_some());

        // Live audio once the engine caught up, then the stop.
        for index in 25..50 {
            audio_tx.send(spoken_chunk(index)).unwrap();
        }
        audio_tx
            .send(crate::audio::AudioMessage::EndOfStream { session_id: 7 })
            .unwrap();
        actor.stop_session(Duration::from_secs(5)).unwrap();
        assert_eq!(
            *fed.lock().unwrap(),
            spoken(50),
            "every sample exactly once, in the order it was said"
        );
    }

    /// SOU-045: push-to-talk released before the model has loaded. Capture
    /// ends at the release, and what was said until then is transcribed in
    /// full once the engine is there.
    #[test]
    fn a_stop_while_the_model_loads_still_transcribes_everything_that_was_said() {
        use crate::audio::start_gate::CaptureStartGate;
        use crate::state::AudioCommand;
        use std::time::Duration;

        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        let (db, _dir) = test_db();
        let (actor, audio_tx, fed) = actor_with_unloaded_model();
        let expected = actor
            .remembered_engine_info(&default_transcription_profile())
            .unwrap();

        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<AudioCommand>();
        let gate = CaptureStartGate::new();
        gate.begin(7);
        let result = std::thread::scope(|scope| {
            let start = scope.spawn(|| {
                super::start_dictation_loading_blocking(
                    &actor,
                    &cmd_tx,
                    &db,
                    &gate,
                    None,
                    7,
                    &expected,
                    || load_mock_model(&actor),
                    Box::new(|_| {}),
                )
            });
            assert!(matches!(
                cmd_rx.recv_timeout(LOAD).unwrap(),
                AudioCommand::Start { session_id: 7, .. }
            ));
            for index in 0..10 {
                audio_tx.send(spoken_chunk(index)).unwrap();
            }
            // The release: the microphone stops now, not after the load.
            assert!(gate.halt(|| {
                cmd_tx.send(AudioCommand::Stop).unwrap();
            }));
            assert!(matches!(cmd_rx.recv().unwrap(), AudioCommand::Stop));
            audio_tx
                .send(crate::audio::AudioMessage::EndOfStream { session_id: 7 })
                .unwrap();
            assert!(!start.is_finished(), "released while the model loads");
            start.join().unwrap()
        });
        assert!(result.is_ok(), "{result:?}");
        assert!(gate.start_in_flight(), "the caller replays the stop");

        // The replayed stop.
        actor.stop_session(Duration::from_secs(5)).unwrap();
        assert_eq!(*fed.lock().unwrap(), spoken(10));
    }

    /// SOU-045: push-to-talk released before the start path opened the gate
    /// (it was still looking up the model). The microphone is cut as soon as
    /// it opens, not after the load, and the session ends with nothing said.
    #[test]
    fn a_stop_before_the_gate_opens_cuts_capture_before_the_model_loads() {
        use crate::audio::start_gate::CaptureStartGate;
        use crate::state::AudioCommand;
        use std::time::{Duration, Instant};

        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        let (db, _dir) = test_db();
        let (actor, audio_tx, fed) = actor_with_unloaded_model();
        let expected = actor
            .remembered_engine_info(&default_transcription_profile())
            .unwrap();

        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<AudioCommand>();
        let gate = CaptureStartGate::new();
        gate.announce();
        // The release: no session yet, so nothing to stop, but it is kept.
        assert!(gate.halt(|| panic!("capture has not started")));
        assert!(cmd_rx.is_empty());
        gate.begin(7);
        assert!(gate.stop_requested(), "the HUD must not invite speech");

        let pressed = Instant::now();
        let result = std::thread::scope(|scope| {
            let start = scope.spawn(|| {
                super::start_dictation_loading_blocking(
                    &actor,
                    &cmd_tx,
                    &db,
                    &gate,
                    None,
                    7,
                    &expected,
                    || load_mock_model(&actor),
                    Box::new(|_| {}),
                )
            });
            assert!(matches!(
                cmd_rx.recv_timeout(LOAD).unwrap(),
                AudioCommand::Start { session_id: 7, .. }
            ));
            assert!(matches!(
                cmd_rx.recv_timeout(LOAD).unwrap(),
                AudioCommand::Stop
            ));
            assert!(
                pressed.elapsed() < LOAD,
                "the microphone closed before the model loaded"
            );
            audio_tx
                .send(crate::audio::AudioMessage::EndOfStream { session_id: 7 })
                .unwrap();
            start.join().unwrap()
        });
        assert!(result.is_ok(), "{result:?}");
        assert!(pressed.elapsed() >= LOAD, "the model still loads");
        assert!(gate.start_in_flight(), "the caller replays the stop");

        // The replayed stop: nothing was said, nothing is transcribed.
        actor.stop_session(Duration::from_secs(5)).unwrap();
        assert!(fed.lock().unwrap().is_empty());
        assert!(cmd_rx.is_empty(), "no second stop, no discard");
    }

    /// A stop once the model has loaded and the session exists is not the
    /// gate's any more: capture runs until the normal stop.
    #[test]
    fn a_stop_after_the_model_loaded_goes_the_normal_way() {
        use crate::audio::start_gate::CaptureStartGate;
        use crate::state::AudioCommand;
        use std::time::Duration;

        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        let (db, _dir) = test_db();
        let (actor, audio_tx, fed) = actor_with_unloaded_model();
        let expected = actor
            .remembered_engine_info(&default_transcription_profile())
            .unwrap();

        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<AudioCommand>();
        let gate = CaptureStartGate::new();
        gate.announce();
        gate.begin(7);
        for index in 0..10 {
            audio_tx.send(spoken_chunk(index)).unwrap();
        }
        super::start_dictation_loading_blocking(
            &actor,
            &cmd_tx,
            &db,
            &gate,
            None,
            7,
            &expected,
            || load_mock_model(&actor),
            Box::new(|_| {}),
        )
        .unwrap();
        gate.settle(7);
        gate.withdraw_announcement();
        assert!(matches!(
            cmd_rx.try_recv().unwrap(),
            AudioCommand::Start { session_id: 7, .. }
        ));

        assert!(!gate.halt(|| panic!("the session stops the normal way")));
        assert!(!gate.stop_requested());
        assert!(cmd_rx.is_empty(), "capture is still running");

        for index in 10..20 {
            audio_tx.send(spoken_chunk(index)).unwrap();
        }
        audio_tx
            .send(crate::audio::AudioMessage::EndOfStream { session_id: 7 })
            .unwrap();
        actor.stop_session(Duration::from_secs(5)).unwrap();
        assert_eq!(*fed.lock().unwrap(), spoken(20));
    }

    /// First load in the process (after launch or a model switch): nothing
    /// is remembered, the engine's declaration opens capture all the same.
    #[test]
    fn a_first_load_is_captured_from_the_shortcut_too() {
        use crate::audio::start_gate::CaptureStartGate;
        use crate::engine::mock::MockEngine;
        use crate::state::AudioCommand;
        use std::time::{Duration, Instant};

        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        let (db, _dir) = test_db();
        let engine = MockEngine::new();
        let fed = engine.fed_audio_handle();
        let engine = Mutex::new(Some(engine));
        let (audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let actor = crate::pipeline::EngineActorHandle::spawn(
            audio_rx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(move |_| {
                std::thread::sleep(LOAD);
                engine
                    .lock()
                    .unwrap()
                    .take()
                    .map(|m| Box::new(m) as Box<dyn crate::engine::TranscriptionEngine>)
                    .ok_or_else(|| "taken".to_string())
            }),
        )
        .unwrap();
        let profile = default_transcription_profile();
        assert!(actor.remembered_engine_info(&profile).is_none());
        let expected = super::capture_requirements_before_load(&actor, &profile)
            .expect("declared by the engine without a load");

        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<AudioCommand>();
        let gate = CaptureStartGate::new();
        gate.begin(7);
        let pressed = Instant::now();
        let result = std::thread::scope(|scope| {
            let start = scope.spawn(|| {
                super::start_dictation_loading_blocking(
                    &actor,
                    &cmd_tx,
                    &db,
                    &gate,
                    None,
                    7,
                    &expected,
                    || load_mock_model(&actor),
                    Box::new(|_| {}),
                )
            });
            assert!(matches!(
                cmd_rx.recv_timeout(LOAD).unwrap(),
                AudioCommand::Start {
                    session_id: 7,
                    target_sample_rate: crate::constants::SAMPLE_RATE,
                    ..
                }
            ));
            assert!(pressed.elapsed() < LOAD);
            for index in 0..25 {
                audio_tx.send(spoken_chunk(index)).unwrap();
            }
            start.join().unwrap()
        });
        assert!(result.is_ok(), "{result:?}");
        audio_tx
            .send(crate::audio::AudioMessage::EndOfStream { session_id: 7 })
            .unwrap();
        actor.stop_session(Duration::from_secs(5)).unwrap();
        assert_eq!(*fed.lock().unwrap(), spoken(25));
    }

    /// Apple Speech learns its rate from the system assets: no capture
    /// before they are loaded, the HUD only says the model is loading.
    #[test]
    fn an_engine_that_declares_nothing_is_not_captured_before_its_first_load() {
        let (actor, _audio_tx, _fed) = actor_with_unloaded_model();
        let apple = crate::engine::TranscriptionProfile {
            engine_id: crate::engine::APPLE_SPEECH_ENGINE_ID.into(),
            backend_id: crate::engine::APPLE_SPEECH_BACKEND_ID.into(),
            model_id: crate::engine::APPLE_SPEECH_MODEL_ID.into(),
            ..default_transcription_profile()
        };
        assert!(super::capture_requirements_before_load(&actor, &apple).is_none());
    }

    #[test]
    fn a_failed_load_discards_what_was_captured_meanwhile() {
        use crate::audio::start_gate::CaptureStartGate;
        use crate::state::AudioCommand;

        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        let (db, _dir) = test_db();
        let (actor, _audio_tx, _fed) = actor_with_unloaded_model();
        let expected = actor
            .remembered_engine_info(&default_transcription_profile())
            .unwrap();

        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<AudioCommand>();
        let gate = CaptureStartGate::new();
        gate.begin(7);
        let result = std::thread::scope(|scope| {
            let start = scope.spawn(|| {
                super::start_dictation_loading_blocking(
                    &actor,
                    &cmd_tx,
                    &db,
                    &gate,
                    None,
                    7,
                    &expected,
                    || Err("model load failed".into()),
                    Box::new(|_| {}),
                )
            });
            assert!(matches!(
                cmd_rx.recv_timeout(LOAD).unwrap(),
                AudioCommand::Start { session_id: 7, .. }
            ));
            match cmd_rx.recv_timeout(LOAD).unwrap() {
                AudioCommand::Discard { session_id, done } => {
                    assert_eq!(session_id, 7);
                    done.send(()).unwrap();
                }
                AudioCommand::Start { .. }
                | AudioCommand::ConfirmStart { .. }
                | AudioCommand::Stop
                | AudioCommand::SetClamshellDevice(_)
                | AudioCommand::SetInputPolicy { .. }
                | AudioCommand::RefreshInputRoute => panic!("expected the capture to be discarded"),
            }
            start.join().unwrap()
        });
        assert_eq!(result, Err("model load failed".into()));
        assert!(actor.loaded_engine_info().is_none());
    }
}
