use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry},
    sync::Arc,
};

use fret_core::layout::{Edges, ViewportMetrics};
use fret_render::{DrawCmd, DrawList, DrawListCacheKey, UiSurface};
use fret_wgpu::{
    BackdropSource, GlyphAtlasPressure, PassTargetKey, UiPassState, UiRenderPass, WgpuUiRenderer,
};
use nara_core::{Mat3, Mat4, Vec2, Vec3, Vec4};
use nara_ecs::{DetectChangesMut, World};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget, ViewportRect,
    gpu::{
        GpuContext, GpuEpoch, RenderPass, RenderPassContext, RenderPresentationHook,
        WgpuRenderError, wgpu,
    },
};
use nara_render_data::RenderLayers;

use nara_window::{
    Window, WindowCursorHint, WindowId, WindowImeClient, WindowImeRect, WindowImeState,
    WindowResolution, WindowSafeAreaInsets,
};

#[cfg(feature = "world-ui")]
use crate::world_ui::{BillboardCamera, billboard_transform};
use crate::{
    Ui, UiFrameWork, UiId, UiSafeAreaMode, UiSurfaceMode, UiTextRenderSettings,
    WorldUiPresentation, surface::Surface,
};

mod atlas;
mod density;
mod glyphs;
mod gpu;
mod ime;
mod presentation;
mod resources;

use glyphs::{FretBudget, GlyphWakes, PrewarmCursor, apply_renderer_policy};
pub use glyphs::{
    UiGlyphPrewarmBudget, UiGlyphPrewarmPlanTelemetry, UiGlyphPrewarmPriority, UiGlyphPrewarmQueue,
    UiGlyphPrewarmReport, UiGlyphPrewarmStatus, UiGlyphWarmupPlan,
};
#[cfg(test)]
use gpu::release_peer_pins;
use gpu::{BackdropFallback, RenderAdmission};
pub(crate) use ime::{PrimaryImeResolution, resolve_primary_ime, window_ime};
use ime::{clear_cursor, set_ime, window_is_focused};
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
    surfaces: Arc<crate::surface::SurfaceStore>,
    kind: OverlayKind,
    gpu: HashMap<UiId, SurfaceGpu>,
    host_budget: Option<FretBudget>,
    primary: Option<WindowId>,
    capture_windows: HashMap<WindowId, WindowResolution>,
    adapter_budget: Option<(GpuEpoch, FretBudget)>,
    windows: BTreeSet<WindowId>,
    recorded: Vec<RecordedSurface>,
    pending: HashMap<(WindowId, RenderPresentationStamp), Vec<RecordedSurface>>,
    pending_hud: HashMap<(WindowId, RenderPresentationStamp), crate::world_hud::HudPresentation>,
    touched: Vec<UiId>,
    order: Vec<PanelOrder>,
    projected: HashMap<UiId, WorldProjection>,
    planned_views: std::cell::RefCell<density::PlannedViews>,
    prepared_views: Vec<ExtractedView>,
    prewarm_queue: Option<UiGlyphPrewarmQueue>,
}

struct RecordedSurface {
    binding_generation: u64,
    layout_revision: u64,
    id: UiId,
    target: RenderTarget,
    stamp: RenderPresentationStamp,
    work: UiFrameWork,
    world: Option<WorldUiPresentation>,
    world_input_revision: u64,
}

struct SurfaceGpu {
    residency: Vec<nara_render_core::gpu::ResidentBytes>,
    residency_generation: u64,
    epoch: GpuEpoch,
    device: wgpu::Device,
    renderer: WgpuUiRenderer,
    budget: FretBudget,
    applied_settings: UiTextRenderSettings,
    density: density::PanelDensity,
    wakes: GlyphWakes,
    prewarm: Option<PrewarmCursor>,
    states: Vec<UiPassState>,
    prepared_targets: usize,
    target_slots: Vec<(RenderTarget, usize)>,
    resources: RenderResources,
    backdrop_fallback: BackdropFallback,
    deferred: atlas::DeferredGlyphs,
}

impl FretOverlay {
    fn render_budget(&mut self, context: &GpuContext) -> FretBudget {
        if let Some(budget) = self.host_budget {
            return budget;
        }
        if let Some((cached, budget)) = self.adapter_budget
            && cached == context.epoch()
        {
            return budget;
        }
        let budget = FretBudget::for_adapter(context.adapter());
        self.adapter_budget = Some((context.epoch(), budget));
        budget
    }

    // Capture images inherit layout metrics only. They never publish window input or IME state.
    fn layout_resolution(&self, frame: &RenderFramePacket) -> Option<WindowResolution> {
        frame
            .presentation_window()
            .map(|window| window.resolution)
            .or_else(|| self.capture_windows.get(&frame.source_window()?).copied())
    }

    fn targets_frame(
        surface: &Surface,
        frame: &RenderFramePacket,
        primary: Option<WindowId>,
    ) -> bool {
        // An adapted window keeps its source identity even on an image attachment.
        let primary = if frame.logical_target() == RenderTarget::PrimaryWindow {
            frame.source_window()
        } else {
            primary
        };
        surface
            .mode
            .overlay_target(primary)
            .is_none_or(|target| target == frame.temporal_target())
    }

    pub(crate) fn new(ui: &Ui, kind: OverlayKind) -> Self {
        Self {
            surfaces: Arc::clone(&ui.surfaces),
            kind,
            gpu: HashMap::new(),
            host_budget: None,
            primary: None,
            capture_windows: HashMap::new(),
            adapter_budget: None,
            windows: BTreeSet::new(),
            recorded: Vec::new(),
            pending: HashMap::new(),
            pending_hud: HashMap::new(),
            touched: Vec::new(),
            order: Vec::new(),
            projected: HashMap::new(),
            planned_views: Default::default(),
            prepared_views: Vec::new(),
            prewarm_queue: None,
        }
    }
}

impl Ui {
    /// A standalone screen pass for hosts that manage their own render registry.
    pub fn screen_overlay_pass(&self) -> impl RenderPass + use<> {
        FretOverlay::new(self, OverlayKind::Screen)
    }
}
impl RenderPass for FretOverlay {
    fn reactive_alpha_layer(&self) -> bool {
        matches!(self.kind, OverlayKind::World)
    }
    fn writes_reactive_mask(&self, plan: &nara_render_core::gpu::ResolvedViewPlan) -> bool {
        use nara_render_core::gpu::ReconstructionMode::*;
        matches!(self.kind, OverlayKind::World)
            && matches!(
                plan.reconstruction,
                BuiltinTier0 | BuiltinTier1 | External(_)
            )
    }
    #[cfg(not(target_family = "wasm"))]
    fn pipelined_transfer(
        &self,
    ) -> Option<nara_render_core::gpu::post_process::RenderPassTransfer> {
        Some(|pass| {
            let pass: Box<dyn std::any::Any> = pass;
            pass.downcast::<Self>().expect("registered pass type")
        })
    }

    fn is_active_for_view(&self, _: &World, _: &RenderFramePacket, view: &ExtractedView) -> bool {
        // Projected HUD labels are presented by the screen overlay.
        matches!(self.kind, OverlayKind::Screen)
            || self
                .surfaces
                .borrow()
                .values()
                .any(|surface| self.kind.visible_in(surface, Some(view)))
    }

    fn frame_image_reads(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        read: &mut dyn FnMut(nara_asset::Handle<nara_asset::RenderImage2d>),
    ) -> Result<(), WgpuRenderError> {
        if matches!(self.kind, OverlayKind::World) {
            self.planned_views.borrow_mut().observe(frame);
        }
        let primary = world
            .get_resource::<nara_window::PrimaryWindowId>()
            .map(|id| id.0);
        for surface in self.surfaces.borrow().values().filter(|s| match self.kind {
            OverlayKind::World => frame
                .composited_views()
                .iter()
                .any(|view| self.kind.visible_in(s, Some(view))),
            OverlayKind::Screen => self.kind.visible_in(s, None),
        }) {
            if !Self::targets_frame(surface, frame, primary) {
                continue;
            }
            for resources in std::iter::once(surface.document.resources())
                .chain(surface.pending_patch.iter().map(|p| &p.resources))
            {
                for &h in resources.frames.values() {
                    read(h)
                }
            }
        }
        Ok(())
    }
    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        self.host_budget = Some(FretBudget::from_world(world));
        self.prewarm_queue = world.get_resource::<UiGlyphPrewarmQueue>().cloned();
        if let Some(queue) = self.prewarm_queue.as_ref() {
            let surfaces = self.surfaces.borrow();
            queue.prune_unmounted_surfaces(|id| surfaces.contains_key(&id));
        }
        self.primary = world
            .get_resource::<nara_window::PrimaryWindowId>()
            .map(|id| id.0);
        if matches!(self.kind, OverlayKind::Screen)
            && frame.presentation_window().is_none()
            && frame.source_window().is_some()
        {
            self.capture_windows.clear();
            if let Some(mut windows) = world.try_query::<&Window>() {
                self.capture_windows.extend(
                    windows
                        .iter(world)
                        .map(|window| (window.id, window.resolution)),
                );
            }
        }
        if matches!(self.kind, OverlayKind::World) {
            if self.prepared_views.is_empty() {
                self.planned_views
                    .get_mut()
                    .take_for(frame, &mut self.prepared_views);
            }
            for view in frame.composited_views() {
                if !self.prepared_views.contains(view) {
                    self.prepared_views.push(*view);
                }
            }
        }
    }

    fn atlas_owner(&self) -> Option<(usize, u64)> {
        // Each kind exclusively owns its modes, even across remounts and mode changes.
        Some((Arc::as_ptr(&self.surfaces) as usize, self.kind as u64))
    }

    fn atlas_mounts(&self, visit: &mut dyn FnMut(usize, u64, bool, u64)) {
        let table = Arc::as_ptr(&self.surfaces) as usize;
        for (id, surface) in self.surfaces.borrow().iter() {
            let settings = surface.text_settings;
            visit(
                table,
                id.0,
                matches!(surface.mode, UiSurfaceMode::ScreenOverlay { .. }),
                if atlas::drawable(settings) {
                    settings.atlas_budget.max_bytes
                } else {
                    0
                },
            );
        }
    }
    fn apply_atlas_shares(&mut self, share: &dyn Fn(usize, u64) -> u64) {
        let table = Arc::as_ptr(&self.surfaces) as usize;
        let mut surfaces = self.surfaces.borrow_mut();
        for (id, surface) in surfaces.iter_mut() {
            let mut budget = surface.text_settings.atlas_budget;
            let allocation = share(table, id.0);
            budget.max_bytes = if allocation < nara_render_core::gpu::MIN_GLYPH_ATLAS_BYTES {
                0
            } else {
                allocation
            };
            surface.effective_atlas_budget = budget;
        }
        self.gpu.retain(|id, gpu| {
            let Some(surface) = surfaces.get(id).filter(|s| self.kind.owns(s.mode)) else {
                return false;
            };
            // Density changes must still be observed during panel projection.
            gpu.apply_settings(
                UiTextRenderSettings {
                    atlas_budget: surface.effective_atlas_budget,
                    ..gpu.applied_settings
                },
                gpu.budget,
            );
            true
        });
    }

    fn begin_frame(&mut self) {
        self.prepared_views.clear();
        self.recorded.clear();
        self.touched.clear();
        let surfaces = self.surfaces.borrow();
        self.projected.retain(|id, _| surfaces.contains_key(id));
        self.gpu.retain(|id, _| {
            surfaces
                .get(id)
                .is_some_and(|surface| self.kind.owns(surface.mode))
        });
        if let Some(queue) = self.prewarm_queue.as_ref() {
            queue.prune_unmounted_surfaces(|id| surfaces.contains_key(&id));
        }
        for gpu in self.gpu.values_mut() {
            gpu.prepared_targets = 0;
            gpu.density.begin_frame();
        }
    }

    fn abort_frame(&mut self) {
        self.prepared_views.clear();
        *self.planned_views.get_mut() = Default::default();
        self.recorded.clear();
        self.retire_unused_pass_states(None);
        let mut surfaces = self.surfaces.borrow_mut();
        for id in self.touched.drain(..) {
            if matches!(self.kind, OverlayKind::Screen)
                && let Some(surface) = surfaces.get_mut(&id)
            {
                surface.presented = None;
            }
        }
    }

    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        self.draw(context)
    }

    fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
        Some(self)
    }

    fn clear_caches(&mut self) {
        self.gpu.clear();
        self.capture_windows.clear();
        self.projected.clear();
        self.pending.clear();
        self.pending_hud.clear();
        self.abort_frame();
        if matches!(self.kind, OverlayKind::World) {
            for surface in self
                .surfaces
                .borrow_mut()
                .values_mut()
                .filter(|surface| self.kind.owns(surface.mode))
            {
                surface.presented = None;
                surface.invalidate_world_input();
            }
        }
    }
}

impl FretOverlay {
    fn retire_unused_pass_states(&mut self, target: Option<RenderTarget>) {
        for gpu in self.gpu.values_mut() {
            gpu.retire_unused_pass_states(target);
        }
    }

    fn retire_target_pass_states(&mut self, target: RenderTarget) {
        for gpu in self.gpu.values_mut() {
            gpu.retire_target_pass_states(target);
        }
    }
}

// Keep one projection per panel. Recheck overlapping cameras and depth attachments
// independently. Layout, input, uploads and presentation continue to use live state.
#[derive(PartialEq)]
struct WorldProjectionKey {
    mode: UiSurfaceMode,
    raster: (ViewportRect, Vec2),
    view: ExtractedView,
    #[cfg(feature = "world-ui")]
    billboard: crate::WorldUiBillboard,
    raster_scale: u32,
    depth: bool,
}
struct WorldProjection {
    key: WorldProjectionKey,
    mode: UiSurfaceMode,
    draw: Option<DrawSurface>,
}

#[derive(Clone, Copy)]
struct DrawSurface {
    surface: UiSurface,
    safe_area: WindowSafeAreaInsets,
    view: Option<(ViewportRect, [[f32; 4]; 4])>,
    depth: bool,
}

impl OverlayKind {
    fn visible_in(self, surface: &Surface, view: Option<&ExtractedView>) -> bool {
        self.owns(surface.mode)
            && surface.world.visible
            && match self {
                Self::Screen => true,
                Self::World => view.is_some_and(|v| {
                    v.mapping_3d().is_some()
                        && surface.world.layers.is_none_or(|layers| {
                            layers.intersects(RenderLayers::from(v.view_layers))
                        })
                }),
            }
    }
    fn draw_order(
        self,
        surfaces: &BTreeMap<UiId, Surface>,
        view: Option<&ExtractedView>,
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
            .filter(|(_, surface)| self.visible_in(surface, view))
        {
            let (depth_test, distance) = match surface.mode {
                UiSurfaceMode::WorldSpace3d {
                    transform,
                    depth_test,
                    ..
                } => {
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
            order.sort_unstable_by_key(|entry| surfaces[&entry.ui].overlay_order());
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

    #[cfg(all(test, any(feature = "fret-source", feature = "fret-authoring")))]
    pub(crate) fn assert_raster_alignment(context: &RenderPassContext<'_>, view: &ExtractedView) {
        let metadata = context.view_frame_context_3d(view.id).unwrap();
        let (viewport, pixels) = Self::raster(context, view);
        assert_eq!(viewport, metadata.viewport);
        assert_eq!(pixels, metadata.jitter_pixels);
        let projection = Self::projection(
            view.mapping_3d().unwrap().world_to_clip_matrix(),
            viewport,
            pixels,
        );
        assert_eq!(projection, metadata.view_proj);
    }
    fn projection(stable: Mat4, viewport: ViewportRect, pixels: Vec2) -> Mat4 {
        let jitter = pixels * Vec2::new(2., -2.) / viewport.extent().as_vec2();
        Mat4::from_translation(jitter.extend(0.)) * stable
    }
    fn raster(
        context: &RenderPassContext<'_>,
        view: &nara_render_core::ExtractedView,
    ) -> (ViewportRect, Vec2) {
        let plan = context.resolved_view_plan();
        let viewport = plan.map_or(view.viewport, |p| p.resolution.render_rect);
        let jitter = context
            .view_frame_context_3d(view.id)
            .map(|c| c.jitter_pixels)
            .or_else(|| plan.map(|p| p.sampling.current.jitter_pixels))
            .unwrap_or_default();
        (viewport, jitter)
    }
    fn project(
        self,
        mode: UiSurfaceMode,
        context: &RenderPassContext<'_>,
        raster_scale: f32,
        resolution: Option<WindowResolution>,
    ) -> Result<Option<DrawSurface>, WgpuRenderError> {
        if !self.owns(mode) {
            return Ok(None);
        }
        if let UiSurfaceMode::WorldSpace3d {
            transform,
            size_meters,
            depth_test,
            ..
        } = mode
        {
            let Some(view) = context.active_view() else {
                return Ok(None);
            };
            let Some((surface, double_sided)) = mode.world_surface_with_raster_scale(raster_scale)
            else {
                return Ok(None);
            };
            let Some(camera) = view.mapping_3d() else {
                return Ok(None);
            };
            let (viewport, pixels) = Self::raster(context, view);
            let world_to_clip = Self::projection(camera.world_to_clip_matrix(), viewport, pixels);
            if !panel_visible(world_to_clip * transform, size_meters)
                || (!double_sided && !front_facing(world_to_clip, transform))
            {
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
                view: Some((viewport, world_to_clip.to_cols_array_2d())),
                depth: depth_test,
            }));
        }
        let (scale, safe_area) = match resolution {
            Some(resolution) => (resolution.scale_factor as f32, resolution.safe_area_insets),
            None => (1.0, WindowSafeAreaInsets::default()),
        };
        if !scale.is_finite() || scale <= 0.0 {
            return Err(WgpuRenderError::InvalidTarget(
                "Fret UI requires a positive scale factor",
            ));
        }
        let width = context.target.extent.width as f32 / scale;
        let height = context.target.extent.height as f32 / scale;
        let surface = match resolution {
            Some(_) => UiSurface::ScreenOverlay {
                width,
                height,
                scale_factor: scale,
            },
            None => UiSurface::Offscreen {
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
            metrics = metrics.with_safe_area(logical_safe_area(
                self.safe_area,
                self.surface.scale_factor(),
            ));
        }
        metrics
    }
}

fn panel_visible(clip: Mat4, size: Vec2) -> bool {
    let x = clip.x_axis * (size.x * 0.5);
    let y = clip.y_axis * (size.y * 0.5);
    let c = clip.w_axis;
    let corners = [c - x - y, c + x - y, c - x + y, c + x + y];
    // Cull only when all four points are outside the same homogeneous plane.
    !(corners.iter().all(|p| p.x < -p.w)
        || corners.iter().all(|p| p.x > p.w)
        || corners.iter().all(|p| p.y < -p.w)
        || corners.iter().all(|p| p.y > p.w)
        || corners.iter().all(|p| p.z < 0.)
        || corners.iter().all(|p| p.z > p.w))
}
#[test]
fn panel_clip_keeps_straddling_and_enclosing_quads() {
    assert!(panel_visible(Mat4::IDENTITY, Vec2::splat(4.)));
    assert!(panel_visible(Mat4::from_translation(Vec3::X), Vec2::ONE));
    assert!(!panel_visible(
        Mat4::from_translation(2. * Vec3::X),
        Vec2::ONE
    ));
    assert!(!panel_visible(Mat4::from_translation(-Vec3::Z), Vec2::ONE));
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

fn validation(error: impl std::fmt::Display) -> WgpuRenderError {
    WgpuRenderError::Validation(error.to_string())
}

#[cfg(test)]
#[path = "../tests/unit/overlay/mod.rs"]
mod tests;
