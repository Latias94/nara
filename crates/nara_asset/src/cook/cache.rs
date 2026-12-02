//! NIC1 entries store a magic, a BLAKE3 checksum, a dependency manifest, and an import bundle.

use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Seek, Write},
    path::{Path, PathBuf},
};

use nara_core::vfs::DirAssetSource;

use crate::{
    AssetSourcePath, ImportContext, ImportError, ImportedBundle, ImporterRegistry,
    importer::project_dependencies::DependencyManifest, scan::is_link,
};

mod bundle;
mod manifest;

const MAGIC: &[u8; 4] = b"NIC1";
const HEADER_BYTES: usize = MAGIC.len() + blake3::OUT_LEN;
const CHECKSUM_DOMAIN: &[u8] = b"nara.import-cache.bundle.v1\0";
const MAX_PAYLOAD_BYTES: u64 = bundle::MAX_BUNDLE_BYTES + manifest::MAX_MANIFEST_BYTES;

/// An import key scoped to source bytes, sidecar bytes, importer version, and target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImportCacheKey(blake3::Hash);

impl ImportCacheKey {
    #[must_use]
    pub fn new(source: &[u8], meta: &[u8], importer_version: &str, target: &str) -> Self {
        let mut hash = blake3::Hasher::new();
        hash.update(b"nara.import-cache.key.v1\0");
        for bytes in [source, meta, importer_version.as_bytes(), target.as_bytes()] {
            hash_field(&mut hash, bytes);
        }
        Self(hash.finalize())
    }

    fn for_import(
        source: &[u8],
        importer_version: &str,
        uses_source_path: bool,
        context: &ImportContext<'_>,
    ) -> Self {
        let base = Self::new(
            source,
            context.meta().as_ron().as_bytes(),
            importer_version,
            context.target(),
        );
        let mut hash = blake3::Hasher::new();
        hash.update(b"nara.import-cache.context-key.v1\0");
        hash.update(base.0.as_bytes());
        if uses_source_path {
            let path = context.source_path().map_or("", AssetSourcePath::as_str);
            hash_field(&mut hash, path.as_bytes());
            if let Some(project) = context.dependency_io() {
                hash_field(&mut hash, project.scope_prefix().as_bytes());
                hash_field(&mut hash, project.entry_path().as_bytes());
            }
        }
        Self(hash.finalize())
    }

    fn filename(self) -> String {
        format!("bundle-{}.bin", self.0.to_hex())
    }

    fn checksum(self) -> blake3::Hasher {
        let mut hash = blake3::Hasher::new();
        hash.update(CHECKSUM_DOMAIN);
        hash.update(self.0.as_bytes());
        hash
    }
}

fn hash_field(hash: &mut blake3::Hasher, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

/// A project-local cache of import bundles and their dependency manifests under `.nara/cache/`.
///
/// The project must control its directory structure while the cache operates. Cache directories
/// and entries reject links and special files. Publication is atomic. Explicit keys keep the
/// first complete result, and contextual keys can be refreshed when dependencies change.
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

    /// Reads a verified explicit-key bundle. A missing entry returns `None`.
    pub fn read_bundle(&self, key: ImportCacheKey) -> io::Result<Option<ImportedBundle>> {
        let path = self.directory()?.join(key.filename());
        read_cached(&path, key, |dependencies| {
            if !dependencies.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "explicit cache keys require an empty dependency manifest",
                ));
            }
            Ok(true)
        })
    }

    /// On a miss, runs `produce` and publishes all products together. Competing producers return
    /// the same complete winner. The manifest is empty because the key must account for every
    /// input that affects the bundle.
    pub fn get_or_insert_bundle_with<E>(
        &self,
        key: ImportCacheKey,
        produce: impl FnOnce() -> Result<ImportedBundle, E>,
    ) -> Result<ImportedBundle, ImportCacheError<E>> {
        if let Some(bundle) = self.read_bundle(key)? {
            return Ok(bundle);
        }
        let bundle = produce().map_err(ImportCacheError::Produce)?;
        let (staging, path) = self.stage_entry(key, &DependencyManifest::new(), &bundle)?;
        match staging.persist_noclobber(&path) {
            Ok(_) => Ok(bundle),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                drop(error);
                drop(bundle);
                self.read_bundle(key)?.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "cache winner disappeared").into()
                })
            }
            Err(error) => Err(error.error.into()),
        }
    }

    /// Imports a bundle or reuses a cached result after checking its observed inputs. The boolean
    /// reports whether the cache served the request. Untracked importers and invocations with an
    /// incomplete set of observations run without publishing a cache entry.
    pub fn get_or_import_bundle(
        &self,
        registry: &ImporterRegistry,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<(ImportedBundle, bool), ImportCacheError<ImportError>> {
        let importer = registry
            .resolve_for_input(context.meta(), bytes.len())
            .map_err(ImportCacheError::Produce)?;
        if !importer.caches_outputs() {
            let bundle = registry
                .import(bytes, context)
                .map_err(ImportCacheError::Produce)?;
            return Ok((bundle, false));
        }
        let key = ImportCacheKey::for_import(
            bytes,
            importer.version(),
            importer.uses_source_path(),
            context,
        );
        let path = self.directory()?.join(key.filename());
        if let Some(bundle) = read_cached(&path, key, |dependencies| {
            Ok(context.dependencies_match(dependencies))
        })? {
            if bundle.source_id() != context.source_id() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "cached bundle belongs to a different source",
                )
                .into());
            }
            return Ok((bundle, true));
        }
        let (bundle, dependencies) = registry
            .import_with_dependencies(bytes, context)
            .map_err(ImportCacheError::Produce)?;
        if let Some(dependencies) = dependencies {
            let (staging, path) = self.stage_entry(key, &dependencies, &bundle)?;
            staging.persist(path).map_err(|error| error.error)?;
        }
        Ok((bundle, false))
    }

    fn stage_entry(
        &self,
        key: ImportCacheKey,
        dependencies: &DependencyManifest,
        bundle: &ImportedBundle,
    ) -> io::Result<(tempfile::NamedTempFile, PathBuf)> {
        let directory = self.directory()?;
        let path = directory.join(key.filename());
        let mut staging = tempfile::Builder::new()
            .prefix(".nara-cache-")
            .tempfile_in(directory)?;
        let file = staging.as_file_mut();
        file.write_all(&[0; HEADER_BYTES])?;
        let checksum = {
            let mut output = Checksummed {
                inner: BufWriter::new(&mut *file),
                hash: key.checksum(),
            };
            manifest::write(&mut output, dependencies)?;
            bundle::write(&mut output, bundle)?;
            output.flush()?;
            output.hash.finalize()
        };
        file.rewind()?;
        file.write_all(MAGIC)?;
        file.write_all(checksum.as_bytes())?;
        file.sync_all()?;
        Ok((staging, path))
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

fn read_cached(
    path: &Path,
    key: ImportCacheKey,
    accept_manifest: impl FnOnce(&DependencyManifest) -> io::Result<bool>,
) -> io::Result<Option<ImportedBundle>> {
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
        .filter(|len| *len <= MAX_PAYLOAD_BYTES)
        .ok_or_else(invalid)?;
    let mut header = [0; HEADER_BYTES];
    file.read_exact(&mut header)?;
    let (magic, checksum) = header.split_at(MAGIC.len());
    if magic != MAGIC {
        return Err(invalid());
    }
    let mut input = Checksummed {
        inner: file.take(len),
        hash: key.checksum(),
    };
    let bundle = manifest::read(&mut input)
        .and_then(|dependencies| {
            if !accept_manifest(&dependencies)? {
                return Ok(None);
            }
            bundle::read(&mut input).map(Some)
        })
        .map_err(|error| match error.kind() {
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "invalid cached import artifact '{}': {error}",
                    path.display()
                ),
            ),
            _ => error,
        })?;
    let Some(bundle) = bundle else {
        return Ok(None);
    };
    if input.remaining() != 0
        || checksum != input.hash.finalize().as_bytes()
        || input.inner.into_inner().read(&mut [0])? != 0
    {
        return Err(invalid());
    }
    Ok(Some(bundle))
}

fn read_array<const N: usize>(input: &mut PayloadReader) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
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
