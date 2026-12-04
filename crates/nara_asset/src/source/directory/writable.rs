use std::{fs::File, io, time::SystemTime};

use super::{SourceDirectory, check_name, native};

pub(crate) enum CacheFileAccess {
    Read,
    Touch,
    Lock,
    Stage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct CacheEntry {
    pub bytes: u64,
    pub modified: SystemTime,
}

impl SourceDirectory {
    pub(crate) fn ensure_dir(&self, name: &str) -> io::Result<Self> {
        check_name(name)?;
        let handle = match native::open_dir(&self.handle, name, true) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                native::create_dir(&self.handle, name)?
            }
            result => result?,
        };
        Ok(Self { handle, list: true })
    }

    pub(crate) fn cache_file(&self, name: &str, access: CacheFileAccess) -> io::Result<File> {
        check_name(name)?;
        native::cache_file(&self.handle, name, access)
    }

    pub(crate) fn cache_entry(&self, name: &str) -> io::Result<CacheEntry> {
        check_name(name)?;
        native::cache_entry(&self.handle, name)
    }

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

pub(crate) fn same_file(left: &File, right: &File) -> io::Result<bool> {
    Ok(native::directory_id(left)? == native::directory_id(right)?)
}

pub(crate) fn single_link(file: &File) -> io::Result<bool> {
    native::single_link(file)
}
