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

    #[must_use]
    pub fn is_pressured(&self, policy: AssetResidencyPolicy) -> bool {
        self.0.is_pressured(policy)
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
        scratch_changed: Vec<AssetHandleId>,
        scratch_stale: Vec<AssetHandleId>,
        #[cfg(test)]
        slot_checks: usize,
    }

    #[cfg(test)]
    impl TypedResidency {
        pub(crate) fn stats(&self) -> AssetResidencyStats {
            self.tracker.stats()
        }

        pub(crate) fn slot_checks(&self) -> usize {
            self.slot_checks
        }

        pub(crate) fn scratch_capacities(&self) -> (usize, usize) {
            (
                self.scratch_changed.capacity(),
                self.scratch_stale.capacity(),
            )
        }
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

    fn reconcile_ids(
        world: &World,
        current: u64,
        revisions: &mut BTreeMap<AssetHandleId, (AssetSlotRevision, u64)>,
        tracker: &mut AssetResidencyTracker<AssetHandleId>,
        ids: &mut Vec<AssetHandleId>,
        #[cfg(test)] slot_checks: &mut usize,
    ) {
        for id in ids.drain(..) {
            if let Some(&(slot, source)) = revisions.get(&id) {
                let stale = if source != current {
                    true
                } else {
                    #[cfg(test)]
                    {
                        *slot_checks += 1;
                    }
                    crate::runtime_asset_slot_revision(world, id) != Some(slot)
                };
                if stale {
                    revisions.remove(&id);
                    tracker.remove(id);
                }
            }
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
                scratch_changed,
                scratch_stale,
                #[cfg(test)]
                slot_checks,
            } = &mut *cache;
            let current = world
                .resource::<crate::AssetServer>()
                .runtime_source_generation();
            scratch_changed.clear();
            scratch_stale.clear();
            let events = world.resource::<crate::AssetEvents>();
            let lost = events.any_since(cursor, |id| {
                scratch_changed.push(id);
                false
            });
            let full_scanned = lost || current != *generation;
            if full_scanned {
                scratch_changed.clear();
                scratch_changed.extend(revisions.keys().copied());
            }
            *generation = current;
            reconcile_ids(
                world,
                current,
                revisions,
                tracker,
                scratch_changed,
                #[cfg(test)]
                slot_checks,
            );
            if !full_scanned && tracker.is_pressured(policy) {
                // Direct Assets mutations can invalidate a revision without raising an event.
                // Remove stale accounting right before selecting the LRU prefix under pressure.
                scratch_changed.clear();
                scratch_changed.extend(revisions.keys().copied());
                reconcile_ids(
                    world,
                    current,
                    revisions,
                    tracker,
                    scratch_changed,
                    #[cfg(test)]
                    slot_checks,
                );
            }
            let Ok(()) = tracker.evict_with(*frame, policy, |id| {
                let (slot, generation) = revisions[&id];
                match crate::runtime::evict_tracked(world, id, slot, generation) {
                    Some(true) => {
                        revisions.remove(&id);
                        Ok::<_, std::convert::Infallible>(true)
                    }
                    Some(false) => Ok(false),
                    None => {
                        scratch_stale.push(id);
                        Ok(false)
                    }
                }
            });
            for id in scratch_stale.drain(..) {
                revisions.remove(&id);
                tracker.remove(id);
            }
            if scratch_changed.is_empty() && scratch_changed.capacity() > 256 {
                scratch_changed.shrink_to_fit();
            }
            if scratch_stale.is_empty() && scratch_stale.capacity() > 256 {
                scratch_stale.shrink_to_fit();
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

#[cfg(all(test, feature = "runtime"))]
#[test]
fn lazy_sweep_skips_idle_slot_scans_and_reconciles_direct_removals_before_eviction() {
    use crate::{
        AssetAppExt, AssetLoadContext, AssetLoader, AssetPlugin, AssetServer, Assets,
        NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource, load_asset_sync,
        source::{MemoryAssetSource, asset_id_path},
    };
    use nara_app::App;
    use nara_core::AssetId;

    struct RawBytes;
    impl AssetLoader for RawBytes {
        type Asset = Vec<u8>;
        type Error = std::convert::Infallible;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }

        fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, Self::Error> {
            Ok(bytes.to_vec())
        }
    }

    const COUNT: usize = 1_000;
    let mut memory = MemoryAssetSource::new();
    let mut ids = Vec::with_capacity(COUNT);
    for index in 1..=COUNT {
        let id: AssetId = format!("0193a100-1111-7000-8000-{index:012x}")
            .parse()
            .unwrap();
        memory.insert(&asset_id_path(id), b"x").unwrap();
        ids.push(id);
    }

    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Source,
        memory,
    ))
    .unwrap();
    app.register_asset_loader(RawBytes).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .set_residency_policy(AssetResidencyPolicy {
            bytes: Some((10_000, 5_000)),
            count: Some((2_000, 1_500)),
            grace_frames: 0,
        });

    let mut handles = Vec::with_capacity(COUNT);
    for id in ids {
        handles.push(load_asset_sync::<Vec<u8>>(app.world_mut().unwrap(), id).unwrap());
    }
    // Drain initial load events into the cursor.
    app.update().unwrap();
    assert_eq!(
        app.world()
            .resource::<TypedResidency>()
            .stats()
            .resident_count,
        COUNT
    );

    let checks_before_idle = app.world().resource::<TypedResidency>().slot_checks();
    for _ in 0..5 {
        app.update().unwrap();
    }
    assert_eq!(
        app.world().resource::<TypedResidency>().slot_checks(),
        checks_before_idle,
        "idle non-pressured frames must perform 0 slot revision checks"
    );

    // Directly remove 500 assets from typed storage without emitting AssetEvents.
    {
        let mut assets = app.world_mut().unwrap().resource_mut::<Assets<Vec<u8>>>();
        for &handle in &handles[..500] {
            assert!(assets.remove(handle).is_some());
        }
    }
    app.update().unwrap();
    assert_eq!(
        app.world().resource::<TypedResidency>().slot_checks(),
        checks_before_idle
    );

    // Tighten the ceiling to 600 (high) / 550 (low): stale accounting thinks 1,000 > 600,
    // so sweep reconciles direct removals first, discovers only 500 live entries, and evicts 0.
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .set_residency_policy(AssetResidencyPolicy {
            bytes: None,
            count: Some((600, 550)),
            grace_frames: 0,
        });
    app.update().unwrap();
    assert!(
        app.world().resource::<TypedResidency>().slot_checks() > checks_before_idle,
        "pressured sweep must reconcile stale revisions before eviction"
    );
    let stats = app.world().resource::<TypedResidency>().stats();
    assert_eq!(stats.resident_count, 500);
    assert_eq!(stats.evicted_count, 0);
    {
        let assets = app.world().resource::<Assets<Vec<u8>>>();
        assert!(handles[500..].iter().all(|&h| assets.contains(h)));
    }

    // Genuine pressure below the live count evicts down to the low watermark.
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .set_residency_policy(AssetResidencyPolicy {
            bytes: None,
            count: Some((400, 300)),
            grace_frames: 0,
        });
    app.update().unwrap();
    let stats = app.world().resource::<TypedResidency>().stats();
    assert_eq!(stats.resident_count, 300);
    assert_eq!(stats.evicted_count, 200);
    assert!(
        app.world()
            .resource::<TypedResidency>()
            .scratch_capacities()
            .0
            <= 256
    );
    assert!(
        app.world()
            .resource::<TypedResidency>()
            .scratch_capacities()
            .1
            <= 256
    );
}
