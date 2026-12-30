use super::tilemap::{self, Cursor, Dilation, SyncScope, TilePatch};
use super::{
    GridCell, GridNav2d, GridNavError, GridPathOptions, PADDING, TOPOLOGY, queries,
    search::{Search, filter},
};
use glam::{DVec2, Vec2};
pub use hodox_grid::GridCell as GlobalGridCell;
use hodox_grid::{self as h, ChunkCoord, ChunkedGrid, GridChunk, GridError, GridScratch};
use nara_asset::tilemap::{TileRect, TilemapConsumer, TilemapMutationLog, TilemapSnapshot};
use std::collections::{BTreeMap, BTreeSet};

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
    #[error("cannot restore during a staged scene publication")]
    StagedPublishPending,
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
    cardinal: ChunkedGrid,
    chunks: BTreeMap<NavChunkCoord2d, ResidentChunk>,
    pub(crate) staged: Option<(NavChunkCoord2d, GridNav2d)>,
    revision: u64,
}

/// Committed residency, ownership, terrain, and tilemap cursors at one rollback point.
#[derive(Clone, Debug)]
pub struct PartitionedGridSnapshot2d(PartitionedGridNav2d);

fn page_range(c: i32, n: u32) -> (i64, std::ops::RangeInclusive<i64>) {
    let base = i64::from(c) * i64::from(n);
    let lo = base.max(i64::from(i32::MIN));
    let hi = (base + i64::from(n) - 1).min(i64::from(i32::MAX));
    (base, lo.div_euclid(64)..=hi.div_euclid(64))
}

impl PartitionedGridNav2d {
    pub fn new(
        chunk_width: u32,
        chunk_height: u32,
        cell_size: f32,
        world_origin: Vec2,
    ) -> Result<Self, PartitionedGridNavError> {
        let direct = chunk_width == chunk_height && chunk_width <= 64;
        let pages = |n: u32| u64::from(n).div_ceil(64);
        if super::page_side(chunk_width, chunk_height, GridNav2d::MAX_CELLS).is_none()
            || (!direct
                && !super::fits_pages(
                    pages(chunk_width) * pages(chunk_height),
                    64,
                    GridNav2d::MAX_CELLS,
                ))
        {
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
            cardinal: ChunkedGrid::new(
                h::GridTopology::Square4,
                if direct { chunk_width as u16 } else { 64 },
            )
            .expect("valid page side"),
            unified: ChunkedGrid::new(TOPOLOGY, if direct { chunk_width as u16 } else { 64 })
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
        if !edited.layout.matches(chunk.grid.layout) {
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

    /// Maps a 2D world position to its signed global cell using Hodox edge ownership.
    #[must_use]
    pub fn world_to_global_cell(&self, world: Vec2) -> Option<GlobalGridCell> {
        self.projection()
            .world_to_cell(h::verim::DVec2::new(world.x.into(), world.y.into()))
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

    /// Mounts a prepared grid with matching dimensions and exactly equal cell size.
    /// The partition supplies world placement, independent of the local origin.
    pub fn mount_chunk(
        &mut self,
        coord: NavChunkCoord2d,
        grid: GridNav2d,
    ) -> Result<Option<GridNav2d>, PartitionedGridNavError> {
        self.validate_mount(coord, &grid)?;
        let previous = self.chunks.insert(coord, grid.into());
        self.sync_chunk(coord);
        Ok(previous.map(|c| c.grid))
    }

    pub(crate) fn validate_mount(
        &self,
        coord: NavChunkCoord2d,
        grid: &GridNav2d,
    ) -> Result<(), PartitionedGridNavError> {
        if grid.width() != self.chunk_width
            || grid.height() != self.chunk_height
            || grid.cell_size() != self.cell_size
        {
            return Err(PartitionedGridNavError::ChunkLayoutMismatch {
                width: grid.width(),
                height: grid.height(),
                expected_width: self.chunk_width,
                expected_height: self.chunk_height,
            });
        }
        if !self.fits_mount(coord) {
            return Err(PartitionedGridNavError::InvalidChunkDimensions {
                max_cells: GridNav2d::MAX_CELLS,
            });
        }
        Ok(())
    }

    // Shared square pages cost no extra cell storage. For copied pages count
    // only new residents, including misaligned rectangles spanning page seams.
    fn fits_mount(&self, coord: NavChunkCoord2d) -> bool {
        if self.chunk_width == self.chunk_height && self.chunk_width <= 64 {
            return true;
        }
        let (_, xs) = page_range(coord.x, self.chunk_width);
        let (_, ys) = page_range(coord.y, self.chunk_height);
        let mut pages = self.unified.resident_chunks().len() as u64;
        for y in ys {
            for x in xs.clone() {
                if !self
                    .unified
                    .is_chunk_resident(ChunkCoord::new(x as i32, y as i32))
                {
                    pages += 1;
                }
            }
        }
        super::fits_pages(pages, 64, GridNav2d::MAX_CELLS)
    }

    /// Allocates and mounts an all-open chunk grid at `coord`.
    pub fn mount_open_chunk(&mut self, coord: NavChunkCoord2d) -> Result<(), GridNavError> {
        if !self.fits_mount(coord) {
            return Err(GridNavError::InvalidDimensions {
                max_cells: GridNav2d::MAX_CELLS,
            });
        }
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

    fn tile_bounds(&self, coord: NavChunkCoord2d) -> Result<TileRect, GridNavError> {
        let (ox, oy) = tilemap::tile_origin(self.world_origin, self.cell_size)?;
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
        Ok(TileRect {
            min: (x0, y0),
            max: (x1, y1),
        })
    }

    /// Stage a single consistent log capture outside the lock, then validate
    /// once and publish both directories together with the Nav acknowledgement.
    pub fn update_tilemap_region(
        &mut self,
        log: &TilemapMutationLog,
        agent_radius: f32,
    ) -> Result<usize, GridNavError> {
        self.update_with_budget(log, agent_radius, GridNav2d::MAX_CELLS)
    }

    fn update_with_budget(
        &mut self,
        log: &TilemapMutationLog,
        agent_radius: f32,
        max_cells: usize,
    ) -> Result<usize, GridNavError> {
        if !agent_radius.is_finite() || agent_radius < 0. {
            return Err(GridNavError::InvalidAgentRadius);
        }
        tilemap::tile_origin(self.world_origin, self.cell_size)?;
        let dilation = Dilation::new(agent_radius, self.cell_size);
        for attempt in 0..=tilemap::MAX_OPTIMISTIC_RETRIES {
            let mut state = log.snapshot();
            if state.tile_size() != Vec2::splat(self.cell_size) {
                return Err(GridNavError::InvalidTilemapGrid);
            }
            // On idle ticks validate coverage without cloning either directory.
            if state.pending(TilemapConsumer::Nav).is_none()
                && !state.nav_rebuild_required()
                && self.chunks.iter().all(|(&coord, chunk)| {
                    chunk.grid.tilemap.is_some()
                        && self.tile_bounds(coord).is_ok_and(|bounds| {
                            TilePatch::partition_output(&chunk.grid, log, &state, bounds, dilation)
                                .is_none()
                        })
                })
            {
                return Ok(0);
            }
            let (mut staged, scanned) = if attempt == tilemap::MAX_OPTIMISTIC_RETRIES {
                // Guarantee progress under continuous edits, as for a local grid.
                self.prepare_update(log, &state, dilation, max_cells)?
            } else {
                let captured = state.clone();
                drop(state);
                let prepared = self.prepare_update(log, &captured, dilation, max_cells)?;
                state = log.snapshot();
                if state.epoch() != captured.epoch()
                    || state.revisions().logical_revision != captured.revisions().logical_revision
                    || state.revisions().nav_rev != captured.revisions().nav_rev
                    || state.nav_rebuild_required() != captured.nav_rebuild_required()
                    || state.tile_size() != captured.tile_size()
                {
                    drop(state);
                    continue;
                }
                prepared
            };
            if scanned > 0
                || state.pending(TilemapConsumer::Nav).is_some()
                || state.nav_rebuild_required()
            {
                state.commit(TilemapConsumer::Nav, scanned);
            }
            std::mem::swap(self, &mut staged);
            drop(state);
            return Ok(scanned);
        }
        Err(GridNavError::InvalidTilemapGrid)
    }

    fn prepare_update(
        &self,
        log: &TilemapMutationLog,
        state: &TilemapSnapshot,
        dilation: Dilation,
        max_cells: usize,
    ) -> Result<(Self, usize), GridNavError> {
        let mut scanned = 0usize;
        let mut plan = Vec::new();
        for (&coord, chunk) in &self.chunks {
            let bounds = self.tile_bounds(coord)?;
            let output = TilePatch::partition_output(&chunk.grid, log, state, bounds, dilation);
            if let Some(rect) = output {
                scanned = scanned
                    .checked_add(tilemap::area(rect))
                    .filter(|&n| n <= max_cells)
                    .ok_or(GridNavError::InvalidDimensions { max_cells })?;
            }
            plan.push((coord, bounds, output));
        }
        let mut staged = self.clone();
        for (coord, bounds, output) in plan {
            let grid = &mut staged.chunks.get_mut(&coord).unwrap().grid;
            grid.tilemap_agent_radius = Some(dilation.agent_radius);
            grid.tilemap = Some(Cursor::committed(log, state, SyncScope::Partition(bounds)));
            if let Some(output) = output {
                // Only one halo is live at a time, even when all residents overlap.
                TilePatch::partition(state, output, dilation)?.apply(grid, bounds);
                staged.sync_chunk(coord);
            }
        }
        Ok((staged, scanned))
    }

    fn sync_chunk(&mut self, coord: NavChunkCoord2d) {
        // Local rebuilds cannot see adjacent chunks. Moving a resident also
        // invalidates its coverage, even if the log has no pending edits.
        if let Some(cursor) = self.chunk(coord).and_then(|g| g.tilemap.as_ref())
            && Some(cursor.scope) != self.tile_bounds(coord).ok().map(SyncScope::Partition)
        {
            self.chunks.get_mut(&coord).unwrap().grid.tilemap = None;
        }
        self.revision = self.revision.wrapping_add(1);
        let side = u32::from(self.unified.chunk_size());
        if self.chunk_width == side && self.chunk_height == side {
            let key = ChunkCoord::new(coord.x, coord.y);
            if let Some(chunk) = self.chunks.get(&coord) {
                let page = &chunk.grid.grid.resident_chunks()[&ChunkCoord::default()];
                // A chunk completely outside signed cell space has no graph cells.
                for grid in [&mut self.unified, &mut self.cardinal] {
                    let result = grid.mount_chunk(key, page.clone());
                    debug_assert!(matches!(result, Ok(()) | Err(GridError::OutOfBounds)));
                }
            } else {
                self.unified.unmount_chunk(key);
                self.cardinal.unmount_chunk(key);
            }
        } else {
            self.sync_rect(coord);
        }
    }

    // Each affected page is rebuilt once, preserving neighboring residents.
    // Eviction depends on residency, even for a fully blocked neighboring map.
    fn sync_rect(&mut self, coord: NavChunkCoord2d) {
        let (ox, xs) = page_range(coord.x, self.chunk_width);
        let (oy, ys) = page_range(coord.y, self.chunk_height);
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
                        self.cardinal.unmount_chunk(key);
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
                let page = std::sync::Arc::new(GridChunk::new(64, cells).expect("64 by 64 page"));
                self.cardinal
                    .mount_chunk(key, page.clone())
                    .expect("addressable page");
                self.unified
                    .mount_chunk(key, page)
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
            self.cardinal.set_cell(cell, data).expect("resident page");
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
    fn search_grid(&self, options: GridPathOptions) -> &ChunkedGrid {
        if options.diagonal {
            &self.unified
        } else {
            &self.cardinal
        }
    }
    pub fn find_path_astar(
        &self,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
    ) -> Option<PartitionedGridPath2d> {
        Search::Astar.path(self.search_grid(options), start, goal, options)
    }
    pub fn find_path_jps(
        &self,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
    ) -> Option<PartitionedGridPath2d> {
        Search::Jps.path(self.search_grid(options), start, goal, options)
    }
    /// Reuse caller-owned storage, returning ScratchTooSmall without resizing it.
    pub fn find_path_astar_into(
        &self,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
        scratch: &mut GridScratch,
        out: &mut Vec<GlobalGridCell>,
    ) -> Result<Option<h::PathStats>, GridError> {
        Search::Astar.path_into(
            self.search_grid(options),
            start,
            goal,
            options,
            scratch,
            out,
        )
    }
    /// Reuse caller-owned storage, returning ScratchTooSmall without resizing it.
    pub fn find_path_jps_into(
        &self,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
        scratch: &mut GridScratch,
        out: &mut Vec<GlobalGridCell>,
    ) -> Result<Option<h::PathStats>, GridError> {
        Search::Jps.path_into(
            self.search_grid(options),
            start,
            goal,
            options,
            scratch,
            out,
        )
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
    /// Restore the committed partition and revision exactly between publications.
    pub fn restore_snapshot(
        &mut self,
        snapshot: &PartitionedGridSnapshot2d,
    ) -> Result<(), PartitionedGridNavError> {
        if self.staged.is_some() {
            return Err(PartitionedGridNavError::StagedPublishPending);
        }
        *self = snapshot.0.clone();
        Ok(())
    }
    /// Unified Hodox page addresses touched since the last drain or clear.
    pub fn dirty_chunks(&self) -> &BTreeSet<ChunkCoord> {
        self.unified.dirty_chunks()
    }
    pub fn take_dirty_chunks(&mut self) -> BTreeSet<ChunkCoord> {
        self.cardinal.clear_dirty_chunks();
        self.unified.take_dirty_chunks()
    }
    pub fn clear_dirty_chunks(&mut self) {
        self.cardinal.clear_dirty_chunks();
        self.unified.clear_dirty_chunks();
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
    /// Choose the clearance convention of the supplied terrain explicitly.
    /// Mixed or manually edited chunks do not imply a common erosion distance.
    pub fn extract_wall_segments_into(
        &self,
        min: GlobalGridCell,
        max: GlobalGridCell,
        clearance: h::GridWallClearance,
        out: &mut Vec<h::GridWallSegment>,
    ) -> Result<(), GridError> {
        queries::buffered(out, |scratch, out| {
            self.extract_wall_segments_with_scratch_into(min, max, clearance, scratch, out)
        })
    }
    pub fn extract_wall_segments_with_scratch_into(
        &self,
        min: GlobalGridCell,
        max: GlobalGridCell,
        clearance: h::GridWallClearance,
        scratch: &mut GridScratch,
        out: &mut Vec<h::GridWallSegment>,
    ) -> Result<(), GridError> {
        queries::walls(
            &self.unified,
            self.projection(),
            min,
            max,
            clearance,
            scratch,
            out,
        )
    }
}

#[test]
fn cardinal_storage_tracks_edits_and_evictions_across_a_seam() {
    for (width, height) in [(4, 4), (5, 3)] {
        let mut nav = PartitionedGridNav2d::new(width, height, 1., Vec2::ZERO).unwrap();
        let right = NavChunkCoord2d::new(1, 0);
        for coord in [Default::default(), right] {
            nav.mount_open_chunk(coord).unwrap();
        }
        let a = GlobalGridCell::new(width as i32 - 1, 1);
        let b = GlobalGridCell::new(width as i32, 1);
        let opts = GridPathOptions {
            diagonal: false,
            max_expansions: 1,
            ..Default::default()
        };
        let mut scratch = GridScratch::with_capacity(64);
        let mut out = Vec::with_capacity(8);
        let ptr = out.as_ptr();
        for _ in 0..4 {
            assert!(
                nav.find_path_astar_into(a, b, opts, &mut scratch, &mut out)
                    .unwrap()
                    .is_some()
            );
            assert_eq!(out, [a, b]);
            assert_eq!(out.as_ptr(), ptr);
            nav.set_blocked(b, true);
            assert!(nav.find_path_astar(a, b, opts).is_none());
            nav.set_blocked(b, false);
        }
        nav.unmount_chunk(right).unwrap();
        assert!(nav.find_path_astar(a, b, opts).is_none());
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

#[cfg(test)]
mod tests {
    use super::*;
    use nara_asset::tilemap::TileDefinition;

    fn obstacle(x: i32, y: i32) -> TilemapMutationLog {
        let log = TilemapMutationLog::new(Vec2::ONE);
        log.record(
            (x, y),
            TileDefinition {
                solid: true,
                ..Default::default()
            },
        );
        log
    }

    #[test]
    fn local_and_moved_cursors_cannot_skip_the_new_halo() {
        let log = obstacle(-1, 1);
        let mut local = GridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
        local.rebuild_tilemap(&log, 1.).unwrap();
        assert!(local.is_walkable(GridCell::new(0, 1), 1));
        let mut nav = PartitionedGridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
        let origin = NavChunkCoord2d::default();
        nav.mount_chunk(origin, local).unwrap();
        assert_eq!(nav.update_tilemap_region(&log, 1.).unwrap(), 16);
        assert!(!nav.is_walkable(GlobalGridCell::new(0, 1), 1));
        nav.edit_chunk(origin, |g| g.rebuild_tilemap(&log, 1.).unwrap())
            .unwrap();
        assert!(nav.is_walkable(GlobalGridCell::new(0, 1), 1));
        assert_eq!(nav.update_tilemap_region(&log, 1.).unwrap(), 16);
        assert!(!nav.is_walkable(GlobalGridCell::new(0, 1), 1));
        let moved = nav.unmount_chunk(origin).unwrap();
        nav.mount_chunk(NavChunkCoord2d::new(1, 0), moved).unwrap();
        assert!(!nav.is_walkable(GlobalGridCell::new(4, 1), 1));
        assert_eq!(nav.update_tilemap_region(&log, 1.).unwrap(), 16);
        assert!(nav.is_walkable(GlobalGridCell::new(4, 1), 1));
        assert_eq!(nav.update_tilemap_region(&log, 1.).unwrap(), 0);
    }

    #[test]
    fn overlapping_halos_stage_only_bounded_output_and_fail_atomically() {
        let mut nav = PartitionedGridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
        for x in 0..256 {
            nav.mount_open_chunk(NavChunkCoord2d::new(x, 0)).unwrap();
        }
        let log = obstacle(0, 1);
        let before = (nav.digest(), nav.revision(), log.revisions());
        assert!(matches!(
            nav.update_with_budget(&log, 900., 3603),
            Err(GridNavError::InvalidDimensions { max_cells: 3603 })
        ));
        assert_eq!((nav.digest(), nav.revision(), log.revisions()), before);
        assert_eq!(nav.update_tilemap_region(&log, 900.).unwrap(), 901 * 4);
        assert_eq!(log.revisions().nav.last_scanned_cells, 901 * 4);
        for x in 0..1024 {
            for y in 0..4 {
                assert_eq!(nav.is_walkable(GlobalGridCell::new(x, y), 1), x > 900);
            }
        }
    }

    #[test]
    fn exact_scale_and_pending_publications_are_protected() {
        let mut nav = PartitionedGridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
        let coord = NavChunkCoord2d::default();
        let incompatible = GridNav2d::new(4, 4, 1. + f32::EPSILON, Vec2::ZERO).unwrap();
        assert!(matches!(
            nav.mount_chunk(coord, incompatible),
            Err(PartitionedGridNavError::ChunkLayoutMismatch { .. })
        ));
        let snapshot = nav.capture_snapshot();
        nav.mount_open_chunk(coord).unwrap();
        nav.staged = Some((
            NavChunkCoord2d::new(1, 0),
            GridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap(),
        ));
        assert_eq!(
            nav.restore_snapshot(&snapshot),
            Err(PartitionedGridNavError::StagedPublishPending)
        );
        assert!(nav.staged.is_some());
        assert!(nav.chunk(coord).is_some());
        nav.staged.take();
        nav.restore_snapshot(&snapshot).unwrap();
        assert_eq!(nav.resident_chunk_count(), 0);
    }

    #[test]
    fn fallback_mount_checks_cumulative_page_cost_before_publication() {
        let mut nav = PartitionedGridNav2d::new(5, 3, 1., Vec2::ZERO).unwrap();
        // Share one template to exercise the worst-case CoW budget cheaply.
        let page = std::sync::Arc::new(GridChunk::new(64, vec![PADDING; 4096]).unwrap());
        let mut count = 0;
        while super::super::fits_pages(count + 1, 64, GridNav2d::MAX_CELLS) {
            nav.unified
                .mount_chunk(ChunkCoord::new(count as i32, 0), page.clone())
                .unwrap();
            count += 1;
        }
        let coord = NavChunkCoord2d::new(-1, 0);
        let grid = GridNav2d::new(5, 3, 1., Vec2::ZERO).unwrap();
        assert!(matches!(
            nav.mount_chunk(coord, grid),
            Err(PartitionedGridNavError::InvalidChunkDimensions { .. })
        ));
        assert!(nav.mount_open_chunk(coord).is_err());
        assert_eq!(nav.resident_chunk_count(), 0);
        assert_eq!(nav.revision(), 0);
    }

    #[test]
    fn streamed_page_tracking_can_be_drained_after_each_publication() {
        let mut nav = PartitionedGridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
        for x in -128..128 {
            let coord = NavChunkCoord2d::new(x, 0);
            nav.mount_open_chunk(coord).unwrap();
            assert_eq!(
                nav.take_dirty_chunks(),
                BTreeSet::from([ChunkCoord::new(x, 0)])
            );
            nav.unmount_chunk(coord).unwrap();
            assert_eq!(nav.dirty_chunks().len(), 1);
            nav.clear_dirty_chunks();
            assert!(nav.dirty_chunks().is_empty());
        }
    }
}
