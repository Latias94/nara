use std::{
    fs::File,
    io::{Seek, Write},
    time::{SystemTime, UNIX_EPOCH},
};

use nara_core::{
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

fn bin(project: &Path) -> io::Result<SafeDir> {
    SafeDir::open_root(project)?
        .ensure_durable_dir(".nara")?
        .ensure_durable_dir("trash")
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
    remove_empty_directory(trash, key, &project.join(".nara/trash").join(key))
}

pub fn delete_project_asset(
    project: &Path,
    path: &str,
    force: bool,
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
    let trash = bin(project)?;
    let dir = trash.ensure_durable_dir(&item.key)?;
    let result = (|| -> Result<(), TxError> {
        tx.expect_digest(&src, Some(backup(&dir, "asset", asset)?));
        tx.push(TxOp::DeleteFile { rel_path: src });
        if let Some(file) = meta {
            tx.expect_digest(&sidecar, Some(backup(&dir, "asset.meta", file)?));
            tx.push(TxOp::DeleteFile { rel_path: sidecar });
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
        tx.commit()?;
        Ok(())
    })();
    if let Err(error) = result {
        // A committed delete or incomplete rollback may leave the trash as the only copy.
        if !matches!(
            error,
            TxError::CommittedCleanup { .. } | TxError::Rollback { .. }
        ) {
            discard(project, &trash, dir, &item.key)?;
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
        SafeDir::open_root(project)?
            .open_dir(".nara")
            .and_then(|d| d.open_dir("trash")),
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

fn read_backup(dir: &SafeDir, name: &str) -> io::Result<Vec<u8>> {
    let mut file = dir.open_file(name)?;
    let size = usize::try_from(file.metadata()?.len())
        .map_err(|_| io::Error::from(io::ErrorKind::FileTooLarge))?;
    let bytes = nara_core::vfs::read_bounded(&mut file, size)?;
    if bytes.len() != size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(bytes)
}

pub fn restore_trashed_asset(project: &Path, key: &str) -> Result<VfsPath, AssetFileError> {
    let trash = bin(project)?;
    let dir = trash.open_dir(key)?;
    let item = read(&dir, key)?;
    let dst = project_path(project, &item.path)?;
    let path = VfsPath::new(&item.path)?;
    let mut tx = AuthoringTransaction::new(project)?;
    check_destination(&tx, &dst, &item.path)?;
    let sidecar = format!("{dst}.meta");
    tx.push(TxOp::WriteFile {
        rel_path: dst,
        bytes: read_backup(&dir, "asset")?,
        overwrite: false,
    });
    if item.has_meta {
        tx.push(TxOp::WriteFile {
            rel_path: sidecar,
            bytes: read_backup(&dir, "asset.meta")?,
            overwrite: false,
        });
    } else {
        tx.expect_digest(&sidecar, None);
    }
    tx.commit()?;
    discard(project, &trash, dir, key)?;
    Ok(path)
}
