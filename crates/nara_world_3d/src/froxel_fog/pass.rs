use nara_render_core::gpu::GpuAllocationId;
use nara_render_core::gpu::ResidencyBindGroupCache;
use nara_render_core::gpu::{ViewResourceMap, ViewTarget};
use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_core::Vec4;
use nara_ecs::{Entity, World, bevy_ecs::world::WorldId};
use nara_render_3d::{AtmosphereLut, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderTarget,
    RenderViewId,
    gpu::{PooledTextureDescriptor, WgpuRenderError},
};
use nara_render_data::RenderLayers;

use super::{
    MAX_FOG_VOLUMES, VolumetricFog3d,
    extraction::{FogExtraction, FogView, GpuFogVolume},
};
use crate::{
    gpu::{
        PipelineKey, VolumeView, buffer_layout, compute_pipeline, finite,
        rebase_previous_raster_clip, sampler_entry, sampler_layout, shader_module,
        storage_image_layout, texture_entry, texture_layout, uniform_buffer,
    },
    shader::builtin::{FROXEL_APPLY, FROXEL_INJECT, FROXEL_LIGHT, FROXEL_TEMPORAL_INTEGRATE},
};

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const COMPUTE: wgpu::ShaderStages = wgpu::ShaderStages::COMPUTE;
const FRAGMENT: wgpu::ShaderStages = wgpu::ShaderStages::FRAGMENT;
const FILTERABLE: wgpu::TextureSampleType = wgpu::TextureSampleType::Float { filterable: true };
type ViewKey = (RenderTarget, RenderViewId);

/// Height fog and local media lit through the stock 3D view's lights and shadows.
#[derive(Default)]
pub struct VolumetricFogFeature3d {
    compute_unavailable: bool,
    extraction: FogExtraction,
    gpu: Option<FogGpu>,
    world: Option<WorldId>,
}

impl VolumetricFogFeature3d {
    /// Submitted vs applied local fog volumes across views captured in the latest frame.
    #[must_use]
    pub const fn volume_stats(&self) -> nara_render_data_3d::WorldBudgetCount3d {
        self.extraction.volume_stats
    }
}

impl RenderFeature3d for VolumetricFogFeature3d {
    fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        _backend: wgpu::Backend,
    ) {
        self.compute_unavailable = !capabilities.supports_compute_storage_textures_count(2);
    }

    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::SCENE_LIGHTING
                | nara_render_3d::FeatureFlags::SHADOW_CASCADES,
            shared_reads: &[nara_render_3d::FeatureTextureRead {
                key: crate::CLOUD_LIGHT_MASK,
                hook: nara_render_3d::FeatureHook::Prepare,
                optional: true,
            }],
            shared_writes: &[nara_render_3d::FeatureTextureWrite {
                key: AtmosphereLut::TEXTURE,
                hook: nara_render_3d::FeatureHook::Prepare,
            }],
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::OpaqueComposite,
            )
        }
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        if let Some(gpu) = &mut self.gpu {
            let retained = |target| {
                world
                    .get_resource::<nara_render_core::RenderImageTargets>()
                    .is_some_and(|targets| targets.is_retained_target(target))
            };
            gpu.views.begin_retaining(
                ViewTarget::Temporal,
                frames,
                complete,
                |v| {
                    v.light.begin_frame();
                    v.integrate.begin_frame();
                    v.apply.begin_frame();
                    v.world == world.id() && world.get_entity(v.camera).is_ok()
                },
                retained,
            );
        }
    }
    fn finish_frame_extraction(&mut self, submitted: bool) {
        if let Some(gpu) = &mut self.gpu {
            gpu.views.finish_retirements(submitted);
            if !submitted {
                for view in gpu.views.values_mut() {
                    view.finish(None);
                }
            }
        }
    }
    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        if let Some(gpu) = &mut self.gpu {
            let stamp = gpu
                .views
                .finish_target(ViewTarget::Temporal, frame, submitted)
                .then(|| frame.presentation_stamp());
            gpu.views.retain(|&(target, _), view| {
                target != frame.temporal_target() || view.finish(stamp)
            });
        }
    }
    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        if let Some(gpu) = &mut self.gpu {
            gpu.views.retain(|&(target, _), view| {
                view.last_sample
                    .is_none_or(|(stamp, _)| !retired(target, stamp))
            });
        }
    }
    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        if self.compute_unavailable {
            self.extraction.views.clear();
            return;
        }
        self.extraction.capture(world, frames);
        self.world = Some(world.id());
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_demand(world, frames);
        self.extract_inspected(world, frames);
    }
    fn extract_inspected(&mut self, _world: &World, _frames: &[&RenderFramePacket]) {}

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.extraction.views.contains_key(&view.id)
    }

    fn texture_descriptor(
        &self,
        view: &ExtractedView,
        _: nara_render_core::gpu::GraphResourceKey,
    ) -> Option<PooledTextureDescriptor> {
        let [width, height, slices] = self
            .extraction
            .views
            .get(&view.id)?
            .settings
            .grid_dimensions
            .0;
        Some(volume_descriptor(width, height, slices))
    }

    fn publish_view_metadata(
        &self,
        view: &ExtractedView,
        metadata: &mut nara_render_3d::ViewMetadata,
    ) {
        if let Some(fog) = self.extraction.views.get(&view.id) {
            metadata.insert(AtmosphereLut { range: fog.range() });
        }
    }

    fn scratch_texture(&self, view: &ExtractedView) -> Option<PooledTextureDescriptor> {
        let [width, height, slices] = self
            .extraction
            .views
            .get(&view.id)?
            .settings
            .grid_dimensions
            .0;
        let columns = atlas_columns(width, slices);
        let extent = Extent2d::new(width * columns, height * slices.div_ceil(columns))?;
        Some(PooledTextureDescriptor::target(extent, FORMAT))
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let fog =
            self.extraction
                .views
                .get(&view.view.id)
                .ok_or(WgpuRenderError::InvalidTarget(
                    "missing extracted froxel fog view",
                ))?;
        let (
            Some(depth),
            Some(lights),
            Some(atlas),
            Some(lighting_layout),
            (integrated, residency),
            Some(world),
        ) = (
            view.raster_depth,
            view.scene_lighting_group,
            gpu.scratch_texture(),
            gpu.scene_lighting_layout().cloned(),
            board.write(AtmosphereLut::TEXTURE)?,
            self.world,
        )
        else {
            return Err(WgpuRenderError::InvalidTarget(
                "missing froxel fog attachments",
            ));
        };
        let device = gpu.device();
        let state = match &mut self.gpu {
            Some(state) => state,
            slot => slot.insert(FogGpu::new(gpu, &lighting_layout)?),
        };
        let FogGpu {
            pipelines,
            views,
            upload,
        } = state;
        let key = (view.temporal.target, view.view.id);
        let [width, height, slices] = fog.settings.grid_dimensions.0;
        let resources = views.prepare(
            key,
            gpu.frame_packet().presentation_stamp(),
            |r| {
                r.world == world
                    && r.camera == view.view.camera_entity
                    && r.dimensions == fog.settings.grid_dimensions.0
            },
            || FogTargets::new(gpu, pipelines, fog, view, world),
        );
        let cloud = board.optional_read(crate::CLOUD_LIGHT_MASK)?;
        let atlas = TextureBinding::new(atlas, gpu.scratch_residency());
        let integrated = TextureBinding::new(integrated, Some(residency));
        let previous = resources
            .last_sample
            .map(|(_, sample)| sample)
            .filter(|sample| {
                !view.temporal.reset_lighting
                    && sample.sequence.checked_add(1) == Some(view.temporal.target_sequence)
                    && sample.settings == fog.settings
                    && sample.layers == fog.layers
            });
        let previous_texture =
            TextureBinding::new(&resources.history[1 - resources.history_write], None);
        let current_texture =
            TextureBinding::new(&resources.history[resources.history_write], None);
        let parameters = FogParameters::new(
            view,
            fog,
            previous,
            board
                .get::<nara_render_3d::ProjectedLightMask>()
                .copied()
                .filter(|_| cloud.is_some()),
        )?;
        resources.upload(gpu, upload, &parameters, &fog.volumes)?;

        let cloud = match cloud {
            Some((texture, token)) => TextureBinding::new(texture, Some(token)),
            None => TextureBinding::new(&pipelines.white, None),
        };
        let light = cached_group(&mut resources.light, [cloud], |[cloud]| {
            make_group(
                device,
                "froxel lighting",
                &pipelines.light_layout,
                &[
                    bound_buffer(0, &resources.uniform),
                    texture_entry(1, &resources.medium),
                    texture_entry(2, &cloud.view),
                    sampler_entry(3, &pipelines.linear),
                ],
            )
        });
        let integrate = cached_group(
            &mut resources.integrate,
            [
                atlas.clone(),
                previous_texture,
                current_texture,
                integrated.clone(),
            ],
            |[atlas, previous, current, integrated]| {
                make_group(
                    device,
                    "froxel integration",
                    &pipelines.integrate_layout,
                    &[
                        bound_buffer(0, &resources.uniform),
                        texture_entry(1, &atlas.view),
                        texture_entry(2, &previous.view),
                        sampler_entry(3, &pipelines.linear),
                        texture_entry(4, &current.view),
                        texture_entry(5, &integrated.view),
                    ],
                )
            },
        );
        let variant = usize::from(view.sample_count > 1);
        let (apply_layout, composite_layout) = &pipelines.apply[variant];
        let depth = TextureBinding::new(depth, view.raster_depth_residency);
        resources.composite = Some(cached_group(
            &mut resources.apply,
            [depth, integrated],
            |[depth, integrated]| {
                make_group(
                    device,
                    "froxel composite",
                    apply_layout,
                    &[
                        bound_buffer(0, &resources.uniform),
                        texture_entry(1, &depth.view),
                        texture_entry(2, &integrated.view),
                    ],
                )
            },
        ));
        let pipeline_key = PipelineKey::from(view);
        let pipeline_cache = gpu.pipeline_cache();
        pipelines.composites.entry(pipeline_key).or_insert_with(|| {
            pipeline_key.create(
                device,
                "froxel composite",
                &pipelines.composite_shader,
                if variant == 0 { "fs_main" } else { "fs_msaa" },
                composite_layout,
                Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                pipeline_cache,
            )
        });

        gpu.insert_debug_marker("world.froxel_fog");
        dispatch(
            gpu,
            "nara_froxel_injection",
            &pipelines.inject,
            &resources.inject,
            crate::shader::builtin::dispatch::dispatch_workgroups_3d(
                [width, height, slices],
                crate::shader::builtin::FROXEL_INJECT_CS_MAIN_WORKGROUP_SIZE,
            ),
        );
        {
            // The stock PBR lighting layout exposes its cluster and shadow resources to
            // fragment shaders. Shade each froxel once in a viewport-independent atlas.
            let mut pass = gpu
                .encoder()
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("froxel lighting"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &atlas.view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
            pass.set_pipeline(&pipelines.light);
            pass.set_bind_group(0, lights, &[]);
            pass.set_bind_group(1, &light, &[]);
            pass.draw(0..3, 0..1);
        }
        dispatch(
            gpu,
            "nara_froxel_integration",
            &pipelines.integrate,
            &integrate,
            crate::shader::builtin::dispatch::dispatch_workgroups_2d(
                [width, height],
                crate::shader::builtin::FROXEL_TEMPORAL_INTEGRATE_CS_MAIN_WORKGROUP_SIZE,
            ),
        );
        gpu.record_draw_calls(2);
        resources.pending_sample = Some(HistorySample {
            settings: fog.settings,
            layers: fog.layers,
            sequence: view.temporal.target_sequence,
            jitter: parameters.temporal[0],
        });
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let key = (view.temporal.target, view.view.id);
        let (pipeline, group) = self
            .gpu
            .as_mut()
            .and_then(|gpu| {
                Some((
                    gpu.pipelines.composites.get(&view.into())?,
                    gpu.views.get_mut(&key)?.composite.take()?,
                ))
            })
            .ok_or(WgpuRenderError::InvalidTarget(
                "froxel fog was not prepared",
            ))?;
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.gpu = None;
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct FogParameters {
    clip_to_relative: [[f32; 4]; 4],
    relative_to_prev_clip: [[f32; 4]; 4],
    viewport: [f32; 4],
    grid: [u32; 4],
    view_depth_axis: [f32; 4],
    prev_depth_axis: [f32; 4],
    origin_exposure: [f32; 4],
    distance: [f32; 4],
    density: [f32; 4],
    albedo_phase: [f32; 4],
    ambient_sky: [f32; 4],
    sky_horizon: [f32; 4],
    sky_zenith: [f32; 4],
    emissive: [f32; 4],
    temporal: [f32; 4],
    cloud_bounds: [f32; 4],
    cloud_direction: [f32; 4],
}

impl FogParameters {
    fn new(
        view: &RenderFeature3dView<'_>,
        fog: &FogView,
        previous: Option<HistorySample>,
        projection: Option<nara_render_3d::ProjectedLightMask>,
    ) -> Result<Self, WgpuRenderError> {
        let settings = fog.settings;
        let [width, height, slices] = settings.grid_dimensions.0;
        let origin = VolumeView::origin(view);
        let clip = view.raster_relative_world_to_clip;
        let clip_to_relative = clip.inverse();
        if !clip_to_relative.is_finite() {
            return Err(WgpuRenderError::InvalidTarget("invalid froxel projection"));
        }
        let depth_axis = (clip.row(3) - clip.row(2)).truncate().normalize_or_zero();
        let previous_clip = view.prev_raster_relative_world_to_clip;
        let prev_axis = (previous_clip.row(3) - previous_clip.row(2))
            .truncate()
            .normalize_or_zero();
        // Temporal cameras already share the current local basis after a world rebase.
        let origin_delta = origin.as_dvec3() - view.temporal.prev_origin.as_dvec3();
        let relative_to_prev_clip =
            rebase_previous_raster_clip(previous_clip, origin, view.temporal.prev_origin);
        let viewport = view.viewport;
        let mut cloud_bounds = projection.map_or([0.0; 4], |cloud| cloud.uniform());
        cloud_bounds[0] -= origin.x;
        cloud_bounds[1] -= origin.z;
        // Halton base 2 gives a sub-slice position. Wrap the index while retaining the
        // prior sample's exact offset for reprojection across the wrap.
        let jitter = if settings.temporal_blend > 0.0 {
            ((view.temporal.frame_index % 1024 + 1).reverse_bits() >> 21) as f32 / 2048.0
        } else {
            0.5
        };
        Ok(Self {
            clip_to_relative: clip_to_relative.to_cols_array_2d(),
            relative_to_prev_clip: relative_to_prev_clip.to_cols_array_2d(),
            viewport: [
                viewport.physical_x as f32,
                viewport.physical_y as f32,
                viewport.physical_width as f32,
                viewport.physical_height as f32,
            ],
            grid: [width, height, slices, fog.volumes.len() as u32],
            view_depth_axis: depth_axis.extend(0.0).to_array(),
            prev_depth_axis: prev_axis
                .extend(prev_axis.as_dvec3().dot(origin_delta) as f32)
                .to_array(),
            origin_exposure: origin.extend(view.fog_uniform[4][3]).to_array(),
            distance: fog.range(),
            density: [
                settings.base_density,
                settings.height_falloff,
                (f64::from(settings.base_height)
                    - crate::gpu::effective_temporal(view)
                        .world_position_f64(origin)
                        .y) as f32,
                settings.extinction_scale,
            ],
            albedo_phase: settings
                .albedo
                .to_vec3()
                .extend(settings.anisotropy)
                .to_array(),
            ambient_sky: settings
                .ambient_inscatter
                .to_vec3()
                .extend(settings.sky_coupling)
                .to_array(),
            sky_horizon: view
                .lighting
                .sky_horizon
                .to_vec3()
                .map(|value| finite(value, 0.0).max(0.0))
                .extend(0.0)
                .to_array(),
            sky_zenith: view
                .lighting
                .sky_zenith
                .to_vec3()
                .map(|value| finite(value, 0.0).max(0.0))
                .extend(0.0)
                .to_array(),
            emissive: settings.emissive_color.to_vec3().extend(0.0).to_array(),
            temporal: [
                jitter,
                previous.map_or(0.5, |sample| sample.jitter),
                previous.map_or(0.0, |_| settings.temporal_blend),
                atlas_columns(width, slices) as f32,
            ],
            cloud_bounds,
            cloud_direction: projection
                .map_or(Vec4::ZERO, |cloud| cloud.light_direction.extend(0.0))
                .to_array(),
        })
    }
}

#[derive(Clone, Copy)]
struct HistorySample {
    settings: VolumetricFog3d,
    layers: RenderLayers,
    sequence: u64,
    jitter: f32,
}

struct FogGpu {
    pipelines: FogPipelines,
    views: ViewResourceMap<ViewKey, FogTargets>,
    upload: Vec<u8>,
}

impl FogGpu {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        lighting: &wgpu::BindGroupLayout,
    ) -> Result<Self, WgpuRenderError> {
        let white = gpu.white_image()?;
        Ok(Self {
            pipelines: FogPipelines::new(gpu.device(), gpu.pipeline_cache(), lighting, white),
            views: Default::default(),
            upload: Vec::new(),
        })
    }
}

impl FogTargets {
    fn finish(&mut self, submitted: Option<RenderPresentationStamp>) -> bool {
        let resources = self;
        let sample = resources.pending_sample.take();
        resources.composite = None;
        if let Some(stamp) = submitted {
            resources.last_sample = sample.map(|sample| (stamp, sample));
            resources.history_write ^= 1;
        }
        resources.last_sample.is_some()
    }
}

struct FogTargets {
    world: WorldId,
    camera: Entity,
    dimensions: [u32; 3],
    uniform: wgpu::Buffer,
    volumes: wgpu::Buffer,
    medium: wgpu::TextureView,
    // The command buffer holds its bindings through completion. Retiring this view drops both
    // history volumes instead of holding them in the general-purpose idle texture pool.
    history: [wgpu::TextureView; 2],
    history_write: usize,
    inject: wgpu::BindGroup,
    light: Groups<1>,
    integrate: Groups<4>,
    apply: Groups<2>,
    composite: Option<wgpu::BindGroup>,
    last_sample: Option<(RenderPresentationStamp, HistorySample)>,
    pending_sample: Option<HistorySample>,
}

impl FogTargets {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        pipelines: &FogPipelines,
        fog: &FogView,
        view: &RenderFeature3dView<'_>,
        world: WorldId,
    ) -> Self {
        let dimensions = fog.settings.grid_dimensions.0;
        let [width, height, slices] = dimensions;
        let uniform = uniform_buffer::<FogParameters>(gpu, "froxel parameters");
        let volumes = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_froxel_local_volumes"),
            size: (MAX_FOG_VOLUMES * size_of::<GpuFogVolume>()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let medium = make_volume(gpu, "froxel media", width, height, 2 * slices);
        let history =
            std::array::from_fn(|_| make_volume(gpu, "froxel history", width, height, slices));
        let inject = make_group(
            gpu.device(),
            "froxel injection",
            &pipelines.inject_layout,
            &[
                bound_buffer(0, &uniform),
                bound_buffer(1, &volumes),
                texture_entry(2, &medium),
            ],
        );
        Self {
            world,
            camera: view.view.camera_entity,
            dimensions,
            uniform,
            volumes,
            medium,
            history,
            history_write: 0,
            inject,
            light: Groups::new(8, 3),
            integrate: Groups::new(8, 3),
            apply: Groups::new(8, 3),
            composite: None,
            last_sample: None,
            pending_sample: None,
        }
    }

    fn upload(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        bytes: &mut Vec<u8>,
        parameters: &FogParameters,
        volumes: &[GpuFogVolume],
    ) -> Result<(), WgpuRenderError> {
        let parameters = bytemuck::bytes_of(parameters);
        let volume_bytes = bytemuck::cast_slice(volumes);
        bytes.clear();
        bytes.extend_from_slice(parameters);
        bytes.extend_from_slice(volume_bytes);
        let source = gpu.upload_buffer("froxel upload", wgpu::BufferUsages::COPY_SRC, bytes)?;
        let encoder = gpu.encoder();
        let offset = parameters.len() as u64;
        encoder.copy_buffer_to_buffer(&source, 0, &self.uniform, 0, offset);
        if !volume_bytes.is_empty() {
            encoder.copy_buffer_to_buffer(
                &source,
                offset,
                &self.volumes,
                0,
                volume_bytes.len() as u64,
            );
        }
        Ok(())
    }
}

struct FogPipelines {
    inject_layout: wgpu::BindGroupLayout,
    light_layout: wgpu::BindGroupLayout,
    integrate_layout: wgpu::BindGroupLayout,
    apply: [(wgpu::BindGroupLayout, wgpu::PipelineLayout); 2],
    composite_shader: wgpu::ShaderModule,
    inject: wgpu::ComputePipeline,
    light: wgpu::RenderPipeline,
    integrate: wgpu::ComputePipeline,
    composites: HashMap<PipelineKey, wgpu::RenderPipeline>,
    linear: wgpu::Sampler,
    white: wgpu::TextureView,
}

struct FogLayoutEntries {
    inject: [wgpu::BindGroupLayoutEntry; 3],
    light: [wgpu::BindGroupLayoutEntry; 4],
    integrate: [wgpu::BindGroupLayoutEntry; 6],
}

fn fog_layout_entries() -> FogLayoutEntries {
    use wgpu::{
        BufferBindingType, SamplerBindingType,
        TextureViewDimension::{D2, D3},
    };
    let uniform = |visibility| wgpu::BindGroupLayoutEntry {
        visibility,
        ..buffer_layout(0, BufferBindingType::Uniform)
    };
    let storage = |binding| wgpu::BindGroupLayoutEntry {
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: FORMAT,
            view_dimension: D3,
        },
        ..storage_image_layout(binding)
    };
    let sample = |binding, stage, dimension| texture_layout(binding, stage, FILTERABLE, dimension);
    let linear = |stage| sampler_layout(3, stage, SamplerBindingType::Filtering);
    FogLayoutEntries {
        inject: [
            uniform(COMPUTE),
            wgpu::BindGroupLayoutEntry {
                visibility: COMPUTE,
                ..buffer_layout(1, BufferBindingType::Storage { read_only: true })
            },
            storage(2),
        ],
        light: [
            uniform(FRAGMENT),
            sample(1, FRAGMENT, D3),
            sample(2, FRAGMENT, D2),
            linear(FRAGMENT),
        ],
        integrate: [
            uniform(COMPUTE),
            sample(1, COMPUTE, D2),
            sample(2, COMPUTE, D3),
            linear(COMPUTE),
            storage(4),
            storage(5),
        ],
    }
}

fn composite_entries(multisampled: bool) -> [wgpu::BindGroupLayoutEntry; 3] {
    use wgpu::{
        BufferBindingType, TextureSampleType,
        TextureViewDimension::{D2, D3},
    };
    let uniform = |visibility| wgpu::BindGroupLayoutEntry {
        visibility,
        ..buffer_layout(0, BufferBindingType::Uniform)
    };
    [
        uniform(FRAGMENT),
        wgpu::BindGroupLayoutEntry {
            ty: wgpu::BindingType::Texture {
                sample_type: TextureSampleType::Depth,
                view_dimension: D2,
                multisampled,
            },
            ..texture_layout(1, FRAGMENT, TextureSampleType::Depth, D2)
        },
        wgpu::BindGroupLayoutEntry {
            visibility: FRAGMENT,
            ty: wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::ReadOnly,
                format: FORMAT,
                view_dimension: D3,
            },
            ..storage_image_layout(2)
        },
    ]
}

#[cfg(test)]
#[test]
fn webgpu_core_froxel_layouts() {
    use nara_render_3d::assert_webgpu_core_layout as check;
    let entries = fog_layout_entries();
    check("Froxel inject", &[&entries.inject]);
    check(
        "Froxel light",
        &[
            &nara_render_3d::scene_lighting_layout_entries(),
            &entries.light,
        ],
    );
    check("Froxel integrate", &[&entries.integrate]);
    for multisampled in [false, true] {
        check("Froxel composite", &[&composite_entries(multisampled)]);
    }
}

impl FogPipelines {
    fn new(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        lighting: &wgpu::BindGroupLayout,
        white: wgpu::TextureView,
    ) -> Self {
        let layout = |label, entries: &[_]| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(label),
                entries,
            })
        };
        let entries = fog_layout_entries();
        let inject_layout = layout("froxel injection", &entries.inject);
        let light_layout = layout("froxel lighting", &entries.light);
        let integrate_layout = layout("froxel integration", &entries.integrate);
        let pipeline_layout = |label, bind_group_layouts: &[Option<&wgpu::BindGroupLayout>]| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts,
                immediate_size: 0,
            })
        };
        let compute = |label, source, bindings| {
            let shader = shader_module(device, label, source);
            let layout = pipeline_layout(label, &[Some(bindings)]);
            compute_pipeline(device, cache, &shader, Some(&layout), "cs_main")
        };
        let inject = compute("froxel injection", FROXEL_INJECT(), &inject_layout);
        let integrate = compute(
            "froxel integration",
            FROXEL_TEMPORAL_INTEGRATE(),
            &integrate_layout,
        );
        let light_shader = shader_module(device, "froxel lighting", FROXEL_LIGHT());
        let light = nara_render_core::gpu::GpuContext::create_render_pipeline(
            device,
            &wgpu::RenderPipelineDescriptor {
                label: Some("froxel lighting"),
                layout: Some(&pipeline_layout(
                    "froxel lighting",
                    &[Some(lighting), Some(&light_layout)],
                )),
                vertex: wgpu::VertexState {
                    module: &light_shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &light_shader,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: FORMAT,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache,
            },
        );
        let apply = [false, true].map(|multisampled| {
            let group = layout("froxel composite", &composite_entries(multisampled));
            let pipeline = pipeline_layout("froxel composite", &[Some(&group)]);
            (group, pipeline)
        });
        let linear = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_froxel_trilinear_clamp"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            inject_layout,
            light_layout,
            integrate_layout,
            apply,
            composite_shader: shader_module(device, "froxel composite", FROXEL_APPLY()),
            inject,
            light,
            integrate,
            composites: HashMap::new(),
            linear,
            white,
        }
    }
}

#[derive(Clone)]
struct TextureBinding {
    view: wgpu::TextureView,
    residency: Option<GpuAllocationId>,
}

impl TextureBinding {
    fn new(view: &wgpu::TextureView, residency: Option<GpuAllocationId>) -> Self {
        Self {
            view: view.clone(),
            residency,
        }
    }
}
type Groups<const N: usize> = ResidencyBindGroupCache<[wgpu::TextureView; N]>;
fn cached_group<const N: usize>(
    cache: &mut Groups<N>,
    textures: [TextureBinding; N],
    create: impl FnOnce(&[TextureBinding; N]) -> wgpu::BindGroup,
) -> wgpu::BindGroup {
    cache.optional(
        textures.each_ref().map(|t| t.view.clone()),
        textures.each_ref().map(|t| t.residency),
        || create(&textures),
    )
}
fn volume_descriptor(width: u32, height: u32, slices: u32) -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: slices,
        },
        format: FORMAT,
        usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
        dimension: wgpu::TextureDimension::D3,
        view_dimension: Some(wgpu::TextureViewDimension::D3),
        view_aspect: wgpu::TextureAspect::All,
        sample_count: 1,
        mip_level_count: 1,
    }
}

fn make_volume(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &str,
    width: u32,
    height: u32,
    slices: u32,
) -> wgpu::TextureView {
    let descriptor = volume_descriptor(width, height, slices);
    gpu.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: descriptor.size,
        mip_level_count: descriptor.mip_level_count,
        sample_count: descriptor.sample_count,
        dimension: descriptor.dimension,
        format: descriptor.format,
        usage: descriptor.usage,
        view_formats: &[],
    })
    .create_view(&Default::default())
}

fn atlas_columns(width: u32, slices: u32) -> u32 {
    // With the volume texel budget this also bounds the atlas height below 2048.
    (1024 / width).min(slices)
}

fn make_group(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::BindGroupLayout,
    entries: &[wgpu::BindGroupEntry<'_>],
) -> wgpu::BindGroup {
    nara_render_core::gpu::GpuContext::create_bind_group(
        device,
        &wgpu::BindGroupDescriptor {
            label: Some(label),
            layout,
            entries,
        },
    )
}

fn bound_buffer(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

fn dispatch(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &'static str,
    pipeline: &wgpu::ComputePipeline,
    group: &wgpu::BindGroup,
    count: [u32; 3],
) {
    let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
        label: Some(label),
        timestamp_writes: None,
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, group, &[]);
    pass.dispatch_workgroups(count[0], count[1], count[2]);
}
