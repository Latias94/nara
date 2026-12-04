use std::{
    fs::TryLockError,
    io,
    time::{Duration, SystemTime},
};

use crate::source::directory::CacheEntry;

use super::{ImportCache, LOCK_FILE, STAGING_PREFIX, coordination_file, missing_as_none};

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
            max_bytes: 512 * 1024 * 1024,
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

struct Candidate {
    name: String,
    entry: CacheEntry,
    staging: bool,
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
        let mut report = ImportCacheGcReport::default();
        let Some(mut directory) = missing_as_none(self.directory(false))? else {
            return Ok(Some(report));
        };
        let lock = coordination_file(&directory)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        let mut candidates = Vec::new();
        for entry in directory.read_dir()? {
            if entry.name == LOCK_FILE {
                continue;
            }
            report.scanned_entries += 1;
            let name = match entry.name.into_string() {
                Ok(name) if !entry.is_dir => name,
                _ => {
                    report.skipped_entries += 1;
                    continue;
                }
            };
            let staging = is_staging_filename(&name);
            if (staging || is_bundle_filename(&name))
                && let Ok(entry) = directory.cache_entry(&name)
            {
                candidates.push(Candidate {
                    name,
                    entry,
                    staging,
                });
            } else {
                report.skipped_entries += 1;
            }
        }
        sweep(
            &mut candidates,
            policy,
            SystemTime::now(),
            &mut report,
            |candidate| {
                directory.remove_cache_entry(&candidate.name, candidate.entry, candidate.staging)
            },
        );
        Ok(Some(report))
    }
}

fn sweep(
    candidates: &mut [Candidate],
    policy: ImportCacheGcPolicy,
    now: SystemTime,
    report: &mut ImportCacheGcReport,
    mut remove: impl FnMut(&Candidate) -> io::Result<bool>,
) {
    let mut retained: u128 = candidates
        .iter()
        .map(|candidate| u128::from(candidate.entry.bytes))
        .sum();
    let mut reclaimed = 0u128;
    candidates.sort_unstable_by(|left, right| {
        (!left.staging, left.entry.modified, &left.name).cmp(&(
            !right.staging,
            right.entry.modified,
            &right.name,
        ))
    });
    for candidate in candidates {
        let age = now.duration_since(candidate.entry.modified).ok();
        let eligible = if candidate.staging {
            age.is_some_and(|age| age >= STAGING_GRACE)
        } else {
            retained > u128::from(policy.max_bytes)
                || age.zip(policy.max_age).is_some_and(|(age, max)| age > max)
        };
        if !eligible {
            report.skipped_entries += usize::from(candidate.staging);
            continue;
        }
        let bytes = u128::from(candidate.entry.bytes);
        match remove(candidate) {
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
}

fn is_bundle_filename(name: &str) -> bool {
    name.strip_prefix("bundle-")
        .and_then(|name| name.strip_suffix(".bin"))
        .is_some_and(|hash| hash.len() == blake3::OUT_LEN * 2 && lower_hex(hash))
}

fn is_staging_filename(name: &str) -> bool {
    name.strip_prefix(STAGING_PREFIX)
        .is_some_and(|suffix| match suffix.len() {
            32 => lower_hex(suffix),
            6 => suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()),
            _ => false,
        })
}

fn lower_hex(name: &str) -> bool {
    name.bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_uses_wide_totals_and_continues_after_unlink_errors() {
        let now = SystemTime::now();
        let mut candidates = ["first", "second", "third"].map(|name| Candidate {
            name: name.into(),
            entry: CacheEntry {
                bytes: u64::MAX,
                modified: now,
            },
            staging: false,
        });
        let mut report = ImportCacheGcReport::default();
        sweep(
            &mut candidates,
            ImportCacheGcPolicy {
                max_bytes: u64::MAX,
                max_age: None,
                ..Default::default()
            },
            now,
            &mut report,
            |candidate| {
                if candidate.name == "first" {
                    Err(io::ErrorKind::PermissionDenied.into())
                } else {
                    Ok(true)
                }
            },
        );
        assert_eq!(report.removed_entries, 2);
        assert_eq!(report.skipped_entries, 1);
        assert_eq!(report.reclaimed_bytes, u64::MAX);
        assert_eq!(report.retained_bytes, u64::MAX);
    }
}
