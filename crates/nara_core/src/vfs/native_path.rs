use crate::fs::{CanonicalPath, is_link};
#[cfg(windows)]
use std::ffi::OsStr;
use std::{
    borrow::Cow,
    path::{Component, Path, PathBuf},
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
/// Windows verbatim paths require native separators and reject literal `.` segments, so
/// redundant `CurDir` segments are stripped while preserving `..` for safe canonical resolution.
pub fn join_native_path(base: &Path, path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use std::path::Component;

        let normalized: Cow<'_, Path> = if path.as_os_str().as_encoded_bytes().contains(&b'/') {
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
            Cow::Owned(PathBuf::from(std::ffi::OsString::from_wide(&units)))
        } else {
            Cow::Borrowed(path)
        };
        if normalized.is_absolute() {
            return normalized.into_owned();
        }
        let mut joined = base.to_path_buf();
        for component in normalized.components() {
            match component {
                Component::CurDir => {}
                Component::Normal(part) => joined.push(part),
                Component::ParentDir => joined.push(".."),
                Component::RootDir | Component::Prefix(_) => joined.push(component.as_os_str()),
            }
        }
        joined
    }
    #[cfg(not(windows))]
    {
        base.join(path)
    }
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

// On Windows GetFullPathNameW collapses parent steps. Expand only the anchor so
// every component in the caller's tail survives until filesystem inspection.
#[cfg(windows)]
fn absolute_unresolved(path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_owned());
    }
    let mut parts = path.components();
    let (base, tail) = match parts.next() {
        Some(anchor @ (Component::Prefix(_) | Component::RootDir)) => (
            std::path::absolute(Path::new(anchor.as_os_str()))?,
            parts.as_path(),
        ),
        Some(_) => (std::env::current_dir()?, path),
        None => return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty path")),
    };
    // PathBuf::push normalizes parent steps on verbatim bases, and raw tail append
    // leaves portable `/` unsplit when `base` carries a verbatim `\\?\` prefix.
    let mut absolute = base.into_os_string();
    for part in tail.components() {
        let segment = match part {
            Component::CurDir => continue,
            Component::ParentDir => OsStr::new(".."),
            Component::Normal(name) => name,
            Component::Prefix(_) | Component::RootDir => part.as_os_str(),
        };
        if !absolute.as_encoded_bytes().ends_with(b"\\") {
            absolute.push(r"\");
        }
        absolute.push(segment);
    }
    Ok(absolute.into())
}

#[cfg(not(windows))]
fn absolute_unresolved(path: &Path) -> io::Result<PathBuf> {
    std::path::absolute(path)
}

#[cfg(windows)]
fn validate_link_target(target: &Path) -> io::Result<()> {
    if target.is_relative() && matches!(target.components().next(), Some(Component::Prefix(_))) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "drive-relative link target",
        ));
    }
    Ok(())
}

/// Resolves existing ancestors and intermediate/final links even if the destination is missing.
/// Fails with [`io::ErrorKind::InvalidInput`] if link resolution exceeds 40 hops.
pub fn canonical_path(path: &Path) -> io::Result<PathBuf> {
    use std::collections::VecDeque;
    use std::ffi::OsString;

    const MAX_SYMLINK_HOPS: usize = 40;
    let mut resolved = PathBuf::new();
    let mut pending = VecDeque::new();
    for comp in absolute_unresolved(path)?.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => resolved.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => pending.push_back(OsString::from("..")),
            Component::Normal(part) => pending.push_back(part.to_os_string()),
        }
    }

    let mut hops = 0usize;
    let mut missing_depth = 0usize;
    let mut resolved_is_dir = true;

    while let Some(part) = pending.pop_front() {
        if part == "." {
            if missing_depth == 0 && !resolved_is_dir {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "path traverses through a non-directory",
                ));
            }
            continue;
        }
        if part == ".." {
            if missing_depth > 0 {
                resolved.pop();
                missing_depth -= 1;
            } else {
                if !resolved_is_dir {
                    return Err(io::Error::new(
                        io::ErrorKind::NotADirectory,
                        "path traverses through a non-directory",
                    ));
                }
                resolved = CanonicalPath::resolve_existing(&resolved)?.into_path_buf();
                resolved.pop();
                resolved_is_dir = true;
            }
            continue;
        }
        if missing_depth > 0 {
            resolved.push(part);
            missing_depth += 1;
            continue;
        }
        if !resolved_is_dir {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "path traverses through a non-directory",
            ));
        }
        let candidate = resolved.join(&part);
        match fs::symlink_metadata(&candidate) {
            Ok(meta) if is_link(&meta) => {
                hops += 1;
                if hops > MAX_SYMLINK_HOPS {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "too many levels of symbolic links",
                    ));
                }
                let target = fs::read_link(&candidate)?;
                #[cfg(windows)]
                validate_link_target(&target)?;
                let mut target_prefix = None;
                let mut target_has_root = false;
                let mut target_parts = Vec::new();
                for comp in target.components() {
                    match comp {
                        Component::Prefix(prefix) => {
                            target_prefix = Some(prefix.as_os_str().to_os_string());
                        }
                        Component::RootDir => target_has_root = true,
                        Component::CurDir => {}
                        Component::ParentDir => target_parts.push(OsString::from("..")),
                        Component::Normal(name) => target_parts.push(name.to_os_string()),
                    }
                }
                if let Some(prefix) = target_prefix {
                    let mut new_root = PathBuf::from(prefix);
                    if target_has_root {
                        new_root.push(std::path::MAIN_SEPARATOR_STR);
                    }
                    resolved = new_root;
                    resolved_is_dir = true;
                } else if target_has_root {
                    // Preserve drive/UNC prefix on Windows when a symlink target is root-relative.
                    let mut new_root = PathBuf::new();
                    if let Some(Component::Prefix(prefix)) = resolved.components().next() {
                        new_root.push(prefix.as_os_str());
                    }
                    new_root.push(std::path::MAIN_SEPARATOR_STR);
                    resolved = new_root;
                    resolved_is_dir = true;
                }
                for name in target_parts.into_iter().rev() {
                    pending.push_front(name);
                }
            }
            Ok(meta) => {
                resolved = candidate;
                resolved_is_dir = meta.is_dir();
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Deepest existing ancestor is now free of intermediate links; canonicalize it
                // once before appending the missing tail.
                resolved = CanonicalPath::resolve_existing(&resolved)?.into_path_buf();
                resolved.push(part);
                missing_depth = 1;
            }
            Err(error) => return Err(error),
        }
    }

    if missing_depth == 0 {
        resolved = CanonicalPath::resolve_existing(&resolved)?.into_path_buf();
    }
    Ok(resolved)
}

/// Compare canonical components, treating ordinary and verbatim drive/UNC prefixes alike.
/// macOS volumes may be case sensitive, so retain exact spelling for containment there.
#[cfg(windows)]
pub fn same_path(left: &Path, right: &Path) -> bool {
    left == right || strip_prefix_under(left, right).is_some_and(|tail| tail.as_os_str().is_empty())
}

/// Compare canonical components, treating ordinary and verbatim drive/UNC prefixes alike.
/// macOS volumes may be case sensitive, so retain exact spelling for containment there.
#[cfg(not(windows))]
pub fn same_path(left: &Path, right: &Path) -> bool {
    left == right
}

/// Reject existing link components, including dangling links and NTFS junctions.
/// On macOS, verified OS system root symlinks (`/var`, `/tmp`, `/etc` -> `/private/*`) are
/// permitted so callers writing beneath `std::env::temp_dir()` are not falsely blocked.
/// Callers must control the parent directory while preparing and writing the file.
pub fn reject_link_components(path: &Path) -> io::Result<()> {
    let path = absolute_unresolved(path)?;
    let mut parts = path.components();
    let mut root = PathBuf::new();
    while let Some(anchor @ (Component::Prefix(_) | Component::RootDir)) = parts.clone().next() {
        root.push(anchor.as_os_str());
        parts.next();
    }
    check_components(root, parts.as_path(), false)
}

/// Rejects any existing link component (including dangling links and NTFS junctions) strictly
/// beneath a trusted `base` directory without flagging trusted ancestors of `base`.
pub fn reject_link_components_under(base: &Path, target: &Path) -> io::Result<()> {
    let base = absolute_unresolved(base)?;
    let target = absolute_unresolved(target)?;
    let (current, relative) = if let Some(relative) = strip_prefix_under(&base, &target) {
        (base, relative)
    } else if let Some((prefix, relative)) = strip_canonical_base_prefix(&base, &target)? {
        (prefix, relative)
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "target path is outside the trusted base directory",
        ));
    };
    check_components(current, &relative, true)
}

fn check_components(mut current: PathBuf, relative: &Path, confined: bool) -> io::Result<()> {
    let mut depth = 0usize;
    let mut parts = relative.components().peekable();
    while let Some(component) = parts.next() {
        match component {
            Component::CurDir => continue,
            Component::ParentDir => {
                if confined && depth == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "target path is outside the trusted base directory",
                    ));
                }
                depth = depth.saturating_sub(1);
                current.pop();
                continue;
            }
            Component::Normal(part) => {
                depth += 1;
                current.push(part);
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "target path is outside the trusted base directory",
                ));
            }
        }
        #[cfg(target_os = "macos")]
        if !confined && is_verified_macos_system_symlink(&current) {
            current = CanonicalPath::resolve_existing(&current)?.into_path_buf();
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) if is_link(&meta) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "output path traverses a link",
                ));
            }
            Ok(meta) if !meta.is_dir() && parts.peek().is_some() => {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn strip_canonical_base_prefix(
    base: &Path,
    target: &Path,
) -> io::Result<Option<(PathBuf, PathBuf)>> {
    let canonical_base = match CanonicalPath::resolve_existing(base) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    // Match the shallowest existing ancestor of `target` that resolves to `canonical_base`
    // (handles Windows 8.3 short paths such as `RUNNER~1` vs `runneradmin` and aliased mounts)
    // so any interior link or self-looping link beneath `base` remains in `relative` and is rejected.
    let ancestors: Vec<&Path> = target.ancestors().collect();
    for &prefix in ancestors.iter().rev() {
        let Ok(canonical_prefix) = CanonicalPath::resolve_existing(prefix) else {
            continue;
        };
        if same_path(&canonical_base, &canonical_prefix)
            && let Ok(relative) = target.strip_prefix(prefix)
        {
            return Ok(Some((prefix.to_path_buf(), relative.to_path_buf())));
        }
    }
    Ok(None)
}

#[cfg(windows)]
fn ordinal_equal(a: &OsStr, b: &OsStr) -> bool {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CompareStringOrdinal(
            a: *const u16,
            len_a: i32,
            b: *const u16,
            len_b: i32,
            ignore_case: i32,
        ) -> i32;
    }
    let a: Vec<_> = a.encode_wide().collect();
    let b: Vec<_> = b.encode_wide().collect();
    let (Ok(m), Ok(n)) = (i32::try_from(a.len()), i32::try_from(b.len())) else {
        return false;
    };
    const CSTR_EQUAL: i32 = 2;
    // SAFETY: Both live UTF-16 buffers have the explicit lengths passed here.
    unsafe { CompareStringOrdinal(a.as_ptr(), m, b.as_ptr(), n, 1) == CSTR_EQUAL }
}

#[cfg(windows)]
fn same_windows_prefix(left: &Path, right: &Path) -> bool {
    #[cfg(feature = "native-fs")]
    let identity = crate::fs::FileIdentity::at;
    #[cfg(not(feature = "native-fs"))]
    let identity =
        |path: &Path| CanonicalPath::resolve_existing(path).map(CanonicalPath::into_path_buf);
    match_windows_ancestors(left, right, identity)
}

#[cfg(windows)]
fn match_windows_ancestors<I: PartialEq>(
    left: &Path,
    right: &Path,
    identity: impl Fn(&Path) -> io::Result<I>,
) -> bool {
    // Walk missing components in lockstep. Never fold two distinct existing
    // directories together, even when their spellings differ only in case.
    let mut suffix_case_differs = false;
    for (a, b) in left.ancestors().zip(right.ancestors()) {
        match (identity(a), identity(b)) {
            (Ok(x), Ok(y)) => {
                #[cfg(feature = "native-fs")]
                let suffix_matches = !suffix_case_differs
                    || matches!(crate::fs::FileIdentity::case_sensitive(a), Ok(false));
                #[cfg(not(feature = "native-fs"))]
                let suffix_matches = !suffix_case_differs;
                return x == y && suffix_matches;
            }
            // An offline drive or UNC share may have no reachable ancestor.
            // Retain the portable lexical comparison only for unresolved pairs.
            (Err(x), Err(y))
                if x.kind() == io::ErrorKind::NotFound && y.kind() == io::ErrorKind::NotFound => {}
            _ => return false,
        }
        if a.parent().is_none() && b.parent().is_none() {
            return a.as_os_str().eq_ignore_ascii_case(b.as_os_str());
        }
        let (Some(x), Some(y)) = (a.file_name(), b.file_name()) else {
            return false;
        };
        if x != y {
            if !ordinal_equal(x, y) {
                return false;
            }
            suffix_case_differs = true;
        }
    }
    true
}

/// Return the relative suffix below a native root, preserving its spelling.
pub fn strip_prefix_under(base: &Path, target: &Path) -> Option<PathBuf> {
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        target.strip_prefix(base).ok().map(Path::to_path_buf)
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(suffix) = target.strip_prefix(base) {
            return Some(suffix.to_owned());
        }
        let mut parts = target.components();
        let mut prefix = PathBuf::new();
        for _ in base.components() {
            prefix.push(parts.next()?);
        }
        // Resolve existing aliases on the actual volume. Missing names must
        // agree exactly and the returned suffix retains the event spelling.
        for (a, b) in base.ancestors().zip(prefix.ancestors()) {
            match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
                (Ok(x), Ok(y)) => {
                    return (x.is_dir() && x.dev() == y.dev() && x.ino() == y.ino())
                        .then(|| parts.as_path().to_owned());
                }
                (Err(x), Err(y))
                    if x.kind() == io::ErrorKind::NotFound
                        && y.kind() == io::ErrorKind::NotFound
                        && a.file_name() == b.file_name() => {}
                _ => return None,
            }
        }
        None
    }
    #[cfg(windows)]
    {
        let base_norm = strip_verbatim_prefix(base);
        let target_norm = strip_verbatim_prefix(target);
        let mut target_components = target_norm.components();
        let mut prefix = PathBuf::new();
        for _ in base_norm.components() {
            prefix.push(target_components.next()?);
        }
        if base_norm.as_ref() != prefix && !same_windows_prefix(&base_norm, &prefix) {
            return None;
        }
        Some(target_components.as_path().to_path_buf())
    }
}

#[cfg(target_os = "macos")]
pub fn is_verified_macos_system_symlink(path: &Path) -> bool {
    let expected = match path.to_str() {
        Some("/var") => Path::new("/private/var"),
        Some("/tmp") => Path::new("/private/tmp"),
        Some("/etc") => Path::new("/private/etc"),
        _ => return false,
    };
    CanonicalPath::resolve_existing(path)
        .map(CanonicalPath::into_path_buf)
        .is_ok_and(|canon| canon == expected)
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
        join_native_path(drive, "./buffers/./mesh.bin"),
        Path::new(r"\\?\D:\engine\project\buffers\mesh.bin")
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

#[cfg(all(test, windows, feature = "native-fs"))]
#[test]
fn missing_unicode_suffix_follows_existing_directory_policy() {
    let temp = tempfile::tempdir().unwrap();
    let sensitive = crate::fs::FileIdentity::case_sensitive(temp.path()).unwrap();
    let root = temp.path().join("École");
    let event = temp.path().join("école/Art");
    assert_eq!(
        strip_prefix_under(&root, &event),
        (!sensitive).then(|| PathBuf::from("Art"))
    );
}

#[cfg(all(test, windows))]
#[test]
fn inaccessible_suffix_never_inherits_an_ancestor_case_policy() {
    for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::Other] {
        let calls = std::cell::Cell::new(0);
        let left = Path::new(r"\\server\Share\Assets");
        let right = Path::new(r"\\SERVER\share\ASSETS");
        assert!(!match_windows_ancestors(left, right, |_| {
            calls.set(calls.get() + 1);
            Err::<(), _>(io::Error::from(kind))
        }));
        assert_eq!(calls.get(), 2);
        assert!(match_windows_ancestors(left, right, |_| Err::<(), _>(
            io::ErrorKind::NotFound.into()
        )));
    }
}

#[cfg(all(test, windows))]
#[test]
fn windows_link_checks_preserve_parent_steps_and_reject_drive_relative_targets() {
    for path in [
        r"Z:\root\link\..\file",
        r"\\?\Z:\root\link\..\file",
        r"\\server\share\link\..\file",
    ] {
        let path = Path::new(path);
        assert_eq!(absolute_unresolved(path).unwrap(), path);
        validate_link_target(path).unwrap();
    }
    validate_link_target(Path::new(r"\root\file")).unwrap();
    assert_eq!(
        validate_link_target(Path::new("Z:file"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
}
