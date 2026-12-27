//! Transcription model tab (SOU-188 milestone 6, AC2). The download/switch
//! state machine itself is never reimplemented here: every transition goes
//! through the same commands the Svelte controller calls
//! (`get_model_status`, `download_model`, `load_model`), this module only
//! builds the picker's flat option list and formats display strings - port
//! of `features/transcription/catalog.ts`'s pure functions.

use crate::{
    LanguageSummary, MainWindow, ModelHighlights, ModelLanguages, ModelLimit, ModelStrength,
};
use slint::{ComponentHandle, Model};
use souffle_lib::engine::{
    ModelLifecycle, TranscriptionCatalog, TranscriptionEngineDescriptor,
    TranscriptionModelDescriptor, TranscriptionProfileSelection,
    TranscriptionRuntimeBackendDescriptor, TranscriptionRuntimePhase,
    recommended_transcription_profile,
};
use souffle_lib::i18n::{UiLocale, language_name};
use souffle_lib::models::DownloadProgress;
use std::collections::HashMap;
use strum::VariantArray;

pub struct FlatModelOption {
    pub engine_id: String,
    pub model_id: String,
    pub backend_id: String,
    pub label: String,
    /// Full name of the model to take instead, when this one is deprecated.
    pub advised_instead: Option<String>,
    pub highlights: souffle_lib::engine::ModelHighlights,
    /// Language tags, as the catalogue gives them.
    pub languages: Vec<String>,
    /// As the catalogue gives it; `None` when the system provides the model.
    pub download_size_bytes: Option<u64>,
    /// Interface languages the wizard recommends this model for.
    pub recommended_for: Vec<UiLocale>,
}

impl FlatModelOption {
    pub fn key(&self) -> String {
        serde_json::to_string(&(&self.engine_id, &self.model_id, &self.backend_id))
            .expect("strings serialize as a profile key")
    }

    pub fn selection(&self) -> TranscriptionProfileSelection {
        TranscriptionProfileSelection {
            engine_id: self.engine_id.clone(),
            model_id: self.model_id.clone(),
            backend_id: self.backend_id.clone(),
        }
    }
}

fn backend_available(backend: &TranscriptionRuntimeBackendDescriptor) -> bool {
    backend.available_in_app
}

fn first_available_backend(
    model: &TranscriptionModelDescriptor,
) -> Option<&TranscriptionRuntimeBackendDescriptor> {
    model
        .backends
        .iter()
        .find(|b| backend_available(b))
        .or_else(|| model.backends.first())
}

pub fn model_available(model: &TranscriptionModelDescriptor) -> bool {
    model.available_in_app && model.backends.iter().any(backend_available)
}

fn full_name(
    engine: &TranscriptionEngineDescriptor,
    model: &TranscriptionModelDescriptor,
) -> String {
    format!("{} {}", engine.label, model.label)
}

fn advised_instead(
    engine: &TranscriptionEngineDescriptor,
    model: &TranscriptionModelDescriptor,
) -> Option<String> {
    match &model.lifecycle {
        ModelLifecycle::Current => None,
        ModelLifecycle::Deprecated { advised_model_id } => engine
            .models
            .iter()
            .find(|candidate| candidate.id == *advised_model_id)
            .map(|advised| full_name(engine, advised)),
    }
}

/// Port of `listAvailableModelOptions()`.
pub fn list_available_model_options(catalog: &TranscriptionCatalog) -> Vec<FlatModelOption> {
    let recommended =
        UiLocale::ALL.map(|locale| recommended_transcription_profile(&catalog.engines, locale));
    catalog
        .engines
        .iter()
        .flat_map(|engine| {
            engine
                .models
                .iter()
                .filter(|model| model_available(model))
                .filter_map(|model| {
                    let backend = first_available_backend(model)?;
                    Some(FlatModelOption {
                        engine_id: engine.id.clone(),
                        model_id: model.id.clone(),
                        backend_id: backend.id.clone(),
                        label: if engine.id == souffle_lib::engine::APPLE_SPEECH_ENGINE_ID {
                            "__APPLE_SPEECH_SYSTEM__".into()
                        } else {
                            full_name(engine, model)
                        },
                        advised_instead: advised_instead(engine, model),
                        highlights: model.highlights.clone(),
                        languages: model.supported_languages.clone(),
                        download_size_bytes: model.download_size_bytes,
                        recommended_for: UiLocale::ALL
                            .into_iter()
                            .zip(&recommended)
                            .filter(|(_, profile)| {
                                profile.engine_id == engine.id && profile.model_id == model.id
                            })
                            .map(|(locale, _)| locale)
                            .collect(),
                    })
                })
        })
        .collect()
}

pub fn recommended_index(options: &[FlatModelOption], locale: UiLocale) -> Option<usize> {
    options
        .iter()
        .position(|option| option.recommended_for.contains(&locale))
}

pub fn find_option<'a>(options: &'a [FlatModelOption], key: &str) -> Option<&'a FlatModelOption> {
    options.iter().find(|o| o.key() == key)
}

/// Beyond this many languages the wizard gives their number, not their names.
const MAX_NAMED_LANGUAGES: usize = 3;

/// What the wizard says of the languages of a model in the interface language.
pub fn model_languages(tags: &[String], locale: UiLocale) -> ModelLanguages {
    let understood = tags
        .iter()
        .any(|tag| UiLocale::from_tag(tag) == Some(locale));
    let (summary, names) = if tags.is_empty() {
        (LanguageSummary::Unknown, String::new())
    } else if tags.len() <= MAX_NAMED_LANGUAGES {
        let names: Vec<String> = tags.iter().map(|tag| language_name(tag, locale)).collect();
        (LanguageSummary::Names, names.join(", "))
    } else if understood {
        (
            LanguageSummary::OwnAndTotal,
            language_name(locale.code(), locale),
        )
    } else {
        (LanguageSummary::Total, String::new())
    };
    ModelLanguages {
        summary,
        names: names.into(),
        total: i32::try_from(tags.len()).expect("a language count fits Slint"),
        understood,
    }
}

/// The answers depend on the model and the interface language alone, so both
/// pickers follow a change of either by themselves.
pub fn wire_model_details(window: &MainWindow, options: &[FlatModelOption]) {
    let labels = window.global::<crate::TranscriptionLabels>();
    let languages: HashMap<String, Vec<String>> = options
        .iter()
        .map(|option| (option.key(), option.languages.clone()))
        .collect();
    labels.on_languages_of(move |model, locale| {
        languages
            .get(model.as_str())
            .map(|tags| model_languages(tags, locale.into()))
            .unwrap_or_default()
    });
    let highlights: HashMap<String, (Vec<ModelStrength>, ModelLimit, i32)> = options
        .iter()
        .map(|option| {
            let strengths = option.highlights.strengths.iter().map(|&s| s.into());
            let languages =
                i32::try_from(option.languages.len()).expect("a language count fits Slint");
            let limit = option.highlights.limit.into();
            (option.key(), (strengths.collect(), limit, languages))
        })
        .collect();
    labels.on_highlights_of(move |model| {
        highlights
            .get(model.as_str())
            .map(|(strengths, limit, languages)| ModelHighlights {
                strengths: slint::VecModel::from_slice(strengths),
                limit: *limit,
                languages: *languages,
            })
            .unwrap_or_default()
    });
    let advised: HashMap<String, String> = options
        .iter()
        .filter_map(|option| Some((option.key(), option.advised_instead.clone()?)))
        .collect();
    labels.on_advised_instead_of(move |model| {
        advised
            .get(model.as_str())
            .map(Into::into)
            .unwrap_or_default()
    });
    let recommended: HashMap<String, Vec<UiLocale>> = options
        .iter()
        .map(|option| (option.key(), option.recommended_for.clone()))
        .collect();
    labels.on_recommended_index(move |models, locale| {
        models
            .iter()
            .position(|model| {
                recommended
                    .get(model.as_str())
                    .is_some_and(|locales| locales.contains(&locale.into()))
            })
            .map_or(-1, |index| {
                i32::try_from(index).expect("a model index fits Slint")
            })
    });
    // Decimal megabytes, the unit of every download size in the app.
    let megabytes: HashMap<String, f32> = options
        .iter()
        .filter_map(|option| {
            let bytes = option.download_size_bytes?;
            Some((option.key(), (bytes as f64 / 1_000_000.) as f32))
        })
        .collect();
    labels.on_download_megabytes_of(move |model| {
        megabytes.get(model.as_str()).copied().unwrap_or_default()
    });
}

/// Whether Continue starts by downloading the model. Without a clear answer
/// the wizard announces no download.
pub fn needs_download(phase: Option<TranscriptionRuntimePhase>) -> bool {
    match phase {
        Some(TranscriptionRuntimePhase::DownloadRequired) => true,
        Some(
            TranscriptionRuntimePhase::Downloading
            | TranscriptionRuntimePhase::LoadRequired
            | TranscriptionRuntimePhase::Loading
            | TranscriptionRuntimePhase::Ready
            | TranscriptionRuntimePhase::Unloading
            | TranscriptionRuntimePhase::Failed
            | TranscriptionRuntimePhase::AudioFailed,
        )
        | None => false,
    }
}

/// Port of `findTranscriptionModel(...)?.label` - the bare model label
/// ("STT 1B FR/EN"), not `list_available_model_options`'s "Engine Model"
/// (that combined form is for the settings picker, which needs to
/// disambiguate engines; `App.svelte`'s `StatusChip` reads this instead).
pub fn model_short_label(
    catalog: &TranscriptionCatalog,
    engine_id: &str,
    model_id: &str,
) -> String {
    catalog
        .engines
        .iter()
        .find(|engine| engine.id == engine_id)
        .and_then(|engine| engine.models.iter().find(|m| m.id == model_id))
        .map(|m| {
            if engine_id == souffle_lib::engine::APPLE_SPEECH_ENGINE_ID {
                "__APPLE_SPEECH_SYSTEM__".into()
            } else {
                m.label.clone()
            }
        })
        .unwrap_or_default()
}

pub fn selected_model_short_label(catalog: &TranscriptionCatalog) -> String {
    model_short_label(
        catalog,
        &catalog.selected_engine_id,
        &catalog.selected_model_id,
    )
}

/// The catalogue is the source of truth for the active open-set identifiers.
/// Recording startup must use this selection rather than the library default:
/// users can legitimately select a different downloaded model in Settings.
pub fn selected_profile(catalog: &TranscriptionCatalog) -> TranscriptionProfileSelection {
    TranscriptionProfileSelection {
        engine_id: catalog.selected_engine_id.clone(),
        model_id: catalog.selected_model_id.clone(),
        backend_id: catalog.selected_backend_id.clone(),
    }
}

pub fn download_is_globally_complete(progress: &DownloadProgress) -> bool {
    progress.is_globally_complete()
}

pub fn populate_runtime(window: &MainWindow, phase: TranscriptionRuntimePhase) {
    window.set_model_runtime_phase(phase.into());
}

/// The FSM already arbitrates StartLoad atomically. A losing concurrent caller
/// ignores its error only when this snapshot proves Loading/Ready; subsequent
/// transition notifications refresh the UI without a second lock or busy state.
pub fn load_is_already_in_progress_or_ready(phase: TranscriptionRuntimePhase) -> bool {
    match phase {
        TranscriptionRuntimePhase::Loading | TranscriptionRuntimePhase::Ready => true,
        TranscriptionRuntimePhase::DownloadRequired
        | TranscriptionRuntimePhase::Downloading
        | TranscriptionRuntimePhase::LoadRequired
        | TranscriptionRuntimePhase::Unloading
        | TranscriptionRuntimePhase::Failed
        | TranscriptionRuntimePhase::AudioFailed => false,
    }
}

/// `0` is "never unload" - a distinct wording, not `crate::audio_ui::
/// minute_label(0)`'s "0 min".
pub fn unload_timeout_label(value: u32) -> String {
    if value == 0 {
        "__NEVER__".to_string()
    } else {
        crate::audio_ui::minute_label(value)
    }
}

pub fn parse_unload_timeout_label(label: &str) -> Option<u32> {
    if label == "__NEVER__" {
        Some(0)
    } else {
        crate::audio_ui::parse_minute_label(label)
    }
}

/// Pushes the picker's option list + current selection, and the unload-
/// timeout picker. Status text/busy/download state are pushed separately
/// by whatever triggers a transition (settings-open, or a model switch),
/// since they depend on a live `get_model_status` call the caller already
/// made.
pub fn populate_options(
    window: &MainWindow,
    catalog: &TranscriptionCatalog,
    model_unload_timeout_minutes: u32,
    unload_timeout_options: &[u32],
) {
    let speech_model = catalog
        .engines
        .iter()
        .find(|engine| engine.id == souffle_lib::engine::APPLE_SPEECH_ENGINE_ID)
        .and_then(|engine| engine.models.first());
    let unavailable_reason = speech_model.and_then(|model| model.unavailable_reason);
    let labels = window.global::<crate::TranscriptionLabels>();
    if let Some(model) = speech_model {
        let code = model
            .supported_languages
            .first()
            .map(|s| s.replace('_', "-"))
            .unwrap_or_default();
        labels.set_speech_locale_code(code.as_str().into());
        let names = crate::AppLocale::VARIANTS
            .iter()
            .map(|&locale| crate::SpeechName {
                locale,
                name: model
                    .localized_labels
                    .get(UiLocale::from(locale).code())
                    .unwrap_or(&code)
                    .into(),
            })
            .collect::<Vec<_>>();
        labels.on_name_in(|names, locale| {
            names
                .iter()
                .find(|entry| entry.locale == locale)
                .map(|entry| entry.name)
                .unwrap_or_default()
        });
        labels.set_speech_names(slint::VecModel::from_slice(&names));
    }
    window.set_settings_apple_speech_unavailable(unavailable_reason.is_some());
    if let Some(reason) = unavailable_reason {
        window.set_settings_apple_speech_unavailable_reason(reason.into());
    }
    window.set_settings_apple_speech_selected(
        catalog.selected_engine_id == souffle_lib::engine::APPLE_SPEECH_ENGINE_ID,
    );
    let files_deletable = catalog
        .engines
        .iter()
        .find(|e| e.id == catalog.selected_engine_id)
        .and_then(|e| e.models.iter().find(|m| m.id == catalog.selected_model_id))
        .and_then(|m| {
            m.backends
                .iter()
                .find(|b| b.id == catalog.selected_backend_id)
        })
        .is_some_and(|backend| match &backend.assets {
            souffle_lib::engine::ModelAssetSource::Files { .. } => true,
            souffle_lib::engine::ModelAssetSource::SystemSpeech { .. } => false,
        });
    window.set_settings_model_files_deletable(files_deletable);
    let options = list_available_model_options(catalog);
    wire_model_details(window, &options);
    let labels: Vec<slint::SharedString> =
        options.iter().map(|o| o.label.as_str().into()).collect();
    window.set_settings_model_labels(std::rc::Rc::new(slint::VecModel::from(labels)).into());

    window.set_settings_model_ids(slint::VecModel::from_slice(
        &options.iter().map(|o| o.key().into()).collect::<Vec<_>>(),
    ));
    let selected = options.iter().find(|o| {
        o.engine_id == catalog.selected_engine_id && o.model_id == catalog.selected_model_id
    });
    window.set_settings_selected_model_id(selected.map(|o| o.key()).unwrap_or_default().into());
    window.set_settings_selected_model_label(
        selected
            .map(|o| o.label.as_str())
            .unwrap_or_default()
            .into(),
    );

    let timeout_labels: Vec<slint::SharedString> = unload_timeout_options
        .iter()
        .map(|v| unload_timeout_label(*v).into())
        .collect();
    window.set_settings_unload_timeout_labels(
        std::rc::Rc::new(slint::VecModel::from(timeout_labels)).into(),
    );
    window.set_settings_unload_timeout_label(
        unload_timeout_label(model_unload_timeout_minutes).into(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use souffle_lib::models::DownloadStatus;

    #[test]
    fn speech_settings_project_locale_in_both_languages_and_preserve_timeout() {
        struct Platform;
        impl slint::platform::Platform for Platform {
            fn create_window_adapter(
                &self,
            ) -> Result<std::rc::Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError>
            {
                Ok(
                    slint::platform::software_renderer::MinimalSoftwareWindow::new(
                        Default::default(),
                    ),
                )
            }
        }
        let _ = slint::platform::set_platform(Box::new(Platform));
        let window = MainWindow::new().unwrap();
        let mut catalog = souffle_lib::commands::transcription_catalog_from_settings(
            &souffle_lib::settings::AppSettings::default(),
        )
        .unwrap();
        let engine = catalog
            .engines
            .iter_mut()
            .find(|e| e.id == souffle_lib::engine::APPLE_SPEECH_ENGINE_ID)
            .unwrap();
        let model = &mut engine.models[0];
        // A deterministic supported fixture, independent of this test machine.
        model.available_in_app = true;
        model.unavailable_reason = None;
        model.supported_languages = vec!["en_US".into()];
        model.localized_labels = [
            ("en".into(), "English (United States)".into()),
            ("fr".into(), "anglais (États-Unis)".into()),
            ("pt-BR".into(), "inglês (Estados Unidos)".into()),
        ]
        .into();
        model.backends = vec![TranscriptionRuntimeBackendDescriptor {
            id: souffle_lib::engine::APPLE_SPEECH_BACKEND_ID.into(),
            label: "SpeechAnalyzer".into(),
            description: String::new(),
            recommended: true,
            available_in_app: true,
            availability_note: None,
            assets: souffle_lib::engine::ModelAssetSource::SystemSpeech {
                locale: "en_US".into(),
            },
        }];
        catalog.selected_engine_id = engine.id.clone();
        catalog.selected_model_id = model.id.clone();
        catalog.selected_backend_id = model.backends[0].id.clone();
        populate_options(&window, &catalog, 15, &[0, 5, 15, 60]);
        assert!(window.get_settings_apple_speech_selected());
        assert!(!window.get_settings_model_files_deletable());
        assert_eq!(window.get_settings_unload_timeout_label(), "15 min");
        assert_eq!(
            window.get_settings_selected_model_label(),
            "__APPLE_SPEECH_SYSTEM__"
        );
        let labels = window.global::<crate::TranscriptionLabels>();
        for (locale, expected) in [
            (crate::AppLocale::En, "English (United States)"),
            (crate::AppLocale::Fr, "anglais (États-Unis)"),
            (crate::AppLocale::PtBr, "inglês (Estados Unidos)"),
        ] {
            window.set_settings_locale(locale);
            slint::platform::update_timers_and_animations();
            assert!(labels.invoke_speech_label().contains(expected));
            assert!(labels.invoke_speech_label().contains("en-US"));
        }
        let model = &mut catalog
            .engines
            .iter_mut()
            .find(|e| e.id == catalog.selected_engine_id)
            .unwrap()
            .models[0];
        model.available_in_app = false;
        model.backends.clear();
        model.unavailable_reason =
            Some(souffle_lib::engine::TranscriptionUnavailableReason::LocaleUnsupported);
        populate_options(&window, &catalog, 15, &[0, 5, 15, 60]);
        assert!(window.get_settings_apple_speech_unavailable());
        assert_eq!(
            window.get_settings_apple_speech_unavailable_reason(),
            crate::TranscriptionUnavailableReason::LocaleUnsupported
        );
        assert!(
            !list_available_model_options(&catalog)
                .iter()
                .any(|o| o.engine_id == catalog.selected_engine_id)
        );
        assert_eq!(window.get_settings_unload_timeout_label(), "15 min");
    }

    fn tags(tags: &[&str]) -> Vec<String> {
        tags.iter().map(|tag| tag.to_string()).collect()
    }

    // SOU-360 AC3, AC6
    #[test]
    fn each_model_understands_exactly_its_interface_languages() {
        use souffle_lib::engine::{
            COHERE_MODEL_TRANSCRIBE_2_NANO_ID, GIGAAM_MODEL_V4_E2E_RNNT_ID, KYUTAI_MODEL_2_6B_ID,
            KYUTAI_MODEL_ID, PARAKEET_MODEL_TDT_06B_V3_ID, PARAKEET_MODEL_ULTRA_ID,
            WHISPER_MODEL_TURBO_ID, WHISPER_MODEL_TURBO_Q5_ID,
        };
        let catalog = souffle_lib::commands::transcription_catalog_from_settings(
            &souffle_lib::settings::AppSettings::default(),
        )
        .unwrap();
        let options = list_available_model_options(&catalog);
        let without_russian = UiLocale::ALL
            .into_iter()
            .filter(|locale| !matches!(locale, UiLocale::Ru | UiLocale::Uk))
            .collect::<Vec<_>>();
        for (model, understood) in [
            (KYUTAI_MODEL_ID, &[UiLocale::En, UiLocale::Fr][..]),
            (KYUTAI_MODEL_2_6B_ID, &[UiLocale::En]),
            (WHISPER_MODEL_TURBO_ID, &UiLocale::ALL),
            (WHISPER_MODEL_TURBO_Q5_ID, &UiLocale::ALL),
            (PARAKEET_MODEL_ULTRA_ID, &UiLocale::ALL),
            (PARAKEET_MODEL_TDT_06B_V3_ID, &UiLocale::ALL),
            (COHERE_MODEL_TRANSCRIBE_2_NANO_ID, &without_russian),
            (GIGAAM_MODEL_V4_E2E_RNNT_ID, &[UiLocale::En, UiLocale::Ru]),
        ] {
            let option = options.iter().find(|o| o.model_id == model).unwrap();
            for locale in UiLocale::ALL {
                assert_eq!(
                    model_languages(&option.languages, locale).understood,
                    understood.contains(&locale),
                    "{model} {locale:?}"
                );
            }
        }
    }

    // SOU-427 AC1, AC7, AC8: what the wizard recommends, with its own size and
    // languages.
    #[test]
    fn one_model_is_recommended_per_language_with_its_size_and_languages() {
        let catalog = souffle_lib::commands::transcription_catalog_from_settings(
            &souffle_lib::settings::AppSettings::default(),
        )
        .unwrap();
        let options = list_available_model_options(&catalog);
        for locale in UiLocale::ALL {
            let recommended: Vec<_> = options
                .iter()
                .filter(|option| option.recommended_for.contains(&locale))
                .collect();
            let [option] = recommended[..] else {
                panic!("{locale:?}: {} models", recommended.len());
            };
            let profile = recommended_transcription_profile(&catalog.engines, locale);
            assert_eq!(option.selection(), profile.selection(), "{locale:?}");
            assert!(
                model_languages(&option.languages, locale).understood,
                "{locale:?}"
            );
            let model = catalog
                .engines
                .iter()
                .flat_map(|engine| &engine.models)
                .find(|model| model.id == profile.model_id)
                .unwrap();
            assert!(model.download_size_bytes.is_some(), "{locale:?}");
            assert_eq!(option.download_size_bytes, model.download_size_bytes);
        }
    }

    // SOU-384 AC4: a model already on disk is only loaded.
    #[test]
    fn only_a_model_missing_from_the_disk_needs_a_download() {
        use TranscriptionRuntimePhase as Phase;
        assert!(needs_download(Some(Phase::DownloadRequired)));
        for phase in [
            Phase::Downloading,
            Phase::LoadRequired,
            Phase::Loading,
            Phase::Ready,
            Phase::Unloading,
            Phase::Failed,
            Phase::AudioFailed,
        ] {
            assert!(!needs_download(Some(phase)), "{phase:?}");
        }
        assert!(!needs_download(None));
    }

    #[test]
    fn a_regional_variant_counts_as_its_language() {
        for tag in ["en_US", "en-US", "en"] {
            let languages = model_languages(&tags(&[tag]), UiLocale::En);
            assert!(languages.understood, "{tag}");
            assert_eq!(languages.names, "English", "{tag}");
            assert!(!model_languages(&tags(&[tag]), UiLocale::Fr).understood);
        }
        assert!(model_languages(&tags(&["pt_PT"]), UiLocale::PtBr).understood);
        assert!(!model_languages(&tags(&["et"]), UiLocale::Es).understood);
    }

    #[test]
    fn a_long_list_is_cut_to_the_interface_language_and_the_total() {
        let few = model_languages(&tags(&["fr", "en"]), UiLocale::De);
        assert_eq!(few.summary, LanguageSummary::Names);
        assert_eq!(few.names, "Französisch, Englisch");

        let many = tags(&["bg", "de", "fr", "it"]);
        let own = model_languages(&many, UiLocale::Fr);
        assert_eq!(own.summary, LanguageSummary::OwnAndTotal);
        assert_eq!((own.names.as_str(), own.total), ("français", 4));

        let without = model_languages(&many, UiLocale::Pl);
        assert_eq!(without.summary, LanguageSummary::Total);
        assert_eq!((without.names.as_str(), without.total), ("", 4));
        assert!(!without.understood);
    }

    #[test]
    fn an_unknown_language_list_says_nothing() {
        let languages = model_languages(&[], UiLocale::Fr);
        assert_eq!(languages.summary, LanguageSummary::Unknown);
    }

    #[test]
    fn unload_timeout_label_round_trips() {
        for value in [0, 5, 15, 60] {
            let label = unload_timeout_label(value);
            assert_eq!(
                parse_unload_timeout_label(&label),
                Some(value),
                "label={label}"
            );
        }
    }

    #[test]
    fn unload_timeout_zero_is_never_not_zero_minutes() {
        assert_eq!(unload_timeout_label(0), "__NEVER__");
    }

    #[test]
    fn runtime_phase_round_trips_without_losing_in_flight_states() {
        for phase in [
            TranscriptionRuntimePhase::DownloadRequired,
            TranscriptionRuntimePhase::Downloading,
            TranscriptionRuntimePhase::LoadRequired,
            TranscriptionRuntimePhase::Loading,
            TranscriptionRuntimePhase::Ready,
            TranscriptionRuntimePhase::Unloading,
            TranscriptionRuntimePhase::Failed,
            TranscriptionRuntimePhase::AudioFailed,
        ] {
            assert_eq!(
                TranscriptionRuntimePhase::from(crate::TranscriptionPhase::from(phase)),
                phase
            );
        }
    }

    #[test]
    fn startup_selection_uses_persisted_catalog_ids_not_defaults() {
        let catalog = TranscriptionCatalog {
            engines: Vec::new(),
            selected_engine_id: "configured-engine".into(),
            selected_model_id: "configured-model".into(),
            selected_backend_id: "configured-backend".into(),
        };
        let selected = selected_profile(&catalog);
        assert_eq!(selected.engine_id, catalog.selected_engine_id);
        assert_eq!(selected.model_id, catalog.selected_model_id);
        assert_eq!(selected.backend_id, catalog.selected_backend_id);
    }

    #[test]
    fn concurrent_load_only_accepts_a_loading_or_ready_fsm() {
        assert!(load_is_already_in_progress_or_ready(
            TranscriptionRuntimePhase::Loading
        ));
        assert!(load_is_already_in_progress_or_ready(
            TranscriptionRuntimePhase::Ready
        ));
        for phase in [
            TranscriptionRuntimePhase::DownloadRequired,
            TranscriptionRuntimePhase::Downloading,
            TranscriptionRuntimePhase::LoadRequired,
            TranscriptionRuntimePhase::Unloading,
            TranscriptionRuntimePhase::Failed,
            TranscriptionRuntimePhase::AudioFailed,
        ] {
            assert!(!load_is_already_in_progress_or_ready(phase));
        }
    }

    #[test]
    fn download_only_completes_after_every_artifact() {
        let progress = |completed_files, total_files| DownloadProgress {
            file: "artifact".into(),
            downloaded_bytes: 0,
            total_bytes: None,
            completed_files,
            total_files,
            status: DownloadStatus::Complete,
        };

        assert!(!download_is_globally_complete(&progress(1, 0)));
        assert!(!download_is_globally_complete(&progress(1, 2)));
        assert!(download_is_globally_complete(&progress(2, 2)));
    }
}
