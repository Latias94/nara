//! Sparse tactical columns. Heights are absolute, independent of render origins and chunk order.
mod cursor;
mod dynamic;
mod hazard;
mod preview;
mod search;
pub use cursor::*;
pub use dynamic::*;
pub use hazard::*;
pub use preview::*;
pub use search::*;

use crate::{
    CHUNK_SIZE, GridBlockShape, GridCellCoord, GridCoverClass, GridMap3d, GridMap3dError,
    GridTopology, ResolvedCell,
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
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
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
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TacticalSpanId {
    pub column: ColumnCoord,
    pub floor_substeps: i64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TacticalMoveKind {
    Walk,
    StepUp(u32),
    DropDown(u32),
    JumpGap { horizontal: u8, dy_substeps: i32 },
    Ladder,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TacticalEdge {
    /// Lattice direction, or u8::MAX for a vertical runtime link.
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
    fn push(
        &mut self,
        map: &GridMap3d,
        p: GridCellCoord,
        budget: &mut TacticalBuildBudget,
    ) -> Result<(), GridMap3dError> {
        let ResolvedCell::Occupied { anchor, local } = map.resolve_cell(p) else {
            return Ok(());
        };
        let entry = map.palette().get(anchor.value.palette_id).unwrap();
        if entry.occlusion.is_open(local) {
            return Ok(());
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
        charge(&mut budget.bytes, 4 * size_of::<Volume>())?;
        self.volumes.push(Volume {
            bottom: base + lo,
            top,
            solid: entry.solid_collider,
            blocks_los: entry.blocks_los,
            cover: entry.nav_cover,
        });
        if entry.walkable_nav && up > 0 {
            charge(&mut budget.floors, 1)?;
            charge(&mut budget.bytes, 4 * size_of::<TacticalFloorSpan>())?;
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
        Ok(())
    }
    fn finish(&mut self, rules: &TacticalRules) {
        self.volumes.sort_unstable_by_key(|v| v.bottom);
        self.floors.sort_unstable_by_key(|s| s.floor_substeps);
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
        let first = self.volumes.partition_point(|v| v.top <= base);
        !self.volumes[first..]
            .iter()
            .take_while(|v| v.bottom < top)
            .any(|v| v.solid)
    }
    fn cover(&self, floor: i64) -> GridCoverClass {
        use GridCoverClass::*;
        let mut result = None;
        let first = self.volumes.partition_point(|v| v.top < floor + 3);
        for v in self.volumes[first..]
            .iter()
            .take_while(|v| v.bottom <= floor + 12)
        {
            // Palette values cap geometric cover. A low slab cannot occlude a standing head.
            if !v.solid || v.cover == None {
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

#[derive(Clone, Debug, PartialEq)]
pub struct TacticalGridGraph {
    columns: BTreeMap<ColumnCoord, Arc<TacticalColumnSpans>>,
    topology: GridTopology,
    cell_size: Vec3,
    rules: TacticalRules,
    dynamic: dynamic::DynamicLinks,
}
// Map construction guarantees finite, positive cell dimensions.
impl Eq for TacticalGridGraph {}
impl Default for TacticalGridGraph {
    fn default() -> Self {
        Self {
            columns: BTreeMap::new(),
            topology: GridTopology::Cube,
            cell_size: Vec3::ONE,
            rules: TacticalRules::default(),
            dynamic: Default::default(),
        }
    }
}
/// Remaining work for a publication. The caller can share the byte balance
/// with other products, or lower any limit for a smaller host.
#[derive(Clone, Copy, Debug)]
pub struct TacticalBuildBudget {
    pub columns: usize,
    pub floors: usize,
    pub candidate_pairs: usize,
    pub edges: usize,
    pub bytes: usize,
}
impl Default for TacticalBuildBudget {
    fn default() -> Self {
        Self {
            columns: 1 << 20,
            floors: 1 << 21,
            candidate_pairs: 1 << 24,
            edges: 1 << 22,
            bytes: 256 << 20,
        }
    }
}
fn charge(balance: &mut usize, amount: usize) -> Result<(), GridMap3dError> {
    *balance = balance
        .checked_sub(amount)
        .ok_or(GridMap3dError::EditBudgetExceeded)?;
    Ok(())
}
impl TacticalBuildBudget {
    // Include B-tree node slack, Arc storage, key scratch and geometric Vec growth.
    fn column(&mut self) -> Result<(), GridMap3dError> {
        charge(&mut self.columns, 1)?;
        charge(&mut self.bytes, 256)
    }
    fn insert(
        &mut self,
        keys: &mut BTreeSet<ColumnCoord>,
        key: ColumnCoord,
    ) -> Result<(), GridMap3dError> {
        if !keys.contains(&key) {
            self.column()?;
            keys.insert(key);
        }
        Ok(())
    }
}
impl TacticalGridGraph {
    /// For known bounded inputs. Panics when the default budget is exceeded.
    /// Use [Self::try_build_from_map] for authored maps.
    pub fn build_from_map(map: &GridMap3d, rules: &TacticalRules) -> Self {
        Self::try_build_from_map(map, rules, &mut TacticalBuildBudget::default())
            .expect("tactical build exceeded default budget")
    }
    pub fn try_build_from_map(
        map: &GridMap3d,
        rules: &TacticalRules,
        budget: &mut TacticalBuildBudget,
    ) -> Result<Self, GridMap3dError> {
        let mut graph = Self {
            topology: map.topology(),
            cell_size: map.cell_size(),
            rules: *rules,
            ..Default::default()
        };
        for (p, _) in map.cells() {
            graph.push(map, p, budget)?;
        }
        for col in graph.columns.values_mut() {
            Arc::make_mut(col).finish(rules);
        }
        let keys: Vec<_> = graph.columns.keys().copied().collect();
        graph.relink(keys, budget)?;
        Ok(graph)
    }
    fn push(
        &mut self,
        map: &GridMap3d,
        p: GridCellCoord,
        budget: &mut TacticalBuildBudget,
    ) -> Result<(), GridMap3dError> {
        let key = p.into();
        if !self.columns.contains_key(&key) {
            budget.column()?;
        }
        let column = Arc::make_mut(self.columns.entry(key).or_default());
        column.push(map, p, budget)
    }
    pub fn topology(&self) -> GridTopology {
        self.topology
    }
    pub fn cell_size(&self) -> Vec3 {
        self.cell_size
    }
    /// Ordered sparse columns, including non-walkable obstacles.
    pub fn columns(&self) -> impl Iterator<Item = (ColumnCoord, &TacticalColumnSpans)> {
        self.columns
            .iter()
            .map(|(&key, column)| (key, column.as_ref()))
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
    /// For known bounded updates. Panics when the default budget is exceeded.
    /// Use [Self::try_update_dirty_columns] for authored edits.
    pub fn update_dirty_columns(
        &mut self,
        map: &GridMap3d,
        dirty_columns: &[ColumnCoord],
        rules: &TacticalRules,
    ) -> TacticalDirtySyncReport {
        self.try_update_dirty_columns(
            map,
            dirty_columns,
            rules,
            &mut TacticalBuildBudget::default(),
        )
        .expect("tactical update exceeded default budget")
    }
    /// Replace the graph only if the entire dirty set and its reverse links fit.
    pub fn try_update_dirty_columns(
        &mut self,
        map: &GridMap3d,
        dirty_columns: &[ColumnCoord],
        rules: &TacticalRules,
        budget: &mut TacticalBuildBudget,
    ) -> Result<TacticalDirtySyncReport, GridMap3dError> {
        let next =
            self.try_with_dirty_columns(map, dirty_columns.iter().copied(), rules, budget)?;
        let report = TacticalDirtySyncReport {
            requested_columns: dirty_columns.len(),
            pruned_dynamic_edges: self.pruned_dynamic_edges(&next),
        };
        *self = next;
        Ok(report)
    }
    /// Stage a new graph while retaining the committed graph for a later decision.
    pub fn try_with_dirty_columns(
        &self,
        map: &GridMap3d,
        dirty_columns: impl IntoIterator<Item = ColumnCoord>,
        rules: &TacticalRules,
        budget: &mut TacticalBuildBudget,
    ) -> Result<Self, GridMap3dError> {
        if self.topology != map.topology()
            || self.cell_size != map.cell_size()
            || self.rules != *rules
        {
            return self.try_rebuild(map, rules, budget);
        }
        let mut dirty = BTreeSet::new();
        for column in dirty_columns {
            budget.insert(&mut dirty, column)?;
            if !map.rules.is_empty() {
                for neighbor in FOUR.into_iter().filter_map(|dir| column.offset(dir, 1)) {
                    budget.insert(&mut dirty, neighbor)?;
                }
            }
        }
        // Clone the sparse index only. Relinking never copies committed edge buffers.
        charge(&mut budget.bytes, self.columns.len().saturating_mul(96))?;
        let mut graph = Self {
            columns: self.columns.clone(),
            dynamic: Default::default(),
            ..*self
        };
        let mut chunks = BTreeSet::new();
        for &key in &dirty {
            chunks.insert((
                key.a.div_euclid(CHUNK_SIZE as i32),
                key.b.div_euclid(CHUNK_SIZE as i32),
            ));
            graph.columns.remove(&key);
        }
        for c in map
            .occupied_chunks()
            .filter(|c| chunks.contains(&(c.x, c.z)))
        {
            for (index, _) in map.chunk(c).unwrap().iter() {
                let p = c.cell(index).unwrap();
                if dirty.contains(&p.into()) {
                    graph.push(map, p, budget)?;
                }
            }
        }
        let mut affected = BTreeSet::new();
        for key in dirty {
            if let Some(col) = graph.columns.get_mut(&key) {
                Arc::make_mut(col).finish(rules);
                budget.insert(&mut affected, key)?;
            }
            // Include every possible launch point, even when the old landing disappeared.
            for &dir in self.directions() {
                for distance in 1..=i32::from(rules.max_jump_gap) + 1 {
                    if let Some(source) = key.offset(dir, distance)
                        && graph.columns.contains_key(&source)
                    {
                        budget.insert(&mut affected, source)?;
                    }
                }
            }
        }
        graph.relink(affected, budget)?;
        graph.retain_links(self, budget)?;
        Ok(graph)
    }
    fn relink(
        &mut self,
        keys: impl IntoIterator<Item = ColumnCoord>,
        budget: &mut TacticalBuildBudget,
    ) -> Result<(), GridMap3dError> {
        // Count first, then emit into exact-sized buffers. Neither pass reads edges,
        // so replacing a column cannot affect the remaining counts or destinations.
        let mut replay = *budget;
        let mut plan = Vec::new();
        for key in keys {
            let col = &self.columns[&key];
            let n = col.floors.len();
            charge(&mut budget.bytes, n.saturating_mul(size_of::<usize>()))?;
            if Arc::strong_count(col) > 1 {
                charge(&mut budget.floors, n)?;
                charge(
                    &mut budget.bytes,
                    n.saturating_mul(size_of::<TacticalFloorSpan>()),
                )?;
                charge(
                    &mut budget.bytes,
                    col.volumes.len().saturating_mul(size_of::<Volume>()),
                )?;
            }
            let mut counts = Vec::with_capacity(n);
            for source in &col.floors {
                let mut count = 0;
                self.link(source, budget, |_| count += 1)?;
                counts.push(count);
            }
            plan.push((key, counts));
        }
        for (key, counts) in plan {
            let col = self.columns.get_mut(&key).unwrap();
            if Arc::get_mut(col).is_none() {
                *col = Arc::new(TacticalColumnSpans {
                    volumes: col.volumes.clone(),
                    floors: col
                        .floors
                        .iter()
                        .map(|floor| TacticalFloorSpan {
                            edges: Vec::new(),
                            ..*floor
                        })
                        .collect(),
                });
            }
            for (i, count) in counts.into_iter().enumerate() {
                let mut edges = Vec::with_capacity(count);
                self.link(&self.columns[&key].floors[i], &mut replay, |edge| {
                    edges.push(edge)
                })?;
                Arc::make_mut(self.columns.get_mut(&key).unwrap()).floors[i].edges = edges;
            }
        }
        Ok(())
    }
    fn link(
        &self,
        source: &TacticalFloorSpan,
        budget: &mut TacticalBuildBudget,
        mut emit: impl FnMut(TacticalEdge),
    ) -> Result<(), GridMap3dError> {
        let key = source.id.column;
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
                    let min = source.floor_substeps - i64::from(self.rules.max_drop_down);
                    let max = source.floor_substeps + i64::from(self.rules.max_step_up);
                    let first = col.floors.partition_point(|t| t.floor_substeps < min);
                    let end = col.floors.partition_point(|t| t.floor_substeps <= max);
                    charge(&mut budget.candidate_pairs, end - first)?;
                    let mut linked = false;
                    for target in col.floors[first..end].iter().filter(|t| t.walkable) {
                        let dy = target.floor_substeps - source.floor_substeps;
                        let high = source.floor_substeps.max(target.floor_substeps);
                        let top = high + i64::from(self.rules.clearance_substeps);
                        // finish() already found the first solid above each floor.
                        let clear = |floor: &TacticalFloorSpan| match floor.clearance {
                            TacticalClearance::Unbounded => true,
                            // A very tall gap may have saturated the public u32 clearance.
                            TacticalClearance::Bounded(u32::MAX)
                                if top - floor.floor_substeps > i64::from(u32::MAX) =>
                            {
                                self.columns[&floor.id.column]
                                    .clear_between(floor.floor_substeps, top)
                            }
                            TacticalClearance::Bounded(n) => {
                                i64::from(n) >= top - floor.floor_substeps
                            }
                        };
                        if !clear(source) || !clear(target) {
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
                        charge(&mut budget.edges, 1)?;
                        charge(&mut budget.bytes, size_of::<TacticalEdge>())?;
                        linked = true;
                        emit(TacticalEdge {
                            direction: d as u8,
                            target: target.id,
                            move_kind,
                            cover,
                            corner_peek_mask,
                        });
                    }
                    if linked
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
        Ok(())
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
        let blocks = |key: ColumnCoord, col: &TacticalColumnSpans| -> bool {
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
            hit && col.volumes.iter().any(|v| {
                let mut segment = ray;
                v.blocks_los && segment.clip(dy, v.bottom - y, v.top - y)
            })
        };
        // Intersect the entire segment, including thin decks and steep shots through a
        // single column. Scan a tight [b_lo, b_hi] band per `a` column when `a` spans
        // at most the occupied column count; otherwise fall back to sparse range scan
        // so huge-coordinate gaps stay bounded by occupied columns.
        let span_a = u64::from(max.a.abs_diff(min.a)) + 1;
        if span_a <= self.columns.len() as u64 {
            for col_a in min.a..=max.a {
                let a = i64::from(col_a) - i64::from(from.column.a);
                let Some((b_lo, b_hi)) = los_b_band(hex, da, db, a, from.column.b, min.b, max.b)
                else {
                    continue;
                };
                let lo = ColumnCoord { a: col_a, b: b_lo };
                let hi = ColumnCoord { a: col_a, b: b_hi };
                for (&key, col) in self.columns.range(lo..=hi) {
                    if blocks(key, col) {
                        return false;
                    }
                }
            }
            return true;
        }
        for (&key, col) in self.columns.range(min..=max) {
            if (min.b..=max.b).contains(&key.b) && blocks(key, col) {
                return false;
            }
        }
        true
    }
}

impl TacticalGridGraph {
    /// Terrain adjacency only. Use [Self::edges_from] for actor traversal.
    pub fn neighbors(&self, id: TacticalSpanId) -> &[TacticalEdge] {
        self.span(id).map_or(&[], |s| &s.edges)
    }
    pub fn cost(&self, edge: &TacticalEdge) -> u32 {
        use TacticalMoveKind::*;
        let base = if self.directions().len() == 8 && edge.direction < 8 && edge.direction % 2 == 1
        {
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
    pub fn has_clearance(&self, id: TacticalSpanId, height: u32) -> bool {
        self.span(id)
            .is_some_and(|s| s.walkable && s.clearance.admits(height))
    }
    /// Check a standing eye ray, optionally stepping out around the specified cover direction.
    pub fn line_of_sight(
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

/// Exact conservative `[b_lo, b_hi]` world-`b` bounds intersected by the segment
/// at relative column `a`, derived directly from the Cube/Hex linear constraints
/// in `i128` rational arithmetic so no grazing or boundary column is ever missed.
fn los_b_band(
    hex: bool,
    da: i64,
    db: i64,
    a: i64,
    from_b: i32,
    min_b: i32,
    max_b: i32,
) -> Option<(i32, i32)> {
    let mut t_span = RayInterval {
        lo: (0, 1),
        hi: (1, 1),
    };
    let in_a = if hex {
        // Adding Hex constraints (2a+b-1 <= (2da+db)t <= 2a+b+1) and
        // (a-b-1 <= (da-db)t <= a-b+1) eliminates b: 3a-2 <= 3*da*t <= 3a+2.
        t_span.clip(3 * da, 3 * a - 2, 3 * a + 2)
    } else {
        t_span.clip(2 * da, 2 * a - 1, 2 * a + 1)
    };
    if !in_a {
        return None;
    }
    // Bound integer `b` satisfying `c * b in [slope * t + off - 1, slope * t + off + 1]`
    // for some `t in [t_span.lo, t_span.hi]`, where `c > 0`.
    let bound = |c: i128, slope: i128, off: i128| -> (i128, i128) {
        let (n_min, d_min) = if slope >= 0 { t_span.lo } else { t_span.hi };
        let (n_max, d_max) = if slope >= 0 { t_span.hi } else { t_span.lo };
        let lo_num = slope * i128::from(n_min) + (off - 1) * i128::from(d_min);
        let lo_den = c * i128::from(d_min);
        let hi_num = slope * i128::from(n_max) + (off + 1) * i128::from(d_max);
        let hi_den = c * i128::from(d_max);
        // Exact ceil_div and floor_div for strictly positive denominators.
        let rel_lo = (lo_num + lo_den - 1).div_euclid(lo_den);
        let rel_hi = hi_num.div_euclid(hi_den);
        (rel_lo, rel_hi)
    };
    let (da128, db128, a128) = (i128::from(da), i128::from(db), i128::from(a));
    let (rel_lo, rel_hi) = if hex {
        let (lo1, hi1) = bound(1, 2 * da128 + db128, -2 * a128);
        let (lo2, hi2) = bound(2, da128 + 2 * db128, -a128);
        let (lo3, hi3) = bound(1, db128 - da128, a128);
        (lo1.max(lo2).max(lo3), hi1.min(hi2).min(hi3))
    } else {
        bound(2, 2 * db128, 0)
    };
    let b_lo = (i128::from(from_b) + rel_lo).max(i128::from(min_b));
    let b_hi = (i128::from(from_b) + rel_hi).min(i128::from(max_b));
    (b_lo <= b_hi).then_some((b_lo as i32, b_hi as i32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GridCellPalette, GridCellValue, GridMap3dPatch, GridPaletteEntry, PaletteId};

    fn brute_force_direct_los(
        graph: &TacticalGridGraph,
        from: TacticalSpanId,
        to: TacticalSpanId,
        eye: u32,
    ) -> bool {
        let da = i64::from(to.column.a) - i64::from(from.column.a);
        let db = i64::from(to.column.b) - i64::from(from.column.b);
        let hex = graph.topology != GridTopology::Cube;
        let y = from.floor_substeps + i64::from(eye);
        let dy = to.floor_substeps - from.floor_substeps;
        let min_a = from.column.a.min(to.column.a);
        let max_a = from.column.a.max(to.column.a);
        let min_b = from.column.b.min(to.column.b);
        let max_b = from.column.b.max(to.column.b);
        for (&key, col) in &graph.columns {
            if !(min_a..=max_a).contains(&key.a) || !(min_b..=max_b).contains(&key.b) {
                continue;
            }
            let a = i64::from(key.a) - i64::from(from.column.a);
            let b = i64::from(key.b) - i64::from(from.column.b);
            let mut ray = RayInterval {
                lo: (0, 1),
                hi: (1, 1),
            };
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

    #[test]
    fn banded_direct_los_matches_brute_force_across_cube_and_hex() {
        let id = |n| PaletteId::new(n).unwrap();
        for topology in [
            GridTopology::Cube,
            GridTopology::HexPointyPrism,
            GridTopology::HexFlatPrism,
        ] {
            let mut pal = GridCellPalette::for_topology(topology);
            pal.insert(GridPaletteEntry::new(id(1), "floor", GridBlockShape::Solid))
                .unwrap();
            let mut wall = GridPaletteEntry::new(id(2), "wall", GridBlockShape::Solid);
            wall.walkable_nav = false;
            pal.insert(wall).unwrap();
            let mut glass = GridPaletteEntry::new(id(3), "glass", GridBlockShape::Solid);
            glass.blocks_los = false;
            glass.walkable_nav = false;
            pal.insert(glass).unwrap();
            pal.insert(GridPaletteEntry::new(
                id(4),
                "deck",
                GridBlockShape::BridgeDeck { thickness: 0.25 },
            ))
            .unwrap();
            pal.insert(GridPaletteEntry::new(
                id(5),
                "slab",
                GridBlockShape::Slab { height: 0.5 },
            ))
            .unwrap();

            let mut map = GridMap3d::new(Vec3::ONE, topology, pal).unwrap();
            let mut patch = GridMap3dPatch::new();
            // Dense 9x9 grid spanning negative & positive coordinates so banded path runs.
            for z in -4..=4 {
                for x in -4..=4 {
                    patch
                        .set_cell(&map, GridCellCoord::new(x, 0, z), GridCellValue::new(id(1)))
                        .unwrap();
                }
            }
            // Scattered walls, pillars, glass, slabs, and second-floor bridge decks.
            let obstacles = [
                (-2, 1, -1, 2),
                (-2, 2, -1, 2),
                (0, 1, 0, 2),
                (1, 1, -2, 2),
                (2, 1, 2, 2),
                (-1, 1, 2, 3), // glass
                (0, 1, 2, 5),  // half-slab
                (-3, 2, 1, 4), // bridge deck
                (-2, 2, 1, 4),
                (-1, 2, 1, 4),
                (0, 2, 1, 4),
                (1, 2, 1, 4),
                (2, 2, -1, 4),
                (3, 1, -3, 2),
            ];
            for (x, y, z, p) in obstacles {
                patch
                    .set_cell(&map, GridCellCoord::new(x, y, z), GridCellValue::new(id(p)))
                    .unwrap();
            }
            patch.apply(&mut map).unwrap();

            let graph = TacticalGridGraph::build_from_map(&map, &TacticalRules::default());
            let mut spans = Vec::new();
            for col in graph.columns.values() {
                for floor in &col.floors {
                    if floor.walkable {
                        spans.push(floor.id);
                    }
                }
            }
            assert!(spans.len() > 60);
            let mut seen_true = 0usize;
            let mut seen_false = 0usize;
            for &from in &spans {
                for &to in &spans {
                    for eye in [2u32, 6] {
                        let actual = graph.has_direct_line_of_sight(from, to, eye);
                        let expected = brute_force_direct_los(&graph, from, to, eye);
                        assert_eq!(
                            actual, expected,
                            "topology={topology:?} from={from:?} to={to:?} eye={eye}"
                        );
                        if actual {
                            seen_true += 1;
                        } else {
                            seen_false += 1;
                        }
                    }
                }
            }
            assert!(seen_true > 0 && seen_false > 0);
        }
    }

    #[test]
    fn direct_los_sparse_fallback_handles_huge_coordinate_gaps() {
        let id = |n| PaletteId::new(n).unwrap();
        for topology in [GridTopology::Cube, GridTopology::HexPointyPrism] {
            let mut pal = GridCellPalette::for_topology(topology);
            pal.insert(GridPaletteEntry::new(id(1), "floor", GridBlockShape::Solid))
                .unwrap();
            let mut wall = GridPaletteEntry::new(id(2), "wall", GridBlockShape::Solid);
            wall.walkable_nav = false;
            pal.insert(wall).unwrap();

            let mut map = GridMap3d::new(Vec3::ONE, topology, pal).unwrap();
            let lo = GridCellCoord::new(-1_000_000_000, 0, -1_000_000_000);
            let hi = GridCellCoord::new(1_000_000_000, 0, 1_000_000_000);
            let mut patch = GridMap3dPatch::new();
            patch
                .set_cell(&map, lo, GridCellValue::new(id(1)))
                .unwrap()
                .set_cell(&map, hi, GridCellValue::new(id(1)))
                .unwrap();
            patch.apply(&mut map).unwrap();

            let from = TacticalSpanId {
                column: lo.into(),
                floor_substeps: 8,
            };
            let to = TacticalSpanId {
                column: hi.into(),
                floor_substeps: 8,
            };
            let clear = TacticalGridGraph::build_from_map(&map, &TacticalRules::default());
            assert!(clear.has_direct_line_of_sight(from, to, 6));
            assert_eq!(
                clear.has_direct_line_of_sight(from, to, 6),
                brute_force_direct_los(&clear, from, to, 6)
            );

            // Place a single wall dead center on the 2-billion-cell diagonal.
            GridMap3dPatch::new()
                .set_cell(&map, GridCellCoord::new(0, 1, 0), GridCellValue::new(id(2)))
                .unwrap()
                .apply(&mut map)
                .unwrap();
            let blocked = TacticalGridGraph::build_from_map(&map, &TacticalRules::default());
            assert!(!blocked.has_direct_line_of_sight(from, to, 6));
            assert_eq!(
                blocked.has_direct_line_of_sight(from, to, 6),
                brute_force_direct_los(&blocked, from, to, 6)
            );
        }
    }
}
