use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use nara_ecs::Resource;

use crate::{NavMeshAsset, NavPath3d, NavQueryFilter};

mod dispatch;
pub(crate) mod grid;
mod obstacle;
mod query;
mod seam;

pub use dispatch::{
    NavTileBakeError, NavTileBakeFocus, NavTileBakeRequest, NavTileBaker, TiledNavMesh3dPlugin,
    TiledNavMeshStats,
};
pub use grid::{NavTileBounds, NavTileConfig, NavTileCoord, NavTileError};
pub use obstacle::{DirtyNavTiles, NavObstacleShape3d, NavTileObstacle};
pub use query::{TiledNavRaycastHit, TiledNavRaycastOutcome};
pub use seam::{NavMeshTile3d, NavTilePortalEdge};

/// An installed tile revision captured by a path corridor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NavTileRevision {
    pub coord: NavTileCoord,
    pub generation: u64,
}

/// A sparse XZ grid of walkable 3D surfaces. Tiles contain world-space vertices. Replacing one
/// tile updates its surface index and the seams it shares with its four cardinal neighbors.
#[derive(Debug, Resource)]
pub struct TiledNavMesh3d {
    config: NavTileConfig,
    tiles: HashMap<NavTileCoord, NavMeshTile3d>,
    generations: HashMap<NavTileCoord, u64>,
    minimum_area_costs: [BTreeMap<u32, usize>; crate::query::AREA_COUNT],
    filter: NavQueryFilter,
    identity: Arc<()>,
    filter_revision: Arc<()>,
    surface_revision: Arc<()>,
}

impl Default for TiledNavMesh3d {
    fn default() -> Self {
        Self::empty(NavTileConfig::default())
    }
}

impl TiledNavMesh3d {
    pub fn new(config: NavTileConfig) -> Result<Self, NavTileError> {
        config.validate()?;
        Ok(Self::empty(config))
    }

    fn empty(config: NavTileConfig) -> Self {
        Self {
            config,
            tiles: HashMap::new(),
            generations: HashMap::new(),
            minimum_area_costs: std::array::from_fn(|_| BTreeMap::new()),
            filter: NavQueryFilter::default(),
            identity: Arc::new(()),
            filter_revision: Arc::new(()),
            surface_revision: Arc::new(()),
        }
    }

    /// Splits the walkable triangles of a cooked mesh, preserving their areas and costs.
    /// Authored off-mesh links belong to the standalone [`crate::NavMeshQuery`].
    pub fn from_mesh(config: NavTileConfig, mesh: &NavMeshAsset) -> Result<Self, NavTileError> {
        let mut grid = Self::new(config)?;
        for (coord, mesh) in grid::split_mesh(config, mesh)? {
            grid.insert_tile(coord, NavMeshTile3d::new(mesh))?;
        }
        Ok(grid)
    }

    #[must_use]
    pub fn config(&self) -> NavTileConfig {
        self.config
    }

    #[must_use]
    pub fn tile_count(&self) -> usize {
        self.tiles.len()
    }

    #[must_use]
    pub fn tile(&self, coord: NavTileCoord) -> Option<&NavMeshTile3d> {
        self.tiles.get(&coord)
    }

    /// The currently published generation. Absent and empty tiles return `None`.
    #[must_use]
    pub fn tile_generation(&self, coord: NavTileCoord) -> Option<u64> {
        self.tile(coord).map(NavMeshTile3d::generation)
    }

    /// Inserts or replaces a tile whose vertices fit the tile's world bounds. Boundary edges
    /// within the configured edge tolerance are aligned to the seam before matching.
    pub fn insert_tile(
        &mut self,
        coord: NavTileCoord,
        tile: NavMeshTile3d,
    ) -> Result<Option<NavMeshTile3d>, NavTileError> {
        self.publish(coord, Some(tile), 0)
    }

    /// Removes a published tile and its connections to its neighbors.
    pub fn remove_tile(&mut self, coord: NavTileCoord) -> Option<NavMeshTile3d> {
        self.tiles.get(&coord)?;
        self.publish(coord, None, 0).ok().flatten()
    }

    #[must_use]
    pub fn filter(&self) -> &NavQueryFilter {
        &self.filter
    }

    pub fn set_filter(&mut self, filter: NavQueryFilter) {
        if self.filter != filter {
            self.filter = filter;
            self.filter_revision = Arc::new(());
        }
    }

    /// Validates the corridor against this grid's published tiles. Pending bakes preserve the
    /// current surface until they publish. Seams inherit the revisions of their two tiles.
    #[must_use]
    pub fn is_path_current(&self, path: &NavPath3d) -> bool {
        path.belongs_to(&self.identity)
            && path
                .tile_corridor()
                .iter()
                .all(|stamp| self.tile_generation(stamp.coord) == Some(stamp.generation))
    }

    pub(crate) fn filter_revision(&self) -> &Arc<()> {
        &self.filter_revision
    }

    pub(crate) fn surface_revision(&self) -> &Arc<()> {
        &self.surface_revision
    }

    fn revision_at(&self, coord: NavTileCoord) -> u64 {
        self.generations.get(&coord).copied().unwrap_or(0)
    }

    fn publish(
        &mut self,
        coord: NavTileCoord,
        mut tile: Option<NavMeshTile3d>,
        desired: u64,
    ) -> Result<Option<NavMeshTile3d>, NavTileError> {
        let bounds = self
            .config
            .tile_bounds(coord)
            .ok_or(NavTileError::InvalidBounds(coord))?;
        let generation = self
            .revision_at(coord)
            .checked_add(1)
            .ok_or(NavTileError::GenerationExhausted(coord))?
            .max(desired);
        if let Some(tile) = &mut tile {
            tile.prepare(coord, bounds, self.config.portal_edge_tolerance)?;
            tile.generation = generation;
            self.adjust_costs(tile, true);
        }
        let previous = match tile {
            Some(tile) => self.tiles.insert(coord, tile),
            None => self.tiles.remove(&coord),
        };
        if let Some(tile) = &previous {
            self.adjust_costs(tile, false);
        }
        self.generations.insert(coord, generation);
        if previous.is_some() || self.tiles.contains_key(&coord) {
            self.restitch(coord);
            self.surface_revision = Arc::new(());
        }
        Ok(previous)
    }

    fn adjust_costs(&mut self, tile: &NavMeshTile3d, add: bool) {
        for (index, &cost) in tile.mesh.area_costs().iter().enumerate() {
            let counts = &mut self.minimum_area_costs[index];
            if add {
                *counts.entry(cost.to_bits()).or_default() += 1;
            } else if let std::collections::btree_map::Entry::Occupied(mut count) =
                counts.entry(cost.to_bits())
            {
                *count.get_mut() -= 1;
                if *count.get() == 0 {
                    count.remove();
                }
            }
        }
    }
}
