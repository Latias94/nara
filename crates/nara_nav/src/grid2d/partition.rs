mod authored;
mod query;
use super::tilemap::{self, Cursor, Dilation, SyncScope, TilePatch};
use super::{GridCell, GridNav2d, GridNavError, GridPathOptions, PADDING, TOPOLOGY, queries};
use glam::Vec2;
#[cfg(test)]
use h::GridScratch;
pub use hodox_grid::GridCell as GlobalGridCell;
use hodox_grid::{self as h, ChunkCoord, ChunkedGrid, GridChunk, GridError};
use nara_asset::tilemap::{TileRect, TilemapConsumer, TilemapMutationLog, TilemapSnapshot};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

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
    #[error("the authored tile rectangle has invalid or unrepresentable logical bounds")]
    InvalidTileRect,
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
    unified: ChunkedGrid,
    cardinal: OnceLock<ChunkedGrid>,
    projection: h::GridProjection,
    chunks: Arc<BTreeMap<NavChunkCoord2d, ResidentChunk>>,
    pub(crate) staged: Option<(NavChunkCoord2d, GridNav2d)>,
    dirty: Arc<BTreeSet<ChunkCoord>>,
    revision: u64,
}

/// Committed residency, ownership, terrain, and tilemap cursors at one rollback point.
#[derive(Clone, Debug)]
pub struct PartitionedGridSnapshot2d {
    dimensions: (u32, u32),
    projection: h::GridProjection,
    unified: h::GridSnapshot,
    chunks: Arc<BTreeMap<NavChunkCoord2d, ResidentChunk>>,
    dirty: Arc<BTreeSet<ChunkCoord>>,
    revision: u64,
}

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
        Self::with_projection(
            chunk_width,
            chunk_height,
            TOPOLOGY,
            queries::projection(world_origin, cell_size),
        )
    }
    pub fn with_projection(
        chunk_width: u32,
        chunk_height: u32,
        topology: h::GridTopology,
        projection: h::GridProjection,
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
        super::projection::validate(projection, topology, chunk_width, chunk_height)
            .map_err(|_| PartitionedGridNavError::InvalidGeometry)?;
        Ok(Self {
            chunk_width,
            chunk_height,
            projection,
            cardinal: OnceLock::new(),
            unified: ChunkedGrid::new(topology, if direct { chunk_width as u16 } else { 64 })
                .expect("valid page side"),
            chunks: Default::default(),
            staged: None,
            dirty: Default::default(),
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
        super::projection::scale(self.projection)
    }

    #[must_use]
    pub const fn world_origin(&self) -> Vec2 {
        let [x, y] = super::projection::origin(self.projection);
        Vec2::new(x as f32, y as f32)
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
        let chunk = self.chunks.get(&coord)?;
        let mut edited = chunk.grid.clone();
        let result = f(&mut edited);
        if !edited.layout.matches(chunk.grid.layout) {
            return None;
        }
        Arc::make_mut(&mut self.chunks).get_mut(&coord)?.grid = edited;
        self.sync_chunk(coord);
        Some(result)
    }

    /// World anchor of local cell zero in this chunk's projection.
    pub fn chunk_origin_world(&self, coord: NavChunkCoord2d) -> Vec2 {
        Vec2::from_array(super::projection::origin(self.chunk_projection(coord)).map(|v| v as f32))
    }
    pub(crate) fn chunk_projection(&self, coord: NavChunkCoord2d) -> h::GridProjection {
        use h::GridProjection::*;
        let x = f64::from(coord.x) * f64::from(self.chunk_width);
        let y = f64::from(coord.y) * f64::from(self.chunk_height);
        let mut p = self.projection;
        let basis = super::projection::at_zero(p);
        let zero = basis.cell_center(GlobalGridCell::default());
        let dx = basis.cell_center(GlobalGridCell::new(1, 0)) - zero;
        let dy = basis.cell_center(GlobalGridCell::new(0, 1)) - zero;
        match &mut p {
            Orthogonal { origin, cell_size } => {
                *origin += h::verim::DVec2::new(x * cell_size.x, y * cell_size.y)
            }
            IsoDiamond { origin, .. } | HexPointy { origin, .. } | HexFlat { origin, .. } => {
                *origin += dx * x + dy * y
            }
        }
        p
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
        super::projection::center(self.projection, cell)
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
        let previous = Arc::make_mut(&mut self.chunks).insert(coord, grid.into());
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
            || grid.cell_size() != self.cell_size()
        {
            return Err(PartitionedGridNavError::ChunkLayoutMismatch {
                width: grid.width(),
                height: grid.height(),
                expected_width: self.chunk_width,
                expected_height: self.chunk_height,
            });
        }
        if self.unified.topology() != grid.topology()
            || super::projection::at_zero(self.projection)
                != super::projection::at_zero(grid.projection())
        {
            return Err(PartitionedGridNavError::InvalidGeometry);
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
        if self.direct() {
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
        let grid = GridNav2d::with_projection(
            self.chunk_width,
            self.chunk_height,
            self.unified.topology(),
            self.chunk_projection(coord),
        )?;
        Arc::make_mut(&mut self.chunks).insert(coord, grid.into());
        self.sync_chunk(coord);
        Ok(())
    }

    /// Unmounts `coord`, immediately rendering its region unresident and non-walkable.
    pub fn unmount_chunk(&mut self, coord: NavChunkCoord2d) -> Option<GridNav2d> {
        if !self.chunks.contains_key(&coord) {
            return None;
        }
        let removed = Arc::make_mut(&mut self.chunks).remove(&coord)?;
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
        Arc::make_mut(&mut self.chunks).insert(
            coord,
            ResidentChunk {
                grid,
                owner: Some(owner),
            },
        );
        self.publish_owned(coord);
    }
    // The bridge consumes its own publication immediately. Earlier gameplay
    // edits remain pending even when they touch the same backing page.
    #[cfg(feature = "scene-runtime")]
    fn publish_owned(&mut self, coord: NavChunkCoord2d) {
        self.write_chunk(coord);
        self.unified.clear_dirty_chunks();
    }
    #[cfg(feature = "scene-runtime")]
    pub(crate) fn unmount_owned(
        &mut self,
        coord: NavChunkCoord2d,
        owner: nara_scene::SceneActivationKey,
    ) -> bool {
        if self
            .chunks
            .get(&coord)
            .is_none_or(|c| c.owner != Some(owner))
        {
            return false;
        }
        Arc::make_mut(&mut self.chunks).remove(&coord);
        self.publish_owned(coord);
        true
    }

    fn tile_bounds(&self, coord: NavChunkCoord2d) -> Result<TileRect, GridNavError> {
        let (ox, oy) = tilemap::tile_origin(self.world_origin(), self.cell_size())?;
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
        self.update_with_budget(log, agent_radius, GridNav2d::MAX_CELLS, false)
    }

    /// Refresh every resident chunk, even when the mutation log is idle.
    pub fn rebuild_tilemap(
        &mut self,
        log: &TilemapMutationLog,
        agent_radius: f32,
    ) -> Result<usize, GridNavError> {
        self.update_with_budget(log, agent_radius, GridNav2d::MAX_CELLS, true)
    }

    fn update_with_budget(
        &mut self,
        log: &TilemapMutationLog,
        agent_radius: f32,
        max_cells: usize,
        rebuild: bool,
    ) -> Result<usize, GridNavError> {
        if !agent_radius.is_finite() || agent_radius < 0. {
            return Err(GridNavError::InvalidAgentRadius);
        }
        if self.projection != queries::projection(self.world_origin(), self.cell_size()) {
            return Err(GridNavError::InvalidTilemapGrid);
        }
        tilemap::tile_origin(self.world_origin(), self.cell_size())?;
        let dilation = Dilation::new(agent_radius, self.cell_size());
        for attempt in 0..=tilemap::MAX_OPTIMISTIC_RETRIES {
            let mut state = log.snapshot();
            if state.tile_size() != Vec2::splat(self.cell_size()) {
                return Err(GridNavError::InvalidTilemapGrid);
            }
            // On idle ticks validate coverage without cloning either directory.
            if !rebuild
                && state.pending(TilemapConsumer::Nav).is_none()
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
                self.prepare_update(log, &state, dilation, max_cells, rebuild)?
            } else {
                let captured = state.clone();
                drop(state);
                let prepared = self.prepare_update(log, &captured, dilation, max_cells, rebuild)?;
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
        rebuild: bool,
    ) -> Result<(Self, usize), GridNavError> {
        let mut scanned = 0usize;
        let mut plan = Vec::new();
        for (&coord, chunk) in self.chunks.iter() {
            let bounds = self.tile_bounds(coord)?;
            let output = if rebuild {
                Some(bounds)
            } else {
                TilePatch::partition_output(&chunk.grid, log, state, bounds, dilation)
            };
            if let Some(rect) = output {
                scanned = scanned
                    .checked_add(tilemap::area(rect))
                    .filter(|&n| n <= max_cells)
                    .ok_or(GridNavError::InvalidDimensions { max_cells })?;
            }
            plan.push((coord, bounds, output));
        }
        let mut staged = self.clone();
        let mut writes = Vec::new();
        for (coord, bounds, output) in plan {
            let grid = &mut Arc::make_mut(&mut staged.chunks)
                .get_mut(&coord)
                .unwrap()
                .grid;
            grid.tilemap_agent_radius = Some(dilation.agent_radius);
            grid.tilemap = Some(Cursor::committed(log, state, SyncScope::Partition(bounds)));
            if let Some(output) = output {
                // Only one halo is live at a time, even when all residents overlap.
                TilePatch::partition(state, output, dilation)?.apply(grid, bounds);
                if self.direct() {
                    staged.sync_chunk(coord);
                } else {
                    for y in output.min.1..=output.max.1 {
                        for x in output.min.0..=output.max.0 {
                            let local =
                                GridCell::new((x - bounds.min.0) as u32, (y - bounds.min.1) as u32);
                            if let Some(c) = self.compose_global_cell(coord, local) {
                                writes.push((c, grid.grid.get_cell(local.graph()).unwrap()));
                            }
                        }
                    }
                    staged.revision = staged.revision.wrapping_add(1);
                }
            }
        }
        if !writes.is_empty() {
            staged.cardinal.take();
            staged
                .unified
                .edit_batch(writes)
                .expect("resident partition patch");
            staged.collect_dirty();
        }
        Ok((staged, scanned))
    }

    fn collect_dirty(&mut self) {
        Arc::make_mut(&mut self.dirty).extend(self.unified.take_dirty_chunks());
    }
    fn sync_chunk(&mut self, coord: NavChunkCoord2d) {
        self.write_chunk(coord);
        self.collect_dirty();
    }
    fn write_chunk(&mut self, coord: NavChunkCoord2d) {
        // Local rebuilds cannot see adjacent chunks. Moving a resident also
        // invalidates its coverage, even if the log has no pending edits.
        if let Some(cursor) = self.chunk(coord).and_then(|g| g.tilemap.as_ref())
            && Some(cursor.scope) != self.tile_bounds(coord).ok().map(SyncScope::Partition)
        {
            Arc::make_mut(&mut self.chunks)
                .get_mut(&coord)
                .unwrap()
                .grid
                .tilemap = None;
        }
        self.revision = self.revision.wrapping_add(1);
        self.cardinal.take();
        if self.direct() {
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
                self.unified
                    .mount_chunk(key, page)
                    .expect("addressable page");
            }
        }
    }

    fn direct(&self) -> bool {
        self.chunk_width == self.chunk_height && self.chunk_width <= 64
    }

    /// Validate residency before modifying either directory. Each local and unified
    /// page is rebuilt at most once, including pages spanning multiple residents.
    pub fn edit_batch(&mut self, edits: &[(GlobalGridCell, h::CellData)]) -> Result<(), GridError> {
        if edits.is_empty() {
            return Ok(());
        }
        let mut groups = BTreeMap::new();
        for &(cell, data) in edits {
            let (coord, local) = self.split_global_cell(cell).ok_or(GridError::OutOfBounds)?;
            if !self.chunks.contains_key(&coord) {
                return Err(GridError::OutOfBounds);
            }
            groups
                .entry(coord)
                .or_insert_with(Vec::new)
                .push((local, data));
        }
        self.cardinal.take();
        let revision = self.revision.wrapping_add(edits.len() as u64);
        if !self.direct() {
            self.unified.edit_batch(edits.iter().copied())?;
            self.collect_dirty();
        }
        for (coord, group) in groups {
            Arc::make_mut(&mut self.chunks)
                .get_mut(&coord)
                .unwrap()
                .grid
                .edit_batch(&group)
                .expect("validated resident");
            if self.direct() {
                self.sync_chunk(coord);
            }
        }
        self.revision = revision;
        Ok(())
    }

    fn edit_cell(
        &mut self,
        cell: GlobalGridCell,
        write: impl FnOnce(&mut GridNav2d, GridCell) -> bool,
    ) -> bool {
        let Some((coord, local)) = self.split_global_cell(cell) else {
            return false;
        };
        if !self.chunks.contains_key(&coord) {
            return false;
        }
        let direct = self.direct();
        let Some(chunk) = Arc::make_mut(&mut self.chunks).get_mut(&coord) else {
            return false;
        };
        if !write(&mut chunk.grid, local) {
            return false;
        }
        if direct {
            self.sync_chunk(coord);
        } else {
            let data = chunk
                .grid
                .grid
                .get_cell(local.graph())
                .expect("resident cell");
            self.cardinal.take();
            self.unified.set_cell(cell, data).expect("resident page");
            self.collect_dirty();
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
    pub fn as_hodox_grid(&self) -> &ChunkedGrid {
        &self.unified
    }
    pub fn topology(&self) -> h::GridTopology {
        self.unified.topology()
    }
    pub fn projection(&self) -> h::GridProjection {
        self.projection
    }
    pub fn digest(&self) -> [u8; 32] {
        self.unified.digest()
    }
    pub fn capture_snapshot(&self) -> PartitionedGridSnapshot2d {
        PartitionedGridSnapshot2d {
            dimensions: (self.chunk_width, self.chunk_height),
            projection: self.projection,
            unified: self.unified.capture_snapshot(),
            chunks: self.chunks.clone(),
            dirty: self.dirty.clone(),
            revision: self.revision,
        }
    }
    /// Restore the committed partition and revision exactly between publications.
    pub fn restore_snapshot(
        &mut self,
        snapshot: &PartitionedGridSnapshot2d,
    ) -> Result<(), PartitionedGridNavError> {
        if self.staged.is_some() {
            return Err(PartitionedGridNavError::StagedPublishPending);
        }
        (self.chunk_width, self.chunk_height) = snapshot.dimensions;
        self.projection = snapshot.projection;
        self.chunks = snapshot.chunks.clone();
        self.unified.restore_snapshot(&snapshot.unified);
        self.cardinal.take();
        self.dirty.clone_from(&snapshot.dirty);
        self.revision = snapshot.revision;
        Ok(())
    }
    /// Unified Hodox page addresses touched since the last drain or clear.
    pub fn dirty_chunks(&self) -> &BTreeSet<ChunkCoord> {
        &self.dirty
    }
    pub fn take_dirty_chunks(&mut self) -> BTreeSet<ChunkCoord> {
        Arc::unwrap_or_clone(std::mem::take(&mut self.dirty))
    }
    pub fn clear_dirty_chunks(&mut self) {
        self.dirty = Default::default();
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

    #[test]
    fn misses_keep_snapshot_directory_shared() {
        let mut nav = PartitionedGridNav2d::new(2, 2, 1., Vec2::ZERO).unwrap();
        nav.mount_open_chunk(Default::default()).unwrap();
        let snapshot = nav.capture_snapshot();
        let absent = NavChunkCoord2d::new(-1, 0);
        assert!(nav.edit_chunk(absent, |_| ()).is_none());
        assert!(nav.unmount_chunk(absent).is_none());
        assert!(!nav.set_blocked(GlobalGridCell::new(-1, 0), true));
        assert!(Arc::ptr_eq(&nav.chunks, &snapshot.chunks));
    }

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
    fn signed_partition_opacity_survives_sparse_halos_and_snapshot_resync() {
        for radius in [1., 900.] {
            let mut nav = PartitionedGridNav2d::new(67, 3, 1., Vec2::ZERO).unwrap();
            for x in [-1, 0] {
                nav.mount_open_chunk(NavChunkCoord2d::new(x, 0)).unwrap();
            }
            let c = |x| GlobalGridCell::new(x, 1);
            let log = obstacle(-1, 1);
            log.record(
                (-65, 1),
                TileDefinition {
                    solid: true,
                    ..Default::default()
                },
            );
            nav.set_opaque(c(-65), false);
            nav.set_opaque(c(65), true);
            nav.update_tilemap_region(&log, radius).unwrap();
            assert_eq!(nav.rebuild_tilemap(&log, radius).unwrap(), 402);
            assert!(nav.is_opaque(c(-1)) && !nav.is_walkable(c(-1), 1));
            assert!(!nav.has_line_of_sight(c(-3), c(1)));
            assert!(!nav.is_opaque(c(0)) && !nav.is_walkable(c(0), 1));
            let saved = nav.capture_snapshot();
            nav.set_opaque(c(-65), true);
            nav.set_opaque(c(65), false);
            log.record((-1, 1), TileDefinition::default());
            nav.update_tilemap_region(&log, radius).unwrap();
            assert!(!nav.is_opaque(c(-1)));
            assert!(nav.has_line_of_sight(c(-3), c(1)));
            nav.restore_snapshot(&saved).unwrap();
            assert!(nav.is_opaque(c(-1)));
            nav.update_tilemap_region(&log, radius).unwrap();
            assert!(!nav.is_opaque(c(-1)) && !nav.is_opaque(c(-65)) && nav.is_opaque(c(65)));
        }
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
            nav.update_with_budget(&log, 900., 3603, false),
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
