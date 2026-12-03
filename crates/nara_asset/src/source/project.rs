use std::{fs::File, io};
#[cfg(feature = "authoring")]
use std::{io::Read, string::FromUtf8Error};

use nara_core::vfs::DirAssetSource;

use crate::{AssetRecord, ProjectAssetDatabase, StableAssetId};

#[cfg(feature = "authoring")]
use crate::{AssetMeta, AssetMetaError, meta::MAX_META_BYTES};

#[cfg(feature = "authoring")]
use super::SourceDirectory;
use super::{AssetId, AssetPath, AssetSource, asset_id_path, check_root_dir, lookup_id};

/// A native development directory viewed through its project's stable-ID index.
///
/// The directory is rooted at the project. Reads use the registered path and the directory
/// source's confinement checks. Recreate the adapter with the updated index after discovery.
#[derive(Debug, Clone, Copy)]
pub struct ProjectAssetSource<'a> {
    directory: &'a DirAssetSource,
    database: &'a ProjectAssetDatabase,
}

#[cfg(feature = "authoring")]
pub(crate) fn open_indexed_source(
    directory: &DirAssetSource,
    record: &AssetRecord,
) -> io::Result<(File, AssetMeta)> {
    let root = ProjectAssetSource::open_indexed_root(directory)?;
    let (file, sidecar) = ProjectAssetSource::open_indexed_pair(&root, record.path().as_str())?;
    let meta = ProjectAssetSource::read_indexed_meta(sidecar, record.stable_id())?;
    Ok((file, meta))
}

impl<'a> ProjectAssetSource<'a> {
    #[must_use]
    pub const fn new(directory: &'a DirAssetSource, database: &'a ProjectAssetDatabase) -> Self {
        Self {
            directory,
            database,
        }
    }

    /// Opens the registered regular file for streaming or a caller-bounded read.
    pub fn open_asset(&self, id: AssetId) -> io::Result<File> {
        let record = self.record(id).ok_or(io::ErrorKind::NotFound)?;
        self.directory
            .open(&AssetPath::new(record.path().as_str())?)
    }

    pub(crate) fn record(&self, id: AssetId) -> Option<&'a AssetRecord> {
        self.database
            .record_for_stable_id(StableAssetId::from_uuid(id.as_uuid()))
    }

    #[cfg(feature = "authoring")]
    pub(crate) fn snapshot(&self) -> (DirAssetSource, ProjectAssetDatabase) {
        (self.directory.clone(), self.database.clone())
    }
}

#[cfg(feature = "authoring")]
impl ProjectAssetSource<'_> {
    /// Opens an indexed source without following links and verifies its scanned sidecar.
    pub fn open_verified_asset(&self, id: AssetId) -> io::Result<File> {
        let record = self.record(id).ok_or(io::ErrorKind::NotFound)?;
        let (file, meta) = open_indexed_source(self.directory, record)?;
        if record.meta() != Some(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "asset sidecar changed since scanning",
            ));
        }
        Ok(file)
    }

    fn open_indexed_root(directory: &DirAssetSource) -> io::Result<SourceDirectory> {
        SourceDirectory::open_for_lookup(directory.root())
    }

    // Each lookup starts from the last opened directory. The pair shares one parent handle.
    fn open_indexed_pair(root: &SourceDirectory, path: &str) -> io::Result<(File, File)> {
        let path = AssetPath::new(path)?;
        let (parents, name) = path
            .as_str()
            .rsplit_once('/')
            .unwrap_or(("", path.as_str()));
        let mut parent = None;
        for component in parents.split_terminator('/') {
            parent = Some(parent.as_ref().unwrap_or(root).open_dir(component)?);
        }
        let parent = parent.as_ref().unwrap_or(root);
        let file = parent.open_file(name)?;
        let sidecar = parent.open_file(&format!("{name}.meta"))?;
        Ok((file, sidecar))
    }

    pub(crate) fn read_indexed_meta(sidecar: File, id: StableAssetId) -> io::Result<AssetMeta> {
        let meta = read_meta(sidecar).map_err(|error| match error {
            ReadMetaError::Read(error) => error,
            ReadMetaError::Utf8(error) => io::Error::other(error),
            ReadMetaError::Parse(error) => io::Error::other(error),
        })?;
        if meta.id() != id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "sidecar identity changed since discovery",
            ));
        }
        Ok(meta)
    }
}

impl AssetSource for ProjectAssetSource<'_> {
    fn read_bytes(&self, path: &AssetPath) -> io::Result<Vec<u8>> {
        let record = lookup_id(path, |id| self.record(id))?;
        self.directory
            .read_bytes(&AssetPath::new(record.path().as_str())?)
    }

    fn exists(&self, path: &AssetPath) -> bool {
        path == &AssetPath::ROOT
            || lookup_id(path, Some)
                .and_then(|id| self.open_asset(id))
                .is_ok()
    }

    fn list_dir(&self, dir: &AssetPath) -> io::Result<Vec<AssetPath>> {
        check_root_dir(dir, |id| self.record(id))?;
        let mut paths: Vec<_> = self
            .database
            .records()
            .filter_map(|record| AssetId::try_from_uuid(record.stable_id().as_uuid()).ok())
            .map(asset_id_path)
            .collect();
        paths.sort_unstable();
        Ok(paths)
    }
}

#[cfg(feature = "authoring")]
pub(crate) enum ReadMetaError {
    Read(io::Error),
    Utf8(FromUtf8Error),
    Parse(AssetMetaError),
}

#[cfg(feature = "authoring")]
pub(crate) fn read_meta(sidecar: File) -> Result<AssetMeta, ReadMetaError> {
    let bytes = read_bounded(sidecar, MAX_META_BYTES as u64).map_err(ReadMetaError::Read)?;
    let text = String::from_utf8(bytes).map_err(ReadMetaError::Utf8)?;
    AssetMeta::from_ron(text).map_err(ReadMetaError::Parse)
}

#[cfg(feature = "authoring")]
pub(crate) fn read_bounded(file: File, limit: u64) -> io::Result<Vec<u8>> {
    let too_large = || {
        io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("asset exceeds {limit} bytes"),
        )
    };
    if file.metadata()?.len() > limit {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(too_large());
    }
    Ok(bytes)
}
