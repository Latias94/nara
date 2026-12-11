use std::{cell::RefCell, collections::HashMap, sync::Arc};

use nara_app::VirtualTime;
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget,
    ViewDimension,
    gpu::{GpuEpoch, RenderPassRegistry, WgpuRenderError},
};

use crate::{
    gpu::LightPass2d,
    lighting::LightingSnapshot2d,
    sprite_render::{
        batching::{NormalMapState, SpriteBatch, SpriteBatchKind, SpriteBatches},
        presentation::{DrawPosition, PickLiveness, PresentedTarget2d},
        subtrees::ExtractedMultiMesh2d,
    },
};

use super::lighting::{SOURCE_FORMAT, ShadowGrid};
use canvas::CanvasViews;
pub use canvas::MAX_CANVAS_GROUP_DEPTH;
use draw::{Draw, DrawGeometry, DrawSource};
use meshes::GeometryQueue;
pub use particles::GpuParticleEmitterState2d;
pub(crate) use particles::install as install_gpu_particles;
use particles::{ParticleDevice, SimulationFrame};
use pipeline::{DrawPipelineKey, DrawPipelines, Projection};
use prepare::{NativeScene, PreparedView, append_uniform};
use promotion::DrawOwners;
pub use promotion::{MaterialDrawDiagnostic2d, MaterialDrawDiagnostics2d, MaterialDrawStage2d};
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
mod view_pass;
mod view_uniform;

pub(crate) const TILE_VIEW_BYTES: u32 = std::mem::size_of::<WgpuTileView>() as u32;

/// Draws the packet's ordered 2D views into a scene attachment.
#[derive(Default)]
pub struct SpriteTilePass {
    native: RefCell<Option<NativeScene>>,
    lighting: LightPass2d,
    frame: u64,
    sprites: SpriteBatches,
    auxiliary: GeometryQueue,
    particle_device: ParticleDevice,
    particle_simulation: SimulationFrame,
    particle_time: VirtualTime,
    particle_error: Option<WgpuRenderError>,
    canvas: CanvasViews,
    uniform_bytes: Vec<u8>,
    custom_batches: Vec<Vec<usize>>,
    draw_owners: DrawOwners,
    view_lighting: Vec<ViewLighting>,
    planning: bool,
    planned_lighting: HashMap<(RenderTarget, RenderPresentationStamp), Vec<ViewLighting>>,
    prepared: Vec<PreparedView>,
    prepared_ready: bool,
    capture_picks: bool,
    shadow_extent: Option<Extent2d>,
    diagnostics: MaterialDrawDiagnostics2d,
    pick_epoch: Option<(GpuEpoch, Arc<PickLiveness>)>,
    recorded_picks: HashMap<(RenderTarget, RenderPresentationStamp), PresentedTarget2d>,
    pending_picks: HashMap<(RenderTarget, RenderPresentationStamp), PresentedTarget2d>,
}

impl SpriteTilePass {
    /// Installs the 2D view renderer and its lighting stage in the host registry.
    pub fn register(registry: &mut RenderPassRegistry) -> Result<(), WgpuRenderError> {
        registry.register_view_pass(ViewDimension::TwoD, Self::default())
    }

    fn clear_capture(&mut self) {
        self.clear_prepared();
        self.sprites = SpriteBatches::default();
        self.auxiliary.clear();
        self.canvas.clear();
        self.custom_batches.clear();
        self.draw_owners = DrawOwners::default();
        self.view_lighting.clear();
        self.recorded_picks.clear();
    }

    fn clear_prepared(&mut self) {
        self.prepared_ready = false;
        for view in &mut self.prepared {
            view.draws.clear();
            view.canvas_commands.clear();
            view.view_binding = None;
            view.canvas_uniforms = None;
            view.immediates = None;
            view.lighting = None;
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
    snapshot: Option<LightingSnapshot2d>,
    canvas: bool,
    stencil: bool,
}

impl ViewLighting {
    fn is_mixed(&self) -> bool {
        self.snapshot.is_some() && (self.has_unlit || self.has_additive || self.has_normal_maps)
    }

    fn normal_mapped(&self, batch: &SpriteBatch) -> bool {
        self.snapshot.is_some() && batch.normal_candidate()
    }

    fn normal_mapped_multi(&self, mesh: &ExtractedMultiMesh2d) -> bool {
        self.snapshot.is_some() && !matches!(mesh.normal, NormalMapState::Absent)
    }

    fn forward(&self) -> bool {
        self.canvas && self.snapshot.is_some()
    }

    fn shadow_grid(&self, view: &ExtractedView) -> Option<ShadowGrid> {
        ShadowGrid::for_view(view, self.snapshot.as_ref()?)
    }

    fn draw_target(&self, scene_format: wgpu::TextureFormat) -> (wgpu::TextureFormat, bool, bool) {
        if self.canvas {
            return (scene_format, false, false);
        }
        (
            if self.snapshot.is_some() {
                SOURCE_FORMAT
            } else {
                scene_format
            },
            self.is_mixed(),
            self.snapshot.is_some() && self.has_additive,
        )
    }
}

impl SpriteBatch {
    fn normal_candidate(&self) -> bool {
        !self.unlit
            && self.kind == SpriteBatchKind::Sprite
            && self.tile_chunk.is_none()
            && !matches!(self.normal_map, NormalMapState::Absent)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/sprite_tile/tests/mod.rs"]
mod tests;
