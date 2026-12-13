use std::{
    fs::{self, File},
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
};

use nara_asset::{
    AssetMeta, BAKED_SCENE_IMPORTER,
    source::{SourceDirectory, StagedSourceFile},
};
use nara_cook::{process::wait_for_lock, source::baked_scene_provenance};
use nara_core::{AssetId, vfs::write_atomic};

use super::{BakeError, Inspection, invalid, io_at};

const MAX_SIDECAR_BYTES: u64 = 1024 * 1024;

pub(super) fn lock(project: &Path, stop: impl Fn() -> bool) -> Result<File, BakeError> {
    let state_path = project.join(".nara");
    let lock_path = state_path.join("bake-lighting.lock");
    let root = SourceDirectory::open_root(project)
        .map_err(io_at(project, "open the project directory"))?;
    let state = root
        .ensure_dir(".nara")
        .map_err(io_at(&state_path, "open the project state directory"))?;
    let lock = state
        .lock_file("bake-lighting.lock")
        .map_err(io_at(&lock_path, "open the bake lock"))?;
    if !wait_for_lock(|| lock.try_lock(), &stop)
        .map_err(io_at(&lock_path, "acquire the bake lock"))?
        || stop()
    {
        return Err(BakeError::Interrupted);
    }
    Ok(lock)
}

pub(super) fn baked_id(authored: AssetId) -> Result<AssetId, BakeError> {
    nara_cook::source::baked_scene_id(authored)
        .ok_or_else(|| invalid("missing generated bake identity"))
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
        let mut root = SourceDirectory::open_root(project)
            .map_err(io_at(project, "open the project directory"))?;
        let mut current = project.to_owned();
        for name in index.asset_root().as_str().split('/') {
            current.push(name);
            root = root
                .open_dir(name)
                .map_err(io_at(&current, "open the asset directory"))?;
        }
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
            current.push(name);
            match directory.open_dir(name) {
                Ok(child) => directory = child,
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(io_at(&current, "open the bake output directory")(error)),
            }
            remaining = rest;
        }
        if remaining.is_empty() {
            check_confined_pair(&directory, &path, authored, baked)?;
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
            let mut resolved = directory;
            let mut remaining = self
                .path
                .ancestors()
                .skip(1)
                .take(missing.len())
                .collect::<Vec<_>>();
            for part in missing {
                let path = remaining
                    .pop()
                    .expect("missing components are parents of the output");
                resolved = resolved
                    .ensure_authored_dir(&part)
                    .map_err(io_at(path, "create the bake output directory"))?;
            }
            return publish_confined(&resolved, &self.path, authored, baked, bytes, &sidecar);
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
    path: &Path,
    authored: AssetId,
    baked: AssetId,
) -> Result<bool, BakeError> {
    let meta = path.with_extension("nscn.meta");
    let open = |path: &Path| match directory.open_file(filename(path)?) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_at(path, "open the baked output")(error)),
    };
    match (open(path)?, open(&meta)?) {
        (None, None) => Ok(false),
        (Some(_), Some(file)) => {
            let meta = read_sidecar(file, &meta)?;
            check_meta(&meta, authored, baked)?;
            Ok(true)
        }
        _ => Err(invalid(format!(
            "incomplete baked scene pair at {}",
            path.display()
        ))),
    }
}

fn publish_confined(
    directory: &SourceDirectory,
    path: &Path,
    authored: AssetId,
    baked: AssetId,
    bytes: &[u8],
    sidecar: &str,
) -> Result<(), BakeError> {
    let existing = check_confined_pair(directory, path, authored, baked)?;
    let mut scene = stage(directory, path, bytes)?;
    let meta_path = path.with_extension("nscn.meta");
    let staged_meta = if existing {
        None
    } else {
        let mut staged = stage(directory, &meta_path, sidecar.as_bytes())?;
        staged
            .publish(filename(&meta_path)?, false)
            .map_err(io_at(&meta_path, "publish the baked sidecar"))?;
        Some(staged)
    };
    if let Err(error) = scene.publish(filename(path)?, existing) {
        if let Some(meta) = staged_meta {
            meta.remove()
                .map_err(io_at(&meta_path, "remove the uncommitted baked sidecar"))?;
        }
        return Err(io_at(path, "publish the baked scene")(error));
    }
    directory
        .sync_entries()
        .map_err(io_at(path, "sync the bake output directory"))
}

fn stage<'a>(
    directory: &'a SourceDirectory,
    path: &Path,
    bytes: &[u8],
) -> Result<StagedSourceFile<'a>, BakeError> {
    let mut file = directory
        .stage_file(true)
        .map_err(io_at(path, "stage the baked output"))?;
    file.file()
        .write_all(bytes)
        .map_err(io_at(path, "write the baked output"))?;
    file.file()
        .sync_all()
        .map_err(io_at(path, "sync the baked output"))?;
    Ok(file)
}

fn publish_explicit(
    output: &Path,
    meta: &Path,
    authored: AssetId,
    baked: AssetId,
    bytes: &[u8],
    sidecar: &str,
) -> Result<(), BakeError> {
    if check_pair(output, meta, authored, baked)? {
        return write_atomic(output, bytes).map_err(io_at(output, "replace the baked scene"));
    }
    let bundle = output
        .parent()
        .ok_or_else(|| invalid("missing baked scene directory"))?;
    let directory = bundle
        .parent()
        .ok_or_else(|| invalid("missing bake output directory"))?;
    fs::create_dir_all(directory).map_err(io_at(directory, "create the bake output directory"))?;
    let staged = tempfile::Builder::new()
        .prefix(".nara-bake-")
        .tempdir_in(directory)
        .map_err(io_at(directory, "stage the bake output directory"))?;
    write_atomic(&staged.path().join(format!("{baked}.nscn")), bytes)
        .map_err(io_at(output, "stage the baked scene"))?;
    write_atomic(
        &staged.path().join(format!("{baked}.nscn.meta")),
        sidecar.as_bytes(),
    )
    .map_err(io_at(meta, "stage the baked sidecar"))?;
    // A directory rename publishes both files together. An already published pair is nonempty.
    fs::rename(staged.path(), bundle).map_err(io_at(bundle, "publish the baked output directory"))
}

fn check_pair(
    output: &Path,
    meta: &Path,
    authored: AssetId,
    baked: AssetId,
) -> Result<bool, BakeError> {
    match (regular_file(output)?, regular_file(meta)?) {
        (false, false) => Ok(false),
        (true, true) => {
            let sidecar = read_sidecar(
                File::open(meta).map_err(io_at(meta, "open the baked sidecar"))?,
                meta,
            )?;
            check_meta(&sidecar, authored, baked)?;
            Ok(true)
        }
        _ => Err(invalid(format!(
            "incomplete baked scene pair at {}",
            output.display()
        ))),
    }
}

fn read_sidecar(file: File, path: &Path) -> Result<AssetMeta, BakeError> {
    let mut sidecar = Vec::new();
    file.take(MAX_SIDECAR_BYTES + 1)
        .read_to_end(&mut sidecar)
        .map_err(io_at(path, "read the baked sidecar"))?;
    if sidecar.len() as u64 > MAX_SIDECAR_BYTES {
        return Err(invalid(format!(
            "baked scene sidecar {} exceeds the {MAX_SIDECAR_BYTES}-byte limit",
            path.display()
        )));
    }
    AssetMeta::from_ron(std::str::from_utf8(&sidecar).map_err(invalid)?).map_err(invalid)
}

fn check_meta(meta: &AssetMeta, authored: AssetId, baked: AssetId) -> Result<(), BakeError> {
    if baked_scene_provenance(meta, baked).map_err(invalid)? != authored {
        return Err(invalid(format!(
            "asset UUID {baked} belongs to a different source"
        )));
    }
    Ok(())
}

fn regular_file(path: &Path) -> Result<bool, BakeError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(invalid(format!(
            "expected a regular bake output at {}",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_at(path, "inspect the baked output")(error)),
    }
}

fn canonical_or_pending(path: &Path) -> Result<PathBuf, BakeError> {
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(parent) => return Ok(parent.join(path.strip_prefix(ancestor).map_err(invalid)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_at(ancestor, "resolve the bake output directory")(error)),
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
    fn bake_reports_oversized_sidecars_in_both_output_modes() {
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
        for result in [
            check_confined_pair(&directory, Path::new("scene.nscn"), authored, baked),
            check_pair(
                &root.path().join("scene.nscn"),
                &root.path().join("scene.nscn.meta"),
                authored,
                baked,
            ),
        ] {
            let error = result.unwrap_err();
            assert!(
                error.to_string().contains("exceeds the 1048576-byte limit"),
                "{error}"
            );
        }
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
