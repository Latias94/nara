use nara_render_core::gpu::{
    BufferGrowth, GpuByteBudget, GpuEpoch, MeteredAllocation, RenderMemoryBudget,
    ResidencyBindGroupCache, ResidentBuffer, ViewResourceMap,
};
use std::{collections::HashMap, sync::Arc};

use bytemuck::{Pod, Zeroable};
use nara_app::VirtualTime;
use nara_asset::{
    AssetSnapshots,
    image::ImageAsset,
    model::{Indices, MeshAsset, MeshTopology},
};
use nara_core::{Mat4, Vec3};
use nara_ecs::{CachedQuery, Entity, EntityRef, World, bevy_ecs::world::WorldId};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId,
    ViewDimension,
    gpu::{
        BindGroupKind, GpuMeshIndexBuffer, RasterPipeline, WgpuRenderError, bind_group_with_kind,
        create_compute_pipeline, depth_state, mesh_asset::Vertex, sampler_binding,
        sampler_layout_entry, texture_binding,
    },
};
use nara_render_data::{
    GlobalShaderParams, GpuParticleDimension, GpuParticlePlayback, GpuParticlePlaybackMode,
    RenderLayers,
};
use nara_render_data_3d::gpu_particles3d::GpuParticleSpawnClock;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

use crate::{
    GpuParticleAtlas3d, GpuParticleMesh3d, GpuParticleRenderer3d,
    authored::particle_slot,
    shader::builtin::GPU_PARTICLES,
    vfx::{
        GpuParticleEmitter3d, GpuParticleSpawnShape3d, VfxBlendMode, nonnegative,
        rebase::ParticleOrigin, visible_color,
    },
};
use nara_render_3d::{
    FeatureHook, FeatureTextureRead, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView,
    WindField3d, WorldFieldShared,
    view_fog::{froxel_lut_entry, froxel_lut_layout},
};

use super::blend_state;
mod collision;
mod fields;
mod residency;
#[cfg(test)]
use residency::retain_hidden;
use residency::{HiddenPool, fits};
mod params;
use params::*;
mod pipelines;
#[cfg(test)]
pub(super) use pipelines::expansion_entries;
pub(super) use pipelines::particle_layout_entries;
use pipelines::*;
mod pool;
use pool::*;
mod draw;
use crate::gpu::common::{self, DeviceState};
use draw::*;
mod trails;
use trails::{TrailPool, TrailSize};
pub(super) use trails::{draw_entries, trail_layout_entries};
mod interactions;
pub use interactions::{MAX_PARTICLE_INTERACTORS, ParticleInteractionStats, StaticSdfVolume3d};
#[derive(Default, Clone, Copy)]
struct Options {
    family: Option<crate::effect::Family>,
    rules: [[u32; 4]; 16],
    rule_count: u32,
    trail: Option<crate::GpuParticleTrail3d>,
    lit: bool,
    reactive: bool,
}
impl Options {
    fn stream(&self, entity: Entity) -> Entity {
        self.family.map_or(entity, |f| f.stream)
    }
    fn event_capacity(&self) -> u32 {
        self.family
            .map_or(if self.rule_count > 0 { 4096 } else { 0 }, |f| {
                f.budgets.events_per_tick
            })
            .min(4096)
    }
    fn capture(entity: EntityRef<'_>) -> Self {
        let mut o = Self {
            family: entity.get().copied(),
            trail: entity.get().copied(),
            ..Default::default()
        };
        if let Some(v) = entity.get::<crate::VfxLighting3d>() {
            o.lit = v.lit;
            o.reactive = v.reactive;
        }
        if let Some(i) = entity.get::<crate::ParticleInteractions3d>() {
            for (out, r) in o.rules.iter_mut().zip(&i.sub_emitters) {
                *out = [
                    u32::from(r.trigger == crate::SubEmitterTrigger3d::OnDeath),
                    r.emitter,
                    r.spawn_count.min(131072),
                    nonnegative(r.cooldown).to_bits(),
                ];
                o.rule_count += 1;
            }
        }
        o
    }
}

use collision::{CollisionCameras, CollisionDepths, ParticleCamera};
use fields::{Fields, uv_bounds};

const LABEL: &str = "nara_gpu_particles_3d";
use crate::shader::builtin::{GPU_PARTICLES_CS_RANK_DEAD_WORKGROUP_SIZE, dispatch};
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Particle {
    offset_age: [f32; 4],
    velocity_life: [f32; 4],
    birth_high: [f32; 4],
    birth_low: [f32; 4],
    orientation: [f32; 4],
    angular_velocity: [f32; 3],
    state_flags: u32,
    rest_timer: f32,
    frame_seed: u32,
    generation: u32,
    lineage_flags: u32,
}
const PARTICLE_STRIDE: u64 = size_of::<Particle>() as u64;
const _: () = assert!(
    PARTICLE_STRIDE == 112
        && std::mem::offset_of!(Particle, generation) == 104
        && std::mem::offset_of!(Particle, lineage_flags) == 108
);
const INDIRECT_BYTES: u64 = 44;
const EMITTED_OFFSET: u64 = 6 * size_of::<u32>() as u64;

mod extract;
mod prepare;
mod pso;
pub(super) use extract::reactive_views;
pub(super) type EmitterQuery = (
    EntityRef<'static>,
    &'static GpuParticleEmitter3d,
    &'static GpuParticleSpawnClock,
    &'static GpuParticlePlayback,
    &'static GlobalTransform,
);

#[derive(Default)]
pub(crate) struct GpuParticles {
    diagnostics: Option<crate::VfxBudgetDiagnostics>,
    world: Option<WorldId>,
    interactions: interactions::Snapshot,
    query: CachedQuery<EmitterQuery>,
    emitters: Vec<Emitter>,
    admission: Vec<EmitterPlan>,
    demand: Vec<(Entity, RenderLayers, bool)>,
    live_streams: std::collections::HashSet<Entity>,
    layers: HashMap<RenderViewId, nara_render_3d::ViewVisibility>,
    collision: CollisionCameras,
    time: VirtualTime,
    capture: u64,
    gpu_limit: u64,
    saved_budget: Option<(GpuEpoch, GpuByteBudget)>,
    masks: MaskPackets,
    cursors: EmissionCursors,
    degraded: std::collections::HashSet<Entity>,
    meshes: AssetSnapshots<MeshAsset>,
    images: AssetSnapshots<ImageAsset>,
    device: ParticleDeviceState,
}

#[derive(Default)]
struct ParticleDeviceState {
    gpu: Option<DeviceParticles>,
    draws: Vec<Draw>,
    dispatches: Vec<SimulationDispatch>,
    resolved_meshes: HashMap<Entity, ResolvedMesh>,
}

struct Emitter {
    entity: Entity,
    settings: GpuParticleEmitter3d,
    transform: GlobalTransform,
    origin: ParticleOrigin,
    clock: GpuParticleSpawnClock,
    identity: Arc<()>,
    playing: bool,
    layers: RenderLayers,
    geometry: ParticleGeometry,
    options: Options,
}

enum ParticleGeometry {
    Billboard,
    Mesh(Option<Arc<MeshAsset>>),
    Atlas(Option<Arc<ImageAsset>>),
}

pub(super) type MaskPackets = Arc<common::PacketMailbox<RenderViewId, Vec<Draw>>>;

impl GpuParticles {
    pub(in crate::gpu) fn with_replay(replay: &super::ReactiveReplay) -> Self {
        Self {
            masks: replay.device.particles.clone(),
            ..Default::default()
        }
    }
}
const OWNER: nara_render_3d::EffectPsoOwnerId =
    nara_render_3d::EffectPsoOwnerId("nara.vfx.3d.particles");
impl RenderFeature3d for GpuParticles {
    fn name(&self) -> &'static str {
        "3d.particles"
    }

    fn pso_shader_fingerprint(&self) -> [u8; 32] {
        OWNER.shader_fingerprint(&[GPU_PARTICLES()])
    }
    fn collect_pso_recipes(
        &self,
        view: &nara_render_3d::EffectPsoView3d,
        out: &mut Vec<nara_render_3d::EffectPsoRecipeKey3d>,
    ) {
        self.particle_recipes(view, out)
    }
    fn prewarm_pso(
        &mut self,
        ctx: &nara_render_3d::EffectPsoContext3d<'_>,
        recipe: &nara_render_3d::EffectPsoRecipeKey3d,
    ) -> nara_render_3d::PsoPrewarmOutcome {
        self.prewarm_particles(ctx, recipe)
    }
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        const READS: &[FeatureTextureRead] = &[
            optional_input(nara_render_3d::AtmosphereLut::TEXTURE),
            optional_input(WorldFieldShared::TERRAIN_HEIGHT),
            optional_input(WorldFieldShared::HYDROLOGY),
            optional_input(WorldFieldShared::ACCUMULATION),
        ];
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::SHARED_SIMULATION
                | nara_render_3d::FeatureFlags::OPAQUE_DEPTH
                | nara_render_3d::FeatureFlags::LATE_DRAW,
            shared_reads: READS,
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterTransparent,
            )
        }
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        self.finish_recording(Some(frame.temporal_target()), submitted);
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.finish_submission(submitted);
    }

    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        if let Some(gpu) = &mut self.device.gpu {
            gpu.collision.retire(retired);
        }
    }

    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_emitters(world, frames)
    }
    fn extract_inspected(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.extract(world, frames);
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.capture_emitters(world, frames)
    }
    fn needs_scene_lighting_for_view(&self, view: &ExtractedView) -> bool {
        self.layers.get(&view.id).is_some_and(|layers| {
            self.demand
                .iter()
                .any(|&(id, mask, lit)| lit && layers.sees(id, mask))
        })
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.layers.get(&view.id).is_some_and(|layers| {
            self.demand
                .iter()
                .any(|&(id, mask, _)| layers.sees(id, mask))
        })
    }

    fn prepare(
        &mut self,
        context: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_particles(context, board)
    }
    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if !self.device.draws.is_empty() {
            pass.insert_debug_marker("3d.particles.draw");
        }
        for draw in &self.device.draws {
            draw.replay(pass);
        }
        Ok(())
    }
    fn clear_caches(&mut self) {
        self.device.draws.clear();
        self.masks.clear();
        self.device.dispatches.clear();
        self.device.resolved_meshes.clear();
        if let Some(gpu) = self.device.gpu.take()
            && let Some(epoch) = gpu.device_state.epoch
        {
            // The same renderer can drop all scene caches without draining its queue.
            self.saved_budget = Some((epoch, gpu.budget));
        }
    }
}

const fn optional_input(key: nara_render_core::gpu::GraphResourceKey) -> FeatureTextureRead {
    FeatureTextureRead {
        key,
        hook: FeatureHook::Prepare,
        optional: true,
    }
}

fn check_storage_size(bytes: u64, limits: &wgpu::Limits) -> Result<(), WgpuRenderError> {
    let bytes = bytes
        .checked_next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT)
        .ok_or(WgpuRenderError::Capacity("particle storage buffer size"))?;
    if bytes > limits.max_storage_buffer_binding_size {
        return Err(WgpuRenderError::Capacity(
            "particle storage buffer exceeds device max_storage_buffer_binding_size",
        ));
    }
    if bytes > limits.max_buffer_size {
        return Err(WgpuRenderError::Capacity(
            "particle storage buffer exceeds device max_buffer_size",
        ));
    }
    Ok(())
}

struct EmitterPlan {
    index: usize,
    groups: u32,
    events: u32,
    trail: Option<TrailSize>,
    key: DrawKey,
    reactive: bool,
    draw_particles: bool,
}

impl EmitterPlan {
    fn checked(
        index: usize,
        emitter: &Emitter,
        key: DrawKey,
        limits: &wgpu::Limits,
    ) -> Result<Self, WgpuRenderError> {
        let capacity = emitter.settings.capacity();
        let options = &emitter.options;
        let groups =
            dispatch::dispatch_workgroups_1d(capacity, GPU_PARTICLES_CS_RANK_DEAD_WORKGROUP_SIZE)
                [0];
        if groups > limits.max_compute_workgroups_per_dimension {
            return Err(WgpuRenderError::Capacity(
                "GPU particle emitter capacity exceeds device max_compute_workgroups_per_dimension",
            ));
        }
        let events = options.event_capacity();
        EmitterGpu::checked_storage_sizes(capacity, limits)?;
        check_storage_size(EventQueue::buffer_bytes(events), limits)?;
        let trail = options
            .trail
            .map(|t| TrailSize::checked(t, capacity, limits))
            .transpose()?;
        let ribbon_only = trail.is_some() && options.family.is_some_and(|f| f.ribbon_only);
        let draw_particles = !ribbon_only
            && !matches!(
                emitter.geometry,
                ParticleGeometry::Atlas(None) | ParticleGeometry::Mesh(None)
            );
        Ok(Self {
            index,
            groups,
            events,
            trail,
            key,
            reactive: options.reactive,
            draw_particles,
        })
    }

    fn ribbon_key(&self) -> DrawKey {
        DrawKey {
            geometry: DrawGeometry::Ribbon,
            ..self.key
        }
    }
}

struct DeviceParticles {
    device_state: DeviceState<Option<wgpu::PipelineCache>>,
    shader: std::sync::OnceLock<wgpu::ShaderModule>,
    expansion_layout: Option<wgpu::BindGroupLayout>,
    compute_layout: Option<wgpu::BindGroupLayout>,
    fog_layout: Option<wgpu::BindGroupLayout>,
    draw_layout: Option<wgpu::BindGroupLayout>,
    trail_layout: Option<wgpu::BindGroupLayout>,
    ribbon_layout: Option<wgpu::BindGroupLayout>,
    compute: [Option<wgpu::ComputePipeline>; COMPUTE.len()],
    fields: Option<interactions::FieldsGpu>,
    budget: GpuByteBudget,
    pending_views: Vec<(Entity, RenderViewId, RenderPresentationStamp, RenderTarget)>,
    events: HashMap<Entity, EventQueue>,
    hidden: Vec<HiddenPool>,
    scratch: residency::Scratch,
    resetting: std::collections::HashSet<Entity>,
    draws: HashMap<DrawKey, wgpu::RenderPipeline>,
    compact_indices: HashMap<usize, CompactIndices>,
    emitters: HashMap<Entity, EmitterGpu>,
    collision: CollisionDepths,
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../../tests/unit/gpu/vfx/gpu_particles.rs"]
mod tests;
