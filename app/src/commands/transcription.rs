use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{info, warn};
use uuid::Uuid;

use super::file_transcription::{cancel_file_transcription, refuse_during_file};
use crate::i18n::{Notice, NotificationStrings, UiLocale};
use crate::lock_ext::MutexExt;
use crate::media_pause::{Recording, StartingPause};
use crate::pipeline::SegmentCallback;
use crate::progress::ProgressChannel;
use crate::session::power::{SleepStop, sleep_stop};
use crate::session::segment::{build_dictation_on_segment, persist_unflushed_segments};
use crate::session::start::{
    PipelineMode, begin_capture, capture_requirements_before_load, launch_meeting,
    next_audio_session_id, start_dictation_loading_blocking, start_pipeline_blocking,
};
use crate::session::stop::stop_pipeline_blocking;
use crate::settings::AppSettings;
use crate::state::{AppState, AudioCommand, MeetingAccumulator};
use crate::state_machine::{AppStateMachine, StateAction};
use crate::transcript::MeetingCalendarContext;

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
    channel: ProgressChannel<crate::engine::TranscriptionSegment>,
    accumulator: Arc<std::sync::Mutex<Option<MeetingAccumulator>>>,
    db: Arc<crate::db::Database>,
) -> SegmentCallback {
    crate::session::segment::build_meeting_on_segment(
        channel,
        accumulator,
        db,
        Arc::new(std::sync::Mutex::new(())),
        None,
    )
}

fn current_active_profile(state: &AppState) -> Result<crate::engine::TranscriptionProfile, String> {
    state
        .current_machine_state()?
        .active_profile()
        .cloned()
        .ok_or_else(|| "No active transcription profile".to_string())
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
    refuse_during_file(&machine)?;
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
    begin_dictation_capture(&state, session_id)?;
    let media_pause = pause_media(&state, Recording::Dictation, Instant::now());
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
            pipeline_state.system_audio,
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
    media_pause.recording_started();
    play_dictation_start_feedback(&state);

    info!("Streaming transcription active");
    Ok(())
}

fn pause_media(state: &AppState, recording: Recording, asked: Instant) -> StartingPause {
    let pause = state.media_pause.recording_starts(recording, asked);
    // Stopped before it began: that stop told the end of nothing.
    if state.capture_start.stop_requested() {
        state.media_pause.recording_ended();
    }
    pause
}

fn begin_dictation_capture(state: &AppState, session_id: u64) -> Result<(), String> {
    begin_capture(state, session_id)?;
    if let Some(program) = state.dictation_owner.current() {
        state
            .capture_start
            .open_only_while(session_id, program.still_wanted());
    }
    Ok(())
}

/// The engine answered for `session_id`: `action` makes the machine record,
/// and a stop goes the normal way from here. The session can have died in the
/// meantime, in which case the machine refuses and the start is over.
fn capture_session_started(
    state: &AppState,
    session_id: u64,
    action: StateAction,
) -> Result<(), String> {
    match state.apply_transition(action) {
        Ok(_) => {
            state.capture_start.settle(session_id);
            Ok(())
        }
        Err(error) => {
            state.capture_start.abandon(session_id);
            Err(error)
        }
    }
}

fn dictation_session_started(
    state: &AppState,
    session_id: u64,
    cancel_on_escape: bool,
) -> Result<(), String> {
    capture_session_started(
        state,
        session_id,
        StateAction::StartDictation { session_id },
    )?;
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
    refuse_during_file(&state.current_machine_state()?)?;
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
    begin_dictation_capture(&state, session_id)?;
    let media_pause = pause_media(&state, Recording::Dictation, Instant::now());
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
    media_pause.recording_started();
    info!("Streaming transcription active");
    Ok(())
}

/// Whether the engine got through all that was said before the stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictationDrain {
    Complete,
    /// Some words may be missing.
    Failed,
}

/// Stop streaming transcription.
///
/// Awaits the drain so the frontend's assembled transcript (used for clipboard
/// and dictation history) is as complete as it gets before this resolves. The
/// drain runs in `spawn_blocking`, so awaiting it does not freeze the window.
pub async fn stop_transcription(state: Arc<AppState>) -> Result<DictationDrain, String> {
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
    if let Err(e) = &stop_result {
        warn!("Pipeline stop failed: {e}");
    }

    // Transition to Ready even if pipeline stop failed
    let ended = state.apply_transition(StateAction::StopComplete)?;
    state.notice_lost_engine();
    // An engine whose session died just before the stop reached it has nothing
    // left to drain, and answers that all went well.
    let session_died = matches!(ended, AppStateMachine::Error { .. });
    let drain = if stop_result.is_ok_and(|summary| summary.is_complete()) && !session_died {
        DictationDrain::Complete
    } else {
        DictationDrain::Failed
    };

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
    Ok(drain)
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
    let asked = Instant::now();

    let machine = state.current_machine_state()?;
    refuse_during_file(&machine)?;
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

    // Only here: a resumed meeting pauses nothing, since what plays by then
    // was started on purpose and may be what the person wants to record.
    // The launch opens the capture gate before it first waits, unless a file
    // took the engine: only past that point is there a recording to pause for.
    let (session_id, media_pause) = tokio::join!(
        biased;
        launch_meeting(&state, accumulator, event_description, channel),
        async {
            let begun = state.capture_start.start_in_flight();
            begun.then(|| pause_media(&state, Recording::Meeting, asked))
        }
    );
    let session_id = session_id?;

    capture_session_started(
        &state,
        session_id,
        StateAction::StartMeeting {
            session_id,
            meeting_id,
        },
    )?;
    if let Some(media_pause) = media_pause {
        media_pause.recording_started();
    }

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
    refuse_during_file(&machine)?;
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

    capture_session_started(
        &state,
        session_id,
        StateAction::StartMeeting {
            session_id,
            meeting_id: meeting_id.clone(),
        },
    )?;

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
        state.notice_lost_engine();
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
        state.media_pause.recording_ended();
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

    state.next_dictation.close();
    state.media_pause.app_quits();
    cancel_file_transcription(state);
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
            stop_off_thread(|state| {
                crate::async_runtime::block_on(stop_transcription(state)).map(|_| ())
            })
        }
        Ok(
            AppStateMachine::Idle
            | AppStateMachine::Downloading { .. }
            | AppStateMachine::Downloaded { .. }
            | AppStateMachine::Loading { .. }
            | AppStateMachine::Ready { .. }
            | AppStateMachine::Stopping { .. }
            | AppStateMachine::TranscribingFile { .. }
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

/// Pure decision: notification for a failed paste, split out from
/// `notify_paste_failed` so it's testable without a live AppHandle (mirrors
/// `copy_notice` in `tray.rs`).
fn paste_failure_notice(
    strings: &'static NotificationStrings,
    error: &str,
    saved_to_history: bool,
    protection_override: bool,
) -> &'static Notice {
    use crate::clipboard::{
        ACCESSIBILITY_STALE_ERROR, PASTE_NO_WINDOW_ERROR, PASTE_UNCONFIRMED_ERROR,
    };
    match (error, protection_override, saved_to_history) {
        (PASTE_UNCONFIRMED_ERROR, _, _) => &strings.paste_unconfirmed,
        (PASTE_NO_WINDOW_ERROR, _, _) => &strings.paste_no_window,
        (ACCESSIBILITY_STALE_ERROR, true, true) => &strings.paste_override_missing_saved,
        (ACCESSIBILITY_STALE_ERROR, true, false) => &strings.paste_override_missing,
        (ACCESSIBILITY_STALE_ERROR, false, true) => &strings.paste_not_allowed_saved,
        (ACCESSIBILITY_STALE_ERROR, false, false) => &strings.paste_not_allowed,
        (_, _, true) => &strings.paste_failed_saved,
        (_, _, false) => &strings.paste_failed,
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
    let locale = AppSettings::load(&state.db)
        .map(|settings| UiLocale::from_setting(&settings.locale))
        .unwrap_or(UiLocale::En);

    let notice = paste_failure_notice(
        &locale.strings().notifications,
        &error,
        saved_to_history,
        crate::platform::has_protection_override(),
    );
    crate::native::notifications::notify(notice.title, notice.body);
    Ok(())
}

/// Called from the `NSWorkspace` will-sleep observer (installed in `power.rs`
/// during setup) on the main thread. If a meeting recording is active, stop
/// it through the exact same path a user-initiated stop takes — segments are
/// already persisted incrementally, so the background drain+save loses
/// nothing — and remember its id so the frontend can offer to resume after
/// wake. A dictation only has its microphone closed here: its text lives in
/// the UI, which ends it on `SystemWillSleep` and offers the text instead of
/// pasting it.
///
/// Must not block: the drain runs in a spawned task, not inline, since this
/// fires from the AppKit notification callback on the main thread.
pub fn handle_system_will_sleep(state: &Arc<AppState>) {
    state.system_sleep.began();
    state.dictation_clients.hush();
    crate::native::bridge::dispatch(crate::native::bridge::NativeAction::SystemWillSleep);
    // Nobody is there to speak once the previous dictation has ended.
    let forgotten = state.next_dictation.cancel();
    let Ok(machine) = state.current_machine_state() else {
        return;
    };
    if forgotten {
        crate::dictation_cancel::sync(state, &machine);
    }
    let Some(stop) = sleep_stop(&machine) else {
        return;
    };
    info!("System will sleep: stopping the active recording session");
    match stop {
        SleepStop::Meeting { meeting_id } => {
            state.set_sleep_paused_meeting(meeting_id);
            let state = Arc::clone(state);
            crate::async_runtime::spawn(async move {
                if let Err(e) = stop_meeting_recording(state).await {
                    warn!("Sleep-triggered stop failed: {e}");
                }
            });
        }
        SleepStop::Dictation => {
            let _ = state.audio_cmd_sender.send(AudioCommand::Stop);
        }
    }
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
        state.system_audio.mount = || Err("no tap in a test".into());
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

    /// A finished meeting in which nothing was said looks like the empty shell
    /// of a new one.
    #[test]
    fn a_failed_resume_leaves_a_silent_meeting_as_it_was() {
        let (state, _dir) = fixture(true);
        let stored = || serde_json::to_value(state.db.load_meeting("silent").unwrap()).unwrap();
        for notes in [None, Some("call Camille")] {
            let mut silent = sample_meeting("silent");
            silent.segments.clear();
            silent.recording_sessions[0].end_segment_index = 0;
            silent.notes = notes.map(str::to_string);
            state.db.save_meeting(&silent).unwrap();
            let before = stored();

            let result = crate::async_runtime::block_on(super::resume_meeting_recording(
                Arc::clone(&state),
                "silent".into(),
                crate::progress::ProgressChannel::new(|_| {}),
            ));
            assert!(result.is_err(), "fixture has no loaded engine");
            assert_eq!(stored(), before);
        }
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
    use super::paste_failure_notice;
    use crate::i18n::UiLocale;

    fn paste_failure_text(
        locale: UiLocale,
        error: &str,
        saved_to_history: bool,
    ) -> (&'static str, &'static str) {
        let strings = &locale.strings().notifications;
        let notice = paste_failure_notice(strings, error, saved_to_history, false);
        (notice.title, notice.body)
    }

    // SOU-447 AC2, AC4
    #[test]
    fn paste_notifications_use_the_name_of_the_permission_on_macos_27_3() {
        use crate::clipboard::{ACCESSIBILITY_STALE_ERROR, PASTE_UNCONFIRMED_ERROR};
        for (locale, name) in [
            (UiLocale::En, "System & App Protection Override"),
            (
                UiLocale::Fr,
                "Ignorer les protections du système et des apps",
            ),
            (
                UiLocale::De,
                "Umgehen von Schutzfunktionen für System und Apps",
            ),
            (
                UiLocale::Es,
                "Anulación de las protecciones del sistema y las apps",
            ),
            (UiLocale::It, "Ignora protezioni di sistema e app"),
            (UiLocale::Nl, "Opheffing systeem- en appbeveiliging"),
            (UiLocale::Pl, "Obejście ochrony systemowej i aplikacji"),
            (UiLocale::PtBr, "Ignorar a Proteção do Sistema e dos Apps"),
            (UiLocale::Ru, "Обход защиты системы и приложений"),
            (UiLocale::Uk, "Дозвіл на обхід захисту системи та програм"),
        ] {
            let strings = &locale.strings().notifications;
            let shown = |error, saved| paste_failure_notice(strings, error, saved, true);
            let refused = shown(ACCESSIBILITY_STALE_ERROR, false);
            let refused_saved = shown(ACCESSIBILITY_STALE_ERROR, true);
            let unconfirmed = shown(PASTE_UNCONFIRMED_ERROR, true);
            for notice in [refused, refused_saved, unconfirmed] {
                assert!(notice.body.contains(name), "{locale:?}: {}", notice.body);
            }
            assert!(refused_saved.body.starts_with(refused.body), "{locale:?}");
            assert_ne!(refused_saved.body, refused.body, "{locale:?}");
            assert!(unconfirmed.body.contains("⌘V"), "{locale:?}");
        }
        assert_eq!(UiLocale::ALL.len(), 10);
    }

    // The permission is fine here: naming it would send the user the wrong way.
    #[test]
    fn a_paste_without_a_window_says_to_press_the_keys_again() {
        for locale in UiLocale::ALL {
            let strings = &locale.strings().notifications;
            let error = crate::clipboard::PASTE_NO_WINDOW_ERROR;
            for (saved, renamed) in [(true, true), (true, false), (false, true), (false, false)] {
                let notice = paste_failure_notice(strings, error, saved, renamed);
                assert!(notice.body.contains("⌘V"), "{locale:?}");
                assert_eq!(notice.body, strings.paste_no_window.body, "{locale:?}");
            }
        }
    }

    #[test]
    fn paste_failure_notification_mentions_accessibility_when_that_is_the_cause() {
        let (title, body) = paste_failure_text(
            UiLocale::En,
            crate::clipboard::ACCESSIBILITY_STALE_ERROR,
            true,
        );
        assert_eq!(title, "Copied. Press ⌘V");
        assert!(body.contains("Accessibility permission"));
        assert!(body.contains("saved to history"));

        let (title_not_saved, body_not_saved) = paste_failure_text(
            UiLocale::En,
            crate::clipboard::ACCESSIBILITY_STALE_ERROR,
            false,
        );
        assert_eq!(title_not_saved, "Copied. Press ⌘V");
        assert!(body_not_saved.contains("Accessibility permission"));
        assert!(!body_not_saved.contains("saved to history"));
    }

    #[test]
    fn paste_failure_notification_falls_back_to_a_generic_message() {
        let (title, body) = paste_failure_text(UiLocale::En, "Enigo init: some OS error", true);
        assert_eq!(title, "Paste failed");
        assert!(!body.contains("Accessibility permission"));
        assert!(body.contains("saved to history"));

        let (title_not_saved, body_not_saved) =
            paste_failure_text(UiLocale::En, "Enigo init: some OS error", false);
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
        let (title, body) = paste_failure_text(UiLocale::En, &copy_failed, true);
        assert_eq!(title, "Paste failed");
        assert!(!body.contains("Copied"));
        assert!(body.contains("saved to history"));
    }

    #[test]
    fn paste_failure_notification_is_localized_to_french() {
        let (title, body) = paste_failure_text(
            UiLocale::Fr,
            crate::clipboard::ACCESSIBILITY_STALE_ERROR,
            true,
        );
        assert_eq!(title, "Copié. Appuyez sur ⌘V");
        assert!(body.contains("Accessibilité"));
        assert!(body.contains("l'historique"));

        let (title_not_saved, body_not_saved) = paste_failure_text(
            UiLocale::Fr,
            crate::clipboard::ACCESSIBILITY_STALE_ERROR,
            false,
        );
        assert_eq!(title_not_saved, "Copié. Appuyez sur ⌘V");
        assert!(body_not_saved.contains("Accessibilité"));
        assert!(!body_not_saved.contains("l'historique"));
    }

    mod start_outcome {
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        use crate::audio::AudioMessage;
        use crate::engine::mock::MockEngine;
        use crate::engine::{TranscriptionEngine, default_transcription_profile};
        use crate::progress::ProgressChannel;
        use crate::state::{AppState, AudioCommand};
        use crate::state_machine::{AppStateMachine, FailureSource, StateAction};

        #[derive(Debug, Clone, Copy)]
        enum StartPath {
            Dictation,
            DictationLoadingTheModel,
            NewMeeting,
            ResumedMeeting,
        }

        const RESUMED_ID: &str = "resumed";

        impl StartPath {
            fn run(self, state: Arc<AppState>) -> Result<(), String> {
                let channel = ProgressChannel::new(|_| {});
                crate::async_runtime::block_on(async move {
                    match self {
                        Self::Dictation => {
                            super::super::start_transcription(state, channel, false).await
                        }
                        Self::DictationLoadingTheModel => {
                            super::super::start_transcription_loading_model(
                                state,
                                default_transcription_profile().selection(),
                                channel,
                                false,
                            )
                            .await
                        }
                        Self::NewMeeting => {
                            super::super::start_meeting_recording(
                                state,
                                "Weekly".into(),
                                None,
                                channel,
                            )
                            .await
                        }
                        Self::ResumedMeeting => {
                            super::super::resume_meeting_recording(
                                state,
                                RESUMED_ID.into(),
                                channel,
                            )
                            .await
                        }
                    }
                })
            }
        }

        struct Fixture {
            state: Arc<AppState>,
            commands: crossbeam_channel::Receiver<AudioCommand>,
            audio: crossbeam_channel::Sender<AudioMessage>,
            lost_audio: Arc<AtomicU64>,
            _dir: tempfile::TempDir,
        }

        impl Fixture {
            fn new() -> Self {
                Self::with_engine(MockEngine::new())
            }

            fn with_engine(engine: MockEngine) -> Self {
                let dir = tempfile::tempdir().unwrap();
                let db = crate::db::Database::open(&dir.path().join("test.db")).unwrap();
                crate::settings::AppSettings {
                    feedback_sounds_enabled: false,
                    ..Default::default()
                }
                .save(&db)
                .unwrap();
                db.save_meeting(&crate::test_helpers::fixtures::sample_meeting(RESUMED_ID))
                    .unwrap();

                let (audio, audio_rx) = crossbeam_channel::unbounded();
                let engine = Mutex::new(Some(engine));
                let lost_audio = Arc::new(AtomicU64::new(0));
                let actor = crate::pipeline::EngineActorHandle::spawn(
                    audio_rx,
                    Arc::clone(&lost_audio),
                    Arc::new(Mutex::new(None)),
                    Box::new(move |_| {
                        engine
                            .lock()
                            .unwrap()
                            .take()
                            .map(|engine| Box::new(engine) as Box<dyn TranscriptionEngine>)
                            .ok_or_else(|| "taken".to_string())
                    }),
                )
                .unwrap();
                let profile = default_transcription_profile();
                actor
                    .load_model(profile.clone(), PathBuf::from("/tmp"))
                    .unwrap();

                let (command_tx, commands) = crossbeam_channel::unbounded();
                let mut state = AppState::new(
                    command_tx,
                    Arc::new(actor),
                    Arc::new(db),
                    Arc::new(AtomicU32::new(0)),
                );
                state.recordings_root = dir.path().join("recordings");
                state.vad_model_path = None;
                state.system_audio.mount = || Err("no tap in a test".into());
                *state.machine.lock().unwrap() = AppStateMachine::Ready { profile };
                Self {
                    state: Arc::new(state),
                    commands,
                    audio,
                    lost_audio,
                    _dir: dir,
                }
            }

            /// Run `path`, with `during` landing once the start is under way
            /// and before its capture begins.
            fn start(&self, path: StartPath, during: impl FnOnce()) -> Result<(), String> {
                let starter = self.state.capture_start.with_start_boundary(|_| {
                    let state = Arc::clone(&self.state);
                    let starter = std::thread::spawn(move || path.run(state));
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !self.state.capture_start.start_in_flight() {
                        assert!(Instant::now() < deadline, "{path:?} never began");
                        std::thread::yield_now();
                    }
                    during();
                    starter
                });
                starter.join().unwrap()
            }

            fn session_dies(&self) {
                self.state
                    .abort_active_session(FailureSource::AudioCapture, "microphone lost".into());
            }

            fn end_engine_session(&self) {
                self.audio
                    .send(AudioMessage::EndOfStream { session_id: 1 })
                    .unwrap();
                self.state
                    .engine_actor
                    .stop_session(Duration::from_secs(5))
                    .expect("the engine had accepted the session");
            }
        }

        fn assert_refused_start_is_released(path: StartPath) {
            let _guard = crate::audio::capture::status_test_support::LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let fixture = Fixture::new();

            let error = fixture
                .start(path, || fixture.session_dies())
                .expect_err("the session died while it was starting");

            assert_eq!(error, "microphone lost");
            assert!(
                fixture
                    .commands
                    .try_iter()
                    .any(|command| matches!(command, AudioCommand::Start { session_id: 1, .. })),
                "the start got as far as capturing"
            );
            fixture.end_engine_session();
            assert!(!fixture.state.capture_start.start_in_flight());
            assert!(!crate::commands::settings_capture_busy(&fixture.state).unwrap());
            assert!(fixture.state.meeting_accumulator.lock().unwrap().is_none());
        }

        /// Whether the capture thread would open the microphone for `path`,
        /// before and after `leave`. `None` if it opens whatever happens.
        fn opens(path: StartPath, fixture: &Fixture, leave: impl Fn()) -> Option<[bool; 2]> {
            // Loading depends on the models of this Mac, and comes after the
            // microphone.
            if path.run(Arc::clone(&fixture.state)).is_ok() {
                fixture.end_engine_session();
            }
            let wanted = fixture
                .commands
                .try_iter()
                .find_map(|command| match command {
                    AudioCommand::Start { wanted, .. } => Some(wanted),
                    AudioCommand::Stop
                    | AudioCommand::ConfirmStart { .. }
                    | AudioCommand::Discard { .. }
                    | AudioCommand::SetClamshellDevice(_)
                    | AudioCommand::SetInputPolicy { .. }
                    | AudioCommand::RefreshInputRoute => None,
                })
                .expect("the start got as far as capturing")?;
            let before = wanted.check();
            leave();
            Some([before, wanted.check()])
        }

        /// SOU-433: the model can take seconds to load, during which a program
        /// leaves or the user switches the setting off.
        #[test]
        fn every_start_for_a_program_leaves_the_microphone_closed_once_it_is_gone() {
            let _guard = crate::audio::capture::status_test_support::LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for path in [StartPath::Dictation, StartPath::DictationLoadingTheModel] {
                let fixture = Fixture::new();
                let owner = &fixture.state.dictation_owner;
                let (program, leave) = crate::dictation_client::asked_by_a_program();
                assert_eq!(owner.start_for(program, || drop(owner.begin())), Ok(()));
                assert_eq!(
                    opens(path, &fixture, leave),
                    Some([true, false]),
                    "{path:?}"
                );

                let fixture = Fixture::new();
                fixture.state.dictation_owner.begin();
                assert_eq!(opens(path, &fixture, || {}), None, "{path:?}, by the user");
            }
        }

        #[test]
        fn a_dictation_that_dies_as_the_engine_answers_is_released() {
            assert_refused_start_is_released(StartPath::Dictation);
        }

        #[test]
        fn a_new_meeting_that_dies_as_the_engine_answers_is_released() {
            assert_refused_start_is_released(StartPath::NewMeeting);
        }

        #[test]
        fn a_resumed_meeting_that_dies_as_the_engine_answers_is_released() {
            assert_refused_start_is_released(StartPath::ResumedMeeting);
        }

        /// What the media pause was told since `watch`, without the time.
        fn told(events: &crossbeam_channel::Receiver<crate::media_pause::Event>) -> Vec<String> {
            use crate::media_pause::Event;
            let event = |event| match event {
                Event::Began { id, recording, .. } => format!("{recording:?} {id} began"),
                Event::StartFailed { id } => format!("{id} failed"),
                Event::Ended => "ended".into(),
                Event::Quitting => "quitting".into(),
            };
            events.try_iter().map(event).collect()
        }

        /// SOU-440 AC4, AC10, AC16: nobody reads the events here, and the
        /// start does not mind.
        #[test]
        fn a_dictation_and_a_new_meeting_pause_what_plays_and_a_resumed_one_does_not() {
            let _guard = crate::audio::capture::status_test_support::LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for (path, began) in [
                (StartPath::Dictation, Some("Dictation 0 began")),
                (StartPath::NewMeeting, Some("Meeting 0 began")),
                (StartPath::ResumedMeeting, None),
            ] {
                let was_told = |told: &[String], event: &str| told.iter().any(|told| told == event);
                let fixture = Fixture::new();
                let events = fixture.state.media_pause.watch();
                fixture.start(path, || {}).unwrap();
                assert_eq!(told(&events), Vec::from_iter(began), "{path:?}");
                fixture.end_engine_session();

                let fixture = Fixture::new();
                let events = fixture.state.media_pause.watch();
                fixture
                    .start(path, || {
                        assert!(super::super::halt_starting_capture(&fixture.state));
                    })
                    .unwrap();
                let stopped_early = told(&events);
                assert!(stopped_early.ends_with(&["ended".into()]), "{path:?}");
                assert!(began.is_none_or(|began| was_told(&stopped_early, began)));
                fixture.end_engine_session();

                let fixture = Fixture::new();
                let events = fixture.state.media_pause.watch();
                fixture
                    .start(path, || fixture.session_dies())
                    .expect_err("the session died while it was starting");
                let failed = told(&events);
                assert!(was_told(&failed, "ended"), "{path:?}");
                assert_eq!(was_told(&failed, "0 failed"), began.is_some(), "{path:?}");
                fixture.end_engine_session();
            }
        }

        /// SOU-440 AC4: the start that loads the model first, or fails to.
        #[test]
        fn a_dictation_that_loads_its_model_pauses_what_plays_too() {
            let _guard = crate::audio::capture::status_test_support::LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let fixture = Fixture::new();
            let events = fixture.state.media_pause.watch();
            // Fails where the default model is not on disk.
            let started = StartPath::DictationLoadingTheModel.run(Arc::clone(&fixture.state));
            let told = told(&events);
            assert!(told.starts_with(&["Dictation 0 began".into()]), "{told:?}");
            assert_eq!(told.contains(&"0 failed".into()), started.is_err());
        }

        /// SOU-440: a key released before the start opened the microphone.
        #[test]
        fn a_dictation_stopped_before_it_begins_is_told_as_over() {
            let _guard = crate::audio::capture::status_test_support::LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let fixture = Fixture::new();
            super::super::announce_dictation_start(&fixture.state);
            assert!(super::super::halt_starting_capture(&fixture.state));
            let events = fixture.state.media_pause.watch();
            StartPath::Dictation
                .run(Arc::clone(&fixture.state))
                .unwrap();
            assert_eq!(told(&events), ["Dictation 0 began", "ended"]);
            fixture.end_engine_session();
        }

        /// SOU-440 AC17, and a file that has the engine to itself.
        #[test]
        fn a_recording_refused_during_a_meeting_or_a_file_touches_no_media() {
            let profile = default_transcription_profile;
            let meeting = AppStateMachine::RecordingMeeting {
                profile: profile(),
                session_id: 1,
                meeting_id: "weekly".into(),
            };
            let file = AppStateMachine::TranscribingFile { profile: profile() };
            for (busy, path) in [
                (&meeting, StartPath::Dictation),
                (&file, StartPath::Dictation),
                (&file, StartPath::DictationLoadingTheModel),
                (&file, StartPath::NewMeeting),
            ] {
                let fixture = Fixture::new();
                *fixture.state.machine.lock().unwrap() = busy.clone();
                let events = fixture.state.media_pause.watch();
                path.run(Arc::clone(&fixture.state)).expect_err("refused");
                assert!(events.is_empty(), "{path:?}");
            }
        }

        /// SOU-440: the file took the engine after the first check, while the
        /// header of the meeting was being saved.
        #[test]
        fn a_meeting_a_file_refuses_at_its_last_check_touches_no_media() {
            let fixture = Fixture::new();
            let events = fixture.state.media_pause.watch();
            fixture
                .start(StartPath::NewMeeting, || {
                    *fixture.state.machine.lock().unwrap() = AppStateMachine::TranscribingFile {
                        profile: default_transcription_profile(),
                    };
                })
                .expect_err("refused");
            assert!(told(&events).is_empty());
        }

        /// SOU-440 AC14: its header and the capture gate can take seconds.
        #[test]
        fn a_meeting_tells_when_it_was_asked_for_and_not_when_it_began() {
            use crate::media_pause::{Event, LATEST_START};
            let _guard = crate::audio::capture::status_test_support::LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let fixture = Fixture::new();
            let events = fixture.state.media_pause.watch();
            let mut opened = None;
            fixture
                .start(StartPath::NewMeeting, || {
                    std::thread::sleep(LATEST_START);
                    opened = Some(Instant::now());
                })
                .unwrap();
            let Some(Event::Began { asked, .. }) = events.try_iter().next() else {
                panic!("the start was not told");
            };
            assert!(opened.unwrap() - asked >= LATEST_START);
        }

        /// SOU-440 AC11: told before the stop, which gives the media back.
        #[test]
        fn a_quit_is_told_to_the_media_pause_first() {
            let _guard = crate::audio::capture::status_test_support::LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let fixture = Fixture::new();
            fixture.start(StartPath::Dictation, || {}).unwrap();
            let events = fixture.state.media_pause.watch();
            super::super::finalize_recording_before_quit(&fixture.state, Duration::from_secs(5));
            assert_eq!(told(&events), ["quitting", "ended"]);
        }

        /// The next start would load the model again.
        #[test]
        fn a_recording_that_ends_well_leaves_its_engine_ready() {
            let _guard = crate::audio::capture::status_test_support::LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let left = [
                StartPath::Dictation,
                StartPath::NewMeeting,
                StartPath::ResumedMeeting,
            ]
            .map(|path| {
                let fixture = Fixture::new();
                let state = &fixture.state;
                state.engine_actor.attach_app(Arc::clone(state));
                fixture.start(path, || {}).unwrap();
                let held = Arc::strong_count(state);
                fixture
                    .audio
                    .send(AudioMessage::EndOfStream { session_id: 1 })
                    .unwrap();
                crate::async_runtime::block_on(async {
                    let state = Arc::clone(state);
                    match path {
                        StartPath::Dictation | StartPath::DictationLoadingTheModel => {
                            super::super::stop_transcription(state).await.map(|_| ())
                        }
                        StartPath::NewMeeting | StartPath::ResumedMeeting => {
                            super::super::stop_meeting_recording(state)
                                .await
                                .map(|_| ())
                        }
                    }
                })
                .unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while Arc::strong_count(state) > held {
                    assert!(Instant::now() < deadline, "{path:?} never stopped");
                    std::thread::sleep(Duration::from_millis(2));
                }
                state.current_machine_state().unwrap().variant_name()
            });
            assert_eq!(left, ["ready"; 3]);
        }

        /// The engine breaks as it gets ready for the next dictation.
        #[test]
        fn an_engine_lost_after_a_dictation_changes_nothing_of_what_was_heard() {
            use super::super::{DictationDrain, stop_transcription};
            use crate::engine::EngineError;
            use crate::engine::mock::BrokenReset;
            let _guard = crate::audio::capture::status_test_support::LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for (last_words, expected) in [
                (Ok(vec![]), DictationDrain::Complete),
                (
                    Err(EngineError::InferenceError("lost".into())),
                    DictationDrain::Failed,
                ),
            ] {
                let engine = MockEngine::new()
                    .with_transcribe_response(last_words, 1)
                    .broken_from_reset(1, BrokenReset::Fails);
                let fixture = Fixture::with_engine(engine);
                let state = &fixture.state;
                state.engine_actor.attach_app(Arc::clone(state));
                fixture.start(StartPath::Dictation, || {}).unwrap();
                fixture
                    .audio
                    .send(AudioMessage::Chunk(crate::audio::AudioChunk {
                        queue_permit: None,
                        session_id: 1,
                        samples: vec![0.1; crate::constants::MIMI_FRAME_SIZE / 2],
                        captured_at: Instant::now(),
                        speaker: None,
                    }))
                    .unwrap();
                fixture
                    .audio
                    .send(AudioMessage::EndOfStream { session_id: 1 })
                    .unwrap();
                let stopped = crate::async_runtime::block_on(stop_transcription(Arc::clone(state)));
                assert_eq!(stopped, Ok(expected));
                let deadline = Instant::now() + Duration::from_secs(5);
                while state.current_machine_state().unwrap().variant_name() != "downloaded" {
                    assert!(Instant::now() < deadline, "{expected:?}: still ready");
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }

        /// The start looked at the machine before the file took it.
        #[test]
        fn a_programs_dictation_is_refused_by_a_file_that_came_in_between() {
            use super::super::begin_dictation_capture;
            let fixture = Fixture::new();
            let state = &fixture.state;
            let (dictation, _leave) = crate::dictation_client::asked_by_a_program();
            let owned = state.dictation_owner.start_for(dictation, || {
                state.dictation_owner.begin();
            });
            assert!(owned.is_ok());
            let profile = default_transcription_profile();
            *state.machine.lock().unwrap() = AppStateMachine::TranscribingFile { profile };
            assert_eq!(
                begin_dictation_capture(state, 1),
                Err(crate::commands::FILE_TRANSCRIPTION_RUNNING.into())
            );
            assert!(!state.capture_start.start_in_flight());

            let profile = default_transcription_profile();
            *state.machine.lock().unwrap() = AppStateMachine::Ready { profile };
            assert_eq!(begin_dictation_capture(state, 2), Ok(()));
            assert!(state.capture_start.wanted(2).is_some());
        }

        /// SOU-433: the engine is idle by the time the stop reaches it, and
        /// answers that all went well.
        #[test]
        fn a_session_that_dies_as_it_is_stopped_was_not_drained() {
            use super::super::{DictationDrain, stop_transcription};
            for (dies, expected) in [
                (false, DictationDrain::Complete),
                (true, DictationDrain::Failed),
            ] {
                let mut fixture = Fixture::new();
                // The stop waits for this capture thread before the engine.
                let (commands, capture) = crossbeam_channel::bounded(0);
                Arc::get_mut(&mut fixture.state).unwrap().audio_cmd_sender = commands;
                let state = &fixture.state;
                state
                    .apply_transition(StateAction::StartDictation { session_id: 1 })
                    .unwrap();

                let stopped = Arc::clone(state);
                let stop = std::thread::spawn(move || {
                    crate::async_runtime::block_on(stop_transcription(stopped))
                });
                let deadline = Instant::now() + Duration::from_secs(5);
                while !matches!(
                    state.current_machine_state().unwrap(),
                    AppStateMachine::Stopping { .. }
                ) {
                    assert!(Instant::now() < deadline, "the stop never began");
                    std::thread::yield_now();
                }
                if dies {
                    state
                        .apply_transition(StateAction::Fail {
                            source: FailureSource::Model,
                            message: "engine gone".into(),
                        })
                        .unwrap();
                }
                assert!(matches!(
                    capture.recv_timeout(Duration::from_secs(5)),
                    Ok(AudioCommand::Stop)
                ));
                assert_eq!(stop.join().unwrap(), Ok(expected));
            }
        }

        #[test]
        fn a_stop_that_fails_was_not_drained() {
            use super::super::{DictationDrain, stop_transcription};
            let Fixture {
                state,
                commands,
                audio: _audio,
                lost_audio: _,
                _dir,
            } = Fixture::new();
            state
                .apply_transition(StateAction::StartDictation { session_id: 1 })
                .unwrap();
            drop(commands);
            assert_eq!(
                crate::async_runtime::block_on(stop_transcription(state)),
                Ok(DictationDrain::Failed)
            );
        }

        /// What is saved of a meeting that hears one frame and a half, and whose
        /// audio then ends with `end`.
        fn words_of_a_meeting(engine: MockEngine, end: impl FnOnce(&Fixture)) -> Vec<String> {
            let _guard = crate::audio::capture::status_test_support::LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let fixture = Fixture::with_engine(engine);
            let state = &fixture.state;
            StartPath::NewMeeting.run(Arc::clone(state)).unwrap();
            let frame = crate::constants::MIMI_FRAME_SIZE;
            for samples in [frame, frame / 2] {
                fixture
                    .audio
                    .send(AudioMessage::Chunk(crate::audio::AudioChunk {
                        queue_permit: None,
                        session_id: 1,
                        samples: vec![0.1; samples],
                        captured_at: Instant::now(),
                        speaker: None,
                    }))
                    .unwrap();
            }
            let meeting = crate::async_runtime::block_on(super::super::stop_meeting_recording(
                Arc::clone(state),
            ))
            .unwrap();
            end(&fixture);

            let deadline = Instant::now() + Duration::from_secs(10);
            while matches!(
                state.current_machine_state().unwrap(),
                AppStateMachine::Stopping { .. }
            ) {
                assert!(Instant::now() < deadline, "the meeting never ended");
                std::thread::yield_now();
            }
            assert!(matches!(
                state.current_machine_state().unwrap(),
                AppStateMachine::Ready { .. }
            ));
            let saved = state.db.load_meeting(&meeting).unwrap();
            assert!(saved.ended_at.is_some());
            saved.segments.into_iter().map(|s| s.text).collect()
        }

        fn end_of_the_meeting_audio(fixture: &Fixture) {
            fixture
                .audio
                .send(AudioMessage::EndOfStream { session_id: 1 })
                .unwrap();
        }

        #[test]
        fn a_meeting_ends_well_even_if_the_engine_fails_on_the_end_of_its_audio() {
            use crate::engine::EngineError;
            use crate::test_helpers::fixtures::sample_segment;
            let engine = MockEngine::new()
                .with_transcribe_response(Ok(vec![sample_segment("on se voit", 0.0, 1.0)]), 1)
                .with_transcribe_response(Err(EngineError::InferenceError("lost".into())), 1)
                .with_flush_response(Ok(vec![sample_segment("mardi", 2.0, 3.0)]));
            let heard = words_of_a_meeting(engine, end_of_the_meeting_audio);
            assert_eq!(heard, ["on se voit", "mardi"]);
        }

        #[test]
        fn a_meeting_goes_on_after_a_frame_the_engine_fails_on() {
            use crate::engine::EngineError;
            use crate::test_helpers::fixtures::sample_segment;
            let engine = MockEngine::new()
                .with_transcribe_response(Err(EngineError::InferenceError("lost".into())), 1)
                .with_transcribe_response(Ok(vec![sample_segment("on se voit", 0.0, 1.0)]), 1)
                .with_flush_response(Ok(vec![sample_segment("mardi", 2.0, 3.0)]));
            let heard = words_of_a_meeting(engine, end_of_the_meeting_audio);
            assert_eq!(heard, ["on se voit", "mardi"]);
        }

        #[test]
        fn a_meeting_ends_well_even_if_the_end_of_its_audio_is_lost() {
            use crate::test_helpers::fixtures::sample_segment;
            let ends: [fn(&Fixture); 2] = [
                |fixture| {
                    fixture.lost_audio.fetch_add(1, Ordering::Relaxed);
                    end_of_the_meeting_audio(fixture);
                },
                |_| {},
            ];
            for end in ends {
                let engine = MockEngine::new()
                    .with_transcribe_response(Ok(vec![sample_segment("on se voit", 0.0, 1.0)]), 1)
                    .with_flush_response(Ok(vec![sample_segment("mardi", 2.0, 3.0)]));
                assert_eq!(words_of_a_meeting(engine, end), ["on se voit", "mardi"]);
            }
        }

        /// SOU-389 AC5: nobody is there to speak after a sleep or a quit.
        #[test]
        fn a_sleep_and_a_quit_forget_the_dictation_that_waits() {
            let forgets = |leave: fn(&Arc<AppState>)| {
                let fixture = Fixture::new();
                fixture.state.next_dictation.previous_is_ending();
                assert!(fixture.state.next_dictation.press());
                leave(&fixture.state);
                assert!(!fixture.state.next_dictation.close());
            };
            forgets(super::super::handle_system_will_sleep);
            forgets(|state| {
                super::super::finalize_recording_before_quit(state, Duration::from_secs(1));
            });
        }

        #[test]
        fn a_stop_during_a_start_that_then_dies_is_not_left_pending() {
            let _guard = crate::audio::capture::status_test_support::LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let fixture = Fixture::new();

            fixture
                .start(StartPath::Dictation, || {
                    assert!(super::super::halt_starting_capture(&fixture.state));
                    fixture.session_dies();
                })
                .expect_err("the session died while it was starting");

            let capture_ended = fixture
                .commands
                .try_iter()
                .skip_while(|command| !matches!(command, AudioCommand::Start { .. }))
                .any(|command| matches!(command, AudioCommand::Stop));
            assert!(capture_ended, "the stop still cuts the capture");
            fixture.end_engine_session();
            assert!(!super::super::starting_capture_stop_requested(
                &fixture.state
            ));
        }

        #[test]
        fn a_stop_during_a_successful_start_is_kept_for_the_session() {
            let _guard = crate::audio::capture::status_test_support::LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for path in [
                StartPath::Dictation,
                StartPath::NewMeeting,
                StartPath::ResumedMeeting,
            ] {
                let fixture = Fixture::new();

                fixture
                    .start(path, || {
                        assert!(super::super::halt_starting_capture(&fixture.state));
                    })
                    .unwrap();

                let machine = fixture.state.current_machine_state().unwrap();
                assert!(machine.is_recording(), "{path:?}");
                assert!(!fixture.state.capture_start.start_in_flight(), "{path:?}");
                let sent: Vec<_> = fixture.commands.try_iter().collect();
                assert!(
                    matches!(
                        sent[..],
                        [
                            AudioCommand::Start { session_id: 1, .. },
                            AudioCommand::Stop
                        ]
                    ),
                    "{path:?}"
                );
                assert!(
                    fixture.state.capture_start.take_halted_at().is_some(),
                    "{path:?}: a start that succeeded was abandoned"
                );
                drop(sent);
                fixture.end_engine_session();
            }
        }
    }
}
