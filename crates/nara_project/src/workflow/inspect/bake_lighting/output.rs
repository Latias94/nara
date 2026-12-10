use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use nara_asset::{AssetMeta, BAKED_SCENE_IMPORTER, SCENE_IMPORTER, source::SourceDirectory};
use nara_core::{AssetId, vfs::write_atomic};
use serde::Deserialize;

use super::{BakeError, IndexedAsset, Inspection, generated_id, invalid};

#[derive(Deserialize)]
struct BakedSceneSettings {
    authored_scene: AssetId,
}

pub(super) fn lock(project: &Path) -> Result<File, BakeError> {
    let root = SourceDirectory::open_root(project).map_err(invalid)?;
    let state = root.ensure_dir(".nara").map_err(invalid)?;
    let lock = state.lock_file("bake-lighting.lock").map_err(invalid)?;
    lock.lock().map_err(invalid)?;
    Ok(lock)
}

pub(super) fn baked_id(authored: AssetId) -> Result<AssetId, BakeError> {
    AssetId::try_from_uuid(generated_id(authored, "nara.bake-lighting.scene")?.as_uuid())
        .map_err(invalid)
}

pub(super) fn authored_scene<'a>(
    index: &'a Inspection,
    asset: IndexedAsset<'a>,
) -> Result<IndexedAsset<'a>, BakeError> {
    if asset.meta.importer() == SCENE_IMPORTER {
        return Ok(asset);
    }
    if asset.meta.importer() != BAKED_SCENE_IMPORTER {
        return Err(invalid(format!(
            "expected an authored scene at {}",
            asset.path()
        )));
    }
    let authored = if let Some(id) = provenance(asset.meta)? {
        index.resolve_scoped(&id.to_string())?
    } else {
        // Older bakes used unit settings and the same derived identity.
        index
            .scan
            .database
            .records()
            .filter_map(|row| index.indexed_asset(row))
            .find(|candidate| {
                candidate.meta.importer() == SCENE_IMPORTER
                    && baked_id(candidate.id).is_ok_and(|id| id == asset.id)
            })
            .ok_or_else(|| {
                invalid(format!(
                    "cannot recover the authored scene for {}",
                    asset.path()
                ))
            })?
    };
    if authored.meta.importer() != SCENE_IMPORTER || baked_id(authored.id)? != asset.id {
        return Err(invalid(format!(
            "invalid authored scene identity in {}.meta",
            asset.path()
        )));
    }
    Ok(authored)
}

pub(super) fn destination(
    index: &Inspection,
    project: &Path,
    directory: &Path,
    authored: AssetId,
    baked: AssetId,
    reuse: bool,
) -> Result<PathBuf, BakeError> {
    let directory = canonical_or_pending(directory)?;
    let candidate = directory
        .join(baked.to_string())
        .join(format!("{baked}.nscn"));
    let asset_root = project.join(index.asset_root.as_str());
    if (reuse || candidate.starts_with(asset_root))
        && index
            .diagnostics()
            .iter()
            .any(|row| row.code == "nara.assets.duplicate_asset_id" && row.asset_id == Some(baked))
    {
        return Err(invalid(format!(
            "baked asset UUID {baked} already has multiple owners"
        )));
    }
    if let Some(record) = index
        .record_for_id(baked)
        .and_then(|row| index.indexed_asset(row))
    {
        let existing = project.join(record.path());
        if reuse || existing == candidate || existing.parent() == Some(directory.as_path()) {
            check_meta(record.meta, authored, baked)?;
            return Ok(existing);
        }
        if candidate.starts_with(project.join(index.asset_root.as_str())) {
            return Err(invalid(format!(
                "baked asset UUID {baked} is already used by {}",
                record.path()
            )));
        }
    }
    let meta = candidate.with_extension("nscn.meta");
    check_pair(&candidate, &meta, authored, baked)?;
    Ok(candidate)
}

pub(super) fn publish(
    output: &Path,
    meta: &Path,
    authored: AssetId,
    baked: AssetId,
    bytes: &[u8],
) -> Result<(), BakeError> {
    let sidecar = format!(
        "AssetMeta(id: \"{baked}\", importer: \"{BAKED_SCENE_IMPORTER}\", settings: (authored_scene: \"{authored}\"))\n"
    );
    if let Some(existing) = check_pair(output, meta, authored, baked)? {
        // Provenance is immutable for a baked UUID. Existing readers retain a valid pair while
        // the scene is replaced, including when upgrading equivalent legacy sidecar metadata.
        if provenance(&existing)?.is_none() {
            write_atomic(meta, sidecar.as_bytes()).map_err(invalid)?;
        }
        return write_atomic(output, bytes).map_err(invalid);
    }
    let bundle = output
        .parent()
        .ok_or_else(|| invalid("missing baked scene directory"))?;
    let directory = bundle
        .parent()
        .ok_or_else(|| invalid("missing bake output directory"))?;
    fs::create_dir_all(directory).map_err(invalid)?;
    let staged = tempfile::Builder::new()
        .prefix(".nara-bake-")
        .tempdir_in(directory)
        .map_err(invalid)?;
    write_atomic(&staged.path().join(format!("{baked}.nscn")), bytes).map_err(invalid)?;
    write_atomic(
        &staged.path().join(format!("{baked}.nscn.meta")),
        sidecar.as_bytes(),
    )
    .map_err(invalid)?;
    // A directory rename publishes both files together. An already published pair is nonempty.
    fs::rename(staged.path(), bundle).map_err(invalid)
}

fn check_pair(
    output: &Path,
    meta: &Path,
    authored: AssetId,
    baked: AssetId,
) -> Result<Option<AssetMeta>, BakeError> {
    match (regular_file(output)?, regular_file(meta)?) {
        (false, false) => Ok(None),
        (true, true) => {
            let sidecar =
                AssetMeta::from_ron(fs::read_to_string(meta).map_err(invalid)?).map_err(invalid)?;
            check_meta(&sidecar, authored, baked)?;
            Ok(Some(sidecar))
        }
        _ => Err(invalid(format!(
            "incomplete baked scene pair at {}",
            output.display()
        ))),
    }
}

fn check_meta(meta: &AssetMeta, authored: AssetId, baked: AssetId) -> Result<(), BakeError> {
    if meta.id().as_uuid() != baked.as_uuid()
        || meta.importer() != BAKED_SCENE_IMPORTER
        || provenance(meta)?.is_some_and(|id| id != authored)
    {
        return Err(invalid(format!(
            "asset UUID {baked} belongs to a different source"
        )));
    }
    Ok(())
}

fn provenance(meta: &AssetMeta) -> Result<Option<AssetId>, BakeError> {
    if meta.settings::<()>().is_ok() {
        Ok(None)
    } else {
        meta.settings::<BakedSceneSettings>()
            .map(|settings| Some(settings.authored_scene))
            .map_err(invalid)
    }
}

fn regular_file(path: &Path) -> Result<bool, BakeError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(invalid(format!(
            "expected a regular bake output at {}",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(invalid(error)),
    }
}

fn canonical_or_pending(path: &Path) -> Result<PathBuf, BakeError> {
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(parent) => return Ok(parent.join(path.strip_prefix(ancestor).map_err(invalid)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(invalid(error)),
        }
    }
    Err(invalid(format!(
        "cannot resolve bake directory {}",
        path.display()
    )))
}
