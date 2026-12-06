use std::{fs::File, io, path::Path};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as native;
#[cfg(windows)]
use windows as native;

/// Opens the record with its privacy checks attached to the actual file handle.
pub(super) fn open(root: &Path, filename: &str) -> io::Result<File> {
    if !root.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    native::open(root, filename)
}
