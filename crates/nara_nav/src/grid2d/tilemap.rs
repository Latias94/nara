use glam::Vec2;
use nara_asset::tilemap::{
    SYNC_CHUNK_SIDE, TileRect, TilemapConsumer, TilemapMutationLog, TilemapSnapshot,
};

use super::{GridNav2d, GridNavError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SyncScope {
    Local(TileRect),
    Partition(TileRect),
}

#[derive(Clone, Debug)]
pub(super) struct Cursor {
    log: TilemapMutationLog,
    epoch: u64,
    revision: u64,
    pub(super) scope: SyncScope,
}

impl Cursor {
    fn new(log: &TilemapMutationLog, state: &TilemapSnapshot, scope: SyncScope) -> Self {
        Self {
            log: log.clone(),
            epoch: state.epoch(),
            revision: state.revisions().nav_rev,
            scope,
        }
    }
    pub(super) fn committed(
        log: &TilemapMutationLog,
        state: &TilemapSnapshot,
        scope: SyncScope,
    ) -> Self {
        Self {
            revision: state.revisions().logical_revision,
            ..Self::new(log, state, scope)
        }
    }
    fn stale(
        grid: &GridNav2d,
        log: &TilemapMutationLog,
        state: &TilemapSnapshot,
        agent_radius: f32,
        scope: SyncScope,
    ) -> bool {
        grid.tilemap.as_ref().map_or(
            grid.tilemap_agent_radius.is_some() || state.revisions().nav_rev != 0,
            |cursor| {
                cursor.log != *log
                    || cursor.epoch != state.epoch()
                    || cursor.revision != state.revisions().nav_rev
                    || cursor.scope != scope
                    || grid.tilemap_agent_radius != Some(agent_radius)
            },
        )
    }
}

pub(crate) fn sync_tilemap_grids(
    mut maps: nara_ecs::Query<(&TilemapMutationLog, &mut GridNav2d)>,
) -> nara_ecs::bevy_ecs::error::Result {
    use nara_ecs::DetectChangesMut;
    for (log, mut grid) in &mut maps {
        let radius = grid.tilemap_agent_radius.unwrap_or(0.);
        if grid
            .bypass_change_detection()
            .update_tilemap_region(log, radius)?
            > 0
        {
            grid.set_changed();
        }
    }
    Ok(())
}

impl GridNav2d {
    /// Apply one map's pending edits to its dedicated local navigation grid.
    /// Solid tiles block sight unless overridden via [Self::set_opaque].
    /// One-way tiles and agent clearance margins remain transparent.
    /// The grid origin must lie on a tile boundary. Keep the same radius for
    /// incremental updates. Use [Self::rebuild_tilemap] for a new grid or radius.
    pub fn update_tilemap_region(
        &mut self,
        log: &TilemapMutationLog,
        agent_radius: f32,
    ) -> Result<usize, GridNavError> {
        patch_tilemap(self, log, agent_radius, false)
    }

    /// Rebuilds the grid from the map's current tiles and consumes pending navigation edits.
    pub fn rebuild_tilemap(
        &mut self,
        log: &TilemapMutationLog,
        agent_radius: f32,
    ) -> Result<usize, GridNavError> {
        patch_tilemap(self, log, agent_radius, true)
    }
}

fn patch_tilemap(
    grid: &mut GridNav2d,
    log: &TilemapMutationLog,
    agent_radius: f32,
    rebuild: bool,
) -> Result<usize, GridNavError> {
    if !agent_radius.is_finite() || agent_radius < 0.0 {
        return Err(GridNavError::InvalidAgentRadius);
    }
    let size = grid.cell_size();
    if grid.projection() != super::queries::projection(grid.origin(), size) {
        return Err(GridNavError::InvalidTilemapGrid);
    }
    let (ox, oy) = tile_origin(grid.origin(), size)?;
    let bounds = TileRect {
        min: (ox, oy),
        max: (
            ox.checked_add(grid.width() as i32 - 1)
                .ok_or(GridNavError::InvalidTilemapGrid)?,
            oy.checked_add(grid.height() as i32 - 1)
                .ok_or(GridNavError::InvalidTilemapGrid)?,
        ),
    };
    patch_with_retry(grid, log, bounds, rebuild, agent_radius, || {})
}

pub(super) fn tile_origin(world_origin: Vec2, size: f32) -> Result<(i32, i32), GridNavError> {
    let origin = world_origin / size;
    let rounded = origin.round();
    if !origin.abs_diff_eq(rounded, 1e-4)
        || rounded.min_element() < i32::MIN as f32
        || rounded.max_element() >= i32::MAX as f32
    {
        return Err(GridNavError::InvalidTilemapGrid);
    }
    Ok((rounded.x as i32, rounded.y as i32))
}

pub(super) const MAX_OPTIMISTIC_RETRIES: usize = 8;

fn patch_with_retry(
    grid: &mut GridNav2d,
    log: &TilemapMutationLog,
    bounds: TileRect,
    rebuild: bool,
    agent_radius: f32,
    mut before_publish: impl FnMut(),
) -> Result<usize, GridNavError> {
    let size = grid.cell_size();
    let Dilation { radius, margin, .. } = Dilation::new(agent_radius, size);
    let capture = |grid: &GridNav2d, state: &mut TilemapSnapshot| {
        // Dirty rectangles belong to the last committed consumer. A new scene can
        // have the same revision but no dirty cells at the previous wall position.
        let reset = Cursor::stale(grid, log, state, agent_radius, SyncScope::Local(bounds));
        TilePatch::capture(state, bounds, size, margin, rebuild || reset)
    };
    let remember = |grid: &mut GridNav2d, state: &TilemapSnapshot| {
        grid.tilemap_agent_radius = Some(agent_radius);
        grid.tilemap = Some(Cursor::new(log, state, SyncScope::Local(bounds)));
    };
    for attempt in 0..=MAX_OPTIMISTIC_RETRIES {
        let mut state = log.snapshot();
        let Some(mut patch) = capture(grid, &mut state)? else {
            remember(grid, &state);
            return Ok(0);
        };
        // Hold the lock through dilation only on the last retry under contention.
        if attempt == MAX_OPTIMISTIC_RETRIES {
            patch.inflate(radius)?;
        } else {
            drop(state);
            patch.inflate(radius)?;
            before_publish();
            state = log.snapshot();
        }
        if let Some(scanned) = patch.publish(grid, &mut state, bounds) {
            remember(grid, &state);
            return Ok(scanned);
        }
    }
    Err(GridNavError::InvalidTilemapGrid)
}

fn intersect(a: TileRect, b: TileRect) -> Option<TileRect> {
    let min = (a.min.0.max(b.min.0), a.min.1.max(b.min.1));
    let max = (a.max.0.min(b.max.0), a.max.1.min(b.max.1));
    (min.0 <= max.0 && min.1 <= max.1).then_some(TileRect { min, max })
}

fn width(rect: TileRect) -> usize {
    (rect.max.0 - rect.min.0 + 1) as usize
}

pub(super) fn area(rect: TileRect) -> usize {
    width(rect) * (rect.max.1 - rect.min.1 + 1) as usize
}

// For narrow inputs probe only covered chunk keys. For huge halos scan the
// smaller resident directory, rejecting unrelated chunks before reading tiles.
fn visit_solids(state: &TilemapSnapshot, input: TileRect, mut visit: impl FnMut(i32, i32)) {
    let chunks = input.chunks();
    let mut scan = |tiles: &std::collections::BTreeMap<_, nara_asset::tilemap::TileDefinition>| {
        for (&(x, y), tile) in tiles {
            if tile.solid && !tile.one_way && input.contains((x, y)) {
                visit(x, y);
            }
        }
    };
    let count = (u64::from(chunks.max.0.abs_diff(chunks.min.0)) + 1)
        * (u64::from(chunks.max.1.abs_diff(chunks.min.1)) + 1);
    if count <= state.collision_chunk_count() as u64 {
        for y in chunks.min.1..=chunks.max.1 {
            for x in chunks.min.0..=chunks.max.0 {
                if let Some(tiles) = state.collision_chunk((x, y)) {
                    scan(tiles);
                }
            }
        }
    } else {
        for (key, tiles) in state.collision_chunks() {
            if chunks.contains(key) {
                scan(tiles);
            }
        }
    }
}

// Bound temporary dense dilation storage independently of the transaction budget.
const MAX_HALO_DENSE_CELLS: u64 = 256 * 1024;

#[derive(Clone, Copy)]
pub(super) struct Dilation {
    radius: f64,
    margin: i32,
    pub(super) agent_radius: f32,
}
impl Dilation {
    pub(super) fn new(agent_radius: f32, size: f32) -> Self {
        let radius = f64::from(agent_radius) / f64::from(size);
        Self {
            radius,
            margin: (radius - 0.5).ceil().max(0.) as i32,
            agent_radius,
        }
    }
}

pub(super) struct TilePatch {
    epoch: u64,
    revision: u64,
    output: TileRect,
    // Include the halo of unchanged obstacles that can reach the output.
    input: TileRect,
    blocked: Vec<bool>,
    opaque: Vec<bool>,
}

impl TilePatch {
    fn capture(
        state: &mut TilemapSnapshot,
        bounds: TileRect,
        size: f32,
        margin: i32,
        rebuild: bool,
    ) -> Result<Option<Self>, GridNavError> {
        if state.tile_size() != Vec2::splat(size) {
            return Err(GridNavError::InvalidTilemapGrid);
        }
        let output = if rebuild || state.nav_rebuild_required() {
            bounds
        } else {
            let Some(dirty) = state.pending(TilemapConsumer::Nav) else {
                return Ok(None);
            };
            let Some(output) = intersect(dirty.expanded(margin), bounds) else {
                state.commit(TilemapConsumer::Nav, 0);
                return Ok(None);
            };
            output
        };
        let input = intersect(output.expanded(margin), bounds).expect("output lies in grid");
        Self::read(state, output, input).map(Some)
    }

    pub(super) fn partition_output(
        grid: &GridNav2d,
        log: &TilemapMutationLog,
        state: &TilemapSnapshot,
        bounds: TileRect,
        dilation: Dilation,
    ) -> Option<TileRect> {
        if state.nav_rebuild_required()
            || Cursor::stale(
                grid,
                log,
                state,
                dilation.agent_radius,
                SyncScope::Partition(bounds),
            )
        {
            return Some(bounds);
        }
        let dirty = state.pending(TilemapConsumer::Nav)?;
        if dilation.margin == i32::MAX {
            return Some(bounds);
        }
        intersect(dirty.expanded(dilation.margin), bounds)
    }

    pub(super) fn partition(
        state: &TilemapSnapshot,
        output: TileRect,
        dilation: Dilation,
    ) -> Result<Self, GridNavError> {
        let Dilation { radius, margin, .. } = dilation;
        // At saturation, a tile on the opposite side of signed space can still matter.
        let input = if margin == i32::MAX {
            TileRect {
                min: (i32::MIN, i32::MIN),
                max: (i32::MAX, i32::MAX),
            }
        } else {
            output.expanded(margin)
        };
        let cells = (u64::from(input.max.0.abs_diff(input.min.0)) + 1)
            .saturating_mul(u64::from(input.max.1.abs_diff(input.min.1)) + 1);
        if margin > 0 && cells > MAX_HALO_DENSE_CELLS {
            let mut patch = Self::read(state, output, output)?;
            patch.inflate_sparse(state, input, radius);
            return Ok(patch);
        }
        let mut patch = Self::read(state, output, input)?;
        patch.inflate(radius)?;
        Ok(patch)
    }

    fn empty(
        state: &TilemapSnapshot,
        output: TileRect,
        input: TileRect,
    ) -> Result<Self, GridNavError> {
        let mut blocked = Vec::new();
        blocked.try_reserve_exact(area(input))?;
        blocked.resize(area(input), false);
        Ok(Self {
            epoch: state.epoch(),
            revision: state.revisions().logical_revision,
            output,
            input,
            blocked,
            opaque: Vec::new(),
        })
    }

    fn read(
        state: &TilemapSnapshot,
        output: TileRect,
        input: TileRect,
    ) -> Result<Self, GridNavError> {
        let mut patch = Self::empty(state, output, input)?;
        // For small edits probe only the halo, independent of the size of the map.
        if area(input) <= (SYNC_CHUNK_SIDE as usize).pow(2) {
            for y in input.min.1..=input.max.1 {
                for x in input.min.0..=input.max.0 {
                    let index = patch.index(x, y);
                    patch.blocked[index] = state.solid((x, y));
                }
            }
        } else {
            visit_solids(state, input, |x, y| {
                let index = patch.index(x, y);
                patch.blocked[index] = true;
            });
        }
        // Visibility uses only solid, non-one-way tiles. Save just the output
        // footprint before either dense or sparse clearance expansion.
        patch.opaque.try_reserve_exact(area(output))?;
        for y in output.min.1..=output.max.1 {
            let start = patch.index(output.min.0, y);
            patch
                .opaque
                .extend_from_slice(&patch.blocked[start..start + width(output)]);
        }
        Ok(patch)
    }

    fn index(&self, x: i32, y: i32) -> usize {
        (y - self.input.min.1) as usize * width(self.input) + (x - self.input.min.0) as usize
    }

    fn inflate_sparse(&mut self, state: &TilemapSnapshot, input: TileRect, radius: f64) {
        let limit = ((radius * radius * 4.0).ceil() as u128).saturating_sub(1);
        let (left, bottom) = self.output.min;
        let (right, top) = self.output.max;
        visit_solids(state, input, |sx, sy| {
            let nearest = sx.clamp(left, right);
            let dx = (2 * u128::from(nearest.abs_diff(sx))).saturating_sub(1);
            let Some(vertical) = limit.checked_sub(dx * dx) else {
                return;
            };
            let max_dy = vertical.isqrt().div_ceil(2).min(u128::from(u32::MAX)) as u32;
            let first = bottom.max(sy.saturating_sub_unsigned(max_dy));
            let last = top.min(sy.saturating_add_unsigned(max_dy));
            for y in first..=last {
                let dy = (2 * u128::from(y.abs_diff(sy))).saturating_sub(1);
                let Some(rest) = limit.checked_sub(dy * dy) else {
                    continue;
                };
                let reach = rest.isqrt().div_ceil(2).min(u128::from(u32::MAX)) as u32;
                let lo = left.max(sx.saturating_sub_unsigned(reach));
                let hi = right.min(sx.saturating_add_unsigned(reach));
                if lo <= hi {
                    let range = self.index(lo, y)..=self.index(hi, y);
                    self.blocked[range].fill(true);
                }
            }
        });
    }

    fn inflate(&mut self, radius: f64) -> Result<(), GridNavError> {
        if radius <= 0.5 {
            return Ok(());
        }
        // In half-cell units the squared distance to a closed tile is integral.
        // ceil(r²) - 1 preserves strict contact even at an exact tangent.
        let limit = ((radius * radius * 4.0).ceil() as u64).saturating_sub(1);
        let w = width(self.input);
        let mut spans = Vec::new();
        spans.try_reserve_exact(self.blocked.len())?;
        spans.extend(
            self.blocked
                .iter()
                .map(|&solid| if solid { 0 } else { u32::MAX }),
        );
        // At each column the nearest solid in a row covers every shorter interval
        // from that row. Store the vertical reach including the source row.
        for row in spans.chunks_exact_mut(w) {
            let mut distance = u32::MAX;
            for d in row.iter_mut() {
                distance = (*d).min(distance.saturating_add(1));
                *d = distance;
            }
            distance = u32::MAX;
            for d in row.iter_mut().rev() {
                distance = (*d).min(distance.saturating_add(1));
                *d = if distance == u32::MAX {
                    0
                } else {
                    let dx = (2 * u64::from(distance)).saturating_sub(1);
                    limit
                        .checked_sub(dx * dx)
                        .map_or(0, |rest| 1 + rest.isqrt().div_ceil(2) as u32)
                };
            }
        }
        // Sweep each interval in both directions, once per cell regardless of radius.
        for x in 0..w {
            let column = (x..spans.len()).step_by(w);
            let mut remaining = 0_u32;
            for i in column.clone() {
                remaining = spans[i].max(remaining.saturating_sub(1));
                self.blocked[i] = remaining > 0;
            }
            remaining = 0;
            for i in column.rev() {
                remaining = spans[i].max(remaining.saturating_sub(1));
                self.blocked[i] |= remaining > 0;
            }
        }
        drop(spans);
        if self.input != self.output {
            let mut cropped = Vec::new();
            cropped.try_reserve_exact(area(self.output))?;
            for y in self.output.min.1..=self.output.max.1 {
                let start = self.index(self.output.min.0, y);
                cropped.extend_from_slice(&self.blocked[start..start + width(self.output)]);
            }
            self.blocked = cropped;
            self.input = self.output;
        }
        Ok(())
    }

    fn publish(
        self,
        grid: &mut GridNav2d,
        state: &mut TilemapSnapshot,
        bounds: TileRect,
    ) -> Option<usize> {
        let scanned = area(self.output);
        if state.epoch() != self.epoch
            || state.revisions().logical_revision != self.revision
            || state.tile_size() != Vec2::splat(grid.cell_size())
        {
            return None;
        }
        self.apply(grid, bounds);
        state.commit(TilemapConsumer::Nav, scanned);
        Some(scanned)
    }

    pub(super) fn apply(&self, grid: &mut GridNav2d, bounds: TileRect) {
        grid.apply_tilemap_patch(
            bounds,
            self.output,
            |x, y| self.blocked[self.index(x, y)],
            &self.opaque,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::GridCell;
    use super::*;
    use nara_asset::tilemap::TileDefinition;

    #[test]
    fn replacing_a_log_or_sharing_it_cannot_leave_old_walls() {
        let mut a = GridNav2d::new(4, 1, 1., Vec2::ZERO).unwrap();
        let mut b = GridNav2d::new(4, 1, 1., Vec2::ZERO).unwrap();
        for x in [0, 3] {
            let log = TilemapMutationLog::new(Vec2::ONE);
            log.record(
                (x, 0),
                TileDefinition {
                    solid: true,
                    ..Default::default()
                },
            );
            for grid in [&mut a, &mut b] {
                grid.update_tilemap_region(&log, 0.).unwrap();
                for i in 0..4 {
                    assert_eq!(grid.is_walkable(GridCell::new(i, 0), 1), i as i32 != x);
                }
                assert_eq!(grid.update_tilemap_region(&log, 0.).unwrap(), 0);
            }
        }
        let empty = TilemapMutationLog::new(Vec2::ONE);
        assert_eq!(a.update_tilemap_region(&empty, 0.).unwrap(), 4);
        assert!(a.is_walkable(GridCell::new(3, 0), 1));
    }

    #[test]
    fn continuous_edits_fall_back_to_locked_rebuild() {
        let log = TilemapMutationLog::new(Vec2::ONE);
        let mut grid = GridNav2d::new(64, 32, 1., Vec2::ZERO).unwrap();
        log.record(
            (320, 0),
            TileDefinition {
                solid: true,
                ..Default::default()
            },
        );
        let mut attempts = 0;
        let n = patch_with_retry(
            &mut grid,
            &log,
            TileRect {
                min: (0, 0),
                max: (63, 31),
            },
            true,
            0.,
            || {
                attempts += 1;
                log.record(
                    (33, 0),
                    TileDefinition {
                        solid: true,
                        ..Default::default()
                    },
                );
            },
        )
        .unwrap();
        assert_eq!((n, attempts), (2048, MAX_OPTIMISTIC_RETRIES));
        assert_eq!(log.revisions().nav_rev, log.revisions().edit_revision);
        assert!(!grid.is_walkable(GridCell::new(33, 0), 1));
    }

    #[test]
    fn interval_dilation_matches_square_distance_on_sparse_and_dense_maps() {
        let log = TilemapMutationLog::new(Vec2::ONE);
        let mut grid = GridNav2d::new(49, 25, 1., Vec2::new(-20., -9.)).unwrap();
        let mut solids = Vec::new();
        for y in 0..25 {
            for x in 0..49 {
                if (x * 73 + y * 19) % 89 == 0 || (x > 42 && y > 18) {
                    log.record(
                        (x - 20, y - 9),
                        TileDefinition {
                            solid: true,
                            ..Default::default()
                        },
                    );
                    solids.push((x, y));
                }
            }
        }
        log.record(
            (-19, -8),
            TileDefinition {
                solid: true,
                one_way: true,
                ..Default::default()
            },
        );
        log.record(
            (-21, 2),
            TileDefinition {
                solid: true,
                ..Default::default()
            },
        );
        let diagonal = 0.5_f32.sqrt();
        for r in [
            0.,
            0.5,
            0.5_f32.next_up(),
            diagonal,
            diagonal.next_up(),
            1.5,
            2.25,
            8.,
            f32::MAX,
        ] {
            assert_eq!(grid.rebuild_tilemap(&log, r).unwrap(), 49 * 25);
            for y in 0_i32..25 {
                for x in 0_i32..49 {
                    let blocked = solids.iter().any(|&(sx, sy)| {
                        let dx = (f64::from(x.abs_diff(sx)) - 0.5).max(0.);
                        let dy = (f64::from(y.abs_diff(sy)) - 0.5).max(0.);
                        (sx, sy) == (x, y) || dx * dx + dy * dy < f64::from(r).powi(2)
                    });
                    assert_eq!(
                        grid.is_walkable(GridCell::new(x as u32, y as u32), 1),
                        !blocked,
                        "{x},{y} r={r}"
                    );
                }
            }
        }
    }

    #[test]
    fn concurrent_edit_invalidates_patch_without_consuming_either_edit() {
        let log = TilemapMutationLog::new(Vec2::ONE);
        let mut grid = GridNav2d::new(10, 1, 1., Vec2::ZERO).unwrap();
        let solid = TileDefinition {
            solid: true,
            ..Default::default()
        };
        log.record((1, 0), solid);
        let bounds = TileRect::cell(0, 0).union(TileRect::cell(9, 0));
        let mut patch = TilePatch::capture(&mut log.snapshot(), bounds, 1., 1, false)
            .unwrap()
            .unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| log.record((8, 0), solid));
            patch.inflate(1.).unwrap();
        });
        assert_eq!(patch.publish(&mut grid, &mut log.snapshot(), bounds), None);
        assert_eq!(grid.revision(), 0);
        assert_eq!(log.revisions().nav_rev, 0);
        assert_eq!(grid.update_tilemap_region(&log, 1.).unwrap(), 10);
        for x in 0..10 {
            assert_eq!(
                grid.is_walkable(GridCell::new(x, 0), 1),
                (3..7).contains(&x)
            );
        }
        assert_eq!(log.revisions().nav_rev, 2);
    }

    #[test]
    fn dirty_halo_keeps_unchanged_obstacles_and_leaves_disjoint_cells_alone() {
        let log = TilemapMutationLog::new(Vec2::ONE);
        let mut grid = GridNav2d::new(16, 2, 1., Vec2::ZERO).unwrap();
        let solid = TileDefinition {
            solid: true,
            ..Default::default()
        };
        log.record((0, 0), solid);
        log.record((2, 0), solid);
        grid.rebuild_tilemap(&log, 1.).unwrap();
        grid.set_rect_blocked(GridCell::new(0, 0), GridCell::new(15, 1), true);
        log.record((2, 0), TileDefinition::default());
        let before = grid.revision();
        assert_eq!(grid.update_tilemap_region(&log, 1.).unwrap(), 6);
        assert_eq!(grid.revision(), before + 6);
        assert!(!grid.is_walkable(GridCell::new(1, 0), 1));
        assert!(grid.is_walkable(GridCell::new(2, 0), 1));
        assert!(!grid.is_walkable(GridCell::new(15, 1), 1));
        log.record((-30, 0), solid);
        assert_eq!(grid.update_tilemap_region(&log, 1.).unwrap(), 0);
        assert_eq!(log.revisions().nav_rev, log.revisions().edit_revision);
    }

    #[test]
    fn invalid_tilemap_updates_leave_the_edits_pending() {
        let log = TilemapMutationLog::new(Vec2::ONE);
        log.record(
            (0, 0),
            TileDefinition {
                solid: true,
                ..Default::default()
            },
        );
        let mut mismatched = GridNav2d::new(1, 1, 2.0, Vec2::ZERO).unwrap();
        assert!(matches!(
            mismatched.update_tilemap_region(&log, 0.0),
            Err(GridNavError::InvalidTilemapGrid)
        ));
        let mut grid = GridNav2d::new(1, 1, 1.0, Vec2::ZERO).unwrap();
        assert!(matches!(
            grid.update_tilemap_region(&log, f32::NAN),
            Err(GridNavError::InvalidAgentRadius)
        ));
        assert_eq!(grid.revision(), 0);
        assert_eq!(grid.update_tilemap_region(&log, 0.0).unwrap(), 1);
        assert!(!grid.is_walkable(GridCell::new(0, 0), 1));
    }

    #[test]
    fn opacity_tracks_raw_solids_and_preserves_both_kinds_of_override() {
        let log = TilemapMutationLog::new(Vec2::ONE);
        let mut grid = GridNav2d::new(8, 2, 1., Vec2::ZERO).unwrap();
        let c = |x| GridCell::new(x, 0);
        let solid = || TileDefinition {
            solid: true,
            ..Default::default()
        };
        grid.set_opaque(c(0), true);
        grid.set_rect_opaque(c(5), c(6), false);
        log.record((2, 0), solid());
        log.record((5, 0), solid());
        log.record(
            (7, 0),
            TileDefinition {
                one_way: true,
                ..solid()
            },
        );
        grid.rebuild_tilemap(&log, 1.).unwrap();
        assert!(grid.is_opaque(c(2)) && !grid.is_walkable(c(2), 1));
        let mut visible = Vec::new();
        grid.compute_fov_into(c(1), 5, &mut visible).unwrap();
        assert!(!visible.contains(&c(4).graph()));
        assert!(!grid.is_opaque(c(3)) && !grid.is_walkable(c(3), 1));
        assert!(grid.is_opaque(c(0)) && !grid.is_opaque(c(5)) && !grid.is_opaque(c(7)));
        let saved = grid.capture_snapshot();
        grid.set_opaque(c(0), false);
        grid.set_opaque(c(5), true);
        log.record((2, 0), TileDefinition::default());
        grid.update_tilemap_region(&log, 1.).unwrap();
        assert!(grid.is_walkable(c(2), 1) && !grid.is_opaque(c(2)));
        grid.compute_fov_into(c(1), 5, &mut visible).unwrap();
        assert!(visible.contains(&c(4).graph()));
        grid.restore_snapshot(&saved).unwrap();
        assert!(grid.is_opaque(c(2)));
        grid.update_tilemap_region(&log, 1.).unwrap();
        assert!(grid.is_opaque(c(0)) && !grid.is_opaque(c(5)) && !grid.is_opaque(c(2)));
    }

    #[test]
    fn opening_wall_patches_only_the_door_and_its_clearance_margin() {
        let log = TilemapMutationLog::new(Vec2::ONE);
        for y in 0..64 {
            log.record(
                (32, y),
                TileDefinition {
                    solid: true,
                    ..Default::default()
                },
            );
        }
        let mut grid = GridNav2d::new(64, 64, 1., Vec2::ZERO).unwrap();
        let path = |grid: &GridNav2d| {
            grid.find_path_astar(
                GridCell::new(29, 32),
                GridCell::new(35, 32),
                Default::default(),
            )
        };
        grid.update_tilemap_region(&log, 0.4).unwrap();
        assert!(path(&grid).is_none());
        log.record((32, 32), TileDefinition::default());
        assert_eq!(grid.update_tilemap_region(&log, 0.4).unwrap(), 1);
        assert!(path(&grid).unwrap().cells.contains(&GridCell::new(32, 32)));
        let r = log.revisions();
        assert_eq!(r.nav_rev, r.edit_revision);
        assert_eq!(r.nav.last_dirty_bounds, Some(TileRect::cell(32, 32)));
        assert_eq!(r.nav.last_scanned_cells, 1);
        assert_eq!(grid.update_tilemap_region(&log, 0.4).unwrap(), 0);
        grid.rebuild_tilemap(&log, 0.6).unwrap();
        assert!(path(&grid).is_none());
        log.record((32, 31), TileDefinition::default());
        log.record((32, 33), TileDefinition::default());
        assert_eq!(grid.update_tilemap_region(&log, 0.6).unwrap(), 15);
        assert!(path(&grid).is_some());
    }

    #[test]
    fn tilemap_rollback_repairs_consumed_future_edits_and_rejects_revision_reuse() {
        use nara_asset::tilemap::{LogicalTile, TerrainGroupMask, TileTerrainId};
        let mut grid = GridNav2d::new(36, 36, 2., Vec2::splat(-2.)).unwrap();
        let log = TilemapMutationLog::new(Vec2::splat(2.));
        let paint = |p, solid: bool| {
            log.snapshot().set_logical_cell(
                p,
                Some(LogicalTile::Terrain {
                    id: TileTerrainId(u16::from(!solid)),
                    group_mask: TerrainGroupMask(1),
                    color: nara_core::Color::WHITE,
                }),
                TileDefinition {
                    solid,
                    ..Default::default()
                },
            );
        };
        for p in [(0, 0), (32, 32)] {
            paint(p, true);
        }
        grid.rebuild_tilemap(&log, 0.).unwrap();
        let saved = log.checkpoint();
        for n in [0, 32] {
            let target = GridCell::new(n + 1, n + 1);
            assert!(!grid.is_walkable(target, 1));
            assert!(grid.is_walkable(GridCell::new(n, n), 1));
            let p = (n as i32, n as i32);
            log.snapshot().record_visual((p.0 - 1, p.1 - 1));
            assert_eq!(grid.update_tilemap_region(&log, 0.).unwrap(), 0);
            paint(p, false);
            assert_eq!(grid.update_tilemap_region(&log, 0.).unwrap(), 1);
            assert!(grid.is_walkable(target, 1));
            log.restore(&saved);
            grid.update_tilemap_region(&log, 0.).unwrap();
            assert_eq!(grid.update_tilemap_region(&log, 0.).unwrap(), 0);
            assert!(!grid.is_walkable(target, 1));
        }
        paint((0, 0), false);
        let bounds = TileRect {
            min: (-1, -1),
            max: (34, 34),
        };
        let stale = TilePatch::capture(&mut log.snapshot(), bounds, 2., 0, false)
            .unwrap()
            .unwrap();
        log.restore(&saved);
        paint((32, 32), false);
        assert!(
            stale
                .publish(&mut grid, &mut log.snapshot(), bounds)
                .is_none()
        );
        grid.update_tilemap_region(&log, 0.).unwrap();
        assert!(!grid.is_walkable(GridCell::new(1, 1), 1));
        assert!(grid.is_walkable(GridCell::new(33, 33), 1));
    }
}

#[cfg(test)]
mod regressions {
    use super::super::GridCell;
    use super::*;
    use nara_asset::tilemap::TileDefinition;
    use nara_ecs::{World, bevy_ecs::system::RunSystemOnce};

    fn solid() -> TileDefinition {
        TileDefinition {
            solid: true,
            ..Default::default()
        }
    }

    #[test]
    fn automatic_sync_reconciles_with_the_restored_radius() {
        let log = TilemapMutationLog::new(Vec2::ONE);
        log.record((2, 1), solid());
        let mut grid = GridNav2d::new(4, 3, 1., Vec2::ZERO).unwrap();
        grid.rebuild_tilemap(&log, 1.).unwrap();
        let snapshot = grid.capture_snapshot();
        grid.rebuild_tilemap(&log, 0.).unwrap();
        let neighbor = GridCell::new(1, 1);
        assert!(grid.is_walkable(neighbor, 1));
        grid.restore_snapshot(&snapshot).unwrap();
        let mut world = World::new();
        let entity = world.spawn((grid, log.clone())).id();
        world
            .run_system_once::<_, (), _>(sync_tilemap_grids)
            .unwrap();
        assert!(
            !world
                .get::<GridNav2d>(entity)
                .unwrap()
                .is_walkable(neighbor, 1)
        );
        assert_eq!(log.revisions().nav.last_scanned_cells, 12);
        log.record((2, 1), TileDefinition::default());
        world
            .run_system_once::<_, (), _>(sync_tilemap_grids)
            .unwrap();
        assert!(
            world
                .get::<GridNav2d>(entity)
                .unwrap()
                .is_walkable(neighbor, 1)
        );
        assert_eq!(log.revisions().nav.last_scanned_cells, 9);
    }

    #[test]
    fn checkerboard_rebuilds_each_page_only_once_and_preserves_other_layers() {
        let log = TilemapMutationLog::new(Vec2::ONE);
        let mut grid = GridNav2d::new(256, 256, 1., Vec2::ZERO).unwrap();
        let marker = GridCell::new(64, 63);
        grid.set_cost(marker, 77);
        grid.set_opaque(marker, true);
        grid.set_area_mask(marker, 3);
        for y in 0..256 {
            for x in (y % 2..256).step_by(2) {
                log.record((x, y), solid());
            }
        }
        grid.clear_dirty_chunks();
        let before = grid.grid.revision();
        assert_eq!(grid.rebuild_tilemap(&log, 0.).unwrap(), 65536);
        // Hodox records each entry even though it rebuilds each page once.
        assert_eq!(grid.grid.revision() - before, 65536);
        assert_eq!(grid.take_dirty_chunks().len(), 16);
        assert!(grid.dirty_chunks().is_empty());
        assert!(grid.cardinal.get().is_none());
        let view = super::super::search::search_grid(
            &grid.grid,
            &grid.cardinal,
            super::super::GridPathOptions {
                diagonal: false,
                ..Default::default()
            },
        );
        for (key, page) in grid.grid.resident_chunks() {
            assert!(std::sync::Arc::ptr_eq(page, &view.resident_chunks()[key]));
        }
        for y in 0..256 {
            for x in 0..256 {
                assert_eq!(grid.is_walkable(GridCell::new(x, y), 1), (x + y) % 2 != 0);
            }
        }
        let data = grid.grid.get_cell(marker.graph()).unwrap();
        assert_eq!((data.cost, data.area_mask, data.opaque), (77, 3, true));
    }

    #[test]
    fn dense_halo_is_released_and_sparse_inflation_clips_to_input_and_reach() {
        let log = TilemapMutationLog::new(Vec2::ONE);
        log.record((0, 0), solid());
        log.record((0, 100), solid());
        let state = log.snapshot();
        let small = TileRect::cell(1, 1).expanded(1);
        let dense = TilePatch::partition(&state, small, Dilation::new(100., 1.)).unwrap();
        assert_eq!(dense.input, small);
        assert_eq!(dense.blocked.capacity(), 9);
        assert!(dense.blocked.iter().all(|v| *v));
        let output = TileRect {
            min: (0, -500),
            max: (0, 500),
        };
        let mut sparse = TilePatch::empty(&state, output, output).unwrap();
        sparse.inflate_sparse(&state, TileRect::cell(0, 0).expanded(10), 2.5);
        for y in -500..=500 {
            assert_eq!(sparse.blocked[sparse.index(0, y)], (-2..=2).contains(&y));
        }
    }

    #[test]
    fn large_grid_single_tile_patch_preserves_manual_opacity_without_cloning_mask() {
        let log = TilemapMutationLog::new(Vec2::ONE);
        let mut grid = GridNav2d::new(1024, 1024, 1., Vec2::ZERO).unwrap();
        // Establish cursor on the empty log in O(1).
        assert_eq!(grid.update_tilemap_region(&log, 0.).unwrap(), 0);

        let transparent_override = GridCell::new(500, 500);
        let opaque_override = GridCell::new(501, 500);
        let unoverridden = GridCell::new(502, 500);
        let distant_override = GridCell::new(900, 900);
        assert!(grid.set_opaque(transparent_override, false));
        assert!(grid.set_opaque(opaque_override, true));
        assert!(grid.set_opaque(distant_override, true));

        let mask_ptr = std::sync::Arc::as_ptr(&grid.manual_opacity);
        assert_eq!(std::sync::Arc::strong_count(&grid.manual_opacity), 1);

        // Single-tile solid edit on a transparent-overridden cell blocks motion
        // while keeping manual transparency.
        log.record((500, 500), solid());
        assert_eq!(grid.update_tilemap_region(&log, 0.).unwrap(), 1);
        assert!(!grid.is_walkable(transparent_override, 1));
        assert!(!grid.is_opaque(transparent_override));

        // Single-tile solid edit on an unoverridden cell sets both blocked and opaque.
        log.record((502, 500), solid());
        assert_eq!(grid.update_tilemap_region(&log, 0.).unwrap(), 1);
        assert!(!grid.is_walkable(unoverridden, 1));
        assert!(grid.is_opaque(unoverridden));

        // Single-tile clear edit on an opaque-overridden cell opens motion
        // while keeping manual opacity.
        log.record((501, 500), TileDefinition::default());
        assert_eq!(grid.update_tilemap_region(&log, 0.).unwrap(), 1);
        assert!(grid.is_walkable(opaque_override, 1));
        assert!(grid.is_opaque(opaque_override));

        // Clearing the unoverridden cell restores both walkability and transparency.
        log.record((502, 500), TileDefinition::default());
        assert_eq!(grid.update_tilemap_region(&log, 0.).unwrap(), 1);
        assert!(grid.is_walkable(unoverridden, 1));
        assert!(!grid.is_opaque(unoverridden));

        assert!(grid.is_opaque(distant_override));
        assert_eq!(std::sync::Arc::as_ptr(&grid.manual_opacity), mask_ptr);
        assert_eq!(std::sync::Arc::strong_count(&grid.manual_opacity), 1);

        // Verify incremental dilated patching matches a full rebuild cell-for-cell.
        let mut inc = GridNav2d::new(32, 32, 1., Vec2::ZERO).unwrap();
        let mut rebuilt = GridNav2d::new(32, 32, 1., Vec2::ZERO).unwrap();
        let small_log = TilemapMutationLog::new(Vec2::ONE);
        for g in [&mut inc, &mut rebuilt] {
            g.set_opaque(GridCell::new(10, 10), false);
            g.set_opaque(GridCell::new(11, 10), true);
            g.rebuild_tilemap(&small_log, 1.).unwrap();
        }
        small_log.record((10, 10), solid());
        assert_eq!(inc.update_tilemap_region(&small_log, 1.).unwrap(), 9);
        assert_eq!(rebuilt.rebuild_tilemap(&small_log, 1.).unwrap(), 32 * 32);
        assert_eq!(inc.digest(), rebuilt.digest());
        assert!(!inc.is_opaque(GridCell::new(10, 10)));
        assert!(inc.is_opaque(GridCell::new(11, 10)));
    }
}
