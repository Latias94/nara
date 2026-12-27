//! AI overlay primitives in world coordinates. Use XY with Z zero for 2D views.

use nara_ecs::Resource;

pub const MAX_AI_FLOW_ARROWS: usize = 1024;
pub const MAX_AI_INFLUENCE_CELLS: usize = 1024;
pub const MAX_AI_EQS_CANDIDATES: usize = 256;
pub const MAX_AI_TARGET_LINES: usize = 256;

/// Simulation plane for 2D-in-3D AI overlay primitives (flow, influence cells, EQS markers).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AiOverlayPlane {
    #[default]
    Xy,
    Xz,
}

impl AiOverlayPlane {
    /// Map a 2D simulation point `[u, v]` onto the configured plane at `elevation`.
    pub const fn point(self, uv: [f32; 2], elevation: f32) -> [f32; 3] {
        match self {
            Self::Xy => [uv[0], uv[1], elevation],
            Self::Xz => [uv[0], elevation, uv[1]],
        }
    }

    /// Map a 2D simulation vector `[du, dv]` onto the configured plane.
    pub const fn delta(self, dv: [f32; 2]) -> [f32; 3] {
        match self {
            Self::Xy => [dv[0], dv[1], 0.0],
            Self::Xz => [dv[0], 0.0, dv[1]],
        }
    }

    /// Secondary in-plane basis axis paired with `+X` (`+Y` in `Xy`, `+Z` in `Xz`).
    pub const fn secondary_axis(self) -> [f32; 3] {
        match self {
            Self::Xy => [0.0, 1.0, 0.0],
            Self::Xz => [0.0, 0.0, 1.0],
        }
    }
}

/// One committed tick, shared by game and editor debug views.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct AiOverlaySnapshot {
    pub tick: u64,
    pub digest: [u8; 32],
    pub plane: AiOverlayPlane,
    pub flow_arrows: AiOverlayBatch<AiFlowArrow, MAX_AI_FLOW_ARROWS>,
    pub influence_cells: AiOverlayBatch<AiInfluenceCell, MAX_AI_INFLUENCE_CELLS>,
    pub eqs_candidates: AiOverlayBatch<AiEqsCandidate, MAX_AI_EQS_CANDIDATES>,
    pub target_lines: AiOverlayBatch<AiTargetLine, MAX_AI_TARGET_LINES>,
}

/// Keeps the first CAP primitives in publication order. Independent budgets
/// prevent a dense field from displacing agent-specific geometry.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AiOverlayBatch<T, const CAP: usize> {
    items: Vec<T>,
    truncated: bool,
}

impl<T, const CAP: usize> AiOverlayBatch<T, CAP> {
    /// Returns false when the primitive was dropped.
    pub fn push(&mut self, item: T) -> bool {
        if self.items.len() == CAP {
            self.truncated = true;
            return false;
        }
        self.items.push(item);
        true
    }

    pub fn as_slice(&self) -> &[T] {
        &self.items
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.truncated = false;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AiFlowArrow {
    pub start: [f32; 3],
    pub end: [f32; 3],
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AiInfluenceCell {
    pub center: [f32; 3],
    /// Half extents on the XY plane in 2D or XZ plane in 3D.
    pub half_extents: [f32; 2],
    pub influence: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AiEqsCandidate {
    pub agent_id: u64,
    pub position: [f32; 3],
    pub score: f32,
    pub selected: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AiTargetLine {
    pub agent_id: u64,
    pub start: [f32; 3],
    pub end: [f32; 3],
}

#[test]
fn budgets_are_independent_and_reset_on_clear() {
    let mut snapshot = AiOverlaySnapshot::default();
    for _ in 0..MAX_AI_FLOW_ARROWS {
        assert!(snapshot.flow_arrows.push(AiFlowArrow::default()));
    }
    assert!(!snapshot.flow_arrows.push(AiFlowArrow::default()));
    assert_eq!(snapshot.flow_arrows.as_slice().len(), MAX_AI_FLOW_ARROWS);
    assert!(snapshot.flow_arrows.truncated());
    assert!(snapshot.target_lines.push(AiTargetLine::default()));
    snapshot.flow_arrows.clear();
    assert!(!snapshot.flow_arrows.truncated());
    assert!(snapshot.flow_arrows.as_slice().is_empty());
}
