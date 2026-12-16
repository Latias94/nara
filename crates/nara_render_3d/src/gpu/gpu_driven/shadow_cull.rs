use std::{borrow::Cow, mem::size_of, num::NonZeroU64};

use bytemuck::{Pod, Zeroable};
use nara_core::{Aabb3d, Mat4, Vec3};
use nara_render_core::gpu::{
    RenderPassContext, WgpuRenderError, compute_pipeline, dispatch_compute,
};

use crate::shader::builtin::{
    PBR_SHADOW_CULL, PBR_SHADOW_CULL_CLEAR_SHADOW_ARGS_WORKGROUP_SIZE,
    PBR_SHADOW_CULL_CULL_SHADOW_WORKGROUP_SIZE,
    PBR_SHADOW_CULL_FINALIZE_SHADOW_ARGS_WORKGROUP_SIZE, dispatch,
};

use super::{ARG_STRIDE, INDIRECT_INSTANCE_STRIDE, UploadCache, missing_cull_data};

const CLEAR_WG: [u32; 3] = PBR_SHADOW_CULL_CLEAR_SHADOW_ARGS_WORKGROUP_SIZE;
const CULL_WG: [u32; 3] = PBR_SHADOW_CULL_CULL_SHADOW_WORKGROUP_SIZE;
const FINALIZE_WG: [u32; 3] = PBR_SHADOW_CULL_FINALIZE_SHADOW_ARGS_WORKGROUP_SIZE;

// Indirect args region + native multi-draw count region (each 5 u32 words = ARG_STRIDE bytes).
const SHADOW_COMMAND_BYTES: u64 = 2 * ARG_STRIDE;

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
}

#[derive(Default)]
pub(in crate::gpu) struct ShadowCullScratch {
    pub(in crate::gpu) layers: Vec<ShadowLayerCamera>,
    pub(in crate::gpu) bounds: Vec<ShadowInstanceBounds>,
    pub(in crate::gpu) groups: Vec<ShadowHostGroup>,
    pub(in crate::gpu) templates: Vec<ShadowDrawTemplate>,
    pub(in crate::gpu) slots_per_layer: u32,
}

impl ShadowCullScratch {
    pub(in crate::gpu) fn clear(&mut self) {
        self.layers.clear();
        self.bounds.clear();
        self.groups.clear();
        self.templates.clear();
        self.slots_per_layer = 0;
    }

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
            flat_commands: cap(flat_commands, SHADOW_COMMAND_BYTES, self.flat_commands, 64)?,
            total_slots: cap(total_slots, INDIRECT_INSTANCE_STRIDE, self.total_slots, 64)?,
        })
    }
}

pub(super) struct ShadowCullBuffers {
    capacities: ShadowCapacities,
    params: wgpu::Buffer,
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

impl ShadowCullBuffers {
    pub(super) fn fit<'a>(
        slot: &'a mut Option<Self>,
        context: &mut RenderPassContext<'_>,
        scratch: &ShadowCullScratch,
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
                buffers.arguments = make(
                    "nara_3d_shadow_cull_arguments",
                    cap.flat_commands * SHADOW_COMMAND_BYTES,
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
                    cap.flat_commands * SHADOW_COMMAND_BYTES,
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
            .write(context, &self.layers, bytemuck::cast_slice(&scratch.layers));
        self.bounds_upload
            .write(context, &self.bounds, bytemuck::cast_slice(&scratch.bounds));
        self.groups_upload
            .write(context, &self.groups, bytemuck::cast_slice(&scratch.groups));
        self.templates_upload.write(
            context,
            &self.templates,
            bytemuck::cast_slice(&scratch.templates),
        );
    }

    pub(super) fn bind(&mut self, device: &wgpu::Device, pipeline: &ShadowCullPipeline) {
        if self.bind_group.is_some() {
            return;
        }
        let entries = [
            self.params.as_entire_binding(),
            self.layers.as_entire_binding(),
            self.bounds.as_entire_binding(),
            self.groups.as_entire_binding(),
            self.templates.as_entire_binding(),
            self.arguments.as_entire_binding(),
            self.slots.as_entire_binding(),
        ];
        let entries = std::array::from_fn::<_, 7, _>(|binding| wgpu::BindGroupEntry {
            binding: binding as u32,
            resource: entries[binding].clone(),
        });
        self.bind_group = Some(nara_render_core::gpu::GpuContext::create_bind_group(
            device,
            &wgpu::BindGroupDescriptor {
                label: Some("nara_3d_shadow_culling"),
                layout: &pipeline.layout,
                entries: &entries,
            },
        ));
    }
}

pub(super) struct ShadowCullPipeline {
    layout: wgpu::BindGroupLayout,
    clear: wgpu::ComputePipeline,
    cull: wgpu::ComputePipeline,
    finalize: wgpu::ComputePipeline,
}

impl ShadowCullPipeline {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let buffer = |binding, ty, size| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty,
                has_dynamic_offset: false,
                min_binding_size: NonZeroU64::new(size),
            },
            count: None,
        };
        let storage = |binding, read_only, size| {
            buffer(
                binding,
                wgpu::BufferBindingType::Storage { read_only },
                size,
            )
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_3d_shadow_culling"),
            entries: &[
                buffer(
                    0,
                    wgpu::BufferBindingType::Uniform,
                    size_of::<ShadowCullParams>() as u64,
                ),
                storage(1, true, size_of::<ShadowLayerCamera>() as u64),
                storage(2, true, size_of::<ShadowInstanceBounds>() as u64),
                storage(3, true, size_of::<ShadowHostGroup>() as u64),
                storage(4, true, size_of::<ShadowDrawTemplate>() as u64),
                storage(5, false, ARG_STRIDE),
                storage(6, false, INDIRECT_INSTANCE_STRIDE),
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_3d_shadow_culling"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(PBR_SHADOW_CULL)),
        });
        Self {
            clear: compute_pipeline(device, &shader, &layout, "clear_shadow_args"),
            cull: compute_pipeline(device, &shader, &layout, "cull_shadow"),
            finalize: compute_pipeline(device, &shader, &layout, "finalize_shadow_args"),
            layout,
        }
    }

    pub(super) fn dispatch(
        &self,
        context: &mut RenderPassContext<'_>,
        buffers: &ShadowCullBuffers,
        params: ShadowCullParams,
    ) -> Result<(), WgpuRenderError> {
        let group = buffers.bind_group.as_ref().ok_or(missing_cull_data())?;
        let max_groups = context.device.limits().max_compute_workgroups_per_dimension;
        let mut run = |pipeline, workgroups: u32| {
            let x = workgroups.min(max_groups).max(1);
            dispatch_compute(
                context.encoder,
                Some("nara_3d_shadow_cull"),
                pipeline,
                group,
                [x, workgroups.div_ceil(x), 1],
            );
        };
        let total_cmds = params.layer_count * params.command_count;
        run(
            &self.clear,
            dispatch::dispatch_workgroups_1d(total_cmds, CLEAR_WG)[0],
        );
        run(
            &self.cull,
            dispatch::dispatch_workgroups_1d(params.instance_count, CULL_WG)[0],
        );
        run(
            &self.finalize,
            dispatch::dispatch_workgroups_1d(total_cmds, FINALIZE_WG)[0],
        );
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(in crate::gpu) struct ShadowIndirectView<'a> {
    pub(in crate::gpu) cascade_work: [[u32; 3]; 3],
    args: &'a wgpu::Buffer,
    slots: &'a wgpu::Buffer,
    command_count: u32,
    layer_count: u32,
    slots_per_layer: u32,
    pub(in crate::gpu) clear_custom_group: bool,
    multi_draw: bool,
}

impl<'a> ShadowIndirectView<'a> {
    pub(super) fn new(
        buffers: &'a ShadowCullBuffers,
        params: ShadowCullParams,
        layers: &[ShadowLayerCamera],
        clear_custom_group: bool,
        multi_draw: bool,
    ) -> Self {
        let ShadowCullParams {
            command_count,
            layer_count,
            slots_per_layer,
            instance_count,
            ..
        } = params;
        let mut cascade_work = [[0; 3]; 3];
        for layer in layers {
            if let Some(work) = cascade_work.get_mut(layer.source_layer as usize) {
                *work = [command_count, instance_count, command_count];
            }
        }
        Self {
            cascade_work,
            args: &buffers.arguments,
            slots: &buffers.slots,
            command_count,
            layer_count,
            slots_per_layer,
            clear_custom_group,
            multi_draw,
        }
    }

    pub(in crate::gpu) fn draw(
        self,
        pass: &mut wgpu::RenderPass<'_>,
        layer: u32,
        command: u32,
        submeshes: u32,
        slot_base: u32,
        instance_capacity: u32,
    ) -> usize {
        let slot_start = u64::from(layer * self.slots_per_layer + slot_base);
        let slot_end = slot_start + u64::from(instance_capacity);
        pass.set_vertex_buffer(
            1,
            self.slots
                .slice(slot_start * INDIRECT_INSTANCE_STRIDE..slot_end * INDIRECT_INSTANCE_STRIDE),
        );
        let flat_cmd = layer * self.command_count + command;
        let total_cmds = self.layer_count * self.command_count;
        let draws = if self.multi_draw && submeshes > 1 {
            let count_index = total_cmds + flat_cmd;
            pass.multi_draw_indexed_indirect_count(
                self.args,
                u64::from(flat_cmd) * ARG_STRIDE,
                self.args,
                u64::from(count_index) * ARG_STRIDE,
                submeshes,
            );
            1
        } else {
            for argument in flat_cmd..flat_cmd + submeshes {
                pass.draw_indexed_indirect(self.args, u64::from(argument) * ARG_STRIDE);
            }
            submeshes as usize
        };
        pass.set_vertex_buffer(1, None);
        draws
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/gpu_driven/shadow_cull_tests.rs"]
mod tests;
