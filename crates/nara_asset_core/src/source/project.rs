use std::{fs::File, io};

use nara_core::vfs::DirAssetSource;

use crate::{AssetCatalog, CatalogRecord};

use super::{asset_id_path, check_root_dir, lookup_id};
use nara_core::{
    AssetId,
    vfs::{AssetSource, VfsPath},
};

/// A native development directory viewed through its project's stable-ID index.
///
/// The directory is rooted at the project. Reads use the registered path and the directory
/// source's confinement checks. Recreate the adapter with the updated index after discovery.
#[derive(Debug)]
pub struct IndexedAssetSource<'a, M> {
    directory: &'a DirAssetSource,
    database: &'a AssetCatalog<M>,
}

impl<M> Copy for IndexedAssetSource<'_, M> {}
impl<M> Clone for IndexedAssetSource<'_, M> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<'a, M: Clone + Eq> IndexedAssetSource<'a, M> {
    #[must_use]
    pub const fn new(directory: &'a DirAssetSource, database: &'a AssetCatalog<M>) -> Self {
        Self {
            directory,
            database,
        }
    }

    pub const fn directory(&self) -> &'a DirAssetSource {
        self.directory
    }
    pub const fn catalog(&self) -> &'a AssetCatalog<M> {
        self.database
    }

    /// Opens the registered regular file for streaming or a caller-bounded read.
    pub fn open_verified_asset(&self, id: AssetId) -> io::Result<File>
    where
        M: VerifiedMetadata,
    {
        let record = self.record(id).ok_or(io::ErrorKind::NotFound)?;
        M::open_verified(self.directory, record)
    }

    pub fn open_asset(&self, id: AssetId) -> io::Result<File> {
        let record = self.record(id).ok_or(io::ErrorKind::NotFound)?;
        self.directory.open(&VfsPath::new(record.path().as_str())?)
    }

    pub fn record(&self, id: AssetId) -> Option<&'a CatalogRecord<M>> {
        self.database.record_for_stable_id(id)
    }
}

impl<M: Clone + Eq + Send + Sync> AssetSource for IndexedAssetSource<'_, M> {
    fn read_bytes(&self, path: &VfsPath) -> io::Result<Vec<u8>> {
        let record = lookup_id(path, |id| self.record(id))?;
        self.directory
            .read_bytes(&VfsPath::new(record.path().as_str())?)
    }

    fn exists(&self, path: &VfsPath) -> bool {
        path == &VfsPath::ROOT
            || lookup_id(path, Some)
                .and_then(|id| self.open_asset(id))
                .is_ok()
    }

    fn list_dir(&self, dir: &VfsPath) -> io::Result<Vec<VfsPath>> {
        check_root_dir(dir, |id| self.record(id))?;
        let mut paths: Vec<_> = self
            .database
            .records()
            .map(CatalogRecord::stable_id)
            .map(asset_id_path)
            .collect();
        paths.sort_unstable();
        Ok(paths)
    }
}

/// Verifies a source against the metadata admitted into its index.
pub trait VerifiedMetadata: Sized {
    fn open_verified(directory: &DirAssetSource, record: &CatalogRecord<Self>) -> io::Result<File>;
}
