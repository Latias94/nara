use std::{collections::HashMap, sync::Weak};

use bytemuck::{Pod, Zeroable};
use nara_core::{Vec3, Vec4};
use nara_ecs::{Entity, World, bevy_ecs::world::WorldId};
use nara_render_3d::{
    CLOUD_SHADOW_LABEL, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView,
};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderTarget, RenderViewId,
    gpu::{PooledTextureDescriptor, WgpuRenderError},
};
use nara_render_data::RenderLayers;

use super::{
    MAX_FOG_VOLUMES, VolumetricFog3d,
    extraction::{FogExtraction, FogView, GpuFogVolume},
    tint,
};
use crate::{
    gpu::{
        PipelineKey, VolumeView, buffer_layout, compute_pipeline, rebase_previous_raster_clip,
        sampler_entry, sampler_layout, shader_module, storage_image_layout, texture_entry,
        texture_layout, uniform_buffer,
    },
    shader::builtin::{FROXEL_APPLY, FROXEL_INJECT, FROXEL_LIGHT, FROXEL_TEMPORAL_INTEGRATE},
};

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const HISTORY_SLOT: &str = "world3d.froxel_scattering";
const COMPUTE: wgpu::ShaderStages = wgpu::ShaderStages::COMPUTE;
const FRAGMENT: wgpu::ShaderStages = wgpu::ShaderStages::FRAGMENT;
const FILTERABLE: wgpu::TextureSampleType = wgpu::TextureSampleType::Float { filterable: true };
const MAX_IDLE_TARGET_CAPTURES: u32 = 16;

type ViewKey = (RenderViewId, RenderTarget);

/// Height fog and local media lit through the stock 3D view's lights and shadows.
#[derive(Default)]
pub struct VolumetricFogFeature3d {
    extraction: FogExtraction,
    gpu: Option<FogGpu>,
    world: Option<WorldId>,
}

impl RenderFeature3d for VolumetricFogFeature3d {
    fn extract(&mut self, world: &World, frame: &RenderFramePacket) {
        self.extraction.capture(world, frame);
        if let Some(gpu) = &mut self.gpu {
            if self.world == Some(world.id()) {
                let target = frame.temporal_target();
                gpu.views.retain(|&(id, owner), entry| {
                    if target == owner {
                        entry.idle = 0;
                        return self.extraction.views.contains_key(&id);
                    }
                    // Other destinations may be prepared separately. Drop migrated and
                    // despawned cameras immediately, and age out unused destinations.
                    entry.idle += 1;
                    entry.idle <= MAX_IDLE_TARGET_CAPTURES
                        && world.get_entity(entry.camera).is_ok()
                        && !frame.views().iter().any(|view| view.id == id)
                });
            } else {
                gpu.views.clear();
            }
        }
        self.world = Some(world.id());
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.extraction.views.contains_key(&view.id)
    }

    fn needs_opaque_depth(&self) -> bool {
        true
    }

    fn needs_scene_lighting(&self) -> bool {
        true
    }

    fn needs_shadow_cascades(&self) -> bool {
        true
    }

    fn shared_texture_inputs(&self) -> &'static [&'static str] {
        &[CLOUD_SHADOW_LABEL]
    }

    fn scratch_texture(&self, view: &ExtractedView) -> Option<PooledTextureDescriptor> {
        let [width, height, slices] = self
            .extraction
            .views
            .get(&view.id)?
            .settings
            .grid_dimensions;
        let columns = atlas_columns(width, slices);
        let extent = Extent2d::new(width * columns, height * slices.div_ceil(columns))?;
        Some(PooledTextureDescriptor::target(extent, FORMAT))
    }

    fn prepare(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let fog =
            self.extraction
                .views
                .get(&view.view.id)
                .ok_or(WgpuRenderError::InvalidTarget(
                    "missing extracted froxel fog view",
                ))?;
        let (Some(depth), Some(lights), Some(atlas), Some(lighting_layout)) = (
            view.opaque_depth,
            view.scene_lighting_group,
            gpu.scratch_texture(),
            gpu.scene_lighting_layout().cloned(),
        ) else {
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
        let key = (view.view.id, view.temporal.target);
        let [width, height, slices] = fog.settings.grid_dimensions;
        let resources = views
            .entry(key)
            .or_insert_with(|| FogTargets::new(gpu, pipelines, fog, view));
        if resources.dimensions != fog.settings.grid_dimensions
            || resources.camera != view.view.camera_entity
        {
            *resources = FogTargets::new(gpu, pipelines, fog, view);
        }

        let cloud = view.shared_texture(CLOUD_SHADOW_LABEL);
        let atlas = TextureBinding::new(atlas, gpu.scratch_residency());
        let history = gpu.acquire_persistent_texture(
            view.view.id,
            HISTORY_SLOT,
            volume_descriptor(width, height, slices),
            view.temporal.history_reset,
        )?;
        let previous = resources.last_sample.filter(|sample| {
            history.history_valid
                && !view.temporal.history_reset
                && sample.sequence.checked_add(1) == Some(view.temporal.submission_sequence)
                && sample.settings == fog.settings
                && sample.layers == fog.layers
        });
        // The shader skips the previous read when history is absent. Bind a sampled volume
        // distinct from both write destinations to keep WebGPU's usage scope valid.
        let previous_texture = TextureBinding::new(
            history.prev.unwrap_or(&resources.medium),
            history.prev_residency,
        );
        let current_texture = TextureBinding::new(history.current, Some(history.current_residency));
        let parameters = FogParameters::new(view, fog, previous, cloud.is_some())?;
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
            [atlas.clone(), previous_texture, current_texture],
            |[atlas, previous, current]| {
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
                        texture_entry(5, &resources.integrated),
                    ],
                )
            },
        );
        let depth = TextureBinding::new(depth, view.opaque_depth_residency.clone());
        resources.composite = Some(cached_group(&mut resources.apply, [depth], |[depth]| {
            make_group(
                device,
                "froxel composite",
                &pipelines.apply_layout,
                &[
                    bound_buffer(0, &resources.uniform),
                    texture_entry(1, &depth.view),
                    texture_entry(2, &resources.integrated),
                    sampler_entry(3, &pipelines.linear),
                ],
            )
        }));
        pipelines.prepare_composite(device, view.into());

        dispatch(
            gpu,
            &pipelines.inject,
            &resources.inject,
            [width.div_ceil(4), height.div_ceil(4), slices.div_ceil(4)],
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
            &pipelines.integrate,
            &integrate,
            [width.div_ceil(8), height.div_ceil(8), 1],
        );
        gpu.record_draw_calls(2);
        resources.last_sample = Some(HistorySample {
            settings: fog.settings,
            layers: fog.layers,
            sequence: view.temporal.submission_sequence,
            jitter: parameters.temporal[0],
        });
        Ok(())
    }

    fn record(
        &mut self,
        view: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let key = (view.view.id, view.temporal.target);
        let (pipeline, group) = self
            .gpu
            .as_ref()
            .and_then(|gpu| {
                Some((
                    gpu.pipelines.composites.get(&view.into())?,
                    gpu.views.get(&key)?.composite.as_ref()?,
                ))
            })
            .ok_or(WgpuRenderError::InvalidTarget(
                "froxel fog was not prepared",
            ))?;
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, group, &[]);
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
        has_cloud_texture: bool,
    ) -> Result<Self, WgpuRenderError> {
        let settings = fog.settings;
        let [width, height, slices] = settings.grid_dimensions;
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
        let origin_delta = origin.as_dvec3() - view.temporal.prev_origin.as_dvec3();
        let relative_to_prev_clip =
            rebase_previous_raster_clip(previous_clip, origin, view.temporal.prev_origin);
        let viewport = view.viewport;
        let projection = view.cloud_shadow.filter(|_| has_cloud_texture);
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
            distance: [
                settings.near_plane,
                settings.max_distance,
                settings.depth_distribution,
                (settings.max_distance / settings.near_plane).ln(),
            ],
            density: [
                settings.base_density,
                settings.height_falloff,
                settings.base_height - origin.y,
                settings.extinction_scale,
            ],
            albedo_phase: settings.albedo.extend(settings.anisotropy).to_array(),
            ambient_sky: settings
                .ambient_inscatter
                .extend(settings.sky_coupling)
                .to_array(),
            sky_horizon: tint(view.lighting.sky_horizon, Vec3::ZERO)
                .extend(0.0)
                .to_array(),
            sky_zenith: tint(view.lighting.sky_zenith, Vec3::ZERO)
                .extend(0.0)
                .to_array(),
            emissive: settings.emissive_color.extend(0.0).to_array(),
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
    views: HashMap<ViewKey, FogTargets>,
    upload: Vec<u8>,
}

impl FogGpu {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        lighting: &wgpu::BindGroupLayout,
    ) -> Result<Self, WgpuRenderError> {
        Ok(Self {
            pipelines: FogPipelines::new(gpu.device(), lighting, gpu.white_image()?),
            views: HashMap::new(),
            upload: Vec::new(),
        })
    }
}

struct FogTargets {
    camera: Entity,
    idle: u32,
    dimensions: [u32; 3],
    uniform: wgpu::Buffer,
    volumes: wgpu::Buffer,
    medium: wgpu::TextureView,
    integrated: wgpu::TextureView,
    inject: wgpu::BindGroup,
    light: Vec<CachedGroup<1>>,
    integrate: Vec<CachedGroup<3>>,
    apply: Vec<CachedGroup<1>>,
    composite: Option<wgpu::BindGroup>,
    last_sample: Option<HistorySample>,
}

impl FogTargets {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        pipelines: &FogPipelines,
        fog: &FogView,
        view: &RenderFeature3dView<'_>,
    ) -> Self {
        let dimensions = fog.settings.grid_dimensions;
        let [width, height, slices] = dimensions;
        let uniform = uniform_buffer::<FogParameters>(gpu, "froxel parameters");
        let volumes = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("froxel local volumes"),
            size: (MAX_FOG_VOLUMES * size_of::<GpuFogVolume>()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let medium = make_volume(gpu, "froxel media", width, height, 2 * slices);
        let integrated = make_volume(gpu, "froxel integrated scattering", width, height, slices);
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
            camera: view.view.camera_entity,
            idle: 0,
            dimensions,
            uniform,
            volumes,
            medium,
            integrated,
            inject,
            light: Vec::new(),
            integrate: Vec::new(),
            apply: Vec::new(),
            composite: None,
            last_sample: None,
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
    apply_layout: wgpu::BindGroupLayout,
    composite_layout: wgpu::PipelineLayout,
    composite_shader: wgpu::ShaderModule,
    inject: wgpu::ComputePipeline,
    light: wgpu::RenderPipeline,
    integrate: wgpu::ComputePipeline,
    composites: HashMap<PipelineKey, wgpu::RenderPipeline>,
    linear: wgpu::Sampler,
    white: wgpu::TextureView,
}

impl FogPipelines {
    fn new(
        device: &wgpu::Device,
        lighting: &wgpu::BindGroupLayout,
        white: wgpu::TextureView,
    ) -> Self {
        use wgpu::{
            BufferBindingType, SamplerBindingType, TextureSampleType,
            TextureViewDimension::{D2, D3},
        };

        let layout = |label, entries: &[_]| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(label),
                entries,
            })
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
        let sample =
            |binding, stage, dimension| texture_layout(binding, stage, FILTERABLE, dimension);
        let linear = |stage| sampler_layout(3, stage, SamplerBindingType::Filtering);
        let inject_layout = layout(
            "froxel injection",
            &[
                uniform(COMPUTE),
                wgpu::BindGroupLayoutEntry {
                    visibility: COMPUTE,
                    ..buffer_layout(1, BufferBindingType::Storage { read_only: true })
                },
                storage(2),
            ],
        );
        let light_layout = layout(
            "froxel lighting",
            &[
                uniform(FRAGMENT),
                sample(1, FRAGMENT, D3),
                sample(2, FRAGMENT, D2),
                linear(FRAGMENT),
            ],
        );
        let integrate_layout = layout(
            "froxel integration",
            &[
                uniform(COMPUTE),
                sample(1, COMPUTE, D2),
                sample(2, COMPUTE, D3),
                linear(COMPUTE),
                storage(4),
                storage(5),
            ],
        );
        let apply_layout = layout(
            "froxel composite",
            &[
                uniform(FRAGMENT),
                texture_layout(1, FRAGMENT, TextureSampleType::Depth, D2),
                sample(2, FRAGMENT, D3),
                linear(FRAGMENT),
            ],
        );

        let pipeline_layout = |label, bind_group_layouts: &[_]| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts,
                immediate_size: 0,
            })
        };
        let compute = |label, source, bindings| {
            let shader = shader_module(device, label, source);
            let layout = pipeline_layout(label, &[Some(bindings)]);
            compute_pipeline(device, &shader, Some(&layout), "cs_main")
        };
        let inject = compute("froxel injection", FROXEL_INJECT, &inject_layout);
        let integrate = compute(
            "froxel integration",
            FROXEL_TEMPORAL_INTEGRATE,
            &integrate_layout,
        );
        let light_shader = shader_module(device, "froxel lighting", FROXEL_LIGHT);
        let light = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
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
            cache: None,
        });
        let composite_layout = pipeline_layout("froxel composite", &[Some(&apply_layout)]);
        let composite_shader = shader_module(device, "froxel composite", FROXEL_APPLY);
        let linear = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("froxel trilinear clamp"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            inject_layout,
            light_layout,
            integrate_layout,
            apply_layout,
            composite_layout,
            composite_shader,
            inject,
            light,
            integrate,
            composites: HashMap::new(),
            linear,
            white,
        }
    }

    fn prepare_composite(&mut self, device: &wgpu::Device, key: PipelineKey) {
        self.composites.entry(key).or_insert_with(|| {
            key.create(
                device,
                "froxel composite",
                &self.composite_shader,
                &self.composite_layout,
                Some(wgpu::BlendState {
                    color: wgpu::BlendComponent {
                        src_factor: wgpu::BlendFactor::One,
                        dst_factor: wgpu::BlendFactor::SrcAlpha,
                        operation: wgpu::BlendOperation::Add,
                    },
                    // Alpha carries transmittance for RGB blending. Preserve target coverage.
                    alpha: wgpu::BlendComponent {
                        src_factor: wgpu::BlendFactor::Zero,
                        dst_factor: wgpu::BlendFactor::One,
                        operation: wgpu::BlendOperation::Add,
                    },
                }),
            )
        });
    }
}

#[derive(Clone)]
struct TextureBinding {
    view: wgpu::TextureView,
    residency: Option<Weak<()>>,
}

impl TextureBinding {
    fn new(view: &wgpu::TextureView, residency: Option<Weak<()>>) -> Self {
        Self {
            view: view.clone(),
            residency,
        }
    }

    fn matches(&self, other: &Self) -> bool {
        self.view == other.view
            && match (&self.residency, &other.residency) {
                (Some(a), Some(b)) => a.ptr_eq(b),
                (None, None) => true,
                _ => false,
            }
    }
}

struct CachedGroup<const N: usize> {
    textures: [TextureBinding; N],
    group: wgpu::BindGroup,
}

fn cached_group<const N: usize>(
    cache: &mut Vec<CachedGroup<N>>,
    textures: [TextureBinding; N],
    create: impl FnOnce(&[TextureBinding; N]) -> wgpu::BindGroup,
) -> wgpu::BindGroup {
    cache.retain(|entry| {
        entry.textures.iter().all(|texture| {
            texture
                .residency
                .as_ref()
                .is_none_or(|token| token.strong_count() > 0)
        })
    });
    if let Some(entry) = cache.iter().find(|entry| {
        entry
            .textures
            .iter()
            .zip(&textures)
            .all(|(a, b)| a.matches(b))
    }) {
        return entry.group.clone();
    }
    let group = create(&textures);
    if cache.len() == 8 {
        cache.remove(0);
    }
    cache.push(CachedGroup {
        textures,
        group: group.clone(),
    });
    group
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
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(label),
        layout,
        entries,
    })
}

fn bound_buffer(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

fn dispatch(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    pipeline: &wgpu::ComputePipeline,
    group: &wgpu::BindGroup,
    count: [u32; 3],
) {
    let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, group, &[]);
    pass.dispatch_workgroups(count[0], count[1], count[2]);
}
