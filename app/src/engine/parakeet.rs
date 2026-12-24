use std::path::Path;

use parakeet_rs::{ExecutionConfig, ParakeetTDT, TimestampMode, Transcriber, TranscriptionResult};
use tracing::{debug, info};

use super::batch_session::BatchSession;
use super::batch_windows::{CHUNK_SAMPLES, SAMPLE_RATE as PARAKEET_SAMPLE_RATE};
use super::hallucination::drop_credits;
use super::speech_window::SpeechDetector;
use super::{
    AudioInputRequirements, EngineError, TranscriptionEngine, TranscriptionSegment,
    collapse_whitespace,
};

/// Minimum audio worth an inference pass on flush (0.5 second).
const MIN_INFERENCE_SAMPLES: usize = PARAKEET_SAMPLE_RATE as usize / 2;

/// Digital silence put on each side of an utterance said alone (0.5 second).
/// Without it, TDT can drop the last word of a short one.
const PAUSE_SAMPLES: usize = PARAKEET_SAMPLE_RATE as usize / 2;

struct LoadedParakeetModel {
    tdt: ParakeetTDT,
    detector: SpeechDetector,
}

/// NVIDIA Parakeet TDT engine via parakeet-rs (ONNX Runtime, CPU).
/// Batch-oriented: same silence-gap windows as Whisper ([4 s, 7 s], else 7 s).
/// Revisable snapshots share the loaded model; final windows remain unchanged.
///
/// Uses the bundled ONNX Runtime dylib through ort's load-dynamic mode:
/// see `crate::ort_runtime` for why static linking is forbidden here.
pub struct ParakeetEngine {
    model: Option<LoadedParakeetModel>,
    session: BatchSession,
}

impl Default for ParakeetEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ParakeetEngine {
    pub fn new() -> Self {
        Self {
            model: None,
            session: BatchSession::default(),
        }
    }

    fn run_inference(
        model: &mut LoadedParakeetModel,
        window: &[f32],
    ) -> Result<Vec<TranscriptionSegment>, EngineError> {
        decode_window(&model.detector, window, |audio| {
            model
                .tdt
                .transcribe_samples(
                    audio,
                    PARAKEET_SAMPLE_RATE,
                    1,
                    Some(TimestampMode::Sentences),
                )
                .map_err(|e| EngineError::InferenceError(format!("Parakeet inference: {e}")))
        })
    }
}

/// Decode the speech of one captured window. Segment times stay relative to
/// the start of `window`. Silence around the speech is trimmed first: TDT can
/// answer it with an invented word, or drop the words next to it.
///
/// Quiet on both sides means a whole utterance, which gets a short digital
/// silence instead. Speech that reaches an edge of the window is a piece of a
/// longer dictation and gets none: the model normalizes each window as a whole,
/// so silence added there shifts every word of it, and French can come out in
/// English or go missing.
fn decode_window(
    detector: &SpeechDetector,
    window: &[f32],
    decode: impl FnOnce(Vec<f32>) -> Result<TranscriptionResult, EngineError>,
) -> Result<Vec<TranscriptionSegment>, EngineError> {
    let Some(span) = detector.speech_span(window) else {
        return Ok(vec![]);
    };
    let seconds = |samples: usize| samples as f64 / f64::from(PARAKEET_SAMPLE_RATE);
    let (lead_seconds, end_seconds) = (seconds(span.start), seconds(span.end));
    let said_alone = span.start > 0 && span.end < window.len();
    let pause = if said_alone { PAUSE_SAMPLES } else { 0 };

    let mut audio = vec![0.0; pause];
    audio.extend_from_slice(&window[span]);
    audio.resize((audio.len() + pause).max(MIN_INFERENCE_SAMPLES), 0.0);
    let result = decode(audio)?;
    // A final full stop can be timed inside the added silence.
    let window_time = |decoded: f32| {
        (lead_seconds + f64::from(decoded) - seconds(pause)).clamp(lead_seconds, end_seconds)
    };

    if crate::debug::transcription_debug_enabled() {
        debug!(
            target: crate::logging::TRANSCRIPT_TARGET,
            sentences = result.tokens.len(),
            text = %result.text,
            "Parakeet inference complete"
        );
    }

    let mut segments: Vec<TranscriptionSegment> = result
        .tokens
        .iter()
        .filter(|token| !token.text.trim().is_empty())
        .map(|token| TranscriptionSegment {
            text: token.text.clone(),
            start_time: window_time(token.start),
            end_time: window_time(token.end),
            is_final: true,
            language: None,
            confidence: None,
            speaker: None,
        })
        .collect();

    // Sentence grouping can come back empty even when text was decoded
    if segments.is_empty() && !result.text.trim().is_empty() {
        segments.push(TranscriptionSegment {
            text: result.text,
            start_time: lead_seconds,
            end_time: lead_seconds,
            is_final: true,
            language: None,
            confidence: None,
            speaker: None,
        });
    }

    Ok(drop_credits(segments))
}

impl TranscriptionEngine for ParakeetEngine {
    fn load_model(&mut self, model_path: &Path) -> Result<(), EngineError> {
        let environment = crate::ort_runtime::environment()
            .map_err(|e| EngineError::LoadError(format!("Parakeet model load: {e}")))?;

        info!(path = %model_path.display(), "Loading Parakeet TDT model");

        // parakeet-rs defaults otherwise: CPU execution provider, 4 intra-op
        // threads. CoreML is slower than CPU for these dynamic-shape graphs.
        let config = ExecutionConfig::new().with_environment(environment);
        let tdt = ParakeetTDT::from_pretrained(model_path, Some(config))
            .map_err(|e| EngineError::LoadError(format!("Parakeet model load: {e}")))?;

        self.model = Some(LoadedParakeetModel {
            tdt,
            detector: SpeechDetector::for_parakeet(),
        });
        info!("Parakeet TDT model loaded");
        Ok(())
    }

    fn unload_model(&mut self) -> Result<(), EngineError> {
        self.model = None;
        self.session.reset(false);
        info!("Parakeet TDT model unloaded");
        Ok(())
    }

    fn transcribe(
        &mut self,
        audio: &[f32],
        _language: Option<&str>,
    ) -> Result<Vec<TranscriptionSegment>, EngineError> {
        let model = self.model.as_mut().ok_or(EngineError::NotInitialized)?;
        self.session.transcribe(audio, None, |pcm, _, _| {
            Ok((Self::run_inference(model, pcm)?, None))
        })
    }

    fn transcribe_dual(
        &mut self,
        mic: &[f32],
        system: &[f32],
    ) -> Result<Vec<TranscriptionSegment>, EngineError> {
        let model = self.model.as_mut().ok_or(EngineError::NotInitialized)?;
        self.session.dual(mic, system, |pcm, _, _| {
            Ok((Self::run_inference(model, pcm)?, None))
        })
    }

    fn flush(&mut self) -> Result<Vec<TranscriptionSegment>, EngineError> {
        let model = self.model.as_mut().ok_or(EngineError::NotInitialized)?;
        self.session.flush(MIN_INFERENCE_SAMPLES, |pcm, _, _| {
            Ok((Self::run_inference(model, pcm)?, None))
        })
    }

    fn supports_diarization(&self) -> bool {
        true
    }
    fn set_diarization(&mut self, enabled: bool) {
        self.session.set_dual(enabled);
    }
    fn reset_state(&mut self) -> Result<(), EngineError> {
        self.session.reset(false);
        Ok(())
    }
    fn reset_state_preserving_timeline(&mut self) -> Result<(), EngineError> {
        self.session.reset(true);
        Ok(())
    }

    fn audio_requirements(&self) -> AudioInputRequirements {
        AudioInputRequirements {
            sample_rate_hz: PARAKEET_SAMPLE_RATE,
            channels: 1,
            chunk_size_samples: CHUNK_SAMPLES as u32,
        }
    }

    fn set_preview_enabled(&mut self, enabled: bool) {
        self.session.set_preview_enabled(enabled);
    }

    fn minimum_vad_hold_seconds(&self) -> f64 {
        super::batch_windows::VAD_HOLD_SECONDS
    }

    fn emission_delay_seconds(&self) -> f64 {
        super::batch_windows::MAX_CUT_SECONDS
    }

    fn normalize_text(&self, text: &str) -> String {
        collapse_whitespace(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parakeet_rs::TimedToken;

    fn silence(seconds: f64) -> Vec<f32> {
        vec![0.0; (seconds * f64::from(PARAKEET_SAMPLE_RATE)) as usize]
    }

    fn speech(seconds: f64) -> Vec<f32> {
        (0..(seconds * f64::from(PARAKEET_SAMPLE_RATE)) as usize)
            .map(|i| (i as f32 * 0.05).sin() * 0.3)
            .collect()
    }

    /// Runs one window through the engine's decode path with a decoder that
    /// answers `result`. Returns the seconds of audio it was handed, `None`
    /// when it was never called, and the segments.
    fn decode_with(
        detector: &SpeechDetector,
        window: &[f32],
        result: TranscriptionResult,
    ) -> (Option<f64>, Vec<TranscriptionSegment>) {
        let mut decoded = None;
        let segments = decode_window(detector, window, |audio| {
            decoded = Some(audio.len() as f64 / f64::from(PARAKEET_SAMPLE_RATE));
            Ok(result)
        })
        .unwrap();
        (decoded, segments)
    }

    fn heard(text: &str, start: f32, end: f32) -> TranscriptionResult {
        TranscriptionResult {
            text: text.into(),
            tokens: vec![TimedToken {
                text: text.into(),
                start,
                end,
            }],
        }
    }

    #[test]
    fn silence_after_the_last_word_is_not_handed_to_the_decoder() {
        let window = [speech(2.0), silence(3.0)].concat();
        let (decoded, segments) = decode_with(
            &SpeechDetector::default(),
            &window,
            heard("And choose French.", 0.0, 2.0),
        );
        let decoded = decoded.expect("the window holds speech");
        assert!((2.0..=2.35).contains(&decoded), "{decoded} s decoded");
        assert_eq!(segments[0].text, "And choose French.");
    }

    #[test]
    fn times_keep_the_window_origin_when_its_start_is_trimmed() {
        let window = [silence(2.0), speech(1.0), silence(1.0)].concat();
        let detector = SpeechDetector::default();
        let segments = decode_window(&detector, &window, |audio| {
            let second = |sample: usize| sample as f32 / PARAKEET_SAMPLE_RATE as f32;
            let first = audio.iter().position(|sample| *sample != 0.0).unwrap();
            let last = audio.iter().rposition(|sample| *sample != 0.0).unwrap();
            Ok(heard("Hello.", second(first), second(last)))
        })
        .unwrap();
        assert!((segments[0].start_time - 2.0).abs() <= 0.03, "{segments:?}");
        assert!((segments[0].end_time - 3.0).abs() <= 0.03, "{segments:?}");

        let (_, segments) = decode_with(&detector, &window, heard("Hello.", 0.0, 2.6));
        assert!((segments[0].start_time - 1.7).abs() <= 0.03, "{segments:?}");
        assert!((segments[0].end_time - 3.3).abs() <= 0.03, "{segments:?}");

        let untimed = TranscriptionResult {
            text: "Hello.".into(),
            tokens: vec![],
        };
        let (_, segments) = decode_with(&detector, &window, untimed);
        assert!((segments[0].start_time - 1.7).abs() <= 0.03, "{segments:?}");
    }

    #[test]
    fn speech_between_pauses_is_decoded_between_two_half_seconds_of_silence() {
        let window = [room_tone(1.0), speech(1.0), room_tone(1.0)].concat();
        let detector = SpeechDetector::default();
        let span = detector.speech_span(&window).unwrap();
        let mut decoded = vec![];
        decode_window(&detector, &window, |audio| {
            decoded = audio;
            Ok(heard("Oui.", 0.8, 1.8))
        })
        .unwrap();
        let pause = silence(0.5);
        // Not assert_eq: a failure would print every sample.
        assert!(decoded == [&pause, &window[span], &pause].concat());
    }

    /// Silence added to a piece of a longer dictation makes the decoder answer
    /// in English, lose words, or invent a "Thank you.".
    #[test]
    fn no_silence_is_added_to_a_piece_of_a_longer_dictation() {
        let detector = SpeechDetector::default();
        for (piece, window) in [
            ("cut without a pause", speech(7.0)),
            (
                "first, cut at a pause",
                [silence(1.0), speech(4.0)].concat(),
            ),
            ("last, after a cut", [speech(1.0), silence(2.0)].concat()),
            ("between two cuts", speech(5.0)),
        ] {
            let span = detector.speech_span(&window).unwrap();
            let mut decoded = vec![];
            decode_window(&detector, &window, |audio| {
                decoded = audio;
                Ok(heard("Mot.", 0.0, 1.0))
            })
            .unwrap();
            // Not assert_eq: a failure would print every sample.
            assert!(decoded == window[span], "{piece}");
        }
    }

    #[test]
    fn thanks_said_alone_are_kept_and_credits_are_not() {
        let window = [silence(1.0), speech(0.5), silence(1.0)].concat();
        let kept = |text: &str| {
            let (_, segments) =
                decode_with(&SpeechDetector::default(), &window, heard(text, 0.8, 1.3));
            segments.into_iter().map(|s| s.text).collect::<Vec<_>>()
        };
        assert_eq!(kept("Merci."), ["Merci."]);
        assert_eq!(kept("Thank you."), ["Thank you."]);
        assert!(kept("Sous-titrage Société Radio-Canada").is_empty());
    }

    #[test]
    fn short_spoken_answer_is_decoded_and_kept() {
        let window = [silence(1.0), speech(0.3), silence(2.0)].concat();
        for answer in ["Yeah.", "Oui."] {
            let (decoded, segments) =
                decode_with(&SpeechDetector::default(), &window, heard(answer, 0.3, 0.6));
            assert!(decoded.is_some_and(|s| s >= 0.5), "{decoded:?}");
            assert_eq!(segments.len(), 1);
            assert_eq!(segments[0].text, answer);
        }
    }

    /// Low-pass noise, as a quiet room sounds: loud enough for the energy
    /// rule, and the decoder answers "Yeah." to half a second of it.
    fn room_tone(seconds: f64) -> Vec<f32> {
        let mut state = 0x2545_f491_u32;
        let mut level = 0.0;
        silence(seconds)
            .iter()
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                level = 0.8 * level + 0.2 * (state as f32 / u32::MAX as f32 * 2.0 - 1.0);
                level * 0.016
            })
            .collect()
    }

    /// A cut after the last word leaves a remainder shorter than the decoder
    /// minimum. The flush pads it to half a second, enough for Silero.
    #[test]
    fn short_remainder_is_decoded_only_when_it_holds_speech() {
        if crate::filter::resolve_vad_model_path().is_none()
            || crate::ort_runtime::resolve_resource("libonnxruntime.dylib").is_none()
        {
            eprintln!("skipping: bundled Silero model or ONNX Runtime not found");
            return;
        }
        crate::ort_runtime::ensure_ort_initialized_for_test();
        let detector = SpeechDetector::for_parakeet();
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/audio/sou-030/hesitation-a-gap0100ms.wav");
        let spoken: Vec<f32> = hound::WavReader::open(path)
            .unwrap()
            .samples::<i16>()
            .map(|sample| f32::from(sample.unwrap()) / 32768.0)
            .collect();
        let start = detector.speech_span(&spoken).unwrap().start + 8_000;
        let flushed = |mut remainder: Vec<f32>| {
            remainder.resize(MIN_INFERENCE_SAMPLES, 0.0);
            decode_with(&detector, &remainder, heard("Yeah.", 0.0, 0.3)).0
        };
        assert_eq!(flushed(room_tone(0.3)), None);
        assert_eq!(
            flushed(spoken[start..start + 4_800].to_vec()),
            Some(MIN_INFERENCE_SAMPLES as f64 / f64::from(PARAKEET_SAMPLE_RATE))
        );
    }

    #[test]
    #[ignore = "requires downloaded Parakeet model (~670MB)"]
    fn weight_backed_room_tone_yields_no_word() {
        crate::ort_runtime::ensure_ort_initialized_for_test();
        let profile = crate::engine::resolve_transcription_profile(
            Some(crate::engine::PARAKEET_ENGINE_ID),
            None,
            None,
        )
        .unwrap();
        let mut engine = ParakeetEngine::new();
        engine
            .load_model(&crate::models::model_dir(&profile))
            .unwrap();
        for seconds in [0.3, 0.5, 0.55, 3.0] {
            let mut segments = engine.transcribe(&room_tone(seconds), None).unwrap();
            segments.extend(engine.flush().unwrap());
            assert!(segments.is_empty(), "{seconds} s: {segments:?}");
            engine.reset_state().unwrap();
        }
    }

    #[test]
    fn batch_engines_support_source_lanes() {
        assert!(ParakeetEngine::new().supports_diarization());
        assert!(crate::engine::whisper::WhisperEngine::new().supports_diarization());
    }

    #[test]
    fn transcribe_without_load_returns_error() {
        let mut engine = ParakeetEngine::new();
        assert!(engine.transcribe(&[0.0f32; 16_000], None).is_err());
    }

    #[test]
    fn flush_without_load_returns_error() {
        let mut engine = ParakeetEngine::new();
        assert!(engine.flush().is_err());
    }

    #[test]
    fn reset_clears_buffer_without_model() {
        let mut engine = ParakeetEngine::new();
        assert!(engine.reset_state().is_ok());
    }

    #[test]
    fn audio_requirements_are_16khz_100ms_hops() {
        let engine = ParakeetEngine::new();
        let reqs = engine.audio_requirements();
        assert_eq!(reqs.sample_rate_hz, 16_000);
        assert_eq!(reqs.channels, 1);
        assert_eq!(reqs.chunk_size_samples, CHUNK_SAMPLES as u32);
    }

    #[test]
    fn five_second_boundary_does_not_cut_mid_phrase() {
        // Continuous speech through 5 s — the old knife-edge that split
        // "The next | checkpoint" and made TDT invent a completion.
        let five_seconds = PARAKEET_SAMPLE_RATE as usize * 5;
        let pcm: Vec<f32> = (0..five_seconds)
            .map(|i| (i as f32 * 0.02).sin() * 0.3)
            .collect();
        assert_eq!(
            crate::engine::batch_windows::find_cut_samples(&pcm),
            None,
            "must wait past 5 s so 'next checkpoint' stays in one window"
        );

        let mut longer = pcm;
        longer.extend((0..five_seconds).map(|i| (i as f32 * 0.02).sin() * 0.3));
        let cut = crate::engine::batch_windows::find_cut_samples(&longer).unwrap();
        assert!(cut > five_seconds);
        assert_eq!(cut, 16_000 * 7);
    }

    /// End-to-end inference against the real downloaded model. Run with:
    ///   say -o /tmp/parakeet_test.wav --data-format=LEF32@16000 "Hello world..."
    ///   cargo test parakeet_real_inference -- --ignored --nocapture
    /// Requires the model files in the app models dir and the bundled ort dylib.
    #[test]
    #[ignore = "requires downloaded Parakeet model (~670MB) and a test WAV"]
    fn parakeet_real_inference() {
        let profile = crate::engine::resolve_transcription_profile(
            Some(crate::engine::PARAKEET_ENGINE_ID),
            Some(crate::engine::PARAKEET_MODEL_TDT_06B_V3_ID),
            Some(crate::engine::ORT_BACKEND_ID),
        )
        .unwrap();
        let model_dir = crate::models::model_dir(&profile);
        assert!(
            crate::models::model_exists(&profile),
            "model files missing in {}",
            model_dir.display()
        );

        let mut reader = hound::WavReader::open("/tmp/parakeet_test.wav")
            .expect("test WAV missing — synthesize one with `say` first");
        assert_eq!(reader.spec().sample_rate, 16_000);
        let mut samples: Vec<f32> = reader.samples::<f32>().filter_map(|s| s.ok()).collect();
        // Pad to a full window so transcribe() triggers inference
        samples.resize(PARAKEET_SAMPLE_RATE as usize * 5, 0.0);

        let mut engine = ParakeetEngine::new();
        engine.load_model(&model_dir).expect("load model");
        let segments = engine.transcribe(&samples, None).expect("transcribe");
        let text: String = segments
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        eprintln!("Parakeet transcription: {text:?}");
        assert!(text.contains("hello"), "expected 'hello' in: {text:?}");
        assert!(
            text.contains("transcription"),
            "expected 'transcription' in: {text:?}"
        );
    }
}
