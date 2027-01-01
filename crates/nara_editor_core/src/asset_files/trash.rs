use std::{
    fs::File,
    io::{Seek, Write},
    time::{SystemTime, UNIX_EPOCH},
};

use nara_core::{
    ProjectWorkspaceLayout,
    fs::journal::{hash_file, remove_empty_directory},
    identity::try_uuid_v7,
};
use serde::{Deserialize, Serialize};

use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrashedAsset {
    pub key: String,
    pub path: String,
    pub has_meta: bool,
}

fn lock_trash(project: &Path) -> io::Result<File> {
    let local = SafeDir::open_root(project)?
        .ensure_durable_nested_dir(ProjectWorkspaceLayout::LOCAL_COMPONENTS)?;
    let lock = local.lock_file("trash.lock")?;
    lock.try_lock().map_err(io::Error::from)?;
    Ok(lock)
}

fn bin(project: &Path) -> io::Result<SafeDir> {
    SafeDir::open_root(project)?.ensure_durable_nested_dir(ProjectWorkspaceLayout::TRASH_COMPONENTS)
}

fn backup(dir: &SafeDir, name: &str, mut input: File) -> io::Result<[u8; 32]> {
    let mut staged = dir.stage_file(false)?;
    io::copy(&mut input, staged.file())?;
    staged.file().sync_all()?;
    staged.file().rewind()?;
    let digest = hash_file(staged.file())?;
    staged.publish(name, false)?;
    Ok(digest.into())
}

fn discard(project: &Path, trash: &SafeDir, dir: SafeDir, key: &str) -> io::Result<()> {
    // Unpublish first so an interrupted cleanup never advertises a partial backup.
    if let Some(file) = optional(dir.open_publish_file("manifest.ron"))? {
        file.remove()?;
        dir.sync_entries()?;
    }
    for name in ["asset.meta", "asset"] {
        if let Some(file) = optional(dir.open_publish_file(name))? {
            file.remove()?;
        }
    }
    dir.sync_entries()?;
    drop(dir);
    remove_empty_directory(
        trash,
        key,
        &ProjectWorkspaceLayout::new(project).trash_dir().join(key),
    )
}

fn has_pending_tx_journals(project: &Path) -> io::Result<bool> {
    let Some(mut tx_dir) = optional(
        SafeDir::open_root(project)?.open_nested_dir(ProjectWorkspaceLayout::TX_COMPONENTS),
    )?
    else {
        return Ok(false);
    };
    Ok(tx_dir
        .read_dir()?
        .iter()
        .any(|entry| entry.name.to_string_lossy().ends_with(".journal")))
}

fn file_matches_digest(
    tx: &AuthoringTransaction,
    rel_path: &str,
    expected: [u8; 32],
) -> Result<bool, TxError> {
    let Some(mut file) = tx.open_input(rel_path)? else {
        return Ok(false);
    };
    let actual: [u8; 32] = hash_file(&mut file)?.into();
    Ok(actual == expected)
}

fn originals_intact_without_pending_tx(
    project: &Path,
    src: &str,
    asset_digest: [u8; 32],
    sidecar: Option<(&str, [u8; 32])>,
) -> bool {
    if !matches!(has_pending_tx_journals(project), Ok(false)) {
        return false;
    }
    let Ok(tx) = AuthoringTransaction::new(project) else {
        return false;
    };
    if !matches!(file_matches_digest(&tx, src, asset_digest), Ok(true)) {
        return false;
    }
    if let Some((sidecar_path, expected)) = sidecar
        && !matches!(file_matches_digest(&tx, sidecar_path, expected), Ok(true))
    {
        return false;
    }
    true
}

pub fn delete_project_asset(
    project: &Path,
    path: &str,
    force: bool,
) -> Result<TrashedAsset, AssetFileError> {
    delete_project_asset_with_hooks(project, path, force, &mut |_| Ok(()), &mut || Ok(()))
}

pub(super) fn delete_project_asset_with_hooks(
    project: &Path,
    path: &str,
    force: bool,
    pre_commit: &mut asset_ops::TxPreCommitHook<'_>,
    before_publish: &mut asset_ops::TxBeforePublishHook<'_>,
) -> Result<TrashedAsset, AssetFileError> {
    let src = project_path(project, path)?;
    let sidecar = format!("{src}.meta");
    let mut tx = AuthoringTransaction::new(project)?;
    let asset = tx
        .open_input(&src)?
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    let meta = tx.open_input(&sidecar)?;
    if !force {
        let hits = scan_asset_references(project, path)?;
        if !hits.is_empty() {
            return Err(AssetFileError::Referenced(hits));
        }
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let item = TrashedAsset {
        key: format!("{timestamp:020}-{}", try_uuid_v7()?),
        path: path.into(),
        has_meta: meta.is_some(),
    };
    let _guard = lock_trash(project)?;
    let trash = bin(project)?;
    let dir = trash.ensure_durable_dir(&item.key)?;
    let mut asset_digest = None;
    let mut meta_digest = None;
    let mut manifest_published = false;
    let result = (|| -> Result<(), TxError> {
        let digest = backup(&dir, "asset", asset)?;
        asset_digest = Some(digest);
        tx.expect_digest(&src, Some(digest));
        tx.push(TxOp::DeleteFile {
            rel_path: src.clone(),
        });
        if let Some(file) = meta {
            let digest = backup(&dir, "asset.meta", file)?;
            meta_digest = Some(digest);
            tx.expect_digest(&sidecar, Some(digest));
            tx.push(TxOp::DeleteFile {
                rel_path: sidecar.clone(),
            });
        } else {
            tx.expect_digest(&sidecar, None);
        }
        dir.sync_entries()?;
        let mut manifest = dir.stage_file(false)?;
        manifest
            .file()
            .write_all(ron::to_string(&item).map_err(io::Error::other)?.as_bytes())?;
        manifest.file().sync_all()?;
        manifest.publish("manifest.ron", false)?;
        dir.sync_entries()?;
        manifest_published = true;
        tx.commit_with_hooks(pre_commit, before_publish)?;
        Ok(())
    })();
    if let Err(error) = result {
        // A committed delete, incomplete rollback, pending journal, or altered original
        // may leave the trash backup as the only intact copy. Never let cleanup discard
        // errors swallow the original transaction error.
        let safe_to_discard = if !manifest_published {
            true
        } else {
            !matches!(
                error,
                TxError::CommittedCleanup { .. }
                    | TxError::CommittedSyncUncertain { .. }
                    | TxError::Rollback { .. }
            ) && asset_digest.is_some_and(|expected_asset| {
                let expected_meta = if item.has_meta {
                    let Some(digest) = meta_digest else {
                        return false;
                    };
                    Some((sidecar.as_str(), digest))
                } else {
                    None
                };
                originals_intact_without_pending_tx(project, &src, expected_asset, expected_meta)
            })
        };
        if safe_to_discard {
            let _ = discard(project, &trash, dir, &item.key);
        }
        return Err(error.into());
    }
    Ok(item)
}

fn read(dir: &SafeDir, key: &str) -> io::Result<TrashedAsset> {
    let bytes = read_stream_bounded(dir.open_file("manifest.ron")?, 64 * 1024)?;
    let item: TrashedAsset = ron::de::from_bytes(&bytes).map_err(io::Error::other)?;
    if item.key != key {
        return Err(io::Error::other("Mismatched trash entry"));
    }
    Ok(item)
}

/// Newest first, including entries from earlier sessions.
pub fn trashed_assets(project: &Path) -> Result<Vec<TrashedAsset>, AssetFileError> {
    let mut entries = Vec::new();
    let Some(mut trash) = optional(
        SafeDir::open_root(project)?.open_nested_dir(ProjectWorkspaceLayout::TRASH_COMPONENTS),
    )?
    else {
        return Ok(entries);
    };
    for entry in trash.read_dir()? {
        if entry.is_dir
            && let Some(key) = entry.name.to_str()
            && let Some(item) = optional(read(&trash.open_dir(key)?, key))?
        {
            entries.push(item);
        }
    }
    entries.sort_by(|a, b| b.key.cmp(&a.key));
    Ok(entries)
}

const MAX_RESTORE_ASSET_BYTES: usize = 256 * 1024 * 1024;

fn read_backup(dir: &SafeDir, name: &str, limit: usize) -> io::Result<Vec<u8>> {
    let mut file = dir.open_file(name)?;
    let size = usize::try_from(file.metadata()?.len())
        .map_err(|_| io::Error::from(io::ErrorKind::FileTooLarge))?;
    if size > limit {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let bytes = nara_core::vfs::read_bounded(&mut file, limit)?;
    if bytes.len() != size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(bytes)
}

pub fn restore_trashed_asset(project: &Path, key: &str) -> Result<VfsPath, AssetFileError> {
    let _guard = lock_trash(project)?;
    let trash = bin(project)?;
    let dir = trash.open_dir(key)?;
    let item = read(&dir, key)?;
    let dst = project_path(project, &item.path)?;
    let path = VfsPath::new(&item.path)?;
    let mut tx = AuthoringTransaction::new(project)?;
    check_destination(&tx, &dst, &item.path)?;
    let sidecar = format!("{dst}.meta");
    let meta = item
        .has_meta
        .then(|| read_backup(&dir, "asset.meta", nara_asset::MAX_META_BYTES))
        .transpose()?;
    tx.push(TxOp::WriteFile {
        rel_path: dst,
        bytes: read_backup(&dir, "asset", MAX_RESTORE_ASSET_BYTES)?,
        overwrite: false,
    });
    if let Some(bytes) = meta {
        tx.push(TxOp::WriteFile {
            rel_path: sidecar,
            bytes,
            overwrite: false,
        });
    } else {
        tx.expect_digest(&sidecar, None);
    }
    tx.commit()?;
    discard(project, &trash, dir, key)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn oversized_backups_leave_the_trash_entry_and_destination_intact() {
        for (name, limit) in [
            ("asset.meta", nara_asset::MAX_META_BYTES),
            ("asset", MAX_RESTORE_ASSET_BYTES),
        ] {
            let project = tempfile::tempdir().unwrap();
            let root = project.path();
            let assets = root.join("assets");
            fs::create_dir(&assets).unwrap();
            fs::write(assets.join("a.png"), [1]).unwrap();
            fs::write(assets.join("a.png.meta"), [2]).unwrap();
            let entry = delete_project_asset(root, "a.png", true).unwrap();
            let backup = ProjectWorkspaceLayout::new(root)
                .trash_dir()
                .join(&entry.key)
                .join(name);
            File::options()
                .write(true)
                .open(backup)
                .unwrap()
                .set_len(limit as u64 + 1)
                .unwrap();
            assert!(matches!(restore_trashed_asset(root, &entry.key),
                Err(AssetFileError::Io(error)) if error.kind() == io::ErrorKind::FileTooLarge));
            assert!(!assets.join("a.png").exists());
            assert!(!assets.join("a.png.meta").exists());
            assert_eq!(trashed_assets(root).unwrap(), [entry]);
        }
    }
}
