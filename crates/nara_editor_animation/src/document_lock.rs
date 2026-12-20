//! Advisory locks shared by scene and animation document writers.

use std::{
    fs::{File, Metadata},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use nara_asset::source::content_digest;
use nara_core::{
    fs::{is_link, open_nofollow_options},
    vfs::lock_file_exclusive_with_timeout,
};

#[derive(Debug, thiserror::Error)]
pub enum DocumentLockError {
    #[error("document or lock path is a link or reparse point")]
    Link,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// The canonical destination and its stable advisory lock. The lock file stays in place so all
/// cooperating editor processes serialize saves and reload publication across atomic replacement.
/// An external writer can still change the destination between final validation and rename.
pub struct DocumentLock {
    target: PathBuf,
    _lock: File,
}

impl DocumentLock {
    /// Serializes cooperating writers across atomic replacements until the guard is dropped.
    pub fn lock_exclusive(path: &Path) -> Result<Self, DocumentLockError> {
        let name = document_name(path)?;
        let parent = document_parent(path).canonicalize()?;
        let target = parent.join(name);
        #[cfg(windows)]
        let hash = {
            // Normalize existing 8.3 spellings for the lock key only. Keep I/O on the
            // original final component under the canonical parent.
            let canonical;
            let name = if regular_file_exists(&target)? {
                canonical = target.canonicalize()?;
                document_name(&canonical)?
            } else {
                name
            };
            content_digest(name.to_string_lossy().to_uppercase().as_bytes())
        };
        #[cfg(not(windows))]
        let hash = content_digest(name.as_encoded_bytes());
        let key = u128::from_le_bytes(*hash.first_chunk().expect("document digest is 32 bytes"));
        let lock_path = parent.join(format!(".nara-save-{key:032x}.lock"));
        regular_file_exists(&lock_path)?;
        let lock = open_nofollow_options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        check_regular(&lock.metadata()?)?;
        lock_file_exclusive_with_timeout(&lock, Duration::from_secs(10), || false)?;
        Ok(Self {
            target,
            _lock: lock,
        })
    }

    /// The original filename under the canonical parent used to acquire the lock.
    pub fn target(&self) -> &Path {
        &self.target
    }
}

fn regular_file_exists(path: &Path) -> Result<bool, DocumentLockError> {
    match path.symlink_metadata() {
        Ok(metadata) => {
            check_regular(&metadata)?;
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Reject final-component symlinks and Windows reparse points before document I/O.
pub fn check_regular(metadata: &Metadata) -> Result<(), DocumentLockError> {
    if is_link(metadata) {
        return Err(DocumentLockError::Link);
    }
    if !metadata.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a regular file").into());
    }
    Ok(())
}

/// Resolves the parent of a bare filename to the current directory.
pub fn document_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Validates a document's final path component before staging or locking it.
pub fn document_name(path: &Path) -> io::Result<&std::ffi::OsStr> {
    let spelling = path.as_os_str().as_encoded_bytes();
    let name = path
        .file_name()
        .filter(|name| !spelling.contains(&0) && spelling.ends_with(name.as_encoded_bytes()))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected a file path"))?;
    #[cfg(windows)]
    if !name
        .to_str()
        .is_some_and(|name| nara_core::vfs::VfsPath::new(name).is_ok())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a portable filename",
        ));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::fs::FileIdentity;

    #[test]
    fn first_save_and_reopen_share_the_same_advisory_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("walk.anim.ron");
        let first = DocumentLock::lock_exclusive(&path).unwrap();
        let identity = FileIdentity::of(&first._lock).unwrap();
        std::fs::write(first.target(), b"clip").unwrap();
        drop(first);

        let reopened = DocumentLock::lock_exclusive(&path).unwrap();
        assert_eq!(FileIdentity::of(&reopened._lock).unwrap(), identity);
        assert_eq!(std::fs::read(reopened.target()).unwrap(), b"clip");
    }
}
