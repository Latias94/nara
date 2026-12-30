use super::{GlobalGridCell as Cell, GridCell, GridNav2d, Layout, search::filter};
use glam::Vec2;
use hodox_grid::{
    self as h, AreaMaskRule, ChunkedGrid, GridError, GridFlowField, GridProjection, GridRule,
    GridScratch, GridWallSegment, ReachableRange, verim::DVec2,
};

pub(super) fn projection(origin: Vec2, size: f32) -> GridProjection {
    GridProjection::Orthogonal {
        origin: DVec2::new(origin.x.into(), origin.y.into()),
        cell_size: DVec2::splat(size.into()),
    }
}

pub(super) fn flow(
    grid: &ChunkedGrid,
    goals: &[Cell],
    mask: u32,
    capacity: usize,
) -> GridFlowField {
    h::compute_flow_field(
        grid,
        goals,
        None,
        u64::MAX,
        &AreaMaskRule(filter(mask)),
        Default::default(),
        &mut GridScratch::with_capacity(capacity),
    )
    .expect("one node per resident cell")
}

pub(super) fn sight(grid: &ChunkedGrid, from: Cell, to: Cell) -> bool {
    let mode = h::SquareLosMode::Supercover;
    // Avoid provisioning an arbitrarily long ray across sparse regions.
    let mut ray = Vec::with_capacity((from.chebyshev_distance(to).min(128) * 3 + 1) as usize);
    match h::raycast_square_into(grid, from, to, mode, &mut ray) {
        Ok(hit) => hit.is_none_or(|c| c == to),
        Err(GridError::ScratchTooSmall) => h::has_line_of_sight_square(grid, from, to, mode),
        Err(_) => false,
    }
}

// Hodox reports the same error for a full output and a full scratch buffer.
// Grow only the exhausted buffer so a large open FOV needs little scratch.
pub(super) fn buffered<T>(
    out: &mut Vec<T>,
    mut query: impl FnMut(&mut GridScratch, &mut Vec<T>) -> Result<(), GridError>,
) -> Result<(), GridError> {
    let mut capacity = 128;
    let mut scratch = GridScratch::with_capacity(capacity);
    out.clear();
    out.reserve(capacity);
    loop {
        match query(&mut scratch, out) {
            Err(GridError::ScratchTooSmall) if out.len() == out.capacity() => out.reserve(1),
            Err(GridError::ScratchTooSmall) => {
                capacity *= 2;
                scratch = GridScratch::with_capacity(capacity);
            }
            result => return result,
        }
    }
}

pub(super) fn walls(
    grid: &ChunkedGrid,
    projection: GridProjection,
    min: Cell,
    max: Cell,
    clearance: h::GridWallClearance,
    scratch: &mut GridScratch,
    out: &mut Vec<GridWallSegment>,
) -> Result<(), GridError> {
    out.clear();
    if min.x > max.x || min.y > max.y {
        return Err(GridError::OutOfBounds);
    }
    // Hodox extracts a disk. Clip merged axis-aligned edges to the requested
    // world rectangle, keeping their walkable-left orientation.
    let lo = projection.cell_corners(min).0[0];
    let hi = projection.cell_corners(max).0[2];
    let center = (lo + hi) * 0.5;
    let radius = (hi - center).length();
    h::extract_wall_segments_into(
        grid,
        projection,
        center,
        radius,
        u32::MAX,
        clearance,
        scratch,
        out,
    )?;
    out.retain_mut(|wall| {
        let clip = |p: DVec2| DVec2::new(p.x.clamp(lo.x, hi.x), p.y.clamp(lo.y, hi.y));
        if (wall.start.x == wall.end.x && !(lo.x..=hi.x).contains(&wall.start.x))
            || (wall.start.y == wall.end.y && !(lo.y..=hi.y).contains(&wall.start.y))
        {
            return false;
        }
        wall.start = clip(wall.start);
        wall.end = clip(wall.end);
        wall.start != wall.end
    });
    Ok(())
}

impl GridNav2d {
    pub fn projection(&self) -> GridProjection {
        projection(self.origin(), self.cell_size())
    }

    pub fn compute_reachable(
        &self,
        origin: GridCell,
        max_cost: u64,
        area_mask: u32,
        scratch: &mut GridScratch,
    ) -> Result<ReachableRange, GridError> {
        self.compute_reachable_with_rule(
            origin,
            max_cost,
            &AreaMaskRule(filter(area_mask)),
            scratch,
        )
    }
    pub fn compute_reachable_with_rule(
        &self,
        origin: GridCell,
        max_cost: u64,
        rule: &dyn GridRule,
        scratch: &mut GridScratch,
    ) -> Result<ReachableRange, GridError> {
        if !self.layout.contains(origin) {
            return Err(GridError::OutOfBounds);
        }
        h::compute_reachable(
            &self.grid,
            origin.graph(),
            max_cost,
            rule,
            Default::default(),
            scratch,
        )
    }
    /// Opaque targets are visible. Opaque intermediate cells occlude sight.
    pub fn has_line_of_sight(&self, from: GridCell, to: GridCell) -> bool {
        self.layout.contains(from)
            && self.layout.contains(to)
            && sight(&self.grid, from.graph(), to.graph())
    }
    /// Grow output and scratch as needed. For fixed storage use [`Self::compute_fov_with_scratch_into`].
    pub fn compute_fov_into(
        &self,
        origin: GridCell,
        max_range: u32,
        out: &mut Vec<Cell>,
    ) -> Result<(), GridError> {
        buffered(out, |scratch, out| {
            self.compute_fov_with_scratch_into(origin, max_range, scratch, out)
        })
    }
    /// Shadowcast into fixed storage. Capacity must include visible page padding.
    pub fn compute_fov_with_scratch_into(
        &self,
        origin: GridCell,
        max_range: u32,
        scratch: &mut GridScratch,
        out: &mut Vec<Cell>,
    ) -> Result<(), GridError> {
        if !self.layout.contains(origin) {
            out.clear();
            return Err(GridError::OutOfBounds);
        }
        h::compute_fov_square_into(
            &self.grid,
            origin.graph(),
            max_range,
            h::RadiusMetric::Chebyshev,
            scratch,
            out,
        )?;
        out.retain(|c| self.layout.contains(GridCell::local(*c)));
        Ok(())
    }
    pub fn extract_wall_segments_into(
        &self,
        min: GridCell,
        max: GridCell,
        out: &mut Vec<GridWallSegment>,
    ) -> Result<(), GridError> {
        buffered(out, |scratch, out| {
            self.extract_wall_segments_with_scratch_into(min, max, scratch, out)
        })
    }
    /// Clip Hodox wall geometry to the inclusive cell rectangle using fixed storage.
    pub fn extract_wall_segments_with_scratch_into(
        &self,
        min: GridCell,
        max: GridCell,
        scratch: &mut GridScratch,
        out: &mut Vec<GridWallSegment>,
    ) -> Result<(), GridError> {
        if !self.layout.contains(min) || !self.layout.contains(max) {
            out.clear();
            return Err(GridError::OutOfBounds);
        }
        walls(
            &self.grid,
            self.projection(),
            min.graph(),
            max.graph(),
            self.clearance(),
            scratch,
            out,
        )
    }
    pub(super) fn clearance(&self) -> h::GridWallClearance {
        if self.tilemap.as_ref().is_some_and(|c| c.agent_radius > 0.) {
            h::GridWallClearance::ErodedAgentCenter
        } else {
            h::GridWallClearance::SolidBoundary
        }
    }
    /// Capture a multi-goal field. Rebuild after editing the terrain.
    pub fn build_flow_field(&self, goals: &[GridCell], area_mask: u32) -> FlowField2d {
        let seeds: Vec<_> = goals
            .iter()
            .copied()
            .filter(|&c| self.layout.contains(c))
            .map(GridCell::graph)
            .collect();
        FlowField2d {
            layout: self.layout,
            area_mask,
            field: flow(
                &self.grid,
                &seeds,
                area_mask,
                (self.width() * self.height()) as usize,
            ),
        }
    }
}

/// Immutable multi-source integration costs and unit steering directions.
#[derive(Clone, Debug)]
pub struct FlowField2d {
    layout: Layout,
    area_mask: u32,
    field: GridFlowField,
}
impl FlowField2d {
    pub fn as_hodox_flow_field(&self) -> &GridFlowField {
        &self.field
    }
    pub fn sample_direction(&self, cell: GridCell) -> Vec2 {
        if !self.layout.contains(cell) {
            return Vec2::ZERO;
        }
        let c = cell.graph();
        self.field.best_neighbor(c).map_or(Vec2::ZERO, |n| {
            Vec2::new((n.x - c.x) as f32, (n.y - c.y) as f32).normalize_or_zero()
        })
    }
    pub fn sample_world_direction(&self, world_pos: Vec2) -> Vec2 {
        self.layout
            .world_to_cell(world_pos)
            .map_or(Vec2::ZERO, |c| self.sample_direction(c))
    }
    pub fn sample_blended_world_direction(&self, grid: &GridNav2d, world_pos: Vec2) -> Vec2 {
        let dir = h::sample_flow_direction(
            &self.field,
            &grid.grid,
            grid.projection(),
            DVec2::new(world_pos.x.into(), world_pos.y.into()),
            self.area_mask,
        );
        Vec2::new(dir.x, dir.y)
    }
    pub fn integration_cost(&self, cell: GridCell) -> Option<u32> {
        if !self.layout.contains(cell) {
            return None;
        }
        self.field
            .integration_cost(cell.graph())
            .map(|cost| cost.min(u64::from(u32::MAX)) as u32)
    }
}
