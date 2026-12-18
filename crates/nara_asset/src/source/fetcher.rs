//! Bounded transport reads. Each transport interprets its own URIs.
use std::{collections::BTreeMap, io, ops::Range};

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AssetFetchError {
    #[error("asset not found")]
    NotFound,
    #[error("asset exceeds the {max_bytes}-byte fetch budget")]
    TooLarge { max_bytes: usize },
    #[error(transparent)]
    Io(io::Error),
    #[error("transient asset fetch failure: {0}")]
    Transient(String),
    #[error("asset access denied")]
    Unauthorized,
    #[error("asset fetch cancelled")]
    Cancelled,
    #[error("invalid or unavailable asset byte range")]
    InvalidRange,
}

impl From<io::Error> for AssetFetchError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::NotFound,
            io::ErrorKind::PermissionDenied => Self::Unauthorized,
            _ => Self::Io(error),
        }
    }
}

type FetchResult = Result<Vec<u8>, AssetFetchError>;

/// Enforce the caller's budget before buffering a response. Ranges are exact,
/// half-open byte intervals. The default only supports whole reads.
pub trait AssetFetcher: Send + Sync {
    fn fetch_bytes(&self, uri: &str, max_bytes: usize) -> FetchResult;
    fn fetch_range(&self, _uri: &str, _range: Range<u64>, _max_bytes: usize) -> FetchResult {
        Err(io::Error::from(io::ErrorKind::Unsupported).into())
    }
}

fn range_len(range: &Range<u64>, max_bytes: usize) -> Result<usize, AssetFetchError> {
    let len = range
        .end
        .checked_sub(range.start)
        .ok_or(AssetFetchError::InvalidRange)?;
    if len > max_bytes as u64 {
        return Err(AssetFetchError::TooLarge { max_bytes });
    }
    Ok(len as usize)
}

#[derive(Debug, Default, Clone)]
pub struct MemoryAssetFetcher(BTreeMap<String, Vec<u8>>);

impl MemoryAssetFetcher {
    pub fn new(entries: BTreeMap<String, Vec<u8>>) -> Self {
        Self(entries)
    }
    fn get(&self, uri: &str) -> Result<&[u8], AssetFetchError> {
        self.0
            .get(uri)
            .map(Vec::as_slice)
            .ok_or(AssetFetchError::NotFound)
    }
}

impl AssetFetcher for MemoryAssetFetcher {
    fn fetch_bytes(&self, uri: &str, max_bytes: usize) -> FetchResult {
        let bytes = self.get(uri)?;
        range_len(&(0..bytes.len() as u64), max_bytes)?;
        Ok(bytes.to_vec())
    }

    fn fetch_range(&self, uri: &str, range: Range<u64>, max_bytes: usize) -> FetchResult {
        range_len(&range, max_bytes)?;
        let bytes = self.get(uri)?;
        if range.end > bytes.len() as u64 {
            return Err(AssetFetchError::InvalidRange);
        }
        Ok(bytes[range.start as usize..range.end as usize].to_vec())
    }
}

#[cfg(any(unix, windows))]
pub use disk::DiskAssetFetcher;

#[cfg(any(unix, windows))]
mod disk {
    use super::*;
    #[cfg(feature = "authoring")]
    use nara_core::fs::SafeDir;
    #[cfg(not(feature = "authoring"))]
    use nara_core::vfs::DirAssetSource;
    use nara_core::vfs::VfsPath;
    use std::{
        fs::File,
        io::{Read, Seek, SeekFrom},
        path::Path,
    };

    /// URIs are portable, relative paths beneath a trusted directory. Authoring
    /// builds reject links using directory handles. Runtime-only builds require
    /// the host to control the directory during canonical lookup and open.
    #[derive(Debug)]
    pub struct DiskAssetFetcher {
        #[cfg(feature = "authoring")]
        root: SafeDir,
        #[cfg(not(feature = "authoring"))]
        root: DirAssetSource,
    }

    impl DiskAssetFetcher {
        pub fn new(root: impl AsRef<Path>) -> Result<Self, AssetFetchError> {
            Ok(Self {
                #[cfg(feature = "authoring")]
                root: SafeDir::open_for_lookup(root.as_ref())?,
                #[cfg(not(feature = "authoring"))]
                root: DirAssetSource::new(root)?,
            })
        }

        fn open(&self, uri: &str) -> Result<File, AssetFetchError> {
            let path = VfsPath::new(uri).map_err(|_| AssetFetchError::Unauthorized)?;
            #[cfg(not(feature = "authoring"))]
            return Ok(self.root.open(&path)?);
            #[cfg(feature = "authoring")]
            self.open_relative(&path)
        }

        #[cfg(feature = "authoring")]
        fn open_relative(&self, path: &VfsPath) -> Result<File, AssetFetchError> {
            let mut parts = path.as_str().split('/');
            let name = parts.next_back().ok_or(AssetFetchError::Unauthorized)?;
            let mut dir = &self.root;
            let mut child;
            for part in parts {
                child = dir.open_dir(part)?;
                dir = &child;
            }
            Ok(dir.open_file(name)?)
        }
    }

    impl AssetFetcher for DiskAssetFetcher {
        fn fetch_bytes(&self, uri: &str, max_bytes: usize) -> FetchResult {
            nara_core::vfs::read_bounded(&mut self.open(uri)?, max_bytes).map_err(|error| {
                if error.kind() == io::ErrorKind::FileTooLarge {
                    AssetFetchError::TooLarge { max_bytes }
                } else {
                    error.into()
                }
            })
        }

        fn fetch_range(&self, uri: &str, range: Range<u64>, max_bytes: usize) -> FetchResult {
            let len = range_len(&range, max_bytes)?;
            let mut file = self.open(uri)?;
            if range.end > file.metadata()?.len() {
                return Err(AssetFetchError::InvalidRange);
            }
            file.seek(SeekFrom::Start(range.start))?;
            let mut bytes = Vec::new();
            file.take(len as u64).read_to_end(&mut bytes)?;
            if bytes.len() != len {
                return Err(AssetFetchError::InvalidRange);
            }
            Ok(bytes)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn check(fetcher: &dyn AssetFetcher) {
        let uri = "packs/boot";
        assert_eq!(fetcher.fetch_bytes(uri, 5).unwrap(), b"hello");
        assert!(matches!(
            fetcher.fetch_bytes(uri, 4),
            Err(AssetFetchError::TooLarge { .. })
        ));
        assert!(matches!(
            fetcher.fetch_bytes("missing", 10),
            Err(AssetFetchError::NotFound)
        ));
        assert_eq!(fetcher.fetch_range(uri, 1..4, 3).unwrap(), b"ell");
        assert!(matches!(
            fetcher.fetch_range(uri, 1..4, 2),
            Err(AssetFetchError::TooLarge { .. })
        ));
        assert!(matches!(
            fetcher.fetch_range(uri, 3..6, 3),
            Err(AssetFetchError::InvalidRange)
        ));
        assert!(fetcher.fetch_range(uri, 5..5, 0).unwrap().is_empty());
    }

    #[test]
    fn bounded_memory_transport() {
        check(&MemoryAssetFetcher::new(
            [("packs/boot".into(), b"hello".to_vec())].into(),
        ));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn confined_disk_transport() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("packs")).unwrap();
        std::fs::write(root.join("packs/boot"), b"hello").unwrap();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, b"outside").unwrap();
        let disk = DiskAssetFetcher::new(&root).unwrap();
        check(&disk);
        for path in [
            "../outside",
            "packs/../../outside",
            outside.to_str().unwrap(),
            "/absolute",
            "packs",
        ] {
            assert!(disk.fetch_bytes(path, 32).is_err());
            assert!(disk.fetch_range(path, 0..1, 1).is_err());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside, root.join("link")).unwrap();
            assert!(disk.fetch_bytes("link", 32).is_err());
        }
    }
}
