#[cfg(feature = "cook")]
use std::time::SystemTime;
use std::{fs::File, io};

use super::{SourceDirectory, check_name, native};

pub(crate) enum CacheFileAccess {
    #[cfg(any(feature = "cook", unix))]
    Read,
    #[cfg(feature = "cook")]
    Touch,
    Lock,
    Stage,
    PublicStage,
}

#[cfg(feature = "cook")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct CacheEntry {
    pub bytes: u64,
    pub modified: SystemTime,
}

impl SourceDirectory {
    /// Opens or creates a private direct child, rejecting symbolic links and reparse points.
    pub fn ensure_dir(&self, name: &str) -> io::Result<Self> {
        self.ensure_child_dir(name, false)
    }

    /// Opens or creates a direct child with ordinary directory permissions, subject to umask
    /// on Unix. Symbolic links and reparse points are rejected.
    pub fn ensure_authored_dir(&self, name: &str) -> io::Result<Self> {
        self.ensure_child_dir(name, true)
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
        let file = self.cache_file(name, CacheFileAccess::Lock)?;
        if !single_link(&file)? {
            return Err(super::link_error());
        }
        Ok(file)
    }

    /// Creates a uniquely named temporary file to be published into this same directory.
    /// Public files use the platform's ordinary creation permissions, subject to umask on Unix.
    pub fn stage_file(&self, public: bool) -> io::Result<StagedSourceFile<'_>> {
        for _ in 0..8 {
            let mut random = [0; 16];
            getrandom::fill(&mut random).map_err(io::Error::other)?;
            let name = format!(".stage-{:032x}", u128::from_ne_bytes(random));
            let access = if public {
                CacheFileAccess::PublicStage
            } else {
                CacheFileAccess::Stage
            };
            match self.cache_file(&name, access) {
                Ok(file) => {
                    return Ok(StagedSourceFile {
                        directory: self,
                        file,
                        name,
                        published: false,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }

    /// Flushes directory entries on platforms that expose directory fsync.
    pub fn sync_entries(&self) -> io::Result<()> {
        #[cfg(unix)]
        self.handle.sync_all()?;
        Ok(())
    }

    /// Moves an open staged file into the destination or removes the previously published file
    /// when rolling back. The separate staging handle keeps these operations directory-relative.
    pub fn open_publish_file(&self, name: &str) -> io::Result<StagedSourceFile<'_>> {
        check_name(name)?;
        let file = native::open_publish_file(&self.handle, name)?;
        Ok(StagedSourceFile {
            directory: self,
            file,
            name: name.to_owned(),
            published: true,
        })
    }

    pub(crate) fn cache_file(&self, name: &str, access: CacheFileAccess) -> io::Result<File> {
        check_name(name)?;
        native::cache_file(&self.handle, name, access)
    }

    #[cfg(feature = "cook")]
    pub(crate) fn cache_entry(&self, name: &str) -> io::Result<CacheEntry> {
        check_name(name)?;
        native::cache_entry(&self.handle, name)
    }

    #[cfg(feature = "cook")]
    pub(crate) fn remove_cache_entry(
        &self,
        name: &str,
        expected: CacheEntry,
        staging: bool,
    ) -> io::Result<bool> {
        check_name(name)?;
        native::remove_cache_entry(&self.handle, name, expected, staging)
    }

    pub(crate) fn remove_staging(&self, file: &File, name: &str) -> io::Result<()> {
        check_name(name)?;
        native::remove_staging(&self.handle, file, name)
    }

    pub(crate) fn publish_staging(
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
}

/// An opened file for directory-relative atomic publication.
#[derive(Debug)]
pub struct StagedSourceFile<'a> {
    directory: &'a SourceDirectory,
    file: File,
    name: String,
    published: bool,
}

impl StagedSourceFile<'_> {
    pub fn file(&mut self) -> &mut File {
        &mut self.file
    }

    /// Publishes the already-opened staging file with an atomic rename or creation.
    pub fn publish(&mut self, name: &str, replace: bool) -> io::Result<()> {
        self.directory
            .publish_staging(&self.file, &self.name, name, replace)?;
        self.name = name.to_owned();
        self.published = true;
        Ok(())
    }

    /// Removes the opened file by identity.
    pub fn remove(self) -> io::Result<()> {
        self.directory.remove_staging(&self.file, &self.name)
    }
}

impl Drop for StagedSourceFile<'_> {
    fn drop(&mut self) {
        if !self.published {
            let _ = self.directory.remove_staging(&self.file, &self.name);
        }
    }
}

pub(crate) fn single_link(file: &File) -> io::Result<bool> {
    native::single_link(file)
}
