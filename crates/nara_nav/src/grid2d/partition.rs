use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, HashMap},
};

use glam::{DVec2, IVec2, Vec2};

use super::{
    DEFAULT_COST, DIRECTIONS, GridCell, GridNav2d, GridNavError, GridPathOptions, diagonal,
    step_cost,
};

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

/// Signed global 2D cell coordinate across all chunks of a [`PartitionedGridNav2d`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GlobalGridCell {
    pub x: i32,
    pub y: i32,
}

impl GlobalGridCell {
    #[must_use]
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    fn checked_offset(self, dir: IVec2) -> Option<Self> {
        Some(Self {
            x: self.x.checked_add(dir.x)?,
            y: self.y.checked_add(dir.y)?,
        })
    }

    fn direction_to(self, to: Self) -> IVec2 {
        IVec2::new(to.x.cmp(&self.x) as i32, to.y.cmp(&self.y) as i32)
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

#[derive(Debug)]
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
#[derive(Debug, nara_ecs::Resource)]
pub struct PartitionedGridNav2d {
    chunk_width: u32,
    chunk_height: u32,
    cell_size: f32,
    world_origin: Vec2,
    chunks: BTreeMap<NavChunkCoord2d, ResidentChunk>,
    pub(crate) staged: Option<(NavChunkCoord2d, GridNav2d)>,
    revision: u64,
}

type QueueEntry = Reverse<(u64, u64, i32, i32, u64)>;
#[derive(Default)]
struct SearchBuffers {
    costs: HashMap<GlobalGridCell, u64>,
    parents: HashMap<GlobalGridCell, GlobalGridCell>,
    queue: BinaryHeap<QueueEntry>,
}
impl super::SearchStorage for SearchBuffers {
    fn reserved_bytes(&self) -> usize {
        // Allow for spare buckets and control bytes in both hash tables.
        self.costs.capacity() * 2 * size_of::<(GlobalGridCell, u64)>()
            + self.parents.capacity() * 2 * size_of::<(GlobalGridCell, GlobalGridCell)>()
            + self.queue.capacity() * size_of::<QueueEntry>()
    }
}
thread_local! { static SEARCH: std::cell::RefCell<SearchBuffers> = Default::default(); }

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

    pub fn chunk_mut(&mut self, coord: NavChunkCoord2d) -> Option<&mut GridNav2d> {
        let grid = self.chunks.get_mut(&coord)?;
        self.revision = self.revision.wrapping_add(1);
        Some(&mut grid.grid)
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
        self.revision = self.revision.wrapping_add(1);
        Ok(self.chunks.insert(coord, grid.into()).map(|c| c.grid))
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
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    /// Unmounts `coord`, immediately rendering its region unresident and non-walkable.
    pub fn unmount_chunk(&mut self, coord: NavChunkCoord2d) -> Option<GridNav2d> {
        let removed = self.chunks.remove(&coord)?;
        self.revision = self.revision.wrapping_add(1);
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
        self.revision = self.revision.wrapping_add(1);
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

    /// Blocks or unblocks a cell inside a resident chunk. Returns `false` if unresident.
    pub fn set_blocked(&mut self, cell: GlobalGridCell, blocked: bool) -> bool {
        let Some((coord, local)) = self.split_global_cell(cell) else {
            return false;
        };
        let Some(chunk) = self.chunks.get_mut(&coord) else {
            return false;
        };
        if chunk.grid.set_blocked(local, blocked) {
            self.revision = self.revision.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// Sets traversal cost on a cell inside a resident chunk. Returns `false` if unresident.
    pub fn set_cost(&mut self, cell: GlobalGridCell, cost: u16) -> bool {
        let Some((coord, local)) = self.split_global_cell(cell) else {
            return false;
        };
        let Some(chunk) = self.chunks.get_mut(&coord) else {
            return false;
        };
        if chunk.grid.set_cost(local, cost) {
            self.revision = self.revision.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// Sets the area mask on a cell inside a resident chunk. Returns `false` if unresident.
    pub fn set_area_mask(&mut self, cell: GlobalGridCell, area_mask: u32) -> bool {
        let Some((coord, local)) = self.split_global_cell(cell) else {
            return false;
        };
        let Some(chunk) = self.chunks.get_mut(&coord) else {
            return false;
        };
        if chunk.grid.set_area_mask(local, area_mask) {
            self.revision = self.revision.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// Returns `true` only when `cell` lies in a resident chunk and is passable under `mask`.
    /// Unresident chunk regions are unconditionally non-walkable.
    #[must_use]
    pub fn is_walkable(&self, cell: GlobalGridCell, mask: u32) -> bool {
        let Some((coord, local)) = self.split_global_cell(cell) else {
            return false;
        };
        let Some(chunk) = self.chunks.get(&coord) else {
            return false;
        };
        chunk.grid.is_walkable(local, mask)
    }

    /// Returns `true` only when `world` maps to a walkable cell in a resident chunk.
    #[must_use]
    pub fn is_world_walkable(&self, world: Vec2, mask: u32) -> bool {
        self.world_to_global_cell(world)
            .is_some_and(|cell| self.is_walkable(cell, mask))
    }

    /// Solves a deterministic A* path restricted strictly to resident walkable chunks.
    #[must_use]
    pub fn find_path_astar(
        &self,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
    ) -> Option<PartitionedGridPath2d> {
        let mask = options.area_mask;
        if !self.is_walkable(start, mask) || !self.is_walkable(goal, mask) {
            return None;
        }
        if start == goal {
            return Some(PartitionedGridPath2d {
                cells: vec![start],
                total_cost: 0,
                expansions: 0,
            });
        }
        let minimum = self.min_passable_cost(mask);
        let heuristic =
            |cell: GlobalGridCell| distance_global(cell, goal, minimum, options.diagonal);
        SEARCH.with_borrow_mut(|slot| {
            let guard = super::SearchGuard(slot);
            let SearchBuffers {
                costs,
                parents,
                queue,
            } = &mut *guard.0;
            costs.clear();
            parents.clear();
            queue.clear();
            costs.insert(start, 0);
            parents.insert(start, start);

            let start_h = heuristic(start);
            queue.push(Reverse((start_h, start_h, start.y, start.x, 0)));
            let mut expansions = 0_usize;

            while let Some(Reverse((_, _, y, x, cost))) = queue.pop() {
                let cell = GlobalGridCell::new(x, y);
                if costs.get(&cell).copied() != Some(cost) {
                    continue;
                }
                if cell == goal {
                    return Some(PartitionedGridPath2d {
                        cells: trace_global(parents, start, goal, options.smooth),
                        total_cost: cost,
                        expansions,
                    });
                }
                if expansions == options.max_expansions {
                    return None;
                }
                expansions += 1;
                for dir in DIRECTIONS {
                    if !options.diagonal && diagonal(dir) {
                        continue;
                    }
                    let Some((next, entered_cost)) = self.step(cell, dir, mask) else {
                        continue;
                    };
                    let candidate = cost.saturating_add(step_cost(entered_cost, diagonal(dir)));
                    if candidate < costs.get(&next).copied().unwrap_or(u64::MAX) {
                        costs.insert(next, candidate);
                        parents.insert(next, cell);
                        let h = heuristic(next);
                        queue.push(Reverse((
                            candidate.saturating_add(h),
                            h,
                            next.y,
                            next.x,
                            candidate,
                        )));
                    }
                }
            }
            None
        })
    }

    /// World-space convenience wrapper around [`Self::find_path_astar`].
    #[must_use]
    pub fn find_world_path(
        &self,
        start_world: Vec2,
        goal_world: Vec2,
        options: GridPathOptions,
    ) -> Option<PartitionedGridPath2d> {
        let start = self.world_to_global_cell(start_world)?;
        let goal = self.world_to_global_cell(goal_world)?;
        self.find_path_astar(start, goal, options)
    }

    fn cell_cost(&self, cell: GlobalGridCell, mask: u32) -> Option<u16> {
        let (coord, local) = self.split_global_cell(cell)?;
        let chunk = self.chunk(coord)?;
        chunk.apply_blocks();
        let index = chunk.layout.index(local)?;
        let terrain = &chunk.cells[index];
        terrain.passable(mask).then_some(terrain.cost)
    }

    fn step(&self, from: GlobalGridCell, dir: IVec2, mask: u32) -> Option<(GlobalGridCell, u16)> {
        let to = from.checked_offset(dir)?;
        let cost = self.cell_cost(to, mask)?;
        if diagonal(dir) {
            // Forbid corner cutting across blocked cells or unresident chunk corners.
            let side_x = from.checked_offset(IVec2::new(dir.x, 0))?;
            let side_y = from.checked_offset(IVec2::new(0, dir.y))?;
            if !self.is_walkable(side_x, mask) || !self.is_walkable(side_y, mask) {
                return None;
            }
        }
        Some((to, cost))
    }

    fn min_passable_cost(&self, mask: u32) -> u16 {
        if self
            .chunks
            .values()
            .all(|chunk| chunk.grid.custom_costs == 0)
        {
            return DEFAULT_COST;
        }
        self.chunks
            .values()
            .filter_map(|chunk| chunk.grid.cost_range(mask).map(|(min, _)| min))
            .min()
            .unwrap_or(DEFAULT_COST)
    }
}

fn distance_global(from: GlobalGridCell, to: GlobalGridCell, cost: u16, diagonal: bool) -> u64 {
    let dx = u64::from(from.x.abs_diff(to.x));
    let dy = u64::from(from.y.abs_diff(to.y));
    let diagonals = if diagonal { dx.min(dy) } else { 0 };
    (dx + dy - 2 * diagonals)
        .saturating_mul(u64::from(cost))
        .saturating_add(diagonals.saturating_mul(step_cost(cost, true)))
}

fn trace_global(
    parents: &HashMap<GlobalGridCell, GlobalGridCell>,
    start: GlobalGridCell,
    goal: GlobalGridCell,
    smooth: bool,
) -> Vec<GlobalGridCell> {
    let mut cell = goal;
    let mut cells = vec![cell];
    let mut previous = IVec2::ZERO;
    while cell != start {
        let Some(&parent) = parents.get(&cell) else {
            break;
        };
        if parent == cell {
            break;
        }
        let dir = cell.direction_to(parent);
        if smooth && previous == dir {
            cells.pop();
        }
        cells.push(parent);
        cell = parent;
        previous = dir;
    }
    cells.reverse();
    cells
}

#[test]
fn oversized_workspace_released_on_success_and_budget_exit() {
    use super::SearchStorage;
    let mut grid = PartitionedGridNav2d::new(4, 4, 1., Vec2::ZERO).unwrap();
    grid.mount_open_chunk(Default::default()).unwrap();
    for max_expansions in [1, 0] {
        SEARCH.with_borrow_mut(|b| b.costs.reserve(super::RETAIN_BYTES / 16));
        let path = grid.find_path_astar(
            GlobalGridCell::new(0, 0),
            GlobalGridCell::new(1, 0),
            GridPathOptions {
                max_expansions,
                ..Default::default()
            },
        );
        assert_eq!(path.is_some(), max_expansions == 1);
        SEARCH.with_borrow(|b| assert_eq!(b.reserved_bytes(), 0));
    }
}
