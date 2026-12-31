//! Project-local NIC1 import bundles and their verified dependency manifests.

use std::{
    fs::{File, TryLockError},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use nara_core::{
    ProjectWorkspaceLayout,
    paths::{DEFAULT_SHARED_DDC_MAX_BYTES, active_shared_ddc, shared_ddc_max_bytes},
    vfs::DirAssetSource,
};

use crate::{
    AssetSourcePath, ImportContext, ImportError, ImportedBundle, ImporterRegistry,
    importer::{AdmissionError, project_dependencies::DependencyManifest},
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
            missing_as_none(root.open_nested_dir(ProjectWorkspaceLayout::IMPORT_CACHE_COMPONENTS))?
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
        let Ok(identity) = crate::importer::ImportIdentity::resolve(importer, context) else {
            return false;
        };
        let base =
            ImportCacheKey::from_prefix(prefix.clone(), meta, importer.version(), context.target());
        self.keys.contains(&base) || self.keys.contains(&base.contextual(&identity, context))
    }
}

mod bundle;
mod disk;
pub(super) mod gc;
mod manifest;

pub use gc::{DEFAULT_MAX_CACHE_BYTES, ImportCacheGcPolicy, ImportCacheGcReport, prune_shared_ddc};
pub use nara_core::paths::SharedDdcMode;

use disk::{PayloadReader, Staging, read_array, read_bytes, read_cached};

const CHECKSUM_DOMAIN: &[u8] = b"nara.import-cache.bundle.v1\0";
const NIC1_CODEC_VERSION: &[u8] = b"nara.import-cache.codec.v2";
// Invalidate cached product bytes independently of the NIC1 envelope.
const COOKED_PRODUCT_FORMAT_VERSION: &[u8] = b"nara.cooked-products.v1";
const LOCK_FILE: &str = ProjectWorkspaceLayout::IMPORT_CACHE_GC_LOCK_FILE;
const STAGING_PREFIX: &str = ".nara-cache-";

/// Configuration for the OS-level L2 Shared Derived Data Cache (`NIC1 v1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedDdcConfig {
    pub dir: PathBuf,
    pub mode: SharedDdcMode,
    pub max_bytes: u64,
}

impl SharedDdcConfig {
    /// Creates an explicit L2 Shared DDC configuration.
    #[must_use]
    pub fn new(dir: PathBuf, mode: SharedDdcMode, max_bytes: u64) -> Self {
        Self {
            dir,
            mode,
            max_bytes,
        }
    }

    /// Creates a read-write L2 Shared DDC configuration using the default 4 GiB size budget.
    #[must_use]
    pub fn read_write(dir: PathBuf) -> Self {
        Self::new(dir, SharedDdcMode::ReadWrite, DEFAULT_SHARED_DDC_MAX_BYTES)
    }

    /// Creates a read-only L2 Shared DDC configuration using the default 4 GiB size budget.
    #[must_use]
    pub fn read_only(dir: PathBuf) -> Self {
        Self::new(dir, SharedDdcMode::ReadOnly, DEFAULT_SHARED_DDC_MAX_BYTES)
    }

    /// Creates a disabled (`Off`) L2 Shared DDC configuration.
    #[must_use]
    pub fn off(dir: PathBuf) -> Self {
        Self::new(dir, SharedDdcMode::Off, DEFAULT_SHARED_DDC_MAX_BYTES)
    }

    /// Overrides the bounded L2 disk budget used by [`Self::prune`].
    #[must_use]
    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Loads L2 Shared DDC configuration from `$NARA_SHARED_CACHE_DIR`,
    /// `$NARA_SHARED_CACHE_MODE`, and `$NARA_SHARED_CACHE_MAX_BYTES`.
    /// Returns `None` when disabled (`Off`) or when no user cache directory is available.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let (dir, mode) = active_shared_ddc()?;
        Some(Self {
            dir,
            mode,
            max_bytes: shared_ddc_max_bytes(),
        })
    }

    /// Builds an [`ImportCacheGcPolicy`] bounded by `self.max_bytes`.
    #[must_use]
    pub fn gc_policy(&self) -> ImportCacheGcPolicy {
        ImportCacheGcPolicy {
            max_bytes: self.max_bytes,
            ..ImportCacheGcPolicy::default()
        }
    }

    /// Runs a bounded LRU GC sweep over this L2 Shared DDC directory using `.gc.lock`.
    /// Returns an empty report when writes are disallowed, the directory is absent, or the
    /// coordination lock is held by another operation.
    pub fn prune(&self) -> io::Result<ImportCacheGcReport> {
        self.prune_with_policy(self.gc_policy())
    }

    /// Runs a bounded LRU GC sweep over this L2 Shared DDC directory with an explicit policy.
    pub fn prune_with_policy(
        &self,
        policy: ImportCacheGcPolicy,
    ) -> io::Result<ImportCacheGcReport> {
        if !self.mode.allows_write() {
            return Ok(ImportCacheGcReport::default());
        }
        prune_shared_ddc(&self.dir, policy)
    }
}

/// Which cache tier satisfied an import lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheHitTier {
    /// Verified hit in the project-local L1 cache (`.nara/derived/import-cache`).
    L1,
    /// Verified hit in the OS-level L2 Shared DDC (promoted best-effort to L1).
    L2,
    /// Cache miss (or bypassed lookup); the importer ran fresh.
    Miss,
}

impl CacheHitTier {
    /// Returns `true` for either an L1 or L2 cache hit.
    #[must_use]
    pub const fn is_hit(self) -> bool {
        !matches!(self, Self::Miss)
    }
}

/// Cumulative L1/L2 cache telemetry observed by an [`ImportCache`] handle.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ImportCacheStats {
    pub l1_hits: usize,
    pub l2_hits: usize,
    pub misses: usize,
    pub l2_promotions: usize,
    pub l2_writes: usize,
}

impl ImportCacheStats {
    /// Total hits across L1 and L2.
    #[must_use]
    pub const fn total_hits(self) -> usize {
        self.l1_hits + self.l2_hits
    }
}

#[derive(Debug, Default)]
struct ImportCacheCounters {
    l1_hits: AtomicUsize,
    l2_hits: AtomicUsize,
    misses: AtomicUsize,
    l2_promotions: AtomicUsize,
    l2_writes: AtomicUsize,
    publish_failures: AtomicUsize,
}

impl ImportCacheCounters {
    fn snapshot(&self) -> ImportCacheStats {
        ImportCacheStats {
            l1_hits: self.l1_hits.load(Ordering::Relaxed),
            l2_hits: self.l2_hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            l2_promotions: self.l2_promotions.load(Ordering::Relaxed),
            l2_writes: self.l2_writes.load(Ordering::Relaxed),
        }
    }
}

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

    fn contextual(
        self,
        identity: &crate::importer::ImportIdentity,
        context: &ImportContext<'_>,
    ) -> Self {
        let mut hash = blake3::Hasher::new();
        hash.update(b"nara.import-cache.context-key.v1\0");
        hash.update(self.0.as_bytes());
        // Direct cache clients can reuse one platform string across texture targets.
        if context.texture_profile() != nara_asset_core::TextureProfile::Default {
            hash_field(&mut hash, b"texture-profile-v2");
            hash_field(&mut hash, context.texture_profile().as_str().as_bytes());
        }
        if let Some(constraints) = context.texture_constraints() {
            for product in &constraints.rgba8 {
                hash_field(&mut hash, b"requires-rgba8");
                hash_field(&mut hash, &product.to_bytes());
            }
            if let Some(cutoff) = constraints.alpha_cutoff() {
                hash_field(&mut hash, b"alpha-coverage");
                hash_field(&mut hash, &[cutoff]);
            }
        }
        if identity.uses_source_path {
            let path = context.source_path().map_or("", AssetSourcePath::as_str);
            hash_field(&mut hash, path.as_bytes());
            if let Some(project) = context.dependency_io() {
                hash_field(&mut hash, project.scope_prefix().as_bytes());
                hash_field(&mut hash, project.entry_path().as_bytes());
            }
        }
        if let Some(fingerprint) = identity.settings {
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

enum Lookup<T> {
    Hit(T, bool), // Promote an L2 hit only if L1 was available.
    Miss(PublishPlan),
}

#[derive(Clone, Copy)]
struct PublishPlan {
    local: bool,
    shared: bool,
}

impl PublishPlan {
    fn local_write<T>(
        self,
        cache: &ImportCache,
        options: &mut ImportCacheOptions<'_>,
        write: impl FnMut(&mut ImportCacheOptions<'_>) -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        if !self.local {
            return Ok(None);
        }
        if self.shared {
            return cache.publish_with_recovery(options, write);
        }
        // The shared lookup already spent the lock budget. Try L1 once, even
        // when an explicit-key winner needs a lock upgrade.
        let timeout = options.lock_timeout.replace(Duration::ZERO);
        let result = cache.publish_with_recovery(options, write);
        options.lock_timeout = timeout;
        match result {
            Err(error) if error.kind() == io::ErrorKind::TimedOut => Ok(None),
            result => result,
        }
    }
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

    /// Attaches an explicit L2 Shared DDC configuration to this cache handle.
    #[must_use]
    pub fn with_shared_ddc(mut self, config: SharedDdcConfig) -> Self {
        self.shared_ddc = Some(config);
        self
    }

    /// Attaches an optional L2 Shared DDC configuration to this cache handle.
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

    /// Returns the L2 Shared DDC configured on this cache handle, if any.
    #[must_use]
    pub fn shared_ddc(&self) -> Option<&SharedDdcConfig> {
        self.shared_ddc.as_ref()
    }

    /// Returns a snapshot of L1/L2 hit, miss, promotion, and write counters for this handle.
    #[must_use]
    pub fn stats(&self) -> ImportCacheStats {
        self.counters.snapshot()
    }

    /// Failed best-effort publications, counted once per tier after any recovery attempt.
    pub fn publish_failures(&self) -> usize {
        self.counters.publish_failures.load(Ordering::Relaxed)
    }

    /// Runs a bounded LRU GC sweep over this handle's configured L2 Shared DDC, if writable.
    pub fn prune_shared_ddc(&self) -> io::Result<ImportCacheGcReport> {
        self.shared_ddc.as_ref().map_or_else(
            || Ok(ImportCacheGcReport::default()),
            SharedDdcConfig::prune,
        )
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

    fn effective_shared_ddc(&self, options: &ImportCacheOptions<'_>) -> Option<SharedDdcConfig> {
        options
            .shared_ddc
            .clone()
            .or_else(|| self.shared_ddc.clone())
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

    fn lookup_for_import<T>(
        &self,
        options: &mut ImportCacheOptions<'_>,
        shared_ddc: Option<&SharedDdcConfig>,
        read: impl Fn(&SourceDirectory, Duration, &mut ImportCacheOptions<'_>) -> io::Result<Option<T>>,
    ) -> io::Result<Lookup<T>> {
        let mut plan = PublishPlan {
            local: true,
            shared: true,
        };
        if options.bypass_cache {
            return Ok(Lookup::Miss(plan));
        }
        match self.lookup(options, |directory, options| {
            read(directory, self.gc_policy.min_touch_interval, options)
        }) {
            Ok(Some(value)) => {
                self.counters.l1_hits.fetch_add(1, Ordering::Relaxed);
                options.last_hit_tier = Some(CacheHitTier::L1);
                return Ok(Lookup::Hit(value, false));
            }
            Ok(None) => {}
            Err(error) if self.best_effort && error.kind() == io::ErrorKind::TimedOut => {
                plan.local = false;
            }
            Err(error) if self.can_reimport(&error) => {}
            Err(error) => return Err(error),
        }
        let Some(config) = shared_ddc.filter(|config| config.mode.allows_read()) else {
            return Ok(Lookup::Miss(plan));
        };
        match self.lookup_l2(config, options, read) {
            Ok(Some(value)) => {
                self.counters.l2_hits.fetch_add(1, Ordering::Relaxed);
                options.last_hit_tier = Some(CacheHitTier::L2);
                Ok(Lookup::Hit(value, plan.local))
            }
            Err(error) if is_terminal(&error) => Err(error),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                plan.shared = false;
                Ok(Lookup::Miss(plan))
            }
            Ok(None) | Err(_) => Ok(Lookup::Miss(plan)),
        }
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

    fn lookup_l2<T>(
        &self,
        config: &SharedDdcConfig,
        options: &mut ImportCacheOptions<'_>,
        read: impl FnOnce(
            &SourceDirectory,
            Duration,
            &mut ImportCacheOptions<'_>,
        ) -> io::Result<Option<T>>,
    ) -> io::Result<Option<T>> {
        let Some(directory) = open_shared_ddc_dir(&config.dir, false)? else {
            return Ok(None);
        };
        let (touch_interval, _lock) = if config.mode.allows_write() {
            let lock = match shared_lock(&directory, options) {
                Ok(lock) => Some(lock),
                Err(error) if is_terminal(&error) || error.kind() == io::ErrorKind::TimedOut => {
                    return Err(error);
                }
                Err(_) => shared_lock_existing_readonly(&directory, options)?,
            };
            (self.gc_policy.min_touch_interval, lock)
        } else {
            // Read-only L2 must never create `.gc.lock` or touch file modification times.
            let lock = shared_lock_existing_readonly(&directory, options)?;
            (Duration::MAX, lock)
        };
        read(&directory, touch_interval, options)
    }

    fn promote_to_l1(
        &self,
        key: ImportCacheKey,
        dependencies: &DependencyManifest,
        bundle: &ImportedBundle,
        options: &mut ImportCacheOptions<'_>,
    ) -> io::Result<bool> {
        let promoted = match self.publish_with_recovery(options, |options| {
            let directory = self.directory(true)?;
            let _lock = shared_lock(&directory, options)?;
            Staging::write(&directory, key, dependencies, bundle)?.publish(&key.filename(), true)
        }) {
            Ok(Some(())) => true,
            Err(error) if is_terminal(&error) => return Err(error),
            Err(_) => {
                self.counters
                    .publish_failures
                    .fetch_add(1, Ordering::Relaxed);
                false
            }
            Ok(None) => false,
        };
        if promoted {
            self.counters.l2_promotions.fetch_add(1, Ordering::Relaxed);
        }
        Ok(promoted)
    }

    fn publish_to_l2(
        &self,
        config: &SharedDdcConfig,
        key: ImportCacheKey,
        dependencies: &DependencyManifest,
        bundle: &ImportedBundle,
        options: &mut ImportCacheOptions<'_>,
    ) -> io::Result<()> {
        let attempt = |options: &mut ImportCacheOptions<'_>| -> io::Result<()> {
            let Some(directory) = open_shared_ddc_dir(&config.dir, true)? else {
                return Ok(());
            };
            let _lock = shared_lock(&directory, options)?;
            Staging::write(&directory, key, dependencies, bundle)?.publish(&key.filename(), true)
        };
        let result = match attempt(options) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
                ) =>
            {
                options.check_stop()?;
                let _ = config.prune_with_policy(ImportCacheGcPolicy {
                    max_bytes: 0,
                    ..config.gc_policy()
                });
                attempt(options)
            }
            result => result,
        };
        match result {
            Ok(()) => self.counters.l2_writes.fetch_add(1, Ordering::Relaxed),
            Err(error) if is_cancelled(&error) => return Err(error),
            Err(_) => self
                .counters
                .publish_failures
                .fetch_add(1, Ordering::Relaxed),
        };
        Ok(())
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

pub(super) fn open_shared_ddc_dir(dir: &Path, create: bool) -> io::Result<Option<SourceDirectory>> {
    match SourceDirectory::open_root(dir) {
        Ok(directory) => return Ok(Some(directory)),
        Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) if !create => return Err(error),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        Err(_) => {}
    }
    let mut missing = Vec::new();
    let mut current = dir;
    let mut parent = loop {
        match SourceDirectory::open_root(current) {
            Ok(directory) => break directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some((name, next)) = current
                    .file_name()
                    .and_then(|name| name.to_str())
                    .zip(current.parent())
                else {
                    return Err(error);
                };
                missing.push(name);
                current = next;
            }
            Err(error) => return Err(error),
        }
    };
    for name in missing.into_iter().rev() {
        parent = parent.ensure_dir(name)?;
    }
    Ok(Some(parent))
}

fn shared_lock_existing_readonly(
    directory: &SourceDirectory,
    options: &mut ImportCacheOptions<'_>,
) -> io::Result<Option<File>> {
    let Some(lock) = missing_as_none(directory.open_file_with(LOCK_FILE, CacheFileAccess::Read))?
    else {
        return Ok(None);
    };
    if !single_link(&lock)? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    lock_with_stop(|| lock.try_lock_shared(), options)?;
    Ok(Some(lock))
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
