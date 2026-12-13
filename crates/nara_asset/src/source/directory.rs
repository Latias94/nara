use std::{ffi::OsString, fs, io, path::Path};

use nara_core::vfs::VfsPath;

#[cfg_attr(unix, path = "directory/unix.rs")]
#[cfg_attr(windows, path = "directory/windows.rs")]
mod native;

mod writable;
pub(crate) use writable::CacheFileAccess;
pub use writable::StagedSourceFile;
#[cfg(feature = "cook")]
pub(crate) use writable::{CacheEntry, single_link};

/// A native source directory held open for confined authoring reads.
#[derive(Debug)]
pub struct SourceDirectory {
    handle: fs::File,
    list: bool,
}

/// A named child observed during enumeration. Opening it verifies the current file type.
#[derive(Debug)]
pub struct SourceDirectoryEntry {
    pub name: OsString,
    pub is_dir: bool,
}

impl SourceDirectory {
    /// Opens a trusted root path whose ancestors are controlled by the caller.
    /// The path's final component must be a real directory.
    pub fn open_root(path: &Path) -> io::Result<Self> {
        Self::open(path, true)
    }

    pub(super) fn open_for_lookup(path: &Path) -> io::Result<Self> {
        Self::open(path, false)
    }

    fn open(path: &Path, list: bool) -> io::Result<Self> {
        let handle = native::open_root(path, list)?;
        Ok(Self { handle, list })
    }

    /// Opens one portable directory name relative to this handle, rejecting links.
    pub fn open_dir(&self, name: &str) -> io::Result<Self> {
        check_name(name)?;
        let handle = native::open_dir(&self.handle, name, self.list)?;
        Ok(Self {
            handle,
            list: self.list,
        })
    }

    /// Opens one portable regular filename relative to this handle, rejecting links.
    pub fn open_file(&self, name: &str) -> io::Result<fs::File> {
        check_name(name)?;
        native::open_file(&self.handle, name)
    }

    /// Lists immediate children from the opened directory.
    pub fn read_dir(&mut self) -> io::Result<Vec<SourceDirectoryEntry>> {
        native::read_dir(&self.handle)
    }

    /// Checks whether both open handles refer to the same directory.
    pub fn is_same_directory(&self, other: &Self) -> io::Result<bool> {
        same_file(&self.handle, &other.handle)
    }

    /// Checks whether an existing directory resolves through this opened directory.
    /// The caller must control the candidate path during the check.
    pub fn contains_directory(&self, candidate: &Path) -> io::Result<bool> {
        let identity = native::directory_id(&self.handle)?;
        for ancestor in candidate.canonicalize()?.ancestors() {
            if native::directory_id_at(ancestor)? == identity {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Compares the filesystem identities of two open files or directories.
pub fn same_file(left: &fs::File, right: &fs::File) -> io::Result<bool> {
    Ok(native::directory_id(left)? == native::directory_id(right)?)
}

fn check_name(name: &str) -> io::Result<()> {
    if name.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a single filename",
        ));
    }
    VfsPath::new(name)?;
    Ok(())
}

/// A project source path violates the directory's policy on links.
#[derive(Debug, thiserror::Error)]
#[error("use a regular file or directory in place of the link")]
pub struct LinkedSourceEntry;

fn link_error() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, LinkedSourceEntry)
}
