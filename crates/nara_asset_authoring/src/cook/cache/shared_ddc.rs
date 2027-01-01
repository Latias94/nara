use super::{
    CacheFileAccess, DependencyManifest, ImportCache, ImportCacheGcPolicy, ImportCacheGcReport,
    ImportCacheKey, ImportCacheOptions, ImportedBundle, LOCK_FILE, SharedDdcMode, SourceDirectory,
    Staging, is_cancelled, is_terminal, lock_with_stop, missing_as_none, prune_shared_ddc,
    shared_lock, single_link,
};
use nara_core::paths::{DEFAULT_SHARED_DDC_MAX_BYTES, active_shared_ddc, shared_ddc_max_bytes};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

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
pub(super) struct ImportCacheCounters {
    pub(super) l1_hits: AtomicUsize,
    pub(super) l2_hits: AtomicUsize,
    pub(super) misses: AtomicUsize,
    l2_promotions: AtomicUsize,
    l2_writes: AtomicUsize,
    pub(super) publish_failures: AtomicUsize,
}

impl ImportCacheCounters {
    pub(super) fn snapshot(&self) -> ImportCacheStats {
        ImportCacheStats {
            l1_hits: self.l1_hits.load(Ordering::Relaxed),
            l2_hits: self.l2_hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            l2_promotions: self.l2_promotions.load(Ordering::Relaxed),
            l2_writes: self.l2_writes.load(Ordering::Relaxed),
        }
    }
}

pub(super) enum Lookup<T> {
    Hit(T, bool), // Promote an L2 hit only if L1 was available.
    Miss(PublishPlan),
}

#[derive(Clone, Copy)]
pub(super) struct PublishPlan {
    local: bool,
    pub(super) shared: bool,
}

impl PublishPlan {
    pub(super) fn local_write<T>(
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

impl ImportCache {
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

    pub(super) fn effective_shared_ddc(
        &self,
        options: &ImportCacheOptions<'_>,
    ) -> Option<SharedDdcConfig> {
        options
            .shared_ddc
            .clone()
            .or_else(|| self.shared_ddc.clone())
    }

    pub(super) fn lookup_for_import<T>(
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

    pub(super) fn lookup_l2<T>(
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

    pub(super) fn promote_to_l1(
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

    pub(super) fn publish_to_l2(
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
