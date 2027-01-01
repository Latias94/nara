use super::*;
const PARTICIPANT_3D: &str = "nara.nav.partition-bridge-3d";

pub type Nav3dTileBuilder = Box<
    dyn Fn(&World, RegionId) -> Result<Vec<(NavTileCoord, NavMeshTile3d)>, String> + Send + Sync,
>;

/// Supplies 3D navigation tiles mounted into [`TiledNavMesh3d`] on `PrePublish`.
#[derive(Default, Resource)]
pub struct PartitionNav3dProvider {
    prebuilt: BTreeMap<RegionId, Vec<(NavTileCoord, NavMeshTile3d)>>,
    builder: Option<Nav3dTileBuilder>,
}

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
#[derive(Default, Resource)]
pub struct PartitionNav3dBridgeState {
    activations: Activations<NavTileCoord>,
    staged: Option<hodox::TileOwner>,
}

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
#[derive(Clone, Copy, Debug, Default)]
pub struct PartitionNav3dBridgePlugin;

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
        let drive_3d = drive::<PartitionNav3dBridgeState>
            .after(SceneUpdateSet)
            .before(SpatialTaskSet::Partition);
        #[cfg(feature = "2d")]
        let drive_3d = drive_3d.after(drive::<PartitionNav2dBridgeState>);
        app.init_resource::<PartitionNav3dProvider>()?
            .init_resource::<PartitionNav3dBridgeState>()?
            .add_systems(CoreStage::TaskUpdate, drive_3d)?;
        app.world_mut()?
            .resource_mut::<SceneActivationGate>()
            .register_lifecycle_reader(PARTICIPANT_3D);
        Ok(())
    }
}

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
        let provider = world.resource::<PartitionNav3dProvider>();
        let tiles = if let Some(tiles) = provider.prebuilt.get(&k.region) {
            tiles.clone()
        } else if let Some(builder) = &provider.builder {
            builder(world, k.region)?
        } else {
            Vec::new()
        };
        let coords = tiles.iter().map(|(c, _)| *c).collect();
        if !tiles.is_empty() || !old.is_empty() {
            world
                .resource_mut::<TiledNavMesh3d>()
                .prepare_tile_replacement(tiles, owner, old)
                .map_err(|e| format!("{e:?}"))?;
            self.staged = Some(owner);
        }
        world
            .resource_mut::<PartitionNav3dProvider>()
            .prebuilt
            .remove(&k.region);
        Ok(coords)
    }
    fn decide(&mut self, world: &mut World, accept: bool) -> bool {
        if let Some(owner) = self.staged {
            if let Some(mut grid) = world.get_resource_mut::<TiledNavMesh3d>()
                && grid.staged_owner() == Some(owner)
            {
                if grid.decide_batch(accept).is_err() {
                    return false;
                }
            } else if accept {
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
