//! Project-local NIC1 import bundles and their verified dependency manifests.

use std::{
    fs::{File, TryLockError},
    io,
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nara_core::{ProjectWorkspaceLayout, vfs::DirAssetSource};

use crate::{
    ImportContext, ImportError, ImportedBundle, ImporterRegistry,
    importer::{AdmissionError, project_dependencies::DependencyManifest},
    source::{
        SourceDirectory,
        directory::{CacheFileAccess, single_link},
    },
};

mod bundle;
mod disk;
pub(super) mod gc;
mod key;
mod manifest;
mod rename_evidence;
mod shared_ddc;

pub use key::ImportCacheKey;
pub use rename_evidence::RenameEvidence;
pub use shared_ddc::{CacheHitTier, ImportCacheStats, SharedDdcConfig};
use shared_ddc::{ImportCacheCounters, Lookup, open_shared_ddc_dir};

pub use gc::{DEFAULT_MAX_CACHE_BYTES, ImportCacheGcPolicy, ImportCacheGcReport, prune_shared_ddc};
pub use nara_core::paths::SharedDdcMode;

use disk::{PayloadReader, Staging, read_array, read_bytes, read_cached};

const LOCK_FILE: &str = ProjectWorkspaceLayout::IMPORT_CACHE_GC_LOCK_FILE;
const STAGING_PREFIX: &str = ".nara-cache-";

/// Limits for decoded import products, cancellation callback, optional L2 Shared DDC
/// override, and bypass flag for cache I/O.
pub struct ImportCacheOptions<'a> {
    pub max_bytes: usize,
    pub max_entries: usize,
    /// Optional per-product ceiling in addition to the aggregate bundle budget.
    pub product_byte_limit: fn(crate::NpakEntryKind) -> Option<usize>,
    /// Maximum wait per contended file lock. Import and validation time are excluded.
    pub lock_timeout: Option<Duration>,
    pub stop: &'a mut dyn FnMut() -> bool,
    pub shared_ddc: Option<SharedDdcConfig>,
    pub bypass_cache: bool,
    pub last_hit_tier: Option<CacheHitTier>,
}

impl<'a> ImportCacheOptions<'a> {
    /// Uses project-local L1 with mandatory kind limits and no aggregate budget.
    pub fn new(stop: &'a mut dyn FnMut() -> bool) -> Self {
        Self::bounded(usize::MAX, usize::MAX, stop)
    }

    /// Creates bounded cache options with project-local L1 only (`shared_ddc: None`).
    pub fn bounded(
        max_bytes: usize,
        max_entries: usize,
        stop: &'a mut dyn FnMut() -> bool,
    ) -> Self {
        Self {
            max_bytes,
            max_entries,
            product_byte_limit: |_| None,
            lock_timeout: None,
            stop,
            shared_ddc: None,
            bypass_cache: false,
            last_hit_tier: None,
        }
    }

    /// Attaches an explicit L2 Shared DDC configuration to this lookup/write.
    #[must_use]
    pub fn with_shared_ddc(mut self, config: SharedDdcConfig) -> Self {
        self.shared_ddc = Some(config);
        self
    }

    /// Attaches an optional L2 Shared DDC configuration to this lookup/write.
    #[must_use]
    pub fn with_optional_shared_ddc(mut self, config: Option<SharedDdcConfig>) -> Self {
        self.shared_ddc = config;
        self
    }

    /// Attaches the environment-configured L2 Shared DDC (`SharedDdcConfig::from_env()`).
    #[must_use]
    pub fn with_env_shared_ddc(mut self) -> Self {
        self.shared_ddc = SharedDdcConfig::from_env();
        self
    }

    /// When `true`, skips both L1 and L2 lookups and forces a fresh import while still
    /// refreshing caches on completion.
    #[must_use]
    pub fn with_bypass_cache(mut self, bypass: bool) -> Self {
        self.bypass_cache = bypass;
        self
    }

    fn unbounded(stop: &'a mut dyn FnMut() -> bool) -> Self {
        Self::new(stop)
    }

    fn check_stop(&mut self) -> io::Result<()> {
        if (self.stop)() {
            Err(io::Error::new(io::ErrorKind::Interrupted, Cancelled))
        } else {
            Ok(())
        }
    }

    fn check_product_size(&self, kind: crate::NpakEntryKind, bytes: usize) -> io::Result<()> {
        crate::importer::check_product_size(kind, bytes, (self.product_byte_limit)(kind))
    }

    /// Applies cancellation, kind ceilings and aggregate budgets to a fresh import,
    /// including when the caller has disabled disk caching.
    pub fn check_bundle(&mut self, bundle: &ImportedBundle) -> io::Result<()> {
        self.check_stop()?;
        check_entry_budget(bundle.subproducts().len() + 1, self.max_entries)?;
        let mut remaining = self.max_bytes;
        for product in bundle.products() {
            self.check_product_size(product.kind, product.bytes.len())?;
            reserve_dependencies(&mut remaining, product.dependencies.len())?;
            reserve_payload(&mut remaining, product.bytes.len())?;
        }
        Ok(())
    }
}

fn check_entry_budget(count: usize, limit: usize) -> io::Result<()> {
    if count > limit {
        return Err(AdmissionError::Entries.into());
    }
    Ok(())
}

fn reserve_dependencies(remaining: &mut usize, count: usize) -> io::Result<()> {
    let bytes = count
        .checked_mul(size_of::<crate::AssetProductRef>())
        .ok_or(AdmissionError::Payload)?;
    reserve_payload(remaining, bytes)
}

fn reserve_payload(remaining: &mut usize, len: usize) -> io::Result<()> {
    *remaining = remaining.checked_sub(len).ok_or(AdmissionError::Payload)?;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("import cancelled")]
struct Cancelled;

fn is_cancelled(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|cause| cause.is::<Cancelled>())
}

fn is_terminal(error: &io::Error) -> bool {
    // A filesystem can also report Interrupted or FileTooLarge during publication.
    // Only the caller and admission checks can veto an otherwise valid result.
    is_cancelled(error)
        || error
            .get_ref()
            .is_some_and(|cause| cause.is::<AdmissionError>())
}

fn retry_publish(error: &io::Error) -> bool {
    !is_terminal(error)
        && !matches!(
            error.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::TimedOut
        )
}

/// An import cache rooted at a trusted project directory handle. Cache directories and entries
/// reject links. Explicit keys keep the first valid result, while contextual keys can be
/// refreshed when dependencies change. Optionally layers an OS-level L2 Shared DDC beneath L1.
#[derive(Debug, Clone)]
pub struct ImportCache {
    project_root: Arc<SourceDirectory>,
    gc_policy: ImportCacheGcPolicy,
    best_effort: bool,
    shared_ddc: Option<SharedDdcConfig>,
    counters: Arc<ImportCacheCounters>,
}

impl ImportCache {
    /// Opens or creates the L1 cache directories beneath the canonical project root.
    pub fn new(project_root: impl AsRef<Path>) -> io::Result<Self> {
        let project_root = DirAssetSource::new(project_root)?;
        let cache = Self {
            project_root: Arc::new(SourceDirectory::open_root(project_root.root())?),
            gc_policy: ImportCacheGcPolicy::default(),
            best_effort: false,
            shared_ddc: None,
            counters: Arc::new(ImportCacheCounters::default()),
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

    /// Reads a verified explicit-key bundle from L1 (and L2 if configured). A missing entry
    /// returns `None`.
    pub fn read_bundle(&self, key: ImportCacheKey) -> io::Result<Option<ImportedBundle>> {
        let mut stop = || false;
        let mut options = ImportCacheOptions::new(&mut stop);
        if let Some(bundle) = self.lookup(&mut options, |directory, options| {
            self.read_explicit(directory, key, self.gc_policy.min_touch_interval, options)
        })? {
            self.counters.l1_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(Some(bundle));
        }
        if let Some(config) = self.shared_ddc.clone()
            && config.mode.allows_read()
        {
            match self.lookup_l2(&config, &mut options, |directory, touch, options| {
                self.read_explicit(directory, key, touch, options)
            }) {
                Ok(Some(bundle)) => {
                    self.counters.l2_hits.fetch_add(1, Ordering::Relaxed);
                    self.promote_to_l1(key, &DependencyManifest::default(), &bundle, &mut options)?;
                    return Ok(Some(bundle));
                }
                Ok(None) => {}
                Err(error) if is_terminal(&error) => return Err(error),
                Err(_) => {}
            }
        }
        Ok(None)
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
        options.last_hit_tier = None;
        let shared_ddc = self.effective_shared_ddc(options);
        let publish = match self.lookup_for_import(
            options,
            shared_ddc.as_ref(),
            |directory, touch, options| self.read_explicit(directory, key, touch, options),
        )? {
            Lookup::Hit(bundle, promote) => {
                if promote {
                    self.promote_to_l1(key, &DependencyManifest::default(), &bundle, options)?;
                }
                return Ok(bundle);
            }
            Lookup::Miss(plan) => plan,
        };
        options.check_stop()?;
        let bundle = produce().map_err(ImportCacheError::Produce)?;
        options.check_bundle(&bundle)?;
        self.counters.misses.fetch_add(1, Ordering::Relaxed);
        options.last_hit_tier = Some(CacheHitTier::Miss);
        let bypass = options.bypass_cache;
        let winner = publish.local_write(self, options, |options| {
            if bypass {
                let directory = self.directory(true)?;
                let _lock = shared_lock(&directory, options)?;
                Staging::write(&directory, key, &DependencyManifest::default(), &bundle)?
                    .publish(&key.filename(), true)?;
                Ok(None)
            } else {
                self.publish_explicit(key, &bundle, options)
            }
        })?;
        let final_bundle = winner.flatten().unwrap_or(bundle);
        if publish.shared
            && let Some(config) = &shared_ddc
            && config.mode.allows_write()
        {
            self.publish_to_l2(
                config,
                key,
                &DependencyManifest::default(),
                &final_bundle,
                options,
            )?;
        }
        Ok(final_bundle)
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
        options.last_hit_tier = None;
        options.check_stop()?;
        let importer = registry
            .resolve_for_input(context.meta(), bytes.len())
            .map_err(ImportCacheError::Produce)?;
        if !importer.caches_outputs() {
            let bundle = registry
                .import(bytes, context)
                .map_err(ImportCacheError::Produce)?;
            options.check_bundle(&bundle)?;
            self.counters.misses.fetch_add(1, Ordering::Relaxed);
            options.last_hit_tier = Some(CacheHitTier::Miss);
            return Ok((bundle, None, false));
        }
        let identity = crate::importer::ImportIdentity::resolve(importer, context)
            .map_err(ImportCacheError::Produce)?;
        self.import_identified(registry, bytes, context, &identity, after_publish, options)
    }

    pub(crate) fn import_identified(
        &self,
        registry: &ImporterRegistry,
        bytes: &[u8],
        context: &ImportContext<'_>,
        identity: &crate::importer::ImportIdentity,
        after_publish: impl FnOnce(),
        options: &mut ImportCacheOptions<'_>,
    ) -> Result<(ImportedBundle, Option<DependencyManifest>, bool), ImportCacheError<ImportError>>
    {
        let settings_cacheable = identity
            .settings_inputs
            .as_ref()
            .is_some_and(DependencyManifest::disk_cacheable);
        let key = ImportCacheKey::new(
            bytes,
            context.meta().as_ron().as_bytes(),
            &identity.version,
            context.target(),
        )
        .contextual(identity, context);
        let shared_ddc = self.effective_shared_ddc(options);
        let publish = match self.lookup_for_import(
            options,
            shared_ddc.as_ref(),
            |directory, touch, options| {
                read_cached(
                    directory,
                    key,
                    touch,
                    Some(context.source_id()),
                    options,
                    |dependencies| {
                        Ok(settings_cacheable && context.dependencies_match(dependencies))
                    },
                )
            },
        )? {
            Lookup::Hit((bundle, dependencies), promote) => {
                if promote && self.promote_to_l1(key, &dependencies, &bundle, options)? {
                    after_publish();
                }
                return Ok((bundle, Some(dependencies), true));
            }
            Lookup::Miss(plan) => plan,
        };
        options.check_stop()?;
        let (bundle, dependencies) = registry
            .import_with_dependencies(bytes, context)
            .map_err(ImportCacheError::Produce)?;
        options.check_bundle(&bundle)?;
        self.counters.misses.fetch_add(1, Ordering::Relaxed);
        options.last_hit_tier = Some(CacheHitTier::Miss);
        if settings_cacheable
            && let Some(dependencies) = &dependencies
            && dependencies.disk_cacheable()
        {
            let published = publish.local_write(self, options, |options| {
                let directory = self.directory(true)?;
                let _lock = shared_lock(&directory, options)?;
                Staging::write(&directory, key, dependencies, &bundle)?
                    .publish(&key.filename(), true)
            })?;
            if published.is_some() {
                after_publish();
            }
            if publish.shared
                && let Some(config) = &shared_ddc
                && config.mode.allows_write()
            {
                self.publish_to_l2(config, key, dependencies, &bundle, options)?;
            }
        }
        Ok((bundle, dependencies, false))
    }

    fn read_explicit(
        &self,
        directory: &SourceDirectory,
        key: ImportCacheKey,
        min_touch_interval: Duration,
        options: &mut ImportCacheOptions<'_>,
    ) -> io::Result<Option<ImportedBundle>> {
        read_cached(
            directory,
            key,
            min_touch_interval,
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
        match self.read_explicit(&directory, key, self.gc_policy.min_touch_interval, options) {
            Ok(Some(winner)) => Ok(Some(winner)),
            Ok(None) => self.republish_explicit(&directory, key, &mut staging, options),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                lock.unlock()?;
                lock_with_stop(|| lock.try_lock(), options)?;
                match self.read_explicit(
                    &directory,
                    key,
                    self.gc_policy.min_touch_interval,
                    options,
                ) {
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
            Ok(false) => {
                match self.read_explicit(directory, key, self.gc_policy.min_touch_interval, options)
                {
                    Err(error) if !is_terminal(&error) => Ok(None),
                    result => result,
                }
            }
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
            Err(error) if retry_publish(&error) => {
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
            Err(error) if !is_terminal(&error) && self.best_effort => {
                self.counters
                    .publish_failures
                    .fetch_add(1, Ordering::Relaxed);
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn directory(&self, create: bool) -> io::Result<SourceDirectory> {
        let directory = if create {
            self.project_root
                .ensure_nested_dir(ProjectWorkspaceLayout::IMPORT_CACHE_COMPONENTS)
        } else {
            self.project_root
                .open_nested_dir(ProjectWorkspaceLayout::IMPORT_CACHE_COMPONENTS)
        };
        directory.map_err(|error| match error.kind() {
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

#[cfg(test)]
thread_local! {
    static LOCK_CLOCK:std::cell::Cell<Option<std::time::Instant>>=const {std::cell::Cell::new(None)};
}

#[cfg(test)]
pub(crate) fn advance_lock_clock(elapsed: Duration) {
    LOCK_CLOCK.set(Some(lock_now() + elapsed));
}

fn lock_now() -> std::time::Instant {
    #[cfg(test)]
    if let Some(now) = LOCK_CLOCK.get() {
        return now;
    }
    std::time::Instant::now()
}

fn lock_with_stop(
    mut try_lock: impl FnMut() -> Result<(), TryLockError>,
    options: &mut ImportCacheOptions<'_>,
) -> io::Result<()> {
    if options.lock_timeout == Some(Duration::ZERO) {
        options.check_stop()?;
        return try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => io::ErrorKind::TimedOut.into(),
            TryLockError::Error(error) => error,
        });
    }
    let deadline = options
        .lock_timeout
        .and_then(|timeout| lock_now().checked_add(timeout));
    let mut first = true;
    let mut cancelled = None;
    let acquired = nara_core::vfs::wait_for_lock(try_lock, || {
        cancelled = options.check_stop().err();
        // Always allow the initial non-blocking attempt, before checking elapsed time.
        #[cfg(test)]
        if !first
            && LOCK_CLOCK.get().is_some()
            && let Some(timeout) = options.lock_timeout
        {
            advance_lock_clock(timeout);
        }
        let expired = !first && deadline.is_some_and(|end| lock_now() >= end);
        first = false;
        cancelled.is_some() || expired
    })?;
    if acquired {
        Ok(())
    } else {
        Err(cancelled.unwrap_or_else(|| io::ErrorKind::TimedOut.into()))
    }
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
