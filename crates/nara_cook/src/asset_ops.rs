//! Safe, persistent source-asset identity operations.

use std::{
    io::{self, Read as _},
    path::Path,
};

use nara_asset::{AssetId, AssetMeta, AssetSourcePath, RAW_IMPORTER, SuffixClassification};
use nara_asset_authoring::transaction::{AuthoringTransaction, TxOp};
pub use nara_asset_authoring::transaction::{TxError, TxPreCommitHook};
use nara_core::{
    identity::try_uuid_v7,
    vfs::{VfsPath, read_bounded},
};
use serde::Serialize;

#[derive(Debug, thiserror::Error)]
pub enum AssetOpError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Transaction(#[from] TxError),
    #[error("invalid asset path '{path}': {reason}")]
    InvalidPath { path: String, reason: &'static str },
    #[error("asset operation conflict: {0}")]
    Conflict(String),
    #[error("invalid asset sidecar: {0}")]
    InvalidMeta(String),
}

#[derive(Clone, Debug, Serialize)]
pub struct AssetMove {
    pub from: String,
    pub to: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct AssetOpReport {
    pub action: String,
    pub dry_run: bool,
    pub applied: bool,
    pub asset_id: Option<AssetId>,
    pub preserved_asset_id: Option<AssetId>,
    pub affected_paths: Vec<String>,
    pub diagnostics: Vec<crate::diagnostics::Diagnostic>,
    pub meta_diff: Option<MetaDiff>,
    pub would_move: Vec<AssetMove>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MetaDiff {
    pub path: String,
    pub before: Option<String>,
    pub after: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct AssetMvRequest {
    pub src: String,
    pub dst: String,
    pub overwrite: bool,
    pub dry_run: bool,
}
#[derive(Clone, Debug, Serialize)]
pub struct AssetCpRequest {
    pub src: String,
    pub dst: String,
    pub overwrite: bool,
    pub dry_run: bool,
}
#[derive(Clone, Debug, Serialize)]
pub struct AssetApplyRequest {
    pub asset_path: String,
    pub meta_ron: String,
    pub dry_run: bool,
    pub overwrite: bool,
}

fn validate(path: &str) -> Result<(), AssetOpError> {
    if path
        .split('/')
        .any(|c| c.to_ascii_lowercase().ends_with(".meta"))
    {
        return Err(AssetOpError::InvalidPath {
            path: path.into(),
            reason: "specify the source asset path, not its .meta sidecar",
        });
    }
    if !path.starts_with("assets/")
        || VfsPath::new(path).is_err()
        || path.split('/').any(|c| c.starts_with('.'))
    {
        return Err(AssetOpError::InvalidPath {
            path: path.into(),
            reason: "expected a portable source path under assets/",
        });
    }
    Ok(())
}

pub(crate) fn fresh_id() -> io::Result<AssetId> {
    AssetId::try_from_uuid(try_uuid_v7()?).map_err(io::Error::other)
}
fn parse(text: String) -> Result<AssetMeta, AssetOpError> {
    AssetMeta::from_ron(text).map_err(|e| AssetOpError::InvalidMeta(e.to_string()))
}

fn with_id(meta: &AssetMeta, id: AssetId) -> Result<String, AssetOpError> {
    if meta.id() == id {
        return Ok(meta.as_ron().into());
    }
    // Use the parsed opaque settings. Nested IDs, strings and comments are not identity fields.
    let importer = serde_json::to_string(meta.importer()).map_err(io::Error::other)?;
    let text = format!(
        "AssetMeta(id: \"{id}\", importer: {importer}, settings: {}\n)\n",
        meta.settings_ron()
    );
    let check = parse(text.clone())?;
    if check.id() != id
        || check.importer() != meta.importer()
        || check.settings_ron().trim() != meta.settings_ron().trim()
    {
        return Err(AssetOpError::InvalidMeta(
            "metadata failed to round trip".into(),
        ));
    }
    Ok(text)
}
fn observe_meta(
    tx: &mut AuthoringTransaction,
    path: &str,
) -> Result<Option<AssetMeta>, AssetOpError> {
    let bytes = tx
        .open_input(path)?
        .map(|mut f| read_bounded(&mut f, 64 * 1024))
        .transpose()?;
    tx.expect_digest(path, bytes.as_ref().map(|b| blake3::hash(b).into()));
    bytes
        .map(|b| parse(String::from_utf8(b).map_err(io::Error::other)?))
        .transpose()
}
fn transfer(
    root: &Path,
    src: &str,
    dst: &str,
) -> Result<(AuthoringTransaction, AssetMeta), AssetOpError> {
    validate(src)?;
    validate(dst)?;
    if src.to_lowercase() == dst.to_lowercase() {
        return Err(AssetOpError::Conflict(
            "source and destination coincide".into(),
        ));
    }
    let mut tx = AuthoringTransaction::new(root)?;
    let meta = observe_meta(&mut tx, &format!("{src}.meta"))?
        .ok_or_else(|| AssetOpError::Conflict(format!("missing {src}.meta")))?;
    Ok((tx, meta))
}
fn finish(
    tx: AuthoringTransaction,
    dry_run: bool,
    hook: &mut TxPreCommitHook<'_>,
) -> Result<Vec<String>, TxError> {
    if dry_run {
        tx.preflight(&mut |_| Ok(()))
    } else {
        Ok(tx.commit_with_hook(hook)?.affected_paths)
    }
}

/// Move both files without reserializing the authored sidecar.
pub fn asset_mv(
    root: &Path,
    req: &AssetMvRequest,
    hook: &mut TxPreCommitHook<'_>,
) -> Result<AssetOpReport, AssetOpError> {
    let (mut tx, meta) = transfer(root, &req.src, &req.dst)?;
    let mut moves = vec![];
    for suffix in ["", ".meta"] {
        let from = format!("{}{suffix}", req.src);
        let to = format!("{}{suffix}", req.dst);
        tx.push(TxOp::MoveFile {
            from_rel_path: from.clone(),
            to_rel_path: to.clone(),
            overwrite: req.overwrite,
        });
        moves.push(AssetMove { from, to });
    }
    Ok(AssetOpReport {
        action: "asset_mv".into(),
        dry_run: req.dry_run,
        applied: !req.dry_run,
        asset_id: Some(meta.id()),
        preserved_asset_id: Some(meta.id()),
        affected_paths: finish(tx, req.dry_run, hook)?,
        diagnostics: vec![],
        would_move: moves,
        meta_diff: None,
    })
}

/// Copy bytes and importer settings with a new UUIDv7, including on replacement.
pub fn asset_cp(
    root: &Path,
    req: &AssetCpRequest,
    hook: &mut TxPreCommitHook<'_>,
) -> Result<AssetOpReport, AssetOpError> {
    let (mut tx, meta) = transfer(root, &req.src, &req.dst)?;
    let mut bytes = vec![];
    tx.open_input(&req.src)?
        .ok_or(io::ErrorKind::NotFound)
        .map_err(io::Error::from)?
        .read_to_end(&mut bytes)?;
    tx.expect_digest(&req.src, Some(blake3::hash(&bytes).into()));
    let id = fresh_id()?;
    if id == meta.id() {
        return Err(AssetOpError::Conflict("generated duplicate UUID".into()));
    }
    tx.push(TxOp::WriteFile {
        rel_path: req.dst.clone(),
        bytes,
        overwrite: req.overwrite,
    });
    tx.push(TxOp::WriteFile {
        rel_path: format!("{}.meta", req.dst),
        bytes: with_id(&meta, id)?.into_bytes(),
        overwrite: req.overwrite,
    });
    Ok(AssetOpReport {
        action: "asset_cp".into(),
        dry_run: req.dry_run,
        applied: !req.dry_run,
        asset_id: Some(id),
        preserved_asset_id: None,
        affected_paths: finish(tx, req.dry_run, hook)?,
        diagnostics: vec![],
        would_move: vec![],
        meta_diff: None,
    })
}

/// Build a validated `AssetMeta` RON proposal for `asset_apply` from inline RON (`AssetMeta(...)`
/// or bare settings `(...)`), a project-relative `.ron`/`.meta` file path, or defaults when omitted.
pub fn prepare_apply_meta(
    root: &Path,
    asset_path: &str,
    settings_or_meta: Option<&str>,
) -> Result<String, AssetOpError> {
    validate(asset_path)?;
    let tx = AuthoringTransaction::new(root)?;
    let existing = tx
        .open_input(&format!("{asset_path}.meta"))?
        .map(|mut file| read_bounded(&mut file, 64 * 1024))
        .transpose()?
        .map(|bytes| parse(String::from_utf8(bytes).map_err(io::Error::other)?))
        .transpose()?;
    let Some(raw) = settings_or_meta else {
        if let Some(meta) = existing {
            return Ok(meta.as_ron().into());
        }
        let importer = default_importer(root, asset_path)?;
        let id = fresh_id()?;
        return AssetMeta::generated(id, &importer)
            .map(|meta| meta.as_ron().into())
            .map_err(|e| AssetOpError::InvalidMeta(e.to_string()));
    };
    let text = load_settings_text(&tx, raw)?;
    let trimmed = text.trim();
    if trimmed.starts_with("AssetMeta(") {
        let _ = parse(trimmed.to_owned())?;
        return Ok(trimmed.to_owned());
    }
    if !trimmed.starts_with('(') {
        return Err(AssetOpError::InvalidMeta(
            "expected AssetMeta(...) or settings (...) RON".into(),
        ));
    }
    let importer = match &existing {
        Some(meta) => meta.importer().to_owned(),
        None => default_importer(root, asset_path)?,
    };
    let id = existing.map_or_else(fresh_id, |meta| Ok(meta.id()))?;
    let importer_json = serde_json::to_string(&importer).map_err(io::Error::other)?;
    let meta_ron =
        format!("AssetMeta(id: \"{id}\", importer: {importer_json}, settings: {trimmed})\n");
    let _ = parse(meta_ron.clone())?;
    Ok(meta_ron)
}

fn load_settings_text(tx: &AuthoringTransaction, raw: &str) -> Result<String, AssetOpError> {
    let trimmed = raw.trim();
    if trimmed.starts_with("AssetMeta(") || trimmed.starts_with('(') {
        return Ok(trimmed.to_owned());
    }
    let normalized = trimmed.replace('\\', "/");
    let normalized = normalized.strip_prefix("./").unwrap_or(&normalized);
    let mut file = tx
        .open_input(normalized)
        .map_err(|e| match e {
            TxError::InvalidPath { .. } => {
                AssetOpError::InvalidMeta(format!("invalid settings source '{raw}'"))
            }
            other => AssetOpError::Transaction(other),
        })?
        .ok_or_else(|| AssetOpError::InvalidMeta(format!("settings file '{raw}' not found")))?;
    let bytes = read_bounded(&mut file, 64 * 1024)?;
    String::from_utf8(bytes).map_err(|e| AssetOpError::InvalidMeta(e.to_string()))
}

fn default_importer(root: &Path, asset_path: &str) -> Result<String, AssetOpError> {
    let session = crate::project::AuthoringSession::open_metadata_only(root)
        .map_err(|e| AssetOpError::Conflict(e.to_string()))?;
    let source = AssetSourcePath::new(asset_path).map_err(|_| AssetOpError::InvalidPath {
        path: asset_path.into(),
        reason: "expected a portable source path under assets/",
    })?;
    match session.importers().classify_for_discovery(&source) {
        Some(SuffixClassification::Importer { importer, .. }) => Ok(importer.into()),
        None => Ok(RAW_IMPORTER.into()),
        Some(_) => Err(AssetOpError::InvalidMeta(format!(
            "asset '{asset_path}' requires an explicit importer in AssetMeta(...)"
        ))),
    }
}

/// Apply a complete authored RON proposal. The target owns its identity. New targets
/// receive a fresh UUIDv7 so a proposal copied from another asset cannot clone its ID.
pub fn asset_apply(
    root: &Path,
    req: &AssetApplyRequest,
    hook: &mut TxPreCommitHook<'_>,
) -> Result<AssetOpReport, AssetOpError> {
    validate(&req.asset_path)?;
    let mut tx = AuthoringTransaction::new(root)?;
    let mut source = tx
        .open_input(&req.asset_path)?
        .ok_or_else(|| AssetOpError::Conflict("missing target asset".into()))?;
    tx.expect_digest(
        &req.asset_path,
        Some(nara_core::fs::journal::hash_file(&mut source)?.into()),
    );
    let path = format!("{}.meta", req.asset_path);
    let existing = observe_meta(&mut tx, &path)?;
    let preserved_asset_id = existing.as_ref().map(AssetMeta::id);
    let proposal = parse(req.meta_ron.clone())?;
    let id = match preserved_asset_id {
        Some(id) => id,
        None => fresh_id()?,
    };
    let after = with_id(&proposal, id)?;
    tx.push(TxOp::WriteFile {
        rel_path: path.clone(),
        bytes: after.as_bytes().to_vec(),
        overwrite: existing.is_some() && req.overwrite,
    });
    let diff = MetaDiff {
        path,
        before: existing.map(|m| m.as_ron().into()),
        after,
    };
    Ok(AssetOpReport {
        action: "asset_apply".into(),
        dry_run: req.dry_run,
        applied: !req.dry_run,
        asset_id: Some(id),
        preserved_asset_id,
        affected_paths: finish(tx, req.dry_run, hook)?,
        diagnostics: vec![],
        would_move: vec![],
        meta_diff: Some(diff),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    fn hook() -> Box<TxPreCommitHook<'static>> {
        Box::new(|_| Ok(()))
    }
    fn fixture() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("assets/a")).unwrap();
        fs::create_dir_all(temp.path().join("assets/b")).unwrap();
        fs::write(temp.path().join("assets/a/hero.png"), b"hero").unwrap();
        fs::write(temp.path().join("assets/a/hero.png.meta"), r#"AssetMeta(id: "0193f100-2222-7000-8000-000000000011", importer: "nara.image", settings: (srgb: false))"#).unwrap();
        temp
    }
    #[test]
    fn move_preserves_id_and_dry_run_has_no_writes() {
        let temp = fixture();
        let mut callback = hook();
        let report = asset_mv(
            temp.path(),
            &AssetMvRequest {
                src: "assets/a/hero.png".into(),
                dst: "assets/b/hero.png".into(),
                overwrite: false,
                dry_run: true,
            },
            &mut callback,
        )
        .unwrap();
        assert!(!report.applied);
        assert!(temp.path().join("assets/a/hero.png").exists());
        let mut callback = hook();
        let report = asset_mv(
            temp.path(),
            &AssetMvRequest {
                src: "assets/a/hero.png".into(),
                dst: "assets/b/hero.png".into(),
                overwrite: false,
                dry_run: false,
            },
            &mut callback,
        )
        .unwrap();
        assert!(report.applied);
        assert_eq!(
            report.asset_id.unwrap().to_string(),
            "0193f100-2222-7000-8000-000000000011"
        );
        assert!(!temp.path().join("assets/a/hero.png.meta").exists());
    }
    #[test]
    fn copy_mints_id_and_keeps_settings() {
        let temp = fixture();
        let mut callback = hook();
        let report = asset_cp(
            temp.path(),
            &AssetCpRequest {
                src: "assets/a/hero.png".into(),
                dst: "assets/b/hero.png".into(),
                overwrite: false,
                dry_run: false,
            },
            &mut callback,
        )
        .unwrap();
        assert!(report.applied);
        let copied = AssetMeta::from_ron(
            fs::read_to_string(temp.path().join("assets/b/hero.png.meta")).unwrap(),
        )
        .unwrap();
        assert_ne!(
            copied.id().to_string(),
            "0193f100-2222-7000-8000-000000000011"
        );
        assert_eq!(copied.settings_ron(), "(srgb: false)");
    }
    #[test]
    fn apply_preserves_existing_id() {
        let temp = fixture();
        let mut callback = hook();
        let report = asset_apply(temp.path(), &AssetApplyRequest { asset_path: "assets/a/hero.png".into(), meta_ron: r#"AssetMeta(id: "0193f100-2222-7000-8000-000000000099", importer: "nara.image", settings: (srgb: true))"#.into(), dry_run: false, overwrite: true }, &mut callback).unwrap();
        assert_eq!(
            report.asset_id.unwrap().to_string(),
            "0193f100-2222-7000-8000-000000000011"
        );
        let updated = AssetMeta::from_ron(
            fs::read_to_string(temp.path().join("assets/a/hero.png.meta")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            updated.id().to_string(),
            "0193f100-2222-7000-8000-000000000011"
        );
        assert_eq!(updated.settings_ron(), "(srgb: true)");
    }
}
