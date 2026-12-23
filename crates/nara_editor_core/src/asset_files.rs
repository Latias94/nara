//! Asset paths use the same slash-separated, assets-relative spelling as the browser.

mod import;
mod trash;
pub use trash::{TrashedAsset, restore_trashed_asset, trashed_assets};
mod thumbnails;

pub use import::{
    AssetImportDraft, ContainerCompression, ImageCompression, ImageFilter, ImageSettings,
};
pub use thumbnails::{
    AssetThumbnail, AssetThumbnailCache, AssetThumbnailEntry, AssetThumbnailRequest,
};

use std::{
    io::{self, Seek},
    path::Path,
    time::Duration,
};

use nara_asset::{AssetMeta, AssetMetaError, classify_authoring_filename};
use nara_core::{
    fs::{SafeDir, StagedFile},
    vfs::{VfsPath, lock_file_exclusive_with_timeout, read_stream_bounded},
};

#[derive(Debug, thiserror::Error)]
pub enum AssetFileError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Meta(#[from] AssetMetaError),
    #[error("Invalid import settings: {0}")]
    Settings(String),
    #[error("Invalid asset path or extension: {0}")]
    InvalidPath(String),
    #[error("Asset or sidecar already exists: {0}")]
    Exists(String),
    #[error("The sidecar for {0} changed on disk. Revert to reload it before applying changes.")]
    Conflict(String),
    #[error("Delete blocked. Referenced by {}", reference_names(.0))]
    Referenced(Vec<AssetReferenceHit>),
    #[error("Sidecar move failed ({cause}). Could not restore the asset ({rollback}).")]
    Rollback {
        cause: io::Error,
        rollback: io::Error,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetReferenceHit {
    pub path: String,
}

fn reference_names(hits: &[AssetReferenceHit]) -> String {
    hits.iter()
        .map(|hit| hit.path.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn root(project: &Path) -> io::Result<SafeDir> {
    SafeDir::open_root(project)?.open_dir("assets")
}

fn lock(root: &SafeDir) -> io::Result<std::fs::File> {
    let file = root.lock_file(".nara-asset-edit.lock")?;
    lock_file_exclusive_with_timeout(&file, Duration::from_secs(10), || false)?;
    Ok(file)
}

fn split(path: &str) -> Result<(&str, &str), AssetFileError> {
    if VfsPath::new(path).is_err()
        || path.split('/').any(|part| part.starts_with('.'))
        || path.to_ascii_lowercase().ends_with(".meta")
    {
        return Err(AssetFileError::InvalidPath(path.into()));
    }
    Ok(path.rsplit_once('/').unwrap_or(("", path)))
}

fn parent(root: &SafeDir, folder: &str) -> io::Result<Option<SafeDir>> {
    let mut directory: Option<SafeDir> = None;
    for part in folder.split('/').filter(|s| !s.is_empty()) {
        directory = Some(directory.as_ref().unwrap_or(root).open_dir(part)?);
    }
    Ok(directory)
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn sidecar(directory: &SafeDir, name: &str) -> io::Result<Option<Vec<u8>>> {
    optional(directory.open_file(&format!("{name}.meta")))?
        .map(|file| read_stream_bounded(file, 64 * 1024))
        .transpose()
}

fn parse_meta(bytes: &[u8]) -> Result<AssetMeta, AssetMetaError> {
    AssetMeta::from_ron(std::str::from_utf8(bytes).map_err(AssetMetaError::Utf8)?)
}

/// Scan authored text without following directory links. Fail closed on unreadable inputs.
pub fn scan_asset_references(
    project_root: &Path,
    asset_rel_path: &str,
) -> Result<Vec<AssetReferenceHit>, AssetFileError> {
    let root = root(project_root)?;
    let (folder, name) = split(asset_rel_path)?;
    let parent = parent(&root, folder)?;
    let dir = parent.as_ref().unwrap_or(&root);
    dir.file_entry(name)?;
    let id = sidecar(dir, name)?
        .map(|bytes| parse_meta(&bytes).map(|meta| meta.id().to_string()))
        .transpose()?;
    let target = asset_rel_path.to_ascii_lowercase();
    let filename = name.to_ascii_lowercase();
    let meta = format!("{target}.meta");
    let references = |bytes: Vec<u8>, local: bool| -> io::Result<bool> {
        let mut text = String::from_utf8(bytes).map_err(io::Error::other)?;
        text.make_ascii_lowercase();
        Ok(text.contains(&target)
            || local && text.contains(&filename)
            || id.as_ref().is_some_and(|id| text.contains(id))
            || text.contains('\\')
                && text
                    .replace("\\\\", "/")
                    .replace('\\', "/")
                    .contains(&target))
    };
    let mut pending = vec![(String::new(), root)];
    let mut hits = Vec::new();
    let project = SafeDir::open_root(project_root)?;
    for name in ["nara.toml", ".nara.ron"] {
        if let Some(file) = optional(project.open_file(name))?
            && references(read_stream_bounded(file, 1024 * 1024)?, false)?
        {
            hits.push(AssetReferenceHit { path: name.into() });
        }
    }
    while let Some((prefix, mut directory)) = pending.pop() {
        for entry in directory.read_dir()? {
            let name = entry
                .name
                .to_str()
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
            if name.starts_with('.') {
                continue;
            }
            let path = format!("{prefix}{name}");
            if entry.is_dir {
                pending.push((format!("{path}/"), directory.open_dir(name)?));
                continue;
            }
            let lower = path.to_ascii_lowercase();
            if path == asset_rel_path
                || path.strip_suffix(".meta") == Some(asset_rel_path)
                || cfg!(windows) && (lower == target || lower == meta)
                || !lower.ends_with(".ron") && !lower.ends_with(".meta")
            {
                continue;
            }
            let bytes = read_stream_bounded(directory.open_file(name)?, 32 * 1024 * 1024)?;
            if references(bytes, prefix.trim_end_matches('/') == folder)? {
                hits.push(AssetReferenceHit { path });
            }
        }
    }
    hits.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(hits)
}

pub fn delete_project_asset(
    project_root: &Path,
    asset_rel_path: &str,
    force: bool,
) -> Result<TrashedAsset, AssetFileError> {
    let root = root(project_root)?;
    let (folder, name) = split(asset_rel_path)?;
    let _lock = lock(&root)?;
    let parent = parent(&root, folder)?;
    let directory = parent.as_ref().unwrap_or(&root);
    let asset = directory.open_publish_file(name)?;
    let meta = optional(directory.open_publish_file(&format!("{name}.meta")))?;
    if !force {
        let hits = scan_asset_references(project_root, asset_rel_path)?;
        if !hits.is_empty() {
            return Err(AssetFileError::Referenced(hits));
        }
    }
    trash::store(project_root, asset_rel_path, directory, asset, meta)
}

/// Publish a staged copy without clobbering another asset, even across mount points.
fn copy_to<'a>(
    source: &mut StagedFile<'_>,
    target: &'a SafeDir,
    name: &str,
) -> io::Result<StagedFile<'a>> {
    let mut copy = target.stage_file(true)?;
    source.file().rewind()?;
    io::copy(source.file(), copy.file())?;
    copy.file().sync_all()?;
    copy.publish(name, false)?;
    Ok(copy)
}

fn rollback_copies(
    target: &SafeDir,
    copy: StagedFile<'_>,
    sidecar: Option<StagedFile<'_>>,
    cause: io::Error,
) -> AssetFileError {
    // Attempt both removals and the directory flush even if one removal fails.
    let result = sidecar
        .map_or(Ok(()), |file| file.remove())
        .and(copy.remove())
        .and(target.sync_entries());
    match result {
        Ok(()) => cause.into(),
        Err(rollback) => AssetFileError::Rollback { cause, rollback },
    }
}

/// Rename using confined handles. Other folders require a staged copy since SafeDir only
/// supports atomic publication within one directory. Publish both before removing originals.
pub fn rename_project_asset(
    project_root: &Path,
    old_rel_path: &str,
    new_rel_path: &str,
) -> Result<(), AssetFileError> {
    rename_with_sync(
        project_root,
        old_rel_path,
        new_rel_path,
        SafeDir::sync_entries,
    )
}

fn rename_with_sync(
    project_root: &Path,
    old_rel_path: &str,
    new_rel_path: &str,
    sync: impl FnOnce(&SafeDir) -> io::Result<()>,
) -> Result<(), AssetFileError> {
    let (folder, old) = split(old_rel_path)?;
    let (target_folder, new) = split(new_rel_path)?;
    let extension = |name: &str| Path::new(name).extension().map(|s| s.to_ascii_lowercase());
    if extension(old) != extension(new)
        || classify_authoring_filename(old) != classify_authoring_filename(new)
    {
        return Err(AssetFileError::InvalidPath(new_rel_path.into()));
    }
    let root = root(project_root)?;
    let _lock = lock(&root)?;
    let source_parent = parent(&root, folder)?;
    let directory = source_parent.as_ref().unwrap_or(&root);
    let destination = parent(&root, target_folder)?;
    let target = destination.as_ref().unwrap_or(&root);
    let mut asset = directory.open_publish_file(old)?;
    let mut meta = optional(directory.open_publish_file(&format!("{old}.meta")))?;
    let new_meta = format!("{new}.meta");
    if optional(target.file_entry(new))?.is_some()
        || optional(target.file_entry(&new_meta))?.is_some()
    {
        return Err(AssetFileError::Exists(new_rel_path.into()));
    }
    if folder != target_folder {
        let mut copy = copy_to(&mut asset, target, new)?;
        let copied_meta = meta.as_mut().map(|m| copy_to(m, target, &new_meta));
        let sidecar = match copied_meta.transpose() {
            Ok(sidecar) => sidecar,
            Err(cause) => {
                return Err(rollback_copies(target, copy, None, cause));
            }
        };
        // Both names must be durable before either original can disappear.
        if let Err(cause) = sync(target).and_then(|()| asset.remove()) {
            return Err(rollback_copies(target, copy, sidecar, cause));
        }
        if let Some(meta) = meta
            && let Err(cause) = meta.remove()
        {
            if let Err(rollback) =
                copy_to(&mut copy, directory, old).and_then(|_| directory.sync_entries())
            {
                return Err(AssetFileError::Rollback { cause, rollback });
            }
            return Err(rollback_copies(target, copy, sidecar, cause));
        }
        directory.sync_entries()?;
        return Ok(());
    }
    asset.publish(new, false)?;
    if let Some(meta) = &mut meta
        && let Err(cause) = meta.publish(&new_meta, false)
    {
        if let Err(rollback) = asset.publish(old, false) {
            return Err(AssetFileError::Rollback { cause, rollback });
        }
        return Err(cause.into());
    }
    directory.sync_entries()?;
    Ok(())
}

#[cfg(test)]
mod tests;
