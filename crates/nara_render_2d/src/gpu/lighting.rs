#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::io::{self, Write};
use std::{collections::HashMap, sync::Arc};

use nara_render_core::gpu::premultiplied_clear_color;
use nara_render_core::{ExtractedView, RenderTarget, RenderViewId, ViewLoadOp};

use crate::lighting::{
    LightingSnapshot2d, MAX_LIGHT_OCCLUDERS, MAX_LIGHTS_2D, ViewLightingStats2d,
};

use super::{RenderPassContext, RenderTargetView, WgpuRenderError};
use pipelines::Pipelines;
use resources::{GpuView, ViewData};
pub(super) use resources::{ShadowGrid, ShadowViews};

mod pipelines;
mod resources;
mod seed_raster;

pub(super) const SOURCE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const LABEL: &str = "nara_2d_lighting";
const RETAIN_VIEW_FRAMES: u64 = 2;
type ViewKey = (RenderTarget, RenderViewId);

/// Lights a premultiplied 2D layer in the view before HDR output.
#[derive(Default)]
pub struct LightPass2d {
    pipelines: Option<Pipelines>,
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
    pub shadow: Option<ShadowViews>,
}

impl LightPass2d {
    /// Starts a submission after the previous one was submitted or discarded.
    pub fn begin_frame(&mut self) {
        self.diagnostics_frame = None;
        self.frame = self.frame.saturating_add(1);
        if let Some(pipelines) = &mut self.pipelines {
            pipelines.prune(self.frame);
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
        self.overflowing_views
            .retain(|(pending, _), _| *pending != target);
        self.views.retain(|(pending, _), _| *pending != target);
    }

    /// Discards the diagnostics from a rejected submission.
    pub fn abort_frame(&mut self) {
        self.diagnostics_frame = None;
        // Queue writes to the view buffers are independent of the command encoder. The tile
        // and shadow dispatches completely overwrite their outputs on the next use.
    }

    /// Drops device-local pipelines, view buffers and standalone scratch.
    pub fn clear_caches(&mut self) {
        *self = Self::default();
    }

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
        let target = context.target;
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
        let captures = self.views.entry((target_id, view.id)).or_default();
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
        let capture = if let Some(slot) = slot {
            &mut captures[slot]
        } else {
            captures.push(GpuView::default());
            captures.last_mut().expect("new lighting slot")
        };
        capture.update(context, self.frame, data)?;
        let shadow = grid.map(|grid| {
            (
                grid,
                layers
                    .shadow
                    .take()
                    .unwrap_or_else(|| capture.standalone_shadow(context, grid)),
            )
        });
        let pipelines = self
            .pipelines
            .get_or_insert_with(|| Pipelines::new(context.device));
        pipelines.bin(context, capture, rect)?;
        if let Some((grid, shadow)) = &shadow {
            pipelines.shadow(context, capture, *grid, shadow)?;
        }
        let load = match view.load {
            ViewLoadOp::Clear(color) => wgpu::LoadOp::Clear(premultiplied_clear_color(color)),
            ViewLoadOp::Load | ViewLoadOp::ClearViewport(_) => wgpu::LoadOp::Load,
        };
        pipelines.composite(
            context,
            capture,
            rect,
            load,
            &layers,
            shadow.as_ref().map(|(_, shadow)| &shadow.distance),
        )?;
        self.record_budget(view.id, target_id, lighting);
        Ok(())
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
                 spot lights ({} dropped), and {} of {} occluders ({} dropped). The shared \
                 light limit is {MAX_LIGHTS_2D} and the occluder limit is {MAX_LIGHT_OCCLUDERS}.",
                counts.point_lights.applied,
                counts.point_lights.submitted,
                counts.point_lights.dropped(),
                counts.spot_lights.applied,
                counts.spot_lights.submitted,
                counts.spot_lights.dropped(),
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
        let lights =
            stats.counts.point_lights.dropped() != 0 || stats.counts.spot_lights.dropped() != 0;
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

#[cfg(test)]
mod tests;
