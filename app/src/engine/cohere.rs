use std::path::Path;

use parakeet_rs::{CohereASR, ExecutionConfig, TranscriptMode};
use tracing::{debug, info};

use super::batch_session::{BatchSession, WindowLanguage};
use super::batch_windows::{CHUNK_SAMPLES, SAMPLE_RATE};
use super::hallucination::drop_credits;
use super::speech_window::{SpeechDetector, loudest_frame};
use super::{
    AudioInputRequirements, COHERE_TRANSCRIBE_2_LANGUAGES, EngineError, TranscriptionEngine,
    TranscriptionSegment, collapse_whitespace,
};

/// Minimum audio worth an inference pass on flush (0.5 second).
const MIN_INFERENCE_SAMPLES: usize = SAMPLE_RATE as usize / 2;

/// Digital silence put on each side of an utterance said alone (0.25 second).
/// Without it, the model can answer a very short sound with "Thank you.".
const PAUSE_SAMPLES: usize = SAMPLE_RATE as usize / 4;

struct LoadedCohereModel {
    asr: CohereASR,
    detector: SpeechDetector,
}

/// Cohere Transcribe engine via parakeet-rs (ONNX Runtime, CPU).
/// Batch-oriented: same silence-gap windows and previews as Parakeet.
///
/// The model picks the language of each window by itself unless the session
/// gives one, and never says which one it heard.
pub struct CohereEngine {
    model: Option<LoadedCohereModel>,
    session: BatchSession,
    voice: Voice,
}

/// Level of the loudest frame of the last window that gave text, previews
/// included, 0 before the first one. The breath left after the last word of a
/// dictation is told from a word by it. Kept for a single source only: with two, each window already
/// passed the detector of its source as it was captured.
#[derive(Clone, Copy, Default)]
struct Voice(f32);

impl Default for CohereEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl CohereEngine {
    pub fn new() -> Self {
        Self {
            model: None,
            session: BatchSession::default(),
            voice: Voice::default(),
        }
    }

    fn run_inference(
        model: &mut LoadedCohereModel,
        window: &[f32],
        language: WindowLanguage<'_>,
        voice: &mut Voice,
    ) -> Result<Vec<TranscriptionSegment>, EngineError> {
        decode_window(&model.detector, window, voice, |audio| {
            model
                .asr
                .transcribe(
                    audio,
                    prompt_language(language),
                    TranscriptMode::Verbatim,
                    None,
                )
                .map(|result| result.text)
                .map_err(|e| EngineError::InferenceError(format!("Cohere inference: {e}")))
        })
    }
}

/// The language to give the model, `None` to let it choose. It refuses a
/// language it does not know.
fn prompt_language(language: WindowLanguage<'_>) -> Option<&str> {
    match language {
        WindowLanguage::Fixed(code) => COHERE_TRANSCRIBE_2_LANGUAGES
            .contains(&code)
            .then_some(code),
        WindowLanguage::Heard(_) | WindowLanguage::Unknown => None,
    }
}

/// Decode the speech of one captured window into one segment, timed on the
/// speech found in `window`. The word times of the model are not used: they
/// can be off by many seconds when a long silence follows the voice.
///
/// As with Parakeet, only an utterance with quiet on both sides gets a pause:
/// put before a piece of a longer dictation, silence makes the model invent
/// the word it expects there ("Voilà, sauf deux tuiles").
fn decode_window(
    detector: &SpeechDetector,
    window: &[f32],
    voice: &mut Voice,
    decode: impl FnOnce(&[f32]) -> Result<String, EngineError>,
) -> Result<Vec<TranscriptionSegment>, EngineError> {
    let Some(span) = detector.speech_span_after(window, voice.0) else {
        return Ok(vec![]);
    };
    let said_alone = span.start > 0 && span.end < window.len();
    let pause = if said_alone { PAUSE_SAMPLES } else { 0 };
    let mut audio = vec![0.0; pause];
    audio.extend_from_slice(&window[span.clone()]);
    audio.resize((audio.len() + pause).max(MIN_INFERENCE_SAMPLES), 0.0);
    let text = decode(&audio)?;

    if crate::debug::transcription_debug_enabled() {
        debug!(
            target: crate::logging::TRANSCRIPT_TARGET,
            text = %text,
            "Cohere inference complete"
        );
    }

    if text.trim().is_empty() {
        return Ok(vec![]);
    }
    let seconds = |samples: usize| samples as f64 / f64::from(SAMPLE_RATE);
    let segments = drop_credits(vec![TranscriptionSegment {
        text,
        start_time: seconds(span.start),
        end_time: seconds(span.end),
        is_final: true,
        language: None,
        confidence: None,
        speaker: None,
    }]);
    if !segments.is_empty() {
        voice.0 = loudest_frame(window);
    }
    Ok(segments)
}

/// Decode what each source still holds. One source must not be judged at the
/// level of the voice of the other.
fn flush_session(
    session: &mut BatchSession,
    mut voice: Voice,
    mut decode: impl FnMut(
        &[f32],
        WindowLanguage<'_>,
        &mut Voice,
    ) -> Result<Vec<TranscriptionSegment>, EngineError>,
) -> Result<Vec<TranscriptionSegment>, EngineError> {
    let two_sources = matches!(session, BatchSession::Dual { .. });
    session.flush(MIN_INFERENCE_SAMPLES, |pcm, _, language| {
        if two_sources {
            voice = Voice::default();
        }
        Ok((decode(pcm, language, &mut voice)?, None))
    })
}

impl TranscriptionEngine for CohereEngine {
    fn load_model(&mut self, model_path: &Path) -> Result<(), EngineError> {
        let environment = crate::ort_runtime::environment()
            .map_err(|e| EngineError::LoadError(format!("Cohere model load: {e}")))?;

        info!(path = %model_path.display(), "Loading Cohere Transcribe model");

        let config = ExecutionConfig::new().with_environment(environment);
        let asr = CohereASR::from_pretrained(model_path, Some(config))
            .map_err(|e| EngineError::LoadError(format!("Cohere model load: {e}")))?;

        self.model = Some(LoadedCohereModel {
            asr,
            detector: SpeechDetector::for_cohere(),
        });
        info!("Cohere Transcribe model loaded");
        Ok(())
    }

    fn unload_model(&mut self) -> Result<(), EngineError> {
        self.model = None;
        self.session.reset(false);
        self.voice = Voice::default();
        info!("Cohere Transcribe model unloaded");
        Ok(())
    }

    fn transcribe(
        &mut self,
        audio: &[f32],
        language: Option<&str>,
    ) -> Result<Vec<TranscriptionSegment>, EngineError> {
        let model = self.model.as_mut().ok_or(EngineError::NotInitialized)?;
        let voice = &mut self.voice;
        self.session
            .transcribe(audio, language, |pcm, _, language| {
                Ok((Self::run_inference(model, pcm, language, voice)?, None))
            })
    }

    fn transcribe_dual(
        &mut self,
        mic: &[f32],
        system: &[f32],
    ) -> Result<Vec<TranscriptionSegment>, EngineError> {
        let model = self.model.as_mut().ok_or(EngineError::NotInitialized)?;
        self.session.dual(mic, system, |pcm, _, language| {
            let voice = &mut Voice::default();
            Ok((Self::run_inference(model, pcm, language, voice)?, None))
        })
    }

    fn flush(&mut self) -> Result<Vec<TranscriptionSegment>, EngineError> {
        let model = self.model.as_mut().ok_or(EngineError::NotInitialized)?;
        flush_session(&mut self.session, self.voice, |pcm, language, voice| {
            Self::run_inference(model, pcm, language, voice)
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
        self.voice = Voice::default();
        Ok(())
    }
    fn reset_state_preserving_timeline(&mut self) -> Result<(), EngineError> {
        self.session.reset(true);
        Ok(())
    }

    fn audio_requirements(&self) -> AudioInputRequirements {
        AudioInputRequirements {
            sample_rate_hz: SAMPLE_RATE,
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

    fn silence(seconds: f64) -> Vec<f32> {
        vec![0.0; (seconds * f64::from(SAMPLE_RATE)) as usize]
    }

    fn speech(seconds: f64) -> Vec<f32> {
        (0..(seconds * f64::from(SAMPLE_RATE)) as usize)
            .map(|i| (i as f32 * 0.05).sin() * 0.3)
            .collect()
    }

    /// The seconds of audio handed to the decoder, `None` when it was never
    /// called, and the segments made of its answer.
    fn decode_with(window: &[f32], answer: &str) -> (Option<f64>, Vec<TranscriptionSegment>) {
        let mut decoded = None;
        let segments = decode_window(
            &SpeechDetector::default(),
            window,
            &mut Voice::default(),
            |audio| {
                decoded = Some(audio.len() as f64 / f64::from(SAMPLE_RATE));
                Ok(answer.to_owned())
            },
        )
        .unwrap();
        (decoded, segments)
    }

    // SOU-423 AC3
    #[test]
    fn only_a_chosen_language_the_model_knows_is_given_to_it() {
        assert_eq!(prompt_language(WindowLanguage::Fixed("fr")), Some("fr"));
        for unknown in ["ru", "uk", "fr-FR", ""] {
            assert_eq!(prompt_language(WindowLanguage::Fixed(unknown)), None);
        }
        assert_eq!(prompt_language(WindowLanguage::Heard("fr")), None);
        assert_eq!(prompt_language(WindowLanguage::Unknown), None);
    }

    // SOU-423 AC4
    #[test]
    fn a_segment_is_timed_on_the_speech_of_its_window() {
        let window = [silence(2.0), speech(1.0), silence(3.0)].concat();
        let (decoded, segments) = decode_with(&window, "Bonjour.");
        assert!(decoded.is_some_and(|s| (2.0..=2.2).contains(&s)));
        assert_eq!(segments.len(), 1);
        assert!((segments[0].start_time - 1.7).abs() <= 0.03, "{segments:?}");
        assert!((segments[0].end_time - 3.3).abs() <= 0.03, "{segments:?}");
        assert_eq!(segments[0].language, None);
    }

    #[test]
    fn silence_is_not_decoded_and_a_short_word_is() {
        assert_eq!(decode_with(&silence(3.0), "Oui.").0, None);
        let (decoded, segments) = decode_with(&speech(0.1), "Oui.");
        assert_eq!(decoded, Some(0.5));
        assert_eq!(segments[0].text, "Oui.");
    }

    #[test]
    fn a_pause_is_added_only_around_an_utterance_said_alone() {
        let detector = SpeechDetector::default();
        for (window, pause) in [
            ([silence(1.0), speech(1.0), silence(1.0)].concat(), 0.25),
            ([silence(1.0), speech(4.0)].concat(), 0.0),
            ([speech(1.0), silence(2.0)].concat(), 0.0),
            (speech(5.0), 0.0),
        ] {
            let span = detector.speech_span(&window).unwrap();
            let pause = silence(pause);
            let expected = [&pause, &window[span], &pause].concat();
            decode_window(&detector, &window, &mut Voice::default(), |audio| {
                // Not assert_eq: a failure would print every sample.
                assert!(audio == expected);
                Ok("Mot.".into())
            })
            .unwrap();
        }
    }

    #[test]
    fn a_short_answer_said_alone_is_kept() {
        let window = [silence(1.0), speech(0.5), silence(1.0)].concat();
        for answer in ["Yeah.", "Thank you.", "Merci.", "Oui."] {
            let (_, segments) = decode_with(&window, answer);
            assert_eq!(segments.len(), 1, "{answer}");
            assert_eq!(segments[0].text, answer);
        }
    }

    #[test]
    fn only_a_window_that_gave_text_sets_the_level_of_the_voice() {
        let detector = SpeechDetector::default();
        let mut voice = Voice::default();
        let mut decode = |window: &[f32], answer: &str| {
            decode_window(&detector, window, &mut voice, |_| Ok(answer.to_owned())).unwrap();
            voice.0
        };
        let window = speech(2.0);
        let level = loudest_frame(&window);
        let louder: Vec<f32> = window.iter().map(|sample| sample * 2.0).collect();
        assert_eq!(decode(&window, "Bonjour."), level);
        assert_eq!(decode(&louder, ""), level);
        assert_eq!(decode(&silence(2.0), "Yeah."), level);
        assert_eq!(decode(&louder, "Oui."), loudest_frame(&louder));
    }

    #[test]
    fn a_flush_keeps_the_level_of_one_source_and_never_shares_it_between_two() {
        let second = speech(1.0);
        for (mut session, expected) in [
            (BatchSession::default(), vec![0.5]),
            (BatchSession::controlled_dual(), vec![0.0, 0.0]),
        ] {
            let idle = |_: &[f32], _: &[f32], _: WindowLanguage<'_>| Ok((vec![], None));
            if expected.len() == 2 {
                session.dual(&second, &second, idle).unwrap();
            } else {
                session.transcribe(&second, None, idle).unwrap();
            }
            let mut levels = vec![];
            flush_session(&mut session, Voice(0.5), |_, _, voice| {
                levels.push(voice.0);
                voice.0 = 1.0;
                Ok(vec![])
            })
            .unwrap();
            assert_eq!(levels, expected);
        }
    }

    #[test]
    fn an_empty_answer_and_an_invented_credit_leave_no_segment() {
        for answer in ["", "  ", "Sous-titrage Société Radio-Canada"] {
            assert!(decode_with(&speech(2.0), answer).1.is_empty(), "{answer}");
        }
    }

    #[test]
    fn an_engine_without_a_model_refuses_audio() {
        let mut engine = CohereEngine::new();
        assert!(engine.transcribe(&[0.0; 16_000], None).is_err());
        assert!(engine.flush().is_err());
        assert!(engine.reset_state().is_ok());
    }
}
