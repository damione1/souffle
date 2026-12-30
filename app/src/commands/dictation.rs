use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::db::Database;
use crate::db::dictation::DictationRewrite;
use crate::settings::{AppSettings, PolishTemplateId};
use crate::state::AppState;
use crate::summary::{
    DictationPolishResult, PolishFailure, PolishOutcome, SummaryProviderKind,
    early_polish_dictation_result, polish_dictation_text, resolve_app_branch, rewrite_models,
};

/// How long a finished dictation waits for its rewrite before it goes out as
/// heard: 3 s up to 50 words, 1 s more for each further 50, 8 s at most.
fn polish_time_budget(text: &str) -> Duration {
    const WORDS_PER_STEP: usize = 50;
    let steps = text.split_whitespace().count().div_ceil(WORDS_PER_STEP);
    Duration::from_secs(match steps {
        0 | 1 => 3,
        2 => 4,
        3 => 5,
        4 => 6,
        5 => 7,
        6.. => 8,
    })
}

/// The text to paste for one dictation and how its rewrite went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolishedDictation {
    pub text: String,
    pub rewrite: DictationRewrite,
}

/// List dictation history entries
pub fn list_dictation_entries(
    state: Arc<AppState>,
    limit: Option<i64>,
) -> Result<Vec<crate::db::dictation::DictationEntry>, String> {
    state.db.list_dictation_entries(limit.unwrap_or(50))
}

/// Add a dictation history entry as heard. Returns the generated id so
/// `finish_dictation_entry` closes the same row once the rewrite is settled.
pub fn add_dictation_entry(state: Arc<AppState>, text: String) -> Result<String, String> {
    let id = uuid::Uuid::new_v4().to_string();
    let timestamp = chrono::Utc::now().to_rfc3339();
    state.db.add_dictation_entry(&id, &text, &timestamp)?;
    // The Idle transition also syncs the tray, but it fires before this write
    // (the frontend saves history only after stop resolves).
    sync_tray(&state);
    Ok(id)
}

/// Close a dictation entry: what was heard, what goes out, and how the
/// rewrite went. The one place a rewrite is written down, in the log and in
/// the history.
pub fn finish_dictation_entry(
    state: Arc<AppState>,
    id: String,
    raw_text: String,
    text: String,
    rewrite: DictationRewrite,
) -> Result<(), String> {
    log_rewrite(&raw_text, &text, &rewrite);
    state
        .db
        .finish_dictation_entry(&id, &raw_text, &text, &rewrite)?;
    sync_tray(&state);
    Ok(())
}

/// One line per finished dictation. Sizes and codes only: what was said
/// never reaches the log.
fn log_rewrite(raw_text: &str, text: &str, rewrite: &DictationRewrite) {
    tracing::info!(
        outcome = rewrite.outcome.code(),
        reason = rewrite.outcome.reason().unwrap_or("none"),
        duration_ms = rewrite.duration_ms,
        raw_chars = raw_text.chars().count(),
        text_chars = text.chars().count(),
        provider = rewrite.provider.map_or("none", SummaryProviderKind::as_str),
        "Dictation rewrite"
    );
}

/// Delete a single dictation entry
pub fn delete_dictation_entry(state: Arc<AppState>, id: String) -> Result<(), String> {
    state.db.delete_dictation_entry(&id)?;
    sync_tray(&state);
    Ok(())
}

/// Clear all dictation history
pub fn clear_dictation_history(state: Arc<AppState>) -> Result<(), String> {
    state.db.clear_dictation_entries()?;
    sync_tray(&state);
    Ok(())
}

/// Get the rewrite of a dictation that is starting ready while the user is
/// still speaking. Starts nothing when `focused_app` gets its text as heard.
pub async fn prewarm_dictation_polish(state: Arc<AppState>, focused_app: Option<String>) {
    let settings = match AppSettings::load(&state.db) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::warn!(error = %error, "Dictation polish could not read the settings");
            return;
        }
    };
    let previous = state
        .db
        .list_dictation_entries(1)
        .ok()
        .and_then(|entries| entries.into_iter().next())
        .map(|entry| entry.text);
    crate::summary::prewarm_dictation_polish(
        &settings,
        focused_app.as_deref(),
        previous.as_deref(),
    )
    .await;
}

/// Optional LLM polish pass for dictation text before paste/history. Always
/// answers within `polish_time_budget`, with `text` as heard whenever the
/// rewrite did not land.
pub async fn polish_dictation(
    state: Arc<AppState>,
    text: String,
    focused_app: Option<String>,
) -> PolishedDictation {
    let started = Instant::now();
    let deadline = started + polish_time_budget(&text);
    let result = match AppSettings::load(&state.db) {
        Ok(settings) => {
            let style = resolve_app_branch(&settings, focused_app.as_deref())
                .template()
                .map(|template| PolishTemplateId(template.id.clone()));
            let asked = OnceLock::new();
            within_budget(
                deadline,
                &text,
                style,
                &asked,
                attempt_polish(
                    &state.db,
                    &settings,
                    &text,
                    focused_app.as_deref(),
                    deadline,
                    &asked,
                ),
            )
            .await
        }
        Err(error) => {
            tracing::warn!(error = %error, "Dictation polish could not read the settings");
            DictationPolishResult::kept(&text, PolishOutcome::Error(PolishFailure::Storage))
        }
    };
    let polished = result.text.trim();
    PolishedDictation {
        text: if polished.is_empty() {
            text
        } else {
            polished.to_string()
        },
        rewrite: DictationRewrite {
            outcome: result.outcome,
            style: result.style,
            provider: result.provider,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        },
    }
}

/// `asked` takes the provider before the rewrite waits for it.
async fn attempt_polish(
    db: &Database,
    settings: &AppSettings,
    text: &str,
    focused_app: Option<&str>,
    deadline: Instant,
    asked: &OnceLock<SummaryProviderKind>,
) -> DictationPolishResult {
    if let Some(result) = early_polish_dictation_result(settings, text, focused_app) {
        return result;
    }

    let models = rewrite_models(settings).await;
    // They all belong to the provider that rewrites.
    if let Some(model) = models.first() {
        let _ = asked.set(model.provider);
    }
    let dictionary = match db.list_dictionary_entries() {
        Ok(dictionary) => dictionary,
        Err(error) => {
            tracing::warn!(error = %error, "Dictation polish could not read the dictionary");
            return DictationPolishResult::kept(text, PolishOutcome::Error(PolishFailure::Storage));
        }
    };
    polish_dictation_text(settings, text, &models, &dictionary, focused_app, deadline).await
}

/// `attempt`, or `raw_text` as heard once `deadline` has passed. `style` is the
/// template the attempt was going to use, `asked` the provider it reached.
async fn within_budget(
    deadline: Instant,
    raw_text: &str,
    style: Option<PolishTemplateId>,
    asked: &OnceLock<SummaryProviderKind>,
    attempt: impl Future<Output = DictationPolishResult>,
) -> DictationPolishResult {
    match tokio::time::timeout_at(deadline.into(), attempt).await {
        Ok(result) => result,
        Err(_) => DictationPolishResult {
            text: raw_text.to_string(),
            outcome: PolishOutcome::TimedOut,
            style,
            provider: asked.get().copied(),
        },
    }
}

/// Best-effort tray refresh so "Copy Last Transcription" tracks history.
fn sync_tray(state: &AppState) {
    if let Ok(machine) = state.current_machine_state() {
        crate::tray::sync(state, &machine);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::layer::SubscriberExt;

    use super::*;
    use crate::summary::{PolishRejection, PolishSkip, SummaryProviderChoice};

    #[derive(Clone)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("buffer lock").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn logged(emit: impl FnOnce()) -> String {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let buffer = Buffer(Arc::clone(&sink));
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(move || buffer.clone()),
        );
        tracing::subscriber::with_default(subscriber, emit);
        String::from_utf8(sink.lock().expect("sink lock").clone()).expect("utf8")
    }

    /// AC3: one line with the result and how long it took, and nothing of
    /// what was said, whichever way the rewrite went.
    #[test]
    fn a_rewrite_logs_one_line_without_any_dictated_text() {
        let raw = "pamplemousse confidentiel de mardi";
        let rewritten = "Framboise secrète de mercredi.";
        for (outcome, text) in [
            (PolishOutcome::Changed, rewritten),
            (
                PolishOutcome::Rejected(PolishRejection::ContentDropped),
                raw,
            ),
            (PolishOutcome::Error(PolishFailure::RequestFailed), raw),
            (PolishOutcome::TimedOut, raw),
            (PolishOutcome::Skipped(PolishSkip::UncertainLanguage), raw),
            (PolishOutcome::Skipped(PolishSkip::TooShort), raw),
        ] {
            let rewrite = DictationRewrite {
                outcome,
                style: Some(PolishTemplateId("clean".into())),
                provider: Some(SummaryProviderKind::Ollama),
                duration_ms: 1234,
            };
            let captured = logged(|| log_rewrite(raw, text, &rewrite));

            assert_eq!(captured.lines().count(), 1, "{captured}");
            assert!(captured.contains("Dictation rewrite"), "{captured}");
            assert!(
                captured.contains(&format!("outcome=\"{}\"", outcome.code())),
                "{captured}"
            );
            assert!(
                captured.contains(&format!(
                    "reason=\"{}\"",
                    outcome.reason().unwrap_or("none")
                )),
                "{captured}"
            );
            assert!(captured.contains("duration_ms=1234"), "{captured}");
            assert!(captured.contains("raw_chars=34"), "{captured}");
            assert!(captured.contains("provider=\"ollama\""), "{captured}");
            for word in [
                "pamplemousse",
                "confidentiel",
                "mardi",
                "Framboise",
                "secrète",
                "mercredi",
            ] {
                assert!(
                    !captured.contains(word),
                    "{word} reached the log: {captured}"
                );
            }
        }
    }

    /// SOU-438 AC6: the name can come from a program, which claims what it wants.
    #[test]
    fn a_rewrite_does_not_log_the_name_of_its_app() {
        use crate::settings::{AppBranchRule, AppBranchTarget};

        let (db, _dir) = crate::test_helpers::fixtures::test_db();
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let rule = AppBranchRule {
            enabled: true,
            ..AppBranchRule::new("desk".into(), AppBranchTarget::Global)
        };
        let settings = AppSettings {
            dictation_polish_enabled: true,
            dictation_app_branches: vec![rule],
            summary_provider: SummaryProviderChoice::Ollama,
            ollama_url: format!("http://{}", closed.local_addr().unwrap()),
            ..AppSettings::default()
        };
        drop(closed);
        for app in ["Zephyr Desk", "Zephyr"] {
            let captured = logged(|| {
                crate::async_runtime::block_on(attempt_polish(
                    &db,
                    &settings,
                    "on se voit mardi à midi devant la gare",
                    Some(app),
                    Instant::now() + Duration::from_secs(3),
                    &OnceLock::new(),
                ));
            });
            assert!(captured.contains("App branch"), "{captured}");
            assert!(!captured.contains("Zephyr"), "{captured}");
        }
    }

    #[test]
    fn the_wait_grows_with_the_dictation_up_to_eight_seconds() {
        for (words, seconds) in [
            (0, 3),
            (1, 3),
            (50, 3),
            (51, 4),
            (100, 4),
            (101, 5),
            (250, 7),
            (251, 8),
            (5000, 8),
        ] {
            assert_eq!(
                polish_time_budget(&"mot ".repeat(words)),
                Duration::from_secs(seconds),
                "{words} words"
            );
        }
    }

    /// A provider that never answers ends as a named timeout with the text
    /// as heard, not as a silent fallback.
    #[tokio::test]
    async fn a_rewrite_that_outlasts_its_budget_times_out_with_the_text_as_heard() {
        let result = within_budget(
            Instant::now() + Duration::from_millis(20),
            "on se voit mardi",
            Some(PolishTemplateId("clean".into())),
            &OnceLock::new(),
            std::future::pending(),
        )
        .await;

        assert_eq!(result.outcome, PolishOutcome::TimedOut);
        assert_eq!(result.text, "on se voit mardi");
        assert_eq!(result.style, Some(PolishTemplateId("clean".into())));
        assert_eq!(result.provider, None);
    }

    /// SOU-333: a late rewrite counts against the provider that was late.
    #[tokio::test]
    async fn a_late_rewrite_names_the_provider_it_was_waiting_for() {
        use std::io::{Read, Write};

        let ollama = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let settings = AppSettings {
            ollama_url: format!("http://{}", ollama.local_addr().unwrap()),
            summary_provider: SummaryProviderChoice::Ollama,
            ..AppSettings::default()
        };
        std::thread::spawn(move || {
            let mut unanswered = Vec::new();
            for stream in ollama.incoming() {
                let mut stream = stream.unwrap();
                let mut request = [0; 4096];
                let read = stream.read(&mut request).unwrap();
                if request[..read].starts_with(b"GET /api/tags ") {
                    let body = r#"{"models":[{"name":"qwen2.5:7b"}]}"#;
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                } else {
                    unanswered.push(stream);
                }
            }
        });
        let (db, _dir) = crate::test_helpers::fixtures::test_db();
        let text = "on se voit mardi";
        let deadline = Instant::now() + Duration::from_secs(1);
        let asked = OnceLock::new();

        let result = within_budget(
            deadline,
            text,
            None,
            &asked,
            attempt_polish(&db, &settings, text, None, deadline, &asked),
        )
        .await;

        assert_eq!(result.outcome, PolishOutcome::TimedOut);
        assert_eq!(result.provider, Some(SummaryProviderKind::Ollama));
    }
}
