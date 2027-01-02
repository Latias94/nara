use super::{restoration::Bookmark, *};
use crate::Ui;
use fret_core::{SeatId, behaviors::FocusScope};
use nara_ecs::{NonSendMut, Res, ResMut, Resource, SystemParam};
use nara_input::{
    ActionMaps, ActionState, InputCapture, InputContextLayer, InputContextToken, InputEdgeKind,
    InputFrame, InputWindowEvent, InputWindowId, ModalPolicy, VirtualControls,
};
struct Entry {
    scope: MenuFocusScope,
    token: InputContextToken,
    binding: u64,
    document: u64,
    owns_scope: bool,
    saved: Bookmark,
    had_map: bool,
    cancellation: u64,
}
#[derive(Default, Resource)]
pub(crate) struct MenuScopes(Vec<Entry>);
impl MenuScopes {
    fn top(&self, window: WindowId, seat: InputSeatId) -> Option<usize> {
        self.0
            .iter()
            .rposition(|e| e.scope.window == window && e.scope.seat == seat)
    }
    #[cfg(any(feature = "wgpu", feature = "a11y"))]
    pub(crate) fn admits(
        &self,
        window: WindowId,
        seat: InputSeatId,
        surface: UiId,
        keyboard: bool,
    ) -> bool {
        let Some(top) = self.top(window, seat) else {
            return true;
        };
        self.0[top].scope.surface == surface
            || (!keyboard
                && !self.0.iter().any(|entry| {
                    entry.scope.window == window && entry.scope.seat == seat && entry.scope.modal
                }))
    }
}
/// The non-send borrow serializes Fret, context, capture and live action changes.
#[derive(SystemParam)]
pub struct MenuFocusCoordinator<'w> {
    ui: NonSendMut<'w, Ui>,
    scopes: ResMut<'w, MenuScopes>,
    maps: ResMut<'w, ActionMaps>,
    actions: ResMut<'w, ActionState>,
    controls: ResMut<'w, VirtualControls>,
    capture: ResMut<'w, InputCapture>,
    #[cfg(feature = "wgpu")]
    routes: Option<ResMut<'w, crate::native_ui::WorldUiRoutes>>,
}
impl MenuFocusCoordinator<'_> {
    pub fn active(&self, window: WindowId, seat: InputSeatId) -> Option<&MenuFocusScope> {
        self.scopes
            .top(window, seat)
            .map(|i| &self.scopes.0[i].scope)
    }
    /// Nested scopes are ordered by opening time within one window and seat.
    /// Priority selects the action layer. Modal blocking applies to the whole seat.
    pub fn open(&mut self, scope: MenuFocusScope) -> Result<(), MenuFocusError> {
        if self.scopes.0.iter().any(|e| e.scope.id == scope.id) {
            return Err(MenuFocusError::Duplicate);
        }
        if scope.modal && (scope.priority <= 0 || scope.context == ActionContext::gameplay()) {
            return Err(MenuFocusError::InvalidModal);
        }
        let seat = scope.seat;
        let cursor = SeatId(seat.get());
        let window = scope.window;
        let surface = scope.surface;
        let prior = self.scopes.top(window, seat);
        let saved = prior.and_then(|n| {
            let old = &self.scopes.0[n].scope;
            self.ui
                .document(old.surface)
                .map(|doc| Bookmark::save(&doc, cursor, &old.initial_focus.scope))
        });
        let binding = self.ui.binding_generation(surface);
        let mut doc = self
            .ui
            .document_mut(surface)
            .ok_or(MenuFocusError::MissingSurface)?;
        let root = doc.root();
        let document = doc.contract_revision();
        // Fret scopes are shared by all seats. Leave authored root scopes intact.
        let owns_scope = self
            .scopes
            .0
            .iter()
            .find(|e| e.document == document && e.scope.surface == surface)
            .map_or_else(
                || {
                    doc.tree()
                        .scope_tree()
                        .scope_for(root, fret_core::behaviors::ScopeKind::FocusScope)
                        .is_none()
                },
                |e| e.owns_scope,
            );
        let trap = scope.modal
            || self
                .scopes
                .0
                .iter()
                .any(|e| e.document == document && e.scope.surface == surface && e.scope.modal);
        let target = restoration::initial(&doc, cursor, &scope.initial_focus)
            .ok_or(MenuFocusError::InvalidFocus)?;
        let policy = if scope.modal {
            ModalPolicy::BlockLower
        } else {
            ModalPolicy::ConsumeMatched
        };
        let layer =
            InputContextLayer::new(scope.context.clone(), scope.priority, policy).for_seat(seat);
        // All fallible context checks precede Fret mutation. Install the scope only
        // after Fret accepts the target. No fallible operations follow publication.
        let token = self
            .maps
            .push_context_if(layer, || {
                let tree = doc.focus_tree();
                if tree.focused_for_seat(cursor) != Some(target)
                    && !tree.set_focus_for_seat(root, cursor, target)
                {
                    return false;
                }
                if owns_scope {
                    tree.set_focus_scope(
                        root,
                        Some(FocusScope::default().with(|scope| {
                            scope.trap = trap;
                            scope.remember_last = true;
                        })),
                    );
                }
                true
            })?
            .ok_or(MenuFocusError::InvalidFocus)?;
        drop(doc);
        if let (Some(n), Some(saved)) = (prior, saved) {
            let lower = &mut self.scopes.0[n];
            lower.saved = saved;
            if lower.scope.surface != surface
                && let Some(mut doc) = self.ui.document_mut(lower.scope.surface)
            {
                doc.focus_tree().clear_focus_for_seat(cursor);
            }
        }
        if scope.modal {
            self.controls.cancel_seat(seat, &mut self.actions);
        }
        self.sync(window, seat);
        let cancellation = self
            .capture
            .last_cancellation(InputWindowId::new(window.get()), seat)
            .unwrap_or_default();
        self.scopes.0.push(Entry {
            scope,
            token,
            binding,
            document,
            owns_scope,
            saved: Bookmark::default(),
            had_map: self.maps.get(seat).is_some(),
            cancellation,
        });
        self.publish(window, seat);
        Ok(())
    }
    fn publish(&mut self, window: WindowId, seat: InputSeatId) {
        let mut stack = self
            .scopes
            .0
            .iter()
            .rev()
            .filter(|e| e.scope.window == window && e.scope.seat == seat);
        let depth = stack.clone().filter(|e| e.scope.modal).count() as u32;
        let top = stack.next().map(|e| (e.scope.surface, e.scope.id));
        let restore = stack.next().and_then(|e| e.saved.node_id);
        self.ui.causal.menu(window, seat, top, depth, restore);
        let endpoint = (window, seat);
        let epoch = crate::collection::identity();
        if top.is_some() {
            self.ui.active_scopes.insert(endpoint, (top, epoch));
        } else {
            self.ui.active_scopes.remove(&endpoint);
        }
        #[cfg(feature = "wgpu")]
        if let Some(routes) = &mut self.routes {
            routes.revoke_occluded(&self.ui, &self.scopes, window, seat);
            self.controls
                .retain_ui_contacts(InputWindowId::new(window.get()), seat, |token| {
                    self.scopes.admits(window, seat, UiId(token.0), false)
                });
        }
        for surface in self.ui.surfaces.borrow_mut().values_mut() {
            surface.document.capture_row_actions();
            if surface.presented.is_none_or(|p| p.window == window) {
                surface.document.invalidate_hit(seat, epoch);
            }
            surface
                .document
                .inner
                .collections
                .publish_scope(endpoint, top, epoch);
        }
    }
    fn sync(&mut self, window: WindowId, seat: InputSeatId) {
        self.actions.invalidate_mappings(&self.maps);
        self.capture
            .suppress_held(InputWindowId::new(window.get()), seat);
        #[cfg(feature = "wgpu")]
        if let Some(routes) = &mut self.routes {
            routes.reset_navigation(window, seat);
        }
    }
    pub fn close(&mut self, id: MenuScopeId) -> bool {
        let Some(n) = self.scopes.0.iter().position(|e| e.scope.id == id) else {
            return false;
        };
        let entry = self.scopes.0.remove(n);
        let scope = entry.scope;
        let seat = scope.seat;
        let window = scope.window;
        let cursor = SeatId(seat.get());
        let lower = self.scopes.top(window, seat);
        let top = lower.is_none_or(|i| i < n);
        self.maps.pop_context(entry.token);
        if let Some(mut doc) = self.ui.document_mut(scope.surface)
            && doc.contract_revision() == entry.document
        {
            let root = doc.root();
            let tree = doc.focus_tree();
            if top {
                tree.clear_focus_for_seat(cursor);
            }
            if entry.owns_scope {
                let shared = self
                    .scopes
                    .0
                    .iter()
                    .rev()
                    .filter(|e| e.scope.surface == scope.surface && e.document == entry.document)
                    .max_by_key(|e| e.scope.modal);
                tree.set_focus_scope(
                    root,
                    shared.map(|e| {
                        FocusScope::default().with(|scope| {
                            scope.trap = e.scope.modal;
                            scope.remember_last = true;
                        })
                    }),
                );
            }
        }
        self.publish(window, seat);
        if !top {
            return true;
        }
        let endpoint = InputWindowId::new(window.get());
        if self.capture.is_active(seat) && self.capture.blocks_ime(endpoint) {
            self.capture.cancel();
        }
        self.sync(window, seat);
        if let Some(n) = lower {
            let lower = &mut self.scopes.0[n];
            lower.cancellation = self
                .capture
                .last_cancellation(endpoint, seat)
                .unwrap_or_default();
            if let Some(mut doc) = self.ui.document_mut(lower.scope.surface)
                && doc.contract_revision() == lower.document
            {
                lower.saved.restore(
                    &mut doc,
                    cursor,
                    scope.return_focus.as_ref(),
                    &lower.scope.initial_focus,
                );
            }
        }
        true
    }
    pub fn remove_seat(&mut self, seat: InputSeatId) {
        while let Some(id) = self
            .scopes
            .0
            .iter()
            .rev()
            .find(|e| e.scope.seat == seat)
            .map(|e| e.scope.id)
        {
            self.close(id);
        }
    }
}
pub(super) fn cleanup(
    mut menu: MenuFocusCoordinator,
    frame: Res<InputFrame>,
    #[cfg(feature = "wgpu")] seats: Option<Res<crate::UiInputSeats>>,
    #[cfg(feature = "wgpu")] single: Option<Res<crate::UiInputSeat>>,
) {
    if menu.scopes.0.is_empty() {
        return;
    }
    let mut stale = Vec::new();
    for (index, e) in menu.scopes.0.iter().enumerate() {
        let s = &e.scope;
        let window = InputWindowId::new(s.window.get());
        let retired = frame.edges().iter().any(|edge| {
            edge.window == window
                && matches!(
                    edge.kind,
                    InputEdgeKind::Window(
                        InputWindowEvent::SurfaceRetired | InputWindowEvent::CloseRequested
                    )
                )
        });
        let cancelled = menu.scopes.top(s.window, s.seat) == Some(index)
            && menu
                .capture
                .last_cancellation(window, s.seat)
                .is_some_and(|n| n > e.cancellation);
        #[cfg(feature = "wgpu")]
        let removed = seats
            .as_ref()
            .zip(single.as_ref())
            .is_some_and(|(seats, single)| !seats.contains(s.seat, single.0));
        #[cfg(not(feature = "wgpu"))]
        let removed = false;
        if removed
            || retired
            || cancelled
            || (e.had_map && menu.maps.get(s.seat).is_none())
            || !menu
                .maps
                .context_stack()
                .layers()
                .any(|(t, _)| t == e.token)
            || menu.ui.binding_generation(s.surface) != e.binding
            || menu
                .ui
                .document(s.surface)
                .is_none_or(|d| d.contract_revision() != e.document)
        {
            stale.push(s.id);
        }
    }
    for id in stale {
        menu.close(id);
    }
    for e in &mut menu.scopes.0 {
        e.had_map |= menu.maps.get(e.scope.seat).is_some();
    }
}
