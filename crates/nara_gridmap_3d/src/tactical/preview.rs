use super::*;
use std::collections::VecDeque;

/// The host owns weapon ranges, arcs and faction policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TacticalThreatZone {
    pub source: TacticalSpanId,
    pub spans: BTreeSet<TacticalSpanId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TacticalThreatPreview {
    pub source: TacticalSpanId,
    /// First outside-to-inside crossing, excluding an already occupied zone.
    pub first_entry: Option<TacticalSpanId>,
    pub threatens_destination: bool,
    pub destination_cover: GridCoverClass,
    /// Direct LOS at seven substeps, with no cover on any tied source face.
    /// Corner peeks require a separate firing action and do not confer a flank.
    pub flanks_source: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TacticalMovePreview {
    pub path: TacticalPath,
    pub elevation_delta_substeps: i64,
    /// Path order, excluding the starting floor.
    pub hazards: Vec<(TacticalSpanId, SurfaceHazard)>,
    /// Weakest cover toward active threats, or best available cover when safe.
    pub destination_cover: GridCoverClass,
    pub threats: Vec<TacticalThreatPreview>,
}

impl TacticalGridGraph {
    // A ray on a face bisector benefits from the strongest tied cover. Scale
    // the tolerance to the projection to absorb hex normalization roundoff.
    fn cover_toward(&self, from: TacticalSpanId, to: TacticalSpanId) -> GridCoverClass {
        let mut scores = [0.; 8];
        let mut best = 0_f64;
        for (i, dot) in self.direction_scores(self.bearing(from.column, to.column)) {
            scores[i as usize] = dot;
            best = best.max(dot);
        }
        if best == 0. {
            return GridCoverClass::None;
        }
        scores
            .iter()
            .enumerate()
            .filter(|&(_, &dot)| best - dot <= 16. * f64::EPSILON * best)
            .map(|(i, _)| self.directional_cover(from, i as u8).0)
            .max_by_key(|cover| *cover as u8)
            .unwrap_or_default()
    }
}

impl TacticalMovePreview {
    /// Uses the same traversal policy as the eventual move. A missing target
    /// or a pass-only landing returns None without changing simulation state.
    pub fn compute(
        graph: &TacticalGridGraph,
        start: TacticalSpanId,
        goal: TacticalSpanId,
        filter: &impl TacticalTraversalFilter,
        scratch: &mut TacticalSearchScratch,
        field: &SurfaceHazardField,
        zones: &[TacticalThreatZone],
    ) -> Option<Self> {
        Self::compute_within(graph, (start, goal), None, filter, scratch, field, zones)
    }

    /// Search from start to goal with an inclusive movement budget. None
    /// permits an unbounded search. Over-budget destinations have no preview.
    pub fn compute_within(
        graph: &TacticalGridGraph,
        (start, goal): (TacticalSpanId, TacticalSpanId),
        max_cost: Option<u64>,
        filter: &impl TacticalTraversalFilter,
        scratch: &mut TacticalSearchScratch,
        field: &SurfaceHazardField,
        zones: &[TacticalThreatZone],
    ) -> Option<Self> {
        let path = graph.find_path(start, goal, max_cost, filter, scratch)?;
        let hazards = path
            .steps
            .iter()
            .filter_map(|s| Some((s.span, field.get(s.span)?)))
            .collect();
        let mut threats = Vec::new();
        for zone in zones {
            if !graph.has_clearance(zone.source, 0) {
                continue;
            }
            let mut inside = zone.spans.contains(&start);
            let mut first_entry = None;
            for step in &path.steps {
                let next = zone.spans.contains(&step.span);
                if next && !inside {
                    first_entry.get_or_insert(step.span);
                }
                inside = next;
            }
            let flanks_source = goal.column != zone.source.column
                && graph.cover_toward(zone.source, goal) == GridCoverClass::None
                && graph.line_of_sight(goal, zone.source, 7, None);
            threats.push(TacticalThreatPreview {
                source: zone.source,
                first_entry,
                threatens_destination: inside,
                destination_cover: graph.cover_toward(goal, zone.source),
                flanks_source,
            });
        }
        let destination_cover = threats
            .iter()
            .filter(|t| t.threatens_destination)
            .map(|t| t.destination_cover)
            .min_by_key(|cover| *cover as u8)
            .unwrap_or_else(|| {
                (0..graph.directions().len())
                    .map(|i| graph.directional_cover(goal, i as u8).0)
                    .max_by_key(|cover| *cover as u8)
                    .unwrap_or_default()
            });
        Some(Self {
            path,
            elevation_delta_substeps: goal.floor_substeps - start.floor_substeps,
            hazards,
            destination_cover,
            threats,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TacticalUndoError {
    #[error("checkpoint stack is empty")]
    Empty,
    #[error("checkpoint digest mismatch")]
    DigestMismatch,
}

/// Owned pre-action states, oldest evicted first. Supply a canonical digest of
/// simulation state, including RNG, hazards and temporary links. Zero disables recording.
#[derive(Clone, Debug)]
pub struct TacticalUndoStack<S> {
    capacity: usize,
    digest: fn(&S) -> [u8; 32],
    entries: VecDeque<([u8; 32], S)>,
}
impl<S> TacticalUndoStack<S> {
    pub fn new(capacity: usize, digest: fn(&S) -> [u8; 32]) -> Self {
        Self {
            capacity,
            digest,
            entries: VecDeque::new(),
        }
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn latest_digest(&self) -> Option<[u8; 32]> {
        self.entries.back().map(|e| e.0)
    }
    pub fn checkpoint(&mut self, state: S) -> [u8; 32] {
        let digest = (self.digest)(&state);
        if self.capacity > 0 {
            if self.len() == self.capacity {
                self.entries.pop_front();
            }
            self.entries.push_back((digest, state));
        }
        digest
    }
    /// Verify both the replay token and the stored payload before consuming it.
    pub fn undo(&mut self, expected: [u8; 32]) -> Result<S, TacticalUndoError> {
        let (digest, state) = self.entries.back().ok_or(TacticalUndoError::Empty)?;
        if *digest != expected || (self.digest)(state) != expected {
            return Err(TacticalUndoError::DigestMismatch);
        }
        self.entries
            .pop_back()
            .map(|(_, state)| state)
            .ok_or(TacticalUndoError::Empty)
    }
}
