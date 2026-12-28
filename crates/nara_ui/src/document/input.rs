use fret_base::{BaseRuntime, ControlEvent, ControlInput, UiSurfaceRuntime};
use fret_core::{
    ChangeSource, ImeQuery, InputDeviceId, InputEvent, InputResponse, NodeId, PointerButton,
    PointerId, SeatId, UiAction, UiCue, UiTree,
};
use fret_data::{
    BlueprintError, DataStore,
    frame::{PublishedBatch, SurfaceFrame},
};

use super::{DocumentMount, UiDocument};

type InputHandler = fn(&mut UiTree, &mut DataStore, NodeId, InputEvent) -> InputResponse;
type ControlInputHandler =
    fn(&mut UiTree, &mut DataStore, &mut BaseRuntime, NodeId, InputEvent) -> InputResponse;

#[derive(Debug, Clone, Copy)]
pub(super) enum DocumentInputHandler {
    Tree(InputHandler),
    Controls(ControlInputHandler),
}

impl UiDocument {
    /// Requests keyboard focus for a node in this document.
    pub fn set_focus(&mut self, node: Option<NodeId>) {
        self.inner.tree.set_focus(node);
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn clear_input_focus(&mut self) {
        let seats = self
            .inner
            .tree
            .focused_seats()
            .map(|(seat, _)| seat)
            .collect::<Vec<_>>();
        for seat in seats {
            self.inner.tree.clear_focus_for_seat(seat);
        }
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn clear_seat_focus(&mut self, seat: SeatId) {
        self.inner.tree.clear_focus_for_seat(seat);
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn tab_focus_for_seat(&mut self, seat: SeatId, backwards: bool) -> InputResponse {
        let consumed = self
            .inner
            .tree
            .tab_focus_for_seat(self.root(), seat, backwards);
        InputResponse::default().with(|response| {
            response.consumed = consumed;
            response.target = self.inner.tree.focused_for_seat(seat).filter(|_| consumed);
        })
    }

    /// Returns IME geometry in the document's logical coordinates after layout.
    pub fn ime_query(&mut self) -> Option<ImeQuery> {
        self.inner.tree.ime_query(self.root(), &mut self.inner.text)
    }

    /// Installs document-specific input handling. The handler may delegate to [`UiTree::dispatch`].
    pub fn set_input_handler(&mut self, handler: InputHandler) {
        self.inner.input_handler = Some(DocumentInputHandler::Tree(handler));
    }

    /// Installs document-specific input handling with access to the retained base controls.
    pub fn set_control_input_handler(&mut self, handler: ControlInputHandler) {
        self.inner.input_handler = Some(DocumentInputHandler::Controls(handler));
    }

    /// Settles a published control proposal with the outcome of its host write.
    pub fn acknowledge_control_write(
        &mut self,
        action: &UiAction,
        outcome: fret_base::WriteOutcome,
    ) -> bool {
        let Some(key) = self.inner.controls.edit_key_for_action(action) else {
            return false;
        };
        self.inner.controls.acknowledge_write(
            &mut self.inner.tree,
            &mut self.inner.data,
            key,
            outcome,
        )
    }

    pub(crate) fn cancel_rejected_control_edit(&mut self, action: &UiAction) {
        let UiAction::SetPath { source, seat, .. } = *action else {
            return;
        };
        let root = self.root();
        self.inner.controls.handle(
            &mut self.inner.tree,
            &mut self.inner.data,
            root,
            ControlInput {
                target: source,
                source: ChangeSource::Programmatic,
                seat,
                event: ControlEvent::Cancel,
            },
        );
    }

    /// Routes an input event in surface-local logical coordinates.
    pub fn dispatch(&mut self, event: InputEvent) -> InputResponse {
        let root = self.root();
        let seat = self
            .inner
            .tree
            .seat_for_input(&event, InputDeviceId::DEFAULT);
        // Native mouse and keyboard events use Fret's primary seat. Seed a controller's
        // focus from that cursor when the player switches devices for the first time.
        if seat != SeatId::PRIMARY
            && self.inner.tree.focused_for_seat(seat).is_none()
            && let Some(node) = self.inner.tree.focused()
        {
            let _ = self.inner.tree.set_focus_for_seat(root, seat, node);
        }
        let pointer = matches!(
            &event,
            InputEvent::PointerDown { .. }
                | InputEvent::PointerUp { .. }
                | InputEvent::PointerMove { .. }
        );
        if let Some(DocumentInputHandler::Tree(handler)) = self.inner.input_handler {
            let response = self.inner.tree.with_input_origin(root, seat, |tree| {
                handler(tree, &mut self.inner.data, root, event)
            });
            if pointer {
                self.hit_decision(response.target, response.consumed, seat);
            }
            self.capture_row_actions();
            return response;
        }
        let unclaimed_press = match event {
            InputEvent::PointerDown { id, .. } if !self.captures_pointer(id) => Some(id),
            _ => None,
        };
        let response = match self.inner.input_handler {
            Some(DocumentInputHandler::Controls(handler)) => {
                self.inner.tree.with_input_origin(root, seat, |tree| {
                    handler(
                        tree,
                        &mut self.inner.data,
                        &mut self.inner.controls,
                        root,
                        event,
                    )
                })
            }
            _ => self.inner.controls.dispatch(
                &mut self.inner.tree,
                &mut self.inner.data,
                root,
                event,
                Default::default(),
            ),
        };
        if !response.consumed
            && let Some(id) = unclaimed_press
            && !self.captures_pointer(id)
            && (response.target.is_none() || matches!(id, PointerId::Touch(_)))
        {
            // A missed press has no owner. Keep hover on an unclaimed hit.
            let _ = self.inner.controls.dispatch(
                &mut self.inner.tree,
                &mut self.inner.data,
                root,
                InputEvent::PointerCancel { id },
                Default::default(),
            );
        }
        if pointer {
            self.hit_decision(response.target, response.consumed, seat);
        }
        self.capture_row_actions();
        response
    }

    pub(crate) fn captures_pointer(&self, id: PointerId) -> bool {
        self.inner.tree.pointer_capture(id).is_some() || self.has_transfer(id)
    }

    pub(super) fn has_transfer(&self, id: PointerId) -> bool {
        self.inner
            .tree
            .active_transfer_drags()
            .any(|drag| drag.key.pointer == id)
    }

    /// Returns the button that owns the current mouse capture or drag, if any.
    pub fn mouse_capture_button(&self) -> Option<PointerButton> {
        self.inner
            .tree
            .active_transfer_drags()
            .find(|drag| drag.key.pointer == PointerId::Mouse)
            .map(|drag| drag.key.button)
            .or_else(|| {
                self.inner
                    .tree
                    .pointer_capture(PointerId::Mouse)
                    .map(|capture| capture.button)
            })
    }

    pub(crate) fn capture_row_actions(&mut self) {
        let inner = &mut self.inner;
        inner
            .collections
            .capture(&inner.tree, &inner.data, inner.contract_revision);
    }
    /// Publishes queued edits and returns host actions from the settled surface.
    pub fn publish_actions(&mut self) -> Result<PublishedBatch, BlueprintError> {
        self.capture_row_actions();
        let mut runtime = UiSurfaceRuntime::new(
            SurfaceFrame {
                tree: &mut self.inner.tree,
                store: &mut self.inner.data,
                text: &mut self.inner.text,
                paint_cache: &mut self.inner.paint,
                draw_list: &mut self.inner.scratch_draw_list,
            },
            &mut self.inner.controls,
        )
        .with_clock(self.inner.clock);
        let batch = match self.inner.mount.as_mut().expect("live document mount") {
            DocumentMount::Bundle { mount, .. } => {
                runtime.publish_with_bundles([], [&mut **mount], |_, _, _, _| {})
            }
            #[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
            DocumentMount::Source(mount) => runtime.publish([&mut **mount], |_, _, _, _| {}),
        };
        if batch.is_ok() {
            self.inner.collections.captured.clear();
        }
        batch
    }

    /// Fret defers authored handlers until publication. Isolate earlier host input,
    /// resolve only the new handlers, and put their intents back for host delivery.
    #[cfg(feature = "ui-inspect")]
    pub(crate) fn dispatch_synthetic_events(
        &mut self,
        dispatch: impl FnOnce(&mut Self),
    ) -> Result<usize, BlueprintError> {
        let actions = self.tree().pending_actions().len();
        let events = self.tree().queued_authored_input().0.len();
        let prefix = self.inner.tree.hold_published_input(actions, events);
        dispatch(self);
        let result = if self.tree().queued_authored_input().0.is_empty() {
            Ok(())
        } else {
            self.publish_actions().map(|batch| {
                self.inner.tree.resolve_action_queue_with_provenance(
                    |_, mut pending, mut stamps| {
                        for stamp in &mut stamps {
                            stamp.offset += batch.actions.len();
                        }
                        pending.splice(..0, batch.into_actions());
                        (pending, stamps)
                    },
                );
            })
        };
        self.inner.tree.restore_published_input(prefix);
        result.map(|()| actions)
    }

    /// Drains host edits and triggers, leaving a rejected publication pending for retry.
    pub fn drain_actions(&mut self) -> Vec<UiAction> {
        self.publish_actions()
            .map(|batch| batch.into_actions().collect())
            .unwrap_or_default()
    }

    #[cfg(feature = "a11y")]
    pub(crate) fn accessibility_scale(&self) -> Option<f64> {
        self.inner
            .prepared
            .map(|input| f64::from(input.scale_factor()))
    }

    /// Projects the prepared document for an active AccessKit adapter.
    #[cfg(feature = "a11y")]
    pub fn accessibility_updates(
        &mut self,
        accessibility: &mut fret_a11y::Accessibility,
        target: fret_a11y::GraftTarget,
    ) -> Vec<fret_a11y::accesskit::TreeUpdate> {
        accessibility.update(&self.inner.tree, self.root(), &mut self.inner.text, target)
    }

    /// Routes an AccessKit action using the same retained control states as other input.
    #[cfg(feature = "a11y")]
    pub fn accessibility_action(
        &mut self,
        accessibility: &fret_a11y::Accessibility,
        request: fret_a11y::accesskit::ActionRequest,
    ) -> bool {
        use fret_a11y::ActionResult;
        let root = self.root();
        match accessibility.action(&mut self.inner.tree, request) {
            ActionResult::Handled => true,
            ActionResult::TextEdited(node) => {
                self.inner.controls.notify_text_edited(
                    &mut self.inner.tree,
                    &mut self.inner.data,
                    root,
                    node,
                    fret_core::ChangeSource::Programmatic,
                );
                true
            }
            ActionResult::Widget(request) => {
                use fret_core::semantics::SemanticsActions;
                use fret_core::{ChangeSource, EventKind};

                self.inner
                    .tree
                    .with_input_origin(root, SeatId::PRIMARY, |tree| {
                        let dispatch = self.inner.controls.dispatch_semantic_detailed(
                            tree,
                            &mut self.inner.data,
                            root,
                            SeatId::PRIMARY,
                            request,
                        );
                        match request.action {
                            SemanticsActions::ACTIVATE => {
                                let triggered = !dispatch.consumed_activate
                                    && tree.activate_semantic(root, request.target);
                                dispatch.handled || triggered
                            }
                            SemanticsActions::EXPAND | SemanticsActions::COLLAPSE
                                if !dispatch.handled =>
                            {
                                let event = if request.action == SemanticsActions::EXPAND {
                                    EventKind::Expand
                                } else {
                                    EventKind::Collapse
                                };
                                tree.trigger(request.target, &event, ChangeSource::Programmatic)
                            }
                            _ => dispatch.handled,
                        }
                    })
            }
            _ => false,
        }
    }

    pub fn drain_cues(&mut self) -> Vec<UiCue> {
        self.inner.tree.drain_cues().collect()
    }
}
