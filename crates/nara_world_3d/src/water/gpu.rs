#[cfg(test)]
use nara_render_core::gpu::RenderMemoryBudget;
use nara_render_core::gpu::{GpuAllocationId, GpuByteBudget};
use std::collections::{HashMap, HashSet, VecDeque};

use nara_ecs::{Entity, World};
use nara_render_3d::{EffectPsoView3d, RenderFeature3dPrepare};
use nara_render_core::{
    Extent2d, RenderFramePacket, RenderViewId,
    gpu::{PooledTextureDescriptor, WgpuRenderError, bind_group},
};
use nara_render_data::RenderLayers;

use crate::{
    gpu::{
        PipelineKey, WorldLighting, grid_cell, immutable_buffer, sampler_entry, sampler_layout,
        shader_module, texture_entry, texture_layout, uniform_entry,
    },
    interactors::{GpuWorldInteractor3d, MAX_WORLD_INTERACTORS},
    shader::builtin::WATER_3D,
};

use super::{
    OceanSpectrumConfig, PendingWater, Water3d, WaterUniform,
    foam::{FOAM_LABEL, FOAM_SIZE, FoamCompute, FoamPose, FoamUniform, relative_region},
    ocean::{OceanCompute, OceanMaps, OceanUniform},
};

const WATER_LABEL: &str = "nara_water3d";
const WATER_GRID_CACHE_BYTES: u64 = 8 * 1024 * 1024;
const OCEAN_IDLE_FRAMES: u64 = crate::GpuRetentionPolicy::TRANSIENT.evict_idle_submissions;
pub(super) const FOAM_LAYERS_PER_VIEW: u32 = 16;
pub(super) const FOAM_LAYERS_PER_SUBMISSION: u32 = 64;
const WAKE_BYTES: usize = MAX_WORLD_INTERACTORS * size_of::<GpuWorldInteractor3d>();

const _: () = {
    use std::mem::offset_of;

    assert!(size_of::<GpuWorldInteractor3d>() == 64);
    assert!(offset_of!(GpuWorldInteractor3d, position_radius) == 0);
    assert!(offset_of!(GpuWorldInteractor3d, axis_half_height) == 16);
    assert!(offset_of!(GpuWorldInteractor3d, velocity_strength) == 32);
    assert!(offset_of!(GpuWorldInteractor3d, params) == 48);
};

pub(super) const OCEAN_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
pub(super) const ARRAY_VIEW: wgpu::TextureViewDimension = wgpu::TextureViewDimension::D2Array;
pub(super) const FILTERED: wgpu::TextureSampleType =
    wgpu::TextureSampleType::Float { filterable: true };
pub(super) const OCEAN_TEXTURE_USAGE: wgpu::TextureUsages =
    wgpu::TextureUsages::STORAGE_BINDING.union(wgpu::TextureUsages::TEXTURE_BINDING);

pub(super) fn array_storage_layout(binding: u32) -> wgpu::BindGroupLayoutEntry {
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

pub(super) fn dynamic_buffer_layout(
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

pub(super) fn wake_layout(
    binding: u32,
    visibility: wgpu::ShaderStages,
) -> wgpu::BindGroupLayoutEntry {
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct GridKey {
    pub(super) resolution: u32,
    pub(super) clipmap: bool,
}

impl GridKey {
    pub(super) fn new(water: Water3d) -> Self {
        Self {
            resolution: nara_render_data_3d::resolve_water_subdivisions(
                water.subdivisions,
                water.infinite_ocean,
            ),
            clipmap: water.infinite_ocean,
        }
    }

    fn index_count(self) -> u32 {
        6 * self.resolution * self.resolution
    }

    fn bytes(self) -> u64 {
        u64::from(self.index_count()) * size_of::<u32>() as u64
    }
}

struct WaterGridCache<T> {
    entries: VecDeque<(GridKey, T)>,
    idle: usize,
    bytes: u64,
    budget: u64,
}

impl<T> WaterGridCache<T> {
    fn new(budget: u64) -> Self {
        Self {
            entries: VecDeque::new(),
            idle: 0,
            bytes: 0,
            budget,
        }
    }

    fn get_or_create<E>(
        &mut self,
        key: GridKey,
        create: impl FnOnce() -> Result<T, E>,
    ) -> Result<&T, E> {
        let cached = self
            .entries
            .iter()
            .position(|(existing, _)| *existing == key)
            .and_then(|index| {
                self.entries.remove(index).map(|(_, grid)| {
                    self.idle -= usize::from(index < self.idle);
                    grid
                })
            });
        let grid = match cached {
            Some(grid) => grid,
            None => {
                let bytes = key.bytes();
                self.trim(self.budget.saturating_sub(bytes));
                let grid = create()?;
                self.bytes += bytes;
                grid
            }
        };
        Ok(&self.entries.push_back_mut((key, grid)).1)
    }

    /// Only the prefix before the current frame's grids can be evicted while recording.
    fn trim(&mut self, limit: u64) {
        while self.bytes > limit
            && self.idle > 0
            && let Some((key, _)) = self.entries.pop_front()
        {
            self.idle -= 1;
            self.bytes -= key.bytes();
        }
    }

    fn finish_frame(&mut self) {
        self.idle = self.entries.len();
        self.trim(self.budget);
    }
}

pub(super) struct WaterGrid {
    pub(super) indices: wgpu::Buffer,
    pub(super) count: u32,
    pub(super) ring_start: u32,
}

impl WaterGrid {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        key: GridKey,
    ) -> Result<Self, WgpuRenderError> {
        let n = key.resolution;
        let hole = n / 4..n * 3 / 4;
        let mut indices = Vec::with_capacity(key.index_count() as usize);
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

pub(super) struct FoamTargets {
    pub(super) current: wgpu::TextureView,
    pub(super) previous: wgpu::TextureView,
    pub(super) current_residency: GpuAllocationId,
    pub(super) previous_residency: Option<GpuAllocationId>,
    pub(super) writable: bool,
}

struct FoamTile {
    entity: Entity,
    pose: FoamPose,
    region: [f64; 4],
    is_fft: bool,
    wake_lifetime: f32,
}

pub(super) struct FoamFrame {
    view: RenderViewId,
    residency: GpuAllocationId,
    view_mask: RenderLayers,
    tiles: Vec<FoamTile>,
}

#[derive(PartialEq, Eq, Hash)]
struct WaterPipelineKey {
    target: PipelineKey,
    river: bool,
}

const CUSTOM_PIPELINE_LIMIT: usize = 16;

// Stock variants live for the device lifetime. Only custom hooks participate in LRU
// eviction. Submitted draws hold their own cloned pipeline handles.
struct WaterPipelines<K, V> {
    stock: HashMap<K, V>,
    custom: VecDeque<(K, [u8; 32], V)>,
}

impl<K: Eq + std::hash::Hash, V> WaterPipelines<K, V> {
    fn new() -> Self {
        Self {
            stock: HashMap::new(),
            custom: VecDeque::new(),
        }
    }

    fn get_or_create(&mut self, key: K, hook: Option<[u8; 32]>, create: impl FnOnce() -> V) -> &V {
        let Some(digest) = hook else {
            return self.stock.entry(key).or_insert_with(create);
        };
        let pipeline = if let Some(index) = self
            .custom
            .iter()
            .position(|(k, d, _)| *k == key && *d == digest)
        {
            self.custom.remove(index).unwrap().2
        } else {
            if self.custom.len() == CUSTOM_PIPELINE_LIMIT {
                self.custom.pop_front();
            }
            create()
        };
        self.custom.push_back((key, digest, pipeline));
        &self.custom.back().unwrap().2
    }
}

#[cfg(test)]
#[path = "../../tests/unit/water_pipelines.rs"]
mod water_pipelines;

pub(super) struct WaterPipelineCache {
    pub(super) device: wgpu::Device,
    surface_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    pipeline_cache: Option<wgpu::PipelineCache>,
    pipelines: WaterPipelines<WaterPipelineKey, wgpu::RenderPipeline>,
    pub(super) lighting: WorldLighting,
    pub(super) foam: Option<FoamCompute>,
    pub(super) ocean_compute: Option<OceanCompute>,
}
impl WaterPipelineCache {
    pub(super) fn new(
        device: &wgpu::Device,
        pipeline_cache: Option<&wgpu::PipelineCache>,
        scene_lighting: &wgpu::BindGroupLayout,
    ) -> Self {
        let lighting = WorldLighting::new(device);
        let surface_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(WATER_LABEL),
            entries: &surface_entries(),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(WATER_LABEL),
            bind_group_layouts: &[
                Some(&surface_layout),
                Some(&lighting.layout),
                None,
                Some(scene_lighting),
            ],
            immediate_size: 0,
        });
        Self {
            device: device.clone(),
            surface_layout,
            pipeline_layout,
            shader: shader_module(device, WATER_LABEL, WATER_3D()),
            pipeline_cache: pipeline_cache.cloned(),
            pipelines: WaterPipelines::new(),
            lighting,
            foam: None,
            ocean_compute: None,
        }
    }
    pub(super) fn resident(
        &self,
        target: PipelineKey,
        river: bool,
        hook: Option<&super::surface::Shader>,
    ) -> bool {
        let key = WaterPipelineKey { target, river };
        match hook {
            None => self.pipelines.stock.contains_key(&key),
            Some(shader) => self
                .pipelines
                .custom
                .iter()
                .any(|(k, d, _)| *k == key && *d == shader.digest),
        }
    }
    pub(super) fn pipeline(
        &mut self,
        device: &wgpu::Device,
        view: EffectPsoView3d,
        river: bool,
        hook: Option<&super::surface::Shader>,
    ) -> wgpu::RenderPipeline {
        let key = WaterPipelineKey {
            target: PipelineKey::effect(view).unwrap(),
            river,
        };
        self.pipelines
            .get_or_create(key, hook.map(|shader| shader.digest), || {
                let custom = hook.map(|hook| shader_module(device, WATER_LABEL, hook.source()));
                let shader = custom.as_ref().unwrap_or(&self.shader);
                nara_render_core::gpu::GpuContext::create_render_pipeline(
                    device,
                    &wgpu::RenderPipelineDescriptor {
                        label: Some(WATER_LABEL),
                        layout: Some(&self.pipeline_layout),
                        vertex: wgpu::VertexState {
                            module: shader,
                            entry_point: Some("vs_main"),
                            compilation_options: Default::default(),
                            buffers: if river {
                                &[Some(super::river::VERTEX_LAYOUT)]
                            } else {
                                &[Some(super::river::GRID_VERTEX_LAYOUT)]
                            },
                        },
                        primitive: Default::default(),
                        depth_stencil: Some(wgpu::DepthStencilState {
                            format: view.depth_format.unwrap(),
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
                            module: shader,
                            entry_point: Some("fs_main"),
                            compilation_options: Default::default(),
                            targets: &[Some(view.color_format.into())],
                        }),
                        multiview_mask: None,
                        cache: self.pipeline_cache.as_ref(),
                    },
                )
            })
            .clone()
    }
}

pub(super) struct WaterGpu {
    pub(super) epoch: nara_render_core::gpu::GpuEpoch,
    pub(super) cache: WaterPipelineCache,
    parameters: Option<wgpu::Buffer>,
    pub(super) bindings: HashMap<WaterBindingKey, WaterBindings>,
    pub(super) foam_jobs: Vec<(wgpu::BindGroup, [u32; 2])>,
    sampler: wgpu::Sampler,
    ocean_sampler: wgpu::Sampler,
    pub(super) flat_ocean: wgpu::TextureView,
    pub(super) flat_hydrology: wgpu::TextureView,
    pub(super) grid_vertex_defaults: wgpu::Buffer,
    grids: WaterGridCache<WaterGrid>,
    demand: crate::gpu::retention::BufferDemand,
    pub(super) oceans: HashMap<Entity, OceanMaps>,
    pub(super) ocean_budget: GpuByteBudget,
    frame: u64,
    pub(super) foam: FoamCompute,
    pub(super) foam_frames: Vec<FoamFrame>,
}

pub(super) fn admit_surface(
    device: nara_render_core::gpu::PipelineDevice<'_>,
    key: Option<PipelineKey>,
    river: bool,
) -> Result<(), nara_render_core::gpu::WgpuRenderError> {
    let target = key.as_ref().map_or(
        nara_render_core::gpu::PipelineTarget::Raster {
            colors: &[],
            depth: None,
            samples: 1,
            vertex_buffers: 0,
        },
        |key| key.target(1),
    );
    let layout = key.map(|_| {
        if river {
            super::river::VERTEX_LAYOUT
        } else {
            super::river::GRID_VERTEX_LAYOUT
        }
    });
    target.admit_with_vertices(
        device,
        WATER_LABEL,
        &[
            &surface_entries(),
            &WorldLighting::layout_entries(false),
            &[],
            &nara_render_3d::scene_lighting_layout_entries(),
        ],
        layout.as_slice(),
    )
}

fn surface_entries() -> [wgpu::BindGroupLayoutEntry; 11] {
    let fragment = wgpu::ShaderStages::FRAGMENT;
    let both = wgpu::ShaderStages::VERTEX_FRAGMENT;
    let texture =
        |binding, stage, ty| texture_layout(binding, stage, ty, wgpu::TextureViewDimension::D2);
    [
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
        texture_layout(5, wgpu::ShaderStages::VERTEX, FILTERED, ARRAY_VIEW),
        texture_layout(6, fragment, FILTERED, ARRAY_VIEW),
        sampler_layout(7, both, wgpu::SamplerBindingType::Filtering),
        texture_layout(8, fragment, FILTERED, ARRAY_VIEW),
        wake_layout(9, both),
        texture(10, both, FILTERED),
    ]
}

#[cfg(test)]
#[test]
fn webgpu_core_water_layout() {
    crate::gpu::assert_visibility(WATER_3D(), 0, &surface_entries());
    nara_render_core::gpu::adapter_matrix::check(
        crate::gpu::raster_target(1),
        &[
            &surface_entries(),
            &WorldLighting::layout_entries(false),
            &[],
            &nara_render_3d::scene_lighting_layout_entries(),
        ],
        (6, 3),
        "Portable-Core",
    );
    nara_render_3d::assert_webgpu_core_layout(
        WATER_LABEL,
        &[
            &surface_entries(),
            &WorldLighting::layout_entries(false),
            &nara_render_3d::scene_lighting_layout_entries(),
        ],
    );
}

// Protect maps already encoded for other views and reuse visible FFTs before new builds.
// A retired map can leave its entire charge behind in the submission queue.
fn ocean_evictions<'a>(
    budget: &GpuByteBudget,
    frame: u64,
    residents: impl Iterator<Item = (Entity, u64, &'a nara_render_core::gpu::GpuByteReservation)>,
    demand: impl Iterator<Item = (Entity, u64)>,
) -> Vec<Entity> {
    let demand: Vec<_> = demand.collect();
    let visible: HashSet<_> = demand.iter().map(|&(entity, _)| entity).collect();
    let mut maps: Vec<_> = residents.collect();
    maps.sort_unstable_by_key(|&(entity, last, _)| {
        std::cmp::Reverse((last == frame, visible.contains(&entity), last, entity))
    });
    let mut retained = HashSet::new();
    let mut victims = Vec::new();
    let mut room = budget.limit();
    let mut used = budget.used();
    let mut idle = Vec::new();
    for (entity, last, charge) in maps {
        if charge.bytes() > room {
            victims.push(entity);
            used = used.saturating_sub(charge.releasable_bytes());
        } else {
            room -= charge.bytes();
            retained.insert(entity);
            if last != frame && !visible.contains(&entity) && charge.releasable_bytes() > 0 {
                idle.push((entity, charge.bytes()));
            }
        }
    }
    let mut reclaimable: u64 = idle.iter().map(|(_, bytes)| bytes).sum();
    for (entity, bytes) in demand {
        if retained.contains(&entity)
            || bytes
                > budget
                    .limit()
                    .saturating_sub(used.saturating_sub(reclaimable))
        {
            continue;
        }
        while bytes > budget.limit().saturating_sub(used) {
            let (victim, released) = idle.pop().expect("sufficient idle FFT bytes");
            victims.push(victim);
            used -= released;
            reclaimable -= released;
        }
        used += bytes;
        retained.insert(entity);
    }
    victims
}

impl WaterGpu {
    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        mut cache: WaterPipelineCache,
        ocean_budget: GpuByteBudget,
    ) -> Self {
        let device = gpu.device();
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
        let [flat_hydrology, flat_ocean] =
            crate::gpu::fallback_views(gpu.gpu_context().adapter().get_info().backend, |desc| {
                gpu.create_texture(desc)
            });
        // Procedural grids supply one constant vertex for the shared water entry point.
        let grid_vertex_defaults = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_water_grid_vertex_defaults"),
            size: super::river::VERTEX_LAYOUT.array_stride,
            usage: wgpu::BufferUsages::VERTEX,
            mapped_at_creation: false,
        });
        let foam = cache
            .foam
            .take()
            .unwrap_or_else(|| FoamCompute::new(device, gpu.pipeline_cache()));
        Self {
            cache,
            parameters: None,
            bindings: HashMap::new(),
            foam_jobs: Vec::new(),
            sampler,
            ocean_sampler,
            flat_hydrology,
            flat_ocean,
            grid_vertex_defaults,
            grids: WaterGridCache::new(WATER_GRID_CACHE_BYTES),
            oceans: HashMap::new(),
            epoch: gpu.gpu_context().epoch(),
            ocean_budget,
            frame: 0,
            demand: Default::default(),
            foam,
            foam_frames: Vec::new(),
        }
    }

    pub(super) fn upload_parameters(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        bytes: &[u8],
    ) -> Result<(wgpu::Buffer, wgpu::Buffer), WgpuRenderError> {
        let size = bytes.len() as u64;
        self.demand.observe(size);
        let capacity = size
            .next_power_of_two()
            .min(gpu.device().limits().max_buffer_size);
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
                size: capacity,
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

    pub(super) fn begin_frame(&mut self, world: &World) {
        let limit = nara_render_core::gpu::RenderMemoryPressure::budget(world)
            .resolved_ocean_budget_bytes();
        self.ocean_budget.set_limit(limit);

        self.oceans.retain(|&entity, maps| {
            world.get_entity(entity).is_ok_and(|entity| {
                entity.get::<Water3d>().is_some_and(Water3d::has_surface)
                    && self.frame.saturating_sub(maps.last_use) <= OCEAN_IDLE_FRAMES
            })
        });
        self.begin_bindings();
    }

    pub(super) fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        for maps in self.oceans.values_mut() {
            maps.finish_target(frame, submitted);
        }
    }

    pub(super) fn grid(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        key: GridKey,
    ) -> Result<&WaterGrid, WgpuRenderError> {
        self.grids.get_or_create(key, || WaterGrid::new(gpu, key))
    }

    pub(super) fn finish_frame(&mut self, submitted: bool) {
        // A frame without visible water never visits foam_targets.
        if self.ocean_budget.used() > self.ocean_budget.limit()
            && self.oceans.values().all(|map| map.last_use != self.frame)
        {
            self.plan_oceans(&[]);
        }
        if self.demand.release(
            submitted,
            self.parameters.as_ref().map_or(0, wgpu::Buffer::size),
            crate::GpuRetentionPolicy::TRANSIENT,
        ) {
            self.parameters = None;
            self.bindings.clear();
        }
        if submitted {
            self.frame = self.frame.saturating_add(1);
        }
        self.grids.finish_frame();
        self.cache.lighting.finish_frame();
        // Successful targets are published by finish_target after extraction settles.
        if !submitted {
            for maps in self.oceans.values_mut() {
                maps.discard_unsubmitted();
            }
        }
    }

    fn plan_oceans(&mut self, pending: &[PendingWater]) {
        if self.oceans.is_empty()
            || (self.ocean_budget.used() <= self.ocean_budget.limit()
                && pending
                    .iter()
                    .all(|draw| draw.spectrum.is_none() || self.oceans.contains_key(&draw.entity)))
        {
            return;
        }
        let demand = pending.iter().filter_map(|draw| {
            draw.spectrum
                .map(|s| (draw.entity, OceanMaps::bytes(s.resolution)))
        });
        let residents = self
            .oceans
            .iter()
            .map(|(&entity, maps)| (entity, maps.last_use, &maps.reservation));
        let victims = ocean_evictions(&self.ocean_budget, self.frame, residents, demand);
        if !victims.is_empty() {
            for entity in victims {
                self.oceans.remove(&entity);
            }
        }
    }

    pub(super) fn admit_ocean(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        entity: Entity,
        config: OceanSpectrumConfig,
    ) -> bool {
        // FFT writes displacement and normals together. Keep one-output foam
        // and the Gerstner fallback available on a one-slot device.
        if !gpu
            .gpu_context()
            .capabilities()
            .supports_compute_storage_textures_count(2)
        {
            return false;
        }
        if self
            .oceans
            .get(&entity)
            .is_some_and(|maps| maps.resolution != config.resolution)
        {
            self.oceans.remove(&entity);
        }
        self.cache.ocean_compute.is_some() || super::ocean::admit(gpu.gpu_context().into()).is_ok()
    }

    fn prepare_ocean_maps(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        entity: Entity,
        config: OceanSpectrumConfig,
    ) -> bool {
        if !self.oceans.contains_key(&entity) {
            let bytes = OceanMaps::bytes(config.resolution);
            let Some(reservation) = self.ocean_budget.reserve(bytes) else {
                return false;
            };
            let compute = self
                .cache
                .ocean_compute
                .get_or_insert_with(|| OceanCompute::new(gpu.device()));
            for i in 0..OceanCompute::ENTRIES.len() {
                compute.ensure(gpu.device(), gpu.pipeline_cache(), i);
            }
            self.oceans.insert(
                entity,
                OceanMaps::new(gpu, compute, config.resolution, reservation),
            );
        }
        let maps = self.oceans.get_mut(&entity).expect("admitted ocean");
        maps.last_use = self.frame;
        true
    }

    pub(super) fn ocean(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        entity: Entity,
        uniform: OceanUniform,
        parameters: (&wgpu::Buffer, u64),
    ) -> &OceanMaps {
        let maps = self.oceans.get_mut(&entity).expect("admitted ocean");
        gpu.retain_for_submission(maps.reservation.clone());
        maps.update(
            gpu,
            self.cache
                .ocean_compute
                .as_ref()
                .expect("ocean compute pipelines"),
            uniform,
            parameters,
        );
        maps
    }

    pub(super) fn has_wake_history(&self, view: RenderViewId) -> bool {
        self.foam_frames.iter().any(|frame| {
            frame.view == view
                && frame.residency.is_live()
                && frame.tiles.iter().any(|tile| tile.wake_lifetime > 0.0)
        })
    }

    pub(super) fn foam_targets(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        (view, view_mask, layers): (RenderViewId, RenderLayers, u32),
        pending: &mut [PendingWater],
        reset_geometry: bool,
    ) -> Result<FoamTargets, WgpuRenderError> {
        // The first submission and a world switch have no prior begin_frame.
        // Settle FFT residency before selecting foam history or packing uniforms.
        if let Some(draw) = pending.first() {
            self.ocean_budget
                .set_limit(draw.foam_pose.ocean_budget_bytes);
        }
        self.plan_oceans(pending);
        for (index, draw) in pending.iter_mut().enumerate() {
            if let Some(config) = draw.spectrum
                && !self.prepare_ocean_maps(gpu, draw.entity, config)
            {
                draw.spectrum = None;
                draw.uniform.control[0] = 0;
                draw.foam.layers[2] = 0;
            }
            let layer = (index as u32).min(layers);
            draw.foam.layers[0] = layer;
            draw.uniform.control[1] = if layer < layers { layer } else { 0 };
        }
        let fallback = || FoamTargets {
            current: self.flat_ocean.clone(),
            previous: self.flat_ocean.clone(),
            current_residency: GpuAllocationId::UNTRACKED,
            previous_residency: None,
            writable: false,
        };
        if layers == 0 {
            return Ok(fallback());
        }
        let pending = &mut pending[..layers as usize];
        let backend = gpu.gpu_context().adapter().get_info().backend;
        let [pair] = match gpu.prepare_history_group(
            view,
            [(
                FOAM_LABEL,
                foam_descriptor(layers, Some(backend)),
                reset_geometry,
            )],
        ) {
            Ok(pairs) => pairs,
            Err(WgpuRenderError::TargetsBusy) => {
                for draw in pending.iter_mut() {
                    draw.uniform.control[1] = 0;
                }
                return Ok(fallback());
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
        self.foam_frames.retain(|frame| frame.residency.is_live());
        if pair.history_valid
            && let Some(previous) = &targets.previous_residency
            && let Some(frame) = self
                .foam_frames
                .iter()
                .find(|frame| frame.residency == *previous && frame.view_mask == view_mask)
        {
            for draw in pending.iter_mut() {
                if let Some((index, tile)) = frame.tiles.iter().enumerate().find(|(_, tile)| {
                    tile.entity == draw.entity && tile.pose.matches(draw.foam_pose)
                }) {
                    // An idle layer was never written. Never read its stale texels when a source returns.
                    if !tile.is_fft && tile.wake_lifetime == 0.0 {
                        continue;
                    }
                    draw.wake_lifetime = super::foam::wake_lifetime(&draw.foam, tile.wake_lifetime);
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
            .position(|frame| frame.residency == targets.current_residency)
        {
            &mut self.foam_frames[index]
        } else {
            self.foam_frames.push(FoamFrame {
                view,
                residency: targets.current_residency,
                view_mask,
                tiles: Vec::new(),
            });
            self.foam_frames.last_mut().expect("current foam frame")
        };
        // Associate coordinates with the writable lease. A rejected encoder never publishes
        // that lease as previous, so a retry cannot read this frame's uncommitted region.
        for draw in pending.iter_mut() {
            if draw.spectrum.is_none() && draw.wake_lifetime == 0.0 {
                draw.uniform.control[1] = 0;
            }
        }
        frame.view = view;
        frame.view_mask = view_mask;
        frame.tiles.clear();
        frame.tiles.extend(pending.iter().map(|draw| FoamTile {
            entity: draw.entity,
            pose: draw.foam_pose,
            region: draw.absolute_foam_region,
            is_fft: (draw.foam.layers[2] & 1) != 0,
            wake_lifetime: draw.wake_lifetime,
        }));
        Ok(targets)
    }
}

pub(super) fn foam_descriptor(
    layers: u32,
    backend: Option<wgpu::Backend>,
) -> PooledTextureDescriptor {
    let extent = Extent2d {
        width: FOAM_SIZE,
        height: FOAM_SIZE,
    };
    let mut descriptor = PooledTextureDescriptor::target(extent, OCEAN_FORMAT);
    descriptor.size.depth_or_array_layers = backend.map_or(layers, |backend| {
        nara_render_core::gpu::gl_safe_d2_array_layers(backend, FOAM_SIZE, FOAM_SIZE, layers)
    });
    descriptor.view_dimension = Some(ARRAY_VIEW);
    descriptor.usage = OCEAN_TEXTURE_USAGE | wgpu::TextureUsages::COPY_SRC;
    descriptor
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct WaterBindingKey {
    pub(super) textures: [wgpu::TextureView; 8],
    pub(super) residency: [Option<GpuAllocationId>; 7],
}
impl WaterGpu {
    pub(super) fn begin_bindings(&mut self) {
        self.foam_jobs.clear();
        self.bindings
            .retain(|key, _| key.residency.iter().flatten().all(|id| id.is_live()));
    }
    pub(super) fn bind(
        &mut self,
        device: &wgpu::Device,
        parameters: &wgpu::Buffer,
        key: WaterBindingKey,
    ) -> WaterBindings {
        if let Some(hit) = self.bindings.get_mut(&key) {
            hit.last_used = self.frame;
            return hit.clone();
        }
        if self.bindings.len() >= 256
            && let Some(old) = self
                .bindings
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
        {
            self.bindings.remove(&old);
        }
        let binding = WaterBindings::new(device, self, parameters, &key.textures);
        self.bindings.insert(key, binding.clone());
        binding
    }
}
#[derive(Clone)]
pub(super) struct WaterBindings {
    last_used: u64,
    pub(super) group: wgpu::BindGroup,
    pub(super) foam: wgpu::BindGroup,
}

impl WaterBindings {
    pub(super) fn new(
        device: &wgpu::Device,
        state: &WaterGpu,
        parameters: &wgpu::Buffer,
        textures: &[wgpu::TextureView; 8],
    ) -> Self {
        let [
            color,
            depth,
            reflection,
            displacement,
            normal,
            foam,
            previous,
            hydrology,
        ] = textures;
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
            texture_entry(10, hydrology),
        ];
        let group = bind_group(device, WATER_LABEL, &state.cache.surface_layout, &entries);
        let compute = bind_group(
            device,
            FOAM_LABEL,
            &state.foam.layout,
            &[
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
        );
        Self {
            last_used: state.frame,
            group,
            foam: compute,
        }
    }
}

pub(super) struct WaterUploadLayout {
    pub(super) stride: usize,
    pub(super) foam: usize,
    pub(super) ocean: usize,
    pub(super) wakes: usize,
}

impl WaterUploadLayout {
    pub(super) fn new(limits: &wgpu::Limits) -> Self {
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

    pub(super) fn pack(&self, draw: &PendingWater, bytes: &mut [u8]) {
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

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use super::*;

    #[test]
    fn dual_fft_shrink_keeps_the_reusable_map_while_both_submissions_are_charged() {
        let mut world = World::new();
        let mut ids = [world.spawn_empty().id(), world.spawn_empty().id()];
        ids.sort();
        let [a, b] = ids;
        let bytes = OceanMaps::bytes(256);
        let mut budget = GpuByteBudget::new(96 << 20);
        let maps = ids.map(|_| budget.reserve(bytes).unwrap());
        let submitted = maps.clone();
        budget.set_limit(16 << 20);
        let victims = ocean_evictions(
            &budget,
            2,
            [(a, 1, &maps[0]), (b, 1, &maps[1])].into_iter(),
            [(a, bytes), (b, bytes)].into_iter(),
        );
        assert_eq!(victims, [a]);
        let [removed, kept] = maps;
        drop(removed);
        assert_eq!(budget.used(), 2 * bytes);
        assert!(budget.reserve(bytes).is_none());
        drop(submitted);
        assert_eq!(budget.used(), kept.bytes());
    }

    #[test]
    fn water_extraction_captures_ocean_limits_without_resetting_foam() {
        use nara_render_core::gpu::RenderBudgetPreset::*;
        let mut world = World::new();
        let water = Water3d::default();
        let surface = crate::gpu::Surface::new(
            world.spawn(water).id(),
            water,
            nara_core::Affine3A::IDENTITY,
        )
        .unwrap();
        let mut path = super::super::foam::FoamPosePath::default();
        let mut capture = |world: &World| path.capture(world, &surface, Default::default());
        world.insert_resource(RenderMemoryBudget::for_preset(Desktop));
        let desktop = capture(&world);
        assert_eq!(desktop.ocean_budget_bytes, 96 << 20);
        world.insert_resource(RenderMemoryBudget::for_preset(CompactTbdr));
        let compact = capture(&world);
        assert_eq!(compact.ocean_budget_bytes, 16 << 20);
        assert!(desktop.matches(compact));
        use nara_core::MemoryPressureLevel::*;
        for (pressure, mib) in [(Elevated, 8), (Critical, 4), (Nominal, 16)] {
            world.insert_resource(nara_render_core::gpu::RenderMemoryPressure(pressure));
            assert_eq!(capture(&world).ocean_budget_bytes, mib << 20);
        }
        world
            .resource_mut::<RenderMemoryBudget>()
            .ocean_budget_bytes = Some(0);
        assert_eq!(capture(&world).ocean_budget_bytes, 0);
    }

    #[test]
    fn authored_water_and_gpu_grids_resolve_identically() {
        for (input, finite, ocean) in [
            (0, 2, 16),
            (17, 17, 20),
            (32, 32, 32),
            (127, 127, 128),
            (u32::MAX, 256, 128),
        ] {
            for (infinite, expected) in [(false, finite), (true, ocean)] {
                let water = Water3d::default()
                    .with_infinite_ocean(infinite)
                    .with_subdivisions(input);
                assert_eq!(GridKey::new(water).resolution, expected);
                for tier in nara_render_data::RenderQualityTier::ALL {
                    let scaled = water.with_quality_tier(tier);
                    assert_eq!(GridKey::new(scaled).resolution, scaled.subdivisions);
                }
            }
        }
    }

    fn finite_grid(subdivisions: u32) -> GridKey {
        GridKey::new(Water3d {
            subdivisions,
            ..Water3d::default()
        })
    }

    #[test]
    fn water_grid_cache_evicts_least_recently_used_and_pins_current_frame() {
        let older = finite_grid(128);
        let recent = finite_grid(129);
        let incoming = finite_grid(130);
        let large = finite_grid(256);
        let budget = recent.bytes() + incoming.bytes();
        let mut grids = WaterGridCache::new(budget);

        for key in [older, recent] {
            grids
                .get_or_create(key, || Ok::<_, Infallible>(10))
                .unwrap();
        }
        grids.finish_frame();
        assert_eq!(
            *grids
                .get_or_create(older, || Ok::<_, Infallible>(20))
                .unwrap(),
            10
        );
        grids.finish_frame();

        grids
            .get_or_create(incoming, || Ok::<_, Infallible>(30))
            .unwrap();
        assert!(!grids.entries.iter().any(|(key, _)| *key == recent));
        grids
            .get_or_create(large, || Ok::<_, Infallible>(40))
            .unwrap();
        assert_eq!(grids.bytes, incoming.bytes() + large.bytes());
        assert_eq!(
            *grids
                .get_or_create(incoming, || Ok::<_, Infallible>(50))
                .unwrap(),
            30
        );
        grids.finish_frame();
        assert_eq!(grids.bytes, incoming.bytes());
        assert_eq!(grids.entries.len(), 1);
    }

    #[test]
    fn water_grid_cache_bounds_residency_across_all_finite_subdivisions() {
        let mut grids = WaterGridCache::new(WATER_GRID_CACHE_BYTES);
        for subdivisions in 2..=256 {
            let key = finite_grid(subdivisions);
            grids
                .get_or_create(key, || Ok::<_, Infallible>(()))
                .unwrap();
            grids.finish_frame();
            assert!(grids.bytes <= WATER_GRID_CACHE_BYTES);
        }
        assert!(!grids.entries.iter().any(|(key, _)| *key == finite_grid(2)));
        assert!(
            grids
                .entries
                .iter()
                .any(|(key, _)| *key == finite_grid(256))
        );
    }
}
