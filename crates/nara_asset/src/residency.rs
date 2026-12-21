use crate::{AssetResidencyEntry, AssetResidencyPolicy, AssetResidencyStats};

pub struct AssetResidencyTracker<K>(nara_asset_core::AssetResidencyTracker<K>);

impl<K> Default for AssetResidencyTracker<K> {
    fn default() -> Self {
        Self(Default::default())
    }
}

impl<K: Ord + Copy> AssetResidencyTracker<K> {
    pub fn stats(&self) -> AssetResidencyStats {
        self.0.stats()
    }

    pub fn get(&self, key: K) -> Option<AssetResidencyEntry> {
        self.0.get(key)
    }

    pub fn keys(&self) -> impl Iterator<Item = K> + '_ {
        self.0.keys()
    }

    /// Record a load or access. Replacing an entry updates its cost and pin atomically.
    pub fn touch(&mut self, key: K, frame: u64, bytes: usize, pinned: bool) {
        self.0.touch(key, frame, bytes, pinned)
    }

    pub fn set_pinned(&mut self, key: K, pinned: bool) {
        self.0.set_pinned(key, pinned)
    }

    /// Forget externally removed storage without charging a policy eviction.
    pub fn remove(&mut self, key: K) {
        self.0.remove(key)
    }

    /// Preview the shortest LRU prefix, breaking ties by key. No storage is changed.
    pub fn collect_eviction_candidates(&self, frame: u64, policy: AssetResidencyPolicy) -> Vec<K> {
        self.0.collect_eviction_candidates(frame, policy)
    }

    /// Recheck leases at removal. A refused eviction leaves accounting intact and
    /// tries the next candidate. Pressure persists across grace or lease delays.
    pub fn evict_with<E>(
        &mut self,
        frame: u64,
        policy: AssetResidencyPolicy,
        remove: impl FnMut(K) -> Result<bool, E>,
    ) -> Result<(), E> {
        self.0.evict_with(frame, policy, remove)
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
