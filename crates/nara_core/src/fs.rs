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

/// Opaque filesystem identity of an open file or directory (`(dev, ino)` on Unix,
/// `(volume_serial, file_id)` via `FileIdInfo` on Windows).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileIdentity(native::FileId);

impl FileIdentity {
    /// Reads the filesystem identity of an open file or directory handle.
    pub fn of(file: &fs::File) -> io::Result<Self> {
        Ok(Self(native::directory_id(file)?))
    }
}

/// Returns [`fs::OpenOptions`] configured not to follow final symlinks/reparse points and
/// (on Unix) not to block when opening a FIFO.
#[must_use]
pub fn open_nofollow_options() -> fs::OpenOptions {
    native::open_nofollow_options()
}

/// Compares the filesystem identities of two open files or directories.
pub fn same_file(left: &fs::File, right: &fs::File) -> io::Result<bool> {
    Ok(FileIdentity::of(left)? == FileIdentity::of(right)?)
}

pub use crate::vfs::is_link;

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
    use crate::vfs::{sync_directory_handle, sync_file_path};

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

    #[test]
    fn file_identity_and_nofollow_open_distinguish_files() {
        let root = tempfile::tempdir().unwrap();
        let first_path = root.path().join("first.txt");
        let second_path = root.path().join("second.txt");
        fs::write(&first_path, b"first").unwrap();
        fs::write(&second_path, b"second").unwrap();

        let first = fs::File::open(&first_path).unwrap();
        let first_again = fs::File::open(&first_path).unwrap();
        let second = fs::File::open(&second_path).unwrap();
        assert_eq!(
            FileIdentity::of(&first).unwrap(),
            FileIdentity::of(&first_again).unwrap()
        );
        assert!(same_file(&first, &first_again).unwrap());
        assert_ne!(
            FileIdentity::of(&first).unwrap(),
            FileIdentity::of(&second).unwrap()
        );
        assert!(!same_file(&first, &second).unwrap());

        let opened = open_nofollow_options()
            .read(true)
            .open(&first_path)
            .unwrap();
        assert!(opened.metadata().unwrap().is_file());
    }

    #[test]
    fn sync_file_path_flushes_existing_file_and_reports_missing_file() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("data.bin");
        fs::write(&path, b"data").unwrap();
        sync_file_path(&path).unwrap();
        assert_eq!(
            sync_file_path(&root.path().join("missing.bin"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn sync_directory_handle_accepts_real_directory_with_both_policies() {
        let root = tempfile::tempdir().unwrap();
        let directory = SafeDir::open_root(root.path()).unwrap();
        sync_directory_handle(&directory.handle, false).unwrap();
        sync_directory_handle(&directory.handle, true).unwrap();
    }
}
