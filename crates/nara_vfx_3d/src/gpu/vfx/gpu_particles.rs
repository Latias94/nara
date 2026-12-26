use nara_render_core::gpu::ResidencyBindGroupCache;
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
        create_compute_pipeline, depth_state, mesh_asset::Vertex, post_process::BindingCache,
        sampler_binding, sampler_layout_entry, texture_binding,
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
    view_fog::{empty_froxel_lut, froxel_lut_entry, froxel_lut_layout},
};

use super::blend_state;
mod collision;
mod fields;
use collision::{CollisionCameras, CollisionDepths, ParticleCamera};
use fields::{Fields, uv_bounds};

const LABEL: &str = "nara_gpu_particles_3d";
use crate::shader::builtin::{GPU_PARTICLES_CS_RANK_DEAD_WORKGROUP_SIZE, dispatch};
const PARTICLE_STRIDE: u64 = 112;
const INDIRECT_BYTES: u64 = 40;
const EMITTED_OFFSET: u64 = 6 * size_of::<u32>() as u64;

type EmitterQuery = (
    EntityRef<'static>,
    &'static GpuParticleEmitter3d,
    &'static GpuParticleSpawnClock,
    &'static GpuParticlePlayback,
    &'static GlobalTransform,
);

#[derive(Default)]
pub(crate) struct GpuParticles {
    world: Option<WorldId>,
    query: CachedQuery<EmitterQuery>,
    emitters: Vec<Emitter>,
    layers: HashMap<RenderViewId, nara_render_3d::ViewVisibility>,
    collision: CollisionCameras,
    time: VirtualTime,
    capture: u64,
    gpu: Option<DeviceParticles>,
    draws: Vec<Draw>,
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
}

enum ParticleGeometry {
    Billboard,
    Mesh(Option<Arc<MeshAsset>>),
    Atlas(Option<Arc<ImageAsset>>),
}

impl GpuParticles {
    fn finish_recording(&mut self, target: Option<RenderTarget>, submitted: bool) {
        let matches = |candidate| target.is_none_or(|target| candidate == target);
        if let Some(gpu) = &mut self.gpu {
            for state in gpu.emitters.values_mut() {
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
                if state.clock.finish(target, submitted, reset) {
                    state.previous_indirect = None;
                }
            }
            gpu.collision.finish(target, submitted);
        }
    }
}

impl RenderFeature3d for GpuParticles {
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

    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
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
                .map(|view| {
                    (
                        view.id,
                        nara_render_3d::ViewVisibility::capture(world, view),
                    )
                }),
        );
        self.emitters.clear();
        self.emitters.extend(self.query.iter(world).filter_map(
            |(entity, settings, clock, playback, transform)| {
                let transform = GlobalTransform::from_affine(
                    world
                        .get_resource::<nara_render_data::CameraPresentationPoses>()
                        .map_or_else(
                            || transform.affine(),
                            |poses| poses.resolve(entity.id(), transform),
                        ),
                );
                let visibility = entity.get::<InheritedVisibility>();
                let layers = entity.get::<RenderLayers>();
                if playback.mode() == GpuParticlePlaybackMode::Stopped
                    || settings.capacity() == 0
                    || visibility.is_some_and(|visibility| !visibility.get())
                    || !transform.affine().is_finite()
                {
                    return None;
                }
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
        self.collision.extract(world, frames, &self.emitters);
        self.meshes.prune();
        self.images.prune();
        if let Some(gpu) = &mut self.gpu {
            gpu.collision.prune(&self.collision);
            gpu.compact_indices.prune(self.capture);
            gpu.emitters.retain(|&entity, state| {
                state.clock.pending = None;
                state.views.retain(|_, view_state| {
                    view_state.bindings.begin_frame();
                    self.capture.wrapping_sub(view_state.used) <= 120
                });
                world.get::<GpuParticleEmitter3d>(entity).is_some()
                    && world
                        .get::<GpuParticlePlayback>(entity)
                        .is_some_and(|playback| playback.mode() != GpuParticlePlaybackMode::Stopped)
            });
        }
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.layers.get(&view.id).is_some_and(|layers| {
            self.emitters
                .iter()
                .any(|emitter| layers.sees(emitter.entity, emitter.layers))
        })
    }

    fn prepare(
        &mut self,
        context: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        self.draws.clear();
        let Some(layers) = self.layers.get(&view.view.id) else {
            return Ok(());
        };
        let depth = view.opaque_depth.ok_or(WgpuRenderError::InvalidTarget(
            "GPU particles require resolved opaque depth",
        ))?;
        let device = context.device();
        if self.gpu.as_ref().is_some_and(|gpu| gpu.device != *device) {
            self.gpu = None;
        }
        let gpu = self
            .gpu
            .get_or_insert_with(|| DeviceParticles::new(context));
        let fog = board.optional_read(nara_render_3d::AtmosphereLut::TEXTURE)?;

        let wind = board.get::<WindField3d>();
        let range = board
            .get::<nara_render_3d::AtmosphereLut>()
            .map_or([0.0; 4], |lut| lut.range);
        let camera = ParticleCamera::new(view);
        let global_origin = view.temporal.world_origin_offset;
        self.collision
            .capture(&mut gpu.collision, context, view, depth, camera);
        let mut draws = 0;
        for emitter in self
            .emitters
            .iter()
            .filter(|emitter| layers.sees(emitter.entity, emitter.layers))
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
                let previous = (Arc::ptr_eq(&state.identity, &emitter.identity)
                    && state.pending_reset.is_none())
                .then(|| {
                    state
                        .previous_indirect
                        .take()
                        .unwrap_or_else(|| state.storage.indirect.clone())
                });
                *state = EmitterGpu::new(context, capacity, Arc::clone(&emitter.identity));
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
                state.pending_reset = Some((view.temporal.target, Arc::clone(&emitter.identity)));
            }
            // The first reader owns this step, even when the depth producer records later or
            // drops out. Its staged copy only becomes a collision input after submission.
            let sim_dt = state.clock.stage(
                &emitter.clock,
                self.time.frame as u32,
                view.temporal.target,
                emitter.playing,
                state.pending_reset.is_some(),
            );
            let simulate = sim_dt > 0.0;
            let collision = simulate
                .then(|| {
                    self.collision
                        .previous(&gpu.collision, emitter, global_origin)
                })
                .flatten();
            let image = match &emitter.geometry {
                ParticleGeometry::Atlas(Some(image)) => Some(context.sampled_image(image)?),
                _ => None,
            };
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
                fog.map_or(&gpu.empty_froxel_lut, |(texture, _)| texture),
                inputs[0].map_or(&gpu.empty_field, |(texture, _)| texture),
                inputs[1].map_or(&gpu.empty_field, |(texture, _)| texture),
                inputs[2].map_or(&gpu.empty_accumulation, |(texture, _)| texture),
                wind_texture.map_or(&gpu.empty_field, |wind| &wind.noise),
                image.as_ref().unwrap_or(&gpu.empty_field),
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
            ];
            let view_state = state
                .views
                .entry(view.view.id)
                .or_insert_with(|| EmitterViewState {
                    uniform: buffer(
                        context,
                        size_of::<Params>() as u64,
                        wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    ),
                    collision_uniform: None,
                    used: self.capture,
                    bindings: ResidencyBindGroupCache::new(16, 120),
                });
            view_state.used = self.capture;
            if collision.is_some() && view_state.collision_uniform.is_none() {
                view_state.collision_uniform = Some(buffer(
                    context,
                    size_of::<Params>() as u64,
                    wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                ));
            }
            let uses_collision = collision.is_some();
            let binding = view_state.bindings.optional(
                (uses_collision, textures.map(Clone::clone)),
                residency,
                || {
                    ViewBinding::new(
                        device,
                        [&gpu.compute_layout, &gpu.draw_layout],
                        [&gpu.wind_sampler, &gpu.atlas_sampler],
                        (
                            &view_state.uniform,
                            uses_collision
                                .then_some(view_state.collision_uniform.as_ref())
                                .flatten(),
                        ),
                        &state.storage,
                        textures,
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
            let (geometry, draw_mesh, primitive_count) = match &emitter.geometry {
                ParticleGeometry::Billboard => (DrawGeometry::Billboard, None, 6),
                ParticleGeometry::Atlas(Some(_)) => (DrawGeometry::Atlas, None, 6),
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
                        indices = gpu
                            .compact_indices
                            .get_or_create(&indices.buffer, self.capture, || {
                                upload_selected_indices(context, mesh, selected)
                            })
                            .clone();
                    }
                    let count = indices.count;
                    (
                        DrawGeometry::Mesh,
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
            let key = DrawKey {
                format: view.color_format,
                depth: view.depth_format,
                samples: view.sample_count,
                blend: emitter.settings.blend,
                geometry,
            };
            let pipeline = gpu.draws.entry(key).or_insert_with(|| {
                key.pipeline(
                    device,
                    &gpu.shader,
                    &gpu.draw_layout,
                    gpu.pipeline_cache.as_ref(),
                )
            });
            self.draws.push(Draw {
                pipeline: pipeline.clone(),
                binding: binding.draw.clone(),
                indirect: state.storage.indirect.clone(),
                mesh: draw_mesh,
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
        if !self.draws.is_empty() {
            pass.insert_debug_marker("3d.particles.draw");
        }
        for draw in &self.draws {
            pass.set_pipeline(&draw.pipeline);
            pass.set_bind_group(0, &draw.binding, &[]);
            if let Some(mesh) = &draw.mesh {
                pass.set_vertex_buffer(0, mesh.vertices.slice(..));
                pass.set_index_buffer(mesh.indices.buffer.slice(..), mesh.indices.format);
                pass.draw_indexed_indirect(&draw.indirect, 0);
            } else {
                pass.draw_indirect(&draw.indirect, 0);
            }
        }
        self.draws.clear();
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.draws.clear();
        self.gpu = None;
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

struct Draw {
    pipeline: wgpu::RenderPipeline,
    binding: wgpu::BindGroup,
    indirect: wgpu::Buffer,
    mesh: Option<DrawMesh>,
}

struct DrawMesh {
    vertices: wgpu::Buffer,
    indices: GpuMeshIndexBuffer,
}

fn upload_selected_indices(
    context: &mut RenderFeature3dPrepare<'_, '_>,
    mesh: &MeshAsset,
    count: usize,
) -> GpuMeshIndexBuffer {
    let (format, mut bytes) = match mesh.indices() {
        Indices::U16(indices) => (
            wgpu::IndexFormat::Uint16,
            mesh.draw_index_ranges()
                .flat_map(|range| bytemuck::cast_slice::<u16, u8>(&indices[range]))
                .copied()
                .collect::<Vec<_>>(),
        ),
        Indices::U32(indices) => (
            wgpu::IndexFormat::Uint32,
            mesh.draw_index_ranges()
                .flat_map(|range| bytemuck::cast_slice::<u32, u8>(&indices[range]))
                .copied()
                .collect(),
        ),
    };
    let size = (bytes.len() as u64).next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT);
    bytes.resize(size as usize, 0);
    let buffer = context.create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara_gpu_particles_selected_indices"),
        size,
        usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    context.write_buffer(&buffer, 0, &bytes);
    GpuMeshIndexBuffer {
        buffer,
        format,
        count: count as u32,
    }
}

struct DeviceParticles {
    device: wgpu::Device,
    pipeline_cache: Option<wgpu::PipelineCache>,
    shader: wgpu::ShaderModule,
    compute_layout: wgpu::BindGroupLayout,
    draw_layout: wgpu::BindGroupLayout,
    compute: [wgpu::ComputePipeline; 7],
    draws: HashMap<DrawKey, wgpu::RenderPipeline>,
    compact_indices: BindingCache<wgpu::Buffer, GpuMeshIndexBuffer>,
    emitters: HashMap<Entity, EmitterGpu>,
    collision: CollisionDepths,
    empty_froxel_lut: wgpu::TextureView,
    empty_field: wgpu::TextureView,
    empty_accumulation: wgpu::TextureView,
    wind_sampler: wgpu::Sampler,
    atlas_sampler: wgpu::Sampler,
}

impl DeviceParticles {
    fn new(context: &mut RenderFeature3dPrepare<'_, '_>) -> Self {
        let device = context.device();
        let empty = context.create_texture(&wgpu::TextureDescriptor {
            label: Some(LABEL),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let empty_field = empty.create_view(&Default::default());
        let empty_accumulation = empty.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });
        let sampler = |address_mode| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some(LABEL),
                address_mode_u: address_mode,
                address_mode_v: address_mode,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            })
        };
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(LABEL),
            source: wgpu::ShaderSource::Wgsl(GPU_PARTICLES().into()),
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
        let pipeline_cache = context.pipeline_cache();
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
                    cache: pipeline_cache,
                },
            )
        });
        Self {
            device: device.clone(),
            pipeline_cache: pipeline_cache.cloned(),
            shader,
            compute_layout,
            draw_layout,
            compute,
            draws: HashMap::new(),
            compact_indices: BindingCache::default(),
            emitters: HashMap::new(),
            collision: CollisionDepths::default(),
            empty_froxel_lut: empty_froxel_lut(device),
            empty_field,
            empty_accumulation,
            wind_sampler: sampler(wgpu::AddressMode::Repeat),
            atlas_sampler: sampler(wgpu::AddressMode::ClampToEdge),
        }
    }
}

pub(super) fn particle_layout_entries() -> (
    [wgpu::BindGroupLayoutEntry; 11],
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
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct DrawKey {
    format: wgpu::TextureFormat,
    depth: wgpu::TextureFormat,
    samples: u32,
    blend: VfxBlendMode,
    geometry: DrawGeometry,
}

impl DrawKey {
    fn pipeline(
        self,
        device: &wgpu::Device,
        shader: &wgpu::ShaderModule,
        group: &wgpu::BindGroupLayout,
        cache: Option<&wgpu::PipelineCache>,
    ) -> wgpu::RenderPipeline {
        let (vertex, fragment, buffers): (_, _, &[_]) = match self.geometry {
            DrawGeometry::Billboard => ("vs_quad", "fs_billboard", &[]),
            DrawGeometry::Mesh => ("vs_mesh", "fs_mesh", &[Some(Vertex::LAYOUT)]),
            DrawGeometry::Atlas => ("vs_atlas", "fs_atlas", &[]),
        };
        RasterPipeline {
            vertex: (shader, vertex),
            buffers,
            layout: Some(&pipeline_layout(device, group)),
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
                    blend: Some(blend_state(self.blend)),
                    ..self.format.into()
                })],
            )
        }
        .create(device)
    }
}

// All views share one particle pool. Only its submitting target advances the clock.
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
    fn finish(&mut self, target: Option<RenderTarget>, submitted: bool, reset: bool) -> bool {
        let pending = self
            .pending
            .take_if(|(owner, ..)| target.is_none_or(|target| target == *owner));
        if !submitted || (!reset && pending.is_none()) {
            return false;
        }
        self.committed = pending.map(|(_, frame, elapsed)| (frame, elapsed));
        true
    }
}

struct EmitterGpu {
    clock: SimulationClock,
    capacity: u32,
    identity: Arc<()>,
    pending_reset: Option<(RenderTarget, Arc<()>)>,
    storage: Storage,
    // Keep the last submitted emission count until the new pool submits a simulation.
    previous_indirect: Option<wgpu::Buffer>,
    views: HashMap<RenderViewId, EmitterViewState>,
}

struct EmitterViewState {
    uniform: wgpu::Buffer,
    collision_uniform: Option<wgpu::Buffer>,
    used: u64,
    bindings: ResidencyBindGroupCache<(bool, [wgpu::TextureView; 8]), ViewBinding>,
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
            clock: SimulationClock::default(),
            pending_reset: None,
            views: HashMap::new(),
            previous_indirect: None,
            storage: Storage {
                particles: buffer(
                    context,
                    slots * PARTICLE_STRIDE,
                    storage | wgpu::BufferUsages::COPY_DST,
                ),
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

#[derive(Clone)]
struct ViewBinding {
    compute: wgpu::BindGroup,
    draw: wgpu::BindGroup,
}

impl ViewBinding {
    fn new(
        device: &wgpu::Device,
        [compute, draw]: [&wgpu::BindGroupLayout; 2],
        [wind_sampler, atlas_sampler]: [&wgpu::Sampler; 2],
        (uniform, collision_uniform): (&wgpu::Buffer, Option<&wgpu::Buffer>),
        storage: &Storage,
        textures: [&wgpu::TextureView; 8],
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
                froxel_lut_entry(8, fog),
                texture_binding(14, image),
                sampler_binding(15, atlas_sampler),
            ],
        );
        Self { compute, draw }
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
