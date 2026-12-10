use std::{collections::HashMap, sync::Weak};

use bytemuck::{Pod, Zeroable};
use nara_app::VirtualTime;
use nara_core::{Mat4, Vec3};
use nara_ecs::{Entity, EntityRef, World, bevy_ecs::world::WorldId};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderViewId, ViewDimension, gpu::WgpuRenderError,
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};

use crate::{
    Render3dShared, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView,
    gpu::fog::{empty_froxel_lut, froxel_lut_entry, froxel_lut_layout},
    shader::builtin::GPU_PARTICLES,
    vfx::{
        GpuParticleEmitter3d, GpuParticleSpawnClock, GpuParticleSpawnShape3d, VfxBlendMode,
        nonnegative, visible_color,
    },
};

use super::{super::CachedQuery, blend_state};

const LABEL: &str = "nara_gpu_particles_3d";
const WORKGROUP_SIZE: u32 = 64;

type EmitterQuery = (
    EntityRef<'static>,
    &'static GpuParticleEmitter3d,
    &'static GpuParticleSpawnClock,
    &'static GlobalTransform3d,
);

#[derive(Default)]
pub(crate) struct GpuParticles {
    world: Option<WorldId>,
    query: CachedQuery<EmitterQuery>,
    emitters: Vec<Emitter>,
    layers: HashMap<RenderViewId, RenderLayers>,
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
    layers: RenderLayers,
}

impl RenderFeature3d for GpuParticles {
    fn extract(&mut self, world: &World, frame: &RenderFramePacket) {
        if self.world != Some(world.id()) {
            self.clear_caches();
            self.world = Some(world.id());
        }
        self.capture = self.capture.wrapping_add(1);
        self.time = frame
            .captured_time()
            .map(|time| time.virtual_time())
            .or_else(|| world.get_resource::<VirtualTime>().copied())
            .unwrap_or_default();
        self.layers.clear();
        self.layers.extend(
            frame
                .views()
                .iter()
                .filter(|view| view.dimension() == ViewDimension::ThreeD)
                .map(|view| {
                    (
                        view.id,
                        world
                            .get::<RenderLayers>(view.camera_entity)
                            .copied()
                            .unwrap_or_default(),
                    )
                }),
        );
        self.emitters.clear();
        self.emitters.extend(self.query.iter(world).filter_map(
            |(entity, settings, clock, transform)| {
                let visibility = entity.get::<InheritedVisibility>();
                let layers = entity.get::<RenderLayers>();
                (settings.enabled
                    && settings.capacity() > 0
                    && visibility.is_none_or(|visibility| visibility.get())
                    && transform.affine().is_finite())
                .then_some(Emitter {
                    entity: entity.id(),
                    settings: *settings,
                    transform: *transform,
                    clock: *clock,
                    layers: layers.copied().unwrap_or_default(),
                })
            },
        ));
        if let Some(gpu) = &mut self.gpu {
            gpu.emitters.retain(|&entity, state| {
                state.views.retain(|_, view| {
                    self.capture.wrapping_sub(view.used) <= 120
                        && view
                            .residency
                            .as_ref()
                            .is_none_or(|token| token.strong_count() > 0)
                        && view
                            .fog_residency
                            .as_ref()
                            .is_none_or(|token| token.strong_count() > 0)
                });
                world
                    .get::<GpuParticleEmitter3d>(entity)
                    .is_some_and(|settings| settings.enabled && settings.capacity() > 0)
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

    fn needs_opaque_depth(&self) -> bool {
        true
    }

    fn prepare(
        &mut self,
        view: &RenderFeature3dView<'_>,
        context: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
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
        let fog = view.shared_texture(Render3dShared::FROXEL_FOG_LABEL);
        let (lut, fog_residency) = match &fog {
            Some((lut, token)) => (*lut, Some(token)),
            None => (&gpu.empty_froxel_lut, None),
        };
        let mut draws = 0;
        for emitter in self
            .emitters
            .iter()
            .filter(|emitter| emitter.layers.intersects(layers))
        {
            let capacity = emitter.settings.capacity();
            let groups = capacity.div_ceil(WORKGROUP_SIZE);
            if groups > device.limits().max_compute_workgroups_per_dimension {
                return Err(WgpuRenderError::Capacity(
                    "GPU particle emitter capacity exceeds device max_compute_workgroups_per_dimension",
                ));
            }
            let state = gpu
                .emitters
                .entry(emitter.entity)
                .or_insert_with(|| EmitterGpu::new(context, capacity));
            if state.capacity != capacity {
                *state = EmitterGpu::new(context, capacity);
            }
            let binding = state
                .views
                .entry(view.view.id)
                .and_modify(|binding| {
                    if binding.depth != *depth
                        || binding.fog != *lut
                        || !same_residency(
                            binding.residency.as_ref(),
                            view.opaque_depth_residency.as_ref(),
                        )
                        || !same_residency(binding.fog_residency.as_ref(), fog_residency)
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
            binding.residency = view.opaque_depth_residency.clone();
            binding.fog_residency = fog_residency.cloned();
            let params = Params::new(view, emitter, self.time);
            context.write_buffer(&binding.uniform, 0, bytemuck::bytes_of(&params));
            {
                let mut compute = context.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some(LABEL),
                    timestamp_writes: None,
                });
                compute.set_bind_group(0, &binding.compute, &[]);
                for (pipeline, dispatch) in
                    gpu.compute
                        .iter()
                        .zip([1, params.control[2], 1, params.control[2]])
                {
                    compute.set_pipeline(pipeline);
                    compute.dispatch_workgroups(dispatch, 1, 1);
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

    fn record(
        &mut self,
        _: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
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
    compute: [wgpu::ComputePipeline; 4],
    draws: HashMap<DrawKey, wgpu::RenderPipeline>,
    emitters: HashMap<Entity, EmitterGpu>,
    empty_froxel_lut: wgpu::TextureView,
}

impl DeviceParticles {
    fn new(device: &wgpu::Device) -> Self {
        use wgpu::{BufferBindingType as Buffer, ShaderStages as Stages};
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(LABEL),
            source: wgpu::ShaderSource::Wgsl(GPU_PARTICLES.into()),
        });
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
        let compute_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(LABEL),
            entries: &[
                buffer(0, Stages::COMPUTE, Buffer::Uniform, uniform_size),
                buffer(1, Stages::COMPUTE, storage, None),
                buffer(2, Stages::COMPUTE, storage, None),
                buffer(3, Stages::COMPUTE, storage, None),
                buffer(4, Stages::COMPUTE, storage, None),
                depth(Stages::COMPUTE),
            ],
        });
        let draw_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(LABEL),
            entries: &[
                buffer(0, Stages::VERTEX_FRAGMENT, Buffer::Uniform, uniform_size),
                depth(Stages::FRAGMENT),
                buffer(6, Stages::VERTEX, readonly, None),
                buffer(7, Stages::VERTEX, readonly, None),
                froxel_lut_layout(8),
            ],
        });
        let layout = pipeline_layout(device, &compute_layout);
        let compute = ["cs_begin", "cs_rank_dead", "cs_prefix_dead", "cs_simulate"].map(|entry| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(LABEL),
                layout: Some(&layout),
                module: &shader,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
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
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(LABEL),
            layout: Some(&pipeline_layout(device, group)),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: self.format,
                    blend: Some(blend_state(self.blend)),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: Default::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: self.depth,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: wgpu::MultisampleState {
                count: self.samples,
                ..Default::default()
            },
            multiview_mask: None,
            cache: None,
        })
    }
}

struct EmitterGpu {
    capacity: u32,
    storage: Storage,
    views: HashMap<RenderViewId, ViewBinding>,
}

struct Storage {
    particles: wgpu::Buffer,
    alive: wgpu::Buffer,
    indirect: wgpu::Buffer,
    ranks: wgpu::Buffer,
}

impl EmitterGpu {
    fn new(context: &mut RenderFeature3dPrepare<'_, '_>, capacity: u32) -> Self {
        let storage = wgpu::BufferUsages::STORAGE;
        let slots = u64::from(capacity);
        let groups = u64::from(capacity.div_ceil(WORKGROUP_SIZE));
        Self {
            capacity,
            views: HashMap::new(),
            storage: Storage {
                particles: buffer(context, slots * 32, storage),
                alive: buffer(context, slots * 4, storage),
                indirect: buffer(context, 48, storage | wgpu::BufferUsages::INDIRECT),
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
    residency: Option<Weak<()>>,
    fog_residency: Option<Weak<()>>,
}

fn same_residency(a: Option<&Weak<()>>, b: Option<&Weak<()>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.ptr_eq(b),
        (None, None) => true,
        _ => false,
    }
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
    camera_origin: [f32; 4],
    depth_axis: [f32; 4],
}

impl Params {
    fn new(view: &RenderFeature3dView<'_>, emitter: &Emitter, time: VirtualTime) -> Self {
        let settings = emitter.settings;
        let inverse = view.inv_view_proj;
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
        Self {
            view_proj: view.view_proj.to_cols_array_2d(),
            inv_view_proj: inverse.to_cols_array_2d(),
            emitter: Mat4::from(emitter.transform.affine()).to_cols_array_2d(),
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
                f32::from(settings.depth_collision),
                nonnegative(settings.restitution).min(1.0),
                nonnegative(settings.collision_friction).min(1.0),
                nonnegative(settings.soft_depth),
            ],
            time_wind: [
                time.delta_seconds().min(0.25),
                time.elapsed_seconds().rem_euclid(65536.0) as f32,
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
                capacity.div_ceil(WORKGROUP_SIZE),
                u32::from(settings.blend == VfxBlendMode::Additive),
            ],
            froxel_range: view.froxel_range,
            camera_origin: view.camera_position.extend(0.0).to_array(),
            depth_axis: (view.raster_relative_world_to_clip.row(3)
                - view.raster_relative_world_to_clip.row(2))
            .truncate()
            .normalize_or_zero()
            .extend(0.0)
            .to_array(),
        }
    }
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
mod tests {
    use std::{sync::Arc, time::Duration};

    use nara_app::App;
    use nara_asset::model::{
        Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, ShadingModel3d,
    };
    use nara_core::Color;
    use nara_render_core::{
        Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
        RenderTarget, ViewLoadOp, ViewportRect, build_image_render_frame_packet,
        gpu::{GpuContext, RenderInput, Renderer, post_process::HdrSettings},
    };
    use nara_scene::spatial::{Spatial3dPlugin, SpatialPlugin, Transform3d};

    use super::*;
    use crate::{
        Camera3d, Gpu3dPass, Mesh3d, MsaaSamples, Projection3d, StandardMaterial,
        gpu::readback::read_image, vfx,
    };

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn gpu_particles_draw_and_bounce_with_off_and_x4_msaa() {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let adapter = gpu.adapter().get_info();
        assert_eq!(adapter.backend, wgpu::Backend::Vulkan);
        println!(
            "GPU particle readback on {} ({:?})",
            adapter.name, adapter.backend
        );
        for samples in [MsaaSamples::Off, MsaaSamples::X4] {
            let mut app = App::new();
            app.add_plugins((SpatialPlugin, Spatial3dPlugin)).unwrap();
            vfx::install(&mut app).unwrap();
            let world = app.world_mut().unwrap();
            world.insert_resource(HdrSettings::default());
            let camera = world
                .spawn(Camera3d {
                    msaa: samples,
                    ..Default::default()
                })
                .id();
            let wall = Arc::new(
                MeshAsset::new(
                    vec![
                        Vec3::new(-1.0, -1.0, -2.0),
                        Vec3::new(1.0, -1.0, -2.0),
                        Vec3::new(1.0, 1.0, -2.0),
                        Vec3::new(-1.0, 1.0, -2.0),
                    ],
                    vec![0, 1, 2, 0, 2, 3],
                    MeshAttributes::default(),
                )
                .unwrap(),
            );
            let wall_material = Arc::new(
                Material3dAsset::new(Material3dDescriptor {
                    base_color: Color::BLACK,
                    shading_model: ShadingModel3d::Unlit,
                    ..Default::default()
                })
                .unwrap(),
            );
            world.spawn((Mesh3d(wall), StandardMaterial(wall_material)));
            let settings = GpuParticleEmitter3d {
                max_particles: 16_384,
                spawn_rate: 0.0,
                burst_queue: 1,
                lifetime_range: nara_core::Vec2::splat(3.0),
                initial_velocity: -Vec3::Z * 3.0,
                velocity_spread: Vec3::ZERO,
                gravity: Vec3::ZERO,
                drag: 0.0,
                start_size: 0.45,
                end_size: 0.45,
                start_color: Color::rgb(1.0, 0.0, 0.0),
                end_color: Color::rgb(1.0, 0.0, 0.0),
                depth_collision: true,
                restitution: 1.0,
                soft_depth: 0.0,
                ..Default::default()
            };
            let bounce = world
                .spawn((settings, Transform3d::from_xyz(-0.5, 0.0, -1.0)))
                .id();
            let through = world
                .spawn((
                    GpuParticleEmitter3d {
                        depth_collision: false,
                        start_color: Color::rgb(0.0, 1.0, 0.0),
                        end_color: Color::rgb(0.0, 1.0, 0.0),
                        ..settings
                    },
                    Transform3d::from_xyz(0.5, 0.0, -1.0),
                ))
                .id();
            let mut renderer = Renderer::new(gpu.clone());
            renderer
                .passes_mut()
                .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::default())
                .unwrap();
            let extent = Extent2d::new(64, 64).unwrap();
            let viewport = ViewportRect::new(0, 0, 64, 64).unwrap();
            let image =
                RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
            let mut views = ExtractedViews::default();
            views.push(ExtractedView {
                id: RenderViewId::try_acquire().unwrap(),
                camera_entity: camera,
                target: RenderTarget::Image(image.image()),
                viewport,
                mapping: Projection3d::Orthographic {
                    viewport_height: 2.0,
                    near: 0.1,
                    far: 10.0,
                }
                .view_mapping(Mat4::IDENTITY, viewport)
                .unwrap()
                .into(),
                order: 0,
                load: ViewLoadOp::Clear(Color::BLACK),
            });
            let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
            for frame in 0..9 {
                if frame == 8 {
                    let world = app.world_mut().unwrap();
                    world.despawn(bounce);
                    world.despawn(through);
                }
                app.update_with_delta(Duration::from_millis(80)).unwrap();
                let packet = build_image_render_frame_packet(generation, frame, &views, image)
                    .unwrap()
                    .unwrap();
                let input = RenderInput::capture(app.world(), packet);
                let (output, report) = renderer.render_to_image(app.world(), &input).unwrap();
                if (3..8).contains(&frame) {
                    assert_eq!(
                        report.work.created_buffer_calls, 0,
                        "{samples:?} frame {frame}"
                    );
                    assert_eq!(
                        report.work.created_texture_calls, 0,
                        "{samples:?} frame {frame}"
                    );
                }
                if matches!(frame, 0 | 7 | 8) {
                    let pixels = read_image(&gpu, &output);
                    let bounce_px = pixels[32 * 64 + 16];
                    let through_px = pixels[32 * 64 + 48];
                    assert_eq!(
                        bounce_px[0] > 200,
                        frame != 8,
                        "bounce {samples:?} frame {frame} px={bounce_px:?} through={through_px:?}"
                    );
                    assert_eq!(
                        through_px[1] > 200,
                        frame == 0,
                        "through {samples:?} frame {frame} px={through_px:?} bounce={bounce_px:?}"
                    );
                }
            }
        }
    }
}
