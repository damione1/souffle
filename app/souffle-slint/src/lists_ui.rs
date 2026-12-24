//! Dictionary + Snippets sections (SOU-188 milestone 6). Both are plain CRUD
//! lists backed by dedicated sync commands (`add_dictionary_entry`,
//! `add_snippet`, ...), not a full-`AppSettings` round trip - no bounds or
//! state machine to consume here, just row formatting.
//!
//! The rows live in long-lived `VecModel`s whose `Rc` identity never changes
//! (`sync_rows_by_id`, from SOU-209/PR #268): a CRUD operation patches only
//! the rows whose id or content changed instead of replacing the model. The
//! lists themselves are kit `ListView`s (SOU-229), which create a row only
//! while it is on screen, so these models hold every entry.

use crate::failures::log_safe;
use crate::{DictionaryRow, DictionarySuggestionRow, MainWindow, SnippetRow, SnippetTriggers};
use slint::{ComponentHandle, Model, VecModel};
use souffle_lib::db::dictionary::DictionarySuggestion;
use souffle_lib::db::snippets::SnippetEntry;
use souffle_lib::filter::DictionaryEntry;
use souffle_lib::snippets::SnippetPlacement;
use souffle_lib::state::AppState;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

pub(crate) fn mutate_dictionary_suggestion(
    weak: slint::Weak<MainWindow>,
    handle: std::sync::Arc<souffle_lib::state::AppState>,
    models: Rc<SettingsListModels>,
    id: i64,
    accept: bool,
) {
    let Some(window) = weak.upgrade() else { return };
    if window.get_settings_dictionary_suggestion_busy() {
        return;
    }
    window.set_settings_dictionary_suggestion_busy(true);
    let mutation_handle = handle.clone();
    let worker = souffle_lib::async_runtime::spawn_blocking(move || {
        if accept {
            souffle_lib::commands::accept_dictionary_suggestion(mutation_handle, id).map(|_| ())
        } else {
            souffle_lib::commands::dismiss_dictionary_suggestion(mutation_handle, id)
        }
    });
    slint::spawn_local(async move {
        let outcome = match worker.await {
            Ok(result) => result,
            Err(error) => Err(error.to_string()),
        };
        let outcome = match outcome {
            Ok(()) => reload_dictionary(handle, &models).await,
            Err(error) => Err(error),
        };
        if let Err(error) = &outcome {
            tracing::error!("Dictionary suggestion not settled: {}", log_safe(error));
        }
        if let Some(window) = weak.upgrade() {
            window.set_settings_dictionary_suggestion_busy(false);
            window
                .set_settings_dictionary_suggestion_error(outcome.err().unwrap_or_default().into());
        }
    })
    .expect("dictionary suggestion future on UI thread");
}

/// Shows both lists as the database has them. Other dictionary actions remain
/// usable: if one publishes while the read is in flight, read again rather
/// than overwriting its result.
async fn reload_dictionary(
    handle: Arc<AppState>,
    models: &SettingsListModels,
) -> Result<(), String> {
    loop {
        let revision = models.dictionary_revision();
        let handle = Arc::clone(&handle);
        let (entries, suggestions) = souffle_lib::async_runtime::spawn_blocking(move || {
            let entries = souffle_lib::commands::list_dictionary(handle.clone())?;
            let suggestions = souffle_lib::commands::list_dictionary_suggestions(handle)?;
            Ok::<_, String>((entries, suggestions))
        })
        .await
        .map_err(|error| error.to_string())??;
        if models.populate_dictionary_snapshot(revision, &entries, &suggestions) {
            return Ok(());
        }
    }
}

/// Follows what is written to the dictionary behind the window. The form above
/// the list is left alone: it may hold an entry being edited.
pub(crate) fn connect_dictionary_reload(
    window: &MainWindow,
    handle: Arc<AppState>,
    models: Rc<SettingsListModels>,
) {
    window.on_settings_dictionary_reload_requested(move || {
        let handle = Arc::clone(&handle);
        let models = Rc::clone(&models);
        slint::spawn_local(async move {
            if let Err(error) = reload_dictionary(handle, &models).await {
                tracing::error!("Failed to reload dictionary: {}", log_safe(error));
            }
        })
        .expect("dictionary reload on UI thread");
    });
}

/// The two answers to a learned word: "Validate" on its row, and closing the
/// home reminder.
pub(crate) fn connect_dictionary_review(
    window: &MainWindow,
    handle: Arc<AppState>,
    models: Rc<SettingsListModels>,
) {
    let weak = window.as_weak();
    let state = Arc::clone(&handle);
    let dismissed_models = Rc::clone(&models);
    window.on_settings_dictionary_validate_requested(move |id| {
        let weak = weak.clone();
        let handle = Arc::clone(&state);
        let models = Rc::clone(&models);
        slint::spawn_local(async move {
            let state = Arc::clone(&handle);
            let written = souffle_lib::async_runtime::spawn_blocking(move || {
                souffle_lib::commands::validate_dictionary_entry(state, id.into())
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            let outcome = match written {
                Ok(()) => reload_dictionary(handle, &models).await,
                Err(error) => Err(error),
            };
            let Some(window) = weak.upgrade() else { return };
            if let Err(error) = &outcome {
                tracing::error!("Dictionary entry not validated: {}", log_safe(error));
                window.set_settings_dictionary_delete_error_id(id);
            }
            window.set_settings_dictionary_delete_error(outcome.err().unwrap_or_default().into());
            models.publish_dictionary_size(&window);
        })
        .expect("dictionary validation on UI thread");
    });

    let weak = window.as_weak();
    window.on_dictionary_reminder_dismissed(move || {
        if let Some(window) = weak.upgrade() {
            window.set_dictionary_reminder_count(0);
        }
        let handle = Arc::clone(&handle);
        let models = Rc::clone(&dismissed_models);
        slint::spawn_local(async move {
            let state = Arc::clone(&handle);
            let written = souffle_lib::async_runtime::spawn_blocking(move || {
                souffle_lib::commands::dismiss_dictionary_reminder(state)
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            // A read already in flight may still count the closed reminder.
            let outcome = match written {
                Ok(()) => reload_dictionary(handle, &models).await,
                Err(error) => Err(error),
            };
            if let Err(error) = outcome {
                tracing::error!("Dictionary reminder not dismissed: {}", log_safe(error));
            }
        })
        .expect("dictionary reminder on UI thread");
    });
}

// Row heights mirror the explicit delegate heights in
// `components/settings/dictionary_section.slint` /
// `snippets_section.slint`. Their sum sizes a list that is shorter than its
// maximum height.
const DICTIONARY_ROW_HEIGHT_PX: f32 = 51.0;
const DICTIONARY_REVIEW_LINE_HEIGHT_PX: f32 = 34.0;
const DICTIONARY_ERROR_LINE_HEIGHT_PX: f32 = 21.0;
const DICTIONARY_VIEWPORT_HEIGHT_PX: f32 = 357.0;
const SUGGESTION_ROW_HEIGHT_PX: f32 = 52.0;
const SNIPPET_ROW_HEIGHT_PX: f32 = 58.0;
const SNIPPET_ERROR_ROW_HEIGHT_PX: f32 = 80.0;
const SNIPPET_EDITING_ROW_HEIGHT_PX: f32 = 270.0;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DictionaryDraft {
    pub term: String,
    pub pronunciation: String,
    pub category: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SnippetDraft {
    pub trigger: String,
    pub expansion: String,
    pub placement: SnippetPlacement,
}

#[derive(Debug)]
pub(crate) enum ListMutation<T, D> {
    Committed(T),
    Rejected { draft: D, error: String },
}

/// Long-lived models of the unbounded Settings lists, installed on the
/// window once and updated with row-level notifications so a CRUD operation
/// never replaces a model.
pub(crate) struct SettingsListModels {
    window: slint::Weak<MainWindow>,
    dictionary: Rc<VecModel<DictionaryRow>>,
    snippets: Rc<VecModel<SnippetRow>>,
    suggestions: Rc<VecModel<DictionarySuggestionRow>>,
    dictionary_revision: Cell<u64>,
}

impl SettingsListModels {
    pub(crate) fn install(window: &MainWindow) -> Rc<Self> {
        let models = Rc::new(Self {
            window: window.as_weak(),
            dictionary: Rc::new(VecModel::default()),
            snippets: Rc::new(VecModel::default()),
            suggestions: Rc::new(VecModel::default()),
            dictionary_revision: Cell::new(0),
        });
        window.set_settings_dictionary_entries(models.dictionary.clone().into());
        window.set_settings_snippets(models.snippets.clone().into());
        let triggers = window.global::<SnippetTriggers>();
        triggers.on_suggested_placement(|trigger| SnippetPlacement::suggested_for(&trigger).into());
        triggers.on_too_common(|trigger| souffle_lib::snippets::is_too_common(&trigger));
        window.set_settings_dictionary_suggestions(models.suggestions.clone().into());
        models
    }

    pub(crate) fn populate_dictionary(&self, entries: &[DictionaryEntry]) {
        self.dictionary_revision
            .set(self.dictionary_revision.get().wrapping_add(1));
        let rows = entries.iter().map(dictionary_row).collect();
        sync_rows_by_id(&self.dictionary, rows, |row| row.id);
        if let Some(window) = self.window.upgrade() {
            self.publish_dictionary_size(&window);
            window.set_dictionary_reminder_count(reminder_count(entries));
        }
    }

    pub(crate) fn populate_suggestions(&self, suggestions: &[DictionarySuggestion]) {
        self.dictionary_revision
            .set(self.dictionary_revision.get().wrapping_add(1));
        let rows = suggestions
            .iter()
            .map(|suggestion| DictionarySuggestionRow {
                id: suggestion.id as i32,
                misspelling: suggestion.misspelling.as_str().into(),
                term: suggestion.term.as_str().into(),
            })
            .collect();
        sync_rows_by_id(&self.suggestions, rows, |row| row.id);
        if let Some(window) = self.window.upgrade() {
            self.publish_suggestions_size(&window);
        }
    }

    pub(crate) fn dictionary_revision(&self) -> u64 {
        self.dictionary_revision.get()
    }

    /// A settings-open snapshot cannot overwrite a mutation published while
    /// its worker was still reading either of these two related lists.
    pub(crate) fn populate_dictionary_snapshot(
        &self,
        revision: u64,
        entries: &[DictionaryEntry],
        suggestions: &[DictionarySuggestion],
    ) -> bool {
        if revision == self.dictionary_revision.get() {
            self.populate_dictionary(entries);
            self.populate_suggestions(suggestions);
            true
        } else {
            false
        }
    }

    fn publish_suggestions_size(&self, window: &MainWindow) {
        let count = self.suggestions.row_count();
        window.set_settings_dictionary_suggestion_count(count as i32);
        window.set_settings_dictionary_suggestion_content_height(
            count as f32 * SUGGESTION_ROW_HEIGHT_PX,
        );
    }

    pub(crate) fn populate_snippets(&self, entries: &[SnippetEntry], editing_id: Option<i64>) {
        let rows = entries
            .iter()
            .map(|entry| snippet_row(entry, editing_id))
            .collect();
        sync_rows_by_id(&self.snippets, rows, |row| row.id);
        if let Some(window) = self.window.upgrade() {
            self.publish_snippets_size(&window);
        }
    }

    #[allow(dead_code)]
    pub(crate) fn set_snippet_editing(&self, editing_id: Option<i64>) {
        for index in 0..self.snippets.row_count() {
            let Some(mut row) = self.snippets.row_data(index) else {
                continue;
            };
            let editing = Some(row.id as i64) == editing_id;
            if row.editing != editing {
                row.editing = editing;
                self.snippets.set_row_data(index, row);
            }
        }
        if let Some(window) = self.window.upgrade() {
            self.publish_snippets_size(&window);
        }
    }

    /// Entry count and total row height of the dictionary, for its empty
    /// state and for a list shorter than its maximum height.
    fn publish_dictionary_size(&self, window: &MainWindow) {
        let error_id = window.get_settings_dictionary_delete_error_id();
        let has_error = !window.get_settings_dictionary_delete_error().is_empty();
        let mut height = 0.0;
        let mut first_to_review = None;
        for row in self.dictionary.iter() {
            if !row.to_review.is_empty() {
                first_to_review.get_or_insert(height);
                height += DICTIONARY_REVIEW_LINE_HEIGHT_PX;
            }
            if has_error && row.id == error_id {
                height += DICTIONARY_ERROR_LINE_HEIGHT_PX;
            }
            height += DICTIONARY_ROW_HEIGHT_PX;
        }
        // The list cannot scroll past its last screen.
        let last_screen = (height - DICTIONARY_VIEWPORT_HEIGHT_PX).max(0.0);
        window.set_settings_dictionary_count(self.dictionary.row_count() as i32);
        window.set_settings_dictionary_content_height(height);
        window.set_settings_dictionary_first_to_review(
            first_to_review.unwrap_or_default().min(last_screen),
        );
    }

    /// Snippets counterpart of `publish_dictionary_size`.
    fn publish_snippets_size(&self, window: &MainWindow) {
        let error_id = window.get_settings_snippet_delete_error_id();
        let has_error = !window.get_settings_snippet_delete_error().is_empty();
        let height: f32 = self
            .snippets
            .iter()
            .map(|row| {
                if row.editing {
                    SNIPPET_EDITING_ROW_HEIGHT_PX
                } else if has_error && row.id == error_id {
                    SNIPPET_ERROR_ROW_HEIGHT_PX
                } else {
                    SNIPPET_ROW_HEIGHT_PX
                }
            })
            .sum();
        window.set_settings_snippet_editing(self.snippets.iter().any(|row| row.editing));
        window.set_settings_snippets_count(self.snippets.row_count() as i32);
        window.set_settings_snippets_content_height(height);
    }
}

fn dictionary_row(entry: &DictionaryEntry) -> DictionaryRow {
    DictionaryRow {
        id: entry.id as i32,
        term: entry.term.as_str().into(),
        aliases_display: entry.pronunciation.clone().unwrap_or_default().into(),
        category: entry.category.clone().unwrap_or_default().into(),
        to_review: entry
            .to_review
            .iter()
            .map(|review| review.alias.as_str())
            .collect::<Vec<_>>()
            .join(", ")
            .into(),
    }
}

/// How many words the home reminder announces: all those to review, or none
/// when it was closed and nothing was learned since.
fn reminder_count(entries: &[DictionaryEntry]) -> i32 {
    let to_review = || entries.iter().filter(|entry| !entry.to_review.is_empty());
    let reminds = to_review()
        .flat_map(|entry| &entry.to_review)
        .any(|review| !review.reminder_dismissed);
    if reminds {
        to_review().count() as i32
    } else {
        0
    }
}

fn snippet_row(entry: &SnippetEntry, editing_id: Option<i64>) -> SnippetRow {
    SnippetRow {
        id: entry.id as i32,
        trigger: entry.trigger.as_str().into(),
        expansion: entry.expansion.as_str().into(),
        editing: Some(entry.id) == editing_id,
    }
}

fn sync_rows_by_id<T: Clone + PartialEq + 'static>(
    model: &VecModel<T>,
    rows: Vec<T>,
    id: impl Fn(&T) -> i32,
) {
    for (target_index, target) in rows.iter().enumerate() {
        match model.row_data(target_index) {
            Some(current) if id(&current) == id(target) => {
                if current != *target {
                    model.set_row_data(target_index, target.clone());
                }
            }
            Some(_) => {
                let existing_index = (target_index + 1..model.row_count()).find(|index| {
                    model
                        .row_data(*index)
                        .is_some_and(|current| id(&current) == id(target))
                });
                if let Some(existing_index) = existing_index {
                    model.remove(existing_index);
                }
                model.insert(target_index, target.clone());
            }
            None => model.push(target.clone()),
        }
    }
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
    }
}

impl DictionaryDraft {
    /// The term, then the aliases and the category, each absent when left blank.
    fn fields(&self) -> (String, Option<String>, Option<String>) {
        let filled = |field: &String| (!field.is_empty()).then(|| field.clone());
        (
            self.term.clone(),
            filled(&self.pronunciation),
            filled(&self.category),
        )
    }
}

fn rejected<T, D>(draft: D, error: String) -> ListMutation<T, D> {
    tracing::warn!("Dictionary or snippet change refused: {}", log_safe(&error));
    ListMutation::Rejected { draft, error }
}

pub(crate) fn submit_dictionary_add(
    draft: DictionaryDraft,
    add: impl FnOnce(String, Option<String>, Option<String>) -> Result<DictionaryEntry, String>,
) -> ListMutation<DictionaryEntry, DictionaryDraft> {
    let (term, pronunciation, category) = draft.fields();
    match add(term, pronunciation, category) {
        Ok(entry) => ListMutation::Committed(entry),
        Err(error) => rejected(draft, error),
    }
}

pub(crate) fn submit_dictionary_update(
    draft: DictionaryDraft,
    update: impl FnOnce(String, Option<String>, Option<String>) -> Result<(), String>,
) -> ListMutation<(), DictionaryDraft> {
    let (term, pronunciation, category) = draft.fields();
    match update(term, pronunciation, category) {
        Ok(()) => ListMutation::Committed(()),
        Err(error) => rejected(draft, error),
    }
}

fn show_dictionary_draft(window: &MainWindow, draft: DictionaryDraft) {
    window.set_settings_new_dictionary_term_draft(draft.term.into());
    window.set_settings_new_dictionary_pronunciation_draft(draft.pronunciation.into());
    window.set_settings_new_dictionary_category_draft(draft.category.into());
}

/// Editing a dictionary entry: "Edit" on a row puts the entry in the form
/// above the list, which then saves it instead of adding one. Which entry is
/// being edited is tracked here, not in `.slint` state, as for snippets.
pub(crate) fn connect_dictionary_editing(
    window: &MainWindow,
    handle: Arc<AppState>,
    models: Rc<SettingsListModels>,
) {
    let editing: Rc<Cell<Option<i64>>> = Rc::new(Cell::new(None));

    let weak = window.as_weak();
    let read_handle = Arc::clone(&handle);
    let edited = editing.clone();
    window.on_settings_dictionary_edit_requested(move |id| {
        let Some(window) = weak.upgrade() else { return };
        let id = i64::from(id);
        let entry = match souffle_lib::commands::list_dictionary(Arc::clone(&read_handle)) {
            Ok(entries) => entries.into_iter().find(|entry| entry.id == id),
            Err(e) => {
                tracing::error!("Failed to load dictionary: {}", log_safe(&e));
                window.set_settings_dictionary_add_error(e.into());
                None
            }
        };
        let Some(entry) = entry else { return };
        edited.set(Some(id));
        window.set_settings_dictionary_editing(true);
        window.set_settings_dictionary_add_error("".into());
        show_dictionary_draft(
            &window,
            DictionaryDraft {
                term: entry.term,
                pronunciation: entry.pronunciation.unwrap_or_default(),
                category: entry.category.unwrap_or_default(),
            },
        );
    });

    let weak = window.as_weak();
    let edited = editing.clone();
    window.on_settings_dictionary_cancel_edit_requested(move || {
        edited.set(None);
        if let Some(window) = weak.upgrade() {
            window.set_settings_dictionary_editing(false);
            window.set_settings_dictionary_add_error("".into());
            show_dictionary_draft(&window, DictionaryDraft::default());
        }
    });

    let weak = window.as_weak();
    window.on_settings_dictionary_save_edit_requested(move |term, pronunciation, category| {
        let (Some(window), Some(id)) = (weak.upgrade(), editing.get()) else {
            return;
        };
        let draft = DictionaryDraft {
            term: term.to_string(),
            pronunciation: pronunciation.to_string(),
            category: category.to_string(),
        };
        let state = Arc::clone(&handle);
        let result = submit_dictionary_update(draft, move |term, pronunciation, category| {
            souffle_lib::commands::update_dictionary_entry(state, id, term, pronunciation, category)
        });
        match result {
            ListMutation::Committed(()) => {
                editing.set(None);
                window.set_settings_dictionary_editing(false);
                window.set_settings_dictionary_add_error("".into());
                show_dictionary_draft(&window, DictionaryDraft::default());
                match souffle_lib::commands::list_dictionary(Arc::clone(&handle)) {
                    Ok(entries) => models.populate_dictionary(&entries),
                    Err(e) => tracing::error!("Failed to reload dictionary: {}", log_safe(e)),
                }
            }
            ListMutation::Rejected { draft, error } => {
                show_dictionary_draft(&window, draft);
                window.set_settings_dictionary_add_error(error.into());
            }
        }
    });
}

pub(crate) fn submit_dictionary_delete(
    id: i64,
    delete: impl FnOnce(i64) -> Result<(), String>,
) -> ListMutation<(), i64> {
    match delete(id) {
        Ok(()) => ListMutation::Committed(()),
        Err(error) => rejected(id, error),
    }
}

pub(crate) fn submit_snippet_add(
    draft: SnippetDraft,
    add: impl FnOnce(&str, &str, SnippetPlacement) -> Result<SnippetEntry, String>,
) -> ListMutation<SnippetEntry, SnippetDraft> {
    match add(&draft.trigger, &draft.expansion, draft.placement) {
        Ok(entry) => ListMutation::Committed(entry),
        Err(error) => rejected(draft, error),
    }
}

pub(crate) fn submit_snippet_delete(
    id: i64,
    delete: impl FnOnce(i64) -> Result<(), String>,
) -> ListMutation<(), i64> {
    match delete(id) {
        Ok(()) => ListMutation::Committed(()),
        Err(error) => rejected(id, error),
    }
}

pub(crate) fn submit_snippet_update(
    draft: SnippetDraft,
    update: impl FnOnce(&str, &str, SnippetPlacement) -> Result<(), String>,
) -> ListMutation<(), SnippetDraft> {
    match update(&draft.trigger, &draft.expansion, draft.placement) {
        Ok(()) => ListMutation::Committed(()),
        Err(error) => rejected(draft, error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::platform::{Platform, WindowAdapter, software_renderer::MinimalSoftwareWindow};

    struct TestPlatform;

    #[test]
    fn delayed_open_snapshot_cannot_restore_a_committed_suggestion() {
        let _ = slint::platform::set_platform(Box::new(TestPlatform));
        let window = MainWindow::new().unwrap();
        let models = SettingsListModels::install(&window);
        let pending = DictionarySuggestion {
            id: 1,
            misspelling: "Kubernetis".into(),
            term: "Kubernetes".into(),
        };
        models.populate_suggestions(std::slice::from_ref(&pending));
        let open_revision = models.dictionary_revision();
        let accepted = DictionaryEntry {
            id: 1,
            term: "Kubernetes".into(),
            pronunciation: Some("Kubernetis".into()),
            category: None,
            created_at: String::new(),
            to_review: Vec::new(),
        };
        models.populate_dictionary(std::slice::from_ref(&accepted));
        models.populate_suggestions(&[]);
        models.populate_dictionary_snapshot(open_revision, &[], &[pending]);
        assert_eq!(models.dictionary.row_count(), 1);
        assert_eq!(
            models.dictionary.row_data(0).unwrap().term.as_str(),
            accepted.term
        );
        assert_eq!(models.suggestions.row_count(), 0);
    }

    impl Platform for TestPlatform {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(MinimalSoftwareWindow::new(Default::default()))
        }
    }

    // SOU-229: the window holds the full lists (the kit list virtualizes the
    // rows), and the published height follows the rows' states.
    #[test]
    fn the_window_receives_every_row_and_the_height_of_their_states() {
        let _ = slint::platform::set_platform(Box::new(TestPlatform));
        let window = crate::settings_kit::new_window().unwrap();
        let models = SettingsListModels::install(&window);
        let dictionary: Vec<DictionaryEntry> = (1..=500)
            .map(|id| DictionaryEntry {
                id,
                term: format!("term {id}"),
                pronunciation: None,
                category: None,
                created_at: String::new(),
                to_review: Vec::new(),
            })
            .collect();
        let snippets: Vec<SnippetEntry> = (1..=500)
            .map(|id| SnippetEntry {
                id,
                trigger: format!("trigger {id}"),
                expansion: format!("expansion {id}"),
                placement: SnippetPlacement::Start,
                created_at: String::new(),
            })
            .collect();
        let suggestions = (1..=500)
            .map(|id| DictionarySuggestion {
                id,
                misspelling: format!("misspelling {id}"),
                term: format!("term {id}"),
            })
            .collect::<Vec<_>>();
        models.populate_dictionary(&dictionary);
        models.populate_snippets(&snippets, None);
        models.populate_suggestions(&suggestions);

        assert_eq!(window.get_settings_dictionary_entries().row_count(), 500);
        assert_eq!(window.get_settings_snippets().row_count(), 500);
        assert_eq!(
            window.get_settings_dictionary_suggestions().row_count(),
            500
        );
        assert_eq!(window.get_settings_dictionary_count(), 500);
        assert_eq!(window.get_settings_snippets_count(), 500);
        assert_eq!(window.get_settings_dictionary_suggestion_count(), 500);
        assert_eq!(
            window.get_settings_dictionary_content_height(),
            500.0 * DICTIONARY_ROW_HEIGHT_PX
        );
        assert_eq!(
            window.get_settings_dictionary_suggestion_content_height(),
            500.0 * SUGGESTION_ROW_HEIGHT_PX
        );

        window.set_settings_dictionary_delete_error_id(7);
        window.set_settings_dictionary_delete_error("failed".into());
        models.populate_dictionary(&dictionary);
        assert_eq!(
            window.get_settings_dictionary_content_height(),
            500.0 * DICTIONARY_ROW_HEIGHT_PX + DICTIONARY_ERROR_LINE_HEIGHT_PX
        );
        models.populate_snippets(&snippets, Some(3));
        assert_eq!(
            window.get_settings_snippets_content_height(),
            499.0 * SNIPPET_ROW_HEIGHT_PX + SNIPPET_EDITING_ROW_HEIGHT_PX
        );
    }

    /// SOU-338: "anywhere" is on from two words, until the box is used.
    #[test]
    fn a_new_snippet_follows_its_trigger_until_a_placement_is_picked() {
        let _ = slint::platform::set_platform(Box::new(TestPlatform));
        let window = crate::settings_kit::new_window().unwrap();
        let _models = SettingsListModels::install(&window);
        let triggers = window.global::<SnippetTriggers>();
        let placement = |trigger: &str| -> SnippetPlacement {
            triggers.invoke_new_placement(trigger.into()).into()
        };
        assert_eq!(placement("signature"), SnippetPlacement::Start);
        assert_eq!(placement("signature mail"), SnippetPlacement::Anywhere);

        triggers.set_new_choice(crate::SnippetPlacementChoice::Start);
        assert_eq!(placement("signature mail"), SnippetPlacement::Start);
        triggers.set_new_choice(crate::SnippetPlacementChoice::Anywhere);
        assert_eq!(placement("signature"), SnippetPlacement::Anywhere);

        assert!(triggers.invoke_too_common("merci".into()));
        assert!(!triggers.invoke_too_common("signature".into()));
    }

    #[test]
    fn injected_dictionary_database_failures_return_every_field_and_deleted_id() {
        let draft = DictionaryDraft {
            term: "Kubernetes".into(),
            pronunciation: "k8s".into(),
            category: "tech".into(),
        };
        match submit_dictionary_add(draft.clone(), |_, _, _| {
            Err("injected dictionary insert failure".into())
        }) {
            ListMutation::Rejected {
                draft: retained,
                error,
            } => {
                assert_eq!(retained, draft);
                assert!(error.contains("injected"));
            }
            ListMutation::Committed(_) => panic!("injected insert failure committed"),
        }

        match submit_dictionary_update(draft.clone(), |_, _, _| {
            Err("injected dictionary update failure".into())
        }) {
            ListMutation::Rejected {
                draft: retained,
                error,
            } => {
                assert_eq!(retained, draft);
                assert!(error.contains("update"));
            }
            ListMutation::Committed(()) => panic!("injected update failure committed"),
        }

        match submit_dictionary_delete(7, |_| Err("injected dictionary delete failure".into())) {
            ListMutation::Rejected { draft: id, error } => {
                assert_eq!(id, 7);
                assert!(error.contains("delete"));
            }
            ListMutation::Committed(()) => panic!("injected delete failure committed"),
        }
    }

    #[test]
    fn a_dictionary_update_sends_blank_aliases_and_category_as_absent() {
        let draft = DictionaryDraft {
            term: "Ollama".into(),
            pronunciation: String::new(),
            category: String::new(),
        };
        let sent = Cell::new(None);
        let result = submit_dictionary_update(draft, |term, pronunciation, category| {
            sent.set(Some((term, pronunciation, category)));
            Ok(())
        });
        assert!(matches!(result, ListMutation::Committed(())));
        assert_eq!(sent.take(), Some(("Ollama".to_string(), None, None)));
    }

    #[test]
    fn injected_snippet_database_failures_return_add_edit_and_delete_drafts() {
        let add_draft = SnippetDraft {
            trigger: "adresse".into(),
            expansion: "123 rue Test".into(),
            placement: SnippetPlacement::Start,
        };
        match submit_snippet_add(add_draft.clone(), |_, _, _| {
            Err("injected snippet insert failure".into())
        }) {
            ListMutation::Rejected { draft, error } => {
                assert_eq!(draft, add_draft);
                assert!(error.contains("insert"));
            }
            ListMutation::Committed(_) => panic!("injected insert failure committed"),
        }

        let edit_draft = SnippetDraft {
            trigger: "signature pro".into(),
            expansion: "Bien cordialement".into(),
            placement: SnippetPlacement::Anywhere,
        };
        match submit_snippet_update(edit_draft.clone(), |_, _, _| {
            Err("injected snippet update failure".into())
        }) {
            ListMutation::Rejected { draft, error } => {
                assert_eq!(draft, edit_draft);
                assert!(error.contains("update"));
            }
            ListMutation::Committed(()) => panic!("injected update failure committed"),
        }

        match submit_snippet_delete(9, |_| Err("injected snippet delete failure".into())) {
            ListMutation::Rejected { draft: id, error } => {
                assert_eq!(id, 9);
                assert!(error.contains("delete"));
            }
            ListMutation::Committed(()) => panic!("injected delete failure committed"),
        }
    }

    #[test]
    fn sync_keeps_model_identity_and_only_changes_rows_selected_by_stable_id() {
        let model = Rc::new(VecModel::from(vec![
            (1, "one".to_string()),
            (2, "two".to_string()),
            (3, "three".to_string()),
        ]));
        let identity = Rc::clone(&model);

        sync_rows_by_id(
            &model,
            vec![
                (1, "one".to_string()),
                (2, "updated".to_string()),
                (3, "three".to_string()),
            ],
            |row| row.0,
        );

        assert!(Rc::ptr_eq(&model, &identity));
        assert_eq!(model.row_data(0), Some((1, "one".to_string())));
        assert_eq!(model.row_data(1), Some((2, "updated".to_string())));
        assert_eq!(model.row_data(2), Some((3, "three".to_string())));
    }

    #[test]
    fn sync_inserts_and_removes_by_id_without_replacing_the_model() {
        let model = Rc::new(VecModel::from(vec![(1, "one"), (3, "three")]));
        let identity = Rc::clone(&model);

        sync_rows_by_id(&model, vec![(2, "two"), (3, "three")], |row| row.0);

        assert!(Rc::ptr_eq(&model, &identity));
        assert_eq!(
            model.iter().collect::<Vec<_>>(),
            vec![(2, "two"), (3, "three")]
        );
    }
}
