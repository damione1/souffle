//! GigaAM-v4 RNN-T streaming via ONNX Runtime with 640 ms of future context.

use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::Tensor;
use realfft::num_complex::Complex;
use realfft::{RealFftPlanner, RealToComplex};
use tracing::info;

use super::speech_window::SpeechDetector;
use super::{
    AudioInputRequirements, EngineError, SilenceHandling, Speaker, TranscriptionEngine,
    TranscriptionSegment, collapse_whitespace,
};

pub const SAMPLE_RATE: u32 = 16_000;
// Feed audio every 160 ms so the overlapping FFT window does not delay a full step.
pub const CHUNK_SAMPLES: usize = 2_560;

const N_FFT: usize = 320;
const HOP: usize = 160;
const N_MELS: usize = 64;
const N_FREQS: usize = N_FFT / 2 + 1;
const SUBSAMPLING: usize = 4;
const CONTEXT_FRAMES: usize = 16;
const MEL_FRAMES_PER_STEP: usize = CONTEXT_FRAMES * SUBSAMPLING;
const STEP_SAMPLES: usize = MEL_FRAMES_PER_STEP * HOP;
const ENCODER_DIM: usize = 768;
const DECODER_HIDDEN: usize = 320;
const MAX_SYMBOLS_PER_FRAME: usize = 10;
const VOCAB_SIZE: usize = 1024;
const CACHE_COUNT: usize = 54;
const FRAME_SECONDS: f64 = (HOP * SUBSAMPLING) as f64 / SAMPLE_RATE as f64;

const FRONT_SHAPES: [[usize; 4]; 4] = [
    [1, 1, 2, 64],
    [1, 16, 1, 64],
    [1, 32, 1, 31],
    [1, 64, 2, 15],
];

fn cache_shape(index: usize) -> [usize; 3] {
    if (16..38).contains(&index) {
        return [1, 16, 1024];
    }
    let offset = if index < 16 {
        index % 4
    } else {
        (index - 38) % 4
    };
    if offset == 3 {
        [1, 768, 2]
    } else {
        [1, 32, 768]
    }
}

fn ort_error(error: impl std::fmt::Display) -> EngineError {
    EngineError::InferenceError(format!("GigaAM ONNX: {error}"))
}

fn extract_f32(
    outputs: &ort::session::SessionOutputs<'_>,
    name: &str,
) -> Result<Vec<f32>, EngineError> {
    let value = outputs
        .get(name)
        .ok_or_else(|| EngineError::InferenceError(format!("GigaAM output '{name}' missing")))?;
    let (_, data) = value.try_extract_tensor::<f32>().map_err(ort_error)?;
    Ok(data.to_vec())
}

fn extract_i64(
    outputs: &ort::session::SessionOutputs<'_>,
    name: &str,
) -> Result<Vec<i64>, EngineError> {
    let value = outputs
        .get(name)
        .ok_or_else(|| EngineError::InferenceError(format!("GigaAM output '{name}' missing")))?;
    let (_, data) = value.try_extract_tensor::<i64>().map_err(ort_error)?;
    Ok(data.to_vec())
}

fn load_pieces(path: &Path) -> Result<Vec<String>, EngineError> {
    let raw = std::fs::read_to_string(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            EngineError::ModelNotFound(path.to_owned())
        } else {
            EngineError::LoadError(format!("GigaAM {}: {error}", path.display()))
        }
    })?;
    let pieces: Vec<String> = raw.lines().map(str::to_string).collect();
    if pieces.len() != VOCAB_SIZE {
        return Err(EngineError::LoadError(format!(
            "GigaAM pieces.txt has {} pieces, expected {VOCAB_SIZE}",
            pieces.len()
        )));
    }
    Ok(pieces)
}

fn validate_graph(
    session: &Session,
    name: &str,
    inputs: &[String],
    outputs: &[String],
) -> Result<(), EngineError> {
    let actual_inputs: Vec<&str> = session
        .inputs()
        .iter()
        .map(|outlet| outlet.name())
        .collect();
    let actual_outputs: Vec<&str> = session
        .outputs()
        .iter()
        .map(|outlet| outlet.name())
        .collect();
    for (expected, actual, label) in [
        (inputs, &actual_inputs, "input"),
        (outputs, &actual_outputs, "output"),
    ] {
        if expected.len() != actual.len() {
            return Err(EngineError::LoadError(format!(
                "GigaAM {name}.onnx has {} {label}s, expected {}",
                actual.len(),
                expected.len()
            )));
        }
        for want in expected {
            if !actual.iter().any(|got| got == want) {
                return Err(EngineError::LoadError(format!(
                    "GigaAM {name}.onnx is missing {label} '{want}'"
                )));
            }
        }
    }
    Ok(())
}

fn hz_to_mel(freq: f64) -> f64 {
    2595.0 * (1.0 + freq / 700.0).log10()
}

fn mel_to_hz(mel: f64) -> f64 {
    700.0 * (10f64.powf(mel / 2595.0) - 1.0)
}

fn mel_filters() -> Vec<f32> {
    let m_min = hz_to_mel(0.0);
    let m_max = hz_to_mel(8_000.0);
    let mel_points: Vec<f64> = (0..N_MELS + 2)
        .map(|i| m_min + (m_max - m_min) * i as f64 / (N_MELS + 1) as f64)
        .collect();
    let hz_points: Vec<f64> = mel_points.into_iter().map(mel_to_hz).collect();
    let mut filters = vec![0.0f32; N_FREQS * N_MELS];
    for (bin, row) in filters.as_chunks_mut::<N_MELS>().0.iter_mut().enumerate() {
        let freq = 8_000.0 * bin as f64 / (N_FREQS - 1) as f64;
        for (m, value) in row.iter_mut().enumerate() {
            let left = hz_points[m];
            let center = hz_points[m + 1];
            let right = hz_points[m + 2];
            let up = (freq - left) / (center - left);
            let down = (right - freq) / (right - center);
            *value = up.min(down).max(0.0) as f32;
        }
    }
    filters
}

fn hann_window() -> Vec<f32> {
    (0..N_FFT)
        .map(|n| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * n as f32 / N_FFT as f32).cos())
        .collect()
}

fn mel_frame_count(samples: usize) -> usize {
    if samples < N_FFT {
        0
    } else {
        (samples - N_FFT) / HOP + 1
    }
}

/// The model expects HTK mel filters and the natural log of clamped power.
struct MelFrontend {
    plan: Arc<dyn RealToComplex<f32>>,
    window: Vec<f32>,
    filters: Vec<f32>,
    input: Vec<f32>,
    spectrum: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
}

impl MelFrontend {
    fn new() -> Self {
        let plan = RealFftPlanner::<f32>::new().plan_fft_forward(N_FFT);
        let input = plan.make_input_vec();
        let spectrum = plan.make_output_vec();
        let scratch = plan.make_scratch_vec();
        Self {
            plan,
            window: hann_window(),
            filters: mel_filters(),
            input,
            spectrum,
            scratch,
        }
    }

    fn compute(&mut self, audio: &[f32], frames: usize, out: &mut Vec<f32>) {
        for frame in 0..frames {
            let start = frame * HOP;
            for (i, (sample, window)) in audio[start..start + N_FFT]
                .iter()
                .zip(&self.window)
                .enumerate()
            {
                self.input[i] = sample * window;
            }
            self.plan
                .process_with_scratch(&mut self.input, &mut self.spectrum, &mut self.scratch)
                .expect("FFT length matches plan");
            for m in 0..N_MELS {
                let mut energy = 0.0f32;
                for (bin, coeff) in self.spectrum.iter().enumerate() {
                    let power = coeff.re * coeff.re + coeff.im * coeff.im;
                    energy += power * self.filters[bin * N_MELS + m];
                }
                out.push(energy.clamp(1e-9, 1e9).ln());
            }
        }
    }
}

struct PendingWord {
    text: String,
    start_time: f64,
    end_time: f64,
}

struct Lane {
    front: Vec<Vec<f32>>,
    caches: Vec<Vec<f32>>,
    position: i64,
    cache_valid: i64,
    last_label: i64,
    hidden: Vec<f32>,
    cell: Vec<f32>,
    prediction: Option<Vec<f32>>,
    word: Option<PendingWord>,
}

impl Lane {
    fn new(blank: i64) -> Self {
        Self {
            front: FRONT_SHAPES
                .iter()
                .map(|shape| vec![0.0; shape.iter().product()])
                .collect(),
            caches: (0..CACHE_COUNT)
                .map(|i| vec![0.0; cache_shape(i).iter().product()])
                .collect(),
            position: 0,
            cache_valid: 0,
            last_label: blank,
            hidden: vec![0.0; DECODER_HIDDEN],
            cell: vec![0.0; DECODER_HIDDEN],
            prediction: None,
            word: None,
        }
    }
}

#[derive(Default)]
struct AudioBuffer {
    samples: [Vec<f32>; 2],
    /// The block before `samples`, to tell whether the tail follows speech.
    previous: [Vec<f32>; 2],
    offset: u64,
}

impl AudioBuffer {
    fn append(&mut self, me: &[f32], them: Option<&[f32]>) {
        self.samples[0].extend_from_slice(me);
        if let Some(them) = them {
            self.samples[1].extend_from_slice(them);
            let len = self.samples[0].len().max(self.samples[1].len());
            for lane in &mut self.samples {
                lane.resize(len, 0.0);
            }
        }
    }

    fn advance(&mut self, count: usize) {
        self.offset += count as u64;
        for (lane, previous) in self.samples.iter_mut().zip(&mut self.previous) {
            previous.clear();
            previous.extend(lane.drain(..count.min(lane.len())));
        }
    }

    fn reset(&mut self, preserve_timeline: bool) {
        self.advance(self.samples[0].len());
        self.previous = Default::default();
        if !preserve_timeline {
            self.offset = 0;
        }
    }
}

struct Model {
    frontend: Session,
    step: Session,
    decoder: Session,
    joint: Session,
    pieces: Vec<String>,
}

struct Loaded {
    model: Model,
    mel: MelFrontend,
    detector: SpeechDetector,
    lanes: [Lane; 2],
    audio: AudioBuffer,
    buffered_only: bool,
    retract_previews: bool,
    /// Words decoded before a failure, published by the next successful call.
    recovered: Vec<TranscriptionSegment>,
}

fn push_segment(
    segments: &mut Vec<TranscriptionSegment>,
    text: String,
    start_time: f64,
    end_time: f64,
    is_final: bool,
    speaker: Option<Speaker>,
) {
    segments.push(TranscriptionSegment {
        text,
        start_time,
        end_time,
        is_final,
        language: None,
        confidence: None,
        speaker,
    });
}

fn finish_word(
    lane: &mut Lane,
    speaker: Option<Speaker>,
    segments: &mut Vec<TranscriptionSegment>,
) {
    if let Some(word) = lane.word.take() {
        push_segment(
            segments,
            word.text,
            word.start_time,
            word.end_time,
            true,
            speaker,
        );
    }
}

fn push_token(
    pieces: &[String],
    lane: &mut Lane,
    token: usize,
    frame: Range<f64>,
    speaker: Option<Speaker>,
    segments: &mut Vec<TranscriptionSegment>,
) -> Result<(), EngineError> {
    let piece = pieces.get(token).ok_or_else(|| {
        EngineError::InferenceError(format!("GigaAM token {token} outside vocabulary"))
    })?;
    if piece == "<unk>" {
        return Ok(());
    }
    if piece.starts_with('▁') || piece == " " {
        finish_word(lane, speaker, segments);
    }
    let text = piece.strip_prefix('▁').unwrap_or(piece);
    if text.is_empty() || text == " " {
        return Ok(());
    }
    let word = lane.word.get_or_insert_with(|| PendingWord {
        text: String::new(),
        start_time: frame.start,
        end_time: frame.end,
    });
    word.text.push_str(text);
    // Punctuation is often decoded after the pause that follows the word.
    if text.contains(char::is_alphanumeric) {
        word.end_time = frame.end;
    }
    push_segment(
        segments,
        word.text.clone(),
        word.start_time,
        word.end_time,
        false,
        speaker,
    );
    Ok(())
}

impl Model {
    fn load(model_path: &Path) -> Result<Self, EngineError> {
        let environment = crate::ort_runtime::environment()
            .map_err(|e| EngineError::LoadError(format!("GigaAM: {e}")))?;
        let pieces = load_pieces(&model_path.join("pieces.txt"))?;
        let open = |name: &str| -> Result<Session, EngineError> {
            let path = model_path.join(name);
            if !path.exists() {
                return Err(EngineError::ModelNotFound(path));
            }
            Session::builder(&environment)
                .map_err(|e| EngineError::LoadError(format!("GigaAM {name}: {e}")))?
                .with_optimization_level(GraphOptimizationLevel::Level3)
                .map_err(|e| EngineError::LoadError(format!("GigaAM {name}: {e}")))?
                .with_intra_threads(4)
                .map_err(|e| EngineError::LoadError(format!("GigaAM {name}: {e}")))?
                .with_inter_threads(1)
                .map_err(|e| EngineError::LoadError(format!("GigaAM {name}: {e}")))?
                .commit_from_file(&path)
                .map_err(|e| EngineError::LoadError(format!("GigaAM {name}: {e}")))
        };
        let names = |values: &[&str]| -> Vec<String> {
            values.iter().map(|value| (*value).to_string()).collect()
        };
        let mut front_inputs = names(&["features", "feature_lengths"]);
        front_inputs.extend((0..FRONT_SHAPES.len()).map(|i| format!("front_{i}")));
        let mut front_outputs = names(&["pre_encoded", "encoded_lengths"]);
        front_outputs.extend((0..FRONT_SHAPES.len()).map(|i| format!("next_front_{i}")));
        let mut step_inputs = names(&[
            "features",
            "feature_lengths",
            "context_frames",
            "position",
            "cache_valid",
        ]);
        step_inputs.extend((0..CACHE_COUNT).map(|i| format!("cache_{i}")));
        let mut step_outputs = names(&[
            "encoded",
            "encoded_lengths",
            "next_position",
            "next_cache_valid",
        ]);
        step_outputs.extend((0..CACHE_COUNT).map(|i| format!("next_cache_{i}")));

        let frontend = open("frontend.onnx")?;
        validate_graph(&frontend, "frontend", &front_inputs, &front_outputs)?;
        let step = open("step.onnx")?;
        validate_graph(&step, "step", &step_inputs, &step_outputs)?;
        let decoder = open("decoder.onnx")?;
        validate_graph(
            &decoder,
            "decoder",
            &names(&["x", "hi", "ci"]),
            &names(&["dec", "ho", "co"]),
        )?;
        let joint = open("joint.onnx")?;
        validate_graph(&joint, "joint", &names(&["enc", "dec"]), &names(&["joint"]))?;
        Ok(Self {
            frontend,
            step,
            decoder,
            joint,
            pieces,
        })
    }

    fn encode_block(
        &mut self,
        lane: &mut Lane,
        block: &[f32],
        frames: usize,
    ) -> Result<(Vec<f32>, usize), EngineError> {
        let padded_frames = frames.div_ceil(MEL_FRAMES_PER_STEP) * MEL_FRAMES_PER_STEP;
        let mut features = vec![0.0f32; N_MELS * padded_frames];
        for frame in 0..frames.min(block.len() / N_MELS) {
            for m in 0..N_MELS {
                features[m * padded_frames + frame] = block[frame * N_MELS + m];
            }
        }
        let mut front_inputs = ort::inputs![
            "features" => Tensor::from_array((vec![1usize, N_MELS, padded_frames], features))
                .map_err(ort_error)?,
            "feature_lengths" => {
                Tensor::from_array(([1usize], vec![frames as i64])).map_err(ort_error)?
            },
        ];
        for (index, shape) in FRONT_SHAPES.iter().enumerate() {
            front_inputs.push((
                format!("front_{index}").into(),
                Tensor::from_array((shape.to_vec(), lane.front[index].clone()))
                    .map_err(ort_error)?
                    .into(),
            ));
        }
        let outputs = self.frontend.run(front_inputs).map_err(ort_error)?;
        let pre_encoded = extract_f32(&outputs, "pre_encoded")?;
        let encoded_lengths = extract_i64(&outputs, "encoded_lengths")?;
        let feature_lengths = encoded_lengths.first().copied().unwrap_or(0).max(0) as usize;
        for (index, state) in lane.front.iter_mut().enumerate() {
            *state = extract_f32(&outputs, &format!("next_front_{index}"))?;
        }

        let total_frames = pre_encoded.len() / ENCODER_DIM;
        let mut inputs = ort::inputs![
            "features" => {
                Tensor::from_array((vec![1usize, total_frames, ENCODER_DIM], pre_encoded))
                    .map_err(ort_error)?
            },
            "feature_lengths" => {
                Tensor::from_array(([1usize], vec![feature_lengths as i64])).map_err(ort_error)?
            },
            "context_frames" => {
                Tensor::from_array(([1usize], vec![CONTEXT_FRAMES as i64])).map_err(ort_error)?
            },
            "position" => Tensor::from_array(([1usize], vec![lane.position])).map_err(ort_error)?,
            "cache_valid" => {
                Tensor::from_array(([1usize], vec![lane.cache_valid])).map_err(ort_error)?
            },
        ];
        for (index, cache) in lane.caches.iter().enumerate() {
            inputs.push((
                format!("cache_{index}").into(),
                Tensor::from_array((cache_shape(index).to_vec(), cache.clone()))
                    .map_err(ort_error)?
                    .into(),
            ));
        }
        let outputs = self.step.run(inputs).map_err(ort_error)?;
        let encoded = extract_f32(&outputs, "encoded")?;
        let encoded_lengths = extract_i64(&outputs, "encoded_lengths")?;
        let valid = encoded_lengths.first().copied().unwrap_or(0).max(0) as usize;
        let next_position = extract_i64(&outputs, "next_position")?;
        let next_cache_valid = extract_i64(&outputs, "next_cache_valid")?;
        if let Some(position) = next_position.first() {
            lane.position = *position;
        }
        if let Some(valid_cache) = next_cache_valid.first() {
            lane.cache_valid = *valid_cache;
        }
        for (index, cache) in lane.caches.iter_mut().enumerate() {
            *cache = extract_f32(&outputs, &format!("next_cache_{index}"))?;
        }
        Ok((encoded, valid))
    }

    fn predict(&mut self, lane: &mut Lane) -> Result<(), EngineError> {
        if lane.prediction.is_some() {
            return Ok(());
        }
        let inputs = ort::inputs![
            "x" => Tensor::from_array(([1usize, 1], vec![lane.last_label])).map_err(ort_error)?,
            "hi" => Tensor::from_array(([1usize, 1, DECODER_HIDDEN], lane.hidden.clone()))
                .map_err(ort_error)?,
            "ci" => {
                Tensor::from_array(([1usize, 1, DECODER_HIDDEN], lane.cell.clone()))
                    .map_err(ort_error)?
            },
        ];
        let outputs = self.decoder.run(inputs).map_err(ort_error)?;
        lane.prediction = Some(extract_f32(&outputs, "dec")?);
        lane.hidden = extract_f32(&outputs, "ho")?;
        lane.cell = extract_f32(&outputs, "co")?;
        Ok(())
    }

    fn joint_token(&mut self, lane: &Lane, frame: &[f32]) -> Result<usize, EngineError> {
        let prediction = lane
            .prediction
            .as_ref()
            .ok_or_else(|| EngineError::InferenceError("GigaAM prediction missing".into()))?;
        let inputs = ort::inputs![
            "enc" => Tensor::from_array(([1usize, ENCODER_DIM, 1], frame.to_vec()))
                .map_err(ort_error)?,
            "dec" => Tensor::from_array(([1usize, DECODER_HIDDEN, 1], prediction.clone()))
                .map_err(ort_error)?,
        ];
        let outputs = self.joint.run(inputs).map_err(ort_error)?;
        let logits = extract_f32(&outputs, "joint")?;
        let mut best = 0usize;
        let mut best_value = f32::NEG_INFINITY;
        for (index, value) in logits.iter().enumerate() {
            if *value > best_value {
                best_value = *value;
                best = index;
            }
        }
        Ok(best)
    }

    fn decode_frames(
        &mut self,
        lane: &mut Lane,
        (encoded, frames): (&[f32], usize),
        span: Range<f64>,
        speaker: Option<Speaker>,
        accept_new_words: bool,
        segments: &mut Vec<TranscriptionSegment>,
    ) -> Result<(), EngineError> {
        let blank = self.pieces.len() as i64;
        let total_frames = encoded.len() / ENCODER_DIM;
        for frame_index in 0..frames {
            let mut frame = vec![0.0f32; ENCODER_DIM];
            for (channel, value) in frame.iter_mut().enumerate() {
                *value = encoded[channel * total_frames + frame_index];
            }
            let mut emitted = 0;
            loop {
                self.predict(lane)?;
                let token = self.joint_token(lane, &frame)?;
                if token as i64 == blank {
                    break;
                }
                if !accept_new_words && self.pieces.get(token).is_some_and(|p| p.starts_with('▁'))
                {
                    return Ok(());
                }
                let start = span.start + frame_index as f64 * FRAME_SECONDS;
                let end = (start + FRAME_SECONDS).min(span.end);
                push_token(&self.pieces, lane, token, start..end, speaker, segments)?;
                lane.last_label = token as i64;
                lane.prediction = None;
                emitted += 1;
                if emitted >= MAX_SYMBOLS_PER_FRAME {
                    break;
                }
            }
        }
        Ok(())
    }
}

impl Loaded {
    fn take_carried(&mut self, dual: bool) -> Vec<TranscriptionSegment> {
        let mut segments = std::mem::take(&mut self.recovered);
        if std::mem::take(&mut self.retract_previews) {
            let time = self.audio.offset as f64 / SAMPLE_RATE as f64;
            for &speaker in speakers(dual) {
                push_segment(&mut segments, String::new(), time, time, false, speaker);
            }
        }
        segments
    }

    fn process(
        &mut self,
        me: &[f32],
        them: Option<&[f32]>,
    ) -> Result<Vec<TranscriptionSegment>, EngineError> {
        self.audio.append(me, them);
        let mut segments = self.take_carried(them.is_some());
        self.buffered_only = true;
        while mel_frame_count(self.audio.samples[0].len()) >= MEL_FRAMES_PER_STEP {
            self.buffered_only = false;
            let result =
                self.decode_block(MEL_FRAMES_PER_STEP, them.is_some(), false, &mut segments);
            // Both lanes consume the same block even if only one inference failed.
            self.audio.advance(STEP_SAMPLES);
            if let Err(error) = result {
                self.keep_decoded_words(them.is_some(), segments);
                self.reset_decoder(true);
                return Err(error);
            }
        }
        Ok(segments)
    }

    /// The model often invents a word ("Okay.", "Да.") when a stream closes
    /// without speech. A closing block after a quiet tail may only finish the
    /// last word, with its punctuation.
    fn decode_block(
        &mut self,
        frames: usize,
        dual: bool,
        closing: bool,
        segments: &mut Vec<TranscriptionSegment>,
    ) -> Result<(), EngineError> {
        let start = self.audio.offset as f64 / SAMPLE_RATE as f64;
        let end =
            (self.audio.offset + self.audio.samples[0].len() as u64) as f64 / SAMPLE_RATE as f64;
        let mut features = Vec::with_capacity(frames * N_MELS);
        for (index, &source) in speakers(dual).iter().enumerate() {
            let lane = &mut self.lanes[index];
            features.clear();
            self.mel
                .compute(&self.audio.samples[index], frames, &mut features);
            let (encoded, valid) = self.model.encode_block(lane, &features, frames)?;
            if valid > frames.div_ceil(SUBSAMPLING) || valid > encoded.len() / ENCODER_DIM {
                return Err(EngineError::InferenceError(format!(
                    "Invalid GigaAM frame count: {valid}"
                )));
            }
            let accept_new_words = !closing || {
                let tail = [
                    self.audio.previous[index].as_slice(),
                    self.audio.samples[index].as_slice(),
                ]
                .concat();
                self.detector.speech_span(&tail).is_some()
            };
            self.model.decode_frames(
                lane,
                (&encoded, valid),
                start..end,
                source,
                accept_new_words,
                segments,
            )?;
        }
        Ok(())
    }

    fn keep_decoded_words(&mut self, dual: bool, mut segments: Vec<TranscriptionSegment>) {
        finish_pending(&mut self.lanes, dual, &mut segments);
        segments.retain(|segment| segment.is_final);
        self.recovered.extend(segments);
    }

    fn reset_decoder(&mut self, retract_previews: bool) {
        self.retract_previews = retract_previews;
        self.lanes = std::array::from_fn(|_| Lane::new(VOCAB_SIZE as i64));
    }
}

fn speakers(dual: bool) -> &'static [Option<Speaker>] {
    if dual {
        &[Some(Speaker::Me), Some(Speaker::Them)]
    } else {
        &[None]
    }
}

fn finish_pending(lanes: &mut [Lane; 2], diarize: bool, segments: &mut Vec<TranscriptionSegment>) {
    for (lane, &source) in lanes.iter_mut().zip(speakers(diarize)) {
        finish_word(lane, source, segments);
    }
}

pub struct GigaAmEngine {
    model: Option<Loaded>,
    diarize: bool,
    salvage: Vec<TranscriptionSegment>,
}

impl Default for GigaAmEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl GigaAmEngine {
    pub fn new() -> Self {
        Self {
            model: None,
            diarize: false,
            salvage: Vec::new(),
        }
    }

    fn reset_lanes(&mut self, preserve_timeline: bool) {
        if let Some(loaded) = self.model.as_mut() {
            if preserve_timeline {
                loaded.keep_decoded_words(self.diarize, Vec::new());
            } else {
                loaded.recovered.clear();
            }
            loaded.audio.reset(preserve_timeline);
            loaded.reset_decoder(preserve_timeline);
        }
    }
}

impl TranscriptionEngine for GigaAmEngine {
    fn silence_handling(&self) -> SilenceHandling {
        SilenceHandling::Continuous
    }

    fn load_model(&mut self, model_path: &Path) -> Result<(), EngineError> {
        info!(path = %model_path.display(), "Loading GigaAM model");
        let model = Model::load(model_path)?;
        let blank = model.pieces.len() as i64;
        self.salvage.clear();
        self.model = Some(Loaded {
            model,
            mel: MelFrontend::new(),
            detector: SpeechDetector::for_parakeet(),
            lanes: [Lane::new(blank), Lane::new(blank)],
            audio: AudioBuffer::default(),
            buffered_only: false,
            retract_previews: false,
            recovered: Vec::new(),
        });
        info!("GigaAM model loaded");
        Ok(())
    }

    fn unload_model(&mut self) -> Result<(), EngineError> {
        self.model = None;
        self.salvage.clear();
        info!("GigaAM model unloaded");
        Ok(())
    }

    fn transcribe(
        &mut self,
        audio: &[f32],
        _language: Option<&str>,
    ) -> Result<Vec<TranscriptionSegment>, EngineError> {
        let loaded = self.model.as_mut().ok_or(EngineError::NotInitialized)?;
        loaded.process(audio, self.diarize.then_some(&[]))
    }

    fn transcribe_dual(
        &mut self,
        me: &[f32],
        them: &[f32],
    ) -> Result<Vec<TranscriptionSegment>, EngineError> {
        let loaded = self.model.as_mut().ok_or(EngineError::NotInitialized)?;
        loaded.process(me, Some(them))
    }

    fn buffered_only(&self) -> bool {
        self.model
            .as_ref()
            .is_some_and(|loaded| loaded.buffered_only)
    }

    fn flush(&mut self) -> Result<Vec<TranscriptionSegment>, EngineError> {
        let loaded = self.model.as_mut().ok_or(EngineError::NotInitialized)?;
        self.salvage.clear();
        let mut segments = loaded.take_carried(self.diarize);
        let frames = mel_frame_count(loaded.audio.samples[0].len());
        let result = if frames > 0 {
            loaded.decode_block(frames, self.diarize, true, &mut segments)
        } else {
            Ok(())
        };
        loaded.audio.reset(true);
        finish_pending(&mut loaded.lanes, self.diarize, &mut segments);
        if let Err(error) = result {
            segments.retain(|segment| segment.is_final);
            self.salvage = segments;
            loaded.reset_decoder(false);
            return Err(error);
        }
        Ok(segments)
    }

    fn salvage_pending_after_flush_error(&mut self) -> Vec<TranscriptionSegment> {
        std::mem::take(&mut self.salvage)
    }

    fn reset_state(&mut self) -> Result<(), EngineError> {
        self.salvage.clear();
        self.reset_lanes(false);
        Ok(())
    }

    fn reset_state_preserving_timeline(&mut self) -> Result<(), EngineError> {
        self.reset_lanes(true);
        Ok(())
    }

    fn supports_diarization(&self) -> bool {
        true
    }

    fn set_diarization(&mut self, enabled: bool) {
        self.diarize = enabled;
    }

    fn audio_requirements(&self) -> AudioInputRequirements {
        super::gigaam_audio_requirements()
    }

    fn normalize_text(&self, text: &str) -> String {
        collapse_whitespace(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_from_ramp() -> Vec<f32> {
        (0..N_FFT as i32)
            .map(|i| (i as f32 * 0.01).sin() * 0.5)
            .collect()
    }

    #[test]
    fn streaming_uses_640ms_steps_with_160ms_input_chunks() {
        let engine = GigaAmEngine::new();
        let reqs = engine.audio_requirements();
        assert_eq!(reqs.sample_rate_hz, 16_000);
        assert_eq!(reqs.channels, 1);
        assert_eq!(reqs.chunk_size_samples, 2_560);
        assert_eq!(STEP_SAMPLES, 10_240);
        assert_eq!(mel_frame_count(STEP_SAMPLES), MEL_FRAMES_PER_STEP - 1);
        assert_eq!(mel_frame_count(STEP_SAMPLES + HOP), MEL_FRAMES_PER_STEP);
    }

    #[test]
    fn transcribe_without_load_returns_error() {
        let mut engine = GigaAmEngine::new();
        assert!(engine.transcribe(&[0.0f32; 16_000], None).is_err());
        assert!(engine.flush().is_err());
    }

    #[test]
    fn reset_without_load_is_ok() {
        let mut engine = GigaAmEngine::new();
        assert!(engine.reset_state().is_ok());
        assert!(engine.reset_state_preserving_timeline().is_ok());
    }

    #[test]
    fn engine_keeps_two_meeting_lanes() {
        let engine = GigaAmEngine::new();
        assert!(engine.supports_diarization());
        assert_eq!(engine.silence_handling(), SilenceHandling::Continuous);
    }

    #[test]
    fn mel_frame_count_matches_window_and_hop() {
        for (samples, expected) in [
            (0, 0),
            (319, 0),
            (320, 1),
            (479, 1),
            (480, 2),
            (639, 2),
            (640, 3),
        ] {
            assert_eq!(mel_frame_count(samples), expected, "samples {samples}");
        }
    }

    #[test]
    fn silence_logs_the_clamp_floor() {
        let mut mel = MelFrontend::new();
        let mut out = Vec::new();
        mel.compute(&[0.0f32; N_FFT], 1, &mut out);
        assert_eq!(out.len(), N_MELS);
        for value in out {
            assert!((value - 1e-9f32.ln()).abs() < 1e-4, "silence {value}");
        }
    }

    #[test]
    fn mel_features_match_the_reference_frontend() {
        let mut mel = MelFrontend::new();
        let mut audio = frame_from_ramp();
        audio.resize(640, 0.0);
        let frames = mel_frame_count(audio.len());
        assert_eq!(frames, 3);
        let mut out = Vec::new();
        mel.compute(&audio, frames, &mut out);
        assert_eq!(out.len(), frames * N_MELS);

        let reference = [
            (5.91779f32, 3.59965f32),
            (7.16165, 4.84351),
            (3.01450, 3.36290),
            (2.77124, 3.11964),
            (-0.83204, 1.52561),
        ];
        for (m, (first, second)) in reference.into_iter().enumerate() {
            let got_first = out[m];
            let got_second = out[N_MELS + m];
            assert!(
                (got_first - first).abs() < 1e-2,
                "mel bin {m} frame 0: {got_first} vs {first}"
            );
            assert!(
                (got_second - second).abs() < 1e-2,
                "mel bin {m} frame 1: {got_second} vs {second}"
            );
        }
        assert!((out[(N_MELS * 2) + 63] - 1e-9f32.ln()).abs() < 1e-4);
    }

    #[test]
    fn word_pieces_split_on_spaces_and_keep_punctuation() {
        let pieces: Vec<String> = ["▁Hello", ",", "▁world", "▁", "all", "▁good", "?", "▁"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let mut lane = Lane::new(pieces.len() as i64);
        let mut segments = Vec::new();
        for (token, time) in [
            (0, 0.4),
            (1, 0.44),
            (2, 0.8),
            (3, 0.84),
            (4, 0.88),
            (5, 1.2),
            (6, 1.24),
            (7, 1.28),
        ] {
            push_token(
                &pieces,
                &mut lane,
                token,
                time..time + FRAME_SECONDS,
                None,
                &mut segments,
            )
            .unwrap();
        }
        let finals: Vec<_> = segments.iter().filter(|s| s.is_final).collect();
        assert_eq!(finals.len(), 4);
        let texts: Vec<_> = finals.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["Hello,", "world", "all", "good?"]);
        assert_eq!(finals[0].start_time, 0.4);
        assert!((finals[0].end_time - 0.44).abs() < 1e-6);
        assert!((finals[1].end_time - 0.84).abs() < 1e-6);
        assert_eq!(finals[2].start_time, 0.88);
        assert_eq!(finals[3].start_time, 1.2);
        let previews: Vec<_> = segments.iter().filter(|s| !s.is_final).collect();
        assert_eq!(previews.last().unwrap().text, "good?");
    }

    #[test]
    fn late_punctuation_does_not_stretch_the_word() {
        let pieces = ["▁last".to_string(), ".".to_string()];
        let mut lane = Lane::new(VOCAB_SIZE as i64);
        let mut segments = Vec::new();
        push_token(&pieces, &mut lane, 0, 1.0..1.04, None, &mut segments).unwrap();
        push_token(&pieces, &mut lane, 1, 19.2..19.24, None, &mut segments).unwrap();
        finish_word(&mut lane, None, &mut segments);
        let word = segments.last().unwrap();
        assert_eq!((word.text.as_str(), word.end_time), ("last.", 1.04));
    }

    #[test]
    fn word_times_exclude_silence_and_stop_at_the_audio_boundary() {
        let pieces = ["▁first".to_string(), "▁last".to_string()];
        let mut lane = Lane::new(VOCAB_SIZE as i64);
        let mut segments = Vec::new();
        push_token(&pieces, &mut lane, 0, 0.4..0.44, None, &mut segments).unwrap();
        push_token(&pieces, &mut lane, 1, 4.0..4.025, None, &mut segments).unwrap();
        finish_word(&mut lane, None, &mut segments);
        let words: Vec<_> = segments.iter().filter(|s| s.is_final).collect();
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].end_time, 0.44);
        assert_eq!(words[1].start_time, 4.0);
        assert_eq!(words[1].end_time, 4.025);
        assert!(lane.word.is_none());
    }

    // The fixture is the text of the lab's example,
    // https://cdn.chatwm.opensmodel.sberdevices.ru/GigaAM/example.wav.
    // GIGAAM_TEST_TEXT gives the text of another 16 kHz sound.
    #[test]
    #[ignore = "requires GigaAM streaming model files; set GIGAAM_TEST_MODEL_DIR and GIGAAM_TEST_WAV"]
    fn transcribes_the_russian_reference_example() {
        let model_dir = std::path::PathBuf::from(
            std::env::var_os("GIGAAM_TEST_MODEL_DIR").expect("GIGAAM_TEST_MODEL_DIR"),
        );
        let wav_path =
            std::path::PathBuf::from(std::env::var_os("GIGAAM_TEST_WAV").expect("GIGAAM_TEST_WAV"));
        let mut reader = hound::WavReader::open(&wav_path).unwrap();
        let spec = reader.spec();
        assert_eq!(
            (spec.channels, spec.sample_rate, spec.bits_per_sample),
            (1, 16_000, 16)
        );
        let pcm: Vec<f32> = reader
            .samples::<i16>()
            .map(|sample| sample.unwrap() as f32 / 32768.0)
            .collect();

        let expected = std::env::var("GIGAAM_TEST_TEXT")
            .unwrap_or_else(|_| include_str!("../../fixtures/gigaam-example.txt").to_string());
        let expected = expected.trim();

        let mut engine = GigaAmEngine::new();
        engine.load_model(&model_dir).unwrap();
        let mut segments = Vec::new();
        for chunk in pcm.chunks(CHUNK_SAMPLES) {
            segments.extend(engine.transcribe(chunk, None).unwrap());
        }
        assert!(
            segments.iter().any(|segment| !segment.is_final),
            "expected live word previews"
        );
        segments.extend(engine.flush().unwrap());
        let finals: Vec<_> = segments.iter().filter(|segment| segment.is_final).collect();
        let mut last_start = 0.0;
        for segment in &finals {
            assert!(
                segment.start_time >= last_start - 1e-6 && segment.end_time >= segment.start_time,
                "word timestamps must not go backwards: {} {:?}",
                segment.text,
                (segment.start_time, segment.end_time)
            );
            assert!(segment.end_time <= pcm.len() as f64 / SAMPLE_RATE as f64);
            last_start = segment.start_time;
        }
        let text: Vec<String> = finals.iter().map(|segment| segment.text.clone()).collect();
        assert_eq!(text.join(" "), expected);

        engine.set_diarization(true);
        engine.reset_state().unwrap();
        let mut dual = Vec::new();
        for chunk in pcm.chunks(STEP_SAMPLES) {
            dual.extend(engine.transcribe_dual(chunk, chunk).unwrap());
        }
        dual.extend(engine.flush().unwrap());
        let lane_starts = |speaker: Speaker| -> Vec<f64> {
            dual.iter()
                .filter(|segment| segment.is_final && segment.speaker == Some(speaker))
                .map(|segment| segment.start_time)
                .collect()
        };
        let starts: Vec<_> = finals.iter().map(|segment| segment.start_time).collect();
        for speaker in [Speaker::Me, Speaker::Them] {
            assert_eq!(lane_starts(speaker), starts);
            let lane_text: Vec<String> = dual
                .iter()
                .filter(|segment| segment.is_final && segment.speaker == Some(speaker))
                .map(|segment| segment.text.clone())
                .collect();
            assert_eq!(lane_text.join(" "), expected, "{speaker:?}");
        }

        engine.reset_state().unwrap();
        let mut them_only = Vec::new();
        for chunk in pcm.chunks(CHUNK_SAMPLES) {
            them_only.extend(engine.transcribe_dual(&[], chunk).unwrap());
        }
        them_only.extend(engine.flush().unwrap());
        assert!(them_only.iter().all(|s| s.speaker == Some(Speaker::Them)));
        let words: Vec<_> = them_only
            .iter()
            .filter(|s| s.is_final)
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(words.join(" "), expected);
    }

    #[test]
    #[ignore = "requires GIGAAM_TEST_MODEL_DIR"]
    fn failed_second_lane_keeps_the_next_block_ready_and_in_sync() {
        let model_dir = std::env::var_os("GIGAAM_TEST_MODEL_DIR").unwrap();
        let mut engine = GigaAmEngine::new();
        engine.load_model(Path::new(&model_dir)).unwrap();
        engine.set_diarization(true);
        let chunk = [0.0; CHUNK_SAMPLES];
        for _ in 0..STEP_SAMPLES / CHUNK_SAMPLES {
            engine.transcribe_dual(&chunk, &chunk).unwrap();
            assert!(engine.buffered_only());
        }
        for step in 1..=3 {
            engine.model.as_mut().unwrap().lanes[1].caches[0].clear();
            assert!(engine.transcribe_dual(&chunk, &chunk).is_err());
            for index in 1..STEP_SAMPLES / CHUNK_SAMPLES {
                let segments = engine.transcribe_dual(&chunk, &chunk).unwrap();
                assert!(engine.buffered_only());
                if index == 1 {
                    assert_eq!(segments.len(), 2);
                    for (segment, &source) in segments.iter().zip(speakers(true)) {
                        assert_eq!(segment.speaker, source);
                        assert!(!segment.is_final && segment.text.is_empty());
                    }
                } else {
                    assert!(segments.is_empty());
                }
            }
            let loaded = engine.model.as_ref().unwrap();
            assert_eq!(loaded.audio.offset, step * STEP_SAMPLES as u64);
            assert!(
                loaded
                    .audio
                    .samples
                    .iter()
                    .all(|lane| lane.len() == STEP_SAMPLES)
            );
            assert!(loaded.lanes.iter().all(|lane| lane.position == 0));
        }
        engine.transcribe_dual(&chunk, &chunk).unwrap();
        assert!(!engine.buffered_only());
        let loaded = engine.model.as_ref().unwrap();
        assert_eq!(loaded.lanes[0].position, loaded.lanes[1].position);
        assert!(loaded.lanes[0].position > 0);
    }

    fn loaded_with_pending_words(diarize: bool) -> GigaAmEngine {
        let model_dir = std::env::var_os("GIGAAM_TEST_MODEL_DIR").unwrap();
        let mut engine = GigaAmEngine::new();
        engine.load_model(Path::new(&model_dir)).unwrap();
        engine.set_diarization(diarize);
        for (lane, text) in engine
            .model
            .as_mut()
            .unwrap()
            .lanes
            .iter_mut()
            .zip(["first", "second"])
        {
            lane.word = Some(PendingWord {
                text: text.into(),
                start_time: 0.0,
                end_time: FRAME_SECONDS,
            });
        }
        engine
    }

    fn final_texts(segments: &[TranscriptionSegment]) -> Vec<&str> {
        segments
            .iter()
            .filter(|segment| segment.is_final)
            .map(|segment| segment.text.as_str())
            .collect()
    }

    #[test]
    #[ignore = "requires GIGAAM_TEST_MODEL_DIR"]
    fn words_decoded_before_a_failed_step_come_with_the_next_call() {
        let mut engine = loaded_with_pending_words(true);
        engine.model.as_mut().unwrap().lanes[1].caches[0].clear();
        let block = [0.0; STEP_SAMPLES + HOP];
        assert!(engine.transcribe_dual(&block, &block).is_err());
        let chunk = [0.0; CHUNK_SAMPLES];
        let next = engine.transcribe_dual(&chunk, &chunk).unwrap();
        assert_eq!(final_texts(&next), ["first", "second"]);
        let after = engine.transcribe_dual(&chunk, &chunk).unwrap();
        assert!(final_texts(&after).is_empty());
    }

    #[test]
    #[ignore = "requires GIGAAM_TEST_MODEL_DIR"]
    fn a_stall_reset_keeps_the_pending_word_and_a_new_session_does_not() {
        let mut engine = loaded_with_pending_words(false);
        engine.reset_state_preserving_timeline().unwrap();
        assert_eq!(final_texts(&engine.flush().unwrap()), ["first"]);
        let mut engine = loaded_with_pending_words(false);
        engine.reset_state_preserving_timeline().unwrap();
        engine.reset_state().unwrap();
        assert!(engine.flush().unwrap().is_empty());
    }

    #[test]
    #[ignore = "requires GIGAAM_TEST_MODEL_DIR"]
    fn failed_flush_recovers_both_words_once() {
        let model_dir = std::env::var_os("GIGAAM_TEST_MODEL_DIR").unwrap();
        let mut engine = GigaAmEngine::new();
        engine.load_model(Path::new(&model_dir)).unwrap();
        engine.set_diarization(true);
        let chunk = [0.0; CHUNK_SAMPLES];
        engine.transcribe_dual(&chunk, &chunk).unwrap();
        let loaded = engine.model.as_mut().unwrap();
        for (lane, text) in loaded.lanes.iter_mut().zip(["first", "second"]) {
            lane.word = Some(PendingWord {
                text: text.into(),
                start_time: 0.0,
                end_time: FRAME_SECONDS,
            });
        }
        loaded.lanes[1].caches[0].clear();
        assert!(engine.flush().is_err());
        let words = engine.salvage_pending_after_flush_error();
        assert_eq!(words.len(), 2);
        assert!(words.iter().all(|word| word.is_final));
        assert_eq!(words[0].speaker, Some(Speaker::Me));
        assert_eq!(words[0].text, "first");
        assert_eq!(words[1].speaker, Some(Speaker::Them));
        assert_eq!(words[1].text, "second");
        assert!(engine.salvage_pending_after_flush_error().is_empty());
    }

    #[test]
    #[ignore = "requires GIGAAM_TEST_MODEL_DIR"]
    fn half_a_minute_of_silence_writes_nothing() {
        let model_dir = std::env::var_os("GIGAAM_TEST_MODEL_DIR").unwrap();
        let mut engine = GigaAmEngine::new();
        engine.load_model(Path::new(&model_dir)).unwrap();
        for dual in [false, true] {
            engine.set_diarization(dual);
            engine.reset_state().unwrap();
            let mut segments = Vec::new();
            for chunk in vec![0.0; 30 * SAMPLE_RATE as usize].chunks(CHUNK_SAMPLES) {
                segments.extend(if dual {
                    engine.transcribe_dual(chunk, chunk).unwrap()
                } else {
                    engine.transcribe(chunk, None).unwrap()
                });
            }
            segments.extend(engine.flush().unwrap());
            assert!(segments.is_empty(), "{segments:?}");
        }
    }

    #[test]
    fn preserving_reset_counts_even_a_partial_window() {
        let mut audio = AudioBuffer::default();
        audio.append(&[0.0; STEP_SAMPLES + 173], None);
        audio.advance(STEP_SAMPLES);
        audio.reset(true);
        assert_eq!(audio.offset, (STEP_SAMPLES + 173) as u64);
        assert!(audio.samples[0].is_empty());
        audio.reset(false);
        assert_eq!(audio.offset, 0);
    }

    #[test]
    fn pieces_file_must_contain_the_streaming_vocabulary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pieces.txt");
        assert!(matches!(
            load_pieces(&path),
            Err(EngineError::ModelNotFound(_))
        ));
        for invalid in [b"a\nb\n".as_slice(), &[0xff]] {
            std::fs::write(&path, invalid).unwrap();
            assert!(matches!(load_pieces(&path), Err(EngineError::LoadError(_))));
        }
        let raw: String = (0..VOCAB_SIZE)
            .map(|i| format!("p{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, raw).unwrap();
        let pieces = load_pieces(&path).unwrap();
        assert_eq!(pieces.len(), VOCAB_SIZE);
    }

    #[test]
    fn unknown_tokens_are_not_surfaced_as_text() {
        let pieces = ["<unk>".to_string(), "▁word".to_string()];
        let mut lane = Lane::new(pieces.len() as i64);
        let mut segments = Vec::new();
        push_token(&pieces, &mut lane, 0, 0.4..0.44, None, &mut segments).unwrap();
        assert!(segments.is_empty());
        assert!(lane.word.is_none());
    }

    #[test]
    fn dual_lanes_pad_each_pair_before_buffering_the_next() {
        let mut audio = AudioBuffer::default();
        audio.append(&[1.0, 2.0, 3.0], Some(&[4.0]));
        audio.append(&[], Some(&[5.0]));
        assert_eq!(audio.samples[0], [1.0, 2.0, 3.0, 0.0]);
        assert_eq!(audio.samples[1], [4.0, 0.0, 0.0, 5.0]);
    }

    #[test]
    fn pending_words_are_salvaged_once_after_flush_error() {
        let mut lanes = [Lane::new(VOCAB_SIZE as i64), Lane::new(VOCAB_SIZE as i64)];
        for lane in &mut lanes {
            lane.word = Some(PendingWord {
                text: "word".into(),
                start_time: 1.0,
                end_time: 1.04,
            });
        }
        let mut salvaged = Vec::new();
        finish_pending(&mut lanes, true, &mut salvaged);
        finish_pending(&mut lanes, true, &mut salvaged);
        assert_eq!(salvaged.len(), 2);
        assert_eq!(salvaged[0].speaker, Some(Speaker::Me));
        assert_eq!(salvaged[1].speaker, Some(Speaker::Them));
        for segment in salvaged {
            assert!(segment.is_final);
            assert_eq!(segment.end_time, 1.04);
        }
        assert!(lanes.iter().all(|lane| lane.word.is_none()));
    }

    #[test]
    fn salvage_after_flush_error_is_consumed_once() {
        let mut engine = GigaAmEngine::new();
        push_segment(&mut engine.salvage, "word".into(), 1.0, 1.0, true, None);
        assert_eq!(engine.salvage_pending_after_flush_error().len(), 1);
        assert!(engine.salvage_pending_after_flush_error().is_empty());
    }

    #[test]
    fn cache_shape_table_matches_the_exported_layout() {
        for index in 0..CACHE_COUNT {
            let shape = cache_shape(index);
            let len: usize = shape.iter().product();
            assert!(len > 0, "cache {index}");
            if (16..38).contains(&index) {
                assert_eq!(shape, [1, 16, 1024]);
            } else if index == 3
                || index == 7
                || index == 11
                || index == 15
                || index == 41
                || index == 45
                || index == 49
                || index == 53
            {
                assert_eq!(shape, [1, 768, 2]);
            } else {
                assert_eq!(shape, [1, 32, 768]);
            }
        }
    }
}
