#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::io::{self, Write};
use std::{collections::HashMap, sync::Arc};

use nara_render_core::gpu::{GpuAllocationId, GraphTexture, premultiplied_clear_color};
use nara_render_core::{ExtractedView, RenderTarget, RenderViewId, ViewLoadOp};
use nara_window::WindowId;

use crate::lighting::{
    LightingSnapshot2d, MAX_DIRECTIONAL_LIGHTS_2D, MAX_LIGHT_OCCLUDERS, MAX_LIGHTS_2D,
    ViewLightingStats2d,
};

use super::{RenderPassContext, RenderTargetView, WgpuRenderError};
use pipelines::Pipelines;
#[cfg(test)]
pub(super) use pipelines::normal_entries;
pub(super) use pipelines::normal_lighting_layout;
pub(super) use resources::ShadowGrid;
use resources::ShadowViews;
use resources::{GpuView, ViewData};

mod pipelines;
mod resources;
mod seed_raster;

pub(super) const SOURCE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const LABEL: &str = "nara.2d.lighting";
const RETAIN_VIEW_FRAMES: u64 = 2;
type ViewKey = (RenderTarget, RenderViewId);

/// Lights a premultiplied 2D layer in the view before HDR output.
#[derive(Default)]
pub struct LightPass2d {
    pipelines: Option<Pipelines>,
    unlit: Option<pipelines::UnlitComposite>,
    views: HashMap<ViewKey, Vec<GpuView>>,
    frame: u64,
    diagnostics_frame: Option<Arc<()>>,
    overflowing_views: HashMap<ViewKey, LightingOverflow>,
}

struct LightingOverflow {
    frame: u64,
    lights: bool,
    occluders: bool,
}

pub(super) struct LightingLayers<'a> {
    pub lit: RenderTargetView<'a>,
    pub unlit: Option<RenderTargetView<'a>>,
    pub separate_alpha: bool,
    pub shadow: Option<[GraphTexture<'a>; 2]>,
    pub residency: [Option<GpuAllocationId>; 2],
}

pub(super) struct PreparedLighting {
    key: ViewKey,
    slot: usize,
    distance: Option<wgpu::TextureView>,
}

impl LightPass2d {
    /// Starts a submission after the previous one was submitted or discarded.
    pub fn begin_frame(&mut self) {
        self.diagnostics_frame = None;
        self.frame = self.frame.saturating_add(1);
        if let Some(pipelines) = &mut self.pipelines {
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
            }
        }
    }

    /// Drops device-local pipelines, view buffers and standalone scratch.
    pub fn clear_caches(&mut self) {
        *self = Self::default();
    }

    /// Without compute, composites the input unchanged using a raster pass.
    /// Clears or loads `context.target` and blends the lit layer within `view.viewport`.
    /// `source` must be a separate, single-sampled `Rgba16Float` layer at the scene extent.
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
        validate_layers(context.target, view, &layers)?;
        // Standalone callers already rendered their sprites into a separate layer.
        // Preserve it without creating any storage-backed lighting layouts.
        if !context.gpu_context().capabilities().compute_shaders {
            if self
                .unlit
                .as_ref()
                .is_some_and(|pass| pass.device != *context.device)
            {
                self.unlit = None;
            }
            return self
                .unlit
                .get_or_insert_with(|| pipelines::UnlitComposite::new(context.device))
                .draw(context, view, layers.lit.view);
        }
        let prepared = self.prepare_view(context, view, lighting, layers.shadow.take())?;
        self.composite_prepared(context, view, &layers, &prepared)
    }

    /// Bins lights and builds the JFA field once, before a view's normal-mapped draws.
    pub(super) fn prepare_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        lighting: &LightingSnapshot2d,
        shadow_views: Option<[GraphTexture<'_>; 2]>,
    ) -> Result<PreparedLighting, WgpuRenderError> {
        let rect = view.viewport;
        let grid = ShadowGrid::for_view(view, lighting);
        let data = ViewData::capture(view, lighting, grid)?;
        if self
            .pipelines
            .as_ref()
            .is_some_and(|pipelines| &pipelines.device != context.device)
        {
            self.clear_caches();
        }
        let target_id = context.frame.target().logical_id();
        let key = (target_id, view.id);
        let captures = self.views.entry(key).or_default();
        // Queue writes precede every command in the submission. A repeated capture of the
        // same view can reuse a slot with identical data, or a slot from an earlier submission.
        let slot = captures
            .iter()
            .position(|entry| entry.data.as_ref() == Some(&data))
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
        capture.update(context, self.frame, data)?;
        let shadow = grid.map(|grid| (grid, capture.shadow(context, grid, shadow_views)));
        let pipelines = self
            .pipelines
            .get_or_insert_with(|| Pipelines::new(context.device));
        pipelines.bin(context, capture, rect)?;
        if let Some((grid, shadow)) = &shadow
            && !capture.shadow_valid
        {
            pipelines.shadow(context, capture, *grid, shadow)?;
            capture.shadow_valid = true;
        }
        self.record_budget(view.id, target_id, lighting);
        Ok(PreparedLighting {
            key,
            slot,
            distance: shadow.map(|(_, shadow)| shadow.distance),
        })
    }

    pub(super) fn bind_normal(
        &mut self,
        context: &RenderPassContext<'_>,
        prepared: &PreparedLighting,
        layout: &wgpu::BindGroupLayout,
        normal_map: &wgpu::TextureView,
        flat_normal: &wgpu::TextureView,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let capture = &self.views[&prepared.key][prepared.slot];
        self.pipelines
            .as_mut()
            .ok_or(WgpuRenderError::InvalidTarget(
                "2D lighting was not prepared",
            ))?
            .bind_normal(
                context.device,
                layout,
                capture,
                prepared.distance.as_ref().unwrap_or(flat_normal),
                normal_map,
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
        let pipelines = self
            .pipelines
            .as_mut()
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
    ) {
        let counts = lighting.stats();
        let stats = ViewLightingStats2d {
            view,
            target,
            counts,
        };
        if let Some(diagnostics) = lighting.diagnostics() {
            diagnostics.record(self.diagnostics_frame.get_or_insert_default(), stats);
        }
        if self.should_warn(stats) {
            let message = format!(
                "warning[nara.2d.lighting.overflow] 2D lighting budget exceeded for view \
                 {view:?} on {target:?}. Applied {} of {} point lights ({} dropped), {} of {} \
                 spot lights ({} dropped), {} of {} directional lights ({} dropped), and {} of {} \
                 occluders ({} dropped). Limits are {MAX_LIGHTS_2D} local lights, \
                 {MAX_DIRECTIONAL_LIGHTS_2D} directional lights and {MAX_LIGHT_OCCLUDERS} occluders.",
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
        if !lights && !occluders {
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
                },
            )
            .is_none_or(|previous| {
                (lights && !previous.lights) || (occluders && !previous.occluders)
            })
    }
}

fn validate_layers(
    target: RenderTargetView<'_>,
    view: &ExtractedView,
    layers: &LightingLayers<'_>,
) -> Result<(), WgpuRenderError> {
    let mut textures = [Some(target.view.texture()), None];
    for layer in [Some(layers.lit), layers.unlit].into_iter().flatten() {
        if layer.format != SOURCE_FORMAT
            || layer.extent != target.extent
            || layer.view.texture().sample_count() != 1
            || textures.contains(&Some(layer.view.texture()))
        {
            return Err(WgpuRenderError::InvalidTarget(
                "2D lighting requires distinct single-sampled HDR layers at the scene extent",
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
