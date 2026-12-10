use std::{
    collections::{HashMap, VecDeque},
    sync::Weak,
};

use crate::shader::builtin::{FFT_OCEAN_3D, WATER_3D};
use bytemuck::{Pod, Zeroable};
use nara_asset::Handle;
use nara_core::{Affine3A, Mat3, Mat4, Vec2, Vec3};
use nara_ecs::{
    ChildOf, Component, Entity, Resource, World,
    bevy_ecs::{entity::EntityHashSet, world::WorldId},
};
use nara_render_3d::{RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderFrameSourceGeneration, RenderImage2d,
    RenderTarget, RenderViewId,
    gpu::{GpuContext, GpuWorkStatus, PooledTextureDescriptor, WgpuImageOutput, WgpuRenderError},
};
use nara_render_data::RenderLayers;
use nara_scene::{WorldOriginOffset3d, spatial::Transform3d};

use crate::gpu::{
    GpuInitialization, PipelineKey, Surface, SurfaceExtraction, ViewUniform, WorldLighting,
    buffer_layout, compute_pipeline, finite, grid_cell, hdr_storage_image, immutable_buffer,
    padded_mat3, rgb, sampler_entry, sampler_layout, shader_module, texture_entry, texture_layout,
    uniform_buffer, uniform_entry, water_elapsed,
};
use crate::interactors::{
    GpuWorldInteractor3d, MAX_WORLD_INTERACTORS, WorldInteractorSample, WorldInteractorSelection,
    select_layered_interactors, world_interactor_samples,
};

use nara_render_data::world3d::{CASCADE_COUNT, Gerstner, horizontal, ocean_time, wave_speed};
pub use nara_render_data::{OceanSpectrumConfig, Water3d, WaterSurfaceSample, WaterWaveModel};

/// Runtime binding to a mirrored camera's submitted image target.
#[derive(Clone, Copy, Debug, Component)]
#[require(Water3d)]
pub struct WaterPlanarReflection(pub Handle<RenderImage2d>);

#[derive(Clone)]
struct PlanarReflection {
    device: wgpu::Device,
    output: WgpuImageOutput,
    exposure: f32,
}

/// Leases for planar reflection targets rendered by a mirrored camera on the same renderer.
/// Publish its submitted output before rendering the water destination. When a target is missing
/// or its device is retired, the feature uses the camera environment and local reflection probes.
#[derive(Default, Resource)]
pub struct WaterPlanarReflections(HashMap<Handle<RenderImage2d>, PlanarReflection>);

impl WaterPlanarReflections {
    pub fn publish(
        &mut self,
        image: Handle<RenderImage2d>,
        output: WgpuImageOutput,
        gpu: &GpuContext,
    ) -> Result<(), WgpuRenderError> {
        self.publish_with_exposure(image, output, gpu, 1.0)
    }

    /// Publishes an image and the producer's linear brightness multiplier (`2^EV`). Use an
    /// image target with post-processing disabled to preserve exposure-scaled scene radiance.
    /// Invalid multipliers fall back to unit exposure.
    pub fn publish_with_exposure(
        &mut self,
        image: Handle<RenderImage2d>,
        output: WgpuImageOutput,
        gpu: &GpuContext,
        producer_exposure: f32,
    ) -> Result<(), WgpuRenderError> {
        if output
            .producer()
            .is_none_or(|producer| producer.ticket().epoch != gpu.epoch())
            || !reflection_is_live(&output)
        {
            return Err(WgpuRenderError::StaleSubmission);
        }
        self.0.insert(
            image,
            PlanarReflection {
                device: gpu.device().clone(),
                output,
                exposure: if producer_exposure.is_normal() && producer_exposure > 0.0 {
                    producer_exposure
                } else {
                    1.0
                },
            },
        );
        Ok(())
    }

    pub fn remove(&mut self, image: Handle<RenderImage2d>) -> Option<WgpuImageOutput> {
        self.0.remove(&image).map(|reflection| reflection.output)
    }
}

fn reflection_is_live(output: &WgpuImageOutput) -> bool {
    output.native_view().is_some()
        && output.producer().is_some_and(|producer| {
            matches!(
                producer.status(),
                GpuWorkStatus::Pending | GpuWorkStatus::Complete
            )
        })
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct WaterUniform {
    view: ViewUniform,
    inv_view_proj: [[f32; 4]; 4],
    world_from_local: [[f32; 4]; 4],
    normal_from_local: [[f32; 4]; 3],
    world_normal_to_view: [[f32; 4]; 3],
    viewport: [f32; 4],
    scene_bounds: [f32; 4],
    attachment: [f32; 4],
    geometry: [f32; 4],
    relative_from_local: [[f32; 4]; 4],
    raster_relative_clip: [[f32; 4]; 4],
    phase: [f32; 4],
    band_phase: [[f32; 4]; 3],
    ring_anchors: [[f32; 4]; CLIPMAP_RINGS as usize],
    shore_phase: [f32; 4],
    caustic_phase: [f32; 4],
    detail_phase: [f32; 4],
    shallow: [f32; 4],
    deep: [f32; 4],
    absorption: [f32; 4],
    foam: [f32; 4],
    optical: [f32; 4],
    subsurface: [f32; 4],
    ocean: [f32; 4],
    wave: [f32; 4],
    clipmap: [f32; 4],
    foam_region: [f32; 4],
    control: [u32; 4],
    reflection: [f32; 4],
}

const WATER_LABEL: &str = "nara_water3d";
const CLIPMAP_RINGS: u32 = 10;
const CLIPMAP_DIAMETER: f32 = 16.0;
const FOAM_LABEL: &str = "nara.world3d.water.foam";
const FOAM_SIZE: u32 = 256;
const FOAM_REACH: f32 = 128.0;
// `kelvin_wake` discards samples beyond sqrt(14500) metres from the hull.
const WAKE_MARGIN: f32 = 121.0;
const WAKE_BYTES: usize = MAX_WORLD_INTERACTORS * size_of::<GpuWorldInteractor3d>();
const OCEAN_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const ARRAY_VIEW: wgpu::TextureViewDimension = wgpu::TextureViewDimension::D2Array;
const FILTERED: wgpu::TextureSampleType = wgpu::TextureSampleType::Float { filterable: true };
const OCEAN_TEXTURE_USAGE: wgpu::TextureUsages =
    wgpu::TextureUsages::STORAGE_BINDING.union(wgpu::TextureUsages::TEXTURE_BINDING);

fn ocean_array(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &str,
    resolution: u32,
    usage: wgpu::TextureUsages,
) -> wgpu::TextureView {
    gpu.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: resolution,
            height: resolution,
            depth_or_array_layers: CASCADE_COUNT,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: OCEAN_FORMAT,
        usage: usage | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
    .create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(ARRAY_VIEW),
        ..Default::default()
    })
}

fn array_storage_layout(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: OCEAN_FORMAT,
            view_dimension: ARRAY_VIEW,
        },
        count: None,
    }
}

fn storage_entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

fn dynamic_buffer_layout(
    binding: u32,
    visibility: wgpu::ShaderStages,
    ty: wgpu::BufferBindingType,
    bytes: usize,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: true,
            min_binding_size: wgpu::BufferSize::new(bytes as u64),
        },
        count: None,
    }
}

fn wake_layout(binding: u32, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    dynamic_buffer_layout(
        binding,
        visibility,
        wgpu::BufferBindingType::Storage { read_only: true },
        WAKE_BYTES,
    )
}

fn wake_entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer,
            offset: 0,
            size: wgpu::BufferSize::new(WAKE_BYTES as u64),
        }),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GridKey {
    resolution: u32,
    clipmap: bool,
}

impl GridKey {
    fn new(water: Water3d) -> Self {
        Self {
            resolution: if water.infinite_ocean {
                crate::clipmap::ring_resolution(water.subdivisions)
            } else {
                water.subdivisions.clamp(2, 256)
            },
            clipmap: water.infinite_ocean,
        }
    }
}

struct WaterGrid {
    indices: wgpu::Buffer,
    count: u32,
    ring_start: u32,
}

impl WaterGrid {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        key: GridKey,
    ) -> Result<Self, WgpuRenderError> {
        let n = key.resolution;
        let hole = n / 4..n * 3 / 4;
        let mut indices = Vec::with_capacity((6 * n * n) as usize);
        if key.clipmap {
            for z in hole.clone() {
                for x in hole.clone() {
                    indices.extend(grid_cell(x, z, n + 1));
                }
            }
        }
        let ring_start = indices.len() as u32;
        for z in 0..n {
            for x in 0..n {
                if !key.clipmap || !(hole.contains(&x) && hole.contains(&z)) {
                    indices.extend(grid_cell(x, z, n + 1));
                }
            }
        }
        Ok(Self {
            indices: immutable_buffer(
                gpu,
                "nara_water3d_indices",
                wgpu::BufferUsages::INDEX,
                bytemuck::cast_slice(&indices),
            )?,
            count: indices.len() as u32,
            ring_start,
        })
    }
}

struct WaterGpu {
    surface_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    pipelines: HashMap<PipelineKey, wgpu::RenderPipeline>,
    lighting: WorldLighting,
    parameters: Option<wgpu::Buffer>,
    bindings: VecDeque<WaterBindings>,
    sampler: wgpu::Sampler,
    ocean_sampler: wgpu::Sampler,
    flat_ocean: wgpu::TextureView,
    grids: HashMap<GridKey, WaterGrid>,
    ocean_compute: Option<OceanCompute>,
    oceans: HashMap<Entity, OceanMaps>,
    recycled_ocean: Option<RecycledOcean>,
    foam: FoamCompute,
    foam_frames: Vec<FoamFrame>,
}

impl WaterGpu {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        scene_lighting: &wgpu::BindGroupLayout,
    ) -> Self {
        let device = gpu.device();
        let fragment = wgpu::ShaderStages::FRAGMENT;
        let both = wgpu::ShaderStages::VERTEX_FRAGMENT;
        let texture =
            |binding, stage, ty| texture_layout(binding, stage, ty, wgpu::TextureViewDimension::D2);
        let lighting = WorldLighting::new(device);
        let surface_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(WATER_LABEL),
            entries: &[
                dynamic_buffer_layout(
                    0,
                    both,
                    wgpu::BufferBindingType::Uniform,
                    size_of::<WaterUniform>(),
                ),
                texture(
                    1,
                    fragment,
                    wgpu::TextureSampleType::Float { filterable: false },
                ),
                texture(2, fragment, wgpu::TextureSampleType::Depth),
                texture(3, fragment, FILTERED),
                sampler_layout(4, fragment, wgpu::SamplerBindingType::Filtering),
                texture_layout(5, both, FILTERED, ARRAY_VIEW),
                texture_layout(6, fragment, FILTERED, ARRAY_VIEW),
                sampler_layout(7, both, wgpu::SamplerBindingType::Filtering),
                texture_layout(8, fragment, FILTERED, ARRAY_VIEW),
                wake_layout(9, both),
            ],
        });
        // The three layouts expose 14 sampled textures, six samplers and six storage buffers
        // to the fragment stage, within WebGPU's default limits.
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(WATER_LABEL),
            bind_group_layouts: &[
                Some(&surface_layout),
                Some(&lighting.layout),
                Some(scene_lighting),
            ],
            immediate_size: 0,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_water3d_clamp"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let ocean_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_ocean_repeat"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            surface_layout,
            pipeline_layout,
            shader: shader_module(device, WATER_LABEL, WATER_3D),
            pipelines: HashMap::new(),
            lighting,
            parameters: None,
            bindings: VecDeque::new(),
            sampler,
            ocean_sampler,
            flat_ocean: hdr_storage_image(
                gpu,
                "nara_water3d_fallback",
                Extent2d {
                    width: 1,
                    height: 1,
                },
                wgpu::TextureUsages::empty(),
            )
            .texture()
            .create_view(&wgpu::TextureViewDescriptor {
                dimension: Some(ARRAY_VIEW),
                ..Default::default()
            }),
            grids: HashMap::new(),
            ocean_compute: None,
            oceans: HashMap::new(),
            recycled_ocean: None,
            foam: FoamCompute::new(device),
            foam_frames: Vec::new(),
        }
    }

    fn pipeline(
        &mut self,
        device: &wgpu::Device,
        view: &RenderFeature3dView<'_>,
    ) -> wgpu::RenderPipeline {
        self.pipelines
            .entry(view.into())
            .or_insert_with(|| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(WATER_LABEL),
                    layout: Some(&self.pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &self.shader,
                        entry_point: Some("vs_main"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: Default::default(),
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: view.depth_format,
                        depth_write_enabled: Some(true),
                        depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                        stencil: Default::default(),
                        bias: Default::default(),
                    }),
                    multisample: wgpu::MultisampleState {
                        count: view.sample_count,
                        ..Default::default()
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &self.shader,
                        entry_point: Some("fs_main"),
                        compilation_options: Default::default(),
                        targets: &[Some(view.color_format.into())],
                    }),
                    multiview_mask: None,
                    cache: None,
                })
            })
            .clone()
    }

    fn upload_parameters(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        bytes: &[u8],
    ) -> Result<(wgpu::Buffer, wgpu::Buffer), WgpuRenderError> {
        let size = bytes.len() as u64;
        if self
            .parameters
            .as_ref()
            .is_some_and(|buffer| buffer.size() < size)
        {
            self.parameters = None;
            self.bindings.clear();
        }
        let destination = self.parameters.get_or_insert_with(|| {
            gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_water3d_parameters"),
                size,
                usage: wgpu::BufferUsages::UNIFORM
                    | wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        // The encoder orders each view's copy before its foam dispatches and draws. Every
        // view reuses this allocation and consumes one transient upload, even with many ponds.
        let source =
            gpu.upload_buffer("nara_water3d_upload", wgpu::BufferUsages::COPY_SRC, bytes)?;
        gpu.encoder()
            .copy_buffer_to_buffer(&source, 0, destination, 0, size);
        Ok((source, destination.clone()))
    }

    fn retain_oceans(&mut self, world: &World, frame: &RenderFramePacket) {
        let uses_fft = |entity| {
            world
                .get::<Water3d>(entity)
                .is_some_and(|water| matches!(water.wave_model, WaterWaveModel::FftSpectrum(_)))
        };
        let frame = (frame.source_generation(), frame.frame_index());
        self.recycled_ocean = self.recycled_ocean.take().filter(|slot| {
            world.get::<Water3d>(slot.entity).is_some()
                && (slot.frame == frame || uses_fft(slot.entity))
        });
        let mut obsolete = self.oceans.extract_if(|entity, _| !uses_fft(*entity));
        if let Some(first) = obsolete.next() {
            self.bindings.clear();
            self.recycled_ocean = std::iter::once(first)
                .chain(obsolete)
                .filter(|(entity, _)| world.get::<Water3d>(*entity).is_some())
                .min_by_key(|(entity, _)| *entity)
                .map(|(entity, mut maps)| {
                    maps.spectrum = None;
                    maps.initialization = GpuInitialization::default();
                    RecycledOcean {
                        entity,
                        maps,
                        frame,
                    }
                });
        }
        for maps in self.oceans.values_mut() {
            maps.updated = false;
        }
    }

    fn grid(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        key: GridKey,
    ) -> Result<&WaterGrid, WgpuRenderError> {
        use std::collections::hash_map::Entry;
        Ok(match self.grids.entry(key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(WaterGrid::new(gpu, key)?),
        })
    }

    fn ocean(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        entity: Entity,
        config: OceanSpectrumConfig,
        parameters: (&wgpu::Buffer, u64),
    ) -> &OceanMaps {
        let compute = self
            .ocean_compute
            .get_or_insert_with(|| OceanCompute::new(gpu.device()));
        if self
            .oceans
            .get(&entity)
            .is_some_and(|maps| maps.resolution != config.resolution)
        {
            self.oceans.remove(&entity);
            self.bindings.clear();
        }
        let maps = self.oceans.entry(entity).or_insert_with(|| {
            if self
                .recycled_ocean
                .as_ref()
                .is_some_and(|slot| slot.entity == entity)
                && let Some(RecycledOcean { mut maps, .. }) = self.recycled_ocean.take()
                && maps.resolution == config.resolution
            {
                maps.updated = false;
                return maps;
            }
            OceanMaps::new(gpu, compute, config.resolution)
        });
        if !maps.updated {
            maps.update(gpu, compute, config, parameters);
            maps.updated = true;
        }
        maps
    }

    fn foam_targets(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        (view, view_mask): (RenderViewId, RenderLayers),
        pending: &mut [PendingWater],
        history_reset: bool,
    ) -> Result<FoamTargets, WgpuRenderError> {
        let extent = Extent2d {
            width: FOAM_SIZE,
            height: FOAM_SIZE,
        };
        let mut descriptor = PooledTextureDescriptor::target(extent, OCEAN_FORMAT);
        descriptor.size.depth_or_array_layers = u32::try_from(pending.len())
            .map_err(|_| WgpuRenderError::Capacity("water foam layers"))?;
        descriptor.view_dimension = Some(ARRAY_VIEW);
        descriptor.usage = OCEAN_TEXTURE_USAGE | wgpu::TextureUsages::COPY_SRC;
        let pair = match gpu.acquire_persistent_texture(view, FOAM_LABEL, descriptor, history_reset)
        {
            Ok(pair) => pair,
            Err(WgpuRenderError::TargetsBusy) => {
                return Ok(FoamTargets {
                    current: self.flat_ocean.clone(),
                    previous: self.flat_ocean.clone(),
                    current_residency: Weak::new(),
                    previous_residency: None,
                    writable: false,
                });
            }
            Err(error) => return Err(error),
        };
        let targets = FoamTargets {
            current: pair.current.clone(),
            previous: pair
                .prev
                .cloned()
                .unwrap_or_else(|| self.flat_ocean.clone()),
            current_residency: pair.current_residency,
            previous_residency: pair.prev_residency,
            writable: true,
        };
        self.foam_frames
            .retain(|frame| frame.residency.strong_count() != 0);
        if pair.history_valid
            && let Some(previous) = &targets.previous_residency
            && let Some(frame) = self
                .foam_frames
                .iter()
                .find(|frame| frame.residency.ptr_eq(previous) && frame.view_mask == view_mask)
        {
            for draw in pending.iter_mut() {
                if let Some((index, tile)) = frame.tiles.iter().enumerate().find(|(_, tile)| {
                    tile.entity == draw.entity && tile.pose.matches(draw.foam_pose)
                }) {
                    draw.foam.previous_region = relative_region(tile.region, draw.anchor);
                    draw.foam.layers[1] = index as u32 + 1;
                    // Reset crest foam channel if switching between Gerstner and FFT while keeping wake trail.
                    let is_fft = (draw.foam.layers[2] & 1) != 0;
                    if is_fft && tile.is_fft {
                        draw.foam.layers[2] |= 2;
                    }
                }
            }
        }
        let frame = if let Some(index) = self
            .foam_frames
            .iter()
            .position(|frame| frame.residency.ptr_eq(&targets.current_residency))
        {
            &mut self.foam_frames[index]
        } else {
            self.foam_frames.push(FoamFrame {
                residency: targets.current_residency.clone(),
                view_mask,
                tiles: Vec::new(),
            });
            self.foam_frames.last_mut().expect("current foam frame")
        };
        // Associate coordinates with the writable lease. A rejected encoder never publishes
        // that lease as previous, so a retry cannot read this frame's uncommitted region.
        frame.view_mask = view_mask;
        frame.tiles.clear();
        frame.tiles.extend(pending.iter().map(|draw| FoamTile {
            entity: draw.entity,
            pose: draw.foam_pose,
            region: draw.absolute_foam_region,
            is_fft: (draw.foam.layers[2] & 1) != 0,
        }));
        Ok(targets)
    }
}

const OCEAN_LABEL: &str = "nara_ocean_spectrum";

struct RecycledOcean {
    entity: Entity,
    maps: OceanMaps,
    frame: (RenderFrameSourceGeneration, u64),
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct OceanUniform {
    resolution: u32,
    seed: u32,
    seconds: f32,
    choppiness: f32,
    wind_direction: [f32; 2],
    wind_speed: f32,
    amplitude_scale: f32,
    foam_threshold: f32,
    padding: [f32; 3],
    bands: [[f32; 4]; CASCADE_COUNT as usize],
}

impl OceanUniform {
    fn new(config: OceanSpectrumConfig, seconds: f32) -> Self {
        Self {
            resolution: config.resolution,
            seed: config.seed,
            seconds,
            choppiness: config.choppiness,
            wind_direction: config.wind_direction.to_array(),
            wind_speed: config.wind_speed,
            amplitude_scale: config.amplitude_scale,
            foam_threshold: config.foam_threshold,
            padding: [0.0; 3],
            bands: config.bands(),
        }
    }
}

struct OceanCompute {
    layout: wgpu::BindGroupLayout,
    init: wgpu::ComputePipeline,
    update: [wgpu::ComputePipeline; 4],
}

impl OceanCompute {
    fn new(device: &wgpu::Device) -> Self {
        let buffer = |binding, ty| wgpu::BindGroupLayoutEntry {
            visibility: wgpu::ShaderStages::COMPUTE,
            ..buffer_layout(binding, ty)
        };
        let storage = wgpu::BufferBindingType::Storage { read_only: false };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(OCEAN_LABEL),
            entries: &[
                buffer(0, wgpu::BufferBindingType::Uniform),
                buffer(1, storage),
                buffer(2, storage),
                array_storage_layout(3),
                array_storage_layout(4),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(OCEAN_LABEL),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = shader_module(device, OCEAN_LABEL, FFT_OCEAN_3D);
        let pipeline = |entry| compute_pipeline(device, &shader, Some(&pipeline_layout), entry);
        Self {
            layout,
            init: pipeline("init_h0"),
            update: [
                "evolve_spectrum",
                "ifft_rows",
                "ifft_cols",
                "pack_ocean_maps",
            ]
            .map(pipeline),
        }
    }
}

struct OceanMaps {
    resolution: u32,
    displacement: wgpu::TextureView,
    normal: wgpu::TextureView,
    uniform: wgpu::Buffer,
    bindings: wgpu::BindGroup,
    spectrum: Option<(u32, f32, f32, Vec2)>,
    initialization: GpuInitialization,
    updated: bool,
}

impl OceanMaps {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        compute: &OceanCompute,
        resolution: u32,
    ) -> Self {
        let displacement = ocean_array(
            gpu,
            "nara_ocean_displacement",
            resolution,
            OCEAN_TEXTURE_USAGE,
        );
        let normal = ocean_array(gpu, "nara_ocean_normal", resolution, OCEAN_TEXTURE_USAGE);
        let uniform = uniform_buffer::<OceanUniform>(gpu, OCEAN_LABEL);
        let mut storage = |label, stride| {
            gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: u64::from(CASCADE_COUNT * resolution * resolution) * stride,
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            })
        };
        let spectrum = storage("nara_ocean_h0", 16);
        let coefficients = storage("nara_ocean_coefficients", 32);
        let bindings = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(OCEAN_LABEL),
            layout: &compute.layout,
            entries: &[
                uniform_entry::<OceanUniform>(&uniform, 0),
                storage_entry(1, &spectrum),
                storage_entry(2, &coefficients),
                texture_entry(3, &displacement),
                texture_entry(4, &normal),
            ],
        });
        Self {
            resolution,
            displacement,
            normal,
            uniform,
            bindings,
            spectrum: None,
            initialization: GpuInitialization::default(),
            updated: false,
        }
    }

    fn update(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        compute: &OceanCompute,
        config: OceanSpectrumConfig,
        (source, offset): (&wgpu::Buffer, u64),
    ) {
        gpu.encoder().copy_buffer_to_buffer(
            source,
            offset,
            &self.uniform,
            0,
            size_of::<OceanUniform>() as u64,
        );
        let spectrum = (
            config.seed,
            config.patch_size,
            config.wind_speed,
            config.wind_direction,
        );
        if self.spectrum != Some(spectrum) {
            self.spectrum = Some(spectrum);
            self.initialization = GpuInitialization::default();
        }
        let tiles = self.resolution.div_ceil(8);
        self.initialization.run(gpu, |gpu| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_ocean_init"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&compute.init);
            pass.set_bind_group(0, &self.bindings, &[]);
            pass.dispatch_workgroups(tiles, tiles, CASCADE_COUNT);
        });
        let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(OCEAN_LABEL),
            timestamp_writes: None,
        });
        for (pipeline, (x, y)) in compute.update.iter().zip([
            (tiles, tiles),
            (self.resolution, 1),
            (self.resolution, 1),
            (tiles, tiles),
        ]) {
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &self.bindings, &[]);
            pass.dispatch_workgroups(x, y, CASCADE_COUNT);
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct FoamUniform {
    world_from_local: [[f32; 4]; 4],
    up: [f32; 4],
    region: [f32; 4],
    previous_region: [f32; 4],
    patch_inv: [f32; 4],
    band_phase: [[f32; 4]; 3],
    drift_time: [f32; 4],
    layers: [u32; 4],
}

struct FoamCompute {
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::ComputePipeline,
}

impl FoamCompute {
    fn new(device: &wgpu::Device) -> Self {
        let compute = wgpu::ShaderStages::COMPUTE;
        let image = |binding| texture_layout(binding, compute, FILTERED, ARRAY_VIEW);
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(FOAM_LABEL),
            entries: &[
                dynamic_buffer_layout(
                    5,
                    compute,
                    wgpu::BufferBindingType::Uniform,
                    size_of::<FoamUniform>(),
                ),
                image(6),
                array_storage_layout(7),
                image(8),
                image(9),
                sampler_layout(10, compute, wgpu::SamplerBindingType::Filtering),
                wake_layout(11, compute),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(FOAM_LABEL),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = shader_module(device, FOAM_LABEL, FFT_OCEAN_3D);
        Self {
            layout,
            pipeline: compute_pipeline(device, &shader, Some(&pipeline_layout), "update_foam"),
        }
    }

    fn update(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        bindings: &wgpu::BindGroup,
        offsets: [u32; 2],
    ) {
        let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(FOAM_LABEL),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, bindings, &offsets);
        pass.dispatch_workgroups(FOAM_SIZE / 8, FOAM_SIZE / 8, 1);
    }
}

struct FoamTargets {
    current: wgpu::TextureView,
    previous: wgpu::TextureView,
    current_residency: Weak<()>,
    previous_residency: Option<Weak<()>>,
    writable: bool,
}

struct FoamTile {
    entity: Entity,
    pose: FoamPose,
    region: [f64; 4],
    is_fft: bool,
}

#[derive(Clone, Copy)]
struct FoamPose {
    axes: Mat3,
    root: Vec3,
    from_root: [f64; 3],
    origin: WorldOriginOffset3d,
}

impl FoamPose {
    fn matches(self, next: Self) -> bool {
        if self.axes != next.axes {
            return false;
        }
        let same_center = (0..3).all(|axis| {
            let root_motion = f64::from(next.root[axis]) - f64::from(self.root[axis]);
            let origin_motion =
                next.origin.accumulated_offset[axis] - self.origin.accumulated_offset[axis];
            root_motion + origin_motion == self.from_root[axis] - next.from_root[axis]
        });
        // For a single observed rebase, also recognize the exact f32 subtraction used by
        // the barrier. A distant root can round even before its descendants are propagated.
        same_center
            || (next.origin.generation == self.origin.generation.wrapping_add(1)
                && next.origin.accumulated_offset
                    == self.origin.local_to_world_f64(next.origin.last_delta)
                && next.root == self.root - next.origin.last_delta
                && next.from_root == self.from_root)
    }
}

#[derive(Default)]
struct FoamPosePath {
    locals: Vec<Affine3A>,
    visited: EntityHashSet,
}

impl FoamPosePath {
    fn capture(
        &mut self,
        world: &World,
        surface: &Surface<Water3d>,
        origin: WorldOriginOffset3d,
    ) -> FoamPose {
        let mut pose = FoamPose {
            axes: Mat3::from(surface.world_from_local.matrix3),
            root: surface.world_from_local.translation.into(),
            from_root: [0.0; 3],
            origin,
        };
        self.locals.clear();
        self.visited.clear();
        let mut cursor = Some(surface.entity);
        while let Some(entity) = cursor {
            if !self.visited.insert(entity) {
                return pose;
            }
            if let Some(local) = world.get::<Transform3d>(entity) {
                self.locals.push(local.affine());
            }
            cursor = world.get::<ChildOf>(entity).map(ChildOf::parent);
        }
        if let Some(root) = self.locals.pop() {
            let mut global = root;
            let mut from_root = Vec3::ZERO.as_dvec3();
            for &local in self.locals.iter().rev() {
                from_root += Mat3::from(global.matrix3).as_dmat3()
                    * Vec3::from(local.translation).as_dvec3();
                global *= local;
            }
            // Matches propagated poses including hierarchy shear. Explicit globals in
            // offscreen worlds still use their supplied transform.
            if global == surface.world_from_local {
                pose.root = root.translation.into();
                pose.from_root = from_root.to_array();
            }
        }
        pose
    }
}

struct FoamFrame {
    residency: Weak<()>,
    view_mask: RenderLayers,
    tiles: Vec<FoamTile>,
}

fn foam_region(water: Water3d, eye: [f64; 2]) -> [f64; 4] {
    let extent = if water.infinite_ocean {
        Vec2::splat(FOAM_REACH)
    } else {
        water.size.clamp(Vec2::splat(0.01), Vec2::splat(FOAM_REACH))
    };
    let limit = if water.infinite_ocean {
        [f64::INFINITY; 2]
    } else {
        ((water.size - extent) * 0.5)
            .max(Vec2::ZERO)
            .as_dvec2()
            .to_array()
    };
    let [x, z] = std::array::from_fn(|i| {
        let width = f64::from(extent[i]);
        let step = width / f64::from(FOAM_SIZE);
        let center = eye[i].clamp(-limit[i], limit[i]);
        (center / step).floor() * step - width * 0.5
    });
    [
        x,
        z,
        f64::from(extent.x).recip(),
        f64::from(extent.y).recip(),
    ]
}

fn relative_region([x, z, inv_x, inv_z]: [f64; 4], anchor: [f64; 2]) -> [f32; 4] {
    [
        (x - anchor[0]) as f32,
        (z - anchor[1]) as f32,
        inv_x as f32,
        inv_z as f32,
    ]
}

fn periodic_phase(radians: f64) -> f32 {
    radians.rem_euclid(std::f64::consts::TAU) as f32
}

struct WaterBindings {
    // Color, depth, reflection, displacement, normal, current foam and previous foam.
    textures: [wgpu::TextureView; 7],
    residency: [Option<Weak<()>>; 4],
    group: wgpu::BindGroup,
    foam: wgpu::BindGroup,
}

impl WaterBindings {
    fn new(
        device: &wgpu::Device,
        state: &WaterGpu,
        parameters: &wgpu::Buffer,
        textures: [wgpu::TextureView; 7],
        residency: [Option<Weak<()>>; 4],
    ) -> Self {
        let [
            color,
            depth,
            reflection,
            displacement,
            normal,
            foam,
            previous,
        ] = &textures;
        let entries = [
            uniform_entry::<WaterUniform>(parameters, 0),
            texture_entry(1, color),
            texture_entry(2, depth),
            texture_entry(3, reflection),
            sampler_entry(4, &state.sampler),
            texture_entry(5, displacement),
            texture_entry(6, normal),
            sampler_entry(7, &state.ocean_sampler),
            texture_entry(8, foam),
            wake_entry(9, parameters),
        ];
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(WATER_LABEL),
            layout: &state.surface_layout,
            entries: &entries,
        });
        let compute = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(FOAM_LABEL),
            layout: &state.foam.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 5,
                    ..uniform_entry::<FoamUniform>(parameters, 0)
                },
                texture_entry(6, previous),
                texture_entry(7, foam),
                texture_entry(8, displacement),
                texture_entry(9, normal),
                sampler_entry(10, &state.ocean_sampler),
                wake_entry(11, parameters),
            ],
        });
        Self {
            textures,
            residency,
            group,
            foam: compute,
        }
    }

    fn matches(
        &self,
        textures: &[wgpu::TextureView; 7],
        residency: &[Option<Weak<()>>; 4],
    ) -> bool {
        self.textures == *textures
            && self
                .residency
                .iter()
                .zip(residency)
                .all(|(a, b)| match (a, b) {
                    (Some(a), Some(b)) => a.ptr_eq(b),
                    (None, None) => true,
                    _ => false,
                })
    }
}

struct WaterDraw {
    entity: Entity,
    foam: wgpu::TextureView,
    foam_layer: u32,
    bindings: wgpu::BindGroup,
    index: wgpu::Buffer,
    count: u32,
    ring_start: u32,
    ring_count: u32,
    offsets: [u32; 2],
}

struct PendingWater {
    entity: Entity,
    grid: GridKey,
    uniform: WaterUniform,
    foam: FoamUniform,
    anchor: [f64; 2],
    absolute_foam_region: [f64; 4],
    foam_pose: FoamPose,
    wakes: WorldInteractorSelection,
    reflection: Option<wgpu::TextureView>,
    spectrum: Option<OceanSpectrumConfig>,
    time: f32,
}

struct WaterUploadLayout {
    stride: usize,
    foam: usize,
    ocean: usize,
    wakes: usize,
}

impl WaterUploadLayout {
    fn new(limits: &wgpu::Limits) -> Self {
        let uniform_alignment = limits.min_uniform_buffer_offset_alignment as usize;
        let storage_alignment = limits.min_storage_buffer_offset_alignment as usize;
        let foam = size_of::<WaterUniform>().next_multiple_of(uniform_alignment);
        let ocean = foam + size_of::<FoamUniform>();
        let wakes = (ocean + size_of::<OceanUniform>()).next_multiple_of(storage_alignment);
        Self {
            stride: (wakes + WAKE_BYTES).next_multiple_of(uniform_alignment.max(storage_alignment)),
            foam,
            ocean,
            wakes,
        }
    }

    fn pack(&self, draw: &PendingWater, bytes: &mut [u8]) {
        bytes[..size_of::<WaterUniform>()].copy_from_slice(bytemuck::bytes_of(&draw.uniform));
        bytes[self.foam..self.foam + size_of::<FoamUniform>()]
            .copy_from_slice(bytemuck::bytes_of(&draw.foam));
        if let Some(config) = draw.spectrum {
            bytes[self.ocean..self.ocean + size_of::<OceanUniform>()]
                .copy_from_slice(bytemuck::bytes_of(&OceanUniform::new(config, draw.time)));
        }
        let wakes = bytemuck::cast_slice(draw.wakes.rows());
        bytes[self.wakes..self.wakes + wakes.len()].copy_from_slice(wakes);
    }
}

/// Composites water with the opaque scene's color and single-sample reverse-Z depth snapshots.
#[derive(Default)]
pub struct WaterFeature3d {
    extraction: SurfaceExtraction<Water3d>,
    foam_pose_path: FoamPosePath,
    foam_poses: Vec<FoamPose>,
    reflections: HashMap<Entity, PlanarReflection>,
    elapsed: f64,
    interactors: Vec<WorldInteractorSample>,
    gpu: Option<WaterGpu>,
    world_id: Option<WorldId>,
    pipeline: Option<wgpu::RenderPipeline>,
    lighting: Option<wgpu::BindGroup>,
    bytes: Vec<u8>,
    pending: Vec<PendingWater>,
    draws: Vec<WaterDraw>,
}

impl WaterFeature3d {
    /// Current prepared FFT displacement and normal/Jacobian views for an entity.
    /// Layers are ordered swell, mid waves, capillary. XYZ is water-local displacement or
    /// an upward local normal. Alpha is instantaneous whitecap coverage or the Jacobian.
    pub fn ocean_maps(&self, entity: Entity) -> Option<(&wgpu::TextureView, &wgpu::TextureView)> {
        let maps = self.gpu.as_ref()?.oceans.get(&entity)?;
        maps.updated.then_some((&maps.displacement, &maps.normal))
    }

    /// Foam prepared for the active view, with one layer per visible water surface.
    /// Use during `prepare` or `record` to encode a copy into the same submission.
    /// Red is crest history and green is wake history.
    pub fn foam_history(&self, entity: Entity) -> Option<(&wgpu::TextureView, u32)> {
        self.draws
            .iter()
            .find(|draw| draw.entity == entity)
            .map(|draw| (&draw.foam, draw.foam_layer))
    }
}

impl RenderFeature3d for WaterFeature3d {
    fn shared_texture_inputs(&self) -> &'static [&'static str] {
        &[nara_render_3d::CLOUD_SHADOW_LABEL]
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.extraction
            .view_layers
            .get(&view.id)
            .is_some_and(|mask| {
                self.extraction.surfaces.iter().any(|surface| {
                    let water = surface.component;
                    mask.intersects(water.render_layers) && water.has_surface()
                })
            })
    }

    fn needs_shadow_cascades(&self) -> bool {
        true
    }

    fn needs_scene_lighting(&self) -> bool {
        true
    }

    fn needs_scene_color(&self) -> bool {
        true
    }
    fn needs_opaque_depth(&self) -> bool {
        true
    }

    fn extract(&mut self, world: &World, frame: &RenderFramePacket) {
        self.extraction.capture(world, frame);
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        self.foam_poses.clear();
        self.foam_poses.extend(
            self.extraction
                .surfaces
                .iter()
                .map(|surface| self.foam_pose_path.capture(world, surface, origin)),
        );
        self.elapsed = water_elapsed(world, frame);
        self.draws.clear();
        self.interactors.clear();
        if !self.extraction.surfaces.is_empty() {
            self.interactors.extend(world_interactor_samples(world));
        }
        if let Some(gpu) = &mut self.gpu {
            if self.world_id == Some(world.id()) {
                gpu.retain_oceans(world, frame);
            } else {
                gpu.bindings.clear();
                gpu.oceans.clear();
                gpu.recycled_ocean = None;
                gpu.foam_frames.clear();
            }
        }
        self.world_id = Some(world.id());
        self.reflections.clear();
        if let Some(reflections) = world.get_resource::<WaterPlanarReflections>() {
            for surface in &self.extraction.surfaces {
                if let Some(&WaterPlanarReflection(handle)) =
                    world.get::<WaterPlanarReflection>(surface.entity)
                    && RenderTarget::Image(handle) != frame.logical_target()
                    && RenderTarget::Image(handle) != frame.target().logical_id()
                    && let Some(reflection) = reflections.0.get(&handle)
                    && reflection_is_live(&reflection.output)
                {
                    self.reflections
                        .entry(surface.entity)
                        .or_insert_with(|| reflection.clone());
                }
            }
        }
    }

    fn prepare(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.pipeline = None;
        self.draws.clear();
        self.lighting = None;
        self.pending.clear();
        let Some(&mask) = self.extraction.view_layers.get(&view.view.id) else {
            return Ok(());
        };
        let view_uniform = ViewUniform::new(view);
        let world_normal_to_view = padded_mat3(view_normal_matrix(view));
        let vp = view.viewport;
        let viewport = [
            vp.physical_x as f32,
            vp.physical_y as f32,
            vp.physical_width as f32,
            vp.physical_height as f32,
        ];
        let width = view.attachment_extent.width as f32;
        let height = view.attachment_extent.height as f32;
        let seconds = (f64::from(view.temporal.time_seconds) % 2048.0) as f32;
        let delta = view.temporal.delta_seconds.clamp(0.0, 3_600.0);
        for (surface, &foam_pose) in self.extraction.surfaces.iter().zip(&self.foam_poses) {
            let water = surface.component;
            if !mask.intersects(water.render_layers) || !water.has_surface() {
                continue;
            }
            let reflection = self
                .reflections
                .get(&surface.entity)
                .filter(|reflection| &reflection.device == gpu.device())
                .and_then(|reflection| {
                    Some((reflection.output.native_view()?, reflection.exposure))
                });
            let grid = GridKey::new(water);
            let time = ocean_time(wave_speed(&water), self.elapsed);
            let waves = Gerstner::new(&water, self.elapsed);
            let reflection_mode = if reflection.is_some() {
                if water.planar_reflection_flip_x {
                    -1.0
                } else {
                    1.0
                }
            } else {
                0.0
            };
            let spectrum = match water.wave_model {
                WaterWaveModel::Gerstner => None,
                WaterWaveModel::FftSpectrum(config) => {
                    let config = config.sanitized();
                    Some(if water.use_world_wind {
                        config.with_world_wind(view.wind.params, surface.local_from_world)
                    } else {
                        config
                    })
                }
            };
            let patches = spectrum.map_or(Vec3::ZERO, |config| {
                Vec3::from_array(config.bands().map(|[patch, _, _, _]| patch.recip()))
            });
            let drift = if let Some(config) = spectrum {
                config.wind_direction * config.wind_speed
            } else if water.use_world_wind {
                let wind = OceanSpectrumConfig::default()
                    .with_world_wind(view.wind.params, surface.local_from_world);
                wind.wind_direction * wind.wind_speed
            } else {
                Vec2::ZERO
            } * 0.035;
            // The authored water surface is the phase anchor in absolute world space.
            // Keep its eye-relative lattice in f64 until each periodic GPU phase is reduced.
            let [x, _, z] = surface.local_eye(view.raster_origin());
            let eye = [x, z].map(|axis| if axis.is_finite() { axis } else { 0.0 });
            let anchor = if grid.clipmap { eye } else { [0.0; 2] };
            let [x, z] = anchor;
            let phase_at = |a: f32, b: f32| x * f64::from(a) + z * f64::from(b);
            let band_phase = patches.to_array().map(|inverse| {
                let cycle = |axis: f64| (axis * f64::from(inverse)).rem_euclid(1.0) as f32;
                [cycle(x), cycle(z), 0.0, 0.0]
            });
            let step = CLIPMAP_DIAMETER / grid.resolution as f32;
            let reach = CLIPMAP_DIAMETER * 0.5 * (1 << (CLIPMAP_RINGS - 1)) as f32;
            let mut anchored = Mat4::from(surface.world_from_local).as_dmat4();
            let mut anchor_position = Vec3::ZERO.as_dvec3();
            anchor_position.x = x;
            anchor_position.z = z;
            anchored.w_axis = anchored * anchor_position.extend(1.0);
            let world_from_local = anchored.as_mat4().to_cols_array_2d();
            anchored.w_axis -= view.raster_origin().as_dvec3().extend(0.0);
            let relative_from_local = anchored.as_mat4().to_cols_array_2d();
            let normal_from_local = Mat3::from(surface.local_from_world.matrix3).transpose();
            let up = normal_from_local.y_axis.normalize_or(Vec3::Y);
            let wakes = select_layered_interactors(
                view.view,
                mask,
                &self.interactors,
                None,
                WAKE_MARGIN,
                |row| wake_affects_surface(row, surface, up),
            );
            let interactor_count = wakes.rows().len() as u32;
            let absolute_foam_region = foam_region(water, eye);
            let region = relative_region(absolute_foam_region, anchor);
            let threshold = spectrum.map_or(0.0, |config| config.foam_threshold);
            let fft = u32::from(spectrum.is_some());
            let layer = self.pending.len() as u32;
            let size = if grid.clipmap {
                Vec2::splat(CLIPMAP_DIAMETER)
            } else {
                water.size
            };
            let uniform = WaterUniform {
                view: view_uniform,
                inv_view_proj: view.inv_view_proj.to_cols_array_2d(),
                world_from_local,
                normal_from_local: padded_mat3(normal_from_local),
                world_normal_to_view,
                viewport,
                scene_bounds: view.scene_color_bounds.to_array(),
                attachment: [width, height, width.recip(), height.recip()],
                geometry: [size.x, size.y, grid.resolution as f32, waves.amplitude],
                relative_from_local,
                raster_relative_clip: view.raster_relative_world_to_clip.to_cols_array_2d(),
                phase: [
                    periodic_phase(
                        f64::from(waves.phase[0]) - f64::from(waves.frequency) * phase_at(0.8, 0.6),
                    ),
                    periodic_phase(
                        f64::from(waves.phase[1])
                            - f64::from(waves.frequency * 1.91) * phase_at(-0.6, 0.8),
                    ),
                    periodic_phase(
                        f64::from(waves.phase[2])
                            - f64::from(waves.frequency * 3.23) * phase_at(0.28, -0.96),
                    ),
                    waves.frequency,
                ],
                band_phase,
                ring_anchors: std::array::from_fn(|ring| {
                    let step = f64::from(step) * f64::from(1_u32 << ring);
                    let [fx, fz] = eye.map(|axis| (axis / step).floor());
                    [
                        (fx * step - x) as f32,
                        (fz * step - z) as f32,
                        fx.rem_euclid(2.0) as f32,
                        fz.rem_euclid(2.0) as f32,
                    ]
                }),
                shore_phase: [
                    phase_at(0.72, 0.51),
                    phase_at(8.1, 5.3),
                    phase_at(0.0, 6.7),
                    phase_at(13.4, -9.7),
                ]
                .map(periodic_phase),
                caustic_phase: [x, z, phase_at(1.0, 0.32), phase_at(-0.44, 0.96)]
                    .map(|value| periodic_phase(4.0 * value)),
                detail_phase: [
                    periodic_phase(phase_at(4.6, 0.0)),
                    periodic_phase(4.0 * phase_at(0.62, -0.74)),
                    waves.phase[0],
                    0.0,
                ],
                shallow: rgb(water.shallow_color)
                    .min(Vec3::ONE)
                    .extend(0.0)
                    .to_array(),
                deep: rgb(water.deep_color).min(Vec3::ONE).extend(0.0).to_array(),
                absorption: water
                    .absorption
                    .map(|value| finite(value, 0.0).max(0.0))
                    .extend(0.0)
                    .to_array(),
                foam: rgb(water.foam_color)
                    .min(Vec3::ONE)
                    .extend(finite(water.foam_depth, 0.35).max(0.0))
                    .to_array(),
                optical: [
                    finite(water.refraction_strength, 0.025).clamp(0.0, 1.0),
                    finite(water.fresnel_f0, 0.02).clamp(0.0, 1.0),
                    finite(water.roughness, 0.16).clamp(0.045, 1.0),
                    reflection_mode,
                ],
                subsurface: rgb(water.subsurface_color).extend(0.0).to_array(),
                ocean: patches
                    .extend(spectrum.map_or(0.0, |config| config.foam_strength))
                    .to_array(),
                wave: [
                    threshold,
                    seconds,
                    spectrum.map_or(0.0, |config| config.caustic_strength),
                    spectrum.map_or(0.0, |config| config.resolution as f32),
                ],
                clipmap: [(eye[0] - x) as f32, (eye[1] - z) as f32, step, reach],
                foam_region: region,
                control: [
                    fft,
                    layer,
                    interactor_count,
                    if grid.clipmap { CLIPMAP_RINGS } else { 0 },
                ],
                reflection: [
                    finite(water.ssr_strength, Water3d::default().ssr_strength).clamp(0.0, 1.0),
                    reflection.map_or(1.0, |(_, exposure)| exposure),
                    0.0,
                    0.0,
                ],
            };
            let foam = FoamUniform {
                world_from_local,
                up: up.extend(threshold).to_array(),
                region,
                previous_region: [0.0; 4],
                patch_inv: patches
                    .extend(finite(water.foam_decay_rate, 0.85).clamp(0.0, 32.0))
                    .to_array(),
                band_phase,
                drift_time: [drift.x, drift.y, delta, seconds],
                layers: [layer, 0, fft, interactor_count],
            };
            self.pending.push(PendingWater {
                entity: surface.entity,
                grid,
                uniform,
                foam,
                anchor,
                absolute_foam_region,
                foam_pose,
                wakes,
                reflection: reflection.map(|(view, _)| view.clone()),
                spectrum,
                time,
            });
        }
        if self.pending.is_empty() {
            return Ok(());
        }
        let (Some(color), Some(depth)) = (view.opaque_scene_color, view.opaque_depth) else {
            return Err(WgpuRenderError::InvalidTarget(
                "Water3d requires opaque color and depth snapshots",
            ));
        };
        let scene_lighting =
            gpu.scene_lighting_layout()
                .cloned()
                .ok_or(WgpuRenderError::InvalidTarget(
                    "Water3d requires the scene lighting layout",
                ))?;
        let state = self
            .gpu
            .get_or_insert_with(|| WaterGpu::new(gpu, &scene_lighting));
        let targets = state.foam_targets(
            gpu,
            (view.view.id, mask),
            &mut self.pending,
            view.temporal.history_reset,
        )?;
        let limits = gpu.device().limits();
        let layout = WaterUploadLayout::new(&limits);
        let size = layout
            .stride
            .checked_mul(self.pending.len())
            .filter(|&bytes| bytes <= u32::MAX as usize && bytes as u64 <= limits.max_buffer_size)
            .ok_or(WgpuRenderError::Capacity("water parameters"))?;
        self.bytes.clear();
        self.bytes
            .try_reserve(size)
            .map_err(|_| WgpuRenderError::Capacity("water parameters"))?;
        self.bytes.resize(size, 0);
        for (draw, bytes) in self
            .pending
            .iter()
            .zip(self.bytes.chunks_exact_mut(layout.stride))
        {
            layout.pack(draw, bytes);
        }
        let (source, parameters) = state.upload_parameters(gpu, &self.bytes)?;
        self.lighting = Some(state.lighting.prepare(gpu, view)?);
        state.bindings.retain(|entry| {
            entry
                .residency
                .iter()
                .flatten()
                .all(|token| token.strong_count() != 0)
        });
        self.pipeline = Some(state.pipeline(gpu.device(), view));
        for (ordinal, draw) in self.pending.drain(..).enumerate() {
            let offset = ordinal * layout.stride;
            let grid = state.grid(gpu, draw.grid)?;
            let index = grid.indices.clone();
            let count = grid.count;
            let ring_start = grid.ring_start;
            let (displacement, normal) = if let Some(config) = draw.spectrum {
                let maps = state.ocean(
                    gpu,
                    draw.entity,
                    config,
                    (&source, (offset + layout.ocean) as u64),
                );
                (maps.displacement.clone(), maps.normal.clone())
            } else {
                (state.flat_ocean.clone(), state.flat_ocean.clone())
            };
            let textures = [
                color.clone(),
                depth.clone(),
                draw.reflection.unwrap_or_else(|| color.clone()),
                displacement,
                normal,
                targets.current.clone(),
                targets.previous.clone(),
            ];
            let residency = [
                view.opaque_scene_color_residency.clone(),
                view.opaque_depth_residency.clone(),
                targets.writable.then(|| targets.current_residency.clone()),
                targets.previous_residency.clone(),
            ];
            let binding = state
                .bindings
                .iter()
                .position(|entry| entry.matches(&textures, &residency))
                .and_then(|index| state.bindings.remove(index))
                .unwrap_or_else(|| {
                    WaterBindings::new(gpu.device(), state, &parameters, textures, residency)
                });
            let wake_offset = (offset + layout.wakes) as u32;
            if targets.writable {
                state.foam.update(
                    gpu,
                    &binding.foam,
                    [(offset + layout.foam) as u32, wake_offset],
                );
            }
            let bindings = binding.group.clone();
            if state.bindings.len() == 256 {
                state.bindings.pop_front();
            }
            state.bindings.push_back(binding);
            self.draws.push(WaterDraw {
                entity: draw.entity,
                foam: targets.current.clone(),
                foam_layer: draw.foam.layers[0],
                bindings,
                index,
                count,
                ring_start,
                ring_count: draw.uniform.control[3],
                offsets: [offset as u32, wake_offset],
            });
        }
        Ok(())
    }

    fn record(
        &mut self,
        view: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(pipeline) = &self.pipeline {
            let scene_lighting =
                view.scene_lighting_group
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "Water3d requires scene lighting bindings",
                    ))?;
            pass.set_pipeline(pipeline);
            pass.set_bind_group(2, scene_lighting, &[]);
            if let Some(lighting) = &self.lighting {
                pass.set_bind_group(1, lighting, &[]);
            }
            for draw in &self.draws {
                pass.set_bind_group(0, &draw.bindings, &draw.offsets);
                pass.set_index_buffer(draw.index.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..draw.count, 0, 0..1);
                if draw.ring_count > 1 {
                    pass.draw_indexed(draw.ring_start..draw.count, 0, 1..draw.ring_count);
                }
            }
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.pipeline = None;
        self.draws.clear();
        self.pending.clear();
        self.reflections.clear();
        self.gpu = None;
        self.lighting = None;
    }
}

fn wake_affects_surface(row: &GpuWorldInteractor3d, surface: &Surface<Water3d>, up: Vec3) -> bool {
    if row.params[1] <= 0.0 {
        return false;
    }
    let center = Vec3::from_slice(&row.position_radius);
    let axis = Vec3::from_slice(&row.axis_half_height);
    let half_height = row.axis_half_height[3].clamp(0.0, 24.0);
    let radius = row.position_radius[3].clamp(0.2, 20.0);
    let falloff = row.params[0].clamp(0.0, 12.0);
    let velocity =
        Vec3::from_slice(&row.velocity_strength).clamp(Vec3::splat(-100.0), Vec3::splat(100.0));
    let tangent = velocity - up * up.dot(velocity);
    let speed = tangent.length();
    let immersion = radius + falloff + half_height * axis.dot(up).abs();
    let offset = center - surface.world_from_local.transform_point3(Vec3::ZERO);
    if speed <= 0.2 || offset.dot(up).abs() >= immersion {
        return false;
    }
    if surface.component.infinite_ocean {
        return true;
    }

    let direction = tangent / speed;
    let side = up.cross(direction);
    let stern = half_height * axis.dot(direction).abs();
    let beam = radius + half_height * axis.dot(side).abs();
    let reach = (speed * 4.0 + 5.0 * radius + falloff).clamp(4.0, 100.0);
    let local = surface.local_from_world;
    let start = horizontal(local.transform_point3(center));
    let end = start - horizontal(local.transform_vector3(direction * (stern + reach)));
    // Bound the wake arms and stern wash in the water's local rectangle, including wakes
    // that enter a finite patch from beyond its clipped edge.
    let width = horizontal(local.transform_vector3(side)).abs() * (beam + 1.0 + 0.5 * reach);
    let bounds = surface.component.size * 0.5 + width;
    start.min(end).cmple(bounds).all() && start.max(end).cmpge(-bounds).all()
}

fn view_normal_matrix(view: &RenderFeature3dView<'_>) -> Mat3 {
    if let Some(matrix) = view
        .view
        .mapping_3d()
        .and_then(|mapping| mapping.world_to_view_normal_matrix())
    {
        return matrix;
    }
    let near = view.inv_view_proj.project_point3(Vec3::Z);
    let right = (view.inv_view_proj.project_point3(Vec3::X + Vec3::Z) - near).normalize_or(Vec3::X);
    let up = (view.inv_view_proj.project_point3(Vec3::Y + Vec3::Z) - near).normalize_or(Vec3::Y);
    Mat3::from_cols(right, up, right.cross(up)).transpose()
}

#[cfg(test)]
mod sampling_tests {
    use super::*;
    use nara_app::App;
    use nara_scene::spatial::{GlobalTransform3d, Spatial3dPlugin};
    use std::time::Duration;

    #[test]
    fn subpixel_child_edits_invalidate_foam_even_if_the_global_is_unchanged() {
        let mut app = App::new();
        app.add_plugin(Spatial3dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let parent = world.spawn(Transform3d::from_xyz(50_000.0, 0.0, 0.0)).id();
        let node = world.spawn(ChildOf(parent)).id();
        let water = world
            .spawn((
                Water3d::default(),
                ChildOf(node),
                Transform3d::from_xyz(0.125, 0.0, 0.0),
            ))
            .id();
        app.update_with_delta(Duration::ZERO).unwrap();
        let mut path = FoamPosePath::default();
        let surface = |world: &World| {
            let world_from_local = world.get::<GlobalTransform3d>(water).unwrap().affine();
            Surface {
                entity: water,
                component: Water3d::default(),
                world_from_local,
                local_from_world: world_from_local.inverse(),
            }
        };
        let before = surface(app.world());
        let previous = path.capture(app.world(), &before, WorldOriginOffset3d::default());
        app.world_mut()
            .unwrap()
            .get_mut::<Transform3d>(water)
            .unwrap()
            .translation
            .x += 0.0005;
        app.update_with_delta(Duration::ZERO).unwrap();
        let after = surface(app.world());
        assert_eq!(before.world_from_local, after.world_from_local);
        let current = path.capture(app.world(), &after, WorldOriginOffset3d::default());
        assert!(!previous.matches(current));
    }

    #[test]
    fn sample_recovers_displaced_coordinates_height_normal_and_velocity() {
        let water = Water3d {
            wave_amplitude: 0.3,
            ..Default::default()
        };
        let t = 0.75;
        let xz = Vec2::new(1.3, -0.75);
        let waves = Gerstner::new(&water, t);
        let (point, dx, dz, _) = waves.evaluate(xz);
        let transform = Affine3A::from_translation(Vec3::new(4.0, 3.0, -2.0));
        let world = transform.transform_point3(point);
        let sample = water
            .sample_transformed_surface(transform, Vec2::new(world.x, world.z), t)
            .unwrap();
        assert!((sample.height - world.y).abs() < 1e-5);
        assert!(sample.normal.abs_diff_eq(dz.cross(dx).normalize(), 1e-5));
        let before = Gerstner::new(&water, t - 0.001).evaluate(xz).0;
        let after = Gerstner::new(&water, t + 0.001).evaluate(xz).0;
        assert!(sample.velocity.abs_diff_eq((after - before) / 0.002, 1e-4));
    }

    #[test]
    fn sample_rejects_singular_flattened_transform_and_keeps_extreme_time_finite() {
        let water = Water3d {
            wave_amplitude: 0.3,
            ..Default::default()
        };
        let flattened = Affine3A::from_scale(Vec3::new(1.0, 0.0, 1.0));
        assert!(
            water
                .sample_transformed_surface(flattened, Vec2::ZERO, 1.0)
                .is_none()
        );
        let extreme = water.sample_surface(Vec2::new(2.0, -1.0), f32::MAX);
        assert!(extreme.height.is_finite());
        assert!(extreme.normal.is_finite());
        assert!(extreme.velocity.is_finite());
    }

    #[test]
    fn water_clock_tracks_fixed_time_across_discard_excess_hitches() {
        use std::time::Duration;
        let mut app = nara_app::App::new();
        // Default DiscardExcess drops backlog beyond max_steps_per_frame during a 250ms hitch.
        app.update_with_delta(Duration::from_millis(250)).unwrap();
        let world = app.world();
        let real = *world.resource::<nara_app::RealTime>();
        let fixed = *world.resource::<nara_app::FixedTime>();
        let render = *world.resource::<nara_app::RenderTime>();
        let virtual_time = *world.resource::<nara_app::VirtualTime>();
        let settings = *world.resource::<nara_app::RuntimeTimeSettings>();
        assert!(
            virtual_time.elapsed > fixed.elapsed() + Duration::from_millis(100),
            "expected DiscardExcess hitch gap between virtual and fixed clocks"
        );
        let expected = fixed.elapsed().as_secs_f64() + render.remainder().as_secs_f64();
        let captured =
            nara_render_core::CapturedRenderTime::new(real, virtual_time, render, settings);
        let actual_captured = crate::gpu::water_elapsed_from_time(world, Some(captured));
        let actual_world = crate::gpu::water_elapsed_from_time(world, None);
        assert!(
            (actual_captured - expected).abs() < 1e-9,
            "{actual_captured} vs {expected}"
        );
        assert!(
            (actual_world - expected).abs() < 1e-9,
            "{actual_world} vs {expected}"
        );
    }
}
