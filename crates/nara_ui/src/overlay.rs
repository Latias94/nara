use std::{
    cell::RefCell,
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use fret_core::layout::{Edges, ViewportMetrics};
use fret_render::{ColorTransfer, UiSurface};
use fret_wgpu::{BackdropSource, PassTargetKey, UiPassState, UiRenderPass, WgpuUiRenderer};
use nara_core::{Mat3, Mat4, Vec2, Vec3, Vec4};
use nara_ecs::{DetectChangesMut, World};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderFrameSourceGeneration, RenderFrameTarget, RenderTarget,
    RenderViewId, ViewportRect,
    gpu::{RenderPass, RenderPassContext, RenderPresentationHook, WgpuRenderError, wgpu},
    runtime_integration::PresentedDepthPanels,
};
use nara_render_data::RenderLayers;
use nara_window::{
    Window, WindowCursorHint, WindowId, WindowImeClient, WindowImeRect, WindowImeState,
    WindowSafeAreaInsets,
};

use crate::{
    Ui, UiFrameWork, UiId, UiPresentation, UiSafeAreaMode, UiSurfaceMode,
    surface::{Surface, WorldUiPresentation},
};

mod resources;
use resources::RenderResources;

#[derive(Clone, Copy)]
pub(crate) enum OverlayKind {
    Screen,
    World,
}

#[derive(Clone, Copy)]
pub(super) struct PanelOrder {
    pub(super) ui: UiId,
    pub(super) depth_test: bool,
    pub(super) distance: f64,
}

impl PanelOrder {
    pub(super) fn front_to_back(&self, other: &Self) -> Ordering {
        self.depth_test
            .cmp(&other.depth_test)
            .then_with(|| self.distance.total_cmp(&other.distance))
            .then_with(|| other.ui.cmp(&self.ui))
    }
}

pub(crate) struct FretOverlay {
    surfaces: Rc<RefCell<BTreeMap<UiId, Surface>>>,
    kind: OverlayKind,
    gpu: BTreeMap<UiId, SurfaceGpu>,
    windows: BTreeSet<WindowId>,
    recorded: Vec<RecordedSurface>,
    touched: Vec<UiId>,
    order: Vec<PanelOrder>,
    view_layers: BTreeMap<RenderViewId, RenderLayers>,
}

struct RecordedSurface {
    id: UiId,
    presented: UiPresentation,
    world: Option<(RenderViewId, UiSurfaceMode, u64)>,
}

struct SurfaceGpu {
    device: wgpu::Device,
    renderer: WgpuUiRenderer,
    states: Vec<UiPassState>,
    prepared_targets: usize,
    frame: Option<(RenderFrameSourceGeneration, u64)>,
    resources: RenderResources,
}

impl SurfaceGpu {
    fn new(device: &wgpu::Device, adapter: &wgpu::Adapter) -> Result<Self, WgpuRenderError> {
        let renderer = WgpuUiRenderer::new(device, adapter).map_err(validation)?;
        Ok(Self {
            device: device.clone(),
            renderer,
            states: Vec::new(),
            prepared_targets: 0,
            frame: None,
            resources: RenderResources::default(),
        })
    }
}

impl FretOverlay {
    pub(crate) fn new(ui: &Ui, kind: OverlayKind) -> Self {
        Self {
            surfaces: Rc::clone(&ui.surfaces),
            kind,
            gpu: BTreeMap::new(),
            windows: BTreeSet::new(),
            recorded: Vec::new(),
            touched: Vec::new(),
            order: Vec::new(),
            view_layers: BTreeMap::new(),
        }
    }
}

impl RenderPass for FretOverlay {
    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        if matches!(self.kind, OverlayKind::World) {
            self.view_layers.clear();
            self.view_layers.extend(frame.views().iter().map(|view| {
                (
                    view.id,
                    world
                        .get::<RenderLayers>(view.camera_entity)
                        .copied()
                        .unwrap_or_default(),
                )
            }));
        }
    }

    fn begin_frame(&mut self) {
        self.recorded.clear();
        self.touched.clear();
        let surfaces = self.surfaces.borrow();
        self.gpu.retain(|id, _| {
            surfaces
                .get(id)
                .is_some_and(|surface| self.kind.owns(surface.mode))
        });
        for gpu in self.gpu.values_mut() {
            gpu.prepared_targets = 0;
        }
    }

    fn abort_frame(&mut self) {
        self.recorded.clear();
        let mut surfaces = self.surfaces.borrow_mut();
        for id in self.touched.drain(..) {
            if let Some(gpu) = self.gpu.get_mut(&id) {
                gpu.frame = None;
            }
            if let Some(surface) = surfaces.get_mut(&id) {
                surface.presented = None;
                surface.invalidate_world_input();
            }
        }
    }

    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let target = context.frame.target();
        let stamp = (
            context.frame.source_generation(),
            context.frame.frame_index(),
        );
        let mut surfaces = self.surfaces.borrow_mut();
        let view_layers = context
            .active_view()
            .and_then(|view| self.view_layers.get(&view.id))
            .copied()
            .unwrap_or_default();
        self.kind.draw_order(
            &surfaces,
            context.active_view(),
            view_layers,
            &mut self.order,
        );
        for entry in &self.order {
            let id = entry.ui;
            let Some(surface) = surfaces.get_mut(&id) else {
                continue;
            };
            let Some(draw) = self.kind.project(surface.mode, context)? else {
                continue;
            };
            self.touched.push(id);
            let before = native_counts(context.device);
            let gpu = match self.gpu.entry(id) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(SurfaceGpu::new(context.device, context.adapter)?)
                }
            };
            if gpu.device != *context.device {
                *gpu = SurfaceGpu::new(context.device, context.adapter)?;
            }
            let elapsed = if gpu.frame != Some(stamp) {
                context
                    .frame
                    .captured_time()
                    .map_or(0.0, |time| time.real().delta_seconds())
            } else {
                0.0
            };
            let format = context.target.format;
            let depth_format = context
                .view_depth()
                .filter(|_| draw.depth)
                .map(|depth| depth.format);
            let mut key = PassTargetKey::new(format);
            if let Some(depth_format) = depth_format {
                key = key
                    .with_depth_format(depth_format)
                    .with_depth_compare(wgpu::CompareFunction::GreaterEqual);
            }
            key = key
                .with_sample_count(context.target.view.texture().sample_count())
                .map_err(validation)?;
            if let Some(patch) = surface.pending_patch.take() {
                match gpu
                    .resources
                    .stage(&gpu.renderer, context, key, &patch.resources)
                {
                    Ok(staged) => {
                        surface.reload_error = match patch.apply(&mut surface.document) {
                            Ok(()) => {
                                if let Some(staged) = staged {
                                    gpu.resources.apply(
                                        &mut gpu.renderer,
                                        &mut surface.document,
                                        staged,
                                    );
                                }
                                None
                            }
                            Err(error) => Some(error.to_string()),
                        };
                    }
                    Err(WgpuRenderError::TargetsBusy) => {
                        surface.pending_patch = Some(patch);
                    }
                    Err(error) => {
                        surface.reload_error = Some(error.to_string());
                    }
                }
            }
            if let Some(staged) =
                gpu.resources
                    .stage(&gpu.renderer, context, key, surface.document.resources())?
            {
                gpu.resources
                    .apply(&mut gpu.renderer, &mut surface.document, staged);
            }
            if gpu.prepared_targets == 0 || matches!(self.kind, OverlayKind::Screen) {
                surface
                    .document
                    .prepare_surface(draw.metrics(surface.safe_area_mode), draw.surface, elapsed)
                    .map_err(validation)?;
            }
            gpu.frame = Some(stamp);
            // A submission can record several views of this layout before the queue submits.
            let slot = gpu.prepared_targets;
            gpu.prepared_targets += 1;
            if slot == gpu.states.len() {
                gpu.states.push(gpu.renderer.create_pass_state());
            }
            let state = &mut gpu.states[slot];
            state.set_target_encoding(match format {
                wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm => {
                    ColorTransfer::Srgb
                }
                _ => ColorTransfer::Linear,
            });
            state.set_glyph_display_transfer(ColorTransfer::Srgb);
            let stats = gpu
                .renderer
                .prepare_with_resolver(
                    state,
                    context.queue,
                    surface.document.draw_list(),
                    key,
                    draw.surface,
                    &fret_render::font_resolver(|id| surface.document.font(id)),
                )
                .map_err(validation)?;
            if stats.draw_calls > 0 {
                let attachment_size = [context.target.extent.width, context.target.extent.height];
                let texture = context.target.view.texture();
                let backdrop = if texture.usage().contains(wgpu::TextureUsages::COPY_SRC)
                    && texture.dimension() == wgpu::TextureDimension::D2
                    && texture.sample_count() == 1
                    && texture.size()
                        == (wgpu::Extent3d {
                            width: attachment_size[0],
                            height: attachment_size[1],
                            depth_or_array_layers: 1,
                        })
                    && texture.format().remove_srgb_suffix() == format.remove_srgb_suffix()
                {
                    BackdropSource::Copy(texture)
                } else {
                    BackdropSource::Clear(wgpu::Color::TRANSPARENT)
                };
                gpu.renderer
                    .prepare_layers(state, context.encoder, attachment_size, backdrop)
                    .map_err(validation)?;
                let mut pass = if draw.depth {
                    context
                        .begin_color_pass_with_view_depth("fret.world", wgpu::LoadOp::Load)
                        .ok_or(WgpuRenderError::InvalidTarget(
                            "Fret world UI requires view depth",
                        ))?
                } else {
                    context.begin_color_pass("fret.ui", wgpu::LoadOp::Load)
                };
                if let Some((viewport, projection)) = draw.view {
                    pass.set_viewport(
                        viewport.physical_x as f32,
                        viewport.physical_y as f32,
                        viewport.physical_width as f32,
                        viewport.physical_height as f32,
                        0.0,
                        1.0,
                    );
                    pass.set_scissor_rect(
                        viewport.physical_x,
                        viewport.physical_y,
                        viewport.physical_width,
                        viewport.physical_height,
                    );
                    let scissor = [
                        viewport.physical_x,
                        viewport.physical_y,
                        viewport.physical_width,
                        viewport.physical_height,
                    ];
                    let mut pass =
                        UiRenderPass::new(&mut pass, attachment_size).with_scissor(scissor);
                    gpu.renderer
                        .render_with_projection(state, &mut pass, projection)
                        .map_err(validation)?;
                } else {
                    let mut pass = UiRenderPass::new(&mut pass, attachment_size);
                    gpu.renderer
                        .render_screen(state, &mut pass)
                        .map_err(validation)?;
                }
            }
            context.record_draw_calls(stats.draw_calls as usize);
            let after = native_counts(context.device);
            surface.work = UiFrameWork {
                new_buffers: (after.0 - before.0).max(0),
                new_textures: (after.1 - before.1).max(0),
                instance_upload_bytes: stats.instance_upload_bytes,
                atlas_upload_bytes: stats.atlas_upload_bytes,
                draw_calls: stats.draw_calls,
                glyphs: surface.document.draw_list().glyphs().len(),
            };
            if let RenderFrameTarget::Window(window) = target {
                self.recorded.push(RecordedSurface {
                    id,
                    presented: UiPresentation {
                        window: window.id,
                        frame_index: stamp.1,
                        work: surface.work,
                    },
                    world: if matches!(self.kind, OverlayKind::World) && surface.world.interactive {
                        context.active_view().map(|view| {
                            (view.id, surface.mode, surface.document.prepared_revision())
                        })
                    } else {
                        None
                    },
                });
            }
        }
        Ok(())
    }

    fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
        Some(self)
    }

    fn clear_caches(&mut self) {
        self.gpu.clear();
        self.abort_frame();
    }
}

impl RenderPresentationHook for FretOverlay {
    fn on_presented(
        &mut self,
        world: &mut World,
        frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError> {
        let RenderFrameTarget::Window(window) = frame.target() else {
            return Ok(());
        };
        self.windows.insert(window.id);
        let mut surfaces = self.surfaces.borrow_mut();
        for surface in surfaces
            .values_mut()
            .filter(|surface| self.kind.owns(surface.mode))
        {
            if surface
                .presented
                .is_some_and(|previous| previous.window == window.id)
            {
                surface.presented = None;
            }
            if matches!(self.kind, OverlayKind::Screen) && surface.screen_owner == Some(window.id) {
                surface.screen_owner = None;
            }
            if let Some(previous) = surface.world_presented.get_mut(&window.id) {
                previous.views.clear();
            }
        }
        self.recorded.retain(|record| {
            let presented = record.presented;
            if presented.window != window.id || presented.frame_index != frame.frame_index() {
                return true;
            }
            if let Some(surface) = surfaces.get_mut(&record.id)
                && self.kind.owns(surface.mode)
                && record.world.is_none_or(|(_, mode, revision)| {
                    mode == surface.mode && revision == surface.document.prepared_revision()
                })
            {
                surface.presented = Some(presented);
                if matches!(self.kind, OverlayKind::Screen) {
                    surface.screen_owner = Some(window.id);
                }
                if let Some((view, mode, layout_revision)) = record.world
                    && let Some(view) = frame.views().iter().find(|candidate| candidate.id == view)
                {
                    let current = surface.world_presented.entry(window.id).or_insert_with(|| {
                        WorldUiPresentation {
                            frame_index: presented.frame_index,
                            layout_revision,
                            mode,
                            views: Vec::new(),
                        }
                    });
                    current.frame_index = presented.frame_index;
                    current.layout_revision = layout_revision;
                    current.mode = mode;
                    current.views.push(*view);
                }
            }
            false
        });
        if matches!(self.kind, OverlayKind::World) {
            for surface in surfaces.values_mut() {
                if surface
                    .world_presented
                    .get(&window.id)
                    .is_some_and(|previous| previous.views.is_empty())
                {
                    surface.retire_world_window(window.id);
                }
            }
            let views = surfaces
                .values()
                .filter_map(|surface| surface.world_presented.get(&window.id))
                .filter(|present| {
                    present.frame_index == frame.frame_index()
                        && matches!(
                            present.mode,
                            UiSurfaceMode::WorldSpace3d {
                                depth_test: true,
                                ..
                            }
                        )
                })
                .flat_map(|present| present.views.iter().map(|view| view.id));
            PresentedDepthPanels::publish(world, window.id, frame.frame_index(), views);
        }
        let ime = window_ime(
            &mut surfaces,
            window.id,
            window.resolution.scale_factor as f32,
        );
        set_ime(world, window.id, ime.unwrap_or_default());
        // Screen hooks run first. Let the world hook settle the cursor after it publishes its views.
        let has_pointer_surface = surfaces.values().any(|surface| match surface.mode {
            UiSurfaceMode::ScreenOverlay { .. } => surface
                .presented
                .is_some_and(|present| present.window == window.id),
            UiSurfaceMode::WorldSpace3d { .. } => {
                matches!(self.kind, OverlayKind::Screen)
                    || surface.world_presented.contains_key(&window.id)
            }
            UiSurfaceMode::Offscreen(_) => false,
        });
        if !has_pointer_surface {
            clear_cursor(world, window.id);
        }
        Ok(())
    }

    fn on_surface_invalidated(&mut self, world: &mut World, window: WindowId) {
        self.recorded
            .retain(|record| record.presented.window != window);
        for surface in self
            .surfaces
            .borrow_mut()
            .values_mut()
            .filter(|surface| self.kind.owns(surface.mode))
        {
            surface.retire_world_window(window);
            if surface
                .presented
                .is_some_and(|previous| previous.window == window)
            {
                surface.presented = None;
            }
        }
        match self.kind {
            OverlayKind::World => PresentedDepthPanels::clear(world, window),
            OverlayKind::Screen => {
                clear_cursor(world, window);
            }
        }
    }

    fn on_surface_detached(&mut self, world: &mut World) {
        for window in std::mem::take(&mut self.windows) {
            self.on_surface_invalidated(world, window);
            if matches!(self.kind, OverlayKind::Screen) {
                for surface in self.surfaces.borrow_mut().values_mut() {
                    if surface.screen_owner == Some(window) {
                        surface.screen_owner = None;
                    }
                }
                set_ime(world, window, Default::default());
            }
        }
    }
}

struct DrawSurface {
    surface: UiSurface,
    safe_area: WindowSafeAreaInsets,
    view: Option<(ViewportRect, [[f32; 4]; 4])>,
    depth: bool,
}

impl OverlayKind {
    fn draw_order(
        self,
        surfaces: &BTreeMap<UiId, Surface>,
        view: Option<&ExtractedView>,
        view_layers: RenderLayers,
        order: &mut Vec<PanelOrder>,
    ) {
        order.clear();
        let near_plane = view.and_then(ExtractedView::mapping_3d).map(|camera| {
            let clip = camera.world_to_clip_matrix();
            // In reverse Z, W - Z measures signed depth from the near plane for both lens types.
            clip.row(3).as_dvec4() - clip.row(2).as_dvec4()
        });
        for (&ui, surface) in surfaces
            .iter()
            .filter(|(_, surface)| self.owns(surface.mode) && surface.world.visible)
        {
            let (depth_test, distance) = match surface.mode {
                UiSurfaceMode::WorldSpace3d {
                    transform,
                    depth_test,
                    ..
                } => {
                    if surface
                        .world
                        .layers
                        .is_some_and(|layers| !layers.intersects(view_layers))
                    {
                        continue;
                    }
                    let Some(plane) = near_plane else { continue };
                    (depth_test, plane.dot(transform.w_axis.as_dvec4()))
                }
                _ => (false, 0.0),
            };
            order.push(PanelOrder {
                ui,
                depth_test,
                distance,
            });
        }
        if matches!(self, Self::World) {
            order.sort_unstable_by(|a, b| b.front_to_back(a));
        } else {
            order.sort_unstable_by_key(|entry| surfaces[&entry.ui].overlay_order(entry.ui));
        }
    }

    fn owns(self, mode: UiSurfaceMode) -> bool {
        matches!(
            (self, mode),
            (Self::World, UiSurfaceMode::WorldSpace3d { .. })
                | (
                    Self::Screen,
                    UiSurfaceMode::ScreenOverlay { .. } | UiSurfaceMode::Offscreen(_)
                )
        )
    }

    fn project(
        self,
        mode: UiSurfaceMode,
        context: &RenderPassContext<'_>,
    ) -> Result<Option<DrawSurface>, WgpuRenderError> {
        if !self.owns(mode) {
            return Ok(None);
        }
        let target = context.frame.target();
        if let UiSurfaceMode::WorldSpace3d {
            transform,
            depth_test,
            ..
        } = mode
        {
            let Some(view) = context.active_view() else {
                return Ok(None);
            };
            let (surface, double_sided) = mode.world_surface().ok_or(
                WgpuRenderError::InvalidTarget("invalid Fret world panel geometry"),
            )?;
            let Some(camera) = view.mapping_3d() else {
                return Ok(None);
            };
            let world_to_clip = camera.world_to_clip_matrix();
            if !double_sided && !front_facing(world_to_clip, transform) {
                return Ok(None);
            }
            if depth_test && context.view_depth().is_none() {
                return Err(WgpuRenderError::InvalidTarget(
                    "Fret world UI requires reverse-Z depth",
                ));
            }
            return Ok(Some(DrawSurface {
                surface,
                safe_area: WindowSafeAreaInsets::default(),
                view: Some((view.viewport, world_to_clip.to_cols_array_2d())),
                depth: depth_test,
            }));
        }
        let normalize = |target| match target {
            RenderTarget::PrimaryWindow => RenderTarget::Window(WindowId::PRIMARY),
            other => other,
        };
        let requested = match mode {
            UiSurfaceMode::ScreenOverlay { target } => normalize(target),
            UiSurfaceMode::Offscreen(image) => RenderTarget::Image(image),
            UiSurfaceMode::WorldSpace3d { .. } => return Ok(None),
        };
        if requested != normalize(context.frame.logical_target()) {
            return Ok(None);
        }
        let (scale, safe_area) = match target {
            RenderFrameTarget::Window(window) => (
                window.resolution.scale_factor as f32,
                window.resolution.safe_area_insets,
            ),
            RenderFrameTarget::Image(_) => (1.0, WindowSafeAreaInsets::default()),
        };
        if !scale.is_finite() || scale <= 0.0 {
            return Err(WgpuRenderError::InvalidTarget(
                "Fret UI requires a positive scale factor",
            ));
        }
        let width = context.target.extent.width as f32 / scale;
        let height = context.target.extent.height as f32 / scale;
        let surface = match target {
            RenderFrameTarget::Window(_) => UiSurface::ScreenOverlay {
                width,
                height,
                scale_factor: scale,
            },
            RenderFrameTarget::Image(_) => UiSurface::Offscreen {
                width,
                height,
                scale_factor: scale,
            },
        };
        Ok(Some(DrawSurface {
            surface,
            safe_area,
            view: None,
            depth: false,
        }))
    }
}

impl DrawSurface {
    fn metrics(&self, safe_area: UiSafeAreaMode) -> ViewportMetrics {
        let mut metrics = ViewportMetrics::new(self.surface.logical_size().into());
        if safe_area == UiSafeAreaMode::ApplyInsets {
            metrics.safe_area = logical_safe_area(self.safe_area, self.surface.scale_factor());
        }
        metrics
    }
}

fn front_facing(world_to_clip: Mat4, transform: Mat4) -> bool {
    let clip = world_to_clip * transform;
    let xyw = |column: Vec4| Vec3::new(column.x, column.y, column.w);
    // The projected winding is constant wherever clip W is positive.
    let area = Mat3::from_cols(xyw(clip.x_axis), xyw(clip.y_axis), xyw(clip.w_axis)).determinant();
    // Normalize for reflected camera mappings to match world-ray picking.
    area.is_finite()
        && area != 0.0
        && area.is_sign_positive() == world_to_clip.determinant().is_sign_positive()
}

fn logical_safe_area(insets: WindowSafeAreaInsets, scale: f32) -> Edges<f32> {
    Edges {
        left: insets.left / scale,
        top: insets.top / scale,
        right: insets.right / scale,
        bottom: insets.bottom / scale,
    }
}

pub(crate) fn window_ime(
    surfaces: &mut BTreeMap<UiId, Surface>,
    window: WindowId,
    scale: f32,
) -> Option<(WindowImeState, WindowImeClient)> {
    let screen_modal = surfaces
        .iter()
        .filter(|(_, surface)| {
            matches!(surface.mode, UiSurfaceMode::ScreenOverlay { .. })
                && (surface.screen_owner == Some(window)
                    || surface
                        .route_owner
                        .is_some_and(|(owner, _)| owner == window))
                && surface.has_interactive_modal()
        })
        .max_by_key(|(id, surface)| surface.overlay_order(**id))
        .map(|(&id, _)| id);
    let id = if let Some(modal_id) = screen_modal {
        surfaces
            .get(&modal_id)
            .is_some_and(|surface| surface.document.tree().focused().is_some())
            .then_some(modal_id)?
    } else {
        let world = surfaces.iter().rev().find_map(|(&id, surface)| {
            (surface.document.tree().focused().is_some()
                && surface.world_focus_view(window).is_some())
            .then_some(id)
        });
        world.or_else(|| {
            surfaces
                .iter()
                .filter(|(_, surface)| {
                    matches!(surface.mode, UiSurfaceMode::ScreenOverlay { .. })
                        && (surface.screen_owner == Some(window)
                            || surface
                                .route_owner
                                .is_some_and(|(owner, _)| owner == window))
                        && surface.document.tree().focused().is_some()
                })
                .max_by_key(|(id, surface)| surface.overlay_order(**id))
                .map(|(&id, _)| id)
        })?
    };
    ime_state(surfaces.get_mut(&id)?, window, scale)
}

fn ime_state(
    surface: &mut Surface,
    window: WindowId,
    scale: f32,
) -> Option<(WindowImeState, WindowImeClient)> {
    let query = surface.document.ime_query()?;
    let tree = surface.document.tree().id();
    if !surface
        .ime_client
        .is_some_and(|(previous_tree, node, _)| previous_tree == tree && node == query.node)
    {
        surface.ime_client = Some((tree, query.node, WindowImeClient::allocate()));
    }
    let area = query.cursor_area;
    let candidate_rect = if let Some(view) = surface.world_focus_view(window) {
        project_ime_rect(
            view,
            surface.world_presented.get(&window)?.mode,
            area,
            scale,
        )
    } else {
        [area.x, area.y, area.width, area.height]
            .into_iter()
            .all(f32::is_finite)
            .then(|| WindowImeRect::new([area.x, area.y], [area.width, area.height]))
    };
    Some((
        WindowImeState {
            enabled: true,
            candidate_rect,
        },
        surface.ime_client?.2,
    ))
}

fn project_ime_rect(
    view: &ExtractedView,
    mode: UiSurfaceMode,
    area: fret_render::Rect,
    scale: f32,
) -> Option<WindowImeRect> {
    let UiSurfaceMode::WorldSpace3d {
        transform,
        size_meters,
        resolution,
        ..
    } = mode
    else {
        return None;
    };
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let extent = Vec2::new(resolution.width as f32, resolution.height as f32);
    let mut min = Vec2::splat(f32::INFINITY);
    let mut max = Vec2::splat(f32::NEG_INFINITY);
    for x in [area.x, area.x + area.width] {
        for y in [area.y, area.y + area.height] {
            let local = (Vec2::new(x, y) / extent - Vec2::splat(0.5)) * size_meters;
            let world = transform.transform_point3(Vec3::new(local.x, -local.y, 0.0));
            let point = view.world_to_viewport_3d(world)?.truncate() / scale;
            min = min.min(point);
            max = max.max(point);
        }
    }
    Some(WindowImeRect::new(min.to_array(), (max - min).to_array()))
}

fn set_ime(world: &mut World, id: WindowId, (ime, client): (WindowImeState, WindowImeClient)) {
    if let Some((window, mut current, mut current_client)) = world
        .query::<(&Window, &mut WindowImeState, &mut WindowImeClient)>()
        .iter_mut(world)
        .find(|(window, ..)| window.id == id)
    {
        let (ime, client) = if window.focused {
            (ime, client)
        } else {
            Default::default()
        };
        current.set_if_neq(ime);
        current_client.set_if_neq(client);
    }
}

fn clear_cursor(world: &mut World, id: WindowId) {
    if let Some((_, mut cursor)) = world
        .query::<(&Window, &mut WindowCursorHint)>()
        .iter_mut(world)
        .find(|(window, _)| window.id == id)
    {
        cursor.set_if_neq(WindowCursorHint::Inherit);
    }
}

fn native_counts(device: &wgpu::Device) -> (isize, isize) {
    let counters = device.get_internal_counters().hal;
    (counters.buffers.read(), counters.textures.read())
}

fn validation(error: impl std::fmt::Display) -> WgpuRenderError {
    WgpuRenderError::Validation(error.to_string())
}

#[cfg(test)]
mod tests;
