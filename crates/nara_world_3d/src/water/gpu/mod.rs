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
    shader::builtin::{WATER_3D, WATER_REACTIVE},
};

use super::{
    OceanSpectrumConfig, PendingWater, Water3d, WaterUniform,
    foam::{FOAM_LABEL, FoamCompute, FoamPose, FoamUniform, relative_region},
    ocean::{OceanCompute, OceanMaps, OceanUniform},
    wake::{WakeCompute, WakeDomainPool},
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

mod bindings;
mod foam_targets;
mod grid;
mod pipelines;
pub(super) use bindings::*;
pub(super) use foam_targets::*;
pub(super) use grid::*;
pub(super) use pipelines::*;
pub(super) struct WaterGpu {
    pub(super) epoch: nara_render_core::gpu::GpuEpoch,
    pub(super) cache: WaterPipelineCache,
    parameters: Option<wgpu::Buffer>,
    reactive_view: wgpu::Buffer,
    pub(super) bindings: HashMap<WaterBindingKey, WaterBindings>,
    pub(super) reactive_bindings: HashMap<WaterReactiveBindingKey, WaterReactiveBinding>,
    pub(super) foam_jobs: Vec<(wgpu::BindGroup, [u32; 2], u32)>,
    sampler: wgpu::Sampler,
    ocean_sampler: wgpu::Sampler,
    pub(super) flat_ocean: wgpu::TextureView,
    pub(super) flat_hydrology: wgpu::TextureView,
    pub(super) grid_vertex_defaults: wgpu::Buffer,
    grids: WaterGridCache<WaterGrid>,
    demand: crate::gpu::retention::BufferDemand,
    pub(super) oceans: HashMap<Entity, OceanMaps>,
    pub(super) ocean_budget: GpuByteBudget,
    pub(super) frame: u64,
    pub(super) foam: FoamCompute,
    pub(super) foam_frames: Vec<FoamFrame>,
    pub(super) wake: WakeCompute,
    pub(super) wake_pool: WakeDomainPool,
    pub(super) admitted_surfaces: HashSet<(PipelineKey, bool)>,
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
        let anisotropy_clamp = if gpu
            .gpu_context()
            .adapter()
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::ANISOTROPIC_FILTERING)
        {
            4
        } else {
            1
        };
        let ocean_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_ocean_repeat"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            anisotropy_clamp,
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
        let reactive_view = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_water3d_reactive_view"),
            size: size_of::<WaterReactiveViewUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let foam = cache
            .foam
            .take()
            .unwrap_or_else(|| FoamCompute::new(device, gpu.pipeline_cache()));
        let wake = cache
            .wake
            .take()
            .unwrap_or_else(|| WakeCompute::new(device, gpu.pipeline_cache()));
        Self {
            cache,
            parameters: None,
            reactive_view,
            bindings: HashMap::new(),
            reactive_bindings: HashMap::new(),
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
            wake,
            wake_pool: WakeDomainPool::new(20 << 20),
            admitted_surfaces: HashSet::new(),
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
            self.reactive_bindings.clear();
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

    pub(super) fn upload_reactive_view(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        uniform: &WaterReactiveViewUniform,
    ) -> Result<(), WgpuRenderError> {
        let bytes = bytemuck::bytes_of(uniform);
        let source = gpu.upload_buffer(
            "nara_water3d_reactive_view_upload",
            wgpu::BufferUsages::COPY_SRC,
            bytes,
        )?;
        gpu.encoder()
            .copy_buffer_to_buffer(&source, 0, &self.reactive_view, 0, bytes.len() as u64);
        Ok(())
    }

    pub(super) fn begin_frame(&mut self, world: &World) {
        let budget = nara_render_core::gpu::RenderMemoryPressure::budget(world);
        let limit = budget.resolved_ocean_budget_bytes();
        self.ocean_budget.set_limit(limit);
        self.wake_pool
            .budget
            .set_limit(crate::water::wake::wake_preset_caps(budget.preset).budget_bytes);

        self.oceans.retain(|&entity, maps| {
            world.get_entity(entity).is_ok_and(|entity| {
                entity.get::<Water3d>().is_some_and(Water3d::has_surface)
                    && self.frame.saturating_sub(maps.last_use) <= OCEAN_IDLE_FRAMES
            })
        });
        self.wake_pool.clear_stepped();
        self.wake_pool
            .prune_idle(self.frame, crate::GpuRetentionPolicy::TRANSIENT);
        self.begin_bindings();
    }

    pub(super) fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        for maps in self.oceans.values_mut() {
            maps.finish_target(frame, submitted);
        }
        let target = (frame.target().logical_id(), frame.presentation_stamp());
        self.wake_pool.finish_target(target, submitted, self.frame);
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
            self.reactive_bindings.clear();
        }
        let committed_frame = self.frame;
        if submitted {
            self.frame = self.frame.saturating_add(1);
        }
        self.wake_pool.finish_frame(submitted, committed_frame);
        self.grids.finish_frame();
        self.cache.lighting.finish_frame();
        // Successful targets are published by finish_target after extraction settles.
        if !submitted {
            for maps in self.oceans.values_mut() {
                maps.discard_unsubmitted();
            }
        }
    }

    pub(super) fn plan_oceans(&mut self, pending: &[PendingWater]) {
        let demand = pending.iter().filter_map(|draw| {
            draw.spectrum
                .map(|s| (draw.entity, OceanMaps::bytes(s.resolution)))
        });
        self.plan_oceans_for_demand(demand);
    }

    pub(super) fn plan_oceans_for_demand(&mut self, demand: impl Iterator<Item = (Entity, u64)>) {
        let demand: Vec<_> = demand.collect();
        if self.oceans.is_empty()
            || (self.ocean_budget.used() <= self.ocean_budget.limit()
                && demand
                    .iter()
                    .all(|(entity, _)| self.oceans.contains_key(entity)))
        {
            return;
        }
        let residents = self
            .oceans
            .iter()
            .map(|(&entity, maps)| (entity, maps.last_use, &maps.reservation));
        let victims = ocean_evictions(
            &self.ocean_budget,
            self.frame,
            residents,
            demand.into_iter(),
        );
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

    pub(super) fn prepare_ocean_maps(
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
}
#[cfg(test)]
mod tests {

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
    fn compact_tbdr_ocean_switch_and_multiview_protection_use_plan_and_frame_stamp() {
        // 10B-8 Scenario 3:
        // (a) CompactTbdr 16 MiB budget switching from Ocean A (last_use = frame 1) to Ocean B
        //     on frame 2: plan_oceans_for_demand must evict idle Ocean A so Ocean B fits!
        let mut world = World::new();
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();
        let bytes = OceanMaps::bytes(256);
        let budget = GpuByteBudget::new(16 << 20);
        assert!(bytes < (16 << 20) && 2 * bytes > (16 << 20));
        let res_a = budget.reserve(bytes).expect("Ocean A fits in 16 MiB");
        assert!(
            budget.reserve(bytes).is_none(),
            "without plan_oceans eviction, Ocean B starves on CompactTbdr 16 MiB"
        );
        let victims = ocean_evictions(
            &budget,
            2,
            [(a, 1, &res_a)].into_iter(),
            [(b, bytes)].into_iter(),
        );
        assert_eq!(victims, vec![a], "idle Ocean A must be evicted for Ocean B");
        drop(res_a);
        let res_b = budget
            .reserve(bytes)
            .expect("Ocean B fits immediately after plan_oceans evicts idle Ocean A");

        // (b) Multi-view same-frame protection: View 1 computes Ocean B on frame 2 with
        //     last_use = 2 (NOT 0!). View 2 runs plan_oceans for Ocean A on frame 2 ->
        //     Ocean B MUST NOT be evicted mid-frame!
        let midframe_victims = ocean_evictions(
            &budget,
            2,
            [(b, 2, &res_b)].into_iter(),
            [(a, bytes)].into_iter(),
        );
        assert!(
            midframe_victims.is_empty(),
            "View 1's freshly computed Ocean B (last_use == frame) must be protected from View 2 eviction"
        );

        // Contrast with the old bug where compute() left last_use = 0 on frame 2:
        let buggy_victims = ocean_evictions(
            &budget,
            2,
            [(b, 0, &res_b)].into_iter(),
            [(a, bytes)].into_iter(),
        );
        assert_eq!(
            buggy_victims,
            vec![b],
            "stale last_use=0 would have caused mid-frame eviction"
        );
        drop(res_b);
    }
}
