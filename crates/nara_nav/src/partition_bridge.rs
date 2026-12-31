//! Optional `scene-runtime` partition lifecycle bridges for 2D grid navigation and 3D tiled
//! navigation meshes.
//!
//! Subscribes to [`nara_scene::SceneChunkLifecycleEvent`] and participates in
//! [`nara_scene::SceneActivationGate`] during `CoreStage::TaskUpdate` (working identically under
//! display `App::update` and deterministic `App::step_fixed`):
//! - Mounts navigation tiles/chunks on `PrePublish` and acknowledges readiness before `Ready`.
//! - Releases pre-mounted tiles/chunks cleanly if activation is `Cancelled` or `Failed`.
//! - Unmounts tiles/chunks on `Retiring` strictly BEFORE static colliders despawn, verifying
//!   current `(instance, generation)` ownership so stale retirements never evict a newer visit at
//!   the same [`nara_scene::RegionId`].

#[cfg(any(feature = "2d", feature = "3d"))]
use std::collections::BTreeMap;
use std::collections::BTreeSet;

#[cfg(any(feature = "2d", feature = "3d"))]
use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RollbackCompatibility,
};
#[cfg(any(feature = "2d", feature = "3d"))]
use nara_ecs::{IntoScheduleConfigs, MessageCursor, Messages, Mut, Resource, World};
#[cfg(any(feature = "2d", feature = "3d"))]
use nara_scene::{
    RegionId, SCENE_PLUGIN_ID, SceneActivationGate, SceneActivationKey, SceneChunkLifecycleEvent,
    SceneInstanceId, SceneUpdateSet, spatial::SpatialTaskSet,
};

#[cfg(feature = "2d")]
use crate::{GridNav2d, NavChunkCoord2d, PartitionedGridNav2d};
#[cfg(feature = "3d")]
use crate::{NavMeshTile3d, NavTileCoord, TiledNavMesh3d};

use crate::runtime::Retirement;
use nara_scene::SceneChunkLifecyclePhase as Phase;
type Key = SceneActivationKey;
type Event = SceneChunkLifecycleEvent;
fn key(e: &Event) -> Key {
    Key::new(e.region, e.instance, e.generation)
}

#[derive(Default)]
struct Ledger<C> {
    regions: BTreeMap<RegionId, (Key, BTreeSet<C>)>,
    coords: BTreeMap<C, Key>,
}
impl<C: Copy + Ord> Ledger<C> {
    fn remove(&mut self, coord: C) {
        if let Some(old) = self.coords.remove(&coord) {
            let (_, coords) = self.regions.get_mut(&old.region).expect("paired ownership");
            coords.remove(&coord);
            if coords.is_empty() {
                self.regions.remove(&old.region);
            }
        }
    }
    fn publish(&mut self, key: Key, coords: BTreeSet<C>) -> usize {
        let mut removed = 0;
        if let Some((_, old)) = self.regions.remove(&key.region) {
            for c in old {
                self.coords.remove(&c);
                removed += usize::from(!coords.contains(&c));
            }
        }
        if !coords.is_empty() {
            for &c in &coords {
                self.remove(c);
                self.coords.insert(c, key);
            }
            self.regions.insert(key.region, (key, coords));
        }
        removed
    }
}

#[derive(Default)]
struct Activations<C> {
    regions: BTreeMap<RegionId, u64>,
    latest: BTreeMap<RegionId, u64>,
    // Remember terminal visits if their PrePublish was delayed across reader batches.
    cancelled: BTreeSet<Key>,
    waiting: Vec<(Event, bool)>,
    cursor: MessageCursor<Event>,
    ledger: Ledger<C>,
    pending: Option<(Key, Option<u64>, BTreeSet<C>)>,
    mounted: u64,
    unmounted: u64,
    stale_retire_ignored: u64,
    released_on_abort: u64,
}
impl<C: Copy + Ord> Activations<C> {
    fn cancel(&mut self, k: Key) {
        if self.latest.get(&k.region).is_none_or(|&g| g < k.generation) {
            self.cancelled.insert(k);
        }
    }
    fn owner(&mut self, key: Key) -> hodox::TileOwner {
        let id = self.regions.len() as u64 + 1;
        hodox::TileOwner {
            region: *self.regions.entry(key.region).or_insert(id),
            instance: key.instance.raw(),
            generation: key.generation,
        }
    }
}

// A missing barrier is only an immediate publication for an independent event.
// A gate may already have been cancelled by the manager before this reader runs.
enum Decision {
    Ignore,
    Prepare,
    Immediate,
}
fn decision(world: &World, k: Key, was_gated: bool) -> Decision {
    let gate = world.resource::<SceneActivationGate>();
    if gate.is_aborted(k) {
        return Decision::Ignore;
    }
    if gate.is_publish_pending(k) {
        return Decision::Prepare;
    }
    if was_gated {
        return Decision::Ignore;
    }
    Decision::Immediate
}

trait Bridge: Resource<Mutability = nara_ecs::bevy_ecs::component::Mutable> + Sized {
    type Coord: Copy + Ord;
    const PARTICIPANT: &'static str;
    fn flow(&mut self) -> &mut Activations<Self::Coord>;
    fn begin_tick(&mut self, world: &mut World, tick: u64);
    fn prepare(
        &mut self,
        world: &mut World,
        k: Key,
        owner: hodox::TileOwner,
        old: Vec<(Self::Coord, hodox::TileOwner)>,
    ) -> Result<BTreeSet<Self::Coord>, String>;
    fn decide(&mut self, world: &mut World, accept: bool) -> bool;
    fn retire(&mut self, world: &mut World, c: Self::Coord, owner: hodox::TileOwner) -> Retirement;

    fn finish(&mut self, world: &mut World, k: Key, accept: bool) -> bool {
        if self.flow().pending.as_ref().is_none_or(|(p, _, _)| *p != k) {
            return true;
        }
        if !self.decide(world, accept) {
            return false;
        }
        let flow = self.flow();
        let (_, _, coords) = flow.pending.take().expect("resolved activation");
        if accept {
            flow.latest.insert(k.region, k.generation);
            flow.cancelled
                .retain(|key| key.region != k.region || key.generation > k.generation);
            flow.mounted += coords.len() as u64;
            flow.unmounted += flow.ledger.publish(k, coords) as u64;
        } else {
            flow.released_on_abort += coords.len() as u64;
        }
        true
    }
    fn release(&mut self, world: &mut World, k: Key, abort: bool) -> bool {
        let Some((_, coords)) = self
            .flow()
            .ledger
            .regions
            .get(&k.region)
            .filter(|(owner, _)| *owner == k)
        else {
            if !abort {
                self.flow().stale_retire_ignored += 1;
            }
            return true;
        };
        let coords = coords.clone();
        let owner = self.flow().owner(k);
        for c in coords {
            match self.retire(world, c, owner) {
                Retirement::Failed => return false,
                Retirement::StaleOwner => self.flow().stale_retire_ignored += 1,
                Retirement::Retired if abort => self.flow().released_on_abort += 1,
                Retirement::Retired => self.flow().unmounted += 1,
            }
            self.flow().ledger.remove(c);
        }
        true
    }
    fn drive(&mut self, world: &mut World) {
        let Some(messages) = world.get_resource::<Messages<Event>>() else {
            return;
        };
        let flow = self.flow();
        let mut events = std::mem::take(&mut flow.waiting);
        events.extend(flow.cursor.read(messages).map(|&e| (e, false)));
        let cancellations = world
            .resource_mut::<SceneActivationGate>()
            .take_cancelled_publish_attempts(Self::PARTICIPANT);
        let gate = world.resource::<SceneActivationGate>();
        let mut retries = BTreeSet::new();
        for (k, attempt) in cancellations {
            if gate
                .publish_attempt(k)
                .is_some_and(|current| current > attempt)
            {
                retries.insert(k);
            } else {
                flow.cancel(k);
            }
        }
        for &k in &retries {
            // Replace stale queued work and ensure a new ACK even without another event.
            events.retain(|(event, _)| {
                key(event) != k || matches!(event.phase, Phase::Retiring | Phase::Unloaded)
            });
            events.push((
                Event {
                    region: k.region,
                    instance: k.instance,
                    generation: k.generation,
                    phase: Phase::PrePublish,
                },
                true,
            ));
            flow.cancelled.remove(&k);
        }
        if events.is_empty() && flow.pending.is_none() {
            return;
        }
        let terminal = events
            .iter()
            .filter(|(e, _)| {
                matches!(
                    e.phase,
                    Phase::Cancelled | Phase::Failed | Phase::Unloaded | Phase::Retiring
                )
            })
            .map(|(e, _)| key(e))
            .collect::<BTreeSet<_>>();
        for &k in &terminal {
            flow.cancel(k);
            let mut gate = world.resource_mut::<SceneActivationGate>();
            if gate.is_publish_pending(k) {
                gate.abort(k);
            }
        }
        let _fp = hodox::verim::fp_guard::DeterministicFpGuard::enter();
        if let Some(tick) = world
            .get_resource::<nara_app::FixedTime>()
            .map(|t| t.tick())
        {
            self.begin_tick(world, tick);
        }
        if let Some(&(k, attempt, _)) = self.flow().pending.as_ref() {
            let gate = world.resource::<SceneActivationGate>();
            let ready = events
                .iter()
                .any(|(e, _)| key(e) == k && e.phase == Phase::Ready);
            // Keep recognizing the old stage if releasing it had to be retried on another tick.
            let superseded = gate
                .publish_attempt(k)
                .is_some_and(|active| Some(active) != attempt);
            if superseded
                || terminal.contains(&k)
                || gate.is_aborted(k)
                || (!gate.is_publish_pending(k) && !ready)
            {
                if !superseded {
                    self.flow().cancel(k);
                }
                if !self.finish(world, k, false) {
                    self.flow().waiting = events;
                    return;
                }
            }
        }
        for (event, gated) in events {
            let k = key(&event);
            match event.phase {
                Phase::PrePublish => {
                    if self
                        .flow()
                        .pending
                        .as_ref()
                        .is_some_and(|(p, _, _)| *p == k)
                    {
                        continue;
                    }
                    let mode = decision(world, k, gated);
                    if matches!(mode, Decision::Ignore) {
                        self.flow().cancel(k);
                        continue;
                    }
                    let flow = self.flow();
                    // A cancellation drained on an earlier tick only rules out late,
                    // ungated events. A new live barrier owns its own acknowledgement.
                    let attempt = world.resource::<SceneActivationGate>().publish_attempt(k);
                    if attempt.is_some() {
                        flow.cancelled.remove(&k);
                    }
                    if flow.cancelled.contains(&k)
                        || flow
                            .latest
                            .get(&k.region)
                            .is_some_and(|&g| g >= k.generation)
                    {
                        if matches!(mode, Decision::Prepare) {
                            let mut gate = world.resource_mut::<SceneActivationGate>();
                            if let Some(attempt) = attempt {
                                gate.abort_attempt(k, attempt);
                            } else {
                                gate.abort(k);
                            }
                        }
                        continue;
                    }
                    if flow.pending.is_some() {
                        flow.waiting
                            .push((event, matches!(mode, Decision::Prepare)));
                        continue;
                    }
                    let owner = flow.owner(k);
                    let mut old = Vec::new();
                    if let Some((prior, coords)) = flow.ledger.regions.get(&k.region).cloned() {
                        let old_owner = flow.owner(prior);
                        old.extend(coords.into_iter().map(|c| (c, old_owner)));
                    }
                    match self.prepare(world, k, owner, old) {
                        Ok(coords) => {
                            self.flow().pending = Some((k, attempt, coords));
                            if matches!(mode, Decision::Prepare) {
                                let mut gate = world.resource_mut::<SceneActivationGate>();
                                if let Some(attempt) = attempt {
                                    gate.ack_publish_attempt(k, attempt, Self::PARTICIPANT);
                                } else {
                                    gate.ack_publish(k, Self::PARTICIPANT);
                                }
                            } else if !self.finish(world, k, true) {
                                self.flow().waiting.push((
                                    Event {
                                        phase: Phase::Ready,
                                        ..event
                                    },
                                    false,
                                ));
                            }
                        }
                        Err(_) => {
                            let mut gate = world.resource_mut::<SceneActivationGate>();
                            if let Some(attempt) = attempt {
                                gate.abort_attempt(k, attempt);
                            } else {
                                gate.abort(k);
                            }
                        }
                    }
                }
                Phase::Ready => {
                    if !terminal.contains(&k)
                        && !world.resource::<SceneActivationGate>().is_aborted(k)
                        && !self.finish(world, k, true)
                    {
                        self.flow().waiting.push((event, false));
                    }
                }
                Phase::Cancelled | Phase::Failed | Phase::Retiring | Phase::Unloaded => {
                    let retiring = event.phase == Phase::Retiring;
                    if self.flow().pending.is_some() || !self.release(world, k, !retiring) {
                        self.flow().waiting.push((event, false));
                    } else if retiring {
                        world
                            .resource_mut::<SceneActivationGate>()
                            .ack_retire(k, Self::PARTICIPANT);
                    }
                }
            }
        }
    }
}
fn drive<B: Bridge>(world: &mut World) {
    if world.contains_resource::<B>() {
        world.resource_scope(|world, mut state: Mut<B>| state.drive(world));
    }
}

#[cfg(feature = "2d")]
fn chunk_product(
    grid: &GridNav2d,
    coord: hodox::identity::TileCoord,
    origin: hodox::verim::DVec2,
) -> Result<hodox_cook::TileBakeResult2d, String> {
    use hodox::identity::{AgentProfile, WallClearanceConvention};
    use hodox_cook::{TileGridSpec, TilemapMeshMode};
    let profile = AgentProfile::humanoid_default();
    let clearance = WallClearanceConvention::ErodedAgentCenter;
    let mode = TilemapMeshMode::GreedyRectMerged;
    let hodox_grid::GridProjection::Orthogonal { cell_size, .. } = grid.projection() else {
        return Err("partition tiles require orthogonal cells".into());
    };
    let w = f64::from(grid.width());
    let h = f64::from(grid.height());
    if w * cell_size.x == h * cell_size.y {
        let spec = TileGridSpec::new(origin.to_array(), w * cell_size.x);
        return grid
            .compile_nav_tile(u32::MAX, coord, spec, mode, profile, clearance)
            .map_err(|e| e.to_string());
    }
    // Hodox tiles are square. For rectangular chunks cook on an integer
    // lattice with the same cell slots. Reconcile witnesses in that lattice
    // and apply the same affine transform to both runtime seam endpoints.
    let map = grid
        .area_map(u32::MAX, profile, clearance)
        .map_err(|e| e.to_string())?;
    let chunk = hodox_cook::TilemapChunk2d {
        coord,
        width: map.width,
        height: map.height,
        cell_size: [h, w],
        layer_id: 0,
        cells: map.cells,
        area_costs: map.area_costs,
        profile,
        wall_clearance: clearance,
    };
    hodox_cook::compile_tilemap_2d_tile(&chunk, TileGridSpec::origin_zero(w * h), mode)
        .map_err(|e| format!("{e:?}"))
}

#[cfg(feature = "2d")]
fn owned_tile(
    product: &hodox_cook::TileBakeResult2d,
    grid: &GridNav2d,
    origin: hodox::verim::DVec2,
    owner: hodox::TileOwner,
) -> Result<Option<hodox::TilePackage2d>, String> {
    let Some(tile) = &product.tile else {
        return Ok(None);
    };
    let hodox_grid::GridProjection::Orthogonal { cell_size, .. } = grid.projection() else {
        return Err("partition tiles require orthogonal cells".into());
    };
    let w = f64::from(grid.width());
    let h = f64::from(grid.height());
    let vertices: Vec<_> = tile
        .vertices
        .iter()
        .map(|&[x, y]| {
            if w * cell_size.x == h * cell_size.y {
                hodox::verim::DVec2::new(x, y)
            } else {
                hodox::verim::DVec2::new(
                    origin.x + (x / h) * cell_size.x,
                    origin.y + (y / w) * cell_size.y,
                )
            }
        })
        .collect();
    let nav = hodox::NavTile2d::new_with_costs(
        vertices,
        tile.triangles.clone(),
        tile.areas.clone(),
        tile.area_costs,
        product.profile,
        product.wall_clearance,
    )
    .map_err(|e| format!("{e:?}"))?
    .with_surface_ids(Some(tile.sheets.clone()), Some(tile.logical_faces.clone()))
    .map_err(|e| format!("{e:?}"))?;
    Ok(Some(hodox::TilePackage2d::from(nav).with_owner(owner)))
}

// ---------------------------------------------------------------------------
// 2D Partition Navigation Bridge
// ---------------------------------------------------------------------------

#[cfg(feature = "2d")]
const PARTICIPANT_2D: &str = "nara.nav.partition-bridge-2d";

#[cfg(feature = "2d")]
pub type Nav2dChunkBuilder =
    Box<dyn Fn(&World, RegionId) -> Result<Option<GridNav2d>, String> + Send + Sync>;

#[cfg(feature = "2d")]
pub type Nav2dRegionMapper = Box<dyn Fn(RegionId) -> NavChunkCoord2d + Send + Sync>;

/// Supplies 2D chunk grids mounted into [`PartitionedGridNav2d`] on `PrePublish`.
#[cfg(feature = "2d")]
#[derive(Resource)]
pub struct PartitionNav2dProvider {
    prebuilt: BTreeMap<RegionId, GridNav2d>,
    builder: Option<Nav2dChunkBuilder>,
    mapper: Nav2dRegionMapper,
    auto_mount_open_chunks: bool,
}

#[cfg(feature = "2d")]
impl Default for PartitionNav2dProvider {
    fn default() -> Self {
        Self {
            prebuilt: BTreeMap::new(),
            builder: None,
            mapper: Box::new(|region| NavChunkCoord2d::new(region.x, region.y)),
            auto_mount_open_chunks: true,
        }
    }
}

#[cfg(feature = "2d")]
impl PartitionNav2dProvider {
    /// Registers a one-shot prebuilt grid for `region`.
    pub fn register_chunk(&mut self, region: RegionId, grid: GridNav2d) {
        self.prebuilt.insert(region, grid);
    }

    /// Registers a reusable chunk builder invoked on every `PrePublish` (including reloads).
    pub fn set_builder(
        &mut self,
        builder: impl Fn(&World, RegionId) -> Result<Option<GridNav2d>, String> + Send + Sync + 'static,
    ) {
        self.builder = Some(Box::new(builder));
    }

    /// Overrides how a 3D [`RegionId`] maps to a [`NavChunkCoord2d`].
    pub fn set_region_mapper(
        &mut self,
        mapper: impl Fn(RegionId) -> NavChunkCoord2d + Send + Sync + 'static,
    ) {
        self.mapper = Box::new(mapper);
    }

    /// Controls whether regions without a prebuilt grid or builder mount an open chunk.
    pub fn set_auto_mount_open_chunks(&mut self, enabled: bool) {
        self.auto_mount_open_chunks = enabled;
    }
}

/// Live ownership state and diagnostics for [`PartitionNav2dBridgePlugin`].
#[cfg(feature = "2d")]
#[derive(Default, Resource)]
pub struct PartitionNav2dBridgeState {
    activations: Activations<NavChunkCoord2d>,
    products: BTreeMap<NavChunkCoord2d, hodox_cook::TileBakeResult2d>,
    pending_product: Option<hodox_cook::TileBakeResult2d>,
    runtime: crate::runtime::Runtime<hodox::verim::DVec2>,
}

#[cfg(feature = "2d")]
impl PartitionNav2dBridgeState {
    pub fn publications(&self) -> &std::collections::VecDeque<crate::NavPublication> {
        &self.runtime.history.log
    }
    /// Committed walkable products. Fully blocked residents have no surface.
    pub fn view(&self) -> hodox::NavView2d {
        self.runtime.world.view()
    }

    #[must_use]
    pub fn owner_of_region(&self, region: RegionId) -> Option<(SceneInstanceId, u64)> {
        self.activations
            .ledger
            .regions
            .get(&region)
            .map(|(k, _)| (k.instance, k.generation))
    }

    #[must_use]
    pub fn owner_of_coord(
        &self,
        coord: NavChunkCoord2d,
    ) -> Option<(RegionId, SceneInstanceId, u64)> {
        self.activations
            .ledger
            .coords
            .get(&coord)
            .map(|k| (k.region, k.instance, k.generation))
    }

    #[must_use]
    pub const fn mounted_count(&self) -> u64 {
        self.activations.mounted
    }

    #[must_use]
    pub const fn unmounted_count(&self) -> u64 {
        self.activations.unmounted
    }

    #[must_use]
    pub const fn stale_retire_ignored(&self) -> u64 {
        self.activations.stale_retire_ignored
    }

    #[must_use]
    pub const fn released_on_abort(&self) -> u64 {
        self.activations.released_on_abort
    }
}

/// Bridges [`nara_scene::SceneChunkLifecycleEvent`] and [`nara_scene::SceneActivationGate`] to
/// [`PartitionedGridNav2d`].
#[cfg(feature = "2d")]
#[derive(Clone, Copy, Debug, Default)]
pub struct PartitionNav2dBridgePlugin;

#[cfg(feature = "2d")]
impl Plugin for PartitionNav2dBridgePlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(
            PluginId::new(PARTICIPANT_2D),
            PluginCategory::Runtime,
        )
        .with_rollback_compatibility(RollbackCompatibility::Incompatible {
            reason: "Partition navigation mounting follows asynchronous region lifecycle events",
        })
        .requires_plugins(&[SCENE_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<PartitionNav2dProvider>()?
            .init_resource::<PartitionNav2dBridgeState>()?
            .add_systems(
                CoreStage::TaskUpdate,
                drive::<PartitionNav2dBridgeState>
                    .after(SceneUpdateSet)
                    .before(SpatialTaskSet::Partition),
            )?;
        app.world_mut()?
            .resource_mut::<SceneActivationGate>()
            .register_lifecycle_reader(PARTICIPANT_2D);
        Ok(())
    }
}

#[cfg(feature = "2d")]
impl Bridge for PartitionNav2dBridgeState {
    type Coord = NavChunkCoord2d;
    const PARTICIPANT: &'static str = PARTICIPANT_2D;
    fn flow(&mut self) -> &mut Activations<Self::Coord> {
        &mut self.activations
    }
    fn begin_tick(&mut self, _: &mut World, tick: u64) {
        self.runtime.history.tick = self.runtime.history.tick.max(tick);
    }
    fn prepare(
        &mut self,
        world: &mut World,
        k: Key,
        owner: hodox::TileOwner,
        old: Vec<(Self::Coord, hodox::TileOwner)>,
    ) -> Result<BTreeSet<Self::Coord>, String> {
        if !world.contains_resource::<PartitionedGridNav2d>() {
            return if old.is_empty() {
                Ok(BTreeSet::new())
            } else {
                Err("missing grid".into())
            };
        }
        let prepared = world.resource_scope(
            |world, mut provider: Mut<PartitionNav2dProvider>| -> Result<_, String> {
                let coord = (provider.mapper)(k.region);
                let grid = if let Some(prebuilt) = provider.prebuilt.remove(&k.region) {
                    Some(prebuilt)
                } else if let Some(builder) = &provider.builder {
                    builder(world, k.region)?
                } else {
                    None
                };
                let nav = world.resource::<PartitionedGridNav2d>();

                let grid = match grid {
                    Some(grid) => grid,
                    None if provider.auto_mount_open_chunks => GridNav2d::with_projection(
                        nav.chunk_width(),
                        nav.chunk_height(),
                        nav.topology(),
                        nav.chunk_projection(coord),
                    )
                    .map_err(|e| e.to_string())?,
                    None => return Ok(None),
                };
                nav.validate_mount(coord, &grid)
                    .map_err(|e| e.to_string())?;
                let id = hodox::identity::TileCoord(coord.x, coord.y);
                let hodox_grid::GridProjection::Orthogonal { origin, .. } = nav.projection() else {
                    return Err("partition tiles require orthogonal cells".into());
                };
                let product = chunk_product(&grid, id, origin)?;
                let package = owned_tile(&product, &grid, origin, owner)?;
                Ok(Some((coord, grid, product, package)))
            },
        )?;
        let mut tx = self.runtime.tx();
        let mut retiring = BTreeSet::new();
        for (coord, previous) in old {
            if prepared.as_ref().is_none_or(|p| p.0 != coord) {
                retiring.insert(coord);
                if self.products.get(&coord).is_some_and(|p| p.tile.is_some()) {
                    tx.retire_tile(hodox::identity::TileCoord(coord.x, coord.y), previous);
                }
            }
        }
        let mut coords = BTreeSet::new();
        let mut staged = None;
        let mut mounted = None;
        let mut pending = None;
        if let Some((coord, grid, product, package)) = prepared {
            coords.insert(coord);
            let id = product.coord;
            if let Some(package) = package {
                tx.mount_tile(id, package);
                mounted = Some(id);
                // Reconciliation accepts a contiguous slice of owned bakes.
                // Lend it the neighbors without cloning their geometry, then
                // restore the directory before propagating any seam error.
                let mut neighborhood = Vec::with_capacity(5);
                neighborhood.push(product);
                for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                    let (Some(x), Some(y)) = (coord.x.checked_add(dx), coord.y.checked_add(dy))
                    else {
                        continue;
                    };
                    let neighbor = NavChunkCoord2d::new(x, y);
                    if !retiring.contains(&neighbor)
                        && let Some(p) = self.products.remove(&neighbor)
                    {
                        neighborhood.push(p);
                    }
                }
                let seams = hodox_cook::reconcile_tilemap_seams_2d(&neighborhood);
                for neighbor in neighborhood.drain(1..) {
                    self.products.insert(
                        NavChunkCoord2d::new(neighbor.coord.0, neighbor.coord.1),
                        neighbor,
                    );
                }
                for seam in seams.map_err(|e| format!("{e:?}"))?.values() {
                    tx.register_seam(seam.to_binding());
                }
                pending = neighborhood.pop();
            } else {
                tx.unmount_tile(id);
                pending = Some(product);
            }
            staged = Some((coord, grid));
        }
        self.runtime
            .stage(tx, mounted.into_iter(), owner)
            .map_err(|e| format!("{e:?}"))?;
        self.pending_product = pending;
        world.resource_mut::<PartitionedGridNav2d>().staged = staged;
        Ok(coords)
    }
    fn decide(&mut self, world: &mut World, accept: bool) -> bool {
        if self.runtime.world.provisional_token().is_none() {
            return true;
        }
        let Some(mut nav) = world.get_resource_mut::<PartitionedGridNav2d>() else {
            return false;
        };
        let (k, _, coords) = self.activations.pending.as_ref().unwrap();
        if accept
            && !coords.is_empty()
            && nav.staged.as_ref().is_none_or(|(c, _)| !coords.contains(c))
        {
            return false;
        }
        if self.runtime.decide(accept).is_err() {
            return false;
        }
        let staged = nav.staged.take();
        let product = self.pending_product.take();
        if accept {
            if let Some((prior, old)) = self.activations.ledger.regions.get(&k.region) {
                for &coord in old.difference(coords) {
                    self.products.remove(&coord);
                    nav.unmount_owned(coord, *prior);
                }
            }
            if let Some((coord, grid)) = staged {
                self.products
                    .insert(coord, product.expect("paired staged product"));
                nav.mount_owned(coord, grid, *k);
            }
        }
        true
    }
    fn retire(&mut self, world: &mut World, c: Self::Coord, owner: hodox::TileOwner) -> Retirement {
        let Some(mut nav) = world.get_resource_mut::<PartitionedGridNav2d>() else {
            return Retirement::Failed;
        };
        let result = if self.products.get(&c).is_some_and(|p| p.tile.is_none()) {
            Retirement::Retired
        } else {
            self.runtime
                .retire(hodox::identity::TileCoord(c.x, c.y), owner)
        };
        if result == Retirement::Retired {
            self.products.remove(&c);
            let key = self.activations.ledger.coords[&c];
            if !nav.unmount_owned(c, key) {
                return Retirement::StaleOwner;
            }
        }
        result
    }
}

// ---------------------------------------------------------------------------
// 3D Partition Navigation Bridge
// ---------------------------------------------------------------------------

#[cfg(feature = "3d")]
const PARTICIPANT_3D: &str = "nara.nav.partition-bridge-3d";

#[cfg(feature = "3d")]
pub type Nav3dTileBuilder = Box<
    dyn Fn(&World, RegionId) -> Result<Vec<(NavTileCoord, NavMeshTile3d)>, String> + Send + Sync,
>;

/// Supplies 3D navigation tiles mounted into [`TiledNavMesh3d`] on `PrePublish`.
#[cfg(feature = "3d")]
#[derive(Default, Resource)]
pub struct PartitionNav3dProvider {
    prebuilt: BTreeMap<RegionId, Vec<(NavTileCoord, NavMeshTile3d)>>,
    builder: Option<Nav3dTileBuilder>,
}

#[cfg(feature = "3d")]
impl PartitionNav3dProvider {
    /// Registers one-shot prebuilt navigation tiles for `region`.
    pub fn register_tiles(&mut self, region: RegionId, tiles: Vec<(NavTileCoord, NavMeshTile3d)>) {
        self.prebuilt.insert(region, tiles);
    }

    /// Registers a reusable tile builder invoked on every `PrePublish` (including reloads).
    pub fn set_builder(
        &mut self,
        builder: impl Fn(&World, RegionId) -> Result<Vec<(NavTileCoord, NavMeshTile3d)>, String>
        + Send
        + Sync
        + 'static,
    ) {
        self.builder = Some(Box::new(builder));
    }
}

/// Live ownership state and diagnostics for [`PartitionNav3dBridgePlugin`].
#[cfg(feature = "3d")]
#[derive(Default, Resource)]
pub struct PartitionNav3dBridgeState {
    activations: Activations<NavTileCoord>,
    staged: Option<hodox::TileOwner>,
}

#[cfg(feature = "3d")]
impl PartitionNav3dBridgeState {
    #[must_use]
    pub fn owner_of_region(&self, region: RegionId) -> Option<(SceneInstanceId, u64)> {
        self.activations
            .ledger
            .regions
            .get(&region)
            .map(|(k, _)| (k.instance, k.generation))
    }

    #[must_use]
    pub fn owner_of_tile(&self, coord: NavTileCoord) -> Option<(RegionId, SceneInstanceId, u64)> {
        self.activations
            .ledger
            .coords
            .get(&coord)
            .map(|k| (k.region, k.instance, k.generation))
    }

    #[must_use]
    pub const fn mounted_tiles(&self) -> u64 {
        self.activations.mounted
    }

    #[must_use]
    pub const fn unmounted_tiles(&self) -> u64 {
        self.activations.unmounted
    }

    #[must_use]
    pub const fn stale_retire_ignored(&self) -> u64 {
        self.activations.stale_retire_ignored
    }

    #[must_use]
    pub const fn released_on_abort(&self) -> u64 {
        self.activations.released_on_abort
    }
}

/// Bridges [`nara_scene::SceneChunkLifecycleEvent`] and [`nara_scene::SceneActivationGate`] to
/// [`TiledNavMesh3d`].
#[cfg(feature = "3d")]
#[derive(Clone, Copy, Debug, Default)]
pub struct PartitionNav3dBridgePlugin;

#[cfg(feature = "3d")]
impl Plugin for PartitionNav3dBridgePlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(
            PluginId::new(PARTICIPANT_3D),
            PluginCategory::Runtime,
        )
        .with_rollback_compatibility(RollbackCompatibility::Incompatible {
            reason: "Partition navigation tile mounting follows asynchronous region lifecycle events",
        })
        .requires_plugins(&[SCENE_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<PartitionNav3dProvider>()?
            .init_resource::<PartitionNav3dBridgeState>()?
            .add_systems(
                CoreStage::TaskUpdate,
                drive::<PartitionNav3dBridgeState>
                    .after(SceneUpdateSet)
                    .before(SpatialTaskSet::Partition),
            )?;
        app.world_mut()?
            .resource_mut::<SceneActivationGate>()
            .register_lifecycle_reader(PARTICIPANT_3D);
        Ok(())
    }
}

#[cfg(feature = "3d")]
impl Bridge for PartitionNav3dBridgeState {
    type Coord = NavTileCoord;
    const PARTICIPANT: &'static str = PARTICIPANT_3D;
    fn flow(&mut self) -> &mut Activations<Self::Coord> {
        &mut self.activations
    }
    fn begin_tick(&mut self, world: &mut World, tick: u64) {
        if let Some(mut target) = world.get_resource_mut::<TiledNavMesh3d>() {
            target.runtime.history.tick = target.runtime.history.tick.max(tick);
        }
    }
    fn prepare(
        &mut self,
        world: &mut World,
        k: Key,
        owner: hodox::TileOwner,
        old: Vec<(Self::Coord, hodox::TileOwner)>,
    ) -> Result<BTreeSet<Self::Coord>, String> {
        if !world.contains_resource::<TiledNavMesh3d>() {
            return if old.is_empty() {
                Ok(BTreeSet::new())
            } else {
                Err("missing grid".into())
            };
        }
        let tiles = world.resource_scope(|world, mut provider: Mut<PartitionNav3dProvider>| {
            if let Some(tiles) = provider.prebuilt.remove(&k.region) {
                Ok(tiles)
            } else if let Some(builder) = &provider.builder {
                builder(world, k.region)
            } else {
                Ok(Vec::new())
            }
        })?;
        let coords = tiles.iter().map(|(c, _)| *c).collect();
        if !tiles.is_empty() || !old.is_empty() {
            world
                .resource_mut::<TiledNavMesh3d>()
                .prepare_tile_replacement(tiles, owner, old)
                .map_err(|e| format!("{e:?}"))?;
            self.staged = Some(owner);
        }
        Ok(coords)
    }
    fn decide(&mut self, world: &mut World, accept: bool) -> bool {
        if let Some(owner) = self.staged {
            let Some(mut grid) = world.get_resource_mut::<TiledNavMesh3d>() else {
                return false;
            };
            if grid.staged_owner() != Some(owner) || grid.decide_batch(accept).is_err() {
                return false;
            }
            self.staged = None;
        }
        true
    }
    fn retire(&mut self, world: &mut World, c: Self::Coord, owner: hodox::TileOwner) -> Retirement {
        world
            .get_resource_mut::<TiledNavMesh3d>()
            .map_or(Retirement::Failed, |mut nav| nav.retire_slot(c, owner))
    }
}
