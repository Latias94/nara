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
mod presentation;
use glyphs::{FretBudget, GlyphWakes, PrewarmCursor, apply_renderer_policy};
mod resources;
use resources::{RenderAdmission, RenderResources};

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

fn release_peer_pins(states: &mut Vec<UiPassState>, wakes: &mut GlyphWakes, slot: usize) {
    states.truncate(slot + 1);
    wakes.retain_slots(states.len());
    // Earlier draws already transferred their recorded leases to the encoder.
    for peer in &mut states[..slot] {
        peer.purge_vram();
    }
}

impl SurfaceGpu {
    fn sync_renderer(
        &mut self,
        context: &GpuContext,
        budget: FretBudget,
        settings: UiTextRenderSettings,
    ) -> Result<(), WgpuRenderError> {
        // wgpu handles can have equal local IDs across independent instances.
        if self.epoch != context.epoch() {
            *self = Self::new(context, budget, settings)?;
        } else {
            self.apply_settings(settings, budget);
        }
        Ok(())
    }

    fn apply_settings(&mut self, settings: UiTextRenderSettings, budget: FretBudget) {
        let budget_changed = self.budget != budget;
        if budget_changed {
            self.budget = budget;
        }
        if self.applied_settings.world_density != settings.world_density {
            self.density = Default::default();
        }
        if budget_changed || self.applied_settings != settings {
            let shrinking = settings.atlas_budget.max_bytes
                < self.applied_settings.atlas_budget.max_bytes
                || settings.atlas_budget.max_pages < self.applied_settings.atlas_budget.max_pages;
            if shrinking || budget_changed {
                // Re-admit cached draws after a policy change. Recorded draws keep
                // their own leases when prepared pins are dropped before trimming.
                for state in &mut self.states {
                    state.purge_vram();
                }
            }
            apply_renderer_policy(&self.device, &mut self.renderer, settings, self.budget);
            if budget_changed
                || self.applied_settings.distance_field != settings.distance_field
                || self.applied_settings.atlas_budget != settings.atlas_budget
            {
                self.prewarm = None;
            }
            self.wakes.reset_stalls();
            self.applied_settings = settings;
            if shrinking {
                self.renderer.reclaim_unused_glyph_pages();
            }
        }
    }

    fn retire_unused_pass_states(&mut self, target: Option<RenderTarget>) {
        if let Some(target) = target {
            if self.prepared_targets == 0 {
                self.target_slots.retain(|(entry, _)| *entry != target);
            } else if let Some((_, slots)) = self
                .target_slots
                .iter_mut()
                .find(|(entry, _)| *entry == target)
            {
                *slots = self.prepared_targets;
            } else {
                self.target_slots.push((target, self.prepared_targets));
            }
        }
        self.trim_pass_states();
    }

    fn trim_pass_states(&mut self) {
        let retained = self
            .target_slots
            .iter()
            .map(|&(_, slots)| slots)
            .max()
            .unwrap_or(0);
        if self.states.len() > retained {
            self.wakes.reset_stalls();
        }
        self.states.truncate(retained);
        self.wakes.retain_slots(retained);
    }

    fn retire_target_pass_states(&mut self, target: RenderTarget) {
        self.target_slots.retain(|(entry, _)| *entry != target);
        self.trim_pass_states();
    }

    fn new(
        context: &GpuContext,
        budget: FretBudget,
        settings: UiTextRenderSettings,
    ) -> Result<Self, WgpuRenderError> {
        let mut renderer = budget.create_renderer(context.device(), context.adapter())?;
        apply_renderer_policy(context.device(), &mut renderer, settings, budget);
        Ok(Self {
            epoch: context.epoch(),
            device: context.device().clone(),
            renderer,
            budget,
            applied_settings: settings,
            density: Default::default(),
            wakes: Default::default(),
            prewarm: None,
            states: Vec::new(),
            prepared_targets: 0,
            target_slots: Vec::new(),
            resources: RenderResources::default(),
            backdrop_fallback: BackdropFallback::default(),
            deferred: Default::default(),
        })
    }
}

#[derive(Default)]
struct BackdropFallback {
    source: Option<DrawListCacheKey>,
    without_blur: Option<DrawList>,
}

impl BackdropFallback {
    fn draw_list<'a>(&'a mut self, source: &'a DrawList, allow_backdrop: bool) -> &'a DrawList {
        if allow_backdrop {
            return source;
        }
        let key = source.cache_key();
        if self.source != Some(key) {
            self.source = Some(key);
            // Keep the source's side tables and draw order. A zero-opacity blur is skipped by Fret.
            self.without_blur = source.commands().iter().any(|command| {
                matches!(command, DrawCmd::BackdropBlur { opacity, .. } if *opacity > 0.0)
            }).then(|| {
                let mut list = source.clone();
                for command in list.commands_mut() {
                    if let DrawCmd::BackdropBlur { opacity, .. } = command {
                        *opacity = 0.0;
                    }
                }
                list
            });
        }
        self.without_blur.as_ref().unwrap_or(source)
    }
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
        for gpu in self.gpu.values_mut() {
            // Submissions retain their own leases. Hidden surfaces may never bind again.
            gpu.resources.release_frame_owners();
            gpu.prepared_targets = 0;
            gpu.density.begin_frame();
        }
    }

    fn abort_frame(&mut self) {
        self.prepared_views.clear();
        *self.planned_views.get_mut() = Default::default();
        for gpu in self.gpu.values() {
            gpu.resources.release_frame_owners();
        }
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
        let window = context.frame.presentation_window();
        let resolution = self.layout_resolution(context.frame);
        let stamp = context.frame.presentation_stamp();
        let view = context.active_view().copied();
        if matches!(self.kind, OverlayKind::World)
            && let Some(view) = view
            && !self.prepared_views.is_empty()
            && !self.prepared_views.contains(&view)
        {
            // A host may execute a later target without calling prepare for it.
            self.prepared_views.push(view);
        }
        let budget = self.render_budget(context.gpu_context());
        let mut redraw = false;
        let mut surfaces = self.surfaces.borrow_mut();
        self.kind
            .draw_order(&surfaces, view.as_ref(), &mut self.order);
        for entry in &self.order {
            let id = entry.ui;
            let Some(surface) = surfaces.get_mut(&id) else {
                continue;
            };
            let mut density = self
                .gpu
                .get(&id)
                .filter(|gpu| {
                    gpu.epoch == context.epoch
                        && gpu.applied_settings.world_density == surface.text_settings.world_density
                })
                .map(|gpu| gpu.density)
                .unwrap_or_default();
            let (mode, draw) = if let Some(view) = view
                && matches!(surface.mode, UiSurfaceMode::WorldSpace3d { .. })
            {
                let (raster_scale, wake) =
                    density.for_panel(surface, &self.prepared_views, context.frame);
                redraw |= wake;
                let key = WorldProjectionKey {
                    raster_scale: raster_scale.to_bits(),
                    mode: surface.mode,
                    view,
                    #[cfg(feature = "world-ui")]
                    billboard: surface.world.billboard,
                    depth: context.view_depth().is_some(),
                };
                if let Some(cached) = self.projected.get(&id).filter(|c| c.key == key) {
                    (cached.mode, cached.draw)
                } else {
                    let mode = density::panel_mode(surface, &view);
                    let draw = self.kind.project(mode, context, raster_scale, None)?;
                    self.projected
                        .insert(id, WorldProjection { key, mode, draw });
                    (mode, draw)
                }
            } else {
                if !Self::targets_frame(surface, context.frame, self.primary) {
                    continue;
                }
                (
                    surface.mode,
                    self.kind.project(surface.mode, context, 1.0, resolution)?,
                )
            };
            let Some(draw) = draw else { continue };
            self.touched.push(id);
            let settings = surface.render_settings();
            let before = native_counts(context.device);
            let gpu = match self.gpu.entry(id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    entry.insert(SurfaceGpu::new(context.gpu_context(), budget, settings)?)
                }
            };
            gpu.sync_renderer(context.gpu_context(), budget, settings)?;
            gpu.density = density;
            if std::mem::take(&mut surface.reclaim_glyph_atlas) {
                gpu.prewarm = None;
                gpu.wakes.reset_stalls();
                gpu.renderer.reclaim_unused_glyph_pages();
            }
            let elapsed = context
                .frame
                .captured_time()
                .map_or(0.0, |time| time.real().delta_seconds());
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
            let key = key
                .with_sample_count(context.target.view.texture().sample_count(), &gpu.renderer)
                .map_err(validation)?;
            let prepare_layout =
                gpu.prepared_targets == 0 || matches!(self.kind, OverlayKind::Screen);
            let attachment_size = [context.target.extent.width, context.target.extent.height];
            let scissor = draw.view.map_or(
                [0, 0, attachment_size[0], attachment_size[1]],
                |(viewport, _)| {
                    [
                        viewport.physical_x,
                        viewport.physical_y,
                        viewport.physical_width,
                        viewport.physical_height,
                    ]
                },
            );
            let [x, y, width, height] = scissor.map(|value| value as f32);
            let viewport = [x, y, width, height, 0.0, 1.0];
            let admission = RenderAdmission {
                settings,
                budget: gpu.budget,
                key,
                attachment_size,
                viewport,
                surface: draw.surface,
                metrics: draw.metrics(surface.safe_area_mode),
                custom_projection: draw.view.is_some(),
                stamp,
                elapsed,
            };
            gpu.update_resources(context, admission, surface, prepare_layout)?;
            gpu.bind_frames(context, &mut surface.document)?;
            if prepare_layout {
                surface
                    .document
                    .prepare_render_frame(
                        admission.metrics,
                        admission.surface,
                        admission.elapsed,
                        admission.stamp,
                    )
                    .map_err(validation)?;
            }
            // A submission can record several views of this layout before the queue submits.
            let slot = gpu.prepared_targets;
            if slot == gpu.states.len() {
                gpu.states.push(gpu.renderer.create_pass_state());
            }
            let state = &mut gpu.states[slot];
            admission.configure_state(state);
            let list = gpu.backdrop_fallback.draw_list(
                surface.document.draw_list(),
                admission.allows_backdrop(&gpu.renderer),
            );
            let fonts = surface.document.fonts();
            let deferred = !atlas::drawable(settings);
            if !deferred
                && slot == 0
                && let Some(batch) = surface.prewarm_batch
            {
                let cursor = gpu.prewarm.get_or_insert_with(|| PrewarmCursor::new(list));
                let quota = glyphs::GlyphQuota::override_for(&mut gpu.renderer, settings, batch);
                let result = cursor.visit(list, batch, |matrix, mode, glyphs| {
                    let progress = quota
                        .renderer
                        .prewarm_glyphs(
                            context.queue,
                            fret_wgpu::GlyphPrewarmRequest::new(
                                list.font_scope(),
                                (draw.surface, matrix.to_cols_array_2d()),
                                glyphs,
                                fret_render::GlyphRunSource::Text {
                                    start: 0,
                                    count: glyphs.len() as u32,
                                },
                            )
                            .with_render_mode(admission.prewarm_mode(mode))
                            .with_budget({
                                let mut budget = fret_wgpu::GlyphPrewarmBudget::default();
                                budget.max_new_glyphs = batch.get();
                                budget
                            }),
                            fonts,
                        )
                        .map_err(validation)?;
                    if progress.pressure == GlyphAtlasPressure::BudgetExhausted {
                        return Err(validation(
                            "Glyph prewarm exhausted the surface atlas budget",
                        ));
                    }
                    Ok(())
                });
                match result {
                    Ok(true) => redraw = true,
                    done => {
                        if let Err(error) = done {
                            tracing::warn!(?id, %error, "Skipping optional glyph prewarm");
                        }
                        surface.prewarm_batch = None;
                        gpu.prewarm = None;
                    }
                }
            }
            let prepare =
                |renderer: &mut WgpuUiRenderer, state: &mut UiPassState, list: &DrawList| {
                    renderer.prepare_with(
                        state,
                        context.queue,
                        list,
                        key,
                        draw.surface,
                        admission.config(fonts),
                    )
                };
            // Overlay surfaces and views share the graph's remaining submission
            // budget. Restore the host limits even on a rejected preparation.
            let pass_budget = gpu.budget.for_pass(context.remaining_attachment_bytes());
            gpu.renderer
                .set_gpu_admission_limits(pass_budget.admission_limits(context.device));
            let stats = prepare(
                &mut gpu.renderer,
                state,
                if deferred {
                    gpu.deferred.without_text(list)
                } else {
                    list
                },
            );
            gpu.renderer
                .set_gpu_admission_limits(gpu.budget.admission_limits(context.device));
            let stats = stats.map_err(validation)?;
            let pressure = state.glyph_atlas_pressure();
            let has_deferred = state.has_deferred_glyphs() || state.has_budget_dropped_glyphs();
            if stats.draw_calls > 0 {
                let texture = context.target.view.texture();
                let backdrop = if state.backdrop_count() > 0
                    && texture.usage().contains(wgpu::TextureUsages::COPY_SRC)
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
                // Note: external `fret-wgpu` layer prepasses (backdrop blur, isolated layers)
                // encode directly onto the raw command encoder and are currently outside
                // `PassBoundary` timestamp attribution; the final composite pass below is timed.
                gpu.renderer
                    .prepare_layers_with(
                        state,
                        context.encoder,
                        fret_wgpu::LayerPrepassConfig::new(attachment_size, backdrop)
                            .with_viewport_and_scissor(viewport, scissor),
                    )
                    .map_err(validation)?;
                context
                    .charge_attachment_bytes(state.last_stats().peak_offscreen_attachment_bytes)?;
                let mut pass = if draw.depth {
                    context
                        .begin_color_pass_with_view_depth("fret.world", wgpu::LoadOp::Load)
                        .ok_or(WgpuRenderError::InvalidTarget(
                            "Fret world UI requires view depth",
                        ))?
                } else {
                    context.begin_color_pass("fret.ui", wgpu::LoadOp::Load)
                };
                pass.insert_debug_marker(if draw.depth {
                    "fret.ui.world"
                } else {
                    "fret.ui.screen"
                });
                if let Some((_, projection)) = draw.view {
                    pass.set_viewport(x, y, width, height, 0.0, 1.0);
                    let [left, top, width, height] = scissor;
                    pass.set_scissor_rect(left, top, width, height);
                    let mut pass = UiRenderPass::new(&mut pass, attachment_size)
                        .with_viewport(viewport)
                        .with_scissor(scissor);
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
            let final_stats = if stats.draw_calls > 0 {
                state.last_stats()
            } else {
                stats
            };
            // Recreating the same peer slots each frame is not forward progress.
            let retry = gpu.wakes.retry(
                slot,
                gpu.states.len() - 1,
                list.cache_key(),
                pressure,
                final_stats,
            );
            if pressure == GlyphAtlasPressure::PinnedByPeer {
                release_peer_pins(&mut gpu.states, &mut gpu.wakes, slot);
            }
            if pressure == GlyphAtlasPressure::AwaitingSubmit
                || (pressure == GlyphAtlasPressure::PinnedByPeer && slot > 0 && retry)
            {
                gpu.wakes.after_submit(context);
            } else {
                redraw |= retry;
            }
            context.record_ui_draws(final_stats.draw_calls as usize);
            let after = native_counts(context.device);
            let view_work = UiFrameWork {
                new_buffers: (after.0 - before.0).max(0),
                new_textures: (after.1 - before.1).max(0),
                instance_upload_bytes: final_stats.instance_upload_bytes,
                atlas_upload_bytes: final_stats.atlas_upload_bytes,
                draw_calls: final_stats.draw_calls,
                glyphs: list.glyphs().len(),
                atlas_rasterizations: final_stats.atlas_rasterizations,
                atlas_pages: final_stats.atlas_pages + final_stats.private_atlas_pages,
                atlas_bytes: final_stats.atlas_bytes + final_stats.private_atlas_bytes,
                glyph_evictions: final_stats.glyph_evictions,
                reclaimed_tiles: final_stats.reclaimed_tiles,
                deferred_glyph_rasters: final_stats.deferred_glyph_rasters,
                has_deferred_glyphs: deferred || has_deferred,
                glyph_atlas_pressure: if deferred {
                    crate::UiGlyphAtlasPressure::BudgetExhausted
                } else {
                    pressure.into()
                },
            };
            if slot == 0 {
                surface.work = view_work;
            } else {
                surface.work.accumulate(view_work);
            }
            gpu.prepared_targets += 1;
            if view.is_some() || window.is_some() || cfg!(feature = "ui-inspect") {
                self.recorded.push(RecordedSurface {
                    binding_generation: surface.binding_generation,
                    layout_revision: surface.document.settled_layout_revision(),
                    id,
                    target: window.map_or_else(
                        || context.frame.target().logical_id(),
                        |window| RenderTarget::Window(window.id),
                    ),
                    stamp,
                    work: view_work,
                    world: view.map(|view| WorldUiPresentation {
                        painter_depth: entry.distance,
                        view,
                        mode,
                        work: view_work,
                        layout_revision: surface.document.settled_layout_revision(),
                    }),
                    world_input_revision: surface.world_input_revision,
                });
            }
        }
        drop(surfaces);
        if redraw && let Some(waker) = context.gpu_context().callbacks().redraw_waker() {
            waker.wake();
        }
        Ok(())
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
            let world_to_clip = camera.world_to_clip_matrix();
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
                view: Some((view.viewport, world_to_clip.to_cols_array_2d())),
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
            metrics.safe_area = logical_safe_area(self.safe_area, self.surface.scale_factor());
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

pub(crate) fn window_ime(
    surfaces: &mut BTreeMap<UiId, Surface>,
    window: WindowId,
    stamp: Option<RenderPresentationStamp>,
    scale: f32,
    current: WindowImeClient,
) -> Option<(WindowImeState, WindowImeClient)> {
    let next = resolve_window_ime(surfaces, window, stamp, scale, current);
    for surface in surfaces.values_mut() {
        if let Some((_, _, client)) = surface.ime_client {
            if let Some((state, owner)) = next
                && owner == client
            {
                surface.document.inner.observation.ime = crate::UiImeSnapshot {
                    enabled: state.enabled,
                    candidate_valid: state.candidate_rect.is_some(),
                    client_current: true,
                    composing: false,
                };
            } else if client == current {
                surface.document.inner.observation.ime = Default::default();
                surface.ime_client = None;
            }
        }
    }
    next
}
fn resolve_window_ime(
    surfaces: &mut BTreeMap<UiId, Surface>,
    window: WindowId,
    stamp: Option<RenderPresentationStamp>,
    scale: f32,
    current: WindowImeClient,
) -> Option<(WindowImeState, WindowImeClient)> {
    let screen_modal = surfaces
        .iter()
        .filter(|(_, surface)| {
            surface.world.visible
                && matches!(surface.mode, UiSurfaceMode::ScreenOverlay { .. })
                && (surface.screen_owner == Some(window)
                    || surface
                        .route_owner
                        .is_some_and(|(owner, _)| owner == window))
                && surface.has_interactive_modal()
        })
        .max_by_key(|(_, surface)| surface.overlay_order())
        .map(|(&id, _)| id);
    let id = if let Some(modal_id) = screen_modal {
        surfaces
            .get(&modal_id)
            .is_some_and(|surface| surface.document.tree().focused().is_some())
            .then_some(modal_id)?
    } else {
        // Between resize and the next confirmed world frame, retain only the exact
        // editor that already owns this window. Never select a different stale panel.
        if let Some(id) = surfaces.iter().find_map(|(&id, s)| {
            (s.owns_world_ime(window, current)
                && stamp.is_none_or(|stamp| s.world_focus_presentation(window, stamp).is_none()))
            .then_some(id)
        }) {
            let surface = surfaces.get(&id)?;
            return Some((
                WindowImeState {
                    enabled: true,
                    candidate_rect: None,
                },
                surface.ime_client?.2,
            ));
        }
        let world = surfaces.iter().rev().find_map(|(&id, surface)| {
            (surface.document.tree().focused().is_some()
                && stamp
                    .is_some_and(|stamp| surface.world_focus_presentation(window, stamp).is_some()))
            .then_some(id)
        });
        world.or_else(|| {
            surfaces
                .iter()
                .filter(|(_, surface)| {
                    surface.world.visible
                        && matches!(surface.mode, UiSurfaceMode::ScreenOverlay { .. })
                        && (surface.screen_owner == Some(window)
                            || surface
                                .route_owner
                                .is_some_and(|(owner, _)| owner == window))
                        && surface.document.tree().focused().is_some()
                })
                .max_by_key(|(_, surface)| surface.overlay_order())
                .map(|(&id, _)| id)
        })?
    };
    ime_state(surfaces.get_mut(&id)?, window, stamp, scale)
}

impl Surface {
    pub(crate) fn owns_world_ime(&self, window: WindowId, current: WindowImeClient) -> bool {
        self.world.visible
            && self.world.interactive
            && matches!(self.mode, UiSurfaceMode::WorldSpace3d { .. })
            && self.world_focus.is_some_and(|(w, _)| w == window)
            && self.ime_client.is_some_and(|(occupant, node, client)| {
                let tree = self.document.tree();
                client == current
                    && occupant.is_live_in(tree)
                    && tree.ime_target_for_seat(self.document.root(), fret_core::SeatId::PRIMARY)
                        == Some(node)
            })
    }
}
fn ime_state(
    surface: &mut Surface,
    window: WindowId,
    stamp: Option<RenderPresentationStamp>,
    scale: f32,
) -> Option<(WindowImeState, WindowImeClient)> {
    let query = surface.document.ime_query()?;
    let tree = surface.document.tree().occupant_id(query.node)?;
    if !surface
        .ime_client
        .is_some_and(|(previous_tree, node, _)| previous_tree == tree && node == query.node)
    {
        surface.ime_client = Some((tree, query.node, WindowImeClient::allocate()));
    }
    let area = query.ime_anchor_rect();
    let candidate_rect = if query.clipped {
        None
    } else if matches!(surface.mode, UiSurfaceMode::WorldSpace3d { .. }) {
        stamp
            .and_then(|stamp| surface.world_focus_presentation(window, stamp))
            .and_then(|presented| project_ime_rect(&presented.view, presented.mode, area, scale))
    } else if surface.screen_owner == Some(window)
        && surface.screen_receipt.is_some_and(|r| {
            Some(r.stamp) == stamp
                && r.binding == surface.binding_generation
                && r.layout == surface.document.settled_layout_revision()
        })
    {
        [area.x, area.y, area.width, area.height]
            .into_iter()
            .all(f32::is_finite)
            .then(|| WindowImeRect::new([area.x, area.y], [area.width, area.height]))
    } else {
        None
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
    let native_focused = world
        .query::<&Window>()
        .iter(world)
        .find(|window| window.id == id)
        .is_some_and(|window| window.focused);
    let focused = world
        .get_resource::<crate::native_ui::WorldUiRoutes>()
        .map_or(native_focused, |routes| {
            routes.window_focused(id, native_focused)
        });
    if let Some((_, mut current, mut current_client)) = world
        .query::<(&Window, &mut WindowImeState, &mut WindowImeClient)>()
        .iter_mut(world)
        .find(|(window, ..)| window.id == id)
    {
        let (ime, client) = if focused {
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
#[path = "../tests/unit/overlay/mod.rs"]
mod tests;
