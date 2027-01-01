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
mod product;
pub(crate) mod query;
mod queue;
#[cfg(feature = "rollback")]
pub(crate) mod rollback;
pub(crate) mod shape;

pub use dispatch::{
    NavTileBakeError, NavTileBakeFocus, NavTileBakeRequest, NavTileBaker, TiledNavMesh3dPlugin,
    TiledNavMeshBakeSettings, TiledNavMeshStats,
};
pub use grid::{NavTileBounds, NavTileClipVertex, NavTileConfig, NavTileCoord, NavTileError};
pub use obstacle::{NavObstacleShape3d, NavTileObstacle};
pub use product::{NavMeshTile3d, NavTilePortalEdge};
pub use query::{TiledNavRaycastHit, TiledNavRaycastOutcome};
pub use queue::{DirtyNavTiles, NavTileBakeTicket};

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
    pub(crate) runtime: crate::runtime::Runtime<hodox::verim::DVec3>,
    // A loaded slot can temporarily lack geometry while a door blocks the entire tile.
    profile_bound: bool,
    carve_budget: (usize, hodox::CarveBudget),
    next_border: u64,
    staged: Option<TileBatch>,
    // Host products may complete between ticks. Readers only see the committed world.
    completed: BTreeMap<NavTileCoord, (PendingTile, Option<Arc<NavMeshTile3d>>)>,
    source_config: NavTileConfig,
    source_to_local: DVec3,
    links: links::Links,
    motions: crate::traversal::Motions<DVec3>,
    tiles: HashMap<NavTileCoord, Arc<NavMeshTile3d>>,
    // Hodox exposes no visited set on failure. Cache the conservative watch
    // over resident products until membership changes.
    failure_watch: std::sync::OnceLock<Option<grid::TileRange>>,
    slots: HashMap<NavTileCoord, TileSlot>,
    coverage: RTree<[f64; 2]>,
    dirty: DirtyNavTiles,
    obstacles: obstacle::ObstacleTracking,
    baker: Option<dispatch::BakeSource>,
    baker_generation: u64,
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
    ownership: SlotOwnership,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotOwnership {
    Anonymous,
    External(hodox::TileOwner),
}
impl TileSlot {
    fn anonymous(epoch: u64, loaded: bool) -> Self {
        Self {
            epoch,
            loaded,
            ownership: SlotOwnership::Anonymous,
        }
    }
    fn product_owner(self) -> hodox::TileOwner {
        match self.ownership {
            SlotOwnership::Anonymous => hodox::TileOwner {
                region: 0,
                instance: 0,
                generation: self.epoch,
            },
            SlotOwnership::External(owner) => owner,
        }
    }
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
        if !self
            .runtime
            .world
            .shift_origin(crate::query::to_h(-translation))
        {
            return false;
        }
        self.runtime.record_projection_change();
        self.source_to_local = translation;
        for tile in self.tiles.values_mut() {
            Arc::make_mut(tile).set_source_to_local(translation);
        }
        if let Some(batch) = &mut self.staged {
            for tile in batch.items.values_mut().flatten() {
                Arc::make_mut(tile).set_source_to_local(translation);
            }
        }
        self.dirty.set_source_to_local(translation);
        true
    }

    pub fn new(config: NavTileConfig) -> Result<Self, NavTileError> {
        config.validate()?;
        Ok(Self::empty(config))
    }

    /// Seed a sparse grid from a known bake profile, even if its first bake is empty.
    /// Radius and height remain fixed until the final loaded slot is unloaded.
    pub fn new_with_profile(
        config: NavTileConfig,
        profile: hodox::identity::AgentProfile,
    ) -> Result<Self, NavTileError> {
        let mut grid = Self::new(config)?;
        grid.runtime.profile = grid.product_profile(profile);
        grid.profile_bound = true;
        Ok(grid)
    }

    fn empty(config: NavTileConfig) -> Self {
        Self {
            runtime: Default::default(),
            profile_bound: false,
            carve_budget: (32, Default::default()),
            next_border: 0,
            staged: None,
            completed: BTreeMap::new(),
            source_config: config,
            source_to_local: DVec3::ZERO,
            links: links::Links::default(),
            motions: Default::default(),
            tiles: HashMap::new(),
            slots: HashMap::new(),
            failure_watch: Default::default(),
            coverage: RTree::new(),
            dirty: DirtyNavTiles::default(),
            obstacles: obstacle::ObstacleTracking::default(),
            baker: None,
            baker_generation: 0,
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
        let mut grid = Self::new_with_profile(config, mesh.agent_profile())?;
        let tiles = grid::split_mesh(config, mesh)?;
        grid.prepare_batch(
            tiles,
            hodox::TileOwner {
                region: 0,
                instance: 0,
                generation: 1,
            },
        )?;
        grid.decide_batch(true).map_err(NavTileError::Publication)?;
        for (link, kind) in mesh.resolved_links().iter().zip(mesh.traversal_kinds()) {
            let id =
                grid.add_off_mesh_link(link.declaration.link, link.declaration.max_snap_distance)?;
            if kind != crate::NavTraversalKind::Linear {
                grid.motions.insert(
                    id,
                    crate::traversal::LinkMotion {
                        kind,
                        ..Default::default()
                    },
                );
            }
        }
        Ok(grid)
    }

    /// The grid configuration expressed in the current local basis.
    #[must_use]
    pub fn config(&self) -> NavTileConfig {
        self.bake_config().translated(self.source_to_local.xz())
    }

    #[must_use]
    pub fn tile_count(&self) -> usize {
        self.tiles.len()
    }

    #[must_use]
    /// Inspect the committed product, or a prepublication product at a vacant coordinate.
    pub fn tile(&self, coord: NavTileCoord) -> Option<&NavMeshTile3d> {
        self.tiles
            .get(&coord)
            .or_else(|| self.staged.as_ref()?.items.get(&coord)?.as_ref())
            .map(Arc::as_ref)
    }

    /// Iterates over the currently published, nonempty tiles in unspecified order.
    pub fn tiles(&self) -> impl Iterator<Item = (NavTileCoord, &NavMeshTile3d)> {
        self.tiles
            .iter()
            .map(|(&coord, tile)| (coord, tile.as_ref()))
    }

    /// Latest completed producer generation, including products waiting for the
    /// next fixed tick. Use `view()` for the committed geometry.
    #[must_use]
    pub fn tile_generation(&self, coord: NavTileCoord) -> Option<u64> {
        if let Some((_, tile)) = self.completed.get(&coord) {
            return tile.as_ref().map(|t| t.generation());
        }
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
        let slot = TileSlot::anonymous(epoch, true);
        let previous = self.publish(
            coord,
            Some(tile),
            -self.source_to_local,
            epoch,
            0,
            slot.product_owner(),
        )?;
        self.dirty.cancel(coord, self.source_config);
        self.set_slot(coord, slot);
        if let Some(footprint) = self.obstacle_footprint(coord) {
            self.queue_tile(coord, Some(footprint))?;
        }
        Ok(previous)
    }

    /// Removes a published tile and its connections to its neighbors.
    pub fn remove_tile(&mut self, coord: NavTileCoord) -> Option<NavMeshTile3d> {
        let owner = self.slots.get(&coord)?.product_owner();
        let previous = self.publish(coord, None, DVec3::ZERO, 0, 0, owner).ok()?;
        self.dirty.cancel(coord, self.source_config);
        self.remove_slot(coord);
        previous
    }

    /// Binds a baker to this scene. In-flight work is requeued for the new baker.
    #[must_use]
    pub fn with_baker(mut self, baker: impl NavTileBaker) -> Self {
        self.set_baker(baker);
        self
    }

    /// Replaces the scene baker, requeuing running jobs and dropping old completions.
    pub fn set_baker(&mut self, baker: impl NavTileBaker) {
        self.install_baker(Arc::new(baker));
    }

    fn bake_config(&self) -> NavTileConfig {
        self.baker.as_ref().map_or(self.source_config, |b| b.frame)
    }

    fn install_baker(&mut self, baker: Arc<dyn NavTileBaker>) {
        let old = self.bake_config();
        let source = dispatch::BakeSource::new(baker, self.source_config);
        let frame = source.frame;
        self.baker = Some(source);
        if old.tile_border != frame.tile_border {
            let mut union = frame;
            union.tile_border = old.tile_border.max(frame.tile_border);
            self.expand_obstacle_coverage(union);
        }
        self.baker_generation = self.baker_generation.wrapping_add(1);
        self.completed.clear();
        self.dirty.requeue_running(self.source_config);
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
            self.slots[&coord].product_owner(),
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
            self.runtime.record_projection_change();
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
            self.set_slot(coord, TileSlot::anonymous(generation, false));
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
        if let Some(slot) = self.slots.remove(&coord) {
            self.coverage.remove(&coord.index_point());
            if slot.loaded && self.tiles.is_empty() && !self.slots.values().any(|s| s.loaded) {
                self.profile_bound = false;
            }
        }
    }

    fn finish_slot(&mut self, coord: NavTileCoord, published: bool) {
        if let Some(slot) = self.slots.get(&coord).copied() {
            // A successful empty bake can still have source coverage under a door.
            if self.tiles.contains_key(&coord)
                || matches!(slot.ownership, SlotOwnership::External(_))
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
        self.obstacles
            .intersecting(self.bake_config().context(coord))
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
        owner: hodox::TileOwner,
    ) -> Result<Option<NavMeshTile3d>, NavTileError> {
        self.prepare_product(
            coord,
            &mut tile,
            input_to_source,
            generation,
            obstacle_revision,
        )?;
        self.publish_product(coord, tile.as_ref(), owner)?;
        Ok(self
            .install(coord, tile.map(Arc::new))
            .map(Arc::unwrap_or_clone))
    }
    fn prepare_product(
        &self,
        coord: NavTileCoord,
        tile: &mut Option<NavMeshTile3d>,
        input_to_source: DVec3,
        generation: u64,
        obstacle_revision: u64,
    ) -> Result<(), NavTileError> {
        let bounds = self
            .source_config
            .tile_bounds(coord)
            .ok_or(NavTileError::InvalidBounds(coord))?;
        if let Some(tile) = tile {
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
            tile.publication =
                fresh_publication().ok_or(NavTileError::GenerationExhausted(coord))?;
            tile.generation = generation;
            tile.obstacle_revision = obstacle_revision;
        }
        Ok(())
    }
    fn install(
        &mut self,
        coord: NavTileCoord,
        tile: Option<Arc<NavMeshTile3d>>,
    ) -> Option<Arc<NavMeshTile3d>> {
        self.completed.remove(&coord);
        let previous = match tile {
            Some(tile) => {
                self.profile_bound = true;
                self.tiles.insert(coord, tile)
            }
            None => self.tiles.remove(&coord),
        };
        if previous.is_some() != self.tiles.contains_key(&coord) {
            self.failure_watch.take();
        }
        if previous.is_some() {
            self.refresh_link_endpoints(coord);
        }
        if previous.is_some() || self.tiles.contains_key(&coord) {
            self.record_surface_change(coord);
        }
        previous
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

#[derive(Debug, Clone)]
struct TileBatch {
    owner: hodox::TileOwner,
    profile: hodox::identity::AgentProfile,
    items: BTreeMap<NavTileCoord, Option<Arc<NavMeshTile3d>>>,
    next_border: u64,
    revision: u64,
}
/// Exclusive synchronous publication. The projection is private to this guard
/// until acceptance. Dropping it cancels only the transaction it prepared.
#[must_use]
pub struct NavTileReplacement3d<'a> {
    grid: &'a mut TiledNavMesh3d,
    translation: DVec3,
    pending: bool,
}
impl NavTileReplacement3d<'_> {
    pub fn grid(&self) -> &TiledNavMesh3d {
        self.grid
    }

    /// Products already have source coordinates. Only change the final projection.
    pub fn sync_world_origin(&mut self, origin: &WorldOriginOffset3d) {
        self.translation = -DVec3::from_array(origin.accumulated_offset);
    }

    pub fn decide_batch(mut self, accept: bool) -> Result<(), NavTileError> {
        if accept {
            let candidate = self
                .grid
                .provisional_view()
                .ok_or(NavTileError::Publication(
                    hodox::TransactionError::StaleToken,
                ))?;
            validate_projection(&candidate, self.translation)?;
        }
        self.grid
            .decide_batch(accept)
            .map_err(NavTileError::Publication)?;
        self.pending = false;
        if accept {
            // No intervening writes are possible between validating the candidate
            // and shifting the accepted root under this exclusive borrow.
            self.grid.set_source_to_local(self.translation);
        }
        Ok(())
    }
}
impl Drop for NavTileReplacement3d<'_> {
    fn drop(&mut self) {
        if self.pending {
            let _ = self.grid.decide_batch(false);
        }
    }
}
fn validate_projection(view: &hodox::NavView3d, translation: DVec3) -> Result<(), NavTileError> {
    if !translation.is_finite() {
        return Err(NavTileError::InvalidConfig);
    }
    if *view.origin() != crate::query::to_h(-translation) && view.pose_revision().0 == u64::MAX {
        return Err(NavTileError::Publication(
            hodox::TransactionError::RevisionExhausted,
        ));
    }
    Ok(())
}
impl TiledNavMesh3d {
    /// Zero tile allowance keeps immediate masks active without spending rebuild work.
    pub fn set_carve_budget(&mut self, tiles: usize, limits: hodox::CarveBudget) {
        self.carve_budget = (tiles, limits);
    }
    /// Source-space footprint, including the portion removed by a replacement or a carve.
    pub fn source_tile_bounds(&self, coord: NavTileCoord) -> Option<NavTileBounds> {
        self.source_config.tile_bounds(coord)
    }
    /// Read the staged product without exposing it to normal queries or steering.
    pub fn provisional_view(&self) -> Option<hodox::NavView3d> {
        self.runtime.world.provisional_view()
    }
    pub fn prepare_batch(
        &mut self,
        tiles: impl IntoIterator<Item = (NavTileCoord, NavMeshTile3d)>,
        owner: hodox::TileOwner,
    ) -> Result<(), NavTileError> {
        self.prepare_tile_replacement(tiles, owner, [])
    }

    /// Stages new tiles and withdrawals in one portal transaction. Incoming tiles win
    /// overlaps. Withdrawals apply only to slots still owned by the supplied old owner.
    /// Queries retain the previous mesh until [`Self::decide_batch`] accepts the batch.
    pub fn prepare_tile_replacement(
        &mut self,
        tiles: impl IntoIterator<Item = (NavTileCoord, NavMeshTile3d)>,
        owner: hodox::TileOwner,
        outgoing: impl IntoIterator<Item = (NavTileCoord, hodox::TileOwner)>,
    ) -> Result<(), NavTileError> {
        self.stage_replacement(tiles, owner, outgoing, -self.source_to_local)
    }

    fn require_idle(&self) -> Result<(), NavTileError> {
        if self.staged.is_some() || self.provisional_view().is_some() {
            return Err(NavTileError::Publication(
                hodox::TransactionError::ProvisionalConflict,
            ));
        }
        Ok(())
    }

    /// Synchronize a projection-only publication without moving another producer's batch.
    pub fn try_sync_world_origin(
        &mut self,
        origin: &WorldOriginOffset3d,
    ) -> Result<(), NavTileError> {
        self.require_idle()?;
        let translation = -DVec3::from_array(origin.accumulated_offset);
        validate_projection(&self.view(), translation)?;
        self.set_source_to_local(translation);
        Ok(())
    }

    /// Interpret incoming geometry in the requested local basis. Committed queries
    /// and the provisional view remain in the current basis until acceptance.
    pub fn prepare_tile_replacement_at_origin(
        &mut self,
        tiles: impl IntoIterator<Item = (NavTileCoord, NavMeshTile3d)>,
        owner: hodox::TileOwner,
        outgoing: impl IntoIterator<Item = (NavTileCoord, hodox::TileOwner)>,
        origin: &WorldOriginOffset3d,
    ) -> Result<NavTileReplacement3d<'_>, NavTileError> {
        let translation = -DVec3::from_array(origin.accumulated_offset);
        validate_projection(&self.view(), translation)?;
        self.stage_replacement(tiles, owner, outgoing, -translation)?;
        Ok(NavTileReplacement3d {
            grid: self,
            translation,
            pending: true,
        })
    }

    fn stage_replacement(
        &mut self,
        tiles: impl IntoIterator<Item = (NavTileCoord, NavMeshTile3d)>,
        owner: hodox::TileOwner,
        outgoing: impl IntoIterator<Item = (NavTileCoord, hodox::TileOwner)>,
        input_to_source: DVec3,
    ) -> Result<(), NavTileError> {
        self.require_idle()?;
        let mut items = BTreeMap::new();
        let mut revision = self.tile_revision;
        for (coord, tile) in tiles {
            if items.contains_key(&coord) {
                return Err(NavTileError::DuplicateCoord(coord));
            }
            revision = revision
                .checked_add(1)
                .ok_or(NavTileError::GenerationExhausted(coord))?;
            let mut tile = Some(tile);
            self.prepare_product(coord, &mut tile, input_to_source, revision, 0)?;
            items.insert(coord, tile.map(Arc::new));
        }
        // Withdraw obsolete coordinates in the same provisional transaction.
        for (coord, previous) in outgoing {
            if self
                .slots
                .get(&coord)
                .is_some_and(|s| s.ownership == SlotOwnership::External(previous))
            {
                items.entry(coord).or_insert(None);
            }
        }
        self.surface_revision
            .checked_add(items.len() as u64)
            .ok_or(NavTileError::Publication(
                hodox::TransactionError::RevisionExhausted,
            ))?;
        let (tx, next_border, profile) = self.products(&items, owner)?;
        self.runtime
            .stage(
                tx,
                items
                    .iter()
                    .filter_map(|(&coord, t)| t.as_ref().map(|_| coord.into())),
                owner,
            )
            .map_err(NavTileError::Publication)?;
        self.staged = Some(TileBatch {
            owner,
            profile,
            items,
            next_border,
            revision,
        });
        Ok(())
    }
    #[cfg(feature = "scene-runtime")]
    pub(crate) fn staged_owner(&self) -> Option<hodox::TileOwner> {
        self.staged.as_ref().map(|batch| batch.owner)
    }
    /// Resolve the currently staged batch for a synchronous owner.
    pub fn decide_batch(&mut self, accept: bool) -> Result<(), hodox::TransactionError> {
        self.runtime.decide(accept)?;
        let batch = self.staged.take().expect("paired provisional resources");
        if accept {
            self.next_border = batch.next_border;
            self.runtime.profile = batch.profile;
            self.tile_revision = self.tile_revision.max(batch.revision);
            for (coord, tile) in batch.items {
                self.dirty.cancel(coord, self.source_config);
                let Some(tile) = tile else {
                    self.install(coord, None);
                    self.remove_slot(coord);
                    continue;
                };
                self.set_slot(
                    coord,
                    TileSlot {
                        epoch: tile.generation,
                        ownership: SlotOwnership::External(batch.owner),
                        loaded: true,
                    },
                );
                self.install(coord, Some(tile));
                if let Some(footprint) = self.obstacle_footprint(coord) {
                    let _ = self.queue_tile(coord, Some(footprint));
                }
            }
        }
        Ok(())
    }
    pub fn retire_owned(&mut self, coord: NavTileCoord, owner: hodox::TileOwner) -> bool {
        self.retire_slot(coord, owner) == crate::runtime::Retirement::Retired
    }
    pub(crate) fn retire_slot(
        &mut self,
        coord: NavTileCoord,
        owner: hodox::TileOwner,
    ) -> crate::runtime::Retirement {
        use crate::runtime::Retirement::*;
        if self
            .slots
            .get(&coord)
            .is_none_or(|slot| slot.ownership != SlotOwnership::External(owner))
        {
            return StaleOwner;
        }
        if self.tiles.contains_key(&coord) {
            match self.runtime.retire(coord.into(), owner) {
                Retired => (),
                other => return other,
            }
        }
        self.dirty.cancel(coord, self.source_config);
        self.install(coord, None);
        self.remove_slot(coord);
        Retired
    }
}

#[cfg(all(test, feature = "scene-runtime"))]
#[test]
fn cancellation_retains_safety_and_retirement_checks_the_owner() {
    use hodox::{TileOwner, verim::DVec3 as Point};
    let coord = NavTileCoord::new(0, 0);
    let tile = || {
        NavMeshTile3d::new(
            NavMesh3dAsset::new(
                vec![glam::Vec3::ZERO, glam::Vec3::X * 8., glam::Vec3::Z * 8.],
                vec![[0, 1, 2]],
            )
            .unwrap(),
        )
    };
    let mut grid = TiledNavMesh3d::default();
    let old = TileOwner {
        region: 1,
        instance: 1,
        generation: 1,
    };
    let new = TileOwner {
        generation: 2,
        ..old
    };
    grid.prepare_batch([(coord, tile())], old).unwrap();
    assert!(grid.view().tile(coord.into()).is_none());
    grid.decide_batch(true).unwrap();
    grid.prepare_batch([(coord, tile())], new).unwrap();
    assert_eq!(grid.view().tile_owner(coord.into()), Some(old));
    grid.runtime
        .replace_obstacles(std::iter::once(hodox::DynamicObstacle::aabb(
            Point::ZERO,
            Point::splat(1.),
        )))
        .unwrap();
    grid.decide_batch(false).unwrap();
    assert!(!grid.view().masked_faces(coord.into()).is_empty());
    assert_eq!(grid.view().tile_owner(coord.into()), Some(old));
    grid.prepare_batch([(coord, tile())], new).unwrap();
    grid.decide_batch(true).unwrap();
    assert!(!grid.retire_owned(coord, old));
    assert_eq!(grid.view().tile_owner(coord.into()), Some(new));
}

pub(crate) fn fresh_publication() -> Option<u64> {
    static NEXT_PUBLICATION: AtomicU64 = AtomicU64::new(1);
    NEXT_PUBLICATION
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
}
