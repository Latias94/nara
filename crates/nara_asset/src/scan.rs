use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

#[cfg(feature = "cook")]
use std::io::Write as _;

use nara_core::{
    identity::try_uuid_v7,
    vfs::{AssetPath as VfsPath, DirAssetSource},
};

use crate::{
    AssetDatabaseError, AssetMeta, AssetMetaError, AssetRecord, AssetSourcePath, ImporterRegistry,
    ProjectAssetDatabase, RAW_IMPORTER, StableAssetId, SuffixClassification,
    source::{ReadMetaError, read_meta},
};

#[cfg(feature = "cook")]
use crate::source::SourceDirectory as RepairDirectory;
#[cfg(not(feature = "cook"))]
use repair_directory::RepairDirectory;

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
    #[error(
        "asset '{path}' has an ambiguous '.{suffix}' suffix: {reason}. Declare an importer in its '.meta' sidecar or register a matching suffix"
    )]
    AmbiguousImporter {
        path: AssetSourcePath,
        suffix: &'static str,
        reason: &'static str,
    },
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

    /// Scans a project using the most specific registered or built-in suffix for new sidecars.
    /// Registrations win ties. Existing sidecars keep their declared importer.
    pub fn scan_with_importers(
        project_root: impl AsRef<Path>,
        roots: &[AssetSourcePath],
        mode: AssetScanMode,
        importers: &ImporterRegistry,
    ) -> Result<Self, AssetScanError> {
        let project_root = project_root.as_ref();
        let source = DirAssetSource::new(project_root)
            .map_err(|error| io_error("open project directory", project_root, error))?;
        let mut repair_root = (mode == AssetScanMode::Discover)
            .then(|| RepairDirectory::open_root(source.root()))
            .transpose()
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

        let Some(ref mut repair_root) = repair_root else {
            return match missing.into_iter().next() {
                Some((path, _)) => Err(AssetScanError::MissingSidecar { path }),
                None => Ok(database),
            };
        };

        let discoveries = missing
            .into_iter()
            .map(|(path, sidecar)| {
                let importer = match importers.classify_for_discovery(&path) {
                    Some(SuffixClassification::Importer { importer, .. }) => importer,
                    Some(SuffixClassification::RequiresExplicitMeta { suffix, reason }) => {
                        return Err(AssetScanError::AmbiguousImporter {
                            path,
                            suffix,
                            reason,
                        });
                    }
                    None => RAW_IMPORTER,
                };
                Ok((path, sidecar, importer))
            })
            .collect::<Result<Vec<_>, _>>()?;
        for (path, sidecar, importer) in discoveries {
            discover_sidecar(
                &source,
                repair_root,
                &mut database,
                path,
                &sidecar,
                importer,
            )?;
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
    repair_root: &mut RepairDirectory,
    database: &mut ProjectAssetDatabase,
    path: AssetSourcePath,
    sidecar: &VfsPath,
    importer: &str,
) -> Result<(), AssetScanError> {
    let asset = native_path(source, path.as_str());
    let (directory, name) = path
        .as_str()
        .rsplit_once('/')
        .unwrap_or(("", path.as_str()));
    let sidecar_name = sidecar.as_str().rsplit('/').next().unwrap_or_default();
    let verify_error = |error| io_error("inspect asset before creating its sidecar", &asset, error);
    let mut parent = None;
    for component in directory.split_terminator('/') {
        parent = Some(
            parent
                .as_ref()
                .unwrap_or(&*repair_root)
                .open_dir(component)
                .map_err(verify_error)?,
        );
    }
    let parent = parent.as_mut().unwrap_or(repair_root);
    parent.open_file(name).map_err(verify_error)?;

    let target = native_path(source, sidecar.as_str());
    let id = try_uuid_v7()
        .map(StableAssetId::from_uuid)
        .map_err(|error| io_error("generate asset UUID", &target, error))?;
    let meta = AssetMeta::generated(id, importer)
        .map_err(|error| io_error("encode asset sidecar", &target, io::Error::other(error)))?;
    let proposed = AssetRecord::from_meta(path.clone(), meta.clone());
    database.validate_insert(&proposed)?;
    match publish_sidecar(parent, sidecar_name, meta.as_ron().as_bytes()) {
        Ok(()) => database.insert(proposed)?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let winner = open_concurrent_sidecar(parent, sidecar_name)
                .map_err(|error| io_error("open concurrent sidecar", &target, error))?
                .ok_or_else(|| {
                    invalid_entry(
                        &target,
                        "concurrent sidecar did not have the exact expected spelling",
                    )
                })?;
            database.insert(AssetRecord::from_meta(
                path,
                read_sidecar_file(winner, sidecar, &target)?,
            ))?;
        }
        Err(error) => return Err(io_error("create asset sidecar", target, error)),
    }
    Ok(())
}

#[cfg(feature = "cook")]
fn publish_sidecar(parent: &RepairDirectory, name: &str, bytes: &[u8]) -> io::Result<()> {
    let mut staged = parent.stage_file(false)?;
    staged.file().write_all(bytes)?;
    staged.file().sync_all()?;
    staged.publish(name, false)
}

#[cfg(feature = "cook")]
fn open_concurrent_sidecar(
    parent: &mut RepairDirectory,
    name: &str,
) -> io::Result<Option<fs::File>> {
    parent
        .read_dir()?
        .iter()
        .any(|entry| entry.name == name)
        .then(|| parent.open_file(name))
        .transpose()
}

#[cfg(not(feature = "cook"))]
use repair_directory::{open_concurrent_sidecar, publish_sidecar};

// Discovery is also available in authoring-only builds, where SourceDirectory's staging API
// is feature-gated. Keep the same directory-relative, no-replace publication in those builds.
#[cfg(all(not(feature = "cook"), unix))]
mod repair_directory {
    use std::{
        fs::File,
        io::{self, Write},
        path::Path,
    };

    use rustix::fs::{AtFlags, Dir, Mode, OFlags, fstat, linkat, open, openat, statat, unlinkat};

    const READ: OFlags = OFlags::RDONLY
        .union(OFlags::CLOEXEC)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::NONBLOCK);

    pub(super) struct RepairDirectory(File);

    impl RepairDirectory {
        pub(super) fn open_root(path: &Path) -> io::Result<Self> {
            Ok(Self(
                open(path, READ | OFlags::DIRECTORY, Mode::empty())?.into(),
            ))
        }

        pub(super) fn open_dir(&self, name: &str) -> io::Result<Self> {
            Ok(Self(
                openat(&self.0, name, READ | OFlags::DIRECTORY, Mode::empty())?.into(),
            ))
        }

        pub(super) fn open_file(&self, name: &str) -> io::Result<File> {
            let file = File::from(openat(&self.0, name, READ, Mode::empty())?);
            if !file.metadata()?.is_file() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(file)
        }
    }

    pub(super) fn open_concurrent_sidecar(
        parent: &mut RepairDirectory,
        name: &str,
    ) -> io::Result<Option<File>> {
        for entry in Dir::read_from(&parent.0)? {
            if entry?.file_name().to_bytes() == name.as_bytes() {
                return parent.open_file(name).map(Some);
            }
        }
        Ok(None)
    }

    struct Stage<'a> {
        parent: &'a File,
        file: File,
        name: String,
    }

    impl Stage<'_> {
        fn verify_name(&self) -> io::Result<()> {
            let opened = fstat(&self.file)?;
            let named = statat(self.parent, self.name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
            if (opened.st_dev, opened.st_ino) != (named.st_dev, named.st_ino) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        }
    }

    impl Drop for Stage<'_> {
        fn drop(&mut self) {
            if self.verify_name().is_ok() {
                let _ = unlinkat(self.parent, self.name.as_str(), AtFlags::empty());
            }
        }
    }

    pub(super) fn publish_sidecar(
        parent: &RepairDirectory,
        name: &str,
        bytes: &[u8],
    ) -> io::Result<()> {
        let (file, staging) = super::create_sidecar_stage(|name| {
            Ok(openat(
                &parent.0,
                name,
                READ | OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
                Mode::RUSR | Mode::WUSR,
            )?
            .into())
        })?;
        let mut stage = Stage {
            parent: &parent.0,
            file,
            name: staging,
        };
        stage.file.write_all(bytes)?;
        stage.file.sync_all()?;
        stage.verify_name()?;
        Ok(linkat(
            stage.parent,
            stage.name.as_str(),
            stage.parent,
            name,
            AtFlags::empty(),
        )?)
    }
}

#[cfg(all(not(feature = "cook"), windows))]
mod repair_directory {
    use std::{
        fs::{File, OpenOptions},
        io::{self, Write},
        mem::{offset_of, size_of},
        os::windows::{
            fs::OpenOptionsExt as _,
            io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle, RawHandle},
        },
        path::Path,
        ptr,
    };
    use windows_sys::{
        Wdk::{
            Foundation::OBJECT_ATTRIBUTES,
            Storage::FileSystem::{
                FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
                FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT,
                FileRenameInformationEx, NtCreateFile, NtSetInformationFile,
            },
        },
        Win32::{
            Foundation::{
                INVALID_HANDLE_VALUE, OBJ_DONT_REPARSE, RtlNtStatusToDosError, UNICODE_STRING,
            },
            Storage::FileSystem::{
                DELETE, FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
                FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
                FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ,
                FILE_SHARE_WRITE, FILE_TYPE_DISK, FileDispositionInfoEx, GetFileType,
                GetFinalPathNameByHandleW, SetFileInformationByHandle, VOLUME_NAME_NONE,
            },
            System::IO::IO_STATUS_BLOCK,
        },
    };

    const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

    enum Entry {
        Directory,
        File,
        Stage,
    }

    pub(super) struct RepairDirectory(File);

    impl RepairDirectory {
        pub(super) fn open_root(path: &Path) -> io::Result<Self> {
            let file = OpenOptions::new()
                .access_mode(FILE_GENERIC_READ)
                .share_mode(SHARE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)?;
            check_type(&file, true)?;
            Ok(Self(file))
        }

        pub(super) fn open_dir(&self, name: &str) -> io::Result<Self> {
            open_child(&self.0, name, Entry::Directory).map(Self)
        }

        pub(super) fn open_file(&self, name: &str) -> io::Result<File> {
            open_child(&self.0, name, Entry::File)
        }
    }

    fn open_child(parent: &File, name: &str, entry: Entry) -> io::Result<File> {
        let (kind, access, disposition) = match entry {
            Entry::Directory => (FILE_DIRECTORY_FILE, FILE_GENERIC_READ, FILE_OPEN),
            Entry::File => (FILE_NON_DIRECTORY_FILE, FILE_GENERIC_READ, FILE_OPEN),
            Entry::Stage => (
                FILE_NON_DIRECTORY_FILE,
                FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE,
                FILE_CREATE,
            ),
        };
        let mut wide: Vec<_> = name.encode_utf16().collect();
        let len = u16::try_from(wide.len() * size_of::<u16>())
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        let name = UNICODE_STRING {
            Length: len,
            MaximumLength: len,
            Buffer: wide.as_mut_ptr(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: parent.as_raw_handle(),
            ObjectName: &name,
            Attributes: OBJ_DONT_REPARSE,
            ..OBJECT_ATTRIBUTES::default()
        };
        let mut handle = ptr::null_mut();
        let mut result = IO_STATUS_BLOCK::default();
        // SAFETY: The parent is live and the synchronous call borrows the validated leaf name and writable outputs.
        status(unsafe {
            NtCreateFile(
                &mut handle,
                access,
                &attributes,
                &mut result,
                ptr::null(),
                0,
                SHARE,
                disposition,
                kind | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                ptr::null(),
                0,
            )
        })?;
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // SAFETY: A successful open transferred ownership of a new handle to this function.
        let file = File::from(unsafe { OwnedHandle::from_raw_handle(handle) });
        if !matches!(entry, Entry::Stage) {
            check_type(&file, matches!(entry, Entry::Directory))?;
        }
        Ok(file)
    }

    fn check_type(file: &File, directory: bool) -> io::Result<()> {
        let metadata = file.metadata()?;
        // SAFETY: GetFileType only borrows the live handle.
        let disk_file = unsafe { GetFileType(file.as_raw_handle()) } == FILE_TYPE_DISK;
        if !disk_file
            || super::is_link(&metadata)
            || !(if directory {
                metadata.is_dir()
            } else {
                metadata.is_file()
            })
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    pub(super) fn open_concurrent_sidecar(
        parent: &mut RepairDirectory,
        name: &str,
    ) -> io::Result<Option<File>> {
        let file = match parent.open_file(name) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        // SAFETY: A null buffer with capacity zero requests the length. The file remains open.
        let len = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle(), ptr::null_mut(), 0, VOLUME_NAME_NONE)
        };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut path = vec![0; len as usize];
        // SAFETY: path is writable for len UTF-16 code units and the handle remains live.
        let written = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                path.as_mut_ptr(),
                len,
                VOLUME_NAME_NONE,
            )
        };
        if written == 0 {
            return Err(io::Error::last_os_error());
        }
        if written >= len {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let leaf = path[..written as usize]
            .rsplit(|&unit| unit == u16::from(b'\\'))
            .next();
        Ok(leaf
            .is_some_and(|leaf| leaf.iter().copied().eq(name.encode_utf16()))
            .then_some(file))
    }

    struct Stage {
        file: File,
        published: bool,
    }

    impl Drop for Stage {
        fn drop(&mut self) {
            if !self.published {
                let info = FILE_DISPOSITION_INFO_EX {
                    Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
                };
                // SAFETY: The live stage handle was opened for deletion and info matches its class.
                unsafe {
                    SetFileInformationByHandle(
                        self.file.as_raw_handle(),
                        FileDispositionInfoEx,
                        (&raw const info).cast(),
                        size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
                    )
                };
            }
        }
    }

    pub(super) fn publish_sidecar(
        parent: &RepairDirectory,
        name: &str,
        bytes: &[u8],
    ) -> io::Result<()> {
        let (file, _) =
            super::create_sidecar_stage(|name| open_child(&parent.0, name, Entry::Stage))?;
        let mut stage = Stage {
            file,
            published: false,
        };
        stage.file.write_all(bytes)?;
        stage.file.sync_all()?;

        #[repr(C)]
        struct Rename {
            flags: u32,
            root: RawHandle,
            length: u32,
            name: [u16; 255],
        }
        const _: () =
            assert!(offset_of!(Rename, name) == offset_of!(FILE_RENAME_INFORMATION, FileName));
        let mut rename = Rename {
            flags: 0,
            root: parent.0.as_raw_handle(),
            length: 0,
            name: [0; 255],
        };
        for (index, unit) in name.encode_utf16().enumerate() {
            *rename
                .name
                .get_mut(index)
                .ok_or(io::ErrorKind::InvalidInput)? = unit;
            rename.length += size_of::<u16>() as u32;
        }
        let mut result = IO_STATUS_BLOCK::default();
        // SAFETY: Both handles and the aligned rename record live through the synchronous call.
        status(unsafe {
            NtSetInformationFile(
                stage.file.as_raw_handle(),
                &mut result,
                (&raw const rename).cast(),
                size_of::<Rename>() as u32,
                FileRenameInformationEx,
            )
        })?;
        stage.published = true;
        Ok(())
    }

    fn status(status: i32) -> io::Result<()> {
        if status >= 0 {
            return Ok(());
        }
        // SAFETY: RtlNtStatusToDosError accepts any NTSTATUS value.
        Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ))
    }
}

#[cfg(not(feature = "cook"))]
fn create_sidecar_stage(
    mut open: impl FnMut(&str) -> io::Result<fs::File>,
) -> io::Result<(fs::File, String)> {
    for _ in 0..8 {
        let id = try_uuid_v7().map_err(io::Error::other)?;
        let name = format!(".nara-meta-{id}");
        match open(&name) {
            Ok(file) => return Ok((file, name)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other(
        "could not reserve a unique sidecar staging name",
    ))
}

fn read_sidecar(source: &DirAssetSource, path: &VfsPath) -> Result<AssetMeta, AssetScanError> {
    let native = native_path(source, path.as_str());
    let io = |error| io_error("read asset sidecar", &native, error);
    let metadata = fs::symlink_metadata(&native).map_err(io)?;
    if !is_regular_file(&metadata) {
        return Err(invalid_entry(native, "expected a regular asset sidecar"));
    }
    read_sidecar_file(source.open(path).map_err(io)?, path, &native)
}

fn read_sidecar_file(
    file: fs::File,
    path: &VfsPath,
    native: &Path,
) -> Result<AssetMeta, AssetScanError> {
    let io = |error| io_error("read asset sidecar", native, error);
    let error = match read_meta(file) {
        Ok(meta) => return Ok(meta),
        Err(ReadMetaError::Read(error)) if error.kind() == io::ErrorKind::FileTooLarge => {
            AssetMetaError::TooLarge
        }
        Err(ReadMetaError::Read(error)) => return Err(io(error)),
        Err(ReadMetaError::Utf8(error)) => AssetMetaError::Utf8(error.utf8_error()),
        Err(ReadMetaError::Parse(error)) => error,
    };
    Err(AssetScanError::InvalidSidecar {
        path: path.clone(),
        source: error,
    })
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
    use crate::IMAGE_IMPORTER;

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
        let mut repair_root = RepairDirectory::open_root(source.root()).unwrap();
        let mut database = ProjectAssetDatabase::default();
        discover_sidecar(
            &source,
            &mut repair_root,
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

    #[test]
    fn publication_uses_the_open_directory_after_a_rename() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let scanned = project.join("assets");
        let moved = root.path().join("original");
        fs::create_dir_all(&scanned).unwrap();
        let parent = RepairDirectory::open_root(&project)
            .unwrap()
            .open_dir("assets")
            .unwrap();
        fs::rename(&scanned, &moved).unwrap();
        fs::create_dir(&scanned).unwrap();

        publish_sidecar(&parent, "ship.png.meta", b"verified directory").unwrap();
        assert_eq!(
            fs::read(moved.join("ship.png.meta")).unwrap(),
            b"verified directory"
        );
        assert_eq!(fs::read_dir(&moved).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&scanned).unwrap().count(), 0);
    }
}
