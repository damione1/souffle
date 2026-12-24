use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::Instant;

use regex::Regex;
use serde::Deserialize;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use crate::apple_intelligence::{AppleIntelligenceError, DictationHelper};
use crate::filter::{DictionaryEntry, pronunciation_aliases};
use crate::lid::LanguageCode;
use crate::settings::{
    AppBranchPolish, AppBranchRule, AppBranchTarget, AppSettings, DictationPolishTemplate,
    PolishTemplateId,
};

use super::polish_fidelity::{check_is_rewrite, has_digits, is_spelled_number};
use super::polish_prompt::{
    check_answer, closing_rule, latitude, polish_request, shipped_style_skip, strip_answer_labels,
    strip_copied_instructions,
};
use super::polish_repair::repair_answer;
use super::{
    GenerationError, PolishFailure, PolishOutcome, PolishRejection, PolishSkip, SummarizeProgress,
    SummaryProviderKind, apple_intelligence_available, choose_summary_model,
    extract::extract_json_payload, generate_with_provider, resolve_provider, rewrite_models_with,
};

pub const TEMPLATE_CLEAN: &str = "clean";
pub const TEMPLATE_EMAIL: &str = "email";
pub const TEMPLATE_BULLETS: &str = "bullets";
pub const TEMPLATE_NO_FILLERS: &str = "no_fillers";
pub const TEMPLATE_CHAT: &str = "chat";
pub const TEMPLATE_CODE: &str = "code";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictationPolishResult {
    /// What to paste: the rewrite when it was accepted, otherwise the input
    /// after invisible-char stripping.
    pub text: String,
    pub outcome: PolishOutcome,
    /// The template the rewrite used, or would have used.
    pub style: Option<PolishTemplateId>,
    pub provider: Option<SummaryProviderKind>,
}

impl DictationPolishResult {
    /// `text` goes out as it is, for `outcome`.
    pub fn kept(text: &str, outcome: PolishOutcome) -> Self {
        Self {
            text: text.to_string(),
            outcome,
            style: None,
            provider: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct PolishWire {
    text: String,
}

/// Built-in polish templates shipped with the app. User edits are persisted
/// per-id; missing ids are filled from these defaults on load.
pub fn default_polish_templates() -> Vec<DictationPolishTemplate> {
    vec![
        DictationPolishTemplate {
            id: TEMPLATE_CLEAN.to_string(),
            label: "Clean up".to_string(),
            prompt: "Clean this dictation. Repair words the recognizer misheard, using \
                      the surrounding sentence to tell what was meant. Discard \
                      self-corrections (\"non attends\", \"no wait\", \"scratch that\" and \
                      similar: drop the old bit, keep what follows). Honor spoken commands \
                      (new line, period, comma). Restore conventional spelling of technical \
                      terms, proper nouns, and anglicisms. Preserve every other complete \
                      sentence and fact, including a short opening sentence. Preserve the \
                      original language (French or English). Never summarize, omit, translate, \
                      or add content."
                .to_string(),
        },
        DictationPolishTemplate {
            id: TEMPLATE_EMAIL.to_string(),
            label: "Professional email".to_string(),
            prompt: "Turn the dictation into a clear professional email with as few changes as \
                      possible. Keep what each sentence says: do not add, remove or change an \
                      action, and keep a request a request. Always fix grammar, capitals and \
                      punctuation, with a mark at the end of every sentence. Replace wording \
                      that is too familiar for work. Preserve the original language."
                .to_string(),
        },
        DictationPolishTemplate {
            id: TEMPLATE_BULLETS.to_string(),
            label: "Bullet points".to_string(),
            prompt: "Convert the dictation into a concise bullet list with one idea per bullet. \
                      Preserve the original language."
                .to_string(),
        },
        DictationPolishTemplate {
            id: TEMPLATE_NO_FILLERS.to_string(),
            label: "Remove fillers".to_string(),
            prompt: "Remove filler words (um, uh, like, you know), false starts, and repeated \
                      words. Keep everything else as close to verbatim as possible. Preserve \
                      the original language."
                .to_string(),
        },
        DictationPolishTemplate {
            id: TEMPLATE_CHAT.to_string(),
            label: "Chat".to_string(),
            prompt: "Clean the dictation as a short, natural chat message. Fix grammar and \
                     punctuation, keep a conversational tone, and preserve all facts and the \
                     original language. Do not add greetings, explanations, or new content."
                .to_string(),
        },
        DictationPolishTemplate {
            id: TEMPLATE_CODE.to_string(),
            label: "Code".to_string(),
            prompt: "Clean this dictation for a code editor. Preserve identifiers, code, \
                     file paths, commands, and technical terms exactly. Fix only surrounding \
                     prose and punctuation. Preserve the meaning and original language. \
                     Do not invent code or add explanations."
                .to_string(),
        },
    ]
}

/// Built-in prompt texts shipped by earlier versions. A stored template whose
/// prompt still matches one of these was never edited by the user, so an
/// upgrade can replace it with the current default instead of pinning the old
/// wording forever (built-in ids are always present in the stored list once
/// settings have been saved once).
const SUPERSEDED_CLEAN_PROMPTS: &[&str] = &[
    "Clean this dictation without rewriting it. Discard self-corrections \
     (\"non attends\", \"no wait\", \"scratch that\" and similar: drop the old bit, keep \
     what follows). Honor spoken commands (new line, period, comma). Restore \
     conventional spelling of technical terms, proper nouns, and anglicisms. Preserve \
     the original language (French or English). Never add content that was not dictated.",
    "Clean this dictation. Repair words the recognizer misheard, using \
     the surrounding sentence to tell what was meant. Discard \
     self-corrections (\"non attends\", \"no wait\", \"scratch that\" and \
     similar: drop the old bit, keep what follows). Honor spoken commands \
     (new line, period, comma). Restore conventional spelling of technical \
     terms, proper nouns, and anglicisms. Preserve the original language \
     (French or English). Never add content that was not dictated.",
];

const SUPERSEDED_EMAIL_PROMPTS: &[&str] = &[
    "Rewrite the dictation as a clear professional email. Fix grammar and \
     punctuation. Preserve the meaning and original language.",
];

fn superseded_default_prompts(id: &str) -> &'static [&'static str] {
    match id {
        TEMPLATE_CLEAN => SUPERSEDED_CLEAN_PROMPTS,
        TEMPLATE_EMAIL => SUPERSEDED_EMAIL_PROMPTS,
        _ => &[],
    }
}

/// Merge persisted templates with defaults so new built-ins appear after upgrades
/// while keeping user-edited prompts for known ids. A stored prompt that still
/// matches a superseded built-in is treated as unedited and upgraded.
pub fn merge_polish_templates(
    stored: Vec<DictationPolishTemplate>,
) -> Vec<DictationPolishTemplate> {
    let stored: Vec<_> = stored
        .into_iter()
        .filter_map(|mut template| {
            template.id = template.id.trim().to_string();
            (!template.id.is_empty()).then_some(template)
        })
        .collect();
    let defaults = default_polish_templates();
    if stored.is_empty() {
        return defaults;
    }

    let mut merged = Vec::with_capacity(defaults.len());
    for default in defaults {
        match stored.iter().find(|t| t.id == default.id) {
            Some(existing)
                if !superseded_default_prompts(&default.id).contains(&existing.prompt.trim()) =>
            {
                merged.push(existing.clone())
            }
            _ => merged.push(default),
        }
    }
    // Template ids are an open catalogue. Preserve stored custom entries in
    // their order, with the first occurrence owning a shared id, just as for
    // the built-ins above. New presets must not discard a branch's prompt.
    let mut ids: HashSet<_> = merged.iter().map(|template| template.id.clone()).collect();
    for template in stored {
        if ids.insert(template.id.clone()) {
            merged.push(template);
        }
    }
    merged
}

pub fn resolve_active_template(settings: &AppSettings) -> Option<&DictationPolishTemplate> {
    settings
        .dictation_polish_templates
        .iter()
        .find(|template| template.id == settings.dictation_polish_template_id)
        .or_else(|| settings.dictation_polish_templates.first())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppBranchFallback {
    PolishDisabled,
    AppUnavailable,
    NoMatch,
    InvalidPattern,
    MissingTemplate,
}

#[derive(Debug)]
pub enum AppBranchResolution<'a> {
    Rule {
        rule: &'a AppBranchRule,
        template: &'a DictationPolishTemplate,
    },
    /// The winning rule pastes the dictation as-is, whatever the global switch.
    Raw { rule: &'a AppBranchRule },
    Global {
        reason: AppBranchFallback,
        template: Option<&'a DictationPolishTemplate>,
    },
}

impl<'a> AppBranchResolution<'a> {
    pub fn template(&self) -> Option<&'a DictationPolishTemplate> {
        match self {
            Self::Rule { template, .. } => Some(template),
            Self::Raw { .. } => None,
            Self::Global { template, .. } => *template,
        }
    }

    /// Why nothing may reach the LLM, when nothing may.
    fn skip(&self) -> Option<PolishSkip> {
        match self {
            Self::Raw { .. } => Some(PolishSkip::AppRule),
            Self::Global {
                reason: AppBranchFallback::PolishDisabled,
                ..
            } => Some(PolishSkip::Disabled),
            Self::Rule { .. }
            | Self::Global {
                reason:
                    AppBranchFallback::AppUnavailable
                    | AppBranchFallback::NoMatch
                    | AppBranchFallback::InvalidPattern
                    | AppBranchFallback::MissingTemplate,
                ..
            } => None,
        }
    }

    /// False when nothing may reach the LLM, so callers skip provider
    /// probing and the "reformulating" HUD as well.
    pub fn polishes(&self) -> bool {
        self.skip().is_none()
    }
}

/// Shared by settings preview and the finalization pipeline. Invalid rules
/// cannot hide a later valid match; no valid winner always preserves global.
/// A winning rule's `polish` overrides the global switch for that app.
pub fn resolve_app_branch<'a>(
    settings: &'a AppSettings,
    focused_app: Option<&str>,
) -> AppBranchResolution<'a> {
    let global = resolve_active_template(settings);
    let fallback = |reason| AppBranchResolution::Global {
        reason: if settings.dictation_polish_enabled {
            reason
        } else {
            AppBranchFallback::PolishDisabled
        },
        template: global,
    };
    let Some(app) = focused_app.map(str::trim).filter(|app| !app.is_empty()) else {
        return fallback(AppBranchFallback::AppUnavailable);
    };
    let app = app.to_lowercase();
    let mut reason = AppBranchFallback::NoMatch;
    for rule in settings
        .dictation_app_branches
        .iter()
        .filter(|rule| rule.enabled)
    {
        let pattern = rule.app_pattern.trim();
        if pattern.is_empty() {
            reason = AppBranchFallback::InvalidPattern;
            continue;
        }
        if !app.contains(&pattern.to_lowercase()) {
            continue;
        }
        if rule.polish == AppBranchPolish::Never {
            return AppBranchResolution::Raw { rule };
        }
        let template = match &rule.target {
            AppBranchTarget::Global => global,
            AppBranchTarget::Template(id) => settings
                .dictation_polish_templates
                .iter()
                .find(|template| template.id == id.0),
        };
        let Some(template) = template else {
            reason = AppBranchFallback::MissingTemplate;
            continue;
        };
        if rule.polish == AppBranchPolish::Inherit && !settings.dictation_polish_enabled {
            return fallback(AppBranchFallback::PolishDisabled);
        }
        return AppBranchResolution::Rule { rule, template };
    }
    fallback(reason)
}

/// The single "rewrite or paste as-is" decision for a dictation finalized
/// while `focused_app` was frontmost.
pub fn dictation_polish_applies(settings: &AppSettings, focused_app: Option<&str>) -> bool {
    resolve_app_branch(settings, focused_app).polishes()
}

/// Returns immediately when polish does not apply to `focused_app`, the
/// stripped input is blank, or a shipped style leaves it as heard.
/// Callers can skip provider probing when this returns `Some`.
pub fn early_polish_dictation_result(
    settings: &AppSettings,
    raw_text: &str,
    focused_app: Option<&str>,
) -> Option<DictationPolishResult> {
    let stripped = strip_invisible_chars(raw_text);

    let resolution = resolve_app_branch(settings, focused_app);
    if let Some(skip) = resolution.skip() {
        return Some(DictationPolishResult::kept(
            stripped.trim(),
            PolishOutcome::Skipped(skip),
        ));
    }

    if is_blank_for_polish(&stripped) {
        return Some(DictationPolishResult::kept(
            "",
            PolishOutcome::Skipped(PolishSkip::BlankInput),
        ));
    }

    let template = resolution.template()?;
    let prompt = effective_template_prompt(template).ok()?;
    shipped_style_skip(&template.id, &prompt, &stripped)
        .map(|skip| DictationPolishResult::kept(stripped.trim(), PolishOutcome::Skipped(skip)))
}

/// User-edited template prompts fall back to shipped defaults when cleared.
pub fn effective_template_prompt(template: &DictationPolishTemplate) -> Result<String, String> {
    let trimmed = template.prompt.trim();
    if !trimmed.is_empty() {
        return Ok(trimmed.to_string());
    }

    if let Some(default) = default_polish_templates()
        .iter()
        .find(|candidate| candidate.id == template.id)
    {
        let fallback = default.prompt.trim();
        if !fallback.is_empty() {
            return Ok(fallback.to_string());
        }
    }

    Err("Dictation polish prompt is empty".into())
}

/// Strip zero-width and other invisible characters that often leak from STT
/// engines or paste targets, while keeping newlines and tabs.
pub fn strip_invisible_chars(text: &str) -> String {
    text.chars()
        .filter(|ch| {
            if matches!(ch, '\n' | '\r' | '\t') {
                return true;
            }
            if ch.is_control() {
                return false;
            }
            !matches!(
                ch,
                '\u{00ad}'
                    | '\u{034f}'
                    | '\u{061c}'
                    | '\u{115f}'
                    | '\u{1160}'
                    | '\u{17b4}'
                    | '\u{17b5}'
                    | '\u{180e}'
                    | '\u{200b}'
                    | '\u{200c}'
                    | '\u{200d}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{2060}'
                    | '\u{2061}'
                    | '\u{2062}'
                    | '\u{2063}'
                    | '\u{2064}'
                    | '\u{206a}'
                    | '\u{206b}'
                    | '\u{206c}'
                    | '\u{206d}'
                    | '\u{206e}'
                    | '\u{206f}'
                    | '\u{feff}'
                    | '\u{fff9}'
                    | '\u{fffa}'
                    | '\u{fffb}'
            )
        })
        .collect()
}

pub fn is_blank_for_polish(text: &str) -> bool {
    strip_invisible_chars(text).trim().is_empty()
}

pub fn parse_polish_response(raw: &str) -> Result<String, String> {
    let plain = normalize_plain_polish(raw);
    if let Some(text) = json_text_field(&plain) {
        return require_nonempty_polish(text);
    }
    if let Some(text) = json_text_field(extract_json_payload(raw)) {
        return require_nonempty_polish(text);
    }
    require_nonempty_polish(plain)
}

fn require_nonempty_polish(text: String) -> Result<String, String> {
    let text = text.trim().to_string();
    if text.is_empty() {
        Err("Dictation polish returned empty text".into())
    } else {
        Ok(text)
    }
}

fn json_text_field(payload: &str) -> Option<String> {
    let payload = payload.trim();
    if !payload.starts_with('{') {
        return None;
    }
    let wire: PolishWire = serde_json::from_str(payload).ok()?;
    Some(wire.text.trim().to_string())
}

fn normalize_plain_polish(raw: &str) -> String {
    let mut text = raw.trim().to_string();
    text = strip_markdown_fence(&text).trim().to_string();
    text = strip_chatty_prefix(&text).trim().to_string();
    text = strip_markdown_fence(&text).trim().to_string();
    strip_wrapping_quotes(&text).trim().to_string()
}

fn strip_markdown_fence(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let rest = rest
        .strip_prefix("json")
        .or_else(|| rest.strip_prefix("JSON"))
        .unwrap_or(rest);
    let body = if let Some((_, after_lang)) = rest.split_once('\n') {
        after_lang
    } else {
        rest
    };
    if let Some(end) = body.rfind("```") {
        body[..end].trim()
    } else {
        body.trim()
    }
}

fn strip_wrapping_quotes(text: &str) -> &str {
    let trimmed = text.trim();
    let mut chars = trimmed.chars();
    let (Some(first), Some(last)) = (chars.next(), chars.next_back()) else {
        return trimmed;
    };
    let quoted = matches!(
        (first, last),
        ('"', '"') | ('\'', '\'') | ('“', '”') | ('‘', '’')
    );
    if quoted {
        &trimmed[first.len_utf8()..trimmed.len() - last.len_utf8()]
    } else {
        trimmed
    }
}

fn strip_chatty_prefix(text: &str) -> &str {
    let trimmed = text.trim();
    let Some((first, rest)) = trimmed.split_once('\n') else {
        return trimmed;
    };
    let rest = rest.trim();
    if rest.is_empty() || !is_chatty_preamble(first.trim()) {
        trimmed
    } else {
        rest
    }
}

fn is_chatty_preamble(line: &str) -> bool {
    if line.chars().count() > 80 {
        return false;
    }
    let stripped = line
        .trim()
        .trim_end_matches(['!', '.', ':', ' '])
        .to_ascii_lowercase();
    matches!(
        stripped.as_str(),
        "sure" | "ok" | "okay" | "here you go" | "of course" | "certainly" | "absolutely"
    ) || stripped.starts_with("here is the")
        || stripped.starts_with("here's the")
        || stripped.starts_with("cleaned text")
        || stripped.starts_with("cleaned dictation")
}

pub fn build_polish_user_prompt(
    template_prompt: &str,
    transcript: &str,
    dictionary: &[DictionaryEntry],
    focused_app: Option<&str>,
) -> String {
    build_reminded_user_prompt(template_prompt, transcript, dictionary, focused_app, None)
}

/// `reminder` is a rule the model only follows right above the dictation.
pub(super) fn build_reminded_user_prompt(
    template_prompt: &str,
    transcript: &str,
    dictionary: &[DictionaryEntry],
    focused_app: Option<&str>,
    reminder: Option<&str>,
) -> String {
    // Context first, transcript last, nothing after. Putting "Target app:"
    // after the transcript made Apple Intelligence echo it (or keep writing).
    let mut prompt = String::from(
        "Reply with the cleaned dictation only. No labels, no markdown fences, no commentary.\n\n",
    );
    prompt.push_str("Instructions:\n");
    prompt.push_str(template_prompt.trim());
    if let Some(vocab) = format_dictionary_vocabulary(dictionary) {
        prompt.push_str("\n\n");
        prompt.push_str(&vocab);
    }
    if let Some(name) = focused_app
        .map(str::trim)
        .filter(|name| !name.is_empty() && !is_own_app_name(name))
    {
        prompt.push_str("\n\n");
        prompt.push_str("Target app: ");
        prompt.push_str(name);
        prompt.push_str(
            "\nMatch that app's usual tone and formatting conventions. Do not mention the app name in the output.",
        );
    }
    if let Some(reminder) = reminder {
        prompt.push_str("\n\n");
        prompt.push_str(reminder);
    }
    prompt.push_str("\n\nDictation transcript:\n---\n");
    prompt.push_str(transcript.trim());
    prompt.push_str("\n---");
    prompt
}

/// Localized names of this app. Matching Mail's tone is useful; matching
/// Soufflé's is not, and it is what the model echoed when polish ran from
/// the main window.
fn is_own_app_name(name: &str) -> bool {
    let folded: String = name
        .trim()
        .chars()
        .map(|c| match c {
            'é' | 'É' => 'e',
            other => other,
        })
        .collect();
    folded.eq_ignore_ascii_case("souffle")
}

const PROMPT_LEAK_MARKERS: &[&str] = &[
    "Target app:",
    "Match that app's usual tone",
    "Do not mention the app name",
    "Dictation transcript:",
    "Preferred spellings / vocabulary:",
    "Reply with the cleaned dictation only",
    "Instructions:",
];

fn find_ignore_ascii_case(hay: &str, needle: &str) -> Option<usize> {
    hay.to_ascii_lowercase().find(&needle.to_ascii_lowercase())
}

/// Words to compare with a marker. The recognizer may drop an apostrophe, so
/// "app's" and "apps" are the same word.
fn marker_words(text: &str) -> Vec<String> {
    normalized_words(&text.replace(['\'', '’'], ""))
}

fn contains_run(words: &[String], run: &[String]) -> bool {
    words.windows(run.len()).any(|window| window == run)
}

/// Enough words after a marker to reach past the name of the target app.
const COPIED_WORDS: usize = 5;

/// Where `output` starts copying the prompt at `marker`. The punctuation of a
/// marker comes from the model, so once its words were dictated only the prompt
/// text that follows, and was not dictated, tells a copy from the dictation.
fn find_prompt_copy(
    output: &str,
    marker: &str,
    said: &[String],
    prompt: &[String],
) -> Option<usize> {
    let marker_run = marker_words(marker);
    if !contains_run(said, &marker_run) {
        return find_ignore_ascii_case(output, marker);
    }
    output
        .to_ascii_lowercase()
        .match_indices(&marker.to_ascii_lowercase())
        .map(|(idx, _)| idx)
        .find(|idx| {
            let mut run = marker_words(&output[*idx..]);
            run.truncate(marker_run.len() + COPIED_WORDS);
            run.len() == marker_run.len() + COPIED_WORDS
                && run.iter().any(|word| !said.contains(word))
                && contains_run(prompt, &run)
        })
}

/// Drop instruction text the model copied out of the user prompt. Markers
/// that were actually dictated are left alone.
fn strip_prompt_leakage(output: &str, transcript: &str, prompt: &str) -> String {
    let said = marker_words(transcript);
    let prompt = marker_words(prompt);
    let mut cut = output.len();
    for marker in PROMPT_LEAK_MARKERS {
        if let Some(idx) = find_prompt_copy(output, marker, &said, &prompt) {
            cut = cut.min(idx);
        }
    }
    if find_ignore_ascii_case(transcript, "---").is_none() {
        let mut offset = 0;
        for line in output.split_inclusive('\n') {
            if line.trim_end_matches(['\n', '\r']).trim() == "---" {
                cut = cut.min(offset);
                break;
            }
            offset += line.len();
        }
    }
    let mut kept = output.get(..cut).unwrap_or(output).trim().to_string();
    while let Some(stripped) = kept.strip_suffix("---") {
        kept = stripped.trim_end().to_string();
    }
    kept
}

pub(super) fn word_count(text: &str) -> usize {
    text.split_whitespace()
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .count()
}

fn expanded_too_much(input: &str, output: &str) -> bool {
    let inn = word_count(input);
    let out = word_count(output);
    out > inn.saturating_add(inn / 2).saturating_add(8)
}

/// Splits text into lowercase, accent-insensitive lexical tokens.
pub(super) fn normalized_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    for ch in text.nfd().filter(|ch| !is_combining_mark(*ch)) {
        for lower in ch.to_lowercase() {
            if lower.is_alphanumeric() {
                word.push(lower);
            } else if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// Returns whether a normalized token is removable speech filler.
pub(super) fn is_filler_word(word: &str) -> bool {
    matches!(word, "um" | "uh" | "erm" | "euh" | "hum" | "hmm" | "like")
}

/// Recognizes a sentence that opens with a command retracting prior content.
pub(super) fn starts_with_self_correction(words: &[String]) -> bool {
    matches!(
        words,
        [first, second, ..]
            if matches!(
                (first.as_str(), second.as_str()),
                ("scratch", "that")
                    | ("no", "wait")
                    | ("no", "sorry")
                    | ("non", "attends")
                    | ("non", "pardon")
                    | ("never", "mind")
            )
    )
}

/// The text before and after the last command that takes something back,
/// whatever marks the recognizer put in it: "non, attends".
pub(super) fn split_at_last_self_correction(text: &str) -> Option<(&str, &str)> {
    static WORD: OnceLock<Regex> = OnceLock::new();
    let word = WORD.get_or_init(|| Regex::new(r"[\p{L}\p{N}]+").expect("word regex"));
    let words: Vec<_> = word.find_iter(text).collect();
    let command = words.windows(2).rev().find(|pair| {
        starts_with_self_correction(&[pair[0], pair[1]].map(|word| word.as_str().to_lowercase()))
    })?;
    Some((&text[..command[0].start()], &text[command[1].end()..]))
}

/// Recognizes a standalone correction command with no replacement content.
fn is_self_correction_sentence(words: &[String]) -> bool {
    words.len() == 2 && starts_with_self_correction(words)
}

struct NormalizedSentence<'a> {
    raw: &'a str,
    words: Vec<String>,
}

/// Splits source text into non-empty normalized sentences while retaining the
/// raw slice needed to recognize apostrophe-based French negation.
fn normalized_sentences(input: &str) -> Vec<NormalizedSentence<'_>> {
    input
        .split(['.', '!', '?', '\n', '\r'])
        .filter_map(|raw| {
            let words = normalized_words(raw);
            (!words.is_empty()).then_some(NormalizedSentence { raw, words })
        })
        .collect()
}

/// Returns whether a sentence is a retraction command or the content it retracts.
fn is_retraction_or_retracted(sentences: &[NormalizedSentence<'_>], index: usize) -> bool {
    is_self_correction_sentence(&sentences[index].words)
        || sentences
            .get(index + 1)
            .is_some_and(|next| starts_with_self_correction(&next.words))
}

/// Removes an inline correction command while retaining its replacement text.
fn required_sentence_words(words: &[String]) -> &[String] {
    if words.len() > 2 && starts_with_self_correction(words) {
        &words[2..]
    } else {
        words
    }
}

/// Detects a source sentence whose substantive or distinctive content vanished.
/// The words that `may_go` do not count.
fn dropped_substantive_sentence(
    input: &str,
    output_words: &HashSet<String>,
    may_go: &impl Fn(&str) -> bool,
) -> bool {
    let sentences = normalized_sentences(input);

    sentences.iter().enumerate().any(|(index, sentence)| {
        if is_retraction_or_retracted(&sentences, index) {
            return false;
        }

        let words: Vec<&str> = required_sentence_words(&sentence.words)
            .iter()
            .map(String::as_str)
            .filter(|word| !may_go(word))
            .collect();
        if words.len() < 2 {
            return false;
        }

        let retained = words
            .iter()
            .filter(|word| output_words.contains(**word))
            .count();
        if retained.saturating_mul(100) < words.len().saturating_mul(30) {
            return true;
        }

        let distinctive: HashSet<&str> = words
            .iter()
            .copied()
            .filter(|word| {
                !sentences.iter().enumerate().any(|(other_index, other)| {
                    other_index != index
                        && !is_retraction_or_retracted(&sentences, other_index)
                        && required_sentence_words(&other.words)
                            .iter()
                            .any(|candidate| candidate == word)
                })
            })
            .collect();
        let retained_distinctive = distinctive
            .iter()
            .filter(|word| output_words.contains(**word))
            .count();
        distinctive.len() >= 2 && retained_distinctive < 2
    })
}

/// Returns source words that the selected template is required to retain.
fn retained_input_words(input: &str, may_go: &impl Fn(&str) -> bool) -> Vec<String> {
    let sentences = normalized_sentences(input);
    let mut retained = Vec::new();
    for (index, sentence) in sentences.iter().enumerate() {
        if is_retraction_or_retracted(&sentences, index) {
            continue;
        }
        retained.extend(
            required_sentence_words(&sentence.words)
                .iter()
                .filter(|word| !may_go(word))
                .cloned(),
        );
    }
    retained
}

fn is_explicit_negation_word(word: &str) -> bool {
    matches!(
        word,
        "not"
            | "no"
            | "cannot"
            | "nothing"
            | "nobody"
            | "none"
            | "nor"
            | "neither"
            | "never"
            | "without"
            | "non"
            | "ne"
            | "pas"
            | "jamais"
            | "aucun"
            | "aucune"
            | "sans"
            | "rien"
            | "ni"
    )
}

fn is_english_contraction(pair: &[String]) -> bool {
    pair[1] == "t"
        && matches!(
            pair[0].as_str(),
            "ain"
                | "aren"
                | "can"
                | "couldn"
                | "didn"
                | "doesn"
                | "don"
                | "hadn"
                | "hasn"
                | "haven"
                | "isn"
                | "mustn"
                | "shouldn"
                | "wasn"
                | "weren"
                | "won"
                | "wouldn"
        )
}

fn contains_french_n_apostrophe(text: &str) -> bool {
    text.to_lowercase()
        .split(|ch: char| !ch.is_alphabetic() && !matches!(ch, '\'' | '’'))
        .any(|token| token.starts_with("n'") || token.starts_with("n’"))
}

/// Returns whether required content contains explicit negation.
fn contains_negation(text: &str, words: &[String]) -> bool {
    words.iter().any(|word| is_explicit_negation_word(word))
        || words.windows(2).any(is_english_contraction)
        || (contains_french_n_apostrophe(text) && words.iter().any(|word| word == "n"))
}

/// Whether `answered` denies something and `said` nothing. "Ne" alone does not
/// count: speech drops it, as in "j'ai plus le temps".
pub(super) fn gains_negation(said: &[String], answered: &[String]) -> bool {
    let denies = |words: &[String]| {
        words
            .iter()
            .any(|word| word != "ne" && is_explicit_negation_word(word))
            || words.windows(2).any(is_english_contraction)
    };
    // "Nan" and "nah" are spoken forms of "no", and the recognizer may write
    // "dont" for "don't".
    let is_unmarked = |word: &String| {
        matches!(word.as_str(), "nan" | "nah" | "nope")
            || word
                .strip_suffix('t')
                .is_some_and(|stem| is_english_contraction(&[stem.to_string(), "t".to_string()]))
    };
    denies(answered) && !denies(said) && !said.iter().any(is_unmarked)
}

fn is_negation_component(word: &str) -> bool {
    is_explicit_negation_word(word)
        || word == "n"
        || word == "t"
        || matches!(
            word,
            "ain"
                | "aren"
                | "can"
                | "couldn"
                | "didn"
                | "doesn"
                | "don"
                | "hadn"
                | "hasn"
                | "haven"
                | "isn"
                | "mustn"
                | "shouldn"
                | "wasn"
                | "weren"
                | "won"
                | "wouldn"
        )
}

/// Counts semantic negation markers without double-counting French `ne … pas`.
fn negation_count(text: &str, words: &[String]) -> usize {
    let english = words
        .iter()
        .filter(|word| {
            matches!(
                word.as_str(),
                "not"
                    | "no"
                    | "cannot"
                    | "nothing"
                    | "nobody"
                    | "none"
                    | "nor"
                    | "neither"
                    | "never"
                    | "without"
            )
        })
        .count()
        + words
            .windows(2)
            .filter(|pair| is_english_contraction(pair))
            .count();
    let french_strong = words
        .iter()
        .filter(|word| {
            matches!(
                word.as_str(),
                "non" | "pas" | "jamais" | "aucun" | "aucune" | "sans" | "rien" | "ni"
            )
        })
        .count();
    let french_lead = usize::from(
        french_strong == 0
            && (words.iter().any(|word| word == "ne")
                || (contains_french_n_apostrophe(text) && words.iter().any(|word| word == "n"))),
    );

    english + french_strong + french_lead
}

struct NormalizedClause<'a> {
    raw_sentence: &'a str,
    words: Vec<String>,
    /// A self-correction follows it and may have cancelled it.
    taken_back: bool,
}

/// Splits text into clauses so a negation retained for one instruction cannot
/// mask a negation dropped from another one. Source and output must both go
/// through here: comparing a whole sentence with a clause rejects correct text.
fn normalized_clauses<'a>(sentences: &[NormalizedSentence<'a>]) -> Vec<NormalizedClause<'a>> {
    let mut clauses = Vec::new();
    for (index, sentence) in sentences.iter().enumerate() {
        let retracted = is_retraction_or_retracted(sentences, index);
        for words in sentence.words.split(|word| {
            matches!(
                word.as_str(),
                "and" | "but" | "then" | "et" | "mais" | "puis"
            )
        }) {
            let (taken_back, settled) = split_at_self_corrections(words);
            clauses.extend(
                taken_back
                    .into_iter()
                    .map(|words| (words, true))
                    .chain([(settled, retracted)])
                    .filter(|(words, _)| !words.is_empty())
                    .map(|(words, taken_back)| NormalizedClause {
                        raw_sentence: sentence.raw,
                        words: words.to_vec(),
                        taken_back,
                    }),
            );
        }
    }
    clauses
}

/// Separates what each self-correction command of a clause takes back from what
/// follows the last one.
fn split_at_self_corrections(words: &[String]) -> (Vec<&[String]>, &[String]) {
    let mut taken_back = Vec::new();
    let mut rest = words;
    while let Some(index) =
        (0..rest.len()).find(|&index| starts_with_self_correction(&rest[index..]))
    {
        taken_back.push(&rest[..index]);
        rest = &rest[index + 2..];
    }
    (taken_back, rest)
}

fn first_negation(raw_sentence: &str, words: &[String]) -> Option<usize> {
    let has_n_apostrophe = contains_french_n_apostrophe(raw_sentence);
    (0..words.len()).find(|&index| {
        is_explicit_negation_word(&words[index])
            || (has_n_apostrophe && words[index] == "n")
            || words
                .get(index..index + 2)
                .is_some_and(is_english_contraction)
    })
}

/// The word a clause negates: the one after "ne" or "not", but the one before a
/// "pas" or a "no" that stands alone.
fn negated_word<'a>(clause: &'a NormalizedClause<'_>) -> Option<&'a str> {
    let words = &clause.words;
    let position = first_negation(clause.raw_sentence, words)?;
    // "Ne l'envoie pas" without its negation is "envoie-le", so these pronouns
    // do not tell whether the negated words are still there.
    let is_negated = |word: &&String| {
        !is_negation_component(word) && !matches!(word.as_str(), "l" | "m" | "me" | "te")
    };
    let before = words[..position].iter().rev().find(is_negated);
    let after = words[position..].iter().find(is_negated);
    let word = match words[position].as_str() {
        "pas" | "jamais" | "rien" | "aucun" | "aucune" | "no" | "nothing" | "nobody" | "none" => {
            before.or(after)
        }
        _ => after.or(before),
    };
    word.map(String::as_str)
}

/// A self-correction cancels the negation it takes back when the output drops
/// the negated word, or only says it where the dictation did not negate it.
fn negation_outlives_self_correction(
    taken_back: &NormalizedClause<'_>,
    input_clauses: &[NormalizedClause<'_>],
    output_clauses: &[NormalizedClause<'_>],
) -> bool {
    let Some(negated) = negated_word(taken_back) else {
        return false;
    };
    let mentions = |clause: &NormalizedClause<'_>| -> usize {
        clause.words.iter().filter(|word| *word == negated).count()
    };
    let not_negated: usize = input_clauses
        .iter()
        .filter(|clause| negated_word(clause) != Some(negated))
        .map(mentions)
        .sum();
    output_clauses.iter().map(mentions).sum::<usize>() > not_negated
}

/// Weighs the words next to the first negation, the closest ones the most.
/// Punctuation added by the model can split a long source clause, so words far
/// from the negation say nothing about which output clause must carry it.
fn negation_anchors<'a>(raw_sentence: &str, words: &'a [String]) -> Vec<(&'a str, usize)> {
    let Some(position) = first_negation(raw_sentence, words) else {
        return Vec::new();
    };
    let is_anchor = |word: &&String| !is_negation_component(word);
    let before = words[..position].iter().rev().find(is_anchor);
    let after = words[position..].iter().filter(is_anchor);
    before
        .map(|word| (word.as_str(), 3))
        .into_iter()
        .chain(after.map(String::as_str).zip([4, 2, 1]))
        .collect()
}

fn negation_lost_by_instruction(input: &str, output: &str, allow_filler_removal: bool) -> bool {
    let mut input_clauses = normalized_clauses(&normalized_sentences(input));
    if allow_filler_removal {
        for clause in &mut input_clauses {
            clause.words.retain(|word| !is_filler_word(word));
        }
    }
    let output_clauses = normalized_clauses(&normalized_sentences(output));
    let output_negations: usize = output_clauses
        .iter()
        .map(|clause| negation_count(clause.raw_sentence, &clause.words))
        .sum();
    let mut required_negations = 0;

    for clause in &input_clauses {
        if !contains_negation(clause.raw_sentence, &clause.words) {
            continue;
        }
        if !clause.taken_back {
            required_negations += 1;
        } else if !negation_outlives_self_correction(clause, &input_clauses, &output_clauses) {
            continue;
        }

        let anchors = negation_anchors(clause.raw_sentence, &clause.words);
        if anchors.is_empty() {
            continue;
        }
        let overlap = |clause: &NormalizedClause<'_>| -> usize {
            anchors
                .iter()
                .filter(|(anchor, _)| clause.words.iter().any(|word| word == anchor))
                .map(|(_, weight)| weight)
                .sum()
        };
        let best_overlap = output_clauses.iter().map(overlap).max().unwrap_or(0);
        if best_overlap == 0
            || !output_clauses.iter().any(|clause| {
                overlap(clause) == best_overlap
                    && contains_negation(clause.raw_sentence, &clause.words)
            })
        {
            return true;
        }
    }

    required_negations > output_negations
}

/// The clean templates may repair individual words, but they must not silently
/// lose a substantive sentence or produce an obvious low-overlap rewrite such
/// as a whole-language translation. Filler words are excluded only for the
/// template that explicitly permits removing them, spelled numbers only when
/// the output has digits.
fn clean_polish_lost_content(input: &str, output: &str, allow_filler_removal: bool) -> bool {
    let output_word_list = normalized_words(output);
    let in_digits = has_digits(&output_word_list);
    let may_go = |word: &str| {
        (allow_filler_removal && is_filler_word(word)) || (in_digits && is_spelled_number(word))
    };
    let input_words = retained_input_words(input, &may_go);
    let output_words: HashSet<String> = output_word_list.iter().cloned().collect();
    if input_words.is_empty() || output_words.is_empty() {
        return !input_words.is_empty();
    }

    if negation_lost_by_instruction(input, output, allow_filler_removal) {
        return true;
    }

    let retained = input_words
        .iter()
        .filter(|word| output_words.contains(*word))
        .count();
    if retained.saturating_mul(100) < input_words.len().saturating_mul(30) {
        return true;
    }

    dropped_substantive_sentence(input, &output_words, &may_go)
}

/// Applies the template-specific expansion and content-preservation checks.
fn guard_polish_content(
    template_id: &str,
    template_prompt: &str,
    input: &str,
    output: &str,
) -> Result<String, PolishRejection> {
    let clamped = clamp_polish_expansion(template_id, input, output);
    // The clamp found nothing to keep and fell back to the input.
    if clamped != output && clamped == input.trim() {
        return Err(PolishRejection::Expansion);
    }
    let output = clamped;
    if matches!(template_id, TEMPLATE_CLEAN | TEMPLATE_NO_FILLERS)
        && default_polish_templates().into_iter().any(|template| {
            template.id == template_id && template.prompt.trim() == template_prompt.trim()
        })
        && clean_polish_lost_content(input, &output, template_id == TEMPLATE_NO_FILLERS)
    {
        Err(PolishRejection::ContentDropped)
    } else {
        Ok(output)
    }
}

/// Clean / no-fillers must not invent a closing. If the model added a new
/// paragraph, keep the first one when it still matches the dictation length.
fn clamp_polish_expansion(template_id: &str, input: &str, output: &str) -> String {
    if !matches!(template_id, TEMPLATE_CLEAN | TEMPLATE_NO_FILLERS) {
        return output.to_string();
    }
    if !expanded_too_much(input, output) {
        return output.to_string();
    }
    if let Some((first, rest)) = output.split_once("\n\n") {
        let first = first.trim();
        if !first.is_empty() && !rest.trim().is_empty() && !expanded_too_much(input, first) {
            return first.to_string();
        }
    }
    input.trim().to_string()
}

fn format_dictionary_vocabulary(entries: &[DictionaryEntry]) -> Option<String> {
    let mut lines = Vec::new();
    for entry in entries {
        let term = entry.term.trim();
        if term.is_empty() {
            continue;
        }
        let aliases = pronunciation_aliases(term, entry.pronunciation.as_deref());
        if aliases.is_empty() {
            lines.push(format!("- {term}"));
        } else {
            lines.push(format!("- {term} (also heard as: {})", aliases.join(", ")));
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        "Preferred spellings / vocabulary:\n{}",
        lines.join("\n")
    ))
}

fn polish_system_prompt(provider: SummaryProviderKind) -> &'static str {
    match provider {
        SummaryProviderKind::Ollama => super::ollama::DICTATION_POLISH_SYSTEM_PROMPT,
        SummaryProviderKind::AppleIntelligence => super::apple::DICTATION_POLISH_SYSTEM_PROMPT,
    }
}

/// What has to be ready for the rewrite of a dictation that is starting.
#[derive(Debug, PartialEq, Eq)]
enum Prewarm {
    AppleIntelligence { system_prompt: String },
    Ollama { model: String },
}

/// `None` when a dictation into `focused_app` will not be rewritten.
/// `previous` is the last dictation: the instructions follow its language,
/// and two dictations in a row are usually in the same one.
async fn plan_prewarm(
    settings: &AppSettings,
    apple_available: bool,
    focused_app: Option<&str>,
    previous: Option<&str>,
) -> Option<Prewarm> {
    let resolution = resolve_app_branch(settings, focused_app);
    if !resolution.polishes() {
        return None;
    }
    let template = resolution.template()?;
    let template_prompt = effective_template_prompt(template).ok()?;
    let models = rewrite_models_with(settings, apple_available).await;
    let model = choose_summary_model(settings, &models).ok()?;
    let provider = models.iter().find(|known| known.id == model)?.provider;
    Some(match provider {
        SummaryProviderKind::AppleIntelligence => Prewarm::AppleIntelligence {
            system_prompt: polish_request(
                &template.id,
                &template_prompt,
                previous.unwrap_or_default(),
                &[],
                focused_app,
                polish_system_prompt(provider),
            )
            .system
            .into_owned(),
        },
        SummaryProviderKind::Ollama => Prewarm::Ollama { model },
    })
}

/// Load the model while the user is still speaking, so the wait at the end is
/// only for the rewrite. Starts nothing where dictations are pasted as heard.
pub async fn prewarm_dictation_polish(
    settings: &AppSettings,
    focused_app: Option<&str>,
    previous: Option<&str>,
) {
    let plan = plan_prewarm(
        settings,
        apple_intelligence_available(),
        focused_app,
        previous,
    )
    .await;
    match plan {
        None => {}
        Some(Prewarm::AppleIntelligence { system_prompt }) => {
            DictationHelper::shared().prewarm(system_prompt);
        }
        Some(Prewarm::Ollama { model }) => {
            if let Err(error) = super::ollama::load_model(&settings.ollama_url, &model).await {
                tracing::warn!(model = %model, error = %error, "Dictation polish model was not loaded ahead");
            }
        }
    }
}

/// How the rewrite ends when the request brought nothing back.
fn outcome_of_failed_request(error: &GenerationError) -> PolishOutcome {
    match error {
        GenerationError::Apple(AppleIntelligenceError::Timeout(_)) => PolishOutcome::TimedOut,
        GenerationError::Apple(
            AppleIntelligenceError::ProcessFailure(_)
            | AppleIntelligenceError::FatalBridge(_)
            | AppleIntelligenceError::ContextOverflow(_)
            | AppleIntelligenceError::GuardrailViolation(_)
            | AppleIntelligenceError::UnsupportedLanguage(_)
            | AppleIntelligenceError::Provider(_),
        )
        | GenerationError::Provider(_) => PolishOutcome::Error(PolishFailure::RequestFailed),
    }
}

/// Apply LLM polish when enabled and a provider is available. On failure, returns
/// the stripped input with the reason, so paste and history still succeed.
/// Apple Intelligence gives up at `deadline`; the caller bounds the rest.
pub async fn polish_dictation_text(
    settings: &AppSettings,
    raw_text: &str,
    available_models: &[super::SummaryModelDescriptor],
    dictionary: &[DictionaryEntry],
    focused_app: Option<&str>,
    deadline: Instant,
) -> DictationPolishResult {
    let stripped = strip_invisible_chars(raw_text);

    if let Some(result) = early_polish_dictation_result(settings, raw_text, focused_app) {
        return result;
    }

    let resolution = resolve_app_branch(settings, focused_app);
    match &resolution {
        AppBranchResolution::Rule { rule, template } => {
            tracing::debug!(rule_id = %rule.id.0, template_id = %template.id, "App branch selected");
        }
        AppBranchResolution::Raw { rule } => {
            tracing::debug!(rule_id = %rule.id.0, "App branch pastes raw text");
        }
        AppBranchResolution::Global { reason, .. } => {
            tracing::debug!(?reason, "App branch uses global polish template");
        }
    }
    let input = stripped.trim();
    let Some(template) = resolution.template() else {
        return DictationPolishResult::kept(input, PolishOutcome::Error(PolishFailure::NoTemplate));
    };
    let style = PolishTemplateId(template.id.clone());
    let failed =
        |failure: PolishFailure, provider: Option<SummaryProviderKind>| DictationPolishResult {
            text: input.to_string(),
            outcome: PolishOutcome::Error(failure),
            style: Some(style.clone()),
            provider,
        };

    let model = match choose_summary_model(settings, available_models) {
        Ok(model) => model,
        Err(err) => {
            // Silence here is what made this look like a broken feature: polish
            // was on, nothing happened, and nothing was written down.
            tracing::warn!(reason = err.message(), "Dictation polish skipped");
            return failed(PolishFailure::from(&err), None);
        }
    };

    let provider = match resolve_provider(&model) {
        Ok(provider) => provider,
        Err(err) => {
            tracing::warn!(model = %model, error = %err, "Dictation polish provider unusable");
            return failed(PolishFailure::ProviderUnusable, None);
        }
    };

    let Ok(template_prompt) = effective_template_prompt(template) else {
        return failed(PolishFailure::EmptyTemplatePrompt, Some(provider));
    };

    let request = polish_request(
        &template.id,
        &template_prompt,
        &stripped,
        dictionary,
        focused_app,
        polish_system_prompt(provider),
    );
    let no_op = |_: SummarizeProgress| {};
    let raw = match generate_with_provider(
        provider,
        super::apple::RequestPurpose::DictationPolish { deadline },
        &model,
        &settings.ollama_url,
        &request.system,
        request.user.clone(),
        request.temperature,
        super::ollama::polish_budget(super::estimate_tokens(&stripped)),
        &no_op,
        false,
    )
    .await
    {
        Ok(raw) => raw,
        Err(err) => {
            tracing::warn!(model = %model, error = %err, "Dictation polish request failed");
            return DictationPolishResult {
                text: input.to_string(),
                outcome: outcome_of_failed_request(&err),
                style: Some(style),
                provider: Some(provider),
            };
        }
    };

    let (text, outcome) = judge_polish_response(
        template.id.as_str(),
        &template_prompt,
        &request.user,
        request.instructed_in,
        &stripped,
        &raw,
    );
    if outcome.kept_original_after_attempt() {
        tracing::warn!(model = %model, reason = outcome.reason(), "Dictation polish not applied");
    }
    DictationPolishResult {
        text,
        outcome,
        style: Some(style),
        provider: Some(provider),
    }
}

/// What a provider's answer does to `input`: the text to paste, and whether
/// it is the rewrite or the input kept for a named reason. `prompt` is the user
/// prompt it answers and `instructed_in` the language of the instructions, when
/// they were per language.
fn judge_polish_response(
    template_id: &str,
    template_prompt: &str,
    prompt: &str,
    instructed_in: Option<LanguageCode>,
    input: &str,
    raw: &str,
) -> (String, PolishOutcome) {
    let kept = |outcome| (input.trim().to_string(), outcome);
    let Ok(text) = parse_polish_response(raw) else {
        return kept(PolishOutcome::Error(PolishFailure::InvalidResponse));
    };
    let text = super::formatters::apply_post_polish_formatters(&text);
    let text = match instructed_in {
        Some(language) => strip_answer_labels(template_id, language, &text, input),
        None => text,
    };
    let text = strip_prompt_leakage(&text, input, prompt);
    let text = match instructed_in {
        Some(language) => strip_copied_instructions(language, &text, input, prompt),
        None => text,
    };
    let text = match closing_rule(template_id, template_prompt) {
        Some(rule) => match repair_answer(rule, instructed_in, input, &text) {
            Ok(text) => text,
            Err(rejection) => return kept(PolishOutcome::Rejected(rejection)),
        },
        None => text,
    };
    if let Some(Err(rejection)) = instructed_in.map(|language| check_answer(language, input, &text))
    {
        return kept(PolishOutcome::Rejected(rejection));
    }
    let text = match guard_polish_content(template_id, template_prompt, input, &text) {
        Ok(text) => text,
        Err(rejection) => return kept(PolishOutcome::Rejected(rejection)),
    };
    if text.trim().is_empty() {
        return kept(PolishOutcome::Error(PolishFailure::EmptyResponse));
    }
    if let Some((latitude, language)) = latitude(template_id, template_prompt).zip(instructed_in)
        && let Err(rejection) = check_is_rewrite(latitude, language, input, &text)
    {
        return kept(PolishOutcome::Rejected(rejection));
    }
    let outcome = if text.trim() == input.trim() {
        PolishOutcome::Unchanged
    } else {
        PolishOutcome::Changed
    };
    (text, outcome)
}

#[cfg(test)]
mod tests {
    use super::{
        PROMPT_LEAK_MARKERS, SUPERSEDED_CLEAN_PROMPTS, TEMPLATE_BULLETS, TEMPLATE_CHAT,
        TEMPLATE_CLEAN, TEMPLATE_CODE, TEMPLATE_EMAIL, TEMPLATE_NO_FILLERS,
        build_polish_user_prompt, clamp_polish_expansion, default_polish_templates,
        early_polish_dictation_result, effective_template_prompt, guard_polish_content,
        is_blank_for_polish, is_own_app_name, judge_polish_response, merge_polish_templates,
        parse_polish_response, polish_request, strip_invisible_chars, strip_prompt_leakage,
        superseded_default_prompts,
    };
    use crate::filter::DictionaryEntry;
    use crate::lid::LanguageCode;
    use crate::settings::{AppSettings, DictationPolishTemplate};
    use crate::summary::{
        PolishFailure, PolishOutcome, PolishRejection, PolishSkip, SummaryProviderKind,
    };

    #[test]
    fn app_branch_shared_chat_and_code_presets_are_available() {
        let templates = default_polish_templates();
        assert!(templates.iter().any(|template| template.id == "chat"));
        assert!(templates.iter().any(|template| template.id == "code"));
    }

    fn branch(pattern: &str, template: &str, enabled: bool) -> crate::settings::AppBranchRule {
        let mut rule = crate::settings::AppBranchRule::new(
            pattern.into(),
            crate::settings::AppBranchTarget::Template(crate::settings::PolishTemplateId(
                template.into(),
            )),
        );
        rule.enabled = enabled;
        rule
    }

    #[test]
    fn app_branch_first_active_valid_substring_wins_and_reorder_changes_winner() {
        let mut settings = AppSettings {
            dictation_app_branches: vec![
                branch("mail", "chat", false),
                branch("MAIL", "email", true),
                branch("Apple", "code", true),
            ],
            ..AppSettings::default()
        };
        assert_eq!(
            super::resolve_app_branch(&settings, Some("Apple Mail"))
                .template()
                .unwrap()
                .id,
            "email"
        );
        settings.dictation_app_branches.swap(1, 2);
        assert_eq!(
            super::resolve_app_branch(&settings, Some("Apple Mail"))
                .template()
                .unwrap()
                .id,
            "code"
        );
        settings.dictation_app_branches[1].enabled = false;
        assert_eq!(
            super::resolve_app_branch(&settings, Some("Apple Mail"))
                .template()
                .unwrap()
                .id,
            "email"
        );
    }

    #[test]
    fn app_branch_invalid_rules_cannot_mask_valid_match_and_fallback_is_global() {
        let mut settings = AppSettings {
            dictation_polish_template_id: "bullets".into(),
            dictation_app_branches: vec![
                branch("", "chat", true),
                branch("Mail", "deleted", true),
                branch("mail", "email", true),
            ],
            ..AppSettings::default()
        };
        assert_eq!(
            super::resolve_app_branch(&settings, Some("MAIL"))
                .template()
                .unwrap()
                .id,
            "email"
        );
        settings.dictation_app_branches.pop();
        for app in [None, Some(""), Some("Finder"), Some("Mail")] {
            assert_eq!(
                super::resolve_app_branch(&settings, app)
                    .template()
                    .unwrap()
                    .id,
                "bullets"
            );
        }
        assert!(matches!(
            super::resolve_app_branch(&settings, Some("Mail")),
            super::AppBranchResolution::Global {
                reason: super::AppBranchFallback::MissingTemplate,
                ..
            }
        ));
    }

    #[test]
    fn app_branch_global_target_follows_global_and_shared_edits_reach_all_branches() {
        let mut settings = AppSettings::default();
        let mut global = branch("Mail", "email", true);
        global.target = crate::settings::AppBranchTarget::Global;
        settings.dictation_app_branches = vec![
            global,
            branch("Slack", "chat", true),
            branch("Messages", "chat", true),
        ];
        settings.dictation_polish_template_id = "code".into();
        assert_eq!(
            super::resolve_app_branch(&settings, Some("Mail"))
                .template()
                .unwrap()
                .id,
            "code"
        );
        settings
            .dictation_polish_templates
            .iter_mut()
            .find(|template| template.id == "chat")
            .unwrap()
            .prompt = "New shared instruction".into();
        for app in ["Slack", "Messages"] {
            assert_eq!(
                super::resolve_app_branch(&settings, Some(app))
                    .template()
                    .unwrap()
                    .prompt,
                "New shared instruction"
            );
        }
    }

    #[test]
    fn app_branch_polish_off_has_no_effect_and_stop_snapshot_remains_authoritative() {
        let mut settings = AppSettings {
            dictation_app_branches: vec![
                branch("Mail", "email", true),
                branch("Code", "code", true),
            ],
            ..AppSettings::default()
        };
        let mut frontmost = "Mail".to_owned();
        let captured_at_stop = frontmost.clone();
        frontmost = "Code".into();
        assert_eq!(
            super::resolve_app_branch(&settings, Some(&captured_at_stop))
                .template()
                .unwrap()
                .id,
            "email"
        );
        assert_eq!(
            super::resolve_app_branch(&settings, Some(&frontmost))
                .template()
                .unwrap()
                .id,
            "code"
        );
        settings.dictation_polish_enabled = false;
        assert!(matches!(
            super::resolve_app_branch(&settings, Some(&captured_at_stop)),
            super::AppBranchResolution::Global {
                reason: super::AppBranchFallback::PolishDisabled,
                ..
            }
        ));
        assert_eq!(
            early_polish_dictation_result(&settings, "Raw dictation", Some(&captured_at_stop))
                .unwrap()
                .text,
            "Raw dictation"
        );
    }

    fn branch_with(
        pattern: &str,
        template: &str,
        polish: crate::settings::AppBranchPolish,
    ) -> crate::settings::AppBranchRule {
        let mut rule = branch(pattern, template, true);
        rule.polish = polish;
        rule
    }

    #[test]
    fn app_override_decision_matrix_global_by_override_by_app() {
        use crate::settings::AppBranchPolish::{Always, Inherit, Never};
        for global in [true, false] {
            for mode in [Inherit, Always, Never] {
                let mut settings = AppSettings {
                    dictation_polish_enabled: global,
                    dictation_app_branches: vec![branch_with("Mail", "email", mode)],
                    ..AppSettings::default()
                };
                let on_match = match mode {
                    Inherit => global,
                    Always => true,
                    Never => false,
                };
                assert_eq!(
                    super::dictation_polish_applies(&settings, Some("Apple Mail")),
                    on_match,
                    "global={global} mode={mode:?} matching app"
                );
                for other in [Some("Terminal"), Some("  "), None] {
                    assert_eq!(
                        super::dictation_polish_applies(&settings, other),
                        global,
                        "global={global} mode={mode:?} app={other:?}"
                    );
                }
                settings.dictation_app_branches[0].enabled = false;
                assert_eq!(
                    super::dictation_polish_applies(&settings, Some("Apple Mail")),
                    global,
                    "an inactive rule never overrides"
                );
            }
        }
    }

    #[test]
    fn app_override_always_uses_rule_or_global_prompt_when_global_switch_is_off() {
        let mut settings = AppSettings {
            dictation_polish_enabled: false,
            dictation_polish_template_id: "bullets".into(),
            dictation_app_branches: vec![branch_with(
                "Mail",
                "email",
                crate::settings::AppBranchPolish::Always,
            )],
            ..AppSettings::default()
        };
        assert_eq!(
            super::resolve_app_branch(&settings, Some("Mail"))
                .template()
                .unwrap()
                .id,
            "email"
        );
        settings.dictation_app_branches[0].target = crate::settings::AppBranchTarget::Global;
        assert_eq!(
            super::resolve_app_branch(&settings, Some("Mail"))
                .template()
                .unwrap()
                .id,
            "bullets"
        );
        assert!(
            early_polish_dictation_result(&settings, "See you tomorrow morning", Some("Mail"))
                .is_none()
        );
        assert!(
            early_polish_dictation_result(&settings, "See you tomorrow morning", Some("Notes"))
                .is_some()
        );
    }

    #[test]
    fn app_override_first_matching_rule_decides_and_never_ignores_missing_prompt() {
        use crate::settings::AppBranchPolish::{Always, Inherit, Never};
        let mut settings = AppSettings {
            dictation_app_branches: vec![
                branch_with("Terminal", "deleted", Never),
                branch_with("Term", "code", Always),
            ],
            ..AppSettings::default()
        };
        assert!(matches!(
            super::resolve_app_branch(&settings, Some("Terminal")),
            super::AppBranchResolution::Raw { .. }
        ));
        settings.dictation_app_branches.swap(0, 1);
        assert_eq!(
            super::resolve_app_branch(&settings, Some("Terminal"))
                .template()
                .unwrap()
                .id,
            "code"
        );
        // An inherit rule with a missing prompt stays invalid and cannot
        // mask a later forced-off rule.
        settings.dictation_app_branches = vec![
            branch_with("Terminal", "deleted", Inherit),
            branch_with("Terminal", "code", Never),
        ];
        assert!(!super::dictation_polish_applies(
            &settings,
            Some("Terminal")
        ));
    }

    fn later() -> std::time::Instant {
        std::time::Instant::now() + std::time::Duration::from_secs(60)
    }

    /// SOU-336 AC3: what starts a helper is the plan, and there is none where
    /// dictations are pasted as heard.
    #[tokio::test]
    async fn only_an_app_whose_dictations_are_rewritten_gets_a_model_ready() {
        use super::{Prewarm, plan_prewarm};
        use crate::settings::AppBranchPolish;

        const FRENCH: &str = "n'oublie pas de relire le contrat avant la réunion";
        let plan = async |enabled: bool, terminal: AppBranchPolish, app: &str, previous| {
            let settings = AppSettings {
                dictation_polish_enabled: enabled,
                dictation_app_branches: vec![branch_with("Terminal", "code", terminal)],
                ..AppSettings::default()
            };
            plan_prewarm(&settings, true, Some(app), previous).await
        };

        for (enabled, terminal, app) in [
            (false, AppBranchPolish::Inherit, "Mail"),
            (false, AppBranchPolish::Inherit, "Terminal"),
            (true, AppBranchPolish::Never, "Terminal"),
        ] {
            let planned = plan(enabled, terminal, app, Some(FRENCH)).await;
            assert_eq!(planned, None, "{app}, rewrite on: {enabled}");
        }

        for (previous, instructions) in [
            (Some(FRENCH), "Tu corriges le texte brut"),
            (
                Some("please read the contract before the meeting"),
                "You correct the raw text",
            ),
            (None, super::super::apple::DICTATION_POLISH_SYSTEM_PROMPT),
        ] {
            let planned = plan(true, AppBranchPolish::Never, "Mail", previous).await;
            let Some(Prewarm::AppleIntelligence { system_prompt }) = planned else {
                panic!("Mail is rewritten: {planned:?}");
            };
            assert!(system_prompt.starts_with(instructions), "{system_prompt}");
        }
    }

    /// SOU-336 AC1: the history says the budget ran out, not that a request failed.
    #[test]
    fn only_a_spent_budget_ends_as_a_timeout() {
        use super::super::GenerationError;
        use super::outcome_of_failed_request;
        use crate::apple_intelligence::AppleIntelligenceError as Error;

        let failed = PolishOutcome::Error(PolishFailure::RequestFailed);
        for (error, outcome) in [
            (Error::Timeout("spent".into()), PolishOutcome::TimedOut),
            (Error::ProcessFailure("signal 6".into()), failed),
            (Error::FatalBridge("no executable".into()), failed),
            (Error::GuardrailViolation("refused".into()), failed),
        ] {
            assert_eq!(
                outcome_of_failed_request(&GenerationError::Apple(error)),
                outcome
            );
        }
        assert_eq!(
            outcome_of_failed_request(&GenerationError::Provider("offline".into())),
            failed
        );
    }

    #[tokio::test]
    async fn app_override_never_pastes_raw_without_reaching_a_provider() {
        let settings = AppSettings {
            // Nothing listens here: any provider call would yield a warning.
            ollama_url: "http://127.0.0.1:9".into(),
            dictation_app_branches: vec![branch_with(
                "Terminal",
                "code",
                crate::settings::AppBranchPolish::Never,
            )],
            ..AppSettings::default()
        };
        let early = early_polish_dictation_result(&settings, " ls -la\u{200b} ", Some("Terminal"))
            .expect("forced-off app skips before provider probing");
        assert_eq!(early.outcome, PolishOutcome::Skipped(PolishSkip::AppRule));
        assert_eq!(early.text, "ls -la");
        let result =
            super::polish_dictation_text(&settings, "ls -la", &[], &[], Some("Terminal"), later())
                .await;
        assert_eq!(result.outcome, PolishOutcome::Skipped(PolishSkip::AppRule));
        assert_eq!(result.text, "ls -la");
        let prose = "please list every hidden file";
        let elsewhere =
            super::polish_dictation_text(&settings, prose, &[], &[], Some("Mail"), later()).await;
        assert!(
            matches!(elsewhere.outcome, PolishOutcome::Error(_)),
            "other apps still try to polish: {:?}",
            elsewhere.outcome
        );
        assert_eq!(elsewhere.text, prose);
    }

    #[tokio::test]
    async fn app_branch_pipeline_sends_stop_app_shared_prompt_and_global_fallback() {
        use std::io::{Read, Write};
        use std::time::{Duration, Instant};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (prompt_tx, prompt_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut generations = 0;
            while generations < 3 {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "polish request timed out");
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("accept: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut request = Vec::new();
                let (header_end, length) = loop {
                    let mut buffer = [0; 4096];
                    let count = stream.read(&mut buffer).unwrap();
                    assert!(count > 0, "request closed before headers");
                    request.extend_from_slice(&buffer[..count]);
                    if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]);
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                let (key, value) = line.split_once(':')?;
                                key.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap();
                        break (end + 4, length);
                    }
                };
                while request.len() < header_end + length {
                    let mut buffer = [0; 4096];
                    let count = stream.read(&mut buffer).unwrap();
                    assert!(count > 0, "request closed before body");
                    request.extend_from_slice(&buffer[..count]);
                }
                let body = if request.starts_with(b"POST /api/show ") {
                    r#"{"model_info":{"qwen2.context_length":32768}}"#.to_string()
                } else {
                    assert!(request.starts_with(b"POST /api/generate "));
                    let request: serde_json::Value =
                        serde_json::from_slice(&request[header_end..header_end + length]).unwrap();
                    prompt_tx
                        .send(request["prompt"].as_str().unwrap().to_string())
                        .unwrap();
                    generations += 1;
                    format!(
                        "{}\n",
                        serde_json::json!({"response": "{\"text\":\"Dictated text for tomorrow.\"}", "done": true})
                    )
                };
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let mut settings = AppSettings {
            ollama_url: url,
            dictation_polish_template_id: "bullets".into(),
            dictation_app_branches: vec![
                branch("Mail", "chat", true),
                branch("Messages", "chat", true),
            ],
            ..AppSettings::default()
        };
        let models = vec![super::super::SummaryModelDescriptor {
            id: "qwen2.5:7b".into(),
            label: "Fixture".into(),
            provider: super::super::SummaryProviderKind::Ollama,
            can_summarize: true,
        }];
        settings
            .dictation_polish_templates
            .iter_mut()
            .find(|template| template.id == "chat")
            .unwrap()
            .prompt = "Shared v1 instruction".into();
        let captured_at_stop = "Mail".to_owned();
        let frontmost_during_finalize = "Visual Studio Code";
        assert_ne!(captured_at_stop, frontmost_during_finalize);
        let result = super::polish_dictation_text(
            &settings,
            "Dictated text for tomorrow.",
            &models,
            &[],
            Some(&captured_at_stop),
            later(),
        )
        .await;
        assert_eq!(result.outcome, PolishOutcome::Unchanged);
        assert_eq!(result.style.map(|style| style.0).as_deref(), Some("chat"));
        assert_eq!(result.provider, Some(SummaryProviderKind::Ollama));
        assert!(prompt_rx.recv().unwrap().contains("Shared v1 instruction"));
        settings
            .dictation_polish_templates
            .iter_mut()
            .find(|template| template.id == "chat")
            .unwrap()
            .prompt = "Shared v2 instruction".into();
        let result = super::polish_dictation_text(
            &settings,
            "Dictated text for tomorrow.",
            &models,
            &[],
            Some("Messages"),
            later(),
        )
        .await;
        assert_eq!(result.outcome, PolishOutcome::Unchanged);
        assert!(prompt_rx.recv().unwrap().contains("Shared v2 instruction"));
        settings.dictation_app_branches[0].target = crate::settings::AppBranchTarget::Template(
            crate::settings::PolishTemplateId("deleted".into()),
        );
        let result = super::polish_dictation_text(
            &settings,
            "Dictated text for tomorrow.",
            &models,
            &[],
            Some("Mail"),
            later(),
        )
        .await;
        assert_eq!(result.outcome, PolishOutcome::Unchanged);
        assert_eq!(
            result.style.map(|style| style.0).as_deref(),
            Some("bullets")
        );
        assert!(prompt_rx.recv().unwrap().contains("concise bullet list"));
        server.join().unwrap();
        settings.dictation_polish_enabled = false;
        let result = super::polish_dictation_text(
            &settings,
            "Dictated text for tomorrow.",
            &models,
            &[],
            Some("Mail"),
            later(),
        )
        .await;
        assert_eq!(result.outcome, PolishOutcome::Skipped(PolishSkip::Disabled));
        assert_eq!((result.style, result.provider), (None, None));
        assert_eq!(result.text, "Dictated text for tomorrow.");
    }

    fn dict_entry(term: &str, pronunciation: Option<&str>) -> DictionaryEntry {
        DictionaryEntry {
            id: 0,
            term: term.to_string(),
            pronunciation: pronunciation.map(str::to_string),
            category: None,
            created_at: String::new(),
            to_review: Vec::new(),
        }
    }

    fn guard_builtin_polish_content(
        template_id: &str,
        input: &str,
        output: &str,
    ) -> Result<String, PolishRejection> {
        let prompt = default_polish_templates()
            .into_iter()
            .find(|template| template.id == template_id)
            .expect("built-in polish template")
            .prompt;
        guard_polish_content(template_id, &prompt, input, output)
    }

    #[test]
    fn strip_invisible_chars_removes_zero_width_but_keeps_newlines() {
        let input = "Hello\u{200b}world\nline\u{feff}two";
        assert_eq!(strip_invisible_chars(input), "Helloworld\nlinetwo");
    }

    #[test]
    fn strip_invisible_chars_removes_soft_hyphen() {
        assert_eq!(strip_invisible_chars("soft\u{00ad}hyphen"), "softhyphen");
    }

    #[test]
    fn blank_input_is_skipped_for_polish() {
        assert!(is_blank_for_polish(""));
        assert!(is_blank_for_polish("   \u{200b}\n  "));
        assert!(!is_blank_for_polish("hello"));
    }

    #[test]
    fn parse_polish_response_accepts_plain_text() {
        assert_eq!(
            parse_polish_response("Hello, cleaned dictation.").unwrap(),
            "Hello, cleaned dictation."
        );
    }

    #[test]
    fn parse_polish_response_strips_wrapping_quotes() {
        assert_eq!(
            parse_polish_response("\"Hello world\"").unwrap(),
            "Hello world"
        );
    }

    #[test]
    fn parse_polish_response_accepts_bare_json() {
        assert_eq!(
            parse_polish_response(r#"{"text":"Polished output"}"#).unwrap(),
            "Polished output"
        );
    }

    #[test]
    fn parse_polish_response_strips_fence_and_chatty_prefix() {
        assert_eq!(
            parse_polish_response("Sure!\n```json\n{\"text\":\"  Done  \"}\n```").unwrap(),
            "Done"
        );
        assert_eq!(
            parse_polish_response("Sure!\nHello world").unwrap(),
            "Hello world"
        );
        assert_eq!(
            parse_polish_response("Subject:\nMeeting tomorrow").unwrap(),
            "Subject:\nMeeting tomorrow"
        );
    }

    #[test]
    fn parse_polish_response_rejects_empty_text_field() {
        assert!(parse_polish_response(r#"{"text":"   "}"#).is_err());
        assert!(parse_polish_response("   ").is_err());
    }

    #[test]
    fn default_templates_include_shipped_ids() {
        let templates = default_polish_templates();
        let ids: Vec<_> = templates.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                TEMPLATE_CLEAN,
                TEMPLATE_EMAIL,
                TEMPLATE_BULLETS,
                TEMPLATE_NO_FILLERS,
                super::TEMPLATE_CHAT,
                super::TEMPLATE_CODE
            ]
        );
    }

    #[test]
    fn merge_polish_templates_upgrades_an_unedited_superseded_builtin() {
        let current = default_polish_templates();
        for superseded in SUPERSEDED_CLEAN_PROMPTS {
            let stored = vec![DictationPolishTemplate {
                id: TEMPLATE_CLEAN.to_string(),
                label: "Clean up".to_string(),
                prompt: superseded.to_string(),
            }];
            let merged = merge_polish_templates(stored);
            assert_eq!(merged[0].prompt, current[0].prompt);
            assert!(
                merged[0].prompt.contains("misheard"),
                "the upgraded prompt must carry the repair instruction"
            );
        }
    }

    /// The wording of 0.19.0 and earlier, copied so that the test does not
    /// follow the list it checks.
    const EMAIL_PROMPT_UP_TO_0_19: &str = "Rewrite the dictation as a clear professional email. \
         Fix grammar and punctuation. Preserve the meaning and original language.";

    #[test]
    fn an_unedited_email_template_receives_the_current_prompt() {
        let merged = merge_polish_templates(vec![DictationPolishTemplate {
            id: TEMPLATE_EMAIL.to_string(),
            label: "Professional email".to_string(),
            prompt: EMAIL_PROMPT_UP_TO_0_19.to_string(),
        }]);
        assert_eq!(merged, default_polish_templates());
        assert_ne!(merged[1].prompt, EMAIL_PROMPT_UP_TO_0_19);
    }

    #[test]
    fn email_templates_edited_or_created_by_the_user_do_not_change() {
        let template = |id: &str, prompt: String| DictationPolishTemplate {
            id: id.to_string(),
            label: "Mine".to_string(),
            prompt,
        };
        let edited = template(
            TEMPLATE_EMAIL,
            format!("{EMAIL_PROMPT_UP_TO_0_19} Sign with my first name."),
        );
        let created = template("my_email", EMAIL_PROMPT_UP_TO_0_19.to_string());
        let merged = merge_polish_templates(vec![edited.clone(), created.clone()]);
        assert_eq!(merged[1], edited);
        assert_eq!(merged.last(), Some(&created));
    }

    #[test]
    fn merge_polish_templates_keeps_an_edited_clean_template() {
        let stored = vec![DictationPolishTemplate {
            id: TEMPLATE_CLEAN.to_string(),
            label: "Clean up".to_string(),
            prompt: "My own cleanup rules".to_string(),
        }];
        let merged = merge_polish_templates(stored);
        assert_eq!(merged[0].prompt, "My own cleanup rules");
    }

    #[test]
    fn no_current_default_is_listed_as_superseded() {
        for template in default_polish_templates() {
            assert!(
                !superseded_default_prompts(&template.id).contains(&template.prompt.as_str()),
                "{} lists its current prompt as superseded, so merge would churn forever",
                template.id
            );
        }
    }

    #[test]
    fn merge_polish_templates_preserves_edits_and_adds_new_defaults() {
        let stored = vec![DictationPolishTemplate {
            id: TEMPLATE_EMAIL.to_string(),
            label: "Custom".to_string(),
            prompt: "My email prompt".to_string(),
        }];
        let merged = merge_polish_templates(stored);
        assert_eq!(merged.len(), 6);
        assert_eq!(merged[0].id, TEMPLATE_CLEAN);
        assert_eq!(merged[1].prompt, "My email prompt");
        assert_eq!(merged[2].id, TEMPLATE_BULLETS);
    }

    #[test]
    fn merge_polish_templates_inserts_clean_for_existing_three_template_users() {
        let stored = vec![
            DictationPolishTemplate {
                id: TEMPLATE_EMAIL.to_string(),
                label: "Professional email".to_string(),
                prompt: "Edited email".to_string(),
            },
            DictationPolishTemplate {
                id: TEMPLATE_BULLETS.to_string(),
                label: "Bullet points".to_string(),
                prompt: "Edited bullets".to_string(),
            },
            DictationPolishTemplate {
                id: TEMPLATE_NO_FILLERS.to_string(),
                label: "Remove fillers".to_string(),
                prompt: "Edited fillers".to_string(),
            },
        ];
        let merged = merge_polish_templates(stored);
        let ids: Vec<_> = merged.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                TEMPLATE_CLEAN,
                TEMPLATE_EMAIL,
                TEMPLATE_BULLETS,
                TEMPLATE_NO_FILLERS,
                super::TEMPLATE_CHAT,
                super::TEMPLATE_CODE
            ]
        );
        assert_eq!(merged[1].prompt, "Edited email");
        assert_eq!(merged[2].prompt, "Edited bullets");
        assert_eq!(merged[3].prompt, "Edited fillers");
    }

    #[test]
    fn build_polish_user_prompt_includes_template_and_transcript() {
        let prompt = build_polish_user_prompt("Make bullets", "hello world", &[], None);
        assert!(prompt.contains("Make bullets"));
        assert!(prompt.contains("hello world"));
        assert!(!prompt.contains("Preferred spellings"));
        assert!(!prompt.contains("Target app:"));
    }

    #[test]
    fn build_polish_user_prompt_includes_dictionary_aliases() {
        let prompt = build_polish_user_prompt(
            "Clean this",
            "le vésix arrive",
            &[
                dict_entry("V6", Some("vésix, vee six")),
                dict_entry("Kubernetes", None),
            ],
            None,
        );
        assert!(prompt.contains("Preferred spellings / vocabulary:"));
        assert!(prompt.contains("- V6 (also heard as: vésix, vee six)"));
        assert!(prompt.contains("- Kubernetes"));
        assert!(prompt.contains("le vésix arrive"));
    }

    #[test]
    fn build_polish_user_prompt_skips_empty_dictionary_section() {
        let prompt =
            build_polish_user_prompt("Clean this", "hello", &[dict_entry("  ", None)], None);
        assert!(!prompt.contains("Preferred spellings"));
    }

    #[test]
    fn build_polish_user_prompt_includes_focused_app() {
        let prompt = build_polish_user_prompt("Clean this", "hello", &[], Some("Mail"));
        assert!(prompt.contains("Target app: Mail"));
        assert!(prompt.contains(
            "Match that app's usual tone and formatting conventions. Do not mention the app name in the output."
        ));
        let target_at = prompt.find("Target app: Mail").unwrap();
        let transcript_at = prompt.find("Dictation transcript:").unwrap();
        assert!(
            target_at < transcript_at,
            "target-app context must precede the transcript so the model cannot echo it"
        );
    }

    #[test]
    fn build_polish_user_prompt_omits_souffle_as_target_app() {
        for name in ["Soufflé", "Souffle", "soufflé", " souffle "] {
            let prompt = build_polish_user_prompt("Clean this", "hello", &[], Some(name));
            assert!(
                !prompt.contains("Target app:"),
                "own app {name:?} must not be injected as polish context"
            );
        }
        assert!(is_own_app_name("Soufflé"));
        assert!(!is_own_app_name("Mail"));
    }

    #[test]
    fn strip_prompt_leakage_drops_echoed_target_app_block() {
        let transcript = "Bonjour mesdames et messieurs, chers enfants,";
        let leaked = "Bonjour mesdames et messieurs, chers enfants,\n\n---\n\nTarget app: Soufflé\nMatch that app's usual tone and formatting conventions. Do not mention the app name in the output.";
        let prompt = build_polish_user_prompt("Clean this", transcript, &[], Some("Notes"));
        assert_eq!(
            strip_prompt_leakage(leaked, transcript, &prompt),
            transcript
        );
    }

    #[test]
    fn strip_prompt_leakage_keeps_a_dictated_target_app_line() {
        let transcript = "Target app: Mail\nPlease send this";
        let output = "Target app: Mail\nPlease send this.";
        let prompt = build_polish_user_prompt("Clean this", transcript, &[], Some("Mail"));
        assert_eq!(strip_prompt_leakage(output, transcript, &prompt), output);
    }

    /// Judges `raw` against the request a shipped style really sends.
    fn judge_shipped(template_id: &str, input: &str, raw: &str) -> (String, PolishOutcome) {
        let template_prompt = default_polish_templates()
            .into_iter()
            .find(|template| template.id == template_id)
            .unwrap()
            .prompt;
        let request = polish_request(
            template_id,
            &template_prompt,
            input,
            &[],
            Some("Mail"),
            "system",
        );
        judge_polish_response(
            template_id,
            &template_prompt,
            &request.user,
            request.instructed_in,
            input,
            raw,
        )
    }

    const SHIPPED: [&str; 6] = [
        TEMPLATE_CLEAN,
        TEMPLATE_EMAIL,
        TEMPLATE_BULLETS,
        TEMPLATE_NO_FILLERS,
        TEMPLATE_CHAT,
        TEMPLATE_CODE,
    ];

    fn assert_every_style_pastes_the_dictation(cases: &[(&str, &str)]) {
        for (input, answer) in cases {
            for style in SHIPPED {
                let (text, outcome) = judge_shipped(style, input, answer);
                assert_eq!(text, *input, "{style}: {answer}");
                assert!(
                    matches!(outcome, PolishOutcome::Rejected(_)),
                    "{style}: {answer}"
                );
            }
        }
    }

    fn assert_every_style_pastes_the_rewrite(cases: &[(&str, &str)]) {
        for (input, answer) in cases {
            for style in SHIPPED {
                assert_eq!(
                    judge_shipped(style, input, answer),
                    ((*answer).to_string(), PolishOutcome::Changed),
                    "{style}: {input}"
                );
            }
        }
    }

    /// SOU-399 AC1, AC4
    #[test]
    fn nobody_never_becomes_somebody() {
        assert_every_style_pastes_the_dictation(&[
            (
                "personne est venu au rendez-vous on fait quoi maintenant",
                "Une personne est venue au rendez-vous, on fait quoi maintenant ?",
            ),
            (
                "personne est venu au rendez-vous on fait quoi maintenant",
                "Quelqu'un est venu au rendez-vous, on fait quoi maintenant ?",
            ),
            (
                "personne est venu ce matin j'ai pas compris pourquoi",
                "Une personne est venue ce matin, je n'ai pas compris pourquoi.",
            ),
            (
                "j'ai pas le temps ce matin et personne a répondu au téléphone",
                "Je n'ai pas le temps ce matin et une personne a répondu au téléphone.",
            ),
        ]);
    }

    /// SOU-399 AC1, AC5
    #[test]
    fn nobody_may_be_written_in_full() {
        assert_every_style_pastes_the_rewrite(&[
            (
                "personne est venu au rendez-vous on fait quoi maintenant",
                "Personne n'est venu au rendez-vous, on fait quoi maintenant ?",
            ),
            (
                "personne à part Paul est venu au rendez-vous",
                "Personne, à part Paul, n'est venu au rendez-vous.",
            ),
        ]);
    }

    /// SOU-399 AC1, AC5
    #[test]
    fn a_style_that_rephrases_may_say_nobody_in_other_words() {
        for style in [TEMPLATE_EMAIL, TEMPLATE_BULLETS, TEMPLATE_CHAT] {
            let answer = "Aucune personne n'est venue au rendez-vous ce matin.";
            assert_eq!(
                judge_shipped(style, "personne est venu au rendez-vous ce matin", answer),
                (answer.to_string(), PolishOutcome::Changed)
            );
        }
    }

    /// SOU-399 AC2, AC4
    #[test]
    fn a_negation_said_without_ne_never_becomes_an_affirmation() {
        assert_every_style_pastes_the_dictation(&[
            (
                "j'ai rien vu dans le dossier partagé",
                "J'ai vu dans le dossier partagé.",
            ),
            (
                "il vient pas à la réunion de demain",
                "Il vient à la réunion de demain.",
            ),
            (
                "y a aucun problème avec la livraison",
                "Il y a un problème avec la livraison.",
            ),
            (
                "je l'ai pas vu ce matin j'ai pas le temps de chercher",
                "Je l'ai vu ce matin, je n'ai pas le temps de chercher.",
            ),
            (
                "on peut pas livrer la commande lundi matin",
                "On peut livrer la commande lundi matin.",
            ),
        ]);
    }

    /// SOU-399 AC2, AC5
    #[test]
    fn a_negation_said_without_ne_may_be_written_in_full() {
        assert_every_style_pastes_the_rewrite(&[
            (
                "j'ai rien vu dans le dossier partagé",
                "Je n'ai rien vu dans le dossier partagé.",
            ),
            (
                "il vient pas à la réunion de demain",
                "Il ne vient pas à la réunion de demain.",
            ),
            (
                "y a aucun problème avec la livraison",
                "Il n'y a aucun problème avec la livraison.",
            ),
            (
                "ce matin rien a changé dans le dossier partagé",
                "Ce matin, rien n'a changé dans le dossier partagé.",
            ),
        ]);
    }

    /// SOU-399 AC3
    #[test]
    fn somebody_never_becomes_nobody() {
        assert_every_style_pastes_the_dictation(&[
            (
                "une personne est venue au rendez-vous ce matin",
                "Personne n'est venu au rendez-vous ce matin.",
            ),
            (
                "cette personne est venue ce matin j'ai pas pu la voir",
                "Personne n'est venu ce matin, je n'ai pas pu la voir.",
            ),
        ]);
        assert_every_style_pastes_the_rewrite(&[
            (
                "une personne est venue au rendez-vous ce matin",
                "Une personne est venue au rendez-vous ce matin.",
            ),
            (
                "cette personne est venue ce matin j'ai pas pu la voir",
                "Cette personne est venue ce matin, je n'ai pas pu la voir.",
            ),
            (
                "la même personne est venue et on compte dix euros par personne",
                "La même personne est venue et on compte 10 euros par personne.",
            ),
        ]);
    }

    /// SOU-388 AC6, with answers of Apple Intelligence for the first three.
    #[test]
    fn spelled_numbers_may_come_back_in_digits() {
        assert_every_style_pastes_the_rewrite(&[
            (
                "Le total est de mille deux cent quarante-sept euros et cinquante centimes.",
                "Le total est de 1 247 euros et 50 centimes.",
            ),
            (
                "the invoice is for one thousand two hundred and fifty dollars",
                "The invoice is for 1250 dollars.",
            ),
            (
                "Mon numéro est le zéro six douze trente-quatre cinquante-six soixante-dix-huit.",
                "Mon numéro est le 06 12 34 56 78.",
            ),
            (
                "my number is one two one six two two one ten",
                "My number is 121622110.",
            ),
            (
                "rappelle moi demain à dix-huit heures trente",
                "Rappelle-moi demain à 18 h 30.",
            ),
        ]);
        assert_every_style_pastes_the_dictation(&[
            ("combien font douze fois quinze", "Cela fait 180."),
            ("how much is twelve times fifteen", "That makes 180."),
        ]);
    }

    /// SOU-388 AC6, SOU-399 AC5: the recognizers write "Non, pardon,".
    #[test]
    fn a_negation_taken_back_between_commas_may_go() {
        let said = "Il vient pas lundi, non, pardon, il vient mardi matin.";
        assert_every_style_pastes_the_rewrite(&[
            (said, "Il vient mardi matin."),
            // What Apple Intelligence answers.
            (said, "Il ne vient pas lundi, il vient mardi matin."),
            (
                "Il vient pas mardi. Non, attends, il vient mardi matin.",
                "Il vient mardi matin.",
            ),
        ]);
        let bare = "il vient pas lundi non pardon il vient mardi matin";
        for said in [said, bare] {
            assert_every_style_pastes_the_dictation(&[
                (said, "Il ne vient pas mardi matin."),
                (said, "Il vient lundi, il ne vient pas mardi matin."),
                (said, "Il ne vient pas mardi matin, il vient lundi."),
            ]);
        }
    }

    /// SOU-399 AC5
    #[test]
    fn a_correction_may_open_on_an_interjection() {
        for style in [
            TEMPLATE_EMAIL,
            TEMPLATE_BULLETS,
            TEMPLATE_CHAT,
            TEMPLATE_CODE,
        ] {
            for said in [
                "Il vient pas lundi. Ah non attends, il vient mardi matin.",
                "Il vient pas lundi. Euh, non, pardon, il vient mardi matin.",
                "Il vient pas lundi. Non non, attends, il vient mardi matin.",
            ] {
                let answer = "Il vient mardi matin.";
                assert_eq!(judge_shipped(style, said, answer).0, answer, "{style}");
                let flipped = "Il ne vient pas mardi matin.";
                assert_eq!(judge_shipped(style, said, flipped).0, said, "{style}");
            }
        }
    }

    /// SOU-399 AC1, AC2
    #[test]
    fn a_correction_takes_back_no_negation_said_earlier() {
        assert_every_style_pastes_the_dictation(&[
            (
                "Personne est venu hier. On se voit jeudi, non attends, vendredi.",
                "Une personne est venue hier. On se voit vendredi.",
            ),
            (
                "personne est venu hier on se voit jeudi non attends vendredi",
                "Une personne est venue hier, on se voit vendredi.",
            ),
            (
                "Il vient pas à la réunion. On se voit jeudi, non attends, vendredi.",
                "Il vient à la réunion. On se voit vendredi.",
            ),
        ]);
    }

    /// SOU-399 AC2, AC5
    #[test]
    fn a_denied_infinitive_stays_denied() {
        for style in [TEMPLATE_EMAIL, TEMPLATE_BULLETS, TEMPLATE_CHAT] {
            let said = "dis-lui de pas envoyer le contrat avant lundi";
            let flipped = "Veuillez lui demander d'envoyer le contrat avant lundi.";
            assert_eq!(judge_shipped(style, said, flipped).0, said, "{style}");

            for (said, answer) in [
                (
                    said,
                    "Veuillez lui demander de ne pas envoyer le contrat avant lundi.",
                ),
                (
                    "merci de pas envoyer le dossier avant lundi",
                    "Veuillez ne pas envoyer le dossier avant lundi, merci.",
                ),
                (
                    "je pars tôt demain pour pas être en retard",
                    "Je pars tôt demain afin d'être à l'heure.",
                ),
            ] {
                assert_eq!(judge_shipped(style, said, answer).0, answer, "{style}");
            }
        }
    }

    /// SOU-399 AC1
    #[test]
    fn nobody_never_becomes_somebody_with_another_verb() {
        assert_every_style_pastes_the_dictation(&[(
            "personne est venu au rendez-vous ce matin",
            "Quelqu'un est passé au rendez-vous ce matin.",
        )]);
        assert_every_style_pastes_the_rewrite(&[(
            "personne est venu mais quelqu'un a appelé ce matin",
            "Personne n'est venu, mais quelqu'un a appelé ce matin.",
        )]);
    }

    /// SOU-399 AC5, with the answer of Apple Intelligence for the first.
    #[test]
    fn a_negation_after_a_misheard_verb_is_no_step() {
        assert_every_style_pastes_the_rewrite(&[
            (
                "il la pas fait hier soir je m'en occupe",
                "Il ne l'a pas fait hier soir, je m'en occupe.",
            ),
            (
                "elle ma pas dit si le client venait demain",
                "Elle ne m'a pas dit si le client venait demain.",
            ),
        ]);
        assert_every_style_pastes_the_dictation(&[(
            "il la pas fait hier soir je m'en occupe",
            "Il l'a fait hier soir, je m'en occupe.",
        )]);
    }

    /// SOU-388 AC6, with answers of Apple Intelligence.
    #[test]
    fn a_spoken_no_may_be_written_properly() {
        assert_every_style_pastes_the_rewrite(&[
            (
                "nan c'est bon je m'occupe du dossier",
                "Non, c'est bon, je m'occupe du dossier.",
            ),
            (
                "I ain't got time to finish the report today",
                "I don't have time to finish the report today.",
            ),
        ]);
    }

    /// SOU-377 AC6, SOU-388 AC6: one check accepts it, the next must too.
    #[test]
    fn thanks_may_be_written_out_by_a_style_that_rephrases() {
        let said = "merci pour le fichier on se voit pour le point";
        let answer = "Je vous remercie pour le fichier. Je pourrai vous voir pour le point.";
        assert_eq!(
            judge_shipped(TEMPLATE_EMAIL, said, answer),
            (answer.to_string(), PolishOutcome::Changed)
        );
        assert_eq!(judge_shipped(TEMPLATE_CLEAN, said, answer).0, said);
    }

    /// SOU-399 AC5
    #[test]
    fn a_polite_rewording_without_the_negated_word_is_no_flip() {
        let (text, outcome) = judge_shipped(
            TEMPLATE_EMAIL,
            "n'oublie pas de rappeler le plombier et de lui demander combien ça va coûter",
            "Veuillez rappeler le plombier et lui demander combien cela va coûter.",
        );
        assert_eq!(outcome, PolishOutcome::Changed, "{text}");
    }

    #[test]
    fn a_dictated_word_instructions_never_cuts_the_rewrite() {
        for (input, line, bullets) in [
            (
                "here are the instructions first open the app then click on settings and choose French",
                "Here are the instructions: first open the app, then click on settings and choose French.",
                "Here are the instructions:\n- First open the app\n- Then click on settings\n- Choose French",
            ),
            (
                "voici les instructions d'abord ouvre l'application puis clique sur les réglages et choisis le français",
                "Voici les instructions: d'abord ouvre l'application, puis clique sur les réglages et choisis le français.",
                "Voici les instructions:\n- D'abord ouvre l'application\n- Puis clique sur les réglages\n- Choisis le français",
            ),
        ] {
            for (style, answer) in [
                (super::TEMPLATE_CHAT, line),
                (TEMPLATE_EMAIL, line),
                (TEMPLATE_BULLETS, bullets),
                (super::TEMPLATE_CODE, line),
                (TEMPLATE_CLEAN, line),
                (TEMPLATE_NO_FILLERS, line),
            ] {
                assert_eq!(
                    judge_shipped(style, input, answer),
                    (answer.to_string(), PolishOutcome::Changed),
                    "{style}"
                );
            }
        }
    }

    #[test]
    fn every_marker_is_kept_when_its_words_were_dictated_and_cut_otherwise() {
        for marker in PROMPT_LEAK_MARKERS {
            let output = format!("Please note this. {marker} blue and green.");
            let heard = marker.to_lowercase().replace([':', '/', '\''], "");
            for transcript in [
                format!("please note this {heard} blue and green"),
                format!("please note this {marker} blue and green"),
            ] {
                let prompt = build_polish_user_prompt("Clean this", &transcript, &[], Some("Mail"));
                assert_eq!(
                    strip_prompt_leakage(&output, &transcript, &prompt),
                    output,
                    "{marker}"
                );
            }
            let transcript = "please note this blue and green";
            let prompt = build_polish_user_prompt("Clean this", transcript, &[], Some("Mail"));
            assert_eq!(
                strip_prompt_leakage(&output, transcript, &prompt),
                "Please note this.",
                "{marker}"
            );
        }
    }

    #[test]
    fn a_copied_instruction_is_removed_even_when_its_marker_was_dictated() {
        let input = "please follow the instructions for the target app before noon";
        let said = "Please follow the instructions: they are for the target app, before noon.";
        let chat = default_polish_templates()
            .into_iter()
            .find(|template| template.id == super::TEMPLATE_CHAT)
            .unwrap()
            .prompt;
        for copied in [
            format!("Instructions:\n{chat}"),
            "Target app: Mail\nMatch that app's usual tone and formatting conventions.".into(),
        ] {
            assert_eq!(
                judge_shipped(super::TEMPLATE_CHAT, input, &format!("{said}\n\n{copied}")),
                (said.to_string(), PolishOutcome::Changed),
                "{copied}"
            );
        }
    }

    #[test]
    fn a_dictated_target_app_is_kept_when_it_is_the_focused_app() {
        let transcript = "the target app is visual studio code";
        let output = "Target app: Visual Studio Code";
        let prompt =
            build_polish_user_prompt("Clean this", transcript, &[], Some("Visual Studio Code"));
        assert_eq!(strip_prompt_leakage(output, transcript, &prompt), output);
    }

    #[test]
    fn clamp_polish_expansion_keeps_the_first_paragraph() {
        let input = "Bonjour mesdames et messieurs, chers enfants,";
        let output = "Bonjour, mesdames et messieurs, chers enfants,\n\nChers enfants, je vous souhaite une excellente journée. Je vous remercie pour votre attention et votre participation.";
        assert_eq!(
            clamp_polish_expansion(TEMPLATE_CLEAN, input, output),
            "Bonjour, mesdames et messieurs, chers enfants,"
        );
    }

    #[test]
    fn clean_polish_rejects_a_dropped_short_opening_sentence() {
        let input = "Dictation test. This opening sentence must stay in the pasted text.";
        let output = "This opening sentence must stay in the pasted text.";

        assert!(guard_builtin_polish_content(TEMPLATE_CLEAN, input, output).is_err());
    }

    #[test]
    fn clean_polish_rejects_a_dropped_interior_sentence() {
        let input =
            "Keep this opening. Confidential launch details. Send the memo tomorrow morning.";
        let output = "Keep this opening. Send the memo tomorrow morning.";

        assert!(guard_builtin_polish_content(TEMPLATE_CLEAN, input, output).is_err());
    }

    #[test]
    fn clean_polish_rejects_a_translation() {
        let input = "Bonjour, ceci est un test de dictée entièrement en français.";
        let output = "Hello, this is a dictation written entirely in English.";

        assert!(guard_builtin_polish_content(TEMPLATE_CLEAN, input, output).is_err());
    }

    #[test]
    fn clean_polish_allows_repairs_and_an_intentional_filler_opening_removal() {
        let repaired = guard_builtin_polish_content(
            TEMPLATE_CLEAN,
            "petit maitre a jour également les document Confluence s'il te plait",
            "Peux-tu mettre à jour également les documents Confluence s'il te plaît ?",
        );
        assert!(repaired.is_ok());

        let without_filler = guard_builtin_polish_content(
            TEMPLATE_NO_FILLERS,
            "Euh. Envoie le document à Camille demain.",
            "Envoie le document à Camille demain.",
        );
        assert!(without_filler.is_ok());
    }

    #[test]
    fn clean_polish_allows_an_explicit_self_correction() {
        let result = guard_builtin_polish_content(
            TEMPLATE_CLEAN,
            "Approve the detailed budget proposal and send every attachment to Alice and Bob by Friday. Scratch that. Reject the proposal tomorrow.",
            "Reject the proposal tomorrow.",
        );

        assert!(result.is_ok());
    }

    #[test]
    fn clean_polish_allows_an_inline_self_correction_and_guards_its_replacement() {
        let result = guard_builtin_polish_content(
            TEMPLATE_CLEAN,
            "Approve the detailed budget proposal. No wait, reject it.",
            "Reject it.",
        );
        assert!(result.is_ok());

        let missing_replacement = guard_builtin_polish_content(
            TEMPLATE_CLEAN,
            "Approve the detailed budget proposal. No wait, reject it tomorrow.",
            "Tomorrow.",
        );
        assert!(missing_replacement.is_err());
    }

    #[test]
    fn clean_polish_rejects_an_omitted_instruction_with_shared_words() {
        let input = "Please send the invoice today. Please cancel the invoice tomorrow.";
        let output = "Please send the invoice today.";

        assert!(guard_builtin_polish_content(TEMPLATE_CLEAN, input, output).is_err());
    }

    #[test]
    fn clean_polish_rejects_a_removed_negation() {
        let result = guard_builtin_polish_content(
            TEMPLATE_CLEAN,
            "Do not send the invoice today.",
            "Do send the invoice today.",
        );
        assert!(result.is_err());

        let contracted = guard_builtin_polish_content(
            TEMPLATE_CLEAN,
            "Don't send the invoice.",
            "Send the invoice.",
        );
        assert!(contracted.is_err());
    }

    #[test]
    fn clean_polish_rejects_extended_and_french_apostrophe_negation_loss() {
        let cannot = guard_builtin_polish_content(
            TEMPLATE_CLEAN,
            "You cannot send the invoice today.",
            "You can send the invoice today.",
        );
        assert!(cannot.is_err());

        let french = guard_builtin_polish_content(
            TEMPLATE_CLEAN,
            "N'envoyez le rapport demain.",
            "Envoyez le rapport demain.",
        );
        assert!(french.is_err());

        let non_negations = guard_builtin_polish_content(
            TEMPLATE_CLEAN,
            "La version N accueille une personne de plus.",
            "La version accueille une personne.",
        );
        assert!(non_negations.is_ok());
    }

    #[test]
    fn clean_polish_matches_negation_to_each_retained_instruction() {
        let result = guard_builtin_polish_content(
            TEMPLATE_CLEAN,
            "Do not send the invoice today. Do not cancel the meeting tomorrow.",
            "Do send the invoice today. Do not cancel the meeting tomorrow.",
        );

        assert!(result.is_err());
    }

    #[test]
    fn clean_polish_accepts_unchanged_text_with_a_negation_in_one_clause() {
        for text in [
            "On garde la version actuelle pour la démo et on ne touche pas au reste.",
            "Je veux bien venir demain avec toute l'équipe mais je ne serai pas là avant midi.",
            "Il faut que tu relises le document ce soir et surtout n'oublie pas la conclusion.",
            "Send the report to the whole team today but don't share the budget.",
            "Non. Je viendrai demain matin.",
        ] {
            let result = guard_builtin_polish_content(TEMPLATE_CLEAN, text, text);
            assert_eq!(result.as_deref(), Ok(text));
        }
    }

    #[test]
    fn clean_polish_accepts_repairs_around_a_negation() {
        for (input, output) in [
            (
                "so I think we should ship the bill tomorrow and not weight for the review",
                "So I think we should ship the bill tomorrow and not wait for the review.",
            ),
            (
                "il y a trop de bruit dans la salle de réunion je ne viens pas",
                "Il y a trop de bruit dans la salle de réunion. Je ne viens pas.",
            ),
            (
                "tu ne peut pas venir la salle est prise",
                "Tu ne peux pas venir. La salle est prise.",
            ),
        ] {
            let result = guard_builtin_polish_content(TEMPLATE_CLEAN, input, output);
            assert_eq!(result.as_deref(), Ok(output));
        }
    }

    #[test]
    fn clean_polish_does_not_read_a_self_correction_as_a_negation() {
        for (input, output) in [
            (
                "la réunion est décalée à jeudi non attends vendredi à quatorze heures",
                "La réunion est décalée à vendredi à 14 heures.",
            ),
            (
                "envoie le document à Julie non pardon à Sophie avant midi",
                "Envoie le document à Sophie avant midi.",
            ),
            (
                "new sync at three pm no wait four pm with the design team",
                "New sync at 4 pm with the design team.",
            ),
        ] {
            let result = guard_builtin_polish_content(TEMPLATE_CLEAN, input, output);
            assert_eq!(result.as_deref(), Ok(output));
        }
    }

    #[test]
    fn clean_polish_rejects_a_negation_lost_or_moved_between_clauses() {
        for (input, output) in [
            (
                "On garde la version actuelle et on ne touche pas au reste.",
                "On garde la version actuelle et on touche au reste.",
            ),
            (
                "Ne supprime pas la branche mais envoie le rapport.",
                "Supprime la branche mais n'envoie pas le rapport.",
            ),
            (
                "Ne touche pas à la prod et envoie le mail à Julie non pardon à Sophie.",
                "Touche à la prod et envoie le mail à Sophie.",
            ),
            (
                "il y a trop de bruit dans la salle je ne viens pas",
                "Il y a trop de bruit dans la salle. Je viens.",
            ),
        ] {
            assert!(guard_builtin_polish_content(TEMPLATE_CLEAN, input, output).is_err());
        }
    }

    #[test]
    fn clean_polish_rejects_a_negation_lost_before_a_self_correction() {
        for (input, lost, corrected) in [
            (
                "je ne peux pas venir lundi non attends mardi",
                "Je peux venir mardi.",
                "Je ne peux pas venir mardi.",
            ),
            (
                "je viens pas lundi non attends mardi",
                "Je viens mardi.",
                "Je ne viens pas mardi.",
            ),
            (
                "il n'a pas parlé à Julie non pardon à Sophie",
                "Il a parlé à Sophie.",
                "Il n'a pas parlé à Sophie.",
            ),
            (
                "ne l'envoie pas à Julie non pardon à Sophie",
                "Envoie-le à Sophie.",
                "Ne l'envoie pas à Sophie.",
            ),
            (
                "ne touche pas à la prod, envoie le mail à Julie, non pardon, à Sophie",
                "Touche à la prod, envoie le mail à Julie, non pardon, à Sophie.",
                "Ne touche pas à la prod, envoie le mail à Sophie.",
            ),
            (
                "I can't come on Monday no wait Tuesday",
                "I can come on Tuesday.",
                "I can't come on Tuesday.",
            ),
            (
                "Do not deploy tonight. No sorry, I meant tomorrow night.",
                "Deploy tomorrow night.",
                "Do not deploy tomorrow night.",
            ),
            (
                "Je ne peux pas venir lundi. Non, attends, mardi.",
                "Je peux venir mardi.",
                "Je ne peux pas venir mardi.",
            ),
        ] {
            let result = guard_builtin_polish_content(TEMPLATE_CLEAN, input, lost);
            assert!(result.is_err(), "{input} => {lost}");
            let result = guard_builtin_polish_content(TEMPLATE_CLEAN, input, corrected);
            assert_eq!(result.as_deref(), Ok(corrected), "{input}");
        }
    }

    #[test]
    fn clean_polish_accepts_a_self_correction_that_cancels_a_negation() {
        for (input, output) in [
            (
                "je ne viens pas lundi non attends je viens mardi",
                "Je viens mardi.",
            ),
            (
                "je ne viens pas lundi non attends on se voit mardi et je te rappelle",
                "On se voit mardi et je te rappelle.",
            ),
            (
                "le rapport n'est pas prêt non attends il est prêt",
                "Le rapport est prêt.",
            ),
            (
                "there is no meeting on Monday no wait there is one on Tuesday",
                "There is a meeting on Tuesday.",
            ),
            (
                "Do not send it to Bob. No sorry, send it to Alice.",
                "Send it to Alice.",
            ),
            (
                "je ne viens pas lundi non attends je ne viens pas mardi",
                "Je ne viens pas mardi.",
            ),
            (
                "je ne peux pas lundi non attends pas mardi",
                "Je ne peux pas mardi.",
            ),
            (
                "la réunion est jeudi non attends vendredi non pardon samedi",
                "La réunion est samedi.",
            ),
        ] {
            let result = guard_builtin_polish_content(TEMPLATE_CLEAN, input, output);
            assert_eq!(result.as_deref(), Ok(output), "{input}");
        }
    }

    #[test]
    fn edited_builtin_prompt_skips_the_builtin_preservation_guard() {
        let result = guard_polish_content(
            TEMPLATE_CLEAN,
            "Rewrite this concisely.",
            "The first detailed instruction must remain. The second detailed instruction must remain.",
            "Keep both instructions.",
        );

        assert!(result.is_ok());
    }

    #[test]
    fn no_fillers_ignores_removed_fillers_in_the_retention_threshold() {
        let result = guard_builtin_polish_content(
            TEMPLATE_NO_FILLERS,
            "um um um hello there",
            "hello there",
        );

        assert!(result.is_ok());
    }

    /// SOU-333: what a provider's answer does is named, whichever way it goes.
    #[test]
    fn a_provider_answer_is_judged_into_one_named_result() {
        let clean = default_polish_templates()
            .into_iter()
            .find(|template| template.id == TEMPLATE_CLEAN)
            .unwrap()
            .prompt;
        let input = "euh on se voit mardi a la gare. Ne prends pas la voiture.";
        let judge = |raw: &str| {
            judge_polish_response(
                TEMPLATE_CLEAN,
                &clean,
                input,
                Some(LanguageCode::Fr),
                input,
                raw,
            )
        };

        assert_eq!(
            judge("On se voit mardi à la gare. Ne prends pas la voiture."),
            (
                "On se voit mardi à la gare. Ne prends pas la voiture.".to_string(),
                PolishOutcome::Changed
            )
        );
        assert_eq!(judge(input), (input.to_string(), PolishOutcome::Unchanged));
        assert_eq!(
            judge("On se voit mardi à la gare."),
            (
                input.to_string(),
                PolishOutcome::Rejected(PolishRejection::ContentDropped)
            )
        );
        let padded = format!(
            "{input} {}",
            "Merci beaucoup pour votre attention. ".repeat(8)
        );
        assert_eq!(
            judge(&padded),
            (
                input.to_string(),
                PolishOutcome::Rejected(PolishRejection::Expansion)
            )
        );
        assert_eq!(
            judge("   "),
            (
                input.to_string(),
                PolishOutcome::Error(PolishFailure::InvalidResponse)
            )
        );
    }

    #[test]
    fn clamp_polish_expansion_does_not_touch_email_template() {
        let input = "hello";
        let output = "Subject: Hello\n\nHello,\n\nI wanted to follow up.\n\nBest regards";
        assert_eq!(
            clamp_polish_expansion(TEMPLATE_EMAIL, input, output),
            output
        );
    }

    #[test]
    fn build_polish_user_prompt_omits_blank_app_context() {
        let prompt = build_polish_user_prompt("Clean this", "hello", &[], Some("  "));
        assert!(!prompt.contains("Target app:"));
    }

    #[test]
    fn early_polish_dictation_skips_when_disabled_without_providers() {
        let settings = AppSettings {
            dictation_polish_enabled: false,
            ..AppSettings::default()
        };

        let result = early_polish_dictation_result(&settings, "hello world", None).unwrap();
        assert_eq!(result.outcome, PolishOutcome::Skipped(PolishSkip::Disabled));
        assert_eq!(result.text, "hello world");
    }

    #[test]
    fn early_polish_dictation_skips_blank_without_providers() {
        let settings = AppSettings {
            dictation_polish_enabled: true,
            ..AppSettings::default()
        };

        let result = early_polish_dictation_result(&settings, "   \u{200b}\n  ", None).unwrap();
        assert_eq!(
            result.outcome,
            PolishOutcome::Skipped(PolishSkip::BlankInput)
        );
        assert!(result.text.is_empty());
    }

    #[test]
    fn early_polish_dictation_returns_none_when_polish_would_run() {
        let settings = AppSettings {
            dictation_polish_enabled: true,
            ..AppSettings::default()
        };

        assert!(
            early_polish_dictation_result(&settings, "see you tomorrow morning", None).is_none()
        );
    }

    #[test]
    fn effective_template_prompt_falls_back_to_default_when_cleared() {
        let template = DictationPolishTemplate {
            id: TEMPLATE_EMAIL.to_string(),
            label: "Email".to_string(),
            prompt: "   ".to_string(),
        };

        let prompt = effective_template_prompt(&template).unwrap();
        assert_eq!(
            prompt,
            default_polish_templates()
                .into_iter()
                .find(|candidate| candidate.id == TEMPLATE_EMAIL)
                .expect("default email template")
                .prompt
        );
    }

    #[test]
    fn effective_template_prompt_rejects_empty_custom_and_default() {
        let template = DictationPolishTemplate {
            id: "custom".to_string(),
            label: "Custom".to_string(),
            prompt: "   ".to_string(),
        };

        assert!(effective_template_prompt(&template).is_err());
    }
}
