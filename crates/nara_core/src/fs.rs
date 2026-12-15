//! Confined native directory handles, atomic staged publication, and journaled commits.

use std::{ffi::OsString, fmt, fs, io, path::Path};

use crate::vfs::VfsPath;

#[cfg(feature = "journal-fs")]
pub mod journal;

#[cfg_attr(unix, path = "fs/unix.rs")]
#[cfg_attr(windows, path = "fs/windows.rs")]
mod native;

mod writable;
pub use writable::{FileAccess, FileEntry, StagedFile, single_link};

/// A native directory held open for confined, symlink-rejecting file operations.
#[derive(Debug)]
pub struct SafeDir {
    handle: fs::File,
    list: bool,
}

/// A named child observed during enumeration. Opening it verifies the current file type.
#[derive(Debug)]
pub struct SafeDirEntry {
    pub name: OsString,
    pub is_dir: bool,
}

impl SafeDir {
    /// Opens a trusted root path whose ancestors are controlled by the caller.
    /// The path's final component must be a real directory.
    pub fn open_root(path: &Path) -> io::Result<Self> {
        Self::open(path, true)
    }

    /// Opens a trusted root path for child lookups without directory listing rights.
    pub fn open_for_lookup(path: &Path) -> io::Result<Self> {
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
    pub fn read_dir(&mut self) -> io::Result<Vec<SafeDirEntry>> {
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

/// Returns whether metadata identifies a symbolic link or Windows reparse point.
#[must_use]
pub fn is_link(metadata: &fs::Metadata) -> bool {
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

/// Publishes a staged directory to `destination` without replacing any existing path
/// (including an existing empty directory on Unix).
pub fn publish_dir_noreplace(source: &Path, destination: &Path) -> io::Result<()> {
    native::publish_dir_noreplace(source, destination)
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

/// A filesystem path violates the directory's policy on symbolic links or reparse points.
#[derive(Debug)]
pub struct LinkedEntry;

impl fmt::Display for LinkedEntry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("use a regular file or directory in place of the link")
    }
}

impl std::error::Error for LinkedEntry {}

fn link_error() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, LinkedEntry)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_dir_noreplace_rejects_existing_empty_directory_and_publishes_fresh() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join(".staging");
        let existing = root.path().join("existing");
        let target = root.path().join("published");
        fs::create_dir(&staging).unwrap();
        fs::write(staging.join("file.txt"), b"ok").unwrap();
        fs::create_dir(&existing).unwrap();

        assert!(publish_dir_noreplace(&staging, &existing).is_err());
        assert!(staging.exists());

        publish_dir_noreplace(&staging, &target).unwrap();
        assert!(!staging.exists());
        assert_eq!(fs::read(target.join("file.txt")).unwrap(), b"ok");
    }
}
