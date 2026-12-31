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

pub(super) fn sight(grid: &ChunkedGrid, from: Cell, to: Cell) -> bool {
    h::has_line_of_sight(
        grid,
        from,
        to,
        h::SquareLosMode::Supercover,
        h::HexEdgePolicy::BlockOnTouch,
    )
}

pub(super) fn raycast(
    grid: &ChunkedGrid,
    from: Cell,
    to: Cell,
    out: &mut Vec<Cell>,
) -> Result<Option<Cell>, GridError> {
    if grid.topology() == h::GridTopology::Hex {
        h::raycast_hex_into(grid, from, to, h::HexEdgePolicy::BlockOnTouch, out)
    } else {
        h::raycast_square_into(grid, from, to, h::SquareLosMode::Supercover, out)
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
    (min, max): (Cell, Cell),
    owned_only: bool,
    clearance: h::GridWallClearance,
    scratch: &mut GridScratch,
    out: &mut Vec<GridWallSegment>,
) -> Result<(), GridError> {
    out.clear();
    if min.x > max.x || min.y > max.y {
        return Err(GridError::OutOfBounds);
    }
    // Affine cell centers reach both extrema at the four logical corners.
    let mut lo = DVec2::splat(f64::INFINITY);
    let mut hi = -lo;
    for x in [min.x, max.x] {
        for y in [min.y, max.y] {
            let (vertices, n) = projection.cell_corners(Cell::new(x, y));
            for v in &vertices[..n] {
                lo = DVec2::new(lo.x.min(v.x), lo.y.min(v.y));
                hi = DVec2::new(hi.x.max(v.x), hi.y.max(v.y));
            }
        }
    }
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
    let inside =
        |cell: Cell| (min.x..=max.x).contains(&cell.x) && (min.y..=max.y).contains(&cell.y);
    let low = DVec2::new(min.x.into(), min.y.into());
    let high = DVec2::new(f64::from(max.x) + 1., f64::from(max.y) + 1.);
    out.retain_mut(|wall| {
        // Hex edges are never merged. Include shared edges whole, even when
        // only the solid side touches the query.
        let ends = [wall.start, wall.end];
        let logical = match projection {
            GridProjection::Orthogonal {
                origin,
                cell_size: s,
            } => ends.map(|v| {
                let p = v - origin;
                DVec2::new(p.x / s.x, p.y / s.y)
            }),
            GridProjection::IsoDiamond {
                origin,
                tile_size: s,
            } => ends.map(|v| {
                let p = v - origin;
                let (x, y) = (p.x / s.x, p.y / s.y);
                DVec2::new(y + x, y - x)
            }),
            GridProjection::HexPointy { .. } | GridProjection::HexFlat { .. } => {
                let d = wall.end - wall.start;
                let mid = wall.start + d * 0.5;
                let offset = DVec2::new(-d.y, d.x) * 0.1;
                return projection.world_to_cell(mid + offset).is_some_and(inside)
                    || (!owned_only && projection.world_to_cell(mid - offset).is_some_and(inside));
            }
        };
        // All square endpoints originate at integral logical vertices.
        let [a, b] = logical.map(|p| DVec2::new(p.x.round(), p.y.round()));
        if owned_only {
            let d = b - a;
            if (a.x == low.x && d.y > 0.)
                || (a.x == high.x && d.y < 0.)
                || (a.y == low.y && d.x < 0.)
                || (a.y == high.y && d.x > 0.)
            {
                return false;
            }
        }
        clip(wall, a, b, low, high)
    });
    Ok(())
}

// Clip in logical space, applying the same parameters to the directed world edge.
fn clip(wall: &mut GridWallSegment, a: DVec2, b: DVec2, lo: DVec2, hi: DVec2) -> bool {
    let d = b - a;
    let (mut enter, mut exit) = (0.0_f64, 1.0_f64);
    for (p, q) in [
        (-d.x, a.x - lo.x),
        (d.x, hi.x - a.x),
        (-d.y, a.y - lo.y),
        (d.y, hi.y - a.y),
    ] {
        if p < 0. {
            enter = enter.max(q / p);
        } else if p > 0. {
            exit = exit.min(q / p);
        } else if q < 0. {
            return false;
        }
    }
    if enter >= exit {
        return false;
    }
    let a = wall.start;
    let d = wall.end - a;
    if enter > 0. {
        wall.start = a + d * enter;
    }
    if exit < 1. {
        wall.end = a + d * exit;
    }
    wall.start != wall.end
}

impl GridNav2d {
    pub fn projection(&self) -> GridProjection {
        self.layout.projection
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
    pub fn compute_reachable_with_rule_into(
        &self,
        origin: GridCell,
        max_cost: u64,
        rule: &dyn GridRule,
        scratch: &mut GridScratch,
        out: &mut ReachableRange,
    ) -> Result<(), GridError> {
        if !self.layout.contains(origin) {
            return Err(GridError::OutOfBounds);
        }
        h::compute_reachable_into(
            &self.grid,
            origin.graph(),
            max_cost,
            rule,
            Default::default(),
            scratch,
            out,
        )
    }
    /// Opaque targets are visible. Opaque intermediate cells occlude sight.
    pub fn has_line_of_sight(&self, from: GridCell, to: GridCell) -> bool {
        self.layout.contains(from)
            && self.layout.contains(to)
            && sight(&self.grid, from.graph(), to.graph())
    }
    /// Trace the same ray as [Self::has_line_of_sight] through the first opaque cell.
    pub fn raycast_into(
        &self,
        from: GridCell,
        to: GridCell,
        out: &mut Vec<Cell>,
    ) -> Result<Option<Cell>, GridError> {
        if !self.layout.contains(from) || !self.layout.contains(to) {
            out.clear();
            return Err(GridError::OutOfBounds);
        }
        raycast(&self.grid, from.graph(), to.graph(), out)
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
        self.compute_fov_with_options_into(origin, max_range, Default::default(), scratch, out)
    }
    pub fn compute_fov_with_options_into(
        &self,
        origin: GridCell,
        max_range: u32,
        options: h::FovOptions,
        scratch: &mut GridScratch,
        out: &mut Vec<Cell>,
    ) -> Result<(), GridError> {
        if !self.layout.contains(origin) {
            out.clear();
            return Err(GridError::OutOfBounds);
        }
        h::compute_fov_into(&self.grid, origin.graph(), max_range, options, scratch, out)?;
        out.retain(|c| self.layout.contains(GridCell::local(*c)));
        Ok(())
    }
    /// Use `SolidBoundary` unless the terrain already accounts for agent
    /// clearance along the entire edge. Tilemap dilation tests centers only.
    pub fn extract_wall_segments_into(
        &self,
        min: GridCell,
        max: GridCell,
        clearance: h::GridWallClearance,
        out: &mut Vec<GridWallSegment>,
    ) -> Result<(), GridError> {
        buffered(out, |scratch, out| {
            self.extract_wall_segments_with_scratch_into(min, max, clearance, scratch, out)
        })
    }
    /// Clip Hodox wall geometry to the inclusive cell rectangle using fixed storage.
    pub fn extract_wall_segments_with_scratch_into(
        &self,
        min: GridCell,
        max: GridCell,
        clearance: h::GridWallClearance,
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
            (min.graph(), max.graph()),
            false,
            clearance,
            scratch,
            out,
        )
    }
    /// Capture a multi-goal field. Rebuild after editing the terrain.
    pub fn build_flow_field(&self, goals: &[GridCell], area_mask: u32) -> FlowField2d {
        self.build_flow_field_with_rule(
            goals,
            &AreaMaskRule(filter(area_mask)),
            &mut GridScratch::with_capacity((self.width() * self.height()) as usize),
        )
        .expect("one node per resident cell")
    }
    pub fn build_flow_field_with_rule(
        &self,
        goals: &[GridCell],
        rule: &dyn GridRule,
        scratch: &mut GridScratch,
    ) -> Result<FlowField2d, GridError> {
        let mut out = FlowField2d::with_capacity(self, goals.len());
        self.build_flow_field_with_rule_into(goals, rule, scratch, &mut out)?;
        Ok(out)
    }
    /// Reuse an earlier field with sufficient goal and cell capacity. Discard partial output on error.
    pub fn build_flow_field_with_rule_into(
        &self,
        goals: &[GridCell],
        rule: &dyn GridRule,
        scratch: &mut GridScratch,
        out: &mut FlowField2d,
    ) -> Result<(), GridError> {
        if goals.len() > out.seeds.capacity() {
            return Err(GridError::ScratchTooSmall);
        }
        out.seeds.clear();
        out.seeds.extend(
            goals
                .iter()
                .copied()
                .filter(|&c| self.layout.contains(c))
                .map(GridCell::graph),
        );
        out.layout = self.layout;
        out.area_mask = rule.filter().area_mask;
        h::compute_flow_field_into(
            &self.grid,
            &out.seeds,
            None,
            u64::MAX,
            rule,
            Default::default(),
            scratch,
            &mut out.field,
        )
    }
}

/// Immutable multi-source integration costs and unit steering directions.
#[derive(Clone, Debug)]
pub struct FlowField2d {
    layout: Layout,
    area_mask: u32,
    field: GridFlowField,
    seeds: Vec<Cell>,
}
impl FlowField2d {
    /// Reserve one entry per cell and room for up to max_goals simultaneous seeds.
    pub fn with_capacity(grid: &GridNav2d, max_goals: usize) -> Self {
        Self {
            layout: grid.layout,
            area_mask: 0,
            field: GridFlowField::with_capacity(grid.width() as usize * grid.height() as usize),
            seeds: Vec::with_capacity(max_goals),
        }
    }
    pub(crate) fn matches_grid(&self, grid: &GridNav2d) -> bool {
        self.layout.matches(grid.layout)
    }

    pub fn as_hodox_flow_field(&self) -> &GridFlowField {
        &self.field
    }
    pub fn sample_direction(&self, cell: GridCell) -> Vec2 {
        if !self.layout.contains(cell) {
            return Vec2::ZERO;
        }
        let c = cell.graph();
        self.field.best_neighbor(c).map_or(Vec2::ZERO, |n| {
            let p = self.layout.projection;
            let d = (p.cell_center(n) - p.cell_center(c)).normalize_or_zero();
            Vec2::new(d.x as f32, d.y as f32)
        })
    }
    pub fn sample_world_direction(&self, world_pos: Vec2) -> Vec2 {
        self.layout
            .world_to_cell(world_pos)
            .map_or(Vec2::ZERO, |c| self.sample_direction(c))
    }
    pub fn sample_blended_world_direction(&self, grid: &GridNav2d, world_pos: Vec2) -> Vec2 {
        let dir = self.sample_blended(grid, DVec2::new(world_pos.x.into(), world_pos.y.into()));
        Vec2::new(dir.x, dir.y)
    }
    pub(crate) fn sample_blended(&self, grid: &GridNav2d, world: DVec2) -> h::verim::Vec2 {
        h::sample_flow_direction(
            &self.field,
            &grid.grid,
            grid.projection(),
            world,
            self.area_mask,
        )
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

#[test]
fn parametric_clip_preserves_slopes_and_rejects_corner_only_contacts() {
    let mut edge = GridWallSegment {
        start: DVec2::new(-1., 0.),
        end: DVec2::new(3., 2.),
        clearance: h::GridWallClearance::SolidBoundary,
    };
    let (a, b) = (edge.start, edge.end);
    assert!(clip(&mut edge, a, b, DVec2::ZERO, DVec2::splat(1.)));
    assert_eq!(edge.start, DVec2::new(0., 0.5));
    assert_eq!(edge.end, DVec2::new(1., 1.));
    edge.start = DVec2::new(-1., 1.);
    edge.end = DVec2::new(1., -1.);
    let (a, b) = (edge.start, edge.end);
    assert!(!clip(&mut edge, a, b, DVec2::ZERO, DVec2::splat(1.)));
}
