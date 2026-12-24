//! What the optional rewrite of one dictation did. One vocabulary for the
//! history columns, the export, the log line and the HUD.

use super::ModelChoiceError;

/// The model answered and a check refused its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolishRejection {
    /// A clean template lost a sentence, a negation or most of the words, or a
    /// shipped style turned a request, an hour or a French negation into
    /// something else.
    ContentDropped,
    /// A clean template added far more than was dictated.
    Expansion,
    /// The answer is not in the language of the dictation.
    OtherLanguage,
    /// The answer recites an example from the instructions.
    CopiedExample,
    /// The place of a voice snippet was lost or repeated.
    SnippetAltered,
    /// A shipped style replied to the dictation, or carried it out.
    NotARewrite,
}

/// A rewrite was due and no usable text came back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolishFailure {
    NoTemplate,
    EmptyTemplatePrompt,
    AppleIntelligenceUnavailable,
    NoOllamaModel,
    NoProvider,
    ProviderUnusable,
    RequestFailed,
    InvalidResponse,
    EmptyResponse,
    /// The settings or the dictionary could not be read.
    Storage,
}

impl From<&ModelChoiceError> for PolishFailure {
    fn from(error: &ModelChoiceError) -> Self {
        match error {
            ModelChoiceError::AppleIntelligenceUnavailable => Self::AppleIntelligenceUnavailable,
            ModelChoiceError::NoOllamaModel => Self::NoOllamaModel,
            ModelChoiceError::NoProvider => Self::NoProvider,
        }
    }
}

/// No rewrite was due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolishSkip {
    /// The rewrite is switched off.
    Disabled,
    /// A rule pastes the dictation as heard in this app.
    AppRule,
    BlankInput,
    /// Only voice snippets were said.
    Snippet,
    /// Three words or fewer: a shipped style has little to correct, and the
    /// language of so short a text is often misread.
    TooShort,
    /// Too mixed or unusual to name its language: a shipped style could
    /// translate it.
    UncertainLanguage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolishOutcome {
    Changed,
    Unchanged,
    Rejected(PolishRejection),
    Error(PolishFailure),
    TimedOut,
    Skipped(PolishSkip),
}

impl PolishOutcome {
    pub const ALL: [Self; 25] = [
        Self::Changed,
        Self::Unchanged,
        Self::Rejected(PolishRejection::ContentDropped),
        Self::Rejected(PolishRejection::Expansion),
        Self::Rejected(PolishRejection::OtherLanguage),
        Self::Rejected(PolishRejection::CopiedExample),
        Self::Rejected(PolishRejection::SnippetAltered),
        Self::Error(PolishFailure::NoTemplate),
        Self::Error(PolishFailure::EmptyTemplatePrompt),
        Self::Error(PolishFailure::AppleIntelligenceUnavailable),
        Self::Error(PolishFailure::NoOllamaModel),
        Self::Error(PolishFailure::NoProvider),
        Self::Error(PolishFailure::ProviderUnusable),
        Self::Error(PolishFailure::RequestFailed),
        Self::Error(PolishFailure::InvalidResponse),
        Self::Error(PolishFailure::EmptyResponse),
        Self::Error(PolishFailure::Storage),
        Self::TimedOut,
        Self::Skipped(PolishSkip::Disabled),
        Self::Skipped(PolishSkip::AppRule),
        Self::Skipped(PolishSkip::BlankInput),
        Self::Skipped(PolishSkip::Snippet),
        Self::Skipped(PolishSkip::UncertainLanguage),
        Self::Skipped(PolishSkip::TooShort),
        Self::Rejected(PolishRejection::NotARewrite),
    ];

    /// Stored and exported spelling of the result.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Changed => "changed",
            Self::Unchanged => "unchanged",
            Self::Rejected(_) => "rejected",
            Self::Error(_) => "error",
            Self::TimedOut => "timed_out",
            Self::Skipped(_) => "skipped",
        }
    }

    /// Stored and exported spelling of why, for the results that have a why.
    pub const fn reason(self) -> Option<&'static str> {
        match self {
            Self::Changed | Self::Unchanged | Self::TimedOut => None,
            Self::Rejected(rejection) => Some(match rejection {
                PolishRejection::ContentDropped => "content_dropped",
                PolishRejection::Expansion => "expansion",
                PolishRejection::OtherLanguage => "other_language",
                PolishRejection::CopiedExample => "copied_example",
                PolishRejection::SnippetAltered => "snippet_altered",
                PolishRejection::NotARewrite => "not_a_rewrite",
            }),
            Self::Error(failure) => Some(match failure {
                PolishFailure::NoTemplate => "no_template",
                PolishFailure::EmptyTemplatePrompt => "empty_template_prompt",
                PolishFailure::AppleIntelligenceUnavailable => "apple_intelligence_unavailable",
                PolishFailure::NoOllamaModel => "no_ollama_model",
                PolishFailure::NoProvider => "no_provider",
                PolishFailure::ProviderUnusable => "provider_unusable",
                PolishFailure::RequestFailed => "request_failed",
                PolishFailure::InvalidResponse => "invalid_response",
                PolishFailure::EmptyResponse => "empty_response",
                PolishFailure::Storage => "storage",
            }),
            Self::Skipped(skip) => Some(match skip {
                PolishSkip::Disabled => "disabled",
                PolishSkip::AppRule => "app_rule",
                PolishSkip::BlankInput => "blank_input",
                PolishSkip::Snippet => "snippet",
                PolishSkip::UncertainLanguage => "uncertain_language",
                PolishSkip::TooShort => "too_short",
            }),
        }
    }

    /// `None` for a pair this version does not write.
    pub fn parse(code: &str, reason: Option<&str>) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|outcome| outcome.code() == code && outcome.reason() == reason)
    }

    /// A rewrite was due and what was heard went out instead.
    pub const fn kept_original_after_attempt(self) -> bool {
        match self {
            Self::Rejected(_) | Self::Error(_) | Self::TimedOut => true,
            Self::Changed | Self::Unchanged | Self::Skipped(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::summary::SummaryProviderKind;

    /// Fails to compile when a variant is added without its place in `ALL`.
    fn index_in_all(outcome: PolishOutcome) -> usize {
        match outcome {
            PolishOutcome::Changed => 0,
            PolishOutcome::Unchanged => 1,
            PolishOutcome::Rejected(PolishRejection::ContentDropped) => 2,
            PolishOutcome::Rejected(PolishRejection::Expansion) => 3,
            PolishOutcome::Rejected(PolishRejection::OtherLanguage) => 4,
            PolishOutcome::Rejected(PolishRejection::CopiedExample) => 5,
            PolishOutcome::Rejected(PolishRejection::SnippetAltered) => 6,
            PolishOutcome::Error(PolishFailure::NoTemplate) => 7,
            PolishOutcome::Error(PolishFailure::EmptyTemplatePrompt) => 8,
            PolishOutcome::Error(PolishFailure::AppleIntelligenceUnavailable) => 9,
            PolishOutcome::Error(PolishFailure::NoOllamaModel) => 10,
            PolishOutcome::Error(PolishFailure::NoProvider) => 11,
            PolishOutcome::Error(PolishFailure::ProviderUnusable) => 12,
            PolishOutcome::Error(PolishFailure::RequestFailed) => 13,
            PolishOutcome::Error(PolishFailure::InvalidResponse) => 14,
            PolishOutcome::Error(PolishFailure::EmptyResponse) => 15,
            PolishOutcome::Error(PolishFailure::Storage) => 16,
            PolishOutcome::TimedOut => 17,
            PolishOutcome::Skipped(PolishSkip::Disabled) => 18,
            PolishOutcome::Skipped(PolishSkip::AppRule) => 19,
            PolishOutcome::Skipped(PolishSkip::BlankInput) => 20,
            PolishOutcome::Skipped(PolishSkip::Snippet) => 21,
            PolishOutcome::Skipped(PolishSkip::UncertainLanguage) => 22,
            PolishOutcome::Skipped(PolishSkip::TooShort) => 23,
            PolishOutcome::Rejected(PolishRejection::NotARewrite) => 24,
        }
    }

    #[test]
    fn every_outcome_round_trips_through_its_stored_spelling() {
        for (index, outcome) in PolishOutcome::ALL.into_iter().enumerate() {
            assert_eq!(index_in_all(outcome), index);
            assert_eq!(
                PolishOutcome::parse(outcome.code(), outcome.reason()),
                Some(outcome)
            );
        }
    }

    #[test]
    fn the_six_results_keep_their_stored_spelling() {
        let codes: std::collections::BTreeSet<_> = PolishOutcome::ALL
            .into_iter()
            .map(PolishOutcome::code)
            .collect();
        assert_eq!(
            codes.into_iter().collect::<Vec<_>>(),
            [
                "changed",
                "error",
                "rejected",
                "skipped",
                "timed_out",
                "unchanged"
            ]
        );
    }

    #[test]
    fn an_unknown_spelling_is_not_guessed() {
        assert_eq!(PolishOutcome::parse("rewritten", None), None);
        assert_eq!(PolishOutcome::parse("rejected", Some("too_long")), None);
        assert_eq!(PolishOutcome::parse("rejected", None), None);
        assert_eq!(PolishOutcome::parse("changed", Some("snippet")), None);
    }

    /// AC2: the HUD speaks up exactly when a rewrite was due and did not land.
    #[test]
    fn only_a_rewrite_that_was_due_and_did_not_land_keeps_the_original() {
        for outcome in PolishOutcome::ALL {
            let expected = match outcome.code() {
                "rejected" | "error" | "timed_out" => true,
                "changed" | "unchanged" | "skipped" => false,
                other => panic!("unexpected code {other}"),
            };
            assert_eq!(
                outcome.kept_original_after_attempt(),
                expected,
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn provider_stored_spelling_is_the_json_one() {
        for provider in [
            SummaryProviderKind::Ollama,
            SummaryProviderKind::AppleIntelligence,
        ] {
            assert_eq!(
                serde_json::to_string(&provider).unwrap(),
                format!("\"{}\"", provider.as_str())
            );
            assert_eq!(
                SummaryProviderKind::parse(provider.as_str()),
                Some(provider)
            );
        }
        assert_eq!(SummaryProviderKind::parse("elsewhere"), None);
    }
}
