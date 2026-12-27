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
            state.cursor.read(messages).copied().collect()
        });
    if events.is_empty() {
        return;
    }

    for event in events {
        let key = SceneActivationKey::new(event.region, event.instance, event.generation);
        match event.phase {
            SceneChunkLifecyclePhase::PrePublish => {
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
                        let mut nav = world.resource_mut::<PartitionedGridNav2d>();
                        if let Some(grid) = grid {
                            nav.mount_chunk(coord, grid)
                                .map_err(|error| error.to_string())?;
                            Ok(Some(coord))
                        } else if provider.auto_mount_open_chunks {
                            nav.mount_open_chunk(coord)
                                .map_err(|error| error.to_string())?;
                            Ok(Some(coord))
                        } else {
                            Ok(None)
                        }
                    });
                match mount_result {
                    Ok(mounted_coord) => {
                        let stale_coord = {
                            let mut state = world.resource_mut::<PartitionNav2dBridgeState>();
                            let previous = state.active_owners.remove(&event.region);
                            let stale = previous.and_then(|(old_inst, old_gen, old_coord)| {
                                if mounted_coord == Some(old_coord) {
                                    return None;
                                }
                                let still_owner = state.coord_owners.get(&old_coord)
                                    == Some(&(event.region, old_inst, old_gen));
                                if still_owner {
                                    state.coord_owners.remove(&old_coord);
                                    state.unmounted_count = state.unmounted_count.saturating_add(1);
                                    Some(old_coord)
                                } else {
                                    None
                                }
                            });
                            if let Some(coord) = mounted_coord {
                                state.active_owners.insert(
                                    event.region,
                                    (event.instance, event.generation, coord),
                                );
                                state.coord_owners.insert(
                                    coord,
                                    (event.region, event.instance, event.generation),
                                );
                                state.mounted_count = state.mounted_count.saturating_add(1);
                            }
                            stale
                        };
                        if let Some(old_coord) = stale_coord
                            && let Some(mut nav) = world.get_resource_mut::<PartitionedGridNav2d>()
                        {
                            nav.unmount_chunk(old_coord);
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
                unmount_2d_if_owner(world, event, true);
            }
            SceneChunkLifecyclePhase::Retiring => {
                unmount_2d_if_owner(world, event, false);
                if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
                    gate.ack_retire(key, PARTICIPANT_2D);
                }
            }
            SceneChunkLifecyclePhase::Ready | SceneChunkLifecyclePhase::Unloaded => {}
        }
    }
}

#[cfg(feature = "2d")]
fn unmount_2d_if_owner(world: &mut World, event: SceneChunkLifecycleEvent, is_abort: bool) {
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
    if let Some(coord) = unmount_coord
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
            state.cursor.read(messages).copied().collect()
        });
    if events.is_empty() {
        return;
    }

    for event in events {
        let key = SceneActivationKey::new(event.region, event.instance, event.generation);
        match event.phase {
            SceneChunkLifecyclePhase::PrePublish => {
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
                        let mut mounted = Vec::with_capacity(tiles.len());
                        let mut nav = world.resource_mut::<TiledNavMesh3d>();
                        for (coord, tile) in tiles {
                            match nav.insert_tile(coord, tile) {
                                Ok(previous) => mounted.push((coord, previous)),
                                Err(error) => {
                                    // Roll back tiles inserted in this failed batch in reverse
                                    // order, restoring any previously resident tile.
                                    for (rollback_coord, previous) in mounted.into_iter().rev() {
                                        if let Some(prev_tile) = previous {
                                            let _ = nav.insert_tile(rollback_coord, prev_tile);
                                        } else {
                                            nav.remove_tile(rollback_coord);
                                        }
                                    }
                                    return Err(error.to_string());
                                }
                            }
                        }
                        Ok(mounted.into_iter().map(|(coord, _)| coord).collect())
                    });
                match mount_result {
                    Ok(coords) => {
                        let stale_coords = {
                            let mut state = world.resource_mut::<PartitionNav3dBridgeState>();
                            let new_coord_set: BTreeSet<NavTileCoord> =
                                coords.iter().copied().collect();
                            let mut stale = Vec::new();
                            if let Some((old_inst, old_gen, old_coords)) =
                                state.active_owners.remove(&event.region)
                            {
                                for old_coord in old_coords {
                                    if !new_coord_set.contains(&old_coord)
                                        && state.tile_owners.get(&old_coord)
                                            == Some(&(event.region, old_inst, old_gen))
                                    {
                                        state.tile_owners.remove(&old_coord);
                                        stale.push(old_coord);
                                    }
                                }
                                if !stale.is_empty() {
                                    state.unmounted_tiles =
                                        state.unmounted_tiles.saturating_add(stale.len() as u64);
                                }
                            }
                            if !coords.is_empty() {
                                for &coord in &coords {
                                    state.tile_owners.insert(
                                        coord,
                                        (event.region, event.instance, event.generation),
                                    );
                                }
                                state.mounted_tiles =
                                    state.mounted_tiles.saturating_add(coords.len() as u64);
                                state.active_owners.insert(
                                    event.region,
                                    (event.instance, event.generation, coords),
                                );
                            }
                            stale
                        };
                        if !stale_coords.is_empty()
                            && let Some(mut nav) = world.get_resource_mut::<TiledNavMesh3d>()
                        {
                            for coord in stale_coords {
                                nav.remove_tile(coord);
                            }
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
                unmount_3d_if_owner(world, event, true);
            }
            SceneChunkLifecyclePhase::Retiring => {
                unmount_3d_if_owner(world, event, false);
                if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
                    gate.ack_retire(key, PARTICIPANT_3D);
                }
            }
            SceneChunkLifecyclePhase::Ready | SceneChunkLifecyclePhase::Unloaded => {}
        }
    }
}

#[cfg(feature = "3d")]
fn unmount_3d_if_owner(world: &mut World, event: SceneChunkLifecycleEvent, is_abort: bool) {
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
            nav.remove_tile(coord);
        }
    }
}
