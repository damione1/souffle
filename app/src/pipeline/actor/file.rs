//! Transcribes one audio file on the engine thread. The state machine keeps
//! recordings out meanwhile, so the job runs to its end without yielding.

use std::convert::Infallible;

use crossbeam_channel::TryRecvError;

use super::*;
use crate::audio::{AudioFile, AudioFileError};
use crate::constants::{SAMPLE_RATE_F64, SILENCE_SUFFIX_SAMPLES};
use crate::engine::{ModelLocation, collapse_whitespace};

pub struct FileJob {
    pub audio: AudioFile,
    pub profile: TranscriptionProfile,
    pub location: ModelLocation,
    pub pipeline_config: PipelineConfig,
    pub dictionary_entries: Vec<DictionaryEntry>,
    /// Closed when the user cancels.
    pub cancelled: Receiver<Infallible>,
}

#[derive(Debug)]
pub enum FileEvent {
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
        if let Some(path) = self.engine_input_capture.get() {
            crate::debug::remove_engine_input_capture(path);
        }
        let _ = events.send(FileEvent::Ended(outcome));
        if self.engine.is_some() {
            if self.cmd_rx.is_empty() {
                with_autorelease_pool(|| self.prewarm_single_stream());
            }
            self.idle_since = Some(Instant::now());
        }
    }

    fn transcribe_file(
        &mut self,
        job: FileJob,
        events: &Sender<FileEvent>,
    ) -> Result<String, FileFailure> {
        with_autorelease_pool(|| self.load_for_file(&job.profile, &job.location))
            .map_err(FileFailure::ModelLoad)?;
        let _ = events.send(FileEvent::ModelLoaded);

        let requirements = self
            .engine
            .as_ref()
            .ok_or_else(|| FileFailure::Engine("No model loaded".into()))?
            .audio_requirements();
        let rate = requirements.sample_rate_hz;
        let frame_len = requirements.chunk_size_samples.max(1) as usize;

        // Only tells whether anyone speaks: every frame reaches the engine.
        let vad = self.shared_vad_engine(&job.pipeline_config, rate);
        let mut voice = build_audio_filters(&job.pipeline_config, rate, vad);
        let text_filters =
            build_text_filters(&job.pipeline_config, job.dictionary_entries, &[], &[]);

        self.state_fresh_for = None;
        let stopping = Arc::clone(&self.stopping);
        let engine = self
            .engine
            .as_mut()
            .ok_or_else(|| FileFailure::Engine("No model loaded".into()))?
            .as_mut();
        engine.set_diarization(false);
        engine.set_dictation_decoding(false);
        engine.set_preview_enabled(false);
        with_autorelease_pool(|| catch_engine(|| engine.reset_state()))
            .map_err(FileFailure::Engine)?;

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
                if is_cancelled(&job.cancelled) || stopping.load(Ordering::Acquire) {
                    return Err(FileFailure::Cancelled);
                }
                heard_speech = heard_speech || voice.process(frame);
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

    use super::*;
    use crate::constants::SAMPLE_RATE;
    use crate::engine::mock::MockEngine;
    use crate::engine::{EngineError, default_transcription_profile};
    use crate::filter::resolve_vad_model_path;
    use crate::i18n::UiLocale;

    fn actor(engine: MockEngine) -> (EngineActorHandle, Sender<AudioMessage>) {
        let (audio, audio_rx) = crossbeam_channel::unbounded();
        let engine = Mutex::new(Some(engine));
        let actor = EngineActorHandle::spawn(
            audio_rx,
            Arc::new(AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Box::new(move |_| {
                engine
                    .lock()
                    .unwrap()
                    .take()
                    .map(|engine| Box::new(engine) as Box<dyn TranscriptionEngine>)
                    .ok_or_else(|| "loaded a second time".to_string())
            }),
        )
        .unwrap();
        (actor, audio)
    }

    fn config(vad_model_path: Option<PathBuf>) -> PipelineConfig {
        PipelineConfig {
            vad_model_path,
            filler_removal_enabled: false,
            dictionary_correction_enabled: false,
            ui_locale: UiLocale::En,
        }
    }

    /// Runs `samples`, a mono recording at the engine's own rate, as a file.
    fn run(
        actor: &EngineActorHandle,
        dir: &Path,
        samples: &[i16],
        pipeline_config: PipelineConfig,
    ) -> Vec<FileEvent> {
        let path = dir.join("take.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&path, spec).unwrap();
        for sample in samples {
            writer.write_sample(*sample).unwrap();
        }
        writer.finalize().unwrap();
        let (_running, cancelled) = crossbeam_channel::bounded(0);
        let events = actor.transcribe_file(FileJob {
            audio: AudioFile::open(&path).unwrap(),
            profile: default_transcription_profile(),
            location: ModelLocation::Files(PathBuf::from("/tmp")),
            pipeline_config,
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
            last @ (None | Some(FileEvent::ModelLoaded | FileEvent::Progress(_))) => {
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

        let events = run(&actor, dir.path(), &samples, config(None));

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
        assert!(matches!(events[0], FileEvent::ModelLoaded));
        let progress: Vec<f32> = events
            .iter()
            .filter_map(|event| match event {
                FileEvent::Progress(progress) => Some(*progress),
                FileEvent::ModelLoaded | FileEvent::Ended(_) => None,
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
            outcome(run(&actor, dir.path(), &[1_000; 9_600], config(None))),
            Ok("bonjour tout le monde".into())
        );
    }

    /// Engines make up a sentence on silence. The voice detector decides.
    #[test]
    fn a_silent_file_has_no_text_whatever_the_engine_says() {
        let Some(vad) = resolve_vad_model_path() else {
            eprintln!("skipping: silero_vad_v4.onnx not found");
            return;
        };
        if crate::ort_runtime::resolve_resource("libonnxruntime.dylib").is_none() {
            eprintln!("skipping: libonnxruntime.dylib not found");
            return;
        }
        crate::ort_runtime::ensure_ort_initialized_for_test();
        let engine = MockEngine::new().with_flush_response(Ok(vec![segment("Thank you.", true)]));
        let (actor, _audio) = actor(engine);
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            outcome(run(&actor, dir.path(), &[0; 48_000], config(Some(vad)))),
            Err(FileFailure::NoSpeech)
        );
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
                outcome(run(&actor, dir.path(), &[1_000; 4_800], config(None))),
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
        run(&actor, dir.path(), &[1_000; 4_800], config(None));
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
        let ended = outcome(run(&actor, dir.path(), &[1_000; 48_000], config(None)));
        assert!(matches!(ended, Err(FileFailure::Engine(_))), "{ended:?}");
        assert!(
            fed.lock().unwrap().len() < 48_000,
            "it went on after the error"
        );
    }
}
