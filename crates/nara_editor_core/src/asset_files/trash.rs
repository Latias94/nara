use std::{
    io::Write,
    time::{SystemTime, UNIX_EPOCH},
};

use nara_scene::authoring::document_digest;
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

pub(super) fn store(
    project: &Path,
    path: &str,
    source: &SafeDir,
    mut asset: StagedFile<'_>,
    mut meta: Option<StagedFile<'_>>,
) -> Result<TrashedAsset, AssetFileError> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let digest = document_digest(path.as_bytes());
    let id = u64::from_le_bytes(*digest.first_chunk().expect("digest prefix"));
    let item = TrashedAsset {
        key: format!("{timestamp:020}-{id:016x}"),
        path: path.into(),
        has_meta: meta.is_some(),
    };
    let trash = bin(project)?;
    let dir = trash.ensure_durable_dir(&item.key)?;
    let mut backup = copy_to(&mut asset, &dir, "asset")?;
    if let Some(sidecar) = &mut meta {
        copy_to(sidecar, &dir, "asset.meta")?;
    }
    let mut manifest = dir.stage_file(false)?;
    manifest
        .file()
        .write_all(ron::to_string(&item).map_err(io::Error::other)?.as_bytes())?;
    manifest.file().sync_all()?;
    manifest.publish("manifest.ron", false)?;
    dir.sync_entries()?;
    trash.sync_entries()?;
    asset.remove()?;
    if let Some(sidecar) = meta
        && let Err(cause) = sidecar.remove()
    {
        let (_, name) = split(path)?;
        copy_to(&mut backup, source, name)
            .map_err(|rollback| AssetFileError::Rollback { cause, rollback })?;
        manifest.remove()?;
        return Err(io::Error::other("Could not move the asset sidecar to trash").into());
    }
    source.sync_entries()?;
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

pub fn restore_trashed_asset(project: &Path, key: &str) -> Result<VfsPath, AssetFileError> {
    let assets = root(project)?;
    let _lock = lock(&assets)?;
    let dir = bin(project)?.open_dir(key)?;
    let item = read(&dir, key)?;
    let (folder, name) = split(&item.path)?;
    let path = VfsPath::new(&item.path)?;
    let target = folder
        .split('/')
        .filter(|part| !part.is_empty())
        .try_fold(assets, |parent, part| {
            parent.ensure_durable_authored_dir(part)
        })?;
    let meta_name = format!("{name}.meta");
    if optional(target.file_entry(name))?.is_some()
        || optional(target.file_entry(&meta_name))?.is_some()
    {
        return Err(AssetFileError::Exists(item.path));
    }
    let mut asset = dir.open_publish_file("asset")?;
    let mut meta = item
        .has_meta
        .then(|| dir.open_publish_file("asset.meta"))
        .transpose()?;
    let restored = copy_to(&mut asset, &target, name)?;
    let mut restored_meta = None;
    let result = (|| -> io::Result<()> {
        if let Some(file) = &mut meta {
            restored_meta = Some(copy_to(file, &target, &meta_name)?);
        }
        target.sync_entries()?;
        dir.open_publish_file("manifest.ron")?.remove()
    })();
    if let Err(error) = result {
        if let Some(file) = restored_meta {
            file.remove()?;
        }
        restored.remove()?;
        return Err(error.into());
    }
    dir.sync_entries()?;
    asset.remove()?;
    if let Some(meta) = meta {
        meta.remove()?;
    }
    Ok(path)
}
