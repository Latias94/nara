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

/// ECS resource wrapper exposing a shared [`nara_core::MemoryLedger`] across asset, audio, and
/// renderer subsystems without requiring `nara_core` to depend on `nara_ecs`.
#[cfg(feature = "runtime")]
#[derive(Clone, Debug, Default, nara_ecs::Resource)]
pub struct MemoryLedgerResource(pub nara_core::MemoryLedger);

#[cfg(feature = "runtime")]
impl MemoryLedgerResource {
    #[must_use]
    pub const fn new(ledger: nara_core::MemoryLedger) -> Self {
        Self(ledger)
    }

    #[must_use]
    pub const fn ledger(&self) -> &nara_core::MemoryLedger {
        &self.0
    }
}

#[cfg(feature = "runtime")]
impl From<nara_core::MemoryLedger> for MemoryLedgerResource {
    fn from(ledger: nara_core::MemoryLedger) -> Self {
        Self(ledger)
    }
}

#[cfg(feature = "runtime")]
impl std::ops::Deref for MemoryLedgerResource {
    type Target = nara_core::MemoryLedger;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(feature = "runtime")]
pub(crate) use pressure::{TypedResidency, effective, record, sweep, touch};

#[cfg(feature = "runtime")]
mod pressure {
    use super::*;
    use crate::{AssetHandleId, AssetSlotRevision};
    use nara_core::MemoryPressureLevel;
    use nara_ecs::{Mut, Resource, World};
    use std::collections::BTreeMap;

    pub(crate) fn effective(
        baseline: AssetResidencyPolicy,
        level: MemoryPressureLevel,
    ) -> AssetResidencyPolicy {
        let quarter = |(high, low): (usize, usize)| (high / 4, low / 4);
        match level {
            MemoryPressureLevel::Nominal => baseline,
            MemoryPressureLevel::Elevated => AssetResidencyPolicy {
                bytes: Some(baseline.bytes.map_or((64 << 20, 48 << 20), quarter)),
                count: baseline.count.map(quarter),
                grace_frames: baseline.grace_frames / 4,
            },
            MemoryPressureLevel::Critical => AssetResidencyPolicy {
                bytes: Some((0, 0)),
                count: Some((0, 0)),
                grace_frames: 0,
            },
        }
    }

    #[derive(Default, Resource)]
    pub(crate) struct TypedResidency {
        frame: u64,
        cursor: u64,
        generation: u64,
        tracker: AssetResidencyTracker<AssetHandleId>,
        revisions: BTreeMap<AssetHandleId, (AssetSlotRevision, u64)>,
    }

    pub(crate) fn record(
        world: &mut World,
        id: AssetHandleId,
        slot: AssetSlotRevision,
        generation: u64,
        bytes: u64,
    ) {
        let Some(mut cache) = world.get_resource_mut::<TypedResidency>() else {
            return;
        };
        cache.revisions.insert(id, (slot, generation));
        let frame = cache.frame;
        cache.tracker.touch(
            id,
            frame,
            usize::try_from(bytes).unwrap_or(usize::MAX),
            false,
        );
    }
    pub(crate) fn touch(world: &mut World, id: AssetHandleId) {
        if let Some(mut cache) = world.get_resource_mut::<TypedResidency>()
            && let Some(entry) = cache.tracker.get(id)
        {
            let frame = cache.frame;
            cache.tracker.touch(id, frame, entry.bytes, false);
        }
    }
    pub(crate) fn sweep(world: &mut World, policy: AssetResidencyPolicy) {
        world.resource_scope(|world, mut cache: Mut<TypedResidency>| {
            let TypedResidency {
                frame,
                cursor,
                generation,
                tracker,
                revisions,
            } = &mut *cache;
            let current = world
                .resource::<crate::AssetServer>()
                .runtime_source_generation();
            let mut changed = Vec::new();
            let events = world.resource::<crate::AssetEvents>();
            let lost = events.any_since(cursor, |id| {
                changed.push(id);
                false
            });
            if lost || current != *generation || policy.bytes.is_some() || policy.count.is_some() {
                // Direct Assets mutations can invalidate a revision without raising an event.
                // Remove stale accounting before selecting the LRU prefix.
                changed.clear();
                changed.extend(revisions.keys().copied());
            }
            *generation = current;
            for id in changed {
                if let Some(&(slot, source)) = revisions.get(&id)
                    && (source != current
                        || crate::runtime_asset_slot_revision(world, id) != Some(slot))
                {
                    revisions.remove(&id);
                    tracker.remove(id);
                }
            }
            let mut stale = Vec::new();
            let Ok(()) = tracker.evict_with(*frame, policy, |id| {
                let (slot, generation) = revisions[&id];
                match crate::runtime::evict_tracked(world, id, slot, generation) {
                    Some(true) => {
                        revisions.remove(&id);
                        Ok::<_, std::convert::Infallible>(true)
                    }
                    Some(false) => Ok(false),
                    None => {
                        stale.push(id);
                        Ok(false)
                    }
                }
            });
            for id in stale {
                revisions.remove(&id);
                tracker.remove(id);
            }
            *frame = frame.saturating_add(1);
        });
    }
}

#[cfg(feature = "runtime")]
#[test]
fn pressure_uses_immutable_watermarks_and_caps_unlimited_caches() {
    use nara_core::MemoryPressureLevel::*;
    let policy = AssetResidencyPolicy {
        bytes: Some((400, 200)),
        count: Some((32, 16)),
        grace_frames: 8,
    };
    for _ in 0..10 {
        let reduced = effective(policy, Elevated);
        assert_eq!(reduced.bytes, Some((100, 50)));
        assert_eq!(reduced.count, Some((8, 4)));
        assert_eq!(reduced.grace_frames, 2);
    }
    assert_eq!(effective(policy, Critical).bytes, Some((0, 0)));
    assert_eq!(effective(policy, Nominal), policy);
    assert!(effective(Default::default(), Elevated).bytes.is_some());
}
