//! Mutable XY grids with integer movement costs and deterministic row-major ties.

use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    sync::{
        Once,
        atomic::{AtomicBool, Ordering},
    },
};

use glam::{IVec2, Vec2};

mod partition;
mod search;
mod tilemap;
pub use partition::{
    GlobalGridCell, NavChunkCoord2d, PartitionedGridNav2d, PartitionedGridNavError,
    PartitionedGridPath2d,
};
pub use search::{GridPath2d, GridPathOptions};
pub(crate) use tilemap::sync_tilemap_grids;

const DEFAULT_COST: u16 = 10;
const DIRECTIONS: [IVec2; 8] = [
    IVec2::NEG_Y,
    IVec2::NEG_X,
    IVec2::X,
    IVec2::Y,
    IVec2::new(-1, -1),
    IVec2::new(1, -1),
    IVec2::new(-1, 1),
    IVec2::ONE,
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GridCell {
    pub x: u32,
    pub y: u32,
}

impl GridCell {
    pub const fn new(x: u32, y: u32) -> Self {
        Self { x, y }
    }

    fn offset(self, dir: IVec2) -> Self {
        // Underflow wraps outside the admitted dimensions and fails the bounds check.
        Self::new(
            self.x.wrapping_add_signed(dir.x),
            self.y.wrapping_add_signed(dir.y),
        )
    }

    fn direction_to(self, to: Self) -> IVec2 {
        IVec2::new(to.x as i32 - self.x as i32, to.y as i32 - self.y as i32).signum()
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

#[derive(Clone, Copy, Debug)]
struct Layout {
    width: u32,
    height: u32,
    origin: Vec2,
    cell_size: f32,
}

impl Layout {
    fn index(self, cell: GridCell) -> Option<usize> {
        (cell.x < self.width && cell.y < self.height)
            .then(|| (cell.y * self.width + cell.x) as usize)
    }

    fn cell(self, index: usize) -> GridCell {
        GridCell::new(index as u32 % self.width, index as u32 / self.width)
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

#[derive(Debug)]
struct Terrain {
    area_mask: u32,
    cost: u16,
    blocked: AtomicBool,
}

impl Terrain {
    fn passable(&self, mask: u32) -> bool {
        !self.blocked.load(Ordering::Relaxed) && self.cost != 0 && self.area_mask & mask != 0
    }
}

#[derive(Debug)]
struct BlockEdit {
    min: GridCell,
    max: GridCell,
    blocked: bool,
}

/// A rectangular grid with a lower-left origin. New cells are open, cost 10 and use area bit 1.
/// Attach to a tilemap entity with a mutation log for automatic local obstacle updates
/// by Nav2dPlugin. The radius defaults to zero until the first explicit tilemap update.
#[derive(Debug, nara_ecs::Component)]
pub struct GridNav2d {
    tilemap: Option<tilemap::Cursor>,
    layout: Layout,
    cells: Vec<Terrain>,
    revision: u64,
    custom_costs: usize,
    // One lazy summary per terrain revision, shared across all query masks.
    costs: std::sync::OnceLock<[(u16, u16); 32]>,
    block_edits: Vec<BlockEdit>,
    applied: Once,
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
        let mut cells = Vec::new();
        cells.try_reserve_exact(count as usize)?;
        cells.resize_with(count as usize, || Terrain {
            area_mask: 1,
            cost: DEFAULT_COST,
            blocked: AtomicBool::new(false),
        });
        Ok(Self {
            tilemap: None,
            layout: Layout {
                width,
                height,
                origin,
                cell_size,
            },
            cells,
            revision: 0,
            custom_costs: 0,
            costs: Default::default(),
            block_edits: Vec::new(),
            applied: Once::new(),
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
        self.layout.index(cell)?;
        let center = Vec2::new(cell.x as f32 + 0.5, cell.y as f32 + 0.5);
        Some(self.origin() + center * self.cell_size())
    }

    /// Returns true for an accepted write. Each valid edit advances the revision.
    pub fn set_blocked(&mut self, cell: GridCell, blocked: bool) -> bool {
        let Some(index) = self.layout.index(cell) else {
            return false;
        };
        if !self.block_edits.is_empty() && !self.applied.is_completed() {
            return self.set_rect_blocked(cell, cell, blocked);
        }
        *self.cells[index].blocked.get_mut() = blocked;
        self.advance_revision(1);
        true
    }

    /// Cost to enter this cell. Zero blocks traversal. Diagonals cost 1.4 times
    /// the cardinal cost, rounded to the nearest integer.
    pub fn set_cost(&mut self, cell: GridCell, cost: u16) -> bool {
        let Some(index) = self.layout.index(cell) else {
            return false;
        };
        let old = std::mem::replace(&mut self.cells[index].cost, cost);
        self.custom_costs -= usize::from(old != DEFAULT_COST && old != 0);
        self.custom_costs += usize::from(cost != DEFAULT_COST && cost != 0);
        self.advance_revision(1);
        true
    }

    pub fn set_area_mask(&mut self, cell: GridCell, area_mask: u32) -> bool {
        let Some(index) = self.layout.index(cell) else {
            return false;
        };
        self.cells[index].area_mask = area_mask;
        self.advance_revision(1);
        true
    }

    /// Queues an inclusive rectangle in amortized O(1). The first traversal query
    /// applies queued writes in order, once per batch, in O(total painted area).
    pub fn set_rect_blocked(&mut self, min: GridCell, max: GridCell, blocked: bool) -> bool {
        if min.x > max.x || min.y > max.y || self.layout.index(max).is_none() {
            return false;
        }
        if self.applied.is_completed() {
            self.block_edits.clear();
            self.applied = Once::new();
        }
        self.block_edits.push(BlockEdit { min, max, blocked });
        self.advance_revision(1);
        true
    }

    fn advance_revision(&mut self, count: u64) {
        self.revision = self.revision.wrapping_add(count);
        self.costs.take();
    }

    fn cost_range(&self, mask: u32) -> Option<(u16, u16)> {
        let ranges = self.costs.get_or_init(|| {
            self.apply_blocks();
            let mut ranges = [(u16::MAX, 0u16); 32];
            for cell in &self.cells {
                if !cell.passable(u32::MAX) {
                    continue;
                }
                let mut bits = cell.area_mask;
                while bits != 0 {
                    let (min, max) = &mut ranges[bits.trailing_zeros() as usize];
                    *min = (*min).min(cell.cost);
                    *max = (*max).max(cell.cost);
                    bits &= bits - 1;
                }
            }
            ranges
        });
        ranges
            .iter()
            .enumerate()
            .filter_map(|(i, &range)| (mask & (1 << i) != 0 && range.1 != 0).then_some(range))
            .reduce(|(a, b), (c, d)| (a.min(c), b.max(d)))
    }

    fn apply_blocks(&self) {
        // Once publishes the complete batch to concurrent readers. No query can
        // observe a partially painted rectangle or race a writer holding &mut self.
        self.applied.call_once(|| {
            for edit in &self.block_edits {
                let width = (edit.max.x - edit.min.x + 1) as usize;
                for y in edit.min.y..=edit.max.y {
                    let start = (y * self.width() + edit.min.x) as usize;
                    for cell in &self.cells[start..start + width] {
                        cell.blocked.store(edit.blocked, Ordering::Relaxed);
                    }
                }
            }
        });
    }

    pub fn is_walkable(&self, cell: GridCell, mask: u32) -> bool {
        self.apply_blocks();
        self.layout
            .index(cell)
            .is_some_and(|index| self.cells[index].passable(mask))
    }

    fn step(&self, from: GridCell, dir: IVec2, mask: u32) -> Option<GridCell> {
        let to = from.offset(dir);
        if !self.is_walkable(to, mask) {
            return None;
        }
        if diagonal(dir)
            && (!self.is_walkable(GridCell::new(from.x, to.y), mask)
                || !self.is_walkable(GridCell::new(to.x, from.y), mask))
        {
            return None;
        }
        Some(to)
    }

    /// Builds a snapshot by running reverse Dijkstra from all passable goals.
    /// Rebuild after edits to pick up the new topology and costs.
    pub fn build_flow_field(&self, goals: &[GridCell], area_mask: u32) -> FlowField2d {
        self.apply_blocks();
        let mut field = FlowField2d {
            layout: self.layout,
            integration: vec![u64::MAX; self.cells.len()],
            directions: vec![Vec2::ZERO; self.cells.len()],
        };
        let mut queue = BinaryHeap::new();
        for &goal in goals {
            if let Some(index) = self.layout.index(goal)
                && self.cells[index].passable(area_mask)
                && field.integration[index] != 0
            {
                field.integration[index] = 0;
                queue.push(Reverse((0, index)));
            }
        }
        while let Some(Reverse((cost, index))) = queue.pop() {
            if cost != field.integration[index] {
                continue;
            }
            let cell = self.layout.cell(index);
            for dir in DIRECTIONS {
                let Some(previous) = self.step(cell, dir, area_mask) else {
                    continue;
                };
                let source = self.layout.index(previous).unwrap();
                // The forward edge enters the settled cell, so it pays that cell's cost.
                let candidate = cost + step_cost(self.cells[index].cost, diagonal(dir));
                if candidate < field.integration[source] {
                    field.integration[source] = candidate;
                    field.directions[source] = (-dir).as_vec2().normalize();
                    queue.push(Reverse((candidate, source)));
                }
            }
        }
        field
    }
}

fn diagonal(dir: IVec2) -> bool {
    dir.x != 0 && dir.y != 0
}

fn step_cost(cost: u16, diagonal: bool) -> u64 {
    let cost = u64::from(cost);
    if diagonal { (14 * cost + 5) / 10 } else { cost }
}

/// Multi-source integration costs and unit steering vectors. Goals, out-of-bounds
/// positions and unreachable cells have zero direction.
#[derive(Clone, Debug)]
pub struct FlowField2d {
    layout: Layout,
    integration: Vec<u64>,
    directions: Vec<Vec2>,
}

impl FlowField2d {
    pub fn sample_direction(&self, cell: GridCell) -> Vec2 {
        self.layout
            .index(cell)
            .map_or(Vec2::ZERO, |index| self.directions[index])
    }

    pub fn sample_world_direction(&self, world_pos: Vec2) -> Vec2 {
        self.layout
            .world_to_cell(world_pos)
            .map_or(Vec2::ZERO, |cell| self.sample_direction(cell))
    }

    /// None for unreachable cells. The public cost saturates at u32::MAX while
    /// steering uses the full 64-bit distance even on very long weighted routes.
    pub fn integration_cost(&self, cell: GridCell) -> Option<u32> {
        let cost = self.integration[self.layout.index(cell)?];
        (cost != u64::MAX).then_some(cost.min(u64::from(u32::MAX)) as u32)
    }
}

#[test]
fn weighted_summaries_follow_masks_block_batches_and_edits() {
    let mut grid = GridNav2d::new(3, 1, 1., Vec2::ZERO).unwrap();
    let center = GridCell::new(1, 0);
    grid.set_cost(center, 3);
    grid.set_area_mask(center, 6);
    assert_eq!(grid.cost_range(1), Some((10, 10)));
    assert_eq!(grid.cost_range(2), Some((3, 3)));
    assert_eq!(grid.cost_range(5), Some((3, 10)));
    grid.set_rect_blocked(center, center, true);
    assert_eq!(grid.cost_range(6), None);
    grid.set_blocked(center, false);
    grid.set_cost(center, 30);
    assert_eq!(grid.cost_range(7), Some((10, 30)));
    grid.set_cost(center, 0);
    assert_eq!(grid.cost_range(7), Some((10, 10)));
}

// Keep ordinary searches allocation-free after warmup, but never pin a large
// map's frontier or cell arrays on a long-lived worker.
const RETAIN_BYTES: usize = 1 << 20;
trait SearchStorage: Default {
    fn reserved_bytes(&self) -> usize;
}
struct SearchGuard<'a, T: SearchStorage>(&'a mut T);
impl<T: SearchStorage> Drop for SearchGuard<'_, T> {
    fn drop(&mut self) {
        if self.0.reserved_bytes() > RETAIN_BYTES {
            *self.0 = T::default();
        }
    }
}
