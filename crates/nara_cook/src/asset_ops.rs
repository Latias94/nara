//! Safe, persistent source-asset identity operations.

use std::{io, path::Path};

use nara_asset::{AssetId, AssetMeta, AssetSourcePath, RAW_IMPORTER, SuffixClassification};
use nara_asset_authoring::transaction::{AuthoringTransaction, TxOp};
pub use nara_asset_authoring::transaction::{
    TxBeforePublishHook, TxError, TxPreCommitHook, TxRecoveryReport, recover_pending_transactions,
    recover_pending_transactions_with_hook,
};
use nara_core::{
    identity::try_uuid_v7,
    vfs::{VfsPath, read_bounded},
};
use nara_scene::{MAX_SOURCE_DOCUMENT_BYTES, authoring::SceneDocument};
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
    pub transaction_id: Option<String>,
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

/// Configured source mount, with the default mount for manifest-free fixtures.
pub fn asset_root(root: &Path) -> Result<String, AssetOpError> {
    match crate::project::read_manifest_config(root) {
        Ok(manifest) => Ok(manifest.paths.assets),
        Err(crate::project::ProjectCheckError::Read { source, .. })
            if source.kind() == io::ErrorKind::NotFound
                && !root.join("nara.toml").try_exists()? =>
        {
            Ok("assets".into())
        }
        Err(e) => Err(AssetOpError::Conflict(e.to_string())),
    }
}
fn validate(assets: &str, path: &str) -> Result<(), AssetOpError> {
    if path
        .split('/')
        .any(|c| c.to_ascii_lowercase().ends_with(".meta"))
    {
        return Err(AssetOpError::InvalidPath {
            path: path.into(),
            reason: "specify the source asset path, not its .meta sidecar",
        });
    }
    if !path
        .strip_prefix(assets)
        .is_some_and(|tail| tail.starts_with('/'))
        || VfsPath::new(path).is_err()
        || path.split('/').any(|c| c.starts_with('.'))
    {
        return Err(AssetOpError::InvalidPath {
            path: path.into(),
            reason: "expected a portable source path under the configured asset root",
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
    let assets = asset_root(root)?;
    validate(&assets, src)?;
    validate(&assets, dst)?;
    let mut tx = AuthoringTransaction::new(root)?;
    tx.check_distinct_paths(&[src, dst, &format!("{src}.meta"), &format!("{dst}.meta")])?;
    let meta = observe_meta(&mut tx, &format!("{src}.meta"))?
        .ok_or_else(|| AssetOpError::Conflict(format!("missing {src}.meta")))?;
    Ok((tx, meta))
}
fn finish(
    tx: AuthoringTransaction,
    dry_run: bool,
    hook: &mut TxPreCommitHook<'_>,
    before_publish: &mut TxBeforePublishHook<'_>,
) -> Result<(Option<String>, Vec<String>), TxError> {
    if dry_run {
        Ok((None, tx.preflight(&mut |_| Ok(()))?))
    } else {
        let committed = tx.commit_with_hooks(hook, before_publish)?;
        Ok((Some(committed.transaction_id), committed.affected_paths))
    }
}

/// Move both files without reserializing the authored sidecar.
pub fn asset_mv(
    root: &Path,
    req: &AssetMvRequest,
    hook: &mut TxPreCommitHook<'_>,
) -> Result<AssetOpReport, AssetOpError> {
    asset_mv_with_hooks(root, req, hook, &mut || Ok(()))
}
pub fn asset_mv_with_hooks(
    root: &Path,
    req: &AssetMvRequest,
    hook: &mut TxPreCommitHook<'_>,
    before_publish: &mut TxBeforePublishHook<'_>,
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
    let (transaction_id, affected_paths) = finish(tx, req.dry_run, hook, before_publish)?;
    Ok(AssetOpReport {
        action: "asset_mv".into(),
        dry_run: req.dry_run,
        applied: !req.dry_run,
        asset_id: Some(meta.id()),
        preserved_asset_id: Some(meta.id()),
        transaction_id,
        affected_paths,
        diagnostics: vec![],
        would_move: moves,
        meta_diff: None,
    })
}

/// Stage the source payload only. The caller must add the destination sidecar to this transaction.
pub fn stage_asset_copy(
    tx: &mut AuthoringTransaction,
    req: &AssetCpRequest,
    meta: &AssetMeta,
) -> Result<(), AssetOpError> {
    use nara_asset::{PREFAB_IMPORTER, SCENE_IMPORTER, classify_authoring_filename};
    if let Some(SuffixClassification::Importer {
        importer: dst_importer,
        ..
    }) = classify_authoring_filename(&req.dst)
        && dst_importer != meta.importer()
    {
        return Err(AssetOpError::Conflict(format!(
            "destination '{}' requires importer '{dst_importer}', but '{}' uses '{}'",
            req.dst,
            req.src,
            meta.importer()
        )));
    }
    if matches!(meta.importer(), SCENE_IMPORTER | PREFAB_IMPORTER) {
        let mut file = tx
            .open_input(&req.src)?
            .ok_or_else(|| AssetOpError::Conflict(format!("missing {}", req.src)))?;
        let bytes = read_bounded(&mut file, MAX_SOURCE_DOCUMENT_BYTES)?;
        tx.expect_digest(&req.src, Some(blake3::hash(&bytes).into()));
        let invalid = |error| io::Error::new(io::ErrorKind::InvalidData, error);
        let source = std::str::from_utf8(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let mut document =
            SceneDocument::parse_authoring_draft_with(source, &[]).map_err(invalid)?;
        let id = nara_core::DocumentId::try_from_uuid(try_uuid_v7()?).map_err(io::Error::other)?;
        if id == document.id {
            return Err(AssetOpError::Conflict(
                "generated duplicate document UUID".into(),
            ));
        }
        document.id = id;
        let encode_path = if meta.importer() == PREFAB_IMPORTER
            && !matches!(
                classify_authoring_filename(&req.dst),
                Some(SuffixClassification::Importer {
                    importer: PREFAB_IMPORTER,
                    ..
                })
            ) {
            std::path::PathBuf::from(format!("{}.prefab.ron", req.dst))
        } else {
            std::path::PathBuf::from(&req.dst)
        };
        tx.push(TxOp::WriteFile {
            rel_path: req.dst.clone(),
            bytes: document
                .to_ron_authoring_draft_for_path(&encode_path, &[])
                .map_err(invalid)?
                .into_bytes(),
            overwrite: req.overwrite,
        });
    } else {
        tx.push(TxOp::CopyFile {
            from_rel_path: req.src.clone(),
            to_rel_path: req.dst.clone(),
            overwrite: req.overwrite,
        });
    }
    Ok(())
}

/// Copy importer settings with a new UUIDv7 and give authored documents independent identities.
pub fn asset_cp(
    root: &Path,
    req: &AssetCpRequest,
    hook: &mut TxPreCommitHook<'_>,
) -> Result<AssetOpReport, AssetOpError> {
    asset_cp_with_hooks(root, req, hook, &mut || Ok(()))
}
pub fn asset_cp_with_hooks(
    root: &Path,
    req: &AssetCpRequest,
    hook: &mut TxPreCommitHook<'_>,
    before_publish: &mut TxBeforePublishHook<'_>,
) -> Result<AssetOpReport, AssetOpError> {
    let (mut tx, meta) = transfer(root, &req.src, &req.dst)?;
    let id = fresh_id()?;
    if id == meta.id() {
        return Err(AssetOpError::Conflict("generated duplicate UUID".into()));
    }
    stage_asset_copy(&mut tx, req, &meta)?;
    tx.push(TxOp::WriteFile {
        rel_path: format!("{}.meta", req.dst),
        bytes: with_id(&meta, id)?.into_bytes(),
        overwrite: req.overwrite,
    });
    let (transaction_id, affected_paths) = finish(tx, req.dry_run, hook, before_publish)?;
    Ok(AssetOpReport {
        action: "asset_cp".into(),
        dry_run: req.dry_run,
        applied: !req.dry_run,
        asset_id: Some(id),
        preserved_asset_id: None,
        transaction_id,
        affected_paths,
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
    validate(&asset_root(root)?, asset_path)?;
    let mut tx = AuthoringTransaction::new(root)?;
    let existing = observe_meta(&mut tx, &format!("{asset_path}.meta"))?;
    proposal(
        root,
        asset_path,
        settings_or_meta,
        &mut tx,
        existing.as_ref(),
    )
}

fn proposal(
    root: &Path,
    asset_path: &str,
    settings_or_meta: Option<&str>,
    tx: &mut AuthoringTransaction,
    existing: Option<&AssetMeta>,
) -> Result<String, AssetOpError> {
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
    if AssetMeta::from_ron(raw).is_ok() {
        return Ok(raw.to_owned());
    }
    let loaded;
    let trimmed = if let Some(tuple) = settings_tuple(raw) {
        tuple
    } else {
        let normalized = raw.trim().replace('\\', "/");
        let path = normalized.strip_prefix("./").unwrap_or(&normalized);
        if path == format!("{asset_path}.meta") {
            return existing
                .map(|m| m.as_ron().to_owned())
                .ok_or_else(|| AssetOpError::InvalidMeta("missing sidecar".into()));
        }
        let mut file = tx
            .open_input(path)?
            .ok_or_else(|| AssetOpError::InvalidMeta(format!("settings file '{raw}' not found")))?;
        let bytes = read_bounded(&mut file, 64 * 1024)?;
        tx.expect_digest(path, Some(blake3::hash(&bytes).into()));
        loaded = String::from_utf8(bytes).map_err(io::Error::other)?;
        if AssetMeta::from_ron(&loaded).is_ok() {
            return Ok(loaded);
        }
        settings_tuple(&loaded).ok_or_else(|| {
            AssetOpError::InvalidMeta("expected AssetMeta(...) or settings (...) RON".into())
        })?
    };
    let importer = match &existing {
        Some(meta) => meta.importer().to_owned(),
        None => default_importer(root, asset_path)?,
    };
    let id = existing.map_or_else(fresh_id, |meta| Ok(meta.id()))?;
    let importer_json = serde_json::to_string(&importer).map_err(io::Error::other)?;
    let meta_ron =
        format!("AssetMeta(id: \"{id}\", importer: {importer_json}, settings: {trimmed}\n)\n");
    let _ = parse(meta_ron.clone())?;
    Ok(meta_ron)
}

fn settings_tuple(text: &str) -> Option<&str> {
    let mut rest = text.trim();
    // RON permits nested block comments. Only a bare tuple can supply settings.
    let mut depth = 0usize;
    loop {
        rest = rest.trim_start();
        if let Some(tail) = rest.strip_prefix("/*") {
            depth += 1;
            rest = tail;
        } else if depth > 0 {
            if let Some(tail) = rest.strip_prefix("*/") {
                depth -= 1;
                rest = tail;
            } else {
                rest = &rest[rest.chars().next()?.len_utf8()..];
            }
        } else if rest.starts_with("//") {
            rest = rest.split_once('\n')?.1;
        } else {
            break;
        }
    }
    if !rest.starts_with('(') {
        return None;
    }
    nara_asset::parse_authoring_ron::<serde::de::IgnoredAny>(rest).ok()?;
    Some(rest)
}

fn default_importer(root: &Path, asset_path: &str) -> Result<String, AssetOpError> {
    let session = crate::project::AuthoringSession::open_metadata_only(root)
        .map_err(|e| AssetOpError::Conflict(e.to_string()))?;
    let source = AssetSourcePath::new(asset_path).map_err(|_| AssetOpError::InvalidPath {
        path: asset_path.into(),
        reason: "expected a portable source path under the configured asset root",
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
    asset_apply_with_hooks(root, req, hook, &mut || Ok(()))
}
pub fn asset_apply_with_hooks(
    root: &Path,
    req: &AssetApplyRequest,
    hook: &mut TxPreCommitHook<'_>,
    before_publish: &mut TxBeforePublishHook<'_>,
) -> Result<AssetOpReport, AssetOpError> {
    apply(
        root,
        &req.asset_path,
        req.dry_run,
        req.overwrite,
        hook,
        before_publish,
        |_, _| parse(req.meta_ron.clone()),
    )
}

/// Build and publish a proposal against one guarded asset and sidecar snapshot.
pub fn asset_apply_settings_with_hooks(
    root: &Path,
    asset_path: &str,
    settings_or_meta: Option<&str>,
    dry_run: bool,
    overwrite: bool,
    pre_commit: &mut TxPreCommitHook<'_>,
    before_publish: &mut TxBeforePublishHook<'_>,
) -> Result<AssetOpReport, AssetOpError> {
    apply(
        root,
        asset_path,
        dry_run,
        overwrite,
        pre_commit,
        before_publish,
        |tx, existing| parse(proposal(root, asset_path, settings_or_meta, tx, existing)?),
    )
}

fn apply(
    root: &Path,
    asset_path: &str,
    dry_run: bool,
    overwrite: bool,
    hook: &mut TxPreCommitHook<'_>,
    before_publish: &mut TxBeforePublishHook<'_>,
    build: impl FnOnce(&mut AuthoringTransaction, Option<&AssetMeta>) -> Result<AssetMeta, AssetOpError>,
) -> Result<AssetOpReport, AssetOpError> {
    validate(&asset_root(root)?, asset_path)?;
    let mut tx = AuthoringTransaction::new(root)?;
    let mut source = tx
        .open_input(asset_path)?
        .ok_or_else(|| AssetOpError::Conflict("missing target asset".into()))?;
    tx.expect_digest(
        asset_path,
        Some(nara_core::fs::journal::hash_file(&mut source)?.into()),
    );
    let path = format!("{asset_path}.meta");
    let existing = observe_meta(&mut tx, &path)?;
    let preserved_asset_id = existing.as_ref().map(AssetMeta::id);
    let proposal = build(&mut tx, existing.as_ref())?;
    let id = match preserved_asset_id {
        Some(id) => id,
        None => fresh_id()?,
    };
    let after = with_id(&proposal, id)?;
    tx.push(TxOp::WriteFile {
        rel_path: path.clone(),
        bytes: after.as_bytes().to_vec(),
        overwrite: existing.is_some() && overwrite,
    });
    let diff = MetaDiff {
        path,
        before: existing.map(|m| m.as_ron().into()),
        after,
    };
    let (transaction_id, affected_paths) = finish(tx, dry_run, hook, before_publish)?;
    Ok(AssetOpReport {
        action: "asset_apply".into(),
        dry_run,
        applied: !dry_run,
        asset_id: Some(id),
        preserved_asset_id,
        transaction_id,
        affected_paths,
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
    fn copying_a_collider_draft_rotates_identity_and_keeps_cook_strict() {
        use nara_reflect::{ComponentSchemaVersion, ComponentTypeId, ComponentValue};
        use nara_scene::authoring::{SceneComponent, SceneEntity};
        let temp = fixture();
        let root = temp.path();
        for (suffix, importer) in [
            ("scene.ron", nara_asset::SCENE_IMPORTER),
            ("prefab.ron", nara_asset::PREFAB_IMPORTER),
        ] {
            let req = AssetCpRequest {
                src: format!("assets/a/wip.{suffix}"),
                dst: format!("assets/b/wip.{suffix}"),
                overwrite: false,
                dry_run: false,
            };
            let mut doc = SceneDocument::new(
                nara_core::DocumentId::try_from_uuid(try_uuid_v7().unwrap()).unwrap(),
            );
            let mut row = SceneEntity::new(nara_core::EntityUuid::try_random().unwrap(), "Body");
            row.components.insert(
                ComponentTypeId::new("nara.Collider3dSource"),
                SceneComponent::known(
                    ComponentSchemaVersion::ONE,
                    ComponentValue::map([("shape", ComponentValue::from("mesh_bounds"))]),
                ),
            );
            doc.entities.push(row);
            let src = root.join(&req.src);
            fs::write(
                &src,
                doc.to_ron_authoring_draft_for_path(&src, &[]).unwrap(),
            )
            .unwrap();
            let meta = AssetMeta::generated(fresh_id().unwrap(), importer).unwrap();
            fs::write(root.join(format!("{}.meta", req.src)), meta.as_ron()).unwrap();
            let copy = asset_cp(root, &req, &mut hook()).unwrap();
            let original = SceneDocument::read_authoring_draft_with(&src, &[]).unwrap();
            let copied =
                SceneDocument::read_authoring_draft_with(root.join(&req.dst), &[]).unwrap();
            assert_ne!(copy.asset_id.unwrap(), meta.id());
            assert_ne!(copied.id, original.id);
            assert_eq!(copied.entities, original.entities);
            assert!(copied.to_ron().is_err());
            #[cfg(feature = "delivery")]
            assert!(
                nara_scene::cook::cook_scene(&copied, &Default::default(), |_| Err("no prefab"))
                    .is_err()
            );
        }
    }

    #[test]
    fn copy_rotates_scene_and_prefab_ids_and_guards_the_source() {
        let temp = fixture();
        let root = temp.path();
        for (suffix, importer) in [
            ("scene.ron", nara_asset::SCENE_IMPORTER),
            ("prefab.ron", nara_asset::PREFAB_IMPORTER),
        ] {
            let req = AssetCpRequest {
                src: format!("assets/a/level.{suffix}"),
                dst: format!("assets/b/level.{suffix}"),
                overwrite: false,
                dry_run: false,
            };
            let doc = SceneDocument::new(
                nara_core::DocumentId::try_from_uuid(try_uuid_v7().unwrap()).unwrap(),
            );
            let meta = AssetMeta::generated(fresh_id().unwrap(), importer).unwrap();
            let src = root.join(&req.src);
            doc.write(&src).unwrap();
            fs::write(root.join(format!("{}.meta", req.src)), meta.as_ron()).unwrap();
            let result = asset_cp(root, &req, &mut |_| {
                fs::write(&src, "changed")?;
                Ok(())
            });
            assert!(matches!(
                result,
                Err(AssetOpError::Transaction(TxError::Conflict(_)))
            ));
            assert!(!root.join(&req.dst).exists());
            assert!(!root.join(format!("{}.meta", req.dst)).exists());
            doc.write(&src).unwrap();
            let report = asset_cp(root, &req, &mut hook()).unwrap();
            let copied = SceneDocument::read(root.join(&req.dst)).unwrap();
            let copied_meta =
                parse(fs::read_to_string(root.join(format!("{}.meta", req.dst))).unwrap()).unwrap();
            assert_ne!(copied_meta.id(), meta.id());
            assert_eq!(Some(copied_meta.id()), report.asset_id);
            assert_ne!(copied.id, doc.id);
            assert_eq!(SceneDocument::read(&src).unwrap(), doc);
        }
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

    #[test]
    fn copy_rotates_custom_suffix_documents_and_rejects_cross_importer_suffixes() {
        let temp = fixture();
        let root = temp.path();
        for (src_name, dst_name, importer, expected_header) in [
            (
                "assets/a/custom_scene.custom",
                "assets/b/custom_scene.custom",
                nara_asset::SCENE_IMPORTER,
                "Scene(",
            ),
            (
                "assets/a/custom_prefab.custom",
                "assets/b/custom_prefab.custom",
                nara_asset::PREFAB_IMPORTER,
                "Prefab(",
            ),
        ] {
            let doc = SceneDocument::new(
                nara_core::DocumentId::try_from_uuid(try_uuid_v7().unwrap()).unwrap(),
            );
            let meta = AssetMeta::generated(fresh_id().unwrap(), importer).unwrap();
            let encode_hint = if importer == nara_asset::PREFAB_IMPORTER {
                Path::new("hint.prefab.ron")
            } else {
                Path::new("hint.scene.ron")
            };
            fs::write(
                root.join(src_name),
                doc.to_ron_for_path(encode_hint, &[]).unwrap(),
            )
            .unwrap();
            fs::write(root.join(format!("{src_name}.meta")), meta.as_ron()).unwrap();

            let report = asset_cp(
                root,
                &AssetCpRequest {
                    src: src_name.into(),
                    dst: dst_name.into(),
                    overwrite: false,
                    dry_run: false,
                },
                &mut hook(),
            )
            .unwrap();
            assert!(report.applied);
            let copied_text = fs::read_to_string(root.join(dst_name)).unwrap();
            assert!(
                copied_text.trim_start().starts_with(expected_header),
                "expected {expected_header} for {importer}, got: {copied_text}"
            );
            let copied = SceneDocument::parse(&copied_text).unwrap();
            assert_ne!(copied.id, doc.id);
            let copied_meta =
                parse(fs::read_to_string(root.join(format!("{dst_name}.meta"))).unwrap()).unwrap();
            assert_ne!(copied_meta.id(), meta.id());
            assert_eq!(copied_meta.importer(), importer);
        }

        // Cross-importer suffix mismatches must be rejected cleanly without writing outputs.
        let scene_doc = SceneDocument::new(
            nara_core::DocumentId::try_from_uuid(try_uuid_v7().unwrap()).unwrap(),
        );
        let scene_meta =
            AssetMeta::generated(fresh_id().unwrap(), nara_asset::SCENE_IMPORTER).unwrap();
        scene_doc
            .write(root.join("assets/a/only.scene.ron"))
            .unwrap();
        fs::write(
            root.join("assets/a/only.scene.ron.meta"),
            scene_meta.as_ron(),
        )
        .unwrap();

        for (src, dst) in [
            ("assets/a/only.scene.ron", "assets/b/wrong.prefab.ron"),
            ("assets/a/custom_scene.custom", "assets/b/wrong2.prefab.ron"),
            ("assets/a/custom_prefab.custom", "assets/b/wrong3.scene.ron"),
            ("assets/a/hero.png", "assets/b/wrong4.scene.ron"),
        ] {
            let err = asset_cp(
                root,
                &AssetCpRequest {
                    src: src.into(),
                    dst: dst.into(),
                    overwrite: false,
                    dry_run: false,
                },
                &mut hook(),
            )
            .unwrap_err();
            assert!(
                matches!(err, AssetOpError::Conflict(_)),
                "expected Conflict for {src} -> {dst}, got {err:?}"
            );
            assert!(!root.join(dst).exists());
            assert!(!root.join(format!("{dst}.meta")).exists());
        }
    }
}
