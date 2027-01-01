use super::SourceDirectory;
use crate::{AssetId, AssetMeta, AssetMetaError, AssetRecord, MAX_META_BYTES};
use nara_core::vfs::{DirAssetSource, VfsPath};
use std::{fs::File, io, string::FromUtf8Error};

use nara_asset_core::{AssetCatalog, source::IndexedAssetSource};
use nara_core::vfs::AssetSource;

use crate::{AssetPathScope, AssetSourcePath, ImportDependencyIo, importer::ProjectImportSource};

/// A native development directory viewed through its project's stable-ID index.
#[derive(Debug, Clone, Copy)]
pub struct ProjectAssetSource<'a>(IndexedAssetSource<'a, AssetMeta>);

impl<'a> ProjectAssetSource<'a> {
    pub const fn new(directory: &'a DirAssetSource, database: &'a AssetCatalog<AssetMeta>) -> Self {
        Self(IndexedAssetSource::new(directory, database))
    }

    pub fn open_verified_asset(&self, id: AssetId) -> io::Result<File> {
        let record = self.record(id).ok_or(io::ErrorKind::NotFound)?;
        let (file, meta) = open_indexed_source(self.directory(), record)?;
        if record.meta() != Some(&meta) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "asset sidecar changed since scanning",
            ));
        }
        Ok(file)
    }
}

impl<'a> std::ops::Deref for ProjectAssetSource<'a> {
    type Target = IndexedAssetSource<'a, AssetMeta>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AssetSource for ProjectAssetSource<'_> {
    fn read_bytes(&self, path: &VfsPath) -> io::Result<Vec<u8>> {
        let id = nara_asset_core::source::lookup_id(path, Some)?;
        nara_core::vfs::read_bounded(
            &mut self.open_verified_asset(id)?,
            crate::importer::DEFAULT_SOURCE_LIMIT,
        )
    }

    fn exists(&self, path: &VfsPath) -> bool {
        self.0.exists(path)
    }

    fn list_dir(&self, path: &VfsPath) -> io::Result<Vec<VfsPath>> {
        self.0.list_dir(path)
    }
}

impl<'a> ProjectImportSource<'a> for ProjectAssetSource<'a> {
    fn record(&self, id: AssetId) -> Option<&'a AssetRecord> {
        self.0.record(id)
    }

    fn dependency_io(
        &self,
        scope: AssetPathScope,
        entry: &AssetSourcePath,
    ) -> Option<ImportDependencyIo> {
        let directory = self.directory().clone();
        ImportDependencyIo::new(self.catalog().clone(), scope, entry, move |record| {
            open_indexed_source(&directory, record)
        })
    }
}

#[cfg(feature = "authoring")]
pub fn open_indexed_source(
    directory: &DirAssetSource,
    record: &AssetRecord,
) -> io::Result<(File, AssetMeta)> {
    let root = open_indexed_root(directory)?;
    let (file, sidecar) = open_indexed_pair(&root, record.path().as_str())?;
    let meta = read_indexed_meta(sidecar, record.stable_id())?;
    Ok((file, meta))
}

fn open_indexed_root(directory: &DirAssetSource) -> io::Result<SourceDirectory> {
    SourceDirectory::open_for_lookup(directory.root())
}

// Each lookup starts from the last opened directory. The pair shares one parent handle.
fn open_indexed_pair(root: &SourceDirectory, path: &str) -> io::Result<(File, File)> {
    let path = VfsPath::new(path)?;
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

pub(crate) fn read_indexed_meta(sidecar: File, id: AssetId) -> io::Result<AssetMeta> {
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
#[cfg(feature = "authoring")]
pub(crate) enum ReadMetaError {
    Read(io::Error),
    Utf8(FromUtf8Error),
    Parse(AssetMetaError),
}

#[cfg(feature = "authoring")]
pub(crate) fn read_meta(mut sidecar: File) -> Result<AssetMeta, ReadMetaError> {
    let bytes =
        nara_core::vfs::read_bounded(&mut sidecar, MAX_META_BYTES).map_err(ReadMetaError::Read)?;
    let text = String::from_utf8(bytes).map_err(ReadMetaError::Utf8)?;
    AssetMeta::from_ron(text).map_err(ReadMetaError::Parse)
}

#[cfg(feature = "hot-reload")]
pub fn update_known_sources(
    directory: &DirAssetSource,
    mut database: crate::ProjectAssetDatabase,
    conflicts: &std::collections::BTreeSet<crate::AssetSourcePath>,
    paths: &std::collections::BTreeSet<crate::AssetSourcePath>,
) -> Option<crate::ProjectAssetDatabase> {
    use std::{fs, io};

    use nara_core::vfs::join_native_path;

    for path in paths {
        if conflicts.contains(path)
            || conflicts.range(path.clone()..).next().is_some_and(|entry| {
                entry
                    .as_str()
                    .strip_prefix(path.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            })
        {
            return None;
        }
        if let Some(record) = database.record_for_path(path) {
            // An editor can replace either file of a known pair by rename. Read only the
            // notified pair when the existing path and stable ID still identify the asset.
            let (_, meta) = open_indexed_source(directory, record).ok()?;
            if record.meta() != Some(&meta) {
                let record = record.clone();
                database.remove_exact(&record);
                database
                    .insert(crate::AssetRecord::from_meta(path.clone(), meta))
                    .ok()?;
            }
        } else {
            if database.record_for_path_ignoring_case(path).is_some()
                || database
                    .records_with_prefix(&format!("{path}/"))
                    .next()
                    .is_some()
            {
                return None;
            }
            // Temporary files without sidecars have no catalogue entry. A new directory
            // or registered pair requires the normal inventory and collision checks.
            let root = directory.root();
            match fs::symlink_metadata(join_native_path(root, path.as_str())) {
                Ok(meta) if meta.is_file() && !nara_core::fs::is_link(&meta) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                _ => return None,
            }
            if !matches!(fs::symlink_metadata(join_native_path(root, path.meta_path())), Err(error) if error.kind() == io::ErrorKind::NotFound)
            {
                return None;
            }
        }
    }
    Some(database)
}
