//! Locates the speech inside one batch window before inference.
//!
//! Windows are cut on a silence gap, so a window is typically speech followed
//! by room tone: the input on which Whisper-family decoders invent a closing
//! credit. Only the edges are trimmed. A pause inside the span is kept as is,
//! so a sentence with a hesitation in the middle reaches the decoder whole.

use std::ops::Range;

use super::batch_windows::{SAMPLE_RATE, SILENCE_FRAME_RMS, pcm_rms};

/// 20 ms frames: short enough that a brief word is not averaged away by the
/// silence around it, which is what a whole-window RMS does.
const FRAME_SAMPLES: usize = SAMPLE_RATE as usize / 50;

/// A window holds speech only if at least one frame reaches both levels
/// (about -60 dBFS RMS and -50 dBFS peak). Digital silence and a muted or
/// noise-gated input stay below; the quietest usable speech is well above.
const SPEECH_FRAME_RMS: f32 = 1e-3;
const SPEECH_FRAME_PEAK: f32 = 3e-3;

/// Edge frames more than 26 dB below the loudest frame are trimmed. The
/// floor is clamped between the speech level above and the level the window
/// cutter already calls a silent frame, so a quiet speaker is not trimmed
/// against their own soft syllables.
const EDGE_RELATIVE_FLOOR: f32 = 0.05;

/// Audio kept on each side of the detected span (300 ms), so a soft onset or
/// a fading last syllable is not clipped.
const EDGE_PAD_SAMPLES: usize = SAMPLE_RATE as usize * 3 / 10;

fn peak(frame: &[f32]) -> f32 {
    frame.iter().fold(0.0, |max, sample| max.max(sample.abs()))
}

fn padded(span: Range<usize>, len: usize) -> Range<usize> {
    span.start.saturating_sub(EDGE_PAD_SAMPLES)..(span.end + EDGE_PAD_SAMPLES).min(len)
}

/// Sample range worth decoding, or `None` when no frame of `pcm` reaches the
/// speech level. Zero padding never changes the verdict.
pub(super) fn energy_span(pcm: &[f32]) -> Option<Range<usize>> {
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
}
