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
#[cfg(feature = "3d")]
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
    SceneChunkLifecyclePhase, SceneInstanceId, SceneUpdateSet, spatial::SpatialTaskSet,
};

#[cfg(feature = "2d")]
use crate::{GridNav2d, NavChunkCoord2d, PartitionedGridNav2d};
#[cfg(feature = "3d")]
use crate::{NavMeshTile3d, NavTileCoord, TiledNavMesh3d};

#[derive(Default)]
struct Activations {
    regions: BTreeMap<RegionId, u64>,
    waiting: Vec<SceneChunkLifecycleEvent>,
}
impl Activations {
    fn owner(&mut self, key: SceneActivationKey) -> hodox::TileOwner {
        let id = self.regions.len() as u64 + 1;
        hodox::TileOwner {
            region: *self.regions.entry(key.region).or_insert(id),
            instance: key.instance.raw(),
            generation: key.generation,
        }
    }
}

#[cfg(feature = "2d")]
fn chunk_product(grid: &GridNav2d, origin: glam::Vec2) -> Result<hodox::NavTile2d, String> {
    use hodox::{
        identity::{AgentProfile, WallClearanceConvention},
        verim::DVec2,
    };
    let width = grid.width();
    let height = grid.height();
    let mut vertices = Vec::new();
    let mut triangles = Vec::new();
    let mut areas = Vec::new();
    for y in 0..=height {
        for x in 0..=width {
            vertices.push(
                DVec2::new(origin.x.into(), origin.y.into())
                    + DVec2::new(x.into(), y.into()) * f64::from(grid.cell_size()),
            );
            if x < width && y < height {
                let a = y * (width + 1) + x;
                let b = a + width + 1;
                triangles.extend([[a, a + 1, b + 1], [a, b + 1, b]]);
                let blocked = !grid.is_walkable(crate::GridCell::new(x, y), u32::MAX);
                areas.extend([hodox::filter::NavAreaId::new(u8::from(blocked)).unwrap(); 2]);
            }
        }
    }
    hodox::NavTile2d::new(
        vertices,
        triangles,
        areas,
        AgentProfile::humanoid_default(),
        WallClearanceConvention::ErodedAgentCenter,
    )
    .map_err(|e| format!("{e:?}"))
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
    activations: Activations,
    pending: Option<(SceneActivationKey, Option<NavChunkCoord2d>)>,
    runtime: crate::runtime::Runtime<hodox::verim::DVec2>,
    cursor: MessageCursor<SceneChunkLifecycleEvent>,
    active_owners: BTreeMap<RegionId, (SceneInstanceId, u64, NavChunkCoord2d)>,
    coord_owners: BTreeMap<NavChunkCoord2d, (RegionId, SceneInstanceId, u64)>,
    mounted_count: u64,
    unmounted_count: u64,
    stale_retire_ignored: u64,
    released_on_abort: u64,
}

#[cfg(feature = "2d")]
impl PartitionNav2dBridgeState {
    pub fn publications(&self) -> &std::collections::VecDeque<crate::NavPublication> {
        &self.runtime.history.log
    }
    /// The committed grid products. Area zero denotes an open cell.
    pub fn view(&self) -> hodox::NavView2d {
        self.runtime.world.view()
    }

    #[must_use]
    pub fn owner_of_region(&self, region: RegionId) -> Option<(SceneInstanceId, u64)> {
        self.active_owners
            .get(&region)
            .map(|&(instance, generation, _)| (instance, generation))
    }

    #[must_use]
    pub fn owner_of_coord(
        &self,
        coord: NavChunkCoord2d,
    ) -> Option<(RegionId, SceneInstanceId, u64)> {
        self.coord_owners.get(&coord).copied()
    }

    #[must_use]
    pub const fn mounted_count(&self) -> u64 {
        self.mounted_count
    }

    #[must_use]
    pub const fn unmounted_count(&self) -> u64 {
        self.unmounted_count
    }

    #[must_use]
    pub const fn stale_retire_ignored(&self) -> u64 {
        self.stale_retire_ignored
    }

    #[must_use]
    pub const fn released_on_abort(&self) -> u64 {
        self.released_on_abort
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
                drive_partition_nav_2d_bridge
                    .after(SceneUpdateSet)
                    .before(SpatialTaskSet::Partition),
            )?;
        app.world_mut()?
            .resource_mut::<SceneActivationGate>()
            .register_participant(PARTICIPANT_2D);
        Ok(())
    }
}

#[cfg(feature = "2d")]
fn drive_partition_nav_2d_bridge(world: &mut World) {
    if !world.contains_resource::<Messages<SceneChunkLifecycleEvent>>()
        || !world.contains_resource::<PartitionNav2dBridgeState>()
    {
        return;
    }
    let events: Vec<SceneChunkLifecycleEvent> =
        world.resource_scope(|world, mut state: Mut<PartitionNav2dBridgeState>| {
            let messages = world.resource::<Messages<SceneChunkLifecycleEvent>>();
            let mut events = std::mem::take(&mut state.activations.waiting);
            events.extend(state.cursor.read(messages).copied());
            events
        });
    if events.is_empty() {
        return;
    }

    let _fp = hodox::verim::fp_guard::DeterministicFpGuard::enter();
    if let Some(tick) = world
        .get_resource::<nara_app::FixedTime>()
        .map(|time| time.tick())
        && let Some(mut target) = world.get_resource_mut::<PartitionNav2dBridgeState>()
    {
        target.runtime.history.tick = target.runtime.history.tick.max(tick);
    }
    for event in events {
        let key = SceneActivationKey::new(event.region, event.instance, event.generation);
        let mut state = world.resource_mut::<PartitionNav2dBridgeState>();
        if state.pending.is_some()
            && matches!(
                event.phase,
                SceneChunkLifecyclePhase::PrePublish | SceneChunkLifecyclePhase::Retiring
            )
        {
            state.activations.waiting.push(event);
            continue;
        }
        if matches!(
            event.phase,
            SceneChunkLifecyclePhase::Cancelled | SceneChunkLifecyclePhase::Failed
        ) {
            state
                .activations
                .waiting
                .retain(|e| SceneActivationKey::new(e.region, e.instance, e.generation) != key);
        }
        match event.phase {
            SceneChunkLifecyclePhase::PrePublish => {
                let owner = state.activations.owner(key);
                let mount_result: Result<Option<NavChunkCoord2d>, String> =
                    world.resource_scope(|world, mut provider: Mut<PartitionNav2dProvider>| {
                        if !world.contains_resource::<PartitionedGridNav2d>() {
                            return Ok(None);
                        }
                        let coord = (provider.mapper)(event.region);
                        let grid = if let Some(prebuilt) = provider.prebuilt.remove(&event.region) {
                            Some(prebuilt)
                        } else if let Some(builder) = &provider.builder {
                            builder(world, event.region)?
                        } else {
                            None
                        };
                        world.resource_scope(|world, mut state: Mut<PartitionNav2dBridgeState>| {
                            let mut nav = world.resource_mut::<PartitionedGridNav2d>();
                            let origin = nav.chunk_origin_world(coord);
                            let grid = match grid {
                                Some(grid) => grid,
                                None if provider.auto_mount_open_chunks => GridNav2d::new(
                                    nav.chunk_width(),
                                    nav.chunk_height(),
                                    nav.cell_size(),
                                    origin,
                                )
                                .map_err(|e| e.to_string())?,
                                None => return Ok(None),
                            };
                            if grid.width() != nav.chunk_width()
                                || grid.height() != nav.chunk_height()
                                || (grid.cell_size() - nav.cell_size()).abs()
                                    > f32::EPSILON * nav.cell_size().max(1.)
                            {
                                return Err("incompatible chunk layout".into());
                            }
                            let tile = chunk_product(&grid, origin)?;
                            let id = hodox::identity::TileCoord(coord.x, coord.y);
                            let mut tx = state.runtime.tx();
                            tx.mount_tile_owned(id, std::sync::Arc::new(tile), owner);
                            state
                                .runtime
                                .stage(tx, std::iter::once(id), owner)
                                .map_err(|e| format!("{e:?}"))?;
                            nav.staged = Some((coord, grid));
                            Ok(Some(coord))
                        })
                    });
                match mount_result {
                    Ok(mounted_coord) => {
                        world.resource_mut::<PartitionNav2dBridgeState>().pending =
                            Some((key, mounted_coord));
                        if !world
                            .resource::<SceneActivationGate>()
                            .is_publish_pending(key)
                        {
                            finish_2d(world, key, true);
                        }
                        if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
                            gate.ack_publish(key, PARTICIPANT_2D);
                        }
                    }
                    Err(_) => {
                        if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
                            gate.abort(key);
                        }
                    }
                }
            }
            SceneChunkLifecyclePhase::Cancelled | SceneChunkLifecyclePhase::Failed => {
                if !finish_2d(world, key, false) {
                    unmount_2d_if_owner(world, event, true);
                }
            }
            SceneChunkLifecyclePhase::Retiring => {
                unmount_2d_if_owner(world, event, false);
                if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
                    gate.ack_retire(key, PARTICIPANT_2D);
                }
            }
            SceneChunkLifecyclePhase::Ready => {
                finish_2d(world, key, true);
            }
            SceneChunkLifecyclePhase::Unloaded => {}
        }
    }
}

#[cfg(feature = "2d")]
fn finish_2d(world: &mut World, event: SceneActivationKey, accept: bool) -> bool {
    let mut state = world.resource_mut::<PartitionNav2dBridgeState>();
    if state.pending.as_ref().is_none_or(|(key, _)| *key != event) {
        return false;
    }
    let (_, mounted_coord) = state.pending.take().unwrap();
    if mounted_coord.is_some() {
        if state.runtime.decide(accept).is_err() {
            return false;
        }
        if !accept {
            state.released_on_abort += 1;
        }
        let mut nav = world.resource_mut::<PartitionedGridNav2d>();
        if let Some((coord, grid)) = nav.staged.take()
            && accept
        {
            nav.mount_chunk(coord, grid)
                .expect("validated chunk layout");
        }
    }
    if !accept {
        return true;
    }
    let stale_coord = {
        let mut state = world.resource_mut::<PartitionNav2dBridgeState>();
        let previous = state.active_owners.remove(&event.region);
        let stale = previous.and_then(|(old_inst, old_gen, old_coord)| {
            if mounted_coord == Some(old_coord) {
                return None;
            }
            let still_owner =
                state.coord_owners.get(&old_coord) == Some(&(event.region, old_inst, old_gen));
            if still_owner {
                state.coord_owners.remove(&old_coord);
                state.unmounted_count = state.unmounted_count.saturating_add(1);
                Some((
                    old_coord,
                    state.activations.owner(SceneActivationKey::new(
                        event.region,
                        old_inst,
                        old_gen,
                    )),
                ))
            } else {
                None
            }
        });
        if let Some(coord) = mounted_coord {
            state
                .active_owners
                .insert(event.region, (event.instance, event.generation, coord));
            state
                .coord_owners
                .insert(coord, (event.region, event.instance, event.generation));
            state.mounted_count = state.mounted_count.saturating_add(1);
        }
        stale
    };
    if let Some((coord, owner)) = stale_coord {
        retire_chunk(world, coord, owner);
    }
    true
}
#[cfg(feature = "2d")]
fn unmount_2d_if_owner(world: &mut World, event: SceneChunkLifecycleEvent, is_abort: bool) {
    let owner = world
        .resource_mut::<PartitionNav2dBridgeState>()
        .activations
        .owner(SceneActivationKey::new(
            event.region,
            event.instance,
            event.generation,
        ));
    let unmount_coord = {
        let mut state = world.resource_mut::<PartitionNav2dBridgeState>();
        match state.active_owners.get(&event.region).copied() {
            Some((owner_instance, owner_gen, coord))
                if owner_instance == event.instance && owner_gen == event.generation =>
            {
                state.active_owners.remove(&event.region);
                let still_coord_owner = state.coord_owners.get(&coord)
                    == Some(&(event.region, event.instance, event.generation));
                if still_coord_owner {
                    state.coord_owners.remove(&coord);
                }
                if is_abort {
                    state.released_on_abort = state.released_on_abort.saturating_add(1);
                } else {
                    state.unmounted_count = state.unmounted_count.saturating_add(1);
                }
                still_coord_owner.then_some(coord)
            }
            _ => {
                if !is_abort {
                    state.stale_retire_ignored = state.stale_retire_ignored.saturating_add(1);
                }
                None
            }
        }
    };
    if let Some(coord) = unmount_coord {
        retire_chunk(world, coord, owner);
    }
}
#[cfg(feature = "2d")]
fn retire_chunk(world: &mut World, coord: NavChunkCoord2d, owner: hodox::TileOwner) {
    let mut state = world.resource_mut::<PartitionNav2dBridgeState>();
    let id = hodox::identity::TileCoord(coord.x, coord.y);
    let matched = state.runtime.world.view().tile_owner(id) == Some(owner);
    let mut tx = state.runtime.tx();
    tx.retire_tile(id, owner);
    if state.runtime.commit(tx).is_ok()
        && matched
        && let Some(mut nav) = world.get_resource_mut::<PartitionedGridNav2d>()
    {
        nav.unmount_chunk(coord);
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
    activations: Activations,
    pending: Option<(SceneActivationKey, Vec<NavTileCoord>)>,
    cursor: MessageCursor<SceneChunkLifecycleEvent>,
    active_owners: BTreeMap<RegionId, (SceneInstanceId, u64, Vec<NavTileCoord>)>,
    tile_owners: BTreeMap<NavTileCoord, (RegionId, SceneInstanceId, u64)>,
    mounted_tiles: u64,
    unmounted_tiles: u64,
    stale_retire_ignored: u64,
    released_on_abort: u64,
}

#[cfg(feature = "3d")]
impl PartitionNav3dBridgeState {
    #[must_use]
    pub fn owner_of_region(&self, region: RegionId) -> Option<(SceneInstanceId, u64)> {
        self.active_owners
            .get(&region)
            .map(|&(instance, generation, _)| (instance, generation))
    }

    #[must_use]
    pub fn owner_of_tile(&self, coord: NavTileCoord) -> Option<(RegionId, SceneInstanceId, u64)> {
        self.tile_owners.get(&coord).copied()
    }

    #[must_use]
    pub const fn mounted_tiles(&self) -> u64 {
        self.mounted_tiles
    }

    #[must_use]
    pub const fn unmounted_tiles(&self) -> u64 {
        self.unmounted_tiles
    }

    #[must_use]
    pub const fn stale_retire_ignored(&self) -> u64 {
        self.stale_retire_ignored
    }

    #[must_use]
    pub const fn released_on_abort(&self) -> u64 {
        self.released_on_abort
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
                drive_partition_nav_3d_bridge
                    .after(SceneUpdateSet)
                    .before(SpatialTaskSet::Partition),
            )?;
        app.world_mut()?
            .resource_mut::<SceneActivationGate>()
            .register_participant(PARTICIPANT_3D);
        Ok(())
    }
}

#[cfg(feature = "3d")]
fn drive_partition_nav_3d_bridge(world: &mut World) {
    if !world.contains_resource::<Messages<SceneChunkLifecycleEvent>>()
        || !world.contains_resource::<PartitionNav3dBridgeState>()
    {
        return;
    }
    let events: Vec<SceneChunkLifecycleEvent> =
        world.resource_scope(|world, mut state: Mut<PartitionNav3dBridgeState>| {
            let messages = world.resource::<Messages<SceneChunkLifecycleEvent>>();
            let mut events = std::mem::take(&mut state.activations.waiting);
            events.extend(state.cursor.read(messages).copied());
            events
        });
    if events.is_empty() {
        return;
    }

    let _fp = hodox::verim::fp_guard::DeterministicFpGuard::enter();
    if let Some(tick) = world
        .get_resource::<nara_app::FixedTime>()
        .map(|time| time.tick())
        && let Some(mut target) = world.get_resource_mut::<TiledNavMesh3d>()
    {
        target.runtime.history.tick = target.runtime.history.tick.max(tick);
    }
    for event in events {
        let key = SceneActivationKey::new(event.region, event.instance, event.generation);
        let mut state = world.resource_mut::<PartitionNav3dBridgeState>();
        if state.pending.is_some()
            && matches!(
                event.phase,
                SceneChunkLifecyclePhase::PrePublish | SceneChunkLifecyclePhase::Retiring
            )
        {
            state.activations.waiting.push(event);
            continue;
        }
        if matches!(
            event.phase,
            SceneChunkLifecyclePhase::Cancelled | SceneChunkLifecyclePhase::Failed
        ) {
            state
                .activations
                .waiting
                .retain(|e| SceneActivationKey::new(e.region, e.instance, e.generation) != key);
        }
        match event.phase {
            SceneChunkLifecyclePhase::PrePublish => {
                let owner = state.activations.owner(key);
                let mount_result: Result<Vec<NavTileCoord>, String> =
                    world.resource_scope(|world, mut provider: Mut<PartitionNav3dProvider>| {
                        if !world.contains_resource::<TiledNavMesh3d>() {
                            return Ok(Vec::new());
                        }
                        let tiles = if let Some(prebuilt) = provider.prebuilt.remove(&event.region)
                        {
                            prebuilt
                        } else if let Some(builder) = &provider.builder {
                            builder(world, event.region)?
                        } else {
                            Vec::new()
                        };
                        let coords = tiles.iter().map(|(c, _)| *c).collect::<Vec<_>>();
                        if !tiles.is_empty() {
                            world
                                .resource_mut::<TiledNavMesh3d>()
                                .prepare_batch(tiles, owner)
                                .map_err(|e| e.to_string())?;
                        }
                        Ok(coords)
                    });
                match mount_result {
                    Ok(coords) => {
                        world.resource_mut::<PartitionNav3dBridgeState>().pending =
                            Some((key, coords));
                        if !world
                            .resource::<SceneActivationGate>()
                            .is_publish_pending(key)
                        {
                            finish_3d(world, key, true);
                        }
                        if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
                            gate.ack_publish(key, PARTICIPANT_3D);
                        }
                    }
                    Err(_) => {
                        if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
                            gate.abort(key);
                        }
                    }
                }
            }
            SceneChunkLifecyclePhase::Cancelled | SceneChunkLifecyclePhase::Failed => {
                if !finish_3d(world, key, false) {
                    unmount_3d_if_owner(world, event, true);
                }
            }
            SceneChunkLifecyclePhase::Retiring => {
                unmount_3d_if_owner(world, event, false);
                if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
                    gate.ack_retire(key, PARTICIPANT_3D);
                }
            }
            SceneChunkLifecyclePhase::Ready => {
                finish_3d(world, key, true);
            }
            SceneChunkLifecyclePhase::Unloaded => {}
        }
    }
}

#[cfg(feature = "3d")]
fn finish_3d(world: &mut World, event: SceneActivationKey, accept: bool) -> bool {
    let mut state = world.resource_mut::<PartitionNav3dBridgeState>();
    if state.pending.as_ref().is_none_or(|(key, _)| *key != event) {
        return false;
    }
    let (_, coords) = state.pending.take().unwrap();
    if !coords.is_empty() {
        if !accept {
            state.released_on_abort += coords.len() as u64;
        }
        if world
            .resource_mut::<TiledNavMesh3d>()
            .decide_batch(accept)
            .is_err()
        {
            return false;
        }
    }
    if !accept {
        return true;
    }
    let stale_coords = {
        let mut state = world.resource_mut::<PartitionNav3dBridgeState>();
        let new_coord_set: BTreeSet<NavTileCoord> = coords.iter().copied().collect();
        let mut stale = Vec::new();
        if let Some((old_inst, old_gen, old_coords)) = state.active_owners.remove(&event.region) {
            for old_coord in old_coords {
                if !new_coord_set.contains(&old_coord)
                    && state.tile_owners.get(&old_coord) == Some(&(event.region, old_inst, old_gen))
                {
                    state.tile_owners.remove(&old_coord);
                    stale.push((
                        old_coord,
                        state.activations.owner(SceneActivationKey::new(
                            event.region,
                            old_inst,
                            old_gen,
                        )),
                    ));
                }
            }
            if !stale.is_empty() {
                state.unmounted_tiles = state.unmounted_tiles.saturating_add(stale.len() as u64);
            }
        }
        if !coords.is_empty() {
            for &coord in &coords {
                state
                    .tile_owners
                    .insert(coord, (event.region, event.instance, event.generation));
            }
            state.mounted_tiles = state.mounted_tiles.saturating_add(coords.len() as u64);
            state
                .active_owners
                .insert(event.region, (event.instance, event.generation, coords));
        }
        stale
    };
    if !stale_coords.is_empty()
        && let Some(mut nav) = world.get_resource_mut::<TiledNavMesh3d>()
    {
        for (coord, owner) in stale_coords {
            nav.retire_owned(coord, owner);
        }
    }
    true
}
#[cfg(feature = "3d")]
fn unmount_3d_if_owner(world: &mut World, event: SceneChunkLifecycleEvent, is_abort: bool) {
    let owner = world
        .resource_mut::<PartitionNav3dBridgeState>()
        .activations
        .owner(SceneActivationKey::new(
            event.region,
            event.instance,
            event.generation,
        ));
    let coords_to_remove = {
        let mut state = world.resource_mut::<PartitionNav3dBridgeState>();
        let is_owner = state
            .active_owners
            .get(&event.region)
            .is_some_and(|(inst, gen_id, _)| {
                *inst == event.instance && *gen_id == event.generation
            });
        if is_owner {
            let (_, _, coords) = state
                .active_owners
                .remove(&event.region)
                .expect("verified owner");
            let mut owned = Vec::with_capacity(coords.len());
            for coord in coords {
                if state.tile_owners.get(&coord)
                    == Some(&(event.region, event.instance, event.generation))
                {
                    state.tile_owners.remove(&coord);
                    owned.push(coord);
                }
            }
            if is_abort {
                state.released_on_abort =
                    state.released_on_abort.saturating_add(owned.len() as u64);
            } else {
                state.unmounted_tiles = state.unmounted_tiles.saturating_add(owned.len() as u64);
            }
            owned
        } else {
            if !is_abort {
                state.stale_retire_ignored = state.stale_retire_ignored.saturating_add(1);
            }
            Vec::new()
        }
    };
    if !coords_to_remove.is_empty()
        && let Some(mut nav) = world.get_resource_mut::<TiledNavMesh3d>()
    {
        for coord in coords_to_remove {
            nav.retire_owned(coord, owner);
        }
    }
}
