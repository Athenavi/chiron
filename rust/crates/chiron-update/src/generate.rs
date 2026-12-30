//! Build the unsigned manifest payload from the exact staged release tree.

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::UpdateError;
use crate::hash::sha256_file;
use crate::manifest::{
    APP_ID, AssetRef, DeltaRef, FileEntry, MANIFEST_KIND, MANIFEST_SCHEMA, Manifest,
    STABLE_CHANNEL, validate_relative_path,
};

pub fn collect_files(stage_dir: &Path) -> Result<Vec<FileEntry>, UpdateError> {
    let mut files = Vec::new();
    walk(stage_dir, stage_dir, &mut files)?;
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(files)
}

fn walk(root: &Path, dir: &Path, files: &mut Vec<FileEntry>) -> Result<(), UpdateError> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            return Err(UpdateError::UnsafePath(format!(
                "symlink is not allowed in the release tree: {}",
                entry.path().display()
            )));
        }
        if file_type.is_dir() {
            walk(root, &entry.path(), files)?;
            continue;
        }
        if !file_type.is_file() {
            return Err(UpdateError::UnsafePath(format!(
                "non-regular file in release tree: {}",
                entry.path().display()
            )));
        }
        let relative = entry
            .path()
            .strip_prefix(root)
            .map_err(|_| UpdateError::UnsafePath(entry.path().display().to_string()))?
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        validate_relative_path(&relative)?;
        let (size, sha256) = sha256_file(&entry.path())?;
        if size == 0 {
            return Err(UpdateError::Manifest(format!(
                "empty release file is not supported: {relative}"
            )));
        }
        files.push(FileEntry {
            path: relative,
            size,
            sha256,
        });
    }
    Ok(())
}

pub fn asset_ref(asset_name: &str, path: &Path) -> Result<AssetRef, UpdateError> {
    let (size, sha256) = sha256_file(path)?;
    Ok(AssetRef {
        asset: asset_name.to_owned(),
        size,
        sha256,
    })
}

#[derive(Debug, Clone)]
pub struct AssetInput {
    pub asset: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct DeltaInput {
    pub base_version: String,
    pub base_tree_sha256: String,
    pub algorithm: String,
    pub asset: String,
    pub path: PathBuf,
}

pub struct ManifestInput {
    pub version: String,
    pub stage_dir: PathBuf,
    pub full: AssetInput,
    pub installer: Option<AssetInput>,
    pub deltas: Vec<DeltaInput>,
    pub min_updater_version: Option<String>,
    pub published_at: Option<String>,
    pub notes: Option<String>,
    pub requires_installer: bool,
}

pub fn build_manifest(input: ManifestInput) -> Result<Manifest, UpdateError> {
    let files = collect_files(&input.stage_dir)?;
    let full = asset_ref(&input.full.asset, &input.full.path)?;
    let installer = input
        .installer
        .as_ref()
        .map(|asset| asset_ref(&asset.asset, &asset.path))
        .transpose()?;
    let mut deltas = Vec::with_capacity(input.deltas.len());
    for delta in input.deltas {
        let asset = asset_ref(&delta.asset, &delta.path)?;
        deltas.push(DeltaRef {
            base_version: delta.base_version,
            base_tree_sha256: delta.base_tree_sha256,
            algorithm: delta.algorithm,
            asset: asset.asset,
            size: asset.size,
            sha256: asset.sha256,
        });
    }
    let manifest = Manifest {
        schema: MANIFEST_SCHEMA,
        kind: MANIFEST_KIND.to_owned(),
        app: APP_ID.to_owned(),
        channel: STABLE_CHANNEL.to_owned(),
        tag: format!("V{}", input.version),
        version: input.version,
        published_at: input.published_at,
        min_updater_version: input.min_updater_version,
        files,
        full,
        deltas,
        installer,
        requires_installer: input.requires_installer,
        notes: input.notes,
    };
    manifest.validate()?;
    Ok(manifest)
}

pub fn manifest_payload_bytes(manifest: &Manifest) -> Result<Vec<u8>, UpdateError> {
    manifest.validate()?;
    Ok(serde_json::to_vec_pretty(manifest)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::sha256_hex;

    #[test]
    fn manifest_lists_every_staged_file_and_assets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stage = dir.path().join("stage");
        fs::create_dir_all(stage.join("resources")).unwrap();
        fs::write(stage.join("chiron-desktop.exe"), b"desktop").unwrap();
        fs::write(stage.join("resources/data.bin"), b"data").unwrap();
        let full = dir.path().join("payload.zip");
        fs::write(&full, b"payload-bytes").unwrap();
        let installer = dir.path().join("setup.exe");
        fs::write(&installer, b"setup-bytes").unwrap();
        let manifest = build_manifest(ManifestInput {
            version: "2.270101.1".to_owned(),
            stage_dir: stage,
            full: AssetInput {
                asset: "chiron-desktop-2.270101.1-win-x64-payload.zip".to_owned(),
                path: full,
            },
            installer: Some(AssetInput {
                asset: "chiron-desktop-2.270101.1-win-x64-setup.exe".to_owned(),
                path: installer,
            }),
            deltas: vec![],
            min_updater_version: Some("2.270101.1".to_owned()),
            published_at: None,
            notes: Some("first release".to_owned()),
            requires_installer: false,
        })
        .expect("manifest");
        assert_eq!(manifest.version, "2.270101.1");
        assert_eq!(manifest.tag, "V2.270101.1");
        assert_eq!(manifest.files.len(), 2);
        assert_eq!(manifest.files[0].path, "chiron-desktop.exe");
        assert_eq!(manifest.files[1].path, "resources/data.bin");
        assert_eq!(manifest.full.sha256, sha256_hex(b"payload-bytes"));
        let payload = manifest_payload_bytes(&manifest).unwrap();
        let decoded: Manifest = serde_json::from_slice(&payload).unwrap();
        assert_eq!(decoded, manifest);
    }

    #[test]
    fn symlinks_are_rejected_in_the_release_tree() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stage = dir.path().join("stage");
        fs::create_dir_all(&stage).unwrap();
        fs::write(stage.join("real.txt"), b"real").unwrap();
        #[cfg(windows)]
        {
            // Creating symlinks on Windows may require privileges; skip if the
            // test user cannot create one.
            if std::os::windows::fs::symlink_file(stage.join("real.txt"), stage.join("link.txt"))
                .is_err()
            {
                return;
            }
        }
        #[cfg(not(windows))]
        std::os::unix::fs::symlink(stage.join("real.txt"), stage.join("link.txt")).unwrap();
        assert!(matches!(
            collect_files(&stage),
            Err(UpdateError::UnsafePath(_))
        ));
    }
}
