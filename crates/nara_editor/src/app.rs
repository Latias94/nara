use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use fret_core::{
    EditMode, EditPhase, InputEvent, InputResponse, KeyCode, Modifiers, NodeId, UiAction, UiValue,
    text::TextLayoutCache,
};
use fret_data::{
    DataStore, frame::SurfaceFrameInput, patch::CompiledModule, runtime::MountedBundle,
};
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
use nara_editor_core::play::PlayControl;
use nara_editor_core::viewport::ToolMode;
use nara_project::workflow::ProjectTrust;
use nara_render_core::gpu::readback_rgba8;
use nara_render_host::encode_rgba8_png;

use crate::{
    blueprints::{find_key, mount_pane_surface},
    docking::{
        self, ANIMATION, ASSETS, CONSOLE, DockBindings, HEADER, HIERARCHY, INSPECTOR, OVERLAY,
        SCENE, STATUS_BAR,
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
mod dynamic;
mod files;
mod frame;
mod input;
mod menu;
mod platform;
mod proposals;
mod readiness;
pub use crate::package::actions::Command;
pub use platform::platform_services;
#[cfg(test)]
mod tests;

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

pub struct EditorApp {
    instance: wgpu::Instance,
    gpu_errors: Option<Arc<DeviceErrorState>>,
    workspace: Option<Workspace>,
    retirements: crate::workspace::jobs::RetirementTracker,
    viewport: EditorViewport,
    readiness: Option<readiness::SceneChecks>,
    hierarchy_panel: HierarchyPanel,
    inspector_panel: InspectorPanel,
    assets_panel: AssetsPanel,
    console_panel: ConsolePanel,
    header_mount: MountedBundle,
    overlay_mount: MountedBundle,
    menu_x: f32,
    context_open: bool,
    blurred_pane: Option<SurfaceId>,
    status_mount: MountedBundle,
    services: fret_host::services::PlatformServices,
    pending_dialog: Option<files::PendingDialog>,
    native_menu: platform::EditorMenu,
    open_menu: Option<u64>,
    history_stamp: Option<(
        nara_editor_core::DocumentStamp,
        crate::inspector::UndoTarget,
    )>,
    viewport_node: NodeId,
    pub dock_items: Option<DockBindings>,
    last_dock_surface: Option<SolvedSurface>,
    window_maximized: bool,
    inspector_floating: bool,
    rename_requested: bool,
    console_floating: bool,
    palette_open: bool,
    palette_query_reset: bool,
    palette_index: nara_editor_core::actions::CommandPaletteIndex,
    dispatching_inspector: SurfaceId,
    pending_prefab_apply: Option<(
        SurfaceId,
        nara_editor_core::DocumentStamp,
        nara_editor_core::PrefabFieldOverride,
    )>,
    pending_close: Option<close::PendingClose>,
    file_dialog: Option<files::FileDialog>,
    proposal_review: Option<proposals::ProposalReview>,
    save_layout_on_snapshot: bool,
    proxy: Option<HostEventProxy>,
    trust_default: ProjectTrust,
    pub verify: Option<VerifyDriver>,
    panels: docking::PanelStore,
    blueprint: Arc<CompiledModule>,
    header_menu: Option<MenuState>,
    overlay_menu: Option<MenuState>,
    palette_query: String,
    preset_mode: Option<crate::viewport::ViewportMode>,
    #[cfg(test)]
    menu_rebuilds: usize,
    workbench_capture_done: bool,
}

impl EditorApp {
    pub fn workspace(&self) -> Option<&Workspace> {
        self.workspace.as_ref()
    }
    pub fn workspace_mut(&mut self) -> Option<&mut Workspace> {
        self.workspace.as_mut()
    }
    pub fn viewport(&self) -> &EditorViewport {
        &self.viewport
    }

    /// Borrow the viewport and its source together for camera edits and refreshes.
    pub fn viewport_context(&mut self) -> Option<(&mut EditorViewport, &Workspace)> {
        Some((&mut self.viewport, self.workspace.as_ref()?))
    }

    /// Borrow the active inspector and its edit target for authoring commands.
    pub fn inspector_context(&mut self) -> Option<(&mut InspectorPanel, &mut Workspace)> {
        Some((&mut self.inspector_panel, self.workspace.as_mut()?))
    }

    /// Project the active document into a detached hierarchy surface.
    pub fn sync_hierarchy(&mut self, store: &mut DataStore) {
        if let Some(ws) = &self.workspace {
            set_value(
                store,
                "nara.hierarchy.presets",
                preset_items(self.viewport.mode == crate::viewport::ViewportMode::ThreeD),
            );
            self.hierarchy_panel.sync(store, ws, true);
        }
    }

    /// Refresh asset placement and drag targets for the active viewport mode.
    pub fn sync_assets(&mut self, store: &mut DataStore) {
        if let Some(ws) = &self.workspace {
            self.assets_panel
                .sync_mode(store, ws, true, self.viewport.mode);
        }
    }

    pub fn inspector(&self) -> &InspectorPanel {
        &self.inspector_panel
    }

    /// Refresh the primary inspector in a detached host surface.
    pub fn sync_inspector(&mut self, store: &mut DataStore) {
        if let Some(ws) = self.workspace.as_ref() {
            self.inspector_panel.sync(store, ws, false, true);
        }
    }

    /// Refresh the linked workbench stores before stepping the surfaces offscreen.
    pub fn sync_workbench(
        &mut self,
        status: &mut DataStore,
        scene: &mut DataStore,
        overlay: &mut DataStore,
    ) {
        self.settle_popup_focus();
        self.sync_chrome(STATUS_BAR, status);
        self.sync_scene_pane(scene);
        self.sync_overlay(overlay);
    }

    /// Whether the hierarchy context menu currently owns pointer dismissal.
    pub fn context_menu_open(&self) -> bool {
        self.context_open
    }

    /// Whether pointer and keyboard events should go to the overlay instead of the scene.
    pub fn overlay_active(&self) -> bool {
        self.open_menu.is_some()
            || self.palette_open
            || self.pending_close.is_some()
            || self.file_dialog.is_some()
            || self.proposal_review.is_some()
            || self.pending_prefab_apply.is_some()
            || self
                .workspace
                .as_ref()
                .is_none_or(|ws| ws.post_play_review_open)
    }

    pub(super) fn set_palette_open(&mut self, open: bool, overlay_store: Option<&mut DataStore>) {
        self.palette_open = open;
        self.palette_query.clear();
        self.palette_query_reset = true;
        if let Some(store) = overlay_store {
            self.reset_palette_store(store);
        }
    }

    pub(super) fn reset_palette_store(&mut self, store: &mut DataStore) {
        self.palette_query.clear();
        set_bool(store, "nara.palette.open", self.palette_open);
        set_str(store, "nara.palette.query", "");
        let groups = palette_groups(
            &mut self.palette_index,
            "",
            self.workspace.as_ref(),
            MenuInspector::new(&self.inspector_panel, &self.panels),
            self.viewport.can_cycle_shading_3d(),
            self.viewport.mode == crate::viewport::ViewportMode::ThreeD,
        );
        set_value(store, "nara.palette.groups", groups);
    }

    pub fn build(
        blueprint: Arc<CompiledModule>,
        text: &mut TextLayoutCache,
        instance: wgpu::Instance,
        gpu_errors: Arc<DeviceErrorState>,
        project_dir: Option<&Path>,
        trust: ProjectTrust,
        verify: Option<(VerifyConfig, SharedVerifyOutcome)>,
    ) -> anyhow::Result<(Self, EditorSurfaces)> {
        let retirements = crate::workspace::jobs::RetirementTracker::default();
        let mut workspace = match project_dir {
            Some(dir) => Some(Workspace::open_tracked(
                dir,
                trust,
                None,
                retirements.clone(),
            )?),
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
            mount_pane_surface(&blueprint, name, store, text)
        };
        let (mut overlay, overlay_mount) = mount_chrome("WorkbenchOverlay")?;
        let (mut header, header_mount) = mount_chrome("EditorHeader")?;
        let (mut status_bar, status_mount) = mount_chrome("EditorStatusBar")?;

        let mut panels = docking::PanelStore::default();
        let mut mount_builtin = |surface| -> anyhow::Result<HostedSurface> {
            let instance = panels.surface(surface).expect("built-in panel");
            let factory = panels.factory(&instance.key).expect("built-in factory");
            let mut store = DataStore::new();
            seed_shared(&mut store, &proj_name, project_open, trusted);
            match surface {
                SCENE => seed_scene_store(&mut store),
                HIERARCHY => HierarchyPanel::seed(&mut store),
                INSPECTOR => {
                    seed_overview(&mut store);
                    InspectorPanel::seed(&mut store);
                }
                ASSETS => AssetsPanel::seed(&mut store),
                CONSOLE => ConsolePanel::seed(&mut store),
                ANIMATION => InspectorPanel::seed_timeline(&mut store),
                _ => unreachable!(),
            }
            let (ui, mount) = mount_pane_surface(&blueprint, factory.template, store, text)?;
            panels.surface_mut(surface).unwrap().mount = Some(mount);
            Ok(ui)
        };
        let mut scene = mount_builtin(SCENE)?;
        let mut hierarchy = mount_builtin(HIERARCHY)?;
        let mut inspector = mount_builtin(INSPECTOR)?;
        let mut assets = mount_builtin(ASSETS)?;
        let mut console = mount_builtin(CONSOLE)?;
        let mut animation = mount_builtin(ANIMATION)?;
        let viewport_node = find_key(&scene, "viewport")?;
        let mut target = fret_core::input::DropTarget::default();
        target.accepts.push(fret_core::input::DragKindId(
            crate::panels::assets::ASSET_DRAG_KIND as u32,
        ));
        scene.tree.set_drop_target(viewport_node, Some(target));
        assets.tree.set_drop_target(
            assets.root,
            Some(fret_core::input::DropTarget::new(
                fret_core::input::DragKindId::EXTERNAL_FILES,
            )),
        );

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
        assets_panel.set_retirements(retirements.clone());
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
            retirements,
            viewport,
            hierarchy_panel,
            inspector_panel,
            assets_panel,
            console_panel,
            header_mount,
            overlay_mount,
            readiness: None,
            menu_x: 0.,
            context_open: false,
            blurred_pane: None,
            status_mount,
            services: Default::default(),
            pending_dialog: None,
            native_menu: Default::default(),
            open_menu: None,
            history_stamp: None,
            viewport_node,
            dock_items: None,
            last_dock_surface: None,
            window_maximized: false,
            inspector_floating: false,
            rename_requested: false,
            console_floating: false,
            palette_open: false,
            palette_query_reset: false,
            palette_index: Default::default(),
            dispatching_inspector: INSPECTOR,
            pending_prefab_apply: None,
            pending_close: None,
            file_dialog: None,
            proposal_review: None,
            save_layout_on_snapshot: false,
            proxy: None,
            trust_default: trust,
            verify: verify.map(|(cfg, outcome)| VerifyDriver::new(cfg, outcome)),
            panels,
            blueprint,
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

    /// Register extensions before the native event loop takes ownership of the host.
    /// New panel bindings can be installed before or after the initial workspace.
    pub fn register_extensions(
        &mut self,
        host: &mut fret_host::HostSession,
        contribution: nara_editor_core::ExtensionContribution,
    ) -> anyhow::Result<nara_editor_core::ExtensionInstallationLease> {
        let ws = self
            .workspace
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Missing project"))?;
        let owner = contribution.owner.clone();
        let needs_bindings = self.dock_items.is_some()
            && contribution.bundle.panels.iter().any(|panel| {
                panel
                    .id
                    .as_str()
                    .strip_prefix(&owner)
                    .and_then(|s| s.strip_prefix('.'))
                    .is_none_or(|name| self.panels.extension_surface(&owner, name).is_none())
            });
        let layout = needs_bindings
            .then(|| host.snapshot_workspace())
            .transpose()?;
        let lease = ws.extensions.install(contribution)?;
        self.panels.sync_extensions(&ws.extensions, Some(&owner));
        if let Some(layout) = layout
            && let Err(error) = docking::install_workspace(host, Some(&layout), self)
        {
            self.remove_extensions(&lease)?;
            return Err(error);
        }
        Ok(lease)
    }

    pub fn remove_extensions(
        &mut self,
        lease: &nara_editor_core::ExtensionInstallationLease,
    ) -> anyhow::Result<bool> {
        let ws = self
            .workspace
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Missing project"))?;
        let removed = ws.extensions.remove(lease)?;
        if removed {
            self.panels.sync_extensions(&ws.extensions, None);
        }
        Ok(removed)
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

    #[cfg(test)]
    fn all_siblings(&self) -> Vec<SurfaceId> {
        [SCENE, OVERLAY, HEADER, STATUS_BAR]
            .into_iter()
            .chain(
                self.panels
                    .instances()
                    .map(|p| p.surface)
                    .filter(|&id| id != SCENE),
            )
            .collect()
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
            texture_binding_view_dimension: None,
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
            !pass_state.has_deferred_glyphs() && !pass_state.has_budget_dropped_glyphs(),
            "Workbench glyphs did not settle within the atlas budget"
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
    fn pane_scheduling(&self, id: SurfaceId) -> fret_host::session::PaneScheduling {
        use fret_host::session::PaneScheduling;
        if id == SCENE {
            PaneScheduling::AlwaysBeforeFrame
        } else {
            PaneScheduling::OnDirty
        }
    }

    fn pane_has_pending_work(&self, id: SurfaceId) -> bool {
        self.panels.needs_sync(id)
            || (id == ANIMATION && self.inspector_panel.timeline_playing())
            || (id == ASSETS && self.assets_panel.thumbnails_ready())
    }

    fn on_surface_destroyed(&mut self, id: SurfaceId, _ui: &mut HostedSurface) {
        if id.0 > OVERLAY.0
            && let Some(p) = self.panels.surface_mut(id)
        {
            p.mount = None;
            if let Some(command) = self.verify.as_mut().and_then(|v| v.panel_destroyed(id))
                && let Some(proxy) = &self.proxy
            {
                let _ = proxy.send_event(HostEvent::Commands(vec![command]));
            }
            if self
                .pending_prefab_apply
                .as_ref()
                .is_some_and(|(source, ..)| *source == id)
            {
                self.pending_prefab_apply = None;
            }
        }
    }

    fn restore_tab(&mut self, id: SurfaceId) -> Option<HostedSurface> {
        if id.0 <= OVERLAY.0 {
            return None;
        }
        match self.build_dynamic_surface(id, &mut crate::blueprints::editor_text_cache(false)) {
            Ok(ui) => Some(ui),
            Err(error) => {
                self.log_startup_warning(format!("Could not reopen panel: {error:#}"));
                None
            }
        }
    }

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
                .sync(runtime.frame.store_mut(), ws, self.inspector_floating, true);
        }
        runtime.flush_with_mount_deltas(self.frame_mounts(id), |_, _, _, _| {})?;
        if id == ASSETS {
            self.assets_panel.bind_thumbnails(
                runtime.frame.tree_mut(),
                self.panels
                    .surface(ASSETS)
                    .unwrap()
                    .mount
                    .as_ref()
                    .unwrap()
                    .root(),
            );
        }
        if id == INSPECTOR && self.rename_requested {
            let tree = runtime.frame.tree_mut();
            let mut pending = vec![
                self.panels
                    .surface(INSPECTOR)
                    .unwrap()
                    .mount
                    .as_ref()
                    .unwrap()
                    .root(),
            ];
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

    fn frame_mounts(&mut self, id: SurfaceId) -> impl Iterator<Item = &mut MountedBundle> {
        let mount = match id {
            OVERLAY => Some(&mut self.overlay_mount),
            HEADER => Some(&mut self.header_mount),
            STATUS_BAR => Some(&mut self.status_mount),
            _ => self.panels.surface_mut(id).and_then(|p| p.mount.as_mut()),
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
        self.panels.mark_all();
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
        self.retirements.reap_finished();
        let requests = self.prepare_frame(id, ui, gpu, input, text);
        if id.0 > OVERLAY.0
            && let (Some(verify), Some(proxy)) = (&mut self.verify, &self.proxy)
        {
            let mounted = self
                .panels
                .surface(id)
                .and_then(|p| p.mount.as_ref())
                .is_some_and(|mount| ui.tree.kind(mount.root()).is_some());
            let commands = verify.panel_frame(id, mounted);
            if !commands.is_empty() {
                let _ = proxy.send_event(HostEvent::Commands(commands));
            }
        }
        requests
    }

    fn intercept_input(
        &mut self,
        id: SurfaceId,
        ui: &mut HostedSurface,
        event: &InputEvent,
    ) -> bool {
        // Intercept before the destination widget can capture the press and
        // activate on release, even when the destination is another dock pane.
        if !self.outside_popup(id, ui, event) {
            return false;
        }
        let mut commands = Vec::new();
        self.dismiss_popups(&mut commands);
        if let Some(proxy) = &self.proxy {
            let _ = proxy.send_event(HostEvent::Commands(commands));
        }
        true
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
        if let Some(panel) = self
            .panels
            .surface_mut(id)
            .and_then(|p| p.inspector.as_mut())
        {
            std::mem::swap(&mut self.inspector_panel, panel);
            self.dispatching_inspector = id;
            let commands = self.dispatch_input(INSPECTOR, ui, event, response, clipboard);
            self.dispatching_inspector = INSPECTOR;
            if let Some(panel) = self
                .panels
                .surface_mut(id)
                .and_then(|p| p.inspector.as_mut())
            {
                std::mem::swap(&mut self.inspector_panel, panel);
            }
            commands
        } else {
            self.dispatch_input(id, ui, event, response, clipboard)
        }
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
        let Some(items) = &self.dock_items else {
            return;
        };
        let inspector = items[&INSPECTOR];
        let console = items[&CONSOLE];
        // A dock frame can be presented while a different pane has keyboard focus.
        if surface
            .layout()
            .all_panes()
            .any(|pane| pane.item == items[&SCENE])
        {
            self.presented_viewport();
        }
        let mut commands = Vec::new();
        let next_inspector = docking::is_pane_floating(surface, inspector);
        if std::mem::replace(&mut self.inspector_floating, next_inspector) != next_inspector {
            self.panels.mark(INSPECTOR);
            commands.push(HostCommand::Redraw(INSPECTOR));
        }
        let next_console = docking::is_pane_floating(surface, console);
        if std::mem::replace(&mut self.console_floating, next_console) != next_console {
            self.panels.mark(CONSOLE);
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
            let persisted = self.persisted_panels(&json);
            if let Some(ws) = &mut self.workspace {
                let path = docking::layout_path(ws.project.directory());
                match persisted.and_then(|bytes| docking::save_layout_bytes(&path, &bytes)) {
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
        self.panels.surface(id).map(|panel| panel.title.as_str())
    }

    fn dock_chrome_theme(&self) -> Option<DockChromeTheme> {
        let mut theme = docking::chrome_theme();
        if !self.scene_dirty() {
            theme.dirty_indicator = Some(fret_render::Color::TRANSPARENT);
        }
        Some(theme)
    }

    fn on_dock_header_action(&mut self, group: dockspace::NodeId, action: HeaderActionId) {
        let (Some(items), Some(surface)) = (&self.dock_items, &self.last_dock_surface) else {
            return;
        };
        let Some(tabs) = surface.layout().all_tabs().find(|tabs| tabs.node == group) else {
            return;
        };
        let contains = |item| tabs.members.iter().any(|m| m.item == Some(item));
        let mut commands = Vec::new();
        match action {
            // HeaderActionId::Pin toggles Inspector selection pinning (fret-host does not
            // expose a runtime dock tab-pinning HostCommand; built-in dock tab pinning is
            // enforced on layout load/migration and preserved on save).
            HeaderActionId::Pin if contains(items[&INSPECTOR]) => {
                let Some(ws) = &self.workspace else { return };
                if !self.inspector_panel.pinned && ws.session().selection().entities().is_empty() {
                    return;
                }
                self.inspector_panel.toggle_pin(ws.session());
                self.panels.mark(INSPECTOR);
                commands.push(HostCommand::Redraw(INSPECTOR));
            }
            HeaderActionId::Float => {
                let selected = tabs.selected.and_then(|key| key.item());
                if selected == Some(items[&ANIMATION]) {
                    commands.push(if docking::is_pane_floating(surface, items[&ANIMATION]) {
                        HostCommand::DockPane(ANIMATION)
                    } else {
                        HostCommand::FloatPane(ANIMATION)
                    });
                } else {
                    let command = if contains(items[&CONSOLE])
                        && (selected == Some(items[&CONSOLE]) || !contains(items[&INSPECTOR]))
                    {
                        CMD_FLOAT_CONSOLE
                    } else if contains(items[&INSPECTOR]) {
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

pub fn seed_scene_store(store: &mut DataStore) {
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
    set_value(store, "nara.scene.fixes", list([]));
    set_value(store, "nara.scene.history", list([]));
    set_value(
        store,
        "nara.scene.menus",
        menu_bar_items(None, (&InspectorPanel::default()).into(), false, false),
    );
    set_value(
        store,
        "nara.scene.tools",
        toolbar_items(
            None,
            (&InspectorPanel::default()).into(),
            true,
            true,
            false,
            false,
        ),
    );
    set_value(store, "nara.scene.active_tool", UiValue::U64(TOOL_MOVE));
    set_value(store, "nara.scene.tabs", list([]));
    set_bool(store, "nara.stage.active", false);
    set_str(store, "nara.stage.label", "");
    set_bool(store, "nara.stage.has_base", false);
    set_str(store, "nara.scene.view_mode", "Studio");
    set_bool(store, "nara.scene.game_camera", false);
    set_str(store, "nara.scene.parity_summary", "");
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
        "nara.palette.groups",
        palette_groups(
            &mut Default::default(),
            "",
            None,
            (&InspectorPanel::default()).into(),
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
