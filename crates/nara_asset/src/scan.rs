use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use nara_core::{
    identity::try_uuid_v7,
    vfs::{AssetPath as VfsPath, DirAssetSource},
};

use crate::{
    AssetDatabaseError, AssetMeta, AssetMetaError, AssetRecord, AssetSourcePath, ImporterRegistry,
    ProjectAssetDatabase, StableAssetId,
    meta::{
        FRET_ATLAS_IMPORTER, FRET_DOCUMENT_IMPORTER, FRET_SHADER_IMPORTER, IMAGE_IMPORTER,
        MATERIAL_IMPORTER, MAX_META_BYTES, MODEL_IMPORTER, NAV_MESH_IMPORTER,
        POST_PROCESS_SHADER_IMPORTER, PREFAB_IMPORTER, PROPERTY_ANIMATION_IMPORTER, RAW_IMPORTER,
        SCENE_IMPORTER, SHADER_IMPORTER, SPRITE_ANIMATION_IMPORTER, TILESET_IMPORTER,
        WESL_SHADER_IMPORTER,
    },
    model::is_model_extension,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AssetScanMode {
    /// Reports missing sidecars without changing the project.
    #[default]
    ReadOnly,
    /// Creates missing sidecars in a trusted project.
    Discover,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AssetScanError {
    #[error("could not {operation} '{}': {source}", path.display())]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid asset entry '{}': {reason}", path.display())]
    InvalidEntry { path: PathBuf, reason: &'static str },
    #[error("asset '{path}' is missing its '.meta' sidecar")]
    MissingSidecar { path: AssetSourcePath },
    #[error("asset sidecar '{path}' has no matching regular source file with the same spelling")]
    OrphanSidecar { path: AssetSourcePath },
    #[error("invalid asset sidecar '{path}': {source}")]
    InvalidSidecar {
        path: VfsPath,
        #[source]
        source: AssetMetaError,
    },
    #[error(transparent)]
    Database(#[from] AssetDatabaseError),
}

/// An inventory of unambiguous assets and all rejected entries from a read-only scan.
#[derive(Debug, Default)]
pub struct AssetScanReport {
    pub database: ProjectAssetDatabase,
    pub errors: Vec<AssetScanError>,
    byte_sizes: BTreeMap<AssetSourcePath, u64>,
}

impl AssetScanReport {
    pub fn byte_size(&self, path: &AssetSourcePath) -> Option<u64> {
        self.byte_sizes.get(path).copied()
    }
}

impl ProjectAssetDatabase {
    /// Recursively indexes the selected project-relative source directories.
    ///
    /// Paths use their exact UTF-8 spelling relative to `project_root`. Missing directories are
    /// empty. Dot-prefixed entries are ignored during traversal and cannot be named as a root.
    /// Links and special files are rejected. Other regular files are sources or `.meta` sidecars.
    ///
    /// Returns the first error without a partial database. Discovery checks the inventory and
    /// all existing sidecars before writing. Each creation publishes a complete file without
    /// replacing an existing entry. A concurrent creator's sidecar is read and validated.
    /// Earlier successful creations remain on disk if a later write fails. The project should
    /// keep its source directory structure stable during the scan.
    pub fn scan(
        project_root: impl AsRef<Path>,
        roots: &[AssetSourcePath],
        mode: AssetScanMode,
    ) -> Result<Self, AssetScanError> {
        Self::scan_with_importers(project_root, roots, mode, &ImporterRegistry::default())
    }

    /// Scans a project using registered filename suffixes to choose importers for new sidecars.
    /// Existing sidecars keep their declared importer. Unregistered suffixes use the built-in
    /// discovery defaults.
    pub fn scan_with_importers(
        project_root: impl AsRef<Path>,
        roots: &[AssetSourcePath],
        mode: AssetScanMode,
        importers: &ImporterRegistry,
    ) -> Result<Self, AssetScanError> {
        let project_root = project_root.as_ref();
        let source = DirAssetSource::new(project_root)
            .map_err(|error| io_error("open project directory", project_root, error))?;
        let files = inventory(&source, roots, Err)?.files;
        let mut database = Self::default();
        let mut missing = Vec::new();

        report_orphans(&files, Err)?;
        for path in files.keys().filter(|path| !is_sidecar(path.as_str())) {
            let sidecar = sidecar_path(path)?;
            if files.contains_key(sidecar.as_str()) {
                let meta = read_sidecar(&source, &sidecar)?;
                database.insert(AssetRecord::from_meta(path.clone(), meta))?;
            } else {
                missing.push((path.clone(), sidecar));
            }
        }

        for (path, sidecar) in missing {
            if mode == AssetScanMode::ReadOnly {
                return Err(AssetScanError::MissingSidecar { path });
            }
            let importer = importers
                .importer_for_path(&path)
                .unwrap_or_else(|| default_importer(&path));
            discover_sidecar(&source, &mut database, path, &sidecar, importer)?;
        }
        Ok(database)
    }

    /// Uses the same admission rules as [`Self::scan`] and collects rejected entries without
    /// creating sidecars. Neither member of a path or identity collision is indexed.
    pub fn scan_read_only(
        source: &DirAssetSource,
        roots: &[AssetSourcePath],
    ) -> Result<AssetScanReport, AssetScanError> {
        let mut result = AssetScanReport::default();
        let mut report = |error| {
            result.errors.push(error);
            Ok(())
        };
        let inventory = inventory(source, roots, &mut report)?;
        report_orphans(&inventory.files, &mut report)?;

        let mut ids = BTreeMap::new();
        let mut duplicates = BTreeSet::new();
        let mut candidates = Vec::new();
        for (path, &byte_size) in &inventory.files {
            if is_sidecar(path.as_str()) {
                continue;
            }
            let read = || {
                let sidecar = sidecar_path(path)?;
                if !inventory.files.contains_key(sidecar.as_str()) {
                    return Err(AssetScanError::MissingSidecar { path: path.clone() });
                }
                Ok((read_sidecar(source, &sidecar)?, sidecar))
            };
            let (meta, sidecar) = match read() {
                Ok(pair) => pair,
                Err(error) => {
                    report(error)?;
                    continue;
                }
            };
            match ids.entry(meta.id()) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(path);
                }
                std::collections::btree_map::Entry::Occupied(entry) => {
                    duplicates.insert(meta.id());
                    report(
                        AssetDatabaseError::DuplicateStableId {
                            stable_id: meta.id(),
                            existing_path: (*entry.get()).clone(),
                            new_path: path.clone(),
                        }
                        .into(),
                    )?;
                }
            }
            if !inventory.is_colliding(path.as_str()) && !inventory.is_colliding(sidecar.as_str()) {
                candidates.push((AssetRecord::from_meta(path.clone(), meta), byte_size));
            }
        }

        for (record, byte_size) in candidates {
            if !duplicates.contains(&record.stable_id()) {
                result.byte_sizes.insert(record.path().clone(), byte_size);
                result.database.insert(record)?;
            }
        }
        Ok(result)
    }
}

#[derive(Default)]
struct Inventory {
    files: BTreeMap<AssetSourcePath, u64>,
    collisions: BTreeSet<AssetSourcePath>,
}

impl Inventory {
    fn is_colliding(&self, mut path: &str) -> bool {
        loop {
            if self.collisions.contains(path) {
                return true;
            }
            let Some((parent, _)) = path.rsplit_once('/') else {
                return false;
            };
            path = parent;
        }
    }
}

fn report_orphans(
    files: &BTreeMap<AssetSourcePath, u64>,
    mut report: impl FnMut(AssetScanError) -> Result<(), AssetScanError>,
) -> Result<(), AssetScanError> {
    for path in files.keys().filter(|path| is_sidecar(path.as_str())) {
        if let Some(base) = path.as_str().strip_suffix(".meta")
            && !is_sidecar(base)
            && files.contains_key(base)
        {
            continue;
        }
        report(AssetScanError::OrphanSidecar { path: path.clone() })?;
    }
    Ok(())
}

fn inventory(
    source: &DirAssetSource,
    roots: &[AssetSourcePath],
    mut report: impl FnMut(AssetScanError) -> Result<(), AssetScanError>,
) -> Result<Inventory, AssetScanError> {
    let mut pending = BTreeSet::new();
    for root in roots.iter().collect::<BTreeSet<_>>() {
        match scan_root(source, root) {
            Ok(true) => {
                pending.insert(root.clone());
            }
            Ok(false) => {}
            Err(error) => report(error)?,
        }
    }

    let mut directories = BTreeSet::new();
    let mut inventory = Inventory::default();
    while let Some(relative) = pending.pop_first() {
        if !directories.insert(relative.clone()) {
            continue;
        }
        let directory = native_path(source, relative.as_str());
        let entries = || {
            read_dir(&directory)?
                .collect::<io::Result<Vec<_>>>()
                .map_err(|error| io_error("list directory", &directory, error))
        };
        let mut entries = match entries() {
            Ok(entries) => entries,
            Err(error) => {
                report(error)?;
                continue;
            }
        };
        entries.sort_by_cached_key(fs::DirEntry::file_name);
        let mut case_folded = BTreeMap::<String, AssetSourcePath>::new();
        for entry in entries {
            let name = entry.file_name();
            if name.as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let Some(name) = name.to_str() else {
                report(invalid_entry(entry.path(), "expected a UTF-8 filename"))?;
                continue;
            };
            let path = match logical_path(format!("{relative}/{name}")) {
                Ok(path) => path,
                Err(error) => {
                    report(error)?;
                    continue;
                }
            };
            let folded = name.to_lowercase();
            if let Some(existing_path) = case_folded.get(&folded) {
                report(
                    AssetDatabaseError::CaseInsensitivePathCollision {
                        existing_path: existing_path.clone(),
                        new_path: path.clone(),
                    }
                    .into(),
                )?;
                inventory
                    .collisions
                    .extend([existing_path.clone(), path.clone()]);
            } else {
                case_folded.insert(folded, path.clone());
            }
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) => {
                    report(io_error("inspect asset entry", entry.path(), error))?;
                    continue;
                }
            };
            if is_sidecar(name) {
                if !name.ends_with(".meta") || !is_regular_file(&metadata) {
                    report(invalid_entry(
                        path.as_str(),
                        "expected a regular file with the exact suffix '.meta'",
                    ))?;
                } else {
                    inventory.files.insert(path, metadata.len());
                }
            } else if is_regular_file(&metadata) {
                inventory.files.insert(path, metadata.len());
            } else if metadata.is_dir() && !is_link(&metadata) {
                pending.insert(path);
            } else {
                report(invalid_entry(
                    path.as_str(),
                    "expected a regular file or directory without links",
                ))?;
            }
        }
    }
    Ok(inventory)
}

fn scan_root(source: &DirAssetSource, root: &AssetSourcePath) -> Result<bool, AssetScanError> {
    validate_portable_path(root.as_str())?;
    if root.as_str().split('/').any(|part| part.starts_with('.')) {
        return Err(invalid_entry(
            root.as_str(),
            "asset roots must not name hidden directories",
        ));
    }
    let mut parent = source.root().to_path_buf();
    for name in root.as_str().split('/') {
        let Some(entry) = find_exact_entry(&parent, OsStr::new(name))? else {
            return Ok(false);
        };
        parent = entry.path();
        let metadata = entry
            .metadata()
            .map_err(|error| io_error("inspect source directory", &parent, error))?;
        if !metadata.is_dir() || is_link(&metadata) || is_sidecar(name) {
            return Err(invalid_entry(
                parent,
                "expected a source directory without links or the reserved '.meta' suffix",
            ));
        }
    }
    Ok(true)
}

fn discover_sidecar(
    source: &DirAssetSource,
    database: &mut ProjectAssetDatabase,
    path: AssetSourcePath,
    sidecar: &VfsPath,
    importer: &str,
) -> Result<(), AssetScanError> {
    let asset = native_path(source, path.as_str());
    let metadata = fs::symlink_metadata(&asset)
        .map_err(|error| io_error("inspect asset before creating its sidecar", &asset, error))?;
    if !is_regular_file(&metadata) {
        return Err(invalid_entry(asset, "expected a regular asset file"));
    }

    let target = native_path(source, sidecar.as_str());
    let id = try_uuid_v7()
        .map(StableAssetId::from_uuid)
        .map_err(|error| io_error("generate asset UUID", &target, error))?;
    let meta = AssetMeta::generated(id, importer)
        .map_err(|error| io_error("encode asset sidecar", &target, io::Error::other(error)))?;
    let proposed = AssetRecord::from_meta(path.clone(), meta.clone());
    database.validate_insert(&proposed)?;
    if publish_sidecar(&target, meta.as_ron().as_bytes())? {
        database.insert(proposed)?;
    } else {
        let exact = match (target.parent(), target.file_name()) {
            (Some(parent), Some(name)) => find_exact_entry(parent, name)?.is_some(),
            _ => false,
        };
        if !exact {
            return Err(invalid_entry(
                target,
                "concurrent sidecar did not have the exact expected spelling",
            ));
        }
        database.insert(AssetRecord::from_meta(path, read_sidecar(source, sidecar)?))?;
    }
    Ok(())
}

fn publish_sidecar(target: &Path, bytes: &[u8]) -> Result<bool, AssetScanError> {
    fn publish(target: &Path, bytes: &[u8]) -> io::Result<bool> {
        let parent = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if fs::canonicalize(parent)? != parent {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "sidecar parent no longer matches the scanned directory",
            ));
        }
        let mut temporary = tempfile::Builder::new()
            .prefix(".nara-meta-")
            .tempfile_in(parent)?;
        temporary.write_all(bytes)?;
        temporary.as_file().sync_all()?;
        match temporary.persist_noclobber(target) {
            Ok(_) => Ok(true),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error.error),
        }
    }

    publish(target, bytes).map_err(|error| io_error("create asset sidecar", target, error))
}

fn read_sidecar(source: &DirAssetSource, path: &VfsPath) -> Result<AssetMeta, AssetScanError> {
    let native = native_path(source, path.as_str());
    let io = |error| io_error("read asset sidecar", &native, error);
    let metadata = fs::symlink_metadata(&native).map_err(io)?;
    if !is_regular_file(&metadata) {
        return Err(invalid_entry(native, "expected a regular asset sidecar"));
    }
    let mut bytes = Vec::new();
    source
        .open(path)
        .map_err(io)?
        .take(MAX_META_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    let parse = || {
        if bytes.len() > MAX_META_BYTES {
            return Err(AssetMetaError::TooLarge);
        }
        let text =
            String::from_utf8(bytes).map_err(|error| AssetMetaError::Utf8(error.utf8_error()))?;
        AssetMeta::from_ron(text)
    };
    parse().map_err(|source| AssetScanError::InvalidSidecar {
        path: path.clone(),
        source,
    })
}

fn default_importer(path: &AssetSourcePath) -> &'static str {
    let name = path.as_str().to_ascii_lowercase();
    if name.ends_with(".png") {
        IMAGE_IMPORTER
    } else if name.ends_with(".ogg") || name.ends_with(".wav") {
        crate::meta::AUDIO_IMPORTER
    } else if name.ends_with(".ttf") || name.ends_with(".otf") || name.ends_with(".ttc") {
        crate::meta::FONT_IMPORTER
    } else if name.ends_with(".scene.ron") {
        SCENE_IMPORTER
    } else if name.ends_with(".prefab.ron") {
        PREFAB_IMPORTER
    } else if name.ends_with(".material.ron") {
        MATERIAL_IMPORTER
    } else if name.ends_with(".tileset.ron") {
        TILESET_IMPORTER
    } else if name.ends_with(".sanim.ron") {
        SPRITE_ANIMATION_IMPORTER
    } else if name.ends_with(".anim.ron") {
        PROPERTY_ANIMATION_IMPORTER
    } else if name.ends_with(".nav.ron") {
        NAV_MESH_IMPORTER
    } else if name.ends_with(".fret") {
        FRET_DOCUMENT_IMPORTER
    } else if name.ends_with(".atlas.json") {
        FRET_ATLAS_IMPORTER
    } else if name.ends_with(".ui.wgsl") || name.ends_with(".ui.wesl") {
        FRET_SHADER_IMPORTER
    } else if name.ends_with(".wgsl") {
        SHADER_IMPORTER
    } else if name.ends_with(".post.wesl") {
        POST_PROCESS_SHADER_IMPORTER
    } else if name.ends_with(".wesl") {
        WESL_SHADER_IMPORTER
    } else if name
        .rsplit_once('.')
        .is_some_and(|(_, extension)| is_model_extension(extension))
    {
        MODEL_IMPORTER
    } else {
        RAW_IMPORTER
    }
}

fn is_sidecar(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("meta"))
}

fn sidecar_path(path: &AssetSourcePath) -> Result<VfsPath, AssetScanError> {
    let sidecar = path.meta_path();
    VfsPath::new(sidecar.as_str())
        .map_err(|_| invalid_entry(sidecar, "expected a portable project-relative sidecar path"))
}

fn logical_path(path: String) -> Result<AssetSourcePath, AssetScanError> {
    validate_portable_path(&path)?;
    AssetSourcePath::new(path.as_str())
        .map_err(|_| invalid_entry(path, "expected a portable project-relative asset path"))
}

fn validate_portable_path(path: &str) -> Result<(), AssetScanError> {
    VfsPath::new(path)
        .map(|_| ())
        .map_err(|_| invalid_entry(path, "expected a portable project-relative asset path"))
}

fn native_path(source: &DirAssetSource, relative: &str) -> PathBuf {
    let mut path = source.root().to_path_buf();
    path.extend(relative.split('/'));
    path
}

fn read_dir(path: &Path) -> Result<fs::ReadDir, AssetScanError> {
    fs::read_dir(path).map_err(|error| io_error("list directory", path, error))
}

fn find_exact_entry(
    directory: &Path,
    name: &OsStr,
) -> Result<Option<fs::DirEntry>, AssetScanError> {
    for entry in read_dir(directory)? {
        let entry = entry.map_err(|error| io_error("list directory", directory, error))?;
        if entry.file_name() == name {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}

fn io_error(
    operation: &'static str,
    path: impl Into<PathBuf>,
    source: io::Error,
) -> AssetScanError {
    AssetScanError::Io {
        operation,
        path: path.into(),
        source,
    }
}

fn invalid_entry(path: impl Into<PathBuf>, reason: &'static str) -> AssetScanError {
    AssetScanError::InvalidEntry {
        path: path.into(),
        reason,
    }
}

fn is_regular_file(metadata: &fs::Metadata) -> bool {
    metadata.is_file() && !is_link(metadata)
}

pub(crate) fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_discovery_race_adopts_the_winner_and_cleans_up_its_own_temporary_file() {
        let root = tempfile::tempdir().unwrap();
        let path = AssetSourcePath::new("ship.png").unwrap();
        let sidecar = sidecar_path(&path).unwrap();
        fs::write(root.path().join(path.as_str()), []).unwrap();
        let winner = concat!(
            "AssetMeta(id: \"0193a100-1111-7000-8000-000000000001\", ",
            "importer: \"nara.image\", settings: ())\n"
        );
        fs::write(root.path().join(sidecar.as_str()), winner).unwrap();

        let source = DirAssetSource::new(root.path()).unwrap();
        let mut database = ProjectAssetDatabase::default();
        discover_sidecar(
            &source,
            &mut database,
            path.clone(),
            &sidecar,
            IMAGE_IMPORTER,
        )
        .unwrap();
        let record = database.record_for_path(&path).unwrap();
        assert_eq!(record.meta().unwrap().as_ron(), winner);
        assert_eq!(
            fs::read_to_string(root.path().join(sidecar.as_str())).unwrap(),
            winner
        );
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    }
}
