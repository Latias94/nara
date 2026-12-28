use super::*;
pub(super) mod animation_graph;
impl EditorApp {
    pub(super) fn animation_command(
        &mut self,
        action: &str,
        payload: Option<&str>,
        store: &mut DataStore,
    ) -> bool {
        let Some(ws) = &mut self.workspace else {
            return false;
        };
        self.inspector_panel
            .edit_animation(action, payload, store, ws)
    }

    pub fn execute_command(&mut self, cmd_id: u64, commands: &mut Vec<HostCommand>) -> bool {
        self.dismiss_popups(commands);
        if let Some(brush) = nara_editor_core::actions::TileBrushAction::from_command(cmd_id) {
            return self
                .workspace
                .as_ref()
                .is_some_and(|ws| self.viewport.brush_command(ws, brush));
        }
        let Some(action) = action(cmd_id) else {
            return self.execute_extension(cmd_id, commands);
        };
        let spatial = self.viewport.mode == crate::viewport::ViewportMode::ThreeD;
        if spatial && cmd_id == TOOL_BRUSH {
            return false;
        }
        if !action.enabled(
            self.workspace.as_ref(),
            MenuInspector::new(&self.inspector_panel, &self.panels),
        ) || (self.viewport.dragging()
            && matches!(
                action.command,
                Command::Frame
                    | Command::ResetCamera
                    | Command::Select
                    | Command::Move
                    | Command::Rotate
                    | Command::Scale
                    | Command::Brush
                    | Command::ToggleMode
                    | Command::ToggleGameCamera
                    | Command::CycleShading3d
                    | Command::ToggleProjection
                    | Command::ToggleSpace
                    | Command::CreateEntity
                    | Command::CreateChild
                    | Command::Copy
                    | Command::Paste
                    | Command::Recover
                    | Command::DiscardRecovery
                    | Command::Duplicate
                    | Command::Rename
                    | Command::Unparent
                    | Command::ParentPrevious
                    | Command::ViewFront
                    | Command::ViewRight
                    | Command::ViewTop
                    | Command::DeleteSelection
                    | Command::Undo
                    | Command::Redo
            ))
        {
            return false;
        }
        let mut changed = false;
        match action.command {
            Command::Palette => {
                self.set_palette_open(true, None);
                changed = true;
            }
            Command::Save | Command::SaveAll => {
                if let Some(ws) = &mut self.workspace {
                    let all = cmd_id == CMD_SAVE_ALL;
                    let target = self.inspector_panel.undo_target(ws);
                    let result = self.inspector_panel.save_assets(ws, all).and_then(|()| {
                        if all {
                            for panel in self.panels.inspectors_mut() {
                                panel.save_assets(ws, true)?;
                            }
                        }
                        Ok(())
                    });
                    if let Err(error) = result {
                        ws.warn(format!("Save failed · {error}"));
                    } else if all || target == crate::inspector::UndoTarget::Scene {
                        ws.save_selected(
                            self.inspector_panel.unapplied_count()
                                + self
                                    .panels
                                    .inspectors_mut()
                                    .map(|p| p.unapplied_count())
                                    .sum::<usize>(),
                            (!all).then_some(ws.active_tab().id),
                        );
                    }
                    changed = true;
                }
            }
            Command::OpenProject
            | Command::OpenScene
            | Command::SaveAs
            | Command::DiscardUntitled => {
                use super::files::FileAction;
                let file_action = match action.command {
                    Command::OpenProject => FileAction::OpenProject,
                    Command::OpenScene => FileAction::OpenScene,
                    Command::SaveAs => FileAction::SaveAs,
                    _ => FileAction::DiscardUntitled,
                };
                self.show_file_dialog(file_action);
                changed = true;
            }
            Command::Undo | Command::Redo => {
                if let Some(ws) = &mut self.workspace {
                    changed = self.inspector_panel.step_history(ws, cmd_id == CMD_REDO);
                }
            }
            Command::CreateEntity
            | Command::Sprite
            | Command::PointLight2d
            | Command::FlatCamera
            | Command::Cube
            | Command::Sphere
            | Command::DirectionalLight
            | Command::PointLight
            | Command::PbrCamera => {
                let preset = action.preset(spatial).expect("preset command");
                if preset.is_spatial() != spatial || self.viewport.dragging() {
                    return false;
                }
                if let Some(ws) = &mut self.workspace {
                    let Ok(id) = nara_core::EntityUuid::try_from_uuid(uuid::Uuid::new_v4()) else {
                        return false;
                    };
                    match nara_editor_core::EditorCommand::create_preset(
                        id,
                        action.label,
                        preset,
                        self.viewport.camera_2d.center().0,
                        self.viewport.camera_3d.focus(),
                    ) {
                        Ok(command) => {
                            if ws.apply(command) {
                                ws.select([id]);
                                self.inspector_panel.follow_selection();
                                self.viewport.sync_workspace(ws);
                                self.viewport.frame_selection(&[id]);
                                changed = true;
                            }
                        }
                        Err(error) => ws.warn(error.to_string()),
                    }
                }
            }
            Command::ResetCamera => {
                self.viewport.reset_camera();
                changed = true;
            }
            Command::CreateChild => {
                if let Some(ws) = &mut self.workspace {
                    changed = ws
                        .create_child(
                            self.viewport.camera_2d.center().0,
                            self.viewport.camera_3d.focus(),
                            spatial,
                        )
                        .is_some();
                }
            }
            Command::Copy | Command::Paste => {
                if let Some(ws) = &mut self.workspace {
                    let id = ws.active_tab().id;
                    let result = if cmd_id == CMD_COPY {
                        ws.documents.copy_selected_entities(id)
                    } else {
                        ws.documents.paste_clipboard_entities(id).map(|roots| {
                            self.inspector_panel.follow_selection();
                            ws.request_preview_assets();
                            !roots.is_empty()
                        })
                    };
                    changed = result.unwrap_or_else(|error| {
                        ws.warn(error.to_string());
                        true
                    });
                }
            }
            Command::Recover => {
                if let Some(ws) = &mut self.workspace {
                    ws.recover_autosave();
                    changed = true;
                }
            }
            Command::DiscardRecovery => {
                if let Some(ws) = &mut self.workspace {
                    ws.discard_autosave();
                    changed = true;
                }
            }
            Command::Duplicate => {
                if let Some(ws) = &mut self.workspace {
                    changed = ws.duplicate_selection();
                }
            }
            Command::Rename => {
                if self.workspace.is_some() {
                    self.inspector_panel.follow_selection();
                    self.rename_requested = true;
                    commands.push(HostCommand::Show(INSPECTOR));
                    changed = true;
                }
            }
            Command::Unparent => {
                if let Some(ws) = &mut self.workspace {
                    changed = ws.unparent_selection();
                }
            }
            Command::ParentPrevious => {
                if let Some(ws) = &mut self.workspace {
                    changed = ws.parent_to_previous_sibling();
                }
            }
            Command::ViewFront => changed = self.viewport.set_standard_view(2),
            Command::ViewRight => changed = self.viewport.set_standard_view(0),
            Command::ViewTop => changed = self.viewport.set_standard_view(1),
            Command::DeleteSelection => {
                if let Some(ws) = &mut self.workspace {
                    changed = ws.delete_selection();
                }
            }
            Command::Frame => {
                if let Some(ws) = &self.workspace {
                    self.viewport.sync_workspace(ws);
                    self.viewport
                        .frame_selection(ws.session().selection().entities());
                    changed = true;
                }
            }
            Command::ToggleMode => {
                self.viewport.toggle_mode();
                changed = true;
            }
            Command::ToggleGameCamera => changed = self.viewport.toggle_3d_view_mode(),
            Command::CycleShading3d => changed = self.viewport.cycle_shading_3d(),
            Command::ToggleProjection => changed = self.viewport.toggle_projection(),
            Command::ToggleSpace => changed = self.viewport.toggle_space(),
            Command::ToggleSnap => {
                self.viewport.snap_enabled = !self.viewport.snap_enabled;
                changed = true;
            }
            Command::ToggleGrid => {
                self.viewport.show_grid = !self.viewport.show_grid;
                self.viewport.mark_dirty();
                changed = true;
            }
            Command::ToggleColliders => {
                self.viewport.show_colliders = !self.viewport.show_colliders;
                self.viewport.mark_dirty();
                changed = true;
            }
            Command::ToggleAiOverlay => {
                self.viewport
                    .set_show_ai_overlay(!self.viewport.show_ai_overlay());
                changed = true;
            }
            Command::Trust => {
                if let Some(ws) = &mut self.workspace {
                    ws.trust_project();
                    changed = true;
                }
            }
            Command::RefreshSchema => {
                if let Some(ws) = &mut self.workspace {
                    ws.refresh_schema();
                    changed = true;
                }
            }
            Command::InspectTools => {
                if let Some(ws) = &self.workspace {
                    ws.inspect_cached_tools();
                    changed = true;
                }
            }
            Command::RefreshAssets => {
                if let Some(ws) = &mut self.workspace {
                    ws.refresh_assets();
                    changed = true;
                }
            }
            Command::Play => {
                if let Some(ws) = &mut self.workspace {
                    ws.play();
                    changed = true;
                }
            }
            Command::Pause => {
                if let Some(ws) = &mut self.workspace {
                    let ctrl = if ws.status == JobStatus::Paused {
                        PlayControl::Resume
                    } else {
                        PlayControl::Pause
                    };
                    ws.control(ctrl);
                    changed = true;
                }
            }
            Command::Step => {
                if let Some(ws) = &mut self.workspace {
                    ws.control(PlayControl::Step);
                    changed = true;
                }
            }
            Command::Stop => {
                if let Some(ws) = &mut self.workspace {
                    ws.stop();
                    changed = true;
                }
            }
            Command::KeepLive => {
                if let Some(ws) = &mut self.workspace {
                    let before = ws.live_revision;
                    ws.keep_live_all();
                    changed = ws.live_revision != before;
                }
            }
            Command::ReviewProposals => changed = self.show_proposal_review(),
            Command::OpenPrefabStage => {
                if let Some(ws) = &mut self.workspace {
                    changed = ws.open_prefab_stage_for_selection();
                }
            }
            Command::EditBasePrefab => {
                if let Some(ws) = &mut self.workspace {
                    changed = ws.open_variant_base_stage();
                }
            }
            Command::ExitPrefabStage => {
                if let Some(ws) = &mut self.workspace {
                    changed = ws.exit_prefab_stage();
                }
            }
            Command::FloatInspector => {
                commands.push(if self.inspector_floating {
                    HostCommand::DockPane(INSPECTOR)
                } else {
                    HostCommand::FloatPane(INSPECTOR)
                });
                changed = true;
            }
            Command::TabRemote => {
                if let Some(ws) = &mut self.workspace {
                    ws.outliner_lens = OutlinerLensKind::Remote;
                    commands.push(HostCommand::Show(HIERARCHY));
                    changed = true;
                }
            }
            Command::LockInspector => return self.open_locked_inspector(commands),
            Command::AssetRefs | Command::RestoreTrash => {
                if let Some(ws) = &mut self.workspace {
                    let result = if cmd_id == CMD_ASSET_REFS {
                        ws.show_asset_referrers()
                    } else {
                        ws.restore_latest_asset()
                    };
                    if let Err(error) = result {
                        ws.warn(error.to_string());
                    }
                    self.console_panel.profiler_active = false;
                    commands.push(HostCommand::Show(CONSOLE));
                    changed = true;
                }
            }
            Command::TabAnimation => {
                commands.push(HostCommand::Show(ANIMATION));
                changed = true;
            }
            Command::TabConsole | Command::TabProfiler => {
                self.console_panel.profiler_active = cmd_id == CMD_TAB_PROFILER;
                commands.push(HostCommand::Show(CONSOLE));
                changed = true;
            }
            Command::ProfilerPause => {
                let history = &mut self.console_panel.profiler;
                history.set_paused(!history.is_paused());
                self.console_panel.pending = None;
                self.console_panel.presented = None;
                changed = true;
            }
            Command::ProfilerClear => {
                self.console_panel.pending = None;
                if let Some(ws) = &self.workspace {
                    ws.play_perf.clear();
                }
                self.console_panel.profiler.clear();
                changed = true;
            }
            Command::FloatConsole => {
                commands.push(if self.console_floating {
                    HostCommand::DockPane(CONSOLE)
                } else {
                    HostCommand::FloatPane(CONSOLE)
                });
                changed = true;
            }
            Command::DockAll => {
                for panel in self.panels.instances() {
                    let id = panel.surface;
                    if id != SCENE
                        && (id.0 <= OVERLAY.0
                            || self
                                .dock_items
                                .as_ref()
                                .and_then(|items| items.get(&id))
                                .is_some_and(|&item| {
                                    self.last_dock_surface.as_ref().is_some_and(|surface| {
                                        docking::is_pane_floating(surface, item)
                                    })
                                }))
                    {
                        commands.push(HostCommand::DockPane(id));
                    }
                }
                changed = true;
            }
            Command::SaveLayout => {
                self.save_layout_on_snapshot = true;
                commands.push(HostCommand::SnapshotWorkspace);
            }
            Command::Quit => {
                commands.push(HostCommand::Exit);
            }
            Command::Select => {
                self.viewport.tool = ToolMode::Select;
                self.viewport.mark_dirty();
                changed = true;
            }
            Command::Move => {
                self.viewport.tool = ToolMode::Move;
                self.viewport.mark_dirty();
                changed = true;
            }
            Command::Rotate => {
                self.viewport.tool = ToolMode::Rotate;
                self.viewport.mark_dirty();
                changed = true;
            }
            Command::Scale => {
                self.viewport.tool = ToolMode::Scale;
                self.viewport.mark_dirty();
                changed = true;
            }
            Command::Brush => {
                self.viewport.tool = ToolMode::TileBrush;
                self.viewport.mark_dirty();
                changed = true;
            }
        }
        changed
    }
}
