//! Learns from what the user fixes where a dictation was just pasted
//! (SOU-066, SOU-337). The field is followed on a thread of its own, the
//! corrected words go to `learn_from_edit`, which applies the learning mode,
//! and the pill says what this added to the dictionary.
//!
//! Everything here is best-effort: a failed read or write is dropped, never
//! surfaced to the user.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::AppHandle;
use crate::failures::log_safe;
use souffle_lib::ax_text::FocusedField;
use souffle_lib::edit_tracking::{READ_EVERY, read_field, track_corrections};
use souffle_lib::filter::session_terms::SessionCorrection;
use souffle_lib::settings::DictionaryLearningMode;

/// Bumped by every schedule and every cancel: a reader whose generation is
/// no longer current belongs to an older dictation and stops.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Stop following the last paste, if it still is. A new dictation starting
/// must not have the previous one's read land on top of it.
pub(crate) fn cancel_pending() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
}

fn is_current(generation: u64, current: &AtomicU64) -> bool {
    current.load(Ordering::Acquire) == generation
}

/// Check at the point where an operation begins. A read already in flight
/// cannot be interrupted, so its result must be checked again before use.
fn while_current<T>(generation: u64, current: &AtomicU64, op: impl FnOnce() -> T) -> Option<T> {
    is_current(generation, current).then(op)
}

/// A dictation that was just pasted.
pub(crate) struct PastedDictation {
    pub(crate) entry_id: String,
    pub(crate) pasted: String,
    /// The same dictation before its rewrite: the words the engine produced.
    pub(crate) heard: String,
    /// The frontmost app when the dictation was stopped.
    pub(crate) target_app: Option<String>,
}

/// Called after a successful auto-paste. Replaces the reader of an earlier
/// paste.
pub(crate) fn schedule(
    handle: AppHandle,
    mode: DictionaryLearningMode,
    dictation: PastedDictation,
) {
    let generation = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    if !collects_corrections(mode) || dictation.pasted.is_empty() {
        return;
    }
    let pasted_at = Instant::now();
    souffle_lib::async_runtime::spawn(async move {
        // NSWorkspace wants the main thread, like the stop-time read.
        let current_app = crate::run_on_main_thread(|| {
            souffle_lib::commands::frontmost_app_name().unwrap_or(None)
        })
        .await;
        if !is_same_app(dictation.target_app.as_deref(), current_app.as_deref()) {
            return;
        }
        // A read can wait for the target app, so it gets a thread that
        // nothing else waits on.
        let spawned = std::thread::Builder::new()
            .name("edit-learning".into())
            .spawn(move || follow(&handle, generation, pasted_at, dictation));
        if let Err(error) = spawned {
            tracing::warn!("Failed to follow the pasted dictation: {}", log_safe(error));
        }
    });
}

fn follow(handle: &AppHandle, generation: u64, pasted_at: Instant, dictation: PastedDictation) {
    let Some(Some(field)) = while_current(generation, &GENERATION, FocusedField::current) else {
        return;
    };
    track_corrections(
        dictation.pasted,
        &dictation.heard,
        || {
            std::thread::sleep(READ_EVERY);
            let reading = while_current(generation, &GENERATION, || read_field(&field))?;
            while_current(generation, &GENERATION, || (pasted_at.elapsed(), reading))
        },
        |corrections| learn(handle, &dictation.entry_id, corrections),
    );
}

fn learn(handle: &AppHandle, entry_id: &str, corrections: Vec<SessionCorrection>) {
    let learned = match souffle_lib::commands::learn_from_edit(
        handle.clone(),
        entry_id.to_string(),
        corrections,
    ) {
        Ok(learned) => learned,
        Err(error) => {
            tracing::warn!("Learn from edit failed: {}", log_safe(error));
            return;
        }
    };
    for learned in learned {
        let handle = handle.clone();
        souffle_lib::async_runtime::spawn(async move {
            if let Err(error) = souffle_lib::commands::pill_announce_learned(handle, learned).await
            {
                tracing::warn!("Failed to announce a learned word: {}", log_safe(error));
            }
        });
    }
}

fn collects_corrections(mode: DictionaryLearningMode) -> bool {
    match mode {
        DictionaryLearningMode::Disabled => false,
        DictionaryLearningMode::Suggestions | DictionaryLearningMode::Automatic => true,
    }
}

/// The field only means something in the app the text was pasted into.
/// An unknown target never matches.
fn is_same_app(target_app: Option<&str>, current_app: Option<&str>) -> bool {
    matches!((target_app, current_app), (Some(target), Some(current)) if target == current)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::{Arc, Barrier};

    #[test]
    fn invalidated_generation_after_wait_skips_ax_read() {
        let current = AtomicU64::new(1);
        let (wait_done, resume) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
        std::thread::scope(|scope| {
            let wait_done_worker = Arc::clone(&wait_done);
            let resume_worker = Arc::clone(&resume);
            let current_worker = &current;
            let worker = scope.spawn(move || {
                wait_done_worker.wait();
                resume_worker.wait();
                while_current::<()>(1, current_worker, || panic!("stale AX read started"))
            });
            wait_done.wait();
            current.fetch_add(1, Ordering::AcqRel);
            resume.wait();
            assert_eq!(worker.join().unwrap(), None::<()>);
        });
    }

    #[test]
    fn invalidation_during_ax_read_skips_learning_write() {
        let current = AtomicU64::new(1);
        let read_started = Arc::new(Barrier::new(2));
        let finish_read = Arc::new(Barrier::new(2));
        std::thread::scope(|scope| {
            let read_started_worker = Arc::clone(&read_started);
            let finish_read_worker = Arc::clone(&finish_read);
            let current_worker = &current;
            let worker = scope.spawn(move || {
                let read = while_current(1, current_worker, || {
                    read_started_worker.wait();
                    finish_read_worker.wait();
                    "corrected"
                });
                read.and_then(|_| {
                    while_current::<()>(1, current_worker, || panic!("stale learning write"))
                })
            });
            read_started.wait();
            current.fetch_add(1, Ordering::AcqRel);
            finish_read.wait();
            assert_eq!(worker.join().unwrap(), None::<()>);
        });
    }

    #[test]
    fn post_paste_observation_runs_only_for_suggestions_and_automatic() {
        assert!(!collects_corrections(DictionaryLearningMode::Disabled));
        assert!(collects_corrections(DictionaryLearningMode::Suggestions));
        assert!(collects_corrections(DictionaryLearningMode::Automatic));
    }

    #[test]
    fn same_app_needs_both_names_and_a_match() {
        assert!(is_same_app(Some("Notes"), Some("Notes")));
        assert!(!is_same_app(Some("Notes"), Some("Mail")));
        assert!(!is_same_app(None, Some("Notes")));
        assert!(!is_same_app(Some("Notes"), None));
        assert!(!is_same_app(None, None));
    }
}
