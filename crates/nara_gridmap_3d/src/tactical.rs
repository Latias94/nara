//! Sparse tactical columns. Heights are absolute, independent of render origins and chunk order.
mod search;
pub use search::*;

use crate::{
    CHUNK_SIZE, GridBlockShape, GridCellCoord, GridCoverClass, GridMap3d, GridTopology,
    ResolvedCell,
};
use nara_core::{Affine3A, Vec3};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub const TACTICAL_SUBSTEPS_PER_CELL: i64 = 8;

impl GridTopology {
    /// Horizontal cell center at the absolute walking height, including partial steps.
    /// Returns `None` if `cell_size` is invalid or the projected point is non-finite.
    pub fn span_local_center(self, span: TacticalSpanId, cell_size: Vec3) -> Option<Vec3> {
        let p = GridCellCoord::new(span.column.a, 0, span.column.b);
        let [x, _, z] = self.local_origin(p, cell_size)?;
        let offset = if self.is_hex() { 0. } else { 0.5 };
        let center = Vec3::new(
            (x + offset * f64::from(cell_size.x)) as f32,
            (span.floor_substeps as f64 / TACTICAL_SUBSTEPS_PER_CELL as f64
                * f64::from(cell_size.y)) as f32,
            (z + offset * f64::from(cell_size.z)) as f32,
        );
        center.is_finite().then_some(center)
    }
}

impl GridMap3d {
    pub fn span_local_center(&self, span: TacticalSpanId) -> Option<Vec3> {
        self.topology.span_local_center(span, self.cell_size)
    }

    pub fn span_world_center(
        &self,
        world_from_map: Affine3A,
        span: TacticalSpanId,
    ) -> Option<Vec3> {
        let world = world_from_map.transform_point3(self.span_local_center(span)?);
        world.is_finite().then_some(world)
    }

    /// Identifies a publication even when the final occupied column was evicted and
    /// there is no resident chunk from which to obtain a publication token.
    pub fn publication_epoch(&self) -> (u64, u64) {
        (self.map_incarnation, self.rollback_epoch)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ColumnCoord {
    pub a: i32,
    pub b: i32,
}
impl From<GridCellCoord> for ColumnCoord {
    fn from(p: GridCellCoord) -> Self {
        Self { a: p.x, b: p.z }
    }
}
impl ColumnCoord {
    fn offset(self, [x, z]: [i32; 2], distance: i32) -> Option<Self> {
        Some(Self {
            a: self.a.checked_add(x * distance)?,
            b: self.b.checked_add(z * distance)?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TacticalClearance {
    Bounded(u32),
    Unbounded,
}
impl TacticalClearance {
    pub fn admits(self, height: u32) -> bool {
        match self {
            Self::Unbounded => true,
            Self::Bounded(n) => n >= height,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TacticalSpanId {
    pub column: ColumnCoord,
    pub floor_substeps: i64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TacticalMoveKind {
    Walk,
    StepUp(u32),
    DropDown(u32),
    JumpGap { horizontal: u8, dy_substeps: i32 },
    Ladder,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TacticalEdge {
    pub direction: u8,
    pub target: TacticalSpanId,
    pub move_kind: TacticalMoveKind,
    pub cover: GridCoverClass,
    pub corner_peek_mask: u8,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TacticalFloorSpan {
    pub id: TacticalSpanId,
    pub floor_substeps: i64,
    pub clearance: TacticalClearance,
    pub walkable: bool,
    pub surface_layer: u8,
    pub anchor: GridCellCoord,
    pub edges: Vec<TacticalEdge>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TacticalRules {
    pub clearance_substeps: u32,
    pub max_step_up: u32,
    pub max_drop_down: u32,
    /// Number of empty columns between launch and landing.
    pub max_jump_gap: u8,
    pub diagonals: bool,
}
impl Default for TacticalRules {
    fn default() -> Self {
        Self {
            clearance_substeps: 8,
            max_step_up: 8,
            max_drop_down: 8,
            max_jump_gap: 0,
            diagonals: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Volume {
    bottom: i64,
    top: i64,
    solid: bool,
    blocks_los: bool,
    cover: GridCoverClass,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TacticalColumnSpans {
    pub floors: Vec<TacticalFloorSpan>,
    volumes: Vec<Volume>,
}
impl TacticalColumnSpans {
    fn push(&mut self, map: &GridMap3d, p: GridCellCoord) {
        let ResolvedCell::Occupied { anchor, local } = map.resolve_cell(p) else {
            return;
        };
        let entry = map.palette().get(anchor.value.palette_id).unwrap();
        if entry.occlusion.is_open(local) {
            return;
        }
        let shape = entry.visual.block().map(|b| b.0);
        let up = anchor
            .value
            .orientation
            .transform_offset(map.topology(), [0, 1, 0])
            .unwrap()[1];
        let unit = TACTICAL_SUBSTEPS_PER_CELL;
        let height = |h: f32| (f64::from(h) * unit as f64).ceil() as i64;
        // Conservative vertical envelope, including inverted slabs and thin decks.
        let (lo, hi) = match shape {
            Some(GridBlockShape::Slab { height: h }) => (0, height(h)),
            Some(GridBlockShape::BridgeDeck { thickness }) => (unit - height(thickness), unit),
            _ => (0, unit),
        };
        let (lo, hi) = match up {
            1 => (lo, hi),
            -1 => (unit - hi, unit - lo),
            _ => (0, unit),
        };
        let base = i64::from(p.y) * unit;
        let top = base + hi;
        self.volumes.push(Volume {
            bottom: base + lo,
            top,
            solid: entry.solid_collider,
            blocks_los: entry.blocks_los,
            cover: entry.nav_cover,
        });
        if entry.walkable_nav && up > 0 {
            self.floors.push(TacticalFloorSpan {
                id: TacticalSpanId {
                    column: p.into(),
                    floor_substeps: top,
                },
                floor_substeps: top,
                clearance: TacticalClearance::Unbounded,
                walkable: true,
                surface_layer: anchor.value.layer,
                anchor: anchor.coord,
                edges: Vec::new(),
            });
        }
    }
    fn finish(&mut self, rules: &TacticalRules) {
        self.volumes.sort_by_key(|v| v.bottom);
        self.floors.sort_by_key(|s| s.floor_substeps);
        let mut above = self.volumes.iter().filter(|v| v.solid).peekable();
        for floor in &mut self.floors {
            while above.peek().is_some_and(|v| v.top <= floor.floor_substeps) {
                above.next();
            }
            if let Some(ceiling) = above.peek() {
                let gap = ceiling.bottom - floor.floor_substeps;
                floor.clearance =
                    TacticalClearance::Bounded(u32::try_from(gap).unwrap_or(u32::MAX));
                floor.walkable = gap > 0 && floor.clearance.admits(rules.clearance_substeps);
            }
        }
    }
    fn clear_between(&self, base: i64, top: i64) -> bool {
        !self
            .volumes
            .iter()
            .any(|v| v.solid && v.top > base && v.bottom < top)
    }
    fn cover(&self, floor: i64) -> GridCoverClass {
        use GridCoverClass::*;
        let mut result = None;
        for v in &self.volumes {
            // Palette values cap geometric cover. A low slab cannot occlude a standing head.
            if !v.solid || v.cover == None || v.bottom > floor + 12 || v.top < floor + 3 {
                continue;
            }
            if v.top >= floor + 7 && v.cover == Full {
                return Full;
            }
            if v.bottom <= floor + 6 {
                result = Half;
            }
        }
        result
    }
}

/// Directions rotate left from +X. Four-way cube directions are +X, -Z, -X, +Z.
const FOUR: [[i32; 2]; 4] = [[1, 0], [0, -1], [-1, 0], [0, 1]];
const EIGHT: [[i32; 2]; 8] = [
    [1, 0],
    [1, -1],
    [0, -1],
    [-1, -1],
    [-1, 0],
    [-1, 1],
    [0, 1],
    [1, 1],
];
const SIX: [[i32; 2]; 6] = [[1, 0], [1, -1], [0, -1], [-1, 0], [-1, 1], [0, 1]];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TacticalGridGraph {
    columns: BTreeMap<ColumnCoord, Arc<TacticalColumnSpans>>,
    topology: GridTopology,
    rules: TacticalRules,
}
impl TacticalGridGraph {
    pub fn build_from_map(map: &GridMap3d, rules: &TacticalRules) -> Self {
        let mut graph = Self {
            topology: map.topology(),
            rules: *rules,
            ..Default::default()
        };
        for (p, _) in map.cells() {
            Arc::make_mut(graph.columns.entry(p.into()).or_default()).push(map, p);
        }
        for col in graph.columns.values_mut() {
            Arc::make_mut(col).finish(rules);
        }
        let keys: Vec<_> = graph.columns.keys().copied().collect();
        for key in keys {
            graph.link(key);
        }
        graph
    }
    pub fn column(&self, c: ColumnCoord) -> Option<&TacticalColumnSpans> {
        self.columns.get(&c).map(Arc::as_ref)
    }
    pub fn span(&self, id: TacticalSpanId) -> Option<&TacticalFloorSpan> {
        let floors = &self.column(id.column)?.floors;
        floors
            .binary_search_by_key(&id.floor_substeps, |s| s.floor_substeps)
            .ok()
            .map(|i| &floors[i])
    }
    fn directions(&self) -> &'static [[i32; 2]] {
        match self.topology {
            GridTopology::Cube if self.rules.diagonals => &EIGHT,
            GridTopology::Cube => &FOUR,
            _ => &SIX,
        }
    }
    pub fn update_dirty_columns(
        &mut self,
        map: &GridMap3d,
        dirty_columns: &[ColumnCoord],
        rules: &TacticalRules,
    ) {
        if self.topology != map.topology() || self.rules != *rules {
            *self = Self::build_from_map(map, rules);
            return;
        }
        let mut dirty: BTreeSet<_> = dirty_columns.iter().copied().collect();
        // A rule tile can resolve to a different physical shape after a neighboring edit.
        if !map.rules.rules.is_empty() {
            for &column in dirty_columns {
                dirty.extend(FOUR.into_iter().filter_map(|dir| column.offset(dir, 1)));
            }
        }
        let mut chunks = BTreeSet::new();
        for &key in &dirty {
            chunks.insert((
                key.a.div_euclid(CHUNK_SIZE as i32),
                key.b.div_euclid(CHUNK_SIZE as i32),
            ));
            self.columns.remove(&key);
        }
        for c in map
            .occupied_chunks()
            .filter(|c| chunks.contains(&(c.x, c.z)))
        {
            for (index, _) in map.chunk(c).unwrap().iter() {
                let p = c.cell(index).unwrap();
                if dirty.contains(&p.into()) {
                    Arc::make_mut(self.columns.entry(p.into()).or_default()).push(map, p);
                }
            }
        }
        let mut affected = BTreeSet::new();
        for key in dirty {
            if let Some(col) = self.columns.get_mut(&key) {
                Arc::make_mut(col).finish(rules);
                affected.insert(key);
            }
            // Include every possible launch point, even when the old landing disappeared.
            for &dir in self.directions() {
                for distance in 1..=i32::from(rules.max_jump_gap) + 1 {
                    if let Some(source) = key.offset(dir, distance)
                        && self.columns.contains_key(&source)
                    {
                        affected.insert(source);
                    }
                }
            }
        }
        for key in affected {
            self.link(key);
        }
    }
    fn link(&mut self, key: ColumnCoord) {
        for i in 0..self.columns[&key].floors.len() {
            let source = &self.columns[&key].floors[i];
            let mut edges = Vec::new();
            if source.walkable {
                for (d, &dir) in self.directions().iter().enumerate() {
                    let (cover, corner_peek_mask) = self.directional_cover(source.id, d as u8);
                    for gap in 0..=self.rules.max_jump_gap {
                        let Some(next) = key.offset(dir, i32::from(gap) + 1) else {
                            break;
                        };
                        let Some(col) = self.column(next) else {
                            continue;
                        };
                        let before = edges.len();
                        for target in col.floors.iter().filter(|t| t.walkable) {
                            let dy = target.floor_substeps - source.floor_substeps;
                            if dy > i64::from(self.rules.max_step_up)
                                || -dy > i64::from(self.rules.max_drop_down)
                            {
                                continue;
                            }
                            let high = source.floor_substeps.max(target.floor_substeps);
                            let top = high + i64::from(self.rules.clearance_substeps);
                            if !self.columns[&key].clear_between(source.floor_substeps, top)
                                || !col.clear_between(target.floor_substeps, top)
                            {
                                continue;
                            }
                            let move_kind = if gap > 0 {
                                let Ok(dy_substeps) = i32::try_from(dy) else {
                                    continue;
                                };
                                TacticalMoveKind::JumpGap {
                                    horizontal: gap,
                                    dy_substeps,
                                }
                            } else if dy > 0 {
                                TacticalMoveKind::StepUp(dy as u32)
                            } else if dy < 0 {
                                TacticalMoveKind::DropDown((-dy) as u32)
                            } else {
                                TacticalMoveKind::Walk
                            };
                            edges.push(TacticalEdge {
                                direction: d as u8,
                                target: target.id,
                                move_kind,
                                cover,
                                corner_peek_mask,
                            });
                        }
                        if edges.len() != before
                            || !col.clear_between(
                                source.floor_substeps,
                                source.floor_substeps + i64::from(self.rules.clearance_substeps),
                            )
                        {
                            break;
                        }
                    }
                }
            }
            Arc::make_mut(self.columns.get_mut(&key).unwrap()).floors[i].edges = edges;
        }
    }
    fn side(&self, id: TacticalSpanId, d: usize, left: bool) -> Option<TacticalSpanId> {
        let dirs = self.directions();
        let turn = if dirs.len() == 8 { 2 } else { 1 };
        let side = (d + if left { turn } else { dirs.len() - turn }) % dirs.len();
        let origin = TacticalSpanId {
            column: id.column.offset(dirs[side], 1)?,
            ..id
        };
        self.span(origin)?.walkable.then_some(origin)
    }
    /// Cover remains queryable even when a wall has no traversable destination.
    pub fn directional_cover(&self, id: TacticalSpanId, direction: u8) -> (GridCoverClass, u8) {
        if self.span(id).is_none() {
            return (GridCoverClass::None, 0);
        }
        let d = usize::from(direction);
        let cover = self
            .directions()
            .get(d)
            .and_then(|&dir| id.column.offset(dir, 1))
            .and_then(|p| self.column(p))
            .map_or(GridCoverClass::None, |col| col.cover(id.floor_substeps));
        let peek = if cover == GridCoverClass::Full {
            u8::from(self.side(id, d, true).is_some())
                | u8::from(self.side(id, d, false).is_some()) << 1
        } else {
            0
        };
        (cover, peek)
    }

    /// Returns the standing span from which a clear eye-level ray reaches `to`,
    /// preferring `from` directly and falling back to eligible corner-peek side
    /// spans around cover direction `peek`.
    pub fn line_of_sight_origin(
        &self,
        from: TacticalSpanId,
        to: TacticalSpanId,
        eye: u32,
        peek: Option<u8>,
    ) -> Option<TacticalSpanId> {
        if self.span(from).is_none() || self.span(to).is_none() {
            return None;
        }
        if self.has_direct_line_of_sight(from, to, eye) {
            return Some(from);
        }
        if let Some(d) = peek {
            let (_, mask) = self.directional_cover(from, d);
            for (bit, left) in [(1, true), (2, false)] {
                if mask & bit != 0
                    && let Some(side) = self.side(from, d.into(), left)
                    && self.has_direct_line_of_sight(side, to, eye)
                {
                    return Some(side);
                }
            }
        }
        None
    }

    fn has_direct_line_of_sight(&self, from: TacticalSpanId, to: TacticalSpanId, eye: u32) -> bool {
        let da = i64::from(to.column.a) - i64::from(from.column.a);
        let db = i64::from(to.column.b) - i64::from(from.column.b);
        let hex = self.topology != GridTopology::Cube;
        let y = from.floor_substeps + i64::from(eye);
        let dy = to.floor_substeps - from.floor_substeps;
        let min = ColumnCoord {
            a: from.column.a.min(to.column.a),
            b: from.column.b.min(to.column.b),
        };
        let max = ColumnCoord {
            a: from.column.a.max(to.column.a),
            b: from.column.b.max(to.column.b),
        };
        // Intersect the entire segment, including thin decks and steep shots through a
        // single column. Sparse lookup bounds work by occupied columns even across huge gaps.
        for (key, col) in self.columns.range(min..=max) {
            if !(min.b..=max.b).contains(&key.b) {
                continue;
            }
            let a = i64::from(key.a) - i64::from(from.column.a);
            let b = i64::from(key.b) - i64::from(from.column.b);
            let mut ray = RayInterval {
                lo: (0, 1),
                hi: (1, 1),
            };
            // Doubled axial projections on the three face normals of a unit hexagon.
            let hit = if hex {
                ray.clip(2 * da + db, 2 * a + b - 1, 2 * a + b + 1)
                    && ray.clip(da + 2 * db, a + 2 * b - 1, a + 2 * b + 1)
                    && ray.clip(da - db, a - b - 1, a - b + 1)
            } else {
                ray.clip(2 * da, 2 * a - 1, 2 * a + 1) && ray.clip(2 * db, 2 * b - 1, 2 * b + 1)
            };
            if hit
                && col.volumes.iter().any(|v| {
                    let mut segment = ray;
                    v.blocks_los && segment.clip(dy, v.bottom - y, v.top - y)
                })
            {
                return false;
            }
        }
        true
    }
}

pub trait TacticalGraphView {
    fn neighbors(&self, id: TacticalSpanId) -> &[TacticalEdge];
    fn cost(&self, edge: &TacticalEdge) -> u32;
    fn has_clearance(&self, id: TacticalSpanId, height: u32) -> bool;
    /// Check a standing eye ray, optionally stepping out around the specified cover direction.
    fn line_of_sight(
        &self,
        from: TacticalSpanId,
        to: TacticalSpanId,
        eye: u32,
        peek: Option<u8>,
    ) -> bool;
}
impl TacticalGraphView for TacticalGridGraph {
    fn neighbors(&self, id: TacticalSpanId) -> &[TacticalEdge] {
        self.span(id).map_or(&[], |s| &s.edges)
    }
    fn cost(&self, edge: &TacticalEdge) -> u32 {
        use TacticalMoveKind::*;
        let base = if self.directions().len() == 8 && edge.direction % 2 == 1 {
            11u32
        } else {
            8
        };
        match edge.move_kind {
            Walk => base,
            StepUp(n) | DropDown(n) => base.saturating_add(n),
            JumpGap {
                horizontal,
                dy_substeps,
            } => (base * (u32::from(horizontal) + 1)).saturating_add(dy_substeps.unsigned_abs()),
            Ladder => 16,
        }
    }
    fn has_clearance(&self, id: TacticalSpanId, height: u32) -> bool {
        self.span(id)
            .is_some_and(|s| s.walkable && s.clearance.admits(height))
    }
    fn line_of_sight(
        &self,
        from: TacticalSpanId,
        to: TacticalSpanId,
        eye: u32,
        peek: Option<u8>,
    ) -> bool {
        self.line_of_sight_origin(from, to, eye, peek).is_some()
    }
}

// Compare rational segment parameters without floating-point ties or overflowing i64.
#[derive(Clone, Copy)]
struct RayInterval {
    lo: (i64, i64),
    hi: (i64, i64),
}
impl RayInterval {
    fn clip(&mut self, delta: i64, min: i64, max: i64) -> bool {
        if delta == 0 {
            return min <= 0 && max > 0;
        }
        let (a, b, d) = if delta < 0 {
            (-max, -min, -delta)
        } else {
            (min, max, delta)
        };
        let less = |(a, b): (i64, i64), (c, d): (i64, i64)| {
            i128::from(a) * i128::from(d) < i128::from(b) * i128::from(c)
        };
        if less(self.lo, (a, d)) {
            self.lo = (a, d);
        }
        if less((b, d), self.hi) {
            self.hi = (b, d);
        }
        less(self.lo, self.hi)
    }
}
