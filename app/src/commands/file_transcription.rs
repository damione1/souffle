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
            Slot::Running(_) | Slot::Cancelled => None,
        }
    }

    fn free(&self) {
        *self.slot() = Slot::Free;
    }

    fn is_cancelled(&self) -> bool {
        matches!(*self.slot(), Slot::Cancelled)
    }

    fn cancel(&self) {
        let mut slot = self.slot();
        *slot = match std::mem::take(&mut *slot) {
            Slot::Running(sender) => {
                drop(sender);
                Slot::Cancelled
            }
            nothing @ (Slot::Free | Slot::Cancelled) => nothing,
        };
    }
}

/// The transcription stops at the next piece of audio; its `Ended` event
/// follows. Nothing to cancel is not an error.
pub fn cancel_file_transcription(state: &AppState) {
    state.file_transcription.cancel();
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
    spawn_transcription(state, path, selected_model, on_event)
}

fn selected_model(
    state: &AppState,
) -> Result<(TranscriptionProfile, ModelLocation), FileTranscriptionFailure> {
    let settings = AppSettings::load_read_only(&state.db).map_err(|error| {
        warn!("File transcription: settings load failed: {error}");
        FileTranscriptionFailure::Failed
    })?;
    let profile = crate::engine::resolve_transcription_profile(
        Some(&settings.transcription_engine_id),
        Some(&settings.transcription_model_id),
        Some(&settings.transcription_backend_id),
    )
    .map_err(|_| FileTranscriptionFailure::ModelMissing)?;
    if !crate::models::model_exists(&profile) {
        return Err(FileTranscriptionFailure::ModelMissing);
    }
    let location = crate::models::model_location(&profile)
        .map_err(|_| FileTranscriptionFailure::ModelMissing)?;
    Ok((profile, location))
}

type ModelChoice =
    fn(&AppState) -> Result<(TranscriptionProfile, ModelLocation), FileTranscriptionFailure>;

fn spawn_transcription(
    state: &Arc<AppState>,
    path: PathBuf,
    model: ModelChoice,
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
                model,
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
struct ExclusiveState<'a>(&'a AppState);

impl<'a> ExclusiveState<'a> {
    fn claim(
        state: &'a AppState,
        profile: &TranscriptionProfile,
    ) -> Result<Self, FileTranscriptionFailure> {
        // Inside the boundary, a recording that is starting is either seen
        // here or sees the file.
        let claimed = state.capture_start.with_start_boundary(|starting| {
            if starting {
                return Err("A recording is starting".to_string());
            }
            state.transition_unsynced(|_| {
                Ok(StateAction::StartFile {
                    profile: profile.clone(),
                })
            })
        });
        match claimed {
            Ok(machine) => {
                let hold = Self(state);
                state.sync_transition(&machine);
                Ok(hold)
            }
            Err(error) => {
                info!("File transcription refused: {error}");
                Err(FileTranscriptionFailure::Busy)
            }
        }
    }

    /// Cancelled while the model loads, which nothing can interrupt: the
    /// machine goes on as after any other load.
    fn leave_loading(self) {
        end_file(self.0, EngineAfterFile::Loading);
    }
}

impl Drop for ExclusiveState<'_> {
    fn drop(&mut self) {
        let engine = if self.0.engine_actor.loaded_engine_info().is_some() {
            EngineAfterFile::Loaded
        } else {
            EngineAfterFile::Unloaded
        };
        end_file(self.0, engine);
    }
}

fn end_file(state: &AppState, engine: EngineAfterFile) {
    let holds = state
        .current_machine_state()
        .is_ok_and(|machine| machine.is_transcribing_file());
    if holds && let Err(error) = state.apply_transition(StateAction::EndFile { engine }) {
        warn!("End of a file transcription refused: {error}");
    }
}

fn transcribe(
    state: &Arc<AppState>,
    path: &Path,
    model: ModelChoice,
    cancelled: &Receiver<Infallible>,
    on_event: &impl Fn(FileTranscriptionEvent),
    unfinished_load: &mut Option<Receiver<FileEvent>>,
) -> Result<String, FileTranscriptionFailure> {
    let audio = AudioFile::open(path)?;
    let duration_seconds = audio.duration_seconds();
    let (profile, location) = model(state)?;
    let (pipeline_config, dictionary_entries) = filters(state).map_err(|error| {
        warn!("File transcription: filters unavailable: {error}");
        FileTranscriptionFailure::Failed
    })?;

    let hold = ExclusiveState::claim(state, &profile)?;
    let events = state.engine_actor.transcribe_file(FileJob {
        audio,
        profile,
        location,
        pipeline_config,
        dictionary_entries,
        cancelled: cancelled.clone(),
    });

    crossbeam_channel::select! {
        recv(events) -> event => match event {
            Ok(FileEvent::ModelLoaded) => {}
            Ok(FileEvent::Ended(Err(failure))) => return Err(settled(failure)),
            Ok(FileEvent::Ended(Ok(_)) | FileEvent::Progress(_)) | Err(_) => {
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
            Ok(FileEvent::ModelLoaded) => {}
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
    if state.file_transcription.is_cancelled() {
        return Err(FileTranscriptionFailure::Cancelled);
    }
    state.db.add_file_transcript(&transcript).map_err(|error| {
        warn!("File transcript not saved: {error}");
        FileTranscriptionFailure::NotSaved
    })?;
    Ok(transcript.id)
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
        FileFailure::NoSpeech => FileTranscriptionFailure::NoSpeech,
        FileFailure::Engine(error) => {
            warn!("File transcription: engine failed: {error}");
            FileTranscriptionFailure::Failed
        }
        FileFailure::Cancelled => FileTranscriptionFailure::Cancelled,
    }
}

fn finish_model_load(state: &AppState, events: &Receiver<FileEvent>) {
    let action = match events.recv() {
        Ok(FileEvent::ModelLoaded) => StateAction::LoadComplete,
        Ok(FileEvent::Ended(Err(FileFailure::ModelLoad(message)))) => StateAction::Fail {
            source: FailureSource::Model,
            message,
        },
        Ok(FileEvent::Ended(_) | FileEvent::Progress(_)) | Err(_) => StateAction::Fail {
            source: FailureSource::Model,
            message: "Engine actor disconnected".into(),
        },
    };
    if let Err(error) = state.apply_transition(action) {
        warn!("Model load after a cancelled file refused: {error}");
    }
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
        TranscriptionSegment, default_transcription_profile,
    };
    use crate::progress::ProgressChannel;
    use crate::state::AudioCommand;
    use crate::state_machine::RecordingKind;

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
    }

    struct ScriptedEngine {
        script: Script,
        frames: Arc<AtomicUsize>,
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
                | Script::TakesItsTime => {}
            }
            Ok(())
        }

        fn unload_model(&mut self) -> Result<(), EngineError> {
            Ok(())
        }

        fn reset_state(&mut self) -> Result<(), EngineError> {
            Ok(())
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
            self.frames.fetch_add(1, Ordering::SeqCst);
            match &self.script {
                Script::Fails => return Err(EngineError::OutOfMemory),
                Script::Panics => panic!("scripted engine crash"),
                Script::HearsAt(gate) => gate.pass(),
                Script::TakesItsTime => std::thread::sleep(Duration::from_millis(20)),
                Script::Says(_) | Script::CannotLoad | Script::LoadsAt(_) => {}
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
                | Script::TakesItsTime => "bonjour",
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
        frames: Arc<AtomicUsize>,
        capture: Receiver<AudioCommand>,
        _audio: Sender<AudioMessage>,
        dir: tempfile::TempDir,
    }

    impl Fixture {
        /// The selected model is on disk and not loaded.
        fn new(script: Script) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db = crate::db::Database::open(&dir.path().join("test.db")).unwrap();
            AppSettings {
                capture_system_audio: false,
                feedback_sounds_enabled: false,
                ..Default::default()
            }
            .save(&db)
            .unwrap();
            db.save_meeting(&crate::test_helpers::fixtures::sample_meeting("m1"))
                .unwrap();

            let frames = Arc::new(AtomicUsize::new(0));
            let engine_frames = Arc::clone(&frames);
            let (audio, audio_rx) = crossbeam_channel::unbounded();
            let actor = crate::pipeline::EngineActorHandle::spawn(
                audio_rx,
                Arc::new(AtomicU64::new(0)),
                Arc::new(Mutex::new(None)),
                Box::new(move |_| {
                    Ok(Box::new(ScriptedEngine {
                        script: script.clone(),
                        frames: Arc::clone(&engine_frames),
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
            *state.machine.lock().unwrap() = AppStateMachine::Downloaded {
                profile: default_transcription_profile(),
            };
            Self {
                state: Arc::new(state),
                frames,
                capture,
                _audio: audio,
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
            spawn_transcription(&self.state, path, on_disk, move |event| {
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

    fn on_disk(
        _: &AppState,
    ) -> Result<(TranscriptionProfile, ModelLocation), FileTranscriptionFailure> {
        Ok((
            default_transcription_profile(),
            ModelLocation::Files(PathBuf::from("/tmp")),
        ))
    }

    fn ending(events: &Receiver<FileTranscriptionEvent>) -> Ending {
        loop {
            match events.recv_timeout(PATIENCE).expect("the file never ended") {
                FileTranscriptionEvent::Ended(ending) => return ending,
                FileTranscriptionEvent::Running | FileTranscriptionEvent::Progress(_) => {}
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
                event @ (FileTranscriptionEvent::Running | FileTranscriptionEvent::Progress(_)) => {
                    seen.push(event);
                }
            }
        };

        assert_eq!(seen.first(), Some(&FileTranscriptionEvent::Running));
        assert_eq!(seen.last(), Some(&FileTranscriptionEvent::Progress(1.0)));
        assert!(seen.len() > 2, "progress in one step: {seen:?}");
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
    fn a_file_without_readable_sound_never_takes_the_app() {
        let fixture = Fixture::new(Script::Says("bonjour"));
        let damaged = fixture.dir.path().join("damaged.mp3");
        std::fs::write(&damaged, "not a sound").unwrap();
        let before = format!("{:?}", fixture.machine());
        for (path, failure) in [
            (damaged, FileTranscriptionFailure::Unreadable),
            (fixture.sound(0), FileTranscriptionFailure::Empty),
        ] {
            assert_eq!(fixture.run(path), Err(failure));
            assert_eq!(format!("{:?}", fixture.machine()), before);
            assert_eq!(fixture.files(), []);
        }
        assert!(fixture.state.engine_actor.loaded_engine_info().is_none());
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

    #[test]
    fn cancelling_stops_at_the_next_piece_of_audio_and_keeps_nothing() {
        let (gate, hears, opener) = Gate::new();
        let fixture = Fixture::new(Script::HearsAt(gate));
        let events = fixture.start(fixture.sound(60));
        hears.recv_timeout(PATIENCE).unwrap();
        assert!(fixture.machine().is_transcribing_file());

        cancel_file_transcription(&fixture.state);
        drop(opener);

        assert_eq!(ending(&events), Err(FileTranscriptionFailure::Cancelled));
        assert_eq!(fixture.frames.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.files(), []);
        fixture.assert_free("cancelled");
    }

    #[test]
    fn cancelling_once_all_the_audio_is_heard_still_keeps_nothing() {
        let fixture = Fixture::new(Script::Says("bonjour"));
        let (events, received) = crossbeam_channel::unbounded();
        let state = Arc::clone(&fixture.state);
        spawn_transcription(&fixture.state, fixture.sound(1), on_disk, move |event| {
            if event == FileTranscriptionEvent::Progress(1.0) {
                cancel_file_transcription(&state);
            }
            let _ = events.send(event);
        })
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
        assert_eq!(fixture.frames.load(Ordering::SeqCst), 0);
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
        assert_eq!(fixture.frames.load(Ordering::SeqCst), 0);
        assert!(fixture.run(fixture.sound(1)).is_ok());
    }

    #[test]
    fn quitting_does_not_wait_for_the_rest_of_the_file() {
        let fixture = Fixture::new(Script::TakesItsTime);
        // A minute of audio takes this engine 12 seconds.
        let events = fixture.start(fixture.sound(60));
        eventually("the file never began", || {
            fixture.frames.load(Ordering::SeqCst) > 0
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
