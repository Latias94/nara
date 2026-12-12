use std::{
    fs::{self, File},
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
};

use nara_asset::{AssetMeta, BAKED_SCENE_IMPORTER, SCENE_IMPORTER, source::SourceDirectory};
use nara_core::{AssetId, vfs::write_atomic};
use serde::Deserialize;

use super::{BakeError, IndexedAsset, Inspection, generated_id, invalid};

const MAX_SIDECAR_BYTES: u64 = 1024 * 1024;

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
    if asset.meta().importer() == SCENE_IMPORTER {
        return Ok(asset);
    }
    if asset.meta().importer() != BAKED_SCENE_IMPORTER {
        return Err(invalid(format!(
            "expected an authored scene at {}",
            asset.path()
        )));
    }
    let authored = if let Some(id) = provenance(asset.meta())? {
        index.resolve_scoped(&id.to_string())?
    } else {
        // Older bakes used unit settings and the same derived identity.
        index
            .scan_report()
            .database
            .records()
            .filter_map(|row| index.indexed_asset(row))
            .find(|candidate| {
                candidate.meta().importer() == SCENE_IMPORTER
                    && baked_id(candidate.id()).is_ok_and(|id| id == asset.id())
            })
            .ok_or_else(|| {
                invalid(format!(
                    "cannot recover the authored scene for {}",
                    asset.path()
                ))
            })?
    };
    if authored.meta().importer() != SCENE_IMPORTER || baked_id(authored.id())? != asset.id() {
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
    explicit: Option<&Path>,
    authored: AssetId,
    baked: AssetId,
) -> Result<Destination, BakeError> {
    let asset_root = project.join(index.asset_root().as_str());
    let directory = match explicit {
        Some(directory) => canonical_or_pending(&project.join(directory))?,
        None => asset_root.join("baked-lighting"),
    };
    let candidate = directory
        .join(baked.to_string())
        .join(format!("{baked}.nscn"));
    if (explicit.is_none() || candidate.starts_with(&asset_root))
        && index
            .diagnostics()
            .iter()
            .any(|row| row.code == "nara.assets.duplicate_asset_id" && row.asset_id == Some(baked))
    {
        return Err(invalid(format!(
            "baked asset UUID {baked} already has multiple owners"
        )));
    }
    let mut path = candidate;
    if let Some(record) = index
        .record_for_id(baked)
        .and_then(|row| index.indexed_asset(row))
    {
        let existing = project.join(record.path());
        if explicit.is_none() || existing == path || existing.parent() == Some(directory.as_path())
        {
            check_meta(record.meta(), authored, baked)?;
            path = existing;
        } else if path.starts_with(&asset_root) {
            return Err(invalid(format!(
                "baked asset UUID {baked} is already used by {}",
                record.path()
            )));
        }
    }
    let confined = if explicit.is_none() {
        let root = index.asset_root().as_str().split('/').try_fold(
            SourceDirectory::open_root(project).map_err(invalid)?,
            |directory, name| directory.open_dir(name).map_err(invalid),
        )?;
        let parent = path
            .parent()
            .and_then(|parent| parent.strip_prefix(&asset_root).ok())
            .ok_or_else(|| invalid("default bake output must be beneath the asset root"))?;
        let components = parent
            .iter()
            .map(|part| {
                part.to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| invalid("invalid bake directory name"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut directory = root;
        let mut remaining = components.as_slice();
        while let Some((name, rest)) = remaining.split_first() {
            match directory.open_dir(name) {
                Ok(child) => directory = child,
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(invalid(error)),
            }
            remaining = rest;
        }
        if remaining.is_empty() {
            check_confined_pair(&directory, filename(&path)?, authored, baked)?;
        }
        Some((directory, remaining.to_vec()))
    } else {
        check_pair(&path, &path.with_extension("nscn.meta"), authored, baked)?;
        None
    };
    Ok(Destination { path, confined })
}

pub(super) struct Destination {
    pub(super) path: PathBuf,
    confined: Option<(SourceDirectory, Vec<String>)>,
}

impl Destination {
    pub(super) fn publish(
        self,
        meta: &Path,
        authored: AssetId,
        baked: AssetId,
        bytes: &[u8],
    ) -> Result<(), BakeError> {
        let sidecar = format!(
            "AssetMeta(id: \"{baked}\", importer: \"{BAKED_SCENE_IMPORTER}\", settings: (authored_scene: \"{authored}\"))\n"
        );
        if let Some((directory, missing)) = self.confined {
            let directory = missing.iter().try_fold(directory, |directory, part| {
                directory.ensure_authored_dir(part).map_err(invalid)
            })?;
            return publish_confined(
                &directory,
                filename(&self.path)?,
                authored,
                baked,
                bytes,
                &sidecar,
            );
        }
        publish_explicit(&self.path, meta, authored, baked, bytes, &sidecar)
    }
}

fn filename(path: &Path) -> Result<&str, BakeError> {
    path.file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("invalid bake filename"))
}

fn check_confined_pair(
    directory: &SourceDirectory,
    name: &str,
    authored: AssetId,
    baked: AssetId,
) -> Result<Option<AssetMeta>, BakeError> {
    let open = |name| match directory.open_file(name) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(invalid(error)),
    };
    match (open(name)?, open(&format!("{name}.meta"))?) {
        (None, None) => Ok(None),
        (Some(_), Some(file)) => {
            let mut sidecar = Vec::new();
            file.take(MAX_SIDECAR_BYTES + 1)
                .read_to_end(&mut sidecar)
                .map_err(invalid)?;
            if sidecar.len() as u64 > MAX_SIDECAR_BYTES {
                return Err(invalid(format!(
                    "baked scene sidecar {name}.meta exceeds the {MAX_SIDECAR_BYTES}-byte limit"
                )));
            }
            let sidecar = std::str::from_utf8(&sidecar).map_err(invalid)?;
            let meta = AssetMeta::from_ron(sidecar).map_err(invalid)?;
            check_meta(&meta, authored, baked)?;
            Ok(Some(meta))
        }
        _ => Err(invalid(format!("incomplete baked scene pair at {name}"))),
    }
}

fn publish_confined(
    directory: &SourceDirectory,
    name: &str,
    authored: AssetId,
    baked: AssetId,
    bytes: &[u8],
    sidecar: &str,
) -> Result<(), BakeError> {
    let existing = check_confined_pair(directory, name, authored, baked)?;
    let mut scene = directory.stage_file(true).map_err(invalid)?;
    scene.file().write_all(bytes).map_err(invalid)?;
    scene.file().sync_all().map_err(invalid)?;
    let mut staged_meta = if existing
        .as_ref()
        .map(provenance)
        .transpose()?
        .flatten()
        .is_none()
    {
        let mut staged = directory.stage_file(true).map_err(invalid)?;
        staged
            .file()
            .write_all(sidecar.as_bytes())
            .map_err(invalid)?;
        staged.file().sync_all().map_err(invalid)?;
        staged
            .publish(&format!("{name}.meta"), existing.is_some())
            .map_err(invalid)?;
        Some(staged)
    } else {
        None
    };
    if let Err(error) = scene.publish(name, existing.is_some()) {
        if existing.is_none()
            && let Some(meta) = staged_meta.take()
        {
            meta.remove().map_err(invalid)?;
        }
        return Err(invalid(error));
    }
    directory.sync_entries().map_err(invalid)
}

fn publish_explicit(
    output: &Path,
    meta: &Path,
    authored: AssetId,
    baked: AssetId,
    bytes: &[u8],
    sidecar: &str,
) -> Result<(), BakeError> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confined_bake_reports_oversized_sidecar_before_parsing() {
        let root = tempfile::tempdir().unwrap();
        let directory = SourceDirectory::open_root(root.path()).unwrap();
        let authored: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        let baked = baked_id(authored).unwrap();
        fs::write(root.path().join("scene.nscn"), b"scene").unwrap();
        fs::write(
            root.path().join("scene.nscn.meta"),
            vec![b' '; MAX_SIDECAR_BYTES as usize + 1],
        )
        .unwrap();
        let error = check_confined_pair(&directory, "scene.nscn", authored, baked).unwrap_err();
        assert!(
            error.to_string().contains("exceeds the 1048576-byte limit"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn confined_bake_creates_directories_with_authored_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let directory = SourceDirectory::open_root(root.path()).unwrap();
        let authored: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        let baked = baked_id(authored).unwrap();
        let reference = root.path().join("ordinary");
        fs::create_dir(&reference).unwrap();
        directory.ensure_dir(".nara").unwrap();
        let bundle = root.path().join("baked-lighting").join(baked.to_string());
        let path = bundle.join(format!("{baked}.nscn"));
        Destination {
            path: path.clone(),
            confined: Some((directory, vec!["baked-lighting".into(), baked.to_string()])),
        }
        .publish(&path.with_extension("nscn.meta"), authored, baked, b"scene")
        .unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&bundle), mode(&reference));
        assert_eq!(mode(&root.path().join("baked-lighting")), mode(&reference));
        assert_eq!(mode(&root.path().join(".nara")), mode(&reference) & 0o700);
    }
}
