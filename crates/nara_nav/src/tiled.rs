use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use glam::{DVec3, Vec3Swizzles};
use nara_ecs::Resource;
use nara_scene::WorldOriginOffset3d;
use rstar::RTree;

use crate::{NavMesh3dAsset, NavPath3d, NavQueryFilter};

mod dispatch;
pub(crate) mod grid;
mod links;
mod obstacle;
pub(crate) mod query;
mod queue;
#[cfg(feature = "rollback")]
pub(crate) mod rollback;
mod seam;
pub(crate) mod shape;

pub use dispatch::{
    NavTileBakeError, NavTileBakeFocus, NavTileBakeRequest, NavTileBaker, TiledNavMesh3dPlugin,
    TiledNavMeshBakeSettings, TiledNavMeshStats,
};
pub use grid::{NavTileBounds, NavTileClipVertex, NavTileConfig, NavTileCoord, NavTileError};
pub use obstacle::{NavObstacleShape3d, NavTileObstacle};
pub use query::{TiledNavRaycastHit, TiledNavRaycastOutcome};
pub use queue::{DirtyNavTiles, NavTileBakeTicket};
pub use seam::{NavMeshTile3d, NavTilePortalEdge};

use self::{grid::SourceBounds, queue::PendingTile};

/// An installed tile revision captured by a path corridor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NavTileRevision {
    pub coord: NavTileCoord,
    pub generation: u64,
}

/// A sparse XZ grid of walkable 3D surfaces. Published geometry and its indices stay in the
/// source basis. Queries and public mesh views use the current local basis.
#[derive(Debug, Resource)]
#[component(on_insert = crate::origin::sync_inserted_grid)]
pub struct TiledNavMesh3d {
    source_config: NavTileConfig,
    source_to_local: DVec3,
    links: links::Links,
    motions: crate::traversal::Motions<DVec3>,
    tiles: HashMap<NavTileCoord, NavMeshTile3d>,
    slots: HashMap<NavTileCoord, TileSlot>,
    coverage: RTree<[f64; 2]>,
    dirty: DirtyNavTiles,
    obstacles: obstacle::ObstacleTracking,
    baker: Option<dispatch::BakeSource>,
    baker_generation: u64,
    minimum_area_costs: [BTreeMap<u32, usize>; crate::filter::AREA_COUNT],
    filter: NavQueryFilter,
    identity: Arc<()>,
    filter_revision: Arc<()>,
    tile_revision: u64,
    surface_revision: u64,
    surface_publication: Arc<()>,
    surface_changes: VecDeque<(u64, NavTileCoord)>,
}

#[derive(Clone, Copy, Debug)]
struct TileSlot {
    epoch: u64,
    loaded: bool,
}

impl Default for TiledNavMesh3d {
    fn default() -> Self {
        Self::empty(NavTileConfig::default())
    }
}

impl TiledNavMesh3d {
    /// Matches this grid to the active world origin without rebaking or restitching.
    /// A world with an origin resource automatically synchronizes inserted grids. Use this
    /// explicitly when querying a standalone value in a rebased coordinate system.
    pub fn sync_world_origin(&mut self, origin: &WorldOriginOffset3d) {
        self.set_source_to_local(-DVec3::from_array(origin.accumulated_offset));
    }

    pub(crate) fn set_source_to_local(&mut self, translation: DVec3) -> bool {
        if self.source_to_local == translation {
            return false;
        }
        self.source_to_local = translation;
        for tile in self.tiles.values_mut() {
            tile.set_source_to_local(translation);
        }
        self.dirty.set_source_to_local(translation);
        true
    }

    pub fn new(config: NavTileConfig) -> Result<Self, NavTileError> {
        config.validate()?;
        Ok(Self::empty(config))
    }

    fn empty(config: NavTileConfig) -> Self {
        Self {
            source_config: config,
            source_to_local: DVec3::ZERO,
            links: links::Links::default(),
            motions: Default::default(),
            tiles: HashMap::new(),
            slots: HashMap::new(),
            coverage: RTree::new(),
            dirty: DirtyNavTiles::default(),
            obstacles: obstacle::ObstacleTracking::default(),
            baker: None,
            baker_generation: 0,
            minimum_area_costs: std::array::from_fn(|_| BTreeMap::new()),
            filter: NavQueryFilter::default(),
            identity: Arc::new(()),
            filter_revision: Arc::new(()),
            tile_revision: 0,
            surface_revision: 0,
            surface_publication: Arc::new(()),
            surface_changes: VecDeque::new(),
        }
    }

    /// Splits the walkable triangles of a cooked mesh in source coordinates.
    /// Registers authored links after all their endpoint tiles have been published.
    pub fn from_mesh(config: NavTileConfig, mesh: &NavMesh3dAsset) -> Result<Self, NavTileError> {
        let mut grid = Self::new(config)?;
        for (coord, tile) in grid::split_mesh(config, mesh)? {
            grid.insert_tile(coord, tile)?;
        }
        for link in mesh.resolved_links() {
            grid.add_off_mesh_link(link.declaration.link, link.declaration.max_snap_distance)?;
        }
        Ok(grid)
    }

    /// The grid configuration expressed in the current local basis.
    #[must_use]
    pub fn config(&self) -> NavTileConfig {
        self.source_config.translated(self.source_to_local.xz())
    }

    #[must_use]
    pub fn tile_count(&self) -> usize {
        self.tiles.len()
    }

    #[must_use]
    pub fn tile(&self, coord: NavTileCoord) -> Option<&NavMeshTile3d> {
        self.tiles.get(&coord)
    }

    /// Iterates over the currently published, nonempty tiles in unspecified order.
    pub fn tiles(&self) -> impl Iterator<Item = (NavTileCoord, &NavMeshTile3d)> {
        self.tiles.iter().map(|(&coord, tile)| (coord, tile))
    }

    /// The currently published generation. Absent and empty tiles return `None`.
    #[must_use]
    pub fn tile_generation(&self, coord: NavTileCoord) -> Option<u64> {
        self.tile(coord).map(NavMeshTile3d::generation)
    }

    /// Inserts or replaces a tile whose local vertices fit the tile's local bounds. Boundary edges
    /// within the configured edge tolerance are aligned to the seam before matching.
    pub fn insert_tile(
        &mut self,
        coord: NavTileCoord,
        tile: NavMeshTile3d,
    ) -> Result<Option<NavMeshTile3d>, NavTileError> {
        let epoch = self.next_tile_revision(coord)?;
        let previous = self.publish(coord, Some(tile), -self.source_to_local, epoch, 0)?;
        self.dirty.cancel(coord, self.source_config);
        self.set_slot(
            coord,
            TileSlot {
                epoch,
                loaded: true,
            },
        );
        if let Some(footprint) = self.obstacle_footprint(coord) {
            self.queue_tile(coord, Some(footprint))?;
        }
        Ok(previous)
    }

    /// Removes a published tile and its connections to its neighbors.
    pub fn remove_tile(&mut self, coord: NavTileCoord) -> Option<NavMeshTile3d> {
        self.dirty.cancel(coord, self.source_config);
        self.remove_slot(coord);
        self.publish(coord, None, DVec3::ZERO, 0, 0).ok().flatten()
    }

    /// Binds a baker to this scene. In-flight work is requeued for the new baker.
    #[must_use]
    pub fn with_baker(mut self, baker: impl NavTileBaker) -> Self {
        self.baker = Some(dispatch::BakeSource(Arc::new(baker)));
        self.baker_generation = self.baker_generation.wrapping_add(1);
        self.dirty.requeue_running(self.source_config);
        self
    }

    #[must_use]
    pub fn dirty_tiles(&self) -> &DirtyNavTiles {
        &self.dirty
    }

    /// Requests a bake, even for an unloaded coordinate. The ticket captures the current
    /// local basis and publication epoch for a call to [`Self::publish_dirty_tile`].
    pub fn mark_dirty(&mut self, coord: NavTileCoord) -> Result<NavTileBakeTicket, NavTileError> {
        if self.source_config.tile_bounds(coord).is_none() {
            return Err(NavTileError::InvalidBounds(coord));
        }
        self.queue_tile(coord, None)
    }

    /// Publishes a streamed rebuild for a pending ticket. Tile vertices use the local
    /// basis at which the ticket was issued, even if the origin has since changed.
    /// A stale completion returns false without changing the tile.
    pub fn publish_dirty_tile(
        &mut self,
        coord: NavTileCoord,
        ticket: &NavTileBakeTicket,
        tile: Option<NavMeshTile3d>,
    ) -> Result<bool, NavTileError> {
        let Some(entry) = self.dirty.pending_for_ticket(coord, ticket) else {
            return Ok(false);
        };
        if !self.accepts_rebuild(coord, entry) {
            return Ok(false);
        }
        self.publish(
            coord,
            tile,
            entry.local_to_source,
            entry.generation,
            self.obstacles.revision(),
        )?;
        self.dirty.cancel(coord, self.source_config);
        self.finish_slot(coord, true);
        Ok(true)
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

    /// Checks the corridor's published revisions and pending obstacle coverage. Seams inherit
    /// the revisions of their two tiles.
    #[must_use]
    pub fn is_path_current(&self, path: &NavPath3d) -> bool {
        self.remaining_is_open(
            path,
            query::CorridorCursor::default(),
            &NavQueryFilter::default(),
            0,
            false,
        )
    }

    pub(crate) fn filter_revision(&self) -> &Arc<()> {
        &self.filter_revision
    }

    pub(crate) fn identity(&self) -> &Arc<()> {
        &self.identity
    }

    pub(crate) fn surface_revision(&self) -> u64 {
        self.surface_revision
    }

    pub(crate) fn surface_publication(&self) -> &Arc<()> {
        &self.surface_publication
    }

    pub(crate) fn changed_since(
        &self,
        revision: u64,
        relevant: impl Fn(NavTileCoord) -> bool,
    ) -> bool {
        self.surface_revision != revision
            && (self
                .surface_changes
                .front()
                .is_some_and(|(first, _)| revision < first - 1)
                || self
                    .surface_changes
                    .iter()
                    .rev()
                    .take_while(|(when, _)| *when > revision)
                    .any(|&(_, coord)| relevant(coord)))
    }

    fn queue_tile(
        &mut self,
        coord: NavTileCoord,
        footprint: Option<SourceBounds>,
    ) -> Result<NavTileBakeTicket, NavTileError> {
        let generation = self.next_tile_revision(coord)?;
        let epoch = if let Some(slot) = self.slots.get(&coord) {
            slot.epoch
        } else {
            self.set_slot(
                coord,
                TileSlot {
                    epoch: generation,
                    loaded: false,
                },
            );
            generation
        };
        self.dirty
            .mark(coord, self.source_config, epoch, generation, footprint);
        Ok(self.dirty.ticket(generation))
    }

    fn next_tile_revision(&mut self, coord: NavTileCoord) -> Result<u64, NavTileError> {
        self.tile_revision = self
            .tile_revision
            .checked_add(1)
            .ok_or(NavTileError::GenerationExhausted(coord))?;
        Ok(self.tile_revision)
    }

    fn slot_matches(&self, coord: NavTileCoord, entry: PendingTile) -> bool {
        self.slots
            .get(&coord)
            .is_some_and(|slot| slot.epoch == entry.epoch)
    }

    fn accepts_rebuild(&self, coord: NavTileCoord, entry: PendingTile) -> bool {
        self.slot_matches(coord, entry)
            && (self.dirty.is_running(coord, entry.generation)
                || self
                    .dirty
                    .pending(coord)
                    .is_some_and(|pending| pending.generation == entry.generation))
    }

    fn set_slot(&mut self, coord: NavTileCoord, slot: TileSlot) {
        if self.slots.insert(coord, slot).is_none() {
            self.coverage.insert(coord.index_point());
        }
    }

    fn remove_slot(&mut self, coord: NavTileCoord) {
        if self.slots.remove(&coord).is_some() {
            self.coverage.remove(&coord.index_point());
        }
    }

    fn finish_slot(&mut self, coord: NavTileCoord, published: bool) {
        if let Some(slot) = self.slots.get(&coord).copied() {
            // A successful empty bake can still have source coverage under a door.
            if self.tiles.contains_key(&coord)
                || ((slot.loaded || published) && self.obstacle_footprint(coord).is_some())
            {
                self.set_slot(
                    coord,
                    TileSlot {
                        loaded: true,
                        ..slot
                    },
                );
            } else if self.dirty.desired_generation(coord).is_none() {
                self.remove_slot(coord);
            }
        }
    }

    fn obstacle_footprint(&self, coord: NavTileCoord) -> Option<SourceBounds> {
        let bounds = self
            .source_config
            .tile_bounds(coord)?
            .expanded(self.source_config.tile_border);
        self.obstacles
            .intersecting(bounds.into())
            .map(|obstacle| obstacle.bounds())
            .reduce(SourceBounds::union)
    }

    fn publish(
        &mut self,
        coord: NavTileCoord,
        mut tile: Option<NavMeshTile3d>,
        input_to_source: DVec3,
        generation: u64,
        obstacle_revision: u64,
    ) -> Result<Option<NavMeshTile3d>, NavTileError> {
        let bounds = self
            .source_config
            .tile_bounds(coord)
            .ok_or(NavTileError::InvalidBounds(coord))?;
        if let Some(tile) = &mut tile {
            let input_bounds = self
                .source_config
                .translated(-input_to_source.xz())
                .tile_bounds(coord);
            tile.prepare(
                coord,
                bounds,
                input_bounds,
                self.source_config.portal_edge_tolerance,
                input_to_source,
            )?;
            tile.set_source_to_local(self.source_to_local);
            static NEXT_PUBLICATION: AtomicU64 = AtomicU64::new(1);
            tile.publication = NEXT_PUBLICATION
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                    next.checked_add(1)
                })
                .map_err(|_| NavTileError::GenerationExhausted(coord))?;
            tile.generation = generation;
            tile.obstacle_revision = obstacle_revision;
            tile.blocked = self.obstacle_cover(bounds.into(), tile);
            self.adjust_costs(tile, true);
        }
        let previous = match tile {
            Some(tile) => self.tiles.insert(coord, tile),
            None => self.tiles.remove(&coord),
        };
        if let Some(tile) = &previous {
            self.adjust_costs(tile, false);
            self.refresh_link_endpoints(coord);
        }
        if previous.is_some() || self.tiles.contains_key(&coord) {
            self.restitch(coord);
            self.record_surface_change(coord);
        }
        Ok(previous)
    }

    fn record_surface_change(&mut self, coord: NavTileCoord) {
        const HISTORY_SIZE: usize = 256;
        self.surface_revision += 1;
        self.surface_publication = Arc::new(());
        if self.surface_changes.len() == HISTORY_SIZE {
            self.surface_changes.pop_front();
        }
        self.surface_changes
            .push_back((self.surface_revision, coord));
    }

    fn adjust_costs(&mut self, tile: &NavMeshTile3d, add: bool) {
        let used = tile
            .mesh
            .triangle_areas()
            .iter()
            .fold(0_u64, |used, area| used | (1 << area.0));
        for (index, &cost) in tile.mesh.area_costs().iter().enumerate() {
            if used & (1 << index) == 0 {
                continue;
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_revisions_are_independent_of_other_grids() {
        let mut first = TiledNavMesh3d::default();
        let mut second = TiledNavMesh3d::default();
        let tile = NavTileCoord::new(0, 0);
        let second_tile = NavTileCoord::new(1, 0);
        assert_eq!(
            first.mark_dirty(tile).unwrap().generation(),
            second.mark_dirty(tile).unwrap().generation()
        );
        let next = first.mark_dirty(tile).unwrap().generation();
        assert!(next > second.dirty_tiles().desired_generation(tile).unwrap());
        assert_eq!(second.mark_dirty(tile).unwrap().generation(), next);
        first.mark_dirty(second_tile).unwrap();
        assert_eq!(second.mark_dirty(tile).unwrap().generation(), next + 1);
    }
}
