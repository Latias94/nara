use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MoveInput {
    pub right: i8,
    pub forward: i8,
}

impl TacticalGridGraph {
    // Project differences before rounding to preserve direction near i32 boundaries.
    pub(super) fn horizontal(&self, a: i64, b: i64) -> [f64; 2] {
        let [x, _, z] = self
            .topology
            .lattice_origin([a, 0, b], self.cell_size)
            .unwrap_or_default();
        [x, z]
    }

    pub(super) fn direction_scores(&self, [x, z]: [f64; 2]) -> impl Iterator<Item = (u8, f64)> {
        self.directions()
            .iter()
            .enumerate()
            .map(move |(i, &[a, b])| {
                let [dx, dz] = self.horizontal(a.into(), b.into());
                (i as u8, (x * dx + z * dz) / (dx * dx + dz * dz).sqrt())
            })
    }

    pub(super) fn bearing(&self, from: ColumnCoord, to: ColumnCoord) -> [f64; 2] {
        self.horizontal(
            i64::from(to.a) - i64::from(from.a),
            i64::from(to.b) - i64::from(from.b),
        )
    }

    fn closest_direction<T>(
        &self,
        heading: [f64; 2],
        mut candidate: impl FnMut(u8, f64) -> Option<T>,
    ) -> Option<T> {
        let mut best = 0.;
        let mut result = None;
        for (i, dot) in self.direction_scores(heading) {
            if dot > best
                && let Some(value) = candidate(i, dot)
            {
                best = dot;
                result = Some(value);
            }
        }
        result
    }

    /// Direction index for cover and peek queries, or None for stacked spans.
    pub fn direction_toward(&self, from: ColumnCoord, to: ColumnCoord) -> Option<u8> {
        self.closest_direction(self.bearing(from, to), |index, _| Some(index))
    }
}

/// Selection ignores actor path costs. Rebind after a terrain publication.
#[derive(Clone, Debug)]
pub struct TacticalCursor<'a> {
    graph: &'a TacticalGridGraph,
    current: TacticalSpanId,
}
impl<'a> TacticalCursor<'a> {
    pub fn new(graph: &'a TacticalGridGraph, start: TacticalSpanId) -> Option<Self> {
        graph.has_clearance(start, 0).then_some(Self {
            graph,
            current: start,
        })
    }
    pub fn current(&self) -> TacticalSpanId {
        self.current
    }

    /// Zero yaw looks down -Z. Positive radians rotate around +Y. Empty gaps
    /// up to the jump allowance can be skipped. A miss leaves selection intact.
    pub fn move_input(&mut self, input: MoveInput, yaw: f32) -> Option<TacticalSpanId> {
        let (sin, cos) = f64::from(yaw).sin_cos();
        let (x, z) = (f64::from(input.right), -f64::from(input.forward));
        let heading = [x * cos + z * sin, z * cos - x * sin];
        // Permit a forward neighbor up to 60 degrees away, but never slide
        // sideways when a cardinal move points off the map.
        let minimum = 0.5 * (x * x + z * z).sqrt();
        self.current = self.graph.closest_direction(heading, |index, dot| {
            if dot + f64::from(f32::EPSILON) < minimum {
                return None;
            }
            self.resolve_column(self.graph.directions()[usize::from(index)])
        })?;
        Some(self.current)
    }

    fn resolve_column(&self, dir: [i32; 2]) -> Option<TacticalSpanId> {
        let rules = self.graph.rules;
        for distance in 1..=1 + i32::from(rules.max_jump_gap) {
            let column = self.current.column.offset(dir, distance)?;
            let Some(col) = self.graph.column(column) else {
                continue;
            };
            let nearest = col.floors.iter().filter(|s| s.walkable).min_by_key(|s| {
                let dy = s.floor_substeps - self.current.floor_substeps;
                let step =
                    (-i64::from(rules.max_drop_down)..=i64::from(rules.max_step_up)).contains(&dy);
                (!step, dy.unsigned_abs(), s.floor_substeps)
            });
            if let Some(span) = nearest {
                return Some(span.id);
            }
        }
        None
    }

    /// Move exactly delta walkable floors in this column, skipping low ceilings.
    pub fn step_floor(&mut self, delta: i32) -> Option<TacticalSpanId> {
        let floors = &self.graph.column(self.current.column)?.floors;
        let mut walkable = floors.iter().filter(|s| s.walkable);
        let index = walkable.clone().position(|s| s.id == self.current)?;
        self.current = walkable.nth(index.checked_add_signed(delta as isize)?)?.id;
        Some(self.current)
    }
}
