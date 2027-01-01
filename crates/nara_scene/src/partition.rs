use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use nara_app::{
    App, CoreStage, FixedTime, FrameExecutionStart, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, RollbackCompatibility,
};
use nara_asset::{
    AssetProductRef, AssetResidencyPolicy, AssetResidencyTracker, AssetServer, AssetSlotRevision,
    AssetStates, Assets,
};
use nara_core::{AssetId, Mat3, MemoryPressureLevel, Vec3};
use nara_ecs::{
    DetectChanges, Entity, IntoScheduleConfigs, Query, Ref, Res, ResMut, Resource, World,
    bevy_ecs::{change_detection::Tick, world::WorldId},
};
use nara_scene_data::RegionId;

use crate::{
    MigrationTarget, SCENE_PLUGIN_ID, SceneAsset, SceneInstanceId, SceneLoadProgress,
    SceneLoadState, SceneManager, SceneMember, ScenePreloadId, SceneUpdateSet,
    runtime::SceneRetryStamp,
    spatial::{
        GlobalTransform, SPATIAL_PLUGIN_ID, SpatialConsumerSet, SpatialRoots, StreamingSource3d,
        StreamingVolume3d, StreamingVolumeShape3d, WorldOriginOffset3d, WorldPartitionGrid,
        WorldPartitionGridSource, propagate_spatial,
    },
};

mod accounting;
mod activation;
mod demand;
mod migration;
mod volume;
use demand::{CachedDemand, Demand, release_while_paused, stream_chunks};
use migration::auto_migrate_tracked_entities;
use volume::{Source, Volumes, distance_to_box2, overlaps_volume, streaming_position};
mod index;
mod ledger;
mod residency;

pub use activation::{PartitionActivationLedger, PartitionAttemptToken, PartitionCommitOutcome};
pub use residency::{PartitionCellResidency, PartitionResidencyError, PartitionResidencySnapshot};

use index::PartitionIndex;
pub use ledger::{
    ActivePlacement, ChunkCoord2d, ChunkEntityPersistedState, ChunkEntityState,
    ChunkEntityStateSnapshot, ChunkLookup, ChunkStateSnapshot, MigratedInboundRecord,
    OwnershipTarget, PartitionApplyContext, PartitionChunkLedger, PartitionEntityStateAppliers,
    PartitionLedgerError, PartitionLedgerSnapshot, PartitionStateApplierFn, PartitionTrackedEntity,
    PersistedEntityState, PersistentPlacement, PersistentWorldMember, ReconcileChunkReport,
    WorldPoint3d,
};
pub(crate) use ledger::{LedgerStamp, PlacementRestore, extract_local_origin_pose};

/// Streams additive scenes using the scene manager and absolute 3D world distances.
#[derive(Default)]
pub struct WorldPartitionPlugin;

impl Plugin for WorldPartitionPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(
            PluginId::new("nara.scene.world-partition"),
            PluginCategory::Runtime,
        )
        .with_rollback_compatibility(RollbackCompatibility::Incompatible {
            reason: "Partition streaming depends on asynchronous scene loads and asset residency",
        })
        .requires_plugins(&[SCENE_PLUGIN_ID, SPATIAL_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.world_mut()?
            .resource_mut::<AssetServer>()
            .claim_typed_residency::<SceneAsset>();
        app.init_resource::<WorldPartitionGrid>()?
            .init_resource::<WorldPartitionState>()?
            .add_systems(
                CoreStage::PostUpdate,
                (
                    (stream_chunks, auto_migrate_tracked_entities)
                        .chain()
                        .in_set(SpatialConsumerSet::StreamChunks),
                    maintain_residency.in_set(SpatialConsumerSet::MaintainResidency),
                ),
            )?
            .add_systems(
                CoreStage::TaskUpdate,
                (
                    demand::retire_superseded,
                    (
                        propagate_spatial,
                        stream_chunks,
                        auto_migrate_tracked_entities,
                    )
                        .chain()
                        .run_if(|time: Res<FixedTime>| time.is_exact_frame()),
                    release_while_paused
                        .run_if(partition_task_frame)
                        .run_if(|time: Res<FixedTime>| !time.is_exact_frame()),
                    maintain_residency.run_if(partition_task_frame),
                )
                    .chain()
                    .after(SceneUpdateSet)
                    .in_set(crate::spatial::SpatialTaskSet::Partition),
            )?;
        Ok(())
    }
}

// Ordinary display frames maintain residency in PostUpdate. Exact steps and paused
// frames instead commit their streaming or release decisions here, once per task pass.
fn partition_task_frame(
    time: Res<FixedTime>,
    real: Res<nara_app::RealTime>,
    start: Option<Res<FrameExecutionStart>>,
) -> bool {
    time.is_exact_frame()
        || start.is_some_and(|frame| frame.frame() == real.frame && frame.is_paused())
}

enum ChunkPhase {
    Preloading(ScenePreloadId),
    Activating(SceneInstanceId),
    Backoff {
        retry_at: u64,
        inputs: Option<SceneRetryStamp>,
    },
}

struct Chunk {
    phase: ChunkPhase,
    failures: u8,
}

impl Chunk {
    fn back_off(&mut self, frame: u64, inputs: Option<SceneRetryStamp>) {
        self.failures = self.failures.saturating_add(1);
        let delay = 2_u64 << self.failures.min(5);
        self.phase = ChunkPhase::Backoff {
            retry_at: frame.saturating_add(delay),
            inputs,
        };
    }

    fn release(&self, manager: &mut SceneManager) {
        match self.phase {
            ChunkPhase::Preloading(preload) => {
                manager.cancel_preload(preload);
            }
            ChunkPhase::Activating(instance) => manager.despawn_scene(instance),
            ChunkPhase::Backoff { .. } => {}
        }
    }
}

/// Optional runtime limits for partition streaming. A `None` field uses the active grid's limit.
/// Change this resource to adjust budgets without invalidating the spatial index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Resource)]
pub struct WorldPartitionBudget {
    /// Maximum simultaneous preloads. Lowering the limit lets existing requests finish.
    pub max_concurrent_preloads: Option<usize>,
    /// Maximum ready preloads queued for activation in one streaming update.
    pub max_activations_per_frame: Option<usize>,
}

/// Baseline retention for cached partition scenes before pressure adjustments. The byte
/// cost is the cooked scene payload. Shared dependencies retain their own leases.
#[derive(Resource, Clone, Copy, Debug, Default)]
pub struct PartitionResidencyBudget(pub AssetResidencyPolicy);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PartitionResidencyStats {
    pub evicted_partitions: u64,
    pub evicted_bytes: u64,
    pub resident_bytes: usize,
    pub peak_resident_bytes: usize,
    pub pinned_count: usize,
}

#[derive(Default)]
struct CachedScene {
    revision: Option<AssetSlotRevision>,
    last_request: u64,
}

#[derive(Default)]
struct PartitionCache {
    tracker: AssetResidencyTracker<AssetProductRef>,
    revisions: BTreeMap<AssetId, CachedScene>,
    owner: Option<WorldId>,
    #[cfg(test)]
    revision_visits: usize,
}

/// Runtime residency requests owned by the partition. Instances remain owned by `SceneManager`.
#[derive(Default, Resource)]
pub struct WorldPartitionState {
    migration_failures: Vec<(Entity, String)>,
    accounting: accounting::Accounting,
    chunks: BTreeMap<RegionId, Chunk>,
    cache: PartitionCache,
    // PostUpdate and exact TaskUpdate use the same grid revisions, index, and demand.
    world_id: Option<WorldId>,
    last_grid_tick: Option<Tick>,
    last_authored: Option<(Entity, Tick, WorldPartitionGrid)>,
    index: PartitionIndex,
    demand: CachedDemand,
    frame: u64,
    #[cfg(test)]
    index_build_count: usize,
    #[cfg(test)]
    index_cell_comparisons: usize,
}

impl WorldPartitionState {
    /// Automatic migration failures in the most recent partition update.
    pub fn migration_failures(&self) -> &[(Entity, String)] {
        &self.migration_failures
    }
    #[must_use]
    pub fn residency_stats(&self) -> PartitionResidencyStats {
        let stats = self.cache.tracker.stats();
        PartitionResidencyStats {
            evicted_partitions: stats.evicted_count,
            evicted_bytes: stats.evicted_bytes,
            resident_bytes: stats.resident_bytes,
            peak_resident_bytes: stats.peak_resident_bytes,
            pinned_count: stats.pinned_count,
        }
    }

    /// Cancels preloads and queues partition instances for unload at the next scene update.
    /// Pass the owning scene manager before replacing this resource or moving it to another world.
    /// The next streaming update evaluates demand again and can request the same chunks.
    pub fn reset(&mut self, manager: &mut SceneManager) {
        for chunk in self.chunks.values() {
            chunk.release(manager);
        }
        // Keep the tracked products until their leases are released by SceneManager.
        *self = Self {
            accounting: self.accounting.reset_residency(),
            index: std::mem::take(&mut self.index),
            cache: std::mem::take(&mut self.cache),
            frame: self.frame,
            ..Default::default()
        };
    }

    #[must_use]
    pub fn instance(&self, scene: AssetId) -> Option<SceneInstanceId> {
        self.instance_for_region(self.index.owner(scene))
    }

    #[must_use]
    pub fn instance_for_region(&self, region: RegionId) -> Option<SceneInstanceId> {
        let chunk = self.chunks.get(&region)?;
        match chunk.phase {
            ChunkPhase::Activating(instance) => Some(instance),
            _ => None,
        }
    }

    #[must_use]
    pub fn region_of_instance(&self, instance: SceneInstanceId) -> Option<RegionId> {
        self.chunks
            .iter()
            .find_map(|(&region, chunk)| match chunk.phase {
                ChunkPhase::Activating(active) if active == instance => Some(region),
                _ => None,
            })
    }

    #[must_use]
    pub fn preload_count(&self) -> usize {
        self.chunks
            .values()
            .filter(|chunk| matches!(chunk.phase, ChunkPhase::Preloading(_)))
            .count()
    }

    /// Iterates active/activating `(scene, instance)` pairs currently tracked by the partition.
    pub fn resident_scenes(&self) -> impl Iterator<Item = (AssetId, SceneInstanceId)> + '_ {
        self.chunks.iter().filter_map(|(&scene, chunk)| {
            let ChunkPhase::Activating(instance) = chunk.phase else {
                return None;
            };
            Some((scene.scene, instance))
        })
    }

    /// Iterates active/activating `(region, instance)` pairs using the immutable 3D [`RegionId`]
    /// captured at enqueue time.
    pub fn resident_regions(&self) -> impl Iterator<Item = (RegionId, SceneInstanceId)> + '_ {
        self.chunks.iter().filter_map(|(&region, chunk)| {
            let ChunkPhase::Activating(instance) = chunk.phase else {
                return None;
            };
            Some((region, instance))
        })
    }

    /// Returns the persistent owner coordinate while the scene has cells in the current grid.
    #[must_use]
    pub fn chunk_coord(&self, scene: AssetId) -> Option<[i32; 3]> {
        self.index.coord_of(scene)
    }
}

fn retention_policy(
    mut policy: AssetResidencyPolicy,
    level: MemoryPressureLevel,
) -> AssetResidencyPolicy {
    match level {
        MemoryPressureLevel::Nominal => policy,
        MemoryPressureLevel::Elevated => {
            let half = |(high, low): (usize, usize)| (high / 2, low / 2);
            policy.bytes = policy.bytes.map(half);
            policy.count = policy.count.map(half);
            if policy.bytes.is_none() && policy.count.is_none() {
                // Bound an otherwise unlimited cache without shrinking it again each frame.
                policy.count = Some((8, 4));
            }
            policy.grace_frames /= 2;
            policy
        }
        MemoryPressureLevel::Critical => AssetResidencyPolicy {
            count: Some((0, 0)),
            ..Default::default()
        },
    }
}

fn maintain_residency(
    world: &mut nara_ecs::World,
) -> Result<(), nara_ecs::bevy_ecs::error::BevyError> {
    world.resource_scope(|world, mut state: nara_ecs::Mut<WorldPartitionState>| {
        let WorldPartitionState {
            accounting,
            cache,
            chunks,
            demand,
            index,
            frame,
            ..
        } = &mut *state;
        if cache.owner != Some(world.id()) {
            return Ok(());
        }
        accounting.sync(world, chunks);
        let baseline = world.get_resource::<PartitionResidencyBudget>();
        let pressure = demand.pressure;
        let unbudgeted = baseline.is_none() && pressure == MemoryPressureLevel::Nominal;
        let frame = *frame;
        let server = world.resource::<AssetServer>();
        let assets = world.resource::<Assets<SceneAsset>>();
        for &scene in chunks.keys() {
            let cached = cache.revisions.entry(scene.scene).or_default();
            cached.last_request = frame;
            if unbudgeted {
                let key = AssetProductRef::primary(scene.scene);
                if let Some(handle) = server.get_product_handle::<SceneAsset>(key)
                    && let Some(asset) = assets.get(handle)
                {
                    cache.tracker.touch(key, frame, asset.bytes().len(), true);
                    cached.revision = Some(assets.slot_revision(handle));
                }
            }
        }
        // Historical candidates (including late completions) need reconciliation only
        // when an eviction policy is active. Keep nominal work bounded by live chunks.
        if unbudgeted {
            return Ok(());
        }
        let policy = retention_policy(baseline.copied().unwrap_or_default().0, pressure);
        cache.revisions.retain(|&scene, cached| {
            #[cfg(test)]
            {
                cache.revision_visits += 1;
            }
            let key = AssetProductRef::primary(scene);
            let Some(handle) = server.get_product_handle::<SceneAsset>(key) else {
                cache.tracker.remove(key);
                return false;
            };
            let Some(asset) = assets.get(handle) else {
                cache.tracker.remove(key);
                // SceneUpdate can enqueue a load after asset publication, then
                // streaming can cancel it before the first Loading notification.
                cached.revision = None;
                return cached.last_request == frame
                    || world
                        .resource::<AssetStates>()
                        .state(handle.id())
                        .is_some_and(|state| {
                            matches!(state.load_state(), nara_asset::LoadState::Loading)
                        });
            };
            let current = assets.slot_revision(handle);
            let desired = demand.desired.contains_key(&index.owner(scene));
            let pinned = desired || server.leases().is_leased(key);
            if pinned || cached.revision != Some(current) {
                cache.tracker.touch(key, frame, asset.bytes().len(), pinned);
                cached.revision = Some(current);
            } else {
                cache.tracker.set_pinned(key, false);
            }
            true
        });
        cache
            .tracker
            .evict_assets::<SceneAsset>(world, frame, policy)
            .map_err(nara_ecs::bevy_ecs::error::BevyError::error)
    })
}

#[cfg(test)]
mod tests;
