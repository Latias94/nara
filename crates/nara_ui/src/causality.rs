//! Privacy allowlist. Keep labels, text, composition data and binding values out of these records.
use crate::Ui;
use std::collections::HashMap;
pub(crate) const CAPTURE_LIMIT: usize = 16;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct UiImeSnapshot {
    pub enabled: bool,
    pub composing: bool,
    pub candidate_valid: bool,
    pub client_current: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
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
    pub surfaces_total: usize,
    pub surfaces_truncated: usize,
    pub diagnostics_total: usize,
    pub diagnostics_truncated: usize,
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
    menus: HashMap<(WindowId, InputSeatId), (UiId, UiFocusSnapshot)>,
    revision: u64,
    capture_version: Option<u64>,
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

use crate::{MenuScopeId, UiDocument, UiId};
use fret_core::{NodeId, SeatId};
use nara_input::InputSeatId;
use nara_window::WindowId;

#[derive(Default, Debug)]
pub(crate) struct DocumentObservation {
    pub(crate) presentation: UiPresentationSnapshot,
    pub(crate) ime: UiImeSnapshot,
    hit: Option<HitRecord>,
    pub(crate) scope: u64,
    pub(crate) diagnostic_revision: u64,
    pub(crate) diagnostic_total: usize,
    pub(crate) diagnostics: Vec<UiBindingDiagnosticSummary>,
}
#[derive(Debug)]
struct HitRecord {
    decision: UiWhyDecision,
    sequence: u64,
    scope: u64,
    seat: SeatId,
    focus: Option<NodeId>,
}
impl UiDocument {
    pub(crate) fn invalidate_hit(&mut self, seat: InputSeatId, scope: u64) {
        let obs = &mut self.inner.observation;
        if obs
            .hit
            .as_ref()
            .is_some_and(|h| h.seat == SeatId(seat.get()))
        {
            obs.hit = None;
        }
        if obs.hit.is_none() {
            obs.scope = scope;
        }
    }
    fn current_hit(&self, seat: SeatId) -> Option<&HitRecord> {
        self.inner.observation.hit.as_ref().filter(|hit| {
            hit.seat == seat
                && hit.scope == self.inner.observation.scope
                && hit.decision.current_geometry == Some(self.layout_revision())
                && hit.focus == self.tree().focused_for_seat(seat)
        })
    }
    pub(crate) fn hit_decision(&mut self, node: Option<NodeId>, consumed: bool, seat: SeatId) {
        let tree = self.tree();
        let id = tree.semantics_id(node.unwrap_or(self.root()));
        let mut decision = self.decision(id, node);
        decision.decision = if node.is_none() {
            decision.reason = UiWhyReason::NoTarget;
            UiWhyDecisionKind::Miss
        } else if consumed {
            UiWhyDecisionKind::Consumed
        } else if !decision.enabled || !decision.visible {
            UiWhyDecisionKind::HitRejected
        } else {
            UiWhyDecisionKind::Hit
        };
        self.inner.observation.hit = Some(HitRecord {
            decision,
            seat,
            focus: tree.focused_for_seat(seat),
            scope: self.inner.observation.scope,
            sequence: crate::collection::identity(),
        });
    }
    fn decision(&self, id: u64, node: Option<NodeId>) -> UiWhyDecision {
        let tree = self.tree();
        let visible = node.is_some_and(|n| tree.eligibility(n).is_painted());
        let enabled = node.is_some_and(|n| {
            !tree
                .semantic_flags(n)
                .contains(fret_core::semantics::SemanticsFlags::DISABLED)
        });
        let reason = if node.is_none() {
            UiWhyReason::NotMaterialized
        } else if !visible {
            UiWhyReason::Hidden
        } else if !enabled {
            UiWhyReason::Disabled
        } else {
            UiWhyReason::Eligible
        };
        let p = self.inner.observation.presentation;
        UiWhyDecision {
            target_id: id,
            decision: UiWhyDecisionKind::FocusDenied,
            reason,
            scope_id: None,
            blocking_scope_id: None,
            materialized: node.is_some(),
            enabled,
            visible,
            candidates: node
                .map(|_| UiWhyCandidate {
                    node_id: id,
                    eligible: visible && enabled,
                    rank: 0,
                })
                .into_iter()
                .collect(),
            top_interactive_id: (visible && enabled).then_some(id),
            requested_geometry: None,
            current_geometry: Some(self.layout_revision()),
            presented_geometry: p.geometry_valid.then_some(p.layout_revision),
            consumed_by_scope: None,
        }
    }
}
impl UiCausalState {
    pub(crate) fn menu(
        &mut self,
        window: WindowId,
        seat: InputSeatId,
        top: Option<(UiId, MenuScopeId)>,
        depth: u32,
        restore: Option<u64>,
    ) {
        self.snapshot.window = window.get();
        self.snapshot.seat = seat.get();
        self.snapshot.surface_id = top.map(|t| t.0.raw());
        self.snapshot.focus = UiFocusSnapshot {
            scope_id: top.map(|t| t.1.0),
            modal_depth: depth,
            trapped: depth != 0,
            restore_node_id: restore,
            ..Default::default()
        };
        self.revision = crate::collection::identity();
        if let Some((surface, _)) = top {
            self.menus
                .insert((window, seat), (surface, self.snapshot.focus));
        } else {
            self.menus.remove(&(window, seat));
            if let Some(&(w, s)) = self.menus.keys().min_by_key(|(w, s)| (w.get(), s.get())) {
                self.snapshot.window = w.get();
                self.snapshot.seat = s.get();
            }
        }
    }
}
impl Ui {
    pub fn causal_snapshot(&self) -> UiCausalSnapshot {
        let s = &self.causal.snapshot;
        self.capture(None, WindowId::new(s.window), InputSeatId::new(s.seat))
    }
    pub fn causal_snapshot_for(&self, window: WindowId, seat: InputSeatId) -> UiCausalSnapshot {
        self.capture(Some(window), window, seat)
    }
    fn capture(
        &self,
        filter: Option<WindowId>,
        window: WindowId,
        seat: InputSeatId,
    ) -> UiCausalSnapshot {
        let surfaces = self.surfaces.borrow();
        let game_surfaces = surfaces.iter().filter(|(_, s)| !s.is_internal_world_hud());
        if game_surfaces.clone().next().is_none() {
            return UiCausalSnapshot::unavailable();
        }
        let mut s = UiCausalSnapshot {
            window: window.get(),
            seat: seat.get(),
            ..Default::default()
        };
        if let Some(&(id, focus)) = self.causal.menus.get(&(window, seat))
            && surfaces
                .get(&id)
                .is_some_and(|s| !s.is_internal_world_hud())
        {
            s.surface_id = Some(id.raw());
            s.focus = focus;
        }
        s.available = true;
        let seat = SeatId(s.seat);
        let mut selected = None;
        let mut best = 0;
        for (&id, surface) in game_surfaces.clone() {
            let doc = &surface.document;
            let tree = doc.tree();
            let visible = surface.world.visible;
            if filter.is_some_and(|w| surface.presented.is_some_and(|p| p.window != w)) {
                continue;
            }
            s.surfaces_total += 1;
            s.diagnostics_total += doc.inner.observation.diagnostic_total;
            let rank = if Some(id.raw()) == s.surface_id {
                6
            } else if doc.inner.observation.ime.client_current {
                5
            } else if tree.focused_for_seat(seat).is_some() {
                4
            } else if doc.current_hit(seat).is_some() {
                3
            } else if visible {
                2
            } else {
                1
            };
            if rank >= best {
                selected = Some((id, surface));
                best = rank;
            }
        }
        let Some((id, surface)) = selected else {
            return s;
        };
        for (&key, entry) in
            std::iter::once((&id, surface)).chain(game_surfaces.filter(|(key, entry)| {
                **key != id
                    && !filter.is_some_and(|w| entry.presented.is_some_and(|p| p.window != w))
            }))
        {
            let doc = &entry.document;
            if s.surfaces.len() < CAPTURE_LIMIT {
                s.surfaces.push(UiSurfaceSummary {
                    surface_id: key.raw(),
                    layout_revision: doc.layout_revision(),
                    node_count: doc.tree().len() as u32,
                    visible: entry.world.visible,
                });
            }
            s.binding_diagnostics.extend(
                doc.inner
                    .observation
                    .diagnostics
                    .iter()
                    .take(CAPTURE_LIMIT - s.binding_diagnostics.len())
                    .copied(),
            );
            if s.surfaces.len() == CAPTURE_LIMIT
                && s.binding_diagnostics.len() >= s.diagnostics_total.min(CAPTURE_LIMIT)
            {
                break;
            }
        }
        s.surfaces_truncated = s.surfaces_total - s.surfaces.len();
        s.diagnostics_truncated = s
            .diagnostics_total
            .saturating_sub(s.binding_diagnostics.len());
        let doc = &surface.document;
        let tree = doc.tree();
        s.surface_id = Some(id.raw());
        let focused = tree.focused_for_seat(seat);
        s.focus.node_id = focused.map(|n| tree.semantics_id(n));
        s.presentation = doc.inner.observation.presentation;
        if let Some(frame) = surface.presented {
            s.window = frame.window.get();
            s.presentation.frame_index = frame.frame_index;
        }
        if s.window == 0 {
            s.window = WindowId::PRIMARY.get();
        }
        if s.presentation.frame_index == 0 && surface.presented.is_none() {
            s.presentation.layout_revision = doc.layout_revision();
            s.presentation.geometry_valid =
                doc.prepared_revision() != 0 && tree.has_settled_surface_layout(doc.root());
        } else {
            s.presentation.geometry_valid &=
                s.presentation.layout_revision == doc.layout_revision();
        }
        s.ime = doc.inner.observation.ime;
        if let Some(node) = tree.ime_target_for_seat(doc.root(), seat) {
            s.ime.composing = tree.marked_range_utf16(node).is_some();
            #[cfg(not(feature = "wgpu"))]
            {
                s.ime.enabled = true;
            }
        } else {
            s.ime = UiImeSnapshot::default();
        }
        for &(owner, frame) in doc.inner.collections.frames.values() {
            if tree.kind(owner).is_none() {
                continue;
            }
            let v = &mut s.virtualization;
            v.total_items += frame.total as u64;
            v.visible_items += frame.visible as u32;
            v.mounted_items += frame.mounted as u32;
            v.pinned_items += frame.pinned as u32;
            v.first_visible = v
                .first_visible
                .into_iter()
                .chain(frame.first_visible.map(|i| i as u64))
                .min();
        }
        s
    }
    pub fn causal_why(&self, target_id: u64) -> Option<UiWhyDecision> {
        self.explain(&self.causal_snapshot(), target_id)
    }
    fn explain(&self, s: &UiCausalSnapshot, target_id: u64) -> Option<UiWhyDecision> {
        let surfaces = self.surfaces.borrow();
        let active = UiId(s.surface_id?);
        let doc = &surfaces.get(&active)?.document;
        let mut d = if let Some(hit) = doc
            .current_hit(SeatId(s.seat))
            .map(|h| &h.decision)
            .filter(|d| d.target_id == target_id && s.focus.node_id != Some(target_id))
        {
            hit.clone()
        } else if let Some(node) = doc.tree().node_for_semantics_id(target_id) {
            let mut decision = doc.decision(target_id, Some(node));
            if s.focus.node_id == Some(target_id) {
                decision.decision = UiWhyDecisionKind::FocusGranted;
            } else if decision.reason == UiWhyReason::Eligible {
                decision.reason = UiWhyReason::NoTarget;
            }
            decision
        } else if s.focus.trapped
            && let Some((other, node)) = surfaces
                .values()
                .filter(|s| !s.is_internal_world_hud())
                .find_map(|other| {
                    Some((
                        other,
                        other.document.tree().node_for_semantics_id(target_id)?,
                    ))
                })
        {
            let mut decision = other.document.decision(target_id, Some(node));
            decision.reason = UiWhyReason::ModalScope;
            decision.blocking_scope_id = s.focus.scope_id;
            decision
        } else {
            return self.causal.why(target_id);
        };
        d.scope_id = s.focus.scope_id;
        if d.decision == UiWhyDecisionKind::Consumed {
            d.consumed_by_scope = d.scope_id;
        }
        Some(d)
    }
}

/// Publish a bounded, text-free copy for ECS readers after menu cleanup. Direct
/// access through Ui also observes changes made after the last scheduled frame.
pub(crate) fn publish(ui: nara_ecs::NonSend<Ui>, mut state: nara_ecs::ResMut<UiCausalState>) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut version = DefaultHasher::new();
    ui.causal.revision.hash(&mut version);
    let seat = SeatId(ui.causal.snapshot.seat);
    for (id, surface) in ui
        .surfaces
        .borrow()
        .iter()
        .filter(|(_, s)| !s.is_internal_world_hud())
    {
        let doc = &surface.document;
        let tree = doc.tree();
        let obs = &doc.inner.observation;
        let focused = tree.focused_for_seat(seat);
        let ime_target = tree.ime_target_for_seat(doc.root(), seat);
        let marked = ime_target.and_then(|node| tree.marked_range_utf16(node));
        (
            id.raw(),
            doc.contract_revision(),
            doc.layout_revision(),
            doc.prepared_revision() != 0,
            tree.has_settled_surface_layout(doc.root()),
            tree.len(),
            surface.world.visible,
            obs.diagnostic_revision,
            obs.ime,
        )
            .hash(&mut version);
        (
            obs.presentation.layout_revision,
            obs.presentation.geometry_valid,
            obs.presentation.geometry_revision,
            obs.presentation.surface_generation,
            obs.presentation.gpu_epoch,
        )
            .hash(&mut version);
        focused
            .map(|node| (node, tree.semantics_id(node)))
            .hash(&mut version);
        (ime_target, marked.map(|range| (range.start, range.end))).hash(&mut version);
        obs.hit.as_ref().map(|hit| hit.sequence).hash(&mut version);
        surface.presented.map(|p| p.window.get()).hash(&mut version);
        for &(owner, frame) in doc.inner.collections.frames.values() {
            if tree.kind(owner).is_none() {
                continue;
            }
            (
                frame.total,
                frame.visible,
                frame.mounted,
                frame.pinned,
                frame.first_visible,
            )
                .hash(&mut version);
        }
    }
    let version = version.finish();
    if state.capture_version == Some(version) {
        // Presentation advances even while the tree, bindings and focus are unchanged.
        if let Some(id) = state.snapshot.surface_id
            && let Some(surface) = ui.surfaces.borrow().get(&UiId(id))
            && let Some(frame) = surface.presented
        {
            let mut current = surface.document.inner.observation.presentation;
            current.frame_index = frame.frame_index;
            current.geometry_valid &= current.layout_revision == surface.document.layout_revision();
            if state.snapshot.presentation != current {
                state.snapshot.presentation = current;
            }
        }
        return;
    }
    state.capture_version = Some(version);
    let snapshot = ui.causal_snapshot();
    state.decisions.clear();
    let hit = snapshot.surface_id.and_then(|id| {
        let surfaces = ui.surfaces.borrow();
        let doc = &surfaces.get(&UiId(id))?.document;
        doc.current_hit(SeatId(snapshot.seat))
            .map(|h| h.decision.target_id)
    });
    for target in [snapshot.focus.node_id, hit].into_iter().flatten() {
        if state.why(target).is_none()
            && let Some(d) = ui.explain(&snapshot, target)
        {
            state.decisions.push(d);
        }
    }
    state.snapshot = snapshot;
}
