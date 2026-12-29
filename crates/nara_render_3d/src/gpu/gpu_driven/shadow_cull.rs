use std::{borrow::Cow, mem::size_of, sync::OnceLock};

use bytemuck::{Pod, Zeroable};
use nara_core::{Aabb3d, Mat4, Vec3};
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError, compute_pipeline};

use crate::shader::builtin::culling::{
    PBR_SHADOW_CULL, PBR_SHADOW_CULL_CLEAR_SHADOW_ARGS_REFLECTION,
    PBR_SHADOW_CULL_CULL_SHADOW_REFLECTION, PBR_SHADOW_CULL_FINALIZE_SHADOW_ARGS_REFLECTION,
    dispatch,
};

use super::{
    ARG_STRIDE, CommandLayout, INDIRECT_INSTANCE_STRIDE, RunBuffer, RunPipeline, UploadCache,
    missing_cull_data,
};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::gpu) enum ShadowCullStage {
    Clear,
    Cull,
    Finalize,
}

impl ShadowCullStage {
    pub(in crate::gpu) const ALL: [Self; 3] = [Self::Clear, Self::Cull, Self::Finalize];

    fn reflection(self) -> &'static nara_render_core::ComputeEntryReflection {
        match self {
            Self::Clear => &PBR_SHADOW_CULL_CLEAR_SHADOW_ARGS_REFLECTION,
            Self::Cull => &PBR_SHADOW_CULL_CULL_SHADOW_REFLECTION,
            Self::Finalize => &PBR_SHADOW_CULL_FINALIZE_SHADOW_ARGS_REFLECTION,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::gpu) enum ShadowTarget {
    Csm,
    Atlas,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct ShadowCullParams {
    pub(in crate::gpu) instance_count: u32,
    pub(in crate::gpu) command_count: u32,
    pub(in crate::gpu) layer_count: u32,
    pub(in crate::gpu) slots_per_layer: u32,
    pub(in crate::gpu) camera_origin: [f32; 3],
    pub(in crate::gpu) lod_distance_scale: f32,
    pub(super) multi_draw: u32,
    pub(super) shared_first_instance: u32,
    pub(super) run_count: u32,
    pub(super) padding: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct ShadowLayerCamera {
    pub(in crate::gpu) clip: [[f32; 4]; 4],
    pub(in crate::gpu) origin: [f32; 3],
    pub(in crate::gpu) min_texels: f32,
    pub(in crate::gpu) resolution: [f32; 2],
    pub(in crate::gpu) lod_bias: u32,
    pub(in crate::gpu) source_layer: u32,
}

impl ShadowLayerCamera {
    pub(in crate::gpu) fn new(
        source_layer: u32,
        clip: Mat4,
        origin: Vec3,
        resolution: [f32; 2],
        min_texels: f32,
        lod_bias: u32,
    ) -> Self {
        Self {
            clip: clip.to_cols_array_2d(),
            origin: origin.to_array(),
            min_texels,
            resolution,
            lod_bias,
            source_layer,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct ShadowInstanceBounds {
    pub(in crate::gpu) minimum: [f32; 3],
    pub(in crate::gpu) draw_slot: u32,
    pub(in crate::gpu) maximum: [f32; 3],
    pub(in crate::gpu) group_index: u32,
}

impl ShadowInstanceBounds {
    pub(in crate::gpu) fn new(bounds: Aabb3d, draw_slot: u32, group_index: u32) -> Self {
        Self {
            minimum: bounds.min().to_array(),
            draw_slot,
            maximum: bounds.max().to_array(),
            group_index,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct ShadowHostGroup {
    pub(in crate::gpu) lod_commands: [u32; 4],
    pub(in crate::gpu) lod_slot_bases: [u32; 4],
    pub(in crate::gpu) lod_thresholds: [f32; 2],
    pub(in crate::gpu) proxy_command: u32,
    pub(in crate::gpu) proxy_padding: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct ShadowDrawTemplate {
    pub(in crate::gpu) index_count: u32,
    pub(in crate::gpu) first_index: u32,
    pub(in crate::gpu) base_vertex: i32,
    pub(in crate::gpu) submesh_count: u32,
    pub(in crate::gpu) slot_base: u32,
}

#[derive(Default)]
pub(in crate::gpu) struct ShadowCullScratch {
    pub(in crate::gpu) runs: Vec<super::MegaIndirectRun>,
    pub(in crate::gpu) order: crate::gpu::batch::IndirectOrder,
    pub(in crate::gpu) layers: Vec<ShadowLayerCamera>,
    pub(in crate::gpu) bounds: Vec<ShadowInstanceBounds>,
    pub(in crate::gpu) groups: Vec<ShadowHostGroup>,
    pub(in crate::gpu) templates: Vec<ShadowDrawTemplate>,
    pub(in crate::gpu) slots_per_layer: u32,
}

impl ShadowCullScratch {
    pub(in crate::gpu) fn is_empty(&self) -> bool {
        self.bounds.is_empty() || self.templates.is_empty() || self.layers.is_empty()
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct ShadowCapacities {
    layers: u64,
    instances: u64,
    groups: u64,
    templates: u64,
    flat_commands: u64,
    total_slots: u64,
}

impl ShadowCapacities {
    fn grow(
        self,
        storage: u64,
        layout: CommandLayout,
        (layers, instances, groups, templates, flat_commands, total_slots): (
            u32,
            u32,
            u32,
            u32,
            u32,
            u32,
        ),
    ) -> Result<Self, WgpuRenderError> {
        let cap = |required: u32, stride: u64, current: u64, floor: u64| {
            let required = u64::from(required);
            let max = storage / stride;
            if required > max || max == 0 {
                return Err(WgpuRenderError::Capacity("3D shadow culling buffers"));
            }
            Ok(u64::max(
                current,
                required.max(floor).next_power_of_two().min(max),
            ))
        };
        Ok(Self {
            layers: cap(
                layers,
                size_of::<ShadowLayerCamera>() as u64,
                self.layers,
                4,
            )?,
            instances: cap(
                instances,
                size_of::<ShadowInstanceBounds>() as u64,
                self.instances,
                64,
            )?,
            groups: cap(groups, size_of::<ShadowHostGroup>() as u64, self.groups, 16)?,
            templates: cap(
                templates,
                size_of::<ShadowDrawTemplate>() as u64,
                self.templates,
                32,
            )?,
            flat_commands: cap(flat_commands, layout.stride(), self.flat_commands, 64)?,
            total_slots: cap(total_slots, INDIRECT_INSTANCE_STRIDE, self.total_slots, 64)?,
        })
    }
}

pub(super) struct ShadowCullBuffers {
    pub(super) runs: Option<RunBuffer>,
    capacities: ShadowCapacities,
    pub(super) params: wgpu::Buffer,
    layers: wgpu::Buffer,
    bounds: wgpu::Buffer,
    groups: wgpu::Buffer,
    templates: wgpu::Buffer,
    pub(super) arguments: wgpu::Buffer,
    pub(super) slots: wgpu::Buffer,
    params_upload: UploadCache,
    layers_upload: UploadCache,
    bounds_upload: UploadCache,
    groups_upload: UploadCache,
    templates_upload: UploadCache,
    bind_group: Option<wgpu::BindGroup>,
}

impl UploadCache {
    // Each mirror belongs to a single allocation. Growth and device changes
    // recreate all mirrors alongside the buffers.
    fn write_rows<T: Pod>(&mut self, rows: &[T], mut write: impl FnMut(u64, &[u8])) {
        let bytes: &[u8] = bytemuck::cast_slice(rows);
        if self.bytes == bytes {
            return;
        }
        if self.bytes.len() != bytes.len() {
            if !bytes.is_empty() {
                write(0, bytes);
            }
            self.bytes.clear();
            self.bytes.extend_from_slice(bytes);
            return;
        }
        // Skip clean blocks in bulk. Within dirty blocks compare aligned words
        // bytewise, preserving signed zeros and NaN payloads across record boundaries.
        // Fall back to a single tail upload if a bulk animated crowd exceeds the sparse
        // write budget so we never emit tens of thousands of tiny `queue.write_buffer` calls.
        const WORD: usize = wgpu::COPY_BUFFER_ALIGNMENT as usize;
        const BLOCK: usize = 64 * WORD;
        const MAX_SPARSE_WRITES: usize = 32;
        debug_assert!(size_of::<T>().is_multiple_of(WORD));
        let mut offset = 0;
        let mut writes = 0usize;
        while offset < bytes.len() {
            let end = (offset + BLOCK).min(bytes.len());
            if self.bytes[offset..end] == bytes[offset..end] {
                offset = end;
                continue;
            }
            while offset < end {
                let first = offset;
                while offset < bytes.len()
                    && self.bytes[offset..offset + WORD] != bytes[offset..offset + WORD]
                {
                    offset += WORD;
                }
                if offset > first {
                    if writes >= MAX_SPARSE_WRITES {
                        write(first as u64, &bytes[first..]);
                        self.bytes[first..].copy_from_slice(&bytes[first..]);
                        return;
                    }
                    write(first as u64, &bytes[first..offset]);
                    self.bytes[first..offset].copy_from_slice(&bytes[first..offset]);
                    writes += 1;
                }
                offset += WORD;
            }
        }
    }
}

impl ShadowCullBuffers {
    pub(super) fn fit<'a>(
        slot: &'a mut Option<Self>,
        context: &mut RenderPassContext<'_>,
        scratch: &ShadowCullScratch,
        layout: CommandLayout,
    ) -> Result<&'a mut Self, WgpuRenderError> {
        let layers = u32::try_from(scratch.layers.len())
            .map_err(|_| WgpuRenderError::Capacity("3D shadow cull layers"))?;
        let instances = u32::try_from(scratch.bounds.len())
            .map_err(|_| WgpuRenderError::Capacity("3D shadow cull instances"))?;
        let groups = u32::try_from(scratch.groups.len())
            .map_err(|_| WgpuRenderError::Capacity("3D shadow cull groups"))?;
        let templates = u32::try_from(scratch.templates.len())
            .map_err(|_| WgpuRenderError::Capacity("3D shadow cull templates"))?;
        let flat_commands = layers
            .checked_mul(templates)
            .ok_or(WgpuRenderError::Capacity("3D shadow cull commands"))?;
        let total_slots = layers
            .checked_mul(scratch.slots_per_layer)
            .ok_or(WgpuRenderError::Capacity("3D shadow cull slots"))?;

        let old = slot
            .as_ref()
            .map_or(ShadowCapacities::default(), |b| b.capacities);
        if u64::from(layers) <= old.layers
            && u64::from(instances) <= old.instances
            && u64::from(groups) <= old.groups
            && u64::from(templates) <= old.templates
            && u64::from(flat_commands) <= old.flat_commands
            && u64::from(total_slots) <= old.total_slots
        {
            return slot.as_mut().ok_or(missing_cull_data());
        }

        let limits = context.device.limits();
        let storage = limits
            .max_buffer_size
            .min(limits.max_storage_buffer_binding_size);
        let cap = old.grow(
            storage,
            layout,
            (
                layers,
                instances,
                groups,
                templates,
                flat_commands,
                total_slots,
            ),
        )?;

        let mut make = |label, size, usage| {
            context.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let upload = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST;
        let output = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC;

        if let Some(buffers) = slot {
            if cap.layers != old.layers {
                buffers.layers = make(
                    "nara_3d_shadow_cull_layers",
                    cap.layers * size_of::<ShadowLayerCamera>() as u64,
                    upload,
                );
                buffers.layers_upload.bytes.clear();
            }
            if cap.instances != old.instances {
                buffers.bounds = make(
                    "nara_3d_shadow_cull_bounds",
                    cap.instances * size_of::<ShadowInstanceBounds>() as u64,
                    upload,
                );
                buffers.bounds_upload.bytes.clear();
            }
            if cap.groups != old.groups {
                buffers.groups = make(
                    "nara_3d_shadow_cull_groups",
                    cap.groups * size_of::<ShadowHostGroup>() as u64,
                    upload,
                );
                buffers.groups_upload.bytes.clear();
            }
            if cap.templates != old.templates {
                buffers.templates = make(
                    "nara_3d_shadow_cull_templates",
                    cap.templates * size_of::<ShadowDrawTemplate>() as u64,
                    upload,
                );
                buffers.templates_upload.bytes.clear();
            }
            if cap.flat_commands != old.flat_commands {
                buffers.runs = None;
                buffers.arguments = make(
                    "nara_3d_shadow_cull_arguments",
                    cap.flat_commands * layout.stride(),
                    output | wgpu::BufferUsages::INDIRECT,
                );
            }
            if cap.total_slots != old.total_slots {
                buffers.slots = make(
                    "nara_3d_shadow_cull_slots",
                    cap.total_slots * INDIRECT_INSTANCE_STRIDE,
                    output | wgpu::BufferUsages::VERTEX,
                );
            }
            buffers.capacities = cap;
            buffers.bind_group = None;
        } else {
            *slot = Some(Self {
                runs: None,
                capacities: cap,
                params: make(
                    "nara_3d_shadow_cull_params",
                    size_of::<ShadowCullParams>() as u64,
                    wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                ),
                layers: make(
                    "nara_3d_shadow_cull_layers",
                    cap.layers * size_of::<ShadowLayerCamera>() as u64,
                    upload,
                ),
                bounds: make(
                    "nara_3d_shadow_cull_bounds",
                    cap.instances * size_of::<ShadowInstanceBounds>() as u64,
                    upload,
                ),
                groups: make(
                    "nara_3d_shadow_cull_groups",
                    cap.groups * size_of::<ShadowHostGroup>() as u64,
                    upload,
                ),
                templates: make(
                    "nara_3d_shadow_cull_templates",
                    cap.templates * size_of::<ShadowDrawTemplate>() as u64,
                    upload,
                ),
                arguments: make(
                    "nara_3d_shadow_cull_arguments",
                    cap.flat_commands * layout.stride(),
                    output | wgpu::BufferUsages::INDIRECT,
                ),
                slots: make(
                    "nara_3d_shadow_cull_slots",
                    cap.total_slots * INDIRECT_INSTANCE_STRIDE,
                    output | wgpu::BufferUsages::VERTEX,
                ),
                params_upload: UploadCache::default(),
                layers_upload: UploadCache::default(),
                bounds_upload: UploadCache::default(),
                groups_upload: UploadCache::default(),
                templates_upload: UploadCache::default(),
                bind_group: None,
            });
        }
        slot.as_mut().ok_or(missing_cull_data())
    }

    pub(super) fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scratch: &ShadowCullScratch,
        params: ShadowCullParams,
    ) {
        self.params_upload
            .write(context, &self.params, bytemuck::bytes_of(&params));
        self.layers_upload
            .write_rows(&scratch.layers, |offset, bytes| {
                context.write_buffer(&self.layers, offset, bytes);
            });
        self.bounds_upload
            .write_rows(&scratch.bounds, |offset, bytes| {
                context.write_buffer(&self.bounds, offset, bytes);
            });
        self.groups_upload
            .write_rows(&scratch.groups, |offset, bytes| {
                context.write_buffer(&self.groups, offset, bytes);
            });
        self.templates_upload
            .write_rows(&scratch.templates, |offset, bytes| {
                context.write_buffer(&self.templates, offset, bytes);
            });
    }

    pub(super) fn bind(&mut self, device: &wgpu::Device, pipeline: &ShadowCullPipeline) {
        if self.bind_group.is_some() {
            return;
        }
        use nara_render_core::gpu::{bind_group, binding};
        self.bind_group = Some(bind_group(
            device,
            "nara_3d_shadow_culling",
            &pipeline.layout,
            &[
                binding(0, self.params.as_entire_binding()),
                binding(1, self.layers.as_entire_binding()),
                binding(2, self.bounds.as_entire_binding()),
                binding(3, self.groups.as_entire_binding()),
                binding(4, self.templates.as_entire_binding()),
                binding(5, self.arguments.as_entire_binding()),
                binding(6, self.slots.as_entire_binding()),
            ],
        ));
    }
}

pub(super) struct ShadowCullPipeline {
    layout: wgpu::BindGroupLayout,
    shader: wgpu::ShaderModule,
    cache: Option<wgpu::PipelineCache>,
    runs: std::sync::OnceLock<RunPipeline>,
    variants: [OnceLock<wgpu::ComputePipeline>; ShadowCullStage::ALL.len()],
}

impl ShadowCullPipeline {
    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        use super::{BufferBindingType::Uniform, READ, WRITE, cull_buffer};
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_3d_shadow_culling"),
            entries: &[
                cull_buffer(0, Uniform, size_of::<ShadowCullParams>() as u64),
                cull_buffer(1, READ, size_of::<ShadowLayerCamera>() as u64),
                cull_buffer(2, READ, size_of::<ShadowInstanceBounds>() as u64),
                cull_buffer(3, READ, size_of::<ShadowHostGroup>() as u64),
                cull_buffer(4, READ, size_of::<ShadowDrawTemplate>() as u64),
                cull_buffer(5, WRITE, ARG_STRIDE),
                cull_buffer(6, WRITE, INDIRECT_INSTANCE_STRIDE),
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_3d_shadow_culling"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(PBR_SHADOW_CULL())),
        });
        Self {
            layout,
            shader,
            cache: cache.cloned(),
            runs: Default::default(),
            variants: Default::default(),
        }
    }

    pub(super) fn run_pipeline(&self, device: &wgpu::Device) -> &RunPipeline {
        self.runs
            .get_or_init(|| RunPipeline::new(device, &self.shader, self.cache.as_ref(), true))
    }
    pub(super) fn pipeline(
        &self,
        device: &wgpu::Device,
        stage: ShadowCullStage,
    ) -> (&wgpu::ComputePipeline, bool) {
        let slot = &self.variants[stage as usize];
        let hit = slot.get().is_some();
        let pipeline = slot.get_or_init(|| {
            compute_pipeline(
                device,
                &self.shader,
                &self.layout,
                stage.reflection().entry_point,
                self.cache.as_ref(),
            )
        });
        (pipeline, hit)
    }

    pub(super) fn dispatch(
        &self,
        context: &mut RenderPassContext<'_>,
        buffers: &ShadowCullBuffers,
        params: ShadowCullParams,
    ) -> Result<(), WgpuRenderError> {
        let group = buffers.bind_group.as_ref().ok_or(missing_cull_data())?;
        let max_groups = context.device.limits().max_compute_workgroups_per_dimension;
        let mut pass = context
            .encoder
            .begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_3d_shadow_cull"),
                timestamp_writes: None,
            });
        pass.set_bind_group(0, group, &[]);
        for stage in ShadowCullStage::ALL {
            let count = match stage {
                ShadowCullStage::Clear | ShadowCullStage::Finalize => {
                    params.layer_count * params.command_count
                }
                ShadowCullStage::Cull => params.instance_count,
            };
            let workgroups =
                dispatch::dispatch_workgroups_1d(count, stage.reflection().workgroup_size)[0];
            let x = workgroups.min(max_groups).max(1);
            pass.set_pipeline(self.pipeline(context.device, stage).0);
            pass.dispatch_workgroups(x, workgroups.div_ceil(x), 1);
        }
        if let Some(runs) = &buffers.runs {
            runs.dispatch(
                &mut pass,
                self.run_pipeline(context.device),
                false,
                params.layer_count,
                max_groups,
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(in crate::gpu) struct ShadowIndirectView<'a> {
    pub(in crate::gpu) runs: &'a [super::MegaIndirectRun],
    pub(in crate::gpu) cascade_work: [[u32; 3]; 3],
    args: &'a wgpu::Buffer,
    slots: &'a wgpu::Buffer,
    command_count: u32,
    layer_count: u32,
    slots_per_layer: u32,
    pub(in crate::gpu) clear_custom_group: bool,
    multi_draw: bool,
    shared_first_instance: bool,
}

impl<'a> ShadowIndirectView<'a> {
    pub(super) fn new(
        buffers: &'a ShadowCullBuffers,
        params: ShadowCullParams,
        scratch: &'a ShadowCullScratch,
        clear_custom_group: bool,
    ) -> Self {
        let ShadowCullParams {
            command_count,
            layer_count,
            slots_per_layer,
            instance_count,
            ..
        } = params;
        let mut cascade_work = [[0; 3]; 3];
        for layer in &scratch.layers {
            if let Some(work) = cascade_work.get_mut(layer.source_layer as usize) {
                work[0] += command_count;
                work[1] += instance_count;
                work[2] += command_count;
            }
        }
        Self {
            runs: &scratch.runs,
            cascade_work,
            args: &buffers.arguments,
            slots: &buffers.slots,
            command_count,
            layer_count,
            slots_per_layer,
            clear_custom_group,
            multi_draw: params.multi_draw != 0,
            shared_first_instance: params.shared_first_instance != 0,
        }
    }

    pub(in crate::gpu) fn draw_run(
        self,
        state: &mut crate::gpu::draw::DrawState<'a>,
        pass: &mut wgpu::RenderPass<'_>,
        layer: u32,
        index: usize,
        instance_capacity: u32,
    ) -> usize {
        let run = &self.runs[index];
        let slot = layer * self.slots_per_layer + run.slot_base;
        let base = layer * self.command_count + run.command_range.start;
        super::draw_indirect(
            state,
            pass,
            self.args,
            (self.slots, self.shared_first_instance),
            slot..slot + instance_capacity,
            base..base + run.command_range.len() as u32,
            self.multi_draw.then_some((
                self.layer_count * self.command_count,
                layer * self.runs.len() as u32 + index as u32,
            )),
        )
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/gpu_driven/shadow_cull_tests.rs"]
mod tests;
