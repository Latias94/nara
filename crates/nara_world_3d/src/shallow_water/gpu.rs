use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_render_3d::{RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::gpu::{
    GpuAllocationId, GpuByteBudget, GpuByteReservation, GpuEpoch, RenderBudgetPreset,
    WgpuRenderError, bind_group,
};

use crate::{
    gpu::{
        PipelineKey, WorldLighting, compute_pipeline, immutable_buffer, shader_module,
        texture_entry, texture_layout,
    },
    shader::builtin::{
        SHALLOW_WATER_3D, SHALLOW_WATER_REACTIVE, SHALLOW_WATER_SWE,
        SHALLOW_WATER_SWE_INIT_FILL_WORKGROUP_SIZE, SHALLOW_WATER_SWE_REDUCE_CFL_WORKGROUP_SIZE,
        SHALLOW_WATER_SWE_STEP_SWE_WORKGROUP_SIZE, dispatch,
    },
};

use super::solver_cpu::BedBakeKey;

pub(super) const LABEL: &str = "nara_shallow_water3d";
pub(super) const REACTIVE_LABEL: &str = "nara_shallow_water3d_reactive";
pub(super) const SWE_LABEL: &str = "nara_shallow_water_swe";
pub(super) const MAX_SWE_SOURCES: usize = 32;
const STATE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba32Float;
const BED_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R32Float;
const NON_FILTERABLE: wgpu::TextureSampleType =
    wgpu::TextureSampleType::Float { filterable: false };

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

fn step_layout_entries() -> [wgpu::BindGroupLayoutEntry; 6] {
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
                has_dynamic_offset: false,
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
                has_dynamic_offset: false,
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

pub(super) struct ShallowWaterDomainGpu {
    pub resolution: u32,
    pub reset_revision: u32,
    pub initialized: bool,
    pub bed_key: Option<BedBakeKey>,
    pub bed: Vec<f32>,
    pub last_use: u64,
    pub reservation: GpuByteReservation,
    pub bed_tex: wgpu::Texture,
    pub bed_view: wgpu::TextureView,
    pub state_a_tex: wgpu::Texture,
    pub state_a_view: wgpu::TextureView,
    _state_b_tex: wgpu::Texture,
    _state_b_view: wgpu::TextureView,
    pub params_buf: wgpu::Buffer,
    pub sources_buf: wgpu::Buffer,
    pub render_uniform_buf: wgpu::Buffer,
    _cfl_state_buf: wgpu::Buffer,
    pub indirect_buf: wgpu::Buffer,
    pub bg_init: wgpu::BindGroup,
    pub bg_cfl: wgpu::BindGroup,
    pub bg_a_to_b: wgpu::BindGroup,
    pub bg_b_to_a: wgpu::BindGroup,
    pub reactive_bg: Option<wgpu::BindGroup>,
    pub surface_groups:
        HashMap<(Option<GpuAllocationId>, Option<GpuAllocationId>), wgpu::BindGroup>,
}

impl ShallowWaterDomainGpu {
    pub(super) fn bytes(resolution: u32) -> u64 {
        let cells = u64::from(resolution) * u64::from(resolution);
        // 2x Rgba32Float (16 B) + 1x R32Float (4 B) + small uniform/indirect buffers.
        cells * (32 + 4) + 16_384
    }

    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        state: &ShallowWaterGpuState,
        resolution: u32,
        reset_revision: u32,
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
        let render_uniform_buf = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_shallow_water_render_uniform"),
            size: size_of::<ShallowWaterUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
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
            &state.init_layout,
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
            &state.cfl_layout,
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
        let bg_a_to_b = bind_group(
            device,
            "nara_swe_a_to_b",
            &state.step_layout,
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
            ],
        );
        let bg_b_to_a = bind_group(
            device,
            "nara_swe_b_to_a",
            &state.step_layout,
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
            ],
        );
        Self {
            resolution,
            reset_revision,
            initialized: false,
            bed_key: None,
            bed: vec![0.0; (resolution * resolution) as usize],
            last_use: 0,
            reservation,
            bed_tex,
            bed_view,
            state_a_tex,
            state_a_view,
            _state_b_tex: state_b_tex,
            _state_b_view: state_b_view,
            params_buf,
            sources_buf,
            render_uniform_buf,
            _cfl_state_buf: cfl_state_buf,
            indirect_buf,
            bg_init,
            bg_cfl,
            bg_a_to_b,
            bg_b_to_a,
            reactive_bg: None,
            surface_groups: HashMap::new(),
        }
    }

    pub(super) fn upload_bed(
        &mut self,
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
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        state: &ShallowWaterGpuState,
        params: &SweParams,
        sources: &[SweSourceGpu],
        reseed: bool,
    ) -> Result<(), WgpuRenderError> {
        gpu.retain_for_submission(self.reservation.clone());
        let p_src = gpu.upload_buffer(
            "nara_swe_params_upload",
            wgpu::BufferUsages::COPY_SRC,
            bytemuck::bytes_of(params),
        )?;
        gpu.encoder().copy_buffer_to_buffer(
            &p_src,
            0,
            &self.params_buf,
            0,
            size_of::<SweParams>() as u64,
        );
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
        gpu.encoder()
            .copy_buffer_to_buffer(&s_src, 0, &self.sources_buf, 0, s_bytes.len() as u64);

        let n = self.resolution;
        if reseed || !self.initialized {
            let [ix, iy, iz] = dispatch::dispatch_workgroups_2d(
                [n, n],
                SHALLOW_WATER_SWE_INIT_FILL_WORKGROUP_SIZE,
            );
            gpu.record_scope("world.shallow_water.init", |gpu| {
                let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("nara_swe_init"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&state.init_pipeline);
                pass.set_bind_group(0, &self.bg_init, &[]);
                pass.dispatch_workgroups(ix, iy, iz);
            });
            self.initialized = true;
        }

        if params.timing[0] > 0.0 {
            // Pass 1: Zero-stall GPU CFL reduction writing even substep count {2, 4, 6, 8}
            // into indirect_buf and dt_sub into cfl_state_buf (P1-3).
            gpu.record_scope("world.shallow_water.cfl", |gpu| {
                let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("nara_swe_reduce_cfl"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&state.cfl_pipeline);
                pass.set_bind_group(0, &self.bg_cfl, &[]);
                pass.dispatch_workgroups(1, 1, 1);
            });

            // Pass 2: 4 even ping-pong pairs (8 indirect dispatches) always landing in state_a.
            gpu.record_scope("world.shallow_water.step", |gpu| {
                let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("nara_swe_step"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&state.step_pipeline);
                for k in 0..8u64 {
                    let bg = if k % 2 == 0 {
                        &self.bg_a_to_b
                    } else {
                        &self.bg_b_to_a
                    };
                    pass.set_bind_group(0, bg, &[]);
                    pass.dispatch_workgroups_indirect(&self.indirect_buf, k * 12);
                }
            });
        }
        Ok(())
    }
}

pub(super) struct ShallowWaterGpuState {
    pub epoch: GpuEpoch,
    pub init_layout: wgpu::BindGroupLayout,
    pub cfl_layout: wgpu::BindGroupLayout,
    pub step_layout: wgpu::BindGroupLayout,
    pub init_pipeline: wgpu::ComputePipeline,
    pub cfl_pipeline: wgpu::ComputePipeline,
    pub step_pipeline: wgpu::ComputePipeline,
    pub surface_layout: wgpu::BindGroupLayout,
    pub reactive_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    reactive_pipeline_layout: wgpu::PipelineLayout,
    shader: wgpu::ShaderModule,
    reactive_shader: wgpu::ShaderModule,
    pipelines: HashMap<PipelineKey, wgpu::RenderPipeline>,
    reactive_pipelines: HashMap<PipelineKey, wgpu::RenderPipeline>,
    pub lighting: WorldLighting,
    pub reactive_view: wgpu::Buffer,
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
        let step_pl = mk_pl("nara_swe_step_pl", &step_layout);

        let init_pipeline =
            compute_pipeline(device, cache, &swe_shader, Some(&init_pl), "init_fill");
        let cfl_pipeline =
            compute_pipeline(device, cache, &swe_shader, Some(&cfl_pl), "reduce_cfl");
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
        let reactive_view = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_shallow_water_reactive_view"),
            size: size_of::<ReactiveViewUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Ok(Self {
            epoch: gpu.gpu_context().epoch(),
            init_layout,
            cfl_layout,
            step_layout,
            init_pipeline,
            cfl_pipeline,
            step_pipeline,
            surface_layout,
            reactive_layout,
            pipeline_layout,
            reactive_pipeline_layout,
            shader,
            reactive_shader,
            pipelines: HashMap::new(),
            reactive_pipelines: HashMap::new(),
            lighting,
            reactive_view,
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

    pub(super) fn surface_bind_group(
        device: &wgpu::Device,
        surface_layout: &wgpu::BindGroupLayout,
        dom: &mut ShallowWaterDomainGpu,
        scene: (&wgpu::TextureView, Option<GpuAllocationId>),
        depth: (&wgpu::TextureView, Option<GpuAllocationId>),
    ) -> wgpu::BindGroup {
        let (color, color_id) = scene;
        let (depth, depth_id) = depth;
        dom.surface_groups.retain(|&(c, d), _| {
            c.is_none_or(GpuAllocationId::is_live) && d.is_none_or(GpuAllocationId::is_live)
        });
        dom.surface_groups
            .entry((color_id, depth_id))
            .or_insert_with(|| {
                bind_group(
                    device,
                    LABEL,
                    surface_layout,
                    &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: dom.render_uniform_buf.as_entire_binding(),
                        },
                        texture_entry(1, &dom.state_a_view),
                        texture_entry(2, &dom.bed_view),
                        texture_entry(3, color),
                        texture_entry(4, depth),
                    ],
                )
            })
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
