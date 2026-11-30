use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

use fret_core::layout::{Edges, ViewportMetrics};
use fret_render::{ColorTransfer, UiSurface};
use fret_wgpu::{PassTargetKey, UiPassState, WgpuUiRenderer, ortho_projection};
use nara_core::{Mat4, Vec3};
use nara_ecs::{DetectChangesMut, World};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderFrameSourceGeneration, RenderFrameTarget, RenderTarget,
    ViewportRect,
    gpu::{RenderPass, RenderPassContext, RenderPresentationHook, WgpuRenderError, wgpu},
};
use nara_window::{
    Window, WindowCursorHint, WindowId, WindowImeRect, WindowImeState, WindowSafeAreaInsets,
};

use crate::{Ui, UiDocument, UiFrameWork, UiId, UiPresentation, UiSurfaceMode, surface::Surface};

mod resources;
use resources::RenderResources;

#[derive(Clone, Copy)]
pub(crate) enum OverlayKind {
    Screen,
    World,
}

pub(crate) struct FretOverlay {
    surfaces: Rc<RefCell<BTreeMap<UiId, Surface>>>,
    kind: OverlayKind,
    gpu: BTreeMap<UiId, SurfaceGpu>,
    window: Option<WindowId>,
    recorded: Vec<(UiId, UiPresentation)>,
    touched: Vec<UiId>,
}

struct SurfaceGpu {
    device: wgpu::Device,
    renderer: WgpuUiRenderer,
    state: UiPassState,
    frame: Option<(RenderFrameSourceGeneration, u64)>,
    resources: RenderResources,
    font_epoch: u64,
}

impl SurfaceGpu {
    fn new(device: &wgpu::Device) -> Self {
        let renderer = WgpuUiRenderer::new(device);
        let state = renderer.create_pass_state();
        Self {
            device: device.clone(),
            renderer,
            state,
            frame: None,
            resources: RenderResources::default(),
            font_epoch: 0,
        }
    }
}

impl FretOverlay {
    pub(crate) fn new(ui: &Ui, kind: OverlayKind) -> Self {
        Self {
            surfaces: Rc::clone(&ui.surfaces),
            kind,
            gpu: BTreeMap::new(),
            window: None,
            recorded: Vec::new(),
            touched: Vec::new(),
        }
    }
}

impl RenderPass for FretOverlay {
    fn begin_frame(&mut self) {
        self.recorded.clear();
        self.touched.clear();
    }

    fn abort_frame(&mut self) {
        self.recorded.clear();
        let mut surfaces = self.surfaces.borrow_mut();
        for id in self.touched.drain(..) {
            if let Some(surface) = surfaces.get_mut(&id) {
                surface.presented = None;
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
        self.gpu.retain(|id, _| {
            surfaces
                .get(id)
                .is_some_and(|surface| self.kind.owns(surface.mode))
        });
        for (&id, surface) in &mut *surfaces {
            let Some(draw) = self.kind.project(surface.mode, context)? else {
                continue;
            };
            self.touched.push(id);
            let before = native_counts(context.device);
            let gpu = self
                .gpu
                .entry(id)
                .or_insert_with(|| SurfaceGpu::new(context.device));
            if gpu.device != *context.device {
                *gpu = SurfaceGpu::new(context.device);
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
            let key = PassTargetKey::new(format, depth_format, 1)
                .with_depth_compare(wgpu::CompareFunction::GreaterEqual);
            if let Some(patch) = surface.pending_patch.take() {
                let result = gpu
                    .resources
                    .stage(&gpu.renderer, context, key, &patch.resources)
                    .and_then(|staged| {
                        patch.apply(&mut surface.document).map_err(validation)?;
                        if let Some(staged) = staged {
                            gpu.resources
                                .apply(&mut gpu.renderer, &mut surface.document, staged);
                        }
                        Ok(())
                    });
                surface.reload_error = result.err().map(|error| error.to_string());
            }
            if let Some(staged) =
                gpu.resources
                    .stage(&gpu.renderer, context, key, surface.document.resources())?
            {
                gpu.resources
                    .apply(&mut gpu.renderer, &mut surface.document, staged);
            }
            if gpu.font_epoch != surface.document.font_epoch() {
                gpu.renderer.clear_glyph_atlas();
                gpu.font_epoch = surface.document.font_epoch();
            }
            let scale = draw.surface.scale_factor();
            surface
                .document
                .prepare(
                    ViewportMetrics {
                        safe_area: logical_safe_area(draw.safe_area, scale),
                        ..ViewportMetrics::new(draw.surface.logical_size())
                    },
                    scale,
                    elapsed,
                )
                .map_err(validation)?;
            gpu.frame = Some(stamp);
            gpu.state.set_target_encoding(match format {
                wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm => {
                    ColorTransfer::Srgb
                }
                _ => ColorTransfer::Linear,
            });
            let stats = gpu
                .renderer
                .prepare_with_fonts(
                    &mut gpu.state,
                    context.queue,
                    surface.document.draw_list(),
                    key,
                    draw.surface,
                    |id| surface.document.font(id),
                )
                .map_err(validation)?;
            if stats.draw_calls > 0 {
                let mut pass = if draw.depth {
                    context
                        .begin_color_pass_with_view_depth("fret.world", wgpu::LoadOp::Load)
                        .ok_or(WgpuRenderError::InvalidTarget(
                            "Fret world UI requires view depth",
                        ))?
                } else {
                    context.begin_color_pass("fret.ui", wgpu::LoadOp::Load)
                };
                if let Some(viewport) = draw.viewport {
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
                }
                gpu.renderer.render(&gpu.state, &mut pass, draw.projection);
            }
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
                self.recorded.push((
                    id,
                    UiPresentation {
                        window: window.id,
                        frame_index: stamp.1,
                        work: surface.work,
                    },
                ));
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
        self.window = Some(window.id);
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
        }
        self.recorded.retain(|&(id, presented)| {
            if presented.window != window.id || presented.frame_index != frame.frame_index() {
                return true;
            }
            if let Some(surface) = surfaces.get_mut(&id) {
                surface.presented = Some(presented);
            }
            false
        });
        if matches!(self.kind, OverlayKind::Screen) {
            let mut screen_surfaces = surfaces.values().rev().filter(|surface| {
                matches!(surface.mode, UiSurfaceMode::ScreenOverlay { .. })
                    && surface
                        .presented
                        .is_some_and(|current| current.window == window.id)
            });
            let ime = screen_surfaces
                .clone()
                .find_map(|surface| ime_state(&surface.document))
                .unwrap_or_default();
            set_ime(world, window.id, ime);
            if screen_surfaces.next().is_none() {
                clear_cursor(world, window.id);
            }
        }
        Ok(())
    }

    fn on_surface_invalidated(&mut self, world: &mut World, window: WindowId) {
        self.recorded
            .retain(|(_, previous)| previous.window != window);
        for surface in self
            .surfaces
            .borrow_mut()
            .values_mut()
            .filter(|surface| self.kind.owns(surface.mode))
        {
            if surface
                .presented
                .is_some_and(|previous| previous.window == window)
            {
                surface.presented = None;
            }
        }
        if matches!(self.kind, OverlayKind::Screen) {
            set_ime(world, window, WindowImeState::default());
            clear_cursor(world, window);
        }
    }

    fn on_surface_detached(&mut self, world: &mut World) {
        if let Some(window) = self.window.take() {
            self.on_surface_invalidated(world, window);
        }
    }
}

struct DrawSurface {
    surface: UiSurface,
    projection: [[f32; 4]; 4],
    safe_area: WindowSafeAreaInsets,
    viewport: Option<ViewportRect>,
    depth: bool,
}

impl OverlayKind {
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
            size_meters,
            resolution,
            double_sided,
            depth_test,
        } = mode
        {
            let Some(view) = context.active_view() else {
                return Ok(None);
            };
            if !size_meters.is_finite()
                || size_meters.min_element() <= 0.0
                || !transform.is_finite()
                || resolution.is_empty()
            {
                return Err(WgpuRenderError::InvalidTarget(
                    "invalid Fret world panel geometry",
                ));
            }
            let Some(camera) = view.mapping_3d() else {
                return Ok(None);
            };
            if !double_sided && !front_facing(view, transform) {
                return Ok(None);
            }
            if depth_test && context.view_depth().is_none() {
                return Err(WgpuRenderError::InvalidTarget(
                    "Fret world UI requires reverse-Z depth",
                ));
            }
            let width = resolution.width as f32;
            let height = resolution.height as f32;
            let model = transform
                * Mat4::from_scale(Vec3::new(
                    size_meters.x / width,
                    size_meters.y / height,
                    1.0,
                ));
            return Ok(Some(DrawSurface {
                surface: UiSurface::WorldSpace3D {
                    width,
                    height,
                    pixels_per_unit: 1.0,
                    model_matrix: model.to_cols_array_2d(),
                },
                projection: camera.world_to_clip_matrix().to_cols_array_2d(),
                safe_area: WindowSafeAreaInsets::default(),
                viewport: Some(view.viewport),
                depth: depth_test,
            }));
        }
        let requested = match mode {
            UiSurfaceMode::ScreenOverlay {
                target: RenderTarget::PrimaryWindow,
            } => RenderTarget::Window(WindowId::PRIMARY),
            UiSurfaceMode::ScreenOverlay { target } => target,
            UiSurfaceMode::Offscreen(image) => RenderTarget::Image(image),
            UiSurfaceMode::WorldSpace3d { .. } => return Ok(None),
        };
        if requested != context.frame.logical_target() {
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
            projection: ortho_projection(width, height),
            safe_area,
            viewport: None,
            depth: false,
        }))
    }
}

fn front_facing(view: &ExtractedView, transform: Mat4) -> bool {
    let center = transform.transform_point3(Vec3::ZERO);
    let normal = transform
        .transform_vector3(Vec3::X)
        .cross(transform.transform_vector3(Vec3::Y));
    let Some(pixel) = view.world_to_viewport_3d(center).map(Vec3::truncate) else {
        return false;
    };
    view.viewport_to_ray(pixel)
        .is_some_and(|ray| ray.direction().dot(normal) < 0.0)
}

fn logical_safe_area(insets: WindowSafeAreaInsets, scale: f32) -> Edges<f32> {
    Edges {
        left: insets.left / scale,
        top: insets.top / scale,
        right: insets.right / scale,
        bottom: insets.bottom / scale,
    }
}

fn ime_state(document: &UiDocument) -> Option<WindowImeState> {
    let area = document.tree().ime_query()?.cursor_area;
    let candidate_rect = [area.x, area.y, area.width, area.height]
        .into_iter()
        .all(f32::is_finite)
        .then(|| WindowImeRect::new([area.x, area.y], [area.width, area.height]));
    Some(WindowImeState {
        enabled: true,
        candidate_rect,
    })
}

fn set_ime(world: &mut World, id: WindowId, ime: WindowImeState) {
    if let Some((_, mut current)) = world
        .query::<(&Window, &mut WindowImeState)>()
        .iter_mut(world)
        .find(|(window, _)| window.id == id)
    {
        current.set_if_neq(ime);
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
