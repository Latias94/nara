use super::{TacticalEdge, TacticalGridGraph, TacticalMoveKind, TacticalSpanId};
use crate::GridTopology;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

/// Policy-free traversal decision returned by a caller-supplied filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TacticalStepPolicy {
    /// Edge cannot be traversed.
    Blocked,
    /// Edge can be traversed at `cost` and movement may stop on the target span.
    PassAndStop { cost: u32 },
    /// Edge can be traversed at `cost`, but movement cannot stop on the target span
    /// (for example, passing through an ally-occupied span).
    PassOnly { cost: u32 },
    /// Entering the target span at `cost` consumes remaining movement and forbids
    /// expanding outgoing edges from this entry (for example, enemy ZOC or hazards).
    StopOnEnter { cost: u32 },
}

/// Caller-supplied cost, clearance, stop, and heuristic policy for 3D graph search.
pub trait TacticalTraversalFilter {
    fn evaluate(&self, from: TacticalSpanId, edge: &TacticalEdge) -> TacticalStepPolicy;

    /// Optional admissible lower bound on remaining cost from `from` to `goal`.
    /// Defaults to `0` (exact Dijkstra) so arbitrary custom edge costs remain optimal.
    fn heuristic(&self, _from: TacticalSpanId, _goal: TacticalSpanId) -> u64 {
        0
    }
}

/// Default policy-free filter using `TacticalGridGraph`'s built-in integer costs,
/// clearance checks and a lattice lower bound. Temporary shortcuts disable that bound.
#[derive(Clone, Copy, Debug)]
pub struct DefaultTacticalFilter<'a> {
    graph: &'a TacticalGridGraph,
    clearance_substeps: u32,
}

impl<'a> DefaultTacticalFilter<'a> {
    pub const fn new(graph: &'a TacticalGridGraph, clearance_substeps: u32) -> Self {
        Self {
            graph,
            clearance_substeps,
        }
    }
}

impl TacticalTraversalFilter for DefaultTacticalFilter<'_> {
    fn evaluate(&self, _from: TacticalSpanId, edge: &TacticalEdge) -> TacticalStepPolicy {
        if !self
            .graph
            .has_clearance(edge.target, self.clearance_substeps)
        {
            return TacticalStepPolicy::Blocked;
        }
        TacticalStepPolicy::PassAndStop {
            cost: self.graph.cost(edge),
        }
    }

    fn heuristic(&self, from: TacticalSpanId, goal: TacticalSpanId) -> u64 {
        // A rope or bridge can cross arbitrarily many cells for a fixed cost.
        if !self.graph.dynamic_edges().is_empty() {
            return 0;
        }
        let da = i64::from(goal.column.a) - i64::from(from.column.a);
        let db = i64::from(goal.column.b) - i64::from(from.column.b);
        let ua = da.unsigned_abs();
        let ub = db.unsigned_abs();
        if self.graph.topology != GridTopology::Cube {
            let uc = da.saturating_add(db).unsigned_abs();
            let hex_distance = ua.saturating_add(ub).saturating_add(uc) / 2;
            hex_distance.saturating_mul(8)
        } else if self.graph.rules.diagonals {
            let diag = ua.min(ub);
            let straight = ua.max(ub) - diag;
            diag.saturating_mul(11)
                .saturating_add(straight.saturating_mul(8))
        } else {
            ua.saturating_add(ub).saturating_mul(8)
        }
    }
}

/// One step along a multi-floor 3D tactical path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TacticalPathStep {
    pub span: TacticalSpanId,
    pub move_kind: TacticalMoveKind,
    pub cumulative_cost: u64,
}

/// Reconstructed deterministic 3D tactical path from `start`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TacticalPath {
    pub start: TacticalSpanId,
    pub steps: Vec<TacticalPathStep>,
    pub total_cost: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct OpenEntry {
    priority: u64,
    cost: u64,
    span: TacticalSpanId,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SearchNode {
    stop_cost: Option<u64>,
    stop_parent: Option<(TacticalSpanId, TacticalMoveKind)>,
    expand_cost: Option<u64>,
    expand_parent: Option<(TacticalSpanId, TacticalMoveKind)>,
}

/// Reusable caller-owned search scratch buffer. Avoids thread-local state and
/// guarantees deterministic tie-breaking across threads and architectures.
#[derive(Clone, Debug, Default)]
pub struct TacticalSearchScratch {
    open: BinaryHeap<Reverse<OpenEntry>>,
    nodes: BTreeMap<TacticalSpanId, SearchNode>,
}

impl TacticalSearchScratch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.open.clear();
        self.nodes.clear();
    }
}

/// Bounded multi-floor reachability result supporting O(path_len) hover path preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TacticalReachableField {
    start: TacticalSpanId,
    max_cost: u64,
    nodes: BTreeMap<TacticalSpanId, SearchNode>,
}

impl TacticalReachableField {
    pub const fn start(&self) -> TacticalSpanId {
        self.start
    }

    pub const fn max_cost(&self) -> u64 {
        self.max_cost
    }

    /// Optimal cost to legally stop on `span`, or `None` if unreachable or pass-only.
    pub fn cost(&self, span: TacticalSpanId) -> Option<u64> {
        self.nodes.get(&span)?.stop_cost
    }

    /// Optimal cost to reach `span` (including `PassOnly` spans traversed en route).
    pub fn traversal_cost(&self, span: TacticalSpanId) -> Option<u64> {
        let node = self.nodes.get(&span)?;
        match (node.stop_cost, node.expand_cost) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub fn is_stoppable(&self, span: TacticalSpanId) -> bool {
        self.cost(span).is_some()
    }

    /// Deterministic sorted iterator of all spans where movement may stop.
    pub fn stoppable_spans(&self) -> impl Iterator<Item = (TacticalSpanId, u64)> + '_ {
        self.nodes
            .iter()
            .filter_map(|(&span, node)| node.stop_cost.map(|cost| (span, cost)))
    }

    /// Reconstructs an optimal legal path ending on `goal` without re-running search.
    pub fn reconstruct_path(&self, goal: TacticalSpanId) -> Option<TacticalPath> {
        reconstruct_from_nodes(self.start, goal, &self.nodes)
    }
}

fn reconstruct_from_nodes(
    start: TacticalSpanId,
    goal: TacticalSpanId,
    nodes: &BTreeMap<TacticalSpanId, SearchNode>,
) -> Option<TacticalPath> {
    let total_cost = nodes.get(&goal)?.stop_cost?;
    if goal == start {
        return Some(TacticalPath {
            start,
            steps: Vec::new(),
            total_cost: 0,
        });
    }
    let mut reversed = Vec::new();
    let (mut prev, mut move_kind) = nodes.get(&goal)?.stop_parent?;
    reversed.push(TacticalPathStep {
        span: goal,
        move_kind,
        cumulative_cost: total_cost,
    });
    let mut guard = nodes.len();
    while prev != start {
        guard = guard.checked_sub(1)?;
        let node = nodes.get(&prev)?;
        let cost = node.expand_cost?;
        let (next_prev, next_move) = node.expand_parent?;
        reversed.push(TacticalPathStep {
            span: prev,
            move_kind: next_move,
            cumulative_cost: cost,
        });
        prev = next_prev;
        move_kind = next_move;
    }
    let _ = move_kind;
    reversed.reverse();
    Some(TacticalPath {
        start,
        steps: reversed,
        total_cost,
    })
}

impl TacticalGridGraph {
    /// Returns the default clearance-aware filter with an admissible heuristic.
    pub const fn default_filter(&self, clearance_substeps: u32) -> DefaultTacticalFilter<'_> {
        DefaultTacticalFilter::new(self, clearance_substeps)
    }

    /// Computes all multi-floor spans reachable from `start` within `max_cost`.
    pub fn reachable_spans(
        &self,
        start: TacticalSpanId,
        max_cost: u64,
        filter: &impl TacticalTraversalFilter,
        scratch: &mut TacticalSearchScratch,
    ) -> TacticalReachableField {
        scratch.clear();
        if self.span(start).is_none_or(|s| !s.walkable) {
            return TacticalReachableField {
                start,
                max_cost,
                nodes: BTreeMap::new(),
            };
        }
        scratch.nodes.insert(
            start,
            SearchNode {
                stop_cost: Some(0),
                stop_parent: None,
                expand_cost: Some(0),
                expand_parent: None,
            },
        );
        scratch.open.push(Reverse(OpenEntry {
            priority: 0,
            cost: 0,
            span: start,
        }));
        while let Some(Reverse(entry)) = scratch.open.pop() {
            if scratch.nodes.get(&entry.span).and_then(|n| n.expand_cost) != Some(entry.cost) {
                continue;
            }
            for edge in self.edges_from(entry.span) {
                let policy = filter.evaluate(entry.span, edge);
                let (step_cost, allow_stop, allow_expand) = match policy {
                    TacticalStepPolicy::Blocked => continue,
                    TacticalStepPolicy::PassAndStop { cost } => (cost, true, true),
                    TacticalStepPolicy::PassOnly { cost } => (cost, false, true),
                    TacticalStepPolicy::StopOnEnter { cost } => (cost, true, false),
                };
                let next_cost = entry.cost.saturating_add(u64::from(step_cost));
                if next_cost > max_cost {
                    continue;
                }
                let node = scratch.nodes.entry(edge.target).or_default();
                if allow_stop && node.stop_cost.is_none_or(|best| next_cost < best) {
                    node.stop_cost = Some(next_cost);
                    node.stop_parent = Some((entry.span, edge.move_kind));
                }
                if allow_expand && node.expand_cost.is_none_or(|best| next_cost < best) {
                    node.expand_cost = Some(next_cost);
                    node.expand_parent = Some((entry.span, edge.move_kind));
                    scratch.open.push(Reverse(OpenEntry {
                        priority: next_cost,
                        cost: next_cost,
                        span: edge.target,
                    }));
                }
            }
        }
        TacticalReachableField {
            start,
            max_cost,
            nodes: scratch.nodes.clone(),
        }
    }

    /// Finds an optimal deterministic 3D path from `start` to `goal` using A*.
    pub fn find_path(
        &self,
        start: TacticalSpanId,
        goal: TacticalSpanId,
        max_cost: Option<u64>,
        filter: &impl TacticalTraversalFilter,
        scratch: &mut TacticalSearchScratch,
    ) -> Option<TacticalPath> {
        scratch.clear();
        if self.span(start).is_none_or(|s| !s.walkable)
            || self.span(goal).is_none_or(|s| !s.walkable)
        {
            return None;
        }
        if start == goal {
            return Some(TacticalPath {
                start,
                steps: Vec::new(),
                total_cost: 0,
            });
        }
        let budget = max_cost.unwrap_or(u64::MAX);
        scratch.nodes.insert(
            start,
            SearchNode {
                stop_cost: Some(0),
                stop_parent: None,
                expand_cost: Some(0),
                expand_parent: None,
            },
        );
        scratch.open.push(Reverse(OpenEntry {
            priority: filter.heuristic(start, goal),
            cost: 0,
            span: start,
        }));
        let mut best_goal = u64::MAX;
        while let Some(Reverse(entry)) = scratch.open.pop() {
            if entry.priority >= best_goal || entry.priority > budget {
                break;
            }
            if scratch.nodes.get(&entry.span).and_then(|n| n.expand_cost) != Some(entry.cost) {
                continue;
            }
            for edge in self.edges_from(entry.span) {
                let policy = filter.evaluate(entry.span, edge);
                let (step_cost, allow_stop, allow_expand) = match policy {
                    TacticalStepPolicy::Blocked => continue,
                    TacticalStepPolicy::PassAndStop { cost } => (cost, true, true),
                    TacticalStepPolicy::PassOnly { cost } => (cost, false, true),
                    TacticalStepPolicy::StopOnEnter { cost } => (cost, true, false),
                };
                let next_cost = entry.cost.saturating_add(u64::from(step_cost));
                if next_cost > budget || next_cost >= best_goal {
                    continue;
                }
                let node = scratch.nodes.entry(edge.target).or_default();
                if allow_stop && node.stop_cost.is_none_or(|best| next_cost < best) {
                    node.stop_cost = Some(next_cost);
                    node.stop_parent = Some((entry.span, edge.move_kind));
                    if edge.target == goal {
                        best_goal = best_goal.min(next_cost);
                    }
                }
                if allow_expand && node.expand_cost.is_none_or(|best| next_cost < best) {
                    node.expand_cost = Some(next_cost);
                    node.expand_parent = Some((entry.span, edge.move_kind));
                    let priority = next_cost.saturating_add(filter.heuristic(edge.target, goal));
                    if priority < best_goal && priority <= budget {
                        scratch.open.push(Reverse(OpenEntry {
                            priority,
                            cost: next_cost,
                            span: edge.target,
                        }));
                    }
                }
            }
        }
        if best_goal == u64::MAX {
            None
        } else {
            reconstruct_from_nodes(start, goal, &scratch.nodes)
        }
    }
}
