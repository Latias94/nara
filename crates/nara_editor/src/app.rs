use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use fret_core::{
    EditMode, EditPhase, InputEvent, InputResponse, KeyCode, Modifiers, NodeId, UiAction, UiValue,
    text::TextLayoutCache,
};
use fret_data::{DataStore, UiBlueprint, frame::SurfaceFrameInput, patch::MountedBlueprint};
use fret_dockspace::SolvedSurface;
use fret_host::{
    CloseDecision, ClosePlan, CloseReason, DeviceErrorState, FrameRequests, HostApp, HostCommand,
    HostWindowId, SharedGpuConfig, SharedGpuContext, SurfaceId, SurfaceRole,
    session::{ClipboardService, HostEvent, HostEventProxy, HostedSurface, RedrawPolicy},
};
use fret_render::UiSurface;
use fret_wgpu::{BackdropSource, FrameStats, PassTargetKey, UiRenderPass};
use nara_editor_core::{play::PlayControl, viewport::ToolMode};
use nara_project::workflow::ProjectTrust;
use nara_render_core::gpu::{encode_rgba8_png, readback_rgba8};

use crate::{
    blueprints::{find_key, mount_pane_surface},
    docking::{self, ASSETS, CONSOLE, HIERARCHY, INSPECTOR, PaneItems, SCENE},
    inspector::InspectorPanel,
    panels::{
        assets::AssetsPanel, console::ConsolePanel, get_str, hierarchy::HierarchyPanel, list, obj,
        seed_shared, set_bool, set_i64, set_str, set_value,
    },
    verify::{SharedVerifyOutcome, VerifyConfig, VerifyDriver},
    viewport::{EditorViewport, ViewportMode, create_shared_gpu},
    workspace::{JobStatus, OutlinerLensKind, Workspace},
};

pub const DEFAULT_WINDOW_SIZE: [u32; 2] = [1440, 900];

// Menu & Command Palette IDs
const CMD_SAVE: u64 = 1;
const CMD_UNDO: u64 = 2;
const CMD_REDO: u64 = 3;
const CMD_CREATE_ENTITY: u64 = 4;
const CMD_DELETE_SELECTION: u64 = 5;
const CMD_FRAME: u64 = 6;
const CMD_TOGGLE_GRID: u64 = 7;
const CMD_TOGGLE_COLLIDERS: u64 = 8;
const CMD_TOGGLE_MODE: u64 = 9;
const CMD_TRUST: u64 = 10;
const CMD_REFRESH_SCHEMA: u64 = 11;
const CMD_REFRESH_ASSETS: u64 = 12;
const CMD_PLAY: u64 = 13;
const CMD_PAUSE: u64 = 14;
const CMD_STEP: u64 = 15;
const CMD_STOP: u64 = 16;
const CMD_KEEP_LIVE: u64 = 17;
const CMD_FLOAT_INSPECTOR: u64 = 18;
const CMD_FLOAT_CONSOLE: u64 = 19;
const CMD_DOCK_ALL: u64 = 20;
const CMD_SAVE_LAYOUT: u64 = 21;
const CMD_QUIT: u64 = 22;

// Tool Strip IDs
const TOOL_SELECT: u64 = 101;
const TOOL_MOVE: u64 = 102;
const TOOL_ROTATE: u64 = 103;
const TOOL_SCALE: u64 = 104;
const TOOL_BRUSH: u64 = 105;
const TOOL_FRAME: u64 = 106;
const TOOL_GRID: u64 = 107;
const TOOL_COLLIDERS: u64 = 108;
const TOOL_MODE: u64 = 109;
const TOOL_UNDO: u64 = 110;
const TOOL_REDO: u64 = 111;
const TOOL_SAVE: u64 = 112;

pub struct EditorSurfaces {
    pub scene: HostedSurface,
    pub hierarchy: HostedSurface,
    pub inspector: HostedSurface,
    pub assets: HostedSurface,
    pub console: HostedSurface,
}

const PANE_BIT_SCENE: u8 = 1 << 0;
const PANE_BIT_HIERARCHY: u8 = 1 << 1;
const PANE_BIT_INSPECTOR: u8 = 1 << 2;
const PANE_BIT_ASSETS: u8 = 1 << 3;
const PANE_BIT_CONSOLE: u8 = 1 << 4;
const PANE_BITS_ALL: u8 =
    PANE_BIT_SCENE | PANE_BIT_HIERARCHY | PANE_BIT_INSPECTOR | PANE_BIT_ASSETS | PANE_BIT_CONSOLE;

fn pane_bit(id: SurfaceId) -> u8 {
    if id == SCENE {
        PANE_BIT_SCENE
    } else if id == HIERARCHY {
        PANE_BIT_HIERARCHY
    } else if id == INSPECTOR {
        PANE_BIT_INSPECTOR
    } else if id == ASSETS {
        PANE_BIT_ASSETS
    } else if id == CONSOLE {
        PANE_BIT_CONSOLE
    } else {
        0
    }
}

pub struct EditorApp {
    instance: wgpu::Instance,
    gpu_errors: Option<Arc<DeviceErrorState>>,
    workspace: Option<Workspace>,
    viewport: EditorViewport,
    hierarchy_panel: HierarchyPanel,
    inspector_panel: InspectorPanel,
    assets_panel: AssetsPanel,
    console_panel: ConsolePanel,
    scene_mount: MountedBlueprint,
    hierarchy_mount: MountedBlueprint,
    inspector_mount: MountedBlueprint,
    assets_mount: MountedBlueprint,
    console_mount: MountedBlueprint,
    viewport_node: NodeId,
    pub dock_items: Option<PaneItems>,
    last_dock_surface: Option<SolvedSurface>,
    inspector_floating: bool,
    console_floating: bool,
    palette_open: bool,
    pending_close: Option<ClosePlan>,
    save_layout_on_snapshot: bool,
    proxy: Option<HostEventProxy>,
    trust_default: ProjectTrust,
    pub verify: Option<VerifyDriver>,
    dirty_panes: u8,
    workbench_capture_done: bool,
}

impl EditorApp {
    pub fn build(
        blueprint: UiBlueprint,
        text: &mut TextLayoutCache,
        instance: wgpu::Instance,
        gpu_errors: Arc<DeviceErrorState>,
        project_dir: Option<&Path>,
        trust: ProjectTrust,
        verify: Option<(VerifyConfig, SharedVerifyOutcome)>,
    ) -> anyhow::Result<(Self, EditorSurfaces)> {
        let mut workspace = match project_dir {
            Some(dir) => Some(Workspace::open(dir, trust, None)?),
            None => None,
        };
        let mut viewport = EditorViewport::new()?;
        if let Some(ws) = &workspace {
            viewport.detect_scene_mode(ws.session().document().scene());
            viewport.sync_scene(
                ws.session().preview_scene(),
                ws.preview_assets(),
                ws.preview_revision(),
                ws.session().selection().entities(),
            );
        }

        let proj_name = workspace
            .as_ref()
            .map_or_else(|| "No Project".to_owned(), Workspace::project_name);
        let project_open = workspace.is_some();
        let trusted = workspace
            .as_ref()
            .map_or(trust == ProjectTrust::Trusted, |w| {
                w.trust == ProjectTrust::Trusted
            });

        // 1. Scene pane
        let mut scene_store = DataStore::new();
        seed_shared(&mut scene_store, &proj_name, project_open, trusted);
        seed_scene_store(&mut scene_store);
        let (mut scene, scene_mount) =
            mount_pane_surface(blueprint.clone(), "ScenePane", scene_store, text)?;
        let viewport_node = find_key(&scene, "viewport")?;

        // 2. Hierarchy pane
        let mut hierarchy_store = DataStore::new();
        seed_shared(&mut hierarchy_store, &proj_name, project_open, trusted);
        HierarchyPanel::seed(&mut hierarchy_store);
        let (mut hierarchy, hierarchy_mount) =
            mount_pane_surface(blueprint.clone(), "HierarchyPane", hierarchy_store, text)?;

        // 3. Inspector pane
        let mut inspector_store = DataStore::new();
        seed_shared(&mut inspector_store, &proj_name, project_open, trusted);
        InspectorPanel::seed(&mut inspector_store);
        let (mut inspector, inspector_mount) =
            mount_pane_surface(blueprint.clone(), "InspectorPane", inspector_store, text)?;

        // 4. Assets pane
        let mut assets_store = DataStore::new();
        seed_shared(&mut assets_store, &proj_name, project_open, trusted);
        AssetsPanel::seed(&mut assets_store);
        let (mut assets, assets_mount) =
            mount_pane_surface(blueprint.clone(), "AssetsPane", assets_store, text)?;

        // 5. Console pane
        let mut console_store = DataStore::new();
        seed_shared(&mut console_store, &proj_name, project_open, trusted);
        ConsolePanel::seed(&mut console_store);
        let (mut console, console_mount) =
            mount_pane_surface(blueprint, "ConsolePane", console_store, text)?;

        let screen = UiSurface::ScreenOverlay {
            width: DEFAULT_WINDOW_SIZE[0] as f32,
            height: DEFAULT_WINDOW_SIZE[1] as f32,
            scale_factor: 1.0,
        };
        for surface in [
            &mut scene,
            &mut hierarchy,
            &mut inspector,
            &mut assets,
            &mut console,
        ] {
            let _ = surface.layout(screen, text);
        }

        let mut hierarchy_panel = HierarchyPanel::default();
        let mut inspector_panel = InspectorPanel::default();
        let mut assets_panel = AssetsPanel::default();
        let mut console_panel = ConsolePanel::default();

        if let Some(ws) = &mut workspace {
            hierarchy_panel.sync(&mut hierarchy.store, ws, true);
            inspector_panel.sync(&mut inspector.store, ws, false, true);
            assets_panel.sync(&mut assets.store, ws, true);
            console_panel.sync(&mut console.store, ws, false, true);
        }

        let app = Self {
            instance,
            gpu_errors: Some(gpu_errors),
            workspace,
            viewport,
            hierarchy_panel,
            inspector_panel,
            assets_panel,
            console_panel,
            scene_mount,
            hierarchy_mount,
            inspector_mount,
            assets_mount,
            console_mount,
            viewport_node,
            dock_items: None,
            last_dock_surface: None,
            inspector_floating: false,
            console_floating: false,
            palette_open: false,
            pending_close: None,
            save_layout_on_snapshot: false,
            proxy: None,
            trust_default: trust,
            verify: verify.map(|(cfg, outcome)| VerifyDriver::new(cfg, outcome)),
            dirty_panes: PANE_BITS_ALL,
            workbench_capture_done: false,
        };

        Ok((
            app,
            EditorSurfaces {
                scene,
                hierarchy,
                inspector,
                assets,
                console,
            },
        ))
    }

    pub fn log_startup_warning(&mut self, message: String) {
        if let Some(ws) = &mut self.workspace {
            ws.warn(message);
        }
    }

    fn all_siblings() -> Vec<SurfaceId> {
        vec![SCENE, HIERARCHY, INSPECTOR, ASSETS, CONSOLE]
    }

    fn sync_shared_bindings(&self, store: &mut DataStore) {
        let Some(ws) = &self.workspace else {
            set_bool(store, "nara.project.open", false);
            set_str(store, "nara.project.name", "No Project");
            return;
        };
        let playing = ws.status.is_playing();
        set_bool(store, "nara.project.open", true);
        set_str(store, "nara.project.name", ws.project_name());
        set_bool(
            store,
            "nara.project.trusted",
            ws.trust == ProjectTrust::Trusted,
        );
        set_bool(store, "nara.play.active", playing);
        set_str(store, "nara.play.status_label", ws.status.label());
        set_bool(
            store,
            "nara.play.can_start",
            ws.status == JobStatus::Idle && ws.trust == ProjectTrust::Trusted,
        );
        set_bool(
            store,
            "nara.play.can_pause",
            matches!(ws.status, JobStatus::Running | JobStatus::Paused),
        );
        set_bool(store, "nara.play.can_step", ws.status == JobStatus::Paused);
        set_bool(store, "nara.play.can_stop", ws.status != JobStatus::Idle);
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

    fn sync_scene_pane(&mut self, store: &mut DataStore) {
        self.sync_shared_bindings(store);
        set_bool(store, "nara.palette.open", self.palette_open);
        let query = get_str(store, "nara.palette.query")
            .unwrap_or("")
            .trim()
            .to_lowercase();
        set_value(store, "nara.palette.rows", palette_items(&query));

        if let Some(ws) = &self.workspace {
            let tabs: Vec<_> = ws
                .tabs
                .iter()
                .enumerate()
                .map(|(idx, tab)| {
                    obj([
                        ("id", UiValue::U64(tab.id)),
                        ("title", tab.title.as_str().into()),
                        ("active", UiValue::Bool(idx == ws.active_tab)),
                        ("dirty", UiValue::Bool(tab.session.is_dirty())),
                    ])
                })
                .collect();
            set_value(store, "nara.scene.tabs", list(tabs));
            set_value(
                store,
                "nara.scene.tools",
                toolbar_items(
                    ws.session().can_undo(),
                    ws.session().can_redo(),
                    ws.session().is_dirty(),
                    self.viewport.show_grid,
                    self.viewport.show_colliders,
                    self.viewport.mode,
                ),
            );
            set_value(
                store,
                "nara.scene.active_tool",
                UiValue::U64(tool_to_id(self.viewport.tool)),
            );
            let badge = if ws.status.is_playing() {
                format!(
                    "PLAYING · {} · {}",
                    self.viewport.mode.label(),
                    ws.status.label()
                )
            } else {
                format!("{} · {:?}", self.viewport.mode.label(), self.viewport.tool)
            };
            set_str(store, "nara.scene.hud_badge", badge);
            set_str(
                store,
                "nara.scene.hud_camera",
                self.viewport.camera_summary(),
            );

            let status = if let Some(err) = &self.viewport.last_error {
                format!("Viewport error: {err}")
            } else {
                ws.delivery_summary()
            };
            set_str(store, "nara.status.text", status);
            let sel_len = ws.session().selection().entities().len();
            set_str(
                store,
                "nara.status.metric",
                format!(
                    "{sel_len} selected · {} sprites · Undo:{}",
                    self.viewport.stats().extraction.extracted_sprites,
                    if ws.session().can_undo() { "yes" } else { "no" }
                ),
            );
            set_value(
                store,
                "nara.status.frame",
                UiValue::F64(self.viewport.stats().rendered_frames as f64),
            );
        }

        // Close confirmation modal bindings
        let close_open = self.pending_close.is_some();
        set_bool(store, "nara.close.open", close_open);
        if close_open {
            let has_drafts = self.inspector_panel.has_drafts();
            let has_dirty = self
                .workspace
                .as_ref()
                .is_some_and(Workspace::has_dirty_documents);
            set_bool(store, "nara.close.has_drafts", has_drafts);
            set_bool(store, "nara.close.has_dirty", has_dirty);
            set_str(
                store,
                "nara.close.title",
                if has_drafts {
                    "Review Inspector drafts before closing?"
                } else {
                    "Save unsaved scene changes before closing?"
                },
            );
            set_str(
                store,
                "nara.close.detail",
                if has_drafts {
                    "You have uncommitted Inspector text edits. Review or discard them before exiting Nara Editor."
                } else {
                    "Save writes your current scene to disk. Discard closes Nara Editor without saving."
                },
            );
        }

        // Prefab Apply confirmation modal bindings
        let prefab_open = self.inspector_panel.pending_prefab_apply.is_some();
        set_bool(store, "nara.prefab.open", prefab_open);
        if let Some(edit) = &self.inspector_panel.pending_prefab_apply {
            set_bool(store, "nara.prefab.blocked", false);
            set_str(
                store,
                "nara.prefab.detail",
                format!(
                    "Write override for {} to the shared source prefab and clear the instance override? Scene Undo restores the local override.",
                    edit.address
                ),
            );
        }
    }

    fn execute_command(&mut self, cmd_id: u64, commands: &mut Vec<HostCommand>) -> bool {
        let mut changed = false;
        match cmd_id {
            CMD_SAVE | TOOL_SAVE => {
                if let Some(ws) = &mut self.workspace {
                    changed = ws.save();
                }
            }
            CMD_UNDO | TOOL_UNDO => {
                if let Some(ws) = &mut self.workspace {
                    changed = ws.undo();
                }
            }
            CMD_REDO | TOOL_REDO => {
                if let Some(ws) = &mut self.workspace {
                    changed = ws.redo();
                }
            }
            CMD_CREATE_ENTITY => {
                if let Some(ws) = &mut self.workspace {
                    let center = self.viewport.camera_2d.center().0;
                    changed = ws.create(center, None, None).is_some();
                }
            }
            CMD_DELETE_SELECTION => {
                if let Some(ws) = &mut self.workspace {
                    changed = ws.delete_selection();
                }
            }
            CMD_FRAME | TOOL_FRAME => {
                if let Some(ws) = &self.workspace {
                    self.viewport
                        .frame_selection(ws.session().selection().entities());
                    changed = true;
                }
            }
            CMD_TOGGLE_GRID | TOOL_GRID => {
                self.viewport.show_grid = !self.viewport.show_grid;
                self.viewport.mark_dirty();
                changed = true;
            }
            CMD_TOGGLE_COLLIDERS | TOOL_COLLIDERS => {
                self.viewport.show_colliders = !self.viewport.show_colliders;
                self.viewport.mark_dirty();
                changed = true;
            }
            CMD_TOGGLE_MODE | TOOL_MODE => {
                let next = match self.viewport.mode {
                    ViewportMode::TwoD => ViewportMode::ThreeD,
                    ViewportMode::ThreeD => ViewportMode::TwoD,
                };
                self.viewport.set_mode(next);
                changed = true;
            }
            CMD_TRUST => {
                if let Some(ws) = &mut self.workspace {
                    ws.trust_project();
                    changed = true;
                }
            }
            CMD_REFRESH_SCHEMA => {
                if let Some(ws) = &mut self.workspace {
                    ws.refresh_schema();
                    changed = true;
                }
            }
            CMD_REFRESH_ASSETS => {
                if let Some(ws) = &mut self.workspace {
                    ws.refresh_assets();
                    changed = true;
                }
            }
            CMD_PLAY => {
                if let Some(ws) = &mut self.workspace {
                    ws.play();
                    changed = true;
                }
            }
            CMD_PAUSE => {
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
            CMD_STEP => {
                if let Some(ws) = &mut self.workspace {
                    ws.control(PlayControl::Step);
                    changed = true;
                }
            }
            CMD_STOP => {
                if let Some(ws) = &mut self.workspace {
                    ws.stop();
                    changed = true;
                }
            }
            CMD_KEEP_LIVE => {
                if let Some(ws) = &mut self.workspace {
                    changed = ws.keep_live_all();
                }
            }
            CMD_FLOAT_INSPECTOR => {
                commands.push(if self.inspector_floating {
                    HostCommand::DockPane(INSPECTOR)
                } else {
                    HostCommand::FloatPane(INSPECTOR)
                });
                changed = true;
            }
            CMD_FLOAT_CONSOLE => {
                commands.push(if self.console_floating {
                    HostCommand::DockPane(CONSOLE)
                } else {
                    HostCommand::FloatPane(CONSOLE)
                });
                changed = true;
            }
            CMD_DOCK_ALL => {
                commands.push(HostCommand::DockPane(INSPECTOR));
                commands.push(HostCommand::DockPane(CONSOLE));
                commands.push(HostCommand::DockPane(HIERARCHY));
                commands.push(HostCommand::DockPane(ASSETS));
                changed = true;
            }
            CMD_SAVE_LAYOUT => {
                self.save_layout_on_snapshot = true;
                commands.push(HostCommand::SnapshotWorkspace);
            }
            CMD_QUIT => {
                commands.push(HostCommand::Exit);
            }
            TOOL_SELECT => {
                self.viewport.tool = ToolMode::Select;
                self.viewport.mark_dirty();
                changed = true;
            }
            TOOL_MOVE => {
                self.viewport.tool = ToolMode::Move;
                self.viewport.mark_dirty();
                changed = true;
            }
            TOOL_ROTATE => {
                self.viewport.tool = ToolMode::Rotate;
                self.viewport.mark_dirty();
                changed = true;
            }
            TOOL_SCALE => {
                self.viewport.tool = ToolMode::Scale;
                self.viewport.mark_dirty();
                changed = true;
            }
            TOOL_BRUSH => {
                self.viewport.tool = ToolMode::TileBrush;
                self.viewport.mark_dirty();
                changed = true;
            }
            _ => {}
        }
        changed
    }

    fn open_project_dir(&mut self, dir: &Path) -> bool {
        let wake = self.make_wake();
        match Workspace::open(dir, self.trust_default, wake) {
            Ok(ws) => {
                self.viewport
                    .detect_scene_mode(ws.session().document().scene());
                self.viewport.sync_scene(
                    ws.session().preview_scene(),
                    ws.preview_assets(),
                    ws.preview_revision(),
                    ws.session().selection().entities(),
                );
                self.workspace = Some(ws);
                self.dirty_panes = PANE_BITS_ALL;
                true
            }
            Err(error) => {
                eprintln!("Could not open project '{}': {error:#}", dir.display());
                false
            }
        }
    }

    fn make_wake(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let proxy = self.proxy.clone()?;
        Some(Arc::new(move || {
            let _ = proxy.send_event(HostEvent::Commands(vec![
                HostCommand::Redraw(SCENE),
                HostCommand::Redraw(CONSOLE),
            ]));
        }))
    }

    fn capture_scene_surface_png(
        &self,
        ui: &HostedSurface,
        gpu: &mut SharedGpuContext,
        text: &TextLayoutCache,
        path: &Path,
    ) -> anyhow::Result<()> {
        let size = ui.tree.bounds(ui.root).map_or(DEFAULT_WINDOW_SIZE, |r| {
            [r.width.max(1.0) as u32, r.height.max(1.0) as u32]
        });
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let target = PassTargetKey::new(format);
        let output = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Nara Editor Workbench Capture"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = output.create_view(&Default::default());
        let mut pass_state = gpu.renderer.create_pass_state();
        pass_state.set_glyph_display_transfer(fret_render::ColorTransfer::Srgb);
        let render_surface = UiSurface::ScreenOverlay {
            width: size[0] as f32,
            height: size[1] as f32,
            scale_factor: 1.0,
        };
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        gpu.renderer.prepare_with_resolver(
            &mut pass_state,
            &gpu.queue,
            ui.draw_list(),
            target,
            render_surface,
            text,
        )?;
        gpu.renderer.prepare_layers(
            &mut pass_state,
            &mut encoder,
            size,
            BackdropSource::Clear(wgpu::Color {
                r: 0.015,
                g: 0.018,
                b: 0.025,
                a: 1.0,
            }),
        )?;
        {
            let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Nara Editor Workbench Screenshot"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.015,
                            g: 0.018,
                            b: 0.025,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                ..Default::default()
            });
            let mut ui_pass = UiRenderPass::new(&mut render_pass, size);
            gpu.renderer.render_screen(&pass_state, &mut ui_pass)?;
        }
        gpu.queue.submit([encoder.finish()]);
        let ctx = self
            .viewport
            .gpu_context()
            .ok_or_else(|| anyhow::anyhow!("Missing viewport GpuContext for PNG readback"))?;
        let rgba = readback_rgba8(ctx, &output)?;
        let png = encode_rgba8_png(size[0], size[1], &rgba)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, png)?;
        Ok(())
    }
}

impl HostApp for EditorApp {
    fn frame_mounts(&mut self, id: SurfaceId) -> impl Iterator<Item = &mut MountedBlueprint> {
        let mount = match id {
            SCENE => Some(&mut self.scene_mount),
            HIERARCHY => Some(&mut self.hierarchy_mount),
            INSPECTOR => Some(&mut self.inspector_mount),
            ASSETS => Some(&mut self.assets_mount),
            CONSOLE => Some(&mut self.console_mount),
            _ => None,
        };
        mount.into_iter()
    }

    fn ready(&mut self, proxy: HostEventProxy) {
        self.proxy = Some(proxy);
        if let Some(wake) = self.make_wake()
            && let Some(ws) = &mut self.workspace
        {
            ws.set_wake(wake);
        }
    }

    fn purge_gpu_resources(&mut self) {
        self.viewport.purge_gpu_resources();
    }

    fn recover_shared_gpu(&mut self, _lost: &DeviceErrorState) -> Option<SharedGpuConfig> {
        match create_shared_gpu() {
            Ok((config, instance)) => {
                self.instance = instance;
                self.gpu_errors = Some(Arc::clone(&config.errors));
                Some(config)
            }
            Err(error) => {
                eprintln!("Nara Editor could not recover shared GPU: {error:#}");
                None
            }
        }
    }

    fn on_gpu_recovered(&mut self, _gpu: &mut SharedGpuContext) {
        self.viewport.on_gpu_recovered();
        self.dirty_panes = PANE_BITS_ALL;
    }

    fn before_frame(
        &mut self,
        id: SurfaceId,
        ui: &mut HostedSurface,
        gpu: &mut SharedGpuContext,
        _encoder: &mut wgpu::CommandEncoder,
        input: SurfaceFrameInput,
        text: &mut TextLayoutCache,
    ) -> FrameRequests {
        let mut siblings = Vec::new();
        let has_drafts = self.inspector_panel.has_drafts();
        if id == SCENE {
            if let Some(ws) = &mut self.workspace {
                if ws.poll_background(has_drafts) {
                    self.dirty_panes = PANE_BITS_ALL;
                    siblings = Self::all_siblings();
                }
                self.viewport.sync_scene(
                    ws.session().preview_scene(),
                    ws.preview_assets(),
                    ws.preview_revision(),
                    ws.session().selection().entities(),
                );
            }
            if ui
                .tree
                .bounds(ui.root)
                .is_none_or(|b| (b.width, b.height) != input.render_surface().logical_size())
            {
                let _ = ui.layout_with_app(SCENE, input, text, self);
            }
            if let Some(ws) = &self.workspace {
                let scale = input.render_surface().scale_factor();
                let rendered = self.viewport.render_if_needed(
                    &self.instance,
                    gpu,
                    &mut ui.tree,
                    self.viewport_node,
                    scale,
                    ws.session(),
                );
                if rendered {
                    siblings = Self::all_siblings();
                }
            }
            self.sync_scene_pane(&mut ui.store);

            // Capture full ScenePane workbench screenshot after layout + draw_list exists
            if !self.workbench_capture_done
                && let Some(path) = self
                    .verify
                    .as_mut()
                    .and_then(|v| v.want_workbench_screenshot.take())
            {
                let _ = ui.step_with_app(SCENE, input, text, self);
                if let Err(error) = self.capture_scene_surface_png(ui, gpu, text, &path) {
                    eprintln!("Workbench screenshot failed: {error:#}");
                }
                self.workbench_capture_done = true;
            }

            // Advance automated verification driver if enabled
            if let (Some(verify), Some(ws)) = (&mut self.verify, &mut self.workspace) {
                let mut verify_cmds = Vec::new();
                let mutated = verify.tick(
                    ws,
                    &mut self.viewport,
                    self.dock_items,
                    self.last_dock_surface.as_ref(),
                    self.gpu_errors.as_ref(),
                    &mut verify_cmds,
                );
                if mutated {
                    self.dirty_panes = PANE_BITS_ALL;
                    siblings = Self::all_siblings();
                }
                if !verify_cmds.is_empty()
                    && let Some(proxy) = &self.proxy
                {
                    let _ = proxy.send_event(HostEvent::Commands(verify_cmds));
                }
            }
            self.dirty_panes &= !PANE_BIT_SCENE;
        } else if let Some(ws) = &self.workspace {
            let bit = pane_bit(id);
            let force = (self.dirty_panes & bit) != 0;
            self.dirty_panes &= !bit;
            self.sync_shared_bindings(&mut ui.store);
            match id {
                HIERARCHY => self.hierarchy_panel.sync(&mut ui.store, ws, force),
                INSPECTOR => {
                    self.inspector_panel
                        .sync(&mut ui.store, ws, self.inspector_floating, force)
                }
                ASSETS => self.assets_panel.sync(&mut ui.store, ws, force),
                CONSOLE => self
                    .console_panel
                    .sync(&mut ui.store, ws, self.console_floating, force),
                _ => {}
            }
        }

        let redraw = if id == SCENE
            && (self.viewport.has_requested_frames()
                || self.verify.as_ref().is_some_and(|v| !v.finished()))
        {
            RedrawPolicy::Continuous
        } else {
            RedrawPolicy::OnDemand
        };

        FrameRequests { redraw, siblings }
    }

    fn on_actions(
        &mut self,
        id: SurfaceId,
        ui: &mut HostedSurface,
        event: Option<&InputEvent>,
        response: &mut InputResponse,
        _clipboard: &mut ClipboardService,
        _text: &mut TextLayoutCache,
    ) -> Vec<HostCommand> {
        let mut commands = Vec::new();
        let mut mutated = false;

        // Escape cancels pending Inspector drafts when focused on Inspector
        if id == INSPECTOR
            && matches!(event, Some(InputEvent::KeyDown { stroke, .. }) if stroke.key == KeyCode::Escape)
            && self.inspector_panel.cancel_drafts(&mut ui.store)
        {
            mutated = true;
            response.consumed = true;
        }

        // Delete key removes current selection in Scene or Hierarchy when not consumed by text input
        if (id == SCENE || id == HIERARCHY)
            && !response.consumed
            && matches!(
                event,
                Some(InputEvent::KeyDown { stroke, .. })
                    if stroke.key == KeyCode::Delete && stroke.modifiers == Modifiers::default()
            )
            && let Some(ws) = &mut self.workspace
            && ws.delete_selection()
        {
            mutated = true;
            response.consumed = true;
        }

        // Route viewport pointer & keyboard interaction when ScenePane is active
        if id == SCENE
            && let Some(event) = event
            && let Some(ws) = &mut self.workspace
        {
            let (vp_changed, new_sel) = self.viewport.handle_input(
                &mut ui.tree,
                self.viewport_node,
                event,
                response,
                ws.session_mut(),
            );
            if let Some(sel) = new_sel {
                ws.select(sel);
            }
            if vp_changed {
                mutated = true;
            }
        }

        for published in ui.take_published_actions() {
            let action = published.action;
            let edit_key = ui.controls.edit_key_for_action(&action);
            match &action {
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
                    match name.as_str() {
                        "nara.menu.command" | "nara.toolbar.command" => {
                            if let Some(key) = payload.as_ref().and_then(UiValue::as_u64) {
                                mutated |= self.execute_command(key, &mut commands);
                            }
                        }
                        "nara.palette.open" => {
                            self.palette_open = true;
                            mutated = true;
                        }
                        "nara.palette.close" => {
                            self.palette_open = false;
                            mutated = true;
                        }
                        "nara.palette.select" => {
                            self.palette_open = false;
                            if let Some(key) = payload.as_ref().and_then(UiValue::as_u64) {
                                mutated |= self.execute_command(key, &mut commands);
                            }
                        }
                        "nara.palette.submit" => {
                            self.palette_open = false;
                            mutated = true;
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
                                mutated |= self.inspector_panel.keep_live_row(row_id, ws);
                            }
                        }
                        "nara.live.post_play" => {
                            if let (Some(choice), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                match choice {
                                    "keep_all" => mutated |= ws.keep_live_all(),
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
                            ) && ws.switch_tab(tab_id)
                            {
                                self.viewport
                                    .detect_scene_mode(ws.session().document().scene());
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
                            if let (Some(choice), Some(plan)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                self.pending_close.take(),
                            ) {
                                let decision = match choice {
                                    "save" => {
                                        if self.workspace.as_mut().is_some_and(Workspace::save) {
                                            CloseDecision::Allow
                                        } else {
                                            CloseDecision::Cancel
                                        }
                                    }
                                    "discard" => CloseDecision::Allow,
                                    "review_drafts" => {
                                        commands.push(HostCommand::Show(INSPECTOR));
                                        CloseDecision::Cancel
                                    }
                                    _ => CloseDecision::Cancel,
                                };
                                if let Some(proxy) = &self.proxy {
                                    let _ = proxy
                                        .send_event(HostEvent::ResolveClose { plan, decision });
                                }
                                mutated = true;
                            }
                        }
                        "nara.prefab.confirm_apply" => {
                            let choice = payload.as_ref().and_then(UiValue::as_str);
                            if let Some(edit) = self.inspector_panel.pending_prefab_apply.take()
                                && choice == Some("apply")
                                && let Some(ws) = &mut self.workspace
                            {
                                let _ = ws.apply_to_prefab(&edit);
                            }
                            mutated = true;
                        }
                        "nara.hierarchy.select" => {
                            if let (Some(row_key), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_u64),
                                &mut self.workspace,
                            ) && let Some(entity) = self.hierarchy_panel.entity_for_row(row_key)
                            {
                                let mods = ui.tree.input_modifiers();
                                if mods.shift {
                                    let anchor =
                                        ws.session().selection().entities().first().copied();
                                    let range =
                                        self.hierarchy_panel.range_selection(anchor, entity);
                                    mutated |= ws.select(range);
                                } else if mods.primary() {
                                    mutated |= ws.toggle_select(entity);
                                } else {
                                    mutated |= ws.select([entity]);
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
                        "nara.hierarchy.delete" => {
                            mutated |= self.execute_command(CMD_DELETE_SELECTION, &mut commands);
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
                        "nara.inspector.nudge_dec" => {
                            if let (Some(row_id), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                mutated |= self.inspector_panel.nudge_number(row_id, -1.0, ws);
                            }
                        }
                        "nara.inspector.nudge_inc" => {
                            if let (Some(row_id), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                mutated |= self.inspector_panel.nudge_number(row_id, 1.0, ws);
                            }
                        }
                        "nara.inspector.cycle_option" => {
                            if let (Some(row_id), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                mutated |= self.inspector_panel.cycle_enum(row_id, ws);
                            }
                        }
                        "nara.inspector.assign_asset" => {
                            if let (Some(row_id), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_str),
                                &mut self.workspace,
                            ) {
                                mutated |= self.inspector_panel.assign_selected_asset(row_id, ws);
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
                                && self.inspector_panel.request_apply_prefab(row_id).is_some()
                            {
                                commands.push(HostCommand::Show(SCENE));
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
                            ) {
                                mutated |= self.inspector_panel.add_component(comp, ws);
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
                            mutated |= self.inspector_panel.cancel_drafts(&mut ui.store);
                        }
                        "nara.inspector.float_toggle" => {
                            mutated |= self.execute_command(CMD_FLOAT_INSPECTOR, &mut commands);
                        }
                        "nara.inspector.pin_toggle" => {
                            if let Some(ws) = &self.workspace {
                                self.inspector_panel.toggle_pin(ws.session());
                                mutated = true;
                            }
                        }
                        "nara.assets.select" => {
                            if let (Some(key), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_u64),
                                &mut self.workspace,
                            ) && let Some(path) = self.assets_panel.path_for_key(key).cloned()
                            {
                                ws.selected_asset = Some(path);
                                mutated = true;
                            }
                        }
                        "nara.assets.open" => {
                            if let (Some(key), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_u64),
                                &mut self.workspace,
                            ) && let Some(path) = self.assets_panel.path_for_key(key).cloned()
                                && ws.open_asset(&path)
                            {
                                self.viewport
                                    .detect_scene_mode(ws.session().document().scene());
                                mutated = true;
                            }
                        }
                        "nara.assets.place" => {
                            if let (Some(key), Some(ws)) = (
                                payload.as_ref().and_then(UiValue::as_u64),
                                &mut self.workspace,
                            ) && let Some(path) = self.assets_panel.path_for_key(key).cloned()
                            {
                                let center = self.viewport.camera_2d.center().0;
                                mutated |= ws.create(center, Some(path), None).is_some();
                            }
                        }
                        "nara.assets.refresh" => {
                            mutated |= self.execute_command(CMD_REFRESH_ASSETS, &mut commands);
                        }
                        "nara.assets.folder" => {
                            if let Some(idx) = payload.as_ref().and_then(UiValue::as_u64) {
                                self.assets_panel.set_folder_by_index(idx);
                                mutated = true;
                            }
                        }
                        "nara.console.clear" => {
                            if let Some(ws) = &mut self.workspace {
                                ws.console.clear();
                                mutated = true;
                            }
                        }
                        "nara.console.float_toggle" => {
                            mutated |= self.execute_command(CMD_FLOAT_CONSOLE, &mut commands);
                        }
                        _ => {}
                    }
                }
                UiAction::SetPath {
                    path,
                    phase: EditPhase::Commit,
                    mode,
                    channel: None,
                    ..
                } => {
                    let value = match mode {
                        EditMode::Absolute(value) => Some(value.clone()),
                        EditMode::RelativeDelta(_) | EditMode::ScaleRatio(_) => ui
                            .store
                            .public_value(*path)
                            .and_then(|cur| mode.apply_to(cur)),
                    };
                    if let Some(value) = value {
                        let path_name = ui.store.resolve_path(*path).map(ToOwned::to_owned);
                        let _ = ui.store.set(*path, value.clone());
                        if let (Some(key), Some(revision)) = (edit_key, ui.store.revision(*path)) {
                            ui.controls.acknowledge_write(
                                &mut ui.tree,
                                &mut ui.store,
                                key,
                                fret_base::WriteOutcome::Accepted {
                                    canonical: value.clone(),
                                    revision,
                                },
                            );
                        }
                        if id == INSPECTOR
                            && let Some(ref name) = path_name
                            && let Some(rest) = name.strip_prefix("nara.inspector.rows[")
                            && let Some(idx_str) = rest.strip_suffix("].value_text")
                            && let Ok(row_idx) = idx_str.parse::<usize>()
                            && let Some(text) = value.as_str()
                            && let Some(ws) = &mut self.workspace
                        {
                            mutated |= self.inspector_panel.commit_row_text(
                                &mut ui.store,
                                row_idx,
                                text.to_owned(),
                                ws,
                            );
                        } else if id == INSPECTOR
                            && path_name.as_deref() == Some("nara.inspector.entity_name")
                            && let Some(ws) = &mut self.workspace
                        {
                            mutated |= self.inspector_panel.commit_entity_name(&mut ui.store, ws);
                        } else {
                            mutated = true;
                        }
                    }
                }
                _ => {}
            }
        }

        if mutated {
            self.dirty_panes = PANE_BITS_ALL;
            for pane in Self::all_siblings() {
                commands.push(HostCommand::Redraw(pane));
            }
        }
        commands
    }

    fn presented(
        &mut self,
        _surface: SurfaceId,
        _window: HostWindowId,
        _stats: FrameStats,
    ) -> Vec<HostCommand> {
        Vec::new()
    }

    fn dock_presented(&mut self, window: HostWindowId, surface: &SolvedSurface) {
        if window != HostWindowId::PRIMARY || surface.surface() != docking::DOCK_SURFACE {
            return;
        }
        self.last_dock_surface = Some(surface.clone());
        let Some(items) = self.dock_items else {
            return;
        };
        let mut commands = Vec::new();
        let next_inspector = docking::is_pane_floating(surface, items.inspector);
        if std::mem::replace(&mut self.inspector_floating, next_inspector) != next_inspector {
            self.dirty_panes |= PANE_BIT_INSPECTOR;
            commands.push(HostCommand::Redraw(INSPECTOR));
        }
        let next_console = docking::is_pane_floating(surface, items.console);
        if std::mem::replace(&mut self.console_floating, next_console) != next_console {
            self.dirty_panes |= PANE_BIT_CONSOLE;
            commands.push(HostCommand::Redraw(CONSOLE));
        }
        if !commands.is_empty()
            && let Some(proxy) = &self.proxy
        {
            let _ = proxy.send_event(HostEvent::Commands(commands));
        }
    }

    fn workspace_snapshot(&mut self, json: Vec<u8>) {
        if let Some(verify) = &mut self.verify {
            verify.pending_snapshot_json = Some(json.clone());
        }
        if self.save_layout_on_snapshot {
            self.save_layout_on_snapshot = false;
            if let Some(ws) = &mut self.workspace {
                let path = docking::layout_path(ws.project.directory());
                match docking::save_layout_bytes(&path, &json) {
                    Ok(()) => ws.info("Editor layout saved"),
                    Err(error) => ws.warn(format!("Could not save editor layout: {error:#}")),
                }
            }
        }
    }

    fn pane_title(&self, id: SurfaceId) -> Option<&str> {
        let dirty = self
            .workspace
            .as_ref()
            .is_some_and(Workspace::has_dirty_documents);
        docking::pane_title(id, dirty)
    }

    fn surface_role(&self, id: SurfaceId) -> SurfaceRole {
        if id == SCENE {
            SurfaceRole::Document
        } else {
            SurfaceRole::Utility
        }
    }

    fn on_close(&mut self, plan: &ClosePlan, reason: CloseReason) -> CloseDecision {
        // Automated verification exits cleanly without interactive confirmation prompts.
        if self.verify.is_some() {
            return CloseDecision::Allow;
        }
        // Keep core editor panes open during ordinary tab close clicks.
        if reason != CloseReason::SessionExit {
            if let Some(ws) = &mut self.workspace {
                ws.warn("Editor panes stay open. Drag a floating pane back or use Dock.");
            }
            return CloseDecision::Cancel;
        }
        let dirty = self
            .workspace
            .as_ref()
            .is_some_and(Workspace::has_dirty_documents);
        if dirty || self.inspector_panel.has_drafts() {
            if self.pending_close.is_some() {
                return CloseDecision::Defer;
            }
            self.pending_close = Some(plan.clone());
            self.dirty_panes |= PANE_BIT_SCENE;
            if let Some(proxy) = &self.proxy {
                let _ = proxy.send_event(HostEvent::Commands(vec![
                    HostCommand::Show(SCENE),
                    HostCommand::Redraw(SCENE),
                ]));
            }
            return CloseDecision::Defer;
        }
        CloseDecision::Allow
    }
}

pub(crate) fn seed_scene_store(store: &mut DataStore) {
    set_value(store, "nara.scene.menus", menu_bar_items());
    set_value(
        store,
        "nara.scene.tools",
        toolbar_items(false, false, false, true, true, ViewportMode::TwoD),
    );
    set_value(store, "nara.scene.active_tool", UiValue::U64(TOOL_MOVE));
    set_value(store, "nara.scene.tabs", list([]));
    set_str(store, "nara.scene.hud_badge", "2D · Move");
    set_str(store, "nara.scene.hud_camera", "");
    set_str(store, "nara.status.text", "Ready");
    set_str(store, "nara.status.metric", "0 selected");
    set_value(store, "nara.status.frame", UiValue::F64(0.0));
    set_bool(store, "nara.palette.open", false);
    set_str(store, "nara.palette.query", "");
    set_value(store, "nara.palette.rows", palette_items(""));
    set_bool(store, "nara.close.open", false);
    set_str(store, "nara.close.title", "");
    set_str(store, "nara.close.detail", "");
    set_bool(store, "nara.close.has_drafts", false);
    set_bool(store, "nara.close.has_dirty", false);
    set_bool(store, "nara.prefab.open", false);
    set_str(store, "nara.prefab.detail", "");
    set_bool(store, "nara.prefab.blocked", false);
}

fn tool_to_id(tool: ToolMode) -> u64 {
    match tool {
        ToolMode::Select => TOOL_SELECT,
        ToolMode::Move => TOOL_MOVE,
        ToolMode::Rotate => TOOL_ROTATE,
        ToolMode::Scale => TOOL_SCALE,
        ToolMode::TileBrush => TOOL_BRUSH,
    }
}

fn menu_entry(id: u64, label: &str, shortcut: Option<&str>) -> UiValue {
    obj([
        ("id", UiValue::U64(id)),
        ("label", label.into()),
        ("icon", UiValue::Null),
        ("shortcut", shortcut.map_or(UiValue::Null, Into::into)),
        ("disabled", UiValue::Bool(false)),
        ("separator", UiValue::Bool(false)),
        ("destructive", UiValue::Bool(false)),
        ("kind", UiValue::U64(0)), // MenuEntryKind::Command
        ("group", "".into()),
        ("checked", UiValue::Null),
        ("default_checked", UiValue::Bool(false)),
        ("close_on_select", UiValue::Null),
        ("items", list([])),
    ])
}

fn menu_item(id: u64, label: &str, entries: Vec<UiValue>) -> UiValue {
    obj([
        ("id", UiValue::U64(id)),
        ("label", label.into()),
        ("icon", UiValue::Null),
        ("shortcut", UiValue::Null),
        ("disabled", UiValue::Bool(false)),
        ("close_on_select", UiValue::Null),
        ("items", list(entries)),
    ])
}

fn menu_bar_items() -> UiValue {
    list([
        menu_item(
            1,
            "File",
            vec![
                menu_entry(CMD_SAVE, "Save Scene", Some("Ctrl+S")),
                menu_entry(CMD_SAVE_LAYOUT, "Save Editor Layout", None),
                menu_entry(CMD_QUIT, "Quit Nara Editor", None),
            ],
        ),
        menu_item(
            2,
            "Edit",
            vec![
                menu_entry(CMD_UNDO, "Undo", Some("Ctrl+Z")),
                menu_entry(CMD_REDO, "Redo", Some("Ctrl+Shift+Z")),
                menu_entry(CMD_CREATE_ENTITY, "Create Entity", None),
                menu_entry(CMD_DELETE_SELECTION, "Delete Selection", Some("Del")),
            ],
        ),
        menu_item(
            3,
            "View",
            vec![
                menu_entry(CMD_FRAME, "Frame Selection", Some("F")),
                menu_entry(CMD_TOGGLE_MODE, "Toggle 2D / 3D Mode", None),
                menu_entry(CMD_TOGGLE_GRID, "Toggle Grid", None),
                menu_entry(CMD_TOGGLE_COLLIDERS, "Toggle Colliders", None),
                menu_entry(CMD_FLOAT_INSPECTOR, "Float / Dock Inspector", None),
                menu_entry(CMD_FLOAT_CONSOLE, "Float / Dock Console", None),
                menu_entry(CMD_DOCK_ALL, "Dock All Panes", None),
            ],
        ),
        menu_item(
            4,
            "Project",
            vec![
                menu_entry(CMD_TRUST, "Trust Project", None),
                menu_entry(CMD_REFRESH_SCHEMA, "Refresh Schema", None),
                menu_entry(CMD_REFRESH_ASSETS, "Refresh Assets", None),
                menu_entry(CMD_PLAY, "Play Scene", None),
                menu_entry(CMD_KEEP_LIVE, "Keep Live Changes", Some("K")),
            ],
        ),
    ])
}

fn tool_item(
    id: u64,
    label: &str,
    shortcut: Option<&str>,
    checked: Option<bool>,
    disabled: bool,
) -> UiValue {
    obj([
        ("id", UiValue::U64(id)),
        ("label", label.into()),
        ("icon", UiValue::Null),
        ("shortcut", shortcut.map_or(UiValue::Null, Into::into)),
        ("checked", checked.map_or(UiValue::Null, UiValue::Bool)),
        ("disabled", UiValue::Bool(disabled)),
    ])
}

fn toolbar_items(
    can_undo: bool,
    can_redo: bool,
    dirty: bool,
    grid: bool,
    colliders: bool,
    mode: ViewportMode,
) -> UiValue {
    list([
        tool_item(TOOL_SELECT, "Select", Some("Q"), None, false),
        tool_item(TOOL_MOVE, "Move", Some("W"), None, false),
        tool_item(TOOL_ROTATE, "Rotate", Some("E"), None, false),
        tool_item(TOOL_SCALE, "Scale", Some("R"), None, false),
        tool_item(TOOL_BRUSH, "Brush", Some("B"), None, false),
        tool_item(TOOL_FRAME, "Frame", Some("F"), None, false),
        tool_item(TOOL_MODE, mode.label(), None, None, false),
        tool_item(TOOL_GRID, "Grid", None, Some(grid), false),
        tool_item(TOOL_COLLIDERS, "Colliders", None, Some(colliders), false),
        tool_item(TOOL_UNDO, "Undo", None, None, !can_undo),
        tool_item(TOOL_REDO, "Redo", None, None, !can_redo),
        tool_item(
            TOOL_SAVE,
            if dirty { "Save *" } else { "Save" },
            None,
            None,
            false,
        ),
    ])
}

fn palette_items(query: &str) -> UiValue {
    let all = [
        (CMD_SAVE, "File: Save Scene", Some("Ctrl+S")),
        (CMD_UNDO, "Edit: Undo", Some("Ctrl+Z")),
        (CMD_REDO, "Edit: Redo", Some("Ctrl+Shift+Z")),
        (CMD_CREATE_ENTITY, "Scene: Create Entity", None),
        (CMD_DELETE_SELECTION, "Scene: Delete Selection", Some("Del")),
        (CMD_FRAME, "Viewport: Frame Selection", Some("F")),
        (CMD_TOGGLE_MODE, "Viewport: Toggle 2D / 3D", None),
        (CMD_TOGGLE_GRID, "Viewport: Toggle Grid", None),
        (CMD_TOGGLE_COLLIDERS, "Viewport: Toggle Colliders", None),
        (CMD_TRUST, "Project: Trust Project", None),
        (CMD_REFRESH_SCHEMA, "Project: Refresh Schema", None),
        (CMD_REFRESH_ASSETS, "Project: Refresh Assets", None),
        (CMD_PLAY, "Play: Start Supervised Play", None),
        (CMD_STOP, "Play: Stop", None),
        (CMD_KEEP_LIVE, "Play: Keep Live Changes", Some("K")),
        (CMD_FLOAT_INSPECTOR, "Layout: Float / Dock Inspector", None),
        (CMD_FLOAT_CONSOLE, "Layout: Float / Dock Console", None),
        (CMD_DOCK_ALL, "Layout: Dock All Panes", None),
        (CMD_SAVE_LAYOUT, "Layout: Save Editor Layout", None),
    ];
    let rows = all
        .into_iter()
        .filter(|(_, label, _)| query.is_empty() || label.to_lowercase().contains(query))
        .map(|(id, label, shortcut)| {
            obj([
                ("id", UiValue::U64(id)),
                ("label", label.into()),
                ("disabled", UiValue::Bool(false)),
                ("shortcut", shortcut.map_or(UiValue::Null, Into::into)),
            ])
        });
    list(rows)
}
