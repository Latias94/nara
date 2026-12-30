use super::{
    GridCell, GridNav2d, GridNavError, GridPathOptions, PADDING, TOPOLOGY, queries,
    search::{Search, filter},
};
use glam::{DVec2, Vec2};
pub use hodox_grid::GridCell as GlobalGridCell;
use hodox_grid::{self as h, ChunkCoord, ChunkedGrid, GridChunk, GridError, GridScratch};
use std::collections::BTreeMap;

/// Signed 2D navigation chunk coordinate spanning negative and positive regions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NavChunkCoord2d {
    pub x: i32,
    pub y: i32,
}

impl NavChunkCoord2d {
    #[must_use]
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

/// Path solved across one or more resident chunks of a [`PartitionedGridNav2d`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionedGridPath2d {
    /// Includes both endpoints, or a single cell when start equals goal.
    pub cells: Vec<GlobalGridCell>,
    pub total_cost: u64,
    pub expansions: usize,
}

/// Configuration or chunk-mounting errors for [`PartitionedGridNav2d`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PartitionedGridNavError {
    #[error("chunk dimensions must be positive and fit within {max_cells} cells")]
    InvalidChunkDimensions { max_cells: usize },
    #[error("partitioned grid requires a finite origin and positive finite cell size")]
    InvalidGeometry,
    #[error(
        "chunk layout ({width}x{height}) mismatches partition ({expected_width}x{expected_height})"
    )]
    ChunkLayoutMismatch {
        width: u32,
        height: u32,
        expected_width: u32,
        expected_height: u32,
    },
}

#[derive(Clone, Debug)]
struct ResidentChunk {
    grid: GridNav2d,
    #[cfg(feature = "scene-runtime")]
    owner: Option<nara_scene::SceneActivationKey>,
}
impl From<GridNav2d> for ResidentChunk {
    fn from(grid: GridNav2d) -> Self {
        Self {
            grid,
            #[cfg(feature = "scene-runtime")]
            owner: None,
        }
    }
}

/// Residency-gated multi-chunk 2D grid navigation surface.
///
/// Cells belonging to unresident (unloaded) chunks are strictly non-walkable and block both
/// cardinal and diagonal traversal. Adjacent resident chunks—including across negative and
/// positive coordinates—stitch via Euclidean chunk addressing (`div_euclid` / `rem_euclid`).
#[derive(Clone, Debug, nara_ecs::Resource)]
pub struct PartitionedGridNav2d {
    chunk_width: u32,
    chunk_height: u32,
    cell_size: f32,
    world_origin: Vec2,
    unified: ChunkedGrid,
    chunks: BTreeMap<NavChunkCoord2d, ResidentChunk>,
    pub(crate) staged: Option<(NavChunkCoord2d, GridNav2d)>,
    revision: u64,
}

/// Committed residency, ownership, terrain, and tilemap cursors at one rollback point.
#[derive(Clone, Debug)]
pub struct PartitionedGridSnapshot2d(PartitionedGridNav2d);

impl PartitionedGridNav2d {
    pub fn new(
        chunk_width: u32,
        chunk_height: u32,
        cell_size: f32,
        world_origin: Vec2,
    ) -> Result<Self, PartitionedGridNavError> {
        let count = u64::from(chunk_width) * u64::from(chunk_height);
        if count == 0 || count > GridNav2d::MAX_CELLS as u64 {
            return Err(PartitionedGridNavError::InvalidChunkDimensions {
                max_cells: GridNav2d::MAX_CELLS,
            });
        }
        if !cell_size.is_finite() || cell_size <= 0.0 || !world_origin.is_finite() {
            return Err(PartitionedGridNavError::InvalidGeometry);
        }
        Ok(Self {
            chunk_width,
            chunk_height,
            cell_size,
            world_origin,
            unified: ChunkedGrid::new(
                TOPOLOGY,
                if chunk_width == chunk_height && chunk_width <= 64 {
                    chunk_width as u16
                } else {
                    64
                },
            )
            .expect("valid page side"),
            chunks: BTreeMap::new(),
            staged: None,
            revision: 0,
        })
    }

    #[must_use]
    pub const fn chunk_width(&self) -> u32 {
        self.chunk_width
    }

    #[must_use]
    pub const fn chunk_height(&self) -> u32 {
        self.chunk_height
    }

    #[must_use]
    pub const fn cell_size(&self) -> f32 {
        self.cell_size
    }

    #[must_use]
    pub const fn world_origin(&self) -> Vec2 {
        self.world_origin
    }

    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    #[must_use]
    pub fn resident_chunk_count(&self) -> usize {
        self.chunks.len()
    }

    #[must_use]
    /// Includes prepared chunks during PrePublish. Iteration and lookup stay committed.
    pub fn is_chunk_resident(&self, coord: NavChunkCoord2d) -> bool {
        self.chunks.contains_key(&coord) || self.staged.as_ref().is_some_and(|(c, _)| *c == coord)
    }

    pub fn resident_chunks(&self) -> impl Iterator<Item = NavChunkCoord2d> + '_ {
        self.chunks.keys().copied()
    }

    #[must_use]
    pub fn chunk(&self, coord: NavChunkCoord2d) -> Option<&GridNav2d> {
        self.chunks.get(&coord).map(|c| &c.grid)
    }

    /// Publish only after the callback completes with the same layout. A panic
    /// or an incompatible replacement leaves both committed views untouched.
    pub fn edit_chunk<R>(
        &mut self,
        coord: NavChunkCoord2d,
        f: impl FnOnce(&mut GridNav2d) -> R,
    ) -> Option<R> {
        let chunk = self.chunks.get_mut(&coord)?;
        let mut edited = chunk.grid.clone();
        let result = f(&mut edited);
        if edited.layout != chunk.grid.layout {
            return None;
        }
        chunk.grid = edited;
        self.sync_chunk(coord);
        Some(result)
    }

    /// Lower-left world origin of `coord`.
    #[must_use]
    pub fn chunk_origin_world(&self, coord: NavChunkCoord2d) -> Vec2 {
        let offset = DVec2::new(
            f64::from(coord.x) * f64::from(self.chunk_width) * f64::from(self.cell_size),
            f64::from(coord.y) * f64::from(self.chunk_height) * f64::from(self.cell_size),
        );
        (self.world_origin.as_dvec2() + offset).as_vec2()
    }

    /// Maps a signed global cell to `(chunk, local_cell)` using Euclidean division.
    #[must_use]
    pub fn split_global_cell(&self, cell: GlobalGridCell) -> Option<(NavChunkCoord2d, GridCell)> {
        let width = i64::from(self.chunk_width);
        let height = i64::from(self.chunk_height);
        let cx = i32::try_from(i64::from(cell.x).div_euclid(width)).ok()?;
        let cy = i32::try_from(i64::from(cell.y).div_euclid(height)).ok()?;
        let lx = i64::from(cell.x).rem_euclid(width) as u32;
        let ly = i64::from(cell.y).rem_euclid(height) as u32;
        Some((NavChunkCoord2d::new(cx, cy), GridCell::new(lx, ly)))
    }

    /// Maps `(chunk, local_cell)` back to its signed global cell coordinate.
    #[must_use]
    pub fn compose_global_cell(
        &self,
        coord: NavChunkCoord2d,
        local: GridCell,
    ) -> Option<GlobalGridCell> {
        if local.x >= self.chunk_width || local.y >= self.chunk_height {
            return None;
        }
        let gx =
            i32::try_from(i64::from(coord.x) * i64::from(self.chunk_width) + i64::from(local.x))
                .ok()?;
        let gy =
            i32::try_from(i64::from(coord.y) * i64::from(self.chunk_height) + i64::from(local.y))
                .ok()?;
        Some(GlobalGridCell::new(gx, gy))
    }

    /// Maps a 2D world position to its signed global cell via floored division.
    #[must_use]
    pub fn world_to_global_cell(&self, world: Vec2) -> Option<GlobalGridCell> {
        if !world.is_finite() {
            return None;
        }
        let local = (world.as_dvec2() - self.world_origin.as_dvec2()) / f64::from(self.cell_size);
        let fx = local.x.floor();
        let fy = local.y.floor();
        let bounds = f64::from(i32::MIN)..=f64::from(i32::MAX);
        if !bounds.contains(&fx) || !bounds.contains(&fy) {
            return None;
        }
        Some(GlobalGridCell::new(fx as i32, fy as i32))
    }

    /// Returns the world-space center of `cell`.
    #[must_use]
    pub fn global_cell_to_world(&self, cell: GlobalGridCell) -> Vec2 {
        let center = DVec2::new(f64::from(cell.x) + 0.5, f64::from(cell.y) + 0.5);
        (self.world_origin.as_dvec2() + center * f64::from(self.cell_size)).as_vec2()
    }

    /// Returns the owning chunk coordinate for a finite world position.
    #[must_use]
    pub fn world_to_chunk(&self, world: Vec2) -> Option<NavChunkCoord2d> {
        self.world_to_global_cell(world)
            .and_then(|cell| self.split_global_cell(cell))
            .map(|(coord, _)| coord)
    }

    /// Mounts a prepared chunk grid at `coord`, making its passable cells traversable.
    pub fn mount_chunk(
        &mut self,
        coord: NavChunkCoord2d,
        grid: GridNav2d,
    ) -> Result<Option<GridNav2d>, PartitionedGridNavError> {
        let size_tolerance = f32::EPSILON * self.cell_size.max(1.0);
        if grid.width() != self.chunk_width
            || grid.height() != self.chunk_height
            || (grid.cell_size() - self.cell_size).abs() > size_tolerance
        {
            return Err(PartitionedGridNavError::ChunkLayoutMismatch {
                width: grid.width(),
                height: grid.height(),
                expected_width: self.chunk_width,
                expected_height: self.chunk_height,
            });
        }
        let previous = self.chunks.insert(coord, grid.into());
        self.sync_chunk(coord);
        Ok(previous.map(|c| c.grid))
    }

    /// Allocates and mounts an all-open chunk grid at `coord`.
    pub fn mount_open_chunk(&mut self, coord: NavChunkCoord2d) -> Result<(), GridNavError> {
        let grid = GridNav2d::new(
            self.chunk_width,
            self.chunk_height,
            self.cell_size,
            self.chunk_origin_world(coord),
        )?;
        self.chunks.insert(coord, grid.into());
        self.sync_chunk(coord);
        Ok(())
    }

    /// Unmounts `coord`, immediately rendering its region unresident and non-walkable.
    pub fn unmount_chunk(&mut self, coord: NavChunkCoord2d) -> Option<GridNav2d> {
        let removed = self.chunks.remove(&coord)?;
        self.sync_chunk(coord);
        Some(removed.grid)
    }
    #[cfg(feature = "scene-runtime")]
    pub(crate) fn mount_owned(
        &mut self,
        coord: NavChunkCoord2d,
        grid: GridNav2d,
        owner: nara_scene::SceneActivationKey,
    ) {
        self.chunks.insert(
            coord,
            ResidentChunk {
                grid,
                owner: Some(owner),
            },
        );
        self.sync_chunk(coord);
    }
    #[cfg(feature = "scene-runtime")]
    pub(crate) fn unmount_owned(
        &mut self,
        coord: NavChunkCoord2d,
        owner: nara_scene::SceneActivationKey,
    ) -> bool {
        self.chunks
            .get(&coord)
            .is_some_and(|c| c.owner == Some(owner))
            && self.unmount_chunk(coord).is_some()
    }

    /// Apply one locked log snapshot to every intersecting committed chunk.
    /// The log guard keeps its epoch and logical revision stable through commit.
    pub fn update_tilemap_region(
        &mut self,
        log: &nara_asset::tilemap::TilemapMutationLog,
        agent_radius: f32,
    ) -> Result<usize, GridNavError> {
        use super::tilemap::{Cursor, TilePatch, tile_origin};
        use nara_asset::tilemap::{TileRect, TilemapConsumer};
        if !agent_radius.is_finite() || agent_radius < 0. {
            return Err(GridNavError::InvalidAgentRadius);
        }
        let (ox, oy) = tile_origin(self.world_origin, self.cell_size)?;
        let mut state = log.snapshot();
        if state.tile_size() != Vec2::splat(self.cell_size) {
            return Err(GridNavError::InvalidTilemapGrid);
        }
        let mut patches = Vec::new();
        let mut scanned = 0;
        for (&coord, chunk) in &self.chunks {
            let axis = |origin: i32, c: i32, side: u32| {
                let start = i64::from(origin) + i64::from(c) * i64::from(side);
                let end = start + i64::from(side) - 1;
                Ok::<_, GridNavError>((
                    i32::try_from(start).map_err(|_| GridNavError::InvalidTilemapGrid)?,
                    i32::try_from(end).map_err(|_| GridNavError::InvalidTilemapGrid)?,
                ))
            };
            let (x0, x1) = axis(ox, coord.x, self.chunk_width)?;
            let (y0, y1) = axis(oy, coord.y, self.chunk_height)?;
            let bounds = TileRect {
                min: (x0, y0),
                max: (x1, y1),
            };
            if let Some(patch) =
                TilePatch::partition(&chunk.grid, log, &state, bounds, agent_radius)?
            {
                scanned += patch.scanned();
                patches.push((coord, bounds, patch));
            }
        }
        // No fallible preparation remains. Publish local and unified pages under
        // the same exclusive borrow before advancing the shared consumer once.
        for (coord, bounds, patch) in patches {
            patch.apply(&mut self.chunks.get_mut(&coord).unwrap().grid, bounds);
            self.sync_chunk(coord);
        }
        if scanned > 0
            || state.pending(TilemapConsumer::Nav).is_some()
            || state.nav_rebuild_required()
        {
            state.commit(TilemapConsumer::Nav, scanned);
        }
        for chunk in self.chunks.values_mut() {
            chunk.grid.tilemap = Some(Cursor::new(log, &state, agent_radius));
        }
        Ok(scanned)
    }

    fn sync_chunk(&mut self, coord: NavChunkCoord2d) {
        self.revision = self.revision.wrapping_add(1);
        let side = u32::from(self.unified.chunk_size());
        if self.chunk_width == side && self.chunk_height == side {
            let key = ChunkCoord::new(coord.x, coord.y);
            if let Some(chunk) = self.chunks.get(&coord) {
                let page = &chunk.grid.grid.resident_chunks()[&ChunkCoord::default()];
                // A chunk completely outside signed cell space has no graph cells.
                let result = self.unified.mount_chunk(key, page.clone());
                debug_assert!(matches!(result, Ok(()) | Err(GridError::OutOfBounds)));
            } else {
                self.unified.unmount_chunk(key);
            }
        } else {
            self.sync_rect(coord);
        }
    }

    // Each affected page is rebuilt once, preserving neighboring residents.
    // Eviction depends on residency, even for a fully blocked neighboring map.
    fn sync_rect(&mut self, coord: NavChunkCoord2d) {
        let range = |c: i32, n: u32| {
            let base = i64::from(c) * i64::from(n);
            let lo = base.max(i64::from(i32::MIN));
            let hi = (base + i64::from(n) - 1).min(i64::from(i32::MAX));
            (base, lo.div_euclid(64)..=hi.div_euclid(64))
        };
        let (ox, xs) = range(coord.x, self.chunk_width);
        let (oy, ys) = range(coord.y, self.chunk_height);
        let source = self.chunks.get(&coord);
        for py in ys {
            for px in xs.clone() {
                let key = ChunkCoord::new(px as i32, py as i32);
                let (x0, y0) = (px * 64, py * 64);
                if source.is_none() {
                    let first = self
                        .split_global_cell(GlobalGridCell::new(x0 as i32, y0 as i32))
                        .unwrap()
                        .0;
                    let last = self
                        .split_global_cell(GlobalGridCell::new((x0 + 63) as i32, (y0 + 63) as i32))
                        .unwrap()
                        .0;
                    if !self
                        .chunks
                        .range(first..=last)
                        .any(|(c, _)| (first.y..=last.y).contains(&c.y))
                    {
                        self.unified.unmount_chunk(key);
                        continue;
                    }
                }
                let mut cells = self
                    .unified
                    .resident_chunks()
                    .get(&key)
                    .map_or_else(|| vec![PADDING; 4096], |page| page.cells().to_vec());
                for y in y0.max(oy)..(y0 + 64).min(oy + i64::from(self.chunk_height)) {
                    for x in x0.max(ox)..(x0 + 64).min(ox + i64::from(self.chunk_width)) {
                        let local = GlobalGridCell::new((x - ox) as i32, (y - oy) as i32);
                        cells[((y - y0) * 64 + x - x0) as usize] = source
                            .and_then(|chunk| chunk.grid.grid.get_cell(local))
                            .unwrap_or(PADDING);
                    }
                }
                self.unified
                    .mount_chunk(key, GridChunk::new(64, cells).expect("64 by 64 page"))
                    .expect("addressable page");
            }
        }
    }

    fn edit_cell(
        &mut self,
        cell: GlobalGridCell,
        write: impl FnOnce(&mut GridNav2d, GridCell) -> bool,
    ) -> bool {
        let Some((coord, local)) = self.split_global_cell(cell) else {
            return false;
        };
        let Some(chunk) = self.chunks.get_mut(&coord) else {
            return false;
        };
        if !write(&mut chunk.grid, local) {
            return false;
        }
        if self.chunk_width == self.chunk_height && self.chunk_width <= 64 {
            self.sync_chunk(coord);
        } else {
            let data = chunk
                .grid
                .grid
                .get_cell(local.graph())
                .expect("resident cell");
            self.unified.set_cell(cell, data).expect("resident page");
            self.revision = self.revision.wrapping_add(1);
        }
        true
    }
    pub fn set_blocked(&mut self, cell: GlobalGridCell, value: bool) -> bool {
        self.edit_cell(cell, |grid, c| grid.set_blocked(c, value))
    }
    pub fn set_cost(&mut self, cell: GlobalGridCell, value: u16) -> bool {
        self.edit_cell(cell, |grid, c| grid.set_cost(c, value))
    }
    pub fn set_area_mask(&mut self, cell: GlobalGridCell, value: u32) -> bool {
        self.edit_cell(cell, |grid, c| grid.set_area_mask(c, value))
    }
    pub fn set_opaque(&mut self, cell: GlobalGridCell, value: bool) -> bool {
        self.edit_cell(cell, |grid, c| grid.set_opaque(c, value))
    }
    pub fn is_walkable(&self, cell: GlobalGridCell, mask: u32) -> bool {
        self.unified
            .get_cell(cell)
            .is_some_and(|v| v.is_passable(mask))
    }
    pub fn is_opaque(&self, cell: GlobalGridCell) -> bool {
        self.unified.get_cell(cell).is_none_or(|v| v.opaque)
    }
    pub fn is_world_walkable(&self, world: Vec2, mask: u32) -> bool {
        self.world_to_global_cell(world)
            .is_some_and(|c| self.is_walkable(c, mask))
    }
    pub fn find_path_astar(
        &self,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
    ) -> Option<PartitionedGridPath2d> {
        Search::Astar.path(&self.unified, start, goal, options)
    }
    pub fn find_path_jps(
        &self,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
    ) -> Option<PartitionedGridPath2d> {
        Search::Jps.path(&self.unified, start, goal, options)
    }
    pub fn find_world_path(
        &self,
        start_world: Vec2,
        goal_world: Vec2,
        options: GridPathOptions,
    ) -> Option<PartitionedGridPath2d> {
        self.find_path_astar(
            self.world_to_global_cell(start_world)?,
            self.world_to_global_cell(goal_world)?,
            options,
        )
    }
    pub fn as_hodox_grid(&self) -> &ChunkedGrid {
        &self.unified
    }
    pub fn projection(&self) -> h::GridProjection {
        queries::projection(self.world_origin, self.cell_size)
    }
    pub fn digest(&self) -> [u8; 32] {
        self.unified.digest()
    }
    pub fn capture_snapshot(&self) -> PartitionedGridSnapshot2d {
        let mut snapshot = self.clone();
        snapshot.staged = None;
        PartitionedGridSnapshot2d(snapshot)
    }
    /// Restore the committed partition and revision exactly. Discard staged work.
    pub fn restore_snapshot(&mut self, snapshot: &PartitionedGridSnapshot2d) {
        *self = snapshot.0.clone();
    }
    pub fn build_flow_field(&self, goals: &[GlobalGridCell], area_mask: u32) -> h::GridFlowField {
        queries::flow(
            &self.unified,
            goals,
            area_mask,
            self.chunks.len() * (self.chunk_width * self.chunk_height) as usize,
        )
    }
    pub fn compute_reachable(
        &self,
        origin: GlobalGridCell,
        max_cost: u64,
        area_mask: u32,
        scratch: &mut GridScratch,
    ) -> Result<h::ReachableRange, GridError> {
        h::compute_reachable(
            &self.unified,
            origin,
            max_cost,
            &h::AreaMaskRule(filter(area_mask)),
            Default::default(),
            scratch,
        )
    }
    fn resident(&self, cell: GlobalGridCell) -> bool {
        self.split_global_cell(cell)
            .is_some_and(|(coord, _)| self.chunks.contains_key(&coord))
    }
    pub fn has_line_of_sight(&self, from: GlobalGridCell, to: GlobalGridCell) -> bool {
        self.resident(from) && self.resident(to) && queries::sight(&self.unified, from, to)
    }
    pub fn compute_fov_into(
        &self,
        origin: GlobalGridCell,
        max_range: u32,
        out: &mut Vec<GlobalGridCell>,
    ) -> Result<(), GridError> {
        if !self.resident(origin) {
            out.clear();
            return Err(GridError::OutOfBounds);
        }
        queries::buffered(out, |scratch, out| {
            h::compute_fov_square_into(
                &self.unified,
                origin,
                max_range,
                h::RadiusMetric::Chebyshev,
                scratch,
                out,
            )
        })?;
        out.retain(|&c| self.resident(c));
        Ok(())
    }
    pub fn extract_wall_segments_into(
        &self,
        min: GlobalGridCell,
        max: GlobalGridCell,
        out: &mut Vec<h::GridWallSegment>,
    ) -> Result<(), GridError> {
        let clearance = if self
            .chunks
            .values()
            .all(|chunk| chunk.grid.clearance() == h::GridWallClearance::ErodedAgentCenter)
        {
            h::GridWallClearance::ErodedAgentCenter
        } else {
            h::GridWallClearance::SolidBoundary
        };
        queries::buffered(out, |scratch, out| {
            queries::walls(
                &self.unified,
                self.projection(),
                min,
                max,
                clearance,
                scratch,
                out,
            )
        })
    }
}

#[test]
fn partition_obeys_expansion_budget() {
    let mut grid = PartitionedGridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
    grid.mount_open_chunk(Default::default()).unwrap();
    for max_expansions in [1, 0] {
        let path = grid.find_path_astar(
            GlobalGridCell::new(0, 0),
            GlobalGridCell::new(1, 0),
            GridPathOptions {
                max_expansions,
                ..Default::default()
            },
        );
        assert_eq!(path.is_some(), max_expansions == 1);
    }
}
