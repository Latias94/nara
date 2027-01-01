use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use nara_core::fs::{CanonicalPath, is_link};
pub use nara_core::vfs::open_regular;

use super::CaptureValidationError;

#[derive(Debug)]
pub enum OutputValidationError {
    InvalidRequest(CaptureValidationError),
    Io(io::Error),
}

impl From<io::Error> for OutputValidationError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl std::fmt::Display for OutputValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequest(error) => error.fmt(f),
            Self::Io(error) => error.fmt(f),
        }
    }
}
impl std::error::Error for OutputValidationError {}

pub(super) fn is_png_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.as_encoded_bytes().eq_ignore_ascii_case(b"png"))
}

/// Resolves the destination parent and permits replacement of existing PNGs only.
pub fn validate_png_output(
    out: &Path,
    protected: &[&Path],
) -> Result<PathBuf, OutputValidationError> {
    if !is_png_path(out) {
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
    nara_core::vfs::reject_link_components(parent)?;
    let out = CanonicalPath::resolve_existing(parent)?.join_portable(name);
    let existing = match fs::symlink_metadata(&out) {
        Ok(metadata) if metadata.is_file() && !is_link(&metadata) => Some(metadata),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "capture output must be a regular file, without a symlink",
            )
            .into());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let resolved = CanonicalPath::resolve(&out)?;
    for input in protected {
        let input = CanonicalPath::resolve(input)?;
        if resolved.same_as(&input) {
            return Err(invalid(
                "capture output must be distinct from the archive and comparison reference",
            ));
        }
        if existing.is_some()
            && input.is_file()
            && nara_core::fs::same_file(&open_regular(&out)?, &open_regular(&input)?)?
        {
            return Err(invalid(
                "capture output links to the archive or comparison reference",
            ));
        }
    }
    if existing.is_some() {
        let mut file = open_regular(&out)?;
        if file.metadata()?.len() != 0 {
            let mut signature = [0; 8];
            if let Err(error) = file.read_exact(&mut signature)
                && error.kind() != io::ErrorKind::UnexpectedEof
            {
                return Err(error.into());
            }
            if &signature != b"\x89PNG\r\n\x1a\n" {
                return Err(invalid(
                    "capture output already contains data without a PNG signature",
                ));
            }
        }
    }
    Ok(out)
}

fn invalid(message: &'static str) -> OutputValidationError {
    OutputValidationError::InvalidRequest(CaptureValidationError::Bounds(message))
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
