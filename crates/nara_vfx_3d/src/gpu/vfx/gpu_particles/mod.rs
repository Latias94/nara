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

fn eligible_pose(
    world: &World,
    entity: EntityRef<'_>,
    settings: &GpuParticleEmitter3d,
    playback: &GpuParticlePlayback,
    transform: &GlobalTransform,
) -> Option<GlobalTransform> {
    if playback.mode() == GpuParticlePlaybackMode::Stopped
        || settings.capacity() == 0
        || entity
            .get::<InheritedVisibility>()
            .is_some_and(|v| !v.get())
    {
        return None;
    }
    let pose = world
        .get_resource::<nara_render_data::CameraPresentationPoses>()
        .map_or_else(
            || transform.affine(),
            |poses| poses.resolve(entity.id(), transform),
        );
    pose.is_finite().then(|| GlobalTransform::from_affine(pose))
}

type EmitterQuery = (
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
    gpu: Option<DeviceParticles>,
    saved_budget: Option<(GpuEpoch, GpuByteBudget)>,
    draws: Vec<Draw>,
    masks: MaskPackets,
    cursors: EmissionCursors,
    degraded: std::collections::HashSet<Entity>,
    mesh_fallback: std::collections::HashSet<Entity>,
    dispatches: Vec<SimulationDispatch>,
    meshes: AssetSnapshots<MeshAsset>,
    images: AssetSnapshots<ImageAsset>,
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

// Particle positions live on the GPU. Culling by the emitter's current position
// would incorrectly hide particles that have travelled into the camera frustum.
pub(super) fn reactive_views(
    world: &World,
    frames: &[&RenderFramePacket],
    views: &mut std::collections::HashSet<RenderViewId>,
) {
    let Some(mut query) = world.try_query::<EmitterQuery>() else {
        return;
    };
    let sources: Vec<_> = query
        .iter(world)
        .filter_map(|(e, settings, _, playback, transform)| {
            if !e
                .get::<crate::VfxLighting3d>()
                .is_some_and(|style| style.reactive)
            {
                return None;
            }
            eligible_pose(world, e, settings, playback, transform)?;
            Some((e.id(), e.get::<RenderLayers>().copied().unwrap_or_default()))
        })
        .collect();
    if sources.is_empty() {
        return;
    }
    for view in frames
        .iter()
        .flat_map(|f| f.views())
        .filter(|v| v.dimension() == ViewDimension::ThreeD)
    {
        let visible = nara_render_3d::ViewVisibility::capture(world, view);
        if sources.iter().any(|&(id, layers)| visible.sees(id, layers)) {
            views.insert(view.id);
        }
    }
}

impl GpuParticles {
    pub(in crate::gpu) fn with_replay(replay: &super::ReactiveReplay) -> Self {
        Self {
            masks: replay.particles.clone(),
            ..Default::default()
        }
    }
    fn capture_layers(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.layers.clear();
        self.layers.extend(
            frames
                .iter()
                .flat_map(|frame| frame.views())
                .filter(|view| view.dimension() == ViewDimension::ThreeD)
                .map(|view| {
                    (
                        view.id,
                        nara_render_3d::ViewVisibility::capture(world, view),
                    )
                }),
        );
    }
}
const OWNER: nara_render_3d::EffectPsoOwnerId =
    nara_render_3d::EffectPsoOwnerId("nara.vfx.3d.particles");
impl RenderFeature3d for GpuParticles {
    fn pso_shader_fingerprint(&self) -> [u8; 32] {
        OWNER.shader_fingerprint(&[GPU_PARTICLES()])
    }
    fn collect_pso_recipes(
        &self,
        view: &nara_render_3d::EffectPsoView3d,
        out: &mut Vec<nara_render_3d::EffectPsoRecipeKey3d>,
    ) {
        use nara_render_3d::{EffectPsoPassKind as Pass, EffectPsoRecipeKey3d as Key};
        let mut add = |pass, variant| {
            let key = Key {
                owner: OWNER,
                pass,
                view: *view,
                variant,
            };
            if !out.contains(&key) {
                out.push(key);
            }
        };
        for emitter in &self.emitters {
            let o = emitter.options;
            for i in 0..8 {
                add(Pass::Compute, i);
            }
            if o.trail.is_some() {
                for &i in trails::stages(emitter.settings.blend) {
                    add(Pass::Compute, i as u64);
                }
            }
            let geometry = match emitter.geometry {
                ParticleGeometry::Billboard => 0,
                ParticleGeometry::Mesh(_) => 1,
                ParticleGeometry::Atlas(_) => 2,
            };
            for geom in [Some(geometry), o.trail.map(|_| 3)].into_iter().flatten() {
                let variant = geom
                    | (u64::from(o.lit) << 2)
                    | (u64::from(emitter.settings.blend == VfxBlendMode::Additive) << 3);
                add(Pass::AfterTransparent, variant);
                if o.reactive {
                    add(Pass::ReactiveMask, geom);
                }
            }
        }
    }
    fn prewarm_pso(
        &mut self,
        ctx: &nara_render_3d::EffectPsoContext3d<'_>,
        recipe: &nara_render_3d::EffectPsoRecipeKey3d,
    ) -> nara_render_3d::PsoPrewarmOutcome {
        use nara_render_3d::{EffectPsoPassKind as Pass, PsoPrewarmOutcome as Result};
        if recipe.owner != OWNER
            || (recipe.pass != Pass::Compute && !matches!(recipe.view.sample_count, 1 | 4))
        {
            return Result::Unsupported;
        }
        if self
            .gpu
            .as_ref()
            .is_some_and(|g| g.device_state.stale(ctx.device, None))
        {
            self.gpu = None;
        }
        if self.gpu.is_none() && !ctx.allow_dispatch {
            return Result::Pending;
        }
        let gpu = self.gpu.get_or_insert_with(|| {
            DeviceParticles::new(ctx.device, ctx.pipeline_cache, self.gpu_limit)
        });
        let v = recipe.variant;
        if recipe.pass == Pass::Compute {
            if v >= COMPUTE.len() as u64 {
                return Result::Unsupported;
            }
            let i = v as usize;
            let cache_hit = gpu.compute[i].is_some();
            if !ctx.allow_dispatch && !cache_hit {
                return Result::Pending;
            }
            if gpu.ensure_compute(i, ctx.device.into()).is_err() {
                return Result::Unsupported;
            }
            return Result::Resident { cache_hit };
        }
        if !matches!(recipe.pass, Pass::AfterTransparent | Pass::ReactiveMask) || v >= 16 {
            return Result::Unsupported;
        }
        let geometry = match v & 3 {
            0 => DrawGeometry::Billboard,
            1 => DrawGeometry::Mesh,
            2 => DrawGeometry::Atlas,
            _ => DrawGeometry::Ribbon,
        };
        let mut key = DrawKey {
            format: recipe.view.color_format,
            depth: recipe
                .view
                .depth_format
                .unwrap_or(wgpu::TextureFormat::Depth32Float),
            samples: recipe.view.sample_count,
            blend: if v & 8 != 0 {
                VfxBlendMode::Additive
            } else {
                VfxBlendMode::Alpha
            },
            geometry,
            lit: v & 4 != 0,
            mask: false,
        };
        if recipe.pass == Pass::ReactiveMask {
            key = key.mask_key();
        }
        if gpu.draws.contains_key(&key) {
            return Result::Resident { cache_hit: true };
        }
        if !ctx.allow_dispatch {
            return Result::Pending;
        }
        if key.admit(ctx.device.into()).is_err()
            || gpu
                .ensure_draw_group(ctx.device.into(), geometry == DrawGeometry::Ribbon)
                .is_err()
        {
            return Result::Unsupported;
        }
        let group = if geometry == DrawGeometry::Ribbon {
            gpu.ribbon_layout.as_ref().expect("admitted ribbon layout")
        } else {
            gpu.draw_layout.as_ref().expect("admitted draw layout")
        };
        let scene = if key.lit {
            let Some(layout) = ctx.scene_lighting_layout else {
                return Result::Unsupported;
            };
            layout
        } else {
            gpu.fog_layout.as_ref().expect("admitted fog layout")
        };
        gpu.draws.insert(
            key,
            key.pipeline(ctx.device, gpu.shader(), group, scene, ctx.pipeline_cache),
        );
        Result::Resident { cache_hit: false }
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
        if !submitted {
            self.finish_recording(None, false);
        }
    }

    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        if let Some(gpu) = &mut self.gpu {
            gpu.collision.retire(retired);
        }
    }

    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        // Only capture visibility here. Inspection must never claim the simulation clock.
        self.capture_layers(world, frames);
        self.demand.clear();
        for (e, s, _, playback, transform) in self.query.iter(world) {
            if eligible_pose(world, e, s, playback, transform).is_some() {
                self.demand.push((
                    e.id(),
                    e.get::<RenderLayers>().copied().unwrap_or_default(),
                    e.get::<crate::VfxLighting3d>().is_some_and(|v| v.lit),
                ));
            }
        }
        self.demand
            .sort_unstable_by_key(|(entity, _, _)| (entity.index(), entity.to_bits()));
    }
    fn extract_inspected(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.extract(world, frames);
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        if self.world.is_some_and(|id| id != world.id()) {
            self.clear_caches();
        }
        self.world = Some(world.id());
        let budget = nara_render_core::gpu::RenderMemoryPressure::budget(world);
        self.gpu_limit = budget.resolved_vfx_gpu_budget_bytes();
        self.capture = self.capture.wrapping_add(1);
        self.time = frames
            .first()
            .and_then(|frame| frame.captured_time())
            .map(|time| time.virtual_time())
            .or_else(|| world.get_resource::<VirtualTime>().copied())
            .unwrap_or_default();
        self.capture_layers(world, frames);
        self.draws.clear();
        self.masks.clear();
        self.degraded.clear();
        self.mesh_fallback.clear();
        self.cursors.prune();
        let stats = self.interactions.capture(world);
        self.diagnostics = world.get_resource::<crate::VfxBudgetDiagnostics>().cloned();
        if let Some(diagnostics) = &self.diagnostics {
            diagnostics.records().degraded_particle_pools = 0;
            diagnostics.records().particle_interactions = stats;
        }
        self.emitters.clear();
        self.live_streams.clear();
        self.emitters.extend(self.query.iter(world).filter_map(
            |(entity, settings, clock, playback, transform)| {
                let transform = eligible_pose(world, entity, settings, playback, transform)?;
                let layers = entity.get::<RenderLayers>();
                let geometry = match settings.renderer {
                    GpuParticleRenderer3d::Billboard => ParticleGeometry::Billboard,
                    GpuParticleRenderer3d::Mesh => {
                        let slot = particle_slot(
                            entity.get::<GpuParticleMesh3d>().map(|m| &m.0),
                            settings.mesh,
                        );
                        ParticleGeometry::Mesh(
                            slot.and_then(|slot| self.meshes.resolve(world, &slot))
                                .filter(|mesh| {
                                    mesh.topology() == MeshTopology::TriangleList
                                        && !mesh.indices().is_empty()
                                }),
                        )
                    }
                    GpuParticleRenderer3d::Atlas { .. } => {
                        let slot = particle_slot(
                            entity.get::<GpuParticleAtlas3d>().map(|a| &a.0),
                            settings.atlas_texture,
                        );
                        ParticleGeometry::Atlas(
                            slot.and_then(|slot| self.images.resolve(world, &slot)),
                        )
                    }
                };
                Some(Emitter {
                    entity: entity.id(),
                    options: Options::capture(entity),
                    settings: *settings,
                    transform,
                    origin: ParticleOrigin::capture(world, entity.id()),
                    clock: clock.clone(),
                    identity: Arc::clone(playback.generation(GpuParticleDimension::ThreeD)),
                    playing: playback.is_playing(),
                    layers: layers.copied().unwrap_or_default(),
                    geometry,
                })
            },
        ));
        self.emitters
            .sort_unstable_by_key(|emitter| (emitter.entity.index(), emitter.entity.to_bits()));
        self.demand.clear();
        self.demand.extend(
            self.emitters
                .iter()
                .map(|e| (e.entity, e.layers, e.options.lit)),
        );
        self.collision.extract(world, frames, &self.emitters);
        self.meshes.prune();
        self.images.prune();
        if let Some(gpu) = &mut self.gpu {
            gpu.budget.set_limit(self.gpu_limit);
            gpu.collision.prune(&self.collision);
            if self.interactions.sdf.is_none()
                && let Some(fields) = &mut gpu.fields
            {
                fields.discard_sdf();
            }
            gpu.compact_indices.retain(|_, copy| {
                copy.geometry.strong_count() > 0 && self.capture.wrapping_sub(copy.used) <= 4
            });
            self.live_streams.extend(
                self.emitters
                    .iter()
                    .filter(|e| {
                        self.layers
                            .values()
                            .any(|mask| mask.sees(e.entity, e.layers))
                    })
                    .map(|e| e.options.stream(e.entity)),
            );
            gpu.retain_pools(
                world,
                frames,
                &self.layers,
                &budget,
                self.capture,
                &mut self.live_streams,
            );
        }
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
        let view = board.attachments();
        self.draws.clear();
        self.masks.remove(&view.view.id);
        self.dispatches.clear();
        let Some(layers) = self.layers.get(&view.view.id) else {
            return Ok(());
        };
        let depth = view.opaque_depth.ok_or(WgpuRenderError::InvalidTarget(
            "GPU particles require resolved opaque depth",
        ))?;
        let device = context.device();
        let epoch = context.gpu_context().epoch();
        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.device_state.stale(device, Some(epoch)))
        {
            self.gpu = None;
        }
        let limits = device.limits();
        let lit_layout = context.scene_lighting_layout().cloned();
        let lighting = view.scene_lighting_group.zip(lit_layout.as_ref());
        self.admission.clear();
        for (index, emitter) in self.emitters.iter().enumerate() {
            if !layers.sees(emitter.entity, emitter.layers) {
                continue;
            }
            let geometry = match emitter.geometry {
                ParticleGeometry::Billboard => DrawGeometry::Billboard,
                ParticleGeometry::Atlas(_) => DrawGeometry::Atlas,
                ParticleGeometry::Mesh(_) => DrawGeometry::Mesh,
            };
            let key = DrawKey {
                format: view.color_format,
                depth: view.depth_format,
                samples: view.sample_count,
                blend: emitter.settings.blend,
                geometry,
                lit: emitter.options.lit && lighting.is_some(),
                mask: false,
            };
            self.admission
                .push(EmitterPlan::checked(index, emitter, key, &limits)?);
        }
        if self.admission.is_empty() {
            return Ok(());
        }
        if !matches!(view.sample_count, 1 | 4) {
            return Err(WgpuRenderError::InvalidTarget(
                "unsupported GPU particle MSAA sample count",
            ));
        }
        check_storage_size(interactions::FieldsGpu::BUFFER_BYTES, &limits)?;
        if size_of::<Params>() as u64
            > limits
                .max_uniform_buffer_binding_size
                .min(limits.max_buffer_size)
        {
            return Err(WgpuRenderError::Capacity(
                "particle uniform buffer exceeds device limit",
            ));
        }
        // A later visible emitter can require a layout the first emitter never uses.
        // Check the complete view before initializing any shared GPU resources.
        let pipeline_device = context.gpu_context().into();
        DeviceParticles::admit_visible(self.gpu.as_ref(), pipeline_device, &self.admission)?;

        let gpu = self.gpu.get_or_insert_with(|| {
            DeviceParticles::new(device, context.pipeline_cache(), self.gpu_limit)
        });
        if let Some((saved_epoch, budget)) = self.saved_budget.take()
            && saved_epoch == epoch
        {
            gpu.budget = budget;
            gpu.budget.set_limit(self.gpu_limit);
        }
        gpu.device_state.epoch = Some(epoch);
        if gpu.fields.is_none() && gpu.available() < interactions::FieldsGpu::MIN_BYTES {
            if let Some(d) = &self.diagnostics {
                self.degraded
                    .extend(self.admission.iter().map(|p| self.emitters[p.index].entity));
                d.records().degraded_particle_pools = self.degraded.len();
            }
            return Ok(());
        }
        gpu.ensure_base(pipeline_device)?;
        if gpu.fields.is_none() {
            gpu.fields = Some(interactions::FieldsGpu::new(context, &gpu.budget)?);
        }
        let mut required = gpu.base_demand(&self.emitters, &self.layers)?;
        gpu.make_room(required, &self.live_streams, self.capture);
        gpu.fields
            .as_mut()
            .ok_or(WgpuRenderError::InvalidTarget("particle fields"))?
            .upload(
                context,
                &self.interactions,
                self.capture,
                &gpu.budget,
                required,
            )?;
        let fog = board.optional_read(nara_render_3d::AtmosphereLut::TEXTURE)?;

        let wind = board.get::<WindField3d>();
        let range = board
            .get::<nara_render_3d::AtmosphereLut>()
            .map_or([0.0; 4], |lut| lut.range);
        let camera = ParticleCamera::new(view);
        let global_origin = view.temporal.world_origin_offset;

        // A family shares a single event pair. A later sibling can restart,
        // so detect that reset before the first sibling consumes or emits events.
        gpu.resetting.clear();
        for emitter in &self.emitters {
            if let Some(family) = emitter.options.family
                && layers.sees(emitter.entity, emitter.layers)
                && let Some(state) = gpu.emitters.get(&emitter.entity)
                && (state.capacity != emitter.settings.capacity()
                    || !Arc::ptr_eq(&state.identity, &emitter.identity))
            {
                gpu.resetting.insert(family.stream);
            }
        }
        let mut draws = 0;
        // Give nearer visible pools first choice of any spare trail capacity.
        self.admission.sort_unstable_by(|a, b| {
            let (a, b) = (&self.emitters[a.index], &self.emitters[b.index]);
            let distance = |e: &Emitter| {
                e.transform
                    .translation()
                    .distance_squared(view.eye.truncate())
            };
            distance(a)
                .total_cmp(&distance(b))
                .then(a.entity.to_bits().cmp(&b.entity.to_bits()))
        });
        for plan in &self.admission {
            let index = plan.index;
            let emitter = &self.emitters[index];
            let capacity = emitter.settings.capacity();
            let groups = plan.groups;
            let family = emitter.options.family;
            let stream_id = emitter.options.stream(emitter.entity);
            let capacity_events = plan.events;
            if gpu.events.get(&stream_id).is_some_and(|queue| {
                queue.capacity != capacity_events && !queue.writable_by(view.temporal.target)
            }) {
                self.degraded.insert(emitter.entity);
                continue;
            }
            let base = gpu.incremental_bytes(emitter, [view.view.id], true)?;
            let available = gpu.available();
            if base > available {
                gpu.retire_for_retry(emitter, plan, view.temporal.target);
                self.degraded.insert(emitter.entity);
                continue;
            }
            required = required.saturating_sub(base);
            let spare = available.saturating_sub(base).saturating_sub(required);
            let current = gpu.emitters.get(&emitter.entity);
            let replacement = current.is_none_or(|pool| pool.capacity != capacity);
            let requested = plan.trail;
            let old = current
                .filter(|_| !replacement)
                .and_then(|pool| pool.trail.as_ref().map(|t| t.size));
            let trail_size = if current.is_some_and(|p| p.last_used == self.capture) {
                old
            } else {
                requested.and_then(|size| size.admit(old, spare))
            };
            if trail_size != requested {
                self.degraded.insert(emitter.entity);
            }
            if trail_size.is_some() {
                gpu.ensure_draw_group(context.gpu_context().into(), true)?;
                for &i in trails::stages(emitter.settings.blend) {
                    gpu.ensure_compute(i, context.gpu_context().into())?;
                }
            }
            let fields = gpu
                .fields
                .as_ref()
                .ok_or(WgpuRenderError::InvalidTarget("particle fields"))?;
            let state = EmitterGpu::stage_storage(
                gpu.emitters.entry(emitter.entity),
                context,
                emitter,
                trail_size,
                &gpu.budget,
                self.capture,
            )?;
            let writable = gpu
                .events
                .get(&stream_id)
                .is_none_or(|queue| queue.writable_by(view.temporal.target));
            // Only the first eligible reader can claim a step. The depth producer
            // may record later, and its history becomes available after submission.
            let sim_dt = state.clock.stage(
                &emitter.clock,
                self.time.frame as u32,
                view.temporal.target,
                emitter.playing && writable,
                state.pending_reset.is_some(),
            );
            let simulate = sim_dt > 0.0;
            if simulate {
                state.pending_total = emitter.clock.total;
            }
            let baseline = if state.previous_indirect.is_none() && state.clock.committed.is_none() {
                self.world.map_or(0, |id| {
                    self.cursors.baseline(id, emitter.entity, &emitter.identity)
                })
            } else {
                0
            };
            let queue = EventQueue::stage_storage(
                gpu.events.entry(stream_id),
                context,
                capacity_events,
                &gpu.budget,
            )?;
            queue.stage(
                context,
                view.temporal.target,
                state.pending_reset.is_some()
                    || state.previous.is_some()
                    || queue.previous.is_some()
                    || family.is_some_and(|f| gpu.resetting.contains(&f.stream)),
                simulate,
            );
            let stream = queue.stream(family.map_or(0, |f| f.index));
            let old_view = state.views.recording(&view.view.id);
            let collision_cost = if old_view.is_some_and(|v| v.collision_uniform.is_some()) {
                0
            } else {
                size_of::<Params>() as u64
            };
            let uniform_cost = if old_view.is_some() {
                0
            } else {
                size_of::<Params>() as u64
            };
            let collision = simulate
                .then(|| {
                    self.collision
                        .previous(&gpu.collision, emitter, global_origin)
                })
                .flatten()
                .filter(|_| {
                    fits(
                        &gpu.budget,
                        required.saturating_add(uniform_cost + collision_cost),
                    )
                });
            if let Some((sample, _)) = collision {
                context.uploads().retain_charge(&sample.texture.allocation);
            }
            let (image, atlas_id) = match &emitter.geometry {
                ParticleGeometry::Atlas(Some(image)) => {
                    let (view, id, _) = context.sampled_image_with_residency(image)?;
                    (Some(view), Some(id))
                }
                _ => (None, None),
            };
            let particle_fields = fields;
            let fields = Fields::read(board, emitter.entity, emitter.layers)?;
            let world = emitter.settings.world_interaction;
            let terrain = fields
                .terrain
                .filter(|(_, field)| emitter.layers.intersects(field.render_layers))
                .filter(|_| world.collide_terrain_field || world.float_on_hydrology);
            let water = fields
                .hydrology
                .filter(|(_, field)| emitter.layers.intersects(field.render_layers))
                .filter(|_| world.float_on_hydrology);
            let accum = fields.accumulation.filter(|(_, field)| {
                emitter.layers.intersects(field.render_layers)
                    && (terrain.is_some() || world.melt_on_warm_surface && water.is_some())
            });
            let inputs = [
                terrain.map(|(input, _)| input),
                water.map(|(input, _)| input),
                accum.map(|(input, _)| input),
            ];
            let wind_texture =
                wind.filter(|wind| wind.authored && emitter.settings.wind_influence > 0.0);
            let textures = [
                depth,
                fog.map_or(&particle_fields.empty_froxel_lut, |(texture, _)| texture),
                inputs[0].map_or(&particle_fields.empty_field, |(texture, _)| texture),
                inputs[1].map_or(&particle_fields.empty_field, |(texture, _)| texture),
                inputs[2].map_or(&particle_fields.empty_accumulation, |(texture, _)| texture),
                wind_texture.map_or(&particle_fields.empty_field, |wind| &wind.noise),
                image.as_ref().unwrap_or(&particle_fields.empty_field),
                collision.map_or(depth, |(sample, _)| &sample.texture.view),
            ];
            let residency = [
                view.opaque_depth_residency,
                fog.map(|(_, id)| id),
                inputs[0].map(|(_, id)| id),
                inputs[1].map(|(_, id)| id),
                inputs[2].map(|(_, id)| id),
                wind_texture.map(|wind| wind.noise_residency),
                atlas_id,
                collision.map(|(sample, _)| sample.texture.allocation.id()),
                Some(particle_fields.sdf_residency()),
                queue.buffers[0].0.allocation_id(),
                state.storage.particles.0.allocation_id(),
                state
                    .trail
                    .as_ref()
                    .and_then(|trail| trail.indirect.0.allocation_id()),
            ];
            let stamp = context.frame_packet().presentation_stamp();
            gpu.pending_views
                .push((emitter.entity, view.view.id, stamp, view.temporal.target));
            let view_state = state.views.try_prepare(
                view.view.id,
                stamp,
                |_| true,
                || {
                    Ok::<_, WgpuRenderError>(EmitterViewState {
                        uniform: PoolBuffer::new(
                            context,
                            size_of::<Params>() as u64,
                            wgpu::BufferUsages::UNIFORM,
                            &gpu.budget,
                        )?,
                        collision_uniform: None,
                        used: self.capture,
                        bindings: ResidencyBindGroupCache::new(16, 120),
                    })
                },
            )?;
            view_state.used = self.capture;
            if simulate && collision.is_none() && view_state.collision_uniform.take().is_some() {
                view_state.bindings.clear();
            }
            if collision.is_some() && view_state.collision_uniform.is_none() {
                view_state.collision_uniform = Some(PoolBuffer::new(
                    context,
                    size_of::<Params>() as u64,
                    wgpu::BufferUsages::UNIFORM,
                    &gpu.budget,
                )?);
            }
            view_state.uniform.retain(context);
            if let Some(u) = &view_state.collision_uniform {
                u.retain(context);
            }
            let uses_collision = collision.is_some();
            let binding = view_state.bindings.optional(
                (uses_collision, textures.map(Clone::clone), queue.parity),
                residency,
                || {
                    ViewBinding::new(
                        device,
                        [
                            gpu.compute_layout
                                .as_ref()
                                .expect("admitted compute layout"),
                            gpu.draw_layout.as_ref().expect("admitted draw layout"),
                            gpu.fog_layout.as_ref().expect("admitted fog layout"),
                            gpu.expansion_layout
                                .as_ref()
                                .expect("admitted expansion layout"),
                        ],
                        (
                            &view_state.uniform,
                            uses_collision
                                .then_some(view_state.collision_uniform.as_deref())
                                .flatten(),
                        ),
                        &state.storage,
                        textures,
                        (particle_fields, queue),
                        state.trail.as_ref().map(|t| {
                            (
                                t,
                                gpu.trail_layout.as_ref().expect("admitted trail layout"),
                                gpu.ribbon_layout.as_ref().expect("admitted ribbon layout"),
                            )
                        }),
                    )
                },
            );
            let field_origin = view
                .temporal
                .world_position_f64(emitter.transform.translation())
                .to_array();
            let params = |camera: ParticleCamera, collide: bool| {
                let mut params = Params::new(
                    view,
                    emitter,
                    self.time,
                    sim_dt,
                    range,
                    camera,
                    field_origin,
                );
                if let Some(image) = &image {
                    params.atlas[0] = params.atlas[0].min(image.texture().width());
                    params.atlas[1] = params.atlas[1].min(image.texture().height());
                }
                params.world_fields(
                    terrain.map(|(_, field)| field.bounds),
                    water.map(|(_, field)| field.bounds),
                    accum.map(|(_, metadata)| metadata),
                    field_origin,
                );
                if let Some(wind) = wind {
                    params.globals = wind.globals(field_origin);
                }
                if let (Some(t), Some(size)) = (emitter.options.trail, trail_size) {
                    params.trail_counts = [size.count, size.samples, size.groups, 0];
                    params.trail = [
                        nonnegative(t.lifetime),
                        nonnegative(t.width),
                        nonnegative(t.min_distance),
                        0.,
                    ];
                }
                params.counts[2] = baseline;
                params.stream = stream;
                params.interaction = [
                    self.interactions.records.len() as u32,
                    emitter.options.rule_count,
                    family.map_or(4, |f| f.budgets.max_event_depth),
                    u32::from(particle_fields.sdf().is_some()),
                ];
                if let Some(sdf) = particle_fields.sdf() {
                    params.sdf_from_relative = sdf.world_to_uv.to_cols_array_2d();
                }
                if let Some(f) = family {
                    if let Some(cone) = f.cone {
                        params.control[0] = 4;
                        params.shape = [
                            cone.x.min(1.0e5),
                            cone.y.min(std::f32::consts::FRAC_PI_2),
                            0.,
                            0.,
                        ];
                    }
                    if !f.analytical {
                        params.interaction[3] |= 2;
                    }
                    params.control[1] = f.seed as u32 ^ (f.seed >> 32) as u32 ^ f.index;
                }
                params.world_control[3] = u32::from(wind_texture.is_some());
                params.collision[0] = f32::from(collide);
                params
            };
            context.write_buffer(
                &view_state.uniform,
                0,
                bytemuck::bytes_of(&params(camera, false)),
            );
            if simulate {
                if let Some(((_, pose), uniform)) =
                    collision.zip(view_state.collision_uniform.as_ref())
                {
                    context.write_buffer(uniform, 0, bytemuck::bytes_of(&params(pose, true)));
                }
                if let Some(previous) = &state.previous_indirect
                    && state.pending_reset.is_none()
                {
                    previous.retain(context);
                    context.encoder().copy_buffer_to_buffer(
                        previous,
                        EMITTED_OFFSET,
                        &state.storage.indirect,
                        EMITTED_OFFSET,
                        size_of::<u32>() as u64,
                    );
                }
                self.dispatches.push(SimulationDispatch {
                    groups,
                    compute: binding.compute.clone(),
                    expansion: (family.is_some() || emitter.options.rule_count > 0)
                        .then(|| binding.expansion.clone()),
                    trail: state.trail.as_ref().zip(binding.trail.as_ref()).map(
                        |(pool, (group, _))| (group.clone(), pool.size, emitter.settings.blend),
                    ),
                });
            }
            let (scene_group, scene_layout) = lighting.filter(|_| plan.key.lit).unwrap_or((
                &binding.fog,
                gpu.fog_layout.as_ref().expect("admitted fog layout"),
            ));
            let reactive = plan.reactive;
            if let (Some(pool), Some((_, ribbon))) = (&state.trail, &binding.trail) {
                let key = plan.ribbon_key();
                let pipeline = gpu.draws.entry(key).or_insert_with(|| {
                    key.pipeline(
                        device,
                        gpu.shader.get().expect("admitted particle shader"),
                        gpu.ribbon_layout.as_ref().expect("admitted ribbon layout"),
                        scene_layout,
                        gpu.device_state.value.as_ref(),
                    )
                });
                self.draws.push(Draw {
                    order: DrawOrder::new(view, emitter, index, false),
                    key,
                    reactive,
                    scene: scene_group.clone(),
                    fog: binding.fog.clone(),
                    pipeline: pipeline.clone(),
                    binding: ribbon.clone(),
                    indirect: pool.indirect.clone(),
                    mesh: None,
                });
                draws += 1;
            }
            // Ribbon-only emitters still simulate and send events when the trail
            // does not fit. They never fall through to a billboard draw.
            if !plan.draw_particles {
                continue;
            }
            let mut key = plan.key;
            let draw_mesh = match &emitter.geometry {
                ParticleGeometry::Mesh(Some(mesh)) => {
                    let selected = mesh
                        .draw_index_ranges()
                        .map(|range| range.len())
                        .sum::<usize>();
                    if selected == 0 {
                        continue;
                    }
                    let prepared = if self.mesh_fallback.contains(&emitter.entity) {
                        None
                    } else {
                        DrawMesh::prepare(
                            context,
                            mesh,
                            selected,
                            &mut gpu.compact_indices,
                            &gpu.budget,
                            self.capture,
                            required,
                        )?
                    };
                    // All views share the primitive count. Keep a degraded mesh on
                    // the billboard path for the rest of this extraction.
                    if prepared.is_none() {
                        self.degraded.insert(emitter.entity);
                        self.mesh_fallback.insert(emitter.entity);
                        key.geometry = DrawGeometry::Billboard;
                        key.admit(context.gpu_context().into())?;
                        if reactive {
                            key.mask_key().admit(context.gpu_context().into())?;
                        }
                    }
                    prepared
                }
                ParticleGeometry::Mesh(None) | ParticleGeometry::Atlas(None) => continue,
                ParticleGeometry::Atlas(Some(_)) | ParticleGeometry::Billboard => None,
            };
            let primitive_count = draw_mesh.as_ref().map_or(6, |mesh| mesh.indices.count);
            // Both indirect commands start with the primitive and live-instance counts. All
            // offsets are zero, including first_instance, for WebGPU Core indirect draws.
            if state.last_primitive_count != Some(primitive_count) {
                context.write_buffer(
                    &state.storage.indirect,
                    0,
                    bytemuck::bytes_of(&primitive_count),
                );
                state.last_primitive_count = Some(primitive_count);
            }
            let pipeline = gpu.draws.entry(key).or_insert_with(|| {
                key.pipeline(
                    device,
                    gpu.shader.get().expect("admitted particle shader"),
                    gpu.draw_layout.as_ref().expect("admitted draw layout"),
                    scene_layout,
                    gpu.device_state.value.as_ref(),
                )
            });
            self.draws.push(Draw {
                order: DrawOrder::new(view, emitter, index, true),
                key,
                reactive,
                scene: scene_group.clone(),
                fog: binding.fog.clone(),
                pipeline: pipeline.clone(),
                binding: binding.draw.clone(),
                indirect: (**state.storage.indirect).clone(),
                mesh: draw_mesh,
            });
            draws += 1;
        }
        gpu.dispatch(context, &mut self.dispatches);
        // A history copy may outlive this submission. Protect the remaining views'
        // base allocations until the texture allocator has checked its exact cost.
        gpu.scratch.remaining_base = Some(required);
        let reservation = (required > 0)
            .then(|| gpu.budget.reserve(required))
            .flatten();
        if required == 0 || reservation.is_some() {
            self.collision.capture(
                &mut gpu.collision,
                context,
                view,
                depth,
                camera,
                &gpu.budget,
            )?;
        }
        drop(reservation);
        self.draws.sort_unstable_by(|a, b| a.order.compare(b.order));
        let masks: Vec<_> = self
            .draws
            .iter()
            .filter(|draw| draw.reactive)
            .map(|draw| gpu.mask_draw(draw))
            .collect();
        if !masks.is_empty() {
            self.masks.insert(view.view.id, masks);
        }
        if let Some(d) = &self.diagnostics {
            d.records().degraded_particle_pools = self.degraded.len();
        }
        context.record_draw_calls(draws);
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if !self.draws.is_empty() {
            pass.insert_debug_marker("3d.particles.draw");
        }
        for draw in &self.draws {
            draw.replay(pass);
        }
        Ok(())
    }
    fn clear_caches(&mut self) {
        self.draws.clear();
        self.masks.clear();
        self.dispatches.clear();
        if let Some(gpu) = self.gpu.take()
            && let Some(epoch) = gpu.device_state.epoch
        {
            // The same renderer can drop all scene caches without draining its queue.
            self.saved_budget = Some((epoch, gpu.budget));
        }
        self.interactions.sdf = None;
        self.meshes = AssetSnapshots::default();
        self.images = AssetSnapshots::default();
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
