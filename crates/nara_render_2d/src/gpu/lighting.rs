#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::io::{self, Write};
use std::{collections::HashMap, sync::Arc};

use nara_render_core::gpu::{
    GpuAllocationId, GpuEpoch, GraphTexture, PhysicalImageRevision, premultiplied_clear_color,
};
use nara_render_core::{ExtractedView, RenderTarget, RenderViewId, ViewLoadOp};
use nara_window::WindowId;

use crate::lighting::{
    LightingBudgetCount2d, LightingSnapshot2d, MAX_DIRECTIONAL_LIGHTS_2D, MAX_LIGHT_OCCLUDERS,
    MAX_LIGHTS_2D, MAX_RASTER_DIRECTIONAL_LIGHTS_2D, MAX_RASTER_LIGHTS_2D, ViewLightingStats2d,
};

use super::admission;
use super::{RenderPassContext, RenderTargetView, WgpuRenderError};
pub(in crate::gpu) use pipelines::Pipelines;
pub(super) use pipelines::normal_entries;
pub(super) use pipelines::normal_lighting_layout;
pub(super) use resources::ShadowGrid;
use resources::ShadowViews;
use resources::{GpuView, ViewCaptureScratch, ViewData};

mod cookies;
mod pipelines;
mod resources;
mod seed_raster;
mod shadow_geometry;

pub(super) const SOURCE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const LABEL: &str = "nara.2d.lighting";
const RETAIN_VIEW_FRAMES: u64 = 2;
type ViewKey = (RenderTarget, RenderViewId);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::gpu) enum LightingTier {
    #[default]
    Tiled,
    Raster,
    Unlit,
}

impl LightingTier {
    pub(in crate::gpu) fn for_gpu(gpu: &nara_render_core::gpu::GpuContext) -> Self {
        if cookies::atlas_format(gpu).is_none() {
            return Self::Unlit;
        }
        let limits = gpu.device().limits();
        let caps = admission::limits(gpu);
        Self::select(&limits, &caps, |f| admission::formats(gpu, f))
    }

    pub(in crate::gpu) fn select(
        limits: &wgpu::Limits,
        caps: &nara_render_core::gpu::DeviceCapabilityLimits,
        formats: impl Fn(wgpu::TextureFormat) -> wgpu::TextureFormatFeatures,
    ) -> Self {
        if limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size)
            >= resources::LIGHT_BYTES
            && super::sprite_tile::forward_supported(Self::Tiled, limits, caps)
            && pipelines::tiled_supported(caps, &formats)
        {
            Self::Tiled
        } else if Self::supports_raster(limits, caps, formats) {
            Self::Raster
        } else {
            Self::Unlit
        }
    }

    fn supports_raster(
        limits: &wgpu::Limits,
        caps: &nara_render_core::gpu::DeviceCapabilityLimits,
        formats: impl Fn(wgpu::TextureFormat) -> wgpu::TextureFormatFeatures,
    ) -> bool {
        super::sprite_tile::forward_supported(Self::Raster, limits, caps)
            && Self::raster_records_supported(limits, formats)
    }

    fn raster_records_supported(
        limits: &wgpu::Limits,
        formats: impl Fn(wgpu::TextureFormat) -> wgpu::TextureFormatFeatures,
    ) -> bool {
        limits
            .max_uniform_buffer_binding_size
            .min(limits.max_buffer_size)
            >= resources::LIGHTING_UNIFORM_BYTES
            && limits.max_texture_dimension_2d >= resources::GEOMETRY_RECORD_WIDTH
            && formats(wgpu::TextureFormat::Rgba32Uint)
                .allowed_usages
                .contains(wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST)
    }

    pub(in crate::gpu) fn for_view(
        gpu: &nara_render_core::gpu::GpuContext,
        view: &ExtractedView,
        lighting: &LightingSnapshot2d,
    ) -> Self {
        let limits = gpu.device().limits();
        Self::for_gpu(gpu).with_view_limits(&limits, view, lighting, || {
            Self::supports_raster(&limits, &admission::limits(gpu), |f| {
                admission::formats(gpu, f)
            })
        })
    }

    // Standalone compositing draws a fullscreen triangle and needs no mesh vertex storage.
    fn for_composite(
        gpu: &nara_render_core::gpu::GpuContext,
        view: &ExtractedView,
        lighting: &LightingSnapshot2d,
    ) -> Self {
        let tier = Self::for_view(gpu, view, lighting);
        if tier != Self::Unlit {
            return tier;
        }
        let limits = gpu.device().limits();
        if cookies::atlas_format(gpu).is_some()
            && Self::raster_records_supported(&limits, |f| gpu.format_features(f))
            && resources::raster_view_fits(&limits, lighting.selected_occluders(true))
            && pipelines::raster_composite_supported(&admission::limits(gpu))
        {
            Self::Raster
        } else {
            Self::Unlit
        }
    }

    fn with_view_limits(
        self,
        limits: &wgpu::Limits,
        view: &ExtractedView,
        lighting: &LightingSnapshot2d,
        raster_supported: impl FnOnce() -> bool,
    ) -> Self {
        if self == Self::Unlit {
            return Self::Unlit;
        }
        if self == Self::Tiled {
            let lights = lighting.selected_lights(MAX_LIGHTS_2D, MAX_DIRECTIONAL_LIGHTS_2D);
            if resources::tiled_view_fits(
                limits,
                view.viewport,
                ShadowGrid::for_view_with_limits(view, lighting, Some(limits)),
                lights.locals.len(),
                lights.directionals.len(),
                lighting.selected_occluders(false),
            ) {
                return Self::Tiled;
            }
        }
        if raster_supported()
            && resources::raster_view_fits(limits, lighting.selected_occluders(true))
        {
            Self::Raster
        } else {
            Self::Unlit
        }
    }
}

/// Lights a premultiplied 2D layer in the view before HDR output.
#[derive(Default)]
pub struct LightPass2d {
    epoch: Option<GpuEpoch>,
    pipelines: HashMap<LightingTier, Pipelines>,
    unlit: Option<pipelines::UnlitComposite>,
    cookies: Option<cookies::CookiePipelines>,
    views: HashMap<ViewKey, Vec<GpuView>>,
    staging_data: ViewData,
    capture_scratch: ViewCaptureScratch,
    frame: u64,
    diagnostics_frame: Option<Arc<()>>,
    overflowing_views: HashMap<ViewKey, LightingOverflow>,
}

struct LightingOverflow {
    frame: u64,
    lights: bool,
    occluders: bool,
    bvh_occluders: bool,
    cookies: bool,
}

pub(super) struct LightingLayers<'a> {
    pub lit: RenderTargetView<'a>,
    pub unlit: Option<RenderTargetView<'a>>,
    pub separate_alpha: bool,
    pub shadow: Option<[GraphTexture<'a>; 2]>,
    pub residency: [Option<GpuAllocationId>; 2],
}

#[derive(Clone)]
pub(super) struct SurfaceMap {
    pub view: wgpu::TextureView,
    pub allocation: Option<GpuAllocationId>,
    pub revision: PhysicalImageRevision,
}

pub(super) struct PreparedLighting {
    key: ViewKey,
    slot: usize,
    distance: Option<wgpu::TextureView>,
    tier: LightingTier,
}

impl PreparedLighting {
    pub(super) fn tier(&self) -> LightingTier {
        self.tier
    }
}

impl LightPass2d {
    /// Starts a submission after the previous one was submitted or discarded.
    pub fn begin_frame(&mut self) {
        self.diagnostics_frame = None;
        self.frame = self.frame.saturating_add(1);
        if let Some(unlit) = &mut self.unlit {
            unlit.begin_frame();
        }
        for pipelines in self.pipelines.values_mut() {
            pipelines.begin_frame();
        }
        self.views.retain(|_, views| {
            views.retain(|view| self.frame.saturating_sub(view.last_used) <= RETAIN_VIEW_FRAMES);
            !views.is_empty()
        });
    }

    pub(super) fn finish_target(&mut self, target: RenderTarget) {
        self.overflowing_views
            .retain(|(pending, _), overflow| *pending != target || overflow.frame == self.frame);
    }

    pub(super) fn retire_target(&mut self, target: RenderTarget) {
        self.retire_targets(|pending| pending == target);
    }

    pub(super) fn retire_windows(&mut self, window: Option<WindowId>) {
        self.retire_targets(|target| {
            target
                .window_id(None)
                .is_some_and(|id| window.is_none_or(|window| window == id))
        });
    }

    fn retire_targets(&mut self, matches: impl Fn(RenderTarget) -> bool) {
        self.overflowing_views
            .retain(|(pending, _), _| !matches(*pending));
        self.views.retain(|(pending, _), _| !matches(*pending));
    }

    pub(super) fn discard_target(&mut self, target: RenderTarget) {
        for ((id, _), views) in &mut self.views {
            if *id == target {
                for view in views {
                    if view.last_used == self.frame {
                        view.shadow_valid = false;
                        view.cookies.invalidate();
                    }
                }
            }
        }
    }
    /// Discards the diagnostics and unsubmitted JFA results from a rejected submission.
    pub fn abort_frame(&mut self) {
        self.diagnostics_frame = None;
        for view in self.views.values_mut().flatten() {
            if view.last_used == self.frame {
                view.shadow_valid = false;
                view.cookies.invalidate();
            }
        }
    }

    fn ensure_epoch(&mut self, epoch: GpuEpoch) {
        if self.epoch.replace(epoch) != Some(epoch) {
            self.pipelines.clear();
            self.cookies = None;
            self.views.clear();
            self.unlit = None;
        }
    }

    /// Drops device-local pipelines, view buffers and standalone scratch.
    pub fn clear_caches(&mut self) {
        *self = Self::default();
    }

    /// Uses a bounded analytical raster pass on devices without compute.
    /// Clears or loads `context.target` and blends the lit layer within `view.viewport`.
    /// The source must be a separate, single-sampled premultiplied layer at the scene extent.
    pub fn execute(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        source: RenderTargetView<'_>,
        lighting: &LightingSnapshot2d,
    ) -> Result<(), WgpuRenderError> {
        self.execute_layers(
            context,
            view,
            LightingLayers {
                lit: source,
                residency: [None; 2],
                unlit: None,
                separate_alpha: false,
                shadow: None,
            },
            lighting,
        )
    }

    pub(super) fn execute_layers(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        mut layers: LightingLayers<'_>,
        lighting: &LightingSnapshot2d,
    ) -> Result<(), WgpuRenderError> {
        self.ensure_epoch(context.epoch);
        let tier = LightingTier::for_composite(context.gpu_context(), view, lighting);
        validate_layers(context.target, view, &layers, tier)?;
        if tier == LightingTier::Unlit {
            pipelines::UnlitComposite::admit(context.gpu_context(), context.target.format)?;
            return self
                .unlit
                .get_or_insert_with(|| pipelines::UnlitComposite::new(context.device))
                .draw(context, view, &layers, self.frame);
        }
        Pipelines::admit_composite(
            context.gpu_context(),
            context.target.format,
            tier,
            layers.separate_alpha,
        )?;
        let prepared = self.prepare_view(context, view, lighting, tier, layers.shadow.take())?;
        self.composite_prepared(context, view, &layers, &prepared)
    }

    /// Bins lights and builds the JFA field once, before a view's normal-mapped draws.
    pub(super) fn prepare_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        lighting: &LightingSnapshot2d,
        tier: LightingTier,
        shadow_views: Option<[GraphTexture<'_>; 2]>,
    ) -> Result<PreparedLighting, WgpuRenderError> {
        let rect = view.viewport;
        self.ensure_epoch(context.epoch);
        if tier == LightingTier::Unlit {
            return Err(WgpuRenderError::InvalidTarget(
                "lighting was planned on an unsupported tier",
            ));
        }
        let device_limits = context.device.limits();
        let grid = (tier == LightingTier::Tiled)
            .then(|| ShadowGrid::for_view_with_limits(view, lighting, Some(&device_limits)))
            .flatten();
        ViewData::capture_into(
            &mut self.staging_data,
            &mut self.capture_scratch,
            view,
            lighting,
            grid,
            tier,
            device_limits.max_texture_dimension_2d,
        )?;
        let target_id = context.frame.target().logical_id();
        let key = (target_id, view.id);
        let captures = self.views.entry(key).or_default();
        // Queue writes precede every command in the submission. A repeated capture of the
        // same view can reuse a slot with identical data, or a slot from an earlier submission.
        let slot = captures
            .iter()
            .position(|entry| entry.data.as_ref() == Some(&self.staging_data))
            .or_else(|| {
                captures
                    .iter()
                    .position(|entry| entry.last_used != self.frame)
            });
        let slot = slot.unwrap_or_else(|| {
            captures.push(GpuView::default());
            captures.len() - 1
        });
        let capture = &mut captures[slot];
        let cookie_budget = self.staging_data.cookies.budget();
        let update_result = capture.update(
            context,
            self.frame,
            &mut self.staging_data,
            &mut self.cookies,
        );
        self.staging_data.clear_retained_handles();
        update_result?;
        let shadow = grid.map(|grid| (grid, capture.shadow(context, grid, shadow_views)));
        let pipelines = self
            .pipelines
            .entry(tier)
            .or_insert_with(|| Pipelines::new(context.device, context.pipeline_cache(), tier));
        if tier == LightingTier::Tiled {
            pipelines.bin(context, capture, rect)?;
        }
        if let Some((grid, shadow)) = &shadow
            && !capture.shadow_valid
        {
            pipelines.shadow(context, capture, *grid, shadow)?;
            capture.shadow_valid = true;
        }
        self.record_budget(view.id, target_id, lighting, tier, cookie_budget);
        Ok(PreparedLighting {
            key,
            slot,
            distance: shadow.map(|(_, shadow)| shadow.distance),
            tier,
        })
    }

    pub(super) fn bind_surface(
        &mut self,
        context: &RenderPassContext<'_>,
        prepared: &PreparedLighting,
        layout: &wgpu::BindGroupLayout,
        draw: wgpu::BufferBinding<'_>,
        maps: [&SurfaceMap; 3],
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let capture = &self.views[&prepared.key][prepared.slot];
        self.pipelines
            .get_mut(&prepared.tier)
            .ok_or(WgpuRenderError::InvalidTarget(
                "2D lighting was not prepared",
            ))?
            .bind_surface(
                context.device,
                layout,
                capture,
                prepared.distance.as_ref(),
                draw,
                maps,
            )
    }

    pub(super) fn composite_prepared(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        layers: &LightingLayers<'_>,
        prepared: &PreparedLighting,
    ) -> Result<(), WgpuRenderError> {
        let capture = &self.views[&prepared.key][prepared.slot];
        let pipelines =
            self.pipelines
                .get_mut(&prepared.tier)
                .ok_or(WgpuRenderError::InvalidTarget(
                    "2D lighting was not prepared",
                ))?;
        let load = match view.load {
            ViewLoadOp::Clear(color) => wgpu::LoadOp::Clear(premultiplied_clear_color(color)),
            ViewLoadOp::Load | ViewLoadOp::ClearViewport(_) => wgpu::LoadOp::Load,
        };
        pipelines.composite(
            context,
            capture,
            view.viewport,
            load,
            layers,
            prepared.distance.as_ref(),
        )
    }

    fn record_budget(
        &mut self,
        view: RenderViewId,
        target: RenderTarget,
        lighting: &LightingSnapshot2d,
        tier: LightingTier,
        cookie_budget: LightingBudgetCount2d,
    ) {
        let raster = tier == LightingTier::Raster;
        let counts = crate::lighting::LightingStats2d {
            cookie_images: cookie_budget,
            ..lighting.selected_stats(raster)
        };
        let stats = ViewLightingStats2d {
            view,
            target,
            counts,
        };
        if let Some(diagnostics) = lighting.diagnostics() {
            diagnostics.record(self.diagnostics_frame.get_or_insert_default(), stats);
        }
        if self.should_warn(stats) {
            let (local_limit, directional_limit) = if raster {
                (MAX_RASTER_LIGHTS_2D, MAX_RASTER_DIRECTIONAL_LIGHTS_2D)
            } else {
                (MAX_LIGHTS_2D, MAX_DIRECTIONAL_LIGHTS_2D)
            };
            let message = format!(
                "warning[nara.2d.lighting.overflow] 2D lighting budget exceeded for view \
                 {view:?} on {target:?}. Applied {} of {} point lights ({} dropped), {} of {} \
                 spot lights ({} dropped), {} of {} directional lights ({} dropped), and {} of {} \
                 occluders ({} dropped). The Tiled BVH applied {} of {} occluders ({} dropped). \
                 The cookie atlas fit {} of {} images ({} dropped). \
                 Limits are {local_limit} local lights, \
                 {directional_limit} directional lights and {MAX_LIGHT_OCCLUDERS} occluders.",
                counts.point_lights.applied,
                counts.point_lights.submitted,
                counts.point_lights.dropped(),
                counts.spot_lights.applied,
                counts.spot_lights.submitted,
                counts.spot_lights.dropped(),
                counts.directional_lights.applied,
                counts.directional_lights.submitted,
                counts.directional_lights.dropped(),
                counts.occluders.applied,
                counts.occluders.submitted,
                counts.occluders.dropped(),
                counts.bvh_occluders.applied,
                counts.bvh_occluders.submitted,
                counts.bvh_occluders.dropped(),
                counts.cookie_images.applied,
                counts.cookie_images.submitted,
                counts.cookie_images.dropped(),
            );
            #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
            {
                use wgpu::web_sys::{
                    js_sys::{Function, Reflect, global},
                    wasm_bindgen::{JsCast, JsValue},
                };

                // Standalone render_2d builds do not enable web-sys's console feature.
                if let Ok(console) = Reflect::get(&global(), &JsValue::from_str("console"))
                    && let Ok(warn) = Reflect::get(&console, &JsValue::from_str("warn"))
                    && let Some(warn) = warn.dyn_ref::<Function>()
                {
                    let _ = warn.call1(&console, &JsValue::from_str(&message));
                }
            }
            #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
            let _ = writeln!(io::stderr().lock(), "{message}");
        }
    }

    fn should_warn(&mut self, stats: ViewLightingStats2d) -> bool {
        let key = (stats.target, stats.view);
        let lights = stats.counts.directional_lights.dropped() != 0
            || stats.counts.point_lights.dropped() != 0
            || stats.counts.spot_lights.dropped() != 0;
        let occluders = stats.counts.occluders.dropped() != 0;
        let bvh_occluders = stats.counts.bvh_occluders.dropped() != 0;
        let cookies = stats.counts.cookie_images.dropped() != 0;
        if !stats.counts.has_overflow() {
            self.overflowing_views.remove(&key);
            return false;
        }
        self.overflowing_views
            .insert(
                key,
                LightingOverflow {
                    frame: self.frame,
                    lights,
                    occluders,
                    bvh_occluders,
                    cookies,
                },
            )
            .is_none_or(|previous| {
                (lights && !previous.lights)
                    || (occluders && !previous.occluders)
                    || (bvh_occluders && !previous.bvh_occluders)
                    || (cookies && !previous.cookies)
            })
    }
}

fn validate_layers(
    target: RenderTargetView<'_>,
    view: &ExtractedView,
    layers: &LightingLayers<'_>,
    tier: LightingTier,
) -> Result<(), WgpuRenderError> {
    let mut textures = [Some(target.view.texture()), None];
    for layer in [Some(layers.lit), layers.unlit].into_iter().flatten() {
        use wgpu::TextureFormat::{Bgra8Unorm, Bgra8UnormSrgb, Rgba8Unorm, Rgba8UnormSrgb};
        let usable = layer.format == SOURCE_FORMAT
            || (tier != LightingTier::Tiled
                && matches!(
                    layer.format,
                    Rgba8Unorm | Rgba8UnormSrgb | Bgra8Unorm | Bgra8UnormSrgb
                ));
        if !usable
            || layer.extent != target.extent
            || layer.view.texture().sample_count() != 1
            || textures.contains(&Some(layer.view.texture()))
        {
            return Err(WgpuRenderError::InvalidTarget(
                "2D lighting requires distinct single-sampled color layers at the scene extent",
            ));
        }
        textures[1] = Some(layer.view.texture());
    }
    let rect = view.viewport;
    if target.view.texture().sample_count() != 1
        || rect.extent().is_empty()
        || u64::from(rect.physical_x) + u64::from(rect.physical_width)
            > u64::from(target.extent.width)
        || u64::from(rect.physical_y) + u64::from(rect.physical_height)
            > u64::from(target.extent.height)
    {
        return Err(WgpuRenderError::InvalidTarget(
            "invalid 2D lighting attachment or viewport",
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/lighting/tests.rs"]
mod tests;
