use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
};

/// Opens before inspecting the file type. A FIFO cannot block the type check on Unix.
pub fn open_regular(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("expected a regular file"));
    }
    Ok(file)
}

/// Resolves the destination parent and permits replacement of existing PNGs only.
pub fn validate_png_output(out: &Path, protected: &[&Path]) -> io::Result<PathBuf> {
    if !out
        .extension()
        .is_some_and(|ext| ext.as_encoded_bytes().eq_ignore_ascii_case(b"png"))
    {
        return Err(invalid("capture output must have a .png extension"));
    }
    let name = out
        .file_name()
        .filter(|name| {
            out.as_os_str()
                .as_encoded_bytes()
                .ends_with(name.as_encoded_bytes())
        })
        .ok_or_else(|| invalid("expected a PNG file path"))?;
    #[cfg(windows)]
    if !name
        .to_str()
        .is_some_and(|name| nara_core::vfs::VfsPath::new(name).is_ok())
    {
        return Err(invalid("expected a portable PNG filename"));
    }
    let absolute = std::path::absolute(out)?;
    let parent = absolute
        .parent()
        .ok_or_else(|| invalid("expected an output directory"))?;
    let out = parent.canonicalize()?.join(name);
    let existing = match fs::symlink_metadata(&out) {
        Ok(metadata) if metadata.is_file() && !is_link(&metadata) => Some(metadata),
        Ok(_) => {
            return Err(invalid(
                "capture output must be a regular file, without a symlink",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let resolved = if existing.is_some() {
        out.canonicalize()?
    } else {
        out.clone()
    };
    for input in protected {
        let input = canonical_path(input)?;
        if same_path(&resolved, &input) {
            return Err(invalid(
                "capture output must be distinct from the archive and comparison reference",
            ));
        }
        #[cfg(unix)]
        if let (Some(output), Ok(input)) = (&existing, fs::metadata(&input)) {
            use std::os::unix::fs::MetadataExt;
            if (output.dev(), output.ino()) == (input.dev(), input.ino()) {
                return Err(invalid(
                    "capture output links to the archive or comparison reference",
                ));
            }
        }
    }
    if existing.is_some() {
        let mut file = open_regular(&out)?;
        if file.metadata()?.len() != 0 {
            let mut signature = [0; 8];
            if file.read_exact(&mut signature).is_err() || &signature != b"\x89PNG\r\n\x1a\n" {
                return Err(invalid(
                    "capture output already contains data without a PNG signature",
                ));
            }
        }
    }
    Ok(out)
}

fn canonical_path(path: &Path) -> io::Result<PathBuf> {
    let mut path = std::path::absolute(path)?;
    for _ in 0..40 {
        match path.canonicalize() {
            Ok(path) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Ok(target) = fs::read_link(&path) else {
                    break;
                };
                path = path.with_file_name(target);
            }
            Err(error) => return Err(error),
        }
    }
    let mut ancestor = path.as_path();
    let mut tail = Vec::new();
    let root = loop {
        match ancestor.canonicalize() {
            Ok(root) => break root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let name = ancestor.file_name().ok_or(error)?;
                tail.push(name);
                ancestor = ancestor.parent().ok_or(io::ErrorKind::NotFound)?;
            }
            Err(error) => return Err(error),
        }
    };
    Ok(tail
        .into_iter()
        .rev()
        .fold(root, |path, name| path.join(name)))
}

fn same_path(left: &Path, right: &Path) -> bool {
    left == right
        || cfg!(windows)
            && left
                .as_os_str()
                .as_encoded_bytes()
                .eq_ignore_ascii_case(right.as_os_str().as_encoded_bytes())
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_only_replaces_empty_files_and_pngs() {
        let folder = tempfile::tempdir().unwrap();
        let png = folder.path().join("output.PNG");
        assert!(validate_png_output(&png, &[]).is_ok());
        assert!(validate_png_output(&png, &[&folder.path().join("./output.PNG")]).is_err());
        assert!(validate_png_output(&folder.path().join("nara.toml"), &[]).is_err());
        fs::create_dir(&png).unwrap();
        assert!(validate_png_output(&png, &[]).is_err());
        fs::remove_dir(&png).unwrap();
        fs::write(&png, b"not a PNG").unwrap();
        assert!(validate_png_output(&png, &[]).is_err());
        fs::write(&png, b"\x89PNG\r\n\x1a\n").unwrap();
        assert!(validate_png_output(&png, &[]).is_ok());
        assert!(validate_png_output(&png, &[&png]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn output_rejects_symlinks_and_aliases_through_symlinked_parents() {
        use std::os::unix::fs::symlink;

        let folder = tempfile::tempdir().unwrap();
        let baseline = folder.path().join("baseline.png");
        let link = folder.path().join("link.png");
        let alias = folder.path().join("alias");
        symlink(&baseline, &link).unwrap();
        symlink(folder.path(), &alias).unwrap();
        assert!(validate_png_output(&link, &[]).is_err());
        assert!(validate_png_output(&baseline, &[&link]).is_err());
        assert!(validate_png_output(&baseline, &[&alias.join("baseline.png")]).is_err());
        fs::write(&baseline, b"\x89PNG\r\n\x1a\n").unwrap();
        assert!(validate_png_output(&baseline, &[&link]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn opening_fifo_inputs_is_nonblocking() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};

        let folder = tempfile::tempdir().unwrap();
        let fifo = folder.path().join("input");
        let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!(
            open_regular(&fifo).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
