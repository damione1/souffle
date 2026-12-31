mod audio_vad;
pub use audio_vad::{SharedVadEngine, speech_span};
pub(crate) mod learned_pair;
pub(crate) mod lexicon;
pub mod pasted_zone;
pub mod session_terms;
pub mod soundex;
mod text_dictionary;
pub(crate) use text_dictionary::elision_len;
pub(crate) mod text_filler;
mod text_whitespace;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::i18n::UiLocale;

// ── Typed enums (no magic strings) ─────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioFilterKind {
    SileroVad,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextFilterKind {
    FillerRemoval,
    WhitespaceNormalization,
    DictionaryCorrection,
}

// ── Contracts ──────────────────────────────────────────

/// Audio-level gate applied BEFORE engine sees audio.
/// Returns true = forward frame, false = suppress.
pub trait AudioFilter: Send {
    fn kind(&self) -> AudioFilterKind;
    fn process(&mut self, audio: &[f32]) -> bool;
    fn reset(&mut self);
    /// Why it forwards audio that it could not judge.
    fn failure(&self) -> Option<&str> {
        None
    }
}

/// Text-level transform applied AFTER engine transcription.
pub trait TextFilter: Send {
    fn kind(&self) -> TextFilterKind;
    fn apply(&self, text: &str) -> String;
    fn apply_in(&self, text: &str, _language: Option<&str>) -> String {
        self.apply(text)
    }
}

// ── Composable Chains ──────────────────────────────────

pub struct AudioFilterChain {
    filters: Vec<Box<dyn AudioFilter>>,
}

impl AudioFilterChain {
    pub fn new(filters: Vec<Box<dyn AudioFilter>>) -> Self {
        Self { filters }
    }

    /// ALL filters must pass for the frame to be forwarded.
    pub fn process(&mut self, audio: &[f32]) -> bool {
        self.filters.iter_mut().all(|f| f.process(audio))
    }

    pub fn reset(&mut self) {
        for f in &mut self.filters {
            f.reset();
        }
    }

    pub fn failure(&self) -> Option<&str> {
        self.filters.iter().find_map(|f| f.failure())
    }
}

pub struct TextFilterChain {
    filters: Vec<Box<dyn TextFilter>>,
}

impl TextFilterChain {
    pub fn new(filters: Vec<Box<dyn TextFilter>>) -> Self {
        Self { filters }
    }

    pub fn apply(&self, text: &str) -> String {
        self.apply_in(text, None)
    }

    /// Sequential transform, short-circuit on empty. `language` is the tag
    /// the engine reports for the text.
    pub fn apply_in(&self, text: &str, language: Option<&str>) -> String {
        let mut result = text.to_string();
        for f in &self.filters {
            if result.is_empty() {
                return result;
            }
            result = f.apply_in(&result, language);
        }
        result
    }
}

// ── Pipeline Config DTO ────────────────────────────────

#[derive(Debug, Clone)]
pub struct PipelineConfig {
    /// Silero model gating the audio; `None` runs without a voice gate.
    pub vad_model_path: Option<PathBuf>,
    pub filler_removal_enabled: bool,
    pub dictionary_correction_enabled: bool,
    /// Tells a filler from a word of the user's language.
    pub ui_locale: UiLocale,
}

// ── Dictionary DTO ─────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DictionaryEntry {
    pub id: i64,
    pub term: String,
    /// Other spellings the term is dictated as, separated by commas (e.g.
    /// "vésix, vee six" for "V6"). Each one dictated exactly, whatever its
    /// case, is replaced by the term; nothing that merely sounds like it is.
    pub pronunciation: Option<String>,
    pub category: Option<String>,
    pub created_at: String,
    /// The aliases learned automatically that the user has not checked yet.
    pub to_review: Vec<UnreviewedAlias>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreviewedAlias {
    pub alias: String,
    /// The home reminder was closed while it was counting this alias.
    pub reminder_dismissed: bool,
}

pub(crate) fn pronunciation_aliases(term: &str, pronunciation: Option<&str>) -> Vec<String> {
    let term_lower = term.to_lowercase();
    let Some(raw) = pronunciation.map(str::trim).filter(|p| !p.is_empty()) else {
        return Vec::new();
    };
    raw.split(',')
        .map(str::trim)
        .filter(|alias| !alias.is_empty() && alias.to_lowercase() != term_lower)
        .map(ToString::to_string)
        .collect()
}

// ── VAD model path resolution ──────────────────────────

const VAD_MODEL_FILENAME: &str = "silero_vad_v4.onnx";

/// Resolve the Silero VAD model file path.
pub fn resolve_vad_model_path() -> Option<PathBuf> {
    let path = crate::ort_runtime::resolve_resource(VAD_MODEL_FILENAME);
    if let Some(ref p) = path {
        tracing::info!(path = %p.display(), "Found Silero VAD model");
    } else {
        tracing::warn!("Silero VAD model ({VAD_MODEL_FILENAME}) not found");
    }
    path
}

// ── Factory functions ──────────────────────────────────

/// Load the Silero VAD model once so later sessions can reuse it through
/// [`build_audio_filters`] instead of rebuilding the ONNX session (SOU-286).
pub fn load_vad_engine(model_path: &Path) -> Result<SharedVadEngine, String> {
    audio_vad::load_engine(model_path)
}

/// How a job that cannot do without speech detection gets it, from the path of
/// the model and the rate of its audio.
pub type SpeechDetectorLoader = fn(Option<&Path>, u32) -> Result<AudioFilterChain, String>;

pub fn load_speech_detector(
    model_path: Option<&Path>,
    source_sample_rate: u32,
) -> Result<AudioFilterChain, String> {
    let engine = load_vad_engine(model_path.ok_or("Silero VAD model not found")?)?;
    Ok(AudioFilterChain::new(vec![Box::new(
        audio_vad::SileroVadFilter::from_engine(engine, source_sample_rate),
    )]))
}

/// Build the session's audio gate. `shared_vad` is an engine already loaded
/// from `config.vad_model_path` (see [`load_vad_engine`]); when given it is
/// reset and reused, otherwise a new ONNX session is built for this call.
/// Without a model path the chain is empty and forwards everything.
pub fn build_audio_filters(
    config: &PipelineConfig,
    source_sample_rate: u32,
    shared_vad: Option<SharedVadEngine>,
) -> AudioFilterChain {
    let mut filters: Vec<Box<dyn AudioFilter>> = Vec::new();
    if let Some(engine) = shared_vad {
        filters.push(Box::new(audio_vad::SileroVadFilter::from_engine(
            engine,
            source_sample_rate,
        )));
    } else if let Some(model_path) = &config.vad_model_path {
        match load_vad_engine(model_path) {
            Ok(engine) => filters.push(Box::new(audio_vad::SileroVadFilter::from_engine(
                engine,
                source_sample_rate,
            ))),
            Err(e) => {
                tracing::warn!("Failed to create Silero VAD filter, skipping: {e}");
            }
        }
    }
    AudioFilterChain::new(filters)
}

pub fn build_text_filters(
    config: &PipelineConfig,
    dictionary: Vec<DictionaryEntry>,
    session_terms: &[String],
    session_corrections: &[session_terms::SessionCorrection],
) -> TextFilterChain {
    let mut filters: Vec<Box<dyn TextFilter>> = Vec::new();
    if config.filler_removal_enabled {
        filters.push(Box::new(text_filler::FillerRemovalFilter::new(
            config.ui_locale,
        )));
    }
    if config.dictionary_correction_enabled
        && (!dictionary.is_empty() || !session_terms.is_empty() || !session_corrections.is_empty())
    {
        let filter = if session_corrections.is_empty() {
            text_dictionary::DictionaryFilter::with_session_terms(dictionary, session_terms)
        } else {
            text_dictionary::DictionaryFilter::with_session_hints(
                dictionary,
                session_terms,
                session_corrections,
            )
        };
        filters.push(Box::new(filter));
    }
    // Whitespace normalization always runs last to clean up artifacts from previous filters
    filters.push(Box::new(text_whitespace::WhitespaceNormFilter));
    TextFilterChain::new(filters)
}

/// The dictionary pass over a finished dictation. An engine that emits one
/// word per segment never shows the live chain a term or an alias of several
/// words; the assembled text does.
pub fn correct_dictation(dictionary: Vec<DictionaryEntry>, text: &str) -> String {
    text_dictionary::DictionaryFilter::for_finished_dictation(dictionary).apply(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_chain_empty_always_passes() {
        let mut chain = AudioFilterChain::new(vec![]);
        assert!(chain.process(&[0.0; 512]));
    }

    #[test]
    fn text_chain_empty_passes_through() {
        let chain = TextFilterChain::new(vec![]);
        assert_eq!(chain.apply("hello"), "hello");
    }

    #[test]
    fn text_chain_short_circuits_on_empty() {
        let chain = TextFilterChain::new(vec![
            Box::new(text_filler::FillerRemovalFilter::new(UiLocale::En)),
            Box::new(text_whitespace::WhitespaceNormFilter),
        ]);
        assert_eq!(chain.apply(""), "");
    }

    /// Regression check for the bundled ONNX Runtime dylib: actually loads it
    /// via ort load-dynamic and runs Silero VAD inference. Catches dylib/API
    /// version mismatches (e.g. ort api-24 vs an older bundled runtime).
    /// Skips when the bundled resources are not present (e.g. bare CI).
    #[test]
    fn silero_vad_runs_against_bundled_ort_dylib() {
        let Some(model_path) = resolve_vad_model_path() else {
            eprintln!("skipping: silero_vad_v4.onnx not found");
            return;
        };
        if crate::ort_runtime::resolve_resource("libonnxruntime.dylib").is_none() {
            eprintln!("skipping: libonnxruntime.dylib not found");
            return;
        }
        // Single, bounded ort init for every Silero test (SOU-132): ort's own
        // lazy init must never race `ensure_ort_initialized` on another thread.
        crate::ort_runtime::ensure_ort_initialized_for_test();

        let config = PipelineConfig {
            vad_model_path: Some(model_path),
            filler_removal_enabled: false,
            dictionary_correction_enabled: false,
            ui_locale: UiLocale::En,
        };
        let mut chain = build_audio_filters(&config, 16_000, None);
        // If the dylib failed to load, the VAD filter was silently skipped and
        // the empty chain would forward silence — which must be suppressed.
        let silence = vec![0.0f32; 480 * 4];
        assert!(
            !chain.process(&silence),
            "VAD did not gate silence — Silero filter missing (ort dylib load failed?)"
        );
    }

    /// Speech in the first 90 ms, silence in the last 480 ms: the block
    /// must be fed. Overwriting with the last 30 ms (SOU-067) returned
    /// silence once hangover expired inside the same call.
    #[test]
    fn silero_mixed_block_feeds_when_speech_is_not_last_frame() {
        let Some(model_path) = resolve_vad_model_path() else {
            eprintln!("skipping: silero_vad_v4.onnx not found");
            return;
        };
        if crate::ort_runtime::resolve_resource("libonnxruntime.dylib").is_none() {
            eprintln!("skipping: libonnxruntime.dylib not found");
            return;
        }
        // Single, bounded ort init for every Silero test (SOU-132): ort's own
        // lazy init must never race `ensure_ort_initialized` on another thread.
        crate::ort_runtime::ensure_ort_initialized_for_test();

        let mut vad = match audio_vad::SileroVadFilter::new(&model_path, 16_000) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("skipping: Silero VAD init failed: {e}");
                return;
            }
        };

        // 90 ms of a voiced-ish harmonic stack (onset is 2 frames), then
        // 480 ms of silence — hangover is 450 ms, so the last 30 ms is
        // true silence and would have overwritten the verdict.
        let mut block = Vec::with_capacity(480 * 19);
        for i in 0..(480 * 3) {
            let t = i as f32 / 16_000.0;
            block.push(
                (t * 120.0 * std::f32::consts::TAU).sin() * 0.35
                    + (t * 240.0 * std::f32::consts::TAU).sin() * 0.2
                    + (t * 360.0 * std::f32::consts::TAU).sin() * 0.1,
            );
        }
        block.extend(std::iter::repeat_n(0.0f32, 480 * 16));

        let mut probe = match audio_vad::SileroVadFilter::new(&model_path, 16_000) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("skipping: Silero VAD init failed: {e}");
                return;
            }
        };
        if !probe.process(&block[..480 * 3]) {
            eprintln!("skipping: synthetic voice not detected by Silero");
            return;
        }

        assert!(
            vad.process(&block),
            "mixed block with early speech must be fed (SOU-067 OR-accumulate)"
        );
    }

    /// SOU-286: a reused Silero engine must segment exactly like a fresh one.
    /// The fixture ends mid-speech, so without a full reset the second
    /// session would inherit the open gate (in_speech/hangover) and the LSTM
    /// state, and flag its leading silence as speech.
    #[test]
    fn reused_silero_engine_segments_like_a_fresh_session() {
        let Some(model_path) = resolve_vad_model_path() else {
            eprintln!("skipping: silero_vad_v4.onnx not found");
            return;
        };
        if crate::ort_runtime::resolve_resource("libonnxruntime.dylib").is_none() {
            eprintln!("skipping: libonnxruntime.dylib not found");
            return;
        }
        // Single, bounded ort init for every Silero test (SOU-132).
        crate::ort_runtime::ensure_ort_initialized_for_test();

        let config = PipelineConfig {
            vad_model_path: Some(model_path.clone()),
            filler_removal_enabled: false,
            dictionary_correction_enabled: false,
            ui_locale: UiLocale::En,
        };

        // Real speech (SOU-030 TTS fixture: phrase, 1 s pause, phrase) behind
        // 300 ms of leading silence, in 30 ms blocks.
        let wav = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/audio/sou-030/hesitation-a-gap1000ms.wav");
        let mut reader = hound::WavReader::open(&wav).expect("open SOU-030 fixture");
        assert_eq!(reader.spec().sample_rate, 16_000, "fixture is 16 kHz");
        let mut fixture = vec![0.0f32; 480 * 10];
        fixture.extend(
            reader
                .samples::<i16>()
                .map(|s| f32::from(s.expect("fixture sample")) / 32_768.0),
        );

        let segment = |chain: &mut AudioFilterChain, audio: &[f32]| -> Vec<bool> {
            audio
                .chunks(480)
                .map(|block| chain.process(block))
                .collect()
        };

        let probe = segment(&mut build_audio_filters(&config, 16_000, None), &fixture);
        let Some(last_speech) = probe.iter().rposition(|&speech| speech) else {
            panic!("Silero detected no speech in the SOU-030 fixture");
        };
        // The last true block closes a hangover tail of true blocks; stop a
        // few blocks earlier so the session ends with the gate still open.
        fixture.truncate((last_speech - 4) * 480);

        let fresh = segment(&mut build_audio_filters(&config, 16_000, None), &fixture);
        assert!(!fresh[0], "fixture must start in silence");
        assert!(
            *fresh.last().expect("non-empty fixture"),
            "fixture must end mid-speech to exercise the reset"
        );

        let shared = match load_vad_engine(&model_path) {
            Ok(engine) => engine,
            Err(e) => panic!("Silero VAD init failed: {e}"),
        };
        let first = segment(
            &mut build_audio_filters(&config, 16_000, Some(std::sync::Arc::clone(&shared))),
            &fixture,
        );
        let second = segment(
            &mut build_audio_filters(&config, 16_000, Some(shared)),
            &fixture,
        );

        assert_eq!(first, fresh, "first session on a shared engine");
        assert_eq!(
            second, fresh,
            "second session must not inherit VAD state from the first"
        );
    }

    #[test]
    fn build_text_filters_includes_whitespace_always() {
        let config = PipelineConfig {
            vad_model_path: None,
            filler_removal_enabled: false,
            dictionary_correction_enabled: false,
            ui_locale: UiLocale::En,
        };
        let chain = build_text_filters(&config, vec![], &[], &[]);
        // Whitespace normalization should still clean up
        assert_eq!(chain.apply("  hello   world  "), "hello world");
    }

    #[test]
    fn session_corrections_apply_when_dictionary_correction_enabled() {
        use crate::filter::session_terms::SessionCorrection;
        let config = PipelineConfig {
            vad_model_path: None,
            filler_removal_enabled: false,
            dictionary_correction_enabled: true,
            ui_locale: UiLocale::En,
        };
        let chain = build_text_filters(
            &config,
            vec![],
            &[],
            &[SessionCorrection {
                misspelling: "Kubernetis".to_string(),
                term: "Kubernetes".to_string(),
            }],
        );
        assert_eq!(chain.apply("Kubernetis cluster"), "Kubernetes cluster");
    }

    #[test]
    fn session_corrections_skipped_when_dictionary_correction_disabled() {
        use crate::filter::session_terms::SessionCorrection;
        let config = PipelineConfig {
            vad_model_path: None,
            filler_removal_enabled: false,
            dictionary_correction_enabled: false,
            ui_locale: UiLocale::En,
        };
        let chain = build_text_filters(
            &config,
            vec![],
            &[],
            &[SessionCorrection {
                misspelling: "Kubernetis".to_string(),
                term: "Kubernetes".to_string(),
            }],
        );
        assert_eq!(chain.apply("Kubernetis cluster"), "Kubernetis cluster");
    }

    fn dictionary_entry(term: &str, aliases: Option<&str>) -> DictionaryEntry {
        DictionaryEntry {
            id: 0,
            term: term.to_string(),
            pronunciation: aliases.map(str::to_string),
            category: None,
            created_at: String::new(),
            to_review: Vec::new(),
        }
    }

    fn dictionary_chain(dictionary: Vec<DictionaryEntry>) -> TextFilterChain {
        let config = PipelineConfig {
            vad_model_path: None,
            filler_removal_enabled: false,
            dictionary_correction_enabled: true,
            ui_locale: UiLocale::En,
        };
        build_text_filters(&config, dictionary, &[], &[])
    }

    /// What an engine that emits one word per segment gives the filter,
    /// joined the way the live transcript joins its segments.
    fn word_by_word(chain: &TextFilterChain, text: &str) -> String {
        text.split(' ')
            .map(|word| chain.apply(word))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Names, product names, and names that are also ordinary words.
    fn trial_dictionary() -> Vec<DictionaryEntry> {
        [
            ("Denis", Some("Dennis")),
            ("Anthropic", Some("Antropic")),
            ("Martin", None),
            ("Claude", None),
            ("GitHub", None),
            ("Ollama", Some("Olama")),
            ("Kubernetes", Some("kubes")),
            ("V6", Some("vésix, vee six")),
            ("Damien", None),
            ("Delphine", None),
            ("Mauriac", None),
            ("Alice", None),
            ("Pierre", None),
            ("Rose", None),
            ("Orange", None),
            ("Marc", None),
            ("Rust", None),
            ("Swift", None),
            ("Motion", None),
            ("Shift", None),
            ("Docker", None),
            ("Slint", None),
            ("Tauri", None),
            ("Parakeet", None),
            ("Kyutai", None),
            ("Postgres", None),
            ("Grafana", None),
            ("Soufflé", None),
            ("Toulouse", None),
            ("Nantes", None),
            ("Lucas", None),
            ("Emma", None),
            ("Hugo", None),
            ("Chloé", None),
            ("Jules", None),
            ("Mathis", None),
            ("Nathan", None),
            ("Léa", None),
            ("Inès", None),
            ("Tennyson", None),
        ]
        .into_iter()
        .map(|(term, aliases)| dictionary_entry(term, aliases))
        .collect()
    }

    const COMMON_SENTENCES: &str = include_str!("../../fixtures/dictionary/common-sentences.txt");

    #[test]
    fn an_alias_or_a_term_leaves_common_words_alone() {
        for (term, alias, dictated) in [
            (
                "Denis",
                Some("Dennis"),
                "on est dans le bureau donc on commence",
            ),
            (
                "Anthropic",
                Some("Antropic"),
                "André et Andrew ont un antérieur commun",
            ),
            ("Martin", None, "je viens demain matin"),
            ("Claude", None, "on déploie sur le cloud"),
        ] {
            let chain = dictionary_chain(vec![dictionary_entry(term, alias)]);
            assert_eq!(chain.apply(dictated), dictated, "{term}");
            assert_eq!(
                word_by_word(&chain, dictated),
                dictated,
                "{term}, one word per segment"
            );
        }
    }

    #[test]
    fn a_term_imposes_its_case_and_an_alias_follows_an_elision() {
        let github = dictionary_chain(vec![dictionary_entry("GitHub", None)]);
        assert_eq!(github.apply("pousse sur github"), "pousse sur GitHub");
        assert_eq!(
            word_by_word(&github, "pousse sur github"),
            "pousse sur GitHub"
        );

        let ollama = dictionary_chain(vec![dictionary_entry("Ollama", Some("Olama"))]);
        assert_eq!(ollama.apply("le serveur d'Olama"), "le serveur d'Ollama");
        assert_eq!(
            word_by_word(&ollama, "le serveur d'Olama"),
            "le serveur d'Ollama"
        );
    }

    #[test]
    fn common_sentences_come_out_unchanged_with_a_trial_dictionary() {
        let sentences: Vec<&str> = COMMON_SENTENCES.lines().collect();
        assert!(sentences.len() >= 200, "{} sentences", sentences.len());
        let chain = dictionary_chain(trial_dictionary());
        let changed: Vec<String> = sentences
            .iter()
            .flat_map(|sentence| [chain.apply(sentence), word_by_word(&chain, sentence)])
            .zip(sentences.iter().flat_map(|sentence| [sentence, sentence]))
            .filter(|(filtered, sentence)| filtered != *sentence)
            .map(|(filtered, _)| filtered)
            .collect();
        assert!(
            changed.is_empty(),
            "{} changed: {changed:#?}",
            changed.len()
        );
    }

    #[test]
    fn an_alias_of_several_words_dictated_one_word_per_segment_is_replaced_in_the_final_text() {
        let dictionary = vec![
            dictionary_entry("V6", Some("vee six")),
            dictionary_entry("Visual Studio Code", None),
        ];
        let dictated = "le moteur vee six tourne dans visual studio code";
        let live = word_by_word(&dictionary_chain(dictionary.clone()), dictated);
        assert_eq!(live, dictated);
        assert_eq!(
            correct_dictation(dictionary, &live),
            "le moteur V6 tourne dans Visual Studio Code"
        );
    }

    /// SOU-369: Kyutai may put a comma behind each word of the alias.
    #[test]
    fn commas_heard_inside_an_alias_do_not_keep_it_from_the_final_text() {
        let dictionary = vec![
            dictionary_entry("Visual Studio Code", Some("vise studio")),
            dictionary_entry("FluidChoice", Some("fluid boys")),
            dictionary_entry("Xbox", Some("boys")),
        ];
        let chain = dictionary_chain(dictionary.clone());
        for (dictated, expected) in [
            (
                "ouvre, vise, studio, maintenant.",
                "ouvre, Visual Studio Code, maintenant.",
            ),
            ("essaie fluid, boys, demain", "essaie FluidChoice, demain"),
        ] {
            assert_eq!(
                correct_dictation(dictionary.clone(), &word_by_word(&chain, dictated)),
                expected
            );
        }
    }

    /// SOU-393
    #[test]
    fn ordinary_words_close_to_an_alias_of_several_words_are_kept() {
        let sentence = "Elle a visé le studio du premier étage.";
        for pronunciation in [None, Some("vise studio")] {
            let dictionary = vec![dictionary_entry("Visual Studio Code", pronunciation)];
            let chain = dictionary_chain(dictionary.clone());
            for live in [chain.apply(sentence), word_by_word(&chain, sentence)] {
                assert_eq!(correct_dictation(dictionary.clone(), &live), sentence);
            }
        }
    }

    /// The word by word pass may already have replaced a word of the alias, or
    /// of the term, by the time the whole text is read.
    #[test]
    fn an_alias_of_several_words_is_replaced_when_the_live_pass_changed_one_of_them() {
        let dictionary = vec![
            dictionary_entry("Damien", None),
            dictionary_entry("Damien Goehrig", Some("Damian Gorig")),
            dictionary_entry("FluidChoice", Some("fluid boys")),
            dictionary_entry("Google Chrome", Some("chrome")),
            dictionary_entry("Xbox", Some("boys")),
        ];
        let chain = dictionary_chain(dictionary.clone());
        for (dictated, expected) in [
            ("avec Damian Gorig demain", "avec Damien Goehrig demain"),
            ("essaie fluid boys demain", "essaie FluidChoice demain"),
            ("ouvre google chrome", "ouvre Google Chrome"),
            ("ouvre chrome", "ouvre Google Chrome"),
            ("the boys", "the Xbox"),
        ] {
            for live in [word_by_word(&chain, dictated), chain.apply(dictated)] {
                assert_eq!(
                    correct_dictation(dictionary.clone(), &live),
                    expected,
                    "{live}"
                );
            }
        }
    }

    #[test]
    fn the_second_pass_does_not_double_the_symbol_a_term_starts_with() {
        let dictionary = vec![
            dictionary_entry("@damione1", None),
            dictionary_entry(".NET", Some("net")),
        ];
        let chain = dictionary_chain(dictionary.clone());
        for (dictated, expected) in [
            ("demande à damione1", "demande à @damione1"),
            ("écrit en net", "écrit en .NET"),
        ] {
            assert_eq!(
                correct_dictation(dictionary.clone(), &chain.apply(dictated)),
                expected
            );
        }
    }
}
