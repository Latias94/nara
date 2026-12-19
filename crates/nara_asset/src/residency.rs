//! Deterministic, caller-clocked residency for typed products and source segments.
use std::collections::BTreeMap;

/// Exceeding either high watermark starts a sweep down to both low watermarks.
/// Omitted limits are unlimited. A low watermark above its high is clamped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AssetResidencyPolicy {
    /// (high, low) in bytes.
    pub bytes: Option<(usize, usize)>,
    /// (high, low) in entries.
    pub count: Option<(usize, usize)>,
    /// Protect the touch frame and this many following frames.
    pub grace_frames: u64,
}

impl AssetResidencyPolicy {
    fn over(self, bytes: u128, count: usize, draining: bool) -> bool {
        let limit = |(high, low): (usize, usize)| if draining { low.min(high) } else { high };
        self.bytes.is_some_and(|pair| bytes > limit(pair) as u128)
            || self.count.is_some_and(|pair| count > limit(pair))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AssetResidencyStats {
    pub resident_count: usize,
    pub resident_bytes: usize,
    pub peak_resident_bytes: usize,
    pub pinned_count: usize,
    pub evicted_count: u64,
    pub evicted_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssetResidencyEntry {
    pub last_touched: u64,
    pub bytes: usize,
    pub pinned: bool,
}

/// Tracks costs without owning handles or leases. Use monotonic frame numbers.
pub struct AssetResidencyTracker<K> {
    entries: BTreeMap<K, AssetResidencyEntry>,
    bytes: u128,
    stats: AssetResidencyStats,
    draining: Option<AssetResidencyPolicy>,
}
impl<K> Default for AssetResidencyTracker<K> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            bytes: 0,
            stats: Default::default(),
            draining: None,
        }
    }
}

impl<K: Ord + Copy> AssetResidencyTracker<K> {
    pub fn stats(&self) -> AssetResidencyStats {
        self.stats
    }
    pub fn get(&self, key: K) -> Option<AssetResidencyEntry> {
        self.entries.get(&key).copied()
    }
    pub fn keys(&self) -> impl Iterator<Item = K> + '_ {
        self.entries.keys().copied()
    }
    /// Record a load or access. Replacing an entry updates its cost and pin atomically.
    pub fn touch(&mut self, key: K, frame: u64, bytes: usize, pinned: bool) {
        let entry = AssetResidencyEntry {
            last_touched: frame,
            bytes,
            pinned,
        };
        if let Some(old) = self.entries.insert(key, entry) {
            self.subtract(old);
        }
        self.bytes += bytes as u128;
        self.stats.pinned_count += usize::from(pinned);
        self.update_totals();
    }
    pub fn set_pinned(&mut self, key: K, pinned: bool) {
        if let Some(entry) = self.entries.get_mut(&key)
            && entry.pinned != pinned
        {
            if pinned {
                self.stats.pinned_count += 1;
            } else {
                self.stats.pinned_count -= 1;
            }
            entry.pinned = pinned;
        }
    }
    fn update_totals(&mut self) {
        self.stats.resident_count = self.entries.len();
        self.stats.resident_bytes = usize::try_from(self.bytes).unwrap_or(usize::MAX);
        self.stats.peak_resident_bytes = self
            .stats
            .peak_resident_bytes
            .max(self.stats.resident_bytes);
        if self
            .draining
            .is_some_and(|policy| !policy.over(self.bytes, self.entries.len(), true))
        {
            self.draining = None;
        }
    }
    fn subtract(&mut self, old: AssetResidencyEntry) {
        self.bytes -= old.bytes as u128;
        self.stats.pinned_count -= usize::from(old.pinned);
    }
    /// Forget externally removed storage without charging a policy eviction.
    pub fn remove(&mut self, key: K) {
        if let Some(old) = self.entries.remove(&key) {
            self.subtract(old);
            self.update_totals();
        }
    }
    fn eligible(&self, frame: u64, policy: AssetResidencyPolicy) -> Vec<(u64, K)> {
        let mut entries: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, e)| {
                !e.pinned && frame.saturating_sub(e.last_touched) > policy.grace_frames
            })
            .map(|(&k, e)| (e.last_touched, k))
            .collect();
        entries.sort_unstable();
        entries
    }
    fn pressured(&self, policy: AssetResidencyPolicy) -> bool {
        policy.over(
            self.bytes,
            self.entries.len(),
            self.draining == Some(policy),
        )
    }
    /// Preview the shortest LRU prefix, breaking ties by key. No storage is changed.
    pub fn collect_eviction_candidates(&self, frame: u64, policy: AssetResidencyPolicy) -> Vec<K> {
        if !self.pressured(policy) {
            return Vec::new();
        }
        let mut bytes = self.bytes;
        let mut result = Vec::new();
        for (_, key) in self.eligible(frame, policy) {
            result.push(key);
            bytes -= self.entries[&key].bytes as u128;
            if !policy.over(bytes, self.entries.len() - result.len(), true) {
                break;
            }
        }
        result
    }
    /// Recheck leases at removal. A refused eviction leaves accounting intact and
    /// tries the next candidate. Pressure persists across grace or lease delays.
    pub fn evict_with<E>(
        &mut self,
        frame: u64,
        policy: AssetResidencyPolicy,
        mut remove: impl FnMut(K) -> Result<bool, E>,
    ) -> Result<(), E> {
        self.draining = self.pressured(policy).then_some(policy);
        if self.draining.is_none() {
            return Ok(());
        }
        for (_, key) in self.eligible(frame, policy) {
            if remove(key)? {
                self.stats.evicted_count = self.stats.evicted_count.saturating_add(1);
                self.stats.evicted_bytes = self
                    .stats
                    .evicted_bytes
                    .saturating_add(self.entries[&key].bytes as u64);
                self.remove(key);
                if self.draining.is_none() {
                    break;
                }
            }
        }
        Ok(())
    }
}

#[cfg(feature = "runtime")]
impl AssetResidencyTracker<crate::AssetProductRef> {
    /// Sweep one typed store through normal removal events, versions and lease checks.
    pub fn evict_assets<T: crate::Asset>(
        &mut self,
        world: &mut nara_ecs::World,
        frame: u64,
        policy: AssetResidencyPolicy,
    ) -> Result<(), crate::AssetLoadError> {
        self.evict_with(frame, policy, |key| {
            Ok(crate::evict_runtime_asset::<T>(world, key)?.is_some())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lru_ties_grace_and_pins_resume_to_low_water() {
        let mut t = AssetResidencyTracker::default();
        let p = AssetResidencyPolicy {
            bytes: Some((30, 10)),
            count: None,
            grace_frames: 1,
        };
        for k in [3, 2, 1] {
            t.touch(k, 0, 10, k == 1);
        }
        assert!(t.collect_eviction_candidates(2, p).is_empty());
        t.touch(4, 1, 10, false);
        assert_eq!(t.collect_eviction_candidates(2, p), [2, 3]);
        t.evict_with(2, p, |_| Ok::<_, ()>(true)).unwrap();
        assert_eq!(t.stats().resident_bytes, 20);
        assert_eq!(t.collect_eviction_candidates(3, p), [4]);
        t.evict_with(3, p, |_| Ok::<_, ()>(true)).unwrap();
        t.touch(5, 4, 15, false);
        assert!(t.collect_eviction_candidates(6, p).is_empty());
        assert_eq!(
            t.stats(),
            AssetResidencyStats {
                resident_count: 2,
                resident_bytes: 25,
                peak_resident_bytes: 40,
                pinned_count: 1,
                evicted_count: 3,
                evicted_bytes: 30
            }
        );
    }
    #[test]
    fn refusals_and_errors_never_charge_or_forget_storage() {
        let mut t = AssetResidencyTracker::default();
        let p = AssetResidencyPolicy {
            count: Some((2, 1)),
            ..Default::default()
        };
        for k in 1..=3 {
            t.touch(k, 0, 1, false);
        }
        t.touch(1, 1, 2, false);
        assert_eq!(t.collect_eviction_candidates(2, p), [2, 3]);
        assert_eq!(t.evict_with(2, p, |_| Err(42)), Err(42));
        t.evict_with(2, p, |k| Ok::<_, ()>(k != 2)).unwrap();
        assert_eq!(t.keys().collect::<Vec<_>>(), [2]);
        assert_eq!(t.stats().evicted_bytes, 3);
    }
}
