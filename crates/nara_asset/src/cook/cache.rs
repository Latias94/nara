//! Project-local NIC1 import bundles and their verified dependency manifests.

use std::{fs::File, io, path::Path, sync::Arc, time::Duration};

use nara_core::vfs::DirAssetSource;

use crate::{
    AssetSourcePath, ImportContext, ImportError, ImportedBundle, ImporterRegistry,
    importer::project_dependencies::DependencyManifest,
    source::{
        SourceDirectory,
        directory::{CacheFileAccess, single_link},
    },
};

mod bundle;
mod disk;
mod gc;
mod manifest;

pub use gc::{ImportCacheGcPolicy, ImportCacheGcReport};

use disk::{PayloadReader, Staging, read_array, read_bytes, read_cached};

const CHECKSUM_DOMAIN: &[u8] = b"nara.import-cache.bundle.v1\0";
const NIC1_CODEC_VERSION: &[u8] = b"nara.import-cache.codec.v1";
// Invalidate cached product bytes independently of the NIC1 envelope.
const COOKED_PRODUCT_FORMAT_VERSION: &[u8] = b"nara.cooked-products.v3";
const LOCK_FILE: &str = ".gc.lock";
const STAGING_PREFIX: &str = ".nara-cache-";

/// An import key scoped to the NIC1 codec and product formats, source bytes, sidecar bytes,
/// importer version, and target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImportCacheKey(blake3::Hash);

impl ImportCacheKey {
    #[must_use]
    pub fn new(source: &[u8], meta: &[u8], importer_version: &str, target: &str) -> Self {
        let mut hash = blake3::Hasher::new();
        hash.update(b"nara.import-cache.key.v1\0");
        for bytes in [
            NIC1_CODEC_VERSION,
            COOKED_PRODUCT_FORMAT_VERSION,
            source,
            meta,
            importer_version.as_bytes(),
            target.as_bytes(),
        ] {
            hash_field(&mut hash, bytes);
        }
        Self(hash.finalize())
    }

    fn for_import(
        source: &[u8],
        importer_version: &str,
        uses_source_path: bool,
        settings_fingerprint: Option<u64>,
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
        if let Some(fingerprint) = settings_fingerprint {
            hash_field(&mut hash, b"importer-settings");
            hash_field(&mut hash, &fingerprint.to_le_bytes());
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

/// An import cache rooted at a trusted project directory handle. Cache directories and entries
/// reject links. Explicit keys keep the first valid result, while contextual keys can be
/// refreshed when dependencies change.
#[derive(Debug, Clone)]
pub struct ImportCache {
    project_root: Arc<SourceDirectory>,
    min_touch_interval: Duration,
    best_effort: bool,
}

impl ImportCache {
    /// Opens or creates the cache directories beneath the canonical project root.
    pub fn new(project_root: impl AsRef<Path>) -> io::Result<Self> {
        let project_root = DirAssetSource::new(project_root)?;
        let cache = Self {
            project_root: Arc::new(SourceDirectory::open_root(project_root.root())?),
            min_touch_interval: ImportCacheGcPolicy::default().min_touch_interval,
            best_effort: false,
        };
        cache.directory(true)?;
        Ok(cache)
    }

    /// Sets the minimum time between modification-time refreshes on verified disk hits.
    #[must_use]
    pub fn with_min_touch_interval(mut self, interval: Duration) -> Self {
        self.min_touch_interval = interval;
        self
    }

    /// Allows imports to continue when cache storage is unavailable.
    #[must_use]
    pub fn best_effort(mut self) -> Self {
        self.best_effort = true;
        self
    }

    /// Reads a verified explicit-key bundle. A missing entry returns `None`.
    pub fn read_bundle(&self, key: ImportCacheKey) -> io::Result<Option<ImportedBundle>> {
        self.lookup(|directory| self.read_explicit(directory, key))
    }

    /// Produces and atomically stores a bundle on a missing or corrupt entry. A valid concurrent
    /// winner takes precedence. Explicit keys must account for every input that affects the bundle.
    pub fn get_or_insert_bundle_with<E>(
        &self,
        key: ImportCacheKey,
        produce: impl FnOnce() -> Result<ImportedBundle, E>,
    ) -> Result<ImportedBundle, ImportCacheError<E>> {
        match self.read_bundle(key) {
            Ok(Some(bundle)) => return Ok(bundle),
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::InvalidData || self.best_effort => {}
            Err(error) => return Err(error.into()),
        }
        let bundle = produce().map_err(ImportCacheError::Produce)?;
        let winner = self.publish_with_recovery(|| self.publish_explicit(key, &bundle))?;
        Ok(winner.flatten().unwrap_or(bundle))
    }

    /// Imports a bundle or reuses a cached result after checking its observed inputs.
    pub fn get_or_import_bundle(
        &self,
        registry: &ImporterRegistry,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<(ImportedBundle, bool), ImportCacheError<ImportError>> {
        self.get_or_import_bundle_with_dependencies(registry, bytes, context)
            .map(|(bundle, _, hit)| (bundle, hit))
    }

    /// Returns the bundle, its complete companion observations when available, and the hit flag.
    /// A warm hit returns the original observations after revalidating them in this context.
    pub fn get_or_import_bundle_with_dependencies(
        &self,
        registry: &ImporterRegistry,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<(ImportedBundle, Option<DependencyManifest>, bool), ImportCacheError<ImportError>>
    {
        self.get_or_import_bundle_observed(registry, bytes, context, || {})
    }

    pub(crate) fn get_or_import_bundle_observed(
        &self,
        registry: &ImporterRegistry,
        bytes: &[u8],
        context: &ImportContext<'_>,
        after_publish: impl FnOnce(),
    ) -> Result<(ImportedBundle, Option<DependencyManifest>, bool), ImportCacheError<ImportError>>
    {
        let importer = registry
            .resolve_for_input(context.meta(), bytes.len())
            .map_err(ImportCacheError::Produce)?;
        if !importer.caches_outputs() {
            let bundle = registry
                .import(bytes, context)
                .map_err(ImportCacheError::Produce)?;
            return Ok((bundle, None, false));
        }
        let key = ImportCacheKey::for_import(
            bytes,
            importer.version(),
            importer.uses_source_path(),
            importer
                .cache_settings_fingerprint(context)
                .map_err(ImportCacheError::Produce)?,
            context,
        );
        match self.lookup(|directory| {
            read_cached(
                directory,
                key,
                self.min_touch_interval,
                Some(context.source_id()),
                |dependencies| Ok(context.dependencies_match(dependencies)),
            )
        }) {
            Ok(Some((bundle, dependencies))) => return Ok((bundle, Some(dependencies), true)),
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::InvalidData || self.best_effort => {}
            Err(error) => return Err(error.into()),
        }
        let (bundle, dependencies) = registry
            .import_with_dependencies(bytes, context)
            .map_err(ImportCacheError::Produce)?;
        if let Some(dependencies) = &dependencies {
            let published = self.publish_with_recovery(|| {
                let directory = self.directory(true)?;
                let _lock = shared_lock(&directory)?;
                Staging::write(&directory, key, dependencies, &bundle)?
                    .publish(&key.filename(), true)
            })?;
            if published.is_some() {
                after_publish();
            }
        }
        Ok((bundle, dependencies, false))
    }

    fn read_explicit(
        &self,
        directory: &SourceDirectory,
        key: ImportCacheKey,
    ) -> io::Result<Option<ImportedBundle>> {
        read_cached(
            directory,
            key,
            self.min_touch_interval,
            None,
            |dependencies| {
                if !dependencies.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "explicit cache keys require an empty dependency manifest",
                    ));
                }
                Ok(true)
            },
        )
        .map(|entry| entry.map(|(bundle, _)| bundle))
    }

    fn lookup<T>(
        &self,
        read: impl FnOnce(&SourceDirectory) -> io::Result<Option<T>>,
    ) -> io::Result<Option<T>> {
        let Some(directory) = missing_as_none(self.directory(false))? else {
            return Ok(None);
        };
        let _lock = shared_lock(&directory)?;
        read(&directory)
    }

    fn publish_explicit(
        &self,
        key: ImportCacheKey,
        bundle: &ImportedBundle,
    ) -> io::Result<Option<ImportedBundle>> {
        let directory = self.directory(true)?;
        let lock = shared_lock(&directory)?;
        let mut staging = Staging::write(&directory, key, &DependencyManifest::default(), bundle)?;
        let name = key.filename();
        if staging.publish_if_absent(&name)? {
            return Ok(None);
        }
        match self.read_explicit(&directory, key) {
            Ok(Some(winner)) => Ok(Some(winner)),
            Ok(None) => Ok(self.republish_explicit(&directory, key, &mut staging)),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                lock.unlock()?;
                lock.lock()?;
                match self.read_explicit(&directory, key) {
                    Ok(Some(winner)) => Ok(Some(winner)),
                    Ok(None) => Ok(self.republish_explicit(&directory, key, &mut staging)),
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                        staging.publish(&name, true)?;
                        Ok(None)
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    fn republish_explicit(
        &self,
        directory: &SourceDirectory,
        key: ImportCacheKey,
        staging: &mut Staging<'_>,
    ) -> Option<ImportedBundle> {
        match staging.publish_if_absent(&key.filename()) {
            Ok(false) => self.read_explicit(directory, key).ok().flatten(),
            _ => None,
        }
    }

    fn publish_with_recovery<T>(
        &self,
        mut publish: impl FnMut() -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        let result = match publish() {
            Err(error) if error.kind() != io::ErrorKind::InvalidData => {
                let mut policy = ImportCacheGcPolicy::default();
                if matches!(
                    error.kind(),
                    io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
                ) {
                    policy.max_bytes = 0;
                }
                let _ = self.prune(policy);
                publish()
            }
            result => result,
        };
        match result {
            Ok(published) => Ok(Some(published)),
            Err(_) if self.best_effort => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn directory(&self, create: bool) -> io::Result<SourceDirectory> {
        let descend = if create {
            SourceDirectory::ensure_dir
        } else {
            SourceDirectory::open_dir
        };
        descend(&self.project_root, ".nara")
            .and_then(|state| descend(&state, "cache"))
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotADirectory | io::ErrorKind::InvalidInput => {
                    io::Error::new(io::ErrorKind::PermissionDenied, error)
                }
                _ => error,
            })
    }
}

fn shared_lock(directory: &SourceDirectory) -> io::Result<File> {
    let lock = coordination_file(directory)?;
    lock.lock_shared()?;
    Ok(lock)
}

fn coordination_file(directory: &SourceDirectory) -> io::Result<File> {
    let lock = directory.cache_file(LOCK_FILE, CacheFileAccess::Lock)?;
    if !single_link(&lock)? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(lock)
}

fn missing_as_none<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ImportCacheError<E> {
    #[error("could not access the import cache: {0}")]
    Io(#[from] io::Error),
    #[error("could not produce the import artifact: {0}")]
    Produce(E),
}

#[cfg(test)]
mod tests;
