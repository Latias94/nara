use std::{
    fs::File,
    io,
    os::unix::fs::MetadataExt as _,
    time::{Duration, SystemTime},
};

use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, RenameFlags, Stat, fstat, mkdirat, openat, renameat,
    renameat_with, statat, unlinkat,
};

use super::{READ_FLAGS, open_dir, open_error};
use crate::fs::{FileAccess, FileEntry, link_error};

pub(in crate::fs) fn create_dir(parent: &File, name: &str, authored: bool) -> io::Result<File> {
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

pub(in crate::fs) fn cache_file(parent: &File, name: &str, access: FileAccess) -> io::Result<File> {
    let flags = match access {
        FileAccess::Read | FileAccess::Touch => OFlags::RDONLY,
        FileAccess::Lock => OFlags::RDWR | OFlags::CREATE,
        FileAccess::Stage | FileAccess::PublicStage => OFlags::RDWR | OFlags::CREATE | OFlags::EXCL,
    };
    let mode = if matches!(access, FileAccess::PublicStage) {
        Mode::from_bits_truncate(0o666)
    } else {
        Mode::RUSR | Mode::WUSR
    };
    let opened = openat(parent, name, READ_FLAGS | flags, mode);
    // On macOS two writers racing to create the same lock can see ENOENT
    // on the losing openat. Only accept an existing file on the second open.
    #[cfg(target_os = "macos")]
    let opened = match opened {
        Err(rustix::io::Errno::NOENT) if access == FileAccess::Lock => {
            openat(parent, name, READ_FLAGS | OFlags::RDWR, Mode::empty())
        }
        result => result,
    };
    let file = File::from(opened.map_err(open_error)?);
    if !file.metadata()?.is_file() {
        return Err(link_error());
    }
    Ok(file)
}

pub(in crate::fs) fn open_publish_file(parent: &File, name: &str) -> io::Result<File> {
    cache_file(parent, name, FileAccess::Read)
}

fn regular_entry(parent: &File, name: &str) -> io::Result<Stat> {
    let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(link_error());
    }
    Ok(stat)
}

pub(in crate::fs) fn cache_entry(parent: &File, name: &str) -> io::Result<FileEntry> {
    let stat = regular_entry(parent, name)?;
    Ok(FileEntry {
        bytes: u64::try_from(stat.st_size).map_err(|_| io::ErrorKind::InvalidData)?,
        modified: modified_time(stat.st_mtime, stat.st_mtime_nsec)?,
    })
}

// Stat timestamps use different integer widths across Unix targets.
fn modified_time(seconds: impl TryInto<i64>, nanos: impl TryInto<u32>) -> io::Result<SystemTime> {
    let seconds = seconds.try_into().map_err(|_| io::ErrorKind::InvalidData)?;
    let nanos = nanos.try_into().map_err(|_| io::ErrorKind::InvalidData)?;
    if nanos >= 1_000_000_000 {
        return Err(io::ErrorKind::InvalidData.into());
    }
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

pub(in crate::fs) fn remove_cache_entry(
    parent: &File,
    name: &str,
    expected: FileEntry,
    staging: bool,
) -> io::Result<bool> {
    let file = cache_file(parent, name, FileAccess::Read)?;
    if (staging && file.try_lock().is_err()) || cache_entry(parent, name)? != expected {
        return Ok(false);
    }
    remove_staging(parent, &file, name)?;
    Ok(true)
}

pub(in crate::fs) fn remove_staging(parent: &File, file: &File, name: &str) -> io::Result<()> {
    // Only unlink a private quarantine entry. A rename by another writer
    // between open and retirement must never authorize deleting its file.
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(io::Error::other)?;
    let quarantine = format!(".nara-retire-{:032x}", u128::from_ne_bytes(nonce));
    renameat_with(
        parent,
        name,
        parent,
        quarantine.as_str(),
        RenameFlags::NOREPLACE,
    )?;
    if let Err(error) = unlink_quarantine(parent, file, &quarantine) {
        let _ = renameat_with(
            parent,
            quarantine.as_str(),
            parent,
            name,
            RenameFlags::NOREPLACE,
        );
        return Err(error);
    }
    Ok(())
}

pub(in crate::fs) fn unlink_quarantine(
    parent: &File,
    file: &File,
    quarantine: &str,
) -> io::Result<()> {
    verify_staging(parent, file, quarantine)?;
    Ok(unlinkat(parent, quarantine, AtFlags::empty())?)
}

pub(in crate::fs) fn publish_staging(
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
        // An existing source must move atomically too. Linking then unlinking can
        // publish two names and report success despite failing to remove the source.
        renameat_with(parent, staging, parent, name, RenameFlags::NOREPLACE)?;
    }
    Ok(())
}

pub(in crate::fs) fn verify_staging(parent: &File, file: &File, name: &str) -> io::Result<()> {
    let opened = fstat(file)?;
    let named = regular_entry(parent, name)?;
    if (named.st_dev, named.st_ino) != (opened.st_dev, opened.st_ino) {
        return Err(link_error());
    }
    Ok(())
}

pub(in crate::fs) fn single_link(file: &File) -> io::Result<bool> {
    Ok(file.metadata()?.nlink() == 1)
}

#[test]
fn stat_timestamps_reject_overflow_and_invalid_fractional_seconds() {
    assert_eq!(
        modified_time(-1_i32, 500_000_000_u64).unwrap(),
        SystemTime::UNIX_EPOCH - Duration::from_millis(500)
    );
    for nanos in [-1, 1_000_000_000, i64::MAX] {
        assert_eq!(
            modified_time(0, nanos).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
    assert!(modified_time(u64::MAX, 0).is_err());
}
