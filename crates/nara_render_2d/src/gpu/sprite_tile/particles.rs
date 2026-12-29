use std::{
    collections::{HashMap, hash_map::Entry},
    future::Future,
    sync::{self, Arc, Mutex, MutexGuard, Weak as OwnerRef},
};

use bytemuck::{Pod, Zeroable};
use nara_app::{App, CoreStage, PluginError, VirtualTime};
use nara_core::{Affine2, Color, Vec2};
use nara_ecs::{
    Entity, IntoScheduleConfigs, Local, NonSendMut, Query, Res, World,
    bevy_ecs::{lifecycle::RemovedComponents, world::WorldId},
};
use nara_render_core::{
    RenderFramePacket, RenderPresentationStamp, RenderTarget, ViewMapping2d,
    gpu::{ComputeShader, GpuContext, RenderPassContext, WgpuRenderError},
    image::PreparedImageResource,
};
pub use nara_render_data::GpuParticlePlayback;
use nara_render_data::{
    GpuParticleDimension, GpuParticleEmitter2d, GpuParticlePlaybackMode, RenderLayers,
};
use nara_scene::spatial::{
    GlobalTransform, InheritedVisibility, OriginRebaseHandlerSet, WorldOriginOffset3d,
    WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
};

use crate::{
    material::SamplerDescriptor,
    sprite::{PainterOrder, RenderOrderScene, projected_sort_offset},
    sprite_render::subtrees::SubtreeAssets,
};

use super::{
    Draw, DrawGeometry, DrawPipelineKey, DrawSource, NativeScene, Projection, ViewLighting,
};
use compute::{EmitterGpu, LABEL, SimulationParams, nonnegative};

mod compute;
mod playback;

use playback::{Playback, RecordedSteps};

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.world_mut()?.init_non_send::<ParticleExtraction>();
    app.add_systems(
        CoreStage::Extract,
        prepare_emitters
            .after(crate::sprite_render::request_textures)
            .before(nara_scene::spatial::SpatialExtractSet::PublishViews),
    )?;
    app.add_systems(
        WorldOriginRebase,
        rebase_emitters
            .in_set(OriginRebaseHandlerSet::Particles2d)
            .after(crate::trail::rebase_trails),
    )?;
    Ok(())
}

fn rebase_emitters(
    mut extraction: NonSendMut<ParticleExtraction>,
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
) {
    let rebase = |entity, playback: &mut Playback| {
        let shift = crate::particles::rebase_displacement(&poses, entity, event.delta);
        playback.rebase(event.generation, shift);
    };
    for (&entity, slot) in &mut extraction.startup {
        if !slot.local_space {
            rebase(entity, &mut slot.value);
        }
    }
    for owner in extraction
        .devices
        .get_mut()
        .expect("particle owners poisoned")
        .iter()
        .filter_map(OwnerRef::upgrade)
    {
        for (&entity, slot) in &mut owner.lock().expect("particle state poisoned").residents {
            if !slot.local_space {
                rebase(
                    entity,
                    &mut slot.value.playback.lock().expect("particle state poisoned"),
                );
            }
        }
    }
}

type DeviceOwner = Arc<Mutex<DeviceParticles>>;
type EmitterPlayback = Arc<Mutex<Playback>>;
type EmitterSlots<T> = HashMap<Entity, EmitterSlot<T>>;

#[derive(Default)]
struct ParticleExtraction {
    devices: Mutex<Vec<OwnerRef<Mutex<DeviceParticles>>>>,
    startup: EmitterSlots<Playback>,
    last_frame: Option<u64>,
}

#[derive(Default)]
pub(super) struct ParticleDevice(Option<(WorldId, DeviceOwner)>);

impl ParticleDevice {
    pub(super) fn attach(&mut self, world: &World, gpu: &GpuContext) {
        let Some(extraction) = world.get_non_send::<ParticleExtraction>() else {
            self.0 = None;
            return;
        };
        if self.0.as_ref().is_some_and(|(id, owner)| {
            *id == world.id()
                && owner.lock().expect("particle state poisoned").gpu.epoch() == gpu.epoch()
        }) {
            return;
        }
        let owner = Arc::new(Mutex::new(DeviceParticles {
            gpu: gpu.clone(),
            shaders: None,
            residents: HashMap::new(),
            emitters: Vec::new(),
            error: None,
        }));
        extraction
            .devices
            .lock()
            .expect("particle state poisoned")
            .push(Arc::downgrade(&owner));
        self.0 = Some((world.id(), owner));
    }

    pub(super) fn prepared(&self) -> Option<MutexGuard<'_, DeviceParticles>> {
        self.0
            .as_ref()
            .map(|(_, owner)| owner.lock().expect("particle state poisoned"))
    }
}

pub(super) struct DeviceParticles {
    gpu: GpuContext,
    shaders: Option<Job<Arc<[ComputeShader; 3]>>>,
    residents: EmitterSlots<Resident>,
    pub(super) emitters: Vec<ExtractedEmitter>,
    pub(super) error: Option<WgpuRenderError>,
}

struct EmitterSlot<T> {
    generation: sync::Weak<()>,
    capacity: u32,
    local_space: bool,
    value: T,
}

impl<T: Default> EmitterSlot<T> {
    fn get_or_insert<'slots>(
        slots: &'slots mut EmitterSlots<T>,
        entity: Entity,
        settings: &GpuParticleEmitter2d,
        state: &GpuParticlePlayback,
        restart: impl FnOnce(&mut T),
    ) -> &'slots mut T {
        let generation = state.generation(GpuParticleDimension::TwoD);
        let capacity = settings.capacity();
        let local_space = settings.local_space;
        let slot = match slots.entry(entity) {
            Entry::Occupied(entry)
                if entry.get().capacity == capacity && entry.get().local_space == local_space =>
            {
                entry.into_mut()
            }
            entry => entry
                .insert_entry(Self {
                    generation: Arc::downgrade(generation),
                    capacity,
                    local_space,
                    value: T::default(),
                })
                .into_mut(),
        };
        if !std::ptr::eq(slot.generation.as_ptr(), Arc::as_ptr(generation)) {
            slot.generation = Arc::downgrade(generation);
            restart(&mut slot.value);
        }
        &mut slot.value
    }
}

#[derive(Default)]
struct Resident {
    playback: EmitterPlayback,
    ready: Option<Job<Arc<EmitterGpu>>>,
}

#[derive(Clone)]
pub(super) struct ExtractedEmitter {
    pub(super) entity: Entity,
    pub(super) settings: GpuParticleEmitter2d,
    playing: bool,
    origin: u64,
    pub(super) affine: Affine2,
    pub(super) order: PainterOrder,
    pub(super) sort_offset: Option<f32>,
    pub(super) layers: RenderLayers,
    /// None while hidden, clipped by an invalid region, or waiting for a texture.
    pub(super) image: Option<Option<PreparedImageResource>>,
    playback: EmitterPlayback,
    gpu: Arc<EmitterGpu>,
}

type Emitters<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static GpuParticleEmitter2d,
        &'static mut GpuParticlePlayback,
        &'static GlobalTransform,
        Option<&'static RenderLayers>,
        Option<&'static InheritedVisibility>,
    ),
>;

fn prepare_emitters(
    mut extraction: NonSendMut<ParticleExtraction>,
    (time, origin): (Res<VirtualTime>, Option<Res<WorldOriginOffset3d>>),
    mut emitters: Emitters,
    assets: SubtreeAssets,
    orders: RenderOrderScene,
    mut bursts: Local<HashMap<Entity, u32>>,
    (mut removed_emitters, mut removed_playbacks): (
        RemovedComponents<GpuParticleEmitter2d>,
        RemovedComponents<GpuParticlePlayback>,
    ),
) {
    let origin = origin.map_or(0, |offset| offset.generation);
    let ParticleExtraction {
        devices,
        startup,
        last_frame,
    } = &mut *extraction;
    let step = if last_frame.is_none_or(|previous| previous < time.frame) {
        *last_frame = Some(time.frame);
        (!time.delta.is_zero()).then_some(*time)
    } else {
        None
    };
    bursts.clear();
    if step.is_some() {
        for (entity, settings, mut state, global, ..) in &mut emitters {
            if state.is_playing()
                && settings.capacity() != 0
                && crate::projected_affine(global).is_some()
            {
                let count = state.take_burst(GpuParticleDimension::TwoD);
                if count != 0 {
                    bursts.insert(entity, count);
                }
            }
        }
    }
    let devices = devices.get_mut().expect("particle owners poisoned");
    devices.retain(|owner| owner.strong_count() != 0);
    // Removing an emitter or its playback releases storage even when the entity is reused.
    for entity in removed_emitters.read().chain(removed_playbacks.read()) {
        startup.remove(&entity);
        for owner in devices.iter().filter_map(OwnerRef::upgrade) {
            owner
                .lock()
                .expect("particle state poisoned")
                .residents
                .remove(&entity);
        }
    }
    startup.retain(|_, slot| slot.generation.strong_count() != 0);
    if devices.is_empty() {
        for (entity, settings, state, global, ..) in emitters.iter() {
            if settings.capacity() == 0 || state.mode() == GpuParticlePlaybackMode::Stopped {
                startup.remove(&entity);
            } else if let Some(time) = step.filter(|_| state.is_playing()) {
                EmitterSlot::get_or_insert(startup, entity, settings, state, |playback| {
                    *playback = Playback::default();
                })
                .enqueue(
                    (time, origin),
                    settings,
                    crate::projected_affine(global),
                    bursts.get(&entity).copied().unwrap_or(0),
                );
            }
        }
    } else {
        for owner in devices.iter().filter_map(OwnerRef::upgrade) {
            owner.lock().expect("particle state poisoned").prepare(
                &emitters,
                &assets,
                &orders,
                startup,
                (step, origin),
                &bursts,
            );
        }
        startup.clear();
    }
}

struct ParticleLimits;

impl ParticleLimits {
    fn admit(
        compute_shaders: bool,
        flags: wgpu::DownlevelFlags,
        limits: &wgpu::Limits,
        capacity: u32,
    ) -> Result<(), WgpuRenderError> {
        use crate::shader::builtin::GPU_PARTICLES_2D_CS_ADVANCE_WORKGROUP_SIZE;
        let [width, _, _] = GPU_PARTICLES_2D_CS_ADVANCE_WORKGROUP_SIZE;
        if !compute_shaders
            || !flags.contains(
                wgpu::DownlevelFlags::VERTEX_STORAGE | wgpu::DownlevelFlags::INDIRECT_EXECUTION,
            )
        {
            return Err(WgpuRenderError::Validation(
                "2D particles require compute shaders, vertex storage and indirect execution"
                    .into(),
            ));
        }
        // WGPU exposes a common per-stage limit. Compute needs four, vertex needs two.
        if limits.max_storage_buffers_per_shader_stage < 4
            || u64::from(capacity) * compute::PARTICLE_BYTES
                > limits
                    .max_storage_buffer_binding_size
                    .min(limits.max_buffer_size)
        {
            return Err(WgpuRenderError::Capacity("2D particle storage buffers"));
        }
        if width > limits.max_compute_workgroup_size_x
            || limits.max_compute_workgroup_size_y == 0
            || limits.max_compute_workgroup_size_z == 0
            || width > limits.max_compute_invocations_per_workgroup
            || capacity.div_ceil(width) > limits.max_compute_workgroups_per_dimension
        {
            return Err(WgpuRenderError::Capacity("2D particle dispatch"));
        }
        Ok(())
    }
}

impl DeviceParticles {
    fn prepare(
        &mut self,
        emitters: &Emitters<'_, '_>,
        assets: &SubtreeAssets<'_>,
        orders: &RenderOrderScene<'_, '_>,
        startup: &EmitterSlots<Playback>,
        (step, origin): (Option<VirtualTime>, u64),
        bursts: &HashMap<Entity, u32>,
    ) {
        self.emitters.clear();
        self.error = None;
        if !self.gpu.capabilities().compute_shaders || self.gpu.is_lost() {
            self.residents.clear();
            self.shaders = None;
            return;
        }
        for (&entity, staged) in startup {
            self.residents.entry(entity).or_insert_with(|| EmitterSlot {
                generation: staged.generation.clone(),
                capacity: staged.capacity,
                local_space: staged.local_space,
                value: Resident {
                    playback: Arc::new(Mutex::new(staged.value.clone())),
                    ready: None,
                },
            });
        }
        let capacity = emitters
            .iter()
            .filter(|(_, _, state, ..)| state.mode() != GpuParticlePlaybackMode::Stopped)
            .map(|(_, settings, ..)| settings.capacity())
            .max()
            .unwrap_or(0);
        if capacity == 0 {
            // Remove explicitly stopped or zero-capacity emitters while keeping
            // disabled emitters resident until they are re-enabled or despawned.
            for (entity, settings, state, ..) in emitters.iter() {
                if settings.capacity() == 0 || state.mode() == GpuParticlePlaybackMode::Stopped {
                    self.residents.remove(&entity);
                }
            }
            return;
        }
        if let Err(error) = ParticleLimits::admit(
            self.gpu.capabilities().compute_shaders,
            self.gpu.adapter().get_downlevel_capabilities().flags,
            &self.gpu.device().limits(),
            capacity,
        ) {
            self.residents.clear();
            self.shaders = None;
            self.error = Some(error);
            return;
        }
        let gpu = &self.gpu;
        let shaders = self
            .shaders
            .get_or_insert_with(|| Job::new(compute::compile(gpu.clone())))
            .poll(gpu);
        let shaders = match shaders {
            Some(Ok(shaders)) => Some(Arc::clone(shaders)),
            Some(Err(WgpuRenderError::GpuBoundaryBusy)) => {
                self.shaders = None;
                None
            }
            Some(Err(error)) => {
                self.error = Some(error.clone());
                None
            }
            None => None,
        };
        for (entity, settings, state, global, layers, visibility) in emitters.iter() {
            let capacity = settings.capacity();
            if capacity == 0 || state.mode() == GpuParticlePlaybackMode::Stopped {
                self.residents.remove(&entity);
                continue;
            }
            let slot = EmitterSlot::get_or_insert(
                &mut self.residents,
                entity,
                settings,
                state,
                |resident| {
                    resident
                        .playback
                        .lock()
                        .expect("particle state poisoned")
                        .restart()
                },
            );
            let projected = crate::finite_xy_affine(global);
            let spawn_pose = projected.filter(|&affine| crate::xy_has_area(affine));
            if let Some(time) = step.filter(|_| state.is_playing()) {
                slot.playback
                    .lock()
                    .expect("particle state poisoned")
                    .enqueue(
                        (time, origin),
                        settings,
                        spawn_pose,
                        bursts.get(&entity).copied().unwrap_or(0),
                    );
            }
            let Some(shaders) = &shaders else { continue };
            let ready = slot
                .ready
                .get_or_insert_with(|| {
                    Job::new(EmitterGpu::create(
                        gpu.clone(),
                        Arc::clone(shaders),
                        capacity,
                    ))
                })
                .poll(gpu);
            let ready = match ready {
                Some(Ok(ready)) => Arc::clone(ready),
                Some(Err(WgpuRenderError::GpuBoundaryBusy)) => {
                    slot.ready = None;
                    continue;
                }
                Some(Err(error)) => {
                    self.error = Some(error.clone());
                    continue;
                }
                None => continue,
            };
            let scene_order = orders.get(entity);
            let affine = projected.unwrap_or(Affine2::IDENTITY);
            let Some(order) = (PainterOrder {
                layer: settings.layer,
                z: settings.z_order,
                sort_key: 0,
                sort_y: 0.0,
            })
            .resolve(scene_order, affine) else {
                continue;
            };
            let image = ((!settings.local_space || spawn_pose.is_some())
                && visibility.is_none_or(|visibility| visibility.get())
                && settings.uv_rect.is_valid_uv())
            .then(|| assets.image(settings.texture.as_ref()))
            .flatten();
            self.emitters.push(ExtractedEmitter {
                entity,
                settings: settings.clone(),
                playing: state.is_playing(),
                origin,
                affine,
                order,
                sort_offset: projected_sort_offset(scene_order, affine),
                layers: layers.copied().unwrap_or_else(|| settings.layers.into()),
                image,
                playback: Arc::clone(&slot.playback),
                gpu: ready,
            });
        }
    }
}

#[cfg(not(target_family = "wasm"))]
type PendingJob<T> = dyn Future<Output = Result<T, WgpuRenderError>> + Send;
#[cfg(target_family = "wasm")]
type PendingJob<T> = dyn Future<Output = Result<T, WgpuRenderError>>;

enum Job<T> {
    Ready(Result<T, WgpuRenderError>),
    Pending(std::pin::Pin<Box<PendingJob<T>>>),
}

impl<T> Job<T> {
    #[cfg(not(target_family = "wasm"))]
    fn new(future: impl Future<Output = Result<T, WgpuRenderError>> + Send + 'static) -> Self {
        Self::Pending(Box::pin(future))
    }

    #[cfg(target_family = "wasm")]
    fn new(future: impl Future<Output = Result<T, WgpuRenderError>> + 'static) -> Self {
        Self::Pending(Box::pin(future))
    }

    fn poll(&mut self, gpu: &GpuContext) -> Option<Result<&T, &WgpuRenderError>> {
        if let Self::Pending(pending) = self {
            use std::task::{Context, Poll, Waker};
            let waker = gpu.callbacks().redraw_waker();
            let mut context = Context::from_waker(waker.as_ref().unwrap_or(Waker::noop()));
            if let Poll::Ready(result) = pending.as_mut().poll(&mut context) {
                *self = Self::Ready(result);
            }
        }
        match self {
            Self::Ready(result) => Some(result.as_ref()),
            Self::Pending(_) => None,
        }
    }
}

#[derive(Default)]
pub(super) struct SimulationFrame<P = SharedPlayback> {
    target: Option<(RenderTarget, RenderPresentationStamp)>,
    advanced: Vec<(P, RecordedSteps)>,
    uniforms: Vec<SimulationParams>,
}

impl SimulationFrame {
    pub(super) fn record(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        emitters: &[ExtractedEmitter],
        time: VirtualTime,
    ) -> Result<(), WgpuRenderError> {
        if self.target.is_some() {
            return Ok(());
        }
        let gpu = ctx.gpu_context();
        for emitter in emitters {
            let resident = &emitter.gpu;
            self.uniforms.clear();
            let Some(recorded) = emitter
                .playback
                .lock()
                .expect("particle state poisoned")
                .plan(
                    emitter.playing.then_some(time.frame),
                    emitter.origin,
                    &mut self.uniforms,
                )
            else {
                continue;
            };
            // Claim the target before any fallible encoding so a discarded encoder rolls back
            // earlier emitters too.
            self.target = Some(super::pick_key(ctx.frame));
            ctx.insert_debug_marker("2d.particles.simulate");
            if recorded.reset {
                resident.record_reset(ctx.encoder);
            }
            match self.uniforms.as_slice() {
                [] => {}
                [params] => {
                    ctx.write_buffer(resident.params.buffer(), 0, bytemuck::bytes_of(params));
                    resident.graph.record_into(gpu, ctx.encoder)?;
                }
                replay => {
                    let uniforms = ctx.upload_buffer(
                        "nara_particle_replay_uniforms",
                        wgpu::BufferUsages::COPY_SRC,
                        bytemuck::cast_slice(replay),
                    )?;
                    let stride = size_of::<SimulationParams>() as u64;
                    for index in 0..replay.len() as u64 {
                        ctx.encoder.copy_buffer_to_buffer(
                            &uniforms,
                            index * stride,
                            resident.params.buffer(),
                            0,
                            stride,
                        );
                        resident.graph.record_into(gpu, ctx.encoder)?;
                    }
                }
            }
            self.advanced
                .push((SharedPlayback(Arc::clone(&emitter.playback)), recorded));
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct SharedPlayback(EmitterPlayback);

pub(super) trait CommitPlayback {
    type Steps;
    fn commit_steps(&self, steps: Self::Steps);
}

impl CommitPlayback for SharedPlayback {
    type Steps = PlaybackUpdate;
    fn commit_steps(&self, steps: PlaybackUpdate) {
        self.0
            .lock()
            .expect("particle state poisoned")
            .commit(steps.0);
    }
}

pub(super) struct PlaybackUpdate(RecordedSteps);

// The CPU-only rollback fixture uses a local playback owner.
#[cfg(test)]
impl<P: std::ops::Deref<Target = std::cell::RefCell<Playback>>> CommitPlayback for P {
    type Steps = PlaybackUpdate;
    fn commit_steps(&self, steps: PlaybackUpdate) {
        self.borrow_mut().commit(steps.0);
    }
}

impl<P: CommitPlayback<Steps = PlaybackUpdate>> SimulationFrame<P> {
    pub(super) fn discard_target(&mut self, frame: &RenderFramePacket) {
        if self.target == Some(super::pick_key(frame)) {
            self.finish(false);
        }
    }

    pub(super) fn finish(&mut self, submitted: bool) {
        if submitted {
            for (playback, recorded) in self.advanced.drain(..) {
                playback.commit_steps(PlaybackUpdate(recorded));
            }
        } else {
            self.advanced.clear();
        }
        self.target = None;
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct ParticleViewUniform {
    clip_axes: [f32; 4],
    clip_origin_sizes: [f32; 4],
    camera_origin: [f32; 4],
    start_color: [f32; 4],
    end_color: [f32; 4],
    uv_rect: [f32; 4],
}

impl ParticleViewUniform {
    pub(super) fn project(
        emitter: &ExtractedEmitter,
        mapping: ViewMapping2d,
        presented_origin: Option<Vec2>,
    ) -> Option<Self> {
        let settings = &emitter.settings;
        let camera = mapping.clip_to_world(Vec2::ZERO);
        let (affine, origin, camera) = if settings.local_space {
            let relative = presented_origin
                .unwrap_or(emitter.affine.translation)
                .as_dvec2()
                - camera.as_dvec2();
            let view_x = mapping.world_vector_to_clip(Vec2::X).as_dvec2();
            let view_y = mapping.world_vector_to_clip(Vec2::Y).as_dvec2();
            (
                emitter.affine,
                (view_x * relative.x + view_y * relative.y).as_vec2(),
                Vec2::ZERO,
            )
        } else {
            (Affine2::IDENTITY, Vec2::ZERO, camera)
        };
        let x = mapping.world_vector_to_clip(affine.matrix2.x_axis);
        let y = mapping.world_vector_to_clip(affine.matrix2.y_axis);
        if !x.is_finite() || !y.is_finite() || !origin.is_finite() || !camera.is_finite() {
            return None;
        }
        let rgba = |color: Color| {
            [color.r, color.g, color.b, color.a]
                .map(|value| nonnegative(value).min(nara_core::MAX_HALF_FLOAT))
        };
        let uv = settings.uv_rect;
        let uv_max = uv.max();
        Some(Self {
            clip_axes: [x.x, x.y, y.x, y.y],
            clip_origin_sizes: [
                origin.x,
                origin.y,
                nonnegative(settings.start_size),
                nonnegative(settings.end_size),
            ],
            camera_origin: [
                camera.x,
                camera.y,
                super::pipeline::cutoff(settings.alpha_mode),
                0.0,
            ],
            start_color: rgba(settings.start_color),
            end_color: rgba(settings.end_color),
            uv_rect: [uv.min.x, uv.min.y, uv_max.x, uv_max.y],
        })
    }
}

pub(super) fn draw_entries() -> [wgpu::BindGroupLayoutEntry; 2] {
    use nara_render_core::gpu::LayoutEntries;
    LayoutEntries(wgpu::ShaderStages::VERTEX)
        .sequential([LayoutEntries::storage::<()>(true, false); 2])
}

pub(super) fn draw_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    let entries = draw_entries();
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some(LABEL),
        entries: &entries,
    })
}

impl NativeScene {
    pub(super) fn prepare_particles(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        emitter: &ExtractedEmitter,
        lighting: &ViewLighting,
        (uniform, offset): (&super::pipeline::UniformBuffer, u32),
        index: usize,
    ) -> Result<Draw, WgpuRenderError> {
        let mut key = DrawPipelineKey::new(
            lighting.draw_target(ctx.target.format),
            emitter.settings.alpha_mode,
            Projection::Particles,
            true,
        );
        key.stencil = lighting.stencil;
        key.sample_count = lighting.sample_count(ctx.target.format);
        let pipelines = self.pipelines.stock(
            ctx.device,
            ctx.pipeline_cache(),
            &self.textures.layout,
            key,
            self.frame,
        )?;
        let texture = self.textures.bind(
            ctx,
            emitter.image.as_ref().and_then(Option::as_ref),
            SamplerDescriptor::LINEAR_CLAMP,
            self.frame,
        )?;
        let binding = emitter
            .gpu
            .draw_binding(ctx.device, self.pipelines.particle_draw_layout(ctx.device));
        let view_binding =
            self.uniforms.bind_with_kind(
                ctx.device,
                self.pipelines.particle_view_layout.as_ref().ok_or(
                    WgpuRenderError::InvalidTarget("missing 2D particle view layout"),
                )?,
                uniform.binding(0, size_of::<ParticleViewUniform>() as u64),
                &[],
                self.frame,
                nara_render_core::gpu::BindGroupKind::Geometry,
            );
        Ok(Draw {
            cutoff_offset: 0,
            source: DrawSource::Aux(index),
            pipeline: pipelines.color,
            coverage_pipeline: pipelines.coverage,
            projection: Projection::Particles,
            unlit: true,
            geometry: DrawGeometry::Indirect {
                args: emitter.gpu.indirect.buffer().clone(),
                binding,
            },
            // The indirect instance count is GPU-owned.
            instances: 0..0,
            texture: Some(texture),
            material: None,
            lighting: None,
            view_binding: Some(view_binding),
            view_uniform_offset: Some(offset),
            immediates: None,
        })
    }
}
