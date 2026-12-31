//! Starting a recording session: the capture and engine start sequence
//! shared by dictations and meetings, and the launch of a meeting.

use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::Sender;
use tracing::warn;

use super::segment::build_meeting_on_segment;
use crate::app_events::SystemAudioReason;
use crate::audio::start_gate::CaptureStartGate;
use crate::db::Database;
use crate::engine::TranscriptionSegment;
use crate::lock_ext::MutexExt;
use crate::pipeline::{EngineActorHandle, SegmentCallback, SessionConfig, StepEndCallback};
use crate::progress::ProgressChannel;
use crate::state::{AppState, AudioCommand, MeetingAccumulator};
use crate::transcript::MeetingTranscript;

/// Silence after which a meeting is signalled as probably over. The recording
/// view then adds its own grace period before stopping.
const AUTOSTOP_SILENCE: Duration = Duration::from_secs(10 * 60);
/// Longest meeting session auto-stop lets run.
const AUTOSTOP_SESSION_CAP: Duration = Duration::from_secs(4 * 60 * 60);

/// Build a header-only transcript (no segments) for `upsert_meeting_header`.
/// `started_at` follows the first recording session on resume, else this
/// session's start, matching `MeetingAccumulator::into_transcript`.
pub(super) fn meeting_header(acc: &MeetingAccumulator) -> MeetingTranscript {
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

/// Set up and launch a meeting recording (new or resumed). Persists the header
/// up front, stores the accumulator, then starts the engine session off-thread.
pub(crate) async fn launch_meeting(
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
    let begun = begin_capture(state, session_id);
    let res = crate::async_runtime::spawn_blocking(move || {
        begun?;
        start_pipeline_blocking(
            &pipeline_state.engine_actor,
            &pipeline_state.audio_cmd_sender,
            &pipeline_state.db,
            &pipeline_state.capture_start,
            pipeline_state.vad_model_path.clone(),
            pipeline_state.system_audio,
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
    // Likewise, or the notes of this meeting could be saved in a dead one.
    let _ = state.take_lost_meeting();

    if let Some(lease) = &write_lease {
        lease.set_phase(crate::meeting_access::MeetingDeleteBlockReason::Recording);
    }

    Ok(session_id)
}

/// Opens the capture start gate for `session_id`. A file that took the machine
/// since the caller looked keeps it: past the gate, none can.
pub(crate) fn begin_capture(state: &AppState, session_id: u64) -> Result<(), String> {
    state.capture_start.begin(session_id);
    state
        .current_machine_state()
        .and_then(|machine| crate::commands::refuse_during_file(&machine))
        .inspect_err(|_| state.capture_start.abandon(session_id))
}

pub(crate) fn next_audio_session_id(state: &AppState) -> Result<u64, String> {
    let mut guard = state.next_audio_session_id.acquire()?;
    *guard += 1;
    Ok(*guard)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PipelineMode {
    Dictation,
    Meeting,
}

/// Identifies where a meeting recording session's audio file belongs, if
/// the retention setting turns out to be on. Resolved before the session
/// starts (`launch_meeting` knows the meeting id and picks the next free
/// on-disk session index); whether to actually record is decided inside
/// `start_pipeline_blocking` once settings are loaded.
pub(crate) struct RecordingTarget {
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

/// What a starting meeting asks this Mac about system audio.
#[derive(Clone, Copy)]
pub struct SystemAudioAccess {
    /// Whether this macOS has process taps at all.
    pub supported: fn() -> bool,
    /// Mounts a tap and takes it down again. macOS asks for the permission
    /// here when it was never answered.
    pub mount: fn() -> Result<(), String>,
    /// Whether the permission is surely refused, asked once a tap came up.
    pub refused: fn() -> bool,
}

impl SystemAudioAccess {
    pub(crate) const REAL: Self = Self {
        supported: crate::platform::system_audio_capture_supported,
        mount: probe_system_tap,
        refused: crate::permissions::system_audio_refused,
    };
}

#[cfg(target_os = "macos")]
fn probe_system_tap() -> Result<(), String> {
    use ringbuf::traits::Split;
    let (tap_prod, _tap_cons) =
        ringbuf::HeapRb::<f32>::new(crate::audio::mixer::MIX_RATE as usize * 2).split();
    let tap = crate::audio::system_tap::spawn_tap(tap_prod, Duration::from_secs(5))?;
    // Capture opens the mic right after this now (SOU-260), so the probe's
    // aggregate must really be gone first.
    if !tap.stop_and_wait(Duration::from_secs(1)) {
        warn!("System audio probe teardown still running after 1 s");
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn probe_system_tap() -> Result<(), String> {
    Err("Process taps need macOS".into())
}

/// Whether system audio can be captured. A "no" goes through the shared
/// helper, which stores the snapshot for a later `get_system_audio_status`
/// read (SOU-119).
#[cfg(target_os = "macos")]
fn system_audio_comes_up(access: SystemAudioAccess) -> bool {
    let (reason_code, reason) = match (access.mount)() {
        Ok(()) if (access.refused)() => (
            SystemAudioReason::PermissionDenied,
            "The system audio permission is refused".to_string(),
        ),
        Ok(()) => return true,
        Err(reason) => (crate::audio::system_tap::failure_reason(&reason), reason),
    };
    warn!(
        ?reason_code,
        "No system audio, downgrading to mic only: {reason}"
    );
    crate::audio::capture::emit_system_audio_status(false, Some(reason_code), Some(reason));
    false
}

/// Decide whether the session even tries to capture system audio. A skipped
/// leg still owes the user a reason, otherwise it looks exactly like a
/// healthy session (SOU-119).
fn system_audio_plan(mode: PipelineMode, platform_supported: bool) -> SystemAudioPlan {
    if mode != PipelineMode::Meeting {
        return SystemAudioPlan::Skip(None);
    }
    if !platform_supported {
        return SystemAudioPlan::Skip(Some(SystemAudioReason::Unsupported));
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
pub(crate) fn start_pipeline_blocking(
    engine_actor: &EngineActorHandle,
    audio_cmd_sender: &Sender<AudioCommand>,
    db: &Database,
    capture_start: &CaptureStartGate,
    vad_model_path: Option<std::path::PathBuf>,
    system_audio: SystemAudioAccess,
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
    let capture_system_audio =
        apply_system_audio_plan(system_audio_plan(mode, (system_audio.supported)()));

    // SOU-082: learn whether a tap will come up *before* committing the
    // engine to dual-lane diarization. The probe must not stay alive across
    // the microphone open: a live process-tap aggregate held while cpal
    // builds/plays the AUHAL input stream is what wedged the built-in mic
    // for a full `MIC_OPEN_TIMEOUT` in meeting repros (system audio fine,
    // dictation-without-tap fine). Drop the probe; `start_meeting` opens
    // the mic first, then spawns the real tap.
    #[cfg(target_os = "macos")]
    let tap_alive = !capture_system_audio || system_audio_comes_up(system_audio);
    #[cfg(not(target_os = "macos"))]
    let tap_alive = !capture_system_audio || (system_audio.mount)().is_ok();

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
        on_step_end: (mode == PipelineMode::Dictation).then(dictation_step_end),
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
    let wanted = capture_start.wanted(session_id);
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
                    wanted,
                    // No pre-spawned tap: start_meeting opens the mic first,
                    // then the tap (see the disposable probe in
                    // `start_pipeline_blocking`).
                    #[cfg(target_os = "macos")]
                    tap: None,
                    #[cfg(target_os = "macos")]
                    tap_cons: None,
                })
                .map_err(|_| crate::audio::capture::CAPTURE_WORKER_GONE.to_string())
        },
        // Stopped during the start: the actor still gets everything up to
        // here, then the EndOfStream the replayed stop waits for.
        || {
            let _ = audio_cmd_sender.send(AudioCommand::Stop);
        },
    )
}

/// A dictation's segments are staged for the pill one by one and shown once
/// per engine step (see `build_dictation_on_segment`).
fn dictation_step_end() -> StepEndCallback {
    Box::new(crate::pill::commit_live_text)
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
pub(crate) fn start_dictation_loading_blocking(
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
            on_step_end: Some(dictation_step_end()),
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

/// Capture requirements of `profile` while its model is not loaded: what it
/// had at its last load in this process, else what its engine declares
/// without loading (first load after launch or after a model switch).
/// `None` when the engine only learns them by loading (Apple Speech).
pub(crate) fn capture_requirements_before_load(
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

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    use super::system_audio_comes_up;
    use super::{
        PipelineMode, SystemAudioAccess, SystemAudioPlan, SystemAudioReason,
        apply_system_audio_plan, capture_and_diarize_after_probe, system_audio_plan,
    };
    use crate::engine::default_transcription_profile;
    use crate::test_helpers::fixtures::test_db;
    use std::sync::{Arc, Mutex};

    const NO_TAP: SystemAudioAccess = SystemAudioAccess {
        supported: || true,
        mount: || Err("no tap in a test".into()),
        refused: || panic!("only a mounted tap is worth the question"),
    };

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
    /// found `None`.
    #[cfg(target_os = "macos")]
    #[test]
    fn probe_failure_is_stored_for_a_reloaded_webview() {
        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        crate::audio::capture::status_test_support::reset();

        assert!(!system_audio_comes_up(SystemAudioAccess {
            mount: || Err("AudioHardwareCreateProcessTap failed (560227702)".into()),
            ..NO_TAP
        }));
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

        let attempt = apply_system_audio_plan(system_audio_plan(PipelineMode::Meeting, false));

        assert!(!attempt, "nothing to attempt on an older macOS");
        let stored = crate::commands::get_system_audio_status().expect("status must be stored");
        assert!(!stored.active);
        assert_eq!(stored.reason_code, Some(SystemAudioReason::Unsupported));
    }

    /// Dictation has no system-audio leg: storing a status for it would show
    /// up on the meeting screen of whatever runs next.
    #[test]
    fn a_dictation_session_stores_no_system_audio_status() {
        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        crate::audio::capture::status_test_support::reset();

        let attempt = apply_system_audio_plan(system_audio_plan(PipelineMode::Dictation, true));

        assert!(!attempt);
        assert!(crate::commands::get_system_audio_status().is_none());
    }

    #[test]
    fn an_attempted_leg_stores_nothing_yet() {
        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        crate::audio::capture::status_test_support::reset();

        let attempt = apply_system_audio_plan(system_audio_plan(PipelineMode::Meeting, true));

        assert!(attempt, "the probe decides from here");
        assert!(
            crate::commands::get_system_audio_status().is_none(),
            "the probe or the capture thread reports the outcome, not the plan"
        );
    }

    /// SOU-119 AC3: a leg that was never even tried carries its reason
    /// instead of leaving the status at `None`.
    #[test]
    fn only_an_older_macos_keeps_a_meeting_from_trying_the_tap() {
        assert_eq!(
            system_audio_plan(PipelineMode::Meeting, false),
            SystemAudioPlan::Skip(Some(SystemAudioReason::Unsupported))
        );
        assert_eq!(
            system_audio_plan(PipelineMode::Meeting, true),
            SystemAudioPlan::Attempt
        );
    }

    /// Dictation has no system-audio leg, so it must not store a status that
    /// would then show up on the next meeting.
    #[test]
    fn dictation_reports_no_system_audio_reason() {
        assert_eq!(
            system_audio_plan(PipelineMode::Dictation, true),
            SystemAudioPlan::Skip(None)
        );
        assert_eq!(
            system_audio_plan(PipelineMode::Dictation, false),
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
            let system_audio = match mode {
                PipelineMode::Dictation => SystemAudioAccess {
                    mount: || panic!("a dictation opened a tap"),
                    ..NO_TAP
                },
                PipelineMode::Meeting => NO_TAP,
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
                        system_audio,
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
        // The mock captures at the rate Kyutai declares.
        let profile = crate::engine::kyutai_1b_profile();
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

    // ---- launch_meeting on a temp database and a mock engine ----

    fn launch_state(
        actor: crate::pipeline::EngineActorHandle,
    ) -> (
        Arc<crate::state::AppState>,
        crossbeam_channel::Receiver<crate::state::AudioCommand>,
        tempfile::TempDir,
    ) {
        let (db, dir) = test_db();
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let mut state = crate::state::AppState::new(
            cmd_tx,
            Arc::new(actor),
            Arc::new(db),
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
        );
        state.recordings_root = dir.path().join("recordings");
        state.system_audio = NO_TAP;
        (Arc::new(state), cmd_rx, dir)
    }

    fn new_meeting(
        id: &str,
        session_started_at: chrono::DateTime<chrono::Utc>,
    ) -> crate::state::MeetingAccumulator {
        crate::state::MeetingAccumulator {
            write_lease: None,
            id: id.to_string(),
            title: "Weekly".to_string(),
            existing_segments: Vec::new(),
            new_segments: Vec::new(),
            recording_sessions: Vec::new(),
            session_started_at,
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

    fn loaded_actor() -> (
        crate::pipeline::EngineActorHandle,
        crossbeam_channel::Sender<crate::audio::AudioMessage>,
    ) {
        let (audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let mock = Mutex::new(Some(crate::engine::mock::MockEngine::new()));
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
        load_mock_model(&actor).unwrap();
        (actor, audio_tx)
    }

    /// The row of the setting that used to turn system audio off is ignored:
    /// a meeting captures it unless the tap fails or the refusal is certain.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_meeting_captures_system_audio_unless_it_surely_cannot() {
        use crate::permissions::PermState::{Denied, Granted, Unknown};
        use crate::permissions::system_audio_refused_with;
        use crate::state::AudioCommand;

        const MOUNTED: SystemAudioAccess = SystemAudioAccess {
            mount: || Ok(()),
            ..NO_TAP
        };
        let refused_by = |refused| SystemAudioAccess { refused, ..MOUNTED };
        let cases = [
            (
                "macOS without taps",
                SystemAudioAccess {
                    supported: || false,
                    mount: || panic!("this macOS has no tap to mount"),
                    ..NO_TAP
                },
                Some(SystemAudioReason::Unsupported),
            ),
            ("no tap", NO_TAP, Some(SystemAudioReason::ProbeFailed)),
            (
                "refused",
                refused_by(|| {
                    system_audio_refused_with(|| Some(Denied), || Some(Denied), || Some(Denied))
                }),
                Some(SystemAudioReason::PermissionDenied),
            ),
            (
                "refused in the prompt of the probe",
                refused_by(|| {
                    system_audio_refused_with(|| Some(Unknown), || Some(Denied), || Some(Unknown))
                }),
                Some(SystemAudioReason::PermissionDenied),
            ),
            (
                "granted",
                refused_by(|| {
                    system_audio_refused_with(|| Some(Granted), || panic!("no helper"), || None)
                }),
                None,
            ),
            (
                "not answered yet",
                refused_by(|| {
                    system_audio_refused_with(|| Some(Unknown), || Some(Unknown), || None)
                }),
                None,
            ),
            (
                "no answer from the helper",
                refused_by(|| system_audio_refused_with(|| Some(Denied), || None, || None)),
                None,
            ),
            (
                "stale refusal, fresh grant",
                refused_by(|| {
                    system_audio_refused_with(|| Some(Denied), || Some(Granted), || None)
                }),
                None,
            ),
            (
                "allowed to record the screen",
                refused_by(|| {
                    system_audio_refused_with(|| Some(Denied), || Some(Denied), || Some(Granted))
                }),
                None,
            ),
        ];

        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        for (case, access, mic_only) in cases {
            let (actor, audio_tx) = loaded_actor();
            let (mut state, cmd_rx, _dir) = launch_state(actor);
            Arc::get_mut(&mut state).unwrap().system_audio = access;
            state
                .db
                .set_setting("capture_system_audio", "false")
                .unwrap();

            crate::async_runtime::block_on(super::launch_meeting(
                &state,
                new_meeting("meeting", chrono::Utc::now()),
                None,
                crate::progress::ProgressChannel::new(|_| {}),
            ))
            .unwrap_or_else(|error| panic!("{case}: the meeting must record: {error}"));

            let AudioCommand::Start {
                capture_system_audio,
                diarize,
                ..
            } = cmd_rx.try_recv().unwrap()
            else {
                panic!("{case}: capture is asked to start first");
            };
            let heard = mic_only.is_none();
            assert_eq!((capture_system_audio, diarize), (heard, heard), "{case}");
            assert_eq!(
                crate::commands::get_system_audio_status()
                    .map(|status| (status.active, status.reason_code)),
                mic_only.map(|reason| (false, Some(reason))),
                "{case}: the capture thread reports a leg that runs"
            );

            audio_tx
                .send(crate::audio::AudioMessage::EndOfStream { session_id: 1 })
                .unwrap();
            state
                .engine_actor
                .stop_session(std::time::Duration::from_secs(5))
                .unwrap();
        }
    }

    #[test]
    fn launch_meeting_persists_the_header_then_starts_capture() {
        use crate::state::AudioCommand;

        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        let (actor, audio_tx) = loaded_actor();
        let (state, cmd_rx, _dir) = launch_state(actor);
        state.set_sleep_paused_meeting("slept".to_string());
        *state.machine.lock().unwrap() = crate::state_machine::AppStateMachine::RecordingMeeting {
            profile: default_transcription_profile(),
            session_id: 0,
            meeting_id: "dead".to_string(),
        };
        state.abort_active_session(
            crate::state_machine::FailureSource::Model,
            "engine gone".to_string(),
        );
        cmd_rx.try_iter().for_each(drop);
        let created_at = chrono::Utc::now() - chrono::Duration::hours(1);

        let session_id = crate::async_runtime::block_on(super::launch_meeting(
            &state,
            new_meeting("launched", created_at),
            None,
            crate::progress::ProgressChannel::new(|_| {}),
        ))
        .unwrap();

        assert_eq!(session_id, 1);
        assert!(matches!(
            cmd_rx.try_recv().unwrap(),
            AudioCommand::Start {
                session_id: 1,
                capture_system_audio: false,
                diarize: false,
                ..
            }
        ));
        let header = state.db.load_meeting("launched").unwrap();
        assert_eq!(header.title, "Weekly");
        assert!(header.ended_at.is_none(), "recoverable after a crash");
        {
            let guard = state.meeting_accumulator.lock().unwrap();
            let meeting = guard.as_ref().expect("the accumulator is stored");
            assert_eq!(meeting.id, "launched");
            assert!(
                meeting.session_started_at > created_at,
                "the session clock starts with its audio"
            );
        }
        assert_eq!(
            state.peek_sleep_paused_meeting(),
            None,
            "a recording that started makes the paused meeting stale"
        );
        assert_eq!(state.take_lost_meeting(), None, "and the dead one too");

        audio_tx
            .send(crate::audio::AudioMessage::EndOfStream { session_id: 1 })
            .unwrap();
        state
            .engine_actor
            .stop_session(std::time::Duration::from_secs(5))
            .unwrap();
    }

    #[test]
    fn launch_meeting_without_a_model_leaves_no_accumulator_behind() {
        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap();
        let (_audio_tx, audio_rx) = crossbeam_channel::unbounded();
        let actor = crate::pipeline::EngineActorHandle::spawn(
            audio_rx,
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(|_| Err("no engine".into())),
        )
        .unwrap();
        let (state, cmd_rx, _dir) = launch_state(actor);
        state.set_sleep_paused_meeting("slept".to_string());

        let result = crate::async_runtime::block_on(super::launch_meeting(
            &state,
            new_meeting("never-started", chrono::Utc::now()),
            None,
            crate::progress::ProgressChannel::new(|_| {}),
        ));

        assert_eq!(result, Err("No model loaded".to_string()));
        assert!(state.meeting_accumulator.lock().unwrap().is_none());
        assert!(cmd_rx.is_empty(), "capture was never asked to start");
        assert_eq!(
            state.peek_sleep_paused_meeting().as_deref(),
            Some("slept"),
            "a failed start keeps the meeting to resume"
        );
    }
}
