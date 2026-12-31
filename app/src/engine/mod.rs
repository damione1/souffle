pub mod apple_speech;
mod batch_session;
pub mod batch_windows;
pub mod cohere;
pub mod gigaam;
mod hallucination;
pub mod kyutai;
pub mod parakeet;
mod speech_window;
pub mod whisper;

#[cfg(any(test, feature = "test-support"))]
pub mod mock;

use std::path::{Path, PathBuf};

use crate::i18n::UiLocale;

pub const KYUTAI_ENGINE_ID: &str = "kyutai";
pub const KYUTAI_MODEL_ID: &str = "stt-1b-en_fr";
pub const KYUTAI_MODEL_2_6B_ID: &str = "stt-2.6b-en";
pub const WHISPER_ENGINE_ID: &str = "whisper";
pub const WHISPER_MODEL_TURBO_ID: &str = "turbo";
pub const WHISPER_MODEL_TURBO_Q5_ID: &str = "turbo-q5";
pub const PARAKEET_ENGINE_ID: &str = "parakeet";
pub const PARAKEET_MODEL_ULTRA_ID: &str = "parakeet-ultra";
pub const PARAKEET_MODEL_TDT_06B_V3_ID: &str = "parakeet-tdt-0.6b-v3";
pub const COHERE_ENGINE_ID: &str = "cohere";
pub const COHERE_MODEL_TRANSCRIBE_2_NANO_ID: &str = "transcribe-2.0-nano";
pub const GIGAAM_ENGINE_ID: &str = "gigaam";
pub const GIGAAM_MODEL_V4_E2E_RNNT_ID: &str = "gigaam-v4-e2e-rnnt";
pub const CANDLE_BACKEND_ID: &str = "candle";
pub const WHISPER_RS_BACKEND_ID: &str = "whisper-rs";
pub const CTRANSLATE2_BACKEND_ID: &str = "ctranslate2";
pub const ORT_BACKEND_ID: &str = "onnx-ort";
pub const APPLE_SPEECH_ENGINE_ID: &str = "apple-speech";
pub const APPLE_SPEECH_MODEL_ID: &str = "system-locale";
pub const APPLE_SPEECH_BACKEND_ID: &str = "speech-analyzer";

/// What the command line and a new profile use when nothing chose a model. A
/// profile that already exists keeps its own model: changing these needs a
/// schema step like `keep_whisper_in_v24`.
pub const DEFAULT_ENGINE_ID: &str = COHERE_ENGINE_ID;
pub const DEFAULT_MODEL_ID: &str = COHERE_MODEL_TRANSCRIBE_2_NANO_ID;
pub const DEFAULT_BACKEND_ID: &str = ORT_BACKEND_ID;

const KYUTAI_1B_CANDLE_ARTIFACT_ID: &str = "hf-candle-stt-1b-en-fr";
const KYUTAI_2_6B_CANDLE_ARTIFACT_ID: &str = "hf-candle-stt-2-6b-en";
const WHISPER_TURBO_GGML_ARTIFACT_ID: &str = "hf-ggml-large-v3-turbo";
const WHISPER_TURBO_Q5_GGML_ARTIFACT_ID: &str = "hf-ggml-large-v3-turbo-q5-0";
const PARAKEET_ULTRA_ONNX_ARTIFACT_ID: &str = "hf-onnx-parakeet-ultra";
const PARAKEET_TDT_06B_V3_ONNX_ARTIFACT_ID: &str = "hf-onnx-parakeet-tdt-0-6b-v3";
const COHERE_TRANSCRIBE_2_NANO_ONNX_ARTIFACT_ID: &str = "hf-onnx-cohere-transcribe-2-0-nano";
const GIGAAM_V4_RNNT_STREAM_ARTIFACT_ID: &str = "hf-onnx-gigaam-v4-streaming-int8";
const GIGAAM_V4_RNNT_STREAM_REPOSITORY: &str = "damgoe/gigaam-v4-streaming-onnx-int8";
const GIGAAM_V4_RNNT_STREAM_BYTES: u64 = 278_096_886;
const GIGAAM_V4_RNNT_STREAM_REVISION: &str = "c7db75832de7ca690a6e643b9cd1757db56040ce";

/// The languages of https://github.com/openai/whisper/blob/main/whisper/tokenizer.py
/// that `large-v3-turbo` knows.
const WHISPER_LARGE_V3_LANGUAGES: [&str; 100] = [
    "en", "zh", "de", "es", "ru", "ko", "fr", "ja", "pt", "tr", "pl", "ca", "nl", "ar", "sv", "it",
    "id", "hi", "fi", "vi", "he", "uk", "el", "ms", "cs", "ro", "da", "hu", "ta", "no", "th", "ur",
    "hr", "bg", "lt", "la", "mi", "ml", "cy", "sk", "te", "fa", "lv", "bn", "sr", "az", "sl", "kn",
    "et", "mk", "br", "eu", "is", "hy", "ne", "mn", "bs", "kk", "sq", "sw", "gl", "mr", "pa", "si",
    "km", "sn", "yo", "so", "af", "oc", "ka", "be", "tg", "sd", "gu", "am", "yi", "lo", "uz", "fo",
    "ht", "ps", "tk", "nn", "mt", "sa", "lb", "my", "bo", "tl", "mg", "as", "tt", "haw", "ln",
    "ha", "ba", "jw", "su", "yue",
];

/// The languages of https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3, which
/// are also those of https://huggingface.co/moondream/parakeet-ultra
const PARAKEET_TDT_06B_V3_LANGUAGES: [&str; 25] = [
    "bg", "hr", "cs", "da", "nl", "en", "et", "fi", "fr", "de", "el", "hu", "it", "lv", "lt", "mt",
    "pl", "pt", "ro", "sk", "sl", "es", "sv", "ru", "uk",
];

/// The languages of https://huggingface.co/CohereLabs/cohere-transcribe-2.0-nano
const COHERE_TRANSCRIBE_2_LANGUAGES: [&str; 14] = [
    "ar", "de", "el", "en", "es", "fr", "it", "ja", "ko", "nl", "pl", "pt", "vi", "zh",
];

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TranscriptionProfileSelection {
    pub engine_id: String,
    pub model_id: String,
    pub backend_id: String,
}

impl Default for TranscriptionProfileSelection {
    fn default() -> Self {
        Self {
            engine_id: DEFAULT_ENGINE_ID.to_string(),
            model_id: DEFAULT_MODEL_ID.to_string(),
            backend_id: DEFAULT_BACKEND_ID.to_string(),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TranscriptionProfile {
    pub engine_id: String,
    pub engine_label: String,
    pub model_id: String,
    pub model_label: String,
    #[serde(default = "default_backend_id_string")]
    pub backend_id: String,
    #[serde(default = "default_backend_label_string")]
    pub backend_label: String,
}

impl Default for TranscriptionProfile {
    fn default() -> Self {
        default_transcription_profile()
    }
}

impl TranscriptionProfile {
    pub fn from_legacy_engine(engine_label: &str) -> Self {
        let trimmed = engine_label.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("kyutai")
            || trimmed.contains("Kyutai")
        {
            return kyutai_1b_profile();
        }

        Self {
            engine_id: slug_id(trimmed),
            engine_label: trimmed.to_string(),
            model_id: "legacy".to_string(),
            model_label: "Legacy profile".to_string(),
            backend_id: default_backend_id_string(),
            backend_label: default_backend_label_string(),
        }
    }

    pub fn selection(&self) -> TranscriptionProfileSelection {
        TranscriptionProfileSelection {
            engine_id: self.engine_id.clone(),
            model_id: self.model_id.clone(),
            backend_id: self.backend_id.clone(),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TranscriptionCapabilities {
    pub supports_streaming: bool,
    pub supports_batch_transcription: bool,
    pub supports_language_auto_detect: bool,
    pub supports_word_timestamps: bool,
    pub supports_partial_results: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct AudioInputRequirements {
    pub sample_rate_hz: u32,
    pub channels: u8,
    pub chunk_size_samples: u32,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ModelArtifactDescriptor {
    pub id: String,
    pub label: String,
    pub description: String,
    pub provider: String,
    pub repository: String,
    pub revision: Option<String>,
    pub file_format: String,
    pub download_size_bytes: Option<u64>,
    pub required_files: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModelAssetSource {
    Files {
        artifacts: Vec<ModelArtifactDescriptor>,
    },
    SystemSpeech {
        locale: String,
    },
}

#[derive(Debug, Clone)]
pub enum ModelLocation {
    Files(PathBuf),
    SystemSpeech { locale: String },
}
impl From<PathBuf> for ModelLocation {
    fn from(path: PathBuf) -> Self {
        Self::Files(path)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TranscriptionRuntimeBackendDescriptor {
    pub id: String,
    pub label: String,
    pub description: String,
    pub recommended: bool,
    pub available_in_app: bool,
    pub availability_note: Option<String>,
    pub assets: ModelAssetSource,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TranscriptionModelDescriptor {
    pub id: String,
    pub label: String,
    /// System-provided names for open catalogue data, keyed by UI locale.
    #[serde(default)]
    pub localized_labels: std::collections::BTreeMap<String, String>,
    pub description: String,
    #[serde(default)]
    pub lifecycle: ModelLifecycle,
    pub highlights: ModelHighlights,
    pub download_size_bytes: Option<u64>,
    pub recommended_memory_bytes: Option<u64>,
    pub supported_languages: Vec<String>,
    pub capabilities: TranscriptionCapabilities,
    pub audio_input: AudioInputRequirements,
    pub available_in_app: bool,
    pub availability_note: Option<String>,
    #[serde(default)]
    pub unavailable_reason: Option<TranscriptionUnavailableReason>,
    pub backends: Vec<TranscriptionRuntimeBackendDescriptor>,
    pub recommended_backend_id: String,
}

/// Whether the app still advises a model. A deprecated one can still be
/// downloaded and used, and a saved choice keeps it.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ModelLifecycle {
    #[default]
    Current,
    /// `advised_model_id` is a model of the same engine.
    Deprecated { advised_model_id: String },
}

/// What both model pickers say of a model: one or two strengths, the most
/// telling one first, and its main limit. The wording is translated in
/// `transcription_labels.slint`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ModelHighlights {
    pub strengths: Vec<ModelStrength>,
    pub limit: ModelLimit,
}

/// Each claim needs a source: the code, the official model card or our own
/// measurements (named here when it is not the code).
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelStrength {
    WritesWhileSpeaking,
    /// Shown with the number of `supported_languages`.
    ManyLanguages,
    /// Model card: 2.6B parameters against 1B, English only.
    LargeEnglishModel,
    /// Measured, SOU-409: 2.1% of wrong French words, 1.1% of English ones.
    FewWrongWords,
    /// 574 MB against 1.62 GB.
    LighterThanTurbo,
    /// Measured on short dictations, SOU-409: 873 MB against 2,004 MB.
    LessMemoryThanTurbo,
    /// Measured, SOU-409: median of 0.9 s with the model load, against 2.1 s
    /// for Turbo already loaded. Ultra, SOU-425: median of 0.7 s on seven
    /// sounds, against 3.2 s for Turbo, both with the model load.
    FasterThanWhisper,
    ManagedByMacos,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelLimit {
    FrenchAndEnglishOnly,
    /// Model card: it was trained for these two languages.
    RussianAndEnglishOnly,
    /// 5.62 GB, and no pause detector.
    HeavyAndMaySkipWords,
    HeavierThanQ5,
    /// Measured, SOU-409: 7% slower than Turbo, and 52 wrong words out of 543
    /// in speech without a pause, against 23.
    SlowerAndMaySkipSentences,
    /// Measured on the same sounds, build cd9bbe1c: 3.4% against 2.3%.
    MoreWrongWordsThanWhisper,
    /// 25 against 100, from their `supported_languages`.
    FewerLanguagesThanWhisper,
    MacLanguageOnly,
    /// Model card for the languages. Measured, SOU-412: 3 of 65 sounds under
    /// 4 s came out in another language.
    NoRussianAndMaySwitchLanguage,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptionUnavailableReason {
    OsUnsupported,
    DeviceUnsupported,
    BuildUnsupported,
    LocaleUnsupported,
    AssetsUnsupported,
    CheckFailed,
}

impl TranscriptionUnavailableReason {
    pub fn description(self) -> &'static str {
        match self {
            Self::OsUnsupported => "Apple Speech requires macOS 26 or later",
            Self::DeviceUnsupported => "Apple Speech is unavailable on this device",
            Self::BuildUnsupported => "Apple Speech is not included in this build",
            Self::LocaleUnsupported => "The system language is not supported by Apple Speech",
            Self::AssetsUnsupported => "Apple Speech assets are unsupported for this language",
            Self::CheckFailed => "Apple Speech availability could not be checked",
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TranscriptionEngineDescriptor {
    pub id: String,
    pub label: String,
    pub description: String,
    pub models: Vec<TranscriptionModelDescriptor>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TranscriptionCatalog {
    pub engines: Vec<TranscriptionEngineDescriptor>,
    pub selected_engine_id: String,
    pub selected_model_id: String,
    pub selected_backend_id: String,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptionRuntimePhase {
    DownloadRequired,
    Downloading,
    LoadRequired,
    Loading,
    Ready,
    Unloading,
    Failed,
    AudioFailed,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TranscriptionRuntimeStatus {
    pub profile: TranscriptionProfile,
    pub phase: TranscriptionRuntimePhase,
    pub model_dir: Option<String>,
}

pub fn transcription_runtime_phase(downloaded: bool, loaded: bool) -> TranscriptionRuntimePhase {
    if loaded {
        TranscriptionRuntimePhase::Ready
    } else if downloaded {
        TranscriptionRuntimePhase::LoadRequired
    } else {
        TranscriptionRuntimePhase::DownloadRequired
    }
}

/// Runtime interface implemented by each engine family/backend pair.
/// Product metadata belongs in descriptors, not on the runtime itself.
/// Optional streaming context diagnostics for engines with a finite LM window
/// (Kyutai). Exposed on heartbeats so long-meeting freezes are legible in logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextWindowStats {
    pub context_frames: usize,
    pub frames_since_refresh: usize,
    pub refresh_count: u64,
}

/// Whether VAD may remove silence from the engine's input clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SilenceHandling {
    /// Bounded synchronous emission supports the pipeline's lookback/gap offset.
    Gate,
    /// Asynchronous results may arrive after any pause; preserve source time
    /// by feeding every sample, including silence, until the final flush.
    Continuous,
}

/// Methods take &mut self and there is no Send/Sync bound: engines are
/// created, used, and dropped on the engine actor thread only.
///
/// All decoding strategies publish the same [`TranscriptionSegment`]
/// contract. Native streaming emits it directly; chunk decoders pass through
/// `batch_session::BatchSession`, which converts window-local timestamps to
/// the captured session timeline. Meeting consumers must not branch on an
/// engine/model id or infer turns from the size/order of returned batches.
pub trait TranscriptionEngine {
    fn silence_handling(&self) -> SilenceHandling {
        SilenceHandling::Gate
    }
    fn load_model(&mut self, model_path: &Path) -> Result<(), EngineError>;
    fn load_system_assets(&mut self, _locale: &str) -> Result<(), EngineError> {
        Err(EngineError::InferenceError(
            "This engine requires app-managed model files".into(),
        ))
    }
    fn unload_model(&mut self) -> Result<(), EngineError>;
    fn transcribe(
        &mut self,
        audio: &[f32],
        language: Option<&str>,
    ) -> Result<Vec<TranscriptionSegment>, EngineError>;
    /// True if the last single or dual call only buffered audio without running inference.
    fn buffered_only(&self) -> bool {
        false
    }
    fn flush(&mut self) -> Result<Vec<TranscriptionSegment>, EngineError>;
    /// Optional batch snapshots are suppressed during catch-up and stop.
    /// All inference still runs synchronously on the existing actor thread.
    fn set_preview_enabled(&mut self, _enabled: bool) {}
    /// Whether detailed logging may save what this session hears. Set at every
    /// session start; engines that save nothing ignore it.
    fn set_input_capture(&mut self, _allowed: bool) {}
    /// Dictation sessions may use a stricter, slower decoding than meetings.
    /// Set at every session start; engines without such a mode ignore it.
    fn set_dictation_decoding(&mut self, _enabled: bool) {}
    /// Retention floor independent of delivery hop. Batch engines preserve
    /// their pre-preview VAD drain/lookback duration when feeding smaller hops.
    fn minimum_vad_hold_seconds(&self) -> f64 {
        0.0
    }
    /// Stop-only salvage after a failed flush. Returns already decoded words,
    /// never performs inference or repairs state, and consumes them once.
    /// The caller must retain/report the flush error separately.
    fn salvage_pending_after_flush_error(&mut self) -> Vec<TranscriptionSegment> {
        Vec::new()
    }
    fn reset_state(&mut self) -> Result<(), EngineError>;
    /// Reset the engine's internal state mid-session without rewinding the
    /// transcript: the timeline carries over so words after the reset keep
    /// timestamps continuous with the ones before it. Each engine implements
    /// this against whatever it tracks as session-elapsed time (Kyutai's
    /// per-lane epoch origin, Whisper/Parakeet's `consumed_samples`); the
    /// default here is only a fallback for an engine that overrides neither,
    /// and simply rewinds like a session-start `reset_state`.
    fn reset_state_preserving_timeline(&mut self) -> Result<(), EngineError> {
        self.reset_state()
    }
    /// Audio format requirements for this engine's inference pipeline.
    /// Used by the audio capture thread (target sample rate) and the
    /// inference pipeline (chunk size) to adapt to each engine.
    fn audio_requirements(&self) -> AudioInputRequirements;
    /// Gain factor applied to raw microphone input before inference.
    fn mic_gain(&self) -> f32 {
        1.0
    }
    /// Seconds by which this engine's emitted words lag behind the audio
    /// that produced them (e.g. Kyutai's ASR delay, or the longest window of
    /// a batch engine). Used to size the single-stream VAD drain window: how
    /// long to keep feeding audio to the engine after speech stops, so a
    /// trailing word doesn't stay stuck behind the next utterance. 0 for
    /// engines with no such lag.
    fn emission_delay_seconds(&self) -> f64 {
        0.0
    }
    /// Whether the engine has demonstrably emitted everything it has heard so
    /// far: its own semantic VAD has reported a pause for longer than the
    /// emission delay, so no word is still in flight. When true, the
    /// single-stream drain window (see `emission_delay_seconds`) can end
    /// early instead of always running to its full length. Engines without
    /// that signal return false and fall back to the time-based window.
    fn tail_drained(&self) -> bool {
        false
    }
    /// Normalize engine-specific tokens from transcribed text.
    /// Called by the pipeline on every segment before emitting to the frontend.
    /// Each engine overrides this to strip its own special tokens
    /// (e.g., SentencePiece `▁` for Kyutai, `[_TT_xxx]` for Whisper).
    fn normalize_text(&self, text: &str) -> String {
        text.to_string()
    }

    /// Whether this engine can transcribe two synchronized audio streams (mic +
    /// system audio) and label each segment by capture source. Streaming engines
    /// may batch both lanes; batch engines serialize them on one loaded model.
    fn supports_diarization(&self) -> bool {
        false
    }

    /// Enable/disable diarized (two-stream) mode. Takes effect on the next
    /// `reset_state` (which rebuilds the engine's streaming state with the right
    /// batch size). No-op for engines that don't support diarization.
    fn set_diarization(&mut self, _enabled: bool) {}

    /// Transcribe one paired frame from both streams (mic = Me, system = Them),
    /// returning segments already tagged with their speaker. Only valid after
    /// `set_diarization(true)` + `reset_state` on an engine that supports it.
    fn transcribe_dual(
        &mut self,
        _me: &[f32],
        _them: &[f32],
    ) -> Result<Vec<TranscriptionSegment>, EngineError> {
        Err(EngineError::InferenceError(
            "diarization not supported by this engine".into(),
        ))
    }

    /// Finite LM context window stats when the engine tracks them (Kyutai).
    fn context_window_stats(&self) -> Option<ContextWindowStats> {
        None
    }
}

/// Who produced a segment: declared in `souffle-schema` because the MCP
/// sidecar reads the same `segments.speaker` column and renders the same
/// paragraphs. Re-exported here so the pipeline, the DB layer and the UI
/// keep addressing it as `engine::Speaker`.
pub use souffle_schema::Speaker;

/// Engine-independent transcript stream contract, consumed by the pipeline,
/// meeting callback, live grouper and persistence.
///
/// - Times are seconds on the captured session timeline, including silence,
///   never callback arrival time. `0 <= start_time <= end_time`; decoding
///   padding does not extend the audio span. Zero-duration pending words are
///   valid. Native words and batch phrases may have different granularity.
/// - A final appends immutable text in its source lane's emission order.
///   Cross-lane delivery may be late, and small same-lane timestamp jitter
///   must not reorder words. Consumers group by audio time, not callback order.
/// - A non-final replaces that lane's current preview; empty text retracts
///   it. The next final clears only that lane's preview. Previews are never
///   persisted and must retain their times through the UI boundary.
/// - Speaker identifies capture source, not a guessed voice identity. One
///   shared paragraph policy handles interruptions, pauses and length limits
///   for all engines; engine adapters never manufacture paragraphs.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TranscriptionSegment {
    pub text: String,
    pub start_time: f64,
    pub end_time: f64,
    pub is_final: bool,
    pub language: Option<String>,
    pub confidence: Option<f32>,
    /// Set by the pipeline for meetings with Me/Them lanes; `None` otherwise.
    /// Legacy `spk:<id>` labels deserialize to `None` via
    /// `deserialize_optional_speaker` so old meetings keep loading.
    #[serde(default, deserialize_with = "deserialize_optional_speaker")]
    pub speaker: Option<Speaker>,
}

impl souffle_schema::paragraphs::SegmentLike for TranscriptionSegment {
    fn text(&self) -> &str {
        &self.text
    }
    fn start_time(&self) -> f64 {
        self.start_time
    }
    fn end_time(&self) -> f64 {
        self.end_time
    }
    fn speaker(&self) -> Option<Speaker> {
        self.speaker
    }
}

fn deserialize_optional_speaker<'de, D>(deserializer: D) -> Result<Option<Speaker>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = <Option<String> as serde::Deserialize>::deserialize(deserializer)?;
    Ok(value.as_deref().and_then(Speaker::parse))
}

/// Collapse runs of whitespace to single spaces and trim.
/// Shared by engine normalize_text implementations.
pub fn collapse_whitespace(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut last_was_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !last_was_space {
                result.push(' ');
            }
            last_was_space = true;
        } else {
            result.push(ch);
            last_was_space = false;
        }
    }
    result.trim().to_string()
}

/// Errors that engines can produce
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("Model not found at path: {0}")]
    ModelNotFound(PathBuf),
    #[error("Failed to load model: {0}")]
    LoadError(String),
    #[error("Inference failed: {0}")]
    InferenceError(String),
    #[error("Unsupported language: {0}")]
    UnsupportedLanguage(String),
    #[error("Engine not initialized")]
    NotInitialized,
    #[error("Out of memory")]
    OutOfMemory,
}

pub fn transcription_engine_catalog() -> Vec<TranscriptionEngineDescriptor> {
    vec![
        TranscriptionEngineDescriptor {
            id: KYUTAI_ENGINE_ID.to_string(),
            label: "Kyutai".to_string(),
            description: "Local speech-to-text family optimized for live transcription with Mimi audio tokenization.".to_string(),
            models: vec![kyutai_1b_model_descriptor(), kyutai_2_6b_model_descriptor()],
        },
        TranscriptionEngineDescriptor {
            id: WHISPER_ENGINE_ID.to_string(),
            label: "Whisper".to_string(),
            description: "Multilingual speech recognition family with strong batch transcription support.".to_string(),
            models: vec![
                whisper_turbo_model_descriptor(),
                whisper_turbo_q5_model_descriptor(),
            ],
        },
        TranscriptionEngineDescriptor {
            id: PARAKEET_ENGINE_ID.to_string(),
            label: "Parakeet".to_string(),
            description: "NVIDIA speech recognition family with fast multilingual transcription, punctuation, and capitalization.".to_string(),
            models: vec![
                parakeet_ultra_model_descriptor(),
                parakeet_tdt_06b_v3_model_descriptor(),
            ],
        },
        TranscriptionEngineDescriptor {
            id: COHERE_ENGINE_ID.to_string(),
            label: "Cohere".to_string(),
            description: "Cohere speech recognition family with multilingual transcription, punctuation, and capitalization.".to_string(),
            models: vec![cohere_transcribe_2_nano_model_descriptor()],
        },
        TranscriptionEngineDescriptor {
            id: GIGAAM_ENGINE_ID.to_string(),
            label: "GigaAM".to_string(),
            description: "Streaming speech recognition for Russian and English.".to_string(),
            models: vec![gigaam_v4_e2e_rnnt_model_descriptor()],
        },
        TranscriptionEngineDescriptor {
            id: APPLE_SPEECH_ENGINE_ID.into(), label: "Apple Speech".into(),
            description: "On-device transcription using system-managed SpeechAnalyzer assets.".into(),
            models: vec![apple_speech_model_descriptor()],
        },
    ]
}

pub fn default_transcription_profile() -> TranscriptionProfile {
    resolve_transcription_selection(&TranscriptionProfileSelection::default())
        .expect("default transcription profile must resolve")
}

/// What replaces a saved choice this app or this Mac cannot run, and a
/// recommended model that is not available. It knows every interface language.
pub fn fallback_transcription_profile() -> TranscriptionProfile {
    resolve_transcription_profile(
        Some(WHISPER_ENGINE_ID),
        Some(WHISPER_MODEL_TURBO_ID),
        Some(WHISPER_RS_BACKEND_ID),
    )
    .expect("the Whisper Turbo profile must resolve")
}

/// The only place that ties an interface language to a model. Measured,
/// SOU-427: none has 2 points more wrong words than Whisper Turbo or Parakeet
/// Ultra on 160 short synthetic sentences per language, which does not make
/// it better than them.
fn recommended_model(locale: UiLocale) -> [&'static str; 3] {
    match locale {
        UiLocale::Ru => [
            GIGAAM_ENGINE_ID,
            GIGAAM_MODEL_V4_E2E_RNNT_ID,
            ORT_BACKEND_ID,
        ],
        UiLocale::Uk => [PARAKEET_ENGINE_ID, PARAKEET_MODEL_ULTRA_ID, ORT_BACKEND_ID],
        UiLocale::En
        | UiLocale::Fr
        | UiLocale::De
        | UiLocale::Es
        | UiLocale::It
        | UiLocale::PtBr
        | UiLocale::Nl
        | UiLocale::Pl => [
            COHERE_ENGINE_ID,
            COHERE_MODEL_TRANSCRIBE_2_NANO_ID,
            ORT_BACKEND_ID,
        ],
    }
}

/// The model the first-run wizard proposes for an interface language, among
/// those `engines` can run.
pub fn recommended_transcription_profile(
    engines: &[TranscriptionEngineDescriptor],
    locale: UiLocale,
) -> TranscriptionProfile {
    let [engine, model, backend] = recommended_model(locale);
    resolve_in_catalog(engines, Some(engine), Some(model), Some(backend))
        .unwrap_or_else(|_| fallback_transcription_profile())
}

/// What a meeting saved without a profile was recorded with: Kyutai was the
/// only engine then. Not the default, which may change.
pub(crate) fn kyutai_1b_profile() -> TranscriptionProfile {
    resolve_transcription_profile(
        Some(KYUTAI_ENGINE_ID),
        Some(KYUTAI_MODEL_ID),
        Some(CANDLE_BACKEND_ID),
    )
    .expect("the Kyutai 1B profile must resolve")
}

pub fn resolve_transcription_profile(
    engine_id: Option<&str>,
    model_id: Option<&str>,
    backend_id: Option<&str>,
) -> Result<TranscriptionProfile, String> {
    resolve_in_catalog(
        &transcription_engine_catalog(),
        engine_id,
        model_id,
        backend_id,
    )
}

fn resolve_in_catalog(
    catalog: &[TranscriptionEngineDescriptor],
    engine_id: Option<&str>,
    model_id: Option<&str>,
    backend_id: Option<&str>,
) -> Result<TranscriptionProfile, String> {
    let engine_id = engine_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_ENGINE_ID);
    let engine = catalog
        .iter()
        .find(|candidate| candidate.id == engine_id)
        .ok_or_else(|| format!("Unknown transcription engine '{engine_id}'"))?;

    let model_id = model_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| match engine.id.as_str() {
            // Listed after Ultra, but the engine alone has always meant v3: a
            // saved engine without a model must not change model by itself.
            PARAKEET_ENGINE_ID => PARAKEET_MODEL_TDT_06B_V3_ID,
            _ => engine
                .models
                .first()
                .map(|model| model.id.as_str())
                .unwrap_or(DEFAULT_MODEL_ID),
        });
    let model = engine
        .models
        .iter()
        .find(|candidate| candidate.id == model_id)
        .ok_or_else(|| {
            format!("Unknown transcription model '{model_id}' for engine '{engine_id}'")
        })?;

    if !model.available_in_app {
        return Err(format!(
            "{} is not available: {}. Select another transcription model.",
            engine.label,
            model
                .availability_note
                .as_deref()
                .unwrap_or("unsupported build, device or locale")
        ));
    }

    let backend_id = backend_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(model.recommended_backend_id.as_str());
    let backend = model
        .backends
        .iter()
        .find(|candidate| candidate.id == backend_id)
        .ok_or_else(|| {
            format!(
                "Unknown transcription backend '{backend_id}' for model '{engine_id}:{model_id}'"
            )
        })?;
    if !model.available_in_app {
        return Err(unavailable_profile_error(engine, model, backend));
    }
    if !backend.available_in_app {
        return Err(unavailable_profile_error(engine, model, backend));
    }

    Ok(TranscriptionProfile {
        engine_id: engine.id.clone(),
        engine_label: engine.label.clone(),
        model_id: model.id.clone(),
        model_label: model.label.clone(),
        backend_id: backend.id.clone(),
        backend_label: backend.label.clone(),
    })
}

pub fn resolve_transcription_selection(
    selection: &TranscriptionProfileSelection,
) -> Result<TranscriptionProfile, String> {
    resolve_transcription_profile(
        Some(&selection.engine_id),
        Some(&selection.model_id),
        Some(&selection.backend_id),
    )
}

pub fn resolve_transcription_artifact(
    profile: &TranscriptionProfile,
) -> Result<ModelArtifactDescriptor, String> {
    match resolve_model_assets(profile)? {
        ModelAssetSource::Files { artifacts } => artifacts
            .into_iter()
            .next()
            .ok_or_else(|| "No model files registered".into()),
        ModelAssetSource::SystemSpeech { locale } => Err(format!(
            "System Speech assets for {locale} have no app-managed files"
        )),
    }
}

pub fn resolve_model_assets(profile: &TranscriptionProfile) -> Result<ModelAssetSource, String> {
    let catalog = transcription_engine_catalog();
    let engine = catalog
        .iter()
        .find(|candidate| candidate.id == profile.engine_id)
        .ok_or_else(|| format!("Unknown transcription engine '{}'", profile.engine_id))?;
    let model = engine
        .models
        .iter()
        .find(|candidate| candidate.id == profile.model_id)
        .ok_or_else(|| {
            format!(
                "Unknown transcription model '{}' for engine '{}'",
                profile.model_id, profile.engine_id
            )
        })?;
    let backend = model
        .backends
        .iter()
        .find(|candidate| candidate.id == profile.backend_id)
        .ok_or_else(|| {
            format!(
                "Unknown transcription backend '{}' for model '{}:{}'",
                profile.backend_id, profile.engine_id, profile.model_id
            )
        })?;
    Ok(backend.assets.clone())
}

pub fn create_engine(
    profile: &TranscriptionProfile,
) -> Result<Box<dyn TranscriptionEngine>, String> {
    match (profile.engine_id.as_str(), profile.backend_id.as_str()) {
        (KYUTAI_ENGINE_ID, CANDLE_BACKEND_ID) => Ok(Box::new(kyutai::KyutaiEngine::new())),
        (WHISPER_ENGINE_ID, WHISPER_RS_BACKEND_ID) => Ok(Box::new(whisper::WhisperEngine::new())),
        (PARAKEET_ENGINE_ID, ORT_BACKEND_ID) => Ok(Box::new(parakeet::ParakeetEngine::new())),
        (COHERE_ENGINE_ID, ORT_BACKEND_ID) => Ok(Box::new(cohere::CohereEngine::new())),
        (GIGAAM_ENGINE_ID, ORT_BACKEND_ID) => Ok(Box::new(gigaam::GigaAmEngine::new())),
        (APPLE_SPEECH_ENGINE_ID, APPLE_SPEECH_BACKEND_ID) => {
            resolve_transcription_selection(&profile.selection())?;
            Ok(Box::new(apple_speech::AppleSpeechEngine::default()))
        }
        _ => Err(format!(
            "No runtime implementation registered for '{}:{}'",
            profile.engine_id, profile.backend_id
        )),
    }
}

/// What capture must deliver for an engine, as far as it is fixed by the
/// engine itself and not by the model it loads.
#[derive(Debug, Clone, PartialEq)]
pub struct DeclaredCapture {
    pub audio: AudioInputRequirements,
    pub mic_gain: f32,
    pub supports_diarization: bool,
}

/// Capture requirements of `profile` known before its model has loaded, so
/// capture can start while it loads (SOU-326). `None` for Apple Speech: its
/// sample rate is the one the system analyzer reports once its assets are
/// loaded, and capturing at a guessed rate would cost the whole dictation.
pub fn declared_capture(profile: &TranscriptionProfile) -> Option<DeclaredCapture> {
    let batch = AudioInputRequirements {
        sample_rate_hz: batch_windows::SAMPLE_RATE,
        channels: 1,
        chunk_size_samples: batch_windows::CHUNK_SAMPLES as u32,
    };
    let audio = match (profile.engine_id.as_str(), profile.backend_id.as_str()) {
        (KYUTAI_ENGINE_ID, CANDLE_BACKEND_ID) => kyutai_audio_requirements(),
        (WHISPER_ENGINE_ID, WHISPER_RS_BACKEND_ID)
        | (PARAKEET_ENGINE_ID, ORT_BACKEND_ID)
        | (COHERE_ENGINE_ID, ORT_BACKEND_ID) => batch,
        (GIGAAM_ENGINE_ID, ORT_BACKEND_ID) => gigaam_audio_requirements(),
        _ => return None,
    };
    Some(DeclaredCapture {
        audio,
        mic_gain: 1.0,
        supports_diarization: true,
    })
}

fn apple_speech_model_descriptor() -> TranscriptionModelDescriptor {
    let availability = apple_speech::availability();
    apple_speech_model_for_availability(availability)
}

fn apple_speech_model_for_availability(
    availability: &apple_speech::Availability,
) -> TranscriptionModelDescriptor {
    TranscriptionModelDescriptor {
        id: APPLE_SPEECH_MODEL_ID.into(),
        label: availability
            .locale()
            .unwrap_or("Apple Speech")
            .replace('_', "-"),
        localized_labels: availability.locale_names().cloned().unwrap_or_default(),
        description:
            "Assets managed by macOS; installation may be required. No app-managed model download."
                .into(),
        lifecycle: ModelLifecycle::Current,
        highlights: ModelHighlights {
            strengths: vec![
                ModelStrength::WritesWhileSpeaking,
                ModelStrength::ManagedByMacos,
            ],
            limit: ModelLimit::MacLanguageOnly,
        },
        download_size_bytes: None,
        recommended_memory_bytes: None,
        supported_languages: availability
            .locale()
            .into_iter()
            .map(str::to_owned)
            .collect(),
        capabilities: TranscriptionCapabilities {
            supports_streaming: true,
            supports_batch_transcription: false,
            supports_language_auto_detect: false,
            supports_word_timestamps: false,
            supports_partial_results: true,
        },
        audio_input: AudioInputRequirements {
            sample_rate_hz: 16000,
            channels: 1,
            chunk_size_samples: 1600,
        },
        available_in_app: availability.is_available(),
        availability_note: availability
            .reason()
            .map(|reason| reason.description().into()),
        unavailable_reason: availability.reason(),
        backends: availability
            .locale()
            .into_iter()
            .map(|locale| TranscriptionRuntimeBackendDescriptor {
                id: APPLE_SPEECH_BACKEND_ID.into(),
                label: "SpeechAnalyzer".into(),
                description: "Native macOS system assets".into(),
                recommended: true,
                available_in_app: availability.is_available(),
                availability_note: availability
                    .reason()
                    .map(|reason| reason.description().into()),
                assets: ModelAssetSource::SystemSpeech {
                    locale: locale.to_owned(),
                },
            })
            .collect(),
        recommended_backend_id: APPLE_SPEECH_BACKEND_ID.into(),
    }
}

fn kyutai_1b_model_descriptor() -> TranscriptionModelDescriptor {
    TranscriptionModelDescriptor {
        id: KYUTAI_MODEL_ID.to_string(),
        label: "STT 1B FR/EN".to_string(),
        localized_labels: Default::default(),
        description: "Fast Kyutai streaming model tuned for French and English dictation."
            .to_string(),
        lifecycle: ModelLifecycle::Current,
        highlights: ModelHighlights {
            strengths: vec![ModelStrength::WritesWhileSpeaking],
            limit: ModelLimit::FrenchAndEnglishOnly,
        },
        download_size_bytes: Some(2_400_000_000),
        recommended_memory_bytes: Some(4_000_000_000),
        supported_languages: vec!["fr".to_string(), "en".to_string()],
        capabilities: kyutai_streaming_capabilities(),
        audio_input: kyutai_audio_requirements(),
        available_in_app: true,
        availability_note: None,
        unavailable_reason: None,
        backends: vec![kyutai_candle_backend(
            KYUTAI_1B_CANDLE_ARTIFACT_ID,
            "Hugging Face Candle export for the Kyutai 1B FR/EN model.",
            "kyutai/stt-1b-en_fr-candle",
            Some(2_400_000_000),
        )],
        recommended_backend_id: CANDLE_BACKEND_ID.to_string(),
    }
}

fn kyutai_2_6b_model_descriptor() -> TranscriptionModelDescriptor {
    TranscriptionModelDescriptor {
        id: KYUTAI_MODEL_2_6B_ID.to_string(),
        label: "STT 2.6B EN".to_string(),
        localized_labels: Default::default(),
        description: "Larger Kyutai streaming model optimized for English. This checkpoint has no pause detector, so uninterrupted speech can lose about 2.5 seconds every 28 seconds unless a quiet gap lets the cache refresh."
            .to_string(),
        lifecycle: ModelLifecycle::Current,
        highlights: ModelHighlights {
            strengths: vec![ModelStrength::LargeEnglishModel, ModelStrength::WritesWhileSpeaking],
            limit: ModelLimit::HeavyAndMaySkipWords,
        },
        download_size_bytes: Some(5_620_000_000),
        recommended_memory_bytes: Some(10_000_000_000),
        supported_languages: vec!["en".to_string()],
        capabilities: kyutai_streaming_capabilities(),
        audio_input: kyutai_audio_requirements(),
        available_in_app: true,
        availability_note: None,
        unavailable_reason: None,
        backends: vec![kyutai_candle_backend(
            KYUTAI_2_6B_CANDLE_ARTIFACT_ID,
            "Hugging Face Candle export for the Kyutai 2.6B EN model.",
            "kyutai/stt-2.6b-en-candle",
            Some(5_620_000_000),
        )],
        recommended_backend_id: CANDLE_BACKEND_ID.to_string(),
    }
}

fn kyutai_streaming_capabilities() -> TranscriptionCapabilities {
    TranscriptionCapabilities {
        supports_streaming: true,
        supports_batch_transcription: false,
        supports_language_auto_detect: true,
        supports_word_timestamps: true,
        supports_partial_results: true,
    }
}

fn kyutai_audio_requirements() -> AudioInputRequirements {
    AudioInputRequirements {
        sample_rate_hz: 24_000,
        channels: 1,
        chunk_size_samples: crate::constants::MIMI_FRAME_SIZE as u32,
    }
}

fn kyutai_candle_backend(
    artifact_id: &str,
    artifact_description: &str,
    repository: &str,
    download_size_bytes: Option<u64>,
) -> TranscriptionRuntimeBackendDescriptor {
    TranscriptionRuntimeBackendDescriptor {
        id: CANDLE_BACKEND_ID.to_string(),
        label: "Candle".to_string(),
        description: "Pure Rust runtime used by Souffle for local transcription.".to_string(),
        recommended: true,
        available_in_app: true,
        availability_note: None,
        assets: ModelAssetSource::Files {
            artifacts: vec![ModelArtifactDescriptor {
                id: artifact_id.to_string(),
                label: "Hugging Face".to_string(),
                description: artifact_description.to_string(),
                provider: "huggingface".to_string(),
                repository: repository.to_string(),
                revision: None,
                file_format: "safetensors".to_string(),
                download_size_bytes,
                required_files: vec!["config.json".to_string(), "model.safetensors".to_string()],
            }],
        },
    }
}

fn whisper_turbo_model_descriptor() -> TranscriptionModelDescriptor {
    TranscriptionModelDescriptor {
        id: WHISPER_MODEL_TURBO_ID.to_string(),
        label: "Large V3 Turbo".to_string(),
        localized_labels: Default::default(),
        description:
            "Fast multilingual Whisper model. Batch transcription with Metal acceleration."
                .to_string(),
        lifecycle: ModelLifecycle::Current,
        highlights: ModelHighlights {
            strengths: vec![ModelStrength::FewWrongWords, ModelStrength::ManyLanguages],
            limit: ModelLimit::HeavierThanQ5,
        },
        download_size_bytes: Some(1_620_000_000),
        recommended_memory_bytes: Some(3_000_000_000),
        supported_languages: WHISPER_LARGE_V3_LANGUAGES.map(String::from).to_vec(),
        capabilities: TranscriptionCapabilities {
            supports_streaming: false,
            supports_batch_transcription: true,
            supports_language_auto_detect: true,
            supports_word_timestamps: true,
            supports_partial_results: true,
        },
        audio_input: AudioInputRequirements {
            sample_rate_hz: 16_000,
            channels: 1,
            chunk_size_samples: batch_windows::CHUNK_SAMPLES as u32,
        },
        available_in_app: true,
        availability_note: None,
        backends: vec![whisper_rs_backend(ModelArtifactDescriptor {
            id: WHISPER_TURBO_GGML_ARTIFACT_ID.to_string(),
            label: "Hugging Face".to_string(),
            description: "GGML F16 weights for whisper-large-v3-turbo.".to_string(),
            provider: "huggingface".to_string(),
            repository: "ggerganov/whisper.cpp".to_string(),
            revision: None,
            file_format: "ggml".to_string(),
            download_size_bytes: Some(1_620_000_000),
            required_files: vec!["ggml-large-v3-turbo.bin".to_string()],
        })],
        unavailable_reason: None,
        recommended_backend_id: WHISPER_RS_BACKEND_ID.to_string(),
    }
}

/// The same model as Turbo with 5-bit weights: only the file differs.
fn whisper_turbo_q5_model_descriptor() -> TranscriptionModelDescriptor {
    const SIZE_BYTES: u64 = 574_041_195;
    TranscriptionModelDescriptor {
        id: WHISPER_MODEL_TURBO_Q5_ID.to_string(),
        label: "Large V3 Turbo Q5".to_string(),
        description:
            "Smaller download of Large V3 Turbo, with 5-bit weights. Batch transcription with Metal acceleration."
                .to_string(),
        lifecycle: ModelLifecycle::Current,
        highlights: ModelHighlights {
            strengths: vec![ModelStrength::LighterThanTurbo, ModelStrength::LessMemoryThanTurbo],
            limit: ModelLimit::SlowerAndMaySkipSentences,
        },
        download_size_bytes: Some(SIZE_BYTES),
        // Peak of 1.08 GB on ten minutes of speech, with the margin that Turbo
        // has over its own peak (2.24 GB).
        recommended_memory_bytes: Some(1_500_000_000),
        backends: vec![whisper_rs_backend(ModelArtifactDescriptor {
            id: WHISPER_TURBO_Q5_GGML_ARTIFACT_ID.to_string(),
            label: "Hugging Face".to_string(),
            description: "GGML Q5_0 weights for whisper-large-v3-turbo.".to_string(),
            provider: "huggingface".to_string(),
            repository: "ggerganov/whisper.cpp".to_string(),
            revision: Some("5359861c739e955e79d9a303bcbc70fb988958b1".to_string()),
            file_format: "ggml".to_string(),
            download_size_bytes: Some(SIZE_BYTES),
            required_files: vec!["ggml-large-v3-turbo-q5_0.bin".to_string()],
        })],
        ..whisper_turbo_model_descriptor()
    }
}

fn whisper_rs_backend(artifact: ModelArtifactDescriptor) -> TranscriptionRuntimeBackendDescriptor {
    TranscriptionRuntimeBackendDescriptor {
        id: WHISPER_RS_BACKEND_ID.to_string(),
        label: "whisper.cpp".to_string(),
        description: "whisper.cpp via whisper-rs with Metal GPU acceleration.".to_string(),
        recommended: true,
        available_in_app: true,
        availability_note: None,
        assets: ModelAssetSource::Files {
            artifacts: vec![artifact],
        },
    }
}

/// The same architecture, vocabulary and files as v3, with other weights.
fn parakeet_ultra_model_descriptor() -> TranscriptionModelDescriptor {
    const SIZE_BYTES: u64 = 632_049_297;
    TranscriptionModelDescriptor {
        id: PARAKEET_MODEL_ULTRA_ID.to_string(),
        label: "Ultra".to_string(),
        description: "Parakeet v3 post-trained by Moondream (25 languages incl. French and English) with punctuation and capitalization. Quantized int8, CPU inference.".to_string(),
        lifecycle: ModelLifecycle::Current,
        highlights: ModelHighlights {
            strengths: vec![ModelStrength::FasterThanWhisper, ModelStrength::ManyLanguages],
            limit: ModelLimit::FewerLanguagesThanWhisper,
        },
        download_size_bytes: Some(SIZE_BYTES),
        backends: vec![parakeet_ort_backend(ModelArtifactDescriptor {
            id: PARAKEET_ULTRA_ONNX_ARTIFACT_ID.to_string(),
            description: "Unofficial ONNX conversion (int8) of Moondream Parakeet Ultra. Credits in docs/licenses/parakeet-CC-BY-4.0.md."
                .to_string(),
            repository: "damgoe/parakeet-ultra-onnx-int8".to_string(),
            revision: Some("3e80cb29da4443dcbbf81fb7c747ac288d9a69ef".to_string()),
            download_size_bytes: Some(SIZE_BYTES),
            ..parakeet_tdt_06b_v3_artifact()
        })],
        ..parakeet_tdt_06b_v3_model_descriptor()
    }
}

fn parakeet_tdt_06b_v3_model_descriptor() -> TranscriptionModelDescriptor {
    TranscriptionModelDescriptor {
        id: PARAKEET_MODEL_TDT_06B_V3_ID.to_string(),
        label: "TDT 0.6B v3".to_string(),
        localized_labels: Default::default(),
        description: "Multilingual Parakeet model (25 languages incl. French and English) with punctuation and capitalization. Quantized int8, CPU inference.".to_string(),
        lifecycle: ModelLifecycle::Deprecated {
            advised_model_id: PARAKEET_MODEL_ULTRA_ID.to_string(),
        },
        highlights: ModelHighlights {
            strengths: vec![ModelStrength::FasterThanWhisper, ModelStrength::ManyLanguages],
            limit: ModelLimit::MoreWrongWordsThanWhisper,
        },
        download_size_bytes: Some(672_000_000),
        recommended_memory_bytes: Some(3_000_000_000),
        supported_languages: PARAKEET_TDT_06B_V3_LANGUAGES.map(String::from).to_vec(),
        capabilities: TranscriptionCapabilities {
            supports_streaming: false,
            supports_batch_transcription: true,
            supports_language_auto_detect: true,
            supports_word_timestamps: true,
            supports_partial_results: true,
        },
        audio_input: AudioInputRequirements {
            sample_rate_hz: 16_000,
            channels: 1,
            chunk_size_samples: batch_windows::CHUNK_SAMPLES as u32,
        },
        available_in_app: true,
        availability_note: None,
        backends: vec![parakeet_ort_backend(parakeet_tdt_06b_v3_artifact())],
        unavailable_reason: None,
        recommended_backend_id: ORT_BACKEND_ID.to_string(),
    }
}

fn parakeet_tdt_06b_v3_artifact() -> ModelArtifactDescriptor {
    ModelArtifactDescriptor {
        id: PARAKEET_TDT_06B_V3_ONNX_ARTIFACT_ID.to_string(),
        label: "Hugging Face".to_string(),
        description: "Community ONNX export (int8) of NVIDIA parakeet-tdt-0.6b-v3.".to_string(),
        provider: "huggingface".to_string(),
        repository: "istupakov/parakeet-tdt-0.6b-v3-onnx".to_string(),
        revision: None,
        file_format: "onnx".to_string(),
        download_size_bytes: Some(672_000_000),
        required_files: vec![
            "encoder-model.int8.onnx".to_string(),
            "decoder_joint-model.int8.onnx".to_string(),
            "vocab.txt".to_string(),
        ],
    }
}

fn parakeet_ort_backend(
    artifact: ModelArtifactDescriptor,
) -> TranscriptionRuntimeBackendDescriptor {
    TranscriptionRuntimeBackendDescriptor {
        id: ORT_BACKEND_ID.to_string(),
        label: "ONNX Runtime".to_string(),
        description: "ONNX Runtime via parakeet-rs, sharing the app's bundled dynamic runtime."
            .to_string(),
        recommended: true,
        available_in_app: true,
        availability_note: None,
        assets: ModelAssetSource::Files {
            artifacts: vec![artifact],
        },
    }
}

fn cohere_transcribe_2_nano_model_descriptor() -> TranscriptionModelDescriptor {
    const SIZE_BYTES: u64 = 519_045_076;
    TranscriptionModelDescriptor {
        id: COHERE_MODEL_TRANSCRIBE_2_NANO_ID.to_string(),
        label: "Transcribe 2.0 Nano".to_string(),
        localized_labels: Default::default(),
        description: "Multilingual Cohere model (14 languages incl. French and English) with punctuation and capitalization. Quantized int8, CPU inference.".to_string(),
        lifecycle: ModelLifecycle::Current,
        highlights: ModelHighlights {
            strengths: vec![ModelStrength::ManyLanguages],
            limit: ModelLimit::NoRussianAndMaySwitchLanguage,
        },
        download_size_bytes: Some(SIZE_BYTES),
        recommended_memory_bytes: Some(3_000_000_000),
        supported_languages: COHERE_TRANSCRIBE_2_LANGUAGES.map(String::from).to_vec(),
        capabilities: TranscriptionCapabilities {
            supports_streaming: false,
            supports_batch_transcription: true,
            supports_language_auto_detect: true,
            supports_word_timestamps: false,
            supports_partial_results: true,
        },
        audio_input: AudioInputRequirements {
            sample_rate_hz: batch_windows::SAMPLE_RATE,
            channels: 1,
            chunk_size_samples: batch_windows::CHUNK_SAMPLES as u32,
        },
        available_in_app: true,
        availability_note: None,
        backends: vec![TranscriptionRuntimeBackendDescriptor {
            id: ORT_BACKEND_ID.to_string(),
            label: "ONNX Runtime".to_string(),
            description:
                "ONNX Runtime via parakeet-rs, sharing the app's bundled dynamic runtime."
                    .to_string(),
            recommended: true,
            available_in_app: true,
            availability_note: None,
            assets: ModelAssetSource::Files {
                artifacts: vec![ModelArtifactDescriptor {
                    id: COHERE_TRANSCRIBE_2_NANO_ONNX_ARTIFACT_ID.to_string(),
                    label: "Hugging Face".to_string(),
                    description: "ONNX conversion (int8) of CohereLabs/cohere-transcribe-2.0-nano."
                        .to_string(),
                    provider: "huggingface".to_string(),
                    repository: "damgoe/cohere-transcribe-2.0-nano-onnx-int8".to_string(),
                    revision: Some("c34bf692ae11a1c134899d7ebecf25485557eff1".to_string()),
                    file_format: "onnx".to_string(),
                    download_size_bytes: Some(SIZE_BYTES),
                    required_files: vec![
                        "encoder_model_quantized.onnx".to_string(),
                        "decoder_model_merged_quantized.onnx".to_string(),
                        "tokenizer.json".to_string(),
                    ],
                }],
            },
        }],
        unavailable_reason: None,
        recommended_backend_id: ORT_BACKEND_ID.to_string(),
    }
}

fn gigaam_audio_requirements() -> AudioInputRequirements {
    AudioInputRequirements {
        sample_rate_hz: gigaam::SAMPLE_RATE,
        channels: 1,
        chunk_size_samples: gigaam::CHUNK_SAMPLES as u32,
    }
}

fn gigaam_v4_e2e_rnnt_model_descriptor() -> TranscriptionModelDescriptor {
    TranscriptionModelDescriptor {
        id: GIGAAM_MODEL_V4_E2E_RNNT_ID.to_string(),
        label: "v4".to_string(),
        localized_labels: Default::default(),
        description:
            "Russian and English with punctuation and capitalization. Quantized int8, CPU inference."
                .to_string(),
        lifecycle: ModelLifecycle::Current,
        highlights: ModelHighlights {
            strengths: vec![ModelStrength::WritesWhileSpeaking],
            limit: ModelLimit::RussianAndEnglishOnly,
        },
        download_size_bytes: Some(GIGAAM_V4_RNNT_STREAM_BYTES),
        recommended_memory_bytes: Some(2_000_000_000),
        supported_languages: vec!["ru".to_string(), "en".to_string()],
        capabilities: TranscriptionCapabilities {
            supports_streaming: true,
            supports_batch_transcription: false,
            supports_language_auto_detect: true,
            supports_word_timestamps: true,
            supports_partial_results: true,
        },
        audio_input: gigaam_audio_requirements(),
        available_in_app: true,
        availability_note: None,
        unavailable_reason: None,
        backends: vec![gigaam_ort_backend()],
        recommended_backend_id: ORT_BACKEND_ID.to_string(),
    }
}

fn gigaam_ort_backend() -> TranscriptionRuntimeBackendDescriptor {
    TranscriptionRuntimeBackendDescriptor {
        id: ORT_BACKEND_ID.to_string(),
        label: "ONNX Runtime".to_string(),
        description: "CPU inference with the bundled ONNX Runtime.".to_string(),
        recommended: true,
        available_in_app: true,
        availability_note: None,
        assets: ModelAssetSource::Files {
            artifacts: vec![ModelArtifactDescriptor {
                id: GIGAAM_V4_RNNT_STREAM_ARTIFACT_ID.to_string(),
                label: "Hugging Face".to_string(),
                description: "Unofficial streaming ONNX conversion (int8) of GigaAM v4. Credits in docs/licenses/gigaam-MIT.md."
                    .to_string(),
                provider: "huggingface".to_string(),
                repository: GIGAAM_V4_RNNT_STREAM_REPOSITORY.to_string(),
                revision: Some(GIGAAM_V4_RNNT_STREAM_REVISION.to_string()),
                file_format: "onnx".to_string(),
                download_size_bytes: Some(GIGAAM_V4_RNNT_STREAM_BYTES),
                required_files: vec![
                    "frontend.onnx".to_string(),
                    "step.onnx".to_string(),
                    "decoder.onnx".to_string(),
                    "joint.onnx".to_string(),
                    "pieces.txt".to_string(),
                ],
            }],
        },
    }
}

fn unavailable_profile_error(
    engine: &TranscriptionEngineDescriptor,
    model: &TranscriptionModelDescriptor,
    backend: &TranscriptionRuntimeBackendDescriptor,
) -> String {
    model
        .availability_note
        .clone()
        .or_else(|| backend.availability_note.clone())
        .unwrap_or_else(|| {
            format!(
                "'{} • {} • {}' is declared in the catalog but not available in this app build",
                engine.label, model.label, backend.label
            )
        })
}

fn default_backend_id_string() -> String {
    CANDLE_BACKEND_ID.to_string()
}

fn default_backend_label_string() -> String {
    "Candle".to_string()
}

fn slug_id(value: &str) -> String {
    let mut slug = String::new();
    let mut last_was_dash = false;

    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_was_dash = false;
        } else if !last_was_dash {
            slug.push('-');
            last_was_dash = true;
        }
    }

    slug.trim_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    // SOU-360 AC6
    #[test]
    fn whisper_declares_the_languages_its_runtime_decodes() {
        let runtime: Vec<&str> = (0..=whisper_rs::get_lang_max_id())
            .filter_map(whisper_rs::get_lang_str)
            .collect();
        assert_eq!(
            whisper_turbo_model_descriptor().supported_languages,
            runtime
        );
    }

    // SOU-425 AC1, AC4, AC5
    #[test]
    fn parakeet_offers_ultra_first_and_only_deprecates_v3() {
        let catalog = transcription_engine_catalog();
        let parakeet = catalog.iter().find(|e| e.id == PARAKEET_ENGINE_ID).unwrap();
        let ids: Vec<_> = parakeet.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, [PARAKEET_MODEL_ULTRA_ID, PARAKEET_MODEL_TDT_06B_V3_ID]);
        for model in catalog.iter().flat_map(|engine| &engine.models) {
            let expected = if model.id == PARAKEET_MODEL_TDT_06B_V3_ID {
                ModelLifecycle::Deprecated {
                    advised_model_id: PARAKEET_MODEL_ULTRA_ID.into(),
                }
            } else {
                ModelLifecycle::Current
            };
            assert_eq!(model.lifecycle, expected, "{}", model.id);
        }
    }

    // SOU-425 AC3, AC6
    #[test]
    fn parakeet_v3_stays_selectable_and_is_what_the_engine_alone_means() {
        for model in [Some(PARAKEET_MODEL_TDT_06B_V3_ID), Some(""), None] {
            let profile =
                resolve_transcription_profile(Some(PARAKEET_ENGINE_ID), model, None).unwrap();
            assert_eq!(profile.model_id, PARAKEET_MODEL_TDT_06B_V3_ID, "{model:?}");
            assert!(create_engine(&profile).is_ok());
        }
    }

    #[test]
    fn parakeet_declares_its_25_languages() {
        let declared = parakeet_tdt_06b_v3_model_descriptor().supported_languages;
        let distinct: std::collections::HashSet<_> = declared.iter().collect();
        assert_eq!(distinct.len(), 25);
        assert_eq!(declared.len(), 25);
        assert!(declared.iter().all(|tag| tag.len() == 2), "{declared:?}");
    }

    #[test]
    fn speech_catalogue_keeps_locale_data_and_recovery_reason_without_fake_backends() {
        let available = apple_speech::Availability::Available {
            locale: "en_US".into(),
            locale_names: [("fr".into(), "anglais (États-Unis)".into())].into(),
            installed: false,
        };
        let model = apple_speech_model_for_availability(&available);
        assert!(model.available_in_app);
        assert_eq!(model.supported_languages, ["en_US"]);
        assert_eq!(model.localized_labels["fr"], "anglais (États-Unis)");
        assert_eq!(
            model.backends[0].assets,
            ModelAssetSource::SystemSpeech {
                locale: "en_US".into()
            }
        );
        assert!(model.unavailable_reason.is_none());
        for reason in [
            TranscriptionUnavailableReason::OsUnsupported,
            TranscriptionUnavailableReason::DeviceUnsupported,
            TranscriptionUnavailableReason::BuildUnsupported,
            TranscriptionUnavailableReason::LocaleUnsupported,
            TranscriptionUnavailableReason::AssetsUnsupported,
            TranscriptionUnavailableReason::CheckFailed,
        ] {
            let model =
                apple_speech_model_for_availability(&apple_speech::Availability::Unavailable {
                    reason,
                });
            assert!(!model.available_in_app);
            assert!(model.backends.is_empty());
            assert!(model.supported_languages.is_empty());
            assert_eq!(model.unavailable_reason, Some(reason));
        }
    }

    #[test]
    fn speaker_wire_encoding_matches_as_str() {
        for speaker in [Speaker::Me, Speaker::Them] {
            let json = serde_json::to_string(&speaker).unwrap();
            assert_eq!(json, format!("\"{}\"", speaker.as_str()));
            assert_eq!(serde_json::from_str::<Speaker>(&json).unwrap(), speaker);
            assert_eq!(Speaker::parse(speaker.as_str()), Some(speaker));
        }
    }

    #[test]
    fn legacy_speaker_labels_deserialize_to_none() {
        for raw in ["spk:1", "spk:abc", "garbage", ""] {
            let json = format!(
                r#"{{"text":"x","start_time":0.0,"end_time":1.0,"is_final":true,"speaker":"{raw}"}}"#
            );
            let segment: TranscriptionSegment = serde_json::from_str(&json).unwrap();
            assert_eq!(segment.speaker, None, "{raw} should not parse");
        }
    }

    #[test]
    fn missing_speaker_field_deserializes_to_none() {
        let segment: TranscriptionSegment =
            serde_json::from_str(r#"{"text":"x","start_time":0.0,"end_time":1.0,"is_final":true}"#)
                .unwrap();
        assert_eq!(segment.speaker, None);
    }

    const NANO: [&str; 3] = [
        COHERE_ENGINE_ID,
        COHERE_MODEL_TRANSCRIBE_2_NANO_ID,
        ORT_BACKEND_ID,
    ];
    const TURBO: [&str; 3] = [
        WHISPER_ENGINE_ID,
        WHISPER_MODEL_TURBO_ID,
        WHISPER_RS_BACKEND_ID,
    ];

    fn ids(profile: &TranscriptionProfile) -> [&str; 3] {
        [&profile.engine_id, &profile.model_id, &profile.backend_id]
    }

    #[test]
    fn default_profile_uses_cohere_nano() {
        assert_eq!(ids(&default_transcription_profile()), NANO);
    }

    // SOU-427 AC1, AC2
    #[test]
    fn each_interface_language_is_recommended_a_model_that_knows_it() {
        let catalog = transcription_engine_catalog();
        for locale in UiLocale::ALL {
            let expected = match locale {
                UiLocale::Ru => [
                    GIGAAM_ENGINE_ID,
                    GIGAAM_MODEL_V4_E2E_RNNT_ID,
                    ORT_BACKEND_ID,
                ],
                UiLocale::Uk => [PARAKEET_ENGINE_ID, PARAKEET_MODEL_ULTRA_ID, ORT_BACKEND_ID],
                UiLocale::En
                | UiLocale::Fr
                | UiLocale::De
                | UiLocale::Es
                | UiLocale::It
                | UiLocale::PtBr
                | UiLocale::Nl
                | UiLocale::Pl => NANO,
            };
            let profile = recommended_transcription_profile(&catalog, locale);
            assert_eq!(ids(&profile), expected, "{locale:?}");
            for profile in [profile, fallback_transcription_profile()] {
                let model = catalog
                    .iter()
                    .flat_map(|engine| &engine.models)
                    .find(|model| model.id == profile.model_id)
                    .unwrap();
                assert!(
                    model
                        .supported_languages
                        .iter()
                        .any(|tag| UiLocale::from_tag(tag) == Some(locale)),
                    "{} does not know {locale:?}",
                    model.id
                );
                assert_eq!(model.lifecycle, ModelLifecycle::Current, "{}", model.id);
            }
        }
    }

    // SOU-427 AC3
    #[test]
    fn a_recommended_model_this_mac_cannot_run_is_replaced_by_whisper_turbo() {
        let catalog = transcription_engine_catalog();
        for locale in UiLocale::ALL {
            let [engine_id, model_id, _] = recommended_model(locale);
            let mut missing = catalog.clone();
            missing.retain(|engine| engine.id != engine_id);
            let mut unavailable = catalog.clone();
            unavailable
                .iter_mut()
                .flat_map(|engine| &mut engine.models)
                .filter(|model| model.id == model_id)
                .for_each(|model| model.available_in_app = false);
            for catalog in [missing, unavailable] {
                let profile = recommended_transcription_profile(&catalog, locale);
                assert_eq!(ids(&profile), TURBO, "{locale:?}");
            }
        }
    }

    // SOU-409 AC2, AC3: a profile saved without a model id gets the first one.
    #[test]
    fn whisper_offers_turbo_first_then_q5() {
        let cat = transcription_engine_catalog();
        let whisper = cat.iter().find(|e| e.id == WHISPER_ENGINE_ID).unwrap();
        let ids: Vec<_> = whisper.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, [WHISPER_MODEL_TURBO_ID, WHISPER_MODEL_TURBO_Q5_ID]);
        let p = resolve_transcription_profile(Some(WHISPER_ENGINE_ID), None, None).unwrap();
        assert_eq!(p.model_id, WHISPER_MODEL_TURBO_ID);
    }

    // SOU-409
    #[test]
    fn every_model_has_its_own_highlights() {
        let catalog = transcription_engine_catalog();
        let models: Vec<_> = catalog.iter().flat_map(|engine| &engine.models).collect();
        for (index, model) in models.iter().enumerate() {
            let strengths = &model.highlights.strengths;
            assert!((1..=2).contains(&strengths.len()), "{}", model.id);
            for other in &models[..index] {
                assert_ne!(
                    model.highlights, other.highlights,
                    "{} {}",
                    model.id, other.id
                );
            }
        }
    }

    // SOU-409 AC1, AC2
    #[test]
    fn each_whisper_model_has_its_own_file() {
        let artifact = |model| {
            let profile =
                resolve_transcription_profile(Some(WHISPER_ENGINE_ID), Some(model), None).unwrap();
            resolve_transcription_artifact(&profile).unwrap()
        };
        let turbo = artifact(WHISPER_MODEL_TURBO_ID);
        assert_eq!(turbo.required_files, ["ggml-large-v3-turbo.bin"]);
        assert_eq!(turbo.download_size_bytes, Some(1_620_000_000));
        let q5 = artifact(WHISPER_MODEL_TURBO_Q5_ID);
        assert_eq!(q5.required_files, ["ggml-large-v3-turbo-q5_0.bin"]);
        assert_eq!(q5.download_size_bytes, Some(574_041_195));
        assert_ne!(q5.id, turbo.id);
    }

    #[test]
    fn catalog_contains_both_kyutai_models() {
        let cat = transcription_engine_catalog();
        let kyutai = cat.iter().find(|e| e.id == KYUTAI_ENGINE_ID).unwrap();
        assert!(kyutai.models.iter().any(|m| m.id == KYUTAI_MODEL_ID));
        assert!(kyutai.models.iter().any(|m| m.id == KYUTAI_MODEL_2_6B_ID));
        assert!(cat.iter().any(|e| e.id == WHISPER_ENGINE_ID));
        assert!(cat.iter().any(|e| e.id == PARAKEET_ENGINE_ID));
        assert!(cat.iter().any(|e| e.id == GIGAAM_ENGINE_ID));
    }

    #[test]
    fn kyutai_2_6b_catalog_notes_missing_pause_heads() {
        let cat = transcription_engine_catalog();
        let kyutai = cat.iter().find(|e| e.id == KYUTAI_ENGINE_ID).unwrap();
        let model = kyutai
            .models
            .iter()
            .find(|m| m.id == KYUTAI_MODEL_2_6B_ID)
            .unwrap();
        assert!(
            model.description.contains("no pause detector"),
            "2.6B catalog should say this checkpoint has no pause detector: {}",
            model.description
        );
    }

    #[test]
    fn resolve_profile_defaults() {
        let p = resolve_transcription_profile(None, None, None).unwrap();
        assert_eq!(ids(&p), NANO);
    }

    #[test]
    fn resolve_profile_valid() {
        let p = resolve_transcription_profile(
            Some(KYUTAI_ENGINE_ID),
            Some(KYUTAI_MODEL_2_6B_ID),
            Some(CANDLE_BACKEND_ID),
        )
        .unwrap();
        assert_eq!(p.engine_id, KYUTAI_ENGINE_ID);
        assert_eq!(p.model_id, KYUTAI_MODEL_2_6B_ID);
        assert_eq!(p.backend_id, CANDLE_BACKEND_ID);
    }

    #[test]
    fn resolve_profile_unknown_engine() {
        let r = resolve_transcription_profile(
            Some("nonexistent"),
            Some(KYUTAI_MODEL_ID),
            Some(CANDLE_BACKEND_ID),
        );
        assert!(r.is_err());
    }

    #[test]
    fn resolve_profile_unknown_model() {
        let r = resolve_transcription_profile(
            Some(KYUTAI_ENGINE_ID),
            Some("nonexistent"),
            Some(CANDLE_BACKEND_ID),
        );
        assert!(r.is_err());
    }

    #[test]
    fn resolve_profile_unknown_backend() {
        let r = resolve_transcription_profile(
            Some(KYUTAI_ENGINE_ID),
            Some(KYUTAI_MODEL_ID),
            Some("mlx"),
        );
        assert!(r.is_err());
    }

    #[test]
    fn resolve_profile_whisper_turbo() {
        let p = resolve_transcription_profile(
            Some(WHISPER_ENGINE_ID),
            Some(WHISPER_MODEL_TURBO_ID),
            Some(WHISPER_RS_BACKEND_ID),
        )
        .unwrap();
        assert_eq!(p.engine_id, WHISPER_ENGINE_ID);
        assert_eq!(p.model_id, WHISPER_MODEL_TURBO_ID);
        assert_eq!(p.backend_id, WHISPER_RS_BACKEND_ID);
    }

    #[test]
    fn resolve_profile_rejects_old_whisper_ctranslate2_backend() {
        let r = resolve_transcription_profile(
            Some(WHISPER_ENGINE_ID),
            Some(WHISPER_MODEL_TURBO_ID),
            Some(CTRANSLATE2_BACKEND_ID),
        );
        assert!(r.is_err());
    }

    #[test]
    fn resolve_profile_parakeet_tdt_06b_v3() {
        let p = resolve_transcription_profile(
            Some(PARAKEET_ENGINE_ID),
            Some(PARAKEET_MODEL_TDT_06B_V3_ID),
            Some(ORT_BACKEND_ID),
        )
        .unwrap();
        assert_eq!(p.engine_id, PARAKEET_ENGINE_ID);
        assert_eq!(p.model_id, PARAKEET_MODEL_TDT_06B_V3_ID);
        assert_eq!(p.backend_id, ORT_BACKEND_ID);
    }

    #[test]
    fn resolve_profile_gigaam_v4_e2e_rnnt() {
        let p = resolve_transcription_profile(
            Some(GIGAAM_ENGINE_ID),
            Some(GIGAAM_MODEL_V4_E2E_RNNT_ID),
            Some(ORT_BACKEND_ID),
        )
        .unwrap();
        assert_eq!(p.engine_id, GIGAAM_ENGINE_ID);
        assert_eq!(p.model_id, GIGAAM_MODEL_V4_E2E_RNNT_ID);
        assert_eq!(p.backend_id, ORT_BACKEND_ID);
    }

    #[test]
    fn gigaam_artifact_has_streaming_graphs() {
        let profile = resolve_transcription_profile(Some(GIGAAM_ENGINE_ID), None, None).unwrap();
        let artifact = resolve_transcription_artifact(&profile).unwrap();
        assert_eq!(artifact.file_format, "onnx");
        assert_eq!(artifact.repository, GIGAAM_V4_RNNT_STREAM_REPOSITORY);
        assert_eq!(
            artifact.revision.as_deref(),
            Some(GIGAAM_V4_RNNT_STREAM_REVISION)
        );
        for file in [
            "frontend.onnx",
            "step.onnx",
            "decoder.onnx",
            "joint.onnx",
            "pieces.txt",
        ] {
            assert!(
                artifact.required_files.iter().any(|f| f == file),
                "missing {file}"
            );
        }
        assert!(!artifact.required_files.iter().any(|f| f == "config.json"));
    }

    #[test]
    fn create_engine_parakeet() {
        let profile = resolve_transcription_profile(
            Some(PARAKEET_ENGINE_ID),
            Some(PARAKEET_MODEL_TDT_06B_V3_ID),
            Some(ORT_BACKEND_ID),
        )
        .unwrap();
        let engine = create_engine(&profile).unwrap();
        let reqs = engine.audio_requirements();
        assert_eq!(reqs.sample_rate_hz, 16_000);
        assert_eq!(reqs.chunk_size_samples, batch_windows::CHUNK_SAMPLES as u32);
    }

    #[test]
    fn parakeet_artifact_has_int8_onnx_files() {
        let profile = resolve_transcription_profile(
            Some(PARAKEET_ENGINE_ID),
            Some(PARAKEET_MODEL_TDT_06B_V3_ID),
            Some(ORT_BACKEND_ID),
        )
        .unwrap();
        let artifact = resolve_transcription_artifact(&profile).unwrap();
        assert_eq!(artifact.file_format, "onnx");
        assert!(
            artifact
                .required_files
                .iter()
                .any(|f| f == "encoder-model.int8.onnx")
        );
        assert!(
            artifact
                .required_files
                .iter()
                .any(|f| f == "decoder_joint-model.int8.onnx")
        );
        assert!(artifact.required_files.iter().any(|f| f == "vocab.txt"));
        // config.json must NOT be listed: it would trigger the Kyutai-specific
        // config-discovery path in the downloader.
        assert!(!artifact.required_files.iter().any(|f| f == "config.json"));
    }

    // SOU-423 AC2
    #[test]
    fn cohere_nano_runs_on_its_own_files() {
        let profile = resolve_transcription_profile(Some(COHERE_ENGINE_ID), None, None).unwrap();
        assert_eq!(profile.model_id, COHERE_MODEL_TRANSCRIBE_2_NANO_ID);
        assert_eq!(profile.backend_id, ORT_BACKEND_ID);
        assert!(create_engine(&profile).is_ok());
        let artifact = resolve_transcription_artifact(&profile).unwrap();
        assert_eq!(
            artifact.required_files,
            [
                "encoder_model_quantized.onnx",
                "decoder_model_merged_quantized.onnx",
                "tokenizer.json",
            ]
        );
    }

    #[test]
    fn resolve_profile_trims_whitespace() {
        let p = resolve_transcription_profile(
            Some("  kyutai  "),
            Some("  stt-1b-en_fr  "),
            Some("  candle  "),
        )
        .unwrap();
        assert_eq!(p.engine_id, KYUTAI_ENGINE_ID);
        assert_eq!(p.model_id, KYUTAI_MODEL_ID);
        assert_eq!(p.backend_id, CANDLE_BACKEND_ID);
    }

    #[test]
    fn resolve_profile_empty_uses_defaults() {
        let p = resolve_transcription_profile(Some(""), Some(""), Some("")).unwrap();
        assert_eq!(ids(&p), NANO);
    }

    #[test]
    fn resolve_artifact_for_kyutai_2_6b() {
        let profile = resolve_transcription_profile(
            Some(KYUTAI_ENGINE_ID),
            Some(KYUTAI_MODEL_2_6B_ID),
            Some(CANDLE_BACKEND_ID),
        )
        .unwrap();
        let artifact = resolve_transcription_artifact(&profile).unwrap();
        assert_eq!(artifact.repository, "kyutai/stt-2.6b-en-candle");
    }

    #[test]
    fn create_engine_kyutai() {
        let profile = kyutai_1b_profile();
        let e = create_engine(&profile);
        assert!(e.is_ok());
    }

    #[test]
    fn create_engine_whisper() {
        let profile = resolve_transcription_profile(
            Some(WHISPER_ENGINE_ID),
            Some(WHISPER_MODEL_TURBO_ID),
            Some(WHISPER_RS_BACKEND_ID),
        )
        .unwrap();
        let e = create_engine(&profile);
        assert!(e.is_ok());
    }

    #[test]
    fn whisper_engine_audio_requirements() {
        let engine = whisper::WhisperEngine::new();
        let reqs = engine.audio_requirements();
        assert_eq!(reqs.sample_rate_hz, 16_000);
        assert_eq!(reqs.channels, 1);
        assert!(reqs.chunk_size_samples > 0);
    }

    #[test]
    fn whisper_artifact_has_ggml_file() {
        let profile = resolve_transcription_profile(
            Some(WHISPER_ENGINE_ID),
            Some(WHISPER_MODEL_TURBO_ID),
            Some(WHISPER_RS_BACKEND_ID),
        )
        .unwrap();
        let artifact = resolve_transcription_artifact(&profile).unwrap();
        assert_eq!(artifact.file_format, "ggml");
        assert!(artifact.required_files.iter().any(|f| f.ends_with(".bin")));
    }

    #[test]
    fn create_engine_unknown_backend() {
        let profile = TranscriptionProfile {
            backend_id: "unknown".into(),
            backend_label: "Unknown".into(),
            ..default_transcription_profile()
        };
        let e = create_engine(&profile);
        assert!(e.is_err());
    }

    #[test]
    fn slug_id_basic() {
        let p = TranscriptionProfile::from_legacy_engine("My Custom Engine");
        assert_eq!(p.engine_id, "my-custom-engine");
    }

    #[test]
    fn slug_id_consecutive_specials() {
        let p = TranscriptionProfile::from_legacy_engine("Engine!!!Version");
        assert_eq!(p.engine_id, "engine-version");
    }

    #[test]
    fn slug_id_empty() {
        let p = TranscriptionProfile::from_legacy_engine("");
        assert_eq!(p.engine_id, KYUTAI_ENGINE_ID);
    }

    #[test]
    fn from_legacy_engine_empty() {
        let p = TranscriptionProfile::from_legacy_engine("");
        assert_eq!(p.engine_id, KYUTAI_ENGINE_ID);
        assert_eq!(p.model_id, KYUTAI_MODEL_ID);
        assert_eq!(p.backend_id, CANDLE_BACKEND_ID);
    }

    #[test]
    fn from_legacy_engine_kyutai_case() {
        let p = TranscriptionProfile::from_legacy_engine("Kyutai STT");
        assert_eq!(p.engine_id, KYUTAI_ENGINE_ID);
    }

    #[test]
    fn from_legacy_engine_custom() {
        let p = TranscriptionProfile::from_legacy_engine("Some Custom Engine");
        assert!(!p.engine_id.is_empty());
        assert_eq!(p.engine_id, "some-custom-engine");
        assert_eq!(p.model_id, "legacy");
        assert_eq!(p.backend_id, CANDLE_BACKEND_ID);
    }

    #[test]
    fn whisper_engine_reset_clears_buffer() {
        let mut engine = whisper::WhisperEngine::new();
        // reset_state should not fail on a fresh engine
        assert!(engine.reset_state().is_ok());
    }

    #[test]
    fn whisper_engine_flush_without_load_returns_error() {
        let mut engine = whisper::WhisperEngine::new();
        assert!(engine.flush().is_err());
    }

    #[test]
    fn whisper_engine_transcribe_without_load_returns_error() {
        let mut engine = whisper::WhisperEngine::new();
        let audio = vec![0.0f32; 16_000];
        assert!(engine.transcribe(&audio, None).is_err());
    }

    #[test]
    fn create_engine_whisper_returns_correct_audio_requirements() {
        let profile = resolve_transcription_profile(
            Some(WHISPER_ENGINE_ID),
            Some(WHISPER_MODEL_TURBO_ID),
            Some(WHISPER_RS_BACKEND_ID),
        )
        .unwrap();
        let engine = create_engine(&profile).unwrap();
        let reqs = engine.audio_requirements();
        assert_eq!(reqs.sample_rate_hz, 16_000);
        assert_ne!(
            reqs.chunk_size_samples,
            crate::constants::MIMI_FRAME_SIZE as u32
        );
    }

    /// The declaration made before a load must be what the engine itself
    /// reports, or capture would start at a rate the session then refuses.
    #[test]
    fn declared_capture_matches_what_each_engine_reports() {
        let profiles = [
            kyutai_1b_profile(),
            resolve_transcription_profile(Some(GIGAAM_ENGINE_ID), None, None).unwrap(),
            resolve_transcription_profile(
                Some(KYUTAI_ENGINE_ID),
                Some(KYUTAI_MODEL_2_6B_ID),
                Some(CANDLE_BACKEND_ID),
            )
            .unwrap(),
            resolve_transcription_profile(
                Some(WHISPER_ENGINE_ID),
                Some(WHISPER_MODEL_TURBO_ID),
                Some(WHISPER_RS_BACKEND_ID),
            )
            .unwrap(),
            resolve_transcription_profile(
                Some(PARAKEET_ENGINE_ID),
                Some(PARAKEET_MODEL_TDT_06B_V3_ID),
                Some(ORT_BACKEND_ID),
            )
            .unwrap(),
            resolve_transcription_profile(
                Some(PARAKEET_ENGINE_ID),
                Some(PARAKEET_MODEL_ULTRA_ID),
                Some(ORT_BACKEND_ID),
            )
            .unwrap(),
            resolve_transcription_profile(
                Some(COHERE_ENGINE_ID),
                Some(COHERE_MODEL_TRANSCRIBE_2_NANO_ID),
                Some(ORT_BACKEND_ID),
            )
            .unwrap(),
        ];
        for profile in profiles {
            let engine = create_engine(&profile).unwrap();
            assert_eq!(
                declared_capture(&profile),
                Some(DeclaredCapture {
                    audio: engine.audio_requirements(),
                    mic_gain: engine.mic_gain(),
                    supports_diarization: engine.supports_diarization(),
                }),
                "{}",
                profile.engine_id
            );
        }
    }

    #[test]
    fn apple_speech_declares_no_capture_before_its_assets_load() {
        let profile = TranscriptionProfile {
            engine_id: APPLE_SPEECH_ENGINE_ID.into(),
            backend_id: APPLE_SPEECH_BACKEND_ID.into(),
            model_id: APPLE_SPEECH_MODEL_ID.into(),
            ..default_transcription_profile()
        };
        assert_eq!(declared_capture(&profile), None);
        let unknown = TranscriptionProfile {
            engine_id: "another-engine".into(),
            ..default_transcription_profile()
        };
        assert_eq!(declared_capture(&unknown), None);
    }

    #[test]
    fn create_engine_kyutai_returns_correct_audio_requirements() {
        let profile = kyutai_1b_profile();
        let engine = create_engine(&profile).unwrap();
        let reqs = engine.audio_requirements();
        assert_eq!(reqs.sample_rate_hz, crate::constants::SAMPLE_RATE);
        assert_eq!(
            reqs.chunk_size_samples,
            crate::constants::MIMI_FRAME_SIZE as u32
        );
    }
}
