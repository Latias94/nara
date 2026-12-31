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
        GpuParticleEmitter3d, GpuParticleSpawnShape3d, VfxBlendMode, gpu_origin::ParticleOrigin,
        nonnegative, visible_color,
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
    draw_view: Option<RenderViewId>,
    meshes: AssetSnapshots<MeshAsset>,
    images: AssetSnapshots<ImageAsset>,
}

#[derive(Clone, Copy)]
struct HiddenPool {
    entity: Entity,
    stream: Entity,
    age: u64,
    bytes: u64,
    events: u64,
}
fn retain_hidden(
    hidden: &mut [HiddenPool],
    streams: &mut std::collections::HashSet<Entity>,
    budget: &RenderMemoryBudget,
    used: u64,
    mut evict: impl FnMut(Entity),
) {
    hidden.sort_unstable_by_key(|pool| (pool.age, pool.entity.to_bits()));
    let total = budget.resolved_vfx_gpu_budget_bytes();
    let mut remaining = budget.resolved_vfx_hidden_pool_budget_bytes().min(total);
    let excess = used.saturating_sub(total);
    // Leave room for visible residents after a total cap cut.
    // An event queue shared with a visible emitter is already charged outside this pool.
    if excess > 0 {
        let mut counted = std::collections::HashSet::new();
        let mut bytes = 0_u64;
        for pool in hidden.iter() {
            bytes = bytes.saturating_add(pool.bytes);
            if !streams.contains(&pool.stream) && counted.insert(pool.stream) {
                bytes = bytes.saturating_add(pool.events);
            }
        }
        remaining = remaining.min(bytes.saturating_sub(excess));
    }
    for pool in hidden {
        let events = if streams.contains(&pool.stream) {
            0
        } else {
            pool.events
        };
        if let Some(next) = pool
            .bytes
            .checked_add(events)
            .and_then(|bytes| remaining.checked_sub(bytes))
        {
            remaining = next;
            streams.insert(pool.stream);
        } else {
            evict(pool.entity);
        }
    }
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

impl GpuParticles {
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

    fn finish_recording(&mut self, target: Option<RenderTarget>, submitted: bool) {
        let matches = |candidate| target.is_none_or(|target| candidate == target);
        if let Some(gpu) = &mut self.gpu {
            gpu.events
                .retain(|_, queue| queue.settle(target, submitted));
            for (entity, view, stamp, _) in
                gpu.pending_views.extract_if(.., |entry| matches(entry.3))
            {
                if let Some(state) = gpu.emitters.get_mut(&entity) {
                    state.views.finish(view, stamp, submitted);
                }
            }
            gpu.emitters
                .retain(|_, state| state.lifetime.settle(target, submitted));
            for state in gpu.emitters.values_mut() {
                if let Some((_, old)) = state.previous.take_if(|(owner, _)| matches(*owner))
                    && !submitted
                {
                    *state = *old;
                    continue;
                }
                if let Some((_, old)) = state.previous_trail.take_if(|(owner, _)| matches(*owner))
                    && !submitted
                {
                    state.trail = old;
                    state.views.clear();
                }
                let reset = state
                    .pending_reset
                    .as_ref()
                    .is_some_and(|(target, _)| matches(*target));
                if reset
                    && let Some((_, identity)) = state.pending_reset.take()
                    && submitted
                {
                    state.identity = identity;
                }
                if state.clock.finish(target, submitted, reset).stepped() || reset && submitted {
                    state.previous_indirect = None;
                }
            }
            gpu.collision.finish(target, submitted);
        }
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
        if recipe.owner != OWNER {
            return Result::Unsupported;
        }
        if self.gpu.as_ref().is_some_and(|g| g.device != *ctx.device) {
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
                | nara_render_3d::FeatureFlags::LATE_DRAW
                | nara_render_3d::FeatureFlags::WRITE_REACTIVE_MASK,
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
        self.draw_view = None;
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
            gpu.compact_indices
                .retain(|_, copy| self.capture.wrapping_sub(copy.used) <= 4);
            self.live_streams.extend(
                self.emitters
                    .iter()
                    .filter(|e| {
                        self.layers
                            .values()
                            .any(|mask| mask.sees(e.entity, e.layers))
                    })
                    .map(|e| e.options.family.map_or(e.entity, |f| f.stream)),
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
        self.draw_view = Some(view.view.id);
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
            .is_some_and(|gpu| gpu.device != *device || gpu.epoch.is_some_and(|old| old != epoch))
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
        gpu.epoch = Some(epoch);
        if gpu.fields.is_none() && gpu.available() < interactions::FieldsGpu::MIN_BYTES {
            if let Some(d) = &self.diagnostics {
                d.records().degraded_particle_pools += self.admission.len();
            }
            return Ok(());
        }
        gpu.ensure_base(pipeline_device)?;
        if gpu.fields.is_none() {
            gpu.fields = Some(interactions::FieldsGpu::new(context, &gpu.budget)?);
        }
        gpu.fields
            .as_mut()
            .ok_or(WgpuRenderError::InvalidTarget("particle fields"))?
            .upload(context, &self.interactions, self.capture, &gpu.budget)?;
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
            let current = gpu.emitters.get(&emitter.entity);
            let replacement = current.is_none_or(|pool| pool.capacity != capacity);
            let base = if replacement {
                EmitterGpu::storage_bytes(capacity)
                    .ok_or(WgpuRenderError::Capacity("particle storage"))?
            } else {
                0
            };
            let family = emitter.options.family;
            let stream_id = family.map_or(emitter.entity, |f| f.stream);
            let capacity_events = plan.events;
            let events = if gpu
                .events
                .get(&stream_id)
                .is_none_or(|q| q.capacity != capacity_events)
            {
                EventQueue::bytes(capacity_events)
            } else {
                0
            };
            let old_view = current
                .filter(|_| !replacement)
                .and_then(|p| p.views.recording(&view.view.id));
            let uniforms = u64::from(old_view.is_none())
                + u64::from(
                    old_view.is_none_or(|v| v.collision_uniform.is_none())
                        && self
                            .collision
                            .previous(&gpu.collision, emitter, global_origin)
                            .is_some(),
                );
            let base = base
                .checked_add(events + uniforms * size_of::<Params>() as u64)
                .ok_or(WgpuRenderError::Capacity("particle pool"))?;
            if base > gpu.available() {
                self.live_streams.insert(stream_id);
                gpu.make_room(base, &self.live_streams);
            }
            let current = gpu.emitters.get(&emitter.entity);
            let available = gpu.available();
            if base > available {
                if let Some(pool) = gpu.emitters.get_mut(&emitter.entity)
                    && pool.capacity != capacity
                {
                    pool.lifetime.retire_for.get_or_insert(view.temporal.target);
                }
                if let Some(d) = &self.diagnostics {
                    d.records().degraded_particle_pools += 1;
                }
                continue;
            }
            let requested = plan.trail;
            let old = current
                .filter(|_| !replacement)
                .and_then(|pool| pool.trail.as_ref().map(|t| t.size));
            let trail_size = if current.is_some_and(|p| p.last_used == self.capture) {
                old
            } else {
                requested.and_then(|size| size.admit(old, available - base))
            };
            if trail_size != requested {
                if let Some(d) = &self.diagnostics {
                    d.records().degraded_particle_pools += 1;
                }
                if trail_size.is_none() && emitter.options.family.is_some_and(|f| f.ribbon_only) {
                    continue;
                }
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
            let state = match gpu.emitters.entry(emitter.entity) {
                std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                std::collections::hash_map::Entry::Vacant(v) => {
                    let mut state = EmitterGpu::new(
                        context,
                        capacity,
                        Arc::clone(&emitter.identity),
                        &gpu.budget,
                    )?;
                    state.lifetime.created_for = Some(view.temporal.target);
                    v.insert(state)
                }
            };
            if state.capacity != capacity {
                let previous = (Arc::ptr_eq(&state.identity, &emitter.identity)
                    && state.pending_reset.is_none())
                .then(|| {
                    state
                        .previous_indirect
                        .clone()
                        .unwrap_or_else(|| state.storage.indirect.clone())
                });
                let new = EmitterGpu::new(
                    context,
                    capacity,
                    Arc::clone(&emitter.identity),
                    &gpu.budget,
                )?;
                let old = std::mem::replace(state, new);
                state.previous = Some((view.temporal.target, Box::new(old)));
                state.previous_indirect = previous;
            } else if !Arc::ptr_eq(&state.identity, &emitter.identity)
                && !state
                    .pending_reset
                    .as_ref()
                    .is_some_and(|(_, id)| Arc::ptr_eq(id, &emitter.identity))
            {
                // Restart in-place without reallocating GPU storage or view bindings.
                // Keep indirect[0..4] (primitive_count written via queue.write_buffer) intact
                // while clearing live counts, initialization state, and all particle slots.
                context
                    .encoder()
                    .clear_buffer(&state.storage.particles, 0, None);
                context.encoder().clear_buffer(
                    &state.storage.indirect,
                    size_of::<u32>() as u64,
                    None,
                );
                if let Some(t) = &state.trail {
                    t.clear(context.encoder());
                }
                state.pending_reset = Some((view.temporal.target, Arc::clone(&emitter.identity)));
            }
            // The first reader owns this step, even when the depth producer records later or
            // drops out. Its staged copy only becomes a collision input after submission.
            if state.trail.as_ref().map(|t| t.size) != trail_size {
                let next = trail_size
                    .map(|size| TrailPool::new(context, size, &gpu.budget))
                    .transpose()?;
                state.previous_trail = Some((view.temporal.target, state.trail.take()));
                // A disabled pool must not remain resident through stale bind groups.
                for v in state.views.values_mut() {
                    v.bindings.clear();
                }
                state.trail = next;
            }
            state.lifetime.retire_for = None;
            state.last_used = self.capture;
            for b in [
                &state.storage.particles,
                &state.storage.alive,
                &state.storage.indirect,
                &state.storage.ranks,
            ] {
                b.retain(context);
            }
            if let Some(t) = &state.trail {
                t.retain(context);
            }
            let sim_dt = state.clock.stage(
                &emitter.clock,
                self.time.frame as u32,
                view.temporal.target,
                emitter.playing,
                state.pending_reset.is_some(),
            );
            let simulate = sim_dt > 0.0;
            let queue = match gpu.events.entry(stream_id) {
                std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(EventQueue::new(context, capacity_events, &gpu.budget)?)
                }
            };
            if queue.capacity != capacity_events {
                let old = std::mem::replace(
                    queue,
                    EventQueue::new(context, capacity_events, &gpu.budget)?,
                );
                queue.generation = old.generation;
                queue.previous = Some(Box::new(old));
            }
            for buffer in &queue.buffers {
                buffer.retain(context);
            }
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
            let collision = simulate
                .then(|| {
                    self.collision
                        .previous(&gpu.collision, emitter, global_origin)
                })
                .flatten();
            if let Some((sample, _)) = collision {
                context.uploads().retain_charge(&sample.texture.allocation);
            }
            let image = match &emitter.geometry {
                ParticleGeometry::Atlas(Some(image)) => Some(context.sampled_image(image)?),
                _ => None,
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
                None,
                collision.map(|(sample, _)| sample.texture.allocation.id()),
                Some(particle_fields.sdf_residency()),
                queue.buffers[0].0.allocation_id(),
                state.storage.particles.0.allocation_id(),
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
                        [&particle_fields.wind_sampler, &particle_fields.sampler],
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
                context.insert_debug_marker("3d.particles.simulate");
                let mut compute = context.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some(LABEL),
                    timestamp_writes: None,
                });
                for (index, count) in [1, 1, groups, 1, groups, groups, 1, groups]
                    .into_iter()
                    .enumerate()
                {
                    if index <= 2 {
                        let group = if index == 1 {
                            &binding.expansion
                        } else {
                            &binding.compute
                        };
                        compute.set_bind_group(0, group, &[]);
                    }
                    compute.set_pipeline(gpu.compute[index].as_ref().unwrap());
                    compute.dispatch_workgroups(count, 1, 1);
                }
            }
            let (scene_group, scene_layout) = lighting.filter(|_| plan.key.lit).unwrap_or((
                &binding.fog,
                gpu.fog_layout.as_ref().expect("admitted fog layout"),
            ));
            let reactive = plan.reactive;
            if let (Some(pool), Some((update, ribbon))) = (&state.trail, &binding.trail) {
                if simulate {
                    let mut compute = context.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("3d.particles.trails"),
                        timestamp_writes: None,
                    });
                    compute.set_bind_group(0, update, &[]);
                    for (i, groups) in pool.size.dispatches(emitter.settings.blend) {
                        compute.set_pipeline(gpu.compute[i].as_ref().unwrap());
                        compute.dispatch_workgroups(groups, 1, 1);
                    }
                }
                let key = plan.ribbon_key();
                let pipeline = gpu.draws.entry(key).or_insert_with(|| {
                    key.pipeline(
                        device,
                        gpu.shader.get().expect("admitted particle shader"),
                        gpu.ribbon_layout.as_ref().expect("admitted ribbon layout"),
                        scene_layout,
                        gpu.pipeline_cache.as_ref(),
                    )
                });
                self.draws.push(Draw {
                    order: DrawOrder::new(view, emitter, index),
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
                if family.is_some_and(|f| f.ribbon_only) {
                    continue;
                }
            }
            let (draw_mesh, primitive_count) = match &emitter.geometry {
                ParticleGeometry::Billboard => (None, 6),
                ParticleGeometry::Atlas(Some(_)) => (None, 6),
                ParticleGeometry::Mesh(Some(mesh)) => {
                    let buffers = context.mesh_buffers(mesh)?;
                    let mut indices = buffers.indices.ok_or(WgpuRenderError::InvalidTarget(
                        "GPU particles require mesh indices",
                    ))?;
                    let selected = mesh
                        .draw_index_ranges()
                        .map(|range| range.len())
                        .sum::<usize>();
                    if selected != indices.count as usize {
                        let copy = match gpu.compact_indices.entry(indices.buffer.clone()) {
                            std::collections::hash_map::Entry::Occupied(slot) => slot.into_mut(),
                            std::collections::hash_map::Entry::Vacant(slot) => {
                                match CompactIndices::upload(
                                    context,
                                    mesh,
                                    selected,
                                    &gpu.budget,
                                    self.capture,
                                ) {
                                    Ok(copy) => slot.insert(copy),
                                    Err(WgpuRenderError::ByteBudget { .. }) => continue,
                                    Err(error) => return Err(error),
                                }
                            }
                        };
                        copy.used = self.capture;
                        context.uploads().retain_charge(&copy.allocation);
                        indices = copy.indices.clone();
                    }
                    let count = indices.count;
                    (
                        Some(DrawMesh {
                            vertices: buffers.vertex_buffer,
                            indices,
                        }),
                        count,
                    )
                }
                ParticleGeometry::Mesh(None) | ParticleGeometry::Atlas(None) => continue,
            };
            // Both indirect commands start with the primitive and live-instance counts. All
            // offsets are zero, including first_instance, for WebGPU Core indirect draws.
            context.write_buffer(
                &state.storage.indirect,
                0,
                bytemuck::bytes_of(&primitive_count),
            );
            let key = plan.key;
            let pipeline = gpu.draws.entry(key).or_insert_with(|| {
                key.pipeline(
                    device,
                    gpu.shader.get().expect("admitted particle shader"),
                    gpu.draw_layout.as_ref().expect("admitted draw layout"),
                    scene_layout,
                    gpu.pipeline_cache.as_ref(),
                )
            });
            self.draws.push(Draw {
                order: DrawOrder::new(view, emitter, index),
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
        // History is optional. Give the current view's simulation and draws first choice.
        self.collision.capture(
            &mut gpu.collision,
            context,
            view,
            depth,
            camera,
            &gpu.budget,
        )?;
        self.draws.sort_by(|a, b| a.order.compare(b.order));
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
            draw.record(pass, &draw.pipeline, &draw.scene);
        }
        Ok(())
    }
    fn prepare_surface_output(
        &mut self,
        output: nara_render_3d::FeatureSurfaceOutputs,
        ctx: &mut RenderFeature3dPrepare<'_, '_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if output == nara_render_3d::FeatureSurfaceOutputs::ReactiveMask
            && self.draw_view == Some(view.view.id)
            && let Some(gpu) = &mut self.gpu
        {
            let mut count = 0;
            for draw in self.draws.iter().filter(|d| d.reactive) {
                let key = draw.key.mask_key();
                gpu.draws.entry(key).or_insert_with(|| {
                    key.pipeline(
                        &gpu.device,
                        gpu.shader.get().expect("admitted particle shader"),
                        if key.geometry == DrawGeometry::Ribbon {
                            gpu.ribbon_layout.as_ref().expect("admitted ribbon layout")
                        } else {
                            gpu.draw_layout.as_ref().expect("admitted draw layout")
                        },
                        gpu.fog_layout.as_ref().expect("admitted fog layout"),
                        gpu.pipeline_cache.as_ref(),
                    )
                });
                count += 1;
            }
            ctx.record_draw_calls(count);
        }
        Ok(())
    }
    fn draw_surface_output(
        &mut self,
        output: nara_render_3d::FeatureSurfaceOutputs,
        pass: &mut wgpu::RenderPass<'_>,
        view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if output == nara_render_3d::FeatureSurfaceOutputs::ReactiveMask
            && self.draw_view == Some(view.view.id)
            && let Some(gpu) = &self.gpu
        {
            for draw in self.draws.iter().filter(|d| d.reactive) {
                if let Some(pipeline) = gpu.draws.get(&draw.key.mask_key()) {
                    draw.record(pass, pipeline, &draw.fog);
                }
            }
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.draws.clear();
        if let Some(gpu) = self.gpu.take()
            && let Some(epoch) = gpu.epoch
        {
            // The same renderer can drop all scene caches without draining its queue.
            self.saved_budget = Some((epoch, gpu.budget));
        }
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

#[derive(Clone, Copy)]
struct DrawOrder {
    alpha: bool,
    extraction: usize,
    depth: f32,
    entity: u64,
}
impl DrawOrder {
    fn new(view: &RenderFeature3dView<'_>, e: &Emitter, extraction: usize) -> Self {
        let center = e.transform.translation();
        Self {
            extraction,
            alpha: e.settings.blend == VfxBlendMode::Alpha,
            depth: (center - view.eye.truncate()).dot(view.forward),
            entity: e.entity.to_bits(),
        }
    }
    fn compare(self, other: Self) -> std::cmp::Ordering {
        self.alpha.cmp(&other.alpha).then_with(|| {
            if self.alpha {
                other
                    .depth
                    .total_cmp(&self.depth)
                    .then(self.entity.cmp(&other.entity))
            } else {
                self.extraction.cmp(&other.extraction)
            }
        })
    }
}
struct Draw {
    order: DrawOrder,
    key: DrawKey,
    reactive: bool,
    scene: wgpu::BindGroup,
    fog: wgpu::BindGroup,
    pipeline: wgpu::RenderPipeline,
    binding: wgpu::BindGroup,
    indirect: wgpu::Buffer,
    mesh: Option<DrawMesh>,
}

impl Draw {
    fn record(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        pipeline: &wgpu::RenderPipeline,
        scene: &wgpu::BindGroup,
    ) {
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, scene, &[]);
        pass.set_bind_group(1, &self.binding, &[]);
        if let Some(mesh) = &self.mesh {
            pass.set_vertex_buffer(0, mesh.vertices.slice(..));
            pass.set_index_buffer(mesh.indices.buffer.slice(..), mesh.indices.format);
            pass.draw_indexed_indirect(&self.indirect, 0);
        } else {
            pass.draw_indirect(&self.indirect, 0);
        }
    }
}
struct DrawMesh {
    vertices: wgpu::Buffer,
    indices: GpuMeshIndexBuffer,
}

struct CompactIndices {
    allocation: MeteredAllocation<wgpu::Buffer>,
    indices: GpuMeshIndexBuffer,
    used: u64,
}
impl CompactIndices {
    fn upload(
        context: &mut RenderFeature3dPrepare<'_, '_>,
        mesh: &MeshAsset,
        count: usize,
        budget: &GpuByteBudget,
        used: u64,
    ) -> Result<Self, WgpuRenderError> {
        let format = match mesh.indices() {
            Indices::U16(_) => wgpu::IndexFormat::Uint16,
            Indices::U32(_) => wgpu::IndexFormat::Uint32,
        };
        let count =
            u32::try_from(count).map_err(|_| WgpuRenderError::Capacity("particle indices"))?;
        let size = (u64::from(count) * format.byte_size() as u64)
            .next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT);
        let allocation = context.uploads().create_buffer(
            &wgpu::BufferDescriptor {
                label: Some("nara_gpu_particles_selected_indices"),
                size,
                usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
            Some(budget),
        )?;
        let buffer = allocation.get(context.gpu_context().epoch())?.clone();
        let mut bytes = Vec::with_capacity(size as usize);
        for range in mesh.draw_index_ranges() {
            bytes.extend_from_slice(match mesh.indices() {
                Indices::U16(indices) => bytemuck::cast_slice::<_, u8>(&indices[range]),
                Indices::U32(indices) => bytemuck::cast_slice::<_, u8>(&indices[range]),
            });
        }
        bytes.resize(size as usize, 0);
        context.write_buffer(&buffer, 0, &bytes);
        Ok(Self {
            allocation,
            indices: GpuMeshIndexBuffer {
                buffer,
                format,
                count,
            },
            used,
        })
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
        let events = options
            .family
            .map_or(if options.rule_count > 0 { 4096 } else { 0 }, |f| {
                f.budgets.events_per_tick
            })
            .min(4096);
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
    epoch: Option<GpuEpoch>,
    device: wgpu::Device,
    pipeline_cache: Option<wgpu::PipelineCache>,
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
    resetting: std::collections::HashSet<Entity>,
    draws: HashMap<DrawKey, wgpu::RenderPipeline>,
    compact_indices: HashMap<wgpu::Buffer, CompactIndices>,
    emitters: HashMap<Entity, EmitterGpu>,
    collision: CollisionDepths,
}

const PARTICLE_WORKGROUPS: [[u32; 3]; 13] = [
    crate::shader::builtin::GPU_PARTICLES_CS_BEGIN_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_EXPAND_EVENTS_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_RANK_DEAD_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_PREFIX_DEAD_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_SIMULATE_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_RANK_ALIVE_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_PREFIX_ALIVE_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_SCATTER_ALIVE_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_TRAIL_UPDATE_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_TRAIL_COMPACT_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_TRAIL_RANK_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_TRAIL_PREFIX_WORKGROUP_SIZE,
    crate::shader::builtin::GPU_PARTICLES_CS_TRAIL_SCATTER_WORKGROUP_SIZE,
];
const COMPUTE: [&str; 13] = [
    "cs_begin",
    "cs_expand_events",
    "cs_rank_dead",
    "cs_prefix_dead",
    "cs_simulate",
    "cs_rank_alive",
    "cs_prefix_alive",
    "cs_scatter_alive",
    "cs_trail_update",
    "cs_trail_compact",
    "cs_trail_rank",
    "cs_trail_prefix",
    "cs_trail_scatter",
];
impl DeviceParticles {
    fn shader(&self) -> &wgpu::ShaderModule {
        self.shader.get_or_init(|| {
            self.device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(LABEL),
                    source: wgpu::ShaderSource::Wgsl(GPU_PARTICLES().into()),
                })
        })
    }

    fn admit_compute(
        i: usize,
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
        entries: &[wgpu::BindGroupLayoutEntry],
    ) -> Result<(), WgpuRenderError> {
        let size = PARTICLE_WORKGROUPS[i];
        let shared = match COMPUTE[i] {
            "cs_rank_dead" => size[0] * 4 + 16,
            "cs_rank_alive" | "cs_trail_rank" => size[0] * 4,
            _ => 0,
        };
        nara_render_core::gpu::PipelineTarget::admit_compute(
            gpu,
            COMPUTE[i],
            &[entries],
            size,
            shared,
        )
    }

    fn admit_visible(
        state: Option<&Self>,
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
        plans: &[EmitterPlan],
    ) -> Result<(), WgpuRenderError> {
        let needs_compute = |i: usize| state.is_none_or(|s| s.compute[i].is_none());
        if (0..8).any(needs_compute) {
            let (simulation, _) = particle_layout_entries();
            let expansion = expansion_entries();
            for i in (0..8).filter(|&i| needs_compute(i)) {
                Self::admit_compute(i, gpu, if i == 1 { &expansion } else { &simulation })?;
            }
        }
        if state.is_none_or(|s| s.draw_layout.is_none()) {
            Self::admit_draw_group(gpu, &draw_entries(false))?;
        }
        let mut compute = [false; COMPUTE.len()];
        let mut draws = std::collections::HashSet::new();
        let mut ribbon_group_admitted = state.is_some_and(|s| s.ribbon_layout.is_some());
        for plan in plans {
            let mut check_draw = |key: DrawKey| -> Result<(), WgpuRenderError> {
                for key in std::iter::once(key).chain(plan.reactive.then_some(key.mask_key())) {
                    if state.is_none_or(|s| !s.draws.contains_key(&key)) && draws.insert(key) {
                        key.admit(gpu)?;
                    }
                }
                Ok(())
            };
            if plan.trail.is_some() {
                for &i in trails::stages(plan.key.blend) {
                    if needs_compute(i) && !compute[i] {
                        Self::admit_compute(i, gpu, &trail_layout_entries())?;
                        compute[i] = true;
                    }
                }
                check_draw(plan.ribbon_key())?;
                if !ribbon_group_admitted {
                    Self::admit_draw_group(gpu, &draw_entries(true))?;
                    ribbon_group_admitted = true;
                }
            }
            if plan.draw_particles {
                check_draw(plan.key)?;
            }
        }
        Ok(())
    }

    fn ensure_base(
        &mut self,
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.ensure_draw_group(gpu, false)?;
        for i in 0..8 {
            self.ensure_compute(i, gpu)?;
        }
        Ok(())
    }

    fn admit_draw_group(
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
        entries: &[wgpu::BindGroupLayoutEntry],
    ) -> Result<(), WgpuRenderError> {
        nara_render_core::gpu::PipelineTarget::Raster {
            colors: &[],
            depth: None,
            samples: 1,
            vertex_buffers: 0,
        }
        .admit(gpu, LABEL, &[&[froxel_lut_layout(8)], entries])
    }

    fn ensure_compute(
        &mut self,
        i: usize,
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
    ) -> Result<(), WgpuRenderError> {
        if self.compute[i].is_some() {
            return Ok(());
        }
        let (slot, entries): (_, &[_]) = match i {
            1 => (&mut self.expansion_layout, &expansion_entries()),
            0..8 => (&mut self.compute_layout, &particle_layout_entries().0),
            _ => (&mut self.trail_layout, &trail_layout_entries()),
        };
        Self::admit_compute(i, gpu, entries)?;
        let group = slot.get_or_insert_with(|| {
            self.device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some(COMPUTE[i]),
                    entries,
                })
        });
        let layout = pipeline_layout(&self.device, group);
        self.compute[i] = Some(create_compute_pipeline(
            &self.device,
            &wgpu::ComputePipelineDescriptor {
                label: Some(LABEL),
                layout: Some(&layout),
                module: self.shader(),
                entry_point: Some(COMPUTE[i]),
                compilation_options: Default::default(),
                cache: self.pipeline_cache.as_ref(),
            },
        ));
        Ok(())
    }

    fn ensure_draw_group(
        &mut self,
        gpu: nara_render_core::gpu::PipelineDevice<'_>,
        ribbon: bool,
    ) -> Result<(), WgpuRenderError> {
        let slot = if ribbon {
            &mut self.ribbon_layout
        } else {
            &mut self.draw_layout
        };
        if slot.is_none() {
            let entries = draw_entries(ribbon);
            Self::admit_draw_group(gpu, &entries)?;
            self.fog_layout.get_or_insert_with(|| {
                self.device
                    .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                        label: Some(LABEL),
                        entries: &[froxel_lut_layout(8)],
                    })
            });
            *slot = Some(
                self.device
                    .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                        label: Some(LABEL),
                        entries: &entries,
                    }),
            );
        }
        Ok(())
    }

    fn new(
        device: &wgpu::Device,
        pipeline_cache: Option<&wgpu::PipelineCache>,
        limit: u64,
    ) -> Self {
        Self {
            epoch: None,
            device: device.clone(),
            pipeline_cache: pipeline_cache.cloned(),
            shader: Default::default(),
            expansion_layout: None,
            compute_layout: None,
            fog_layout: None,
            draw_layout: None,
            trail_layout: None,
            ribbon_layout: None,
            compute: Default::default(),
            fields: None,
            budget: GpuByteBudget::new(limit),
            pending_views: Vec::new(),
            events: HashMap::new(),
            hidden: Vec::new(),
            resetting: Default::default(),
            draws: HashMap::new(),
            compact_indices: HashMap::new(),
            emitters: HashMap::new(),
            collision: CollisionDepths::default(),
        }
    }
}

pub(super) fn expansion_entries() -> [wgpu::BindGroupLayoutEntry; 4] {
    let (entries, _) = particle_layout_entries();
    [0, 3, 4, 17].map(|binding| *entries.iter().find(|e| e.binding == binding).unwrap())
}

pub(super) fn particle_layout_entries() -> (
    [wgpu::BindGroupLayoutEntry; 16],
    [wgpu::BindGroupLayoutEntry; 7],
) {
    use wgpu::{BufferBindingType as Buffer, ShaderStages as Stages};
    let storage = Buffer::Storage { read_only: false };
    let readonly = Buffer::Storage { read_only: true };
    let uniform_size = wgpu::BufferSize::new(size_of::<Params>() as u64);
    let buffer = |binding, visibility, ty, min_binding_size| wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        count: None,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size,
        },
    };
    let depth = |visibility| wgpu::BindGroupLayoutEntry {
        binding: 5,
        visibility,
        count: None,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Depth,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
    };
    let sampled = |binding, visibility, view_dimension, filterable| wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        count: None,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable },
            view_dimension,
            multisampled: false,
        },
    };
    use wgpu::TextureViewDimension::{D2, D2Array};
    (
        [
            buffer(0, Stages::COMPUTE, Buffer::Uniform, uniform_size),
            buffer(16, Stages::COMPUTE, readonly, None),
            buffer(17, Stages::COMPUTE, readonly, None),
            buffer(18, Stages::COMPUTE, storage, None),
            sampled(19, Stages::COMPUTE, wgpu::TextureViewDimension::D3, true),
            wgpu::BindGroupLayoutEntry {
                visibility: Stages::COMPUTE,
                ..sampler_layout_entry(20)
            },
            buffer(1, Stages::COMPUTE, storage, None),
            buffer(2, Stages::COMPUTE, storage, None),
            buffer(3, Stages::COMPUTE, storage, None),
            buffer(4, Stages::COMPUTE, storage, None),
            depth(Stages::COMPUTE),
            sampled(9, Stages::COMPUTE, D2, false),
            sampled(10, Stages::COMPUTE, D2, false),
            sampled(11, Stages::COMPUTE, D2Array, false),
            sampled(12, Stages::COMPUTE, D2, true),
            wgpu::BindGroupLayoutEntry {
                visibility: Stages::COMPUTE,
                ..sampler_layout_entry(13)
            },
        ],
        [
            buffer(0, Stages::VERTEX_FRAGMENT, Buffer::Uniform, uniform_size),
            depth(Stages::FRAGMENT),
            buffer(6, Stages::VERTEX, readonly, None),
            buffer(7, Stages::VERTEX, readonly, None),
            froxel_lut_layout(8),
            sampled(14, Stages::FRAGMENT, D2, true),
            sampler_layout_entry(15),
        ],
    )
}

fn pipeline_layout(device: &wgpu::Device, group: &wgpu::BindGroupLayout) -> wgpu::PipelineLayout {
    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(LABEL),
        bind_group_layouts: &[Some(group)],
        immediate_size: 0,
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum DrawGeometry {
    Billboard,
    Mesh,
    Atlas,
    Ribbon,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct DrawKey {
    format: wgpu::TextureFormat,
    depth: wgpu::TextureFormat,
    samples: u32,
    blend: VfxBlendMode,
    geometry: DrawGeometry,
    lit: bool,
    mask: bool,
}

impl DrawKey {
    fn admit(self, gpu: nara_render_core::gpu::PipelineDevice<'_>) -> Result<(), WgpuRenderError> {
        let target = nara_render_core::gpu::PipelineTarget::Raster {
            colors: &[self.format],
            depth: Some(self.depth),
            samples: self.samples,
            vertex_buffers: u32::from(self.geometry == DrawGeometry::Mesh),
        };
        let layout = (self.geometry == DrawGeometry::Mesh).then_some(Vertex::LAYOUT);
        let draw = draw_entries(self.geometry == DrawGeometry::Ribbon);
        if self.lit {
            target.admit_with_vertices(
                gpu,
                "lit GPU particles",
                &[&nara_render_3d::scene_lighting_layout_entries(), &draw],
                layout.as_slice(),
            )
        } else {
            target.admit_with_vertices(
                gpu,
                "unlit GPU particles",
                &[&[froxel_lut_layout(8)], &draw],
                layout.as_slice(),
            )
        }
    }

    fn mask_key(self) -> Self {
        Self {
            lit: false,
            mask: true,
            format: wgpu::TextureFormat::R8Unorm,
            // The reactive mask uses resolved depth even for an MSAA view.
            samples: 1,
            blend: VfxBlendMode::Alpha,
            ..self
        }
    }
    fn pipeline(
        self,
        device: &wgpu::Device,
        shader: &wgpu::ShaderModule,
        group: &wgpu::BindGroupLayout,
        scene: &wgpu::BindGroupLayout,
        cache: Option<&wgpu::PipelineCache>,
    ) -> wgpu::RenderPipeline {
        let (vertex, fragment, buffers): (_, _, &[_]) = match self.geometry {
            DrawGeometry::Billboard => ("vs_quad", "fs_billboard", &[]),
            DrawGeometry::Mesh => ("vs_mesh", "fs_mesh", &[Some(Vertex::LAYOUT)]),
            DrawGeometry::Ribbon => ("vs_ribbon", "fs_ribbon", &[]),
            DrawGeometry::Atlas => ("vs_atlas", "fs_atlas", &[]),
        };
        let fragment = match (self.mask, self.lit, self.geometry) {
            (true, _, DrawGeometry::Billboard) => "fs_mask_billboard",
            (true, _, DrawGeometry::Atlas) => "fs_mask_atlas",
            (true, _, DrawGeometry::Mesh) => "fs_mask_mesh",
            (true, _, DrawGeometry::Ribbon) => "fs_mask_ribbon",
            (_, true, DrawGeometry::Billboard) => "fs_lit_billboard",
            (_, true, DrawGeometry::Atlas) => "fs_lit_atlas",
            (_, true, DrawGeometry::Mesh) => "fs_lit_mesh",
            (_, true, DrawGeometry::Ribbon) => "fs_lit_ribbon",
            _ => fragment,
        };
        let max = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Max,
        };
        RasterPipeline {
            vertex: (shader, vertex),
            buffers,
            layout: Some(
                &device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some(LABEL),
                    bind_group_layouts: &[Some(scene), Some(group)],
                    immediate_size: 0,
                }),
            ),
            depth: Some(depth_state(
                self.depth,
                false,
                wgpu::CompareFunction::GreaterEqual,
            )),
            samples: self.samples,
            cache,
            ..RasterPipeline::fullscreen(
                LABEL,
                shader,
                fragment,
                &[Some(wgpu::ColorTargetState {
                    blend: Some(if self.mask {
                        wgpu::BlendState {
                            color: max,
                            alpha: max,
                        }
                    } else {
                        blend_state(self.blend)
                    }),
                    ..self.format.into()
                })],
            )
        }
        .create(device)
    }
}

// All views share one particle pool. Only its submitting target advances the clock.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum SimulationCommit {
    Noop,
    ResetOnly,
    Step,
    ResetAndStep,
}
impl SimulationCommit {
    fn from_actions(reset: bool, step: bool) -> Self {
        match (reset, step) {
            (true, true) => Self::ResetAndStep,
            (true, false) => Self::ResetOnly,
            (false, true) => Self::Step,
            _ => Self::Noop,
        }
    }
    fn reset(self) -> bool {
        matches!(self, Self::ResetOnly | Self::ResetAndStep)
    }
    fn stepped(self) -> bool {
        matches!(self, Self::Step | Self::ResetAndStep)
    }
}
#[derive(Default)]
struct SimulationClock {
    committed: Option<(u32, f64)>,
    pending: Option<(RenderTarget, u32, f64)>,
}

impl SimulationClock {
    fn stage(
        &mut self,
        clock: &GpuParticleSpawnClock,
        frame: u32,
        target: RenderTarget,
        playing: bool,
        reset: bool,
    ) -> f32 {
        if self.pending.is_some() || !playing || clock.delta_seconds <= 0.0 {
            return 0.0;
        }
        let dt = match self.committed.filter(|_| !reset) {
            // Match the shader's frame guard on a second submission of the same extraction.
            Some((last, _)) if last == frame => 0.0,
            Some((_, elapsed)) => (clock.elapsed_seconds - elapsed).clamp(0.0, 0.5) as f32,
            // Fresh, resized and restarted pools have no surviving particles to catch up.
            None => clock.delta_seconds.min(0.25),
        };
        if dt > 0.0 {
            self.pending = Some((target, frame, clock.elapsed_seconds));
        }
        dt
    }

    // A paused restart can clear the pool without dispatching a simulation.
    fn finish(
        &mut self,
        target: Option<RenderTarget>,
        submitted: bool,
        reset: bool,
    ) -> SimulationCommit {
        let pending = self
            .pending
            .take_if(|(owner, ..)| target.is_none_or(|target| target == *owner));
        if !submitted || (!reset && pending.is_none()) {
            return SimulationCommit::Noop;
        }
        self.committed = pending.map(|(_, frame, elapsed)| (frame, elapsed));
        SimulationCommit::from_actions(reset, pending.is_some())
    }
}

/// New allocations publish on commit. Displaced allocations retire on commit.
#[derive(Default)]
struct PoolLifetime {
    created_for: Option<RenderTarget>,
    retire_for: Option<RenderTarget>,
}
impl PoolLifetime {
    fn settle(&mut self, target: Option<RenderTarget>, submitted: bool) -> bool {
        let matches = |owner: &mut RenderTarget| target.is_none_or(|target| *owner == target);
        let created = self.created_for.take_if(matches).is_some();
        let retired = self.retire_for.take_if(matches).is_some();
        if submitted { !retired } else { !created }
    }
}

/// Queue ownership follows the target which first encoded the family this frame.
struct EventQueue {
    lifetime: PoolLifetime,
    previous: Option<Box<EventQueue>>,
    buffers: [PoolBuffer; 2],
    parity: usize,
    generation: u32,
    step: u32,
    owner: Option<RenderTarget>,
    reset: bool,
    stepped: bool,
    capacity: u32,
}
impl EventQueue {
    fn buffer_bytes(capacity: u32) -> u64 {
        16 + u64::from(capacity.max(1)) * 64
    }

    fn bytes(capacity: u32) -> u64 {
        2 * Self::buffer_bytes(capacity)
    }
    fn new(
        ctx: &mut RenderFeature3dPrepare<'_, '_>,
        capacity: u32,
        budget: &GpuByteBudget,
    ) -> Result<Self, WgpuRenderError> {
        let capacity = capacity.min(4096);
        let mut make = || {
            PoolBuffer::new(
                ctx,
                Self::buffer_bytes(capacity),
                wgpu::BufferUsages::STORAGE,
                budget,
            )
        };
        let buffers = [make()?, make()?];
        Ok(Self::unpublished(
            buffers,
            capacity,
            ctx.frame_packet().temporal_target(),
        ))
    }
    fn unpublished(buffers: [PoolBuffer; 2], capacity: u32, target: RenderTarget) -> Self {
        Self {
            lifetime: PoolLifetime {
                created_for: Some(target),
                ..Default::default()
            },
            previous: None,
            buffers,
            parity: 0,
            generation: 1,
            step: 0,
            owner: None,
            reset: false,
            stepped: false,
            capacity,
        }
    }
    fn settle(&mut self, target: Option<RenderTarget>, submitted: bool) -> bool {
        self.finish(target, submitted);
        self.lifetime.settle(target, submitted)
    }
    fn stage(
        &mut self,
        ctx: &mut RenderFeature3dPrepare<'_, '_>,
        target: RenderTarget,
        reset: bool,
        step: bool,
    ) {
        if !step && !reset {
            return;
        }
        if self.owner.is_some_and(|owner| owner != target) {
            return;
        }
        if self.owner.is_none() {
            self.owner = Some(target);
            self.reset = reset;
            if reset {
                for queue in &self.buffers {
                    ctx.encoder().clear_buffer(queue, 0, None);
                }
            } else {
                ctx.encoder()
                    .clear_buffer(&self.buffers[1 - self.parity], 0, Some(16));
            }
        }
        self.stepped |= step;
    }
    fn stream(&self, index: u32) -> [u32; 4] {
        [
            if self.reset {
                self.generation.wrapping_add(1).max(1)
            } else {
                self.generation
            },
            if self.reset { 0 } else { self.step },
            index,
            self.capacity,
        ]
    }
    fn finish(&mut self, target: Option<RenderTarget>, submitted: bool) {
        if self.owner.is_none() || target.is_some() && target != self.owner {
            return;
        }
        if let Some(old) = self.previous.take()
            && !submitted
        {
            *self = *old;
            return;
        }
        if submitted {
            let commit = SimulationCommit::from_actions(self.reset, self.stepped);
            if commit.reset() {
                self.generation = self.stream(0)[0];
                self.step = 0;
            }
            if commit.stepped() {
                self.step = self.step.wrapping_add(1);
                self.parity ^= 1;
            }
        }
        self.owner = None;
        self.reset = false;
        self.stepped = false;
    }
}
struct EmitterGpu {
    lifetime: PoolLifetime,
    clock: SimulationClock,
    previous: Option<(RenderTarget, Box<EmitterGpu>)>,
    last_used: u64,
    capacity: u32,
    identity: Arc<()>,
    pending_reset: Option<(RenderTarget, Arc<()>)>,
    storage: Storage,
    trail: Option<TrailPool>,
    previous_trail: Option<(RenderTarget, Option<TrailPool>)>,
    // Keep the last submitted emission count until the new pool submits a simulation.
    previous_indirect: Option<Arc<PoolBuffer>>,
    views: ViewResourceMap<RenderViewId, EmitterViewState>,
}

type BindingKey = (bool, [wgpu::TextureView; 8], usize);
struct EmitterViewState {
    uniform: PoolBuffer,
    collision_uniform: Option<PoolBuffer>,
    used: u64,
    bindings: ResidencyBindGroupCache<BindingKey, ViewBinding>,
}

struct Storage {
    particles: PoolBuffer,
    alive: PoolBuffer,
    indirect: Arc<PoolBuffer>,
    ranks: PoolBuffer,
}

// Maintenance runs even for emitters excluded from all view demands.
fn pool_policy(world: &World, entity: Entity, age: u64) -> Option<bool> {
    if world.get::<GpuParticleEmitter3d>(entity)?.capacity() == 0
        || world.get::<GpuParticlePlayback>(entity)?.mode() == GpuParticlePlaybackMode::Stopped
        || age > 120
    {
        return None;
    }
    world.get::<GpuParticleSpawnClock>(entity)?;
    world.get::<GlobalTransform>(entity)?;
    Some(world.get::<crate::GpuParticleTrail3d>(entity).is_some())
}
struct PoolBuffer(ResidentBuffer);
impl std::ops::Deref for PoolBuffer {
    type Target = wgpu::Buffer;
    fn deref(&self) -> &Self::Target {
        self.0.buffer().expect("committed particle buffer")
    }
}
impl PoolBuffer {
    fn new(
        ctx: &mut RenderFeature3dPrepare<'_, '_>,
        size: u64,
        usage: wgpu::BufferUsages,
        budget: &GpuByteBudget,
    ) -> Result<Self, WgpuRenderError> {
        if usage.contains(wgpu::BufferUsages::STORAGE) {
            check_storage_size(size, &ctx.device().limits())?;
        }
        let mut buffer = ResidentBuffer::new(LABEL, usage)?.with_growth(BufferGrowth::Exact);
        let stamp = ctx.frame_packet().presentation_stamp();
        buffer.stage_capacity(&mut ctx.uploads(), stamp, size, Some(budget))?;
        // The complete pool is staged as a unit until the owning target settles.
        buffer.finish_staged(stamp, true, None, |_| {});
        Ok(Self(buffer))
    }
    fn retain(&self, ctx: &mut RenderFeature3dPrepare<'_, '_>) {
        if let Some(a) = self.0.recording() {
            ctx.uploads().retain_charge(a);
        }
    }
}
impl EmitterGpu {
    fn storage_sizes(capacity: u32) -> [u64; 4] {
        let n = u64::from(capacity);
        let groups = u64::from(capacity.div_ceil(GPU_PARTICLES_CS_RANK_DEAD_WORKGROUP_SIZE[0]));
        [
            n * PARTICLE_STRIDE,
            n * 4,
            INDIRECT_BYTES,
            (n + groups + 4096) * 4,
        ]
    }

    fn checked_storage_sizes(
        capacity: u32,
        limits: &wgpu::Limits,
    ) -> Result<[u64; 4], WgpuRenderError> {
        let sizes = Self::storage_sizes(capacity);
        for bytes in sizes {
            check_storage_size(bytes, limits)?;
        }
        Ok(sizes)
    }
    fn storage_bytes(capacity: u32) -> Option<u64> {
        Self::storage_sizes(capacity)
            .into_iter()
            .try_fold(0u64, u64::checked_add)
    }
    fn resident_bytes(&self) -> Option<u64> {
        let base = Self::storage_bytes(self.capacity)?
            .checked_add(self.previous_indirect.as_ref().map_or(0, |b| b.size()))?
            .checked_add(match &self.trail {
                Some(t) => t.size.resident_bytes()?,
                None => 0,
            })?;
        self.views.values().try_fold(base, |total, v| {
            total.checked_add(
                v.uniform.size() + v.collision_uniform.as_ref().map_or(0, |b| b.size()),
            )
        })
    }
    fn new(
        context: &mut RenderFeature3dPrepare<'_, '_>,
        capacity: u32,
        identity: Arc<()>,
        budget: &GpuByteBudget,
    ) -> Result<Self, WgpuRenderError> {
        let storage = wgpu::BufferUsages::STORAGE;
        let [particles, alive, indirect, ranks] =
            Self::checked_storage_sizes(capacity, &context.device().limits())?;
        Ok(Self {
            capacity,
            identity,
            clock: SimulationClock::default(),
            previous: None,
            lifetime: PoolLifetime::default(),
            last_used: 0,
            pending_reset: None,
            views: Default::default(),
            previous_indirect: None,
            trail: None,
            previous_trail: None,
            storage: Storage {
                particles: PoolBuffer::new(context, particles, storage, budget)?,
                alive: PoolBuffer::new(context, alive, storage, budget)?,
                indirect: Arc::new(PoolBuffer::new(
                    context,
                    indirect,
                    storage | wgpu::BufferUsages::INDIRECT | wgpu::BufferUsages::COPY_SRC,
                    budget,
                )?),
                ranks: PoolBuffer::new(context, ranks, storage, budget)?,
            },
        })
    }
}

#[derive(Clone)]
struct ViewBinding {
    expansion: wgpu::BindGroup,
    compute: wgpu::BindGroup,
    fog: wgpu::BindGroup,
    draw: wgpu::BindGroup,
    trail: Option<(wgpu::BindGroup, wgpu::BindGroup)>,
}

impl ViewBinding {
    #[allow(clippy::too_many_arguments)]
    fn new(
        device: &wgpu::Device,
        [compute, draw, fog_layout, expansion]: [&wgpu::BindGroupLayout; 4],
        [wind_sampler, atlas_sampler]: [&wgpu::Sampler; 2],
        (uniform, collision_uniform): (&wgpu::Buffer, Option<&wgpu::Buffer>),
        storage: &Storage,
        textures: [&wgpu::TextureView; 8],
        (fields, queue): (&interactions::FieldsGpu, &EventQueue),
        trail: Option<(&TrailPool, &wgpu::BindGroupLayout, &wgpu::BindGroupLayout)>,
    ) -> Self {
        fn buffer(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
            wgpu::BindGroupEntry {
                binding,
                resource: buffer.as_entire_binding(),
            }
        }
        let [
            depth,
            fog,
            terrain,
            hydrology,
            accumulation,
            wind,
            image,
            collision,
        ] = textures;
        let compute = bind_group_with_kind(
            device,
            BindGroupKind::Geometry,
            LABEL,
            compute,
            &[
                buffer(0, collision_uniform.unwrap_or(uniform)),
                buffer(16, &fields.buffer),
                buffer(17, &queue.buffers[queue.parity]),
                buffer(18, &queue.buffers[1 - queue.parity]),
                texture_binding(19, &fields.volume().1),
                sampler_binding(20, &fields.sampler),
                buffer(1, &storage.particles),
                buffer(2, &storage.alive),
                buffer(3, &storage.indirect),
                buffer(4, &storage.ranks),
                texture_binding(5, collision),
                texture_binding(9, terrain),
                texture_binding(10, hydrology),
                texture_binding(11, accumulation),
                texture_binding(12, wind),
                sampler_binding(13, wind_sampler),
            ],
        );
        let draw = bind_group_with_kind(
            device,
            BindGroupKind::Geometry,
            LABEL,
            draw,
            &[
                buffer(0, uniform),
                texture_binding(5, depth),
                buffer(6, &storage.particles),
                buffer(7, &storage.alive),
                texture_binding(14, image),
                sampler_binding(15, atlas_sampler),
            ],
        );
        let trail = trail.map(|(pool, layout, ribbon)| {
            let update = pool.bindings(device, layout, uniform, storage);
            let [points, segments] = pool.draw_entries();
            let draw = bind_group_with_kind(
                device,
                BindGroupKind::Geometry,
                LABEL,
                ribbon,
                &[
                    buffer(0, uniform),
                    texture_binding(5, depth),
                    buffer(6, &storage.particles),
                    texture_binding(14, image),
                    sampler_binding(15, atlas_sampler),
                    points,
                    segments,
                ],
            );
            (update, draw)
        });
        Self {
            expansion: bind_group_with_kind(
                device,
                BindGroupKind::Geometry,
                "3d.particles.expand",
                expansion,
                &[
                    buffer(0, uniform),
                    buffer(3, &storage.indirect),
                    buffer(4, &storage.ranks),
                    buffer(17, &queue.buffers[queue.parity]),
                ],
            ),
            compute,
            draw,
            trail,
            fog: bind_group_with_kind(
                device,
                BindGroupKind::Geometry,
                LABEL,
                fog_layout,
                &[froxel_lut_entry(8, fog)],
            ),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Params {
    view_proj: [[f32; 4]; 4],
    inv_view_proj: [[f32; 4]; 4],
    emitter: [[f32; 4]; 4],
    rotation: [f32; 4],
    right: [f32; 4],
    up: [f32; 4],
    viewport: [f32; 4],
    shape: [f32; 4],
    initial_velocity: [f32; 4],
    spread: [f32; 4],
    gravity_drag: [f32; 4],
    life_size: [f32; 4],
    start_color: [f32; 4],
    end_color: [f32; 4],
    collision: [f32; 4],
    time_wind: [f32; 4],
    counts: [u32; 4],
    control: [u32; 4],
    froxel_range: [f32; 4],
    depth_axis: [f32; 4],
    camera_high: [f32; 4],
    camera_low: [f32; 4],
    emitter_low: [f32; 4],
    gust_origin: [f32; 4],
    curl_origin: [f32; 4],
    angular_min: [f32; 4],
    angular_max: [f32; 4],
    aerodynamics: [f32; 4],
    world_control: [u32; 4],
    rest: [f32; 4],
    terrain_uv: [f32; 4],
    hydrology_uv: [f32; 4],
    accumulation_uv: [[f32; 4]; 3],
    field_heights: [f32; 4],
    globals: GlobalShaderParams,
    mesh_scale: [f32; 4],
    sun_direction: [f32; 4],
    sun_radiance: [f32; 4],
    ambient: [f32; 4],
    stream: [u32; 4],
    interaction: [u32; 4],
    rules: [[u32; 4]; 16],
    sdf_from_relative: [[f32; 4]; 4],
    trail: [f32; 4],
    trail_counts: [u32; 4],
    scene_origin: [f32; 4],
    atlas: [u32; 4],
}

impl Params {
    fn new(
        view: &RenderFeature3dView<'_>,
        emitter: &Emitter,
        time: VirtualTime,
        sim_dt: f32,
        froxel_range: [f32; 4],
        ParticleCamera {
            clip,
            viewport: vp,
            origin,
        }: ParticleCamera,
        field_origin: [f64; 3],
    ) -> Self {
        let settings = emitter.settings;
        let inverse = clip.inverse();
        let center = inverse.project_point3(Vec3::Z);
        let right = (inverse.project_point3(Vec3::X + Vec3::Z) - center).normalize_or(Vec3::X);
        let up = (inverse.project_point3(Vec3::Y + Vec3::Z) - center).normalize_or(Vec3::Y);
        let [a, b] = settings
            .lifetime_range
            .to_array()
            .map(|value| nonnegative(value).clamp(0.001, 3600.0));
        let capacity = settings.capacity();
        let (shape, size) = match settings.spawn_shape {
            GpuParticleSpawnShape3d::Point => (0, Vec3::ZERO),
            GpuParticleSpawnShape3d::Box { half_extents } => (1, sane_vec(half_extents).abs()),
            GpuParticleSpawnShape3d::Sphere { radius } => {
                (2, Vec3::splat(nonnegative(radius).min(1.0e5)))
            }
            GpuParticleSpawnShape3d::Ring {
                inner_radius,
                outer_radius,
            } => {
                let outer = nonnegative(outer_radius).min(1.0e5);
                (
                    3,
                    Vec3::new(nonnegative(inner_radius).min(outer), outer, 0.0),
                )
            }
        };
        let basis = emitter.origin.basis(view.temporal.world_origin_offset);
        let local = emitter.transform.translation().as_dvec3().to_array();
        let emitter_position = std::array::from_fn(|axis| local[axis] + basis[axis]);
        let [emitter_high, emitter_low] = split_position(emitter_position);
        let [camera_high, camera_low] =
            split_position(std::array::from_fn(|axis| origin[axis] + basis[axis]));
        let mut emitter_matrix = Mat4::from(emitter.transform.affine()).to_cols_array_2d();
        emitter_matrix[3] = emitter_high;
        let curl_scale = nonnegative(settings.curl_turbulence_scale).min(1.0e4);
        let phase = |frequency: f32, [x, y, z]: [f64; 3]| {
            [x, y, z, 0.0]
                .map(|axis| (axis * f64::from(frequency)).rem_euclid(std::f64::consts::TAU) as f32)
        };
        let angular_min = sane_vec(settings.angular_velocity_min);
        let angular_max = sane_vec(settings.angular_velocity_max);
        let world = settings.world_interaction;
        let atlas = match settings.renderer {
            GpuParticleRenderer3d::Atlas {
                columns,
                rows,
                random_frame,
                frame_rate,
            } => [
                columns.max(1),
                rows.max(1),
                u32::from(random_frame),
                nonnegative(frame_rate).min(1.0e6).to_bits(),
            ],
            _ => [1, 1, 0, 0],
        };
        Self {
            view_proj: clip.to_cols_array_2d(),
            inv_view_proj: inverse.to_cols_array_2d(),
            emitter: emitter_matrix,
            rotation: emitter.transform.rotation().to_array(),
            right: right.extend(0.0).to_array(),
            up: up.extend(0.0).to_array(),
            viewport: [
                vp.physical_x as f32,
                vp.physical_y as f32,
                vp.physical_width as f32,
                vp.physical_height as f32,
            ],
            shape: size.extend(0.0).to_array(),
            initial_velocity: sane_vec(settings.initial_velocity).extend(0.0).to_array(),
            spread: sane_vec(settings.velocity_spread)
                .abs()
                .extend(0.0)
                .to_array(),
            gravity_drag: sane_vec(settings.gravity)
                .extend(nonnegative(settings.drag).min(1.0e4))
                .to_array(),
            life_size: [
                a.min(b),
                a.max(b),
                nonnegative(settings.start_size).min(1.0e5),
                nonnegative(settings.end_size).min(1.0e5),
            ],
            start_color: visible_color(settings.start_color)
                .map(|value| value.min(nara_core::MAX_HALF_FLOAT)),
            end_color: visible_color(settings.end_color)
                .map(|value| value.min(nara_core::MAX_HALF_FLOAT)),
            collision: [
                0.0,
                nonnegative(settings.restitution).min(1.0),
                nonnegative(settings.collision_friction).min(1.0),
                nonnegative(settings.soft_depth),
            ],
            time_wind: [
                sim_dt,
                emitter.clock.elapsed_seconds.rem_euclid(65536.0) as f32,
                nonnegative(settings.wind_influence).min(1.0e5),
                view.fog_uniform[4][3],
            ],
            counts: [
                capacity,
                emitter.clock.total,
                emitter.clock.current,
                time.frame as u32,
            ],
            control: [
                shape,
                emitter.entity.to_bits() as u32,
                dispatch::dispatch_workgroups_1d(
                    capacity,
                    GPU_PARTICLES_CS_RANK_DEAD_WORKGROUP_SIZE,
                )[0],
                u32::from(settings.blend == VfxBlendMode::Additive),
            ],
            froxel_range,
            camera_high,
            camera_low,
            emitter_low,
            gust_origin: phase(0.61, [field_origin[2], field_origin[0], field_origin[1]]),
            curl_origin: phase(curl_scale, field_origin),
            angular_min: angular_min.min(angular_max).extend(0.0).to_array(),
            angular_max: angular_min.max(angular_max).extend(0.0).to_array(),
            aerodynamics: [
                nonnegative(settings.aerodynamic_drag).min(1.0e4),
                nonnegative(settings.flutter_lift).min(1.0e4),
                nonnegative(settings.curl_turbulence_strength).min(1.0e4),
                curl_scale,
            ],
            world_control: [
                u32::from(world.collide_terrain_field),
                u32::from(world.float_on_hydrology),
                0,
                0,
            ],
            rest: [
                nonnegative(world.settle_lifetime_seconds),
                nonnegative(world.rest_normal_align).min(1.0),
                nonnegative(world.flow_drag),
                nonnegative(world.ice_thickness_threshold),
            ],
            terrain_uv: [0.0; 4],
            hydrology_uv: [0.0; 4],
            accumulation_uv: [[0.0; 4]; 3],
            field_heights: [0.0, 0.0, f32::from(world.melt_on_warm_surface), 0.0],
            globals: GlobalShaderParams::default(),
            mesh_scale: sane_vec(settings.mesh_scale)
                .max(Vec3::splat(1.0e-5))
                .extend(0.0)
                .to_array(),
            sun_direction: view.lighting.sun_direction.extend(0.0).to_array(),
            sun_radiance: [
                view.lighting.sun_radiance.r,
                view.lighting.sun_radiance.g,
                view.lighting.sun_radiance.b,
                0.0,
            ],
            ambient: [
                view.lighting.ambient_color.r,
                view.lighting.ambient_color.g,
                view.lighting.ambient_color.b,
                0.0,
            ],
            stream: [0; 4],
            interaction: [0; 4],
            rules: emitter.options.rules,
            sdf_from_relative: [[0.; 4]; 4],
            trail: [0.; 4],
            trail_counts: [0; 4],
            scene_origin: emitter
                .transform
                .translation()
                .extend(emitter.options.family.map_or(0., |f| f.radius))
                .to_array(),
            atlas,
            depth_axis: (view.raster_relative_world_to_clip.row(3)
                - view.raster_relative_world_to_clip.row(2))
            .truncate()
            .normalize_or_zero()
            .extend(0.0)
            .to_array(),
        }
    }

    fn world_fields(
        &mut self,
        terrain: Option<nara_render_3d::WorldFieldBounds3d>,
        hydrology: Option<nara_render_3d::WorldFieldBounds3d>,
        accumulation: Option<nara_render_3d::WorldAccumulationFieldMetadata>,
        origin: [f64; 3],
    ) {
        if let Some(bounds) = terrain.filter(|bounds| bounds.height_origin_y.is_finite()) {
            self.terrain_uv = uv_bounds(bounds, origin);
            self.field_heights[0] = bounds.camera_relative_height_offset(origin);
        }
        if let Some(bounds) = hydrology.filter(|bounds| bounds.height_origin_y.is_finite()) {
            self.hydrology_uv = uv_bounds(bounds, origin);
            self.field_heights[1] = bounds.camera_relative_height_offset(origin);
        }
        if let Some(accumulation) = accumulation {
            self.world_control[2] = accumulation.cascade_count.min(3);
            self.accumulation_uv = accumulation
                .cascades
                .map(|bounds| uv_bounds(bounds, origin));
        }
    }
}

fn split_position([world_x, world_y, world_z]: [f64; 3]) -> [[f32; 4]; 2] {
    let position = [world_x, world_y, world_z, 0.0];
    let high = position.map(|axis| axis as f32);
    let low = std::array::from_fn(|axis| (position[axis] - f64::from(high[axis])) as f32);
    [high, low]
}

fn sane_vec(value: Vec3) -> Vec3 {
    Vec3::from_array(value.to_array().map(|v| {
        if v.is_finite() {
            v.clamp(-1.0e5, 1.0e5)
        } else {
            0.0
        }
    }))
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../tests/unit/gpu/vfx/gpu_particles.rs"]
mod tests;
