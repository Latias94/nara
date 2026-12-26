use std::{cell::RefCell, collections::HashMap, sync::Arc};

use nara_app::VirtualTime;
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget,
    RenderViewId,
    gpu::{GpuEpoch, RenderPassRegistry, WgpuRenderError},
};
use nara_render_data::{LightInfluence2d, LightingSnap2d, LocalLightOptics2d};

use crate::{
    gpu::LightPass2d,
    lighting::{LightingSnapshot2d, MAX_DIRECTIONAL_LIGHTS_2D, MAX_LIGHTS_2D},
    sprite_render::{
        batching::{NormalMapState, SpriteBatch, SpriteBatchKind, SpriteBatches},
        presentation::{DrawPosition, PickLiveness, PresentedTarget2d},
        subtrees::ExtractedMultiMesh2d,
    },
};

use super::lighting::{LightingTier, SOURCE_FORMAT, ShadowGrid};
use canvas::CanvasViews;
pub use canvas::MAX_CANVAS_GROUP_DEPTH;
use draw::{Draw, DrawGeometry, DrawSource};
use meshes::GeometryQueue;
pub use particles::GpuParticlePlayback;
pub(crate) use particles::install as install_gpu_particles;
use particles::{ParticleDevice, SimulationFrame};
use pipeline::{DrawPipelineKey, DrawPipelines, Projection};
use prepare::{NativeScene, PreparedView, append_uniform};
use promotion::DrawOwners;
pub use promotion::{
    MaterialDrawDiagnostic2d, MaterialDrawDiagnostics2d, MaterialDrawStage2d, MeshMaterialFailure2d,
};
pub use view_msaa::{MsaaDowngrade2d, ViewRasterDiagnostics2d};
use view_msaa::{ViewMsaa, ViewMsaaPipelines};
use view_uniform::WgpuTileView;

#[cfg(test)]
use {
    geometry::FrameGeometry,
    nara_ecs::World,
    nara_render_core::{RenderImage2d, ViewLoadOp, ViewportRect, gpu::RenderViewPass},
    prepare::pack_uniforms,
    view_uniform::WgpuViewUniform,
};

mod canvas;
mod draw;
mod geometry;
mod meshes;
mod multi_mesh;
mod particles;
mod pipeline;
mod prepare;
mod promotion;
mod skin;
mod textures;
mod view_msaa;
mod view_pass;
mod view_uniform;

pub(crate) const TILE_VIEW_BYTES: u32 = std::mem::size_of::<WgpuTileView>() as u32;

/// Draws the packet's ordered 2D views into a scene attachment.
#[derive(Default)]
pub struct SpriteTilePass {
    native: RefCell<Option<NativeScene>>,
    lighting: LightPass2d,
    msaa_pipelines: ViewMsaaPipelines,
    view_diagnostics: HashMap<(RenderTarget, RenderViewId), ViewRasterDiagnostics2d>,
    frame: u64,
    capture_target: Option<RenderTarget>,
    image_producers: std::collections::HashSet<RenderTarget>,
    captures: HashMap<RenderTarget, TargetCapture>,
    sprites: SpriteBatches,
    auxiliary: GeometryQueue,
    particle_device: ParticleDevice,
    particle_simulation: SimulationFrame,
    particle_time: VirtualTime,
    globals: nara_render_data::GlobalShaderParams,
    particle_error: Option<WgpuRenderError>,
    canvas: CanvasViews,
    uniform_bytes: Vec<u8>,
    uniform_usage: crate::sprite_render::capacity::Usage,
    custom_batches: Vec<Vec<usize>>,
    draw_owners: DrawOwners,
    view_lighting: Vec<ViewLighting>,
    prepared: Vec<PreparedView>,
    prepared_ready: bool,
    capture_picks: bool,
    shadow_extent: Option<Extent2d>,
    mip_demands: Vec<nara_render_core::gpu::ImageMipDemand>,
    diagnostics: MaterialDrawDiagnostics2d,
    pick_epoch: Option<(GpuEpoch, Arc<PickLiveness>)>,
    recorded_picks: HashMap<(RenderTarget, RenderPresentationStamp), PresentedTarget2d>,
    pending_picks: HashMap<(RenderTarget, RenderPresentationStamp), PresentedTarget2d>,
}

#[derive(Default)]
struct TargetCapture {
    sprites: SpriteBatches,
    auxiliary: GeometryQueue,
    particle_time: VirtualTime,
    globals: nara_render_data::GlobalShaderParams,
    particle_error: Option<WgpuRenderError>,
    canvas: CanvasViews,
    custom_batches: Vec<Vec<usize>>,
    draw_owners: DrawOwners,
    view_lighting: Vec<ViewLighting>,
    shadow_extent: Option<Extent2d>,
    mip_demands: Vec<nara_render_core::gpu::ImageMipDemand>,
}

impl TargetCapture {
    fn swap(&mut self, pass: &mut SpriteTilePass) {
        use std::mem::swap;

        swap(&mut self.sprites, &mut pass.sprites);
        swap(&mut self.auxiliary, &mut pass.auxiliary);
        swap(&mut self.particle_time, &mut pass.particle_time);
        swap(&mut self.globals, &mut pass.globals);
        swap(&mut self.particle_error, &mut pass.particle_error);
        swap(&mut self.canvas, &mut pass.canvas);
        swap(&mut self.custom_batches, &mut pass.custom_batches);
        swap(&mut self.draw_owners, &mut pass.draw_owners);
        swap(&mut self.view_lighting, &mut pass.view_lighting);
        swap(&mut self.shadow_extent, &mut pass.shadow_extent);
        swap(&mut self.mip_demands, &mut pass.mip_demands);
    }
}

impl SpriteTilePass {
    /// Installs the 2D view renderer and its lighting stage in the host registry.
    pub fn register(registry: &mut RenderPassRegistry) -> Result<(), WgpuRenderError> {
        registry.register_view_pass(nara_render_core::ViewPipelineId::RENDER_2D, Self::default())
    }

    /// Effective settings for a view recorded in the latest submission.
    pub fn view_raster_diagnostics(
        &self,
        target: RenderTarget,
        view: RenderViewId,
    ) -> Option<ViewRasterDiagnostics2d> {
        self.view_diagnostics.get(&(target, view)).copied()
    }

    fn clear_capture(&mut self) {
        self.clear_prepared();
        self.capture_target = None;
        self.captures.clear();
        self.sprites = SpriteBatches::default();
        self.auxiliary.clear();
        self.canvas.clear();
        self.custom_batches.clear();
        self.draw_owners = DrawOwners::default();
        self.view_lighting.clear();
        self.view_diagnostics.clear();
        self.recorded_picks.clear();
        self.mip_demands.clear();
    }

    fn select_capture(&mut self, target: RenderTarget) {
        if let Some(previous) = self.capture_target.replace(target)
            && previous != target
        {
            self.clear_prepared();
            let mut capture = self.captures.remove(&target).unwrap_or_default();
            capture.swap(self);
            self.captures.insert(previous, capture);
        }
    }

    fn clear_prepared(&mut self) {
        self.prepared_ready = false;
        for view in &mut self.prepared {
            view.draws.clear();
            view.canvas_commands.clear();
            view.view_binding = None;
            view.cutoffs = None;
            view.canvas_uniforms = None;
            view.lighting_uniforms = None;
            view.immediates = None;
        }
    }
}

fn pick_key(frame: &RenderFramePacket) -> (RenderTarget, RenderPresentationStamp) {
    (frame.target().logical_id(), frame.presentation_stamp())
}

#[derive(Clone, Default)]
struct ViewLighting {
    has_lit: bool,
    has_unlit: bool,
    has_additive: bool,
    has_normal_maps: bool,
    has_receiver_surfaces: bool,
    has_advanced_lighting: bool,
    snapshot: Option<LightingSnapshot2d>,
    canvas: bool,
    stencil: bool,
    tier: LightingTier,
    hdr: bool,
    msaa: ViewMsaa,
}

impl ViewLighting {
    fn composited(&self) -> bool {
        self.snapshot.is_some() && !self.forward()
    }

    fn is_mixed(&self) -> bool {
        self.composited() && (self.has_unlit || self.has_additive)
    }

    fn normal_mapped(&self, batch: &SpriteBatch) -> bool {
        self.forward() && batch.normal_candidate()
    }

    fn normal_mapped_multi(&self, mesh: &ExtractedMultiMesh2d) -> bool {
        self.forward() && !mesh.unlit && !matches!(mesh.normal, NormalMapState::Absent)
    }

    fn forward(&self) -> bool {
        self.snapshot.is_some()
            && (self.canvas
                || self.has_normal_maps
                || self.needs_neutral_snapshot()
                || self.has_advanced_lighting
                || self.lighting_tier() != LightingTier::Tiled
                || !self.hdr)
    }

    fn needs_neutral_snapshot(&self) -> bool {
        self.has_receiver_surfaces || matches!(self.msaa, ViewMsaa::X4)
    }

    fn lighting_tier(&self) -> LightingTier {
        self.tier
    }

    fn set_snapshot(&mut self, snapshot: Option<LightingSnapshot2d>) {
        self.has_advanced_lighting = snapshot.as_ref().is_some_and(|snapshot| {
            if snapshot.requires_forward()
                || !matches!(snapshot.raster().snap, LightingSnap2d::Continuous)
            {
                return true;
            }
            let lights = snapshot.selected_lights(MAX_LIGHTS_2D, MAX_DIRECTIONAL_LIGHTS_2D);
            let influence = LightInfluence2d::default();
            let optics = LocalLightOptics2d::default();
            lights
                .locals
                .iter()
                .any(|light| light.metadata.influence != influence || light.optics != optics)
                || lights
                    .directionals
                    .iter()
                    .any(|light| light.metadata.influence != influence)
        });
        self.snapshot = snapshot;
    }

    fn sample_count(&self, scene_format: wgpu::TextureFormat) -> u32 {
        self.msaa.for_format(scene_format).sample_count()
    }

    fn shadow_grid(
        &self,
        view: &ExtractedView,
        limits: Option<&wgpu::Limits>,
    ) -> Option<ShadowGrid> {
        if self.lighting_tier() != LightingTier::Tiled {
            return None;
        }
        ShadowGrid::for_view_with_limits(view, self.snapshot.as_ref()?, limits)
    }

    fn draw_target(&self, scene_format: wgpu::TextureFormat) -> (wgpu::TextureFormat, bool, bool) {
        if self.composited() {
            (SOURCE_FORMAT, self.is_mixed(), self.has_additive)
        } else {
            (scene_format, false, false)
        }
    }
}

impl SpriteBatch {
    fn normal_candidate(&self) -> bool {
        !self.unlit
            && self.kind != SpriteBatchKind::Trail
            && !matches!(self.normal_map, NormalMapState::Absent)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/sprite_tile/tests/mod.rs"]
mod tests;
