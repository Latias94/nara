use super::*;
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

const PARTICIPANT_2D: &str = "nara.nav.partition-bridge-2d";

pub type Nav2dChunkBuilder =
    Box<dyn Fn(&World, RegionId) -> Result<Option<GridNav2d>, String> + Send + Sync>;

pub type Nav2dRegionMapper = Box<dyn Fn(RegionId) -> NavChunkCoord2d + Send + Sync>;

/// Supplies 2D chunk grids mounted into [`PartitionedGridNav2d`] on `PrePublish`.
#[derive(Resource)]
pub struct PartitionNav2dProvider {
    prebuilt: BTreeMap<RegionId, GridNav2d>,
    builder: Option<Nav2dChunkBuilder>,
    mapper: Nav2dRegionMapper,
    auto_mount_open_chunks: bool,
}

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
#[derive(Default, Resource)]
pub struct PartitionNav2dBridgeState {
    activations: Activations<NavChunkCoord2d>,
    products: BTreeMap<NavChunkCoord2d, hodox_cook::TileBakeResult2d>,
    pending_product: Option<hodox_cook::TileBakeResult2d>,
    runtime: crate::runtime::Runtime<hodox::verim::DVec2>,
}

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
#[derive(Clone, Copy, Debug, Default)]
pub struct PartitionNav2dBridgePlugin;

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
        let provider = world.resource::<PartitionNav2dProvider>();
        let coord = (provider.mapper)(k.region);
        let nav = world.resource::<PartitionedGridNav2d>();
        let grid = if let Some(prebuilt) = provider.prebuilt.get(&k.region) {
            Some(prebuilt.clone())
        } else if let Some(builder) = &provider.builder {
            builder(world, k.region)?
        } else {
            None
        };
        let grid = match grid {
            None if provider.auto_mount_open_chunks => Some(
                GridNav2d::with_projection(
                    nav.chunk_width(),
                    nav.chunk_height(),
                    nav.topology(),
                    nav.chunk_projection(coord),
                )
                .map_err(|e| e.to_string())?,
            ),
            grid => grid,
        };
        let prepared = if let Some(grid) = grid {
            nav.validate_mount(coord, &grid)
                .map_err(|e| e.to_string())?;
            let id = hodox::identity::TileCoord(coord.x, coord.y);
            let hodox_grid::GridProjection::Orthogonal { origin, .. } = nav.projection() else {
                return Err("partition tiles require orthogonal cells".into());
            };
            let product = chunk_product(&grid, id, origin)?;
            let package = owned_tile(&product, &grid, origin, owner)?;
            Some((coord, grid, product, package))
        } else {
            None
        };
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
        world
            .resource_mut::<PartitionNav2dProvider>()
            .prebuilt
            .remove(&k.region);
        Ok(coords)
    }
    fn decide(&mut self, world: &mut World, accept: bool) -> bool {
        let (k, _, coords) = self.activations.pending.as_ref().unwrap();
        if !accept {
            // The provisional runtime belongs to the bridge even if the host
            // has already dropped or replaced the partition resource.
            if self.runtime.world.provisional_token().is_some()
                && self.runtime.decide(false).is_err()
            {
                return false;
            }
            if let Some(mut nav) = world.get_resource_mut::<PartitionedGridNav2d>()
                && nav.staged.as_ref().is_some_and(|(c, _)| coords.contains(c))
            {
                nav.staged = None;
            }
            self.pending_product = None;
            return true;
        }
        if self.runtime.world.provisional_token().is_none() {
            return coords.is_empty();
        }
        let Some(mut nav) = world.get_resource_mut::<PartitionedGridNav2d>() else {
            return false;
        };
        if nav.staged.as_ref().map(|(coord, _)| coord) != coords.first() {
            return false;
        }
        if self.runtime.decide(true).is_err() {
            return false;
        }
        if let Some((prior, old)) = self.activations.ledger.regions.get(&k.region) {
            for &coord in old.difference(coords) {
                self.products.remove(&coord);
                nav.unmount_owned(coord, *prior);
            }
        }
        if let Some((coord, grid)) = nav.staged.take() {
            self.products.insert(
                coord,
                self.pending_product.take().expect("paired staged product"),
            );
            nav.mount_owned(coord, grid, *k);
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
