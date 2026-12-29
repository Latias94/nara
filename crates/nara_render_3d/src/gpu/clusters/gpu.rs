use super::ClusterGrid;
use crate::shader::builtin::culling::{
    CLUSTER_CULL, CLUSTER_CULL_COUNT_CELLS_WORKGROUP_SIZE, CLUSTER_CULL_PROJECT_WORKGROUP_SIZE,
    CLUSTER_CULL_SCAN_REFLECTION, CLUSTER_CULL_SCATTER_WORKGROUP_SIZE,
};
use nara_core::Vec3;
use nara_render_core::gpu::{
    GpuAllocation, GpuContext, GpuEpoch, RenderPassContext, WgpuRenderError, bind_group,
    buffer_binding, compute_pipeline, dispatch_compute,
};
use nara_render_data_3d::{
    clusters::CELLS,
    view_geometry::{CameraGeometry3d, ViewJitter3d},
};
use std::sync::Arc;

/// Tune Auto at the measured crossover for the target adapter and scene distribution.
/// Measured release crossover on Apple M4 Metal: CPU parallel Z-slice leads through 256 lights
/// (215-307 us vs 313-358 us), GPU crosses over at 512 lights (345 us vs 369 us) and reaches
/// 1.91x at 1,024 lights and 2.61x at 2,048 lights (407 us vs 1.06 ms).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuClusterConfig {
    Auto { min_lights_threshold: usize },
    ForceGpu,
    ForceCpu,
}
impl Default for GpuClusterConfig {
    fn default() -> Self {
        Self::Auto {
            min_lights_threshold: 512,
        }
    }
}
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuClusterBackendStatus {
    #[default]
    CpuParallel,
    GpuCompute,
    CpuFallbackDownlevel,
    CpuFallbackCapacity,
}
impl GpuClusterConfig {
    pub fn backend(self, lights: usize, compute: bool) -> GpuClusterBackendStatus {
        use GpuClusterBackendStatus::*;
        if self == Self::ForceCpu
            || lights == 0
            || matches!(self, Self::Auto { min_lights_threshold } if lights < min_lights_threshold)
        {
            CpuParallel
        } else if !compute {
            CpuFallbackDownlevel
        } else {
            GpuCompute
        }
    }
}

impl crate::Gpu3dPass {
    pub fn set_gpu_cluster_config(&mut self, config: GpuClusterConfig) {
        self.light_clusters.config = config;
    }
    /// Backend used for the last clustered camera view.
    pub fn gpu_cluster_backend_status(&self) -> GpuClusterBackendStatus {
        self.light_clusters.status
    }
}

/// A compact light table followed by optional probe and decal tables. Their bases
/// are fixed before submission, so the light payload can grow without CPU readback.
#[derive(Clone)]
pub struct GpuClusterLists {
    pub(crate) buffer: wgpu::Buffer,
    pub(crate) allocation: Arc<GpuAllocation>,
    pub(crate) bytes: u64,
}
impl GpuClusterLists {
    pub fn buffer(&self) -> &wgpu::Buffer {
        &self.buffer
    }
}

const HEADER: usize = 31;
const CAPACITY: WgpuRenderError = WgpuRenderError::Capacity("GPU cluster lists");

pub(in crate::gpu) struct ClusterInput {
    pub prefix: u32,
    pub(super) data: Vec<[f32; 4]>,
}
impl ClusterInput {
    pub(in crate::gpu) fn new(
        camera: CameraGeometry3d,
        jitter: ViewJitter3d,
        grid: &ClusterGrid,
        directional: usize,
        lights: impl ExactSizeIterator<Item = (Vec3, f32)>,
    ) -> Result<Self, WgpuRenderError> {
        let prefix = u32::try_from(CELLS + 1 + CELLS.checked_mul(lights.len()).ok_or(CAPACITY)?)
            .map_err(|_| CAPACITY)?;
        let clip = jitter.raster_clip(camera.mapping.world_to_clip_matrix());
        let far = clip.row(2).as_dvec4();
        let axis = camera.depth_axis.as_dvec3();
        let scale = -far.truncate().dot(axis) / axis.length_squared();
        let span = (far.truncate().dot(camera.near_center.as_dvec3()) + far.w) / scale;
        let finite = if scale > 0. && span.is_finite() && span > 0. {
            span as f32
        } else {
            -1.
        };
        // Use the exact near unit and logarithmic scale supplied to fragment lookup.
        let [_, near, depth]: [[f32; 4]; 3] = bytemuck::cast(grid.view);
        let mut data = Vec::with_capacity(HEADER + lights.len());
        data.extend([
            near,
            depth,
            far.as_vec4().to_array(),
            [finite, directional as f32, 0., 0.],
        ]);
        for (row, n) in [(clip.row(0), 16), (-clip.row(1), 9)] {
            for i in 0..=n {
                let plane = row.as_dvec4()
                    - (2. * f64::from(i) / f64::from(n) - 1.) * clip.row(3).as_dvec4();
                let len = plane.truncate().length();
                data.push(
                    if len == 0. { plane } else { plane / len }
                        .as_vec4()
                        .to_array(),
                );
            }
        }
        debug_assert_eq!(data.len(), HEADER);
        data.extend(lights.map(|(p, r)| p.extend(r).to_array()));
        Ok(Self { prefix, data })
    }
    fn count(&self) -> u32 {
        (self.data.len() - HEADER) as u32
    }
    pub(super) fn mask_bytes(&self) -> u64 {
        u64::from(self.count().div_ceil(32)) * 49 * 4
    }
}

pub struct GpuClusterCuller {
    epoch: GpuEpoch,
    layout: wgpu::BindGroupLayout,
    pipelines: [wgpu::ComputePipeline; 4],
    masks: Option<wgpu::Buffer>,
    outputs: Vec<GpuClusterLists>,
}
impl GpuClusterCuller {
    pub(super) fn new(gpu: &GpuContext) -> Self {
        let device = gpu.device();
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_cluster_cull"),
            entries: &[0, 1, 2].map(|binding| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage {
                        read_only: binding == 0,
                    },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }),
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_cluster_cull"),
            source: wgpu::ShaderSource::Wgsl(CLUSTER_CULL().into()),
        });
        let pipelines = ["project", "count_cells", "scan", "scatter"]
            .map(|entry| compute_pipeline(device, &module, &layout, entry, gpu.pipeline_cache()));
        Self {
            epoch: gpu.epoch(),
            layout,
            pipelines,
            masks: None,
            outputs: Vec::new(),
        }
    }
    pub(super) fn encode(
        &self,
        gpu: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        input: &ClusterInput,
        source: &wgpu::Buffer,
        masks: &wgpu::Buffer,
        output: &wgpu::Buffer,
    ) {
        let size = std::mem::size_of_val(input.data.as_slice()) as u64;
        let group = bind_group(
            gpu.device(),
            "nara_cluster_cull",
            &self.layout,
            &[
                buffer_binding(0, source, 0, wgpu::BufferSize::new(size)),
                buffer_binding(1, masks, 0, wgpu::BufferSize::new(input.mask_bytes())),
                buffer_binding(
                    2,
                    output,
                    0,
                    wgpu::BufferSize::new(u64::from(input.prefix) * 4),
                ),
            ],
        );
        encoder.clear_buffer(masks, 0, Some(input.mask_bytes()));
        for (pipeline, groups) in self.pipelines.iter().zip([
            input
                .count()
                .div_ceil(CLUSTER_CULL_PROJECT_WORKGROUP_SIZE[0]),
            (CELLS as u32).div_ceil(CLUSTER_CULL_COUNT_CELLS_WORKGROUP_SIZE[0]),
            1,
            (CELLS as u32).div_ceil(CLUSTER_CULL_SCATTER_WORKGROUP_SIZE[0]),
        ]) {
            dispatch_compute(
                encoder,
                Some("nara_cluster_cull"),
                pipeline,
                &group,
                [groups, 1, 1],
            );
        }
    }
}

impl super::ClusterLists {
    pub(in crate::gpu) fn plan_gpu(
        &mut self,
        gpu: &GpuContext,
        lights: usize,
        probes: impl FnOnce() -> usize,
        decals: usize,
    ) -> bool {
        use GpuClusterBackendStatus::*;
        self.status = self
            .config
            .backend(lights, gpu.capabilities().supports_compute());
        if self.status != GpuCompute {
            return false;
        }
        // Preserve the CPU decal admission budget even if every primitive fills the grid.
        let limits = gpu.device().limits();
        let scan = CLUSTER_CULL_SCAN_REFLECTION;
        if limits.max_storage_buffers_per_shader_stage < 3
            || limits.max_compute_invocations_per_workgroup < scan.workgroup_size[0]
            || limits.max_compute_workgroup_size_x < scan.workgroup_size[0]
            || limits.max_compute_workgroup_storage_size < scan.workgroup_storage_bytes
            || (limits.max_compute_workgroups_per_dimension as usize)
                < lights.max(CELLS).div_ceil(64)
        {
            self.status = CpuFallbackDownlevel;
            return false;
        }
        let table = |n: usize| {
            if n == 0 {
                0
            } else {
                (CELLS + 1) as u64 + CELLS as u64 * n as u64
            }
        };
        let max = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size);
        if table(lights) + table(probes()) + table(decals) + 44 * decals as u64 > max / 4 {
            self.status = CpuFallbackCapacity;
            return false;
        }
        true
    }
    pub(in crate::gpu) fn dispatch(
        &mut self,
        context: &mut RenderPassContext<'_>,
        slot: usize,
        input: &ClusterInput,
        suffix: Option<(&wgpu::Buffer, u64, u64)>,
    ) -> Result<GpuClusterLists, WgpuRenderError> {
        let gpu = context.gpu_context();
        if self.culler.as_ref().is_some_and(|c| c.epoch != gpu.epoch()) {
            self.culler = None;
        }
        let culler = self
            .culler
            .get_or_insert_with(|| Box::new(GpuClusterCuller::new(gpu)));
        let source = context.upload_buffer(
            "nara_cluster_spheres",
            wgpu::BufferUsages::STORAGE,
            bytemuck::cast_slice(&input.data),
        )?;
        let prefix = u64::from(input.prefix) * 4;
        let bytes = prefix + suffix.map_or(0, |(_, _, size)| size);
        let limits = context.device.limits();
        if bytes
            > limits
                .max_storage_buffer_binding_size
                .min(limits.max_buffer_size)
        {
            return Err(CAPACITY);
        }
        let mut create = |label, size| {
            context.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_DST
                    | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            })
        };
        if culler
            .masks
            .as_ref()
            .is_none_or(|m| m.size() < input.mask_bytes())
        {
            culler.masks = Some(create("nara_cluster_masks", input.mask_bytes()));
        }
        if culler
            .outputs
            .get(slot)
            .is_none_or(|out| out.buffer.size() < bytes)
        {
            let out = GpuClusterLists {
                buffer: create("nara_cluster_words", bytes),
                allocation: Arc::default(),
                bytes,
            };
            if slot == culler.outputs.len() {
                culler.outputs.push(out);
            } else {
                culler.outputs[slot] = out;
            }
        }
        let output = &mut culler.outputs[slot];
        output.bytes = bytes;
        let result = output.clone();
        culler.encode(
            gpu,
            context.encoder,
            input,
            &source,
            culler.masks.as_ref().expect("allocated masks"),
            &result.buffer,
        );
        if let Some((frame, offset, len)) = suffix {
            context
                .encoder
                .copy_buffer_to_buffer(frame, offset, &result.buffer, prefix, len);
        }
        Ok(result)
    }
}
