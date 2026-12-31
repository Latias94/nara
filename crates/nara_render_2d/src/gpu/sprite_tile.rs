use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};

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

pub(super) fn forward_requirements(
    tier: LightingTier,
) -> nara_render_core::gpu::PipelineRequirements {
    use nara_render_core::gpu::{PipelineRequirements, PipelineRequirementsExt};
    PipelineRequirements::from_bind_group_layouts(&[
        &textures::sprite_entries(),
        &[],
        &Projection::MultiMesh.view_entries(false),
        &super::lighting::normal_entries(tier),
    ])
}

pub(crate) const TILE_VIEW_BYTES: u32 = std::mem::size_of::<WgpuTileView>() as u32;

#[cfg(all(test, not(target_family = "wasm")))]
type DrawInspection = fn(&SpriteBatches, &[PreparedView], &RenderFramePacket, Projection);

type PipelinePlan = (RenderTarget, usize, ExtractedView, wgpu::TextureFormat);

#[derive(Default)]
struct PlannedPipelines(Mutex<Vec<PipelinePlan>>);

impl PlannedPipelines {
    fn borrow_mut(&self) -> MutexGuard<'_, Vec<PipelinePlan>> {
        self.0.lock().expect("pipeline planning failed")
    }

    fn get_mut(&mut self) -> &mut Vec<PipelinePlan> {
        self.0.get_mut().expect("pipeline planning failed")
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn sprite_tile_pass_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<SpriteTilePass>();
}

/// Draws the packet's ordered 2D views into a scene attachment.
#[derive(Default)]
pub struct SpriteTilePass {
    native: Option<NativeScene>,
    lighting: LightPass2d,
    msaa_pipelines: ViewMsaaPipelines,
    view_diagnostics: HashMap<(RenderTarget, RenderViewId), ViewRasterDiagnostics2d>,
    frame: u64,
    active_target: Option<RenderTarget>,
    image_producers: std::collections::HashSet<RenderTarget>,
    captures: HashMap<RenderTarget, CapturedTarget2d>,
    recycled_captures: Vec<CapturedTarget2d>,
    planned_pipelines: PlannedPipelines,
    empty_sprites: SpriteBatches,
    empty_scene: crate::sprite_render::scene::ExtractedScene2d,
    particle_device: ParticleDevice,
    particle_simulation: SimulationFrame,
    uniform_bytes: Vec<u8>,
    uniform_usage: crate::sprite_render::capacity::Usage,
    prepared: Vec<PreparedView>,
    prepared_ready: bool,
    #[cfg(all(test, not(target_family = "wasm")))]
    inspect_draws: Option<DrawInspection>,
    pick_epoch: Option<(GpuEpoch, Arc<PickLiveness>)>,
    recorded_picks: HashMap<(RenderTarget, RenderPresentationStamp), PresentedTarget2d>,
    pending_picks: HashMap<(RenderTarget, RenderPresentationStamp), PresentedTarget2d>,
}

#[derive(Default)]
struct CapturedTarget2d {
    planned: bool,
    capture_picks: bool,
    diagnostics: Option<MaterialDrawDiagnostics2d>,
    raster: Vec<(RenderViewId, ViewRasterDiagnostics2d)>,
    sprites: SpriteBatches,
    auxiliary: GeometryQueue,
    particle_time: VirtualTime,
    globals: nara_render_data::GlobalShaderParams,
    geometry_error: Option<WgpuRenderError>,
    canvas: CanvasViews,
    custom_batches: Vec<Vec<usize>>,
    draw_owners: DrawOwners,
    view_lighting: Vec<ViewLighting>,
    shadow_extent: Option<Extent2d>,
    mip_demands:
        HashMap<nara_asset::image::ImageContentHash, nara_render_core::gpu::ImageMipDemand>,
}

impl CapturedTarget2d {
    fn clear(&mut self, empty: &SpriteBatches) {
        self.planned = false;
        self.capture_picks = false;
        self.diagnostics = None;
        self.raster.clear();
        self.sprites.clone_from(empty);
        self.auxiliary.clear();
        self.particle_time = Default::default();
        self.globals = Default::default();
        self.geometry_error = None;
        self.canvas.clear();
        for batches in &mut self.custom_batches {
            batches.clear();
        }
        self.draw_owners.clear();
        self.view_lighting.clear();
        self.shadow_extent = None;
        self.mip_demands.clear();
    }
}

impl SpriteTilePass {
    /// Installs the 2D view renderer and its lighting stage in the host registry.
    pub fn register(registry: &mut RenderPassRegistry) -> Result<(), WgpuRenderError> {
        registry.register_view_pass(nara_render_core::ViewPipelineId::RENDER_2D, Self::default())
    }

    /// Device or capacity constraint that skipped GPU particles during the latest extraction.
    pub fn gpu_particle_skip(&self) -> Option<WgpuRenderError> {
        self.particle_device.prepared()?.skip.clone()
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
        self.active_target = None;
        self.planned_pipelines.get_mut().clear();
        for (_, mut capture) in self.captures.drain() {
            capture.clear(&self.empty_sprites);
            self.recycled_captures.push(capture);
        }
    }

    fn select_capture(&mut self, target: RenderTarget) {
        if self.active_target.replace(target) != Some(target) {
            self.clear_prepared();
        }
    }

    #[cfg(test)]
    fn active(&self) -> &CapturedTarget2d {
        &self.captures[&self.active_target.expect("selected 2D target")]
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
    destination_dependent: bool,
    has_normal_maps: bool,
    has_receiver_surfaces: bool,
    has_advanced_lighting: bool,
    snapshot: Option<LightingSnapshot2d>,
    canvas: bool,
    stencil: Option<wgpu::TextureFormat>,
    tier: LightingTier,
    hdr: bool,
    msaa: ViewMsaa,
    projections: crate::msaa_plan::ProjectionKinds,
    color_plan: std::cell::Cell<Option<crate::msaa_plan::ColorPlan2d>>,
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
            && (self.destination_dependent
                || self.canvas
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
