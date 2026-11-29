#[cfg(feature = "authoring")]
use std::{fs, io::Read};
use std::{fs::File, io};

use nara_core::vfs::DirAssetSource;

use crate::{AssetRecord, ProjectAssetDatabase, StableAssetId};

#[cfg(feature = "authoring")]
use crate::{AssetMeta, meta::MAX_META_BYTES};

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
    let path = record.path();
    let file = open_exact(directory, path.as_str())?;
    let sidecar = open_exact(directory, &path.meta_path())?;
    let bytes = read_bounded(sidecar, MAX_META_BYTES as u64)?;
    let text = String::from_utf8(bytes).map_err(io::Error::other)?;
    let meta = AssetMeta::from_ron(text).map_err(io::Error::other)?;
    if meta.id() != record.stable_id() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "sidecar identity changed since discovery",
        ));
    }
    Ok((file, meta))
}

#[cfg(feature = "authoring")]
fn open_exact(directory: &DirAssetSource, path: &str) -> io::Result<File> {
    let path = AssetPath::new(path)?;
    let mut expected = directory.root().to_path_buf();
    expected.extend(path.as_str().split('/'));
    let resolved = fs::canonicalize(&expected)?;
    if resolved != expected {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if !fs::metadata(&resolved)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular asset file",
        ));
    }
    File::open(resolved)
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
