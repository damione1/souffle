use std::sync::Arc;

use crate::db::Database;
use crate::db::dictionary::{DictionaryCorrectionSource, DictionarySuggestion, LearnedAlias};
use crate::filter::DictionaryEntry;
use crate::filter::session_terms::{
    SessionCorrection, cap_learned_pairs, derive_corrections_from_edit,
};
use crate::native::bridge::{self, NativeAction};
use crate::settings::{AppSettings, DictionaryLearningMode};
use crate::state::AppState;

/// Lists all current user dictionary entries from the database.
pub fn list_dictionary(state: Arc<AppState>) -> Result<Vec<DictionaryEntry>, String> {
    state.db.list_dictionary_entries()
}

/// Adds a new dictionary entry for text replacement.
pub fn add_dictionary_entry(
    state: Arc<AppState>,
    term: String,
    pronunciation: Option<String>,
    category: Option<String>,
) -> Result<DictionaryEntry, String> {
    let term = term.trim();
    if term.is_empty() {
        return Err("Term cannot be empty".into());
    }
    state
        .db
        .add_dictionary_entry(term, pronunciation.as_deref(), category.as_deref())
}

/// Updates an existing dictionary entry, including its term, pronunciation, and category.
pub fn update_dictionary_entry(
    state: Arc<AppState>,
    id: i64,
    term: String,
    pronunciation: Option<String>,
    category: Option<String>,
) -> Result<(), String> {
    let term = term.trim();
    if term.is_empty() {
        return Err("Term cannot be empty".into());
    }
    state
        .db
        .update_dictionary_entry(id, term, pronunciation.as_deref(), category.as_deref())
}

/// Saves the term and the alias typed in a transcript word's popover. The
/// alias joins the ones an existing term already has. The home reminder counts
/// one word less when this answered the last alias to review of a word.
pub fn save_dictionary_alias(
    state: Arc<AppState>,
    term: String,
    alias: Option<String>,
) -> Result<(), String> {
    let term = term.trim();
    if term.is_empty() {
        return Err("Term cannot be empty".into());
    }
    state.db.save_dictionary_alias(term, alias.as_deref())?;
    bridge::dispatch(NativeAction::DictionaryChanged);
    Ok(())
}

/// Runs the dictionary over a finished dictation, where a term or an alias
/// of several words is whole even when the engine emitted one word at a
/// time. A dictionary that cannot be read leaves the text as dictated.
pub fn correct_dictation_text(state: Arc<AppState>, text: String) -> String {
    let dictionary = AppSettings::load_read_only(&state.db).and_then(|settings| {
        if settings.dictionary_correction {
            state.db.list_dictionary_entries()
        } else {
            Ok(Vec::new())
        }
    });
    match dictionary {
        Ok(dictionary) => crate::filter::correct_dictation(dictionary, &text),
        Err(error) => {
            tracing::warn!("Dictionary pass skipped: {error}");
            text
        }
    }
}

/// Deletes a specific dictionary entry by ID.
pub fn delete_dictionary_entry(state: Arc<AppState>, id: i64) -> Result<(), String> {
    state.db.delete_dictionary_entry(id)
}

/// Clears all entries in the user dictionary.
pub fn clear_dictionary(state: Arc<AppState>) -> Result<(), String> {
    state.db.clear_dictionary()
}

/// Applies the learning mode to the corrections made where a dictation was
/// pasted, and returns what this added to the dictionary, to be announced.
pub fn learn_from_edit(
    state: Arc<AppState>,
    dictation_id: String,
    corrections: Vec<SessionCorrection>,
) -> Result<Vec<LearnedAlias>, String> {
    collect_corrections(
        &state.db,
        corrections,
        DictionaryCorrectionSource::PostPaste {
            dictation_id: &dictation_id,
        },
    )
}

/// Takes back what automatic learning added, from the pill that announced it.
pub fn undo_learned_alias(state: Arc<AppState>, learned: &LearnedAlias) -> Result<(), String> {
    state.db.undo_learned_alias(learned)?;
    bridge::dispatch(NativeAction::DictionaryChanged);
    Ok(())
}

/// The user has checked what automatic learning added to an entry.
pub fn validate_dictionary_entry(state: Arc<AppState>, id: i64) -> Result<(), String> {
    state.db.validate_dictionary_entry(id)
}

/// Closes the home reminder until something new is learned.
pub fn dismiss_dictionary_reminder(state: Arc<AppState>) -> Result<(), String> {
    state.db.dismiss_dictionary_reminder()
}

pub fn list_dictionary_suggestions(
    state: Arc<AppState>,
) -> Result<Vec<DictionarySuggestion>, String> {
    state.db.list_dictionary_suggestions()
}

pub fn accept_dictionary_suggestion(state: Arc<AppState>, id: i64) -> Result<bool, String> {
    state.db.accept_dictionary_suggestion(id)
}

pub fn dismiss_dictionary_suggestion(state: Arc<AppState>, id: i64) -> Result<(), String> {
    state.db.dismiss_dictionary_suggestion(id)
}

pub(crate) fn collect_edit_corrections(
    db: &Database,
    original: &str,
    corrected: &str,
    source: DictionaryCorrectionSource<'_>,
) -> Result<Vec<LearnedAlias>, String> {
    let corrections = cap_learned_pairs(derive_corrections_from_edit(original, corrected));
    collect_corrections(db, corrections, source)
}

fn collect_corrections(
    db: &Database,
    corrections: Vec<SessionCorrection>,
    source: DictionaryCorrectionSource<'_>,
) -> Result<Vec<LearnedAlias>, String> {
    let mut learned = Vec::new();
    let mut suggested = false;
    let result = apply_corrections(db, corrections, source, &mut learned, &mut suggested);
    // Also after a failure: the corrections before it are stored.
    if suggested || !learned.is_empty() {
        bridge::dispatch(NativeAction::DictionaryChanged);
    }
    result.map(|()| learned)
}

fn apply_corrections(
    db: &Database,
    corrections: Vec<SessionCorrection>,
    source: DictionaryCorrectionSource<'_>,
    learned: &mut Vec<LearnedAlias>,
    suggested: &mut bool,
) -> Result<(), String> {
    let mode = AppSettings::load_read_only(db)?.dictionary_learning_mode;
    for SessionCorrection { misspelling, term } in corrections {
        match (mode, source) {
            (DictionaryLearningMode::Suggestions, _) => {
                *suggested |= db.suggest_dictionary_alias(&misspelling, &term, source)?;
            }
            (
                DictionaryLearningMode::Automatic,
                DictionaryCorrectionSource::PostPaste { dictation_id },
            ) => learned.extend(db.observe_correction(&misspelling, &term, dictation_id)?),
            (DictionaryLearningMode::Disabled, _)
            | (DictionaryLearningMode::Automatic, DictionaryCorrectionSource::LiveMeeting) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod learn_from_edit {
    use crate::db::Database;
    use crate::db::dictionary::DictionaryCorrectionSource::{self, LiveMeeting, PostPaste};
    use crate::settings::{AppSettings, DictionaryLearningMode};
    use crate::test_helpers::fixtures::test_db;

    const FIRST: DictionaryCorrectionSource<'static> = PostPaste {
        dictation_id: "first",
    };
    const SECOND: DictionaryCorrectionSource<'static> = PostPaste {
        dictation_id: "second",
    };

    /// How many suggestions and rules the edit added.
    fn collect(
        db: &Database,
        original: &str,
        corrected: &str,
        source: DictionaryCorrectionSource<'_>,
    ) -> usize {
        let suggestions = || db.list_dictionary_suggestions().unwrap().len();
        let before = suggestions();
        let learned = super::collect_edit_corrections(db, original, corrected, source).unwrap();
        suggestions() - before + learned.len()
    }

    /// The same edit after two dictations; the first one adds nothing.
    fn learn_from_two_dictations(db: &Database, original: &str, corrected: &str) -> usize {
        assert_eq!(collect(db, original, corrected, FIRST), 0);
        collect(db, original, corrected, SECOND)
    }

    #[test]
    fn over_limit_edits_never_persist_a_partial_rewrite() {
        let original = (0..9)
            .map(|i| format!("Kubernetis{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let corrected = (0..9)
            .map(|i| format!("Kubernetes{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        for mode in DictionaryLearningMode::ALL {
            let (db, _dir) = test_db();
            AppSettings {
                dictionary_learning_mode: mode,
                ..AppSettings::default()
            }
            .save(&db)
            .unwrap();
            for source in [FIRST, SECOND, LiveMeeting] {
                assert_eq!(collect(&db, &original, &corrected, source), 0);
            }
            assert!(db.list_dictionary_entries().unwrap().is_empty());
            assert!(db.list_dictionary_suggestions().unwrap().is_empty());
        }
    }

    #[test]
    fn suggestions_deduplicate_both_sources_without_learning_and_survive_restart() {
        let (db, dir) = test_db();
        AppSettings {
            dictionary_learning_mode: DictionaryLearningMode::Suggestions,
            ..AppSettings::default()
        }
        .save(&db)
        .unwrap();
        assert_eq!(collect(&db, "use Kubernetis", "use Kubernetes", FIRST), 1);
        assert_eq!(
            collect(&db, "use KUBERNETIS", "use KUBERNETES", LiveMeeting),
            0
        );
        assert!(db.list_dictionary_entries().unwrap().is_empty());
        let pending = db.list_dictionary_suggestions().unwrap();
        assert_eq!(pending.len(), 1);
        drop(db);
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        assert_eq!(
            AppSettings::load(&db).unwrap().dictionary_learning_mode,
            DictionaryLearningMode::Suggestions
        );
        assert_eq!(db.list_dictionary_suggestions().unwrap(), pending);
        db.dismiss_dictionary_suggestion(pending[0].id).unwrap();
        drop(db);
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        assert_eq!(collect(&db, "use Kubernetis", "use Kubernetes", FIRST), 0);
        assert_eq!(
            collect(&db, "use KUBERNETIS", "use KUBERNETES", LiveMeeting),
            0
        );
        assert!(!db.accept_dictionary_suggestion(pending[0].id).unwrap());
        assert!(db.list_dictionary_suggestions().unwrap().is_empty());
        assert!(db.list_dictionary_entries().unwrap().is_empty());
    }

    #[test]
    fn exclusive_modes_learn_from_two_dictations_and_never_automate_meeting_edits() {
        for mode in DictionaryLearningMode::ALL {
            for sources in [[FIRST, SECOND], [LiveMeeting; 2]] {
                let (db, _dir) = test_db();
                AppSettings {
                    dictionary_learning_mode: mode,
                    ..AppSettings::default()
                }
                .save(&db)
                .unwrap();
                for source in sources {
                    collect(&db, "use Kubernetis", "use Kubernetes", source);
                }
                let (dictionary_count, suggestion_count) = match mode {
                    DictionaryLearningMode::Disabled => (0, 0),
                    DictionaryLearningMode::Suggestions => (0, 1),
                    DictionaryLearningMode::Automatic => match sources[1] {
                        PostPaste { .. } => (1, 0),
                        LiveMeeting => (0, 0),
                    },
                };
                assert_eq!(
                    db.list_dictionary_entries().unwrap().len(),
                    dictionary_count
                );
                assert_eq!(
                    db.list_dictionary_suggestions().unwrap().len(),
                    suggestion_count
                );
                // Manual dictionary writes never consult the learning policy.
                db.add_dictionary_entry("Manual", Some("manuel"), None)
                    .unwrap();
                assert!(
                    db.list_dictionary_entries()
                        .unwrap()
                        .iter()
                        .any(|entry| entry.term == "Manual")
                );
            }
        }
    }

    #[test]
    fn one_correction_in_automatic_teaches_nothing() {
        let (db, _dir) = test_db();
        for _ in 0..3 {
            assert_eq!(collect(&db, "use Kubernetis", "use Kubernetes", FIRST), 0);
        }
        assert!(db.list_dictionary_entries().unwrap().is_empty());
        assert!(db.list_dictionary_suggestions().unwrap().is_empty());
    }

    #[test]
    fn suggestions_and_automatic_share_stopword_rewrite_and_short_pair_guardrails() {
        for mode in DictionaryLearningMode::ALL {
            let (db, _dir) = test_db();
            AppSettings {
                dictionary_learning_mode: mode,
                ..AppSettings::default()
            }
            .save(&db)
            .unwrap();
            for source in [FIRST, SECOND, LiveMeeting] {
                for (original, corrected) in [
                    ("on passe par Pierre", "on passe pour Pierre"),
                    ("je pense que oui", "je crois que oui"),
                    ("ok fine", "ok ok"),
                    ("same words", "same words"),
                ] {
                    assert_eq!(collect(&db, original, corrected, source), 0);
                }
            }
            assert!(db.list_dictionary_entries().unwrap().is_empty());
            assert!(db.list_dictionary_suggestions().unwrap().is_empty());
        }
    }

    #[test]
    fn persist_learned_corrections_inserts_new_term() {
        let (db, _dir) = test_db();
        let count = learn_from_two_dictations(
            &db,
            "We use Kubernetis for deploys",
            "We use Kubernetes for deploys",
        );
        assert_eq!(count, 1);

        let entries = db.list_dictionary_entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].term, "Kubernetes");
        assert_eq!(entries[0].pronunciation.as_deref(), Some("Kubernetis"));
    }

    #[test]
    fn persist_learned_corrections_appends_alias_to_existing_term() {
        let (db, _dir) = test_db();
        db.add_dictionary_entry("Kubernetes", Some("kubes"), Some("tech"))
            .unwrap();

        let count = learn_from_two_dictations(
            &db,
            "We use Kubernetis for deploys",
            "We use Kubernetes for deploys",
        );
        assert_eq!(count, 1);

        let entries = db.list_dictionary_entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].term, "Kubernetes");
        assert_eq!(
            entries[0].pronunciation.as_deref(),
            Some("kubes, Kubernetis")
        );
        assert_eq!(entries[0].category.as_deref(), Some("tech"));
    }

    #[test]
    fn persist_learned_corrections_skips_duplicate_alias() {
        let (db, _dir) = test_db();
        db.add_dictionary_entry("Kubernetes", Some("Kubernetis"), None)
            .unwrap();

        let count = learn_from_two_dictations(
            &db,
            "We use Kubernetis for deploys",
            "We use Kubernetes for deploys",
        );
        assert_eq!(count, 0);
        assert_eq!(
            db.list_dictionary_entries().unwrap()[0]
                .pronunciation
                .as_deref(),
            Some("Kubernetis")
        );
    }

    #[test]
    fn persist_learned_corrections_unique_race_falls_back_to_update() {
        let (db, _dir) = test_db();
        db.add_dictionary_entry("Kubernetes", None, None).unwrap();

        let count = learn_from_two_dictations(
            &db,
            "We use Kubernetis for deploys",
            "We use Kubernetes for deploys",
        );
        assert_eq!(count, 1);
        assert_eq!(
            db.list_dictionary_entries().unwrap()[0]
                .pronunciation
                .as_deref(),
            Some("Kubernetis")
        );
    }

    #[test]
    fn persist_learned_corrections_accepts_exactly_eight_pairs() {
        let (db, _dir) = test_db();
        let original = (0..8)
            .map(|i| format!("Kubernetis{i:02}"))
            .collect::<Vec<_>>()
            .join(" ");
        let corrected = (0..8)
            .map(|i| format!("Kubernetes{i:02}"))
            .collect::<Vec<_>>()
            .join(" ");

        let count = learn_from_two_dictations(&db, &original, &corrected);
        assert_eq!(count, 8);
        assert_eq!(db.list_dictionary_entries().unwrap().len(), 8);
    }

    #[test]
    fn learn_from_edit_skips_identical_and_short_tokens() {
        let (db, _dir) = test_db();
        assert_eq!(
            learn_from_two_dictations(&db, "hello world", "hello world"),
            0
        );
        assert_eq!(learn_from_two_dictations(&db, "ok fine", "ok ok"), 0);
        assert!(db.list_dictionary_entries().unwrap().is_empty());
    }

    #[test]
    fn persist_learned_corrections_appends_second_misspelling_in_batch() {
        let (db, _dir) = test_db();
        let count = learn_from_two_dictations(
            &db,
            "Kubernetis and Kubernates today",
            "Kubernetes and Kubernetes today",
        );
        assert_eq!(count, 2);

        let entries = db.list_dictionary_entries().unwrap();
        assert_eq!(entries.len(), 1);
        let pronunciation = entries[0].pronunciation.as_deref().unwrap();
        assert!(pronunciation.contains("Kubernetis"));
        assert!(pronunciation.contains("Kubernates"));
    }

    #[test]
    fn persist_learned_corrections_rejects_stopword_and_unrelated_pairs() {
        let (db, _dir) = test_db();
        assert_eq!(
            learn_from_two_dictations(&db, "on passe par Pierre", "on passe pour Pierre"),
            0
        );
        assert_eq!(
            learn_from_two_dictations(&db, "je pense que oui", "je crois que oui"),
            0
        );
        assert!(db.list_dictionary_entries().unwrap().is_empty());
    }

    #[test]
    fn persist_learned_corrections_does_not_rewrite_function_words() {
        use crate::filter::{PipelineConfig, build_text_filters};

        let (db, _dir) = test_db();
        learn_from_two_dictations(&db, "on passe par Pierre", "on passe pour Pierre");
        let chain = build_text_filters(
            &PipelineConfig {
                vad_model_path: None,
                filler_removal_enabled: false,
                dictionary_correction_enabled: true,
                ui_locale: crate::i18n::UiLocale::En,
            },
            db.list_dictionary_entries().unwrap(),
            &[],
            &[],
        );
        assert_eq!(chain.apply("par ici"), "par ici");
        assert_eq!(chain.apply("pour la revue"), "pour la revue");
    }
}
