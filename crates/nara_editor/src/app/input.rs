use super::*;
use crate::inspector::{ControlResult, row_binding};
use crate::panels::PopupPlacement;
use fret_base::{WriteOutcome, WriteRejection};
use fret_data::PathId;

fn rejected(message: &str) -> WriteOutcome {
    WriteOutcome::Rejected(WriteRejection {
        code: "editor.invalid_value".into(),
        message: message.into(),
    })
}

fn readback(store: &DataStore, path: PathId, result: &ControlResult, index: usize) -> WriteOutcome {
    let Some(revision) = store.revision(path) else {
        return rejected("Binding no longer available");
    };
    match result {
        ControlResult::Accepted { canonical } => WriteOutcome::Accepted {
            canonical: canonical[index].clone(),
            revision,
        },
        ControlResult::Rejected(message) => rejected(message),
        ControlResult::Conflict => WriteOutcome::Conflict {
            current: store.public_value(path).cloned().unwrap_or(UiValue::Null),
            revision,
        },
    }
}

impl EditorApp {
    // Fret blurs the previous dock surface before focusing the next one. Both
    // events belong to one native dispatch, so settle unmatched blur at frame start.
    pub(super) fn settle_popup_focus(&mut self) {
        if self.blurred_pane.take().is_some() {
            self.open_menu = None;
            self.context_open = false;
        }
    }

    pub(super) fn dismiss_popups(&mut self, commands: &mut Vec<HostCommand>) {
        self.blurred_pane = None;
        if self.open_menu.take().is_some() {
            commands.extend([HEADER, OVERLAY].map(HostCommand::Redraw));
        }
        if std::mem::take(&mut self.context_open) {
            commands.push(HostCommand::Redraw(HIERARCHY));
        }
    }

    // A view command never invalidates document data or restarts thumbnail work.
    pub(super) fn route_command(&mut self, key: u64, commands: &mut Vec<HostCommand>) -> bool {
        if !self.execute_command(key, commands) {
            return false;
        }
        match key {
            CMD_TOGGLE_MODE => commands.extend(
                [
                    SCENE, HEADER, OVERLAY, STATUS_BAR, HIERARCHY, INSPECTOR, ASSETS,
                ]
                .map(HostCommand::Redraw),
            ),
            CMD_GAME_CAMERA | CMD_SHADING_3D => {
                commands.extend([SCENE, HEADER, OVERLAY, STATUS_BAR].map(HostCommand::Redraw))
            }
            CMD_TOGGLE_GRID
            | CMD_TOGGLE_COLLIDERS
            | CMD_TOGGLE_AI_OVERLAY
            | CMD_PROJECTION
            | CMD_GIZMO_SPACE
            | CMD_SNAP
            | CMD_RESET
            | CMD_FRAME
            | CMD_VIEW_FRONT
            | CMD_VIEW_TOP
            | CMD_VIEW_RIGHT
            | TOOL_SELECT
            | TOOL_MOVE
            | TOOL_ROTATE
            | TOOL_SCALE
            | TOOL_BRUSH => commands.push(HostCommand::Redraw(SCENE)),
            _ if nara_editor_core::actions::TileBrushAction::from_command(key).is_some() => {
                commands.push(HostCommand::Redraw(SCENE))
            }
            _ => return true,
        }
        false
    }

    pub(super) fn align_menu(&mut self, header: &HostedSurface) {
        let Some(id) = self.open_menu else {
            return;
        };
        let width = header.tree.bounds(header.root).unwrap_or_default().width;
        let mut triggers = Vec::new();
        let mut pending = vec![header.root];
        while let Some(node) = pending.pop() {
            match header.tree.key(node) {
                Some("history-toggle") if id == HISTORY_MENU => {
                    if let Some(bounds) = header.tree.bounds(node) {
                        self.menu_x = PopupPlacement::HISTORY.place([bounds.x, 0.], [width, 0.])[0];
                    }
                    return;
                }
                Some("menu-trigger") => {
                    if let Some(bounds) = header.tree.bounds(node) {
                        triggers.push(bounds.x);
                    }
                }
                _ => pending.extend_from_slice(header.tree.children(node)),
            }
        }
        triggers.sort_by(f32::total_cmp);
        // Extension groups use a separate ID range but share header ordering.
        let index = if id >= 1000 {
            id - 1000
        } else {
            id.saturating_sub(1)
        };
        if let Some(x) = triggers.get(index as usize) {
            self.menu_x = PopupPlacement::MENU.place([*x, 0.], [width, 0.])[0];
        }
    }

    pub(super) fn outside_popup(
        &self,
        id: SurfaceId,
        ui: &HostedSurface,
        event: &InputEvent,
    ) -> bool {
        if self.open_menu.is_none() && !self.context_open {
            return false;
        }
        match event {
            InputEvent::PointerDown { .. } if self.context_open => id != HIERARCHY,
            InputEvent::PointerDown { button, .. } if id == OVERLAY => {
                *button != fret_core::PointerButton::Primary
            }
            InputEvent::PointerDown { point, .. } if id == HEADER => {
                // Keep the current menu until the next trigger receives its click.
                let mut nodes = vec![ui.root];
                let mut trigger = false;
                while let Some(node) = nodes.pop() {
                    if matches!(
                        ui.tree.key(node),
                        Some("menu-trigger" | "history-toggle" | "palette-open")
                    ) && ui.tree.visual_bounds(node).is_some_and(|b| {
                        (b.x..b.x + b.width).contains(&point[0])
                            && (b.y..b.y + b.height).contains(&point[1])
                    }) {
                        trigger = true;
                        break;
                    }
                    nodes.extend_from_slice(ui.tree.children(node));
                }
                !trigger
            }
            InputEvent::PointerDown { .. } => true,
            _ => false,
        }
    }

    pub(super) fn dispatch_input(
        &mut self,
        id: SurfaceId,
        ui: &mut HostedSurface,
        event: Option<&InputEvent>,
        response: &mut InputResponse,
        clipboard: &mut ClipboardService,
    ) -> Vec<HostCommand> {
        let mut commands = Vec::new();
        if self.open_menu.is_some() || self.context_open {
            match event {
                Some(InputEvent::WindowFocus(false)) => {
                    self.blurred_pane = Some(id);
                    if self.context_open {
                        commands.push(HostCommand::Redraw(HIERARCHY));
                    } else {
                        commands.extend([HEADER, OVERLAY].map(HostCommand::Redraw));
                    }
                }
                // Returning to the same pane before the next frame is a native
                // reactivation. A dock transfer always changes the active pane.
                Some(InputEvent::WindowFocus(true)) if self.blurred_pane == Some(id) => {
                    self.dismiss_popups(&mut commands);
                }
                // sync_window_input can omit focus gain for an already focused tree.
                Some(InputEvent::WindowFocus(true) | InputEvent::PointerDown { .. }) => {
                    self.blurred_pane = None;
                }
                _ => {}
            }
            let escape = matches!(event, Some(InputEvent::KeyDown { stroke, .. }) if stroke.key == KeyCode::Escape);
            let outside = event.is_some_and(|event| self.outside_popup(id, ui, event));
            if escape || outside {
                self.dismiss_popups(&mut commands);
                response.consumed = true;
                // Drop actions from the dismissing press before routing viewport gestures.
                let _ = ui.take_published_actions();
                return commands;
            }
        }
        let mut mutated = false;
        let mut selection_changed = false;
        if matches!(event, Some(InputEvent::PointerDown { .. }))
            && !matches!(id, HEADER | STATUS_BAR | OVERLAY)
        {
            let owner = if self.dispatching_inspector == INSPECTOR {
                &mut self.inspector_panel
            } else {
                // During locked pane dispatch the primary inspector is temporarily parked here.
                self.panels
                    .surface_mut(self.dispatching_inspector)
                    .and_then(|p| p.inspector.as_mut())
                    .expect("dispatching locked inspector")
            };
            let target =
                |panel: &InspectorPanel| self.workspace.as_ref().map(|ws| panel.undo_target(ws));
            let before = target(owner);
            owner.timeline_focused = id == ANIMATION;
            if before != target(owner) {
                commands.extend([HEADER, OVERLAY, INSPECTOR].map(HostCommand::Redraw));
                commands.extend(
                    self.panels
                        .instances()
                        .filter(|p| p.inspector.is_some())
                        .map(|p| HostCommand::Redraw(p.surface)),
                );
            }
        }

        if id == ANIMATION
            && !response.suppressed
            && let Some(
                wheel @ InputEvent::Wheel {
                    point, modifiers, ..
                },
            ) = event
            && (modifiers.ctrl || modifiers.meta)
            && let Some([_, dy]) = wheel.scroll_delta()
            && dy != 0.
            && let Ok(content) = crate::blueprints::find_key(ui, "timeline-content")
            && let Some(bounds) = ui.tree.bounds(content)
            && (bounds.y..=bounds.y + bounds.height).contains(&point[1])
            && self.inspector_panel.zoom_timeline(point[0] - bounds.x, dy)
        {
            self.panels.mark(ANIMATION);
            commands.push(HostCommand::Redraw(ANIMATION));
            response.consumed = true;
        }

        if id == HIERARCHY
            && let Some(InputEvent::PointerDown {
                point,
                button: fret_core::PointerButton::Secondary,
                ..
            }) = event
        {
            let bounds = ui.tree.bounds(ui.root).unwrap_or_default();
            let [context_x, context_y] =
                PopupPlacement::CONTEXT.place(*point, [bounds.width, bounds.height]);
            set_value(
                &mut ui.store,
                "nara.hierarchy.context_x",
                UiValue::F64(context_x.into()),
            );
            set_value(
                &mut ui.store,
                "nara.hierarchy.context_y",
                UiValue::F64(context_y.into()),
            );
        }

        if !response.consumed
            && !response.suppressed
            && !response.accepts_text
            && !response.ime_owned
            && !self.viewport.dragging()
            && (id == SCENE || id == HIERARCHY)
            && let Some(InputEvent::KeyDown { stroke, .. }) = event
            && stroke.modifiers == Modifiers::default()
            && let Some(command) = viewport_shortcut(id, &stroke.key)
            && (command != CMD_SHADING_3D || self.viewport.can_cycle_shading_3d())
        {
            mutated |= self.route_command(command, &mut commands);
            response.consumed = true;
        }

        // Route viewport pointer & keyboard interaction when ScenePane is active
        if id == SCENE
            && let Some(event) = event
            && let Some(ws) = &mut self.workspace
        {
            let revision = ws.preview_revision();
            let gesture = ws.session().gesture_active();
            let console = ws.console.revision();
            let (vp_changed, new_sel) =
                self.viewport
                    .handle_input(&mut ui.tree, self.viewport_node, event, response, ws);
            if let Some(sel) = new_sel {
                selection_changed |= ws.select(sel);
            }
            let gesture_changed = gesture != ws.session().gesture_active();
            let edited = revision != ws.preview_revision();
            if vp_changed || edited || gesture_changed {
                commands.push(HostCommand::Redraw(SCENE));
            }
            if edited || gesture_changed {
                commands.push(HostCommand::Redraw(INSPECTOR));
                for pane in self.panels.instances().filter(|p| p.inspector.is_some()) {
                    commands.push(HostCommand::Redraw(pane.surface));
                }
                commands.push(HostCommand::Redraw(STATUS_BAR));
                if gesture_changed {
                    commands.push(HostCommand::Redraw(HEADER));
                }
                // Transform and brush samples do not change the tree order. Refresh
                // the snapshot and prefab counts once the gesture commits or cancels.
                if !ws.session().gesture_active() {
                    commands.push(HostCommand::Redraw(HIERARCHY));
                }
            }
            if console != ws.console.revision() {
                commands.push(HostCommand::Redraw(CONSOLE));
            }
        }

        let actions = ui.take_published_actions();
        let cancelled = actions
            .iter()
            .any(|action| action.edit_phase() == Some(EditPhase::Cancel));
        // Fret publishes the handles in DragDrop and the authored row key in
        // the target's on-drop trigger. Match them by node within this batch.
        let drop_key = |store: &DataStore, target: NodeId, name: &str| {
            actions
                .iter()
                .find_map(|published| match &published.action {
                    UiAction::Trigger {
                        source,
                        action,
                        payload,
                        ..
                    } if *source == target
                        && store.action_interner().resolve(*action) == Some(name) =>
                    {
                        payload.clone()
                    }
                    _ => None,
                })
        };
        let mut settled = std::collections::HashSet::new();
        for published in &actions {
            let action = &published.action;
            let edit_key = ui.controls.edit_key_for_action(action);
            match action {
                UiAction::DragDrop {
                    target, payload, ..
                } if id == ANIMATION
                    && i64::from(payload.kind.0) == InspectorPanel::KEY_DRAG_KIND =>
                {
                    if let [handle] = payload.handles.as_slice()
                        && let Some(bounds) = ui.tree.bounds(*target)
                        && let Some(InputEvent::PointerUp { point, .. }) = event
                        && let Some(ws) = &mut self.workspace
                    {
                        self.inspector_panel
                            .move_timeline_key(*handle, point[0] - bounds.x, ws);
                        mutated = true;
                    }
                }
                UiAction::DragDrop {
                    target, payload, ..
                } if id == HIERARCHY
                    && i64::from(payload.kind.0)
                        == crate::panels::hierarchy::HIERARCHY_DRAG_KIND =>
                {
                    if let [source] = payload.handles.as_slice()
                        && let Some(parent) = drop_key(&ui.store, *target, "nara.hierarchy.drop")
                            .and_then(|v| v.as_u64())
                        && let Some(ws) = &mut self.workspace
                    {
                        self.hierarchy_panel.drop_row(ws, *source, parent);
                        mutated = true;
                    }
                }
                UiAction::DragDrop {
                    target, payload, ..
                } if id == INSPECTOR
                    && i64::from(payload.kind.0)
                        == crate::panels::hierarchy::HIERARCHY_DRAG_KIND =>
                {
                    if let [key] = payload.handles.as_slice()
                        && let Some(entity) = self.hierarchy_panel.entity_for_row(*key)
                        && let Some(field) =
                            drop_key(&ui.store, *target, "nara.inspector.asset_drop")
                        && let Some(row) = field.as_str()
                        && let Some(ws) = &mut self.workspace
                    {
                        mutated |= self.inspector_panel.assign_entity(row, Some(entity), ws);
                    }
                }
                UiAction::DragDrop {
                    target, payload, ..
                } if id == INSPECTOR
                    && i64::from(payload.kind.0) == crate::panels::assets::ASSET_DRAG_KIND =>
                {
                    if let [key] = payload.handles.as_slice()
                        && let Some(path) = self.assets_panel.path_for_key(*key)
                        && let Some(field) =
                            drop_key(&ui.store, *target, "nara.inspector.asset_drop")
                        && let Some(row) = field.as_str()
                        && let Some(ws) = &mut self.workspace
                    {
                        self.inspector_panel.assign_asset(row, Some(path), ws);
                        mutated = true;
                    }
                }
                UiAction::DragDrop {
                    target, payload, ..
                } if id == SCENE
                    && *target == self.viewport_node
                    && i64::from(payload.kind.0) == crate::panels::assets::ASSET_DRAG_KIND =>
                {
                    if let [key] = payload.handles.as_slice()
                        && let Some(path) = self.assets_panel.path_for_key(*key).cloned()
                        && let Some(ws) = &mut self.workspace
                    {
                        let drop_point = match event {
                            Some(InputEvent::PointerUp { point, .. }) => Some(*point),
                            _ => ui.tree.pointer_position_in_for_device(
                                ui.root,
                                response.pointer_device,
                                fret_core::PointerId::Mouse,
                            ),
                        };
                        let point = drop_point.zip(ui.tree.bounds(*target)).map(|(point, b)| {
                            nara_editor_core::viewport::PanelPoint(nara_core::Vec2::new(
                                point[0] - b.x,
                                point[1] - b.y,
                            ))
                        });
                        let console = ws.console.revision();
                        if self.viewport.place_asset(
                            ws,
                            path,
                            point,
                            ui.tree.input_modifiers().shift,
                        ) {
                            mutated = true;
                        } else if console != ws.console.revision() {
                            self.panels.mark(CONSOLE);
                            commands.push(HostCommand::Redraw(CONSOLE));
                            commands.push(HostCommand::Redraw(STATUS_BAR));
                        }
                    }
                }
                UiAction::ExternalFileDrop { paths, .. } if id == ASSETS => {
                    if let Some(ws) = &mut self.workspace {
                        let folder = self.assets_panel.current_folder().to_owned();
                        if !paths.is_empty() {
                            ws.queue_external_files(&folder, paths);
                            self.panels.mark(ASSETS);
                            self.panels.mark(CONSOLE);
                            mutated = true;
                        }
                    }
                }
                UiAction::Trigger {
                    action: action_id,
                    payload,
                    ..
                } => {
                    let Some(name) = ui
                        .store
                        .action_interner()
                        .resolve(*action_id)
                        .map(ToOwned::to_owned)
                    else {
                        continue;
                    };
                    if let Some(panel) = self.panels.surface(id)
                        && panel.key.as_str().starts_with("ext/")
                    {
                        let owner = panel.key.as_str().split('/').nth(1);
                        if name == "nara.panel.close" {
                            commands.push(HostCommand::CloseTab(id));
                        } else if let Some(ws) = &self.workspace {
                            let key = match name.as_str() {
                                "nara.menu.command" => payload.as_ref().and_then(UiValue::as_u64),
                                "nara.extension.command" => payload
                                    .as_ref()
                                    .and_then(UiValue::as_str)
                                    .and_then(|target| {
                                        extensions(Some(ws))
                                            .iter()
                                            .find(|item| item.id.as_str() == target)
                                            .map(extension_key)
                                    }),
                                _ => None,
                            };
                            if let Some(key) = key
                                && let Some(item) = extension_command(ws, key)
                                && ws.extensions.owner(&item.id) == owner
                            {
                                mutated |= self.execute_extension(key, &mut commands);
                            }
                        }
                        continue;
                    }
                    if name != "nara.menu.toggle" && self.open_menu.is_some() {
                        self.dismiss_popups(&mut commands);
                    }
                    match name.as_str() {
                        "nara.window.minimize" if id == HEADER => {
                            commands.push(HostCommand::SetMinimized {
                                window: HostWindowId::PRIMARY,
                                minimized: true,
                            });
                        }
                        "nara.window.maximize" if id == HEADER => {
                            self.window_maximized = !self.window_maximized;
                            commands.push(HostCommand::SetMaximized {
                                window: HostWindowId::PRIMARY,
                                maximized: self.window_maximized,
                            });
                        }
                        "nara.window.close" if id == HEADER => commands.push(HostCommand::Exit),
                        "nara.menu.toggle" => {
                            let key = payload.as_ref().and_then(UiValue::as_u64);
                            self.open_menu =
                                key.filter(|key| *key != 0 && Some(*key) != self.open_menu);
                            if id == HEADER {
                                self.align_menu(ui);
                            }
                            commands.extend([HEADER, OVERLAY].map(HostCommand::Redraw));
                        }
                        "nara.hierarchy.context" if id == HIERARCHY => {
                            self.context_open = true;
                            set_bool(&mut ui.store, "nara.hierarchy.context_open", true);
                            commands.push(HostCommand::Redraw(HIERARCHY));
                        }
                        "nara.scene.history_jump" => {
                            if let Some(steps) = payload.as_ref().and_then(UiValue::as_i64)
                                && steps.unsigned_abs() <= 24
                                && self.workspace.as_ref().is_some_and(|ws| {
                                    Some((
                                        ws.session().stamp(),
                                        self.inspector_panel.undo_target(ws),
                                    )) == self.history_stamp
                                })
                            {
                                let command = if steps < 0 { CMD_UNDO } else { CMD_REDO };
                                for _ in 0..steps.unsigned_abs() {
                                    if !self.execute_command(command, &mut commands) {
                                        if let Some(ws) = &mut self.workspace {
                                            ws.warn("History jump stopped at a blocked edit");
                                        }
                                        break;
                                    }
                                }
                                mutated = true;
                            }
                        }
                        "nara.scene.cycle_grid" => {
                            self.viewport.cycle_grid_step();
                            commands.push(HostCommand::Redraw(SCENE));
                        }
                        "nara.scene.cycle_angle" => {
                            self.viewport.cycle_angle_step();
                            commands.push(HostCommand::Redraw(SCENE));
                        }
                        "nara.menu.command" | "nara.toolbar.command" => {
                            if let Some(key) = payload.as_ref().and_then(UiValue::as_u64) {
                                mutated |= self.route_command(key, &mut commands);
                            }
                        }
                        "nara.palette.open" => {
                            mutated |= self.execute_command(CMD_PALETTE, &mut commands);
                            if id == OVERLAY && self.palette_open {
                                self.reset_palette_store(&mut ui.store);
                            }
                        }
                        "nara.palette.close" => {
                            self.set_palette_open(false, (id == OVERLAY).then_some(&mut ui.store));
                            mutated = true;
                        }
                        "nara.palette.select" => {
                            self.set_palette_open(false, (id == OVERLAY).then_some(&mut ui.store));
                            if let Some(key) = payload.as_ref().and_then(UiValue::as_u64) {
                                mutated |= self.execute_command(key, &mut commands);
                            }
                            commands.push(HostCommand::Redraw(OVERLAY));
                        }
                        "nara.palette.submit" => {
                            let query = ui
                                .store
                                .find_path("nara.palette.query")
                                .and_then(|query_path| {
                                    actions.iter().rev().find_map(|published| {
                                        match &published.action {
                                            UiAction::SetPath {
                                                path,
                                                mode: EditMode::Absolute(UiValue::Str(text)),
                                                ..
                                            } if *path == query_path => Some(text.as_ref()),
                                            _ => None,
                                        }
                                    })
                                })
                                .or_else(|| get_str(&ui.store, "nara.palette.query"))
                                .unwrap_or("");
                            if let Some(key) = first_enabled_palette_command(
                                &mut self.palette_index,
                                query,
                                self.workspace.as_ref(),
                                MenuInspector::new(&self.inspector_panel, &self.panels),
                                self.viewport.can_cycle_shading_3d(),
                                self.viewport.mode == crate::viewport::ViewportMode::ThreeD,
                            ) {
                                self.set_palette_open(
                                    false,
                                    (id == OVERLAY).then_some(&mut ui.store),
                                );
                                mutated |= self.execute_command(key, &mut commands);
                                commands.push(HostCommand::Redraw(OVERLAY));
                            }
                        }
                        "nara.scene.fix" if id == SCENE => {
                            if let Some(key) = payload.as_ref().and_then(UiValue::as_str) {
                                mutated |= self.apply_scene_fix(key);
                            }
                        }
                        "nara.play.start" => {
                            mutated |= self.execute_command(CMD_PLAY, &mut commands)
                        }
                        "nara.play.pause" => {
                            mutated |= self.execute_command(CMD_PAUSE, &mut commands)
                        }
                        "nara.play.step" => {
                            mutated |= self.execute_command(CMD_STEP, &mut commands)
                        }
                        "nara.play.stop" => {
                            mutated |= self.execute_command(CMD_STOP, &mut commands)
                        }
                        "nara.project.trust" => {
                            mutated |= self.execute_command(CMD_TRUST, &mut commands)
                        }
                        "nara.project.refresh_schema" => {
                            mutated |= self.execute_command(CMD_REFRESH_SCHEMA, &mut commands);
                        }
                        "nara.scene.save_all" => {
                            mutated |= self.execute_command(CMD_SAVE_ALL, &mut commands)
                        }
                        "nara.scene.save" => {
                            mutated |= self.execute_command(CMD_SAVE, &mut commands)
                        }
                        "nara.scene.undo" => {
                            mutated |= self.execute_command(CMD_UNDO, &mut commands)
                        }
                        "nara.scene.redo" => {
                            mutated |= self.execute_command(CMD_REDO, &mut commands)
                        }
                        "nara.live.keep_all" => {
                            mutated |= self.execute_command(CMD_KEEP_LIVE, &mut commands);
                        }
                        "nara.live.keep_field" => {
                            if let (Some(row_id), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                let before = ws.live_revision;
                                self.inspector_panel.keep_live_row(row_id, ws);
                                mutated |= ws.live_revision != before;
                            }
                        }
                        "nara.live.post_play" => {
                            if let (Some(choice), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                match choice {
                                    "keep_all" => {
                                        let before = ws.live_revision;
                                        ws.keep_live_all();
                                        mutated |= ws.live_revision != before;
                                    }
                                    "dismiss" => {
                                        ws.dismiss_post_play();
                                        mutated = true;
                                    }
                                    "review" => {
                                        ws.post_play_review_open = false;
                                        commands.push(HostCommand::Show(INSPECTOR));
                                        mutated = true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        "nara.tab.switch" => {
                            if let (Some(tab_id), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_u64),
                                &mut self.workspace,
                            ) && let Some(tab) = ws.tabs.get(tab_id.wrapping_sub(1) as usize)
                                && ws.switch_tab(tab.id)
                            {
                                self.viewport
                                    .detect_scene_mode(ws.session().preview_scene());
                                mutated = true;
                            }
                        }
                        "nara.project.open" => {
                            if let Some(path) = get_str(&ui.store, "nara.project.path_input") {
                                let path = PathBuf::from(path.trim());
                                mutated |= self.open_project_dir(&path);
                            }
                        }
                        "nara.project.open_preset" => {
                            if let Some(preset) = payload.as_ref().and_then(UiValue::as_str) {
                                mutated |= self.open_project_dir(Path::new(preset));
                            }
                        }
                        "nara.close.resolve" => {
                            if let Some(choice) = payload.as_ref().and_then(UiValue::as_str) {
                                mutated |= self.resolve_close(choice, &mut commands);
                            }
                        }
                        "nara.file.resolve" => {
                            if let Some(choice) = payload.as_ref().and_then(UiValue::as_str) {
                                mutated |= self.resolve_file_dialog(choice, &mut ui.store);
                            }
                        }
                        "nara.proposal.navigate" => {
                            if let Some(choice) = payload.as_ref().and_then(UiValue::as_str) {
                                mutated |= self.navigate_proposals(choice);
                            }
                        }
                        "nara.proposal.accept" | "nara.proposal.reject" => {
                            if let Some(id) = payload.as_ref().and_then(UiValue::as_str) {
                                mutated |= self.decide_proposal(id, name == "nara.proposal.accept");
                            }
                        }
                        "nara.prefab.confirm_apply" => {
                            let choice = payload.as_ref().and_then(UiValue::as_str);
                            if let Some((source, stamp, edit)) = self.pending_prefab_apply.take()
                                && choice == Some("apply")
                                && let Some(ws) = &mut self.workspace
                            {
                                if ws.session().stamp() == stamp
                                    && (source == INSPECTOR
                                        || self.panels.surface(source).is_some_and(|p| {
                                            p.inspector.is_some() && p.mount.is_some()
                                        }))
                                {
                                    ws.apply_to_prefab(&edit);
                                } else {
                                    ws.warn(
                                        "The document changed. Review the prefab override again.",
                                    );
                                }
                            }
                            mutated = true;
                        }
                        "nara.hierarchy.page" => {
                            if self.hierarchy_panel.turn_page(
                                payload.as_ref().and_then(UiValue::as_str) == Some("more"),
                            ) {
                                commands.push(HostCommand::Redraw(HIERARCHY));
                            }
                        }
                        "nara.hierarchy.visibility" | "nara.hierarchy.lock" => {
                            if let Some(entity) = payload
                                .as_ref()
                                .and_then(UiValue::as_u64)
                                .and_then(|key| self.hierarchy_panel.entity_for_row(key))
                                && let Some(ws) = &mut self.workspace
                                && !ws.session().gesture_active()
                                && let Ok(state) = ws.active_selection_mut()
                            {
                                if name == "nara.hierarchy.visibility" {
                                    state.toggle_visibility(entity);
                                } else {
                                    state.toggle_lock(entity);
                                }
                                if !state.selectable(entity) {
                                    self.inspector_panel.follow_selection();
                                }
                                selection_changed = true;
                            }
                        }
                        "nara.hierarchy.select" => {
                            if let (Some(row_key), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_u64),
                                &mut self.workspace,
                            ) && let Some(entity) = self.hierarchy_panel.entity_for_row(row_key)
                            {
                                if !ws.session().selection().selectable(entity) {
                                    continue;
                                }
                                let mods = ui.tree.input_modifiers();
                                if ws.outliner_lens == OutlinerLensKind::Remote {
                                    if ws.tracks_runtime_entity(entity)
                                        && !ws.session().gesture_active()
                                    {
                                        ws.select([entity]);
                                        self.inspector_panel.follow_selection();
                                        commands.push(HostCommand::Show(INSPECTOR));
                                        selection_changed = true;
                                    }
                                } else if mods.shift {
                                    if !ws.session().gesture_active()
                                        && let Ok(selection) = ws.active_selection_mut()
                                    {
                                        self.hierarchy_panel.select_range(selection, entity);
                                        selection_changed = true;
                                    }
                                } else if mods.primary() {
                                    selection_changed |= ws.toggle_select(entity);
                                } else {
                                    selection_changed |= ws.select([entity]);
                                }
                            }
                        }
                        "nara.hierarchy.fold" => {
                            if let (Some(row_key), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_u64),
                                &mut self.workspace,
                            ) && let Some(entity) = self.hierarchy_panel.entity_for_row(row_key)
                            {
                                ws.hierarchy.toggle(entity);
                                mutated = true;
                            }
                        }
                        "nara.hierarchy.create" => {
                            mutated |= self.execute_command(CMD_CREATE_ENTITY, &mut commands);
                        }
                        "nara.editor.copy" | "nara.editor.paste"
                            if !response.accepts_text
                                && !response.ime_owned
                                && !response.suppressed =>
                        {
                            let command = if name == "nara.editor.copy" {
                                CMD_COPY
                            } else {
                                CMD_PASTE
                            };
                            mutated |= self.route_command(command, &mut commands);
                        }
                        "nara.editor.duplicate" => {
                            mutated |= self.execute_command(CMD_DUPLICATE, &mut commands);
                        }
                        "nara.editor.rename" => {
                            mutated |= self.execute_command(CMD_RENAME, &mut commands);
                        }
                        "nara.hierarchy.create_child" => {
                            mutated |= self.execute_command(CMD_CREATE_CHILD, &mut commands);
                        }
                        "nara.hierarchy.unparent" => {
                            mutated |= self.execute_command(CMD_UNPARENT, &mut commands);
                        }
                        "nara.hierarchy.parent_previous" => {
                            mutated |= self.execute_command(CMD_PARENT_PREVIOUS, &mut commands);
                        }
                        "nara.hierarchy.delete" => {
                            mutated |= self.execute_command(CMD_DELETE_SELECTION, &mut commands);
                        }
                        "nara.hierarchy.tab.remote" => {
                            mutated |= self.execute_command(CMD_TAB_REMOTE, &mut commands);
                        }
                        "nara.hierarchy.lens" => {
                            if let (Some(lens), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                ws.outliner_lens = match lens {
                                    "prefab" => OutlinerLensKind::Prefab,
                                    _ => OutlinerLensKind::Spatial,
                                };
                                mutated = true;
                            }
                        }
                        "nara.inspector.link" => {
                            if let Some(row) = payload.as_ref().and_then(UiValue::as_str)
                                && self.inspector_panel.toggle_link(row)
                            {
                                self.panels.mark(self.dispatching_inspector);
                                commands.push(HostCommand::Redraw(self.dispatching_inspector));
                            }
                        }
                        "nara.inspector.locate" | "nara.inspector.clear_reference" => {
                            if let (Some(row), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                if name == "nara.inspector.locate" {
                                    if let Some(pane) =
                                        self.inspector_panel.locate_reference(row, ws)
                                    {
                                        self.assets_panel.reveal = pane == ASSETS;
                                        self.hierarchy_panel.reveal = pane == HIERARCHY;
                                        commands.push(HostCommand::Show(pane));
                                        mutated = true;
                                    }
                                } else {
                                    mutated |= self.inspector_panel.clear_reference(row, ws);
                                }
                            }
                        }
                        "nara.inspector.fold" => {
                            if let Some(section) = payload.as_ref().and_then(UiValue::as_str) {
                                mutated |= self.inspector_panel.toggle_section(section);
                            }
                        }
                        "nara.inspector.toggle_bool" => {
                            if let (Some(row_id), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                mutated |= self.inspector_panel.toggle_bool(row_id, ws);
                            }
                        }
                        "nara.inspector.collider_2d" => {
                            if let (Some(shape), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                let shape = match shape {
                                    "box" => nara_editor_core::Collider2dShape::Box,
                                    "circle" => nara_editor_core::Collider2dShape::Circle,
                                    _ => continue,
                                };
                                mutated |= self.inspector_panel.switch_collider_2d(shape, ws);
                            }
                        }
                        "nara.inspector.pick_asset" => {
                            if let Some(row) = payload.as_ref().and_then(UiValue::as_str) {
                                self.inspector_panel.toggle_picker(&mut ui.store, row);
                                mutated = true;
                            }
                        }
                        "nara.inspector.choose_asset" | "nara.inspector.clear_asset" => {
                            if let Some(ws) = &mut self.workspace {
                                let path = if name == "nara.inspector.clear_asset" {
                                    None
                                } else {
                                    let Some(path) = payload
                                        .as_ref()
                                        .and_then(UiValue::as_str)
                                        .and_then(|s| nara_core::vfs::VfsPath::new(s).ok())
                                    else {
                                        continue;
                                    };
                                    Some(path)
                                };
                                self.inspector_panel.choose_asset(path.as_ref(), ws);
                                mutated = true;
                            }
                        }
                        "nara.inspector.revert" => {
                            if let (Some(row_id), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                mutated |= self.inspector_panel.revert_field(row_id, ws);
                            }
                        }
                        "nara.inspector.apply_prefab" => {
                            if let Some(row_id) = payload.as_ref().and_then(UiValue::as_str)
                                && let Some((stamp, edit)) =
                                    self.inspector_panel.request_apply_prefab(row_id)
                            {
                                self.pending_prefab_apply =
                                    Some((self.dispatching_inspector, stamp, edit));
                                mutated = true;
                            }
                        }
                        "nara.inspector.remove_component" => {
                            if let (Some(sec), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                mutated |= self.inspector_panel.remove_component(sec, ws);
                            }
                        }
                        "nara.inspector.add_component" => {
                            if let (Some(comp), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) && self.inspector_panel.add_component(comp, ws)
                            {
                                set_str(&mut ui.store, "nara.inspector.search", "");
                                set_bool(&mut ui.store, "nara.inspector.adding", false);
                                mutated = true;
                            }
                        }
                        "nara.inspector.submit_field" => {
                            if let (Some(row), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                mutated |=
                                    self.inspector_panel.submit_field(&mut ui.store, ws, row);
                            }
                        }
                        "nara.inspector.commit_name" => {
                            if let Some(ws) = &mut self.workspace {
                                mutated |=
                                    self.inspector_panel.commit_entity_name(&mut ui.store, ws);
                            }
                        }
                        "nara.inspector.apply_drafts" => {
                            if let Some(ws) = &mut self.workspace {
                                mutated |=
                                    self.inspector_panel.apply_pending_drafts(&mut ui.store, ws);
                            }
                        }
                        "nara.inspector.cancel_drafts" => {
                            mutated |= self.inspector_panel.cancel_drafts(&mut ui.store, true);
                        }
                        "nara.import.edit" => {
                            if let (Some(action), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                self.inspector_panel.edit_import(action, ws);
                                mutated = true;
                            }
                        }
                        "nara.flipbook.edit" => {
                            if let (Some(action), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                self.inspector_panel.edit_flipbook(action, ws);
                                mutated = true;
                            }
                        }
                        "nara.assets.manage" => {
                            if let (Some(action), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                if self.inspector_panel.animation_pending() {
                                    ws.warn("Save or revert the animation first");
                                } else if self.inspector_panel.import_pending() {
                                    ws.warn("Apply or revert import settings first");
                                } else {
                                    self.assets_panel.manage(&mut ui.store, ws, action);
                                }
                                mutated = true;
                            }
                        }
                        "nara.timeline.command" => {
                            if let (Some(action), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                if ws
                                    .selected_asset
                                    .as_ref()
                                    .is_some_and(commands::animation_graph::is_graph)
                                {
                                    commands::animation_graph::update(
                                        ws,
                                        &mut ui.store,
                                        0.,
                                        Some(action),
                                    );
                                    self.panels.mark(ANIMATION);
                                    commands.push(HostCommand::Redraw(ANIMATION));
                                    continue;
                                }
                                self.inspector_panel
                                    .timeline_command(action, &mut ui.store, ws);
                                if InspectorPanel::timeline_view_command(action) {
                                    self.panels.mark(ANIMATION);
                                    commands.push(HostCommand::Redraw(ANIMATION));
                                } else {
                                    mutated = true;
                                }
                            }
                        }
                        "nara.assets.select" => {
                            if let (Some(key), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_u64),
                                &mut self.workspace,
                            ) && let Some(path) = self.assets_panel.path_for_key(key).cloned()
                            {
                                if self.inspector_panel.animation_pending()
                                    && ws.selected_asset.as_ref() != Some(&path)
                                {
                                    ws.warn("Save or revert the animation first");
                                } else if self.inspector_panel.import_pending()
                                    && ws.selected_asset.as_ref() != Some(&path)
                                {
                                    ws.warn("Apply or revert import settings first");
                                } else {
                                    if crate::panels::assets::is_animation(&path)
                                        || commands::animation_graph::is_graph(&path)
                                    {
                                        commands.push(HostCommand::Show(ANIMATION));
                                    }
                                    ws.selected_asset = Some(path);
                                }
                                if !self.inspector_panel.pinned
                                    && !ws.selected_asset.as_ref().is_some_and(|path| {
                                        crate::panels::assets::is_animation(path)
                                            || commands::animation_graph::is_graph(path)
                                    })
                                {
                                    ws.select([]);
                                }
                                mutated = true;
                            }
                        }
                        "nara.assets.open" => {
                            if let (Some(key), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_u64),
                                &mut self.workspace,
                            ) && let Some(path) = self.assets_panel.path_for_key(key).cloned()
                            {
                                if crate::panels::assets::is_animation(&path)
                                    || commands::animation_graph::is_graph(&path)
                                {
                                    if ws.selected_asset.as_ref() == Some(&path)
                                        || (!self.inspector_panel.animation_pending()
                                            && !self.inspector_panel.import_pending())
                                    {
                                        ws.selected_asset = Some(path);
                                        commands.push(HostCommand::Show(ANIMATION));
                                        mutated = true;
                                    }
                                    continue;
                                }
                                if !ws.open_asset(&path) {
                                    continue;
                                }

                                self.viewport
                                    .detect_scene_mode(ws.session().preview_scene());
                                mutated = true;
                            }
                        }
                        "nara.assets.place" => {
                            if let (Some(key), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_u64),
                                &mut self.workspace,
                            ) && let Some(path) = self.assets_panel.path_for_key(key).cloned()
                            {
                                let console = ws.console.revision();
                                if self.viewport.place_asset(
                                    ws,
                                    path,
                                    None,
                                    ui.tree.input_modifiers().shift,
                                ) {
                                    mutated = true;
                                } else if console != ws.console.revision() {
                                    self.panels.mark(CONSOLE);
                                    commands.push(HostCommand::Redraw(CONSOLE));
                                    commands.push(HostCommand::Redraw(STATUS_BAR));
                                }
                            }
                        }
                        "nara.assets.refresh" => {
                            mutated |= self.execute_command(CMD_REFRESH_ASSETS, &mut commands);
                        }
                        "nara.assets.folder" => {
                            if let Some(idx) = payload.as_ref().and_then(UiValue::as_u64) {
                                self.assets_panel.set_folder_by_key(idx);
                                commands.push(HostCommand::Redraw(ASSETS));
                            }
                        }
                        "nara.assets.toggle_folders" => {
                            self.assets_panel.toggle_folders(&mut ui.store);
                            commands.push(HostCommand::Redraw(ASSETS));
                        }
                        "nara.assets.breadcrumb" => {
                            if let Some(idx) = payload.as_ref().and_then(UiValue::as_u64) {
                                self.assets_panel.set_folder_by_index(idx);
                                commands.push(HostCommand::Redraw(ASSETS));
                            }
                        }
                        "nara.assets.page" => {
                            if self.assets_panel.turn_page(
                                payload.as_ref().and_then(UiValue::as_str) == Some("more"),
                            ) {
                                commands.push(HostCommand::Redraw(ASSETS));
                            }
                        }
                        "nara.assets.filter" => {
                            if let Some(filter) = payload.as_ref().and_then(UiValue::as_str) {
                                set_str(&mut ui.store, "nara.assets.type_filter", filter);
                                commands.push(HostCommand::Redraw(ASSETS));
                            }
                        }
                        "nara.assets.create" => {
                            if let (Some(kind), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                mutated |= self.assets_panel.create_asset(ws, kind);
                            }
                        }
                        "nara.console.tab.console" => {
                            mutated |= self.execute_command(CMD_TAB_CONSOLE, &mut commands);
                        }
                        "nara.console.tab.profiler" => {
                            mutated |= self.execute_command(CMD_TAB_PROFILER, &mut commands);
                        }
                        "nara.profiler.toggle_pause" => {
                            mutated |= self.execute_command(CMD_PROFILER_PAUSE, &mut commands);
                        }
                        "nara.profiler.clear" => {
                            mutated |= self.execute_command(CMD_PROFILER_CLEAR, &mut commands);
                        }
                        "nara.console.toggle" => {
                            if let Some(filter) = payload.as_ref().and_then(UiValue::as_str) {
                                let path = format!("nara.console.{filter}");
                                if let Some(enabled) = crate::panels::get_bool(&ui.store, &path) {
                                    set_bool(&mut ui.store, &path, !enabled);
                                    mutated = true;
                                }
                            }
                        }
                        "nara.assets.sort_by" => {
                            if let Some(key) = payload.as_ref().and_then(UiValue::as_str) {
                                self.assets_panel.sort_by(key);
                                commands.push(HostCommand::Redraw(ASSETS));
                            }
                        }
                        "nara.console.select" => {
                            self.console_panel.selected = payload
                                .as_ref()
                                .and_then(UiValue::as_u64)
                                .filter(|id| *id != 0);
                            mutated = true;
                        }
                        "nara.console.copy" => {
                            if let Some(message) =
                                crate::panels::get_str(&ui.store, "nara.console.message")
                                && let Err(error) = clipboard.set_text(message)
                                && let Some(ws) = &mut self.workspace
                            {
                                ws.warn(format!("Could not copy message: {error:?}"));
                                mutated = true;
                            }
                        }
                        "nara.console.clear" => {
                            self.console_panel.selected = None;
                            if let Some(ws) = &mut self.workspace {
                                ws.console.clear();
                                mutated = true;
                            }
                        }
                        name if id == INSPECTOR => {
                            if let Some(action) = name.strip_prefix("nara.inspector.anim.") {
                                mutated |= self.animation_command(
                                    action,
                                    payload.as_ref().and_then(UiValue::as_str),
                                    &mut ui.store,
                                );
                            }
                        }
                        _ => {}
                    }
                }
                UiAction::SetPath {
                    path,
                    phase: phase @ (EditPhase::Live | EditPhase::Cancel),
                    mode,
                    ..
                } if id == INSPECTOR => {
                    if self
                        .inspector_panel
                        .preview_channel(
                            &mut ui.store,
                            *path,
                            (*phase == EditPhase::Live).then_some(mode),
                        )
                        .is_some()
                    {
                        continue;
                    }
                    let text = match (phase, mode) {
                        (EditPhase::Cancel, _) => None,
                        (_, EditMode::Absolute(UiValue::Str(value))) => Some(value.as_ref()),
                        _ => continue,
                    };
                    mutated |= self.inspector_panel.edit_draft(&mut ui.store, *path, text);
                }
                UiAction::SetPath {
                    path,
                    phase: EditPhase::Commit,
                    mode,
                    seat,
                    tx,
                    channel: None,
                    ..
                } => {
                    if id == INSPECTOR
                        && let Some((index, port)) = row_binding(&ui.store, *path)
                        && port != "value_text"
                    {
                        if !settled.insert((*seat, *tx, index)) {
                            continue;
                        }
                        // One scene transaction per row. Fret tracks a separate receipt
                        // for each participating control, even when the tx is shared.
                        let mut edits = Vec::new();
                        let mut receipts = Vec::new();
                        for member in &actions {
                            if let UiAction::SetPath {
                                path: target,
                                mode,
                                seat: owner,
                                tx: group,
                                phase: EditPhase::Commit,
                                channel: None,
                                ..
                            } = &member.action
                                && (owner, group) == (seat, tx)
                                && let Some((row, column)) = row_binding(&ui.store, *target)
                                && row == index
                                && column != "value_text"
                            {
                                if let Some(key) = ui.controls.edit_key_for_action(&member.action) {
                                    if receipts.iter().any(|(seen, _, _)| *seen == key) {
                                        continue;
                                    }
                                    receipts.push((key, *target, edits.len()));
                                }
                                edits.push((column.to_owned(), mode));
                            }
                        }
                        let edits: Vec<_> = edits
                            .iter()
                            .map(|(port, mode)| (port.as_str(), *mode))
                            .collect();
                        let result = match &mut self.workspace {
                            Some(ws) => self.inspector_panel.commit_control(
                                &mut ui.store,
                                ws,
                                index,
                                &edits,
                            ),
                            None => ControlResult::Conflict,
                        };
                        for (key, target, ordinal) in receipts {
                            let outcome = readback(&ui.store, target, &result, ordinal);
                            ui.controls.acknowledge_write(
                                &mut ui.tree,
                                &mut ui.store,
                                key,
                                outcome,
                            );
                            // A failure retires the entire pending scrub group in Fret.
                            if !matches!(result, ControlResult::Accepted { .. }) {
                                break;
                            }
                        }
                        mutated = true;
                        continue;
                    }
                    let context_binding = id == HIERARCHY
                        && ui.store.find_path("nara.hierarchy.context_open") == Some(*path);
                    let value = match mode {
                        // ContextMenu commits false on pane blur. Acknowledge the
                        // current value until the pending window blur is settled.
                        _ if context_binding && self.blurred_pane == Some(id) => {
                            Some(UiValue::Bool(self.context_open))
                        }
                        EditMode::Absolute(value) => Some(value.clone()),
                        EditMode::RelativeDelta(_) | EditMode::ScaleRatio(_) => ui
                            .store
                            .public_value(*path)
                            .and_then(|cur| mode.apply_to(cur)),
                    };
                    let outcome = if let Some(value) = value
                        && (ui.store.public_value(*path) == Some(&value)
                            || ui.store.set(*path, value.clone()))
                        && let Some(revision) = ui.store.revision(*path)
                    {
                        if id == INSPECTOR
                            && let Some(text) = value.as_str()
                        {
                            self.inspector_panel
                                .edit_draft(&mut ui.store, *path, Some(text));
                        }
                        if context_binding {
                            self.context_open = value == UiValue::Bool(true);
                            commands.push(HostCommand::Redraw(HIERARCHY));
                        } else if (id == ASSETS
                            && ui.store.find_path("nara.assets.query") == Some(*path))
                            || (id == HIERARCHY
                                && ui.store.find_path("nara.hierarchy.query") == Some(*path))
                            || (id == OVERLAY
                                && ui.store.find_path("nara.palette.query") == Some(*path))
                        {
                            commands.push(HostCommand::Redraw(id));
                        } else {
                            mutated = true;
                        }
                        WriteOutcome::Accepted {
                            canonical: value,
                            revision,
                        }
                    } else {
                        rejected("Could not write this value")
                    };
                    if let Some(key) = edit_key {
                        ui.controls
                            .acknowledge_write(&mut ui.tree, &mut ui.store, key, outcome);
                    }
                }
                _ => {}
            }
        }

        if id == INSPECTOR
            && !cancelled
            && !response.consumed
            && !response.suppressed
            && !response.ime_owned
            && matches!(event, Some(InputEvent::KeyDown { stroke, .. }) if stroke.key == KeyCode::Escape)
            && (self.inspector_panel.close_picker()
                || self.inspector_panel.cancel_drafts(&mut ui.store, false))
        {
            mutated = true;
            response.consumed = true;
        }
        if mutated {
            self.panels.mark_all();
            // Drain immediately so the ensuing scene frame does not requeue the same panes.
            commands.extend(
                self.scene_siblings(false)
                    .into_iter()
                    .map(HostCommand::Redraw),
            );
        } else if selection_changed {
            // The selection and filter revisions drive the panel fast paths directly.
            // Forcing every pane here would also restart unrelated thumbnail work.
            for pane in [SCENE, HEADER, OVERLAY, STATUS_BAR, HIERARCHY, INSPECTOR]
                .into_iter()
                .chain(
                    self.panels
                        .instances()
                        .filter(|p| p.surface.0 > OVERLAY.0)
                        .map(|p| p.surface),
                )
            {
                commands.push(HostCommand::Redraw(pane));
            }
        }
        commands
    }
}

#[cfg(test)]
#[test]
fn mixed_readback_and_invalid_or_conflicting_receipts_are_distinct() {
    let mut store = DataStore::new();
    let path = store.path("value");
    assert!(store.set(path, UiValue::F64(7.)));
    let revision = store.revision(path).unwrap();
    assert_eq!(
        readback(
            &store,
            path,
            &ControlResult::Accepted {
                canonical: vec![UiValue::Null]
            },
            0
        ),
        WriteOutcome::Accepted {
            canonical: UiValue::Null,
            revision
        }
    );
    assert_eq!(
        readback(&store, path, &ControlResult::Rejected("Invalid".into()), 0),
        rejected("Invalid")
    );
    assert_eq!(
        readback(&store, path, &ControlResult::Conflict, 0),
        WriteOutcome::Conflict {
            current: UiValue::F64(7.),
            revision
        }
    );
}
