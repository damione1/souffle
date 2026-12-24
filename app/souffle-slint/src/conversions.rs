//! Exhaustive domain/UI conversions live with the generated UI types.
use souffle_lib::engine::TranscriptionRuntimePhase;
use souffle_lib::i18n::UiLocale;
use souffle_lib::snippets::SnippetPlacement;

impl From<UiLocale> for crate::AppLocale {
    fn from(locale: UiLocale) -> Self {
        match locale {
            UiLocale::En => Self::En,
            UiLocale::Fr => Self::Fr,
            UiLocale::De => Self::De,
            UiLocale::Es => Self::Es,
            UiLocale::It => Self::It,
            UiLocale::PtBr => Self::PtBr,
            UiLocale::Nl => Self::Nl,
            UiLocale::Pl => Self::Pl,
            UiLocale::Uk => Self::Uk,
            UiLocale::Ru => Self::Ru,
        }
    }
}

impl From<crate::AppLocale> for UiLocale {
    fn from(locale: crate::AppLocale) -> Self {
        match locale {
            crate::AppLocale::En => Self::En,
            crate::AppLocale::Fr => Self::Fr,
            crate::AppLocale::De => Self::De,
            crate::AppLocale::Es => Self::Es,
            crate::AppLocale::It => Self::It,
            crate::AppLocale::PtBr => Self::PtBr,
            crate::AppLocale::Nl => Self::Nl,
            crate::AppLocale::Pl => Self::Pl,
            crate::AppLocale::Uk => Self::Uk,
            crate::AppLocale::Ru => Self::Ru,
        }
    }
}

impl From<SnippetPlacement> for crate::SnippetPlacement {
    fn from(placement: SnippetPlacement) -> Self {
        match placement {
            SnippetPlacement::Start => Self::Start,
            SnippetPlacement::Anywhere => Self::Anywhere,
        }
    }
}

impl From<crate::SnippetPlacement> for SnippetPlacement {
    fn from(placement: crate::SnippetPlacement) -> Self {
        match placement {
            crate::SnippetPlacement::Start => Self::Start,
            crate::SnippetPlacement::Anywhere => Self::Anywhere,
        }
    }
}

impl From<TranscriptionRuntimePhase> for crate::TranscriptionPhase {
    fn from(phase: TranscriptionRuntimePhase) -> Self {
        match phase {
            TranscriptionRuntimePhase::DownloadRequired => Self::DownloadRequired,
            TranscriptionRuntimePhase::Downloading => Self::Downloading,
            TranscriptionRuntimePhase::LoadRequired => Self::LoadRequired,
            TranscriptionRuntimePhase::Loading => Self::Loading,
            TranscriptionRuntimePhase::Ready => Self::Ready,
            TranscriptionRuntimePhase::Unloading => Self::Unloading,
            TranscriptionRuntimePhase::Failed => Self::Failed,
            TranscriptionRuntimePhase::AudioFailed => Self::AudioFailed,
        }
    }
}

impl From<crate::TranscriptionPhase> for TranscriptionRuntimePhase {
    fn from(phase: crate::TranscriptionPhase) -> Self {
        match phase {
            crate::TranscriptionPhase::DownloadRequired => Self::DownloadRequired,
            crate::TranscriptionPhase::Downloading => Self::Downloading,
            crate::TranscriptionPhase::LoadRequired => Self::LoadRequired,
            crate::TranscriptionPhase::Loading => Self::Loading,
            crate::TranscriptionPhase::Ready => Self::Ready,
            crate::TranscriptionPhase::Unloading => Self::Unloading,
            crate::TranscriptionPhase::Failed => Self::Failed,
            crate::TranscriptionPhase::AudioFailed => Self::AudioFailed,
        }
    }
}

impl From<souffle_lib::engine::TranscriptionUnavailableReason>
    for crate::TranscriptionUnavailableReason
{
    fn from(reason: souffle_lib::engine::TranscriptionUnavailableReason) -> Self {
        use souffle_lib::engine::TranscriptionUnavailableReason as Domain;
        match reason {
            Domain::OsUnsupported => Self::OsUnsupported,
            Domain::DeviceUnsupported => Self::DeviceUnsupported,
            Domain::BuildUnsupported => Self::BuildUnsupported,
            Domain::LocaleUnsupported => Self::LocaleUnsupported,
            Domain::AssetsUnsupported => Self::AssetsUnsupported,
            Domain::CheckFailed => Self::CheckFailed,
        }
    }
}

impl From<souffle_lib::engine::ModelStrength> for crate::ModelStrength {
    fn from(strength: souffle_lib::engine::ModelStrength) -> Self {
        use souffle_lib::engine::ModelStrength as Domain;
        match strength {
            Domain::WritesWhileSpeaking => Self::WritesWhileSpeaking,
            Domain::ManyLanguages => Self::ManyLanguages,
            Domain::LargeEnglishModel => Self::LargeEnglishModel,
            Domain::FewWrongWords => Self::FewWrongWords,
            Domain::LighterThanTurbo => Self::LighterThanTurbo,
            Domain::LessMemoryThanTurbo => Self::LessMemoryThanTurbo,
            Domain::FasterThanWhisper => Self::FasterThanWhisper,
            Domain::ManagedByMacos => Self::ManagedByMacos,
        }
    }
}

impl From<souffle_lib::engine::ModelLimit> for crate::ModelLimit {
    fn from(limit: souffle_lib::engine::ModelLimit) -> Self {
        use souffle_lib::engine::ModelLimit as Domain;
        match limit {
            Domain::FrenchAndEnglishOnly => Self::FrenchAndEnglishOnly,
            Domain::RussianAndEnglishOnly => Self::RussianAndEnglishOnly,
            Domain::HeavyAndMaySkipWords => Self::HeavyAndMaySkipWords,
            Domain::HeavierThanQ5 => Self::HeavierThanQ5,
            Domain::SlowerAndMaySkipSentences => Self::SlowerAndMaySkipSentences,
            Domain::MoreWrongWordsThanWhisper => Self::MoreWrongWordsThanWhisper,
            Domain::FewerLanguagesThanWhisper => Self::FewerLanguagesThanWhisper,
            Domain::MacLanguageOnly => Self::MacLanguageOnly,
            Domain::NoRussianAndMaySwitchLanguage => Self::NoRussianAndMaySwitchLanguage,
        }
    }
}

impl From<crate::TranscriptionUnavailableReason>
    for souffle_lib::engine::TranscriptionUnavailableReason
{
    fn from(reason: crate::TranscriptionUnavailableReason) -> Self {
        match reason {
            crate::TranscriptionUnavailableReason::OsUnsupported => Self::OsUnsupported,
            crate::TranscriptionUnavailableReason::DeviceUnsupported => Self::DeviceUnsupported,
            crate::TranscriptionUnavailableReason::BuildUnsupported => Self::BuildUnsupported,
            crate::TranscriptionUnavailableReason::LocaleUnsupported => Self::LocaleUnsupported,
            crate::TranscriptionUnavailableReason::AssetsUnsupported => Self::AssetsUnsupported,
            crate::TranscriptionUnavailableReason::CheckFailed => Self::CheckFailed,
        }
    }
}

impl From<crate::SystemSettingsPane> for souffle_lib::commands::SystemSettingsPane {
    fn from(pane: crate::SystemSettingsPane) -> Self {
        match pane {
            crate::SystemSettingsPane::AppleIntelligence => Self::AppleIntelligence,
            crate::SystemSettingsPane::LanguageAndRegion => Self::LanguageAndRegion,
            crate::SystemSettingsPane::SoftwareUpdate => Self::SoftwareUpdate,
        }
    }
}

impl From<souffle_lib::commands::SystemSettingsPane> for crate::SystemSettingsPane {
    fn from(pane: souffle_lib::commands::SystemSettingsPane) -> Self {
        match pane {
            souffle_lib::commands::SystemSettingsPane::AppleIntelligence => Self::AppleIntelligence,
            souffle_lib::commands::SystemSettingsPane::LanguageAndRegion => Self::LanguageAndRegion,
            souffle_lib::commands::SystemSettingsPane::SoftwareUpdate => Self::SoftwareUpdate,
        }
    }
}
