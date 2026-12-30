use std::{
    collections::BTreeMap,
    fs::TryLockError,
    io,
    path::Path,
    time::{Duration, SystemTime},
};

use crate::source::{SourceDirectory, directory::CacheEntry};

use super::{
    ImportCache, LOCK_FILE, STAGING_PREFIX, coordination_file, missing_as_none, open_shared_ddc_dir,
};

pub const DEFAULT_MAX_CACHE_BYTES: u64 = 512 * 1024 * 1024;

// Idle sweeps retain a bounded oldest-first window. Explicit prune still
// reports a complete pass. A full window schedules another idle pass.
const IDLE_CANDIDATES: usize = 512;
const IDLE_LOCK_BATCH: usize = 256;
const STAGING_GRACE: Duration = Duration::from_hours(1);

/// Limits for project-local import bundles. Hits refresh the age at a bounded frequency.
#[derive(Debug, Clone, Copy)]
pub struct ImportCacheGcPolicy {
    pub max_bytes: u64,
    pub max_age: Option<Duration>,
    /// Default interval for hit-time refreshes. Adjust it with [`ImportCache::with_min_touch_interval`].
    pub min_touch_interval: Duration,
}

impl Default for ImportCacheGcPolicy {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_CACHE_BYTES,
            max_age: Some(Duration::from_hours(24 * 30)),
            min_touch_interval: Duration::from_hours(1),
        }
    }
}

/// Results of one cache sweep. Byte counts cover recognized bundles and staging files.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ImportCacheGcReport {
    pub scanned_entries: usize,
    pub removed_entries: usize,
    pub reclaimed_bytes: u64,
    pub retained_bytes: u64,
    pub skipped_entries: usize,
}

// Maintain eviction order while visiting, so shutdown never waits for a
// whole-directory sort under the coordination lock. Staging files come first.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct EvictionKey {
    bundle: bool,
    modified: SystemTime,
    name: String,
}

#[derive(Default)]
struct Candidates {
    sizes: BTreeMap<EvictionKey, u64>,
    retained: u128,
}

impl Candidates {
    fn trim_idle_window(&mut self) -> bool {
        if self.sizes.len() > IDLE_CANDIDATES {
            // All recognized bytes still count against capacity, including
            // newer entries outside this pass's eviction window.
            self.sizes.pop_last();
            return true;
        }
        false
    }

    fn insert(&mut self, name: String, entry: CacheEntry, staging: bool) {
        let key = EvictionKey {
            bundle: !staging,
            modified: entry.modified,
            name,
        };
        let previous = self.sizes.insert(key, entry.bytes).unwrap_or_default();
        self.retained = self.retained - u128::from(previous) + u128::from(entry.bytes);
    }
}

#[derive(Default)]
pub(crate) struct IdleCursor(Option<EvictionKey>);

#[cfg(feature = "runtime")]
pub(crate) enum IdleProgress {
    Contended,
    MoreWorkPending,
    Complete,
}

impl ImportCache {
    /// Reclaims abandoned staging files and evicts expired, then oldest bundles. Returns an
    /// empty report when another cache operation holds the coordination lock.
    pub fn prune(&self, policy: ImportCacheGcPolicy) -> io::Result<ImportCacheGcReport> {
        Ok(self.try_prune(policy)?.unwrap_or_default())
    }

    pub(crate) fn try_prune(
        &self,
        policy: ImportCacheGcPolicy,
    ) -> io::Result<Option<ImportCacheGcReport>> {
        let Some(directory) = missing_as_none(self.directory(false))? else {
            return Ok(Some(ImportCacheGcReport::default()));
        };
        try_prune_directory(directory, policy, None, &mut IdleCursor::default())
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn try_prune_idle(
        &self,
        cursor: &mut IdleCursor,
        stop: &mut dyn FnMut() -> bool,
    ) -> io::Result<IdleProgress> {
        let Some(directory) = missing_as_none(self.directory(false))? else {
            return Ok(IdleProgress::Complete);
        };
        Ok(
            match try_prune_directory(directory, self.gc_policy(), Some(stop), cursor)? {
                None => IdleProgress::Contended,
                Some(_) if cursor.0.is_some() => IdleProgress::MoreWorkPending,
                Some(_) => IdleProgress::Complete,
            },
        )
    }
}

/// Runs a bounded LRU GC sweep over an OS-level L2 Shared DDC directory using `.gc.lock`.
/// Returns an empty report when the directory does not exist or another operation holds the
/// coordination lock.
pub fn prune_shared_ddc(
    dir: &Path,
    policy: ImportCacheGcPolicy,
) -> io::Result<ImportCacheGcReport> {
    let Some(directory) = open_shared_ddc_dir(dir, false)? else {
        return Ok(ImportCacheGcReport::default());
    };
    Ok(
        try_prune_directory(directory, policy, None, &mut IdleCursor::default())?
            .unwrap_or_default(),
    )
}

fn try_prune_directory(
    mut directory: SourceDirectory,
    policy: ImportCacheGcPolicy,
    mut cancel: Option<&mut dyn FnMut() -> bool>,
    cursor: &mut IdleCursor,
) -> io::Result<Option<ImportCacheGcReport>> {
    let mut report = ImportCacheGcReport::default();
    let lock = coordination_file(&directory)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    // Bound each idle lock hold, including enumeration. Resume at the visitor's
    // current cursor. Eviction rechecks metadata after each handoff.
    let idle = cancel.is_some();
    let mut truncated = false;
    let mut remaining = IDLE_LOCK_BATCH;
    let mut busy = false;
    let mut stop = || {
        let Some(cancel) = cancel.as_mut() else {
            return false;
        };
        if cancel() {
            return true;
        }
        if remaining == 0 {
            if lock.unlock().is_err() {
                return true;
            }
            std::thread::yield_now();
            if let Err(error) = lock.try_lock() {
                busy = matches!(error, TryLockError::WouldBlock);
                return true;
            }
            remaining = IDLE_LOCK_BATCH;
        }
        remaining -= 1;
        false
    };
    let mut candidates = Candidates::default();
    let now = SystemTime::now();
    let mut next = None;
    if stop() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let result = directory
        .visit_dir_entries(|directory, entry| {
            if stop() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if entry.name == LOCK_FILE {
                return Ok(());
            }
            report.scanned_entries += 1;
            let name = match entry.name.into_string() {
                Ok(name) if !entry.is_dir => name,
                _ => {
                    report.skipped_entries += 1;
                    return Ok(());
                }
            };
            let staging = is_staging_filename(&name);
            if (staging || is_bundle_filename(&name))
                && let Ok(entry) = directory.file_entry(&name)
            {
                let young = staging
                    && now.duration_since(entry.modified).unwrap_or_default() < STAGING_GRACE;
                let visited = cursor.0.as_ref().is_some_and(|last| {
                    (!staging, entry.modified, &name) <= (last.bundle, last.modified, &last.name)
                });
                if young || visited {
                    candidates.retained += u128::from(entry.bytes);
                    report.skipped_entries += 1;
                    return Ok(());
                }
                candidates.insert(name, entry, staging);
                if idle {
                    truncated |= candidates.trim_idle_window();
                }
            } else {
                report.skipped_entries += 1;
            }
            Ok(())
        })
        .and_then(|()| {
            if truncated {
                next = candidates
                    .sizes
                    .last_key_value()
                    .map(|(key, _)| key.clone());
            }
            sweep(
                candidates,
                policy,
                now,
                &mut report,
                stop,
                |name, entry, staging| directory.remove_file_entry(name, entry, staging),
            )
        });
    if busy {
        return Ok(None);
    }
    result?;
    // If the last bundle is already young and within budget, every
    // subsequent bundle is too. Skipped/locked files still advance the cursor.
    cursor.0 = next.filter(|key| {
        !key.bundle
            || report.retained_bytes > policy.max_bytes
            || now
                .duration_since(key.modified)
                .ok()
                .zip(policy.max_age)
                .is_some_and(|(age, max)| age > max)
    });
    Ok(Some(report))
}

fn sweep(
    candidates: Candidates,
    policy: ImportCacheGcPolicy,
    now: SystemTime,
    report: &mut ImportCacheGcReport,
    mut stop: impl FnMut() -> bool,
    mut remove: impl FnMut(&str, CacheEntry, bool) -> io::Result<bool>,
) -> io::Result<()> {
    if stop() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let mut retained = candidates.retained;
    let mut reclaimed = 0u128;
    for (key, bytes) in candidates.sizes {
        if stop() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let entry = CacheEntry {
            bytes,
            modified: key.modified,
        };
        let staging = !key.bundle;
        let age = now.duration_since(entry.modified).ok();
        let eligible = if staging {
            age.is_some_and(|age| age >= STAGING_GRACE)
        } else {
            retained > u128::from(policy.max_bytes)
                || age.zip(policy.max_age).is_some_and(|(age, max)| age > max)
        };
        if !eligible {
            report.skipped_entries += usize::from(staging);
            continue;
        }
        let bytes = u128::from(bytes);
        match remove(&key.name, entry, staging) {
            Ok(true) => {
                retained -= bytes;
                reclaimed += bytes;
                report.removed_entries += 1;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                retained -= bytes;
                report.skipped_entries += 1;
            }
            Ok(false) | Err(_) => report.skipped_entries += 1,
        }
    }
    report.retained_bytes = retained.try_into().unwrap_or(u64::MAX);
    report.reclaimed_bytes = reclaimed.try_into().unwrap_or(u64::MAX);
    Ok(())
}

fn is_bundle_filename(name: &str) -> bool {
    name.strip_prefix("bundle-")
        .and_then(|name| name.strip_suffix(".bin"))
        .is_some_and(|hash| hash.len() == blake3::OUT_LEN * 2 && lower_hex(hash))
}

fn is_staging_filename(name: &str) -> bool {
    name.strip_prefix(STAGING_PREFIX)
        .is_some_and(|suffix| suffix.len() == 32 && lower_hex(suffix))
}

fn lower_hex(name: &str) -> bool {
    name.bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

#[cfg(test)]
#[path = "../../../tests/unit/cache_gc.rs"]
mod tests;
