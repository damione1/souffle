use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::{Arc, Mutex};

use crossbeam_channel::Sender;
use tracing::{debug, error, info, warn};

use crate::db::Database;
use crate::engine::{TranscriptionProfile, TranscriptionSegment};
use crate::lock_ext::MutexExt;
use crate::pipeline::EngineActorHandle;
use crate::state_machine::{AppStateMachine, StateAction};
use crate::transcript::{MeetingParticipant, MeetingRecordingSession, MeetingTranscript};

/// Commands sent to the audio thread
pub enum AudioCommand {
    Start {
        session_id: u64,
        target_sample_rate: u32,
        mic_gain: f32,
        /// Meeting mode: also capture system audio via a Core Audio tap
        /// and mix it with the microphone.
        capture_system_audio: bool,
        /// Diarized meeting: emit the mic (Me) and system audio (Them) as two
        /// source-tagged streams instead of one mixed stream, so each can be
        /// transcribed by its own engine. Only meaningful with system audio.
        diarize: bool,
        /// Where to record this meeting's mixed audio, if the retention
        /// setting is not off. `None` for dictation and for meetings
        /// recorded with retention off.
        record_path: Option<std::path::PathBuf>,
        /// Capture a separate raw mic/tap artifact, only with `record_path`.
        meeting_audio_diagnostic: bool,
        /// Keeps deletion refused through queued capture start and Ogg finish.
        meeting_lease: Option<crate::meeting_access::MeetingLease>,
        /// For a dictation another program asked for: the microphone stays
        /// closed once that program no longer waits for it.
        wanted: Option<crate::dictation_client::StillWanted>,
        /// The pre-spawned system audio tap, if any (macOS only).
        #[cfg(target_os = "macos")]
        tap: Option<crate::audio::system_tap::TapHandle>,
        /// The consumer side of the pre-spawned tap, if any (macOS only).
        #[cfg(target_os = "macos")]
        tap_cons: Option<ringbuf::HeapCons<f32>>,
    },
    /// Engine readiness succeeded for this capture's session. A raw
    /// diagnostic cannot be published until this acknowledgement and Stop.
    ConfirmStart {
        session_id: u64,
    },
    Stop,
    /// Stop a session whose start failed after its capture began (SOU-260),
    /// delete the audio file it started, then answer on `done`.
    Discard {
        session_id: u64,
        done: crossbeam_channel::Sender<()>,
    },
    /// Configure (or clear) the preferred microphone to use while the lid is
    /// closed with an external display attached (clamshell mode). Sent at
    /// startup and whenever the setting changes; `None` means "just follow
    /// the system default", the previous behavior.
    SetClamshellDevice(Option<String>),
    /// Refresh the input priority policy. Sent at startup and whenever
    /// related settings change.
    SetInputPolicy {
        priority: crate::audio::InputPriority,
    },
    /// Re-run input resolution and hot-swap the mic leg when needed (device
    /// list or default-input change, priority update).
    RefreshInputRoute,
}

/// Accumulated meeting segments while recording
pub struct MeetingAccumulator {
    pub write_lease: Option<crate::meeting_access::MeetingLease>,
    pub id: String,
    pub title: String,
    pub existing_segments: Vec<TranscriptionSegment>,
    pub new_segments: Vec<TranscriptionSegment>,
    pub recording_sessions: Vec<MeetingRecordingSession>,
    pub session_started_at: chrono::DateTime<chrono::Utc>,
    pub transcription_profile: TranscriptionProfile,
    pub summary: Option<String>,
    pub summary_is_stale: bool,
    pub summary_model: Option<String>,
    pub summary_generated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub structured_summary: Option<crate::transcript::StructuredSummary>,
    /// Notes the user types while the meeting records; persisted at stop.
    pub notes: Option<String>,
    /// Calendar event this meeting was started from, when any.
    pub calendar_event_id: Option<String>,
    /// Attendees captured from the calendar event, and names added by hand.
    pub participants: Vec<MeetingParticipant>,
    /// How many of `new_segments` have already been flushed to the DB by the
    /// incremental persistence path. Lets a crash mid-meeting lose at most the
    /// last unflushed batch instead of the whole session.
    pub persisted_new_count: usize,
}

impl MeetingAccumulator {
    /// Build the persisted transcript for this accumulator, appending one
    /// completed recording session ending at `ended_at`. Also used by the
    /// engine actor (via `AppState::abort_active_session`) to salvage a
    /// meeting when its recording session aborts mid-way.
    pub fn into_transcript(self, ended_at: chrono::DateTime<chrono::Utc>) -> MeetingTranscript {
        let mut segments = self.existing_segments;
        let start_segment_index = segments.len() as u64;
        let had_new_segments = !self.new_segments.is_empty();
        let has_summary = self.summary.is_some();
        segments.extend(self.new_segments);
        let end_segment_index = segments.len() as u64;

        let mut recording_sessions = self.recording_sessions;
        recording_sessions.push(MeetingRecordingSession::completed(
            uuid::Uuid::new_v4().to_string(),
            self.session_started_at,
            ended_at,
            start_segment_index,
            end_segment_index,
        ));

        let started_at = recording_sessions
            .first()
            .map(|session| session.started_at)
            .unwrap_or(self.session_started_at);
        let ended_at = recording_sessions.last().map(|session| session.ended_at);
        let duration_seconds = recording_sessions
            .iter()
            .map(|session| session.duration_seconds)
            .sum();

        MeetingTranscript {
            id: self.id,
            title: self.title,
            started_at,
            ended_at,
            duration_seconds,
            transcription_profile: self.transcription_profile,
            recording_sessions,
            segments,
            summary: self.summary,
            compact_transcript: None,
            summary_is_stale: self.summary_is_stale || (has_summary && had_new_segments),
            summary_model: self.summary_model,
            summary_generated_at: self.summary_generated_at,
            structured_summary: if had_new_segments {
                None
            } else {
                self.structured_summary
            },
            edited_transcript: None,
            notes: self.notes,
            calendar_event_id: self.calendar_event_id,
            participants: self.participants,
            // Filled in by whoever stops the session: only they can read the
            // capture snapshot before it is cleared (SOU-119).
            system_audio: None,
        }
    }
}

/// Shared application state, managed by Tauri.
/// AudioCapture lives on its own thread so CoreAudio IO stays off the UI /
/// async runtime, and the transcription engine lives on the engine actor
/// thread — both are driven via command channels.
pub struct AppState {
    pub(crate) meeting_access: crate::meeting_access::MeetingAccess,
    pub audio_cmd_sender: Sender<AudioCommand>,
    /// Wrapped in Arc so async commands can clone a handle into a blocking
    /// task (`spawn_blocking`) and keep the long crossbeam reply waits off the
    /// Tauri command thread — otherwise they freeze the window event loop.
    pub engine_actor: Arc<EngineActorHandle>,
    pub next_audio_session_id: Mutex<u64>,
    pub meeting_accumulator: Arc<Mutex<Option<MeetingAccumulator>>>,
    /// Serializes every DB write of the meeting's segments: the incremental
    /// batches, an on-demand flush, and the authoritative save at stop. Taken
    /// before `meeting_accumulator`, never while holding it.
    pub meeting_flush_lock: Arc<Mutex<()>>,
    pub db: Arc<Database>,
    pub compression: Arc<crate::summary::compress::CompressionService>,
    /// Recording storage for this state/profile. Fixtures set it to their
    /// temporary directory before sharing AppState; production uses its bundle.
    pub recordings_root: std::path::PathBuf,
    /// Silero model every session gates its audio with. Fixtures feeding
    /// synthetic audio set it to `None` so nothing is gated.
    pub vad_model_path: Option<std::path::PathBuf>,
    /// Tells a starting meeting whether it can capture system audio. Every
    /// fixture that starts one replaces `mount`: the real one opens a tap on
    /// this Mac, and macOS may ask its user for the permission.
    pub system_audio: crate::session::start::SystemAudioAccess,
    /// Developer pre-AEC capture, read once from the environment.
    pub aec_diagnostic: bool,
    /// Latest audio RMS level (0.0-1.0), stored as f32 bits in AtomicU32
    pub audio_rms: Arc<AtomicU32>,
    /// Unified state machine — the source of truth for app lifecycle
    pub machine: Mutex<AppStateMachine>,
    /// Set when a meeting recording is stopped by the system-sleep handler
    /// (as opposed to a user-initiated stop), so the frontend can offer to
    /// resume it after wake. Read non-destructively by
    /// `peek_sleep_paused_meeting`; cleared explicitly by
    /// `clear_sleep_paused_meeting` (or implicitly by `launch_meeting`,
    /// which clears it on every recording start).
    pub sleep_paused_meeting_id: Mutex<Option<String>>,
    /// The meeting whose session died, until the UI has saved the notes typed
    /// since its last autosave: the error state does not name it.
    lost_meeting_id: Mutex<Option<String>>,
    /// Serializes `apply_live_paragraph_edit`. Each edit reads the accumulator,
    /// rewrites it, then writes the rows it mirrors, and the accumulator lock
    /// is released in between so a segment arriving mid-edit is not blocked on
    /// SQLite. Without this, two edits touching the same segments can commit
    /// their database writes in the opposite order to their accumulator
    /// writes, and a failed one can restore over a newer one.
    pub live_edit_lock: Mutex<()>,
    pub ptt_paused_until: Mutex<Option<chrono::DateTime<chrono::Utc>>>,
    /// Set when `ShortcutPttStart` was emitted for the current key-down.
    /// Release only emits `ShortcutPttStop` if this is still true, so a
    /// paused PTT press cannot stop a dictation started another way.
    pub ptt_start_armed: AtomicBool,
    /// Set when `ShortcutToggle` was emitted for the current native key-down.
    /// Cleared on release so key-repeat cannot flip dictation in a loop.
    pub toggle_armed: AtomicBool,
    pub modifier_ptt_shortcut: std::sync::Arc<std::sync::RwLock<Option<String>>>,
    /// Native single-key Toggle binding (SOU-115), symmetric to PTT.
    pub modifier_toggle_shortcut: std::sync::Arc<std::sync::RwLock<Option<String>>>,
    /// Capture of a session that is still starting (SOU-260): lets a stop
    /// that lands before the engine is ready stop the microphone at once.
    pub capture_start: crate::audio::start_gate::CaptureStartGate,
    /// A dictation asked for while the previous one is ending. Here rather
    /// than in the UI: a system sleep and a quit cancel it too.
    pub next_dictation: crate::next_dictation::NextDictation,
    pub file_transcription: crate::commands::FileTranscriptionSlot,
    pub dictation_owner: crate::dictation_client::DictationOwner,
    pub dictation_clients: crate::dictation_client::DictationClients,
    pub system_sleep: crate::system_sleep::SystemSleep,
    pub today: crate::calendar::TodayReads,
    pub media_pause: crate::media_pause::MediaPause,
}

impl AppState {
    pub fn new(
        audio_cmd_sender: Sender<AudioCommand>,
        engine_actor: Arc<EngineActorHandle>,
        db: Arc<Database>,
        audio_rms: Arc<AtomicU32>,
    ) -> Self {
        Self {
            meeting_access: crate::meeting_access::MeetingAccess::default(),
            audio_cmd_sender,
            engine_actor,
            next_audio_session_id: Mutex::new(0),
            meeting_accumulator: Arc::new(Mutex::new(None)),
            meeting_flush_lock: Arc::new(Mutex::new(())),
            db,
            compression: crate::summary::compress::CompressionService::shared(),
            recordings_root: crate::audio::recorder::recordings_root(),
            vad_model_path: crate::filter::resolve_vad_model_path(),
            system_audio: crate::session::start::SystemAudioAccess::REAL,
            aec_diagnostic: crate::audio::diagnostic::enabled_by_env(),
            audio_rms,
            machine: Mutex::new(AppStateMachine::Idle),
            sleep_paused_meeting_id: Mutex::new(None),
            lost_meeting_id: Mutex::new(None),
            live_edit_lock: Mutex::new(()),
            ptt_paused_until: Mutex::new(None),
            ptt_start_armed: AtomicBool::new(false),
            toggle_armed: AtomicBool::new(false),
            modifier_ptt_shortcut: std::sync::Arc::new(std::sync::RwLock::new(None)),
            modifier_toggle_shortcut: std::sync::Arc::new(std::sync::RwLock::new(None)),
            capture_start: crate::audio::start_gate::CaptureStartGate::new(),
            next_dictation: crate::next_dictation::NextDictation::default(),
            file_transcription: crate::commands::FileTranscriptionSlot::default(),
            dictation_owner: crate::dictation_client::DictationOwner::default(),
            dictation_clients: crate::dictation_client::DictationClients::default(),
            system_sleep: crate::system_sleep::SystemSleep::default(),
            today: crate::calendar::TodayReads::default(),
            media_pause: crate::media_pause::MediaPause::default(),
        }
    }

    /// True while a 1h PTT pause is still in the future. Expired timestamps
    /// are cleared so a later tray click cannot re-arm pause by accident.
    pub fn ptt_is_paused(&self) -> bool {
        let mut until = self
            .ptt_paused_until
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        ptt_pause_is_active(&mut until)
    }

    pub fn toggle_ptt_pause(&self) {
        let mut until = self
            .ptt_paused_until
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if ptt_pause_is_active(&mut until) {
            *until = None;
        } else {
            *until = Some(chrono::Utc::now() + chrono::Duration::hours(1));
        }
    }

    /// Apply a state transition and update the machine.
    ///
    /// INVARIANT: never call window/AppKit operations while holding the
    /// `machine` mutex. `pill::sync`/`tray::sync`/`dictation_cancel::sync`
    /// dispatch to the main thread and block until it services them; a
    /// command running on the main thread may be waiting on this very mutex,
    /// which deadlocks both threads permanently. So the lock is scoped to
    /// just the transition itself, and the sync calls run after it is
    /// released.
    pub fn apply_transition(&self, action: StateAction) -> Result<AppStateMachine, String> {
        self.apply_guarded_transition(|_| Ok(action))
    }

    /// Runs `guard` under the machine lock and applies the action it returns,
    /// so a check, its effect and the state change cannot be interleaved with
    /// another transition. `guard` must not wait on the engine or touch
    /// windows: the lock is held while it runs.
    pub fn apply_guarded_transition<E: From<String>>(
        &self,
        guard: impl FnOnce(&AppStateMachine) -> Result<StateAction, E>,
    ) -> Result<AppStateMachine, E> {
        let new_state = self.transition_unsynced(guard)?;
        self.sync_transition(&new_state);
        Ok(new_state)
    }

    /// The state change alone, for a caller that still holds another AppState
    /// lock. It owes `sync_transition` once that lock is released.
    pub(crate) fn transition_unsynced<E: From<String>>(
        &self,
        guard: impl FnOnce(&AppStateMachine) -> Result<StateAction, E>,
    ) -> Result<AppStateMachine, E> {
        let mut machine = self.machine.acquire()?;
        let action = guard(&machine)?;
        let new_state = machine.clone().transition(action)?;
        debug!(
            from = machine.variant_name(),
            to = new_state.variant_name(),
            "State transition"
        );
        *machine = new_state.clone();
        Ok(new_state)
    }

    pub(crate) fn sync_transition(&self, new_state: &AppStateMachine) {
        if matches!(
            new_state,
            AppStateMachine::Stopping { .. } | AppStateMachine::Error { .. }
        ) {
            self.media_pause.recording_ended();
        }
        crate::native::bridge::dispatch(crate::native::bridge::NativeAction::RefreshRuntime);
        crate::pill::sync(self, new_state);
        crate::tray::sync(self, new_state);
        crate::dictation_cancel::sync(self, new_state);
    }

    /// Get a clone of the current machine state.
    pub fn current_machine_state(&self) -> Result<AppStateMachine, String> {
        Ok(self.machine.acquire()?.clone())
    }

    /// The engine actor released an idle model to reclaim memory. From
    /// `Ready` or an error, the machine records that the next attempt must
    /// load it again. Refused (logged) in any other state (e.g. a recording
    /// start raced the timer).
    pub fn unload_idle_model(&self) {
        if let Err(e) = self.apply_transition(StateAction::EngineGone) {
            warn!("Idle model unload: failed to apply transition: {e}");
        }
    }

    /// For the end of a state that refuses `EngineGone`: the engine may have
    /// been released meanwhile.
    pub(crate) fn notice_lost_engine(&self) {
        let counts_on_the_engine = self.current_machine_state().is_ok_and(|machine| {
            matches!(
                machine,
                AppStateMachine::Ready { .. }
                    | AppStateMachine::Error {
                        recovery: crate::state_machine::ErrorRecovery::RetryFromReady { .. },
                        ..
                    }
            )
        });
        if counts_on_the_engine && self.engine_actor.loaded_engine_info().is_none() {
            self.unload_idle_model();
        }
    }

    /// A session died mid-recording: stop audio capture, salvage any
    /// in-progress meeting to the DB, and fail the state machine so the UI
    /// leaves the recording state. Called by the engine actor after it emits
    /// the PipelineError event (the pipeline layer owns that event; this is
    /// the app-level cleanup that follows it).
    pub fn abort_active_session(
        self: &Arc<Self>,
        source: crate::state_machine::FailureSource,
        message: String,
    ) {
        // Read the verdict before discarding it. After AudioGone the capture
        // thread is already gone, so Stop is a no-op and would otherwise
        // leave this snapshot for the next meeting (SOU-119).
        let system_audio = crate::audio::capture::session_system_audio();
        let _ = self.audio_cmd_sender.send(AudioCommand::Stop);
        crate::audio::capture::discard_system_audio_status();

        // Salvage an in-progress meeting: stop_meeting_recording can no
        // longer run once the machine is in Error, so the accumulated
        // segments would otherwise be lost.
        let flushing = self.meeting_flush_lock.lock();
        let accumulator = self
            .meeting_accumulator
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(meeting) = accumulator {
            let write_lease = meeting.write_lease.clone();
            if let Some(lease) = &write_lease {
                lease.set_phase(crate::meeting_access::MeetingDeleteBlockReason::Finalizing);
            }
            let mut transcript = meeting.into_transcript(chrono::Utc::now());
            transcript.system_audio = crate::app_events::worse_system_audio(
                self.db.meeting_system_audio(&transcript.id).unwrap_or(None),
                system_audio,
            );
            match self.db.save_meeting(&transcript) {
                Ok(()) => info!(
                    id = %transcript.id,
                    "Meeting salvaged to history after session abort"
                ),
                Err(e) => error!("Failed to salvage meeting after session abort: {e}"),
            }
            drop(write_lease);
        }
        drop(flushing);

        let mut lost_dictation = None;
        let failed = self.transition_unsynced::<String>(|machine| {
            lost_dictation = crate::pill::lost_dictation(machine, source);
            *self
                .lost_meeting_id
                .lock()
                .unwrap_or_else(|p| p.into_inner()) =
                machine.recorded_meeting_id().map(str::to_string);
            Ok(StateAction::Fail { source, message })
        });
        match failed {
            Ok(machine) => {
                // Before the sync, or the pill would hide and come back.
                if let Some(failure) = lost_dictation {
                    crate::pill::hold_failure(self, failure);
                }
                self.sync_transition(&machine);
            }
            Err(e) => warn!("Failed to apply Fail transition after session abort: {e}"),
        }
    }

    /// The meeting whose session died last, named once.
    pub fn take_lost_meeting(&self) -> Option<String> {
        self.lost_meeting_id
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// Close the header of a meeting whose start failed. Only the meeting
    /// `lease` reserves is touched: another unfinished id is not owned here
    /// and must not be loaded then recreated after an authorized deletion.
    /// The lease is borrowed, so the reservation outlives this recovery and
    /// ends with its last writer.
    pub(crate) fn recover_failed_meeting_start(
        &self,
        meeting_id: &str,
        lease: Option<&crate::meeting_access::MeetingLease>,
    ) -> Result<usize, crate::meeting_access::MeetingRecoveryError> {
        self.recover_failed_meeting_start_with(meeting_id, lease, &|id| self.has_recorded_audio(id))
    }

    pub(crate) fn recover_failed_meeting_start_with(
        &self,
        meeting_id: &str,
        lease: Option<&crate::meeting_access::MeetingLease>,
        has_recorded_audio: &dyn Fn(&str) -> Result<bool, String>,
    ) -> Result<usize, crate::meeting_access::MeetingRecoveryError> {
        use crate::meeting_access::MeetingRecoveryError;
        if let Some(lease) = lease {
            lease.set_phase(crate::meeting_access::MeetingDeleteBlockReason::Finalizing);
        }
        if !self
            .db
            .meeting_exists(meeting_id)
            .map_err(MeetingRecoveryError::Database)?
        {
            return Err(MeetingRecoveryError::Missing(meeting_id.to_string()));
        }
        let probe_failed = std::cell::Cell::new(false);
        self.db
            .recover_unfinished_meeting_with(meeting_id, &|id| {
                has_recorded_audio(id).inspect_err(|_| probe_failed.set(true))
            })
            .map_err(|error| {
                if probe_failed.get() {
                    MeetingRecoveryError::Audio(error)
                } else {
                    MeetingRecoveryError::Database(error)
                }
            })
    }

    pub(crate) fn has_recorded_audio(&self, id: &str) -> Result<bool, String> {
        crate::audio::recorder::list_session_files_in(&self.recordings_root.join(id))
            .map(|files| !files.is_empty())
            .map_err(|e| format!("List session files for {id}: {e}"))
    }

    /// Remember that a meeting recording was stopped by the system-sleep
    /// handler, so the frontend can offer to resume it once the system wakes.
    pub fn set_sleep_paused_meeting(&self, meeting_id: String) {
        if let Ok(mut guard) = self.sleep_paused_meeting_id.lock() {
            *guard = Some(meeting_id);
        }
    }

    /// Return the meeting id paused by sleep, if any, without clearing it.
    /// The caller decides when the flag should go away (a resume that
    /// actually starts, or an explicit user refusal) instead of it being
    /// consumed by the mere act of checking: the wake handler may need to
    /// check more than once while the sleep-triggered stop is still
    /// draining.
    pub fn peek_sleep_paused_meeting(&self) -> Option<String> {
        self.sleep_paused_meeting_id
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Clear the meeting id paused by sleep. Called after a resume actually
    /// starts, or after the user explicitly declines to resume. Also called
    /// unconditionally by `launch_meeting` on every recording start, which
    /// is what makes a stale id harmless even if neither of those happens.
    pub fn clear_sleep_paused_meeting(&self) {
        if let Ok(mut guard) = self.sleep_paused_meeting_id.lock() {
            *guard = None;
        }
    }
}

pub(crate) fn ptt_pause_is_active(until: &mut Option<chrono::DateTime<chrono::Utc>>) -> bool {
    match *until {
        Some(t) if t > chrono::Utc::now() => true,
        Some(_) => {
            *until = None;
            false
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::default_transcription_profile;
    use crate::transcript::MeetingRecordingSession;
    use chrono::Duration;

    #[test]
    fn into_transcript_appends_resumed_session_and_marks_summary_stale() {
        let first_start = chrono::Utc::now();
        let first_end = first_start + Duration::seconds(30);
        let second_start = first_end + Duration::minutes(5);
        let second_end = second_start + Duration::seconds(45);

        let accumulator = MeetingAccumulator {
            write_lease: None,
            id: "meeting-1".to_string(),
            title: "Roadmap".to_string(),
            existing_segments: vec![TranscriptionSegment {
                text: "Existing".to_string(),
                start_time: 0.0,
                end_time: 1.0,
                is_final: true,
                language: None,
                confidence: None,
                speaker: None,
            }],
            new_segments: vec![TranscriptionSegment {
                text: "Appended".to_string(),
                start_time: 1.0,
                end_time: 2.0,
                is_final: true,
                language: None,
                confidence: None,
                speaker: None,
            }],
            recording_sessions: vec![MeetingRecordingSession::completed(
                "session-1".to_string(),
                first_start,
                first_end,
                0,
                1,
            )],
            session_started_at: second_start,
            transcription_profile: default_transcription_profile(),
            summary: Some("Old summary".to_string()),
            summary_is_stale: false,
            summary_model: Some("qwen".to_string()),
            summary_generated_at: Some(first_end),
            structured_summary: Some(crate::transcript::StructuredSummary {
                decisions: vec!["Old decision".to_string()],
                action_items: vec![],
                open_questions: vec![],
            }),
            notes: None,
            calendar_event_id: None,
            participants: Vec::new(),
            persisted_new_count: 0,
        };

        let transcript = accumulator.into_transcript(second_end);

        assert_eq!(transcript.id, "meeting-1");
        assert_eq!(transcript.recording_sessions.len(), 2);
        assert_eq!(transcript.recording_sessions[1].start_segment_index, 1);
        assert_eq!(transcript.recording_sessions[1].end_segment_index, 2);
        assert_eq!(transcript.segments.len(), 2);
        assert!(transcript.summary_is_stale);
        assert!(transcript.structured_summary.is_none());
        assert_eq!(transcript.started_at, first_start);
        assert_eq!(transcript.ended_at, Some(second_end));
        assert_eq!(transcript.duration_seconds, 75.0);
    }

    #[test]
    fn into_transcript_preserves_fresh_summary_when_no_new_segments_arrive() {
        let started_at = chrono::Utc::now();
        let ended_at = started_at + Duration::seconds(10);

        let accumulator = MeetingAccumulator {
            write_lease: None,
            id: "meeting-2".to_string(),
            title: "Silent Resume".to_string(),
            existing_segments: Vec::new(),
            new_segments: Vec::new(),
            recording_sessions: Vec::new(),
            session_started_at: started_at,
            transcription_profile: default_transcription_profile(),
            summary: Some("Still current".to_string()),
            summary_is_stale: false,
            summary_model: Some("qwen".to_string()),
            summary_generated_at: Some(started_at),
            structured_summary: None,
            notes: None,
            calendar_event_id: None,
            participants: Vec::new(),
            persisted_new_count: 0,
        };

        let transcript = accumulator.into_transcript(ended_at);

        assert_eq!(transcript.recording_sessions.len(), 1);
        assert_eq!(transcript.duration_seconds, 10.0);
        assert!(!transcript.summary_is_stale);
    }

    #[test]
    fn expired_ptt_pause_is_cleared_and_not_active() {
        let mut until = Some(chrono::Utc::now() - Duration::minutes(1));
        assert!(!ptt_pause_is_active(&mut until));
        assert!(until.is_none());
    }

    #[test]
    fn future_ptt_pause_stays_active() {
        let mut until = Some(chrono::Utc::now() + Duration::hours(1));
        assert!(ptt_pause_is_active(&mut until));
        assert!(until.is_some());
    }
}
