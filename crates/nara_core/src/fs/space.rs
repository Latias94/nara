use std::{io, path::Path};

/// Additional bytes available to this caller on the destination volume.
/// A successful probe is advisory and does not reserve space.
#[cfg(all(feature = "native-fs", any(unix, windows)))]
pub fn available_space(path: &Path) -> io::Result<Option<u64>> {
    // Windows normalizes parent components before looking up the path.
    for prefix in path.ancestors() {
        if prefix.components().next_back() == Some(std::path::Component::ParentDir)
            && let Some(parent) = prefix.parent().filter(|p| !p.as_os_str().is_empty())
            && !std::fs::metadata(parent)?.is_dir()
        {
            return Err(io::ErrorKind::NotADirectory.into());
        }
    }
    let dir = destination(path, |p| match std::fs::metadata(p) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => match std::fs::symlink_metadata(p)
        {
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unresolved destination entry",
            )),
            Err(probe) => Err(probe),
        },
        Err(error) => Err(error),
    })?;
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
    let mut absolute = super::CanonicalPath::resolve_existing(dir)?.into_path_buf();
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
    fn destination_cannot_skip_a_regular_file_or_dangling_link() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        std::fs::write(&file, []).unwrap();
        assert_eq!(
            available_space(&file.join("../file")).unwrap_err().kind(),
            io::ErrorKind::NotADirectory
        );
        let link = root.path().join("link");
        let missing = root.path().join("missing");
        #[cfg(unix)]
        std::os::unix::fs::symlink(missing, &link).unwrap();
        #[cfg(windows)]
        if let Err(error) = std::os::windows::fs::symlink_dir(missing, &link) {
            if error.raw_os_error() == Some(1314) {
                return;
            }
            panic!("{error}");
        }
        assert!(available_space(&link).is_err());
        assert!(available_space(&link.join("child")).is_err());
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
