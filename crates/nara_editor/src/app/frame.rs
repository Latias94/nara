use super::*;
use nara_editor_core::ProfilerFrameSample;
use std::time::Instant;

pub(crate) fn format_vram_metric(
    residency: Option<nara_render_core::gpu::GpuResidencySnapshot>,
) -> Option<String> {
    let residency = residency?;
    const MB: u64 = 1024 * 1024;
    Some(format!(
        "GPU {} / {} MB (resv)",
        residency.active_bytes / MB,
        residency.reserved_bytes / MB
    ))
}
// A lease can arrive while the rename or trash confirmation is open.
fn check_asset_confirmation(panel: &mut AssetsPanel, ws: &mut Workspace, store: &mut DataStore) {
    let Some(operation @ ("rename" | "delete")) = get_str(store, "nara.assets.operation") else {
        return;
    };
    let Some(path) = &ws.selected_asset else {
        return;
    };
    let result = ws.check_asset_write(path.as_str()).and_then(|()| {
        if operation == "rename" {
            let name = get_str(store, "nara.assets.filename").unwrap_or_default();
            let destination = path
                .as_str()
                .rsplit_once('/')
                .map_or_else(|| name.to_owned(), |(dir, _)| format!("{dir}/{name}"));
            ws.check_asset_write(&destination)?;
        }
        Ok(())
    });
    if let Err(error) = result {
        panel.manage(store, ws, "cancel");
        ws.warn(error.to_string());
    }
}

impl EditorApp {
    pub(super) fn record_viewport_frame(&mut self, started: Instant) {
        let Some(ws) = &self.workspace else {
            return;
        };
        let stats = self.viewport.stats();
        let mut sample = ProfilerFrameSample {
            cpu_work_ms: started.elapsed().as_secs_f32() * 1000.0,
            source: nara_editor_core::ProfilerSource::EditorViewport,
            entities: ws.session().preview_scene().entities.len(),
            draw_calls: stats.draw_calls,
            uploaded_bytes: stats.last_work.total_uploaded_bytes,
            evidence: nara_telemetry::FrameSample {
                entity_count: nara_telemetry::Measurement::Measured(
                    ws.session().preview_scene().entities.len() as u64,
                ),
                draw_calls: nara_telemetry::Measurement::Measured(stats.draw_calls as u64),
                uploaded_bytes: nara_telemetry::Measurement::Measured(
                    stats.last_work.total_uploaded_bytes,
                ),
                ..Default::default()
            },
            gpu_recoveries: stats.gpu_recoveries,
            ..Default::default()
        };
        self.viewport
            .sample_gpu(&mut sample, &mut self.console_panel.profiler);
        self.console_panel.pending = Some(sample);
    }
    pub(super) fn presented_viewport(&mut self) {
        self.viewport.presented();
        let panel = &mut self.console_panel;
        if let Some(mut sample) = panel.pending.take()
            && !panel.profiler.is_paused()
        {
            let now = Instant::now();
            if let Some(previous) = panel.presented.replace(now)
                && !panel.profiler.is_empty()
            {
                sample.present_interval_ms =
                    Some(now.duration_since(previous).as_secs_f32() * 1000.);
            }
            let source = panel.profiler.source();
            panel.profiler.push(sample);
            if self
                .workspace
                .as_ref()
                .is_some_and(|ws| ws.status.is_playing())
            {
                panel.profiler.select(source);
            }
        }
    }

    pub(super) fn sync_shared_bindings(&self, store: &mut DataStore) {
        let Some(ws) = &self.workspace else {
            set_bool(store, "nara.project.open", false);
            set_str(store, "nara.project.name", "No Project");
            return;
        };
        let playing = ws.status.is_playing();
        set_bool(store, "nara.project.open", true);
        set_str(
            store,
            "nara.project.name",
            &ws.project.manifest().project.name,
        );
        set_bool(
            store,
            "nara.project.trusted",
            ws.trust == ProjectTrust::Trusted,
        );
        set_bool(store, "nara.play.active", playing);
        set_str(store, "nara.play.status_label", ws.status.label());
        let inspector = MenuInspector::new(&self.inspector_panel, &self.panels);
        for (binding, id) in [
            ("nara.play.can_start", CMD_PLAY),
            ("nara.play.can_pause", CMD_PAUSE),
            ("nara.play.can_step", CMD_STEP),
            ("nara.play.can_stop", CMD_STOP),
        ] {
            set_bool(
                store,
                binding,
                action(id).is_some_and(|a| a.enabled(Some(ws), inspector)),
            );
        }
        set_str(
            store,
            "nara.play.steps_label",
            if ws.steps > 0 {
                format!("Step {}", ws.steps)
            } else {
                String::new()
            },
        );
        set_i64(store, "nara.live.count", ws.live_deltas.len() as i64);
        set_bool(store, "nara.live.post_play_open", ws.post_play_review_open);
        set_str(store, "nara.live.post_play_summary", &ws.post_play_summary);
    }

    pub(super) fn scene_dirty(&self) -> bool {
        self.workspace
            .as_ref()
            .is_some_and(|ws| ws.session().is_dirty() || self.draft_count() != 0)
    }

    pub(super) fn sync_chrome(&mut self, id: SurfaceId, store: &mut DataStore) {
        // Status only consumes the shared Play theme. Keep its live telemetry
        // independent of the command, project and review bindings on other panes.
        if id == STATUS_BAR {
            set_bool(
                store,
                "nara.play.active",
                self.workspace
                    .as_ref()
                    .is_some_and(|ws| ws.status.is_playing()),
            );
        } else {
            self.sync_shared_bindings(store);
        }
        if id == HEADER {
            self.sync_menus(HEADER, store);
        }
        if let Some(ws) = &self.workspace {
            if id != STATUS_BAR {
                let inspector = MenuInspector::new(&self.inspector_panel, &self.panels);
                for (path, command) in [
                    ("nara.scene.can_save", CMD_SAVE),
                    ("nara.scene.can_undo", CMD_UNDO),
                    ("nara.scene.can_redo", CMD_REDO),
                ] {
                    set_bool(
                        store,
                        path,
                        action(command).unwrap().enabled(Some(ws), inspector),
                    );
                }
                set_bool(
                    store,
                    "nara.scene.dirty",
                    ws.has_dirty_documents() || self.draft_count() != 0,
                );
                if id == HEADER {
                    return;
                }
            }
            set_str(store, "nara.scene.path", ws.scene_path_label());
            set_str(store, "nara.scene.mode", self.viewport.mode.label());
            set_str(store, "nara.scene.shading", self.viewport.shading_label());
            let entities = ws.session().preview_scene().entities.len();
            if id == INSPECTOR {
                set_str(
                    store,
                    "nara.scene.counts",
                    format!("{entities} entities · {} assets", ws.assets.entries().len()),
                );
                return;
            }
            let mut status = if let Some(err) = &self.viewport.last_error {
                format!("Viewport error: {err}")
            } else {
                ws.delivery_summary()
            };
            if let Some(issue) = ws.preview_assets().diagnostics().next() {
                status.push_str(&format!(" · {issue}"));
            }
            let proposals = ws.documents.queued_proposal_count();
            if proposals != 0 {
                use std::fmt::Write as _;
                let noun = if proposals == 1 {
                    "proposal"
                } else {
                    "proposals"
                };
                let _ = write!(status, " · {proposals} AI {noun} to review");
            }
            let progress = ws.job_progress();
            if let Some(item) = progress
                .items
                .iter()
                .find(|item| item.lane == nara_editor_core::JobLane::IoBounded)
            {
                status = format!(
                    "{} · {:.0}% · {} queued",
                    item.label,
                    item.progress * 100.,
                    progress.queued_count
                );
            }
            if ws.session().has_autosave_recovery() {
                status = "Autosave available · Recover or discard in Command Palette".into();
            }
            if self.viewport.mode == crate::viewport::ViewportMode::ThreeD
                && self.viewport.view_mode_3d().is_game_camera()
            {
                status.push_str(" · ");
                status.push_str(&self.viewport.preview_3d_parity().summary());
            }
            let sel_len = ws.session().selection().entities().len();
            let dirty = if self.scene_dirty() { " *" } else { "" };
            set_str(
                store,
                "nara.status.text",
                format!(
                    "{}{dirty} · {} · {sel_len} selected · {status}",
                    self.pane_title(SCENE).unwrap_or("Untitled"),
                    self.viewport.mode.label()
                ),
            );
            let frames = self.viewport.stats().rendered_frames;
            let vram = format_vram_metric(self.viewport.residency_snapshot());
            let summary = self.console_panel.profiler.summary();
            set_str(store, "nara.status.source", summary.source.label());
            let timestamps_supported = if summary.sample_count > 0 {
                summary.gpu_timestamps_supported
            } else {
                self.viewport.gpu_timestamps_supported()
            };
            let gpu = if !timestamps_supported {
                "GPU N/A".to_owned()
            } else if let Some(gpu_ms) = summary.avg_gpu_ms {
                if summary.gpu_passes.is_empty() {
                    format!("GPU {gpu_ms:.2} ms")
                } else {
                    format!("GPU {gpu_ms:.2} ms ({}p)", summary.gpu_passes.len())
                }
            } else if !summary.gpu_passes.is_empty() {
                format!("GPU {}p", summary.gpu_passes.len())
            } else {
                "GPU pending".to_owned()
            };
            let vram_suffix = vram.map_or_else(String::new, |value| format!(" · {value}"));
            let camera = self.viewport.camera_summary();
            let camera = camera
                .strip_prefix(self.viewport.mode.label())
                .unwrap_or(&camera)
                .trim_start();
            let camera = camera.strip_prefix("· ").unwrap_or(camera);
            let metric = if let Some(fps) = summary.measured_fps {
                format!(
                    "{fps:.0} FPS · CPU {:.1} ms · {gpu}{vram_suffix} · {camera} · {entities} entities · F{frames}",
                    summary.avg_cpu_ms
                )
            } else if summary.sample_count > 0 {
                format!(
                    "CPU {:.1} ms · {gpu}{vram_suffix} · {camera} · {entities} entities · F{frames}",
                    summary.avg_cpu_ms
                )
            } else {
                format!("{camera} · {entities} entities · Frame {frames}{vram_suffix} · {gpu}")
            };
            set_str(store, "nara.status.metric", metric);
        }
    }

    fn sync_menus(&mut self, id: SurfaceId, store: &mut DataStore) -> bool {
        set_value(
            store,
            "nara.menu.active",
            self.open_menu.map_or(UiValue::Null, UiValue::U64),
        );
        let ws = self.workspace.as_ref();
        let drafts = MenuInspector::new(&self.inspector_panel, &self.panels);
        let shading = self.viewport.can_cycle_shading_3d();
        let spatial = self.viewport.mode == crate::viewport::ViewportMode::ThreeD;
        let state = MenuState::read(ws, drafts, shading, spatial);
        let previous = if id == HEADER {
            &mut self.header_menu
        } else {
            &mut self.overlay_menu
        };
        if previous.as_ref() == Some(&state) {
            return false;
        }
        *previous = Some(state);
        #[cfg(test)]
        {
            self.menu_rebuilds += 1;
        }
        set_value(
            store,
            "nara.scene.menus",
            menu_bar_items(ws, drafts, shading, spatial),
        );
        true
    }

    pub(super) fn sync_scene_pane(&mut self, store: &mut DataStore) {
        self.sync_shared_bindings(store);
        self.sync_readiness(store);
        set_bool(
            store,
            "nara.viewport.brushing",
            self.workspace.is_some() && self.viewport.brushing(),
        );
        if let Some(ws) = &self.workspace {
            crate::panels::sync_indexed_rows(store, "nara.scene.tabs", ws.tabs.len(), |index| {
                let tab = &ws.tabs[index];
                [
                    ("title", tab.title.as_str().into()),
                    ("active", UiValue::Bool(index == ws.active_tab)),
                    (
                        "dirty",
                        UiValue::Bool(ws.documents.session(tab.id).is_ok_and(|s| s.is_dirty())),
                    ),
                ]
            });
            let crumbs = ws.prefab_stage_breadcrumbs();
            let stage_active = crumbs.len() > 1;
            set_bool(store, "nara.stage.active", stage_active);
            set_str(
                store,
                "nara.stage.label",
                if stage_active {
                    crumbs
                        .iter()
                        .map(|c| c.label.as_str())
                        .collect::<Vec<_>>()
                        .join(" › ")
                } else {
                    String::new()
                },
            );
            set_bool(
                store,
                "nara.stage.has_base",
                ws.active_prefab_variant_summary().is_some(),
            );
            set_value(
                store,
                "nara.scene.tools",
                toolbar_items(
                    Some(ws),
                    MenuInspector::new(&self.inspector_panel, &self.panels),
                    self.viewport.show_grid,
                    self.viewport.show_colliders,
                    self.viewport.show_ai_overlay(),
                    self.viewport.mode == crate::viewport::ViewportMode::ThreeD,
                ),
            );
            set_value(
                store,
                "nara.scene.active_tool",
                UiValue::U64(tool_to_id(self.viewport.tool)),
            );
            set_str(store, "nara.scene.mode", self.viewport.mode.label());
            set_str(
                store,
                "nara.scene.view_mode",
                self.viewport.view_mode_3d().label(),
            );
            let game_camera = self.viewport.mode == crate::viewport::ViewportMode::ThreeD
                && self.viewport.view_mode_3d().is_game_camera();
            set_bool(store, "nara.scene.game_camera", game_camera);
            set_str(
                store,
                "nara.scene.parity_summary",
                if game_camera {
                    self.viewport.preview_3d_parity().summary()
                } else {
                    String::new()
                },
            );
            set_str(store, "nara.scene.shading", self.viewport.shading_label());
            set_bool(
                store,
                "nara.scene.can_shade",
                self.viewport.can_cycle_shading_3d(),
            );
            if self.viewport.brushing() {
                set_str(
                    store,
                    "nara.scene.tile_index",
                    self.viewport.brush.active_tile.to_string(),
                );
                set_str(
                    store,
                    "nara.scene.tile_hint",
                    self.viewport.brush_hint(ws.session()),
                );
                set_str(store, "nara.scene.tile_mode", self.viewport.brush_label());
            }
            set_str(store, "nara.scene.space", self.viewport.space_label());
            set_str(
                store,
                "nara.scene.projection",
                self.viewport.projection_label(),
            );
            set_bool(store, "nara.scene.snap", self.viewport.snap_enabled);
            set_str(
                store,
                "nara.scene.snap_grid_step",
                self.viewport.snap_grid_step().to_string(),
            );
            set_str(
                store,
                "nara.scene.snap_angle_deg",
                format!("{}°", self.viewport.snap_angle_deg),
            );
        }
    }

    pub(super) fn sync_overlay(&mut self, store: &mut DataStore) {
        self.sync_shared_bindings(store);
        set_value(store, "nara.menu.x", UiValue::F64(self.menu_x.into()));
        let commands_changed = self.sync_menus(OVERLAY, store);
        set_bool(store, "nara.palette.open", self.palette_open);
        if std::mem::take(&mut self.palette_query_reset) {
            self.reset_palette_store(store);
        } else {
            let query = get_str(store, "nara.palette.query").unwrap_or("");
            if commands_changed || self.palette_query != query {
                self.palette_query.clear();
                self.palette_query.push_str(query);
                let groups = palette_groups(
                    &mut self.palette_index,
                    query,
                    self.workspace.as_ref(),
                    MenuInspector::new(&self.inspector_panel, &self.panels),
                    self.viewport.can_cycle_shading_3d(),
                    self.viewport.mode == crate::viewport::ViewportMode::ThreeD,
                );
                set_value(store, "nara.palette.groups", groups);
            }
        }

        if let Some(ws) = &self.workspace {
            self.history_stamp = None;
            if self.open_menu == Some(HISTORY_MENU) {
                let target = self.inspector_panel.undo_target(ws);
                self.history_stamp = Some((ws.session().stamp(), target));
                let undo = self.inspector_panel.can_step(ws, false);
                let redo = self.inspector_panel.can_step(ws, true);
                let (labels, cursor, earlier) = match target {
                    crate::inspector::UndoTarget::Scene => {
                        let (labels, cursor) = ws.session().history_window(24);
                        let earlier = ws.documents.undo_status(ws.active_tab().id).depth > cursor;
                        (labels, cursor, earlier)
                    }
                    crate::inspector::UndoTarget::Animation
                    | crate::inspector::UndoTarget::Flipbook => {
                        let labels = self.inspector_panel.asset_history(target);
                        (labels, usize::from(undo), undo)
                    }
                };
                // Each row represents the state immediately after the named edit.
                let rows = (0..=labels.len()).rev().map(|index| {
                    let steps = index as i64 - cursor as i64;
                    let label = if index == 0 {
                        if earlier {
                            "Earlier state"
                        } else {
                            "Initial state"
                        }
                    } else {
                        labels[index - 1]
                    };
                    let enabled = if steps < 0 { undo } else { steps > 0 && redo };
                    obj([
                        ("id", UiValue::U64(index as u64 + 1)),
                        ("label", label.to_owned().into()),
                        ("steps", UiValue::I64(steps)),
                        ("enabled", UiValue::Bool(enabled)),
                    ])
                });
                set_value(store, "nara.scene.history", list(rows));
            }
        }

        self.sync_close(store);
        self.sync_file_dialog(store);
        self.sync_proposal_review(store);

        // Prefab Apply confirmation modal bindings
        let prefab_open = self.pending_prefab_apply.is_some();
        set_bool(store, "nara.prefab.open", prefab_open);
        if let Some((_, _, edit)) = &self.pending_prefab_apply {
            set_bool(store, "nara.prefab.blocked", false);
            set_str(
                store,
                "nara.prefab.detail",
                if edit.includes_geometry() {
                    "Apply the shape and its geometry to the shared prefab? Undo restores both documents.".to_owned()
                } else {
                    format!(
                        "Apply {} to the shared prefab and clear this override? Undo restores both documents.",
                        edit.address
                    )
                },
            );
        }
    }

    pub(super) fn scene_siblings(&mut self, rendered: bool) -> Vec<SurfaceId> {
        // A background tab might not run before_frame until it becomes visible.
        // Request its wake once, retaining the force flag until it actually syncs.
        let mut siblings = Vec::new();
        if self.panels.drain_wakes(&mut siblings) {
            siblings.splice(0..0, [SCENE, OVERLAY, HEADER, STATUS_BAR]);
        } else if rendered {
            siblings.insert(0, STATUS_BAR);
        }
        for (pane, wake) in [
            (ASSETS, !rendered && self.assets_panel.thumbnails_ready()),
            (CONSOLE, rendered && self.console_panel.profiler_active()),
            (
                ANIMATION,
                rendered && self.inspector_panel.timeline_playing(),
            ),
        ] {
            if wake && !siblings.contains(&pane) {
                siblings.push(pane);
            }
        }
        siblings
    }

    pub(super) fn sync_context_menu(&self, store: &mut DataStore) {
        set_bool(store, "nara.hierarchy.context_open", self.context_open);
    }

    /// Service the native workspace with drafts from every mounted or pinned Inspector.
    pub fn poll_background(&mut self) -> bool {
        let drafts = self.draft_count() != 0;
        let panels = std::iter::once(&self.inspector_panel).chain(
            self.panels
                .instances()
                .filter_map(|p| p.inspector.as_deref()),
        );
        self.workspace
            .as_mut()
            .is_some_and(|ws| ws.poll_background_with_inspectors(drafts, panels))
    }

    pub(super) fn prepare_frame(
        &mut self,
        id: SurfaceId,
        ui: &mut HostedSurface,
        gpu: &mut SharedGpuContext,
        input: SurfaceFrameInput,
        text: &mut TextLayoutCache,
    ) -> FrameRequests {
        self.settle_popup_focus();
        let mut siblings = Vec::new();
        let mut graph_playing = false;
        if id == SCENE {
            let started = Instant::now();
            let mut rendered = false;
            if self.poll_platform(ui) {
                self.panels.mark_all();
            }
            if self.poll_background() {
                self.panels.mark_all();
            }
            if let Some(ws) = &mut self.workspace {
                self.viewport.sync_workspace(ws);
            }
            if ui
                .tree
                .bounds(ui.root)
                .is_none_or(|b| (b.width, b.height) != input.render_surface().logical_size())
            {
                let _ = ui.layout_with_app(SCENE, input, text, self);
            }
            if let Some(ws) = &mut self.workspace {
                let scale = input.render_surface().scale_factor();
                if self
                    .viewport
                    .cancel_if_resized(&mut ui.tree, self.viewport_node, scale, ws)
                {
                    self.viewport.sync_workspace(ws);
                    siblings.extend([HEADER, OVERLAY, HIERARCHY, INSPECTOR]);
                    siblings.extend(
                        self.panels
                            .instances()
                            .filter(|p| p.inspector.is_some())
                            .map(|p| p.surface),
                    );
                }
                self.viewport.sync_animation(ws, &self.inspector_panel);
                self.viewport
                    .sync_flipbook_preview(ws, &self.inspector_panel);
                self.viewport.tick_3d_flipbooks(input.delta_seconds);
                self.viewport.tick_fly(input.delta_seconds);
                let before = self.viewport.stats().rendered_frames;
                rendered = self.viewport.render_if_needed(
                    &self.instance,
                    gpu,
                    &mut ui.tree,
                    self.viewport_node,
                    scale,
                    ws.session(),
                );
                // Busy render targets request another redraw without submitting a frame.
                if self.viewport.stats().rendered_frames != before {
                    self.record_viewport_frame(started);
                }
            }
            self.sync_scene_pane(&mut ui.store);

            // The native host lends only the active surface to before_frame.
            if !self.workbench_capture_done
                && let Some(path) = self
                    .verify
                    .as_mut()
                    .and_then(|v| v.want_workbench_screenshot.take())
            {
                if let Err(error) = capture::from_host(self, gpu, text, &path) {
                    let mut commands = Vec::new();
                    if let Some(verify) = &mut self.verify {
                        verify.fail(
                            format!("Workbench screenshot failed: {error:#}"),
                            &mut commands,
                        );
                    }
                    if let Some(proxy) = &self.proxy {
                        let _ = proxy.send_event(HostEvent::Commands(commands));
                    }
                }
                self.workbench_capture_done = true;
            }

            // Advance automated verification driver if enabled
            if let (Some(verify), Some(ws)) = (&mut self.verify, &mut self.workspace) {
                let mut verify_cmds = Vec::new();
                let mutated = verify.tick(
                    ws,
                    &mut self.viewport,
                    self.dock_items.as_ref(),
                    self.last_dock_surface.as_ref(),
                    self.gpu_errors.as_ref(),
                    &mut verify_cmds,
                );
                if mutated {
                    self.panels.mark_all();
                }
                if !verify_cmds.is_empty()
                    && let Some(proxy) = &self.proxy
                {
                    let _ = proxy.send_event(HostEvent::Commands(verify_cmds));
                }
            }
            for pane in self.scene_siblings(rendered) {
                if !siblings.contains(&pane) {
                    siblings.push(pane);
                }
            }
        } else if id == OVERLAY {
            self.sync_overlay(&mut ui.store);
        } else if matches!(id, HEADER | STATUS_BAR) {
            self.sync_chrome(id, &mut ui.store);
            if id == HEADER && self.open_menu.is_some() {
                if ui
                    .tree
                    .bounds(ui.root)
                    .is_none_or(|b| (b.width, b.height) != input.render_surface().logical_size())
                {
                    let _ = ui.layout_with_app(HEADER, input, text, self);
                }
                self.align_menu(ui);
            }
        } else {
            self.refresh_panel_bundle(id, ui, text);
            if id == ASSETS
                && let Some(ws) = &mut self.workspace
            {
                check_asset_confirmation(&mut self.assets_panel, ws, &mut ui.store);
            }
            if id == INSPECTOR {
                self.sync_chrome(id, &mut ui.store);
            } else {
                self.sync_shared_bindings(&mut ui.store);
            }
            if let Some(ws) = &self.workspace {
                let force = self.panels.take_dirty(id);
                match id {
                    HIERARCHY => {
                        self.sync_context_menu(&mut ui.store);
                        if self.preset_mode != Some(self.viewport.mode) {
                            self.preset_mode = Some(self.viewport.mode);
                            set_value(
                                &mut ui.store,
                                "nara.hierarchy.presets",
                                preset_items(
                                    self.viewport.mode == crate::viewport::ViewportMode::ThreeD,
                                ),
                            );
                        }
                        self.hierarchy_panel.sync(&mut ui.store, ws, force)
                    }
                    INSPECTOR => {
                        self.inspector_panel
                            .sync(&mut ui.store, ws, self.inspector_floating, force)
                    }
                    ASSETS => {
                        set_value(
                            &mut ui.store,
                            "nara.assets.commands",
                            extension_rows(ws, |item| {
                                ws.extensions
                                    .catalog()
                                    .asset_actions()
                                    .any(|a| a.id == item.id)
                            }),
                        );
                        self.assets_panel
                            .sync_mode(&mut ui.store, ws, force, self.viewport.mode);
                        self.assets_panel.poll_thumbnails(&mut ui.store, ws);
                        self.assets_panel.upload_thumbnails(gpu);
                    }
                    ANIMATION => {
                        let playing = self.inspector_panel.timeline_playing();
                        self.inspector_panel.sync_timeline(
                            &mut ui.store,
                            ws,
                            input.delta_seconds,
                            force,
                        );
                        graph_playing = commands::animation_graph::update(
                            ws,
                            &mut ui.store,
                            input.delta_seconds,
                            None,
                        );
                        if graph_playing {
                            self.panels.mark(ANIMATION);
                        }
                        if playing || force {
                            siblings.push(SCENE);
                        }
                    }
                    CONSOLE => {
                        if let Some(p) = ws.take_play_perf() {
                            self.console_panel.profiler.push(ProfilerFrameSample {
                                source: nara_editor_core::ProfilerSource::PlayProcess,
                                simulation_paused: p.paused,
                                evidence: p.frame(),
                                cpu_work_ms: p.cpu.value().map_or(f32::NAN, |x| *x as f32 / 1e6),
                                gpu_ms: p.gpu.value().map(|x| *x as f32 / 1e6),
                                gpu_timestamps_supported: !matches!(
                                    p.gpu,
                                    nara_telemetry::Measurement::Unavailable(_)
                                        | nara_telemetry::Measurement::Disabled
                                ),
                                present_interval_ms: p.interval.value().map(|x| *x as f32 / 1e6),
                                ..Default::default()
                            });
                        }

                        self.console_panel
                            .sync(&mut ui.store, ws, self.console_floating, force)
                    }
                    _ => {
                        if let Some(panel) = self.panels.surface_mut(id) {
                            if let Some(inspector) = &mut panel.inspector {
                                inspector.sync(&mut ui.store, ws, false, force);
                            } else {
                                dynamic::sync_extension_panel(panel, &mut ui.store, Some(ws));
                            }
                        }
                    }
                }
            }
        }
        let io_progress = id == STATUS_BAR
            && self.workspace.as_ref().is_some_and(|ws| {
                ws.job_progress()
                    .items
                    .iter()
                    .any(|item| item.lane == nara_editor_core::JobLane::IoBounded)
            });
        let redraw = if io_progress
            || graph_playing
            || (id == ANIMATION && self.inspector_panel.timeline_playing())
            || id == SCENE
                && (self.viewport.has_requested_frames()
                    || self.viewport.has_active_3d_flipbooks()
                    || self.viewport.flying()
                    || self.pending_dialog.is_some()
                    || self.verify.as_ref().is_some_and(|v| !v.finished()))
        {
            RedrawPolicy::Continuous
        } else {
            RedrawPolicy::OnDemand
        };

        FrameRequests::new(redraw, siblings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_confirmation_checks_both_rename_endpoints_and_trash() {
        use nara_editor_core::editor_ipc::{
            EditorControlClient, EditorControlEnvelope, EditorControlRequest, EditorControlResponse,
        };
        let (project, mut ws) = crate::workspace::fixture();
        let runtime = tempfile::tempdir().unwrap();
        ws.bind_control_at(runtime.path());
        std::thread::scope(|scope| {
            let client = scope.spawn(|| {
                EditorControlClient::connect(runtime.path(), project.path())
                    .unwrap()
                    .request(EditorControlEnvelope {
                        request_id: 1,
                        request: EditorControlRequest::AcquireAuthoringLease {
                            client_id: "cli".into(),
                            paths: vec!["assets/courier.png.meta".into()],
                            ttl_ms: 60000,
                        },
                    })
                    .unwrap()
                    .response
            });
            let start = Instant::now();
            while !client.is_finished() {
                assert!(start.elapsed().as_secs() < 10);
                ws.poll_background(false);
                std::thread::yield_now();
            }
            assert!(matches!(
                client.join().unwrap(),
                EditorControlResponse::AuthoringLeaseGranted { .. }
            ));
        });
        let mut panel = AssetsPanel::default();
        let mut store = DataStore::new();
        AssetsPanel::seed(&mut store);
        for (action, source, dest) in [
            ("rename", "courier.png", "other.png"),
            ("rename", "power-cell.png", "courier.png"),
            ("delete", "courier.png", ""),
        ] {
            ws.selected_asset = Some(nara_core::vfs::VfsPath::new(source).unwrap());
            panel.manage(&mut store, &mut ws, action);
            assert_eq!(get_str(&store, "nara.assets.operation"), Some(action));
            set_str(&mut store, "nara.assets.filename", dest);
            check_asset_confirmation(&mut panel, &mut ws, &mut store);
            assert_eq!(get_str(&store, "nara.assets.operation"), Some(""));
            panel.manage(&mut store, &mut ws, "confirm");
            assert!(ws.project.asset_directory().join(source).exists());
        }
    }

    use nara_render_core::gpu::GpuResidencySnapshot;

    #[test]
    fn vram_metric_uses_integer_megabytes_and_omits_missing_backend_data() {
        assert_eq!(format_vram_metric(None), None);
        assert_eq!(
            format_vram_metric(Some(GpuResidencySnapshot {
                active_bytes: 1024 * 1024 + 1023,
                reserved_bytes: 2 * 1024 * 1024 - 1
            })),
            Some("GPU 1 / 1 MB (resv)".to_owned())
        );
        assert_eq!(
            format_vram_metric(Some(GpuResidencySnapshot {
                active_bytes: 0,
                reserved_bytes: 0
            })),
            Some("GPU 0 / 0 MB (resv)".to_owned())
        );
        assert_eq!(
            format_vram_metric(Some(GpuResidencySnapshot {
                active_bytes: 142 * 1024 * 1024,
                reserved_bytes: 256 * 1024 * 1024,
            })),
            Some("GPU 142 / 256 MB (resv)".to_owned())
        );
    }
}
