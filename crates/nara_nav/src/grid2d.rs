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

pub use hodox_grid::{GridFlowField, GridScratch};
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
    #[error("snapshot layout differs from this grid")]
    SnapshotLayoutMismatch,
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
        let cell = queries::projection(self.origin, self.cell_size).world_to_cell(
            hodox_grid::verim::DVec2::new(world.x.into(), world.y.into()),
        )?;
        let local = GridCell::local(cell);
        self.contains(local).then_some(local)
    }

    fn matches(self, other: Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.cell_size.to_bits() == other.cell_size.to_bits()
            && self.origin.to_array().map(f32::to_bits) == other.origin.to_array().map(f32::to_bits)
    }
}

/// A sealed snapshot includes the exact geometry and dilation configuration.
#[derive(Clone, Debug)]
pub struct GridSnapshot2d {
    layout: Layout,
    hodox: hodox_grid::GridSnapshot,
    tilemap_agent_radius: Option<f32>,
}

// Budget every page as independently writable, even when open templates are shared.
// Include the clearance byte, page metadata and directory entries in both topologies.
fn page_bytes(side: u32) -> u64 {
    (size_of::<GridChunk>() + 128) as u64
        + u64::from(side).pow(2) * (size_of::<CellData>() + 1) as u64
}

fn fits_pages(pages: u64, side: u32, max_cells: usize) -> bool {
    let budget = max_cells as u64;
    pages * u64::from(side).pow(2) <= 2 * budget + 64
        && pages * page_bytes(side)
            <= 2 * budget * (size_of::<CellData>() + 1) as u64 + 2 * page_bytes(1)
}

fn page_side(w: u32, h: u32, max_cells: usize) -> Option<u32> {
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > max_cells as u64 {
        return None;
    }
    let pages = |s| u64::from(w.div_ceil(s)) * u64::from(h.div_ceil(s));
    (1..=w.max(h).min(64))
        .filter(|&s| fits_pages(pages(s), s, max_cells))
        .min_by_key(|&s| pages(s) * page_bytes(s))
}

/// A rectangular grid with a lower-left origin. New cells are open, cost 10 and use area bit 1.
/// Attach to a tilemap entity with a mutation log for automatic local obstacle updates
/// by Nav2dPlugin. The radius defaults to zero until the first explicit tilemap update.
#[derive(Clone, Debug, nara_ecs::Component)]
pub struct GridNav2d {
    tilemap: Option<tilemap::Cursor>,
    tilemap_agent_radius: Option<f32>,
    cardinal: ChunkedGrid,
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
        let side = page_side(width, height, max_cells)
            .ok_or(GridNavError::InvalidDimensions { max_cells })?;
        let end = origin + Vec2::new(width as f32, height as f32) * cell_size;
        if cell_size <= 0.0 || !end.is_finite() || !origin.is_finite() || !end.cmpgt(origin).all() {
            return Err(GridNavError::InvalidGeometry);
        }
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
            tilemap_agent_radius: None,
            cardinal: search::cardinal_view(&grid),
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
        let (a, b) = (min.graph(), max.graph());
        let (first, _, _) = self.grid.cell_to_chunk_local(a);
        let (last, _, _) = self.grid.cell_to_chunk_local(b);
        let keys =
            (first.x..=last.x).flat_map(|x| (first.y..=last.y).map(move |y| ChunkCoord::new(x, y)));
        // Release the second directory's references before Arc::make_mut.
        for key in keys.clone() {
            self.cardinal.unmount_chunk(key);
        }
        write(&mut self.grid, a, b).expect("resident rectangle");
        for key in keys {
            self.share_page(key);
        }
        self.advance_revision(1);
        true
    }

    fn share_page(&mut self, key: ChunkCoord) {
        self.cardinal
            .mount_chunk(key, self.grid.resident_chunks()[&key].clone())
            .expect("same page geometry");
    }

    pub fn is_world_walkable(&self, world: Vec2, mask: u32) -> bool {
        self.world_to_cell(world)
            .is_some_and(|c| self.is_walkable(c, mask))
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
        GridSnapshot2d {
            layout: self.layout,
            hodox: self.grid.capture_snapshot(),
            tilemap_agent_radius: self.tilemap_agent_radius,
        }
    }

    /// Restore terrain and radius, advancing the host revision once. The next
    /// tilemap sync reconciles the restored terrain with the current log.
    pub fn restore_snapshot(&mut self, snapshot: &GridSnapshot2d) -> Result<(), GridNavError> {
        if !self.layout.matches(snapshot.layout) {
            return Err(GridNavError::SnapshotLayoutMismatch);
        }
        self.grid.restore_snapshot(&snapshot.hodox);
        self.cardinal = search::cardinal_view(&self.grid);
        self.tilemap_agent_radius = snapshot.tilemap_agent_radius;
        self.tilemap = None;
        self.advance_revision(1);
        Ok(())
    }

    pub fn dirty_chunks(&self) -> &std::collections::BTreeSet<ChunkCoord> {
        self.grid.dirty_chunks()
    }
    pub fn take_dirty_chunks(&mut self) -> std::collections::BTreeSet<ChunkCoord> {
        self.grid.take_dirty_chunks()
    }
    pub fn clear_dirty_chunks(&mut self) {
        self.grid.clear_dirty_chunks();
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

#[test]
fn snapshot_layout_mismatch_is_atomic_even_for_identical_page_shapes() {
    let mut grid = GridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
    grid.set_blocked(GridCell::new(2, 2), true);
    let before = (grid.revision(), grid.digest());
    for (w, h, size, origin) in [
        (4, 3, 1., Vec2::ZERO),
        (3, 4, 1., Vec2::ZERO),
        (4, 4, 1. + f32::EPSILON, Vec2::ZERO),
        (4, 4, 1., Vec2::new(-0., 0.)),
        (4, 4, 1., Vec2::Y),
    ] {
        let snapshot = GridNav2d::new(w, h, size, origin)
            .unwrap()
            .capture_snapshot();
        assert!(matches!(
            grid.restore_snapshot(&snapshot),
            Err(GridNavError::SnapshotLayoutMismatch)
        ));
        assert_eq!((grid.revision(), grid.digest()), before);
        assert!(grid.is_walkable(GridCell::new(3, 3), 1));
    }
}

#[test]
fn page_budget_accounts_for_padding_and_directory_costs() {
    for (w, h) in [(4194304, 1), (1, 4194304)] {
        assert!(matches!(
            GridNav2d::new(w, h, 1., Vec2::ZERO),
            Err(GridNavError::InvalidDimensions { .. })
        ));
        assert!(PartitionedGridNav2d::new(w, h, 1., Vec2::ZERO).is_err());
    }
    for (w, h) in [
        (64, 64),
        (512, 512),
        (49, 25),
        (15, 8),
        (10, 1),
        (3, 1),
        (2, 1),
        (1, 1),
    ] {
        let grid = GridNav2d::new(w, h, 1., Vec2::ZERO).unwrap();
        let side = u32::from(grid.grid.chunk_size());
        let bytes = |n| u64::from(w.div_ceil(n)) * u64::from(h.div_ceil(n)) * page_bytes(n);
        assert_eq!(bytes(side), (1..=64).map(bytes).min().unwrap());
        if w == 64 {
            assert_eq!(side, 64);
            assert_eq!(grid.grid.resident_chunks().len(), 1);
        }
    }
    assert!(GridNav2d::new(200000, 1, 1., Vec2::ZERO).is_ok());
    assert!(PartitionedGridNav2d::new(200000, 1, 1., Vec2::ZERO).is_err());
}
