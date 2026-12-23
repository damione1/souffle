use std::path::{Path, PathBuf};

use tracing::{debug, info};
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperSegment,
    WhisperTokenId,
};

use super::batch_session::BatchSession;
use super::batch_windows::{CHUNK_SAMPLES, SAMPLE_RATE as WHISPER_SAMPLE_RATE};
use super::hallucination::{FirstWord, drop_hallucinations};
use super::speech_window::SpeechDetector;
use super::{
    AudioInputRequirements, EngineError, TranscriptionEngine, TranscriptionSegment,
    collapse_whitespace,
};

/// Number of CPU threads for whisper.cpp inference.
const WHISPER_N_THREADS: i32 = 4;

/// Minimum audio for meaningful inference (1 second). A trimmed span shorter
/// than this is padded back with digital silence.
const MIN_INFERENCE_SAMPLES: usize = WHISPER_SAMPLE_RATE as usize;

/// Dictation decoding thresholds. A decode fails, and is retried at a higher
/// temperature, when its text is repetitive (entropy below the threshold, for
/// results longer than 32 tokens) or unlikely (mean log-probability below the
/// threshold while the no-speech probability is low). whisper.cpp defaults
/// are 2.4 and -1.0: the entropy check is stricter here, the log-probability
/// one looser, the pair other dictation apps report against invented tails.
/// The encoder runs once; each retry is one more decoder pass, at most five
/// (temperatures 0.2 to 1.0) with greedy sampling and `best_of` 1.
const DICTATION_ENTROPY_THRESHOLD: f32 = 2.8;
const DICTATION_LOGPROB_THRESHOLD: f32 = -1.25;

/// Segments with no-speech probability above this are discarded.
const NO_SPEECH_PROB_THRESHOLD: f32 = 0.6;

/// Strip whisper special tokens: [_BEG_], [_TT_xxx], [_SOT_], [_EOT_], [_LANG_xx], etc.
fn strip_special_tokens(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();

    while let Some(&ch) = chars.peek() {
        if ch == '[' {
            let mut token = String::new();
            token.push(ch);
            chars.next();

            let mut is_special = false;
            while let Some(&c) = chars.peek() {
                token.push(c);
                chars.next();
                if c == ']' {
                    if token.starts_with("[_") {
                        is_special = true;
                    }
                    break;
                }
            }

            if !is_special {
                result.push_str(&token);
            }
        } else {
            result.push(ch);
            chars.next();
        }
    }

    collapse_whitespace(&result)
}

/// How sure the decoder was of the first word of `segment`. Tokens from
/// `end_of_text` up are timestamps and control tokens, not text.
fn first_word(segment: &WhisperSegment<'_>, end_of_text: WhisperTokenId) -> FirstWord {
    FirstWord::from_probability(
        (0..segment.n_tokens())
            .filter_map(|index| segment.get_token(index))
            .filter(|token| token.token_id() < end_of_text)
            .find(|token| {
                token
                    .to_str_lossy()
                    .is_ok_and(|text| text.chars().any(char::is_alphanumeric))
            })
            .map(|token| token.token_probability()),
    )
}

struct LoadedWhisperModel {
    ctx: WhisperContext,
    detector: SpeechDetector,
    #[allow(dead_code)]
    model_path: PathBuf,
}

/// Whisper STT engine via whisper-rs (whisper.cpp bindings).
/// Batch-oriented: accumulates audio, cuts on a silence gap in [4 s, 7 s]
/// (else 7 s), with revisable snapshots of the remainder every 1.5 s.
/// This is batch re-inference, not native streaming decoding.
pub struct WhisperEngine {
    model: Option<LoadedWhisperModel>,
    session: BatchSession,
    dictation_decoding: bool,
}

impl Default for WhisperEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl WhisperEngine {
    pub fn new() -> Self {
        Self {
            model: None,
            session: BatchSession::default(),
            dictation_decoding: false,
        }
    }

    /// Run inference on the speech span of one captured window. Returns the
    /// detected language code alongside the transcription segments, whose
    /// times stay relative to the start of `window`.
    fn run_inference(
        model: &LoadedWhisperModel,
        dictation_decoding: bool,
        window: &[f32],
        language: Option<&str>,
    ) -> Result<(Vec<TranscriptionSegment>, Option<String>), EngineError> {
        let Some((audio, lead_seconds)) =
            model.detector.speech_audio(window, MIN_INFERENCE_SAMPLES)
        else {
            return Ok((vec![], None));
        };

        let mut state = model
            .ctx
            .create_state()
            .map_err(|e| EngineError::InferenceError(format!("Whisper state creation: {e}")))?;

        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_n_threads(WHISPER_N_THREADS);
        params.set_no_context(true);
        params.set_single_segment(true);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        if dictation_decoding {
            // `suppress_nst` stays off: its token list holds the colon,
            // parentheses, quotes, semicolon and slash a dictation needs.
            params.set_entropy_thold(DICTATION_ENTROPY_THRESHOLD);
            params.set_logprob_thold(DICTATION_LOGPROB_THRESHOLD);
        }

        // IMPORTANT: do NOT use set_detect_language(true) — in whisper.cpp that
        // flag means "detect language and return WITHOUT transcribing" (early return 0).
        // For auto-detection that also transcribes, set language to None instead.
        if let Some(lang) = language {
            params.set_language(Some(lang));
        } else {
            params.set_language(None);
        }

        state
            .full(params, &audio)
            .map_err(|e| EngineError::InferenceError(format!("Whisper inference: {e}")))?;

        // Extract detected language from state (works for both auto-detect and explicit)
        let detected_lang = {
            let lang_id = state.full_lang_id_from_state();
            whisper_rs::get_lang_str(lang_id).map(String::from)
        };

        let n_segments = state.full_n_segments();
        if crate::debug::transcription_debug_enabled() {
            debug!(
                n_segments,
                audio_samples = audio.len(),
                language = ?language,
                detected = ?detected_lang,
                "Whisper inference complete"
            );
        }

        let mut segments = Vec::new();
        for i in 0..n_segments {
            let Some(seg) = state.get_segment(i) else {
                continue;
            };

            let no_speech = seg.no_speech_probability();
            if no_speech > NO_SPEECH_PROB_THRESHOLD {
                continue;
            }

            let text = match seg.to_str() {
                Ok(t) => t.to_string(),
                Err(_) => match seg.to_str_lossy() {
                    Ok(t) => t.to_string(),
                    Err(_) => continue,
                },
            };

            if text.trim().is_empty() {
                continue;
            }

            let first_word = first_word(&seg, model.ctx.token_eot());
            let segment = TranscriptionSegment {
                text,
                start_time: lead_seconds + seg.start_timestamp() as f64 / 100.0,
                end_time: lead_seconds + seg.end_timestamp() as f64 / 100.0,
                is_final: true,
                language: detected_lang.clone().or_else(|| language.map(String::from)),
                confidence: Some(1.0 - no_speech),
                speaker: None,
            };
            segments.push((segment, first_word));
        }

        Ok((drop_hallucinations(segments), detected_lang))
    }
}

impl TranscriptionEngine for WhisperEngine {
    fn load_model(&mut self, model_path: &Path) -> Result<(), EngineError> {
        let bin_path = if model_path.extension().is_some_and(|ext| ext == "bin") {
            model_path.to_path_buf()
        } else {
            let entries = std::fs::read_dir(model_path)
                .map_err(|e| EngineError::ModelNotFound(model_path.join(format!("*.bin ({e})"))))?;
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .find(|p| p.extension().is_some_and(|ext| ext == "bin"))
                .ok_or_else(|| EngineError::ModelNotFound(model_path.join("*.bin")))?
        };

        if !bin_path.exists() {
            return Err(EngineError::ModelNotFound(bin_path));
        }

        info!(path = %bin_path.display(), "Loading Whisper model");

        let ctx = WhisperContext::new_with_params(
            bin_path
                .to_str()
                .ok_or_else(|| EngineError::LoadError("Invalid model path encoding".into()))?,
            WhisperContextParameters::default(),
        )
        .map_err(|e| EngineError::LoadError(format!("Whisper model load: {e}")))?;

        self.model = Some(LoadedWhisperModel {
            ctx,
            detector: SpeechDetector::for_whisper(),
            model_path: bin_path,
        });

        info!("Whisper model loaded");
        Ok(())
    }

    fn unload_model(&mut self) -> Result<(), EngineError> {
        self.model = None;
        self.session.reset(false);

        info!("Whisper model unloaded");
        Ok(())
    }

    fn transcribe(
        &mut self,
        audio: &[f32],
        language: Option<&str>,
    ) -> Result<Vec<TranscriptionSegment>, EngineError> {
        let loaded = self.model.as_ref().ok_or(EngineError::NotInitialized)?;
        let dictation_decoding = self.dictation_decoding;
        self.session
            .transcribe(audio, language, |_, window, language| {
                Self::run_inference(loaded, dictation_decoding, window, language)
            })
    }

    fn transcribe_dual(
        &mut self,
        mic: &[f32],
        system: &[f32],
    ) -> Result<Vec<TranscriptionSegment>, EngineError> {
        let loaded = self.model.as_ref().ok_or(EngineError::NotInitialized)?;
        let dictation_decoding = self.dictation_decoding;
        self.session.dual(mic, system, |_, window, language| {
            Self::run_inference(loaded, dictation_decoding, window, language)
        })
    }

    fn flush(&mut self) -> Result<Vec<TranscriptionSegment>, EngineError> {
        let loaded = self.model.as_ref().ok_or(EngineError::NotInitialized)?;
        let dictation_decoding = self.dictation_decoding;
        self.session
            .flush(MIN_INFERENCE_SAMPLES, |_, window, language| {
                Self::run_inference(loaded, dictation_decoding, window, language)
            })
    }

    fn supports_diarization(&self) -> bool {
        true
    }
    fn set_diarization(&mut self, enabled: bool) {
        self.session.set_dual(enabled);
    }
    fn set_dictation_decoding(&mut self, enabled: bool) {
        self.dictation_decoding = enabled;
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
            sample_rate_hz: WHISPER_SAMPLE_RATE,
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

    fn normalize_text(&self, text: &str) -> String {
        strip_special_tokens(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::batch_session::remember_detected_language;

    #[test]
    #[ignore = "requires catalogue Whisper weights; real timestamps across a pause"]
    fn weight_backed_whisper_timestamps_respect_captured_audio() {
        whisper_rs::install_logging_hooks();
        let profile =
            crate::engine::resolve_transcription_profile(Some("whisper"), None, None).unwrap();
        let mut engine = WhisperEngine::new();
        engine
            .load_model(&crate::models::model_dir(&profile))
            .unwrap();
        engine.set_preview_enabled(false);
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/audio/sou-030/hesitation-a-gap0400ms.wav");
        let mut reader = hound::WavReader::open(path).unwrap();
        let rate = reader.spec().sample_rate;
        assert_eq!(reader.spec().channels, 1);
        let source: Vec<f32> = reader
            .samples::<i16>()
            .map(|sample| sample.unwrap() as f32 / 32768.0)
            .collect();
        let mut resampler = crate::audio::Resampler::new(rate, 1, WHISPER_SAMPLE_RATE, 1.0);
        let mut speech = resampler.process(&source);
        speech.extend(resampler.flush());
        let speech: Vec<f32> = speech.into_iter().cycle().take(5 * 16000).collect();
        let mut pcm = speech.clone();
        pcm.resize(8 * 16000, 0.0);
        pcm.extend(speech);
        let mut finals = Vec::new();
        for (index, chunk) in pcm.chunks(1600).enumerate() {
            let captured = ((index + 1) * 1600) as f64 / WHISPER_SAMPLE_RATE as f64;
            for segment in engine.transcribe(chunk, None).unwrap() {
                if segment.is_final {
                    assert!(
                        segment.end_time <= captured,
                        "{segment:?} exceeds {captured}s capture"
                    );
                    finals.push(segment);
                }
            }
        }
        finals.extend(engine.flush().unwrap().into_iter().filter(|s| s.is_final));
        assert!(!finals.is_empty());
        assert!(finals.iter().all(|s| s.start_time >= 0.0
            && s.start_time <= s.end_time
            && s.end_time <= pcm.len() as f64 / WHISPER_SAMPLE_RATE as f64));
        assert!(
            finals.iter().any(|s| s.start_time >= 8.0),
            "post-pause speech has no later timestamp: {finals:?}"
        );
        assert!(engine.flush().unwrap().is_empty());
    }

    /// Mono 16 kHz samples of `text` spoken by a macOS voice, between pauses.
    fn spoken(voice: &str, text: &str) -> Vec<f32> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voice.wav");
        let status = std::process::Command::new("/usr/bin/say")
            .args(["-v", voice, "--data-format=LEI16@16000", "-o"])
            .arg(&path)
            .arg(text)
            .status()
            .unwrap();
        assert!(status.success());
        let mut pcm = vec![0.0; 8_000];
        pcm.extend(
            hound::WavReader::open(path)
                .unwrap()
                .samples::<i16>()
                .map(|sample| sample.unwrap() as f32 / 32768.0),
        );
        pcm.resize(pcm.len() + 12_800, 0.0);
        pcm
    }

    fn final_texts(engine: &mut WhisperEngine, pcm: &[f32], language: &str) -> Vec<String> {
        engine.reset_state().unwrap();
        let mut segments = Vec::new();
        for chunk in pcm.chunks(CHUNK_SAMPLES) {
            segments.extend(engine.transcribe(chunk, Some(language)).unwrap());
        }
        segments.extend(engine.flush().unwrap());
        segments
            .iter()
            .filter(|segment| segment.is_final)
            .map(|segment| segment.text.trim().to_string())
            .collect()
    }

    #[test]
    #[ignore = "requires catalogue Whisper weights and the macOS voices"]
    fn weight_backed_spoken_thanks_is_kept_and_invented_thanks_is_not() {
        whisper_rs::install_logging_hooks();
        crate::ort_runtime::ensure_ort_initialized_for_test();
        let profile =
            crate::engine::resolve_transcription_profile(Some("whisper"), None, None).unwrap();
        let mut engine = WhisperEngine::new();
        engine
            .load_model(&crate::models::model_dir(&profile))
            .unwrap();
        engine.set_preview_enabled(false);
        for (voice, language, text, sentence) in [
            ("Thomas", "fr", "Merci.", "On se retrouve demain à la gare."),
            (
                "Samantha",
                "en",
                "Thank you.",
                "We meet at the station tomorrow.",
            ),
        ] {
            let normal = spoken(voice, text);
            for gain in [1.0, 0.1] {
                let pcm: Vec<f32> = normal.iter().map(|sample| sample * gain).collect();
                assert_eq!(
                    final_texts(&mut engine, &pcm, language),
                    [text],
                    "gain {gain}"
                );
            }
            // The energy rule alone lets this noise reach the decoder.
            engine.model.as_mut().unwrap().detector = SpeechDetector::default();
            let noise: Vec<f32> = (0..16_000)
                .map(|i| ((i % 17) as f32 / 17.0 - 0.5) * 0.04)
                .collect();
            assert!(final_texts(&mut engine, &noise, language).is_empty());
            let mut meeting = spoken(voice, sentence);
            meeting.resize(8 * 16_000, 0.0);
            meeting.extend(noise);
            assert_eq!(final_texts(&mut engine, &meeting, language), [sentence]);
            engine.model.as_mut().unwrap().detector = SpeechDetector::for_whisper();
        }
    }

    #[test]
    fn strip_special_tokens_removes_timing_tokens() {
        let input = "[_BEG_] Le cuisinier secoue les nouilles.[_TT_150]";
        assert_eq!(
            strip_special_tokens(input),
            "Le cuisinier secoue les nouilles."
        );
    }

    #[test]
    fn strip_special_tokens_removes_multiple_tokens() {
        let input = "[_TT_50] Hello[_TT_130][_TT_139] world.[_TT_259]";
        assert_eq!(strip_special_tokens(input), "Hello world.");
    }

    #[test]
    fn strip_special_tokens_preserves_normal_brackets() {
        let input = "He said [hello] to everyone.";
        assert_eq!(strip_special_tokens(input), "He said [hello] to everyone.");
    }

    #[test]
    fn strip_special_tokens_empty_after_strip() {
        let input = "[_BEG_][_TT_100]";
        assert_eq!(strip_special_tokens(input), "");
    }

    #[test]
    fn strip_special_tokens_cleans_extra_spaces() {
        let input = "[_BEG_]  Hello  [_TT_100]  world  [_TT_200]";
        assert_eq!(strip_special_tokens(input), "Hello world");
    }

    #[test]
    fn filtered_leading_window_does_not_cache_language() {
        let mut cached = None;
        remember_detected_language(&mut cached, None, Some("en".into()), &[]);
        assert!(
            cached.is_none(),
            "hallucinated window must not lock language"
        );

        let speech = [TranscriptionSegment {
            text: "Bonjour à tous".into(),
            start_time: 0.0,
            end_time: 1.0,
            is_final: true,
            language: Some("fr".into()),
            confidence: Some(0.9),
            speaker: None,
        }];
        remember_detected_language(&mut cached, None, Some("fr".into()), &speech);
        assert_eq!(cached.as_deref(), Some("fr"));
    }

    #[test]
    fn explicit_language_is_not_overwritten_by_detect() {
        let mut cached = None;
        let speech = [TranscriptionSegment {
            text: "Hello".into(),
            start_time: 0.0,
            end_time: 1.0,
            is_final: true,
            language: Some("en".into()),
            confidence: Some(0.9),
            speaker: None,
        }];
        remember_detected_language(&mut cached, Some("fr"), Some("en".into()), &speech);
        assert!(cached.is_none());
    }

    #[test]
    fn dictation_decoding_is_off_until_a_session_asks_for_it() {
        let mut engine = WhisperEngine::new();
        assert!(!engine.dictation_decoding);
        engine.set_dictation_decoding(true);
        assert!(engine.dictation_decoding);
        engine.set_dictation_decoding(false);
        assert!(!engine.dictation_decoding);
    }

    #[test]
    fn silent_window_is_not_decoded() {
        assert!(
            SpeechDetector::default()
                .speech_audio(&vec![0.0f32; 16_000], MIN_INFERENCE_SAMPLES)
                .is_none()
        );
        assert!(
            SpeechDetector::default()
                .speech_audio(&[], MIN_INFERENCE_SAMPLES)
                .is_none()
        );
    }

    #[test]
    fn silence_around_speech_is_trimmed_and_times_keep_the_window_origin() {
        let mut window = vec![0.0f32; 2 * 16_000];
        window.extend((0..3 * 16_000).map(|i| (i as f32 * 0.05).sin() * 0.3));
        window.resize(7 * 16_000, 0.0);
        let (audio, lead_seconds) = SpeechDetector::default()
            .speech_audio(&window, MIN_INFERENCE_SAMPLES)
            .unwrap();
        assert!((1.69..=1.71).contains(&lead_seconds), "{lead_seconds}");
        let decoded_seconds = audio.len() as f64 / 16_000.0;
        assert!(
            (3.59..=3.62).contains(&decoded_seconds),
            "{decoded_seconds}"
        );
    }

    #[test]
    fn short_tail_is_padded_back_to_the_decoder_minimum() {
        // SOU-075: a short remainder is still decoded, never discarded.
        let tail: Vec<f32> = (0..800).map(|i| (i as f32 * 0.1).sin() * 0.01).collect();
        let (audio, lead_seconds) = SpeechDetector::default()
            .speech_audio(&tail, MIN_INFERENCE_SAMPLES)
            .unwrap();
        assert_eq!(lead_seconds, 0.0);
        assert_eq!(audio.len(), MIN_INFERENCE_SAMPLES);
        assert_eq!(&audio[..tail.len()], &tail[..]);
        assert!(audio[tail.len()..].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn sole_thank_you_on_room_tone_is_dropped() {
        // Room tone is loud enough to be decoded: the text filter is what
        // removes the sign-off the decoder invents on it.
        let room: Vec<f32> = (0..16_000)
            .map(|i| ((i % 17) as f32 / 17.0 - 0.5) * 0.04)
            .collect();
        assert!(SpeechDetector::default().speech_span(&room).is_some());
        let thanks = TranscriptionSegment {
            text: "Thank you.".into(),
            start_time: 0.0,
            end_time: 1.0,
            is_final: true,
            language: Some("en".into()),
            confidence: Some(0.4),
            speaker: None,
        };
        assert!(drop_hallucinations(vec![(thanks, FirstWord::Guessed)]).is_empty());
    }

    #[test]
    fn audio_requirements_deliver_100ms_without_shortening_final_windows() {
        let engine = WhisperEngine::new();
        let reqs = engine.audio_requirements();
        assert_eq!(reqs.sample_rate_hz, 16_000);
        assert_eq!(reqs.chunk_size_samples, CHUNK_SAMPLES as u32);
    }

    #[test]
    fn five_second_speech_waits_for_gap_or_seven() {
        let pcm: Vec<f32> = (0..WHISPER_SAMPLE_RATE as usize * 5)
            .map(|i| (i as f32 * 0.02).sin() * 0.3)
            .collect();
        assert_eq!(
            crate::engine::batch_windows::find_cut_samples(&pcm),
            None,
            "must not knife-cut at 5 s (data|platform / Snowflake)"
        );
    }
}
