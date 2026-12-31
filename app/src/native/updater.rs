//! Native replacement for `tauri-plugin-updater` (SOU-191, AC7).
//!
//! Detection (`update_check::check_for_updates`) was already Tauri-free —
//! plain `reqwest` against the GitHub releases API. This module replaces the
//! other half: fetching the `updates.json` manifest the release workflow
//! publishes, downloading the `.app.tar.gz` it points at, verifying
//! its minisign signature against the same public key `tauri.conf.json`
//! already carries (`plugins.updater.pubkey`), and replacing the running app
//! bundle.
//!
//! Versions 0.14.0 to 0.24.0 read `latest.json` instead, and install what it
//! names without looking at the macOS it needs.
//!
//! The signature check is the one guard this module must never weaken: it
//! runs before a single byte of the downloaded archive touches disk as
//! anything other than an in-memory `Vec<u8>` under verification.

use std::path::{Path, PathBuf};

use minisign_verify::{PublicKey, Signature};
use serde::Deserialize;

use crate::platform::MacosVersion;
use crate::update_check::{ReleaseStanding, current_version, version_gt};

/// Base64 of the minisign public key *file* (comment line + key line), same
/// value as `tauri.conf.json`'s `plugins.updater.pubkey` — this is not the
/// bare key bytes, decoding it yields the two-line minisign key file text.
const PUBKEY_B64: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDRCNEIzOEFGNTQwMUM1RkIKUldUN3hRRlVyemhMUzBqLzZuSWpCY2RtYnM0djNQUHZvdkFGNWxNVFA1d1hUZllDUjFJK3NPZzMK";

pub(crate) const MANIFEST_URL: &str =
    "https://github.com/damione1/souffle/releases/latest/download/updates.json";

/// Only Apple Silicon macOS ships; this is the one platform
/// key the manifest needs to carry.
const PLATFORM: &str = "darwin-aarch64";

#[derive(Debug, Deserialize)]
pub(crate) struct Manifest {
    pub(crate) version: String,
    #[serde(default)]
    notes: Option<String>,
    minimum_system_version: MacosVersion,
    platforms: std::collections::HashMap<String, PlatformEntry>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PlatformEntry {
    signature: String,
    url: String,
}

pub struct ReadyUpdate {
    pub version: String,
    pub notes: Option<String>,
    pub bytes: Vec<u8>,
}

fn public_key() -> Result<PublicKey, String> {
    let decoded = base64_decode(PUBKEY_B64)?;
    let text = String::from_utf8(decoded).map_err(|e| format!("Public key is not UTF-8: {e}"))?;
    PublicKey::decode(&text).map_err(|e| format!("Invalid embedded public key: {e}"))
}

fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(s.trim())
        .map_err(|e| format!("Base64 decode failed: {e}"))
}

impl Manifest {
    pub(crate) fn standing(&self, installed: &str, system: MacosVersion) -> ReleaseStanding {
        standing(
            &self.version,
            self.minimum_system_version,
            installed,
            system,
        )
    }
}

/// What a version means for this Mac. The one rule for the manifest, before
/// anything is downloaded, and for the signed app, before it replaces the
/// installed one: a Mac refuses to open an app that needs a newer macOS, and
/// the installed one would be gone by then.
fn standing(
    version: &str,
    minimum: MacosVersion,
    installed: &str,
    system: MacosVersion,
) -> ReleaseStanding {
    if !version_gt(version, installed) {
        ReleaseStanding::UpToDate
    } else if system < minimum {
        ReleaseStanding::NeedsNewerMacos { minimum }
    } else {
        ReleaseStanding::Available
    }
}

fn require_available(version: &str, standing: ReleaseStanding) -> Result<(), String> {
    match standing {
        ReleaseStanding::Available => Ok(()),
        ReleaseStanding::UpToDate => Err(format!(
            "Soufflé {version} is not newer than the installed version"
        )),
        ReleaseStanding::NeedsNewerMacos { minimum } => Err(format!(
            "Soufflé {version} needs macOS {minimum} or later. The installed version stays"
        )),
    }
}

/// Fetch and parse `updates.json`. Does not download or verify the artifact
/// itself — that happens in [`download_and_verify`], kept separate so a
/// manifest fetch failure and a signature failure are distinguishable.
async fn fetch_manifest(
    client: &reqwest::Client,
    url: &str,
) -> Result<(Manifest, PlatformEntry), String> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Fetch update manifest: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Update manifest request returned HTTP {}",
            response.status()
        ));
    }
    let text = response
        .text()
        .await
        .map_err(|e| format!("Read update manifest: {e}"))?;
    parse_manifest(&text)
}

/// Parse `updates.json` and pick this platform's entry. Pure, so the exact
/// manifest a release publishes can be checked in a test.
pub(crate) fn parse_manifest(text: &str) -> Result<(Manifest, PlatformEntry), String> {
    let manifest: Manifest =
        serde_json::from_str(text).map_err(|e| format!("Parse update manifest: {e}"))?;
    let entry = manifest
        .platforms
        .get(PLATFORM)
        .ok_or_else(|| format!("Update manifest has no entry for {PLATFORM}"))?
        .clone_entry();
    Ok((manifest, entry))
}

impl PlatformEntry {
    fn clone_entry(&self) -> Self {
        Self {
            signature: self.signature.clone(),
            url: self.url.clone(),
        }
    }
}

/// Download the platform artifact and verify its minisign signature before
/// returning it. `on_progress(downloaded_bytes, total_bytes)` is called as
/// chunks arrive, mirroring `tauri_plugin_updater::Update::download`'s
/// callback shape closely enough that `commands/updater.rs` barely changes.
pub async fn download_and_verify(
    on_progress: impl Fn(u64, Option<u64>) + Send + 'static,
) -> Result<ReadyUpdate, String> {
    download_from(
        MANIFEST_URL,
        &current_version(),
        MacosVersion::running(),
        on_progress,
    )
    .await
}

async fn download_from(
    manifest_url: &str,
    installed: &str,
    system: MacosVersion,
    on_progress: impl Fn(u64, Option<u64>) + Send + 'static,
) -> Result<ReadyUpdate, String> {
    let client = reqwest::Client::builder()
        .user_agent(format!("souffle/{}", current_version()))
        .build()
        .map_err(|e| format!("HTTP client: {e}"))?;

    let (manifest, entry) = fetch_manifest(&client, manifest_url).await?;
    require_available(&manifest.version, manifest.standing(installed, system))?;

    let sig_text_bytes = base64_decode(&entry.signature)?;
    let sig_text = String::from_utf8(sig_text_bytes)
        .map_err(|e| format!("Update signature is not UTF-8: {e}"))?;
    let signature =
        Signature::decode(&sig_text).map_err(|e| format!("Invalid update signature: {e}"))?;

    let response = client
        .get(&entry.url)
        .send()
        .await
        .map_err(|e| format!("Download update: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Update download returned HTTP {}",
            response.status()
        ));
    }
    let total_bytes = response.content_length();

    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    use futures_util::StreamExt;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("Download update: {e}"))?;
        bytes.extend_from_slice(&chunk);
        on_progress(bytes.len() as u64, total_bytes);
    }

    let key = public_key()?;
    key.verify(&bytes, &signature, false)
        .map_err(|e| format!("Update signature verification failed: {e}"))?;

    Ok(ReadyUpdate {
        version: manifest.version,
        notes: manifest.notes,
        bytes,
    })
}

/// The `.app` bundle currently running, derived from the executable path
/// (`.../Foo.app/Contents/MacOS/exe` -> `.../Foo.app`).
pub(crate) fn running_bundle_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("Current executable path: {e}"))?;
    exe.ancestors()
        .find(|p| p.extension().is_some_and(|ext| ext == "app"))
        .map(Path::to_path_buf)
        .ok_or_else(|| "Not running from an .app bundle".to_string())
}

/// Extract the downloaded `.tar.gz` and replace the running bundle with the
/// extracted one. Does not relaunch: the caller shuts the engine down and
/// then calls [`relaunch_and_exit`], so a failure here leaves the running
/// app fully usable. Only reached after [`download_and_verify`] already
/// checked the signature, so `bytes` here is trusted.
pub fn install_bundle(bytes: &[u8]) -> Result<(), String> {
    replace_bundle(
        bytes,
        &running_bundle_path()?,
        &current_version(),
        MacosVersion::running(),
    )
}

fn replace_bundle(
    bytes: &[u8],
    bundle_path: &Path,
    installed: &str,
    system: MacosVersion,
) -> Result<(), String> {
    // macOS keeps the first Info.plist it reads at a path.
    let tmp_dir = std::env::temp_dir().join(format!("souffle-update-{}", uuid::Uuid::new_v4()));
    let result = extract_and_swap(bytes, bundle_path, &tmp_dir, installed, system);
    let _ = std::fs::remove_dir_all(&tmp_dir);
    result
}

fn extract_and_swap(
    bytes: &[u8],
    bundle_path: &Path,
    tmp_dir: &Path,
    installed: &str,
    system: MacosVersion,
) -> Result<(), String> {
    std::fs::create_dir_all(tmp_dir).map_err(|e| format!("Create temp extract dir: {e}"))?;
    let archive_path = tmp_dir.join("update.tar.gz");
    std::fs::write(&archive_path, bytes).map_err(|e| format!("Write downloaded archive: {e}"))?;

    let status = std::process::Command::new("/usr/bin/tar")
        .arg("-xzf")
        .arg(&archive_path)
        .arg("-C")
        .arg(tmp_dir)
        .status()
        .map_err(|e| format!("Run tar: {e}"))?;
    if !status.success() {
        return Err(format!("tar extraction failed with status {status}"));
    }

    let extracted_app = std::fs::read_dir(tmp_dir)
        .map_err(|e| format!("Read extracted archive dir: {e}"))?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "app"))
        .ok_or_else(|| "Downloaded archive contained no .app bundle".to_string())?;
    let (version, minimum) = version_and_minimum(&extracted_app)?;
    require_available(&version, standing(&version, minimum, installed, system))?;

    let backup_path = bundle_path.with_extension("app.update-backup");
    let _ = std::fs::remove_dir_all(&backup_path);
    std::fs::rename(bundle_path, &backup_path)
        .map_err(|e| format!("Move current app aside: {e}"))?;

    if let Err(e) = std::fs::rename(&extracted_app, bundle_path) {
        // Roll back: the app must not be left missing.
        let _ = std::fs::rename(&backup_path, bundle_path);
        return Err(format!("Install new app bundle: {e}"));
    }
    let _ = std::fs::remove_dir_all(&backup_path);
    Ok(())
}

/// What the `Info.plist` of an app says: its version, and the macOS it needs.
fn version_and_minimum(app: &Path) -> Result<(String, MacosVersion), String> {
    use objc2_foundation::{NSBundle, NSString};
    let bundle = NSBundle::bundleWithPath(&NSString::from_str(&app.to_string_lossy()))
        .ok_or_else(|| "The downloaded app cannot be read".to_string())?;
    let read = |key: &str| {
        bundle
            .objectForInfoDictionaryKey(&NSString::from_str(key))
            .and_then(|value| value.downcast::<NSString>().ok())
            .map(|value| value.to_string())
            .ok_or_else(|| format!("The downloaded app has no {key}"))
    };
    Ok((
        read("CFBundleShortVersionString")?,
        read("LSMinimumSystemVersion")?.parse()?,
    ))
}

/// Reopen the (already replaced) bundle once this process is gone, then
/// exit. Opening it before exiting would race this instance: Launch Services
/// can just reactivate the still-running process, or the new one finds the
/// single-instance lock held and quits, leaving no Soufflé running at all
/// (see `relaunch.rs`). If the relaunch cannot even be scheduled the process
/// still exits: the new bundle is on disk and the old code must stop, so the
/// user reopening Soufflé lands on the update.
pub fn relaunch_and_exit() -> ! {
    if let Err(e) = super::relaunch::relaunch_after_exit() {
        tracing::warn!("Relaunch after update could not be scheduled: {e}");
    }
    std::process::exit(0);
}

/// Read-only helper for tests: whether a byte slice matches an embedded
/// (well-formed but not necessarily trusted-for-this-data) signature.
#[cfg(test)]
fn verify_for_test(bytes: &[u8], sig_file_text: &str, pubkey_file_text: &str) -> bool {
    let Ok(pk) = PublicKey::decode(pubkey_file_text) else {
        return false;
    };
    let Ok(sig) = Signature::decode(sig_file_text) else {
        return false;
    };
    pk.verify(bytes, &sig, false).is_ok()
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    /// What `scripts/update_manifests.py` writes (signature shortened), with
    /// its extra `pub_date` field and multi-line notes.
    const PUBLISHED_MANIFEST: &str = r#"{
      "version": "0.25.0",
      "notes": "Soufflé 0.25.0\n\nWhat changes",
      "pub_date": "2026-10-01T17:36:10Z",
      "platforms": {
        "darwin-aarch64": {
          "signature": "dW50cnVzdGVkIGNvbW1lbnQ6",
          "url": "https://github.com/damione1/souffle/releases/download/v0.25.0/Souffle.app.tar.gz"
        }
      },
      "minimum_system_version": "13.0"
    }"#;

    /// The version that still opens on macOS 13, and the next one, which
    /// needs macOS 15.
    const BEFORE: &str = "0.25.0";
    const AFTER: &str = "0.26.0";

    fn macos(version: &str) -> MacosVersion {
        version.parse().unwrap()
    }

    fn manifest_for(version: &str, minimum: &str, url: &str) -> String {
        serde_json::json!({
            "version": version,
            "platforms": { PLATFORM: { "signature": "", "url": url } },
            "minimum_system_version": minimum,
        })
        .to_string()
    }

    #[test]
    fn the_published_manifest_shape_parses() {
        let (manifest, entry) = parse_manifest(PUBLISHED_MANIFEST).unwrap();
        assert_eq!(manifest.version, "0.25.0");
        assert!(manifest.notes.unwrap().contains("What changes"));
        assert_eq!(manifest.minimum_system_version, macos("13.0"));
        assert_eq!(entry.signature, "dW50cnVzdGVkIGNvbW1lbnQ6");
        assert!(entry.url.ends_with("/v0.25.0/Souffle.app.tar.gz"));
    }

    #[test]
    fn a_manifest_that_does_not_say_which_macos_it_needs_is_an_error() {
        let missing = PUBLISHED_MANIFEST.replace("minimum_system_version", "minimum");
        let err = parse_manifest(&missing).unwrap_err();
        assert!(err.contains("minimum_system_version"), "{err}");
        let unreadable = PUBLISHED_MANIFEST.replace("13.0", "Sequoia");
        let err = parse_manifest(&unreadable).unwrap_err();
        assert!(err.contains("Sequoia"), "{err}");
    }

    #[test]
    fn only_a_mac_that_can_open_the_new_version_is_offered_it() {
        let (manifest, _) = parse_manifest(&manifest_for(AFTER, "15.0", "")).unwrap();
        for system in ["13.0", "13.7.8", "14.8.3"] {
            assert_eq!(
                manifest.standing(BEFORE, macos(system)),
                ReleaseStanding::NeedsNewerMacos {
                    minimum: macos("15.0")
                },
                "{system}"
            );
        }
        for system in ["15.0", "15.8.3", "26.2", "27.0"] {
            assert_eq!(
                manifest.standing(BEFORE, macos(system)),
                ReleaseStanding::Available,
                "{system}"
            );
        }
    }

    #[test]
    fn an_older_or_equal_version_is_never_an_update() {
        let (manifest, _) = parse_manifest(&manifest_for(BEFORE, "13.0", "")).unwrap();
        for installed in [BEFORE, AFTER, "1.0.0"] {
            assert_eq!(
                manifest.standing(installed, macos("15.0")),
                ReleaseStanding::UpToDate,
                "{installed}"
            );
        }
    }

    /// Answers `/updates.json` with `manifest` and `/app` with bytes that no
    /// key signed, and tells which paths were asked.
    fn serve(status: &str, manifest: impl Fn(&str) -> String) -> (String, mpsc::Receiver<String>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let manifest = manifest(&format!("{base}/app"));
        let status = status.to_string();
        let (asked, paths) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let request: Vec<String> = BufReader::new(&stream)
                    .lines()
                    .map(Result::unwrap)
                    .take_while(|line| !line.is_empty())
                    .collect();
                let path = request[0].split(' ').nth(1).unwrap().to_string();
                let (status, body) = match path.as_str() {
                    "/updates.json" => (status.as_str(), manifest.as_str()),
                    _ => ("200 OK", "unsigned"),
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                let _ = asked.send(path);
            }
        });
        (format!("{base}/updates.json"), paths)
    }

    async fn download_error(
        status: &str,
        system: &str,
        manifest: impl Fn(&str) -> String,
    ) -> (String, Vec<String>) {
        let (url, paths) = serve(status, manifest);
        let error = download_from(&url, BEFORE, macos(system), |_, _| {})
            .await
            .err()
            .expect("nothing here is signed");
        (error, paths.try_iter().collect())
    }

    #[tokio::test]
    async fn nothing_is_downloaded_for_a_mac_that_could_not_open_it() {
        for system in ["13.7.8", "14.8.3"] {
            let (error, asked) =
                download_error("200 OK", system, |url| manifest_for(AFTER, "15.0", url)).await;
            assert!(error.contains("needs macOS 15 or later"), "{error}");
            assert_eq!(asked, ["/updates.json"]);
        }
        let (error, asked) =
            download_error("200 OK", "15.0", |url| manifest_for(AFTER, "15.0", url)).await;
        assert!(error.contains("signature"), "{error}");
        assert_eq!(asked, ["/updates.json"], "the signature is read first");
    }

    #[tokio::test]
    async fn nothing_is_downloaded_without_a_newer_version_in_a_readable_manifest() {
        let (error, asked) =
            download_error("200 OK", "15.0", |url| manifest_for(BEFORE, "13.0", url)).await;
        assert!(error.contains("not newer"), "{error}");
        assert_eq!(asked, ["/updates.json"]);
        let (error, asked) =
            download_error("404 Not Found", "15.0", |_| "Not Found".to_string()).await;
        assert!(error.contains("404"), "{error}");
        assert_eq!(asked, ["/updates.json"]);
        for malformed in ["", "<html>", "{}", r#"{"version":"0.26.0"}"#] {
            let (error, asked) = download_error("200 OK", "15.0", |_| malformed.to_string()).await;
            assert!(error.contains("Parse update manifest"), "{error}");
            assert_eq!(asked, ["/updates.json"]);
        }
    }

    #[test]
    fn a_manifest_without_this_platform_is_an_error() {
        let text = r#"{"version":"1.0.0","minimum_system_version":"13.0","platforms":{"linux-x86_64":{"signature":"x","url":"y"}}}"#;
        let err = parse_manifest(text).unwrap_err();
        assert!(err.contains(PLATFORM), "{err}");
    }

    fn write_fake_app(dir: &Path, name: &str, marker: &str) -> PathBuf {
        let app = dir.join(name);
        std::fs::create_dir_all(app.join("Contents")).unwrap();
        std::fs::write(app.join("Contents/marker"), marker).unwrap();
        app
    }

    fn write_info_plist(app: &Path, keys: &[(&str, &str)]) {
        let keys: String = keys
            .iter()
            .map(|(key, value)| format!("<key>{key}</key><string>{value}</string>"))
            .collect();
        std::fs::write(
            app.join("Contents/Info.plist"),
            format!(r#"<plist version="1.0"><dict>{keys}</dict></plist>"#),
        )
        .unwrap();
    }

    fn tar_gz_of(dir: &Path, entry: &str) -> Vec<u8> {
        let archive = dir.join("archive.tar.gz");
        let status = std::process::Command::new("/usr/bin/tar")
            .arg("-C")
            .arg(dir)
            .arg("-czf")
            .arg(&archive)
            .arg(entry)
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::read(archive).unwrap()
    }

    #[test]
    fn extract_and_swap_replaces_the_bundle_with_the_archived_app() {
        let src = tempfile::tempdir().unwrap();
        let new = write_fake_app(src.path(), "Soufflé.app", "new");
        write_info_plist(
            &new,
            &[
                ("CFBundleShortVersionString", AFTER),
                ("LSMinimumSystemVersion", "15.0"),
            ],
        );
        let bytes = tar_gz_of(src.path(), "Soufflé.app");

        let install = tempfile::tempdir().unwrap();
        let bundle = write_fake_app(install.path(), "Soufflé.app", "old");
        let staging = install.path().join("staging");

        extract_and_swap(&bytes, &bundle, &staging, BEFORE, macos("15.0")).unwrap();

        let marker = std::fs::read_to_string(bundle.join("Contents/marker")).unwrap();
        assert_eq!(marker, "new");
        assert!(!bundle.with_extension("app.update-backup").exists());
    }

    #[test]
    fn extract_and_swap_leaves_the_bundle_alone_when_the_archive_has_no_app() {
        let src = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(src.path().join("not-an-app")).unwrap();
        let bytes = tar_gz_of(src.path(), "not-an-app");

        let install = tempfile::tempdir().unwrap();
        let bundle = write_fake_app(install.path(), "Soufflé.app", "old");
        let staging = install.path().join("staging");

        let err = extract_and_swap(&bytes, &bundle, &staging, BEFORE, macos("15.0")).unwrap_err();
        assert!(err.contains("no .app bundle"), "{err}");
        let marker = std::fs::read_to_string(bundle.join("Contents/marker")).unwrap();
        assert_eq!(marker, "old");
    }

    /// The manifest is not signed, the app is: what it says about itself wins.
    #[test]
    fn extract_and_swap_keeps_the_installed_app_when_the_new_one_could_not_open() {
        let version = |version| ("CFBundleShortVersionString", version);
        let minimum = |minimum| ("LSMinimumSystemVersion", minimum);
        for (info, system, refusal) in [
            (vec![version(AFTER), minimum("15.0")], "13.7.8", "macOS 15"),
            (vec![version(AFTER), minimum("15.0")], "14.8.3", "macOS 15"),
            (
                vec![version("0.24.0"), minimum("13.0")],
                "15.0",
                "not newer",
            ),
            (vec![version(AFTER)], "15.0", "LSMinimumSystemVersion"),
        ] {
            let src = tempfile::tempdir().unwrap();
            write_info_plist(&write_fake_app(src.path(), "Soufflé.app", "new"), &info);
            let bytes = tar_gz_of(src.path(), "Soufflé.app");

            let install = tempfile::tempdir().unwrap();
            let bundle = write_fake_app(install.path(), "Soufflé.app", "old");
            let staging = install.path().join("staging");

            let err =
                extract_and_swap(&bytes, &bundle, &staging, BEFORE, macos(system)).unwrap_err();
            assert!(err.contains(refusal), "{err}");
            let marker = std::fs::read_to_string(bundle.join("Contents/marker")).unwrap();
            assert_eq!(marker, "old");
            assert!(!bundle.with_extension("app.update-backup").exists());
        }
    }

    fn archive_of(version: &str, minimum: &str) -> Vec<u8> {
        let src = tempfile::tempdir().unwrap();
        write_info_plist(
            &write_fake_app(src.path(), "Soufflé.app", version),
            &[
                ("CFBundleShortVersionString", version),
                ("LSMinimumSystemVersion", minimum),
            ],
        );
        tar_gz_of(src.path(), "Soufflé.app")
    }

    #[test]
    fn an_older_app_is_refused_after_an_attempt_the_disk_refused() {
        let install = tempfile::tempdir().unwrap();
        let bundle = write_fake_app(install.path(), "Soufflé.app", AFTER);
        let nowhere = install.path().join("nowhere/Soufflé.app");
        let system = macos("15.0");

        let err =
            replace_bundle(&archive_of("0.31.0", "13.0"), &nowhere, AFTER, system).unwrap_err();
        assert!(err.contains("Move current app aside"), "{err}");

        let err = replace_bundle(&archive_of(BEFORE, "13.0"), &bundle, AFTER, system).unwrap_err();
        assert!(err.contains("not newer"), "{err}");
        let marker = std::fs::read_to_string(bundle.join("Contents/marker")).unwrap();
        assert_eq!(marker, AFTER);
    }

    #[test]
    fn a_good_update_is_installed_after_one_that_was_refused() {
        let install = tempfile::tempdir().unwrap();
        let bundle = write_fake_app(install.path(), "Soufflé.app", BEFORE);
        let system = macos("14.8.3");

        let err =
            replace_bundle(&archive_of("0.31.0", "15.0"), &bundle, BEFORE, system).unwrap_err();
        assert!(err.contains("macOS 15"), "{err}");

        replace_bundle(&archive_of(AFTER, "13.0"), &bundle, BEFORE, system).unwrap();
        let marker = std::fs::read_to_string(bundle.join("Contents/marker")).unwrap();
        assert_eq!(marker, AFTER);
    }

    #[test]
    fn embedded_pubkey_decodes() {
        public_key().expect("the pubkey baked into this module must be well-formed");
    }

    #[test]
    fn a_tampered_payload_fails_verification_even_with_a_valid_looking_signature() {
        // Not a real signature for `bytes` - just proves garbage input is
        // rejected rather than silently accepted.
        assert!(!verify_for_test(
            b"payload",
            "untrusted comment: not a real signature\nAA==\n",
            "untrusted comment: not a real key\nAA==\n"
        ));
    }
}
