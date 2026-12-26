//! Asset paths use the same slash-separated, assets-relative spelling as the browser.

mod import;
mod trash;
pub use trash::{TrashedAsset, delete_project_asset, restore_trashed_asset, trashed_assets};
mod thumbnails;

pub use import::{
    AssetImportDraft, ContainerCompression, ImageColorUsage, ImageCompression, ImageFilter,
    ImageSettings,
};
pub use thumbnails::{
    AssetThumbnail, AssetThumbnailCache, AssetThumbnailEntry, AssetThumbnailRequest,
};

use std::{io, path::Path};

use nara_asset::{
    AssetId, AssetMeta, AssetMetaError, classify_authoring_filename,
    transaction::{AuthoringTransaction, TxError, TxOp},
};
use nara_cook::asset_ops::{self, AssetCpRequest, AssetMvRequest};
use nara_core::{
    ProjectWorkspaceLayout,
    fs::SafeDir,
    vfs::{VfsPath, read_stream_bounded},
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
    #[error(
        "The asset or sidecar for {0} changed on disk. Revert to reload it before applying changes."
    )]
    Conflict(String),
    #[error("Delete blocked. Referenced by {}", reference_names(.0))]
    Referenced(Vec<AssetReferenceHit>),
    #[error(transparent)]
    Transaction(#[from] TxError),
    #[error(transparent)]
    Operation(#[from] asset_ops::AssetOpError),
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

fn root(project: &Path) -> Result<SafeDir, AssetFileError> {
    let project_dir = SafeDir::open_root(project)?;
    let prefix = asset_ops::asset_root(project)?;
    parent(&project_dir, &prefix)?.ok_or(AssetFileError::InvalidPath(prefix))
}

fn project_path(project: &Path, relative: &str) -> Result<String, AssetFileError> {
    split(relative)?;
    Ok(format!("{}/{relative}", asset_ops::asset_root(project)?))
}

fn split(path: &str) -> Result<(&str, &str), AssetFileError> {
    if VfsPath::new(path).is_err()
        || path
            .split('/')
            .any(|part| part.starts_with('.') || part.to_ascii_lowercase().ends_with(".meta"))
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
    if let Some(file) = optional(project.open_file("nara.toml"))?
        && references(read_stream_bounded(file, 1024 * 1024)?, false)?
    {
        hits.push(AssetReferenceHit {
            path: "nara.toml".into(),
        });
    }
    if let Some(local) =
        optional(project.open_nested_dir(ProjectWorkspaceLayout::LOCAL_COMPONENTS))?
        && let Some(file) = optional(local.open_file(ProjectWorkspaceLayout::EDITOR_STATE_FILE))?
        && references(read_stream_bounded(file, 1024 * 1024)?, false)?
    {
        hits.push(AssetReferenceHit {
            path: ProjectWorkspaceLayout::EDITOR_STATE_REL.into(),
        });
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

fn check_destination(
    tx: &AuthoringTransaction,
    dst: &str,
    relative: &str,
) -> Result<(), AssetFileError> {
    if tx.open_input(dst)?.is_some() || tx.open_input(&format!("{dst}.meta"))?.is_some() {
        return Err(AssetFileError::Exists(relative.into()));
    }
    Ok(())
}

struct Transfer {
    tx: AuthoringTransaction,
    src: String,
    dst: String,
    has_meta: bool,
}

fn transfer(project: &Path, from: &str, to: &str) -> Result<Transfer, AssetFileError> {
    let (_, old) = split(from)?;
    let (_, new) = split(to)?;
    let extension = |name: &str| Path::new(name).extension().map(|s| s.to_ascii_lowercase());
    if extension(old) != extension(new)
        || classify_authoring_filename(old) != classify_authoring_filename(new)
    {
        return Err(AssetFileError::InvalidPath(to.into()));
    }
    let prefix = asset_ops::asset_root(project)?;
    let src = format!("{prefix}/{from}");
    let dst = format!("{prefix}/{to}");
    let src_meta = format!("{src}.meta");
    let dst_meta = format!("{dst}.meta");
    let mut tx = AuthoringTransaction::new(project)?;
    check_destination(&tx, &dst, to)?;
    let has_meta = tx.open_input(&src_meta)?.is_some();
    if !has_meta {
        tx.check_distinct_paths(&[&src, &dst, &src_meta, &dst_meta])?;
        tx.expect_digest(&src_meta, None);
        tx.expect_digest(&dst_meta, None);
    }
    Ok(Transfer {
        tx,
        src,
        dst,
        has_meta,
    })
}

pub fn rename_project_asset(
    project_root: &Path,
    old_rel_path: &str,
    new_rel_path: &str,
) -> Result<(), AssetFileError> {
    let Transfer {
        mut tx,
        src,
        dst,
        has_meta,
    } = transfer(project_root, old_rel_path, new_rel_path)?;
    if has_meta {
        let request = AssetMvRequest {
            src,
            dst,
            overwrite: false,
            dry_run: false,
        };
        asset_ops::asset_mv_with_hooks(project_root, &request, &mut |_| Ok(()), &mut || Ok(()))?;
    } else {
        tx.push(TxOp::MoveFile {
            from_rel_path: src,
            to_rel_path: dst,
            overwrite: false,
        });
        tx.commit()?;
    }
    Ok(())
}

/// Duplicate an assets-relative source, preserving importer settings when available.
pub fn duplicate_project_asset(
    project_root: &Path,
    src_rel_path: &str,
    dst_rel_path: &str,
) -> Result<AssetId, AssetFileError> {
    let Transfer {
        mut tx,
        src,
        dst,
        has_meta,
    } = transfer(project_root, src_rel_path, dst_rel_path)?;
    let request = AssetCpRequest {
        src,
        dst,
        overwrite: false,
        dry_run: false,
    };
    if has_meta {
        let report = asset_ops::asset_cp_with_hooks(
            project_root,
            &request,
            &mut |_| Ok(()),
            &mut || Ok(()),
        )?;
        return report
            .asset_id
            .ok_or_else(|| AssetFileError::Conflict(src_rel_path.into()));
    }
    let meta = import::default_meta(src_rel_path)?;
    asset_ops::stage_asset_copy(&mut tx, &request, &meta)?;
    tx.push(TxOp::WriteFile {
        rel_path: format!("{}.meta", request.dst),
        bytes: meta.as_ron().as_bytes().to_vec(),
        overwrite: false,
    });
    tx.commit()?;
    Ok(meta.id())
}

#[cfg(test)]
mod tests;
