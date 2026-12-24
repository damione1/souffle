mod apple;
mod chunking;
pub mod compress;
mod dictation_language;
mod extract;
mod formatters;
mod language;
mod map;
pub mod metrics;
mod ollama;
mod polish;
mod polish_fidelity;
mod polish_outcome;
mod polish_polarity;
mod polish_prompt;
mod polish_repair;
mod prompts;
mod reduce;
mod templates;
mod turns;

use serde::{Deserialize, Serialize};

use crate::apple_intelligence;
use crate::constants::OLLAMA_DEFAULT_URL;
use crate::transcript::{MeetingParticipant, StructuredSummary};

pub use chunking::{ChunkConfig, chunk_transcript, chunk_turns, estimate_tokens};
pub use extract::{extract_structured_summary, parse_structured_summary_response};
pub use language::{
    SummaryLanguage, majority_language_from_segments, resolve_summary_language,
    with_language_instruction,
};
pub use ollama::{OllamaPullProgress, RECOMMENDED_MODEL as RECOMMENDED_OLLAMA_MODEL, pull_model};
pub use polish::{
    AppBranchFallback, AppBranchResolution, DictationPolishResult, TEMPLATE_BULLETS, TEMPLATE_CHAT,
    TEMPLATE_CLEAN, TEMPLATE_CODE, TEMPLATE_EMAIL, TEMPLATE_NO_FILLERS, default_polish_templates,
    dictation_polish_applies, early_polish_dictation_result, effective_template_prompt,
    merge_polish_templates, polish_dictation_text, prewarm_dictation_polish, resolve_app_branch,
};
pub use polish_outcome::{PolishFailure, PolishOutcome, PolishRejection, PolishSkip};
pub use prompts::{
    build_reduce_prompt, build_structured_extract_prompt, build_summarize_prompt,
    format_participants,
};
pub use templates::{
    TEMPLATE_SUMMARY_BRIEF, TEMPLATE_SUMMARY_DEFAULT, TEMPLATE_SUMMARY_DETAILED,
    default_summary_templates, is_builtin_summary_template, merge_summary_templates,
    resolve_summary_template_prompt,
};
pub use turns::{SessionTurn, TurnOrigin, turns_from_segments, turns_from_sessions};

pub const APPLE_INTELLIGENCE_MODEL_ID: &str = "apple-intelligence";
const APPLE_INTELLIGENCE_MODEL_LABEL: &str = "Apple Intelligence";

/// Typed failure from the summary command's orchestration phases. Provider
/// internals retain their existing diagnostic strings at this boundary.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SummaryCommandError {
    #[error("Summary database operation failed: {detail}")]
    Database { detail: String },
    #[error("Transcript has no text")]
    EmptyTranscript,
    #[error("Summary provider unavailable: {detail}")]
    Provider { detail: String },
    #[error("Summary generation failed: {detail}")]
    Generation { detail: String },
    #[error("{}", .reason.message())]
    MeetingInUse {
        reason: crate::meeting_access::MeetingDeleteBlockReason,
    },
}
/// Prose summary is always persisted; structured extraction is best-effort.
/// On extract/parse failure, callers should save prose with no structured data.
pub fn structured_extract_for_persist(
    result: Result<StructuredSummary, String>,
) -> (Option<StructuredSummary>, Option<String>) {
    match result {
        Ok(structured) => (Some(structured), None),
        Err(err) => (None, Some(err)),
    }
}

/// Which phase of summarization a progress event belongs to, so the frontend
/// can show a live stage label ("Summarizing part 3 of 12", "Combining...",
/// "Extracting outcomes...") instead of a silent multi-minute spinner.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SummarizeStage {
    /// Per-chunk map pass over the raw transcript.
    Map,
    /// Reduce pass merging part summaries (one or more rounds).
    Combine,
    /// The single terminal pass producing the user-facing prose summary;
    /// `text` carries real generation tokens for this stage only.
    Final,
    /// Structured outcome extraction (decisions/action items/open questions)
    /// run after the prose summary is complete.
    Extract,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SummarizeProgress {
    pub text: String,
    pub done: bool,
    pub stage: SummarizeStage,
    /// 1-based index of the current unit within `stage`, when applicable
    /// (e.g. chunk number during Map, batch number during Combine).
    pub current: Option<u32>,
    pub total: Option<u32>,
}

impl SummarizeProgress {
    fn stage_marker(stage: SummarizeStage, current: Option<u32>, total: Option<u32>) -> Self {
        Self {
            text: String::new(),
            done: false,
            stage,
            current,
            total,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SummaryProviderKind {
    Ollama,
    AppleIntelligence,
}

impl SummaryProviderKind {
    /// Stored spelling, the same as the JSON one.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::AppleIntelligence => "apple_intelligence",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        [Self::Ollama, Self::AppleIntelligence]
            .into_iter()
            .find(|provider| provider.as_str() == raw)
    }
}

/// Which provider the user wants summaries and dictation polish to use.
///
/// Before this existed the provider was inferred from the selected model id,
/// so a stale Ollama model name silently decided the provider, and an
/// unavailable one silently handed the work to whatever else was around.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SummaryProviderChoice {
    /// Apple Intelligence when this Mac offers it, Ollama otherwise.
    #[default]
    Auto,
    AppleIntelligence,
    Ollama,
}

impl SummaryProviderChoice {
    /// Before this setting existed, a non-empty `ollama_model` *was* the
    /// provider choice. Infer Ollama so an upgrade does not silently switch
    /// those users onto Apple Intelligence under the new Auto default.
    ///
    /// A stored `"auto"` is left alone: the user (or a later save) picked it
    /// on purpose. Only a missing key is inferred.
    pub fn from_stored(stored: Option<Self>, ollama_model: &str) -> Self {
        if let Some(choice) = stored {
            return choice;
        }
        let model = ollama_model.trim();
        if !model.is_empty() && model != APPLE_INTELLIGENCE_MODEL_ID {
            Self::Ollama
        } else {
            Self::Auto
        }
    }
}

/// Why no model could be selected, so the caller can say so instead of
/// quietly doing nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelChoiceError {
    /// The user asked for Apple Intelligence and this Mac cannot provide it.
    AppleIntelligenceUnavailable,
    /// The user asked for Ollama and it has no model this app can use.
    NoOllamaModel,
    /// Nothing at all is available, under `Auto`.
    NoProvider,
}

impl ModelChoiceError {
    pub fn message(&self) -> &'static str {
        match self {
            Self::AppleIntelligenceUnavailable => {
                "Apple Intelligence is selected but is not available on this Mac"
            }
            Self::NoOllamaModel => "Ollama is selected but has no usable model installed",
            Self::NoProvider => {
                "No summary provider is available: Apple Intelligence is unavailable \
                 and Ollama has no usable model"
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SummaryModelDescriptor {
    pub id: String,
    pub label: String,
    pub provider: SummaryProviderKind,
    pub can_summarize: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SummaryProvidersStatus {
    pub ollama_url: String,
    pub ollama_available: bool,
    pub apple_intelligence_available: bool,
    /// True when this build linked the Apple Intelligence stub (no FoundationModels).
    pub apple_intelligence_is_stub: bool,
    /// Machine-readable reason Apple Intelligence is unavailable, `None` when available.
    pub apple_intelligence_unavailable_reason:
        Option<apple_intelligence::AppleIntelligenceUnavailableReason>,
    /// Ollama model recommended by the backend for one-click installation.
    pub recommended_ollama_model: String,
    pub models: Vec<SummaryModelDescriptor>,
}

fn sanitize_summary(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let heading_prefixes = [
        "## ",
        "# ",
        "**Résumé",
        "**Summary",
        "**Synthèse",
        "**Decisions",
        "**Décisions",
    ];

    let mut offset = 0usize;
    for line in trimmed.lines() {
        let candidate = line.trim_start();
        if offset > 0
            && heading_prefixes
                .iter()
                .any(|prefix| candidate.starts_with(prefix))
        {
            return trimmed[offset..].trim_start().to_string();
        }
        offset += line.len() + 1;
    }

    trimmed.to_string()
}

/// Log when the final pass dropped a section its own prompt asked for.
///
/// A small model given many map-stage fact lists concatenates them and stops
/// after `## Summary`. No retry: the live preview streams tokens, so a second
/// `generate` would append a second draft on screen, and a model that
/// concatenated once usually does it again. The warning is how we find out it
/// happened. Only checked for prompts that actually request the section, so a
/// brief-overview template stays quiet.
fn final_summary_is_truncated(summary: &str, final_system_prompt: &str) -> bool {
    final_system_prompt.contains("## Topics")
        && !summary
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case("## Topics"))
}

fn warn_if_final_summary_is_truncated(summary: &str, final_system_prompt: &str) {
    if final_summary_is_truncated(summary, final_system_prompt) {
        tracing::warn!(
            "Final summary is missing the Topics section its prompt required; \
             the model likely concatenated the map chunks"
        );
    }
}

fn apple_model_descriptor() -> SummaryModelDescriptor {
    SummaryModelDescriptor {
        id: APPLE_INTELLIGENCE_MODEL_ID.to_string(),
        label: APPLE_INTELLIGENCE_MODEL_LABEL.to_string(),
        provider: SummaryProviderKind::AppleIntelligence,
        can_summarize: true,
    }
}

pub fn apple_intelligence_available() -> bool {
    if apple_intelligence::is_stub_linked() {
        return false;
    }
    apple::validate_availability().is_ok()
}

fn ollama_url_or_default(ollama_url: &str) -> &str {
    let url = ollama_url.trim();
    if url.is_empty() {
        OLLAMA_DEFAULT_URL
    } else {
        url
    }
}

fn ollama_model_descriptors(installed: &[String]) -> impl Iterator<Item = SummaryModelDescriptor> {
    ollama::sorted_summary_capable_models(installed)
        .into_iter()
        .map(|model| SummaryModelDescriptor {
            id: model.clone(),
            label: model,
            provider: SummaryProviderKind::Ollama,
            can_summarize: true,
        })
}

/// The models a dictation rewrite can choose from. The user is waiting, so
/// Ollama is only asked when Apple Intelligence will not answer.
pub async fn rewrite_models(
    settings: &crate::settings::AppSettings,
) -> Vec<SummaryModelDescriptor> {
    rewrite_models_with(settings, apple_intelligence_available()).await
}

async fn rewrite_models_with(
    settings: &crate::settings::AppSettings,
    apple_available: bool,
) -> Vec<SummaryModelDescriptor> {
    match (settings.summary_provider, apple_available) {
        (SummaryProviderChoice::Auto | SummaryProviderChoice::AppleIntelligence, true) => {
            vec![apple_model_descriptor()]
        }
        (SummaryProviderChoice::AppleIntelligence, false) => Vec::new(),
        (SummaryProviderChoice::Auto, false) | (SummaryProviderChoice::Ollama, _) => {
            let url = ollama_url_or_default(&settings.ollama_url);
            let (_, installed) = ollama::check_available(Some(url)).await;
            ollama_model_descriptors(&installed).collect()
        }
    }
}

/// List every summary provider/model currently available on this machine.
pub async fn check_providers(ollama_url: &str) -> SummaryProvidersStatus {
    let url = ollama_url_or_default(ollama_url);

    let (ollama_available, ollama_models) = ollama::check_available(Some(url)).await;
    let apple_intelligence_is_stub = apple_intelligence::is_stub_linked();
    let apple_intelligence_available = apple_intelligence_available();
    let apple_intelligence_unavailable_reason = apple_intelligence::unavailable_reason();
    if !apple_intelligence_available && let Some(reason) = &apple_intelligence_unavailable_reason {
        tracing::info!(reason = %reason, "Apple Intelligence unavailable");
    }

    let mut models = Vec::new();
    if apple_intelligence_available {
        models.push(apple_model_descriptor());
    }
    models.extend(ollama_model_descriptors(&ollama_models));

    SummaryProvidersStatus {
        ollama_url: url.to_string(),
        ollama_available,
        apple_intelligence_available,
        apple_intelligence_is_stub,
        apple_intelligence_unavailable_reason,
        recommended_ollama_model: ollama::RECOMMENDED_MODEL.to_string(),
        models,
    }
}

pub(crate) fn resolve_provider(model: &str) -> Result<SummaryProviderKind, String> {
    if model.trim() == APPLE_INTELLIGENCE_MODEL_ID {
        if apple_intelligence::is_stub_linked() {
            return Err(
                "Apple Intelligence is not included in this build (FoundationModels stub). \
                 Install a build compiled with Xcode 26+ or use Ollama."
                    .into(),
            );
        }
        apple::validate_availability()?;
        return Ok(SummaryProviderKind::AppleIntelligence);
    }
    ollama::validate_model(model)?;
    Ok(SummaryProviderKind::Ollama)
}

fn chunk_config(provider: SummaryProviderKind) -> ChunkConfig {
    match provider {
        SummaryProviderKind::Ollama => ChunkConfig::OLLAMA,
        SummaryProviderKind::AppleIntelligence => ChunkConfig::APPLE_INTELLIGENCE,
    }
}

/// The model to run, honouring the user's provider choice.
///
/// An explicit choice is never silently traded for the other provider: asking
/// for Apple Intelligence and being served an Ollama model, or the reverse, is
/// how a stale setting turned into "the feature does nothing and says nothing".
pub fn choose_summary_model(
    settings: &crate::settings::AppSettings,
    models: &[SummaryModelDescriptor],
) -> Result<String, ModelChoiceError> {
    let apple = models
        .iter()
        .find(|model| model.provider == SummaryProviderKind::AppleIntelligence)
        .map(|model| model.id.clone());

    let preferred = settings.ollama_model.trim();
    let ollama = models
        .iter()
        .filter(|model| model.provider == SummaryProviderKind::Ollama);
    let ollama: Vec<&SummaryModelDescriptor> = ollama.collect();
    let ollama_choice = ollama
        .iter()
        .find(|model| model.id == preferred)
        .or_else(|| ollama.first())
        .map(|model| model.id.clone());

    match settings.summary_provider {
        SummaryProviderChoice::AppleIntelligence => {
            apple.ok_or(ModelChoiceError::AppleIntelligenceUnavailable)
        }
        SummaryProviderChoice::Ollama => ollama_choice.ok_or(ModelChoiceError::NoOllamaModel),
        SummaryProviderChoice::Auto => apple.or(ollama_choice).ok_or(ModelChoiceError::NoProvider),
    }
}

pub fn pick_summary_model(
    settings: &crate::settings::AppSettings,
    models: &[SummaryModelDescriptor],
) -> Option<String> {
    choose_summary_model(settings, models).ok()
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum GenerationError {
    #[error(transparent)]
    Apple(#[from] apple_intelligence::AppleIntelligenceError),
    #[error("{0}")]
    Provider(String),
}

impl From<String> for GenerationError {
    fn from(detail: String) -> Self {
        Self::Provider(detail)
    }
}

impl GenerationError {
    fn is_context_overflow(&self) -> bool {
        match self {
            Self::Apple(error) => match error {
                apple_intelligence::AppleIntelligenceError::ContextOverflow(_) => true,
                apple_intelligence::AppleIntelligenceError::Timeout(_)
                | apple_intelligence::AppleIntelligenceError::ProcessFailure(_)
                | apple_intelligence::AppleIntelligenceError::FatalBridge(_)
                | apple_intelligence::AppleIntelligenceError::GuardrailViolation(_)
                | apple_intelligence::AppleIntelligenceError::UnsupportedLanguage(_)
                | apple_intelligence::AppleIntelligenceError::Provider(_) => false,
            },
            Self::Provider(_) => false,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn generate_with_provider(
    provider: SummaryProviderKind,
    purpose: apple::RequestPurpose,
    ollama_model: &str,
    ollama_url: &str,
    system: &str,
    prompt: String,
    temperature: f32,
    budget: ollama::GenerationBudget,
    on_chunk: &impl Fn(SummarizeProgress),
    json_format: bool,
) -> Result<String, GenerationError> {
    match provider {
        SummaryProviderKind::Ollama => {
            let client = ollama::http_client()?;
            ollama::generate_stream(
                &client,
                ollama_url,
                ollama_model,
                system,
                prompt,
                budget,
                temperature,
                on_chunk,
                json_format,
            )
            .await
            .map(|output| output.text)
            .map_err(Into::into)
        }
        SummaryProviderKind::AppleIntelligence => {
            let system = system.to_string();
            let max_tokens = apple::response_token_limit(budget);
            // One supervisor owns the helper deadline, termination and reaping.
            let full = match purpose {
                apple::RequestPurpose::DictationPolish { deadline } => {
                    let request = apple_intelligence::GenerationRequest {
                        system_prompt: system,
                        user_content: prompt,
                        temperature,
                        max_tokens,
                    };
                    apple_intelligence::DictationHelper::shared()
                        .generate(request, deadline)
                        .await?
                }
                apple::RequestPurpose::MeetingSummary => {
                    let measurement_context = metrics::context();
                    tokio::task::spawn_blocking(move || {
                        apple::generate_guarded(
                            |attempt_timeout| {
                                apple_intelligence::process_text_with_system_prompt(
                                    &system,
                                    &prompt,
                                    temperature,
                                    max_tokens,
                                    attempt_timeout,
                                )
                            },
                            apple::REQUEST_TIMEOUT,
                            apple::RETRY_BACKOFF,
                            measurement_context
                                .as_ref()
                                .map(|context| (context, temperature)),
                        )
                    })
                    .await
                    .map_err(|e| format!("Apple Intelligence task: {e}"))??
                }
            };
            // FoundationModels has no token-streaming FFI in this build (it needs a
            // callback-based cdecl bridge, and the real Swift side only compiles on
            // CI): deliver the whole response as one chunk. Real generation only
            // ever reaches this branch's on_chunk for the final pass, same as Ollama.
            if !full.is_empty() {
                on_chunk(SummarizeProgress {
                    text: full.clone(),
                    done: false,
                    stage: SummarizeStage::Final,
                    current: None,
                    total: None,
                });
            }
            on_chunk(SummarizeProgress {
                text: String::new(),
                done: true,
                stage: SummarizeStage::Final,
                current: None,
                total: None,
            });
            Ok(full)
        }
    }
}

/// Stream a summary of the transcript using the selected provider.
///
/// `final_system_prompt` is the user-selected summary template (resolved via
/// `resolve_summary_template_prompt`). It replaces the final-pass system
/// prompt only: the map and intermediate merge prompts stay fixed so the
/// user-facing structure is rendered exactly once, by the terminal call.
///
/// `turn_units` is the speaker-labeled transcript when the meeting still has
/// segments; packing those units never splits a turn. Edited prose has no
/// turns and falls back to word chunks.
///
/// `output_language` is injected into the map, merge, and final system
/// prompts. A 7B follows the English instruction language unless told
/// explicitly which language to write in.
#[allow(clippy::too_many_arguments)]
pub fn needs_map(text: &str, model: &str) -> Result<bool, String> {
    Ok(estimate_tokens(text) > chunk_config(resolve_provider(model)?).stuff_token_limit)
}

pub struct CompressedMapInput {
    pub text: String,
    pub turns: Option<Vec<String>>,
}

#[allow(clippy::too_many_arguments)]
pub async fn summarize_stream(
    transcript_text: &str,
    turn_units: Option<&[String]>,
    compressed_map: Option<&CompressedMapInput>,
    notes: Option<&str>,
    participants: &[MeetingParticipant],
    model: &str,
    ollama_base_url: Option<&str>,
    final_system_prompt: &str,
    output_language: SummaryLanguage,
    on_chunk: impl Fn(SummarizeProgress),
) -> Result<String, String> {
    let provider = resolve_provider(model)?;
    let config = chunk_config(provider);
    let ollama_url = ollama_base_url.unwrap_or(OLLAMA_DEFAULT_URL);
    let final_system_prompt = with_language_instruction(final_system_prompt, output_language);
    // Both providers share the same map/merge text today; pick the provider
    // constant so Apple stays on the same language-injection path if they diverge.
    let (map_base, merge_base) = match provider {
        SummaryProviderKind::Ollama => (ollama::MAP_SYSTEM_PROMPT, ollama::MERGE_SYSTEM_PROMPT),
        SummaryProviderKind::AppleIntelligence => {
            (apple::MAP_SYSTEM_PROMPT, apple::MERGE_SYSTEM_PROMPT)
        }
    };
    let map_system_prompt = with_language_instruction(map_base, output_language);
    let merge_system_prompt = with_language_instruction(merge_base, output_language);

    if estimate_tokens(transcript_text) <= config.stuff_token_limit {
        // Single-call path: the whole transcript fits, so this one call IS
        // the final pass and uses the template prompt.
        let full = generate_with_provider(
            provider,
            apple::RequestPurpose::MeetingSummary,
            model,
            ollama_url,
            &final_system_prompt,
            build_summarize_prompt(transcript_text, notes, participants),
            0.2,
            ollama::REDUCE_BUDGET,
            &on_chunk,
            false,
        )
        .await
        .map_err(|e| e.to_string())?;
        let summary = sanitize_summary(&full);
        warn_if_final_summary_is_truncated(&summary, &final_system_prompt);
        return Ok(summary);
    }

    let no_op = |_: SummarizeProgress| {};
    let map_text = compressed_map
        .map(|input| input.text.as_str())
        .unwrap_or(transcript_text);
    let map_turns = compressed_map
        .and_then(|input| input.turns.as_deref())
        .or_else(|| {
            if compressed_map.is_none() {
                turn_units
            } else {
                None
            }
        });
    let chunks = match map_turns {
        Some(turns) if !turns.is_empty() => chunk_turns(turns, config),
        _ => chunk_transcript(map_text, config),
    };
    let n = chunks.len();
    let mut part_summaries = Vec::with_capacity(n);

    if provider == SummaryProviderKind::Ollama {
        use futures_util::{StreamExt, TryStreamExt};
        let client = ollama::http_client()?;
        part_summaries = futures_util::stream::iter(chunks.into_iter().enumerate())
            .map(|(i, chunk)| {
                on_chunk(SummarizeProgress::stage_marker(
                    SummarizeStage::Map,
                    Some(i as u32 + 1),
                    Some(n as u32),
                ));
                let client = client.clone();
                let ollama_url = ollama_url.to_string();
                let model = model.to_string();
                let map_system_prompt = map_system_prompt.clone();
                async move {
                    metrics::phase(
                        metrics::Phase::Map,
                        map::map_one_chunk(i + 1, n, &chunk, |user, temperature| {
                            let client = client.clone();
                            let ollama_url = ollama_url.clone();
                            let model = model.clone();
                            let map_system_prompt = map_system_prompt.clone();
                            async move {
                                ollama::generate_stream(
                                    &client,
                                    &ollama_url,
                                    &model,
                                    &map_system_prompt,
                                    user,
                                    ollama::MAP_BUDGET,
                                    temperature,
                                    &|_| {},
                                    false,
                                )
                                .await
                                .map(|output| map::MapOutput {
                                    text: output.text,
                                    eval_count: output.eval_count,
                                })
                            }
                        }),
                    )
                    .await
                }
            })
            .buffered(config.map_concurrency)
            .try_collect()
            .await?;
    } else {
        for (i, chunk) in chunks.into_iter().enumerate() {
            on_chunk(SummarizeProgress::stage_marker(
                SummarizeStage::Map,
                Some(i as u32 + 1),
                Some(n as u32),
            ));
            let map_system_prompt = map_system_prompt.clone();
            let part = metrics::phase(
                metrics::Phase::Map,
                map::map_one_chunk(i + 1, n, &chunk, |user, temperature| {
                    let map_system_prompt = map_system_prompt.clone();
                    async move {
                        generate_with_provider(
                            provider,
                            apple::RequestPurpose::MeetingSummary,
                            model,
                            ollama_url,
                            &map_system_prompt,
                            user,
                            temperature,
                            ollama::MAP_BUDGET,
                            &no_op,
                            false,
                        )
                        .await
                        .map_err(|e| e.to_string())
                        .map(|text| map::MapOutput {
                            text,
                            eval_count: None,
                        })
                    }
                }),
            )
            .await?;
            part_summaries.push(part);
        }
    }

    metrics::update(|metrics| metrics.maps = part_summaries.iter().cloned().enumerate().collect());

    let full = reduce_part_summaries(
        provider,
        model,
        ollama_url,
        &part_summaries,
        notes,
        participants,
        config,
        &final_system_prompt,
        &merge_system_prompt,
        &on_chunk,
    )
    .await?;
    let summary = sanitize_summary(&full);
    warn_if_final_summary_is_truncated(&summary, &final_system_prompt);
    Ok(summary)
}

/// Combine map-stage part summaries into the final prose summary.
///
/// Only the call that produces the truly final text uses the final,
/// user-facing system prompt ("## Summary / ## Topics"). Every intermediate
/// round, when a meeting needs more than one reduce pass to fit the
/// provider's context budget, uses the merge prompt instead, which stays a
/// flat unheaded bullet list. Without this split, each intermediate round
/// re-renders the full heading structure and the next round's merge just
/// concatenates already-headed blocks, so headings repeat once per surviving
/// branch of the reduce tree. The tree-walking control flow lives in
/// `run_reduce_tree` so it can be exercised with a canned generator in tests.
#[allow(clippy::too_many_arguments)]
async fn reduce_part_summaries(
    provider: SummaryProviderKind,
    model: &str,
    ollama_url: &str,
    part_summaries: &[String],
    notes: Option<&str>,
    participants: &[MeetingParticipant],
    config: ChunkConfig,
    final_system_prompt: &str,
    merge_system_prompt: &str,
    on_chunk: &impl Fn(SummarizeProgress),
) -> Result<String, String> {
    // The template prompt applies to the final pass only; intermediate
    // merge rounds keep the (language-annotated) merge prompt. Both
    // providers share the same merge text today.
    let budget = ollama::REDUCE_BUDGET;

    on_chunk(SummarizeProgress::stage_marker(
        SummarizeStage::Combine,
        None,
        Some(part_summaries.len() as u32),
    ));

    let no_op = |_: SummarizeProgress| {};
    run_reduce_tree(
        part_summaries,
        notes,
        participants,
        config.reduce_token_limit,
        provider == SummaryProviderKind::Ollama,
        &|current, total| {
            on_chunk(SummarizeProgress::stage_marker(
                SummarizeStage::Combine,
                Some(current),
                Some(total),
            ));
        },
        |is_final, prompt| async move {
            let system =
                reduce_call_system_prompt(is_final, final_system_prompt, merge_system_prompt);
            if is_final {
                generate_with_provider(
                    provider,
                    apple::RequestPurpose::MeetingSummary,
                    model,
                    ollama_url,
                    system,
                    prompt,
                    0.3,
                    budget,
                    on_chunk,
                    false,
                )
                .await
            } else {
                metrics::phase(
                    metrics::Phase::Merge,
                    generate_with_provider(
                        provider,
                        apple::RequestPurpose::MeetingSummary,
                        model,
                        ollama_url,
                        system,
                        prompt,
                        0.2,
                        budget,
                        &no_op,
                        false,
                    ),
                )
                .await
            }
        },
    )
    .await
    .map_err(|e| e.to_string())
}

/// System prompt for one reduce-tree call: the user's summary template
/// controls the final pass only; every intermediate merge round keeps the
/// fixed, unheaded merge prompt.
fn reduce_call_system_prompt<'a>(
    is_final: bool,
    final_system_prompt: &'a str,
    merge_system_prompt: &'a str,
) -> &'a str {
    if is_final {
        final_system_prompt
    } else {
        merge_system_prompt
    }
}

/// Hierarchical merge-tree control flow, isolated from the concrete provider.
/// `generate(is_final, prompt)` performs one model call: `is_final` is true
/// exactly once, for the call whose output is returned to the caller; every
/// other call is an intermediate merge round. When `skip_initial_fit_check`
/// is true (Ollama, whose context window comfortably fits the whole reduce
/// prompt in practice) the first call is always the single final pass.
async fn run_reduce_tree<G, Fut>(
    part_summaries: &[String],
    notes: Option<&str>,
    participants: &[MeetingParticipant],
    reduce_token_limit: usize,
    skip_initial_fit_check: bool,
    on_batch_start: &impl Fn(u32, u32),
    mut generate: G,
) -> Result<String, GenerationError>
where
    G: FnMut(bool, String) -> Fut,
    Fut: std::future::Future<Output = Result<String, GenerationError>>,
{
    let mut token_limit = reduce_token_limit;
    // The token budget is an ESTIMATE (estimate_tokens); the real
    // FoundationModels tokenizer can exceed it and reject a prompt with a
    // context-overflow error even though the fit check passed. One structural
    // recovery is allowed per reduce: halve the budget and re-batch. Ollama
    // never emits the overflow marker, so its path is unaffected.
    let mut overflow_shrink_available = !skip_initial_fit_check;

    let mut current: Vec<String> = part_summaries.to_vec();
    'rounds: loop {
        if skip_initial_fit_check
            || reduce::reduce_prompt_fits(&current, notes, participants, token_limit)
        {
            match generate(true, build_reduce_prompt(&current, notes, participants)).await {
                Ok(text) => return Ok(text),
                Err(error)
                    if overflow_shrink_available
                        && current.len() > 1
                        && error.is_context_overflow() =>
                {
                    overflow_shrink_available = false;
                    token_limit /= 2;
                    continue 'rounds;
                }
                Err(error) => return Err(error),
            }
        }

        let batches = reduce::partition_for_reduce(&current, token_limit)?;
        if batches.len() == 1 && batches[0].len() == current.len() {
            let tokens = estimate_tokens(&build_reduce_prompt(&current, None, &[]));
            return Err(format!(
                "Meeting summary is too large for Apple Intelligence after batching \
                 ({tokens} estimated tokens, limit {token_limit}). Use Ollama for very long meetings."
            ).into());
        }

        let total_batches = batches.len() as u32;
        metrics::update(|metrics| metrics.merge_rounds += 1);
        let mut next = Vec::with_capacity(batches.len());
        for (i, batch) in batches.into_iter().enumerate() {
            on_batch_start(i as u32 + 1, total_batches);
            match generate(false, build_reduce_prompt(&batch, None, &[])).await {
                Ok(merged) => next.push(merged),
                Err(error) if overflow_shrink_available && error.is_context_overflow() => {
                    // Redo the whole round with the tighter budget; merges
                    // already done this round are discarded, which is the
                    // price of a one-time recovery.
                    overflow_shrink_available = false;
                    token_limit /= 2;
                    continue 'rounds;
                }
                Err(error) => return Err(error),
            }
        }
        current = next;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        APPLE_INTELLIGENCE_MODEL_ID, ChunkConfig, ModelChoiceError, SummaryModelDescriptor,
        SummaryProviderChoice, SummaryProviderKind, apple, check_providers, choose_summary_model,
        final_summary_is_truncated, ollama, reduce_call_system_prompt, resolve_provider,
        rewrite_models_with, run_reduce_tree, sanitize_summary, structured_extract_for_persist,
    };
    use crate::transcript::StructuredSummary;

    #[test]
    fn structured_extract_for_persist_ok() {
        let structured = StructuredSummary {
            decisions: vec!["Ship".to_string()],
            action_items: vec![],
            open_questions: vec![],
        };
        let (persisted, warning) = structured_extract_for_persist(Ok(structured.clone()));
        assert_eq!(persisted, Some(structured));
        assert!(warning.is_none());
    }

    #[test]
    fn structured_extract_for_persist_err_falls_back_to_prose_only() {
        let (persisted, warning) =
            structured_extract_for_persist(Err("Parse structured summary JSON: eof".into()));
        assert!(persisted.is_none());
        assert_eq!(
            warning.as_deref(),
            Some("Parse structured summary JSON: eof")
        );
    }

    #[test]
    fn sanitize_summary_strips_intro_before_structured_summary() {
        let text = "Thanks for the transcript.\n\n## Summary\n- Bonjour\n";
        assert_eq!(sanitize_summary(text), "## Summary\n- Bonjour");
    }

    #[test]
    fn sanitize_summary_empty() {
        assert_eq!(sanitize_summary(""), "");
    }

    #[test]
    fn sanitize_summary_no_heading() {
        assert_eq!(
            sanitize_summary("Just a normal summary."),
            "Just a normal summary."
        );
    }

    #[test]
    fn sanitize_summary_multi_intro() {
        let input = "Here is a summary of the meeting.\n## Summary\nKey points are listed below.";
        let result = sanitize_summary(input);
        assert_eq!(result, "## Summary\nKey points are listed below.");
    }

    #[test]
    fn truncated_summary_warns_only_when_the_prompt_asked_for_topics() {
        let prompt = crate::constants::OLLAMA_SUMMARIZE_PROMPT;
        let brief = crate::constants::OLLAMA_BRIEF_OVERVIEW_PROMPT;
        assert!(prompt.contains("## Topics"));
        assert!(!brief.contains("## Topics"));

        let concatenated =
            "## Summary\n- fact from part 1\n\n- fact from part 2\n\n- fact from part 3";
        assert!(final_summary_is_truncated(concatenated, prompt));
        assert!(final_summary_is_truncated("", prompt));

        // A brief overview has no Topics section by design.
        assert!(!final_summary_is_truncated(concatenated, brief));

        // The required structure is quiet.
        assert!(!final_summary_is_truncated(
            "## Summary\n- recap\n\n## Topics\n- agenda\n",
            prompt
        ));
        assert!(!final_summary_is_truncated(
            "## Meeting Minutes\n- point\n\n## Topics\n- none stated\n",
            crate::constants::OLLAMA_DETAILED_MINUTES_PROMPT
        ));
    }

    fn model(id: &str, provider: SummaryProviderKind) -> SummaryModelDescriptor {
        SummaryModelDescriptor {
            id: id.to_string(),
            label: id.to_string(),
            provider,
            can_summarize: true,
        }
    }

    fn settings_with(
        provider: SummaryProviderChoice,
        ollama_model: &str,
    ) -> crate::settings::AppSettings {
        crate::settings::AppSettings {
            summary_provider: provider,
            ollama_model: ollama_model.to_string(),
            ..Default::default()
        }
    }

    /// The bug this replaced: a stored Ollama model that is not installed used
    /// to fall through to whatever was first in the list, so the app quietly
    /// ran a provider the user had not chosen, or nothing at all.
    #[test]
    fn an_unavailable_stored_model_does_not_change_provider() {
        let available = [model(
            "apple-intelligence",
            SummaryProviderKind::AppleIntelligence,
        )];
        let settings = settings_with(SummaryProviderChoice::Ollama, "codellama:latest");
        assert_eq!(
            choose_summary_model(&settings, &available),
            Err(ModelChoiceError::NoOllamaModel),
            "asking for Ollama must not be served Apple Intelligence"
        );
    }

    #[test]
    fn apple_intelligence_is_refused_rather_than_swapped_for_ollama() {
        let available = [model("qwen2.5:7b", SummaryProviderKind::Ollama)];
        let settings = settings_with(SummaryProviderChoice::AppleIntelligence, "");
        assert_eq!(
            choose_summary_model(&settings, &available),
            Err(ModelChoiceError::AppleIntelligenceUnavailable)
        );
    }

    #[test]
    fn auto_prefers_apple_intelligence_then_falls_back_to_ollama() {
        let both = [
            model("apple-intelligence", SummaryProviderKind::AppleIntelligence),
            model("qwen2.5:7b", SummaryProviderKind::Ollama),
        ];
        let settings = settings_with(SummaryProviderChoice::Auto, "");
        assert_eq!(
            choose_summary_model(&settings, &both).unwrap(),
            "apple-intelligence"
        );

        let ollama_only = [model("qwen2.5:7b", SummaryProviderKind::Ollama)];
        assert_eq!(
            choose_summary_model(&settings, &ollama_only).unwrap(),
            "qwen2.5:7b"
        );

        assert_eq!(
            choose_summary_model(&settings, &[]),
            Err(ModelChoiceError::NoProvider)
        );
    }

    #[test]
    fn the_stored_ollama_model_wins_when_it_is_installed() {
        let available = [
            model("llama3.1:8b", SummaryProviderKind::Ollama),
            model("qwen2.5:7b", SummaryProviderKind::Ollama),
        ];
        let settings = settings_with(SummaryProviderChoice::Ollama, "qwen2.5:7b");
        assert_eq!(
            choose_summary_model(&settings, &available).unwrap(),
            "qwen2.5:7b"
        );
    }

    /// Explicit Auto is Apple first even when a stored Ollama model is
    /// installed. Existing users who had picked that model are migrated to
    /// the Ollama provider by `from_stored`; they never land in this branch.
    #[test]
    fn auto_with_a_stored_ollama_model_still_prefers_apple() {
        let both = [
            model("apple-intelligence", SummaryProviderKind::AppleIntelligence),
            model("qwen2.5:7b", SummaryProviderKind::Ollama),
        ];
        let settings = settings_with(SummaryProviderChoice::Auto, "qwen2.5:7b");
        assert_eq!(
            choose_summary_model(&settings, &both).unwrap(),
            "apple-intelligence"
        );
    }

    #[test]
    fn a_missing_provider_setting_with_an_ollama_model_is_ollama() {
        assert_eq!(
            SummaryProviderChoice::from_stored(None, "qwen2.5:7b"),
            SummaryProviderChoice::Ollama
        );
        assert_eq!(
            SummaryProviderChoice::from_stored(None, "  "),
            SummaryProviderChoice::Auto
        );
        assert_eq!(
            SummaryProviderChoice::from_stored(None, APPLE_INTELLIGENCE_MODEL_ID),
            SummaryProviderChoice::Auto
        );
        assert_eq!(
            SummaryProviderChoice::from_stored(Some(SummaryProviderChoice::Auto), "qwen2.5:7b"),
            SummaryProviderChoice::Auto,
            "an explicit Auto must not be rewritten because an Ollama model is stored"
        );
    }

    /// Choosing Ollama without naming a model is not an error while one is
    /// installed: the first available stands in.
    #[test]
    fn ollama_without_a_stored_model_uses_the_first_available() {
        let available = [model("llama3.1:8b", SummaryProviderKind::Ollama)];
        let settings = settings_with(SummaryProviderChoice::Ollama, "");
        assert_eq!(
            choose_summary_model(&settings, &available).unwrap(),
            "llama3.1:8b"
        );
    }

    #[test]
    fn resolve_provider_rejects_unknown_ollama_model() {
        assert!(resolve_provider("").is_err());
        assert!(resolve_provider("nomic-embed-text").is_err());
    }

    #[test]
    fn resolve_provider_accepts_apple_model_id() {
        if super::apple_intelligence_available() {
            assert_eq!(
                resolve_provider(APPLE_INTELLIGENCE_MODEL_ID).unwrap(),
                SummaryProviderKind::AppleIntelligence
            );
        } else {
            assert!(resolve_provider(APPLE_INTELLIGENCE_MODEL_ID).is_err());
        }
    }

    /// Ollama's answer can take seconds, and the user is waiting for the text.
    #[tokio::test]
    async fn a_rewrite_asks_ollama_only_when_apple_intelligence_will_not_answer() {
        use std::io::{Read, Write};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use SummaryProviderChoice::{AppleIntelligence, Auto, Ollama};

        let ollama = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", ollama.local_addr().unwrap());
        let probes = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&probes);
        std::thread::spawn(move || {
            for stream in ollama.incoming() {
                let mut stream = stream.unwrap();
                counted.fetch_add(1, Ordering::SeqCst);
                let _ = stream.read(&mut [0; 4096]).unwrap();
                let body = r#"{"models":[{"name":"qwen2.5:7b"}]}"#;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        for (choice, apple_available, expected, probed) in [
            (AppleIntelligence, true, Some("apple-intelligence"), 0),
            (Auto, true, Some("apple-intelligence"), 0),
            (AppleIntelligence, false, None, 0),
            (Auto, false, Some("qwen2.5:7b"), 1),
            (Ollama, true, Some("qwen2.5:7b"), 1),
        ] {
            let settings = crate::settings::AppSettings {
                ollama_url: url.clone(),
                ..settings_with(choice, "qwen2.5:7b")
            };
            let models = rewrite_models_with(&settings, apple_available).await;
            let case = format!("{choice:?}, Apple Intelligence available: {apple_available}");
            let chosen = choose_summary_model(&settings, &models).ok();
            assert_eq!(chosen.as_deref(), expected, "{case}");
            assert_eq!(probes.swap(0, Ordering::SeqCst), probed, "{case}");
        }
    }

    #[tokio::test]
    async fn check_providers_lists_apple_before_ollama_when_available() {
        let status = check_providers("http://127.0.0.1:1").await;
        assert!(!status.ollama_available);
        assert_eq!(
            status.apple_intelligence_is_stub,
            crate::apple_intelligence::is_stub_linked()
        );
        if status.apple_intelligence_available {
            assert_eq!(status.models[0].id, APPLE_INTELLIGENCE_MODEL_ID);
            assert_eq!(
                status.models[0].provider,
                SummaryProviderKind::AppleIntelligence
            );
            assert!(!status.apple_intelligence_is_stub);
        }
    }

    // --- Prompt builder heading policy ---------------------------------
    //
    // Root cause of the repeated-sections bug: the map stage and every
    // intermediate reduce round used to share the same system prompt as the
    // terminal pass (OLLAMA_SUMMARIZE_PROMPT), which demands the full
    // "## Summary / ## Decisions / ## Action Items / ## Topics" skeleton.
    // Concatenating several already-headed blocks in the next round repeated
    // those headings once per surviving branch of the reduce tree. The fix
    // keeps map and intermediate merge output as a flat, unheaded bullet
    // list; only the terminal pass may emit "## " headings, and it does so
    // exactly once each.

    #[test]
    fn map_prompt_has_no_markdown_headings() {
        assert!(
            !ollama::MAP_SYSTEM_PROMPT.contains("## "),
            "map stage must not request markdown headings: they repeat once chunks are merged"
        );
        assert!(
            ollama::MAP_SYSTEM_PROMPT.contains("[0:12] Me:"),
            "labeled turns are input structure; map must still emit a flat fact list"
        );
        assert_eq!(ollama::MAP_SYSTEM_PROMPT, apple::MAP_SYSTEM_PROMPT);
    }

    #[test]
    fn merge_prompt_has_no_markdown_headings() {
        assert!(
            !ollama::MERGE_SYSTEM_PROMPT.contains("## "),
            "intermediate reduce rounds must not request markdown headings: they repeat by the final round"
        );
        assert!(
            ollama::MERGE_SYSTEM_PROMPT.contains("per-part topic blocks"),
            "merge must fuse into one list when the source transcript was labeled turns"
        );
        assert_eq!(ollama::MERGE_SYSTEM_PROMPT, apple::MERGE_SYSTEM_PROMPT);
    }

    #[test]
    fn final_summarize_prompt_renders_each_heading_exactly_once() {
        // The shipped default template IS the historical final-pass prompt;
        // both providers receive whatever template the user picked, so the
        // policy is checked on the constant itself.
        let prompt = crate::constants::OLLAMA_SUMMARIZE_PROMPT;
        assert_eq!(prompt.matches("## Summary").count(), 1);
        assert_eq!(prompt.matches("## Topics").count(), 1);
        // Decisions/action items/open questions are extracted separately
        // (structured_extract_for_persist -> Outcomes UI section); the prose
        // pass must not duplicate them.
        assert!(!prompt.contains("## Decisions"));
        assert!(!prompt.contains("## Action Items"));
        assert_eq!(
            super::default_summary_templates()[0].prompt,
            prompt,
            "the Default template must ship the standard final-pass prompt"
        );
    }

    /// The common long-meeting path is a single final reduce (map chunks still
    /// fit `reduce_token_limit`), so merge/dedup cannot live only on
    /// `OLLAMA_MERGE_PROMPT`. Every final-pass template must say so, or a 7B
    /// concatenates the parts and, on the default/detailed templates, drops
    /// `## Topics`.
    #[test]
    fn final_pass_prompts_merge_map_chunks_and_cap_output() {
        let default = crate::constants::OLLAMA_SUMMARIZE_PROMPT;
        let detailed = crate::constants::OLLAMA_DETAILED_MINUTES_PROMPT;
        let brief = crate::constants::OLLAMA_BRIEF_OVERVIEW_PROMPT;

        for prompt in [default, detailed, brief] {
            assert!(
                prompt.contains("consecutive parts of ONE meeting"),
                "final pass must treat map chunks as parts of one meeting"
            );
            assert!(
                prompt.contains("Do not keep the parts as separate blocks"),
                "final pass must forbid per-part blocks"
            );
            assert!(
                prompt.contains("Merge duplicate or overlapping points"),
                "final pass must carry the merge-prompt dedup rule"
            );
        }

        assert!(
            default.contains("Never omit the Topics section"),
            "default recap must require ## Topics"
        );
        assert!(
            default.contains("At most 8 bullets per section"),
            "default recap must cap length so concatenating 12 map lists is not the cheap path"
        );
        assert!(
            detailed.contains("Never omit the Topics section"),
            "detailed minutes must require ## Topics"
        );
        assert!(
            detailed.contains("At most 16 bullets per section"),
            "detailed minutes still need a ceiling"
        );
        assert!(
            !brief.contains("## Topics"),
            "brief overview keeps a single ## Summary section"
        );
        assert!(
            brief.contains("at most 3 short bullets"),
            "brief overview already caps output"
        );
    }

    // --- Simulated multi-round reduce -----------------------------------

    /// A part summary large enough that ~15 of them exceed Apple
    /// Intelligence's reduce budget, forcing `run_reduce_tree` into more
    /// than one hierarchical merge round (mirrors reduce::tests sizing).
    fn simulated_part(index: usize) -> String {
        format!(
            "Part {index} facts: {}",
            "decision action item discussion topic detail ".repeat(60)
        )
    }

    #[tokio::test]
    async fn run_reduce_tree_hierarchical_merge_renders_final_headers_once() {
        let parts: Vec<String> = (1..=40).map(simulated_part).collect();
        let reduce_token_limit = ChunkConfig::APPLE_INTELLIGENCE.reduce_token_limit;

        let final_calls = std::cell::Cell::new(0u32);
        let merge_calls = std::cell::Cell::new(0u32);

        // Fake "model": obeys whichever prompt style it's asked for, the same
        // way a real map-reduce round would. Intermediate rounds echo a flat,
        // unheaded merge note; the terminal round alone renders the
        // user-facing skeleton, proving headings survive at most once.
        let result = run_reduce_tree(
            &parts,
            None,
            &[],
            reduce_token_limit,
            false,
            &|_current, _total| {},
            |is_final, prompt| {
                let merged_count = prompt.matches("=== Part").count();
                if is_final {
                    final_calls.set(final_calls.get() + 1);
                } else {
                    merge_calls.set(merge_calls.get() + 1);
                }
                async move {
                    if is_final {
                        Ok(format!(
                            "## Summary\n- merged {merged_count} parts\n\n## Topics\n- assorted topics\n"
                        ))
                    } else {
                        Ok(format!("- merged note covering {merged_count} parts\n"))
                    }
                }
            },
        )
        .await
        .expect("reduce tree should succeed");

        assert!(
            merge_calls.get() >= 1,
            "expected at least one intermediate merge round for 40 oversized parts, got {}",
            merge_calls.get()
        );
        assert_eq!(
            final_calls.get(),
            1,
            "exactly one call must be the final pass"
        );
        assert_eq!(result.matches("## Summary").count(), 1);
        assert_eq!(result.matches("## Topics").count(), 1);
    }

    #[tokio::test]
    async fn run_reduce_tree_single_round_still_calls_final_once() {
        // Small input that fits in one reduce call: no intermediate rounds
        // needed, but the terminal call must still happen exactly once.
        let parts = vec!["- one fact".to_string(), "- another fact".to_string()];
        let final_calls = std::cell::Cell::new(0u32);

        let result = run_reduce_tree(
            &parts,
            None,
            &[],
            ChunkConfig::APPLE_INTELLIGENCE.reduce_token_limit,
            false,
            &|_current, _total| {},
            |is_final, _prompt| {
                assert!(is_final, "the only call for a small input must be final");
                final_calls.set(final_calls.get() + 1);
                async move {
                    Ok("## Summary\n- one fact\n- another fact\n\n## Topics\n- none\n".to_string())
                }
            },
        )
        .await
        .expect("reduce tree should succeed");

        assert_eq!(final_calls.get(), 1);
        assert_eq!(result.matches("## Summary").count(), 1);
    }

    // --- Context-overflow recovery ---------------------------------------

    /// Parts sized so the reduce prompt fits the full Apple budget (3200)
    /// but not half of it: after one overflow shrink the tree must re-batch
    /// instead of retrying the same oversized final prompt.
    fn overflow_test_parts() -> Vec<String> {
        (1..=6)
            .map(|i| format!("Part {i}: {}", "decision topic detail ".repeat(80)))
            .collect()
    }

    #[tokio::test]
    async fn run_reduce_tree_shrinks_budget_once_on_context_overflow() {
        let parts = overflow_test_parts();
        let limit = ChunkConfig::APPLE_INTELLIGENCE.reduce_token_limit;
        // Sanity: fits the full budget, does not fit half of it.
        assert!(super::reduce::reduce_prompt_fits(&parts, None, &[], limit));
        assert!(!super::reduce::reduce_prompt_fits(
            &parts,
            None,
            &[],
            limit / 2
        ));

        let final_calls = std::cell::Cell::new(0u32);
        let merge_calls = std::cell::Cell::new(0u32);

        let result = run_reduce_tree(
            &parts,
            None,
            &[],
            limit,
            false,
            &|_current, _total| {},
            |is_final, _prompt| {
                if is_final {
                    final_calls.set(final_calls.get() + 1);
                } else {
                    merge_calls.set(merge_calls.get() + 1);
                }
                let first_final = is_final && final_calls.get() == 1;
                async move {
                    if first_final {
                        // The estimate said it fits; the real tokenizer says no.
                        Err(super::GenerationError::Apple(
                            crate::apple_intelligence::AppleIntelligenceError::ContextOverflow(
                                "prompt exceeds 4096 tokens".into(),
                            ),
                        ))
                    } else if is_final {
                        Ok("## Summary\n- recovered\n".to_string())
                    } else {
                        Ok("- merged note\n".to_string())
                    }
                }
            },
        )
        .await
        .expect("reduce tree should recover from one context overflow");

        assert_eq!(result, "## Summary\n- recovered\n");
        assert_eq!(final_calls.get(), 2, "overflowed final + recovered final");
        assert!(
            merge_calls.get() >= 1,
            "the halved budget must force at least one merge round"
        );
    }

    #[tokio::test]
    async fn run_reduce_tree_gives_up_after_second_context_overflow() {
        let parts = overflow_test_parts();
        let error = run_reduce_tree(
            &parts,
            None,
            &[],
            ChunkConfig::APPLE_INTELLIGENCE.reduce_token_limit,
            false,
            &|_current, _total| {},
            |_is_final, _prompt| async move {
                Err::<String, _>(super::GenerationError::Apple(
                    crate::apple_intelligence::AppleIntelligenceError::ContextOverflow(
                        "still too large".into(),
                    ),
                ))
            },
        )
        .await
        .unwrap_err();
        assert!(error.is_context_overflow(), "got: {error}");
    }

    #[tokio::test]
    async fn run_reduce_tree_skip_fit_check_propagates_overflow_untouched() {
        // Ollama path (skip_initial_fit_check): no shrink recovery, the error
        // surfaces as-is from the single final call.
        let parts = vec!["- a fact".to_string()];
        let final_calls = std::cell::Cell::new(0u32);
        let error = run_reduce_tree(
            &parts,
            None,
            &[],
            ChunkConfig::OLLAMA.reduce_token_limit,
            true,
            &|_current, _total| {},
            |_is_final, _prompt| {
                final_calls.set(final_calls.get() + 1);
                async move {
                    Err::<String, _>(super::GenerationError::Apple(
                        crate::apple_intelligence::AppleIntelligenceError::ContextOverflow(
                            "whatever".into(),
                        ),
                    ))
                }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(final_calls.get(), 1);
        assert!(error.is_context_overflow());
    }

    /// A user-selected summary template must reach ONLY the terminal
    /// `is_final` call of the reduce tree; every intermediate merge round
    /// keeps the fixed merge prompt. Uses the same system-prompt selection
    /// (`reduce_call_system_prompt`) as `reduce_part_summaries`.
    #[tokio::test]
    async fn run_reduce_tree_custom_template_reaches_only_the_final_call() {
        let parts: Vec<String> = (1..=40).map(simulated_part).collect();
        let custom_template = "You render minutes in the user's custom format.";

        let custom_calls = std::cell::Cell::new(0u32);
        let merge_prompt_calls = std::cell::Cell::new(0u32);

        run_reduce_tree(
            &parts,
            None,
            &[],
            ChunkConfig::APPLE_INTELLIGENCE.reduce_token_limit,
            false,
            &|_current, _total| {},
            |is_final, _prompt| {
                let system = reduce_call_system_prompt(
                    is_final,
                    custom_template,
                    ollama::MERGE_SYSTEM_PROMPT,
                );
                if system == custom_template {
                    assert!(is_final, "template prompt must never reach a merge round");
                    custom_calls.set(custom_calls.get() + 1);
                } else {
                    assert_eq!(system, ollama::MERGE_SYSTEM_PROMPT);
                    merge_prompt_calls.set(merge_prompt_calls.get() + 1);
                }
                async move { Ok("- merged\n".to_string()) }
            },
        )
        .await
        .expect("reduce tree should succeed");

        assert_eq!(
            custom_calls.get(),
            1,
            "the custom template must be used exactly once, on the final pass"
        );
        assert!(merge_prompt_calls.get() >= 1);
    }
    #[tokio::test]
    async fn map_refusal_fails_without_splitting_or_returning_partial_facts() {
        let excerpt = "First half discusses a decision. Second half discusses a sensitive topic.";
        let calls = std::cell::Cell::new(0);
        let error = super::map::map_one_chunk(2, 3, excerpt, |prompt, _| {
            calls.set(calls.get() + 1);
            assert!(prompt.contains(excerpt));
            async { Err::<super::map::MapOutput, _>("guardrail_violation: refused".into()) }
        })
        .await
        .unwrap_err();
        assert_eq!(error, "guardrail_violation: refused");
        assert_eq!(
            calls.get(),
            1,
            "a refusal must not salvage only half the excerpt"
        );
    }

    #[tokio::test]
    async fn final_reduce_refusal_preserves_error_instead_of_fabricating_template() {
        let parts = vec!["- Fact A".to_string(), "- Fact B".to_string()];
        let original = parts.clone();
        let result = run_reduce_tree(
            &parts,
            Some("User note must be included"),
            &[],
            ChunkConfig::APPLE_INTELLIGENCE.reduce_token_limit,
            false,
            &|_, _| {},
            |is_final, prompt| async move {
                assert!(is_final);
                assert!(prompt.contains("User note must be included"));
                Err::<String, _>(super::GenerationError::Apple(
                    crate::apple_intelligence::AppleIntelligenceError::GuardrailViolation(
                        "refused".into(),
                    ),
                ))
            },
        )
        .await;
        let error = result.unwrap_err();
        assert_eq!(error.to_string(), "guardrail_violation: refused");
        assert_eq!(parts, original);
    }

    #[tokio::test]
    async fn intermediate_refusal_aborts_instead_of_dropping_or_looping_batches() {
        let parts: Vec<String> = (1..=40).map(simulated_part).collect();
        let original = parts.clone();
        let calls = std::cell::Cell::new(0);
        let result = run_reduce_tree(
            &parts,
            None,
            &[],
            ChunkConfig::APPLE_INTELLIGENCE.reduce_token_limit,
            false,
            &|_, _| {},
            |is_final, _| {
                assert!(!is_final);
                calls.set(calls.get() + 1);
                let call = calls.get();
                async move {
                    if call == 1 {
                        Ok("- merged first batch".into())
                    } else {
                        Err(super::GenerationError::Apple(
                            crate::apple_intelligence::AppleIntelligenceError::GuardrailViolation(
                                "refused".into(),
                            ),
                        ))
                    }
                }
            },
        )
        .await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "guardrail_violation: refused"
        );
        assert_eq!(calls.get(), 2);
        assert_eq!(parts, original);
    }
}
