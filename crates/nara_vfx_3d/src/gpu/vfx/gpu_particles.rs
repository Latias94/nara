use nara_render_core::gpu::GpuAllocationId;
use std::{
    collections::{HashMap, hash_map::Entry},
    sync::Arc,
};

use bytemuck::{Pod, Zeroable};
use nara_app::VirtualTime;
use nara_core::{Mat4, Vec3};
use nara_ecs::{CachedQuery, Entity, EntityRef, World, bevy_ecs::world::WorldId};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderTarget, RenderViewId, ViewDimension,
    gpu::{RasterPipeline, WgpuRenderError, create_compute_pipeline, depth_state},
};
use nara_render_data::{
    GpuParticleDimension, GpuParticlePlayback, GpuParticlePlaybackMode, RenderLayers,
    gpu_particles3d::GpuParticleSpawnClock,
};
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};

use crate::{
    shader::builtin::GPU_PARTICLES,
    vfx::{
        GpuParticleEmitter3d, GpuParticleSpawnShape3d, VfxBlendMode, nonnegative, visible_color,
    },
};
use nara_render_3d::{
    RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView,
    view_fog::{empty_froxel_lut, froxel_lut_entry, froxel_lut_layout},
};

use super::blend_state;

const LABEL: &str = "nara_gpu_particles_3d";
use crate::shader::builtin::{GPU_PARTICLES_CS_RANK_DEAD_WORKGROUP_SIZE, dispatch};
const PARTICLE_STRIDE: u64 = 80;
const INDIRECT_BYTES: u64 = 40;
const EMITTED_OFFSET: u64 = 5 * size_of::<u32>() as u64;

type EmitterQuery = (
    EntityRef<'static>,
    &'static GpuParticleEmitter3d,
    &'static GpuParticleSpawnClock,
    &'static GpuParticlePlayback,
    &'static GlobalTransform3d,
);

#[derive(Default)]
pub(crate) struct GpuParticles {
    world: Option<WorldId>,
    query: CachedQuery<EmitterQuery>,
    emitters: Vec<Emitter>,
    layers: HashMap<RenderViewId, RenderLayers>,
    simulations: HashMap<Entity, RenderTarget>,
    time: VirtualTime,
    capture: u64,
    gpu: Option<DeviceParticles>,
    draws: Vec<Draw>,
}

struct Emitter {
    entity: Entity,
    settings: GpuParticleEmitter3d,
    transform: GlobalTransform3d,
    clock: GpuParticleSpawnClock,
    identity: Arc<()>,
    playing: bool,
    collision_view: Option<RenderViewId>,
    layers: RenderLayers,
}

fn claim_simulation(
    simulations: &mut HashMap<Entity, RenderTarget>,
    emitter: Entity,
    target: RenderTarget,
) -> bool {
    if let Entry::Vacant(entry) = simulations.entry(emitter) {
        entry.insert(target);
        return true;
    }
    false
}

impl RenderFeature3d for GpuParticles {
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::OPAQUE_DEPTH
                | nara_render_3d::FeatureFlags::LATE_DRAW,
            shared_reads: &[nara_render_3d::FeatureTextureRead {
                key: nara_render_3d::AtmosphereLut::TEXTURE,
                hook: nara_render_3d::FeatureHook::Prepare,
                optional: true,
            }],
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterTransparent,
            )
        }
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        if submitted {
            if let Some(gpu) = &mut self.gpu {
                for (entity, target) in &self.simulations {
                    if *target == frame.temporal_target()
                        && let Some(state) = gpu.emitters.get_mut(entity)
                    {
                        state.previous_indirect = None;
                    }
                }
            }
        } else {
            self.simulations
                .retain(|_, target| *target != frame.temporal_target());
        }
    }

    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.simulations.clear();
        if self.world != Some(world.id()) {
            self.clear_caches();
            self.world = Some(world.id());
        }
        self.capture = self.capture.wrapping_add(1);
        self.time = frames
            .first()
            .and_then(|frame| frame.captured_time())
            .map(|time| time.virtual_time())
            .or_else(|| world.get_resource::<VirtualTime>().copied())
            .unwrap_or_default();
        self.layers.clear();
        self.layers.extend(
            frames
                .iter()
                .flat_map(|frame| frame.views())
                .filter(|view| view.dimension() == ViewDimension::ThreeD)
                .map(|view| (view.id, camera_layers(world, view))),
        );
        self.emitters.clear();
        self.emitters.extend(self.query.iter(world).filter_map(
            |(entity, settings, clock, playback, transform)| {
                let visibility = entity.get::<InheritedVisibility>();
                let layers = entity.get::<RenderLayers>();
                (playback.mode() != GpuParticlePlaybackMode::Stopped
                    && settings.capacity() > 0
                    && visibility.is_none_or(|visibility| visibility.get())
                    && transform.affine().is_finite())
                .then_some(Emitter {
                    entity: entity.id(),
                    settings: *settings,
                    transform: *transform,
                    clock: clock.clone(),
                    identity: Arc::clone(playback.generation(GpuParticleDimension::ThreeD)),
                    playing: playback.is_playing(),
                    collision_view: settings.collision_camera.and_then(|camera| {
                        let layers = layers.copied().unwrap_or_default();
                        frames
                            .iter()
                            .flat_map(|frame| frame.views())
                            .filter(|view| {
                                view.camera_entity == camera
                                    && self
                                        .layers
                                        .get(&view.id)
                                        .is_some_and(|view_layers| view_layers.intersects(layers))
                            })
                            .map(|view| view.id)
                            .min()
                    }),
                    layers: layers.copied().unwrap_or_default(),
                })
            },
        ));
        if let Some(gpu) = &mut self.gpu {
            gpu.emitters.retain(|&entity, state| {
                state.views.retain(|_, view| {
                    self.capture.wrapping_sub(view.used) <= 120
                        && view.residency.as_ref().is_none_or(|token| token.is_live())
                        && view
                            .fog_residency
                            .as_ref()
                            .is_none_or(|token| token.is_live())
                });
                world.get::<GpuParticleEmitter3d>(entity).is_some()
                    && world
                        .get::<GpuParticlePlayback>(entity)
                        .is_some_and(|playback| {
                            playback.mode() != GpuParticlePlaybackMode::Stopped
                                && Arc::ptr_eq(
                                    &state.identity,
                                    playback.generation(GpuParticleDimension::ThreeD),
                                )
                        })
            });
        }
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.layers.get(&view.id).is_some_and(|layers| {
            self.emitters
                .iter()
                .any(|emitter| emitter.layers.intersects(*layers))
        })
    }

    fn prepare(
        &mut self,
        context: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        self.draws.clear();
        let Some(&layers) = self.layers.get(&view.view.id) else {
            return Ok(());
        };
        let depth = view.opaque_depth.ok_or(WgpuRenderError::InvalidTarget(
            "GPU particles require resolved opaque depth",
        ))?;
        let device = context.device();
        if self.gpu.as_ref().is_some_and(|gpu| gpu.device != *device) {
            self.gpu = None;
        }
        let gpu = self.gpu.get_or_insert_with(|| DeviceParticles::new(device));
        let fog = board.optional_read(nara_render_3d::AtmosphereLut::TEXTURE)?;
        let (lut, fog_residency) = match fog {
            Some((lut, id)) => (lut, Some(id)),
            None => (&gpu.empty_froxel_lut, None),
        };
        let mut draws = 0;
        for emitter in self
            .emitters
            .iter()
            .filter(|emitter| emitter.layers.intersects(layers))
        {
            let capacity = emitter.settings.capacity();
            let groups = dispatch::dispatch_workgroups_1d(
                capacity,
                GPU_PARTICLES_CS_RANK_DEAD_WORKGROUP_SIZE,
            )[0];
            if groups > device.limits().max_compute_workgroups_per_dimension {
                return Err(WgpuRenderError::Capacity(
                    "GPU particle emitter capacity exceeds device max_compute_workgroups_per_dimension",
                ));
            }
            let state = gpu.emitters.entry(emitter.entity).or_insert_with(|| {
                EmitterGpu::new(context, capacity, Arc::clone(&emitter.identity))
            });
            if state.capacity != capacity {
                let previous = state
                    .previous_indirect
                    .take()
                    .unwrap_or_else(|| state.storage.indirect.clone());
                *state = EmitterGpu::new(context, capacity, Arc::clone(&emitter.identity));
                state.previous_indirect = Some(previous);
            }
            let binding = state
                .views
                .entry(view.view.id)
                .and_modify(|binding| {
                    if binding.depth != *depth
                        || binding.fog != *lut
                        || binding.residency != view.opaque_depth_residency
                        || binding.fog_residency != fog_residency
                    {
                        *binding = ViewBinding::new(
                            device,
                            &gpu.compute_layout,
                            &gpu.draw_layout,
                            binding.uniform.clone(),
                            &state.storage,
                            [depth, lut],
                        );
                    }
                })
                .or_insert_with(|| {
                    ViewBinding::new(
                        device,
                        &gpu.compute_layout,
                        &gpu.draw_layout,
                        buffer(
                            context,
                            size_of::<Params>() as u64,
                            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                        ),
                        &state.storage,
                        [depth, lut],
                    )
                });
            binding.used = self.capture;
            binding.residency = view.opaque_depth_residency;
            binding.fog_residency = fog_residency;
            let range = board
                .get::<nara_render_3d::AtmosphereLut>()
                .map_or([0.0; 4], |lut| lut.range);
            let params = Params::new(view, emitter, self.time, range);
            context.write_buffer(&binding.uniform, 0, bytemuck::bytes_of(&params));
            if emitter.playing
                && emitter.clock.delta_seconds > 0.0
                && emitter.collision_view.is_none_or(|id| id == view.view.id)
                && claim_simulation(&mut self.simulations, emitter.entity, view.temporal.target)
            {
                if let Some(previous) = &state.previous_indirect {
                    context.encoder().copy_buffer_to_buffer(
                        previous,
                        EMITTED_OFFSET,
                        &state.storage.indirect,
                        EMITTED_OFFSET,
                        size_of::<u32>() as u64,
                    );
                }
                let mut compute = context.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some(LABEL),
                    timestamp_writes: None,
                });
                compute.set_bind_group(0, &binding.compute, &[]);
                for (pipeline, count) in gpu
                    .compute
                    .iter()
                    .zip([1, groups, 1, groups, groups, 1, groups])
                {
                    compute.set_pipeline(pipeline);
                    compute.dispatch_workgroups(count, 1, 1);
                }
            }
            let key = DrawKey {
                format: view.color_format,
                depth: view.depth_format,
                samples: view.sample_count,
                blend: emitter.settings.blend,
            };
            let pipeline = gpu
                .draws
                .entry(key)
                .or_insert_with(|| key.pipeline(device, &gpu.shader, &gpu.draw_layout));
            self.draws.push(Draw {
                pipeline: pipeline.clone(),
                binding: binding.draw.clone(),
                indirect: state.storage.indirect.clone(),
            });
            draws += 1;
        }
        context.record_draw_calls(draws);
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        for draw in &self.draws {
            pass.set_pipeline(&draw.pipeline);
            pass.set_bind_group(0, &draw.binding, &[]);
            pass.draw_indirect(&draw.indirect, 0);
        }
        self.draws.clear();
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.draws.clear();
        self.gpu = None;
    }
}

fn camera_layers(world: &World, view: &ExtractedView) -> RenderLayers {
    world
        .get::<RenderLayers>(view.camera_entity)
        .copied()
        .unwrap_or_default()
}

struct Draw {
    pipeline: wgpu::RenderPipeline,
    binding: wgpu::BindGroup,
    indirect: wgpu::Buffer,
}

struct DeviceParticles {
    device: wgpu::Device,
    shader: wgpu::ShaderModule,
    compute_layout: wgpu::BindGroupLayout,
    draw_layout: wgpu::BindGroupLayout,
    compute: [wgpu::ComputePipeline; 7],
    draws: HashMap<DrawKey, wgpu::RenderPipeline>,
    emitters: HashMap<Entity, EmitterGpu>,
    empty_froxel_lut: wgpu::TextureView,
}

impl DeviceParticles {
    fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(LABEL),
            source: wgpu::ShaderSource::Wgsl(GPU_PARTICLES.into()),
        });
        let (compute_entries, draw_entries) = particle_layout_entries();
        let compute_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(LABEL),
            entries: &compute_entries,
        });
        let draw_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(LABEL),
            entries: &draw_entries,
        });
        let layout = pipeline_layout(device, &compute_layout);
        let compute = [
            "cs_begin",
            "cs_rank_dead",
            "cs_prefix_dead",
            "cs_simulate",
            "cs_rank_alive",
            "cs_prefix_alive",
            "cs_scatter_alive",
        ]
        .map(|entry| {
            create_compute_pipeline(
                device,
                &wgpu::ComputePipelineDescriptor {
                    label: Some(LABEL),
                    layout: Some(&layout),
                    module: &shader,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    cache: None,
                },
            )
        });
        Self {
            device: device.clone(),
            shader,
            compute_layout,
            draw_layout,
            compute,
            draws: HashMap::new(),
            emitters: HashMap::new(),
            empty_froxel_lut: empty_froxel_lut(device),
        }
    }
}

pub(super) fn particle_layout_entries() -> (
    [wgpu::BindGroupLayoutEntry; 6],
    [wgpu::BindGroupLayoutEntry; 5],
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
    (
        [
            buffer(0, Stages::COMPUTE, Buffer::Uniform, uniform_size),
            buffer(1, Stages::COMPUTE, storage, None),
            buffer(2, Stages::COMPUTE, storage, None),
            buffer(3, Stages::COMPUTE, storage, None),
            buffer(4, Stages::COMPUTE, storage, None),
            depth(Stages::COMPUTE),
        ],
        [
            buffer(0, Stages::VERTEX_FRAGMENT, Buffer::Uniform, uniform_size),
            depth(Stages::FRAGMENT),
            buffer(6, Stages::VERTEX, readonly, None),
            buffer(7, Stages::VERTEX, readonly, None),
            froxel_lut_layout(8),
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
struct DrawKey {
    format: wgpu::TextureFormat,
    depth: wgpu::TextureFormat,
    samples: u32,
    blend: VfxBlendMode,
}

impl DrawKey {
    fn pipeline(
        self,
        device: &wgpu::Device,
        shader: &wgpu::ShaderModule,
        group: &wgpu::BindGroupLayout,
    ) -> wgpu::RenderPipeline {
        RasterPipeline {
            vertex: (shader, "vs_main"),
            layout: Some(&pipeline_layout(device, group)),
            depth: Some(depth_state(
                self.depth,
                false,
                wgpu::CompareFunction::GreaterEqual,
            )),
            samples: self.samples,
            ..RasterPipeline::fullscreen(
                LABEL,
                shader,
                "fs_main",
                &[Some(wgpu::ColorTargetState {
                    blend: Some(blend_state(self.blend)),
                    ..self.format.into()
                })],
            )
        }
        .create(device)
    }
}

struct EmitterGpu {
    capacity: u32,
    identity: Arc<()>,
    storage: Storage,
    // Keep the last submitted emission count until the new pool submits a simulation.
    previous_indirect: Option<wgpu::Buffer>,
    views: HashMap<RenderViewId, ViewBinding>,
}

struct Storage {
    particles: wgpu::Buffer,
    alive: wgpu::Buffer,
    indirect: wgpu::Buffer,
    ranks: wgpu::Buffer,
}

impl EmitterGpu {
    fn new(context: &mut RenderFeature3dPrepare<'_, '_>, capacity: u32, identity: Arc<()>) -> Self {
        let storage = wgpu::BufferUsages::STORAGE;
        let slots = u64::from(capacity);
        let groups = u64::from(
            dispatch::dispatch_workgroups_1d(capacity, GPU_PARTICLES_CS_RANK_DEAD_WORKGROUP_SIZE)
                [0],
        );
        Self {
            capacity,
            identity,
            views: HashMap::new(),
            previous_indirect: None,
            storage: Storage {
                particles: buffer(context, slots * PARTICLE_STRIDE, storage),
                alive: buffer(context, slots * 4, storage),
                indirect: buffer(
                    context,
                    INDIRECT_BYTES,
                    storage
                        | wgpu::BufferUsages::INDIRECT
                        | wgpu::BufferUsages::COPY_SRC
                        | wgpu::BufferUsages::COPY_DST,
                ),
                ranks: buffer(context, (slots + groups) * 4, storage),
            },
        }
    }
}

fn buffer(
    context: &mut RenderFeature3dPrepare<'_, '_>,
    size: u64,
    usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    context.create_buffer(&wgpu::BufferDescriptor {
        label: Some(LABEL),
        size,
        usage,
        mapped_at_creation: false,
    })
}

struct ViewBinding {
    uniform: wgpu::Buffer,
    depth: wgpu::TextureView,
    fog: wgpu::TextureView,
    compute: wgpu::BindGroup,
    draw: wgpu::BindGroup,
    used: u64,
    residency: Option<GpuAllocationId>,
    fog_residency: Option<GpuAllocationId>,
}

impl ViewBinding {
    fn new(
        device: &wgpu::Device,
        compute: &wgpu::BindGroupLayout,
        draw: &wgpu::BindGroupLayout,
        uniform: wgpu::Buffer,
        storage: &Storage,
        [depth, fog]: [&wgpu::TextureView; 2],
    ) -> Self {
        fn buffer(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
            wgpu::BindGroupEntry {
                binding,
                resource: buffer.as_entire_binding(),
            }
        }
        let depth_entry = wgpu::BindGroupEntry {
            binding: 5,
            resource: wgpu::BindingResource::TextureView(depth),
        };
        let compute = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(LABEL),
            layout: compute,
            entries: &[
                buffer(0, &uniform),
                buffer(1, &storage.particles),
                buffer(2, &storage.alive),
                buffer(3, &storage.indirect),
                buffer(4, &storage.ranks),
                depth_entry.clone(),
            ],
        });
        let draw = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(LABEL),
            layout: draw,
            entries: &[
                buffer(0, &uniform),
                depth_entry,
                buffer(6, &storage.particles),
                buffer(7, &storage.alive),
                froxel_lut_entry(8, fog),
            ],
        });
        Self {
            uniform,
            depth: depth.clone(),
            fog: fog.clone(),
            compute,
            draw,
            used: 0,
            residency: None,
            fog_residency: None,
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
    wind_phase: [f32; 4],
}

impl Params {
    fn new(
        view: &RenderFeature3dView<'_>,
        emitter: &Emitter,
        time: VirtualTime,
        froxel_range: [f32; 4],
    ) -> Self {
        let settings = emitter.settings;
        let clip = view.raster_relative_world_to_clip;
        let inverse = clip.inverse();
        let center = inverse.project_point3(Vec3::Z);
        let right = (inverse.project_point3(Vec3::X + Vec3::Z) - center).normalize_or(Vec3::X);
        let up = (inverse.project_point3(Vec3::Y + Vec3::Z) - center).normalize_or(Vec3::Y);
        let vp = view.viewport;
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
        let emitter_position = view
            .temporal
            .world_position_f64(emitter.transform.translation())
            .to_array();
        let [emitter_high, emitter_low] = split_position(emitter_position);
        let [camera_high, camera_low] = split_position(
            view.temporal
                .world_position_f64(view.raster_origin())
                .to_array(),
        );
        let mut emitter_matrix = Mat4::from(emitter.transform.affine()).to_cols_array_2d();
        emitter_matrix[3] = emitter_high;
        let [world_x, world_y, world_z] = emitter_position;
        let wind_phase = [world_z, world_x, world_y, 0.0]
            .map(|axis| (axis * f64::from(0.61_f32)).rem_euclid(std::f64::consts::TAU) as f32);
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
            start_color: visible_color(settings.start_color).map(|value| value.min(65_504.0)),
            end_color: visible_color(settings.end_color).map(|value| value.min(65_504.0)),
            collision: [
                f32::from(emitter.collision_view == Some(view.view.id)),
                nonnegative(settings.restitution).min(1.0),
                nonnegative(settings.collision_friction).min(1.0),
                nonnegative(settings.soft_depth),
            ],
            time_wind: [
                emitter.clock.delta_seconds.min(0.25),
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
            wind_phase,
            depth_axis: (view.raster_relative_world_to_clip.row(3)
                - view.raster_relative_world_to_clip.row(2))
            .truncate()
            .normalize_or_zero()
            .extend(0.0)
            .to_array(),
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
