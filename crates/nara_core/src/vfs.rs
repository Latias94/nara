//! Raw asset bytes at source-relative paths.

use std::{collections::BTreeMap, fmt, io, ops::Bound};

#[cfg(any(unix, windows))]
mod native;
#[cfg(any(unix, windows))]
mod native_path;
#[cfg(all(windows, feature = "native-fs"))]
pub(crate) use native::is_disk_file;
#[cfg(all(any(unix, windows), feature = "native-fs"))]
pub(crate) use native::sync_directory_handle;
#[cfg(windows)]
pub use native::verify_filesystem_path;
#[cfg(any(unix, windows))]
pub use native::{
    CommitPhase, DirAssetSource, lock_file_exclusive_with_timeout, lock_file_shared_with_timeout,
    open_and_read_bounded, open_regular, read_bounded, sync_file_path, sync_parent_directory,
    wait_for_lock, write_atomic, write_atomic_ephemeral,
};
#[cfg(windows)]
pub use native_path::encode_wide_nul;
#[cfg(target_os = "macos")]
pub use native_path::is_verified_macos_system_symlink;
#[cfg(all(any(unix, windows), feature = "native-fs"))]
pub use native_path::strip_prefix_under;
#[cfg(any(unix, windows))]
pub use native_path::{
    canonical_path, is_link, join_native_path, reject_link_components,
    reject_link_components_under, same_path, strip_verbatim_prefix, to_slash_path,
};

/// Checks canonical component boundaries, including the root itself.
pub fn contains_path(root: &std::path::Path, candidate: &std::path::Path) -> bool {
    let exact = candidate.starts_with(root);
    #[cfg(windows)]
    if !exact {
        return native_path::strip_prefix_under(root, candidate).is_some();
    }
    exact
}

/// Bounds readers without filesystem metadata, including in-memory manifests.
pub fn read_stream_bounded(reader: impl io::Read, limit: usize) -> io::Result<Vec<u8>> {
    read_sized_stream(reader, limit, 0)
}

fn read_sized_stream(reader: impl io::Read, limit: usize, size: u64) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let too_large = || {
        io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("file exceeds {limit} bytes"),
        )
    };
    if size > limit as u64 {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size as usize)
        .map_err(io::Error::other)?;
    reader
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(too_large());
    }
    Ok(bytes)
}

/// A source-relative UTF-8 path with `/` separators and portable filenames.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VfsPath(String);

impl VfsPath {
    /// The source directory itself, with an empty string representation.
    pub const ROOT: Self = Self(String::new());

    /// Accepts a non-empty path without normalizing its spelling.
    pub fn new(path: impl Into<String>) -> io::Result<Self> {
        let path = path.into();
        if !path.split('/').all(is_portable_component) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a non-empty portable asset path",
            ));
        }
        Ok(Self(path))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn child(&self, name: &str) -> Self {
        if self.0.is_empty() {
            Self(name.to_owned())
        } else {
            Self(format!("{}/{name}", self.0))
        }
    }
}

impl fmt::Display for VfsPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

pub(crate) fn is_portable_component(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name
            .bytes()
            .any(|byte| byte < 32 || b"\"*/:<>?\\|".contains(&byte))
    {
        return false;
    }
    let stem = name.split_once('.').map_or(name, |(stem, _)| stem);
    let stem = stem.trim_end_matches(' ');
    let reserved = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
    if reserved
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(device))
    {
        return false;
    }
    let device_number = stem.get(3..).unwrap_or_default();
    let is_device_number = matches!(device_number.as_bytes(), [b'1'..=b'9'])
        || matches!(device_number, "¹" | "²" | "³");
    let numbered_device = stem.get(..3).is_some_and(|prefix| {
        prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT")
    });
    !(numbered_device && is_device_number)
}

/// A synchronous byte source. Runtime owners choose how to schedule its I/O.
pub trait AssetSource: Send + Sync {
    /// Reads a complete file. A directory returns [`io::ErrorKind::IsADirectory`].
    fn read_bytes(&self, path: &VfsPath) -> io::Result<Vec<u8>>;

    /// Checks for a file or directory. I/O failures are reported as `false`.
    fn exists(&self, path: &VfsPath) -> bool;

    /// Lists immediate children in lexicographic order, with paths relative to the source root.
    fn list_dir(&self, dir: &VfsPath) -> io::Result<Vec<VfsPath>>;
}

/// A byte source whose directory structure is inferred from its files.
#[derive(Default)]
pub struct MemoryAssetSource {
    files: BTreeMap<String, Vec<u8>>,
}

impl MemoryAssetSource {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Consumes the source in path order without copying file names or payloads.
    /// Directories are implicit in the returned file paths.
    pub fn into_files(self) -> impl Iterator<Item = (VfsPath, Vec<u8>)> {
        self.files
            .into_iter()
            .map(|(path, bytes)| (VfsPath(path), bytes))
    }

    /// Inserts or replaces a file and creates its parent directories as needed.
    pub fn insert(&mut self, path: &VfsPath, bytes: impl Into<Vec<u8>>) -> io::Result<()> {
        if self.is_directory(path) {
            return Err(io::ErrorKind::IsADirectory.into());
        }
        if self.has_file_ancestor(path) {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        self.files.insert(path.0.clone(), bytes.into());
        Ok(())
    }

    fn files_below(&self, dir: &VfsPath) -> impl Iterator<Item = &str> {
        let prefix = if dir == &VfsPath::ROOT {
            String::new()
        } else {
            format!("{dir}/")
        };
        self.files
            .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
            .map_while(move |(path, _)| path.strip_prefix(&prefix))
    }

    fn is_directory(&self, path: &VfsPath) -> bool {
        path == &VfsPath::ROOT
            || (!self.files.is_empty() && self.files_below(path).next().is_some())
    }

    fn has_file_ancestor(&self, path: &VfsPath) -> bool {
        let path = path.as_str();
        path.match_indices('/')
            .any(|(end, _)| self.files.contains_key(&path[..end]))
    }
}

impl AssetSource for MemoryAssetSource {
    fn read_bytes(&self, path: &VfsPath) -> io::Result<Vec<u8>> {
        if let Some(bytes) = self.files.get(path.as_str()) {
            return Ok(bytes.clone());
        }
        Err(if self.is_directory(path) {
            io::ErrorKind::IsADirectory
        } else if self.has_file_ancestor(path) {
            io::ErrorKind::NotADirectory
        } else {
            io::ErrorKind::NotFound
        }
        .into())
    }

    fn exists(&self, path: &VfsPath) -> bool {
        self.files.contains_key(path.as_str()) || self.is_directory(path)
    }

    fn list_dir(&self, dir: &VfsPath) -> io::Result<Vec<VfsPath>> {
        let mut children = Vec::new();
        let mut previous = None;
        for path in self.files_below(dir) {
            let name = path.split_once('/').map_or(path, |(name, _)| name);
            if previous != Some(name) {
                children.push(dir.child(name));
                previous = Some(name);
            }
        }
        if children.is_empty() && dir != &VfsPath::ROOT {
            return Err(
                if self.files.contains_key(dir.as_str()) || self.has_file_ancestor(dir) {
                    io::ErrorKind::NotADirectory
                } else {
                    io::ErrorKind::NotFound
                }
                .into(),
            );
        }
        children.sort_unstable();
        Ok(children)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_listing_deduplicates_and_sorts_immediate_children() {
        let mut source = MemoryAssetSource::new();
        for path in [
            "root/a/z",
            "root/a/x",
            "root/a!/file",
            "root/b",
            "root-two/c",
        ] {
            source.insert(&VfsPath::new(path).unwrap(), []).unwrap();
        }
        let root = VfsPath::new("root").unwrap();
        let children = source.list_dir(&root).unwrap();
        let paths = children.iter().map(VfsPath::as_str).collect::<Vec<_>>();
        assert_eq!(paths, ["root/a", "root/a!", "root/b"]);
        let children = source.list_dir(&VfsPath::ROOT).unwrap();
        let paths = children.iter().map(VfsPath::as_str).collect::<Vec<_>>();
        assert_eq!(paths, ["root", "root-two"]);
        assert_eq!(
            source
                .list_dir(&VfsPath::new("root/b/absent").unwrap())
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotADirectory
        );
        assert_eq!(
            source
                .list_dir(&VfsPath::new("root/missing").unwrap())
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }
}
