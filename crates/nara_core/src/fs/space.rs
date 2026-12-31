use std::{io, path::Path};

/// Additional bytes available to this caller on the destination volume.
/// A successful probe is advisory and does not reserve space.
#[cfg(all(feature = "native-fs", any(unix, windows)))]
pub fn available_space(path: &Path) -> io::Result<Option<u64>> {
    let dir = destination(path, |p| std::fs::metadata(p).map(|m| m.is_dir()))?;
    query(dir).map(Some)
}

/// No native volume probe is available in this build.
#[cfg(not(all(feature = "native-fs", any(unix, windows))))]
pub fn available_space(_: &Path) -> io::Result<Option<u64>> {
    Ok(None)
}

#[cfg(all(feature = "native-fs", any(unix, windows)))]
fn destination(
    path: &Path,
    mut is_dir: impl FnMut(&Path) -> io::Result<bool>,
) -> io::Result<&Path> {
    let mut current = path;
    loop {
        if current.as_os_str().is_empty() {
            current = Path::new(".");
        }
        match is_dir(current) {
            Ok(true) => return Ok(current),
            Ok(false) if current == path => (),
            Ok(false) => return Err(io::ErrorKind::NotADirectory.into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound && current.file_name().is_some() => (),
            Err(e) => return Err(e),
        }
        current = current.parent().ok_or(io::ErrorKind::InvalidInput)?;
    }
}

#[cfg(all(feature = "native-fs", windows))]
fn query(dir: &Path) -> io::Result<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    // UNC shares require a trailing separator.
    let mut absolute = std::fs::canonicalize(dir)?;
    absolute.push("");
    let wide = crate::vfs::encode_wide_nul(absolute)?;
    let mut available = 0;
    // SAFETY: wide is terminated and lives through the call. Both optional outputs may be null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(available)
    }
}

#[cfg(all(feature = "native-fs", unix))]
fn query(dir: &Path) -> io::Result<u64> {
    let stat = rustix::fs::statvfs(dir)?;
    capacity(stat.f_bavail, stat.f_frsize, stat.f_bsize)
}

#[cfg(any(test, all(feature = "native-fs", unix)))]
fn capacity(available: u64, fragment: u64, block: u64) -> io::Result<u64> {
    available
        .checked_mul(if fragment == 0 { block } else { fragment })
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "volume capacity exceeds u64"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn available_fragments_use_block_size_only_as_fallback() {
        assert_eq!(capacity(7, 512, 4096).unwrap(), 3584);
        assert_eq!(capacity(7, 0, 4096).unwrap(), 28672);
        assert!(capacity(u64::MAX, 2, 1).is_err());
    }
    #[cfg(all(feature = "native-fs", any(unix, windows)))]
    #[test]
    fn denied_and_invalid_roots_never_cross_volumes() {
        use io::ErrorKind::*;
        let root = std::env::current_dir().unwrap();
        let root = root.ancestors().last().unwrap();
        for kind in [PermissionDenied, InvalidInput, NotFound] {
            let mut probes = 0;
            assert_eq!(
                destination(&root.join("child"), |_| {
                    probes += 1;
                    Err(kind.into())
                })
                .unwrap_err()
                .kind(),
                kind
            );
            assert_eq!(probes, if kind == NotFound { 2 } else { 1 });
        }
        assert_eq!(
            destination(Path::new("foo.bin"), |p| if p == Path::new(".") {
                Ok(true)
            } else {
                Err(NotFound.into())
            })
            .unwrap(),
            Path::new(".")
        );
    }
}
