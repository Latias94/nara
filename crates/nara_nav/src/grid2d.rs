//! Mutable XY grids with integer movement costs and deterministic row-major ties.

use glam::Vec2;
use hodox_grid::{
    CellData, ChunkCoord, ChunkedGrid, CornerCutting, GridChunk, GridProjection, GridTopology,
};

mod cook;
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

pub use hodox_grid::{FovOptions, GridFlowField, GridScratch, RadiusMetric};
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
    projection: GridProjection,
    topology: GridTopology,
}

impl Layout {
    fn contains(self, cell: GridCell) -> bool {
        cell.x < self.width && cell.y < self.height
    }

    fn world_to_cell(self, world: Vec2) -> Option<GridCell> {
        let cell = self
            .projection
            .world_to_cell(hodox_grid::verim::DVec2::new(
                world.x.into(),
                world.y.into(),
            ))?;
        let local = GridCell::local(cell);
        self.contains(local).then_some(local)
    }

    fn matches(self, other: Self) -> bool {
        self == other
            && projection::origin(self.projection).map(f64::to_bits)
                == projection::origin(other.projection).map(f64::to_bits)
    }
}

/// A sealed snapshot includes the exact geometry and dilation configuration.
#[derive(Clone, Debug)]
pub struct GridSnapshot2d {
    layout: Layout,
    hodox: hodox_grid::GridSnapshot,
    tilemap_agent_radius: Option<f32>,
    manual_opacity: std::sync::Arc<Vec<bool>>,
}

// Budget every page as independently writable, even when open templates are shared.
// Include the clearance byte, page metadata and directory entries for the lazy cardinal view.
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

/// A bounded logical grid. New cells are open, cost 10 and use area bit 1.
/// The default orthogonal map uses a lower-left origin. Hex origins are centers.
/// Automatic tilemap mutation logs require square orthogonal cells.
/// Attach to a tilemap entity with a mutation log for automatic local obstacle updates
/// by Nav2dPlugin. The radius defaults to zero until the first explicit tilemap update.
#[derive(Clone, Debug, nara_ecs::Component)]
pub struct GridNav2d {
    tilemap: Option<tilemap::Cursor>,
    tilemap_agent_radius: Option<f32>,
    manual_opacity: std::sync::Arc<Vec<bool>>,
    cardinal: std::sync::OnceLock<ChunkedGrid>,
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
        Self::projected(
            width,
            height,
            TOPOLOGY,
            queries::projection(origin, cell_size),
            max_cells,
        )
    }

    /// The domain is non-negative logical coordinates `[0, width) × [0, height)`.
    /// Hex grids use axial (q, r) cells. For signed authored tile rectangles use
    /// [PartitionedGridNav2d::from_tile_projection].
    pub fn with_projection(
        width: u32,
        height: u32,
        topology: GridTopology,
        projection: GridProjection,
    ) -> Result<Self, GridNavError> {
        Self::projected(width, height, topology, projection, Self::MAX_CELLS)
    }

    fn projected(
        width: u32,
        height: u32,
        topology: GridTopology,
        projection: GridProjection,
        max_cells: usize,
    ) -> Result<Self, GridNavError> {
        let max_cells = max_cells.min(Self::MAX_CELLS);
        let side = page_side(width, height, max_cells)
            .ok_or(GridNavError::InvalidDimensions { max_cells })?;
        projection::validate(projection, topology, width, height)?;
        let mut grid = ChunkedGrid::new(topology, side as u16).expect("clamped chunk size");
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
            manual_opacity: Default::default(),
            // Preserve allocation-free first queries on pristine maps. Writes
            // drop this cache and never reconstruct it until a cardinal query.
            cardinal: if matches!(topology, GridTopology::Square8 { .. }) {
                search::cardinal_view(&grid).into()
            } else {
                Default::default()
            },
            layout: Layout {
                width,
                height,
                projection,
                topology,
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
    pub fn topology(&self) -> GridTopology {
        self.layout.topology
    }
    /// Horizontal tile extent for squares, circumradius for hexes.
    pub fn cell_size(&self) -> f32 {
        projection::scale(self.projection())
    }
    pub fn origin(&self) -> Vec2 {
        Vec2::from_array(projection::origin(self.projection()).map(|x| x as f32))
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
        Some(projection::center(self.projection(), cell.graph()))
    }

    /// Atomically replace whole cells, including a manual opacity override.
    /// Duplicate entries count as writes, last value wins.
    pub fn edit_batch(
        &mut self,
        edits: &[(GridCell, CellData)],
    ) -> Result<(), hodox_grid::GridError> {
        if edits.iter().any(|(c, _)| !self.layout.contains(*c)) {
            return Err(hodox_grid::GridError::OutOfBounds);
        }
        self.replace_cells(edits.iter().map(|(c, data)| (c.graph(), *data)))?;
        if !edits.is_empty() {
            let width = self.layout.width;
            let mask = self.opacity_mask();
            for &(c, _) in edits {
                mask[(c.y * width + c.x) as usize] = true;
            }
        }
        Ok(())
    }

    fn apply_cell_edits(
        cardinal: &mut std::sync::OnceLock<ChunkedGrid>,
        grid: &mut ChunkedGrid,
        revision: &mut u64,
        edits: impl ExactSizeIterator<Item = (GlobalGridCell, CellData)>,
    ) -> Result<(), hodox_grid::GridError> {
        let count = edits.len();
        if count != 0 {
            cardinal.take();
            grid.edit_batch(edits)?;
            *revision = revision.wrapping_add(count as u64);
        }
        Ok(())
    }

    fn replace_cells(
        &mut self,
        edits: impl ExactSizeIterator<Item = (GlobalGridCell, CellData)>,
    ) -> Result<(), hodox_grid::GridError> {
        Self::apply_cell_edits(
            &mut self.cardinal,
            &mut self.grid,
            &mut self.revision,
            edits,
        )
    }

    pub(super) fn apply_tilemap_patch(
        &mut self,
        bounds: nara_asset::tilemap::TileRect,
        output: nara_asset::tilemap::TileRect,
        blocked: impl Fn(i32, i32) -> bool,
        opaque: &[bool],
    ) {
        let (left, bottom) = output.min;
        let width = (output.max.0 - left + 1) as usize;
        let count = tilemap::area(output);
        let Self {
            manual_opacity,
            cardinal,
            layout,
            grid,
            revision,
            ..
        } = self;
        // The iterator owns its read snapshot. Hodox drops it after grouping
        // writes, before making the first edited page mutable.
        let source = grid.clone();
        let manual = manual_opacity.as_slice();
        let stride = layout.width as usize;
        let edits = (0..count).map(move |i| {
            let x = left + (i % width) as i32;
            let y = bottom + (i / width) as i32;
            let cell = GlobalGridCell::new(x - bounds.min.0, y - bounds.min.1);
            let mut data = source.get_cell(cell).expect("resident patch");
            data.blocked = blocked(x, y);
            if !manual
                .get(cell.y as usize * stride + cell.x as usize)
                .copied()
                .unwrap_or(false)
            {
                data.opaque = opaque[i];
            }
            (cell, data)
        });
        Self::apply_cell_edits(cardinal, grid, revision, edits).expect("resident patch");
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
        self.cardinal.take();
        write(&mut self.grid, a, b).expect("resident rectangle");
        self.advance_revision(1);
        true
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

    // The cell stores the effective value. The mask records whether that value
    // was authored manually (including an explicit transparent override).
    fn opacity_mask(&mut self) -> &mut [bool] {
        let mask = std::sync::Arc::make_mut(&mut self.manual_opacity);
        mask.resize((self.layout.width * self.layout.height) as usize, false);
        mask
    }

    /// Override tile opacity, including across subsequent tilemap rebuilds.
    pub fn set_opaque(&mut self, cell: GridCell, opaque: bool) -> bool {
        self.set_rect_opaque(cell, cell, opaque)
    }

    pub fn set_rect_opaque(&mut self, min: GridCell, max: GridCell, opaque: bool) -> bool {
        if !self.edit(min, max, |g, a, b| g.set_rect_opaque(a, b, opaque)) {
            return false;
        }
        let width = self.layout.width;
        let mask = self.opacity_mask();
        for y in min.y..=max.y {
            mask[(y * width + min.x) as usize..=(y * width + max.x) as usize].fill(true);
        }
        true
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
            manual_opacity: self.manual_opacity.clone(),
        }
    }

    /// Restore terrain and radius, advancing the host revision once. The next
    /// tilemap sync reconciles the restored terrain with the current log.
    pub fn restore_snapshot(&mut self, snapshot: &GridSnapshot2d) -> Result<(), GridNavError> {
        if !self.layout.matches(snapshot.layout) {
            return Err(GridNavError::SnapshotLayoutMismatch);
        }
        self.grid.restore_snapshot(&snapshot.hodox);
        self.cardinal.take();
        self.tilemap_agent_radius = snapshot.tilemap_agent_radius;
        self.manual_opacity.clone_from(&snapshot.manual_opacity);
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
