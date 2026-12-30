//! Mutable XY grids with integer movement costs and deterministic row-major ties.

use glam::Vec2;
use hodox_grid::{CellData, ChunkCoord, ChunkedGrid, CornerCutting, GridChunk, GridTopology};

mod partition;
mod projection;
mod queries;
mod search;
mod tilemap;
pub use partition::{
    GlobalGridCell, NavChunkCoord2d, PartitionedGridNav2d, PartitionedGridNavError,
    PartitionedGridPath2d, PartitionedGridSnapshot2d,
};
pub use projection::{TileGridProjectionExt, cell_to_hex_axial, hex_axial_to_cell};
pub use search::{GridPath2d, GridPathOptions};
pub(crate) use tilemap::sync_tilemap_grids;

pub use hodox_grid::{GridFlowField, GridScratch, GridSnapshot as GridSnapshot2d};
pub use queries::FlowField2d;

const TOPOLOGY: GridTopology = GridTopology::Square8 {
    corner_cutting: CornerCutting::Never,
};
const PADDING: CellData = CellData {
    blocked: true,
    opaque: true,
    cost: 10,
    area_mask: 0,
};
const OPEN: CellData = CellData {
    blocked: false,
    opaque: false,
    cost: 10,
    area_mask: 1,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GridCell {
    pub x: u32,
    pub y: u32,
}

impl GridCell {
    pub const fn new(x: u32, y: u32) -> Self {
        Self { x, y }
    }

    // Only admitted local coordinates are converted to signed graph cells.
    fn graph(self) -> GlobalGridCell {
        GlobalGridCell::new(self.x as i32, self.y as i32)
    }
    fn local(cell: GlobalGridCell) -> Self {
        Self::new(cell.x as u32, cell.y as u32)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GridNavError {
    #[error("grid dimensions must be positive and fit within {max_cells} cells")]
    InvalidDimensions { max_cells: usize },
    #[error("grid requires finite world bounds and a positive finite cell size")]
    InvalidGeometry,
    #[error(
        "grid must match the tile size and have tile-aligned bounds within the tile coordinate range"
    )]
    InvalidTilemapGrid,
    #[error("agent radius must be finite and non-negative")]
    InvalidAgentRadius,
    #[error("could not allocate grid storage")]
    Allocate(#[from] std::collections::TryReserveError),
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Layout {
    width: u32,
    height: u32,
    origin: Vec2,
    cell_size: f32,
}

impl Layout {
    fn contains(self, cell: GridCell) -> bool {
        cell.x < self.width && cell.y < self.height
    }

    fn world_to_cell(self, world: Vec2) -> Option<GridCell> {
        let local = (world.as_dvec2() - self.origin.as_dvec2()) / f64::from(self.cell_size);
        if local.x >= 0.0
            && local.y >= 0.0
            && local.x < f64::from(self.width)
            && local.y < f64::from(self.height)
        {
            Some(GridCell::new(local.x as u32, local.y as u32))
        } else {
            None
        }
    }
}

/// A rectangular grid with a lower-left origin. New cells are open, cost 10 and use area bit 1.
/// Attach to a tilemap entity with a mutation log for automatic local obstacle updates
/// by Nav2dPlugin. The radius defaults to zero until the first explicit tilemap update.
#[derive(Clone, Debug, nara_ecs::Component)]
pub struct GridNav2d {
    tilemap: Option<tilemap::Cursor>,
    layout: Layout,
    grid: ChunkedGrid,
    revision: u64,
}

impl GridNav2d {
    /// Hard allocation ceiling. A level can request a smaller budget via [Self::with_max_cells].
    pub const MAX_CELLS: usize = 4 * 1024 * 1024;

    pub fn new(
        width: u32,
        height: u32,
        cell_size: f32,
        origin: Vec2,
    ) -> Result<Self, GridNavError> {
        Self::with_max_cells(width, height, cell_size, origin, Self::MAX_CELLS)
    }

    pub fn with_max_cells(
        width: u32,
        height: u32,
        cell_size: f32,
        origin: Vec2,
        max_cells: usize,
    ) -> Result<Self, GridNavError> {
        let max_cells = max_cells.min(Self::MAX_CELLS);
        let count = u64::from(width) * u64::from(height);
        if count == 0 || count > max_cells as u64 {
            return Err(GridNavError::InvalidDimensions { max_cells });
        }
        let end = origin + Vec2::new(width as f32, height as f32) * cell_size;
        if cell_size <= 0.0 || !end.is_finite() || !origin.is_finite() || !end.cmpgt(origin).all() {
            return Err(GridNavError::InvalidGeometry);
        }
        let side = width.max(height).clamp(1, 64);
        let mut grid = ChunkedGrid::new(TOPOLOGY, side as u16).expect("clamped chunk size");
        // Reuse equal page shapes, including long, thin maps with mostly padding.
        let mut templates = [None, None, None, None];
        for y in 0..height.div_ceil(side) {
            for x in 0..width.div_ceil(side) {
                let w = (width - x * side).min(side);
                let h = (height - y * side).min(side);
                let slot = usize::from(w < side) + 2 * usize::from(h < side);
                let page = &mut templates[slot];
                if page.is_none() {
                    let mut cells = Vec::new();
                    cells.try_reserve_exact((side * side) as usize)?;
                    cells.extend((0..side * side).map(|i| {
                        if i % side < w && i / side < h {
                            OPEN
                        } else {
                            PADDING
                        }
                    }));
                    *page = Some(std::sync::Arc::new(
                        GridChunk::new(side as u16, cells).expect("square page"),
                    ));
                }
                grid.mount_chunk(
                    ChunkCoord::new(x as i32, y as i32),
                    page.as_ref().unwrap().clone(),
                )
                .expect("bounded page");
            }
        }
        Ok(Self {
            tilemap: None,
            layout: Layout {
                width,
                height,
                origin,
                cell_size,
            },
            grid,
            revision: 0,
        })
    }

    pub fn width(&self) -> u32 {
        self.layout.width
    }
    pub fn height(&self) -> u32 {
        self.layout.height
    }
    pub fn cell_size(&self) -> f32 {
        self.layout.cell_size
    }
    pub fn origin(&self) -> Vec2 {
        self.layout.origin
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn world_to_cell(&self, world: Vec2) -> Option<GridCell> {
        self.layout.world_to_cell(world)
    }

    /// World position at the center of the cell.
    pub fn cell_to_world(&self, cell: GridCell) -> Option<Vec2> {
        if !self.layout.contains(cell) {
            return None;
        }
        let center = Vec2::new(cell.x as f32 + 0.5, cell.y as f32 + 0.5);
        Some(self.origin() + center * self.cell_size())
    }

    fn edit(
        &mut self,
        min: GridCell,
        max: GridCell,
        write: impl FnOnce(
            &mut ChunkedGrid,
            GlobalGridCell,
            GlobalGridCell,
        ) -> Result<(), hodox_grid::GridError>,
    ) -> bool {
        if min.x > max.x || min.y > max.y || !self.layout.contains(max) {
            return false;
        }
        write(&mut self.grid, min.graph(), max.graph()).expect("resident rectangle");
        self.advance_revision(1);
        true
    }

    fn advance_revision(&mut self, count: u64) {
        self.revision = self.revision.wrapping_add(count);
    }

    /// Every accepted write advances the revision, including a repeated value.
    pub fn set_blocked(&mut self, cell: GridCell, blocked: bool) -> bool {
        self.set_rect_blocked(cell, cell, blocked)
    }

    /// Cost to enter this cell. Zero blocks traversal. A diagonal costs 1.4 times
    /// the cardinal cost rounded to the nearest integer.
    pub fn set_cost(&mut self, cell: GridCell, cost: u16) -> bool {
        self.edit(cell, cell, |g, a, b| g.set_rect_cost(a, b, cost))
    }

    pub fn set_area_mask(&mut self, cell: GridCell, area_mask: u32) -> bool {
        self.edit(cell, cell, |g, a, b| g.set_rect_area_mask(a, b, area_mask))
    }

    pub fn set_rect_blocked(&mut self, min: GridCell, max: GridCell, blocked: bool) -> bool {
        self.edit(min, max, |g, a, b| g.set_rect_blocked(a, b, blocked))
    }

    pub fn set_opaque(&mut self, cell: GridCell, opaque: bool) -> bool {
        self.set_rect_opaque(cell, cell, opaque)
    }

    pub fn set_rect_opaque(&mut self, min: GridCell, max: GridCell, opaque: bool) -> bool {
        self.edit(min, max, |g, a, b| g.set_rect_opaque(a, b, opaque))
    }

    pub fn is_opaque(&self, cell: GridCell) -> bool {
        !self.layout.contains(cell) || self.grid.get_cell(cell.graph()).is_none_or(|v| v.opaque)
    }

    pub fn is_walkable(&self, cell: GridCell, mask: u32) -> bool {
        self.layout.contains(cell)
            && self
                .grid
                .get_cell(cell.graph())
                .is_some_and(|v| v.is_passable(mask))
    }

    pub fn as_hodox_grid(&self) -> &ChunkedGrid {
        &self.grid
    }
    pub fn digest(&self) -> [u8; 32] {
        self.grid.digest()
    }
    pub fn capture_snapshot(&self) -> GridSnapshot2d {
        self.grid.capture_snapshot()
    }

    /// Restore Hodox terrain and tracking exactly. Advance the host revision once
    /// and invalidate tilemap synchronization. Reject incompatible pages or padding.
    pub fn restore_snapshot(&mut self, snapshot: &GridSnapshot2d) -> bool {
        let mut candidate = self.grid.clone();
        candidate.restore_snapshot(snapshot);
        if candidate.topology() != TOPOLOGY
            || candidate.chunk_size() != self.grid.chunk_size()
            || !candidate
                .resident_chunks()
                .keys()
                .eq(self.grid.resident_chunks().keys())
        {
            return false;
        }
        let n = u32::from(candidate.chunk_size());
        for (key, page) in candidate.resident_chunks() {
            let w = self.width() - key.x as u32 * n;
            let h = self.height() - key.y as u32 * n;
            if (w < n || h < n)
                && page
                    .cells()
                    .iter()
                    .enumerate()
                    .any(|(i, c)| (i as u32 % n >= w || i as u32 / n >= h) && *c != PADDING)
            {
                return false;
            }
        }
        self.grid = candidate;
        self.tilemap = None;
        self.advance_revision(1);
        true
    }
}

#[test]
fn weighted_summaries_follow_masks_block_batches_and_edits() {
    let mut grid = GridNav2d::new(3, 1, 1., Vec2::ZERO).unwrap();
    let center = GridCell::new(1, 0);
    grid.set_cost(center, 3);
    grid.set_area_mask(center, 6);
    assert_eq!(grid.as_hodox_grid().cost_range_for_mask(1), Some((10, 10)));
    assert_eq!(grid.as_hodox_grid().cost_range_for_mask(2), Some((3, 3)));
    assert_eq!(grid.as_hodox_grid().cost_range_for_mask(5), Some((3, 10)));
    grid.set_rect_blocked(center, center, true);
    assert_eq!(grid.as_hodox_grid().cost_range_for_mask(6), None);
    grid.set_blocked(center, false);
    grid.set_cost(center, 30);
    assert_eq!(grid.as_hodox_grid().cost_range_for_mask(7), Some((10, 30)));
    grid.set_cost(center, 0);
    assert_eq!(grid.as_hodox_grid().cost_range_for_mask(7), Some((10, 10)));
}
