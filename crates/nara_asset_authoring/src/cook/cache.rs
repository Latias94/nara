//! Project-local NIC1 import bundles and their verified dependency manifests.

use std::{
    fs::{File, TryLockError},
    io,
    path::Path,
    sync::Arc,
    time::Duration,
};

use nara_core::vfs::DirAssetSource;

use crate::{
    AssetSourcePath, ImportContext, ImportError, ImportedBundle, ImporterRegistry,
    importer::project_dependencies::DependencyManifest,
    source::{
        SourceDirectory,
        directory::{CacheFileAccess, single_link},
    },
};

/// Read-only NIC1 evidence. Companion observations carry explicit hashes. For a primary
/// source, rederive the key from the proposed bytes and the original sidecar and context.
#[derive(Default)]
pub struct RenameEvidence {
    keys: std::collections::HashSet<ImportCacheKey>,
    companions:
        std::collections::HashSet<(crate::AssetId, AssetSourcePath, blake3::Hash, blake3::Hash)>,
}
impl RenameEvidence {
    pub fn read(project: &Path, stop: &mut dyn FnMut() -> bool) -> io::Result<Self> {
        let mut result = Self::default();
        let root = SourceDirectory::open_root(project)?;
        let Some(mut cache) =
            missing_as_none(root.open_dir(".nara").and_then(|d| d.open_dir("cache")))?
        else {
            return Ok(result);
        };
        for entry in cache.read_dir()? {
            if stop() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let Some(hex) = entry
                .name
                .to_str()
                .and_then(|n| n.strip_prefix("bundle-"))
                .and_then(|n| n.strip_suffix(".bin"))
            else {
                continue;
            };
            let Ok(hash) = blake3::Hash::from_hex(hex) else {
                continue;
            };
            let key = ImportCacheKey(hash);
            let start = std::time::Instant::now();
            let mut cancel = || stop() || start.elapsed() > Duration::from_secs(2);
            let mut options = ImportCacheOptions::unbounded(&mut cancel);
            // read_cached verifies the complete envelope before visiting the manifest.
            // Declining the bundle avoids product allocation, timestamp refresh and writes.
            let read = read_cached(&cache, key, Duration::MAX, None, &mut options, |manifest| {
                result.keys.insert(key);
                for (path, f) in manifest.files() {
                    if let Some(content) = f.content {
                        result
                            .companions
                            .insert((f.id, path.clone(), f.meta, content.hash));
                    }
                }
                Ok(false)
            });
            if let Err(e) = read
                && e.kind() == io::ErrorKind::Interrupted
            {
                return Err(e);
            }
        }
        Ok(result)
    }
    pub fn matches(
        &self,
        path: &AssetSourcePath,
        bytes: &[u8],
        digest: blake3::Hash,
        context: &ImportContext<'_>,
        registry: &ImporterRegistry,
    ) -> bool {
        self.matches_prefix(path, &Self::source_prefix(bytes), digest, context, registry)
    }

    /// Reuse the length-delimited NIC1 source field across possible former owners.
    pub fn source_prefix(source: &[u8]) -> blake3::Hasher {
        let mut hash = blake3::Hasher::new();
        hash.update(b"nara.import-cache.key.v1\0");
        for bytes in [NIC1_CODEC_VERSION, COOKED_PRODUCT_FORMAT_VERSION, source] {
            hash_field(&mut hash, bytes);
        }
        hash
    }

    pub fn matches_prefix(
        &self,
        path: &AssetSourcePath,
        prefix: &blake3::Hasher,
        digest: blake3::Hash,
        context: &ImportContext<'_>,
        registry: &ImporterRegistry,
    ) -> bool {
        let meta = context.meta().as_ron().as_bytes();
        if self.companions.contains(&(
            context.source_id(),
            path.clone(),
            blake3::hash(meta),
            digest,
        )) {
            return true;
        }
        if self.keys.is_empty() {
            return false;
        }
        let Ok(importer) = registry.resolve(context.meta()) else {
            return false;
        };
        let Ok(settings) = importer.cache_settings_fingerprint(context) else {
            return false;
        };
        let base =
            ImportCacheKey::from_prefix(prefix.clone(), meta, importer.version(), context.target());
        self.keys.contains(&base)
            || self
                .keys
                .contains(&base.contextual(importer.uses_source_path(), settings, context))
    }
}

mod bundle;
mod disk;
mod gc;
mod manifest;

pub use gc::{DEFAULT_MAX_CACHE_BYTES, ImportCacheGcPolicy, ImportCacheGcReport};

use disk::{PayloadReader, Staging, read_array, read_bytes, read_cached};

const CHECKSUM_DOMAIN: &[u8] = b"nara.import-cache.bundle.v1\0";
const NIC1_CODEC_VERSION: &[u8] = b"nara.import-cache.codec.v1";
// Invalidate cached product bytes independently of the NIC1 envelope.
const COOKED_PRODUCT_FORMAT_VERSION: &[u8] = b"nara.cooked-products.v1";
const LOCK_FILE: &str = ".gc.lock";
const STAGING_PREFIX: &str = ".nara-cache-";

/// An import key scoped to the NIC1 codec and product formats, source bytes, sidecar bytes,
/// importer version, and target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImportCacheKey(blake3::Hash);

impl ImportCacheKey {
    #[must_use]
    pub fn new(source: &[u8], meta: &[u8], importer_version: &str, target: &str) -> Self {
        Self::from_prefix(
            RenameEvidence::source_prefix(source),
            meta,
            importer_version,
            target,
        )
    }
    fn from_prefix(
        mut hash: blake3::Hasher,
        meta: &[u8],
        importer_version: &str,
        target: &str,
    ) -> Self {
        for bytes in [meta, importer_version.as_bytes(), target.as_bytes()] {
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
        base.contextual(uses_source_path, settings_fingerprint, context)
    }
    fn contextual(
        self,
        uses_source_path: bool,
        settings_fingerprint: Option<u64>,
        context: &ImportContext<'_>,
    ) -> Self {
        let mut hash = blake3::Hasher::new();
        hash.update(b"nara.import-cache.context-key.v1\0");
        hash.update(self.0.as_bytes());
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
    crate::hash::update(hash, bytes);
}

/// Limits for decoded import products, with a cancellation callback for cache I/O.
pub struct ImportCacheOptions<'a> {
    pub max_bytes: usize,
    pub max_entries: usize,
    pub stop: &'a mut dyn FnMut() -> bool,
}

impl<'a> ImportCacheOptions<'a> {
    fn unbounded(stop: &'a mut dyn FnMut() -> bool) -> Self {
        Self {
            max_bytes: usize::MAX,
            max_entries: usize::MAX,
            stop,
        }
    }

    fn check_stop(&mut self) -> io::Result<()> {
        if (self.stop)() {
            Err(io::ErrorKind::Interrupted.into())
        } else {
            Ok(())
        }
    }

    fn check_bundle(&mut self, bundle: &ImportedBundle) -> io::Result<()> {
        self.check_stop()?;
        check_entry_budget(bundle.subproducts().len() + 1, self.max_entries)?;
        let mut remaining = self.max_bytes;
        for product in bundle.products() {
            reserve_dependencies(&mut remaining, product.dependencies.len())?;
            reserve_payload(&mut remaining, product.bytes.len())?;
        }
        Ok(())
    }
}

fn check_entry_budget(count: usize, limit: usize) -> io::Result<()> {
    if count > limit {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "cooked pack entry budget exceeded",
        ));
    }
    Ok(())
}

fn reserve_dependencies(remaining: &mut usize, count: usize) -> io::Result<()> {
    let bytes = count
        .checked_mul(size_of::<crate::AssetProductRef>())
        .ok_or(io::ErrorKind::FileTooLarge)?;
    reserve_payload(remaining, bytes)
}

fn reserve_payload(remaining: &mut usize, len: usize) -> io::Result<()> {
    *remaining = remaining.checked_sub(len).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::FileTooLarge,
            "cooked pack payload byte budget exceeded",
        )
    })?;
    Ok(())
}

fn is_terminal(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::FileTooLarge
    )
}

/// An import cache rooted at a trusted project directory handle. Cache directories and entries
/// reject links. Explicit keys keep the first valid result, while contextual keys can be
/// refreshed when dependencies change.
#[derive(Debug, Clone)]
pub struct ImportCache {
    project_root: Arc<SourceDirectory>,
    gc_policy: ImportCacheGcPolicy,
    best_effort: bool,
}

impl ImportCache {
    /// Opens or creates the cache directories beneath the canonical project root.
    pub fn new(project_root: impl AsRef<Path>) -> io::Result<Self> {
        let project_root = DirAssetSource::new(project_root)?;
        let cache = Self {
            project_root: Arc::new(SourceDirectory::open_root(project_root.root())?),
            gc_policy: ImportCacheGcPolicy::default(),
            best_effort: false,
        };
        cache.directory(true)?;
        Ok(cache)
    }

    /// Configures the disk budget used by maintenance and publication retries.
    /// A zero budget evicts all eligible bundles on the next sweep.
    #[must_use]
    pub fn with_max_cache_bytes(mut self, max_cache_bytes: u64) -> Self {
        self.gc_policy.max_bytes = max_cache_bytes;
        self
    }

    #[must_use]
    pub fn gc_policy(&self) -> ImportCacheGcPolicy {
        self.gc_policy
    }

    /// Runs a sweep using this cache's configured limits.
    pub fn prune_configured(&self) -> io::Result<ImportCacheGcReport> {
        self.prune(self.gc_policy)
    }

    /// Sets the minimum time between modification-time refreshes on verified disk hits.
    #[must_use]
    pub fn with_min_touch_interval(mut self, interval: Duration) -> Self {
        self.gc_policy.min_touch_interval = interval;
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
        self.lookup(
            &mut ImportCacheOptions::unbounded(&mut || false),
            |directory, options| self.read_explicit(directory, key, options),
        )
    }

    /// Produces and atomically stores a bundle on a missing or corrupt entry. A valid concurrent
    /// winner takes precedence. Explicit keys must account for every input that affects the bundle.
    pub fn get_or_insert_bundle_with<E>(
        &self,
        key: ImportCacheKey,
        produce: impl FnOnce() -> Result<ImportedBundle, E>,
    ) -> Result<ImportedBundle, ImportCacheError<E>> {
        self.get_or_insert_bundle_bounded(
            key,
            produce,
            &mut ImportCacheOptions::unbounded(&mut || false),
        )
    }

    /// Like [`Self::get_or_insert_bundle_with`], with product budgets and cancellable cache access.
    pub fn get_or_insert_bundle_bounded<E>(
        &self,
        key: ImportCacheKey,
        produce: impl FnOnce() -> Result<ImportedBundle, E>,
        options: &mut ImportCacheOptions<'_>,
    ) -> Result<ImportedBundle, ImportCacheError<E>> {
        match self.lookup(options, |directory, options| {
            self.read_explicit(directory, key, options)
        }) {
            Ok(Some(bundle)) => return Ok(bundle),
            Ok(None) => {}
            Err(error) if self.can_reimport(&error) => {}
            Err(error) => return Err(error.into()),
        }
        options.check_stop()?;
        let bundle = produce().map_err(ImportCacheError::Produce)?;
        options.check_bundle(&bundle)?;
        let winner = self.publish_with_recovery(options, |options| {
            self.publish_explicit(key, &bundle, options)
        })?;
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
        self.get_or_import_bundle_bounded(
            registry,
            bytes,
            context,
            &mut ImportCacheOptions::unbounded(&mut || false),
        )
    }

    /// Reuses verified products within the remaining budgets or imports a fresh bundle.
    pub fn get_or_import_bundle_bounded(
        &self,
        registry: &ImporterRegistry,
        bytes: &[u8],
        context: &ImportContext<'_>,
        options: &mut ImportCacheOptions<'_>,
    ) -> Result<(ImportedBundle, Option<DependencyManifest>, bool), ImportCacheError<ImportError>>
    {
        self.get_or_import_bundle_observed_with_options(registry, bytes, context, || {}, options)
    }

    pub fn get_or_import_bundle_observed_with_options(
        &self,
        registry: &ImporterRegistry,
        bytes: &[u8],
        context: &ImportContext<'_>,
        after_publish: impl FnOnce(),
        options: &mut ImportCacheOptions<'_>,
    ) -> Result<(ImportedBundle, Option<DependencyManifest>, bool), ImportCacheError<ImportError>>
    {
        options.check_stop()?;
        let importer = registry
            .resolve_for_input(context.meta(), bytes.len())
            .map_err(ImportCacheError::Produce)?;
        if !importer.caches_outputs() {
            let bundle = registry
                .import(bytes, context)
                .map_err(ImportCacheError::Produce)?;
            options.check_bundle(&bundle)?;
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
        match self.lookup(options, |directory, options| {
            read_cached(
                directory,
                key,
                self.gc_policy.min_touch_interval,
                Some(context.source_id()),
                options,
                |dependencies| Ok(context.dependencies_match(dependencies)),
            )
        }) {
            Ok(Some((bundle, dependencies))) => return Ok((bundle, Some(dependencies), true)),
            Ok(None) => {}
            Err(error) if self.can_reimport(&error) => {}
            Err(error) => return Err(error.into()),
        }
        options.check_stop()?;
        let (bundle, dependencies) = registry
            .import_with_dependencies(bytes, context)
            .map_err(ImportCacheError::Produce)?;
        options.check_bundle(&bundle)?;
        if let Some(dependencies) = &dependencies {
            let published = self.publish_with_recovery(options, |options| {
                let directory = self.directory(true)?;
                let _lock = shared_lock(&directory, options)?;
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
        options: &mut ImportCacheOptions<'_>,
    ) -> io::Result<Option<ImportedBundle>> {
        read_cached(
            directory,
            key,
            self.gc_policy.min_touch_interval,
            None,
            options,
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
        options: &mut ImportCacheOptions<'_>,
        read: impl FnOnce(&SourceDirectory, &mut ImportCacheOptions<'_>) -> io::Result<Option<T>>,
    ) -> io::Result<Option<T>> {
        let Some(directory) = missing_as_none(self.directory(false))? else {
            return Ok(None);
        };
        let _lock = shared_lock(&directory, options)?;
        read(&directory, options)
    }

    fn publish_explicit(
        &self,
        key: ImportCacheKey,
        bundle: &ImportedBundle,
        options: &mut ImportCacheOptions<'_>,
    ) -> io::Result<Option<ImportedBundle>> {
        let directory = self.directory(true)?;
        let lock = shared_lock(&directory, options)?;
        let mut staging = Staging::write(&directory, key, &DependencyManifest::default(), bundle)?;
        let name = key.filename();
        if staging.publish_if_absent(&name)? {
            return Ok(None);
        }
        match self.read_explicit(&directory, key, options) {
            Ok(Some(winner)) => Ok(Some(winner)),
            Ok(None) => self.republish_explicit(&directory, key, &mut staging, options),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                lock.unlock()?;
                lock_with_stop(|| lock.try_lock(), options)?;
                match self.read_explicit(&directory, key, options) {
                    Ok(Some(winner)) => Ok(Some(winner)),
                    Ok(None) => self.republish_explicit(&directory, key, &mut staging, options),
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
        options: &mut ImportCacheOptions<'_>,
    ) -> io::Result<Option<ImportedBundle>> {
        match staging.publish_if_absent(&key.filename()) {
            Ok(false) => match self.read_explicit(directory, key, options) {
                Err(error) if !is_terminal(&error) => Ok(None),
                result => result,
            },
            _ => Ok(None),
        }
    }

    fn can_reimport(&self, error: &io::Error) -> bool {
        !is_terminal(error) && (error.kind() == io::ErrorKind::InvalidData || self.best_effort)
    }

    fn publish_with_recovery<T>(
        &self,
        options: &mut ImportCacheOptions<'_>,
        mut publish: impl FnMut(&mut ImportCacheOptions<'_>) -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        let result = match publish(options) {
            Err(error) if !is_terminal(&error) && error.kind() != io::ErrorKind::InvalidData => {
                options.check_stop()?;
                let mut policy = self.gc_policy;
                if matches!(
                    error.kind(),
                    io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
                ) {
                    policy.max_bytes = 0;
                }
                let _ = self.prune(policy);
                publish(options)
            }
            result => result,
        };
        match result {
            Ok(published) => Ok(Some(published)),
            Err(error) if !is_terminal(&error) && self.best_effort => Ok(None),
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

fn shared_lock(
    directory: &SourceDirectory,
    options: &mut ImportCacheOptions<'_>,
) -> io::Result<File> {
    let lock = coordination_file(directory)?;
    lock_with_stop(|| lock.try_lock_shared(), options)?;
    Ok(lock)
}

fn lock_with_stop(
    try_lock: impl FnMut() -> Result<(), TryLockError>,
    options: &mut ImportCacheOptions<'_>,
) -> io::Result<()> {
    let mut stop_error = None;
    let acquired = nara_core::vfs::wait_for_lock(try_lock, || match options.check_stop() {
        Ok(()) => false,
        Err(error) => {
            stop_error = Some(error);
            true
        }
    })?;
    if let Some(error) = stop_error {
        return Err(error);
    }
    debug_assert!(acquired);
    Ok(())
}

fn coordination_file(directory: &SourceDirectory) -> io::Result<File> {
    let lock = directory.open_file_with(LOCK_FILE, CacheFileAccess::Lock)?;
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
#[path = "../../tests/unit/cache_codec.rs"]
mod tests;
