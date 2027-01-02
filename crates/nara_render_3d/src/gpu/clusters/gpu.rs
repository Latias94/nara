use crate::gpu::GpuResult;
use crate::gpu::bindings;
use crate::shader::builtin::culling::{
    CLUSTER_CULL, CLUSTER_CULL_COUNT_CELLS_WORKGROUP_SIZE, CLUSTER_CULL_PROJECT_WORKGROUP_SIZE,
    CLUSTER_CULL_SCATTER_WORKGROUP_SIZE,
};
use nara_core::Vec3;
use nara_render_core::gpu::{
    GpuAllocation, GpuContext, GpuEpoch, RenderPassContext, WgpuRenderError, bind_group,
    buffer_binding, compute_pipeline,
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
        grid: &super::RelativeGrid,
        directional: usize,
        lights: impl ExactSizeIterator<Item = (Vec3, f32)>,
    ) -> GpuResult<Self> {
        let prefix = u32::try_from(CELLS + 1 + CELLS.checked_mul(lights.len()).ok_or(CAPACITY)?)
            .map_err(|_| CAPACITY)?;
        let origin = grid.origin;
        let clip = jitter.raster_clip(camera.relative_clip(origin));
        let far = clip.row(2).as_dvec4();
        // Use the exact camera-relative near center, near unit, and logarithmic scale from RelativeGrid.
        let [_, near, depth]: [[f32; 4]; 3] = bytemuck::cast(grid.grid.view);
        let near_center = Vec3::from_slice(&near[..3]).as_dvec3();
        let axis = camera.depth_axis.as_dvec3();
        let scale = -far.truncate().dot(axis) / axis.length_squared();
        let span = (far.truncate().dot(near_center) + far.w) / scale;
        let finite = if scale > 0. && span.is_finite() && span > 0. {
            span as f32
        } else {
            -1.
        };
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
        data.extend(lights.map(|(p, r)| {
            (p.as_dvec3() - origin.as_dvec3())
                .as_vec3()
                .extend(r)
                .to_array()
        }));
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
    fn entries() -> [wgpu::BindGroupLayoutEntry; 3] {
        use nara_render_core::gpu::LayoutEntries as L;
        let read = L::storage::<()>(true, false);
        let write = L::storage::<()>(false, false);
        L(wgpu::ShaderStages::COMPUTE).sequential([read, write, write])
    }
    pub(in crate::gpu) fn requirements() -> [nara_render_core::gpu::PipelineRequirements; 4] {
        use crate::shader::builtin::culling::*;
        [
            CLUSTER_CULL_PROJECT_REFLECTION,
            CLUSTER_CULL_COUNT_CELLS_REFLECTION,
            CLUSTER_CULL_SCAN_REFLECTION,
            CLUSTER_CULL_SCATTER_REFLECTION,
        ]
        .map(|r| {
            crate::gpu::binding_budget::compute(
                &Self::entries(),
                r.workgroup_size,
                r.workgroup_storage_bytes,
            )
        })
    }
    pub(super) fn new(gpu: &GpuContext) -> Self {
        let device = gpu.device();
        let layout = bindings::layout(device, "nara_cluster_cull", &Self::entries());
        let module = bindings::shader(device, "nara_cluster_cull", CLUSTER_CULL());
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

    /// The caller must clear the active mask range before the projection dispatch.
    pub(super) fn encode(
        &self,
        gpu: &GpuContext,
        encoder: &mut (impl nara_render_core::gpu::PassEncoder + ?Sized),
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
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("nara_cluster_cull"),
            timestamp_writes: None,
        });
        pass.set_bind_group(0, &group, &[]);
        for (pipeline, groups) in self.pipelines.iter().zip([
            input
                .count()
                .div_ceil(CLUSTER_CULL_PROJECT_WORKGROUP_SIZE[0]),
            (CELLS as u32).div_ceil(CLUSTER_CULL_COUNT_CELLS_WORKGROUP_SIZE[0]),
            1,
            (CELLS as u32).div_ceil(CLUSTER_CULL_SCATTER_WORKGROUP_SIZE[0]),
        ]) {
            pass.set_pipeline(pipeline);
            pass.dispatch_workgroups(groups, 1, 1);
        }
    }
}

fn grow_cluster_buffer_bytes(required: u64, current: u64, limit: u64) -> u64 {
    let aligned_limit = limit - (limit % wgpu::COPY_BUFFER_ALIGNMENT);
    let required = required.max(wgpu::COPY_BUFFER_ALIGNMENT);
    let doubled = current.saturating_mul(2);
    let geometric = required
        .checked_next_power_of_two()
        .unwrap_or(aligned_limit)
        .max(doubled);
    geometric.min(aligned_limit).max(required)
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
        let caps = crate::gpu::binding_budget::limits(gpu);
        if GpuClusterCuller::requirements()
            .iter()
            .any(|req| req.check(&caps).is_err())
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
    ) -> GpuResult<GpuClusterLists> {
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
        let max_bytes = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size);
        if bytes > max_bytes || input.mask_bytes() > max_bytes {
            return Err(CAPACITY);
        }
        let mut create = |label, size| {
            bindings::buffer(
                context,
                label,
                size,
                bindings::STORAGE_UPLOAD | wgpu::BufferUsages::COPY_SRC,
            )
        };
        let current_mask_bytes = culler.masks.as_ref().map_or(0, wgpu::Buffer::size);
        if current_mask_bytes < input.mask_bytes() {
            let capacity =
                grow_cluster_buffer_bytes(input.mask_bytes(), current_mask_bytes, max_bytes);
            culler.masks = Some(create("nara_cluster_masks", capacity));
        }
        let current_output_bytes = culler.outputs.get(slot).map_or(0, |out| out.buffer.size());
        if current_output_bytes < bytes {
            let capacity = grow_cluster_buffer_bytes(bytes, current_output_bytes, max_bytes);
            let out = GpuClusterLists {
                buffer: create("nara_cluster_words", capacity),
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
        let masks = culler.masks.as_ref().expect("allocated masks");
        context.record_scope("3d.clusters", |context| {
            context
                .encoder
                .clear_buffer(masks, 0, Some(input.mask_bytes()));
            culler.encode(gpu, context, input, &source, masks, &result.buffer);
            if let Some((frame, offset, len)) = suffix {
                context
                    .encoder
                    .copy_buffer_to_buffer(frame, offset, &result.buffer, prefix, len);
            }
        });
        Ok(result)
    }
}

#[cfg(test)]
mod growth_tests {
    use super::grow_cluster_buffer_bytes;

    #[test]
    fn cluster_buffer_growth_is_geometric_and_clamped() {
        let limit = 128 * 1024 * 1024;
        // Initial allocation rounds up to power-of-two headroom so +1 light counts do not churn.
        let cap1 = grow_cluster_buffer_bytes(600_000, 0, limit);
        assert_eq!(cap1, 1024 * 1024);
        assert!(cap1 >= 600_000 + 13_824);

        // Growing beyond cap1 doubles capacity instead of allocating exact size.
        let cap2 = grow_cluster_buffer_bytes(cap1 + 13_824, cap1, limit);
        assert_eq!(cap2, 2 * 1024 * 1024);

        // Clamps cleanly to 4-byte-aligned device limit.
        let tight = 1002;
        assert_eq!(grow_cluster_buffer_bytes(900, 512, tight), 1000);
        assert_eq!(grow_cluster_buffer_bytes(1000, 512, tight), 1000);
    }
}
