use std::{
    fs::File,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use nara_asset::{
    AssetMeta, BAKED_SCENE_IMPORTER,
    source::{SourceDirectory, StagedSourceFile},
};
use nara_cook::{
    baked_scene::{BakedSceneFreshness, freshness_filename},
    source::baked_scene_provenance,
};
use nara_core::{
    AssetId, ProjectWorkspaceLayout,
    vfs::{wait_for_lock, write_atomic},
};

use super::{BakeError, Inspection, invalid, io_at};

mod transaction;
use transaction::{Bundle, optional};

const MAX_SIDECAR_BYTES: u64 = 1024 * 1024;

pub(super) fn lock(project: &Path, stop: impl Fn() -> bool) -> Result<File, BakeError> {
    let layout = ProjectWorkspaceLayout::new(project);
    let locks_path = layout.locks_dir();
    let lock_path = layout.bake_lighting_lock();
    let root = SourceDirectory::open_root(project)
        .map_err(io_at(project, "open the project directory"))?;
    let locks = root
        .ensure_durable_nested_dir(ProjectWorkspaceLayout::LOCKS_COMPONENTS)
        .map_err(io_at(&locks_path, "open the project lock directory"))?;
    let lock = locks
        .lock_file(ProjectWorkspaceLayout::BAKE_LIGHTING_LOCK_FILE)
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
    let asset_root = nara_core::vfs::join_native_path(project, index.asset_root().as_str());
    let directory = match explicit {
        Some(directory) => {
            let joined = nara_core::vfs::join_native_path(project, directory);
            nara_core::vfs::canonical_path(&joined)
                .map_err(io_at(&joined, "resolve the bake output directory"))?
        }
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
        let existing = nara_core::vfs::join_native_path(project, record.path());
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
            check_destination(&directory, &path, authored, baked)?;
        }
        Some((directory, remaining.to_vec()))
    } else {
        let parent = path
            .parent()
            .ok_or_else(|| invalid("missing baked scene directory"))?;
        if let Some(directory) = optional(SourceDirectory::open_root(parent))
            .map_err(io_at(parent, "open the bake output directory"))?
        {
            check_destination(&directory, &path, authored, baked)?;
        }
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
        baked: AssetId,
        bytes: &[u8],
        freshness: &BakedSceneFreshness,
    ) -> Result<(), BakeError> {
        let manifest = freshness.encode(baked).map_err(invalid)?;
        self.publish_files(meta, freshness.authored_scene_id, baked, bytes, &manifest)
    }

    fn publish_files(
        self,
        meta: &Path,
        authored: AssetId,
        baked: AssetId,
        bytes: &[u8],
        manifest: &[u8],
    ) -> Result<(), BakeError> {
        let sidecar = format!(
            "AssetMeta(id: \"{baked}\", importer: \"{BAKED_SCENE_IMPORTER}\", settings: (authored_scene: \"{authored}\", freshness: true))\n"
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
                    .ensure_durable_authored_dir(&part)
                    .map_err(io_at(path, "create the bake output directory"))?;
            }
            return publish_confined(
                &resolved, &self.path, authored, baked, bytes, &sidecar, manifest,
            );
        }
        publish_explicit(&self.path, meta, authored, baked, bytes, &sidecar, manifest)
    }
}

fn filename(path: &Path) -> Result<&str, BakeError> {
    path.file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("invalid bake filename"))
}

fn check_destination(
    directory: &SourceDirectory,
    path: &Path,
    authored: AssetId,
    baked: AssetId,
) -> Result<(), BakeError> {
    if !Bundle::new(directory, path, baked).has_pending()? {
        check_confined_pair(directory, path, authored, baked)?;
    }
    Ok(())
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
    manifest: &[u8],
) -> Result<(), BakeError> {
    let bundle = Bundle::new(directory, path, baked);
    bundle.recover()?;
    let existing = check_confined_pair(directory, path, authored, baked)?;
    bundle.publish(
        [sidecar.as_bytes(), manifest, bytes],
        existing,
        |file, name, replace| file.publish(name, replace),
    )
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

fn ensure_output_directory(directory: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut current = directory;
    let mut parent = loop {
        match SourceDirectory::open_root(current) {
            Ok(dir) => break dir,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let Some((name, next)) = current
                    .file_name()
                    .and_then(|n| n.to_str())
                    .zip(current.parent())
                else {
                    return Err(err);
                };
                missing.push(name);
                current = next;
            }
            Err(err) => return Err(err),
        }
    };
    for name in missing.into_iter().rev() {
        parent = parent.ensure_durable_authored_dir(name)?;
    }
    Ok(())
}

fn publish_explicit(
    output: &Path,
    meta: &Path,
    authored: AssetId,
    baked: AssetId,
    bytes: &[u8],
    sidecar: &str,
    manifest: &[u8],
) -> Result<(), BakeError> {
    let bundle = output
        .parent()
        .ok_or_else(|| invalid("missing baked scene directory"))?;
    if let Some(directory) = optional(SourceDirectory::open_root(bundle))
        .map_err(io_at(bundle, "open the bake output directory"))?
    {
        return publish_confined(
            &directory, output, authored, baked, bytes, sidecar, manifest,
        );
    }
    let directory = bundle
        .parent()
        .ok_or_else(|| invalid("missing bake output directory"))?;
    ensure_output_directory(directory)
        .map_err(io_at(directory, "create the bake output directory"))?;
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
    let manifest_name = freshness_filename(baked);
    write_atomic(&staged.path().join(&manifest_name), manifest).map_err(io_at(
        &bundle.join(manifest_name),
        "stage the baked freshness manifest",
    ))?;
    // Atomic no-replace directory publication preserves any concurrent empty/nonempty target.
    nara_core::fs::publish_dir_noreplace(staged.path(), bundle)
        .map_err(io_at(bundle, "publish the baked output directory"))?;
    let _ = staged.keep();
    nara_core::vfs::sync_parent_directory(bundle)
        .map_err(io_at(bundle, "sync the bake output directory"))
}

fn read_sidecar(mut file: File, path: &Path) -> Result<AssetMeta, BakeError> {
    let sidecar =
        nara_core::vfs::read_bounded(&mut file, MAX_SIDECAR_BYTES as usize).map_err(|error| {
            if error.kind() == io::ErrorKind::FileTooLarge {
                invalid(format!(
                    "baked scene sidecar {} exceeds the {MAX_SIDECAR_BYTES}-byte limit",
                    path.display()
                ))
            } else {
                io_at(path, "read the baked sidecar")(error)
            }
        })?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
        for path in [
            Path::new("scene.nscn").to_owned(),
            root.path().join("scene.nscn"),
        ] {
            let result = check_confined_pair(&directory, &path, authored, baked);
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
        .publish_files(
            &path.with_extension("nscn.meta"),
            authored,
            baked,
            b"scene",
            b"manifest",
        )
        .unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&bundle), mode(&reference));
        assert_eq!(mode(&root.path().join("baked-lighting")), mode(&reference));
        assert_eq!(mode(&root.path().join(".nara")), mode(&reference) & 0o700);
    }

    #[test]
    fn bake_lock_lives_in_canonical_run_locks_tier() {
        let root = tempfile::tempdir().unwrap();
        let _guard = lock(root.path(), || false).unwrap();
        assert!(
            ProjectWorkspaceLayout::new(root.path())
                .bake_lighting_lock()
                .is_file()
        );
    }
}
