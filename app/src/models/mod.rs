pub mod compression;
pub mod download;

use std::path::{Path, PathBuf};

use crate::engine::{
    ModelAssetSource, ModelLocation, TranscriptionProfile, resolve_model_assets,
    resolve_transcription_artifact,
};

pub use download::{DownloadProgress, DownloadStatus};

/// Checks whether the full set of required files for a given transcription profile
/// exists in the expected model directory. If the profile references a legacy layout,
/// files are automatically migrated to the new layout before checking.
pub fn model_exists(profile: &TranscriptionProfile) -> bool {
    match resolve_model_assets(profile) {
        Ok(ModelAssetSource::SystemSpeech { locale }) => {
            let status = crate::engine::apple_speech::status();
            return status.is_installed_for(&locale);
        }
        Ok(ModelAssetSource::Files { .. }) => {}
        Err(_) => return false,
    }
    if ensure_model_layout(profile).is_err() {
        return false;
    }

    let Ok(artifact) = resolve_transcription_artifact(profile) else {
        return false;
    };

    download::model_exists(
        &model_dir(profile),
        &artifact.required_files,
        artifact.download_size_bytes,
    )
}

pub fn model_location(profile: &TranscriptionProfile) -> Result<ModelLocation, String> {
    match resolve_model_assets(profile)? {
        ModelAssetSource::Files { .. } => Ok(ModelLocation::Files(model_dir(profile))),
        ModelAssetSource::SystemSpeech { locale } => Ok(ModelLocation::SystemSpeech { locale }),
    }
}

pub fn can_delete_model_files(profile: &TranscriptionProfile) -> bool {
    match resolve_model_assets(profile) {
        Ok(ModelAssetSource::Files { .. }) => true,
        Ok(ModelAssetSource::SystemSpeech { .. }) | Err(_) => false,
    }
}

/// Returns the fully qualified local filesystem path where the model for a
/// specific transcription profile is (or will be) stored.
pub fn model_dir(profile: &TranscriptionProfile) -> PathBuf {
    crate::constants::app_data_dir()
        .join("models")
        .join(&profile.engine_id)
        .join(&profile.model_id)
        .join(&profile.backend_id)
}

/// Downloads all required files for a given transcription profile. Progress
/// is reported back via the provided `progress_callback`. Layout migration
/// is automatically performed beforehand if needed.
pub fn download_model(
    profile: &TranscriptionProfile,
    progress_callback: impl Fn(DownloadProgress),
) -> Result<(), String> {
    match resolve_model_assets(profile)? {
        ModelAssetSource::SystemSpeech { locale } => {
            progress_callback(DownloadProgress {
                file: "AssetInventory".into(),
                downloaded_bytes: 0,
                total_bytes: None,
                completed_files: 0,
                total_files: 1,
                status: DownloadStatus::Starting,
            });
            return crate::engine::apple_speech::install(&locale);
        }
        ModelAssetSource::Files { .. } => {}
    }
    ensure_model_layout(profile)?;
    let artifact = resolve_transcription_artifact(profile)?;
    let model_dir = model_dir(profile);
    download::download_model(&artifact, &model_dir, progress_callback)
}

fn ensure_model_layout(profile: &TranscriptionProfile) -> Result<(), String> {
    ensure_layout(&model_dir(profile), legacy_model_dir(profile).as_deref())
}

/// Relocate unless `target` already exists *outside* the legacy dir.
/// An existing nested target (`legacy/candle`) still needs files lifted
/// out of `legacy`, otherwise `model_exists` sees an incomplete child.
fn ensure_layout(target_dir: &Path, legacy_dir: Option<&Path>) -> Result<(), String> {
    if target_dir.exists() && !legacy_dir.is_some_and(|legacy| target_dir.starts_with(legacy)) {
        return Ok(());
    }

    let Some(legacy_dir) = legacy_dir else {
        return Ok(());
    };
    if !legacy_dir.exists() {
        return Ok(());
    }

    relocate_model_directory(legacy_dir, target_dir)
}

/// Move a legacy model directory to `target`.
///
/// Kyutai's candle layout is `…/stt-1b-en_fr/candle`, i.e. a *child* of the
/// legacy dir `…/stt-1b-en_fr`. `rename(legacy, legacy/candle)` is EINVAL, and
/// a naive recursive copy then copies the target into itself
/// (`candle/candle/…`). Never rename or recurse a directory into its own
/// descendant — lift files instead.
fn relocate_model_directory(source: &Path, target: &Path) -> Result<(), String> {
    if source == target {
        return Ok(());
    }

    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create model parent directory: {e}"))?;
    }

    if target.starts_with(source) {
        return copy_directory_contents(source, target);
    }

    match std::fs::rename(source, target) {
        Ok(()) => Ok(()),
        Err(_) => copy_directory_contents(source, target),
    }
}

fn legacy_model_dir(profile: &TranscriptionProfile) -> Option<PathBuf> {
    if profile.engine_id == crate::engine::KYUTAI_ENGINE_ID
        && profile.model_id == crate::engine::KYUTAI_MODEL_ID
        && profile.backend_id == crate::engine::CANDLE_BACKEND_ID
    {
        return Some(
            crate::constants::app_data_dir()
                .join("models")
                .join(&profile.engine_id)
                .join(&profile.model_id),
        );
    }

    None
}

fn copy_directory_contents(source: &Path, target: &Path) -> Result<(), String> {
    if source == target {
        return Ok(());
    }

    std::fs::create_dir_all(target).map_err(|e| format!("Failed to create target dir: {e}"))?;

    for entry in std::fs::read_dir(source).map_err(|e| format!("Failed to read source dir: {e}"))? {
        let entry = entry.map_err(|e| format!("Failed to read source entry: {e}"))?;
        let entry_type = entry
            .file_type()
            .map_err(|e| format!("Failed to inspect source entry type: {e}"))?;
        let source_path = entry.path();

        // Target may be a child of source (legacy Kyutai → `…/candle`).
        // Creating `target` first would otherwise make `read_dir` see it and
        // recurse `candle/candle/…` without bound.
        if source_path == target || source_path.starts_with(target) {
            continue;
        }

        let target_path = target.join(entry.file_name());

        if entry_type.is_dir() {
            copy_directory_contents(&source_path, &target_path)?;
            continue;
        }

        match std::fs::rename(&source_path, &target_path) {
            Ok(()) => {}
            Err(_) => {
                std::fs::copy(&source_path, &target_path).map_err(|e| {
                    format!("Failed to copy model file '{}': {e}", source_path.display())
                })?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    fn count_files(dir: &Path) -> usize {
        if !dir.is_dir() {
            return usize::from(dir.is_file());
        }
        let mut n = 0;
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                n += count_files(&path);
            } else {
                n += 1;
            }
        }
        n
    }

    fn max_candle_depth(dir: &Path) -> usize {
        let mut depth = 0;
        let mut cursor = dir.to_path_buf();
        while cursor.join("candle").is_dir() {
            depth += 1;
            cursor = cursor.join("candle");
        }
        depth
    }

    #[test]
    fn relocate_into_own_child_does_not_nest_candle() {
        let tmp = TempDir::new().unwrap();
        let legacy = tmp.path().join("kyutai").join("stt-1b-en_fr");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("config.json"), "{\"dim\":1}").unwrap();
        fs::write(legacy.join("model.safetensors"), b"weights").unwrap();
        // Pre-existing child — the layout that made the old copy explode.
        fs::create_dir_all(legacy.join("candle")).unwrap();
        fs::write(legacy.join("candle").join("already.txt"), "keep").unwrap();

        let target = legacy.join("candle");
        relocate_model_directory(&legacy, &target).unwrap();

        assert!(target.join("config.json").is_file());
        assert!(target.join("model.safetensors").is_file());
        assert!(target.join("already.txt").is_file());
        assert!(!target.join("candle").exists(), "nested candle/candle");
        assert_eq!(max_candle_depth(&legacy), 1);
        assert!(
            count_files(tmp.path()) <= 4,
            "unbounded copy: {} files",
            count_files(tmp.path())
        );
    }

    #[test]
    fn relocate_creates_child_target_without_recursing() {
        let tmp = TempDir::new().unwrap();
        let legacy = tmp.path().join("stt-1b-en_fr");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("config.json"), "{}").unwrap();
        fs::write(legacy.join("model.safetensors"), b"w").unwrap();

        let target = legacy.join("candle");
        relocate_model_directory(&legacy, &target).unwrap();

        assert!(target.join("config.json").is_file());
        assert!(target.join("model.safetensors").is_file());
        assert!(!target.join("candle").exists());
        assert_eq!(count_files(&target), 2);
    }

    #[test]
    fn nested_target_still_lifts_legacy_files() {
        let tmp = TempDir::new().unwrap();
        let legacy = tmp.path().join("kyutai").join("stt-1b-en_fr");
        let target = legacy.join("candle");
        fs::create_dir_all(&target).unwrap();
        fs::write(legacy.join("config.json"), "{}").unwrap();
        fs::write(legacy.join("model.safetensors"), b"w").unwrap();

        ensure_layout(&target, Some(&legacy)).unwrap();

        assert!(target.join("config.json").is_file());
        assert!(target.join("model.safetensors").is_file());
        assert!(!target.join("candle").exists());
    }

    #[test]
    fn existing_target_outside_legacy_is_left_alone() {
        let tmp = TempDir::new().unwrap();
        let legacy = tmp.path().join("legacy");
        let target = tmp.path().join("models").join("candle");
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(legacy.join("config.json"), "legacy").unwrap();
        fs::write(target.join("config.json"), "target").unwrap();

        ensure_layout(&target, Some(&legacy)).unwrap();

        assert_eq!(
            fs::read_to_string(target.join("config.json")).unwrap(),
            "target"
        );
        assert!(legacy.join("config.json").is_file());
    }

    // SOU-409 AC1, AC2, AC4: deleting a model removes its whole directory.
    #[test]
    fn whisper_models_do_not_share_a_directory() {
        use crate::engine::{
            WHISPER_ENGINE_ID, WHISPER_MODEL_TURBO_ID, WHISPER_MODEL_TURBO_Q5_ID,
            resolve_transcription_profile,
        };
        let dir = |model| {
            model_dir(
                &resolve_transcription_profile(Some(WHISPER_ENGINE_ID), Some(model), None).unwrap(),
            )
        };
        let turbo = dir(WHISPER_MODEL_TURBO_ID);
        let q5 = dir(WHISPER_MODEL_TURBO_Q5_ID);
        assert!(turbo.ends_with("models/whisper/turbo/whisper-rs"));
        assert!(q5.ends_with("models/whisper/turbo-q5/whisper-rs"));
        assert!(!q5.starts_with(&turbo) && !turbo.starts_with(&q5));
    }

    // SOU-425 AC1, AC3: both models have files of the same names.
    #[test]
    fn parakeet_models_do_not_share_a_directory() {
        use crate::engine::{
            PARAKEET_ENGINE_ID, PARAKEET_MODEL_TDT_06B_V3_ID, PARAKEET_MODEL_ULTRA_ID,
            resolve_transcription_profile,
        };
        let dir = |model| {
            model_dir(
                &resolve_transcription_profile(Some(PARAKEET_ENGINE_ID), Some(model), None)
                    .unwrap(),
            )
        };
        let ultra = dir(PARAKEET_MODEL_ULTRA_ID);
        let v3 = dir(PARAKEET_MODEL_TDT_06B_V3_ID);
        assert!(ultra.ends_with("models/parakeet/parakeet-ultra/onnx-ort"));
        assert!(v3.ends_with("models/parakeet/parakeet-tdt-0.6b-v3/onnx-ort"));
        assert!(!ultra.starts_with(&v3) && !v3.starts_with(&ultra));
    }

    #[test]
    fn relocate_same_path_is_noop() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("model");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.json"), "{}").unwrap();
        relocate_model_directory(&dir, &dir).unwrap();
        assert!(dir.join("config.json").is_file());
        assert_eq!(count_files(&dir), 1);
    }
}
