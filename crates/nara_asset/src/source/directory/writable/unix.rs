use std::{fs::File, io, os::unix::fs::MetadataExt as _};

use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, Stat, fstat, linkat, mkdirat, openat, renameat, statat,
    unlinkat,
};

#[cfg(feature = "cook")]
use std::time::{Duration, SystemTime};

use super::{READ_FLAGS, open_dir, open_error};
#[cfg(feature = "cook")]
use crate::source::directory::CacheEntry;
use crate::source::directory::{CacheFileAccess, link_error};

pub(in crate::source::directory) fn create_dir(
    parent: &File,
    name: &str,
    authored: bool,
) -> io::Result<File> {
    let mode = if authored {
        Mode::RWXU | Mode::RWXG | Mode::RWXO
    } else {
        Mode::RWXU
    };
    match mkdirat(parent, name, mode) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => open_dir(parent, name, true),
        Err(error) => Err(open_error(error)),
    }
}

pub(in crate::source::directory) fn cache_file(
    parent: &File,
    name: &str,
    access: CacheFileAccess,
) -> io::Result<File> {
    let flags = match access {
        CacheFileAccess::Read => OFlags::RDONLY,
        #[cfg(feature = "cook")]
        CacheFileAccess::Touch => OFlags::RDONLY,
        CacheFileAccess::Lock => OFlags::RDWR | OFlags::CREATE,
        CacheFileAccess::Stage | CacheFileAccess::PublicStage => {
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL
        }
    };
    let mode = if matches!(access, CacheFileAccess::PublicStage) {
        Mode::from_bits_truncate(0o666)
    } else {
        Mode::RUSR | Mode::WUSR
    };
    let file = File::from(openat(parent, name, READ_FLAGS | flags, mode).map_err(open_error)?);
    if !file.metadata()?.is_file() {
        return Err(link_error());
    }
    Ok(file)
}

pub(in crate::source::directory) fn open_publish_file(
    parent: &File,
    name: &str,
) -> io::Result<File> {
    cache_file(parent, name, CacheFileAccess::Read)
}

fn regular_entry(parent: &File, name: &str) -> io::Result<Stat> {
    let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(link_error());
    }
    Ok(stat)
}

#[cfg(feature = "cook")]
#[allow(
    clippy::unnecessary_cast,
    reason = "stat time fields vary by Unix target"
)]
pub(in crate::source::directory) fn cache_entry(
    parent: &File,
    name: &str,
) -> io::Result<CacheEntry> {
    let stat = regular_entry(parent, name)?;
    Ok(CacheEntry {
        bytes: stat.st_size as u64,
        modified: modified_time(stat.st_mtime as i64, stat.st_mtime_nsec as u32)?,
    })
}

#[cfg(feature = "cook")]
fn modified_time(seconds: i64, nanos: u32) -> io::Result<SystemTime> {
    let epoch = SystemTime::UNIX_EPOCH;
    let seconds = if seconds < 0 {
        epoch.checked_sub(Duration::from_secs(seconds.unsigned_abs()))
    } else {
        epoch.checked_add(Duration::from_secs(seconds as u64))
    };
    seconds
        .and_then(|value| value.checked_add(Duration::from_nanos(u64::from(nanos))))
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

#[cfg(feature = "cook")]
pub(in crate::source::directory) fn remove_cache_entry(
    parent: &File,
    name: &str,
    expected: CacheEntry,
    staging: bool,
) -> io::Result<bool> {
    if staging {
        let file = cache_file(parent, name, CacheFileAccess::Read)?;
        if file.try_lock().is_err() || cache_entry(parent, name)? != expected {
            return Ok(false);
        }
        remove_staging(parent, &file, name)?;
    } else {
        if cache_entry(parent, name)? != expected {
            return Ok(false);
        }
        unlinkat(parent, name, AtFlags::empty())?;
    }
    Ok(true)
}

pub(in crate::source::directory) fn remove_staging(
    parent: &File,
    file: &File,
    name: &str,
) -> io::Result<()> {
    verify_staging(parent, file, name)?;
    Ok(unlinkat(parent, name, AtFlags::empty())?)
}

pub(in crate::source::directory) fn publish_staging(
    parent: &File,
    file: &File,
    staging: &str,
    name: &str,
    replace: bool,
) -> io::Result<()> {
    verify_staging(parent, file, staging)?;
    if replace {
        renameat(parent, staging, parent, name)?;
    } else {
        linkat(parent, staging, parent, name, AtFlags::empty())?;
        let _ = remove_staging(parent, file, staging);
    }
    Ok(())
}

fn verify_staging(parent: &File, file: &File, name: &str) -> io::Result<()> {
    let opened = fstat(file)?;
    let named = regular_entry(parent, name)?;
    if (named.st_dev, named.st_ino) != (opened.st_dev, opened.st_ino) {
        return Err(link_error());
    }
    Ok(())
}

pub(in crate::source::directory) fn single_link(file: &File) -> io::Result<bool> {
    Ok(file.metadata()?.nlink() == 1)
}
