use super::*;

impl EditorApp {
    /// Returns whether the handler mutated editor state, or None for unrelated triggers.
    pub(in crate::app) fn inspector_trigger(
        &mut self,
        id: SurfaceId,
        ui: &mut HostedSurface,
        name: &str,
        payload: Option<&str>,
        commands: &mut Vec<HostCommand>,
    ) -> Option<bool> {
        let mut mutated = false;
        match name {
            "nara.inspector.link" => {
                if let Some(row) = payload
                    && self.inspector_panel.toggle_link(row)
                {
                    self.panels.mark(self.dispatching_inspector);
                    commands.push(HostCommand::Redraw(self.dispatching_inspector));
                }
            }
            "nara.inspector.locate" | "nara.inspector.clear_reference" => {
                if let (Some(row), Some(ws)) = (payload, &mut self.workspace) {
                    if name == "nara.inspector.locate" {
                        if let Some(pane) = self.inspector_panel.locate_reference(row, ws) {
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
                if let Some(section) = payload {
                    mutated |= self.inspector_panel.toggle_section(section);
                }
            }
            "nara.inspector.toggle_bool" => {
                if let (Some(row_id), Some(ws)) = (payload, &mut self.workspace) {
                    mutated |= self.inspector_panel.toggle_bool(row_id, ws);
                }
            }
            "nara.inspector.collider_2d" => {
                if let (Some(shape), Some(ws)) = (payload, &mut self.workspace) {
                    let shape = match shape {
                        "box" => nara_editor_core::Collider2dShape::Box,
                        "circle" => nara_editor_core::Collider2dShape::Circle,
                        _ => return Some(false),
                    };
                    mutated |= self.inspector_panel.switch_collider_2d(shape, ws);
                }
            }
            "nara.inspector.pick_asset" => {
                if let Some(row) = payload {
                    self.inspector_panel.toggle_picker(&mut ui.store, row);
                    mutated = true;
                }
            }
            "nara.inspector.choose_asset" | "nara.inspector.clear_asset" => {
                if let Some(ws) = &mut self.workspace {
                    let path = if name == "nara.inspector.clear_asset" {
                        None
                    } else {
                        let Some(path) = payload.and_then(|s| nara_core::vfs::VfsPath::new(s).ok())
                        else {
                            return Some(false);
                        };
                        Some(path)
                    };
                    self.inspector_panel.choose_asset(path.as_ref(), ws);
                    mutated = true;
                }
            }
            "nara.inspector.revert" => {
                if let (Some(row_id), Some(ws)) = (payload, &mut self.workspace) {
                    mutated |= self.inspector_panel.revert_field(row_id, ws);
                }
            }
            "nara.inspector.apply_prefab" => {
                if let Some(row_id) = payload
                    && let Some((stamp, edit)) = self.inspector_panel.request_apply_prefab(row_id)
                {
                    self.pending_prefab_apply = Some((self.dispatching_inspector, stamp, edit));
                    mutated = true;
                }
            }
            "nara.inspector.remove_component" => {
                if let (Some(sec), Some(ws)) = (payload, &mut self.workspace) {
                    mutated |= self.inspector_panel.remove_component(sec, ws);
                }
            }
            "nara.inspector.add_component" => {
                if let (Some(comp), Some(ws)) = (payload, &mut self.workspace)
                    && self.inspector_panel.add_component(comp, ws)
                {
                    set_str(&mut ui.store, "nara.inspector.search", "");
                    set_bool(&mut ui.store, "nara.inspector.adding", false);
                    mutated = true;
                }
            }
            "nara.inspector.submit_field" => {
                if let (Some(row), Some(ws)) = (payload, &mut self.workspace) {
                    mutated |= self.inspector_panel.submit_field(&mut ui.store, ws, row);
                }
            }
            "nara.inspector.commit_name" => {
                if let Some(ws) = &mut self.workspace {
                    mutated |= self.inspector_panel.commit_entity_name(&mut ui.store, ws);
                }
            }
            "nara.inspector.apply_drafts" => {
                if let Some(ws) = &mut self.workspace {
                    mutated |= self.inspector_panel.apply_pending_drafts(&mut ui.store, ws);
                }
            }
            "nara.inspector.cancel_drafts" => {
                mutated |= self.inspector_panel.cancel_drafts(&mut ui.store, true);
            }
            "nara.import.edit" => {
                if let (Some(action), Some(ws)) = (payload, &mut self.workspace) {
                    self.inspector_panel.edit_import(action, ws);
                    mutated = true;
                }
            }
            "nara.flipbook.edit" => {
                if let (Some(action), Some(ws)) = (payload, &mut self.workspace) {
                    self.inspector_panel.edit_flipbook(action, ws);
                    mutated = true;
                }
            }
            "nara.assets.manage" => {
                if let (Some(action), Some(ws)) = (payload, &mut self.workspace) {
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
                if let (Some(action), Some(ws)) = (payload, &mut self.workspace) {
                    if ws
                        .selected_asset
                        .as_ref()
                        .is_some_and(commands::animation_graph::is_graph)
                    {
                        commands::animation_graph::update(ws, &mut ui.store, 0., Some(action));
                        self.panels.mark(ANIMATION);
                        commands.push(HostCommand::Redraw(ANIMATION));
                        return Some(false);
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
            name if id == INSPECTOR => {
                let action = name.strip_prefix("nara.inspector.anim.")?;
                mutated |= self.animation_command(action, payload, &mut ui.store);
            }
            _ => return None,
        }
        Some(mutated)
    }
}
