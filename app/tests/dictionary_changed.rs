//! SOU-361: learning happens behind the window, so each write announces itself
//! and an open dictionary list can show it. The action sink is process-wide,
//! hence a test binary of its own.

use std::sync::atomic::{AtomicU32, AtomicU64};
use std::sync::{Arc, Mutex};

use souffle_lib::commands;
use souffle_lib::db::Database;
use souffle_lib::filter::session_terms::SessionCorrection;
use souffle_lib::native::bridge::{NativeAction, set_sink};
use souffle_lib::pipeline::EngineActorHandle;
use souffle_lib::settings::{AppSettings, DictionaryLearningMode};
use souffle_lib::state::AppState;

fn state_in(directory: &std::path::Path) -> Arc<AppState> {
    let db = Arc::new(Database::open(&directory.join("test.db")).unwrap());
    let (_audio_tx, audio_rx) = crossbeam_channel::unbounded();
    let actor = EngineActorHandle::spawn(
        audio_rx,
        Arc::new(AtomicU64::new(0)),
        Arc::new(Mutex::new(None)),
        Box::new(|_| Err("No engine in this fixture".into())),
    )
    .unwrap();
    let (audio_cmd_tx, _audio_cmd_rx) = crossbeam_channel::unbounded();
    Arc::new(AppState::new(
        audio_cmd_tx,
        Arc::new(actor),
        db,
        Arc::new(AtomicU32::new(0)),
    ))
}

#[test]
fn a_learned_word_its_undo_and_a_suggestion_each_say_the_dictionary_changed() {
    let directory = tempfile::tempdir().unwrap();
    let state = state_in(directory.path());
    let (actions_tx, actions) = crossbeam_channel::unbounded();
    set_sink(actions_tx);
    let announced = || {
        actions
            .try_iter()
            .filter(|action| *action == NativeAction::DictionaryChanged)
            .count()
    };
    let use_mode = |mode| {
        AppSettings {
            dictionary_learning_mode: mode,
            ..AppSettings::default()
        }
        .save(&state.db)
        .unwrap();
    };
    let correct = |dictation: &str, misspelling: &str| {
        let correction = SessionCorrection {
            misspelling: misspelling.into(),
            term: "Kubernetes".into(),
        };
        commands::learn_from_edit(state.clone(), dictation.into(), vec![correction]).unwrap()
    };

    use_mode(DictionaryLearningMode::Automatic);
    correct("first", "Kubernetis");
    assert_eq!(announced(), 0, "one correction adds nothing");
    let learned = correct("second", "Kubernetis");
    assert_eq!(learned.len(), 1);
    assert_eq!(announced(), 1, "a learned word");

    commands::undo_learned_alias(state.clone(), &learned[0]).unwrap();
    assert!(state.db.list_dictionary_entries().unwrap().is_empty());
    assert_eq!(announced(), 1, "its undo");

    commands::save_dictionary_alias(
        state.clone(),
        "Kubernetes".into(),
        Some("Kubernetis".into()),
    )
    .unwrap();
    assert_eq!(announced(), 1, "an alias typed in a transcript");

    use_mode(DictionaryLearningMode::Suggestions);
    correct("third", "Kubernates");
    assert_eq!(state.db.list_dictionary_suggestions().unwrap().len(), 1);
    assert_eq!(announced(), 1, "a correction to review");
    correct("fourth", "Kubernates");
    assert_eq!(announced(), 0, "already waiting for a review");
}
