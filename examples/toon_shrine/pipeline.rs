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

use cache::PipelineCache;
use frame::{CapturedDraw, GpuPointLight, ToonDrawRecord};
pub use ink::InkCreasePostProcess;
use nara::{
    prelude::*,
    render_core::{ExtractedView, RenderFramePacket, RenderViewId, graph::PassId},
    render_wgpu::{
        GpuMesh, GpuMeshCache, GraphResourceKey, PooledTextureDescriptor, RenderPassContext,
        RenderViewPass, ViewGraph, ViewPassResources, ViewStepId, WgpuRenderError,
        mesh_asset::MeshKey, post_process::BindingCache, wgpu,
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

/// Multi-pass L4 Production Toon RenderViewPass.
#[derive(Default)]
pub struct ToonShrinePipeline {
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
        let sky_input = view.load.preserves_outside().then_some(prior_scene);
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
        let depth = if graph.has_shared_transient_consumer(Render3dShared::DEPTH_LABEL) {
            let (id, first) =
                graph.shared_transient(Render3dShared::DEPTH_LABEL, DEPTH, depth_desc)?;
            if first { id } else { graph.next_version(id) }
        } else {
            graph.transient(DEPTH, depth_desc)
        };

        let cel_color = graph.next_version(sky_color);
        let mut cel_writes = [cel_color, depth, depth];
        let mut cel_write_count = 2;
        if graph.has_shared_transient_consumer(Render3dShared::NORMAL_LABEL) {
            let normal_desc =
                PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba16Float);
            let (id, first) =
                graph.shared_transient(Render3dShared::NORMAL_LABEL, NORMAL, normal_desc)?;
            cel_writes[cel_write_count] = if first { id } else { graph.next_version(id) };
            cel_write_count += 1;
        }
        let mut cel_reads = [sky_color, sky_color];
        let cel_read_count = if let Some(shadow_map) = shadow_map {
            cel_reads[0] = shadow_map;
            2
        } else {
            1
        };
        graph.add_pass(
            PassId("toon.cel_main"),
            STEP_CEL,
            &cel_reads[..cel_read_count],
            &cel_writes[..cel_write_count],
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
        self.abort_frame();
        self.meshes = None;
        self.cache = None;
    }
}
