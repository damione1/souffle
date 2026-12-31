use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, Mutex};

use ort::session::{Session, builder::GraphOptimizationLevel};
use ort::value::Tensor;
use tracing::debug;

use super::{AudioFilter, AudioFilterKind};

/// VAD sample rate: Silero expects 16kHz.
const VAD_SAMPLE_RATE: u32 = 16_000;

/// Frame size: 30ms at 16kHz = 480 samples (Silero v4 native frame).
const VAD_FRAME_SAMPLES: usize = (VAD_SAMPLE_RATE * 30 / 1000) as usize;

/// Speech probability threshold (0.0–1.0).
const SPEECH_THRESHOLD: f32 = 0.3;

/// Hangover frames: keep forwarding audio this many frames after speech ends.
/// At 30ms per frame, 15 frames = 450ms of post-speech tail.
const HANGOVER_FRAMES: u32 = 15;

/// Onset frames: require this many consecutive voice frames to trigger speech.
/// Prevents single-frame noise spikes from being classified as speech.
const ONSET_FRAMES: u32 = 2;

/// Silero's recurrent state: two LSTM layers of 64 units, batch of one.
const STATE_SHAPE: [usize; 3] = [2, 1, 64];
const STATE_LEN: usize = 2 * 64;

/// Silero VAD v4 (file-based ONNX model) with its recurrent state.
pub struct SileroSession {
    session: Session,
    hidden: Vec<f32>,
    cell: Vec<f32>,
}

fn describe(error: impl std::fmt::Display) -> String {
    error.to_string()
}

impl SileroSession {
    fn load(model_path: &Path) -> Result<Self, String> {
        let environment = crate::ort_runtime::environment().map_err(describe)?;
        let session = Session::builder(&environment)
            .map_err(describe)?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(describe)?
            .with_intra_threads(1)
            .map_err(describe)?
            .with_inter_threads(1)
            .map_err(describe)?
            .commit_from_file(model_path)
            .map_err(describe)?;
        Ok(Self {
            session,
            hidden: vec![0.0; STATE_LEN],
            cell: vec![0.0; STATE_LEN],
        })
    }

    /// Speech probability of one frame. Advances the recurrent state.
    fn speech_probability(&mut self, frame: &[f32]) -> Result<f32, String> {
        let outputs = self
            .session
            .run(ort::inputs![
                "input" => Tensor::from_array(([1, frame.len()], frame.to_vec())).map_err(describe)?,
                "sr" => Tensor::from_array(([1usize], vec![i64::from(VAD_SAMPLE_RATE)])).map_err(describe)?,
                "h" => Tensor::from_array((STATE_SHAPE, self.hidden.clone())).map_err(describe)?,
                "c" => Tensor::from_array((STATE_SHAPE, self.cell.clone())).map_err(describe)?,
            ])
            .map_err(describe)?;
        let read = |name: &'static str, len: usize| -> Result<Vec<f32>, String> {
            let (_, data) = outputs
                .get(name)
                .ok_or_else(|| format!("output `{name}` missing"))?
                .try_extract_tensor::<f32>()
                .map_err(describe)?;
            if data.len() == len {
                Ok(data.to_vec())
            } else {
                Err(format!(
                    "output `{name}` holds {} values, expected {len}",
                    data.len()
                ))
            }
        };
        let hidden = read("hn", STATE_LEN)?;
        let cell = read("cn", STATE_LEN)?;
        let probability = read("output", 1)?[0];
        drop(outputs);
        self.hidden = hidden;
        self.cell = cell;
        Ok(probability)
    }

    fn reset(&mut self) {
        self.hidden.fill(0.0);
        self.cell.fill(0.0);
    }
}

/// A loaded Silero ONNX session shared across dictation sessions (SOU-286).
/// Building one costs 190-290 ms (graph load + Level3 optimization), so the
/// engine actor keeps it alive with the transcription model and hands a clone
/// to each session's filter, which resets it before use.
pub type SharedVadEngine = Arc<Mutex<SileroSession>>;

/// Load the Silero ONNX model into a shareable engine, in the process's ONNX
/// Runtime environment (`ort_runtime::environment`).
pub fn load_engine(model_path: &Path) -> Result<SharedVadEngine, String> {
    let engine = SileroSession::load(model_path).map_err(|e| format!("Silero VAD init: {e}"))?;
    Ok(Arc::new(Mutex::new(engine)))
}

/// Sample range from the first to the last frame Silero scores as speech in
/// a 16 kHz buffer, `None` when no frame does. The recurrent state is reset
/// first, so the verdict depends on `pcm` alone.
///
/// The range is bounded by runs of at least [`ONSET_FRAMES`] speech frames,
/// so an isolated click after the last word does not stretch it. When only
/// isolated frames score as speech they bound the range instead: a doubtful
/// buffer is reported as speech, never as silence.
pub fn speech_span(engine: &SharedVadEngine, pcm: &[f32]) -> Result<Option<Range<usize>>, String> {
    let mut vad = engine
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    vad.reset();
    let mut sustained: Option<Range<usize>> = None;
    let mut isolated: Option<Range<usize>> = None;
    let mut run = 0usize;
    for (index, frame) in pcm.chunks(VAD_FRAME_SAMPLES).enumerate() {
        let scored = if frame.len() == VAD_FRAME_SAMPLES {
            vad.speech_probability(frame)
        } else {
            let mut padded = frame.to_vec();
            padded.resize(VAD_FRAME_SAMPLES, 0.0);
            vad.speech_probability(&padded)
        };
        let prob = scored.map_err(|e| format!("Silero VAD compute: {e}"))?;
        if prob < SPEECH_THRESHOLD {
            run = 0;
            continue;
        }
        run += 1;
        let end = ((index + 1) * VAD_FRAME_SAMPLES).min(pcm.len());
        let start = index * VAD_FRAME_SAMPLES;
        isolated = Some(isolated.map_or(start, |span| span.start)..end);
        if run >= ONSET_FRAMES as usize {
            let run_start = (index + 1 - run) * VAD_FRAME_SAMPLES;
            sustained = Some(sustained.map_or(run_start, |span| span.start)..end);
        }
    }
    Ok(sustained.or(isolated))
}

pub struct SileroVadFilter {
    engine: SharedVadEngine,
    source_sample_rate: u32,
    buffer: Vec<f32>,
    hangover_remaining: u32,
    onset_count: u32,
    in_speech: bool,
    failure: Option<String>,
}

impl SileroVadFilter {
    #[cfg(test)]
    pub fn new(model_path: &Path, source_sample_rate: u32) -> Result<Self, String> {
        Ok(Self::from_engine(
            load_engine(model_path)?,
            source_sample_rate,
        ))
    }

    /// Wrap an already-loaded engine, possibly used by an earlier session.
    /// The engine's recurrent state and every gate counter start from zero,
    /// so the segmentation matches a freshly built filter.
    pub fn from_engine(engine: SharedVadEngine, source_sample_rate: u32) -> Self {
        let mut filter = Self {
            engine,
            source_sample_rate,
            buffer: Vec::new(),
            hangover_remaining: 0,
            onset_count: 0,
            in_speech: false,
            failure: None,
        };
        filter.reset();
        filter
    }

    /// Cheap 3:2 decimation from 24kHz to 16kHz (drop every 3rd sample).
    fn decimate_24k_to_16k(samples: &[f32]) -> Vec<f32> {
        samples
            .chunks(3)
            .flat_map(|chunk| {
                if chunk.len() >= 2 {
                    vec![chunk[0], chunk[1]]
                } else {
                    chunk.to_vec()
                }
            })
            .collect()
    }

    fn process_frame(&mut self, frame: &[f32]) -> bool {
        // Only the session's own actor thread touches the engine; the lock is
        // uncontended. A poisoned lock still holds a usable engine.
        let computed = self
            .engine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .speech_probability(frame);
        let is_voice = match computed {
            Ok(probability) => {
                let voice = probability >= SPEECH_THRESHOLD;
                if crate::debug::transcription_debug_enabled() {
                    debug!(
                        probability = format!("{probability:.3}"),
                        speech = voice,
                        "VAD frame"
                    );
                }
                voice
            }
            Err(e) => {
                tracing::warn!("VAD compute error: {e}");
                self.failure = Some(e);
                true // Fail open
            }
        };

        match (self.in_speech, is_voice) {
            // Potential speech start — accumulate onset frames
            (false, true) => {
                self.onset_count += 1;
                if self.onset_count >= ONSET_FRAMES {
                    self.in_speech = true;
                    self.hangover_remaining = HANGOVER_FRAMES;
                    self.onset_count = 0;
                    true
                } else {
                    false
                }
            }
            // Ongoing speech
            (true, true) => {
                self.hangover_remaining = HANGOVER_FRAMES;
                true
            }
            // Speech ended — hangover
            (true, false) => {
                if self.hangover_remaining > 0 {
                    self.hangover_remaining -= 1;
                    true
                } else {
                    self.in_speech = false;
                    false
                }
            }
            // Silence
            (false, false) => {
                self.onset_count = 0;
                false
            }
        }
    }
}

impl AudioFilter for SileroVadFilter {
    fn kind(&self) -> AudioFilterKind {
        AudioFilterKind::SileroVad
    }

    fn process(&mut self, audio: &[f32]) -> bool {
        // Convert to 16kHz if needed
        let samples_16k: Vec<f32>;
        let input = if self.source_sample_rate == VAD_SAMPLE_RATE {
            audio
        } else if self.source_sample_rate == 24_000 {
            samples_16k = Self::decimate_24k_to_16k(audio);
            &samples_16k
        } else {
            audio
        };

        self.buffer.extend_from_slice(input);

        // Process complete Silero frames (480 samples = 30ms at 16kHz).
        // OR-accumulate: a Whisper/Parakeet 5s block must be fed if *any*
        // 30ms frame was speech. Overwriting with the last frame was
        // SOU-067 — 165 of 166 verdicts discarded.
        let already = self.in_speech || self.hangover_remaining > 0;
        let mut frame_speech = false;
        while self.buffer.len() >= VAD_FRAME_SAMPLES {
            let frame: Vec<f32> = self.buffer.drain(..VAD_FRAME_SAMPLES).collect();
            frame_speech |= self.process_frame(&frame);
        }
        block_is_speech(already, [frame_speech])
    }

    /// Full reset: Silero's LSTM state (h/c) plus the gate's buffer,
    /// hangover and onset counters, so a reused engine carries nothing over
    /// from the previous session (SOU-286).
    fn reset(&mut self) {
        self.engine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .reset();
        self.buffer.clear();
        self.hangover_remaining = 0;
        self.onset_count = 0;
        self.in_speech = false;
        self.failure = None;
    }

    fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }
}

/// Reduce per-frame VAD decisions for one engine block: any speech frame
/// (or an already-open hangover) feeds the whole block (SOU-067).
fn block_is_speech(already_in_speech: bool, frame_speech: impl IntoIterator<Item = bool>) -> bool {
    already_in_speech || frame_speech.into_iter().any(|s| s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_block_is_speech_if_any_frame_is() {
        // First 30ms speech, last 30ms silence — overwrite returned silence.
        assert!(block_is_speech(false, [true, false]));
        assert!(block_is_speech(false, [true, false, false]));
        assert!(!block_is_speech(false, [false, false]));
        assert!(block_is_speech(true, [false, false]));
    }

    /// A dictation keeps its audio, and a file is told.
    #[test]
    fn silero_that_breaks_while_running_lets_everything_through_and_says_so() {
        let Some(model_path) = crate::filter::resolve_vad_model_path() else {
            eprintln!("skipping: silero_vad_v4.onnx not found");
            return;
        };
        if crate::ort_runtime::resolve_resource("libonnxruntime.dylib").is_none() {
            eprintln!("skipping: libonnxruntime.dylib not found");
            return;
        }
        crate::ort_runtime::ensure_ort_initialized_for_test();
        let mut filter = SileroVadFilter::new(&model_path, VAD_SAMPLE_RATE).unwrap();
        let silence = [0.0; VAD_FRAME_SAMPLES * ONSET_FRAMES as usize];
        assert!(!filter.process(&silence));
        assert_eq!(filter.failure(), None);

        filter.engine.lock().unwrap().hidden.truncate(1);
        assert!(filter.process(&silence));
        assert!(filter.failure().is_some());
        filter.reset();
        assert_eq!(filter.failure(), None);
    }
}
