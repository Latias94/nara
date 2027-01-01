//! Native path and durability contracts shared by the VFS and confined handles.
use crate::vfs;
use std::{
    borrow::Cow,
    fs, io,
    path::{Path, PathBuf},
};

/// A native absolute path with existing ancestors resolved. Keep this spelling for I/O.
#[derive(Clone, Debug)]
pub struct CanonicalPath(pub(super) PathBuf);

impl CanonicalPath {
    pub fn resolve(path: &Path) -> io::Result<Self> {
        vfs::canonical_path(path).map(Self)
    }
    pub fn resolve_existing(path: &Path) -> io::Result<Self> {
        fs::canonicalize(path).map(Self)
    }
    pub fn as_path(&self) -> &Path {
        &self.0
    }
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
    pub fn join_portable(&self, rel: impl AsRef<Path>) -> PathBuf {
        vfs::join_native_path(&self.0, rel)
    }
    pub fn same_as(&self, other: &Self) -> bool {
        vfs::same_path(&self.0, &other.0)
    }
    pub fn contains(&self, candidate: &Self) -> bool {
        vfs::contains_path(&self.0, &candidate.0)
    }
    /// Returns the suffix below this root, or an empty path for the root itself.
    pub fn relative_path(&self, candidate: &Self) -> Option<PathBuf> {
        vfs::strip_prefix_under(&self.0, &candidate.0)
    }
    pub fn for_external_tool(&self) -> Cow<'_, Path> {
        vfs::strip_verbatim_prefix(&self.0)
    }
}
impl AsRef<Path> for CanonicalPath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}
impl std::ops::Deref for CanonicalPath {
    type Target = Path;
    fn deref(&self) -> &Path {
        self.as_path()
    }
}

/// Includes dangling symlinks and Windows junctions. Missing entries return NotFound.
pub fn is_link_at(path: &Path) -> io::Result<bool> {
    fs::symlink_metadata(path).map(|metadata| is_link(&metadata))
}

/// Inspect metadata obtained without following links. Junctions and other reparse
/// points are unsafe for traversal even when the symlink tag is absent.
pub fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(unix)]
    metadata.file_type().is_symlink()
}

/// Lookup handles on Windows cannot certify a directory flush. Avoid
/// FlushFileBuffers (ERROR_ACCESS_DENIED) there. Never mask a Unix I/O error.
#[cfg(any(unix, feature = "native-fs"))]
pub(super) fn sync_directory_handle(directory: &fs::File) -> io::Result<()> {
    #[cfg(unix)]
    {
        directory.sync_all()
    }
    #[cfg(windows)]
    {
        let _ = directory;
        Ok(())
    }
}

/// Plain VFS writes tolerate filesystems without directory fsync. Confined
/// transactions use the open handle directly and propagate unsupported syncs.
pub(crate) fn sync_directory_path(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        best_effort(sync_directory_handle(&fs::File::open(path)?))
    }
    #[cfg(windows)]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(any(unix, test))]
fn best_effort(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(())
        }
        other => other,
    }
}

#[test]
fn optional_directory_sync_only_tolerates_unsupported_operations() {
    use io::ErrorKind::*;
    for kind in [Unsupported, InvalidInput] {
        best_effort(Err(kind.into())).unwrap();
    }
    for kind in [PermissionDenied, StorageFull, Other] {
        assert_eq!(best_effort(Err(kind.into())).unwrap_err().kind(), kind);
    }
}
