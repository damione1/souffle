use serde::{Deserialize, Serialize};

use crate::native::updater::{self, Manifest};
use crate::platform::MacosVersion;

const GITHUB_REPO: &str = "damione1/souffle";
const CHECK_TIMEOUT_SECS: u64 = 10;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: Option<String>,
    /// `None` when the check failed: `check_error` says why.
    pub standing: Option<ReleaseStanding>,
    pub release_notes: Option<String>,
    pub release_url: Option<String>,
    pub check_error: Option<String>,
}

/// What a release means for the Soufflé installed on this Mac.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseStanding {
    UpToDate,
    Available,
    /// It is newer, and this Mac cannot open it.
    NeedsNewerMacos {
        minimum: MacosVersion,
    },
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    body: Option<String>,
}

/// Cargo version of a checkout the release workflow has not stamped.
const UNRELEASED: &str = "0.0.0";

/// Shown wherever a release would show its number, so a binary built from a
/// checkout never passes itself off as a shipped version.
pub const LOCAL_BUILD: &str = "local build";

/// True when this binary was built from a checkout rather than cut from a tag.
pub fn is_local_build() -> bool {
    env!("CARGO_PKG_VERSION") == UNRELEASED
}

pub fn current_version() -> String {
    version_label().to_string()
}

pub(crate) fn version_label() -> &'static str {
    if is_local_build() {
        return LOCAL_BUILD;
    }
    env!("CARGO_PKG_VERSION")
}

/// Lightweight check against the latest GitHub release. Network failures are
/// surfaced in `check_error` rather than failing the command.
pub fn check_for_updates() -> UpdateCheckResult {
    let current = current_version();
    let checked = fetch_latest_release().and_then(|release| {
        let (latest, standing) = newest(
            &release.tag_name,
            &current,
            is_local_build(),
            MacosVersion::running(),
            fetch_update_manifest,
        )?;
        Ok((release, latest, standing))
    });
    match checked {
        Ok((release, latest, standing)) => UpdateCheckResult {
            current_version: current,
            latest_version: Some(latest),
            standing: Some(standing),
            release_notes: release.body.filter(|b| !b.trim().is_empty()),
            release_url: Some(release.html_url),
            check_error: None,
        },
        Err(e) => UpdateCheckResult {
            current_version: current,
            latest_version: None,
            standing: None,
            release_notes: None,
            release_url: None,
            check_error: Some(e),
        },
    }
}

/// The latest GitHub release says whether there is something new. The update
/// manifest says what would be installed, and which macOS it needs.
fn newest(
    tag: &str,
    current: &str,
    local_build: bool,
    system: MacosVersion,
    manifest: impl FnOnce() -> Result<Manifest, String>,
) -> Result<(String, ReleaseStanding), String> {
    let latest = normalize_version_tag(tag);
    if !should_offer_update(&latest, current, local_build) {
        return Ok((latest, ReleaseStanding::UpToDate));
    }
    let manifest = manifest()?;
    let standing = manifest.standing(current, system);
    Ok((manifest.version, standing))
}

fn fetch_update_manifest() -> Result<Manifest, String> {
    get(updater::MANIFEST_URL)
        .and_then(|response| {
            response
                .text()
                .map_err(|e| format!("GitHub request failed: {e}"))
        })
        .and_then(|text| updater::parse_manifest(&text))
        .map(|(manifest, _)| manifest)
        .map_err(|e| format!("The list of updates cannot be read. {e}"))
}

/// Release notes for the installed version tag (What's New). Network failures
/// return `None` so callers can keep a local fallback string.
pub fn release_notes_for_version(version: &str) -> Option<String> {
    let tag = version_tag_for_api(version);
    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/tags/{tag}");
    fetch_release(&url)
        .ok()
        .and_then(|release| release.body.filter(|b| !b.trim().is_empty()))
}

fn fetch_latest_release() -> Result<GitHubRelease, String> {
    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    fetch_release(&url)
}

fn fetch_release(url: &str) -> Result<GitHubRelease, String> {
    get(url)?
        .json::<GitHubRelease>()
        .map_err(|e| format!("Parse GitHub release: {e}"))
}

fn get(url: &str) -> Result<reqwest::blocking::Response, String> {
    let response = github_client()?
        .get(url)
        .send()
        .map_err(|e| format!("GitHub request failed: {e}"))?;

    if !response.status().is_success() {
        return Err(format!("GitHub returned HTTP {}", response.status()));
    }
    Ok(response)
}

fn github_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(CHECK_TIMEOUT_SECS))
        .user_agent(format!("souffle/{}", current_version()))
        .build()
        .map_err(|e| format!("HTTP client: {e}"))
}

fn version_tag_for_api(version: &str) -> String {
    format!("v{}", normalize_version_tag(version))
}

fn normalize_version_tag(tag: &str) -> String {
    tag.trim().trim_start_matches('v').to_string()
}

/// Whether to announce `latest` to someone running `current`. A local build is
/// normally ahead of the newest tag and its version does not compare, so it is
/// never offered an "update" to code older than what was just built.
fn should_offer_update(latest: &str, current: &str, local_build: bool) -> bool {
    !local_build && version_gt(latest, current)
}

/// Compare dotted numeric version strings (`0.1.0` style).
pub fn version_gt(left: &str, right: &str) -> bool {
    parse_version_parts(left) > parse_version_parts(right)
}

fn parse_version_parts(version: &str) -> Vec<u64> {
    version
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guards the contract with the release workflow: it rewrites the Cargo
    /// version from the tag, so anything it has not touched is a local build.
    #[test]
    fn an_unstamped_checkout_reports_a_local_build() {
        assert!(is_local_build());
        assert_eq!(current_version(), LOCAL_BUILD);
    }

    /// A tag parses as numerically greater than the placeholder, so without
    /// the guard every local build would nag daily to install older code.
    #[test]
    fn a_local_build_is_never_offered_an_update() {
        assert!(version_gt("0.10.0", UNRELEASED));
        assert!(!should_offer_update("0.10.0", LOCAL_BUILD, true));
        assert!(should_offer_update("0.10.0", "0.9.0", false));
        assert!(!should_offer_update("0.10.0", "0.10.0", false));
    }

    fn manifest(version: &str, minimum: &str) -> Result<Manifest, String> {
        let text = format!(
            r#"{{"version":"{version}","minimum_system_version":"{minimum}",
                "platforms":{{"darwin-aarch64":{{"signature":"","url":""}}}}}}"#
        );
        updater::parse_manifest(&text).map(|(manifest, _)| manifest)
    }

    #[test]
    fn a_check_says_whether_this_mac_can_open_the_new_version() {
        let check = |system: &str| {
            newest("v0.26.0", "0.25.0", false, system.parse().unwrap(), || {
                manifest("0.26.0", "15.0")
            })
        };
        let needs_newer = ReleaseStanding::NeedsNewerMacos {
            minimum: "15.0".parse().unwrap(),
        };
        assert_eq!(check("13.7.8"), Ok(("0.26.0".into(), needs_newer)));
        assert_eq!(check("14.8.3"), Ok(("0.26.0".into(), needs_newer)));
        assert_eq!(
            check("15.0"),
            Ok(("0.26.0".into(), ReleaseStanding::Available))
        );
    }

    #[test]
    fn a_manifest_that_cannot_be_read_fails_the_check_and_only_when_it_matters() {
        let system = "15.0".parse().unwrap();
        assert_eq!(
            newest("v0.26.0", "0.25.0", false, system, || Err("404".into())),
            Err("404".into())
        );
        for (tag, current, local_build) in [
            ("v0.25.0", "0.25.0", false),
            ("v0.24.0", "0.25.0", false),
            ("v0.26.0", LOCAL_BUILD, true),
        ] {
            let result = newest(tag, current, local_build, system, || {
                panic!("nothing new: the manifest is not needed")
            });
            assert_eq!(result.unwrap().1, ReleaseStanding::UpToDate, "{tag}");
        }
    }

    /// GitHub can serve a new release with the manifest of the one before.
    #[test]
    fn a_manifest_that_is_behind_the_release_is_not_an_update() {
        let result = newest("v0.26.0", "0.25.0", false, "15.0".parse().unwrap(), || {
            manifest("0.25.0", "13.0")
        });
        assert_eq!(result, Ok(("0.25.0".into(), ReleaseStanding::UpToDate)));
    }

    #[test]
    fn version_gt_orders_semver_parts() {
        assert!(version_gt("0.2.0", "0.1.9"));
        assert!(version_gt("1.0.0", "0.9.9"));
        assert!(!version_gt("0.1.0", "0.1.0"));
        assert!(!version_gt("0.1.0", "0.2.0"));
    }

    #[test]
    fn normalize_strips_v_prefix() {
        assert_eq!(normalize_version_tag("v0.1.0"), "0.1.0");
        assert_eq!(normalize_version_tag("0.1.0"), "0.1.0");
    }

    #[test]
    fn version_tag_for_api_adds_v_prefix() {
        assert_eq!(version_tag_for_api("0.1.1"), "v0.1.1");
        assert_eq!(version_tag_for_api("v0.1.1"), "v0.1.1");
    }
}

/// Background daily check.
///
/// Deliberately the same request the About button makes: ask GitHub for the
/// latest release, compare versions, show a dialog when ours is older. It
/// never downloads or installs anything.
pub mod scheduler {
    use std::sync::Arc;
    use std::time::Duration;

    use tracing::{info, warn};

    use super::ReleaseStanding;
    use crate::native::bridge::{self, NativeAction};
    use crate::settings::{AppSettings, LAST_UPDATE_CHECK_AT_KEY};
    use crate::state::AppState;

    /// How often the task wakes to decide whether a check is due.
    const TICK: Duration = Duration::from_secs(60 * 60);

    /// Minimum gap between two checks. Under a day on purpose: at exactly 24h
    /// a machine woken at a slightly earlier hour each day would skip a day.
    const MIN_GAP_SECONDS: i64 = 20 * 60 * 60;

    /// Grace period after launch, so the check never competes with startup.
    const STARTUP_DELAY: Duration = Duration::from_secs(90);

    pub fn spawn(state: Arc<AppState>) {
        crate::async_runtime::spawn(run(state));
    }

    /// Whether a check is due, given the last recorded time. `None` means
    /// never checked, which is due.
    fn check_is_due(now: i64, last: Option<i64>) -> bool {
        match last {
            // A clock moved backwards leaves a future timestamp; check anyway
            // rather than going quiet until it catches up.
            Some(last) => now - last >= MIN_GAP_SECONDS || last > now,
            None => true,
        }
    }

    async fn run(state: Arc<AppState>) {
        tokio::time::sleep(STARTUP_DELAY).await;
        let mut interval = tokio::time::interval(TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // One dialog per launch per version: a user who dismissed it should not
        // meet it again an hour later.
        let mut announced: Option<String> = None;

        loop {
            interval.tick().await;

            let db = state.db.clone();
            let settings = match AppSettings::load_read_only(&db) {
                Ok(settings) => settings,
                Err(e) => {
                    warn!("Update check: settings load failed: {e}");
                    continue;
                }
            };
            if !settings.auto_update_check_enabled {
                continue;
            }

            let now = chrono::Utc::now().timestamp();
            let last = db
                .get_setting(LAST_UPDATE_CHECK_AT_KEY)
                .ok()
                .flatten()
                .and_then(|raw| raw.trim().parse::<i64>().ok());
            if !check_is_due(now, last) {
                continue;
            }

            let result = match crate::async_runtime::spawn_blocking(super::check_for_updates).await
            {
                Ok(result) => result,
                Err(e) => {
                    warn!("Update check: task failed: {e}");
                    continue;
                }
            };
            // Recorded even when the request failed, so a machine offline for a
            // week does not retry every hour.
            if let Err(e) = db.set_setting(LAST_UPDATE_CHECK_AT_KEY, &now.to_string()) {
                warn!("Update check: could not record the check time: {e}");
            }
            if let Some(error) = &result.check_error {
                info!("Update check: {error}");
                continue;
            }
            let Some(latest) = result.latest_version.clone() else {
                continue;
            };
            if let Some(ReleaseStanding::NeedsNewerMacos { minimum }) = result.standing {
                info!(latest = %latest, %minimum, "Update check: this macOS is too old");
            }
            if result.standing != Some(ReleaseStanding::Available)
                || announced.as_deref() == Some(latest.as_str())
            {
                continue;
            }

            info!(latest = %latest, "Update check: newer release available");
            announced = Some(latest.clone());
            bridge::dispatch(NativeAction::UpdateAvailable {
                latest_version: latest,
                release_notes: result.release_notes,
                release_url: result.release_url,
            });
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{MIN_GAP_SECONDS, check_is_due};

        #[test]
        fn a_first_run_is_due() {
            assert!(check_is_due(1_000_000, None));
        }

        #[test]
        fn a_recent_check_is_not_due() {
            let now = 1_000_000;
            assert!(!check_is_due(now, Some(now - MIN_GAP_SECONDS + 1)));
            assert!(check_is_due(now, Some(now - MIN_GAP_SECONDS)));
        }

        /// A timestamp in the future means the clock moved, not that we checked
        /// tomorrow. Going quiet until it catches up would be worse.
        #[test]
        fn a_future_timestamp_still_checks() {
            let now = 1_000_000;
            assert!(check_is_due(now, Some(now + 86_400)));
        }
    }
}
