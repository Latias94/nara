//! Multi-pass L4 Production Toon / Anime NPR Pipeline (`ToonShrinePipeline: RenderViewPass`)
//! paired with an L2 Shared-Transient Ink Crease + Comic Halftone Post-Process
//! (`InkCreasePostProcess: PostProcessPass`).
//!
//! Compiled RenderGraph steps declared per 3D view:
//! 1. `toon.shadow_map`     — 2048x2048 orthographic directional sun shadow map (`Depth32Float`)
//! 2. `toon.sky_dome`       — Stylized anime sky gradient, sun/moon halo & drifting 2-tone clouds
//! 3. `toon.cel_main`       — Hue-shifted cel ramp + shadow sampling + rim + lanterns + MRT normals
//! 4. `toon.inverted_hull`  — Welded-smooth-normal backface extrusion with colored ink outlines
//! 5. `toon.ink_crease` (L2)— Shared `"3d.depth"` + `"3d.normal"` crease lines + halftone dots

mod cache;
mod frame;
mod ink;
mod mesh;
mod passes;
mod style;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;

use cache::PipelineCache;
use frame::{CapturedDraw, GpuPointLight, ToonDrawRecord};
pub use ink::InkCreasePostProcess;
use nara::{
    prelude::*,
    render_core::{ExtractedView, RenderFramePacket, RenderViewId, graph::PassId},
    render_wgpu::{
        GpuContext, GpuEpoch, GpuMesh, GpuMeshCache, GraphResourceKey, GraphTextureHandle,
        PooledTextureDescriptor, RenderPassContext, RenderViewPass, ViewGraph, ViewPassResources,
        ViewStepId, WgpuRenderError, mesh_asset::MeshKey, post_process::BindingCache,
        premultiplied_clear_color, wgpu,
    },
};
use std::collections::HashMap;
pub use style::{TimeOfDay, ToonMaterial, ToonSettings, ToonStyle};

const DEPTH: GraphResourceKey = GraphResourceKey::new("toon", "depth");
const NORMAL: GraphResourceKey = GraphResourceKey::new("toon", "normal");
const SHADOW: GraphResourceKey = GraphResourceKey::new("toon", "shadow_map");
const STEP_SHADOW: ViewStepId = ViewStepId::new("shadow");
const STEP_SKY: ViewStepId = ViewStepId::new("sky");
const STEP_CEL: ViewStepId = ViewStepId::new("cel");
const STEP_OUTLINE: ViewStepId = ViewStepId::new("outline");

pub(crate) const SHADOW_MAP_SIZE: u32 = 2048;

struct ViewLoads {
    sky: wgpu::LoadOp<wgpu::Color>,
    preserve_aux: bool,
}

fn view_loads(load: ViewLoadOp, viewport: ViewportRect, extent: Extent2d) -> ViewLoads {
    // A full-raster clear has no seed producer. Load still reads color even at full extent.
    let full = Some(viewport) == ViewportRect::from_extent(extent);
    let sky = match load {
        ViewLoadOp::Load => wgpu::LoadOp::Load,
        ViewLoadOp::ClearViewport(_) if !full => wgpu::LoadOp::Load,
        ViewLoadOp::Clear(color) | ViewLoadOp::ClearViewport(color) => {
            wgpu::LoadOp::Clear(premultiplied_clear_color(color))
        }
    };
    ViewLoads {
        sky,
        preserve_aux: !full && load.preserves_outside(),
    }
}

fn shared_attachment(
    graph: &mut ViewGraph<'_>,
    label: &'static str,
    key: GraphResourceKey,
    descriptor: PooledTextureDescriptor,
    preserve: bool,
) -> Result<(GraphTextureHandle, Option<GraphTextureHandle>), WgpuRenderError> {
    let (prior, first) = graph.shared_transient(label, key, descriptor)?;
    Ok(if first {
        (prior, None)
    } else {
        (graph.next_version(prior), preserve.then_some(prior))
    })
}

/// Multi-pass L4 Production Toon RenderViewPass.
#[derive(Default)]
pub struct ToonShrinePipeline {
    last_epoch: Option<GpuEpoch>,
    draws: Vec<CapturedDraw>,
    point_lights: Vec<GpuPointLight>,
    settings: ToonSettings,
    meshes: Option<GpuMeshCache<MeshKey>>,
    frame: u64,
    scene_groups: BindingCache<(wgpu::Buffer, wgpu::Buffer), wgpu::BindGroup>,
    shadow_groups: BindingCache<wgpu::TextureView, wgpu::BindGroup>,
    cuts: HashMap<Entity, Option<u64>>,
    cache: Option<PipelineCache>,
    prepared_view: Option<(RenderViewId, wgpu::BindGroup)>,
    frame_meshes: Vec<GpuMesh>,
    records: Vec<ToonDrawRecord>,
}

impl ToonShrinePipeline {
    fn reset_frame(&mut self) {
        self.prepared_view = None;
        self.frame_meshes.clear();
        self.records.clear();
        self.draws.clear();
        self.point_lights.clear();
        self.cuts.clear();
    }
}

impl RenderViewPass for ToonShrinePipeline {
    fn prepare_device(&mut self, gpu: &GpuContext) {
        let current = gpu.epoch();
        if self.last_epoch.is_some_and(|previous| previous != current) {
            self.clear_caches();
        }
        self.last_epoch = Some(current);
    }

    fn needs_hdr(&self) -> bool {
        true
    }

    fn requires_linear_scene(&self) -> bool {
        true
    }

    fn begin_frame(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.frame += 1;
        if let Some(cache) = &mut self.meshes {
            cache.prune(self.frame, 2);
        }
        self.scene_groups.prune(self.frame);
        self.shadow_groups.prune(self.frame);
        self.reset_frame();
        self.capture(world, frames);
    }

    fn abort_frame(&mut self) {
        self.reset_frame();
        self.scene_groups.clear();
        self.shadow_groups.clear();
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        let extent = graph.extent();
        let shadows_on = self.settings.shadows_enabled;
        let shadow_map = if shadows_on {
            let shadow_extent =
                Extent2d::new(SHADOW_MAP_SIZE, SHADOW_MAP_SIZE).expect("valid shadow size");
            let shadow_desc = PooledTextureDescriptor {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                ..PooledTextureDescriptor::target(shadow_extent, wgpu::TextureFormat::Depth32Float)
            };
            let shadow_map = graph.transient(SHADOW, shadow_desc);
            graph.add_pass(PassId("toon.shadow_map"), STEP_SHADOW, &[], &[shadow_map]);
            Some(shadow_map)
        } else {
            None
        };

        let prior_scene = graph.scene_color();
        let sky_color = graph.next_version(prior_scene);
        let loads = view_loads(view.load, view.viewport, extent);
        let sky_input = matches!(loads.sky, wgpu::LoadOp::Load).then_some(prior_scene);
        graph.add_pass(
            PassId("toon.sky_dome"),
            STEP_SKY,
            sky_input.as_slice(),
            &[sky_color],
        );

        let depth_desc = PooledTextureDescriptor {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            ..PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Depth32Float)
        };
        let (depth, prior_depth) =
            if graph.has_shared_transient_consumer(Render3dShared::DEPTH_LABEL) {
                shared_attachment(
                    graph,
                    Render3dShared::DEPTH_LABEL,
                    DEPTH,
                    depth_desc,
                    loads.preserve_aux,
                )?
            } else {
                (graph.transient(DEPTH, depth_desc), None)
            };

        let cel_color = graph.next_version(sky_color);
        let mut cel_writes = [cel_color, depth, depth];
        let with_normals = graph.has_shared_transient_consumer(Render3dShared::NORMAL_LABEL);
        let prior_normal = if with_normals {
            let normal_desc =
                PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba16Float);
            let (normal, prior) = shared_attachment(
                graph,
                Render3dShared::NORMAL_LABEL,
                NORMAL,
                normal_desc,
                loads.preserve_aux,
            )?;
            cel_writes[2] = normal;
            prior
        } else {
            None
        };
        let inputs = [shadow_map, Some(sky_color), prior_depth, prior_normal];
        let mut cel_reads = [sky_color; 4];
        let mut cel_read_count = 0;
        for input in inputs.into_iter().flatten() {
            cel_reads[cel_read_count] = input;
            cel_read_count += 1;
        }
        graph.add_pass(
            PassId("toon.cel_main"),
            STEP_CEL,
            &cel_reads[..cel_read_count],
            &cel_writes[..2 + usize::from(with_normals)],
        );

        let outlines_on = self.settings.outlines_enabled;
        let (final_color, final_depth) = if outlines_on {
            let outline_color = graph.next_version(cel_color);
            let outline_depth = graph.next_version(depth);
            graph.add_pass(
                PassId("toon.inverted_hull"),
                STEP_OUTLINE,
                &[cel_color, depth],
                &[outline_color, outline_depth],
            );
            (outline_color, outline_depth)
        } else {
            (cel_color, depth)
        };

        graph.set_scene_color(final_color);
        graph.set_view_depth(final_depth);
        Ok(())
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        if self
            .prepared_view
            .as_ref()
            .is_none_or(|(id, _)| *id != view.id)
        {
            self.prepared_view = None;
            let (metadata, scene_bg) = self.prepare_view_gpu_data(context, view)?;
            context.publish_view_frame_context_3d(view.id, metadata);
            self.prepared_view = Some((view.id, scene_bg));
        }
        self.record_step(context, view, step, pass)
    }

    fn clear_caches(&mut self) {
        // Device migration can occur with a valid CPU capture still awaiting recording.
        self.last_epoch = None;
        self.prepared_view = None;
        self.frame_meshes.clear();
        self.scene_groups.clear();
        self.shadow_groups.clear();
        self.meshes = None;
        self.cache = None;
    }
}
