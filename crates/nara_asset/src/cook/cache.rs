use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Seek, Write},
    path::{Path, PathBuf},
};

use nara_core::vfs::DirAssetSource;

use crate::{cooked::MAX_NPAK_ENTRY_BYTES, importer::ImportedBundle, scan::is_link};

mod bundle;

const HEADER_BYTES: usize = 4 + blake3::OUT_LEN;
const PRIMARY_FORMAT: CacheFormat = CacheFormat {
    file_prefix: "asset",
    magic: b"NIC1",
    checksum_domain: b"nara.import-cache.payload.v1\0",
    max_payload_bytes: MAX_NPAK_ENTRY_BYTES as u64,
};
const BUNDLE_FORMAT: CacheFormat = CacheFormat {
    file_prefix: "bundle",
    magic: b"NIC2",
    checksum_domain: b"nara.import-cache.bundle.v1\0",
    max_payload_bytes: bundle::MAX_BUNDLE_BYTES,
};

#[derive(Clone, Copy)]
struct CacheFormat {
    file_prefix: &'static str,
    magic: &'static [u8; 4],
    checksum_domain: &'static [u8],
    max_payload_bytes: u64,
}

/// An import key scoped to source bytes, sidecar bytes, importer version, and target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImportCacheKey(blake3::Hash);

impl ImportCacheKey {
    #[must_use]
    pub fn new(source: &[u8], meta: &[u8], importer_version: &str, target: &str) -> Self {
        let mut hash = blake3::Hasher::new();
        hash.update(b"nara.import-cache.key.v1\0");
        for bytes in [source, meta, importer_version.as_bytes(), target.as_bytes()] {
            hash.update(&(bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }
        Self(hash.finalize())
    }

    fn filename(self, format: CacheFormat) -> String {
        format!("{}-{}.bin", format.file_prefix, self.0.to_hex())
    }

    fn checksum(self, format: CacheFormat) -> blake3::Hasher {
        let mut hash = blake3::Hasher::new();
        hash.update(format.checksum_domain);
        hash.update(self.0.as_bytes());
        hash
    }
}

/// A project-local cache of import bundles and older primary artifacts under `.nara/cache/`.
///
/// The project must control its directory structure while the cache operates. Cache directories
/// and entries reject links and special files. Concurrent producers can compute the same key,
/// but publication is atomic and the first complete result wins.
#[derive(Debug, Clone)]
pub struct ImportCache {
    project_root: PathBuf,
}

impl ImportCache {
    /// Opens or creates the cache directories beneath the canonical project root.
    pub fn new(project_root: impl AsRef<Path>) -> io::Result<Self> {
        let project_root = DirAssetSource::new(project_root)?.root().to_path_buf();
        let state = project_root.join(".nara");
        create_cache_directory(&state)?;
        create_cache_directory(&state.join("cache"))?;
        let cache = Self { project_root };
        cache.directory()?;
        Ok(cache)
    }

    /// Reads and verifies one cached artifact. A missing entry returns `None`.
    pub fn read(&self, key: ImportCacheKey) -> io::Result<Option<Vec<u8>>> {
        self.read_entry(key, PRIMARY_FORMAT, read_primary)
    }

    /// Runs `produce` on a miss and publishes its successful result without clobbering a winner.
    ///
    /// The result is bounded to one NPAK entry. Errors from the producer leave the key vacant
    /// unless another producer successfully publishes it.
    pub fn get_or_insert_with<E>(
        &self,
        key: ImportCacheKey,
        produce: impl FnOnce() -> Result<Vec<u8>, E>,
    ) -> Result<Vec<u8>, ImportCacheError<E>> {
        self.get_or_insert(
            key,
            PRIMARY_FORMAT,
            produce,
            read_primary,
            |output, bytes| {
                if bytes.len() > MAX_NPAK_ENTRY_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "import artifact is too large",
                    ));
                }
                output.write_all(bytes)
            },
        )
    }

    /// Reads and verifies one complete bundle. Older primary-only entries are separate.
    pub fn read_bundle(&self, key: ImportCacheKey) -> io::Result<Option<ImportedBundle>> {
        self.read_entry(key, BUNDLE_FORMAT, bundle::read)
    }

    /// On a miss, runs `produce` and publishes all products together. Competing producers return
    /// the same complete winner. The key must account for every input that affects the bundle.
    pub fn get_or_insert_bundle_with<E>(
        &self,
        key: ImportCacheKey,
        produce: impl FnOnce() -> Result<ImportedBundle, E>,
    ) -> Result<ImportedBundle, ImportCacheError<E>> {
        self.get_or_insert(key, BUNDLE_FORMAT, produce, bundle::read, bundle::write)
    }

    fn get_or_insert<T, E>(
        &self,
        key: ImportCacheKey,
        format: CacheFormat,
        produce: impl FnOnce() -> Result<T, E>,
        decode: fn(&mut PayloadReader) -> io::Result<T>,
        encode: impl FnOnce(&mut dyn Write, &T) -> io::Result<()>,
    ) -> Result<T, ImportCacheError<E>> {
        if let Some(value) = self.read_entry(key, format, decode)? {
            return Ok(value);
        }
        let value = produce().map_err(ImportCacheError::Produce)?;
        let directory = self.directory()?;
        let path = directory.join(key.filename(format));
        let mut staging = tempfile::Builder::new()
            .prefix(".nara-cache-")
            .tempfile_in(directory)?;
        let file = staging.as_file_mut();
        file.write_all(&[0; HEADER_BYTES])?;
        let checksum = {
            let mut output = Checksummed {
                inner: BufWriter::new(&mut *file),
                hash: key.checksum(format),
            };
            encode(&mut output, &value)?;
            output.flush()?;
            output.hash.finalize()
        };
        file.rewind()?;
        file.write_all(format.magic)?;
        file.write_all(checksum.as_bytes())?;
        file.sync_all()?;
        match staging.persist_noclobber(&path) {
            Ok(_) => Ok(value),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                drop(error);
                drop(value);
                self.read_entry(key, format, decode)?.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "cache winner disappeared").into()
                })
            }
            Err(error) => Err(error.error.into()),
        }
    }

    fn read_entry<T>(
        &self,
        key: ImportCacheKey,
        format: CacheFormat,
        decode: impl FnOnce(&mut PayloadReader) -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        read_cached(
            &self.directory()?.join(key.filename(format)),
            key,
            format,
            decode,
        )
    }

    fn directory(&self) -> io::Result<PathBuf> {
        let state = self.project_root.join(".nara");
        check_cache_directory(&state)?;
        let cache = state.join("cache");
        check_cache_directory(&cache)?;
        if !fs::canonicalize(&cache)?.starts_with(&self.project_root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cache directory escapes the project root",
            ));
        }
        Ok(cache)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ImportCacheError<E> {
    #[error("could not access the import cache: {0}")]
    Io(#[from] io::Error),
    #[error("could not produce the import artifact: {0}")]
    Produce(E),
}

fn create_cache_directory(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    check_cache_directory(path)
}

fn check_cache_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || is_link(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "cache directory '{}' must be a real directory",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn read_cached<T>(
    path: &Path,
    key: ImportCacheKey,
    format: CacheFormat,
    decode: impl FnOnce(&mut PayloadReader) -> io::Result<T>,
) -> io::Result<Option<T>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || is_link(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("cache entry '{}' must be a regular file", path.display()),
        ));
    }
    let mut file = BufReader::new(File::open(path)?);
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid cached import artifact '{}'", path.display()),
        )
    };
    let len = file
        .get_ref()
        .metadata()?
        .len()
        .checked_sub(HEADER_BYTES as u64)
        .filter(|len| *len <= format.max_payload_bytes)
        .ok_or_else(invalid)?;
    let mut header = [0; HEADER_BYTES];
    file.read_exact(&mut header)?;
    let (magic, checksum) = header.split_at(format.magic.len());
    if magic != format.magic {
        return Err(invalid());
    }
    let mut input = Checksummed {
        inner: file.take(len),
        hash: key.checksum(format),
    };
    let value = decode(&mut input).map_err(|error| match error.kind() {
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "invalid cached import artifact '{}': {error}",
                path.display()
            ),
        ),
        _ => error,
    })?;
    if input.remaining() != 0
        || checksum != input.hash.finalize().as_bytes()
        || input.inner.into_inner().read(&mut [0])? != 0
    {
        return Err(invalid());
    }
    Ok(Some(value))
}

fn read_primary(input: &mut PayloadReader) -> io::Result<Vec<u8>> {
    let len = input.remaining() as usize;
    read_bytes(input, len)
}

fn read_bytes(input: &mut PayloadReader, len: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(io::Error::other)?;
    bytes.resize(len, 0);
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

type PayloadReader = Checksummed<io::Take<BufReader<File>>>;

impl PayloadReader {
    fn remaining(&self) -> u64 {
        self.inner.limit()
    }
}

// Hashes the encoded payload without allocating a second copy of the product bytes.
struct Checksummed<T> {
    inner: T,
    hash: blake3::Hasher,
}

impl<T: Read> Read for Checksummed<T> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.hash.update(&buffer[..count]);
        Ok(count)
    }
}

impl<T: Write> Write for Checksummed<T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.inner.write(bytes)?;
        self.hash.update(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
