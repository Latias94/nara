use std::{
    ffi::OsStr,
    fs::{self, File, Metadata},
    io,
    os::unix::{ffi::OsStrExt as _, fs::MetadataExt as _},
    path::Path,
};

use rustix::{
    fs::{
        AtFlags, CWD, Dir, FileType, Mode, OFlags, RenameFlags, open, openat, renameat_with, statat,
    },
    io::Errno,
};

use super::{SafeDirEntry, link_error};

#[path = "writable/unix.rs"]
mod writable;
pub(super) use writable::*;

const READ_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK);

pub(super) fn open_root(path: &Path, _list: bool) -> io::Result<File> {
    let path = super::base::strip_trailing_separators(path);
    let path = path.as_ref();
    Ok(open(path, READ_FLAGS | OFlags::DIRECTORY, Mode::empty())
        .map_err(|error| {
            if error == Errno::NOTDIR
                && fs::symlink_metadata(path).is_ok_and(|meta| super::is_link(&meta))
            {
                return link_error();
            }
            open_error(error)
        })?
        .into())
}

pub(super) fn open_dir(parent: &File, name: &str, _list: bool) -> io::Result<File> {
    Ok(
        openat(parent, name, READ_FLAGS | OFlags::DIRECTORY, Mode::empty())
            .map_err(|error| {
                if error == Errno::NOTDIR
                    && statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|stat| {
                        FileType::from_raw_mode(stat.st_mode) == FileType::Symlink
                    })
                {
                    return link_error();
                }
                open_error(error)
            })?
            .into(),
    )
}

pub(super) fn open_file(parent: &File, name: &str) -> io::Result<File> {
    let file = File::from(openat(parent, name, READ_FLAGS, Mode::empty()).map_err(open_error)?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok(file)
}

pub(super) fn publish_dir_noreplace(source: &Path, destination: &Path) -> io::Result<()> {
    renameat_with(CWD, source, CWD, destination, RenameFlags::NOREPLACE)?;
    Ok(())
}

fn open_error(error: Errno) -> io::Error {
    match error {
        Errno::LOOP => link_error(),
        #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
        Errno::MLINK => link_error(),
        #[cfg(target_os = "netbsd")]
        Errno::FTYPE => link_error(),
        Errno::NOTDIR => io::Error::new(
            io::ErrorKind::NotADirectory,
            "expected a directory without links",
        ),
        _ => error.into(),
    }
}

pub(super) fn visit_dir_entries(
    directory: &File,
    mut visit: impl FnMut(SafeDirEntry) -> io::Result<()>,
) -> io::Result<()> {
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let kind = match entry.file_type() {
            FileType::Unknown => match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => FileType::from_raw_mode(stat.st_mode),
                Err(Errno::NOENT) => continue,
                Err(error) => return Err(error.into()),
            },
            kind => kind,
        };
        visit(SafeDirEntry {
            name: OsStr::from_bytes(name.to_bytes()).to_owned(),
            is_dir: kind == FileType::Directory,
            is_link: kind == FileType::Symlink,
        })?;
    }
    Ok(())
}

pub(super) type FileId = (u64, u64);

pub(super) fn open_nofollow_options() -> fs::OpenOptions {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut options = fs::OpenOptions::new();
    options.custom_flags(OFlags::NOFOLLOW.union(OFlags::NONBLOCK).bits() as i32);
    options
}

pub(super) fn directory_id(directory: &File) -> io::Result<FileId> {
    Ok(identity(&directory.metadata()?))
}

pub(super) fn directory_id_at(path: &Path) -> io::Result<(u64, u64)> {
    Ok(identity(&fs::metadata(path)?))
}

fn identity(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}
