//! Locates the speech inside one batch window before inference.
//!
//! Windows are cut on a silence gap, so a window is typically speech followed
//! by room tone: the input on which Whisper-family decoders invent a closing
//! credit. Only the edges are trimmed. A pause inside the span is kept as is,
//! so a sentence with a hesitation in the middle reaches the decoder whole.
//!
//! Two detectors, from cheapest to most selective: a per-frame energy rule
//! that rejects silence, then the bundled Silero model, which also rejects
//! room tone and noise. Without the model the energy rule decides alone.

use std::borrow::Cow;
use std::ops::Range;

use super::batch_windows::{NORMAL_VOICE_RMS, SAMPLE_RATE, SILENCE_FRAME_RMS, pcm_rms};
use crate::filter::{SharedVadEngine, load_vad_engine, resolve_vad_model_path, speech_span};

/// 20 ms frames: short enough that a brief word is not averaged away by the
/// silence around it, which is what a whole-window RMS does.
const FRAME_SAMPLES: usize = SAMPLE_RATE as usize / 50;

/// A window holds speech only if at least one frame reaches both levels
/// (about -60 dBFS RMS and -50 dBFS peak). Digital silence and a muted or
/// noise-gated input stay below; the quietest usable speech is well above.
pub(super) const SPEECH_FRAME_RMS: f32 = 1e-3;
const SPEECH_FRAME_PEAK: f32 = 3e-3;

/// Edge frames more than 26 dB below the loudest frame are trimmed. The
/// floor is clamped between the speech level above and the level the window
/// cutter already calls a silent frame, so a quiet speaker is not trimmed
/// against their own soft syllables.
const EDGE_RELATIVE_FLOOR: f32 = 0.05;

/// Audio kept on each side of the detected span (300 ms), so a soft onset or
/// a fading last syllable is not clipped.
const EDGE_PAD_SAMPLES: usize = SAMPLE_RATE as usize * 3 / 10;

/// Below half a second Silero has too little context to be trusted with a
/// "no speech" verdict, and a short remainder must still be decoded
/// (SOU-075): the energy rule decides alone.
const MIN_VAD_SAMPLES: usize = SAMPLE_RATE as usize / 2;

/// What a breath raised to a normal level can pass for: a sound shorter than
/// this, padding included, and more than 12 dB below the voice it follows.
/// Measured on 693 sounds, at the level of a normal voice and down to 28 dB
/// lower: breath and room tone after the last word stay under 0.22 of the
/// voice before them, faint last words above 0.30.
const MAX_BREATH_SAMPLES: usize = SAMPLE_RATE as usize * 3 / 2;
const MIN_WORD_TO_VOICE: f32 = 0.25;

/// Finds the span to decode in a window. Owns its Silero session, apart from
/// the one gating the live stream: each window is scored from a fresh
/// recurrent state, which must not disturb the stream's.
#[derive(Default)]
pub(super) struct SpeechDetector {
    vad_level: VadLevel,
    vad: Option<SharedVadEngine>,
}

/// Level at which Silero hears a window. Its score depends on it: a quiet voice
/// can pass for silence.
#[derive(Clone, Copy, Default)]
enum VadLevel {
    #[default]
    AsCaptured,
    /// A quiet window is raised until its loudest frame is that of a normal
    /// voice.
    Normal,
}

impl VadLevel {
    fn apply(self, window: &[f32]) -> Cow<'_, [f32]> {
        match self {
            Self::AsCaptured => Cow::Borrowed(window),
            Self::Normal => raised(window, loudest_frame(window)),
        }
    }
}

impl SpeechDetector {
    pub fn for_whisper() -> Self {
        Self::load(VadLevel::AsCaptured)
    }

    pub fn for_parakeet() -> Self {
        Self::load(VadLevel::Normal)
    }

    pub fn for_cohere() -> Self {
        Self::load(VadLevel::Normal)
    }

    /// Load the bundled Silero model. Building the session costs a few
    /// hundred milliseconds, so this belongs next to the model load, not to a
    /// session start. Without the model the detector is energy-only.
    fn load(vad_level: VadLevel) -> Self {
        let vad = resolve_vad_model_path().and_then(|path| {
            load_vad_engine(&path)
                .inspect_err(|error| {
                    tracing::warn!(%error, "Window speech detector falls back to energy only");
                })
                .ok()
        });
        Self { vad_level, vad }
    }

    /// Sample range of `window` to decode, `None` when it holds no speech.
    /// Silero frames are scored at the stream gate's threshold (0.3), then
    /// 300 ms are kept on each side of the first and last speech frame.
    pub fn speech_span(&self, window: &[f32]) -> Option<Range<usize>> {
        self.span_of(window, &self.vad_level.apply(window))
    }

    /// Like `speech_span`, for a window that follows a voice whose loudest
    /// frame is `voice_rms`, 0 when nothing was said yet. A short sound far
    /// below that voice is raised no more than the voice itself, so that a
    /// breath after the last word is not heard as a word.
    pub fn speech_span_after(&self, window: &[f32], voice_rms: f32) -> Option<Range<usize>> {
        let span = self.speech_span(window)?;
        if span.len() >= MAX_BREATH_SAMPLES
            || loudest_frame(window) >= voice_rms * MIN_WORD_TO_VOICE
        {
            return Some(span);
        }
        self.span_of(window, &raised(window, voice_rms))
    }

    /// The span of `window` when Silero hears it as `heard`.
    fn span_of(&self, window: &[f32], heard: &[f32]) -> Option<Range<usize>> {
        let energy = energy_span(window)?;
        let Some(vad) = self
            .vad
            .as_ref()
            .filter(|_| window.len() >= MIN_VAD_SAMPLES)
        else {
            return Some(energy);
        };
        match speech_span(vad, heard) {
            Ok(span) => span.map(|span| padded(span, window.len())),
            Err(error) => {
                tracing::warn!(%error, "Window speech detection failed; using energy span");
                Some(energy)
            }
        }
    }

    /// The part of `window` to decode, padded back to `min_samples` with
    /// digital silence, and the time of its first sample inside the window.
    /// `None` when the window holds no speech.
    pub fn speech_audio(&self, window: &[f32], min_samples: usize) -> Option<(Vec<f32>, f64)> {
        let span = self.speech_span(window)?;
        let lead_seconds = span.start as f64 / SAMPLE_RATE as f64;
        let mut audio = window[span].to_vec();
        audio.resize(audio.len().max(min_samples), 0.0);
        Some((audio, lead_seconds))
    }
}

pub(super) fn loudest_frame(window: &[f32]) -> f32 {
    window
        .chunks(FRAME_SAMPLES)
        .map(pcm_rms)
        .fold(0.0, f32::max)
}

/// `window` with the gain that brings `level` to that of a normal voice.
fn raised(window: &[f32], level: f32) -> Cow<'_, [f32]> {
    if level <= 0.0 || level >= NORMAL_VOICE_RMS {
        return Cow::Borrowed(window);
    }
    let gain = NORMAL_VOICE_RMS / level;
    Cow::Owned(window.iter().map(|sample| sample * gain).collect())
}

fn peak(frame: &[f32]) -> f32 {
    frame.iter().fold(0.0, |max, sample| max.max(sample.abs()))
}

fn padded(span: Range<usize>, len: usize) -> Range<usize> {
    span.start.saturating_sub(EDGE_PAD_SAMPLES)..(span.end + EDGE_PAD_SAMPLES).min(len)
}

/// Sample range worth decoding, or `None` when no frame of `pcm` reaches the
/// speech level. Zero padding never changes the verdict.
fn energy_span(pcm: &[f32]) -> Option<Range<usize>> {
    let levels: Vec<f32> = pcm.chunks(FRAME_SAMPLES).map(pcm_rms).collect();
    let has_speech = pcm
        .chunks(FRAME_SAMPLES)
        .zip(&levels)
        .any(|(frame, rms)| *rms >= SPEECH_FRAME_RMS && peak(frame) >= SPEECH_FRAME_PEAK);
    if !has_speech {
        return None;
    }
    let loudest = levels.iter().copied().fold(0.0, f32::max);
    let floor = (loudest * EDGE_RELATIVE_FLOOR).clamp(SPEECH_FRAME_RMS, SILENCE_FRAME_RMS);
    let first = levels.iter().position(|rms| *rms >= floor)?;
    let last = levels.iter().rposition(|rms| *rms >= floor)?;
    Some(padded(
        first * FRAME_SAMPLES..((last + 1) * FRAME_SAMPLES).min(pcm.len()),
        pcm.len(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(seconds: f64) -> usize {
        (seconds * SAMPLE_RATE as f64).round() as usize
    }

    fn tone(seconds: f64, amplitude: f32) -> Vec<f32> {
        (0..samples(seconds))
            .map(|i| (i as f32 * 0.05).sin() * amplitude)
            .collect()
    }

    /// Deterministic wideband noise with the given peak amplitude.
    fn room_tone(seconds: f64, amplitude: f32) -> Vec<f32> {
        let mut state = 0x2545_f491_u32;
        (0..samples(seconds))
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state as f32 / u32::MAX as f32 * 2.0 - 1.0) * amplitude
            })
            .collect()
    }

    fn seconds(span: &Range<usize>) -> (f64, f64) {
        (
            span.start as f64 / SAMPLE_RATE as f64,
            span.end as f64 / SAMPLE_RATE as f64,
        )
    }

    #[test]
    fn digital_silence_has_no_span() {
        assert_eq!(energy_span(&vec![0.0; samples(1.0)]), None);
        assert_eq!(energy_span(&[]), None);
    }

    #[test]
    fn faint_noise_floor_has_no_span() {
        let noise = room_tone(4.0, 1e-3);
        assert!(pcm_rms(&noise) < SPEECH_FRAME_RMS);
        assert_eq!(energy_span(&noise), None);
    }

    #[test]
    fn short_quiet_tail_survives_whatever_the_zero_padding() {
        // 50 ms of quiet speech: a whole-window RMS drops it once the tail
        // is padded to one second, a per-frame level does not.
        let tail = tone(0.05, 0.005);
        let mut padded_tail = tail.clone();
        padded_tail.resize(samples(1.0), 0.0);
        assert!(pcm_rms(&padded_tail) < SPEECH_FRAME_RMS);
        assert_eq!(energy_span(&tail), Some(0..tail.len()));
        let span = energy_span(&padded_tail).unwrap();
        assert_eq!(span.start, 0);
        assert!(span.end >= tail.len());
    }

    #[test]
    fn trailing_and_leading_room_tone_are_trimmed_with_a_pad() {
        let mut window = room_tone(1.5, 0.004);
        window.extend(tone(2.0, 0.3));
        window.extend(room_tone(2.5, 0.004));
        let (start, end) = seconds(&energy_span(&window).unwrap());
        assert!((1.15..=1.21).contains(&start), "start {start}");
        assert!((3.79..=3.85).contains(&end), "end {end}");
    }

    #[test]
    fn pause_inside_the_sentence_is_kept() {
        let mut window = tone(1.0, 0.3);
        window.extend(room_tone(0.8, 0.004));
        window.extend(tone(1.0, 0.3));
        window.extend(room_tone(2.0, 0.004));
        let (start, end) = seconds(&energy_span(&window).unwrap());
        assert_eq!(start, 0.0);
        assert!((3.09..=3.15).contains(&end), "end {end}");
    }

    #[test]
    fn soft_last_syllable_is_inside_the_span() {
        let mut window = tone(2.0, 0.3);
        window.extend(tone(0.4, 0.02));
        window.extend(room_tone(2.0, 0.004));
        let (_, end) = seconds(&energy_span(&window).unwrap());
        assert!(end >= 2.4 + 0.29, "end {end}");
    }

    #[test]
    fn quiet_speaker_is_not_trimmed_to_nothing() {
        let mut window = tone(2.0, 0.006);
        window.extend(vec![0.0; samples(2.0)]);
        let (start, end) = seconds(&energy_span(&window).unwrap());
        assert_eq!(start, 0.0);
        assert!((2.29..=2.33).contains(&end), "end {end}");
    }

    #[test]
    fn window_of_speech_only_is_returned_whole() {
        let window = tone(4.0, 0.3);
        assert_eq!(energy_span(&window), Some(0..window.len()));
    }

    #[test]
    fn detector_without_a_model_follows_the_energy_rule() {
        let detector = SpeechDetector::default();
        assert_eq!(detector.speech_span(&vec![0.0; samples(1.0)]), None);
        let mut window = tone(2.0, 0.3);
        window.extend(room_tone(2.0, 0.004));
        assert_eq!(detector.speech_span(&window), energy_span(&window));
    }

    fn silero_detector(load: fn() -> SpeechDetector) -> Option<SpeechDetector> {
        if resolve_vad_model_path().is_none()
            || crate::ort_runtime::resolve_resource("libonnxruntime.dylib").is_none()
        {
            eprintln!("skipping: bundled Silero model or ONNX Runtime not found");
            return None;
        }
        crate::ort_runtime::ensure_ort_initialized_for_test();
        let detector = load();
        assert!(
            detector.vad.is_some(),
            "bundled Silero model failed to load"
        );
        Some(detector)
    }

    fn fixture(name: &str) -> Vec<f32> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/audio")
            .join(name);
        let mut reader = hound::WavReader::open(path).unwrap();
        assert_eq!(reader.spec().sample_rate, SAMPLE_RATE);
        assert_eq!(reader.spec().channels, 1);
        reader
            .samples::<i16>()
            .map(|sample| sample.unwrap() as f32 / 32768.0)
            .collect()
    }

    #[test]
    fn silero_rejects_a_window_of_noise_the_energy_rule_accepts() {
        let Some(detector) = silero_detector(SpeechDetector::for_whisper) else {
            return;
        };
        for window in [room_tone(4.0, 0.02), fixture("sou-274/washing-machine.wav")] {
            assert!(energy_span(&window).is_some());
            assert_eq!(detector.speech_span(&window), None);
        }
    }

    #[test]
    fn silero_trims_room_tone_around_spoken_audio() {
        let Some(detector) = silero_detector(SpeechDetector::for_whisper) else {
            return;
        };
        let speech = fixture("sou-030/hesitation-a-gap0100ms.wav");
        let spoken = seconds(&detector.speech_span(&speech).unwrap());
        let mut window = room_tone(1.5, 0.004);
        window.extend(&speech);
        window.extend(room_tone(2.5, 0.004));
        let (start, end) = seconds(&detector.speech_span(&window).unwrap());
        assert!(
            (start - (1.5 + spoken.0)).abs() <= 0.2,
            "start {start}, speech alone starts at {}",
            spoken.0
        );
        assert!(
            (end - (1.5 + spoken.1)).abs() <= 0.2,
            "end {end}, speech alone ends at {}",
            spoken.1
        );
        assert!(end <= 1.5 + speech.len() as f64 / SAMPLE_RATE as f64 + 0.35);
    }

    #[test]
    fn silero_keeps_a_one_second_hesitation_inside_the_span() {
        let Some(detector) = silero_detector(SpeechDetector::for_whisper) else {
            return;
        };
        let speech = fixture("sou-030/hesitation-a-gap1000ms.wav");
        let without_gap = fixture("sou-030/hesitation-a-gap0100ms.wav");
        let (start, end) = seconds(&detector.speech_span(&speech).unwrap());
        let reference = seconds(&detector.speech_span(&without_gap).unwrap());
        let spoken = (end - start) - (reference.1 - reference.0);
        assert!(
            (0.7..=1.1).contains(&spoken),
            "the 0.9 s of added pause must stay inside the span, got {spoken}"
        );
    }

    fn voice_in_room_tone() -> Vec<f32> {
        fixture("sou-030/hesitation-a-gap0100ms.wav")
            .iter()
            .zip(room_tone(10.0, 0.12))
            .map(|(voice, noise)| voice + noise)
            .collect()
    }

    /// Whisper's detector scores the captured samples, never a raised copy.
    #[test]
    fn whisper_detector_hears_a_quiet_window_as_captured() {
        let Some(detector) = silero_detector(SpeechDetector::for_whisper) else {
            return;
        };
        let vad = detector.vad.as_ref().unwrap();
        let normal = voice_in_room_tone();
        for gain in [1.0, 0.05, 0.02] {
            let window: Vec<f32> = normal.iter().map(|sample| sample * gain).collect();
            let captured = speech_span(vad, &window).unwrap();
            assert_eq!(
                detector.speech_span(&window),
                captured.map(|span| padded(span, window.len())),
                "gain {gain}"
            );
        }
    }

    #[test]
    fn silero_keeps_of_a_quiet_voice_all_it_keeps_of_a_normal_one() {
        for load in [SpeechDetector::for_parakeet, SpeechDetector::for_cohere] {
            let Some(detector) = silero_detector(load) else {
                return;
            };
            let normal = voice_in_room_tone();
            let reference = seconds(&detector.speech_span(&normal).unwrap());
            for gain in [0.05, 0.02] {
                let quiet: Vec<f32> = normal.iter().map(|sample| sample * gain).collect();
                let span = detector.speech_span(&quiet);
                let (start, end) =
                    seconds(&span.unwrap_or_else(|| panic!("gain {gain}: no speech")));
                assert!(start <= reference.0 + 0.1, "gain {gain}: start {start}");
                assert!(end >= reference.1 - 0.1, "gain {gain}: end {end}");
            }
        }
    }

    /// A short sound that only a raised level lets Silero hear is a breath when
    /// it is far below the voice before it, a word otherwise. A whole sentence
    /// is always kept: someone else can be further from the microphone.
    #[test]
    fn a_faint_sound_after_a_voice_is_judged_at_the_level_of_that_voice() {
        let Some(detector) = silero_detector(SpeechDetector::for_cohere) else {
            return;
        };
        let sentence: Vec<f32> = fixture("sou-030/hesitation-a-gap0100ms.wav")
            .iter()
            .map(|sample| sample * 0.02)
            .collect();
        let mut word = sentence[72_000..78_400].to_vec();
        word.resize(samples(1.0), 0.0);
        let as_captured = SpeechDetector::for_whisper();
        assert_eq!(as_captured.speech_span(&word), None);

        let raised = detector.speech_span(&word);
        assert!(
            raised
                .as_ref()
                .is_some_and(|s| s.len() < MAX_BREATH_SAMPLES)
        );
        let level = loudest_frame(&word);
        for voice in [0.0, level, level * 3.0] {
            assert_eq!(detector.speech_span_after(&word, voice), raised, "{voice}");
        }
        assert_eq!(detector.speech_span_after(&word, NORMAL_VOICE_RMS), None);
        assert!(
            detector
                .speech_span_after(&sentence, NORMAL_VOICE_RMS * 4.0)
                .is_some()
        );
    }

    #[test]
    fn silero_still_rejects_faint_noise() {
        let Some(detector) = silero_detector(SpeechDetector::for_parakeet) else {
            return;
        };
        let machine = fixture("sou-274/washing-machine.wav");
        for gain in [0.02, 0.05, 0.1] {
            let faint: Vec<f32> = machine.iter().map(|sample| sample * gain).collect();
            for window in [faint, room_tone(4.0, 0.2 * gain)] {
                assert!(energy_span(&window).is_some(), "gain {gain}");
                assert_eq!(detector.speech_span(&window), None, "gain {gain}");
            }
        }
    }

    #[test]
    fn silero_leaves_a_short_remainder_to_the_energy_rule() {
        let Some(detector) = silero_detector(SpeechDetector::for_whisper) else {
            return;
        };
        let tail = tone(0.3, 0.01);
        assert_eq!(detector.speech_span(&tail), Some(0..tail.len()));
    }
}
