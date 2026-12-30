use super::*;
use fret_core::{InputEvent, InputResponse, KeyCode, input::CursorIcon};

impl EditorViewport {
    /// Handles pointer and keyboard interactions targeting the scene viewport node.
    /// Returns `(changed, optional_selection)`.
    pub fn handle_input(
        &mut self,
        tree: &mut UiTree,
        viewport_node: NodeId,
        event: &InputEvent,
        response: &mut InputResponse,
        workspace: &mut Workspace,
    ) -> (bool, Option<Vec<EntityUuid>>) {
        let device = response.pointer_device;
        let scale = self.layout.map_or(1., |l| l.scale);
        if self.cancel_if_resized(tree, viewport_node, scale, workspace) {
            response.consumed = true;
            return (true, None);
        }
        if let Some(DragAction::Fly { keys, .. }) = self.drag.as_mut().map(|d| &mut d.action)
            && let InputEvent::KeyDown { stroke, .. } | InputEvent::KeyUp { stroke } = event
            && let KeyCode::Character(c) = &stroke.key
            && let Some(index) = ["w", "a", "s", "d"]
                .iter()
                .position(|key| c.eq_ignore_ascii_case(key))
        {
            let down = matches!(event, InputEvent::KeyDown { .. });
            if down
                && (response.consumed
                    || response.suppressed
                    || response.accepts_text
                    || response.ime_owned
                    || stroke.modifiers.ctrl
                    || stroke.modifiers.meta
                    || stroke.modifiers.alt)
            {
                return (false, None);
            }
            keys[index] = down;
            response.consumed = true;
            return (true, None);
        }
        if let Some(active) = &self.drag {
            match event {
                InputEvent::PointerDown { .. } => return (false, None),
                InputEvent::PointerMove { id, .. }
                | InputEvent::PointerUp { id, .. }
                | InputEvent::PointerCancel { id }
                    if device != active.device || *id != active.pointer =>
                {
                    return (false, None);
                }
                InputEvent::PointerUp { button, .. } if *button != active.button => {
                    return (false, None);
                }
                _ => {}
            }
        }
        let hit = response
            .viewport_hit
            .and_then(|(node, local)| (node == viewport_node).then_some(local));
        let mut changed = false;
        let mut new_selection = None;
        if self.brushing() {
            let pointer = match event {
                InputEvent::PointerMove { .. }
                | InputEvent::PointerDown { .. }
                | InputEvent::PointerUp { .. } => hit.map(|p| PanelPoint(Vec2::from_array(p))),
                InputEvent::PointerCancel { .. } | InputEvent::WindowFocus(false) => None,
                _ => self.brush_pointer,
            };
            let alt = tree.input_modifiers().alt;
            if self.brush_pointer != pointer || self.quick_erase != alt {
                self.brush_pointer = pointer;
                self.quick_erase = alt;
                changed = true;
                self.dirty = true;
            }
        }

        if self.is_3d_game_camera() {
            return (false, None);
        }

        match event {
            InputEvent::Wheel { .. } | InputEvent::TrackpadScroll { .. } => {
                if self
                    .drag
                    .as_ref()
                    .and_then(|d| d.action.captured_layout())
                    .is_some()
                {
                    response.consumed = true;
                    return (false, None);
                }
                if let Some([lx, ly]) = hit
                    && let Some([_, dy]) = event.scroll_delta()
                    && dy != 0.0
                {
                    let factor = (-dy * 0.002).exp().clamp(0.5, 2.0);
                    match self.mode {
                        ViewportMode::TwoD => {
                            let _ = self
                                .camera_2d
                                .zoom_at(PanelPoint(Vec2::new(lx, ly)), factor);
                        }
                        ViewportMode::ThreeD => {
                            self.cancel_initial_frame();
                            let _ = self.camera_3d.zoom(factor);
                        }
                    }
                    self.dirty = true;
                    response.consumed = true;
                    changed = true;
                }
            }
            InputEvent::PointerDown { id, button, point }
                if hit.is_some() && !response.suppressed =>
            {
                let drag = |action| ActiveDrag {
                    device,
                    pointer: *id,
                    button: *button,
                    action,
                };
                let modifiers = tree.input_modifiers();
                let spatial = self.mode == ViewportMode::ThreeD;
                if self.brushing()
                    && matches!(button, PointerButton::Primary | PointerButton::Secondary)
                    && selected_tilemap(workspace.session()).is_some()
                {
                    if let Some(layout) = read_layout(tree, viewport_node, scale)
                        && let Some(action) =
                            self.start_brush(workspace, layout, modifiers.shift, *button)
                    {
                        drag(action).capture(tree, viewport_node, self, workspace);
                    }
                    response.consumed = true;
                    self.dirty = true;
                    changed = true;
                } else if matches!(button, PointerButton::Middle | PointerButton::Secondary)
                    || (*button == PointerButton::Primary && spatial && modifiers.alt)
                {
                    let last = Vec2::from_array(*point);
                    let action = match button {
                        PointerButton::Secondary if spatial => DragAction::Fly {
                            last,
                            keys: [false; 4],
                        },
                        PointerButton::Primary => DragAction::Orbit3D { last },
                        _ => DragAction::Pan { last },
                    };
                    if drag(action).capture(tree, viewport_node, self, workspace) {
                        if spatial {
                            self.cancel_initial_frame();
                        }
                        response.consumed = true;
                    }
                } else if *button == PointerButton::Primary {
                    response.consumed = true;
                    let Some(frame) = self
                        .presented_snapshot
                        .as_ref()
                        .filter(|s| Some(s.layout) == read_layout(tree, viewport_node, scale))
                        .cloned()
                    else {
                        self.request_frames(1);
                        return (true, None);
                    };
                    if spatial && let Some(axis) = frame.orientation_axis_at(*point) {
                        return (self.snap_orientation_axis(axis), None);
                    }
                    let start = frame.layout.local(*point);
                    let action = match self.begin_transform(workspace, start) {
                        Start::Rejected => return (true, None),
                        Start::Started(action) => Some(action),
                        Start::Miss if spatial && self.tool == ToolMode::Select => {
                            Some(DragAction::Marquee { frame, start })
                        }
                        Start::Miss => None,
                    };
                    if let Some(action) = action {
                        drag(action).capture(tree, viewport_node, self, workspace);
                    } else {
                        new_selection =
                            Some(self.pick_selection(workspace.session(), start, modifiers.shift));
                        changed = true;
                    }
                }
            }
            InputEvent::PointerMove { point, .. } => {
                let snap = self.gizmo_snap(tree.input_modifiers().shift);
                if let Some(active) = &mut self.drag {
                    let current = Vec2::from_array(*point);
                    let delta = |last: &mut Vec2| current - std::mem::replace(last, current);
                    let moved = match &mut active.action {
                        DragAction::Pan { last } => {
                            match self.mode {
                                ViewportMode::TwoD => {
                                    let _ = self.camera_2d.pan(delta(last));
                                }
                                ViewportMode::ThreeD => {
                                    let _ = self.camera_3d.pan(delta(last));
                                }
                            }
                            true
                        }
                        DragAction::Fly { last, .. } => {
                            let _ = self.camera_3d.fly_look(delta(last));
                            true
                        }
                        DragAction::Orbit3D { last } => {
                            let _ = self.camera_3d.orbit(delta(last));
                            true
                        }
                        action => action.sample(workspace, tree, viewport_node, *point, snap),
                    };
                    changed |= moved;
                    self.dirty |= moved;
                    response.consumed = true;
                }
            }
            InputEvent::PointerUp { .. }
            | InputEvent::PointerCancel { .. }
            | InputEvent::WindowFocus(false)
            | InputEvent::KeyDown { .. }
                if !matches!(event, InputEvent::KeyDown { stroke, .. } if stroke.key != KeyCode::Escape) =>
            {
                if let Some(mut active) = self.drag.take() {
                    if let InputEvent::PointerUp { point, .. } = event {
                        let shift = tree.input_modifiers().shift;
                        if let DragAction::Marquee { frame, start } = &active.action {
                            if frame.stamp == workspace.preview_revision() {
                                new_selection =
                                    Some(frame.select(*start, frame.layout.local(*point), shift));
                                changed = true;
                            }
                        } else {
                            active.action.sample(
                                workspace,
                                tree,
                                viewport_node,
                                *point,
                                self.gizmo_snap(shift),
                            );
                        }
                    }
                    if active.release(
                        tree,
                        viewport_node,
                        workspace,
                        matches!(event, InputEvent::PointerUp { .. }),
                    ) {
                        self.dirty = true;
                        changed = true;
                    }
                    response.consumed = true;
                }
            }
            _ => {}
        }

        if let Ok(mut node) = tree.node_mut(viewport_node) {
            let cursor = match &self.drag {
                Some(active) => active.action.cursor(),
                None if hit.is_some() => CursorIcon::Crosshair,
                None => CursorIcon::Default,
            };
            let _ = node.set_cursor(Some(cursor));
        }
        (changed, new_selection)
    }

    fn pick_selection(
        &self,
        session: &EditorSession,
        point: PanelPoint,
        extend: bool,
    ) -> Vec<EntityUuid> {
        let picked = match self.mode {
            ViewportMode::TwoD => self.pick_2d(point),
            ViewportMode::ThreeD => self.pick_3d(point),
        };
        if !extend {
            return picked.into_iter().collect();
        }
        let mut list = session.selection().entities().to_vec();
        if let Some(entity) = picked {
            if let Some(pos) = list.iter().position(|e| *e == entity) {
                list.remove(pos);
            } else {
                list.push(entity);
            }
        }
        list
    }
}
