use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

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
