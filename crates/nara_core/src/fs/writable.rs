use std::{fs::File, io, time::SystemTime};

use super::{FileIdentity, SafeDir, check_name, native};

/// Access mode for confined directory-relative file opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileAccess {
    Read,
    Touch,
    Lock,
    Stage,
    PublicStage,
}

/// Snapshot of a regular file's size and modification timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileEntry {
    pub bytes: u64,
    pub modified: SystemTime,
}

impl SafeDir {
    /// Opens or creates a private direct child, rejecting symbolic links and reparse points.
    pub fn ensure_dir(&self, name: &str) -> io::Result<Self> {
        self.ensure_child_dir(name, false)
    }

    /// Opens or creates a direct child with ordinary directory permissions, subject to umask
    /// on Unix. Symbolic links and reparse points are rejected.
    pub fn ensure_authored_dir(&self, name: &str) -> io::Result<Self> {
        self.ensure_child_dir(name, true)
    }

    /// Make a private child reachable after a crash, even on retries following a failed sync.
    pub fn ensure_durable_dir(&self, name: &str) -> io::Result<Self> {
        self.ensure_durable_child(name, false)
    }

    /// As above, with ordinary directory permissions for authored content.
    pub fn ensure_durable_authored_dir(&self, name: &str) -> io::Result<Self> {
        self.ensure_durable_child(name, true)
    }

    fn ensure_durable_child(&self, name: &str, authored: bool) -> io::Result<Self> {
        let child = self.ensure_child_dir(name, authored)?;
        self.sync_entries()?;
        Ok(child)
    }

    fn ensure_child_dir(&self, name: &str, authored: bool) -> io::Result<Self> {
        check_name(name)?;
        let handle = match native::open_dir(&self.handle, name, true) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                native::create_dir(&self.handle, name, authored)?
            }
            result => result?,
        };
        Ok(Self { handle, list: true })
    }

    /// Opens a regular lock file beneath this directory. The file is never truncated.
    pub fn lock_file(&self, name: &str) -> io::Result<File> {
        let file = self.open_file_with(name, FileAccess::Lock)?;
        if !single_link(&file)? {
            return Err(super::link_error());
        }
        Ok(file)
    }

    /// Creates a uniquely named temporary file to be published into this same directory.
    /// Public files use the platform's ordinary creation permissions, subject to umask on Unix.
    pub fn stage_file(&self, public: bool) -> io::Result<StagedFile<'_>> {
        self.stage_file_with_prefix(".stage-", public)
    }

    /// Creates a staging file identifiable by the caller's cleanup policy.
    pub fn stage_file_with_prefix(&self, prefix: &str, public: bool) -> io::Result<StagedFile<'_>> {
        for _ in 0..8 {
            let mut random = [0; 16];
            getrandom::fill(&mut random).map_err(io::Error::other)?;
            let name = format!("{prefix}{:032x}", u128::from_ne_bytes(random));
            let access = if public {
                FileAccess::PublicStage
            } else {
                FileAccess::Stage
            };
            match self.open_file_with(&name, access) {
                Ok(file) => {
                    let staged = StagedFile {
                        directory: self,
                        identity: FileIdentity::of(&file)?,
                        #[cfg(windows)]
                        owner: file.try_clone()?,
                        file,
                        name,
                        published: false,
                    };
                    staged.verify()?;
                    return Ok(staged);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }

    /// Whether successful entry syncs certify directory durability on this platform.
    pub const CAN_SYNC_ENTRIES: bool = cfg!(unix);

    /// Flushes directory entries on platforms that expose directory fsync.
    pub fn sync_entries(&self) -> io::Result<()> {
        super::base::sync_directory_handle(&self.handle)
    }

    /// Opens an existing file with publish/remove rights relative to this directory.
    pub fn open_publish_file(&self, name: &str) -> io::Result<StagedFile<'_>> {
        check_name(name)?;
        let file = native::open_publish_file(&self.handle, name)?;
        Ok(StagedFile {
            directory: self,
            identity: FileIdentity::of(&file)?,
            #[cfg(windows)]
            owner: file.try_clone()?,
            file,
            name: name.to_owned(),
            published: true,
        })
    }

    /// Opens a direct child regular file with the requested [`FileAccess`].
    pub fn open_file_with(&self, name: &str, access: FileAccess) -> io::Result<File> {
        check_name(name)?;
        native::cache_file(&self.handle, name, access)
    }

    /// Queries size and modification time of a regular child without following links.
    pub fn file_entry(&self, name: &str) -> io::Result<FileEntry> {
        check_name(name)?;
        native::cache_entry(&self.handle, name)
    }

    /// Conditionally removes a regular child if its metadata still matches `expected`
    /// (and, when `staging` is true, if an exclusive lock can be acquired).
    pub fn remove_file_entry(
        &self,
        name: &str,
        expected: FileEntry,
        staging: bool,
    ) -> io::Result<bool> {
        check_name(name)?;
        native::remove_cache_entry(&self.handle, name, expected, staging)
    }

    /// Removes a previously opened staged file by identity.
    pub fn remove_staging(&self, file: &File, name: &str) -> io::Result<()> {
        check_name(name)?;
        native::remove_staging(&self.handle, file, name)
    }

    /// Publishes an open staging file into `name` atomically within this directory.
    pub fn publish_staging(
        &self,
        file: &File,
        staging: &str,
        name: &str,
        replace: bool,
    ) -> io::Result<()> {
        check_name(staging)?;
        check_name(name)?;
        native::publish_staging(&self.handle, file, staging, name, replace)
    }

    /// Atomically writes `bytes` to direct child `name` via a staged temporary file, flushing file
    /// contents and directory entries without following symlinks or reparse points.
    pub fn write_atomic(&self, name: &str, bytes: &[u8], public: bool) -> io::Result<()> {
        self.write_with_sync(name, bytes, public, Self::sync_entries)
    }

    fn write_with_sync(
        &self,
        name: &str,
        bytes: &[u8],
        public: bool,
        sync: impl FnOnce(&Self) -> io::Result<()>,
    ) -> io::Result<()> {
        use std::io::Write;
        check_name(name)?;
        let mut staged = self.stage_file(public)?;
        staged.file().write_all(bytes)?;
        staged.file().sync_all()?;
        staged.publish(name, true)?;
        sync(self).map_err(crate::vfs::CommitPhase::published)
    }
}

/// An opened file for directory-relative atomic publication.
#[derive(Debug)]
pub struct StagedFile<'a> {
    directory: &'a SafeDir,
    identity: FileIdentity,
    // Windows renames by handle. Keep the capability separate from the I/O cursor.
    #[cfg(windows)]
    owner: File,
    file: File,
    name: String,
    published: bool,
}

impl StagedFile<'_> {
    #[cfg(feature = "journal-fs")]
    pub(super) fn validate_stage(&self, directory: &SafeDir) -> io::Result<()> {
        if self.published || !directory.is_same_directory(self.directory)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an unpublished file staged in the journal directory",
            ));
        }
        self.verify()
    }

    fn owner(&self) -> &File {
        #[cfg(windows)]
        {
            &self.owner
        }
        #[cfg(unix)]
        {
            &self.file
        }
    }

    fn verify(&self) -> io::Result<()> {
        if FileIdentity::of(&self.file)? != self.identity
            || FileIdentity::of(self.owner())? != self.identity
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "staging handle changed",
            ));
        }
        native::verify_staging(&self.directory.handle, self.owner(), &self.name)
    }

    #[cfg(feature = "journal-fs")]
    pub(super) fn staging_name(&self) -> &str {
        &self.name
    }

    pub fn file(&mut self) -> &mut File {
        &mut self.file
    }

    /// Holds an exclusive lock until the file is unlocked or dropped.
    pub fn try_lock(&self) -> io::Result<()> {
        self.file.try_lock().map_err(Into::into)
    }

    /// True once the atomic publication succeeded, even if subsequent verification failed.
    pub fn is_published(&self) -> bool {
        self.published
    }

    /// Publishes the already-opened staging file with an atomic rename or creation.
    pub fn publish(&mut self, name: &str, replace: bool) -> io::Result<()> {
        self.publish_in(self.directory, name, replace)
    }

    pub(super) fn publish_in(
        &mut self,
        directory: &SafeDir,
        name: &str,
        replace: bool,
    ) -> io::Result<()> {
        self.publish_verified(directory, name, replace, Self::verify)
    }

    fn publish_verified(
        &mut self,
        directory: &SafeDir,
        name: &str,
        replace: bool,
        verify: impl FnOnce(&Self) -> io::Result<()>,
    ) -> io::Result<()> {
        self.verify()?;
        directory.publish_staging(self.owner(), &self.name, name, replace)?;
        self.name = name.to_owned();
        self.published = true;
        verify(self).map_err(crate::vfs::CommitPhase::published)
    }

    /// Removes the opened file by identity.
    pub fn remove(self) -> io::Result<()> {
        self.remove_verified()
    }

    pub(super) fn remove_verified(self) -> io::Result<()> {
        self.verify()?;
        self.directory.remove_staging(self.owner(), &self.name)
    }
}

impl Drop for StagedFile<'_> {
    fn drop(&mut self) {
        if !self.published && FileIdentity::of(self.owner()).ok() == Some(self.identity) {
            let _ = self.directory.remove_staging(self.owner(), &self.name);
        }
    }
}

/// Checks whether the open file has exactly one hard link.
pub fn single_link(file: &File) -> io::Result<bool> {
    native::single_link(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn failed_post_rename_verification_and_directory_sync_keep_publication_phase() {
        use crate::vfs::CommitPhase;
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let mut staged = dir.stage_file(false).unwrap();
        let verify = staged
            .publish_verified(&dir, "verified", false, |_| {
                Err(io::ErrorKind::PermissionDenied.into())
            })
            .unwrap_err();
        let sync = dir
            .write_with_sync("synced", b"new", false, |_| {
                Err(io::ErrorKind::StorageFull.into())
            })
            .unwrap_err();
        assert!(staged.is_published());
        assert_eq!(verify.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(sync.kind(), io::ErrorKind::StorageFull);
        for error in [verify, sync] {
            assert_eq!(
                CommitPhase::from_error(&error),
                CommitPhase::PublishedDurabilityUnconfirmed
            );
            assert!(error.get_ref().unwrap().source().is_some());
        }
        assert!(tmp.path().join("verified").exists());
        assert_eq!(fs::read(tmp.path().join("synced")).unwrap(), b"new");
    }
    #[test]
    fn durable_children_can_be_reopened_and_reject_non_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = SafeDir::open_root(temp.path()).unwrap();
        let child = root.ensure_durable_dir("state").unwrap();
        let leaf = child.ensure_durable_authored_dir("data").unwrap();
        let reopened = root
            .ensure_durable_dir("state")
            .unwrap()
            .ensure_durable_authored_dir("data")
            .unwrap();
        assert!(leaf.is_same_directory(&reopened).unwrap());
        fs::write(temp.path().join("file"), b"data").unwrap();
        assert!(root.ensure_durable_dir("file").is_err());
        assert!(root.ensure_durable_authored_dir("../data").is_err());
    }

    #[test]
    fn no_replace_preserves_both_files_on_collision_and_moves_on_retry() {
        let temp = tempfile::tempdir().unwrap();
        let root = SafeDir::open_root(temp.path()).unwrap();
        let path = temp.path();
        fs::write(path.join("src"), b"source").unwrap();
        fs::write(path.join("dst"), b"existing").unwrap();
        let mut source = root.open_publish_file("src").unwrap();
        assert_eq!(
            source.publish("dst", false).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(path.join("dst")).unwrap(), b"existing");
        assert_eq!(fs::read(path.join("src")).unwrap(), b"source");
        source.publish("moved", false).unwrap();
        drop(source);
        assert!(!path.join("src").exists());
        assert_eq!(fs::read(path.join("moved")).unwrap(), b"source");
        let mut stage = root.stage_file(false).unwrap();
        let staging_path = path.join(&stage.name);
        assert_eq!(
            stage.publish("dst", false).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        drop(stage);
        assert!(!staging_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn displaced_staging_name_fails_publication_and_identity_checked_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let root = SafeDir::open_root(temp.path()).unwrap();
        let mut stage = root.stage_file(false).unwrap();
        let name = temp.path().join(&stage.name);
        fs::remove_file(&name).unwrap();
        fs::write(&name, b"other").unwrap();
        assert_eq!(
            stage.publish("dst", false).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            stage.remove().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(fs::read(name).unwrap(), b"other");
        assert!(!temp.path().join("dst").exists());
    }
}
