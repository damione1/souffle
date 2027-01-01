use std::sync::Arc;

use crate::diagnostics::{DiagnosticsBundle, collect_bundle, format_bundle_text, tail_log_file};
use crate::settings::AppSettings;
use crate::state::AppState;
use crate::update_check::UpdateCheckResult;

/// Paths and runtime snapshot for the copy-diagnostics action.
pub fn get_diagnostics_bundle(state: Arc<AppState>) -> Result<DiagnosticsBundle, String> {
    let settings = AppSettings::load(&state.db)?;
    Ok(collect_bundle(&state, &settings))
}

/// Full diagnostics text (bundle + recent log tail) for clipboard copy.
pub fn get_diagnostics_text(state: Arc<AppState>) -> Result<String, String> {
    let settings = AppSettings::load(&state.db)?;
    let bundle = collect_bundle(&state, &settings);
    let log_tail = tail_log_file(200).unwrap_or_else(|e| format!("(log tail unavailable: {e})"));
    Ok(format_bundle_text(&bundle, &log_tail))
}

/// Version metadata reported to the frontend during application bootstrap.
#[derive(serde::Serialize)]
pub struct AppVersion {
    pub version: String,
    pub is_local_build: bool,
}

/// Return the running binary's version and whether it is an unstamped local build.
pub fn get_app_version() -> AppVersion {
    AppVersion {
        version: crate::update_check::current_version(),
        is_local_build: crate::update_check::is_local_build(),
    }
}

/// Check GitHub releases for a newer version. Network errors are returned in
/// the result payload so the UI can show a soft failure.
pub async fn check_for_updates() -> Result<UpdateCheckResult, String> {
    crate::async_runtime::spawn_blocking(crate::update_check::check_for_updates)
        .await
        .map_err(|e| format!("Update check task failed: {e}"))
}

/// Release notes for a specific installed version tag (What's New). Returns
/// `None` when the tag is missing or the network request fails.
pub async fn get_release_notes_for_version(version: String) -> Result<Option<String>, String> {
    crate::async_runtime::spawn_blocking(move || {
        crate::update_check::release_notes_for_version(&version)
    })
    .await
    .map_err(|e| format!("Release notes task failed: {e}"))
}

/// The website guide to the paste permission of macOS 27.3, in the interface
/// language. English pages sit at the root, the others under their code.
fn permission_help_url(locale: crate::i18n::UiLocale) -> String {
    let directory = if locale == crate::i18n::UiLocale::En {
        String::new()
    } else {
        format!("{}/", locale.code().to_ascii_lowercase())
    };
    format!("https://usesouffle.app/{directory}docs/macos-permissions/")
}

/// Open that guide in the default browser. The address is built here, so no
/// caller can pass another one.
pub fn open_permission_help() -> Result<(), String> {
    std::process::Command::new("open")
        .arg(permission_help_url(crate::i18n::current()))
        .spawn()
        .map_err(|e| format!("Failed to open the permission guide: {e}"))?;
    Ok(())
}

/// Open a GitHub release page in the default browser. WKWebView suppresses
/// new-window navigation for `target="_blank"` links, so a plain `<a>` tag
/// silently does nothing; this shells out to `open` instead. Restricted to
/// `https://github.com/` URLs since it's only ever passed the release URL
/// returned by `check_for_updates`.
pub fn open_release_page(url: String) -> Result<(), String> {
    if !url.starts_with("https://github.com/") {
        return Err("Refusing to open a non-GitHub URL".into());
    }
    std::process::Command::new("open")
        .arg(&url)
        .spawn()
        .map_err(|e| format!("Failed to open release page: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::permission_help_url;
    use crate::i18n::UiLocale;

    #[test]
    fn the_permission_guide_opens_in_the_interface_language() {
        for (locale, directory) in [
            (UiLocale::En, ""),
            (UiLocale::Fr, "fr/"),
            (UiLocale::De, "de/"),
            (UiLocale::Es, "es/"),
            (UiLocale::It, "it/"),
            (UiLocale::PtBr, "pt-br/"),
            (UiLocale::Nl, "nl/"),
            (UiLocale::Pl, "pl/"),
            (UiLocale::Uk, "uk/"),
            (UiLocale::Ru, "ru/"),
        ] {
            assert_eq!(
                permission_help_url(locale),
                format!("https://usesouffle.app/{directory}docs/macos-permissions/")
            );
        }
    }
}
