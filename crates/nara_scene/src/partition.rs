use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use nara_app::{
    App, CoreStage, FixedTime, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RollbackCompatibility,
};
use nara_asset::{
    AssetProductRef, AssetResidencyPolicy, AssetResidencyTracker, AssetServer, AssetSlotRevision,
    AssetStates, Assets,
};
use nara_core::{AssetId, Mat3, Vec3};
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
        GlobalTransform, OriginExempt, SPATIAL_PLUGIN_ID, SpatialConsumerSet, SpatialRoots,
        StreamingSource3d, StreamingVolume3d, StreamingVolumeShape3d, WorldOriginOffset3d,
        WorldPartitionGrid, WorldPartitionGridSource, propagate_spatial,
    },
};

mod accounting;
mod index;
mod ledger;

use index::PartitionIndex;
pub(crate) use ledger::extract_local_origin_pose;
pub use ledger::{
    ActivePlacement, ChunkCoord2d, ChunkEntityPersistedState, ChunkEntityState,
    ChunkEntityStateSnapshot, ChunkLookup, ChunkStateSnapshot, MigratedInboundRecord,
    OwnershipTarget, PartitionApplyContext, PartitionChunkLedger, PartitionEntityStateAppliers,
    PartitionLedgerError, PartitionLedgerSnapshot, PartitionStateApplierFn, PartitionTrackedEntity,
    PersistedEntityState, PersistentPlacement, PersistentWorldMember, ReconcileChunkReport,
    WorldPoint3d,
};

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
        app.init_resource::<WorldPartitionGrid>()?
            .init_resource::<WorldPartitionState>()?
            .add_systems(
                CoreStage::PostUpdate,
                (
                    (auto_migrate_tracked_entities, stream_chunks)
                        .chain()
                        .in_set(SpatialConsumerSet::StreamChunks),
                    maintain_residency.in_set(SpatialConsumerSet::MaintainResidency),
                ),
            )?
            .add_systems(
                CoreStage::TaskUpdate,
                (
                    propagate_spatial,
                    auto_migrate_tracked_entities,
                    stream_chunks,
                    maintain_residency,
                )
                    .chain()
                    .after(SceneUpdateSet)
                    .in_set(crate::spatial::SpatialTaskSet::Partition)
                    .run_if(|time: Res<FixedTime>| time.is_exact_frame()),
            )?;
        Ok(())
    }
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
    region: RegionId,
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

/// Opt in to reclaiming cached partition scene products after unload. The byte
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
struct PartitionCache {
    tracker: AssetResidencyTracker<AssetProductRef>,
    revisions: BTreeMap<AssetId, Option<AssetSlotRevision>>,
    owner: Option<WorldId>,
}

/// Runtime residency requests owned by the partition. Instances remain owned by `SceneManager`.
#[derive(Default, Resource)]
pub struct WorldPartitionState {
    accounting: accounting::Accounting,
    chunks: BTreeMap<AssetId, Chunk>,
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
            cache: std::mem::take(&mut self.cache),
            frame: self.frame,
            ..Default::default()
        };
    }

    #[must_use]
    pub fn instance(&self, scene: AssetId) -> Option<SceneInstanceId> {
        match self.chunks.get(&scene)?.phase {
            ChunkPhase::Activating(instance) => Some(instance),
            _ => None,
        }
    }

    #[must_use]
    pub fn instance_for_region(&self, region: RegionId) -> Option<SceneInstanceId> {
        let chunk = self.chunks.get(&region.scene)?;
        if chunk.region != region {
            return None;
        }
        match chunk.phase {
            ChunkPhase::Activating(instance) => Some(instance),
            _ => None,
        }
    }

    #[must_use]
    pub fn region_of_instance(&self, instance: SceneInstanceId) -> Option<RegionId> {
        self.chunks.values().find_map(|chunk| match chunk.phase {
            ChunkPhase::Activating(active) if active == instance => Some(chunk.region),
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
            Some((scene, instance))
        })
    }

    /// Iterates active/activating `(region, instance)` pairs using the immutable 3D [`RegionId`]
    /// captured at enqueue time.
    pub fn resident_regions(&self) -> impl Iterator<Item = (RegionId, SceneInstanceId)> + '_ {
        self.chunks.values().filter_map(|chunk| {
            let ChunkPhase::Activating(instance) = chunk.phase else {
                return None;
            };
            Some((chunk.region, instance))
        })
    }

    /// Returns the grid coordinate indexed for `scene`, if present in the active partition index.
    #[must_use]
    pub fn chunk_coord(&self, scene: AssetId) -> Option<[i32; 3]> {
        self.index.coord_of(scene)
    }
}

#[derive(Clone, Copy)]
struct Demand {
    pinned: bool,
    priority: i32,
    distance2: f64,
}

impl Demand {
    fn order(self, other: Self) -> std::cmp::Ordering {
        other
            .pinned
            .cmp(&self.pinned)
            .then_with(|| other.priority.cmp(&self.priority))
            .then_with(|| self.distance2.total_cmp(&other.distance2))
    }
}

type GridInputs<'w, 's> = (
    WorldId,
    Res<'w, WorldPartitionGrid>,
    Query<'w, 's, (Entity, Ref<'static, WorldPartitionGridSource>)>,
    Option<Res<'w, WorldPartitionBudget>>,
    Option<Res<'w, PartitionResidencyBudget>>,
);

type Volumes<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Ref<'static, StreamingVolume3d>,
        Ref<'static, GlobalTransform>,
    ),
>;

#[derive(Clone, Copy, PartialEq)]
struct Source {
    entity: Entity,
    exempt: bool,
    position: [f64; 3],
    radius: f64,
}

#[derive(Default)]
struct CachedDemand {
    sources: Vec<Source>,
    source_scratch: Vec<Source>,
    origin: WorldOriginOffset3d,
    radii: [u32; 2],
    volumes: Vec<(Entity, bool)>,
    pinned_volumes: BTreeSet<Entity>,
    desired: BTreeMap<AssetId, Demand>,
    ordered: Vec<(AssetId, Demand)>,
    residency_changed: bool,
    #[cfg(test)]
    visited_cells: usize,
}

impl CachedDemand {
    fn evaluate(
        &mut self,
        grid: &WorldPartitionGrid,
        index: &PartitionIndex,
        chunks: &BTreeMap<AssetId, Chunk>,
        volumes: &Volumes<'_, '_>,
        roots: &mut SpatialRoots,
    ) {
        self.desired.clear();
        #[cfg(test)]
        {
            self.visited_cells = 0;
        }
        if grid.has_valid_distances() {
            let margin = f64::from(grid.unload_radius) - f64::from(grid.load_radius);
            for source in &self.sources {
                let load2 = source.radius * source.radius;
                index.visit_in_radius(
                    source.position,
                    source.radius + margin,
                    #[cfg(test)]
                    &mut self.visited_cells,
                    |row, distance2| {
                        let Some(cell) = grid.cells.get(row) else {
                            return;
                        };
                        if distance2 > load2 && !chunks.contains_key(&cell.scene) {
                            return;
                        }
                        let demand = Demand {
                            pinned: false,
                            priority: cell.priority,
                            distance2,
                        };
                        let best = self.desired.entry(cell.scene).or_insert(demand);
                        if demand.order(*best).is_lt() {
                            *best = demand;
                        }
                    },
                );
            }
        }

        let mut pinned_volumes = BTreeSet::new();
        self.volumes.clear();
        for (entity, volume, pose) in volumes {
            let exempt = roots.is_exempt(entity);
            self.volumes.push((entity, exempt));
            let margin = if self.pinned_volumes.contains(&entity) && volume.exit_margin.is_finite()
            {
                f64::from(volume.exit_margin.max(0.0))
            } else {
                0.0
            };
            let center = streaming_position(self.origin, pose.translation(), exempt);
            if overlaps_volume(&self.sources, &volume, &pose, center, margin) {
                pinned_volumes.insert(entity);
                for &scene in &volume.scenes {
                    self.desired.insert(
                        scene,
                        Demand {
                            pinned: true,
                            priority: 0,
                            distance2: 0.0,
                        },
                    );
                }
            }
        }
        self.pinned_volumes = pinned_volumes;
        self.ordered.clear();
        self.ordered
            .extend(self.desired.iter().map(|(&scene, &demand)| (scene, demand)));
        self.ordered
            .sort_unstable_by(|(a, lhs), (b, rhs)| lhs.order(*rhs).then_with(|| a.cmp(b)));
    }
}

fn stream_chunks(
    (world_id, grid, authored, budget, residency): GridInputs,
    (origin, mut roots): (Res<WorldOriginOffset3d>, SpatialRoots),
    sources: Query<(Entity, &StreamingSource3d, &GlobalTransform)>,
    volumes: Volumes,
    mut manager: ResMut<SceneManager>,
    mut state: ResMut<WorldPartitionState>,
    (server, asset_states): (Res<AssetServer>, Res<AssetStates>),
) {
    if state.world_id != Some(world_id) {
        if state.world_id.is_some() {
            // Residency handles belong to the previous world's scene manager.
            state.chunks.clear();
            state.accounting = accounting::Accounting::default();
        }
        if state.cache.owner != Some(world_id) {
            state.cache = PartitionCache {
                owner: Some(world_id),
                ..Default::default()
            };
            state.frame = 0;
        }
        state.world_id = Some(world_id);
        state.last_grid_tick = None;
        state.last_authored = None;
        state.index = PartitionIndex::default();
        state.demand = CachedDemand::default();
    }
    let state = &mut *state;
    let WorldPartitionState {
        accounting,
        chunks,
        cache,
        last_grid_tick,
        last_authored,
        index,
        demand,
        frame,
        ..
    } = state;
    *frame = frame.saturating_add(1);
    let frame = *frame;
    let (grid, grid_changed) =
        if let Some((entity, source)) = authored.iter().min_by_key(|(id, _)| id.to_bits()) {
            let tick = source.last_changed();
            let changed = last_authored
                .as_ref()
                .is_none_or(|(last, revision, _)| *last != entity || *revision != tick);
            if changed {
                *last_authored = Some((entity, tick, WorldPartitionGrid::from(&*source)));
            }
            (
                &last_authored.as_ref().expect("authored grid cached").2,
                changed,
            )
        } else {
            let authored_removed = last_authored.take().is_some();
            let tick = grid.last_changed();
            let changed = last_grid_tick.replace(tick) != Some(tick);
            (&*grid, authored_removed || changed)
        };
    let geometry_changed = grid_changed
        && index.update(
            grid,
            #[cfg(test)]
            &mut state.index_cell_comparisons,
        );
    #[cfg(test)]
    if geometry_changed {
        state.index_build_count += 1;
    }

    demand.source_scratch.clear();
    demand
        .source_scratch
        .extend(sources.iter().filter_map(|(entity, source, pose)| {
            let exempt = roots.is_exempt(entity);
            let position = streaming_position(*origin, pose.translation(), exempt);
            let radius = source
                .radius_override
                .filter(|radius| radius.is_finite() && *radius >= 0.0)
                .unwrap_or(grid.load_radius.max(0.0));
            position.into_iter().all(f64::is_finite).then_some(Source {
                entity,
                exempt,
                position,
                radius: f64::from(radius),
            })
        }));
    let volumes_unchanged = {
        let mut cached = demand.volumes.iter().copied();
        volumes.iter().all(|(entity, volume, pose)| {
            cached.next() == Some((entity, roots.is_exempt(entity)))
                && !volume.is_changed()
                && !pose.is_changed()
        }) && cached.next().is_none()
    };
    let radii = [grid.load_radius, grid.unload_radius].map(f32::to_bits);
    if geometry_changed
        || demand.residency_changed
        || demand.origin != *origin
        || demand.radii != radii
        || !volumes_unchanged
        || demand.sources != demand.source_scratch
    {
        demand.origin = *origin;
        demand.radii = radii;
        std::mem::swap(&mut demand.sources, &mut demand.source_scratch);
        demand.evaluate(grid, index, chunks, &volumes, &mut roots);
    }

    // Scene progress and retry inputs can change while the streaming inputs are stationary.
    // Remember a preload even if its bytes arrived on the same frame as a teleport.
    if residency.is_some() {
        for &scene in chunks.keys() {
            cache.revisions.entry(scene).or_default();
        }
    }
    accounting.dirty |= !chunks.is_empty() && (server.is_changed() || asset_states.is_changed());
    let previous_chunks = chunks.len();
    let mut preloads = 0;
    chunks.retain(|scene, chunk| {
        if !demand.desired.contains_key(scene) {
            chunk.release(&mut manager);
            return false;
        }
        match chunk.phase {
            ChunkPhase::Preloading(preload) => match manager.preload_progress(preload) {
                Some(SceneLoadProgress::Failed(_)) => {
                    accounting.dirty = true;
                    chunk.back_off(frame, manager.take_failed_preload_inputs(preload));
                }
                Some(SceneLoadProgress::Stale) | None => {
                    manager.cancel_preload(preload);
                    return false;
                }
                _ => {}
            },
            ChunkPhase::Activating(instance) => match manager.state(instance) {
                Some(SceneLoadState::Failed(_)) => {
                    accounting.dirty = true;
                    chunk.back_off(frame, manager.take_failed_activation_inputs(instance));
                }
                Some(SceneLoadState::Ready) => chunk.failures = 0,
                None => return false,
                _ => {}
            },
            ChunkPhase::Backoff { .. } => {}
        }
        preloads += usize::from(matches!(chunk.phase, ChunkPhase::Preloading(_)));
        true
    });
    demand.residency_changed = chunks.len() != previous_chunks;
    let retry = |chunk: &Chunk| {
        let ChunkPhase::Backoff { retry_at, inputs } = &chunk.phase else {
            return None;
        };
        let changed = inputs
            .as_ref()
            .is_some_and(|inputs| inputs.changed(&server, &asset_states));
        (changed || frame >= *retry_at).then_some(changed)
    };
    let admitted = accounting.plan(&mut demand.ordered, chunks, |chunk| retry(chunk).is_some());

    let budget = budget.as_deref().copied().unwrap_or_default();
    let mut activation_budget = budget
        .max_activations_per_frame
        .unwrap_or(grid.max_activations_per_frame);
    for &(scene, _) in &demand.ordered {
        if activation_budget == 0 || preloads == 0 {
            break;
        }
        if let Some(chunk) = chunks.get_mut(&scene)
            && let ChunkPhase::Preloading(preload) = chunk.phase
            && manager.preload_progress(preload) == Some(&SceneLoadProgress::Ready)
        {
            activation_budget -= 1;
            accounting.dirty = true;
            preloads -= 1;
            if let Ok(instance) = manager.add_partition_scene(preload, chunk.region) {
                chunk.phase = ChunkPhase::Activating(instance);
            } else {
                chunk.back_off(frame, manager.take_failed_preload_inputs(preload));
            }
        }
    }
    let mut preload_budget = budget
        .max_concurrent_preloads
        .unwrap_or(grid.max_concurrent_preloads)
        .saturating_sub(preloads);
    for &(scene, _) in &demand.ordered {
        if preload_budget == 0 {
            break;
        }
        if admitted.as_ref().is_some_and(|set| !set.contains(&scene)) {
            continue;
        }
        match chunks.entry(scene) {
            Entry::Vacant(entry) => {
                preload_budget -= 1;
                demand.residency_changed = true;
                let region = RegionId::new(scene, index.coord_of(scene).unwrap_or([0, 0, 0]));
                entry.insert(Chunk {
                    region,
                    phase: ChunkPhase::Preloading(manager.preload_scene(scene)),
                    failures: 0,
                });
            }
            Entry::Occupied(mut entry) => {
                if let Some(changed) = retry(entry.get()) {
                    accounting.dirty = true;
                    preload_budget -= 1;
                    let chunk = entry.get_mut();
                    if changed {
                        chunk.failures = 0;
                    }
                    chunk.region = RegionId::new(scene, index.coord_of(scene).unwrap_or([0, 0, 0]));
                    chunk.phase = ChunkPhase::Preloading(manager.preload_scene(scene));
                }
            }
        }
    }
    accounting.dirty |= demand.residency_changed;
}

fn auto_migrate_tracked_entities(world: &mut World) {
    if !world.contains_resource::<SceneManager>()
        || !world.contains_resource::<WorldPartitionState>()
        || !world.contains_resource::<WorldPartitionGrid>()
    {
        return;
    }
    let origin = world
        .get_resource::<WorldOriginOffset3d>()
        .copied()
        .unwrap_or_default();
    let tracked: Vec<(
        Entity,
        PartitionTrackedEntity,
        [f64; 3],
        Option<SceneInstanceId>,
    )> = {
        let mut query = world.query::<(
            Entity,
            &PartitionTrackedEntity,
            &GlobalTransform,
            Option<&SceneMember>,
            Option<&OriginExempt>,
        )>();
        query
            .iter(world)
            .filter_map(|(entity, tracked, pose, member, exempt)| {
                let pos = streaming_position(origin, pose.translation(), exempt.is_some());
                pos.into_iter().all(f64::is_finite).then_some((
                    entity,
                    *tracked,
                    pos,
                    member.map(|m| m.0),
                ))
            })
            .collect()
    };
    if tracked.is_empty() {
        return;
    }

    let grid = {
        let mut sources = world.query::<(Entity, &WorldPartitionGridSource)>();
        if let Some((_, source)) = sources.iter(world).min_by_key(|(id, _)| id.to_bits()) {
            WorldPartitionGrid::from(source)
        } else {
            world.resource::<WorldPartitionGrid>().clone()
        }
    };
    let cell_size =
        (grid.cell_size.is_finite() && grid.cell_size > 0.0).then_some(f64::from(grid.cell_size));
    if cell_size.is_none() && grid.cells.iter().all(|cell| cell.bounds.is_none()) {
        return;
    }

    for (entity, policy, pos, current_instance) in tracked {
        if let Some(inst) = current_instance
            && world.resource::<SceneManager>().state(inst) != Some(&SceneLoadState::Ready)
        {
            continue;
        }
        let current_region =
            current_instance.and_then(|inst| world.resource::<SceneManager>().region(inst));
        let target_region = resolve_region_at_position(&grid, cell_size, pos);
        if target_region == current_region && current_instance.is_some() {
            continue;
        }
        if let Some(dest_region) = target_region {
            let dest_instance = world
                .resource::<WorldPartitionState>()
                .instance_for_region(dest_region)
                .filter(|&inst| {
                    world.resource::<SceneManager>().state(inst) == Some(&SceneLoadState::Ready)
                });
            if let Some(dest) = dest_instance {
                if current_instance != Some(dest) {
                    let _ = SceneManager::migrate_entity_ownership(
                        world,
                        entity,
                        MigrationTarget::Scene(dest),
                    );
                }
                continue;
            }
        }
        if policy.fallback_to_persistent_world && current_instance.is_some() {
            let _ = SceneManager::migrate_entity_ownership(
                world,
                entity,
                MigrationTarget::PersistentWorld,
            );
        }
    }
}

fn resolve_region_at_position(
    grid: &WorldPartitionGrid,
    cell_size: Option<f64>,
    pos: [f64; 3],
) -> Option<RegionId> {
    let coord = cell_size.map(|size| {
        [
            (pos[0] / size).floor() as i32,
            (pos[1] / size).floor() as i32,
            (pos[2] / size).floor() as i32,
        ]
    });
    let mut best: Option<(i32, bool, RegionId)> = None;
    for cell in &grid.cells {
        let (matches, has_bounds) = match cell.bounds {
            Some(bounds) => {
                let min = bounds.min();
                let max = bounds.max();
                ((0..3).all(|i| pos[i] >= min[i] && pos[i] <= max[i]), true)
            }
            None => (coord == Some(cell.coord), false),
        };
        if !matches {
            continue;
        }
        let region = RegionId::new(cell.scene, cell.coord);
        let better = match best {
            None => true,
            Some((best_priority, best_bounds, best_region)) => {
                cell.priority > best_priority
                    || (cell.priority == best_priority && has_bounds && !best_bounds)
                    || (cell.priority == best_priority
                        && has_bounds == best_bounds
                        && region < best_region)
            }
        };
        if better {
            best = Some((cell.priority, has_bounds, region));
        }
    }
    best.map(|(_, _, region)| region)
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
            frame,
            ..
        } = &mut *state;
        accounting.sync(world, chunks);
        let Some(&PartitionResidencyBudget(policy)) =
            world.get_resource::<PartitionResidencyBudget>()
        else {
            return Ok(());
        };
        let frame = *frame;
        let server = world.resource::<AssetServer>();
        let assets = world.resource::<Assets<SceneAsset>>();
        for &scene in chunks.keys() {
            cache.revisions.entry(scene).or_default();
        }
        cache.revisions.retain(|&scene, revision| {
            let key = AssetProductRef::primary(scene);
            let Some(handle) = server.get_product_handle::<SceneAsset>(key) else {
                cache.tracker.remove(key);
                return false;
            };
            let Some(asset) = assets.get(handle) else {
                cache.tracker.remove(key);
                // A cancelled preload may still publish a shared in-flight load.
                return world
                    .resource::<AssetStates>()
                    .state(handle.id())
                    .is_some_and(|state| {
                        matches!(state.load_state(), nara_asset::LoadState::Loading)
                    });
            };
            let current = assets.slot_revision(handle);
            let desired = demand.desired.contains_key(&scene);
            let pinned = desired || server.leases().is_leased(key);
            if pinned || *revision != Some(current) {
                cache.tracker.touch(key, frame, asset.bytes().len(), pinned);
                *revision = Some(current);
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

fn streaming_position(origin: WorldOriginOffset3d, local: Vec3, exempt: bool) -> [f64; 3] {
    if exempt {
        local.as_dvec3().to_array()
    } else {
        origin.local_to_world_f64(local)
    }
}

fn overlaps_volume(
    sources: &[Source],
    volume: &StreamingVolume3d,
    pose: &GlobalTransform,
    center: [f64; 3],
    margin: f64,
) -> bool {
    if !pose.affine().is_finite() {
        return false;
    }
    let inverse = Mat3::from(pose.affine().matrix3).as_dmat3().inverse();
    inverse.is_finite()
        && sources.iter().any(|source| {
            let position = source.position;
            let local = inverse.x_axis * (position[0] - center[0])
                + inverse.y_axis * (position[1] - center[1])
                + inverse.z_axis * (position[2] - center[2]);
            match volume.shape {
                StreamingVolumeShape3d::Sphere { radius } => {
                    let radius = f64::from(radius);
                    radius.is_finite()
                        && radius >= 0.0
                        && local.length_squared() <= (radius + margin).powi(2)
                }
                StreamingVolumeShape3d::Box { bounds } => {
                    distance_to_box2(
                        local.to_array(),
                        bounds.min().to_array().map(f64::from),
                        bounds.max().to_array().map(f64::from),
                    ) <= margin * margin
                }
            }
        })
}

fn distance_to_box2(point: [f64; 3], min: [f64; 3], max: [f64; 3]) -> f64 {
    (0..3)
        .map(|i| (min[i] - point[i]).max(point[i] - max[i]).max(0.0).powi(2))
        .sum()
}

#[cfg(test)]
mod tests;
