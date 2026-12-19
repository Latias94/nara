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
    session::{
        ClipboardService, DockChromeTheme, HeaderActionId, HostEvent, HostEventProxy,
        HostedSurface, RedrawPolicy,
    },
};
use fret_render::UiSurface;
use fret_wgpu::{BackdropSource, FrameStats, PassTargetKey, UiRenderPass};
use nara_editor_core::{play::PlayControl, viewport::ToolMode};
use nara_project::workflow::ProjectTrust;
use nara_render_core::gpu::readback_rgba8;
use nara_render_host::encode_rgba8_png;

use crate::{
    blueprints::{find_key, mount_pane_surface},
    docking::{
        self, ANIMATION, ASSETS, CONSOLE, HEADER, HIERARCHY, INSPECTOR, OVERLAY, PaneItems, SCENE,
        STATUS_BAR,
    },
    inspector::InspectorPanel,
    panels::{
        assets::AssetsPanel, console::ConsolePanel, get_str, hierarchy::HierarchyPanel, list, obj,
        seed_shared, set_bool, set_i64, set_str, set_value,
    },
    verify::{SharedVerifyOutcome, VerifyConfig, VerifyDriver},
    viewport::{EditorViewport, create_shared_gpu},
    workspace::{JobStatus, OutlinerLensKind, Workspace},
};

pub const DEFAULT_WINDOW_SIZE: [u32; 2] = [1440, 900];

mod capture;
mod close;
mod commands;
mod desktop;
mod files;
mod frame;
mod input;
mod menu;
mod platform;
mod proposals;
pub use platform::platform_services;
#[cfg(test)]
mod tests;
pub(crate) use menu::editor_source;
use menu::*;

pub struct EditorSurfaces {
    pub scene: HostedSurface,
    pub header: HostedSurface,
    pub overlay: HostedSurface,
    pub status_bar: HostedSurface,
    pub hierarchy: HostedSurface,
    pub inspector: HostedSurface,
    pub assets: HostedSurface,
    pub console: HostedSurface,
    pub animation: HostedSurface,
}

impl EditorSurfaces {
    pub fn into_host(
        self,
        create: impl FnOnce(HostedSurface) -> anyhow::Result<fret_host::HostSession>,
    ) -> anyhow::Result<fret_host::HostSession> {
        let mut host = create(self.scene)?;
        for (id, surface) in [
            (HIERARCHY, self.hierarchy),
            (INSPECTOR, self.inspector),
            (ASSETS, self.assets),
            (CONSOLE, self.console),
            (ANIMATION, self.animation),
            (HEADER, self.header),
            (OVERLAY, self.overlay),
            (STATUS_BAR, self.status_bar),
        ] {
            anyhow::ensure!(
                host.add_tab(id, surface, fret_core::behaviors::KeepLifecycle::Keep),
                "Could not register editor surface {id:?}"
            );
        }
        Ok(host)
    }
}

// Outside the native menu group's 1-based range.
const HISTORY_MENU: u64 = 100;

const PANE_BIT_SCENE: u8 = 1 << 0;
const PANE_BIT_HIERARCHY: u8 = 1 << 1;
const PANE_BIT_INSPECTOR: u8 = 1 << 2;
const PANE_BIT_ASSETS: u8 = 1 << 3;
const PANE_BIT_CONSOLE: u8 = 1 << 4;
const PANE_BIT_ANIMATION: u8 = 1 << 5;
const PANE_BITS_ALL: u8 = PANE_BIT_SCENE
    | PANE_BIT_HIERARCHY
    | PANE_BIT_INSPECTOR
    | PANE_BIT_ASSETS
    | PANE_BIT_CONSOLE
    | PANE_BIT_ANIMATION;

fn pane_bit(id: SurfaceId) -> u8 {
    if id == SCENE {
        PANE_BIT_SCENE
    } else if id == HIERARCHY {
        PANE_BIT_HIERARCHY
    } else if id == INSPECTOR {
        PANE_BIT_INSPECTOR
    } else if id == ASSETS {
        PANE_BIT_ASSETS
    } else if id == ANIMATION {
        PANE_BIT_ANIMATION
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
    header_mount: MountedBlueprint,
    overlay_mount: MountedBlueprint,
    menu_x: f32,
    status_mount: MountedBlueprint,
    services: fret_host::services::PlatformServices,
    pending_dialog: Option<files::PendingDialog>,
    native_menu: platform::EditorMenu,
    open_menu: Option<u64>,
    history_stamp: Option<(
        nara_editor_core::DocumentStamp,
        crate::inspector::UndoTarget,
    )>,
    hierarchy_mount: MountedBlueprint,
    inspector_mount: MountedBlueprint,
    assets_mount: MountedBlueprint,
    console_mount: MountedBlueprint,
    animation_mount: MountedBlueprint,
    viewport_node: NodeId,
    pub dock_items: Option<PaneItems>,
    last_dock_surface: Option<SolvedSurface>,
    window_maximized: bool,
    inspector_floating: bool,
    rename_requested: bool,
    console_floating: bool,
    palette_open: bool,
    palette_index: nara_editor_core::actions::CommandPaletteIndex,
    /// Optional channel to the host for declarative commands.
    pub extension_commands:
        Option<std::sync::mpsc::Sender<nara_editor_core::EditorExtensionCommand>>,
    pending_close: Option<close::PendingClose>,
    file_dialog: Option<files::FileDialog>,
    proposal_review: Option<proposals::ProposalReview>,
    save_layout_on_snapshot: bool,
    proxy: Option<HostEventProxy>,
    trust_default: ProjectTrust,
    pub verify: Option<VerifyDriver>,
    dirty_panes: u8,
    force_panes: u8,
    header_menu: Option<MenuState>,
    overlay_menu: Option<MenuState>,
    palette_query: String,
    preset_mode: Option<crate::viewport::ViewportMode>,
    #[cfg(test)]
    menu_rebuilds: usize,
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
            viewport.detect_scene_mode(ws.session().preview_scene());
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

        let mut mount_chrome = |name| {
            let mut store = DataStore::new();
            seed_shared(&mut store, &proj_name, project_open, trusted);
            seed_scene_store(&mut store);
            mount_pane_surface(blueprint.clone(), name, store, text)
        };
        let (mut overlay, overlay_mount) = mount_chrome("OverlayPane")?;
        let (mut header, header_mount) = mount_chrome("EditorHeader")?;
        let (mut status_bar, status_mount) = mount_chrome("EditorStatusBar")?;

        // 1. Scene pane
        let mut scene_store = DataStore::new();
        seed_shared(&mut scene_store, &proj_name, project_open, trusted);
        seed_scene_store(&mut scene_store);
        let (mut scene, scene_mount) =
            mount_pane_surface(blueprint.clone(), "ScenePane", scene_store, text)?;
        let viewport_node = find_key(&scene, "viewport")?;
        let mut target = fret_core::input::DropTarget::default();
        target.accepts.push(fret_core::input::DragKindId(
            crate::panels::assets::ASSET_DRAG_KIND as u32,
        ));
        scene.tree.set_drop_target(viewport_node, Some(target));

        // 2. Hierarchy pane
        let mut hierarchy_store = DataStore::new();
        seed_shared(&mut hierarchy_store, &proj_name, project_open, trusted);
        HierarchyPanel::seed(&mut hierarchy_store);
        let (mut hierarchy, hierarchy_mount) =
            mount_pane_surface(blueprint.clone(), "HierarchyPane", hierarchy_store, text)?;

        // 3. Inspector pane
        let mut inspector_store = DataStore::new();
        seed_shared(&mut inspector_store, &proj_name, project_open, trusted);
        seed_overview(&mut inspector_store);
        InspectorPanel::seed(&mut inspector_store);
        let (mut inspector, inspector_mount) =
            mount_pane_surface(blueprint.clone(), "InspectorPane", inspector_store, text)?;

        // 4. Assets pane
        let mut assets_store = DataStore::new();
        seed_shared(&mut assets_store, &proj_name, project_open, trusted);
        AssetsPanel::seed(&mut assets_store);
        let (mut assets, assets_mount) =
            mount_pane_surface(blueprint.clone(), "AssetsPane", assets_store, text)?;
        assets.tree.set_drop_target(
            assets.root,
            Some(fret_core::input::DropTarget::new(
                fret_core::input::DragKindId::EXTERNAL_FILES,
            )),
        );

        // 5. Console pane
        let mut console_store = DataStore::new();
        seed_shared(&mut console_store, &proj_name, project_open, trusted);
        ConsolePanel::seed(&mut console_store);
        let (mut console, console_mount) =
            mount_pane_surface(blueprint.clone(), "ConsolePane", console_store, text)?;
        let mut timeline_store = DataStore::new();
        seed_shared(&mut timeline_store, &proj_name, project_open, trusted);
        InspectorPanel::seed_timeline(&mut timeline_store);
        let (mut animation, animation_mount) =
            mount_pane_surface(blueprint, "AnimationPane", timeline_store, text)?;

        let screen = UiSurface::ScreenOverlay {
            width: DEFAULT_WINDOW_SIZE[0] as f32,
            height: DEFAULT_WINDOW_SIZE[1] as f32,
            scale_factor: 1.0,
        };
        for surface in [
            &mut header,
            &mut overlay,
            &mut status_bar,
            &mut scene,
            &mut hierarchy,
            &mut inspector,
            &mut assets,
            &mut console,
            &mut animation,
        ] {
            register_shortcut_commands(surface);
            let _ = surface.layout(screen, text);
        }

        let mut hierarchy_panel = HierarchyPanel::default();
        let mut inspector_panel = InspectorPanel::default();
        let mut assets_panel = AssetsPanel::default();
        let mut console_panel = ConsolePanel::default();

        if let Some(ws) = &mut workspace {
            hierarchy_panel.sync(&mut hierarchy.store, ws, true);
            inspector_panel.sync(&mut inspector.store, ws, false, true);
            assets_panel.sync_mode(&mut assets.store, ws, true, viewport.mode);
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
            header_mount,
            overlay_mount,
            menu_x: 0.,
            status_mount,
            services: Default::default(),
            pending_dialog: None,
            native_menu: Default::default(),
            open_menu: None,
            history_stamp: None,
            scene_mount,
            hierarchy_mount,
            inspector_mount,
            assets_mount,
            console_mount,
            animation_mount,
            viewport_node,
            dock_items: None,
            last_dock_surface: None,
            window_maximized: false,
            inspector_floating: false,
            rename_requested: false,
            console_floating: false,
            palette_open: false,
            palette_index: Default::default(),
            extension_commands: None,
            pending_close: None,
            file_dialog: None,
            proposal_review: None,
            save_layout_on_snapshot: false,
            proxy: None,
            trust_default: trust,
            verify: verify.map(|(cfg, outcome)| VerifyDriver::new(cfg, outcome)),
            dirty_panes: PANE_BITS_ALL,
            force_panes: 0,
            header_menu: None,
            overlay_menu: None,
            palette_query: String::new(),
            preset_mode: None,
            #[cfg(test)]
            menu_rebuilds: 0,
            workbench_capture_done: false,
        };

        Ok((
            app,
            EditorSurfaces {
                header,
                overlay,
                status_bar,
                scene,
                hierarchy,
                inspector,
                assets,
                console,
                animation,
            },
        ))
    }

    /// Installs a bundle across the current project's open documents.
    pub fn register_extensions(
        &mut self,
        bundle: nara_editor_core::EditorExtensionBundle,
    ) -> anyhow::Result<()> {
        let ws = self
            .workspace
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Missing project"))?;
        let mut registry = ws.session().registry().clone();
        registry.register_extensions(bundle)?;
        for diagnostic in ws.documents.set_registry_all(registry)? {
            ws.warn(diagnostic.to_string());
        }
        self.dirty_panes = PANE_BITS_ALL;
        Ok(())
    }

    /// Opens an authored map for an explicit brush screenshot without editing the scene.
    pub fn prepare_tile_capture(&mut self, path: &str) -> anyhow::Result<()> {
        let ws = self
            .workspace
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Missing project"))?;
        anyhow::ensure!(
            ws.open_asset(&nara_core::vfs::VfsPath::new(path)?),
            "Cannot open scene {path}"
        );
        let entity = ws
            .session()
            .preview_scene()
            .entities
            .iter()
            .find(|row| {
                row.typed::<nara_scene::components::TilemapSource>()
                    .ok()
                    .flatten()
                    .is_some()
            })
            .ok_or_else(|| anyhow::anyhow!("No tilemap in {path}"))?
            .id;
        ws.select([entity]);
        self.viewport.tool = ToolMode::TileBrush;
        self.viewport.brush.active_tile = 1;
        self.viewport.capture_tile_hover = true;
        Ok(())
    }

    pub fn log_startup_warning(&mut self, message: String) {
        if let Some(ws) = &mut self.workspace {
            ws.warn(crate::panels::console::display_message(&message).into_owned());
        }
    }

    fn all_siblings() -> Vec<SurfaceId> {
        vec![
            SCENE, OVERLAY, HEADER, STATUS_BAR, HIERARCHY, INSPECTOR, ASSETS, CONSOLE, ANIMATION,
        ]
    }

    fn make_wake(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let proxy = self.proxy.clone()?;
        Some(Arc::new(move || {
            let _ = proxy.send_event(HostEvent::Commands(vec![HostCommand::Redraw(SCENE)]));
        }))
    }

    fn capture_workbench_composite_png(
        &mut self,
        panes: &mut EditorSurfaces,
        gpu: &mut SharedGpuContext,
        text: &mut TextLayoutCache,
        bottom: SurfaceId,
        path: &Path,
    ) -> anyhow::Result<()> {
        let list = capture::compose(self, panes, gpu, text, bottom, DEFAULT_WINDOW_SIZE)?;
        self.write_composite(&list, gpu, text, path, DEFAULT_WINDOW_SIZE)
    }

    fn write_composite(
        &self,
        list: &fret_render::DrawList,
        gpu: &mut SharedGpuContext,
        text: &TextLayoutCache,
        path: &Path,
        size: [u32; 2],
    ) -> anyhow::Result<()> {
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
        let mut encoder =
            nara_render_core::gpu::create_command_encoder(&gpu.device, "nara_editor_frame");
        // Native presentation schedules another frame when the atlas defers work.
        // An offscreen capture must settle that same queue before its single readback.
        for _ in 0..32 {
            gpu.renderer.prepare_with_resolver(
                &mut pass_state,
                &gpu.queue,
                list,
                target,
                render_surface,
                text,
            )?;
            if !pass_state.has_deferred_glyphs() {
                break;
            }
        }
        anyhow::ensure!(
            !pass_state.has_deferred_glyphs(),
            "Workbench glyphs did not settle"
        );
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
    fn install_platform_services(&mut self, services: fret_host::services::PlatformServices) {
        self.services.cancel_pending();
        self.pending_dialog = None;
        self.services = services;
        self.native_menu = Default::default();
    }

    fn flush_surface_mounts(
        &mut self,
        id: SurfaceId,
        runtime: &mut fret_base::UiSurfaceRuntime<'_>,
    ) -> Result<(), fret_data::BlueprintError> {
        if id == INSPECTOR
            && self.rename_requested
            && let Some(ws) = &self.workspace
        {
            self.inspector_panel
                .sync(runtime.frame.store, ws, self.inspector_floating, true);
        }
        runtime.flush_with_mount_deltas(self.frame_mounts(id), |_, _, _, _| {})?;
        if id == ASSETS {
            self.assets_panel
                .bind_thumbnails(runtime.frame.tree, self.assets_mount.root());
        }
        if id == INSPECTOR && self.rename_requested {
            let tree = &mut *runtime.frame.tree;
            let mut pending = vec![self.inspector_mount.root()];
            while let Some(node) = pending.pop() {
                if tree.key(node) == Some("inspector-entity-name") {
                    tree.set_focus(Some(node));
                    self.rename_requested = false;
                    break;
                }
                pending.extend_from_slice(tree.children(node));
            }
        }
        Ok(())
    }

    fn frame_mounts(&mut self, id: SurfaceId) -> impl Iterator<Item = &mut MountedBlueprint> {
        let mount = match id {
            OVERLAY => Some(&mut self.overlay_mount),
            HEADER => Some(&mut self.header_mount),
            STATUS_BAR => Some(&mut self.status_mount),
            SCENE => Some(&mut self.scene_mount),
            HIERARCHY => Some(&mut self.hierarchy_mount),
            INSPECTOR => Some(&mut self.inspector_mount),
            ASSETS => Some(&mut self.assets_mount),
            CONSOLE => Some(&mut self.console_mount),
            ANIMATION => Some(&mut self.animation_mount),
            _ => None,
        };
        mount.into_iter()
    }

    fn ready(&mut self, proxy: HostEventProxy) {
        // A completion must also wake a detached Assets pane when Scene is hidden.
        let thumbnails = proxy.clone();
        self.assets_panel.set_thumbnail_wake(Arc::new(move || {
            let _ = thumbnails.send_event(HostEvent::Commands(vec![HostCommand::Redraw(ASSETS)]));
        }));
        self.proxy = Some(proxy);
        if let Some(wake) = self.make_wake()
            && let Some(ws) = &mut self.workspace
        {
            ws.set_wake(wake);
        }
    }

    fn purge_gpu_resources(&mut self) {
        self.assets_panel.reset_textures();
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
        self.prepare_frame(id, ui, gpu, input, text)
    }

    fn on_actions(
        &mut self,
        id: SurfaceId,
        ui: &mut HostedSurface,
        event: Option<&InputEvent>,
        response: &mut InputResponse,
        clipboard: &mut ClipboardService,
        _text: &mut TextLayoutCache,
    ) -> Vec<HostCommand> {
        self.dispatch_input(id, ui, event, response, clipboard)
    }

    fn presented(
        &mut self,
        surface: SurfaceId,
        _window: HostWindowId,
        _stats: FrameStats,
    ) -> Vec<HostCommand> {
        if surface == SCENE {
            self.presented_viewport();
        }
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
        // A dock frame can be presented while a different pane has keyboard focus.
        if surface
            .layout()
            .all_panes()
            .any(|pane| pane.item == items.scene)
        {
            self.presented_viewport();
        }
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
        if id == SCENE
            && let Some(ws) = &self.workspace
        {
            return Some(
                ws.session()
                    .document()
                    .path()
                    .and_then(Path::file_name)
                    .and_then(|name| name.to_str())
                    .unwrap_or(&ws.active_tab().title),
            );
        }
        docking::ALL_PANES
            .iter()
            .find_map(|&(pane, _, title)| (pane == id).then_some(title))
    }

    fn dock_chrome_theme(&self) -> Option<DockChromeTheme> {
        let mut theme = docking::chrome_theme();
        if !self.scene_dirty() {
            theme.dirty_indicator = Some(fret_render::Color::TRANSPARENT);
        }
        Some(theme)
    }

    fn on_dock_header_action(&mut self, group: dockspace::NodeId, action: HeaderActionId) {
        let (Some(items), Some(surface)) = (self.dock_items, &self.last_dock_surface) else {
            return;
        };
        let Some(tabs) = surface.layout().all_tabs().find(|tabs| tabs.node == group) else {
            return;
        };
        let contains = |item| tabs.members.iter().any(|m| m.item == Some(item));
        let mut commands = Vec::new();
        match action {
            HeaderActionId::Pin if contains(items.inspector) => {
                let Some(ws) = &self.workspace else { return };
                if !self.inspector_panel.pinned && ws.session().selection().entities().is_empty() {
                    return;
                }
                self.inspector_panel.toggle_pin(ws.session());
                self.dirty_panes |= PANE_BIT_INSPECTOR;
                commands.push(HostCommand::Redraw(INSPECTOR));
            }
            HeaderActionId::Float => {
                let selected = tabs.selected.and_then(|key| key.item());
                if selected == Some(items.animation) {
                    commands.push(if docking::is_pane_floating(surface, items.animation) {
                        HostCommand::DockPane(ANIMATION)
                    } else {
                        HostCommand::FloatPane(ANIMATION)
                    });
                } else {
                    let command = if contains(items.console)
                        && (selected == Some(items.console) || !contains(items.inspector))
                    {
                        CMD_FLOAT_CONSOLE
                    } else if contains(items.inspector) {
                        CMD_FLOAT_INSPECTOR
                    } else {
                        return;
                    };
                    self.execute_command(command, &mut commands);
                }
            }
            _ => return,
        }
        if let Some(proxy) = &self.proxy {
            let _ = proxy.send_event(HostEvent::Commands(commands));
        }
    }

    fn surface_role(&self, id: SurfaceId) -> SurfaceRole {
        if id == SCENE {
            SurfaceRole::Document
        } else {
            SurfaceRole::Utility
        }
    }

    fn on_close(&mut self, plan: &ClosePlan, reason: CloseReason) -> CloseDecision {
        self.request_close(plan, reason)
    }
}

fn seed_overview(store: &mut DataStore) {
    set_str(store, "nara.scene.path", "Untitled");
    set_str(store, "nara.scene.counts", "");
    set_str(store, "nara.scene.mode", "2D");
    set_bool(store, "nara.scene.can_save", false);
}

pub(crate) fn seed_scene_store(store: &mut DataStore) {
    seed_overview(store);
    set_value(store, "nara.menu.x", UiValue::F64(0.));
    set_value(store, "nara.menu.active", UiValue::Null);
    set_bool(store, "nara.scene.can_undo", false);
    set_bool(store, "nara.scene.can_redo", false);
    set_bool(store, "nara.scene.dirty", false);
    set_str(store, "nara.scene.tile_index", "0");
    set_str(
        store,
        "nara.scene.tile_hint",
        "Select a Tilemap entity to paint",
    );
    set_bool(store, "nara.viewport.brushing", false);
    set_str(store, "nara.scene.tile_mode", "Paint");
    set_str(store, "nara.scene.space", "World");
    set_str(store, "nara.scene.projection", "Persp");
    set_bool(store, "nara.scene.snap", false);
    set_str(store, "nara.scene.snap_grid_step", "16");
    set_str(store, "nara.scene.snap_angle_deg", "15°");
    set_value(store, "nara.scene.history", list([]));
    set_value(
        store,
        "nara.scene.menus",
        menu_bar_items(None, &InspectorPanel::default(), false, false),
    );
    set_value(
        store,
        "nara.scene.tools",
        toolbar_items(None, &InspectorPanel::default(), true, true, false),
    );
    set_value(store, "nara.scene.active_tool", UiValue::U64(TOOL_MOVE));
    set_value(store, "nara.scene.tabs", list([]));
    set_bool(store, "nara.stage.active", false);
    set_str(store, "nara.stage.label", "");
    set_bool(store, "nara.stage.has_base", false);
    set_str(store, "nara.scene.shading", "Lit");
    set_bool(store, "nara.scene.can_shade", false);
    set_bool(store, "nara.window.macos", cfg!(target_os = "macos"));
    set_str(store, "nara.status.text", "Ready");
    set_str(store, "nara.status.source", "");
    set_str(store, "nara.status.metric", "0 selected");
    set_bool(store, "nara.palette.open", false);
    set_str(store, "nara.palette.query", "");
    set_value(
        store,
        "nara.palette.rows",
        palette_items(
            &mut Default::default(),
            "",
            None,
            &InspectorPanel::default(),
            false,
            false,
        ),
    );
    set_bool(store, "nara.close.open", false);
    set_str(store, "nara.close.title", "");
    set_str(store, "nara.close.detail", "");
    set_bool(store, "nara.close.has_drafts", false);
    set_bool(store, "nara.close.has_dirty", false);
    set_bool(store, "nara.close.has_untitled", false);
    set_bool(store, "nara.close.has_live", false);
    set_str(store, "nara.close.save_label", "Save & Close");
    files::seed_file_dialog(store);
    proposals::seed_proposal_review(store);
    set_bool(store, "nara.prefab.open", false);
    set_str(store, "nara.prefab.detail", "");
    set_bool(store, "nara.prefab.blocked", false);
}
