use std::{collections::HashMap, hash::Hash, num::NonZeroU64};

use bytemuck::{Pod, Zeroable};
use nara_render_3d::{RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::{
    RenderPresentationStamp, RenderTarget,
    gpu::{
        GpuAllocationId, GpuByteBudget, GpuByteReservation, GpuEpoch, RenderBudgetPreset,
        WgpuRenderError, bind_group,
    },
};

pub(crate) type TargetKey = (RenderTarget, RenderPresentationStamp);

use crate::{
    gpu::{
        PipelineKey, WorldLighting, compute_pipeline, immutable_buffer, shader_module,
        texture_entry, texture_layout,
    },
    shader::builtin::{
        SHALLOW_WATER_3D, SHALLOW_WATER_REACTIVE, SHALLOW_WATER_SWE,
        SHALLOW_WATER_SWE_COMPUTE_THETA_WORKGROUP_SIZE, SHALLOW_WATER_SWE_INIT_FILL_WORKGROUP_SIZE,
        SHALLOW_WATER_SWE_REDUCE_CFL_WORKGROUP_SIZE, SHALLOW_WATER_SWE_STEP_SWE_WORKGROUP_SIZE,
        dispatch,
    },
};

use super::solver_cpu::BedBakeKey;

pub(super) const LABEL: &str = "nara_shallow_water3d";
pub(super) const REACTIVE_LABEL: &str = "nara_shallow_water3d_reactive";
pub(super) const SWE_LABEL: &str = "nara_shallow_water_swe";
pub(super) const MAX_SWE_SOURCES: usize = 32;
const STATE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba32Float;
const BED_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R32Float;
const THETA_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R32Float;
const NON_FILTERABLE: wgpu::TextureSampleType =
    wgpu::TextureSampleType::Float { filterable: false };

/// Identifies a texture view paired with its optional renderer allocation token.
/// Persistent bind-group caches only retain entries whose residency tokens are tracked and live;
/// `None` / `UNTRACKED` views always bypass persistent caching so external or unpooled views
/// never alias stale bind groups or leak across frames.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ScopedViewBindKey<V = wgpu::TextureView> {
    pub(crate) view: V,
    pub(crate) allocation: Option<GpuAllocationId>,
}

impl<V> ScopedViewBindKey<V> {
    #[must_use]
    pub(crate) const fn new(view: V, allocation: Option<GpuAllocationId>) -> Self {
        Self { view, allocation }
    }

    #[must_use]
    pub(crate) fn is_cacheable(&self) -> bool {
        is_cacheable_allocation(self.allocation)
    }
}

#[must_use]
pub(crate) fn is_cacheable_allocation(id: Option<GpuAllocationId>) -> bool {
    id.is_some_and(|id| id != GpuAllocationId::UNTRACKED && id.is_live())
}

pub(crate) struct ScopedBindGroupCache<K, V = wgpu::BindGroup> {
    entries: HashMap<K, (V, u64)>,
    capacity: usize,
    clock: u64,
}

impl<K, V> Default for ScopedBindGroupCache<K, V> {
    fn default() -> Self {
        Self::new(64)
    }
}

impl<K, V> ScopedBindGroupCache<K, V> {
    #[must_use]
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            capacity,
            clock: 0,
        }
    }

    pub(crate) fn retain(&mut self, mut f: impl FnMut(&K, &mut V) -> bool) {
        self.entries.retain(|k, (v, _)| f(k, v));
    }

    #[allow(dead_code)]
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.clock = 0;
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

impl<K: Eq + Hash + Clone, V: Clone> ScopedBindGroupCache<K, V> {
    pub(crate) fn get_or_create(
        &mut self,
        key: K,
        cacheable: bool,
        create: impl FnOnce() -> V,
    ) -> V {
        if !cacheable {
            return create();
        }
        self.clock = self.clock.wrapping_add(1);
        let stamp = self.clock;
        if let Some((hit, last_used)) = self.entries.get_mut(&key) {
            *last_used = stamp;
            return hit.clone();
        }
        let value = create();
        if self.capacity > 0 {
            while self.entries.len() >= self.capacity {
                let Some(oldest_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, (_, used))| *used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.entries.remove(&oldest_key);
            }
            self.entries.insert(key, (value.clone(), stamp));
        }
        value
    }
}

/// Appends `bytes` into a submission-scoped upload scratch buffer at an offset aligned to
/// `alignment` (and pads the buffer end to `COPY_BUFFER_ALIGNMENT`), returning `(offset, len)`.
pub(crate) fn push_aligned_bytes(
    buf: &mut Vec<u8>,
    bytes: &[u8],
    alignment: usize,
) -> Result<(u64, u64), WgpuRenderError> {
    if bytes.is_empty() {
        return Err(WgpuRenderError::Capacity("empty aligned upload slice"));
    }
    let copy_align = wgpu::COPY_BUFFER_ALIGNMENT as usize;
    let align = alignment.max(copy_align);
    let start = buf
        .len()
        .checked_next_multiple_of(align)
        .ok_or(WgpuRenderError::Capacity("aligned upload slice"))?;
    let end = start
        .checked_add(bytes.len())
        .ok_or(WgpuRenderError::Capacity("aligned upload slice"))?;
    let padded_end = end
        .checked_next_multiple_of(copy_align)
        .ok_or(WgpuRenderError::Capacity("aligned upload slice"))?;
    if padded_end > u32::MAX as usize {
        return Err(WgpuRenderError::Capacity("aligned upload slice"));
    }
    buf.resize(start, 0);
    buf.extend_from_slice(bytes);
    buf.resize(padded_end, 0);
    Ok((start as u64, bytes.len() as u64))
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub(super) struct SweParams {
    pub grid: [u32; 4],     // (N, source_count, boundary_mode, init_mode)
    pub spacing: [f32; 4],  // (dx, dz, gravity, manning_n)
    pub timing: [f32; 4],   // (dt_frame, dry_eps, boundary_stage, max_vel)
    pub init_a: [f32; 4],   // (param_a, param_b, split_local, split_axis_x)
    pub cfl_hint: [f32; 4], // (min_speed_floor from ConstantStage & sources, 0, 0, 0)
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub(super) struct SweSourceGpu {
    pub pos_radius: [f32; 4],
    pub vel_foam: [f32; 4],
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub(super) struct ShallowWaterUniform {
    pub relative_from_local: [[f32; 4]; 4],
    pub normal_from_local: [[f32; 4]; 3],
    pub region: nara_render_core::gpu::RegionUniform,
    pub attachment: [f32; 4],
    pub domain: [f32; 4],
    pub shallow_color: [f32; 4],
    pub deep_color: [f32; 4],
    pub absorption: [f32; 4],
    pub foam_color: [f32; 4],
    pub sky_horizon: [f32; 4],
    pub sky_zenith: [f32; 4],
    pub cloud_shadow_bounds: [f32; 4],
    pub cloud_shadow_direction: [f32; 4],
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub(super) struct ReactiveViewUniform {
    pub world_to_clip: [[f32; 4]; 4],
    pub clip_to_world: [[f32; 4]; 4],
    pub forward_exposure: [f32; 4],
    pub sun_direction: [f32; 4],
    pub sun_radiance: [f32; 4],
}

const _: () = {
    assert!(size_of::<SweParams>() == 80);
    assert!(size_of::<SweSourceGpu>() == 32);
    assert!(size_of::<ShallowWaterUniform>() == 304);
};

#[derive(Clone, Copy, Debug)]
pub(super) struct ShallowPresetCaps {
    pub max_resolution: u32,
    pub max_domains: usize,
    pub budget_bytes: u64,
}

#[must_use]
pub(super) const fn shallow_preset_caps(preset: RenderBudgetPreset) -> ShallowPresetCaps {
    match preset {
        RenderBudgetPreset::CompactTbdr => ShallowPresetCaps {
            max_resolution: 128,
            max_domains: 2,
            budget_bytes: 2 << 20,
        },
        RenderBudgetPreset::BalancedUma => ShallowPresetCaps {
            max_resolution: 256,
            max_domains: 4,
            budget_bytes: 10 << 20,
        },
        RenderBudgetPreset::Desktop => ShallowPresetCaps {
            max_resolution: 512,
            max_domains: 8,
            budget_bytes: 24 << 20,
        },
    }
}

fn init_layout_entries() -> [wgpu::BindGroupLayoutEntry; 3] {
    let compute = wgpu::ShaderStages::COMPUTE;
    [
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: compute,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(size_of::<SweParams>() as u64),
            },
            count: None,
        },
        texture_layout(2, compute, NON_FILTERABLE, wgpu::TextureViewDimension::D2),
        wgpu::BindGroupLayoutEntry {
            binding: 4,
            visibility: compute,
            ty: wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format: STATE_FORMAT,
                view_dimension: wgpu::TextureViewDimension::D2,
            },
            count: None,
        },
    ]
}

fn cfl_layout_entries() -> [wgpu::BindGroupLayoutEntry; 4] {
    let compute = wgpu::ShaderStages::COMPUTE;
    [
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: compute,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(size_of::<SweParams>() as u64),
            },
            count: None,
        },
        texture_layout(3, compute, NON_FILTERABLE, wgpu::TextureViewDimension::D2),
        wgpu::BindGroupLayoutEntry {
            binding: 5,
            visibility: compute,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: false },
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(16),
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 6,
            visibility: compute,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: false },
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(96),
            },
            count: None,
        },
    ]
}

fn theta_layout_entries() -> [wgpu::BindGroupLayoutEntry; 5] {
    let compute = wgpu::ShaderStages::COMPUTE;
    [
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: compute,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(size_of::<SweParams>() as u64),
            },
            count: None,
        },
        texture_layout(2, compute, NON_FILTERABLE, wgpu::TextureViewDimension::D2),
        texture_layout(3, compute, NON_FILTERABLE, wgpu::TextureViewDimension::D2),
        wgpu::BindGroupLayoutEntry {
            binding: 7,
            visibility: compute,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(16),
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 8,
            visibility: compute,
            ty: wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format: THETA_FORMAT,
                view_dimension: wgpu::TextureViewDimension::D2,
            },
            count: None,
        },
    ]
}

fn step_layout_entries() -> [wgpu::BindGroupLayoutEntry; 7] {
    let compute = wgpu::ShaderStages::COMPUTE;
    [
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: compute,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(size_of::<SweParams>() as u64),
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: compute,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(size_of::<SweSourceGpu>() as u64),
            },
            count: None,
        },
        texture_layout(2, compute, NON_FILTERABLE, wgpu::TextureViewDimension::D2),
        texture_layout(3, compute, NON_FILTERABLE, wgpu::TextureViewDimension::D2),
        wgpu::BindGroupLayoutEntry {
            binding: 4,
            visibility: compute,
            ty: wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format: STATE_FORMAT,
                view_dimension: wgpu::TextureViewDimension::D2,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 7,
            visibility: compute,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(16),
            },
            count: None,
        },
        texture_layout(9, compute, NON_FILTERABLE, wgpu::TextureViewDimension::D2),
    ]
}

pub(super) fn surface_entries() -> [wgpu::BindGroupLayoutEntry; 5] {
    let vertex = wgpu::ShaderStages::VERTEX;
    let both = wgpu::ShaderStages::VERTEX_FRAGMENT;
    let fragment = wgpu::ShaderStages::FRAGMENT;
    [
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: both,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: wgpu::BufferSize::new(size_of::<ShallowWaterUniform>() as u64),
            },
            count: None,
        },
        texture_layout(1, vertex, NON_FILTERABLE, wgpu::TextureViewDimension::D2),
        texture_layout(2, vertex, NON_FILTERABLE, wgpu::TextureViewDimension::D2),
        texture_layout(3, fragment, NON_FILTERABLE, wgpu::TextureViewDimension::D2),
        texture_layout(
            4,
            fragment,
            wgpu::TextureSampleType::Depth,
            wgpu::TextureViewDimension::D2,
        ),
    ]
}

pub(super) fn reactive_entries() -> [wgpu::BindGroupLayoutEntry; 4] {
    let vertex = wgpu::ShaderStages::VERTEX;
    let both = wgpu::ShaderStages::VERTEX_FRAGMENT;
    [
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: both,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: wgpu::BufferSize::new(size_of::<ShallowWaterUniform>() as u64),
            },
            count: None,
        },
        texture_layout(1, vertex, NON_FILTERABLE, wgpu::TextureViewDimension::D2),
        texture_layout(2, vertex, NON_FILTERABLE, wgpu::TextureViewDimension::D2),
        wgpu::BindGroupLayoutEntry {
            binding: 3,
            visibility: vertex,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(size_of::<ReactiveViewUniform>() as u64),
            },
            count: None,
        },
    ]
}

pub(super) struct ShallowWaterGridIbo {
    pub indices: wgpu::Buffer,
    pub index_count: u32,
}

impl ShallowWaterGridIbo {
    fn build(gpu: &mut RenderFeature3dPrepare<'_, '_>, n: u32) -> Result<Self, WgpuRenderError> {
        let stride = n + 1;
        let mut indices = Vec::with_capacity((n * n * 6) as usize);
        for iz in 0..n {
            for ix in 0..n {
                let a = iz * stride + ix;
                let b = a + 1;
                let c = a + stride;
                let d = c + 1;
                indices.extend_from_slice(&[a, c, b, b, c, d]);
            }
        }
        Ok(Self {
            indices: immutable_buffer(
                gpu,
                "nara_shallow_water_grid_ibo",
                wgpu::BufferUsages::INDEX,
                bytemuck::cast_slice(&indices),
            )?,
            index_count: indices.len() as u32,
        })
    }
}

/// Per-target staged mutations for [`ShallowWaterDomainGpu`] so `TargetsBusy` encoder discards,
/// aborted submissions, or transient preparation errors roll back strictly the failed target's
/// state without corrupting sibling targets or committed residency/init state.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ShallowWaterStagedEntry {
    pub target: TargetKey,
    pub initialized: Option<bool>,
    pub reset_revision: Option<u32>,
    pub bed: Option<(BedBakeKey, Vec<f32>)>,
    pub touched: bool,
    pub stepped: bool,
}

impl ShallowWaterStagedEntry {
    fn new(target: TargetKey) -> Self {
        Self {
            target,
            initialized: None,
            reset_revision: None,
            bed: None,
            touched: false,
            stepped: false,
        }
    }
}

/// Pure CPU-testable committed/staged lifecycle tracker mirrored inside [`ShallowWaterDomainGpu`].
#[derive(Clone, Debug)]
pub(super) struct ShallowWaterDomainLifecycle {
    pub reset_revision: u32,
    pub initialized: bool,
    pub bed_key: Option<BedBakeKey>,
    pub bed: Vec<f32>,
    pub last_use: u64,
    pub staged: Vec<ShallowWaterStagedEntry>,
}

impl ShallowWaterDomainLifecycle {
    pub(super) fn new(resolution: u32, reset_revision: u32, frame: u64) -> Self {
        Self {
            reset_revision,
            initialized: false,
            bed_key: None,
            bed: vec![0.0; (resolution * resolution) as usize],
            last_use: frame,
            staged: Vec::new(),
        }
    }

    fn entry_mut(&mut self, target: TargetKey) -> &mut ShallowWaterStagedEntry {
        if let Some(pos) = self.staged.iter().position(|e| e.target == target) {
            return &mut self.staged[pos];
        }
        self.staged.push(ShallowWaterStagedEntry::new(target));
        self.staged.last_mut().expect("pushed staged entry")
    }

    pub(super) fn effective_initialized(&self) -> bool {
        self.staged
            .iter()
            .rev()
            .find_map(|e| e.initialized)
            .unwrap_or(self.initialized)
    }

    pub(super) fn effective_reset_revision(&self) -> u32 {
        self.staged
            .iter()
            .rev()
            .find_map(|e| e.reset_revision)
            .unwrap_or(self.reset_revision)
    }

    pub(super) fn effective_bed_key(&self) -> Option<BedBakeKey> {
        self.staged
            .iter()
            .rev()
            .find_map(|e| e.bed.as_ref().map(|(key, _)| *key))
            .or(self.bed_key)
    }

    pub(super) fn effective_bed(&self) -> &[f32] {
        self.staged
            .iter()
            .rev()
            .find_map(|e| e.bed.as_ref().map(|(_, bed)| bed.as_slice()))
            .unwrap_or(&self.bed)
    }

    pub(super) fn is_stepped(&self) -> bool {
        self.staged.iter().any(|e| e.stepped)
    }

    pub(super) fn is_touched(&self) -> bool {
        self.staged.iter().any(|e| e.touched)
    }

    pub(super) fn effective_last_use(&self, current_frame: u64) -> u64 {
        if self.is_touched() {
            current_frame
        } else {
            self.last_use
        }
    }

    pub(super) fn stage_bed(&mut self, target: TargetKey, key: BedBakeKey, bed: Vec<f32>) {
        self.entry_mut(target).bed = Some((key, bed));
    }

    pub(super) fn stage_step(&mut self, target: TargetKey, reset_revision: u32, stepped: bool) {
        let entry = self.entry_mut(target);
        entry.initialized = Some(true);
        entry.reset_revision = Some(reset_revision);
        if stepped {
            entry.stepped = true;
        }
    }

    pub(super) fn touch(&mut self, target: TargetKey) {
        self.entry_mut(target).touched = true;
    }

    pub(super) fn clear_stepped(&mut self) {
        for entry in &mut self.staged {
            entry.stepped = false;
        }
    }

    pub(super) fn finish_target(
        &mut self,
        target: TargetKey,
        submitted: bool,
        committed_frame: u64,
    ) {
        let mut idx = 0;
        while idx < self.staged.len() {
            if self.staged[idx].target == target {
                let entry = self.staged.remove(idx);
                if submitted {
                    if let Some(init) = entry.initialized {
                        self.initialized = init;
                    }
                    if let Some(rev) = entry.reset_revision {
                        self.reset_revision = rev;
                    }
                    if let Some((key, bed)) = entry.bed {
                        self.bed_key = Some(key);
                        self.bed = bed;
                    }
                    if entry.touched {
                        self.last_use = committed_frame;
                    }
                }
            } else {
                idx += 1;
            }
        }
    }

    pub(super) fn discard_unsubmitted(&mut self) {
        self.staged.clear();
    }
}

pub(super) struct SweComputePipelines {
    pub init_layout: wgpu::BindGroupLayout,
    pub cfl_layout: wgpu::BindGroupLayout,
    pub theta_layout: wgpu::BindGroupLayout,
    pub step_layout: wgpu::BindGroupLayout,
    pub init_pipeline: wgpu::ComputePipeline,
    pub cfl_pipeline: wgpu::ComputePipeline,
    pub theta_pipeline: wgpu::ComputePipeline,
    pub step_pipeline: wgpu::ComputePipeline,
}

type SurfaceCacheKey = ((ScopedViewBindKey, ScopedViewBindKey), GpuAllocationId);

pub(super) struct ShallowWaterDomainGpu {
    pub resolution: u32,
    pub lifecycle: ShallowWaterDomainLifecycle,
    pub reservation: GpuByteReservation,
    pub bed_tex: wgpu::Texture,
    pub bed_view: wgpu::TextureView,
    pub state_a_tex: wgpu::Texture,
    pub state_a_view: wgpu::TextureView,
    _state_b_tex: wgpu::Texture,
    _state_b_view: wgpu::TextureView,
    _theta_tex: wgpu::Texture,
    _theta_view: wgpu::TextureView,
    pub params_buf: wgpu::Buffer,
    pub sources_buf: wgpu::Buffer,
    _cfl_state_buf: wgpu::Buffer,
    pub indirect_buf: wgpu::Buffer,
    pub bg_init: wgpu::BindGroup,
    pub bg_cfl: wgpu::BindGroup,
    pub bg_theta_a: wgpu::BindGroup,
    pub bg_theta_b: wgpu::BindGroup,
    pub bg_a_to_b: wgpu::BindGroup,
    pub bg_b_to_a: wgpu::BindGroup,
    pub surface_groups: ScopedBindGroupCache<SurfaceCacheKey>,
    pub reactive_groups: ScopedBindGroupCache<(GpuAllocationId, GpuAllocationId)>,
}

impl ShallowWaterDomainGpu {
    pub(super) fn bytes(resolution: u32) -> u64 {
        let cells = u64::from(resolution) * u64::from(resolution);
        // 2x Rgba32Float (16 B each) + 1x R32Float bed (4 B) + 1x R32Float theta (4 B) + buffers.
        cells * (32 + 4 + 4) + 16_384
    }

    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        compute: &SweComputePipelines,
        resolution: u32,
        reset_revision: u32,
        frame: u64,
        reservation: GpuByteReservation,
    ) -> Self {
        let bed_tex = gpu.create_texture(&wgpu::TextureDescriptor {
            label: Some("nara_shallow_water_bed"),
            size: wgpu::Extent3d {
                width: resolution,
                height: resolution,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: BED_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let bed_view = bed_tex.create_view(&Default::default());
        let theta_tex = gpu.create_texture(&wgpu::TextureDescriptor {
            label: Some("nara_shallow_water_theta"),
            size: wgpu::Extent3d {
                width: resolution,
                height: resolution,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: THETA_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let theta_view = theta_tex.create_view(&Default::default());
        let make_state = |gpu: &mut RenderFeature3dPrepare<'_, '_>, label: &str| {
            gpu.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: resolution,
                    height: resolution,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: STATE_FORMAT,
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::STORAGE_BINDING
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
        };
        let state_a_tex = make_state(gpu, "nara_shallow_water_state_a");
        let state_b_tex = make_state(gpu, "nara_shallow_water_state_b");
        let state_a_view = state_a_tex.create_view(&Default::default());
        let state_b_view = state_b_tex.create_view(&Default::default());
        let params_buf = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_shallow_water_params"),
            size: size_of::<SweParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let sources_buf = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_shallow_water_sources"),
            size: (MAX_SWE_SOURCES * size_of::<SweSourceGpu>()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let cfl_state_buf = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_shallow_water_cfl"),
            size: 16,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let indirect_buf = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_shallow_water_indirect"),
            size: 96, // 8 * 12 bytes
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::INDIRECT
                | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let device = gpu.device();
        let bg_init = bind_group(
            device,
            "nara_swe_init",
            &compute.init_layout,
            &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params_buf.as_entire_binding(),
                },
                texture_entry(2, &bed_view),
                texture_entry(4, &state_a_view),
            ],
        );
        let bg_cfl = bind_group(
            device,
            "nara_swe_cfl",
            &compute.cfl_layout,
            &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params_buf.as_entire_binding(),
                },
                texture_entry(3, &state_a_view),
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: cfl_state_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: indirect_buf.as_entire_binding(),
                },
            ],
        );
        let bg_theta_a = bind_group(
            device,
            "nara_swe_theta_a",
            &compute.theta_layout,
            &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params_buf.as_entire_binding(),
                },
                texture_entry(2, &bed_view),
                texture_entry(3, &state_a_view),
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: cfl_state_buf.as_entire_binding(),
                },
                texture_entry(8, &theta_view),
            ],
        );
        let bg_theta_b = bind_group(
            device,
            "nara_swe_theta_b",
            &compute.theta_layout,
            &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params_buf.as_entire_binding(),
                },
                texture_entry(2, &bed_view),
                texture_entry(3, &state_b_view),
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: cfl_state_buf.as_entire_binding(),
                },
                texture_entry(8, &theta_view),
            ],
        );
        let bg_a_to_b = bind_group(
            device,
            "nara_swe_a_to_b",
            &compute.step_layout,
            &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: sources_buf.as_entire_binding(),
                },
                texture_entry(2, &bed_view),
                texture_entry(3, &state_a_view),
                texture_entry(4, &state_b_view),
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: cfl_state_buf.as_entire_binding(),
                },
                texture_entry(9, &theta_view),
            ],
        );
        let bg_b_to_a = bind_group(
            device,
            "nara_swe_b_to_a",
            &compute.step_layout,
            &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: sources_buf.as_entire_binding(),
                },
                texture_entry(2, &bed_view),
                texture_entry(3, &state_b_view),
                texture_entry(4, &state_a_view),
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: cfl_state_buf.as_entire_binding(),
                },
                texture_entry(9, &theta_view),
            ],
        );
        Self {
            resolution,
            lifecycle: ShallowWaterDomainLifecycle::new(resolution, reset_revision, frame),
            reservation,
            bed_tex,
            bed_view,
            state_a_tex,
            state_a_view,
            _state_b_tex: state_b_tex,
            _state_b_view: state_b_view,
            _theta_tex: theta_tex,
            _theta_view: theta_view,
            params_buf,
            sources_buf,
            _cfl_state_buf: cfl_state_buf,
            indirect_buf,
            bg_init,
            bg_cfl,
            bg_theta_a,
            bg_theta_b,
            bg_a_to_b,
            bg_b_to_a,
            surface_groups: ScopedBindGroupCache::default(),
            reactive_groups: ScopedBindGroupCache::default(),
        }
    }

    pub(super) fn upload_bed(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        bed: &[f32],
    ) -> Result<(), WgpuRenderError> {
        let n = self.resolution;
        let row_bytes = n * 4;
        let stride = row_bytes.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let mut padded = vec![0u8; (stride * n) as usize];
        for row in 0..n as usize {
            let src = bytemuck::cast_slice(&bed[row * n as usize..(row + 1) * n as usize]);
            let dst =
                &mut padded[row * stride as usize..row * stride as usize + row_bytes as usize];
            dst.copy_from_slice(src);
        }
        let upload = gpu.upload_buffer(
            "nara_shallow_water_bed_upload",
            wgpu::BufferUsages::COPY_SRC,
            &padded,
        )?;
        gpu.encoder().copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: &upload,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(n),
                },
            },
            self.bed_tex.as_image_copy(),
            wgpu::Extent3d {
                width: n,
                height: n,
                depth_or_array_layers: 1,
            },
        );
        Ok(())
    }

    pub(super) fn dispatch_compute(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        compute: &SweComputePipelines,
        params: &SweParams,
        sources: &[SweSourceGpu],
        reseed: bool,
    ) -> Result<(), WgpuRenderError> {
        let p_src = gpu.upload_buffer(
            "nara_swe_params_upload",
            wgpu::BufferUsages::COPY_SRC,
            bytemuck::bytes_of(params),
        )?;
        let empty_src = SweSourceGpu::zeroed();
        let s_bytes = if sources.is_empty() {
            bytemuck::bytes_of(&empty_src)
        } else {
            let count = sources.len().min(MAX_SWE_SOURCES);
            bytemuck::cast_slice(&sources[..count])
        };
        let s_src = gpu.upload_buffer(
            "nara_swe_sources_upload",
            wgpu::BufferUsages::COPY_SRC,
            s_bytes,
        )?;
        gpu.retain_for_submission(self.reservation.clone());
        gpu.encoder().copy_buffer_to_buffer(
            &p_src,
            0,
            &self.params_buf,
            0,
            size_of::<SweParams>() as u64,
        );
        gpu.encoder()
            .copy_buffer_to_buffer(&s_src, 0, &self.sources_buf, 0, s_bytes.len() as u64);

        let n = self.resolution;
        if reseed {
            let [ix, iy, iz] = dispatch::dispatch_workgroups_2d(
                [n, n],
                SHALLOW_WATER_SWE_INIT_FILL_WORKGROUP_SIZE,
            );
            gpu.record_scope("world.shallow_water.init", |gpu| {
                let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("nara_swe_init"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&compute.init_pipeline);
                pass.set_bind_group(0, &self.bg_init, &[]);
                pass.dispatch_workgroups(ix, iy, iz);
            });
        }

        if params.timing[0] > 0.0 {
            // Pass 1: Zero-stall GPU CFL reduction writing even substep count {2, 4, 6, 8}
            // into indirect_buf and dt_sub into cfl_state_buf (P1-3).
            gpu.record_scope("world.shallow_water.cfl", |gpu| {
                let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("nara_swe_reduce_cfl"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&compute.cfl_pipeline);
                pass.set_bind_group(0, &self.bg_cfl, &[]);
                pass.dispatch_workgroups(1, 1, 1);
            });

            // Pass 2: 4 even ping-pong pairs (8 indirect compute_theta + step_swe dispatches)
            // preserving discrete mass conservation and always landing in state_a.
            gpu.record_scope("world.shallow_water.step", |gpu| {
                let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("nara_swe_step"),
                    timestamp_writes: None,
                });
                for k in 0..8u64 {
                    let (bg_theta, bg_step) = if k % 2 == 0 {
                        (&self.bg_theta_a, &self.bg_a_to_b)
                    } else {
                        (&self.bg_theta_b, &self.bg_b_to_a)
                    };
                    pass.set_pipeline(&compute.theta_pipeline);
                    pass.set_bind_group(0, bg_theta, &[]);
                    pass.dispatch_workgroups_indirect(&self.indirect_buf, k * 12);

                    pass.set_pipeline(&compute.step_pipeline);
                    pass.set_bind_group(0, bg_step, &[]);
                    pass.dispatch_workgroups_indirect(&self.indirect_buf, k * 12);
                }
            });
        }
        Ok(())
    }

    pub(super) fn prune_dead_bind_groups(&mut self) {
        self.surface_groups.retain(|((c, d), u), _| {
            c.is_cacheable() && d.is_cacheable() && is_cacheable_allocation(Some(*u))
        });
        self.reactive_groups.retain(|&(u, rv), _| {
            is_cacheable_allocation(Some(u)) && is_cacheable_allocation(Some(rv))
        });
    }

    pub(super) fn surface_bind_group(
        &mut self,
        device: &wgpu::Device,
        surface_layout: &wgpu::BindGroupLayout,
        uniform_buf: &wgpu::Buffer,
        uniform_id: GpuAllocationId,
        scene: (&wgpu::TextureView, Option<GpuAllocationId>),
        depth: (&wgpu::TextureView, Option<GpuAllocationId>),
    ) -> wgpu::BindGroup {
        let (color, color_id) = scene;
        let (depth, depth_id) = depth;
        self.surface_groups.retain(|((c, d), u), _| {
            c.is_cacheable() && d.is_cacheable() && is_cacheable_allocation(Some(*u))
        });
        let color_key = ScopedViewBindKey::new(color.clone(), color_id);
        let depth_key = ScopedViewBindKey::new(depth.clone(), depth_id);
        let cacheable = color_key.is_cacheable()
            && depth_key.is_cacheable()
            && is_cacheable_allocation(Some(uniform_id));
        let state_view = &self.state_a_view;
        let bed_view = &self.bed_view;
        self.surface_groups
            .get_or_create(((color_key, depth_key), uniform_id), cacheable, || {
                bind_group(
                    device,
                    LABEL,
                    surface_layout,
                    &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                buffer: uniform_buf,
                                offset: 0,
                                size: NonZeroU64::new(size_of::<ShallowWaterUniform>() as u64),
                            }),
                        },
                        texture_entry(1, state_view),
                        texture_entry(2, bed_view),
                        texture_entry(3, color),
                        texture_entry(4, depth),
                    ],
                )
            })
    }

    pub(super) fn reactive_bind_group(
        &mut self,
        device: &wgpu::Device,
        reactive_layout: &wgpu::BindGroupLayout,
        uniform_buf: &wgpu::Buffer,
        uniform_id: GpuAllocationId,
        reactive_view_buf: &wgpu::Buffer,
        reactive_view_id: GpuAllocationId,
    ) -> wgpu::BindGroup {
        self.reactive_groups.retain(|&(u, rv), _| {
            is_cacheable_allocation(Some(u)) && is_cacheable_allocation(Some(rv))
        });
        let cacheable = is_cacheable_allocation(Some(uniform_id))
            && is_cacheable_allocation(Some(reactive_view_id));
        let state_view = &self.state_a_view;
        let bed_view = &self.bed_view;
        self.reactive_groups
            .get_or_create((uniform_id, reactive_view_id), cacheable, || {
                bind_group(
                    device,
                    REACTIVE_LABEL,
                    reactive_layout,
                    &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                buffer: uniform_buf,
                                offset: 0,
                                size: NonZeroU64::new(size_of::<ShallowWaterUniform>() as u64),
                            }),
                        },
                        texture_entry(1, state_view),
                        texture_entry(2, bed_view),
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                buffer: reactive_view_buf,
                                offset: 0,
                                size: NonZeroU64::new(size_of::<ReactiveViewUniform>() as u64),
                            }),
                        },
                    ],
                )
            })
    }
}

pub(super) struct ShallowWaterGpuState {
    pub epoch: GpuEpoch,
    pub compute: SweComputePipelines,
    pub surface_layout: wgpu::BindGroupLayout,
    pub reactive_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    reactive_pipeline_layout: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    reactive_shader: wgpu::ShaderModule,
    pipelines: HashMap<PipelineKey, wgpu::RenderPipeline>,
    reactive_pipelines: HashMap<PipelineKey, wgpu::RenderPipeline>,
    pub lighting: WorldLighting,
    pub grids: HashMap<u32, ShallowWaterGridIbo>,
    pub budget: GpuByteBudget,
    pub domains: HashMap<nara_ecs::Entity, ShallowWaterDomainGpu>,
    pub frame: u64,
}

impl ShallowWaterGpuState {
    pub(super) fn admit(gpu: &RenderFeature3dPrepare<'_, '_>) -> Result<(), WgpuRenderError> {
        // P2-16: verify indirect dispatch support and declare 1024 B workgroup storage for reduce_cfl.
        if !gpu
            .gpu_context()
            .adapter()
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::INDIRECT_EXECUTION)
        {
            return Err(WgpuRenderError::InvalidTarget(
                "ShallowWater3d requires indirect compute dispatch support",
            ));
        }
        let dev: nara_render_core::gpu::PipelineDevice<'_> = gpu.gpu_context().into();
        nara_render_core::gpu::PipelineTarget::admit_compute(
            dev,
            SWE_LABEL,
            &[&init_layout_entries()],
            SHALLOW_WATER_SWE_INIT_FILL_WORKGROUP_SIZE,
            0,
        )?;
        nara_render_core::gpu::PipelineTarget::admit_compute(
            dev,
            SWE_LABEL,
            &[&cfl_layout_entries()],
            SHALLOW_WATER_SWE_REDUCE_CFL_WORKGROUP_SIZE,
            1024,
        )?;
        nara_render_core::gpu::PipelineTarget::admit_compute(
            dev,
            SWE_LABEL,
            &[&theta_layout_entries()],
            SHALLOW_WATER_SWE_COMPUTE_THETA_WORKGROUP_SIZE,
            0,
        )?;
        nara_render_core::gpu::PipelineTarget::admit_compute(
            dev,
            SWE_LABEL,
            &[&step_layout_entries()],
            SHALLOW_WATER_SWE_STEP_SWE_WORKGROUP_SIZE,
            0,
        )
    }

    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        scene_lighting: &wgpu::BindGroupLayout,
        budget_bytes: u64,
    ) -> Result<Self, WgpuRenderError> {
        Self::admit(gpu)?;
        let device = gpu.device();
        let cache = gpu.pipeline_cache();
        let swe_shader = shader_module(device, SWE_LABEL, SHALLOW_WATER_SWE());
        let init_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_swe_init_layout"),
            entries: &init_layout_entries(),
        });
        let cfl_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_swe_cfl_layout"),
            entries: &cfl_layout_entries(),
        });
        let theta_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_swe_theta_layout"),
            entries: &theta_layout_entries(),
        });
        let step_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_swe_step_layout"),
            entries: &step_layout_entries(),
        });
        let mk_pl = |label, layout| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: &[Some(layout)],
                immediate_size: 0,
            })
        };
        let init_pl = mk_pl("nara_swe_init_pl", &init_layout);
        let cfl_pl = mk_pl("nara_swe_cfl_pl", &cfl_layout);
        let theta_pl = mk_pl("nara_swe_theta_pl", &theta_layout);
        let step_pl = mk_pl("nara_swe_step_pl", &step_layout);

        let init_pipeline =
            compute_pipeline(device, cache, &swe_shader, Some(&init_pl), "init_fill");
        let cfl_pipeline =
            compute_pipeline(device, cache, &swe_shader, Some(&cfl_pl), "reduce_cfl");
        let theta_pipeline =
            compute_pipeline(device, cache, &swe_shader, Some(&theta_pl), "compute_theta");
        let step_pipeline =
            compute_pipeline(device, cache, &swe_shader, Some(&step_pl), "step_swe");

        let lighting = WorldLighting::new(device);
        let surface_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(LABEL),
            entries: &surface_entries(),
        });
        let reactive_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(REACTIVE_LABEL),
            entries: &reactive_entries(),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(LABEL),
            bind_group_layouts: &[
                Some(&surface_layout),
                Some(&lighting.layout),
                None,
                Some(scene_lighting),
            ],
            immediate_size: 0,
        });
        let reactive_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(REACTIVE_LABEL),
                bind_group_layouts: &[Some(&reactive_layout)],
                immediate_size: 0,
            });
        let shader = shader_module(device, LABEL, SHALLOW_WATER_3D());
        let reactive_shader = shader_module(device, REACTIVE_LABEL, SHALLOW_WATER_REACTIVE());
        Ok(Self {
            epoch: gpu.gpu_context().epoch(),
            compute: SweComputePipelines {
                init_layout,
                cfl_layout,
                theta_layout,
                step_layout,
                init_pipeline,
                cfl_pipeline,
                theta_pipeline,
                step_pipeline,
            },
            surface_layout,
            reactive_layout,
            pipeline_layout,
            reactive_pipeline_layout,
            shader,
            reactive_shader,
            pipelines: HashMap::new(),
            reactive_pipelines: HashMap::new(),
            lighting,
            grids: HashMap::new(),
            budget: GpuByteBudget::new(budget_bytes),
            domains: HashMap::new(),
            frame: 0,
        })
    }

    pub(super) fn grid(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        resolution: u32,
    ) -> Result<&ShallowWaterGridIbo, WgpuRenderError> {
        if let std::collections::hash_map::Entry::Vacant(entry) = self.grids.entry(resolution) {
            entry.insert(ShallowWaterGridIbo::build(gpu, resolution)?);
        }
        Ok(self.grids.get(&resolution).expect("shallow water grid"))
    }

    pub(super) fn surface_pipeline(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        view: &RenderFeature3dView<'_>,
    ) -> wgpu::RenderPipeline {
        let key = PipelineKey::from(view);
        self.pipelines
            .entry(key)
            .or_insert_with(|| {
                nara_render_core::gpu::GpuContext::create_render_pipeline(
                    device,
                    &wgpu::RenderPipelineDescriptor {
                        label: Some(LABEL),
                        layout: Some(&self.pipeline_layout),
                        vertex: wgpu::VertexState {
                            module: &self.shader,
                            entry_point: Some("vs_main"),
                            compilation_options: Default::default(),
                            buffers: &[],
                        },
                        primitive: wgpu::PrimitiveState {
                            cull_mode: None,
                            ..Default::default()
                        },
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
                        cache,
                    },
                )
            })
            .clone()
    }

    pub(super) fn reactive_pipeline(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        view: &RenderFeature3dView<'_>,
    ) -> wgpu::RenderPipeline {
        let key = PipelineKey::from(view);
        let max = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Max,
        };
        self.reactive_pipelines
            .entry(key)
            .or_insert_with(|| {
                nara_render_core::gpu::GpuContext::create_render_pipeline(
                    device,
                    &wgpu::RenderPipelineDescriptor {
                        label: Some(REACTIVE_LABEL),
                        layout: Some(&self.reactive_pipeline_layout),
                        vertex: wgpu::VertexState {
                            module: &self.reactive_shader,
                            entry_point: Some("vs_main"),
                            compilation_options: Default::default(),
                            buffers: &[],
                        },
                        primitive: wgpu::PrimitiveState {
                            cull_mode: None,
                            ..Default::default()
                        },
                        depth_stencil: Some(wgpu::DepthStencilState {
                            format: view.depth_format,
                            depth_write_enabled: Some(false),
                            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                            stencil: Default::default(),
                            bias: Default::default(),
                        }),
                        multisample: wgpu::MultisampleState {
                            count: view.sample_count,
                            ..Default::default()
                        },
                        fragment: Some(wgpu::FragmentState {
                            module: &self.reactive_shader,
                            entry_point: Some("fs_reactive"),
                            compilation_options: Default::default(),
                            targets: &[Some(wgpu::ColorTargetState {
                                format: view.color_format,
                                blend: Some(wgpu::BlendState {
                                    color: max,
                                    alpha: max,
                                }),
                                write_mask: wgpu::ColorWrites::RED,
                            })],
                        }),
                        multiview_mask: None,
                        cache,
                    },
                )
            })
            .clone()
    }

    pub(super) fn evict_idle_for_budget(
        &mut self,
        active_entities: &[nara_ecs::Entity],
        needed_bytes: u64,
    ) {
        while self.budget.limit().saturating_sub(self.budget.used()) < needed_bytes {
            let victim = self
                .domains
                .iter()
                .filter(|&(e, dom)| !dom.lifecycle.is_touched() && !active_entities.contains(e))
                .min_by_key(|&(&e, dom)| (dom.lifecycle.last_use, e))
                .map(|(&e, _)| e);
            let Some(victim) = victim else {
                break;
            };
            self.domains.remove(&victim);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_render_core::gpu::GpuAllocation;

    #[test]
    fn webgpu_core_shallow_water_layouts() {
        for (name, entries, peak, tier) in [
            (
                "swe_init",
                init_layout_entries().as_slice(),
                (0, 1),
                "Restricted-1",
            ),
            (
                "swe_cfl",
                cfl_layout_entries().as_slice(),
                (2, 0),
                "Restricted-2",
            ),
            (
                "swe_theta",
                theta_layout_entries().as_slice(),
                (1, 1),
                "Restricted-1",
            ),
            (
                "swe_step",
                step_layout_entries().as_slice(),
                (2, 1),
                "Restricted-2",
            ),
        ] {
            nara_render_core::gpu::adapter_matrix::check(
                nara_render_core::gpu::PipelineTarget::Compute,
                &[entries],
                peak,
                tier,
            );
            nara_render_3d::assert_webgpu_core_layout(name, &[entries]);
        }
        crate::gpu::assert_visibility(SHALLOW_WATER_3D(), 0, &surface_entries());
        nara_render_core::gpu::adapter_matrix::check(
            crate::gpu::raster_target(0),
            &[
                &surface_entries(),
                &WorldLighting::layout_entries(false),
                &[],
                &nara_render_3d::scene_lighting_layout_entries(),
            ],
            (5, 3),
            "Portable-Core",
        );
        crate::gpu::assert_visibility(SHALLOW_WATER_REACTIVE(), 0, &reactive_entries());
        nara_render_3d::assert_webgpu_core_layout(REACTIVE_LABEL, &[&reactive_entries()]);
    }

    #[test]
    fn shallow_water_shader_hoists_derivatives_before_first_discard() {
        let src = include_str!("../../shaders/world3d/shallow_water.wesl");
        let fs_main = src
            .split_once("fn fs_main(")
            .expect("fs_main")
            .1
            .split("\n}")
            .next()
            .expect("fs_main body");
        let deriv_pos = fs_main
            .find("scene_lighting_surface(")
            .expect("scene_lighting_surface call");
        let discard_pos = fs_main.find("discard;").expect("discard statement");
        assert!(
            deriv_pos < discard_pos,
            "scene_lighting_surface (dpdx/dpdy) must run before any non-uniform discard"
        );
    }

    #[test]
    fn scoped_bind_group_cache_bypasses_none_and_untracked_allocations() {
        let mut cache: ScopedBindGroupCache<ScopedViewBindKey<u32>, u32> =
            ScopedBindGroupCache::default();
        let mut creates = 0u32;

        // None allocation must never cache or alias previous entries.
        let key_none_a = ScopedViewBindKey::new(7, None);
        let key_none_b = ScopedViewBindKey::new(7, None);
        assert!(!key_none_a.is_cacheable());
        let v1 = cache.get_or_create(key_none_a, false, || {
            creates += 1;
            creates
        });
        let v2 = cache.get_or_create(key_none_b, false, || {
            creates += 1;
            creates
        });
        assert_eq!((v1, v2), (1, 2));
        assert_eq!(cache.len(), 0);

        // UNTRACKED allocation must also bypass cache.
        let key_untracked = ScopedViewBindKey::new(7, Some(GpuAllocationId::UNTRACKED));
        assert!(!key_untracked.is_cacheable());
        let v3 = cache.get_or_create(key_untracked, false, || {
            creates += 1;
            creates
        });
        assert_eq!(v3, 3);
        assert_eq!(cache.len(), 0);

        // Live tracked allocation caches hits and prunes on retirement.
        let alloc = GpuAllocation::default();
        let id = alloc.id();
        let key_live = ScopedViewBindKey::new(9, Some(id));
        assert!(key_live.is_cacheable());
        let hit1 = cache.get_or_create(key_live.clone(), true, || {
            creates += 1;
            creates
        });
        let hit2 = cache.get_or_create(key_live, true, || {
            creates += 1;
            creates
        });
        assert_eq!(hit1, hit2);
        assert_eq!(cache.len(), 1);
        drop(alloc);
        cache.retain(|k, _| k.is_cacheable());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn aligned_slice_packer_produces_disjoint_aligned_multi_view_offsets() {
        let mut view_a = Vec::new();
        let mut view_b = Vec::new();
        let u0 = ShallowWaterUniform::zeroed();
        let (off_a0, len_a0) =
            push_aligned_bytes(&mut view_a, bytemuck::bytes_of(&u0), 256).unwrap();
        let (off_a1, len_a1) =
            push_aligned_bytes(&mut view_a, bytemuck::bytes_of(&u0), 256).unwrap();
        let (off_b0, len_b0) =
            push_aligned_bytes(&mut view_b, bytemuck::bytes_of(&u0), 256).unwrap();
        assert_eq!(off_a0, 0);
        assert_eq!(off_a1, 512); // 304 bytes rounded up to 256-byte alignment = 512
        assert_eq!(len_a0, size_of::<ShallowWaterUniform>() as u64);
        assert_eq!(len_a1, len_a0);
        assert_eq!(off_b0, 0);
        assert_eq!(len_b0, len_a0);
        assert_eq!(view_a.len() % 4, 0);
        assert_eq!(view_b.len() % 4, 0);
    }

    #[test]
    fn scoped_bind_group_cache_evicts_lru_without_clear_all_cliff() {
        let mut cache: ScopedBindGroupCache<u32, u32> = ScopedBindGroupCache::new(3);
        let mut creates = 0u32;
        let fetch = |cache: &mut ScopedBindGroupCache<u32, u32>, creates: &mut u32, k: u32| {
            cache.get_or_create(k, true, || {
                *creates += 1;
                k * 10 + *creates
            })
        };
        let v1 = fetch(&mut cache, &mut creates, 1);
        let v2 = fetch(&mut cache, &mut creates, 2);
        let v3 = fetch(&mut cache, &mut creates, 3);
        assert_eq!(cache.len(), 3);
        // Touch key 1 so key 2 becomes the least-recently-used entry.
        assert_eq!(fetch(&mut cache, &mut creates, 1), v1);
        // Inserting key 4 must evict ONLY key 2, keeping keys 1 and 3 warm!
        let _v4 = fetch(&mut cache, &mut creates, 4);
        assert_eq!(cache.len(), 3);
        let before_hits = creates;
        assert_eq!(fetch(&mut cache, &mut creates, 1), v1);
        assert_eq!(fetch(&mut cache, &mut creates, 3), v3);
        assert_eq!(creates, before_hits, "hot keys 1 and 3 must remain cached");
        // Key 2 was evicted so fetching it recreates it (not v2).
        let v2_new = fetch(&mut cache, &mut creates, 2);
        assert_ne!(v2_new, v2);
        assert_eq!(cache.len(), 3);
    }

    #[test]
    fn staged_lifecycle_isolates_targets_busy_discard_and_surviving_sibling() {
        let mut world = nara_ecs::World::new();
        let cam = world.spawn_empty().id();
        let mk_target = || -> TargetKey {
            let p = crate::gpu::test_frame(
                &world,
                [(
                    cam,
                    nara_core::ViewMapping3d::new(nara_core::Mat4::IDENTITY).unwrap(),
                )],
            );
            (p.target().logical_id(), p.presentation_stamp())
        };
        let t1 = mk_target();
        let t2 = mk_target();
        assert_ne!(t1, t2);

        let mut life = ShallowWaterDomainLifecycle::new(4, 1, 10);
        let key1 = BedBakeKey {
            resolution: 4,
            size_bits: [16.0_f32.to_bits(), 16.0_f32.to_bits()],
            terrain_hash: 42,
            barrier_hash: 7,
        };
        let key2 = BedBakeKey {
            resolution: 4,
            size_bits: [16.0_f32.to_bits(), 16.0_f32.to_bits()],
            terrain_hash: 99,
            barrier_hash: 11,
        };

        // Target 1 prepares bed + init + step, then fails with TargetsBusy -> finish_target(t1, false).
        life.touch(t1);
        life.stage_bed(t1, key1, vec![1.5; 16]);
        life.stage_step(t1, 2, true);
        assert!(life.effective_initialized());
        assert!(life.is_stepped());
        assert_eq!(life.effective_bed_key(), Some(key1));

        life.finish_target(t1, false, 11);
        // Target 1's dropped GPU commands must NOT hide bed upload, init_fill, or step from Target 2!
        assert!(!life.effective_initialized());
        assert!(!life.is_stepped());
        assert_eq!(life.effective_bed_key(), None);
        assert_eq!(life.effective_reset_revision(), 1);
        assert_eq!(life.bed[0], 0.0);

        // Surviving sibling Target 2 re-records bed + init + step, then commits!
        life.touch(t2);
        life.stage_bed(t2, key2, vec![2.25; 16]);
        life.stage_step(t2, 2, true);
        // Simulate real Renderer order: finish_frame_extraction(true) clears stepped, then finish_target(t2, true).
        life.clear_stepped();
        assert!(!life.is_stepped());
        assert_eq!(life.effective_last_use(11), 11);
        life.finish_target(t2, true, 11);
        assert!(life.initialized);
        assert_eq!(life.reset_revision, 2);
        assert_eq!(life.bed_key, Some(key2));
        assert_eq!(life.last_use, 11);
        assert_eq!(life.bed[0], 2.25);

        // Whole-frame abort discards all staged targets without committing.
        life.touch(t1);
        life.stage_bed(t1, key1, vec![9.0; 16]);
        life.stage_step(t1, 3, true);
        life.discard_unsubmitted();
        assert!(!life.is_stepped());
        assert_eq!(life.reset_revision, 2);
        assert_eq!(life.bed_key, Some(key2));
        assert_eq!(life.bed[0], 2.25);

        // Idle grace period: GpuRetentionPolicy::TRANSIENT keeps idle domains across brief culls
        // and only expires after evict_idle_submissions committed frames without touches.
        let policy = crate::GpuRetentionPolicy::TRANSIENT;
        assert!(!policy.expired(12, life.last_use));
        assert!(!policy.expired(
            life.last_use + policy.evict_idle_submissions - 1,
            life.last_use
        ));
        assert!(policy.expired(life.last_use + policy.evict_idle_submissions, life.last_use));
    }
}
