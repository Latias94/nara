//! Privacy allowlist. Keep labels, text, composition data and binding values out of these records.
use crate::Ui;
use nara_ecs::Resource;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UiSurfaceSummary {
    pub surface_id: u64,
    pub layout_revision: u64,
    pub node_count: u32,
    pub visible: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UiFocusSnapshot {
    pub scope_id: Option<u64>,
    pub node_id: Option<u64>,
    pub trapped: bool,
    pub restore_node_id: Option<u64>,
    pub modal_depth: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UiVirtualizationSnapshot {
    pub total_items: u64,
    pub visible_items: u32,
    pub mounted_items: u32,
    pub pinned_items: u32,
    pub first_visible: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UiImeSnapshot {
    pub enabled: bool,
    pub composing: bool,
    pub candidate_valid: bool,
    pub client_current: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UiPresentationSnapshot {
    pub geometry_valid: bool,
    pub geometry_revision: u64,
    pub layout_revision: u64,
    pub surface_generation: Option<u64>,
    pub gpu_epoch: Option<u64>,
    pub frame_index: u64,
    pub presentation_sequence: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiBindingDiagnosticCode {
    BindingUnresolved,
    TypeMismatch,
    MissingTarget,
    InvalidValue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiBindingDiagnosticSummary {
    pub code: UiBindingDiagnosticCode,
    pub node_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiWhyDecisionKind {
    FocusDenied,
    FocusGranted,
    Hit,
    HitRejected,
    Miss,
    Consumed,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiWhyReason {
    ModalScope,
    Disabled,
    Hidden,
    NotMaterialized,
    OutsideViewport,
    Occluded,
    StaleGeometry,
    NoTarget,
    Eligible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiWhyCandidate {
    pub node_id: u64,
    pub eligible: bool,
    pub rank: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiWhyDecision {
    pub target_id: u64,
    pub decision: UiWhyDecisionKind,
    pub reason: UiWhyReason,
    pub scope_id: Option<u64>,
    pub blocking_scope_id: Option<u64>,
    pub materialized: bool,
    pub enabled: bool,
    pub visible: bool,
    pub candidates: Vec<UiWhyCandidate>,
    pub top_interactive_id: Option<u64>,
    pub requested_geometry: Option<u64>,
    pub current_geometry: Option<u64>,
    pub presented_geometry: Option<u64>,
    pub consumed_by_scope: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UiCausalSnapshot {
    pub available: bool,
    pub window: u64,
    pub seat: u32,
    pub surface_id: Option<u64>,
    pub surfaces: Vec<UiSurfaceSummary>,
    pub focus: UiFocusSnapshot,
    pub virtualization: UiVirtualizationSnapshot,
    pub ime: UiImeSnapshot,
    pub presentation: UiPresentationSnapshot,
    pub binding_diagnostics: Vec<UiBindingDiagnosticSummary>,
}

impl UiCausalSnapshot {
    pub fn unavailable() -> Self {
        Self::default()
    }
}

#[derive(Default, Resource)]
pub struct UiCausalState {
    snapshot: UiCausalSnapshot,
    decisions: Vec<UiWhyDecision>,
}

impl UiCausalState {
    pub fn snapshot(&self) -> UiCausalSnapshot {
        self.snapshot.clone()
    }

    pub fn why(&self, target_id: u64) -> Option<UiWhyDecision> {
        self.decisions
            .iter()
            .rev()
            .find(|d| d.target_id == target_id)
            .cloned()
    }
}

impl Ui {
    pub fn causal_snapshot(&self) -> UiCausalSnapshot {
        self.causal.snapshot()
    }

    pub fn causal_why(&self, target_id: u64) -> Option<UiWhyDecision> {
        self.causal.why(target_id)
    }
}
