#[cfg(windows)]
use std::ffi::OsStr;
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};
use std::{fs, io};

/// Converts a native path to the slash-separated spelling used by portable asset paths.
pub fn to_slash_path(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().replace('\\', "/")
}

/// Encodes an OS string as NUL-terminated UTF-16, rejecting interior NUL code units.
#[cfg(windows)]
pub fn encode_wide_nul(value: impl AsRef<OsStr>) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;

    let mut units: Vec<_> = value.as_ref().encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "value contains an interior NUL",
        ));
    }
    units.push(0);
    Ok(units)
}

/// Joins a path that can contain portable separators to a native filesystem path.
/// Windows verbatim paths require native separators, including in the joined suffix.
pub fn join_native_path(base: &Path, path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    #[cfg(windows)]
    if path.as_os_str().as_encoded_bytes().contains(&b'/') {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let units: Vec<_> = path
            .as_os_str()
            .encode_wide()
            .map(|unit| {
                if unit == u16::from(b'/') {
                    u16::from(b'\\')
                } else {
                    unit
                }
            })
            .collect();
        return base.join(std::ffi::OsString::from_wide(&units));
    }
    base.join(path)
}

/// Converts canonical Windows drive and UNC paths for tools and portable text formats.
/// Use the original canonical path for filesystem identity and containment checks.
pub fn strip_verbatim_prefix(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    {
        use std::{
            ffi::OsString,
            path::{Component, Prefix},
        };

        let mut components = path.components();
        if let Some(Component::Prefix(prefix)) = components.next() {
            let mut ordinary = match prefix.kind() {
                Prefix::VerbatimDisk(drive) => OsString::from(format!("{}:", char::from(drive))),
                Prefix::VerbatimUNC(server, share) => {
                    let mut unc = OsString::from(r"\\");
                    unc.push(server);
                    unc.push(r"\");
                    unc.push(share);
                    unc
                }
                _ => return Cow::Borrowed(path),
            };
            ordinary.push(components.as_path().as_os_str());
            return Cow::Owned(PathBuf::from(ordinary));
        }
    }
    Cow::Borrowed(path)
}

/// Resolves existing ancestors and final links even if the destination is missing.
pub fn canonical_path(path: &Path) -> io::Result<PathBuf> {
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

/// Compares canonical spellings, ignoring ASCII case on Windows.
pub fn same_path(left: &Path, right: &Path) -> bool {
    left == right
        || cfg!(windows)
            && left
                .as_os_str()
                .as_encoded_bytes()
                .eq_ignore_ascii_case(right.as_os_str().as_encoded_bytes())
}

/// Includes Windows reparse points.
pub fn is_link(metadata: &fs::Metadata) -> bool {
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

#[cfg(all(test, windows))]
#[test]
fn drive_and_unc_verbatim_paths_convert_for_external_tools() {
    let drive = Path::new(r"\\?\D:\engine\project");
    assert_eq!(
        join_native_path(drive, "content/assets"),
        Path::new(r"\\?\D:\engine\project\content\assets")
    );
    assert_eq!(
        strip_verbatim_prefix(drive),
        Path::new(r"D:\engine\project")
    );
    assert_eq!(
        strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\project")),
        Path::new(r"\\server\share\project")
    );
}

#[cfg(all(test, any(unix, windows)))]
#[test]
fn slash_paths_normalize_backslashes_without_changing_slashes() {
    assert_eq!(to_slash_path(r"assets\scene/file"), "assets/scene/file");
    assert_eq!(to_slash_path("assets/scene/file"), "assets/scene/file");
}

#[cfg(all(test, windows))]
#[test]
fn wide_nul_encoding_appends_terminator() {
    assert_eq!(
        encode_wide_nul("hello").unwrap(),
        [104, 101, 108, 108, 111, 0]
    );
    assert_eq!(encode_wide_nul("").unwrap(), [0]);
}

#[cfg(all(test, windows))]
#[test]
fn wide_nul_encoding_rejects_interior_nul() {
    for value in ["\0hello", "he\0llo", "hello\0"] {
        assert_eq!(
            encode_wide_nul(value).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}

#[cfg(all(test, windows))]
#[test]
fn wide_nul_encoding_preserves_os_code_units() {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};

    let units = [0x4e16, 0xd83d, 0xde80, 0xd800];
    let value = OsString::from_wide(&units);
    assert_eq!(
        encode_wide_nul(value).unwrap(),
        [0x4e16, 0xd83d, 0xde80, 0xd800, 0]
    );
}
