//! Transcribes an audio file the user chose. The file holds the state machine
//! from the moment it opens to the end of its job, so nothing can be recorded
//! meanwhile, and every way out gives the machine back.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crossbeam_channel::{Receiver, Sender};
use tracing::{info, warn};

use crate::audio::{AudioFile, AudioFileError};
use crate::db::file_transcripts::FileTranscript;
use crate::engine::{ModelLocation, TranscriptionProfile};
use crate::filter::{SpeechDetectorLoader, load_speech_detector};
use crate::pipeline::{FileEvent, FileFailure, FileJob};
use crate::settings::AppSettings;
use crate::state::AppState;
use crate::state_machine::{AppStateMachine, EngineAfterFile, FailureSource, StateAction};

/// Status code the interface translates.
pub const FILE_TRANSCRIPTION_RUNNING: &str = "FILE_TRANSCRIPTION_RUNNING";

pub(crate) fn refuse_during_file(machine: &AppStateMachine) -> Result<(), String> {
    if machine.is_transcribing_file() {
        Err(FILE_TRANSCRIPTION_RUNNING.into())
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum FileTranscriptionEvent {
    /// The state machine refuses recordings from now on.
    Preparing,
    /// The model is ready and the transcription begins.
    Running,
    /// Share of the file already transcribed, from 0 to 1.
    Progress(f32),
    /// The last event, sent once the app can record again. Carries the id of
    /// the new history entry.
    Ended(Result<String, FileTranscriptionFailure>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileTranscriptionFailure {
    Cancelled,
    Unreadable,
    Empty,
    NoSpeech,
    ModelMissing,
    ModelFailed,
    /// Nothing can tell speech from noise.
    NoDetector,
    /// Something is recording, starting to, or changing the model.
    Busy,
    Failed,
    NotSaved,
}

impl From<AudioFileError> for FileTranscriptionFailure {
    fn from(error: AudioFileError) -> Self {
        match error {
            AudioFileError::Unreadable => Self::Unreadable,
            AudioFileError::Empty => Self::Empty,
        }
    }
}

/// The file being transcribed, one at a time.
#[derive(Default)]
pub struct FileTranscriptionSlot(Mutex<Slot>);

#[derive(Default)]
enum Slot {
    #[default]
    Free,
    /// Dropping the sender cancels the job.
    Running(Sender<Infallible>),
    Cancelled,
    /// Too late to cancel.
    Saving,
}

impl FileTranscriptionSlot {
    fn slot(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn occupy(&self) -> Option<Receiver<Infallible>> {
        let mut slot = self.slot();
        match *slot {
            Slot::Free => {
                let (sender, cancelled) = crossbeam_channel::bounded(0);
                *slot = Slot::Running(sender);
                Some(cancelled)
            }
            Slot::Running(_) | Slot::Cancelled | Slot::Saving => None,
        }
    }

    fn free(&self) {
        *self.slot() = Slot::Free;
    }

    fn is_cancelled(&self) -> bool {
        matches!(*self.slot(), Slot::Cancelled)
    }

    /// Decides once between the text and a cancel: `true` saves the text, and
    /// no cancel is accepted any more.
    fn starts_saving(&self) -> bool {
        let mut slot = self.slot();
        let saves = matches!(*slot, Slot::Running(_));
        if saves {
            *slot = Slot::Saving;
        }
        saves
    }

    fn cancel(&self) -> bool {
        let mut slot = self.slot();
        match std::mem::replace(&mut *slot, Slot::Cancelled) {
            Slot::Running(sender) => {
                drop(sender);
                true
            }
            nothing @ (Slot::Free | Slot::Cancelled | Slot::Saving) => {
                *slot = nothing;
                false
            }
        }
    }
}

/// The transcription stops at the next piece of audio; its `Ended` event
/// follows. `false` when there is nothing to cancel, or when the text is
/// already being saved.
pub fn cancel_file_transcription(state: &AppState) -> bool {
    state.file_transcription.cancel()
}

/// Deletes a file's transcript, never the file.
pub fn delete_file_transcript(state: Arc<AppState>, id: String) -> Result<(), String> {
    state.db.delete_file_transcript(&id)
}

/// Transcribes `path` on its own thread, which is also the one `on_event` is
/// called from. An `Err` means nothing was started.
pub fn start_file_transcription(
    state: &Arc<AppState>,
    path: PathBuf,
    on_event: impl Fn(FileTranscriptionEvent) + Send + 'static,
) -> Result<(), FileTranscriptionFailure> {
    spawn_transcription(state, path, on_disk, load_speech_detector, on_event)
}

fn selected_profile(state: &AppState) -> Result<TranscriptionProfile, FileTranscriptionFailure> {
    let settings = AppSettings::load_read_only(&state.db).map_err(|error| {
        warn!("File transcription: settings load failed: {error}");
        FileTranscriptionFailure::Failed
    })?;
    crate::engine::resolve_transcription_profile(
        Some(&settings.transcription_engine_id),
        Some(&settings.transcription_model_id),
        Some(&settings.transcription_backend_id),
    )
    .map_err(|_| FileTranscriptionFailure::ModelMissing)
}

fn on_disk(profile: &TranscriptionProfile) -> Located {
    if !crate::models::model_exists(profile) {
        return Err(FileTranscriptionFailure::ModelMissing);
    }
    crate::models::model_location(profile).map_err(|_| FileTranscriptionFailure::ModelMissing)
}

type Located = Result<ModelLocation, FileTranscriptionFailure>;

fn spawn_transcription(
    state: &Arc<AppState>,
    path: PathBuf,
    find_model: impl Fn(&TranscriptionProfile) -> Located + Send + 'static,
    detector: SpeechDetectorLoader,
    on_event: impl Fn(FileTranscriptionEvent) + Send + 'static,
) -> Result<(), FileTranscriptionFailure> {
    let cancelled = state
        .file_transcription
        .occupy()
        .ok_or(FileTranscriptionFailure::Busy)?;
    let job_state = Arc::clone(state);
    std::thread::Builder::new()
        .name("file-transcription".into())
        .spawn(move || {
            let mut unfinished_load = None;
            let ended = transcribe(
                &job_state,
                &path,
                &find_model,
                detector,
                &cancelled,
                &on_event,
                &mut unfinished_load,
            );
            match &ended {
                Ok(_) => info!("File transcription saved"),
                Err(failure) => info!("File transcription ended without text: {failure:?}"),
            }
            job_state.file_transcription.free();
            on_event(FileTranscriptionEvent::Ended(ended));
            if let Some(events) = unfinished_load {
                finish_model_load(&job_state, &events);
            }
        })
        .map(|_| ())
        .map_err(|error| {
            warn!("File transcription thread: {error}");
            state.file_transcription.free();
            FileTranscriptionFailure::Failed
        })
}

/// Holds the state machine in `TranscribingFile`, and gives it back when dropped.
struct ExclusiveState<'a> {
    state: &'a AppState,
    /// What the machine goes back to until the engine is asked for something.
    before: Option<AppStateMachine>,
}

impl<'a> ExclusiveState<'a> {
    fn claim(
        state: &'a AppState,
        profile: &TranscriptionProfile,
    ) -> Result<Self, FileTranscriptionFailure> {
        let mut before = None;
        // Inside the boundary, a recording that is starting is either seen
        // here or sees the file.
        let claimed = state.capture_start.with_start_boundary(|starting| {
            if starting {
                return Err("A recording is starting".to_string());
            }
            state.transition_unsynced(|machine| {
                before = Some(machine.clone());
                Ok(StateAction::StartFile {
                    profile: profile.clone(),
                })
            })
        });
        match claimed {
            Ok(machine) => {
                let hold = Self { state, before };
                state.sync_transition(&machine);
                Ok(hold)
            }
            Err(error) => {
                info!("File transcription refused: {error}");
                Err(FileTranscriptionFailure::Busy)
            }
        }
    }

    fn engine_is_asked(&mut self) {
        self.before = None;
    }

    /// Cancelled while the model loads, which nothing can interrupt: the
    /// machine goes on as after any other load.
    fn leave_loading(self) {
        self.end(StateAction::EndFile {
            engine: EngineAfterFile::Loading,
        });
    }

    fn end(&self, action: StateAction) {
        let holds = self
            .state
            .current_machine_state()
            .is_ok_and(|machine| machine.is_transcribing_file());
        if holds && let Err(error) = self.state.apply_transition(action) {
            warn!("End of a file transcription refused: {error}");
        }
        self.state.notice_lost_engine();
    }
}

impl Drop for ExclusiveState<'_> {
    fn drop(&mut self) {
        let engine = if self.state.engine_actor.loaded_engine_info().is_some() {
            EngineAfterFile::Loaded
        } else {
            EngineAfterFile::Unloaded
        };
        let action = match self.before.take() {
            Some(before) => StateAction::GiveUpFile {
                before: Box::new(before),
            },
            None => StateAction::EndFile { engine },
        };
        self.end(action);
    }
}

fn transcribe(
    state: &Arc<AppState>,
    path: &Path,
    find_model: &impl Fn(&TranscriptionProfile) -> Located,
    detector: SpeechDetectorLoader,
    cancelled: &Receiver<Infallible>,
    on_event: &impl Fn(FileTranscriptionEvent),
    unfinished_load: &mut Option<Receiver<FileEvent>>,
) -> Result<String, FileTranscriptionFailure> {
    let profile = selected_profile(state)?;
    let mut hold = ExclusiveState::claim(state, &profile)?;
    on_event(FileTranscriptionEvent::Preparing);

    let audio = AudioFile::open(path)?;
    let duration_seconds = audio.duration_seconds();
    let location = find_model(&profile)?;
    let (pipeline_config, dictionary_entries) = filters(state).map_err(|error| {
        warn!("File transcription: filters unavailable: {error}");
        FileTranscriptionFailure::Failed
    })?;
    if state.file_transcription.is_cancelled() {
        return Err(FileTranscriptionFailure::Cancelled);
    }

    let events = state.engine_actor.transcribe_file(FileJob {
        audio,
        profile,
        location,
        pipeline_config,
        detector,
        dictionary_entries,
        cancelled: cancelled.clone(),
    });

    // The engine may still be busy with something else: a file cancelled until
    // it answers leaves no load to wait for.
    match events.recv() {
        Ok(FileEvent::Started) => hold.engine_is_asked(),
        Ok(FileEvent::Ended(Err(failure))) => return Err(settled(failure)),
        Ok(FileEvent::Ended(Ok(_)) | FileEvent::ModelLoaded | FileEvent::Progress(_)) | Err(_) => {
            return Err(FileTranscriptionFailure::ModelFailed);
        }
    }
    crossbeam_channel::select! {
        recv(events) -> event => match event {
            Ok(FileEvent::ModelLoaded) => {}
            Ok(FileEvent::Ended(Err(failure))) => return Err(settled(failure)),
            Ok(FileEvent::Ended(Ok(_)) | FileEvent::Started | FileEvent::Progress(_)) | Err(_) => {
                return Err(FileTranscriptionFailure::ModelFailed);
            }
        },
        recv(cancelled) -> _ => {
            hold.leave_loading();
            *unfinished_load = Some(events);
            return Err(FileTranscriptionFailure::Cancelled);
        }
    }
    on_event(FileTranscriptionEvent::Running);

    let mut shown_percent = 0;
    let text = loop {
        match events.recv() {
            Ok(FileEvent::Progress(progress)) => {
                let percent = (progress * 100.0) as u32;
                if percent != shown_percent {
                    shown_percent = percent;
                    on_event(FileTranscriptionEvent::Progress(progress));
                }
            }
            Ok(FileEvent::Ended(outcome)) => break outcome.map_err(settled)?,
            Ok(FileEvent::Started | FileEvent::ModelLoaded) => {}
            Err(_) => return Err(FileTranscriptionFailure::Failed),
        }
    };

    let transcript = FileTranscript {
        id: uuid::Uuid::new_v4().to_string(),
        file_name: path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        duration_seconds,
        text: super::correct_dictation_text(Arc::clone(state), text),
        timestamp: chrono::Utc::now().to_rfc3339(),
    };
    let saved = state
        .db
        .add_file_transcript(&transcript, || state.file_transcription.starts_saving())
        .map_err(|error| {
            warn!("File transcript not saved: {error}");
            FileTranscriptionFailure::NotSaved
        })?;
    if saved {
        Ok(transcript.id)
    } else {
        Err(FileTranscriptionFailure::Cancelled)
    }
}

fn filters(
    state: &AppState,
) -> Result<
    (
        crate::filter::PipelineConfig,
        Vec<crate::filter::DictionaryEntry>,
    ),
    String,
> {
    let settings = AppSettings::load_read_only(&state.db)?;
    Ok((
        settings.pipeline_config(state.vad_model_path.clone()),
        state.db.list_dictionary_entries()?,
    ))
}

fn settled(failure: FileFailure) -> FileTranscriptionFailure {
    match failure {
        FileFailure::ModelLoad(error) => {
            warn!("File transcription: model load failed: {error}");
            FileTranscriptionFailure::ModelFailed
        }
        FileFailure::Audio(error) => error.into(),
        FileFailure::NoDetector(error) => {
            warn!("File transcription: no speech detector: {error}");
            FileTranscriptionFailure::NoDetector
        }
        FileFailure::NoSpeech => FileTranscriptionFailure::NoSpeech,
        FileFailure::Engine(error) => {
            warn!("File transcription: engine failed: {error}");
            FileTranscriptionFailure::Failed
        }
        FileFailure::Cancelled => FileTranscriptionFailure::Cancelled,
    }
}

fn finish_model_load(state: &AppState, events: &Receiver<FileEvent>) {
    let failed = |message| StateAction::Fail {
        source: FailureSource::Model,
        message,
    };
    let mut action = failed("Engine actor disconnected".into());
    // To the end of the job, which can still lose the engine it has loaded.
    for event in events {
        match event {
            FileEvent::ModelLoaded => action = StateAction::LoadComplete,
            FileEvent::Ended(Err(FileFailure::ModelLoad(message))) => action = failed(message),
            FileEvent::Ended(_) | FileEvent::Started | FileEvent::Progress(_) => {}
        }
    }
    if let Err(error) = state.apply_transition(action) {
        warn!("Model load after a cancelled file refused: {error}");
    }
    state.notice_lost_engine();
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use souffle_schema::sql::table::FILE_TRANSCRIPTS;

    use super::*;
    use crate::audio::AudioMessage;
    use crate::engine::{
        AudioInputRequirements, EngineError, TranscriptionEngine, TranscriptionProfileSelection,
        TranscriptionRuntimePhase, TranscriptionSegment, default_transcription_profile,
    };
    use crate::progress::ProgressChannel;
    use crate::state::AudioCommand;
    use crate::state_machine::{ErrorRecovery, RecordingKind};
    use crate::test_helpers::speech::hears_sound;

    const RATE: u32 = 16_000;
    const FRAME: u32 = 1_600;
    const PATIENCE: Duration = Duration::from_secs(10);

    type Ending = Result<String, FileTranscriptionFailure>;

    /// Stops the engine where it stands until `open` is dropped.
    #[derive(Clone)]
    struct Gate {
        entered: Sender<()>,
        open: Receiver<Infallible>,
    }

    impl Gate {
        fn new() -> (Self, Receiver<()>, Sender<Infallible>) {
            let (entered, was_entered) = crossbeam_channel::unbounded();
            let (opener, open) = crossbeam_channel::bounded(0);
            (Self { entered, open }, was_entered, opener)
        }

        fn pass(&self) {
            let _ = self.entered.send(());
            let _ = self.open.recv();
        }
    }

    #[derive(Clone)]
    enum Script {
        Says(&'static str),
        CannotLoad,
        Fails,
        Panics,
        LoadsAt(Gate),
        HearsAt(Gate),
        TakesItsTime,
        /// Reset number `n` fails, and all the later ones of that engine.
        LosesItsModelAt(usize),
        /// Every reset but the first waits.
        GetsReadyAgainAt(Gate),
    }

    struct ScriptedEngine {
        script: Script,
        counts: Arc<Counts>,
        lost: bool,
    }

    /// Shared by the engines a fixture loads one after the other.
    #[derive(Default)]
    struct Counts {
        loads: AtomicUsize,
        resets: AtomicUsize,
        frames: AtomicUsize,
    }

    impl TranscriptionEngine for ScriptedEngine {
        fn load_model(&mut self, _: &Path) -> Result<(), EngineError> {
            match &self.script {
                Script::CannotLoad => return Err(EngineError::LoadError("damaged".into())),
                Script::LoadsAt(gate) => gate.pass(),
                Script::Says(_)
                | Script::Fails
                | Script::Panics
                | Script::HearsAt(_)
                | Script::TakesItsTime
                | Script::LosesItsModelAt(_)
                | Script::GetsReadyAgainAt(_) => {}
            }
            Ok(())
        }

        fn unload_model(&mut self) -> Result<(), EngineError> {
            Ok(())
        }

        fn reset_state(&mut self) -> Result<(), EngineError> {
            let reset = self.counts.resets.fetch_add(1, Ordering::SeqCst) + 1;
            match &self.script {
                Script::LosesItsModelAt(at) => self.lost |= reset == *at,
                Script::GetsReadyAgainAt(gate) if reset > 1 => gate.pass(),
                Script::GetsReadyAgainAt(_)
                | Script::Says(_)
                | Script::CannotLoad
                | Script::Fails
                | Script::Panics
                | Script::LoadsAt(_)
                | Script::HearsAt(_)
                | Script::TakesItsTime => {}
            }
            if self.lost {
                Err(EngineError::NotInitialized)
            } else {
                Ok(())
            }
        }

        fn audio_requirements(&self) -> AudioInputRequirements {
            AudioInputRequirements {
                sample_rate_hz: RATE,
                channels: 1,
                chunk_size_samples: FRAME,
            }
        }

        fn transcribe(
            &mut self,
            _: &[f32],
            _: Option<&str>,
        ) -> Result<Vec<TranscriptionSegment>, EngineError> {
            self.counts.frames.fetch_add(1, Ordering::SeqCst);
            match &self.script {
                Script::Fails => return Err(EngineError::OutOfMemory),
                Script::Panics => panic!("scripted engine crash"),
                Script::HearsAt(gate) => gate.pass(),
                Script::TakesItsTime => std::thread::sleep(Duration::from_millis(20)),
                Script::Says(_)
                | Script::CannotLoad
                | Script::LoadsAt(_)
                | Script::LosesItsModelAt(_)
                | Script::GetsReadyAgainAt(_) => {}
            }
            Ok(vec![])
        }

        fn flush(&mut self) -> Result<Vec<TranscriptionSegment>, EngineError> {
            let text = match self.script {
                Script::Says(text) => text,
                Script::CannotLoad
                | Script::Fails
                | Script::Panics
                | Script::LoadsAt(_)
                | Script::HearsAt(_)
                | Script::TakesItsTime
                | Script::LosesItsModelAt(_)
                | Script::GetsReadyAgainAt(_) => "bonjour",
            };
            Ok(vec![TranscriptionSegment {
                text: text.into(),
                start_time: 0.0,
                end_time: 1.0,
                is_final: true,
                language: None,
                confidence: None,
                speaker: None,
            }])
        }
    }

    struct Fixture {
        state: Arc<AppState>,
        counts: Arc<Counts>,
        capture: Receiver<AudioCommand>,
        audio: Sender<AudioMessage>,
        dir: tempfile::TempDir,
    }

    impl Fixture {
        /// The selected model is on disk and not loaded.
        fn new(script: Script) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db = crate::db::Database::open(&dir.path().join("test.db")).unwrap();
            AppSettings {
                feedback_sounds_enabled: false,
                ..Default::default()
            }
            .save(&db)
            .unwrap();
            db.save_meeting(&crate::test_helpers::fixtures::sample_meeting("m1"))
                .unwrap();

            let counts = Arc::new(Counts::default());
            let engine_counts = Arc::clone(&counts);
            let (audio, audio_rx) = crossbeam_channel::unbounded();
            let actor = crate::pipeline::EngineActorHandle::spawn(
                audio_rx,
                Arc::new(AtomicU64::new(0)),
                Arc::new(Mutex::new(None)),
                Box::new(move |_| {
                    engine_counts.loads.fetch_add(1, Ordering::SeqCst);
                    Ok(Box::new(ScriptedEngine {
                        script: script.clone(),
                        counts: Arc::clone(&engine_counts),
                        lost: false,
                    }))
                }),
            )
            .unwrap();
            let (capture_tx, capture) = crossbeam_channel::unbounded();
            let mut state = AppState::new(
                capture_tx,
                Arc::new(actor),
                Arc::new(db),
                Arc::new(AtomicU32::new(0)),
            );
            state.recordings_root = dir.path().join("recordings");
            state.vad_model_path = None;
            state.system_audio.mount = || Err("no tap in a test".into());
            *state.machine.lock().unwrap() = AppStateMachine::Downloaded {
                profile: default_transcription_profile(),
            };
            Self {
                state: Arc::new(state),
                counts,
                capture,
                audio,
                dir,
            }
        }

        fn sound(&self, seconds: u32) -> PathBuf {
            let folder = self.dir.path().join("sounds");
            std::fs::create_dir_all(&folder).unwrap();
            let path = folder.join("Entretien.wav");
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: RATE,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut writer = hound::WavWriter::create(&path, spec).unwrap();
            for n in 0..RATE * seconds {
                writer.write_sample((n % 5_000) as i16).unwrap();
            }
            writer.finalize().unwrap();
            path
        }

        fn start(&self, path: PathBuf) -> Receiver<FileTranscriptionEvent> {
            self.try_start(path).unwrap()
        }

        fn try_start(
            &self,
            path: PathBuf,
        ) -> Result<Receiver<FileTranscriptionEvent>, FileTranscriptionFailure> {
            let (events, received) = crossbeam_channel::unbounded();
            spawn_transcription(&self.state, path, found, hears_sound, move |event| {
                let _ = events.send(event);
            })
            .map(|()| received)
        }

        fn run(&self, path: PathBuf) -> Ending {
            ending(&self.start(path))
        }

        fn machine(&self) -> AppStateMachine {
            self.state.current_machine_state().unwrap()
        }

        fn files(&self) -> Vec<FileTranscript> {
            self.state.db.list_file_transcripts().unwrap()
        }

        fn dictate(&self) -> Result<(), String> {
            crate::async_runtime::block_on(crate::commands::start_transcription(
                Arc::clone(&self.state),
                ProgressChannel::new(|_| {}),
                false,
            ))
        }

        fn load_model(&self) {
            let profile = default_transcription_profile();
            self.state
                .engine_actor
                .load_model(profile.clone(), PathBuf::from("/tmp"))
                .unwrap();
            *self.state.machine.lock().unwrap() = AppStateMachine::Ready { profile };
        }

        /// What a dictation asked for now would find.
        fn assert_free(&self, context: &str) {
            let machine = self.machine();
            let next = match &machine {
                AppStateMachine::Ready { .. } => {
                    machine.transition(StateAction::StartDictation { session_id: 9 })
                }
                AppStateMachine::Downloaded { profile } => {
                    let profile = profile.clone();
                    machine.transition(StateAction::StartLoad { profile })
                }
                AppStateMachine::Idle
                | AppStateMachine::Downloading { .. }
                | AppStateMachine::Loading { .. }
                | AppStateMachine::RecordingDictation { .. }
                | AppStateMachine::RecordingMeeting { .. }
                | AppStateMachine::Stopping { .. }
                | AppStateMachine::TranscribingFile { .. }
                | AppStateMachine::Unloading { .. }
                | AppStateMachine::Error { .. } => panic!("{context}: left in {machine:?}"),
            };
            assert!(next.is_ok(), "{context}: {next:?}");
        }
    }

    fn found(_: &TranscriptionProfile) -> Located {
        Ok(ModelLocation::Files(PathBuf::from("/tmp")))
    }

    fn ending(events: &Receiver<FileTranscriptionEvent>) -> Ending {
        loop {
            match events.recv_timeout(PATIENCE).expect("the file never ended") {
                FileTranscriptionEvent::Ended(ending) => return ending,
                FileTranscriptionEvent::Preparing
                | FileTranscriptionEvent::Running
                | FileTranscriptionEvent::Progress(_) => {}
            }
        }
    }

    fn eventually(what: &str, reached: impl Fn() -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !reached() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn a_file_becomes_a_history_entry_and_the_app_can_record_again() {
        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let fixture = Fixture::new(Script::Says("bonjour tout le monde"));
        let path = fixture.sound(3);
        let original = std::fs::read(&path).unwrap();

        let events = fixture.start(path.clone());
        let mut seen = Vec::new();
        let id = loop {
            match events.recv_timeout(PATIENCE).unwrap() {
                FileTranscriptionEvent::Ended(ending) => break ending.unwrap(),
                event @ (FileTranscriptionEvent::Preparing
                | FileTranscriptionEvent::Running
                | FileTranscriptionEvent::Progress(_)) => seen.push(event),
            }
        };

        assert_eq!(
            seen[..2],
            [
                FileTranscriptionEvent::Preparing,
                FileTranscriptionEvent::Running
            ]
        );
        assert_eq!(seen.last(), Some(&FileTranscriptionEvent::Progress(1.0)));
        assert!(seen.len() > 3, "progress in one step: {seen:?}");
        let files = fixture.files();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].id, id);
        assert_eq!(files[0].file_name, "Entretien.wav");
        assert_eq!(files[0].text, "bonjour tout le monde");
        assert_eq!(files[0].duration_seconds, 3.0);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
        assert!(!fixture.state.recordings_root.exists(), "audio was kept");

        fixture.dictate().expect("a dictation starts again");
        assert!(matches!(
            fixture.machine(),
            AppStateMachine::RecordingDictation { .. }
        ));
    }

    #[test]
    fn a_file_that_fails_leaves_no_entry_and_gives_the_app_back() {
        for (script, failure) in [
            (Script::CannotLoad, FileTranscriptionFailure::ModelFailed),
            (Script::Fails, FileTranscriptionFailure::Failed),
            (Script::Panics, FileTranscriptionFailure::Failed),
            (Script::Says("  "), FileTranscriptionFailure::NoSpeech),
        ] {
            let fixture = Fixture::new(script);
            assert_eq!(fixture.run(fixture.sound(1)), Err(failure));
            assert_eq!(fixture.files(), []);
            fixture.assert_free(&format!("{failure:?}"));
            assert!(
                fixture.try_start(fixture.sound(1)).is_ok(),
                "{failure:?}: another file is refused"
            );
        }
    }

    #[test]
    fn a_lost_engine_gives_the_app_back() {
        let fixture = Fixture::new(Script::Says("bonjour"));
        fixture.state.engine_actor.shutdown().unwrap();
        assert_eq!(
            fixture.run(fixture.sound(1)),
            Err(FileTranscriptionFailure::ModelFailed)
        );
        fixture.assert_free("engine lost");
    }

    #[test]
    fn a_file_without_readable_sound_leaves_the_app_as_it_was() {
        let profile = default_transcription_profile;
        let fixture = Fixture::new(Script::Says("bonjour"));
        let damaged = fixture.dir.path().join("damaged.mp3");
        std::fs::write(&damaged, "not a sound").unwrap();
        for before in [
            AppStateMachine::Idle,
            AppStateMachine::Downloaded { profile: profile() },
            AppStateMachine::Error {
                source: FailureSource::Model,
                message: "damaged".into(),
                recovery: ErrorRecovery::RetryFromDownloaded { profile: profile() },
            },
        ] {
            for (path, failure) in [
                (damaged.clone(), FileTranscriptionFailure::Unreadable),
                (fixture.sound(0), FileTranscriptionFailure::Empty),
            ] {
                *fixture.state.machine.lock().unwrap() = before.clone();
                assert_eq!(fixture.run(path), Err(failure));
                assert_eq!(format!("{:?}", fixture.machine()), format!("{before:?}"));
                assert_eq!(fixture.files(), []);
            }
        }
        assert_eq!(fixture.counts.loads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn without_a_speech_detector_a_file_says_so_and_saves_nothing() {
        let fixture = Fixture::new(Script::Says("Thank you."));
        let (events, received) = crossbeam_channel::unbounded();
        spawn_transcription(
            &fixture.state,
            fixture.sound(1),
            found,
            load_speech_detector,
            move |event| {
                let _ = events.send(event);
            },
        )
        .unwrap();
        assert_eq!(ending(&received), Err(FileTranscriptionFailure::NoDetector));
        assert_eq!(fixture.files(), []);
        fixture.assert_free("no detector");
    }

    /// The reset before the file fails, or the one that follows it.
    #[test]
    fn after_the_engine_is_lost_a_dictation_and_another_file_both_work() {
        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (lost_at, first) in [(1, Err(FileTranscriptionFailure::Failed)), (2, Ok(()))] {
            for dictates in [true, false] {
                let fixture = Fixture::new(Script::LosesItsModelAt(lost_at));
                fixture
                    .state
                    .engine_actor
                    .attach_app(Arc::clone(&fixture.state));
                let case = format!("reset {lost_at}, then a dictation: {dictates}");

                assert_eq!(fixture.run(fixture.sound(1)).map(|_| ()), first, "{case}");
                eventually(&format!("{case}: a lost engine is still announced"), || {
                    fixture.counts.resets.load(Ordering::SeqCst) >= lost_at
                        && fixture.state.engine_actor.loaded_engine_info().is_none()
                        && matches!(fixture.machine(), AppStateMachine::Downloaded { .. })
                });

                if dictates {
                    fixture.load_model();
                    fixture.dictate().expect(&case);
                } else {
                    fixture.run(fixture.sound(1)).expect(&case);
                }
            }
        }
    }

    /// The engine is dropped while the machine still stops the dictation, and
    /// cannot take the news.
    #[test]
    fn a_dictation_that_ends_without_an_engine_is_not_announced_as_ready() {
        let fixture = Fixture::new(Script::Says("bonjour"));
        *fixture.state.machine.lock().unwrap() = AppStateMachine::RecordingDictation {
            profile: default_transcription_profile(),
            session_id: 1,
        };
        crate::async_runtime::block_on(crate::commands::stop_transcription(Arc::clone(
            &fixture.state,
        )))
        .unwrap();
        assert!(
            matches!(fixture.machine(), AppStateMachine::Downloaded { .. }),
            "{:?}",
            fixture.machine()
        );
    }

    /// Home goes by this event.
    #[test]
    fn a_file_is_announced_once_no_recording_can_start() {
        let fixture = Fixture::new(Script::Says("bonjour"));
        let state = Arc::clone(&fixture.state);
        let (starts, start) = crossbeam_channel::unbounded();
        spawn_transcription(
            &fixture.state,
            fixture.sound(1),
            found,
            hears_sound,
            move |event| {
                if event == FileTranscriptionEvent::Preparing {
                    let _ = starts.send(crate::session::start::begin_capture(&state, 1));
                    state.capture_start.abandon(1);
                }
            },
        )
        .unwrap();
        assert_eq!(
            start.recv_timeout(PATIENCE).unwrap(),
            Err(FILE_TRANSCRIPTION_RUNNING.into())
        );
    }

    #[test]
    fn a_file_cancelled_before_its_job_is_sent_loads_no_model() {
        for while_it_opens in [false, true] {
            let fixture = Fixture::new(Script::Says("bonjour"));
            let before = format!("{:?}", fixture.machine());
            let state = Arc::clone(&fixture.state);
            let just_before = Arc::clone(&fixture.state);
            let (events, received) = crossbeam_channel::unbounded();
            spawn_transcription(
                &fixture.state,
                fixture.sound(1),
                move |profile| {
                    if !while_it_opens {
                        cancel_file_transcription(&just_before);
                    }
                    found(profile)
                },
                hears_sound,
                move |event| {
                    if while_it_opens && event == FileTranscriptionEvent::Preparing {
                        cancel_file_transcription(&state);
                    }
                    let _ = events.send(event);
                },
            )
            .unwrap();
            assert_eq!(ending(&received), Err(FileTranscriptionFailure::Cancelled));
            assert_eq!(format!("{:?}", fixture.machine()), before);
            // Whatever was sent to the engine is over once this answers.
            let _ = fixture.state.engine_actor.debug_transcribe(vec![]);
            assert_eq!(
                fixture.counts.loads.load(Ordering::SeqCst),
                0,
                "cancelled while it opens: {while_it_opens}"
            );
            assert_eq!(format!("{:?}", fixture.machine()), before);
        }
    }

    /// The engine still gets ready again after the file before.
    #[test]
    fn a_file_cancelled_while_the_engine_is_busy_never_announces_a_load() {
        let (gate, resets, opener) = Gate::new();
        let fixture = Fixture::new(Script::GetsReadyAgainAt(gate));
        fixture.run(fixture.sound(1)).unwrap();
        resets.recv_timeout(PATIENCE).unwrap();
        let events = fixture.start(fixture.sound(1));
        eventually("the second file never took the app", || {
            fixture.machine().is_transcribing_file()
        });
        // Its job waits behind the reset.
        std::thread::sleep(Duration::from_millis(100));
        cancel_file_transcription(&fixture.state);
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !matches!(fixture.machine(), AppStateMachine::Loading { .. }),
            "a loaded model is announced as loading"
        );
        drop(opener);
        assert_eq!(ending(&events), Err(FileTranscriptionFailure::Cancelled));
        assert!(matches!(fixture.machine(), AppStateMachine::Ready { .. }));
        assert_eq!(fixture.files().len(), 1);
        assert_eq!(fixture.counts.loads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_text_being_saved_is_no_longer_cancelled_nor_a_cancelled_one_saved() {
        let slot = FileTranscriptionSlot::default();
        assert!(!slot.cancel(), "nothing runs");
        let cancelled = slot.occupy().unwrap();
        assert!(slot.starts_saving());
        assert!(!slot.cancel());
        assert!(slot.occupy().is_none(), "another file starts too early");
        slot.free();
        drop(cancelled);

        let cancelled = slot.occupy().unwrap();
        assert!(slot.cancel());
        assert_eq!(
            cancelled.try_recv(),
            Err(crossbeam_channel::TryRecvError::Disconnected)
        );
        assert!(!slot.starts_saving());
    }

    #[test]
    fn cancelling_while_the_text_waits_to_be_saved_keeps_nothing() {
        let fixture = Fixture::new(Script::Says("bonjour"));
        let busy = rusqlite::Connection::open(fixture.dir.path().join("test.db")).unwrap();
        busy.execute_batch("BEGIN IMMEDIATE").unwrap();
        let events = fixture.start(fixture.sound(1));
        while events.recv_timeout(PATIENCE).unwrap() != FileTranscriptionEvent::Progress(1.0) {}
        // Long enough to be waiting for the database.
        std::thread::sleep(Duration::from_millis(300));
        assert!(fixture.machine().is_transcribing_file());

        cancel_file_transcription(&fixture.state);
        busy.execute_batch("ROLLBACK").unwrap();

        assert_eq!(ending(&events), Err(FileTranscriptionFailure::Cancelled));
        assert_eq!(fixture.files(), []);
        fixture.assert_free("cancelled before the commit");
    }

    #[test]
    fn a_file_that_breaks_halfway_leaves_no_entry_and_gives_the_app_back() {
        let fixture = Fixture::new(Script::Says("bonjour"));
        let whole = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/fixtures/audio/sou-435/tone-mono.m4a"
        );
        let mut sound = std::fs::read(whole).unwrap();
        let atom = |name: &[u8]| sound.windows(4).position(|four| four == name).unwrap();
        let (data, index) = (atom(b"mdat"), atom(b"moov") - 4);
        sound[(data + index) / 2..index].fill(0xff);
        let path = fixture.dir.path().join("broken.m4a");
        std::fs::write(&path, sound).unwrap();

        assert!(AudioFile::open(&path).is_ok());
        assert_eq!(fixture.run(path), Err(FileTranscriptionFailure::Unreadable));
        assert_eq!(fixture.files(), []);
        fixture.assert_free("broken halfway");
    }

    #[test]
    fn a_text_that_cannot_be_saved_is_reported_and_gives_the_app_back() {
        let fixture = Fixture::new(Script::Says("bonjour"));
        rusqlite::Connection::open(fixture.dir.path().join("test.db"))
            .unwrap()
            .execute_batch(&format!("DROP TABLE {FILE_TRANSCRIPTS}"))
            .unwrap();
        assert_eq!(
            fixture.run(fixture.sound(1)),
            Err(FileTranscriptionFailure::NotSaved)
        );
        fixture.assert_free("not saved");
    }

    /// The cancel is seen here after the engine has gone past its last look at
    /// it, and the reset before the file, or the one after it, fails.
    #[test]
    fn a_model_lost_after_a_cancelled_load_is_not_announced_as_ready() {
        for lost_at in [1, 2] {
            let fixture = Fixture::new(Script::LosesItsModelAt(lost_at));
            let (pipeline_config, dictionary_entries) = filters(&fixture.state).unwrap();
            let profile = default_transcription_profile();
            let (_running, cancelled) = crossbeam_channel::bounded(0);
            let events = fixture.state.engine_actor.transcribe_file(FileJob {
                audio: AudioFile::open(&fixture.sound(1)).unwrap(),
                profile: profile.clone(),
                location: found(&profile).unwrap(),
                pipeline_config,
                detector: hears_sound,
                dictionary_entries,
                cancelled,
            });
            *fixture.state.machine.lock().unwrap() = AppStateMachine::Loading { profile };

            finish_model_load(&fixture.state, &events);

            assert!(fixture.state.engine_actor.loaded_engine_info().is_none());
            assert!(
                matches!(fixture.machine(), AppStateMachine::Downloaded { .. }),
                "reset {lost_at}: {:?}",
                fixture.machine()
            );
        }
    }

    #[test]
    fn the_model_of_a_file_is_ready_once_it_is_loaded() {
        let (gate, loads, opener) = Gate::new();
        let fixture = Fixture::new(Script::LoadsAt(gate));
        let phase = || {
            let selection = TranscriptionProfileSelection::default();
            crate::commands::get_model_status(Arc::clone(&fixture.state), selection)
                .unwrap()
                .phase
        };
        let events = fixture.start(fixture.sound(1));
        loads.recv_timeout(PATIENCE).unwrap();
        assert!(fixture.machine().is_transcribing_file());
        assert_eq!(phase(), TranscriptionRuntimePhase::Loading);
        drop(opener);
        while events.recv_timeout(PATIENCE).unwrap() != FileTranscriptionEvent::Running {}
        assert_eq!(phase(), TranscriptionRuntimePhase::Ready);
        ending(&events).unwrap();
    }

    #[test]
    fn cancelling_stops_at_the_next_piece_of_audio_and_keeps_nothing() {
        let (gate, hears, opener) = Gate::new();
        let fixture = Fixture::new(Script::HearsAt(gate));
        let events = fixture.start(fixture.sound(60));
        hears.recv_timeout(PATIENCE).unwrap();
        // A cancel seen before that ends a load instead.
        while events.recv_timeout(PATIENCE).unwrap() != FileTranscriptionEvent::Running {}
        assert!(fixture.machine().is_transcribing_file());

        cancel_file_transcription(&fixture.state);
        drop(opener);

        assert_eq!(ending(&events), Err(FileTranscriptionFailure::Cancelled));
        assert_eq!(fixture.counts.frames.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.files(), []);
        fixture.assert_free("cancelled");
    }

    #[test]
    fn cancelling_once_all_the_audio_is_heard_still_keeps_nothing() {
        let fixture = Fixture::new(Script::Says("bonjour"));
        let (events, received) = crossbeam_channel::unbounded();
        let state = Arc::clone(&fixture.state);
        let cancel_at_the_end = move |event| {
            if event == FileTranscriptionEvent::Progress(1.0) {
                cancel_file_transcription(&state);
            }
            let _ = events.send(event);
        };
        spawn_transcription(
            &fixture.state,
            fixture.sound(1),
            found,
            hears_sound,
            cancel_at_the_end,
        )
        .unwrap();
        assert_eq!(ending(&received), Err(FileTranscriptionFailure::Cancelled));
        assert_eq!(fixture.files(), []);
        fixture.assert_free("cancelled at the end");
    }

    #[test]
    fn cancelling_a_model_load_answers_before_the_load_ends() {
        let (gate, loads, opener) = Gate::new();
        let fixture = Fixture::new(Script::LoadsAt(gate));
        let events = fixture.start(fixture.sound(1));
        loads.recv_timeout(PATIENCE).unwrap();

        cancel_file_transcription(&fixture.state);

        assert_eq!(ending(&events), Err(FileTranscriptionFailure::Cancelled));
        assert!(matches!(fixture.machine(), AppStateMachine::Loading { .. }));
        drop(opener);
        eventually("the loaded model was never announced", || {
            matches!(fixture.machine(), AppStateMachine::Ready { .. })
        });
        assert_eq!(fixture.counts.frames.load(Ordering::SeqCst), 0);
        fixture.assert_free("cancelled while loading");
    }

    #[test]
    fn nothing_else_uses_the_engine_while_a_file_is_transcribed() {
        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (gate, hears, opener) = Gate::new();
        let fixture = Fixture::new(Script::HearsAt(gate));
        let events = fixture.start(fixture.sound(1));
        hears.recv_timeout(PATIENCE).unwrap();

        let state = || Arc::clone(&fixture.state);
        let selection = TranscriptionProfileSelection::default;
        let channel = || ProgressChannel::new(|_| {});
        let refusals = crate::async_runtime::block_on(async {
            [
                crate::commands::start_transcription(state(), channel(), false).await,
                crate::commands::start_transcription_loading_model(
                    state(),
                    selection(),
                    channel(),
                    false,
                )
                .await,
                crate::commands::start_meeting_recording(state(), "Point".into(), None, channel())
                    .await,
                crate::commands::resume_meeting_recording(state(), "m1".into(), channel()).await,
            ]
        });
        for (start, refusal) in refusals.into_iter().enumerate() {
            assert_eq!(
                refusal,
                Err(FILE_TRANSCRIPTION_RUNNING.into()),
                "start {start}"
            );
        }
        assert!(fixture.capture.try_recv().is_err(), "the microphone opened");
        assert!(!fixture.state.capture_start.start_in_flight());
        assert_eq!(fixture.state.db.list_meetings().unwrap().len(), 1);
        assert!(crate::commands::can_delete_model(&fixture.state, &selection()).is_err());
        assert_eq!(
            fixture.try_start(fixture.sound(1)).err(),
            Some(FileTranscriptionFailure::Busy)
        );
        assert!(fixture.machine().is_transcribing_file());

        drop(opener);
        ending(&events).unwrap();
        fixture.dictate().expect("a dictation starts again");
    }

    #[test]
    fn a_file_goes_on_through_a_sleep() {
        let (gate, hears, opener) = Gate::new();
        let fixture = Fixture::new(Script::HearsAt(gate));
        let events = fixture.start(fixture.sound(1));
        hears.recv_timeout(PATIENCE).unwrap();
        crate::commands::handle_system_will_sleep(&fixture.state);
        assert!(fixture.machine().is_transcribing_file());
        drop(opener);
        ending(&events).unwrap();
        assert_eq!(fixture.files().len(), 1);
        assert!(fixture.capture.is_empty());
    }

    #[test]
    fn what_the_engine_fails_on_in_a_file_is_not_missing_from_the_next_dictation() {
        let _guard = crate::audio::capture::status_test_support::LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let fixture = Fixture::new(Script::Fails);
        assert_eq!(
            fixture.run(fixture.sound(1)),
            Err(FileTranscriptionFailure::Failed)
        );
        fixture.load_model();
        fixture.dictate().unwrap();
        fixture
            .audio
            .send(AudioMessage::EndOfStream { session_id: 1 })
            .unwrap();
        assert_eq!(
            crate::async_runtime::block_on(crate::commands::stop_transcription(Arc::clone(
                &fixture.state
            ))),
            Ok(crate::commands::DictationDrain::Complete)
        );
    }

    /// The start looked at the machine before the file took it.
    #[test]
    fn a_recording_that_passed_its_first_check_is_still_refused() {
        let fixture = Fixture::new(Script::Says("bonjour"));
        fixture.load_model();
        let hold = ExclusiveState::claim(&fixture.state, &default_transcription_profile()).unwrap();
        assert_eq!(
            crate::session::start::begin_capture(&fixture.state, 1),
            Err(FILE_TRANSCRIPTION_RUNNING.into())
        );
        assert!(!fixture.state.capture_start.start_in_flight());
        drop(hold);
        assert_eq!(
            crate::session::start::begin_capture(&fixture.state, 1),
            Ok(())
        );
    }

    #[test]
    fn a_file_is_refused_while_the_app_records_or_changes_its_model() {
        let profile = default_transcription_profile;
        let fixture = Fixture::new(Script::Says("bonjour"));
        fixture.load_model();
        for machine in [
            AppStateMachine::RecordingDictation {
                profile: profile(),
                session_id: 1,
            },
            AppStateMachine::RecordingMeeting {
                profile: profile(),
                session_id: 1,
                meeting_id: "m1".into(),
            },
            AppStateMachine::Stopping {
                profile: profile(),
                was_recording: RecordingKind::Dictation,
            },
            AppStateMachine::Downloading { profile: profile() },
            AppStateMachine::Loading { profile: profile() },
            AppStateMachine::Unloading {
                profile: profile(),
                next_profile: None,
            },
        ] {
            *fixture.state.machine.lock().unwrap() = machine.clone();
            assert_eq!(
                fixture.run(fixture.sound(1)),
                Err(FileTranscriptionFailure::Busy)
            );
            assert_eq!(format!("{:?}", fixture.machine()), format!("{machine:?}"));
        }

        *fixture.state.machine.lock().unwrap() = AppStateMachine::Ready { profile: profile() };
        fixture.state.capture_start.begin(1);
        assert_eq!(
            fixture.run(fixture.sound(1)),
            Err(FileTranscriptionFailure::Busy),
            "a recording is starting"
        );
        fixture.state.capture_start.abandon(1);
        assert_eq!(fixture.counts.frames.load(Ordering::SeqCst), 0);
        assert!(fixture.run(fixture.sound(1)).is_ok());
    }

    #[test]
    fn quitting_does_not_wait_for_the_rest_of_the_file() {
        let fixture = Fixture::new(Script::TakesItsTime);
        // A minute of audio takes this engine 12 seconds.
        let events = fixture.start(fixture.sound(60));
        eventually("the file never began", || {
            fixture.counts.frames.load(Ordering::SeqCst) > 0
        });
        let quit = Instant::now();
        fixture.state.engine_actor.shutdown().unwrap();
        assert!(
            quit.elapsed() < Duration::from_secs(4),
            "{:?}",
            quit.elapsed()
        );
        assert_eq!(ending(&events), Err(FileTranscriptionFailure::Cancelled));
        assert_eq!(fixture.files(), []);
    }

    #[test]
    fn the_dictionary_of_the_dictations_applies() {
        let fixture = Fixture::new(Script::Says("le moteur vee six tourne"));
        crate::commands::add_dictionary_entry(
            Arc::clone(&fixture.state),
            "V6".into(),
            Some("vee six".into()),
            None,
        )
        .unwrap();
        fixture.run(fixture.sound(1)).unwrap();
        assert_eq!(fixture.files()[0].text, "le moteur V6 tourne");
    }

    #[test]
    fn a_deleted_transcript_leaves_the_history_and_not_the_disk() {
        let fixture = Fixture::new(Script::Says("bonjour"));
        let path = fixture.sound(1);
        let id = fixture.run(path.clone()).unwrap();
        delete_file_transcript(Arc::clone(&fixture.state), id).unwrap();
        assert_eq!(fixture.files(), []);
        assert!(path.exists());
    }
}
