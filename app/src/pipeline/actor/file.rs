//! Transcribes one audio file on the engine thread. The state machine keeps
//! recordings out meanwhile, so the job runs to its end without yielding.

use std::convert::Infallible;

use crossbeam_channel::TryRecvError;

use super::*;
use crate::audio::{AudioFile, AudioFileError};
use crate::constants::{SAMPLE_RATE_F64, SILENCE_SUFFIX_SAMPLES};
use crate::engine::{ModelLocation, collapse_whitespace};
use crate::filter::SpeechDetectorLoader;

pub struct FileJob {
    pub audio: AudioFile,
    pub profile: TranscriptionProfile,
    pub location: ModelLocation,
    pub pipeline_config: PipelineConfig,
    pub detector: SpeechDetectorLoader,
    pub dictionary_entries: Vec<DictionaryEntry>,
    /// Closed when the user cancels.
    pub cancelled: Receiver<Infallible>,
}

#[derive(Debug)]
pub enum FileEvent {
    /// The engine takes the job and starts loading its model. Not sent for a
    /// job cancelled before.
    Started,
    /// The model is in memory. Sent once, before any progress.
    ModelLoaded,
    /// Share of the file already transcribed, from 0 to 1.
    Progress(f32),
    /// The last event.
    Ended(Result<String, FileFailure>),
}

#[derive(Debug, PartialEq, Eq)]
pub enum FileFailure {
    ModelLoad(String),
    Audio(AudioFileError),
    /// Nothing can tell whether anyone speaks.
    NoDetector(String),
    NoSpeech,
    Engine(String),
    Cancelled,
}

pub(super) fn is_cancelled(cancelled: &Receiver<Infallible>) -> bool {
    matches!(cancelled.try_recv(), Err(TryRecvError::Disconnected))
}

impl EngineActor {
    pub(super) fn handle_file(&mut self, job: FileJob, events: &Sender<FileEvent>) {
        self.idle_since = None;
        let outcome = self.transcribe_file(job, events);
        let _ = events.send(FileEvent::Ended(outcome));
        if self.engine.is_some() && self.cmd_rx.is_empty() {
            with_autorelease_pool(|| self.prewarm_single_stream());
        }
        if self.engine.is_some() {
            self.idle_since = Some(Instant::now());
        }
    }

    fn transcribe_file(
        &mut self,
        job: FileJob,
        events: &Sender<FileEvent>,
    ) -> Result<String, FileFailure> {
        let stopping = Arc::clone(&self.stopping);
        let given_up = || is_cancelled(&job.cancelled) || stopping.load(Ordering::Acquire);
        if given_up() {
            return Err(FileFailure::Cancelled);
        }
        let _ = events.send(FileEvent::Started);
        with_autorelease_pool(|| self.load_for_file(&job.profile, &job.location))
            .map_err(FileFailure::ModelLoad)?;
        let _ = events.send(FileEvent::ModelLoaded);
        if given_up() {
            return Err(FileFailure::Cancelled);
        }

        let text_filters =
            build_text_filters(&job.pipeline_config, job.dictionary_entries, &[], &[]);

        self.state_fresh_for = None;
        let engine = self
            .engine
            .as_mut()
            .ok_or_else(|| FileFailure::Engine("No model loaded".into()))?
            .as_mut();
        engine.set_diarization(false);
        engine.set_dictation_decoding(false);
        engine.set_preview_enabled(false);
        engine.set_input_capture(false);
        if let Err(error) = with_autorelease_pool(|| catch_engine(|| engine.reset_state())) {
            with_autorelease_pool(|| self.drop_engine());
            return Err(FileFailure::Engine(error));
        }

        // Apple Speech may settle on another rate at each reset.
        let requirements = engine.audio_requirements();
        let rate = requirements.sample_rate_hz;
        let frame_len = requirements.chunk_size_samples.max(1) as usize;

        // Only tells whether anyone speaks: every frame reaches the engine.
        let mut voice = (job.detector)(job.pipeline_config.vad_model_path.as_deref(), rate)
            .map_err(FileFailure::NoDetector)?;

        let mut audio = job.audio.decoded_at(rate);
        let mut pending: Vec<f32> = Vec::new();
        let mut heard_speech = false;
        let mut parts: Vec<String> = Vec::new();
        let mut keep = |engine: &dyn TranscriptionEngine, segments: Vec<TranscriptionSegment>| {
            for segment in segments.into_iter().filter(|segment| segment.is_final) {
                let text = engine.normalize_text(&segment.text);
                let text = text_filters.apply_in(&text, segment.language.as_deref());
                if !text.trim().is_empty() {
                    parts.push(text);
                }
            }
        };

        loop {
            if given_up() {
                return Err(FileFailure::Cancelled);
            }
            let block = audio.next_block().map_err(FileFailure::Audio)?;
            let at_end = block.is_none();
            match block {
                Some(block) => pending.extend(block),
                None => {
                    let silence = SILENCE_SUFFIX_SAMPLES as f64 / SAMPLE_RATE_F64;
                    let length = pending.len() + (silence * f64::from(rate)).round() as usize;
                    pending.resize(length.next_multiple_of(frame_len), 0.0);
                }
            }
            let mut frames = pending.chunks_exact(frame_len);
            for frame in frames.by_ref() {
                if given_up() {
                    return Err(FileFailure::Cancelled);
                }
                heard_speech = heard_speech || voice.process(frame);
                if let Some(error) = voice.failure() {
                    return Err(FileFailure::NoDetector(error.into()));
                }
                let segments =
                    with_autorelease_pool(|| catch_engine(|| engine.transcribe(frame, None)))
                        .map_err(FileFailure::Engine)?;
                keep(engine, segments);
            }
            let rest = frames.remainder().len();
            pending.drain(..pending.len() - rest);
            let _ = events.send(FileEvent::Progress(audio.progress()));
            if at_end {
                break;
            }
        }
        if given_up() {
            return Err(FileFailure::Cancelled);
        }
        let segments = with_autorelease_pool(|| catch_engine(|| engine.flush()))
            .map_err(FileFailure::Engine)?;
        keep(engine, segments);

        let text = collapse_whitespace(&parts.join(" "));
        if heard_speech && !text.is_empty() {
            Ok(text)
        } else {
            Err(FileFailure::NoSpeech)
        }
    }

    fn load_for_file(
        &mut self,
        profile: &TranscriptionProfile,
        location: &ModelLocation,
    ) -> Result<(), String> {
        let loaded = self.engine.is_some()
            && self.remembered_info.lock().is_ok_and(|remembered| {
                remembered
                    .as_ref()
                    .is_some_and(|(loaded, _)| loaded == profile)
            });
        if loaded {
            Ok(())
        } else {
            self.handle_load(profile, location).map(|_| ())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicU64;
    use std::time::Duration;

    use super::super::tests::session_config;
    use super::*;
    use crate::constants::SAMPLE_RATE;
    use crate::engine::mock::{BrokenReset, MockEngine};
    use crate::engine::{EngineError, default_transcription_profile};
    use crate::filter::{AudioFilter, AudioFilterChain, AudioFilterKind, load_speech_detector};
    use crate::i18n::UiLocale;
    use crate::test_helpers::speech::hears_sound;

    fn actor(engine: MockEngine) -> (EngineActorHandle, Sender<AudioMessage>) {
        actor_loading(vec![Box::new(engine)])
    }

    /// Every load takes the next engine.
    fn actor_loading(
        engines: Vec<Box<dyn TranscriptionEngine + Send>>,
    ) -> (EngineActorHandle, Sender<AudioMessage>) {
        let (audio, audio_rx) = crossbeam_channel::unbounded();
        let engines = Mutex::new(engines.into_iter());
        let actor = EngineActorHandle::spawn(
            audio_rx,
            Arc::new(AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(move |_| {
                engines
                    .lock()
                    .unwrap()
                    .next()
                    .map(|engine| engine as Box<dyn TranscriptionEngine>)
                    .ok_or_else(|| "loaded once too often".to_string())
            }),
        )
        .unwrap();
        (actor, audio)
    }

    fn config() -> PipelineConfig {
        PipelineConfig {
            vad_model_path: None,
            filler_removal_enabled: false,
            dictionary_correction_enabled: false,
            ui_locale: UiLocale::En,
        }
    }

    /// Runs `samples`, a mono recording at the engine's own rate, as a file.
    fn run(actor: &EngineActorHandle, dir: &Path, samples: &[i16]) -> Vec<FileEvent> {
        run_with(actor, dir, samples, hears_sound)
    }

    fn run_with(
        actor: &EngineActorHandle,
        dir: &Path,
        samples: &[i16],
        detector: SpeechDetectorLoader,
    ) -> Vec<FileEvent> {
        let path = dir.join("take.wav");
        write(&path, samples);
        let (_running, cancelled) = crossbeam_channel::bounded(0);
        send(actor, &path, detector, cancelled)
    }

    fn write(path: &Path, samples: &[i16]) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).unwrap();
        for sample in samples {
            writer.write_sample(*sample).unwrap();
        }
        writer.finalize().unwrap();
    }

    fn send(
        actor: &EngineActorHandle,
        path: &Path,
        detector: SpeechDetectorLoader,
        cancelled: Receiver<Infallible>,
    ) -> Vec<FileEvent> {
        let events = actor.transcribe_file(FileJob {
            audio: AudioFile::open(path).unwrap(),
            profile: default_transcription_profile(),
            location: ModelLocation::Files(PathBuf::from("/tmp")),
            pipeline_config: config(),
            detector,
            dictionary_entries: vec![],
            cancelled,
        });
        let mut all = Vec::new();
        while let Ok(event) = events.recv_timeout(Duration::from_secs(20)) {
            all.push(event);
        }
        all
    }

    fn outcome(mut events: Vec<FileEvent>) -> Result<String, FileFailure> {
        match events.pop() {
            Some(FileEvent::Ended(outcome)) => outcome,
            last @ (None
            | Some(FileEvent::Started | FileEvent::ModelLoaded | FileEvent::Progress(_))) => {
                panic!("no end: {last:?}")
            }
        }
    }

    fn segment(text: &str, is_final: bool) -> TranscriptionSegment {
        TranscriptionSegment {
            text: text.into(),
            start_time: 0.0,
            end_time: 1.0,
            is_final,
            language: None,
            confidence: None,
            speaker: None,
        }
    }

    #[test]
    fn the_engine_hears_the_whole_file_in_order_then_silence_to_finish_the_last_word() {
        let engine = MockEngine::new();
        let fed = engine.fed_audio_handle();
        let decoding = engine.dictation_decoding_handle();
        let (actor, _audio) = actor(engine);
        let dir = tempfile::tempdir().unwrap();
        // Not a whole number of engine frames.
        let samples: Vec<i16> = (0..SAMPLE_RATE as i16 + 777).map(|n| n % 9_000).collect();

        let events = run(&actor, dir.path(), &samples);

        let fed = fed.lock().unwrap();
        for (index, sample) in samples.iter().enumerate() {
            assert!(
                (fed[index] - f32::from(*sample) / 32_768.0).abs() < 1e-4,
                "sample {index}"
            );
        }
        assert!(fed.len() >= samples.len() + SILENCE_SUFFIX_SAMPLES);
        assert!(fed[samples.len()..].iter().all(|sample| *sample == 0.0));
        assert_eq!(*decoding.lock().unwrap(), [false]);
        assert!(matches!(
            events[..2],
            [FileEvent::Started, FileEvent::ModelLoaded]
        ));
        let progress: Vec<f32> = events
            .iter()
            .filter_map(|event| match event {
                FileEvent::Progress(progress) => Some(*progress),
                FileEvent::Started | FileEvent::ModelLoaded | FileEvent::Ended(_) => None,
            })
            .collect();
        assert!(progress.is_sorted(), "{progress:?}");
        assert_eq!(progress.last(), Some(&1.0));
    }

    #[test]
    fn only_finished_text_is_kept_and_joined_as_one() {
        let engine = MockEngine::new()
            .with_transcribe_response(Ok(vec![segment("bon", false)]), 1)
            .with_transcribe_response(
                Ok(vec![segment(" bonjour ", true), segment("tou", false)]),
                1,
            )
            .with_flush_response(Ok(vec![segment("tout le  monde", true)]));
        let (actor, _audio) = actor(engine);
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            outcome(run(&actor, dir.path(), &[1_000; 9_600])),
            Ok("bonjour tout le monde".into())
        );
    }

    /// Engines make up a sentence on silence. The voice detector decides.
    #[test]
    fn a_silent_file_has_no_text_whatever_the_engine_says() {
        for (sample, expected) in [
            (0, Err(FileFailure::NoSpeech)),
            (1_000, Ok("Thank you.".to_string())),
        ] {
            let engine =
                MockEngine::new().with_flush_response(Ok(vec![segment("Thank you.", true)]));
            let (actor, _audio) = actor(engine);
            let dir = tempfile::tempdir().unwrap();
            assert_eq!(
                outcome(run(&actor, dir.path(), &[sample; 48_000])),
                expected
            );
        }
    }

    #[test]
    fn without_a_speech_detector_a_file_fails_before_the_engine_hears_it() {
        let dir = tempfile::tempdir().unwrap();
        let damaged = dir.path().join("silero.onnx");
        std::fs::write(&damaged, "not a model").unwrap();
        assert!(load_speech_detector(Some(&damaged), SAMPLE_RATE).is_err());

        let engine = MockEngine::new().with_flush_response(Ok(vec![segment("Thank you.", true)]));
        let fed = engine.fed_audio_handle();
        let (actor, _audio) = actor(engine);
        let ended = outcome(run_with(
            &actor,
            dir.path(),
            &[1_000; 48_000],
            load_speech_detector,
        ));
        assert!(
            matches!(ended, Err(FileFailure::NoDetector(_))),
            "{ended:?}"
        );
        assert!(fed.lock().unwrap().is_empty());
        assert!(actor.loaded_engine_info().is_some());
    }

    /// Lets everything through, as Silero does when it breaks.
    struct BreaksWhileRunning(bool);

    impl AudioFilter for BreaksWhileRunning {
        fn kind(&self) -> AudioFilterKind {
            AudioFilterKind::SileroVad
        }
        fn process(&mut self, _: &[f32]) -> bool {
            self.0 = true;
            true
        }
        fn reset(&mut self) {}
        fn failure(&self) -> Option<&str> {
            self.0.then_some("broken")
        }
    }

    #[test]
    fn a_speech_detector_that_breaks_during_a_file_does_not_let_made_up_text_through() {
        let engine = MockEngine::new().with_flush_response(Ok(vec![segment("Thank you.", true)]));
        let (actor, _audio) = actor(engine);
        let dir = tempfile::tempdir().unwrap();
        let ended = outcome(run_with(&actor, dir.path(), &[0; 48_000], |_, _| {
            Ok(AudioFilterChain::new(vec![Box::new(BreaksWhileRunning(
                false,
            ))]))
        }));
        assert_eq!(ended, Err(FileFailure::NoDetector("broken".into())));
    }

    /// Its reset settles on `rate`, as Apple Speech may, and it cancels its
    /// own job once it has heard `cancels_at` samples.
    struct Fickle {
        inner: MockEngine,
        rate: u32,
        settled: bool,
        heard: usize,
        cancels_at: usize,
        running: Option<Sender<Infallible>>,
    }

    impl TranscriptionEngine for Fickle {
        fn load_model(&mut self, path: &Path) -> Result<(), EngineError> {
            self.inner.load_model(path)
        }
        fn unload_model(&mut self) -> Result<(), EngineError> {
            self.inner.unload_model()
        }
        fn reset_state(&mut self) -> Result<(), EngineError> {
            self.settled = true;
            self.inner.reset_state()
        }
        fn audio_requirements(&self) -> crate::engine::AudioInputRequirements {
            let rate = if self.settled { self.rate } else { SAMPLE_RATE };
            crate::engine::AudioInputRequirements {
                sample_rate_hz: rate,
                channels: 1,
                chunk_size_samples: rate / 10,
            }
        }
        fn transcribe(
            &mut self,
            audio: &[f32],
            language: Option<&str>,
        ) -> Result<Vec<TranscriptionSegment>, EngineError> {
            self.heard += audio.len();
            if self.heard >= self.cancels_at {
                self.running = None;
            }
            self.inner.transcribe(audio, language)
        }
        fn flush(&mut self) -> Result<Vec<TranscriptionSegment>, EngineError> {
            self.inner.flush()
        }
    }

    /// The final flush can take long: it is not started for nothing.
    #[test]
    fn a_file_cancelled_during_its_last_piece_of_audio_does_not_wait_for_the_last_words() {
        let samples = [1_000; 4_800];
        let all_heard =
            (samples.len() + SILENCE_SUFFIX_SAMPLES).next_multiple_of(SAMPLE_RATE as usize / 10);
        let (running, cancelled) = crossbeam_channel::bounded(0);
        let (actor, _audio) = actor_loading(vec![Box::new(Fickle {
            inner: MockEngine::new().with_flush_response(Ok(vec![segment("bonjour", true)])),
            rate: SAMPLE_RATE,
            settled: false,
            heard: 0,
            cancels_at: all_heard,
            running: Some(running),
        })]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("take.wav");
        write(&path, &samples);
        let mut events = send(&actor, &path, hears_sound, cancelled);
        let ended = events.pop();
        assert!(
            matches!(ended, Some(FileEvent::Ended(Err(FileFailure::Cancelled)))),
            "{ended:?}"
        );
        assert!(
            matches!(events.pop(), Some(FileEvent::Progress(1.0))),
            "cancelled too early"
        );
    }

    #[test]
    fn a_file_is_heard_at_the_rate_the_engine_settles_on() {
        let inner = MockEngine::new();
        let fed = inner.fed_audio_handle();
        let (actor, _audio) = actor_loading(vec![Box::new(Fickle {
            inner,
            rate: SAMPLE_RATE / 2,
            settled: false,
            heard: 0,
            cancels_at: usize::MAX,
            running: None,
        })]);
        let dir = tempfile::tempdir().unwrap();
        run(&actor, dir.path(), &vec![1_000; SAMPLE_RATE as usize]);
        let sound = fed.lock().unwrap().iter().filter(|s| **s > 0.01).count();
        let expected = SAMPLE_RATE as usize / 2;
        assert!(sound.abs_diff(expected) < expected / 20, "{sound}");
    }

    #[test]
    fn detailed_logging_may_save_a_session_and_never_a_file() {
        let engine = MockEngine::new();
        let allowed = engine.input_capture_handle();
        let (actor, _audio) = actor(engine);
        let dir = tempfile::tempdir().unwrap();
        run(&actor, dir.path(), &[1_000; 4_800]);
        assert_eq!(*allowed.lock().unwrap(), [false]);

        actor
            .start_session(1, session_config(), Box::new(|_| {}))
            .unwrap();
        assert_eq!(*allowed.lock().unwrap(), [false, true]);
    }

    /// Saves what it hears as Kyutai does under detailed logging, and notes
    /// what the folder holds before the file ends.
    struct SavesItsInput {
        inner: MockEngine,
        allowed: bool,
        heard: usize,
        folder: PathBuf,
        saved_during_the_job: Arc<Mutex<Vec<PathBuf>>>,
    }

    impl TranscriptionEngine for SavesItsInput {
        fn load_model(&mut self, path: &Path) -> Result<(), EngineError> {
            self.inner.load_model(path)
        }
        fn unload_model(&mut self) -> Result<(), EngineError> {
            self.inner.unload_model()
        }
        fn reset_state(&mut self) -> Result<(), EngineError> {
            self.inner.reset_state()
        }
        fn audio_requirements(&self) -> crate::engine::AudioInputRequirements {
            self.inner.audio_requirements()
        }
        fn set_input_capture(&mut self, allowed: bool) {
            self.allowed = allowed;
        }
        fn transcribe(
            &mut self,
            audio: &[f32],
            language: Option<&str>,
        ) -> Result<Vec<TranscriptionSegment>, EngineError> {
            if self.allowed {
                crate::engine::kyutai::save_debug_capture(
                    &self.folder.join("debug_engine_input.wav"),
                    self.heard == 0,
                    audio,
                );
            }
            self.heard += audio.len();
            self.inner.transcribe(audio, language)
        }
        fn flush(&mut self) -> Result<Vec<TranscriptionSegment>, EngineError> {
            let mut saved = self.saved_during_the_job.lock().unwrap();
            for entry in std::fs::read_dir(&self.folder).unwrap() {
                saved.push(entry.unwrap().path());
            }
            self.inner.flush()
        }
    }

    /// SOU-435 AC7: not even until the end of the job.
    #[test]
    fn the_audio_of_a_file_is_never_written_to_the_app_folder() {
        let folder = tempfile::tempdir().unwrap();
        let saved = Arc::new(Mutex::new(Vec::new()));
        let (actor, _audio) = actor_loading(vec![Box::new(SavesItsInput {
            inner: MockEngine::new(),
            allowed: true,
            heard: 0,
            folder: folder.path().to_path_buf(),
            saved_during_the_job: Arc::clone(&saved),
        })]);
        let sounds = tempfile::tempdir().unwrap();
        run(
            &actor,
            sounds.path(),
            &vec![1_000; SAMPLE_RATE as usize * 6],
        );
        assert_eq!(*saved.lock().unwrap(), [] as [PathBuf; 0]);
    }

    /// Such an engine has lost its model for good.
    #[test]
    fn an_engine_that_cannot_reset_is_loaded_again_for_the_next_file() {
        // The reset before the file, then the one that follows it.
        for (broken_from, first_file) in [(1, None), (2, Some("bonjour"))] {
            for how in [BrokenReset::Fails, BrokenReset::Panics] {
                let says =
                    |text| MockEngine::new().with_flush_response(Ok(vec![segment(text, true)]));
                let (actor, _audio) = actor_loading(vec![
                    Box::new(says("bonjour").broken_from_reset(broken_from, how)),
                    Box::new(says("au revoir")),
                ]);
                let dir = tempfile::tempdir().unwrap();
                let case = format!("{how:?} from reset {broken_from}");

                let first = outcome(run(&actor, dir.path(), &[1_000; 4_800]));
                assert_eq!(first.ok().as_deref(), first_file, "{case}");
                assert!(actor.loaded_engine_info().is_none(), "{case}");

                let second = outcome(run(&actor, dir.path(), &[1_000; 4_800]));
                assert_eq!(second, Ok("au revoir".into()), "{case}");
            }
        }
    }

    #[test]
    fn a_job_cancelled_before_its_turn_loads_nothing() {
        let (actor, _audio) = actor(MockEngine::new());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("take.wav");
        write(&path, &[1_000; 4_800]);
        let (running, cancelled) = crossbeam_channel::bounded(0);
        drop(running);

        let events = send(&actor, &path, hears_sound, cancelled);

        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(outcome(events), Err(FileFailure::Cancelled));
        assert!(actor.loaded_engine_info().is_none());
    }

    #[test]
    fn a_loaded_model_is_used_as_it_is_and_left_ready_for_a_dictation() {
        let engine = MockEngine::new();
        let resets = engine.reset_state_count_handle();
        let (actor, _audio) = actor(engine);
        let dir = tempfile::tempdir().unwrap();
        for file in 1..=2 {
            // The factory refuses a second load.
            assert_eq!(
                outcome(run(&actor, dir.path(), &[1_000; 4_800])),
                Err(FileFailure::NoSpeech)
            );
            // One before the file, one after it.
            let deadline = Instant::now() + Duration::from_secs(5);
            while resets.load(Ordering::SeqCst) < file * 2 {
                assert!(Instant::now() < deadline, "the engine was not reset");
                std::thread::yield_now();
            }
        }
        assert!(actor.loaded_engine_info().is_some());
    }

    #[test]
    fn a_file_does_not_let_the_idle_timer_unload_its_model() {
        let engine = MockEngine::new().with_reset_delay(Duration::from_millis(300));
        let unloads = engine.unload_count_handle();
        let (actor, _audio) = actor(engine);
        actor.set_unload_timeout_for_test(Duration::from_millis(50));
        let dir = tempfile::tempdir().unwrap();
        run(&actor, dir.path(), &[1_000; 4_800]);
        assert_eq!(unloads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_failing_engine_ends_the_file_with_its_error() {
        let engine = MockEngine::new()
            .with_transcribe_response(Ok(vec![segment("lost", true)]), 1)
            .with_transcribe_response(Err(EngineError::OutOfMemory), 1);
        let fed = engine.fed_audio_handle();
        let (actor, _audio) = actor(engine);
        let dir = tempfile::tempdir().unwrap();
        let ended = outcome(run(&actor, dir.path(), &[1_000; 48_000]));
        assert!(matches!(ended, Err(FileFailure::Engine(_))), "{ended:?}");
        assert!(
            fed.lock().unwrap().len() < 48_000,
            "it went on after the error"
        );
    }
}
