use nara_render_core::gpu::mesh_asset::index_ranges;
use nara_render_core::gpu::{compute_pipeline, sampled_texture_layout};
use std::{borrow::Cow, mem::size_of};

use crate::shader::builtin::culling::PBR_CULL;
use bytemuck::{Pod, Zeroable};
use nara_core::{Aabb3d, Mat4, Vec3};
use nara_render_core::{
    ViewportRect,
    gpu::{RenderPassContext, WgpuRenderError},
};
use wgpu::util::DrawIndexedIndirectArgs;

use super::{CommandLayout, IndirectBatch, RunBuffer, RunPipeline, missing_cull_data};

pub(super) const ARG_STRIDE: u64 = size_of::<DrawIndexedIndirectArgs>() as u64;
use crate::shader::builtin::culling::{
    PBR_CULL_CULL_MAIN_WORKGROUP_SIZE, PBR_CULL_CULL_RECOVER_WORKGROUP_SIZE, dispatch,
};
pub(super) const WORKGROUP_SIZE: u32 = PBR_CULL_CULL_MAIN_WORKGROUP_SIZE[0];
const _: () = assert!(WORKGROUP_SIZE == PBR_CULL_CULL_RECOVER_WORKGROUP_SIZE[0]);

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Params {
    viewport_origin: [u32; 2],
    instance_count: u32,
    argument_count: u32,
    current_clip: [[f32; 4]; 4],
    previous_clip: [[f32; 4]; 4],
    camera_origin: [f32; 3],
    min_screen_pixels: f32,
    viewport_size: [f32; 2],
    flags: u32,
    slot_stride: u32,
}

const SHARED_FIRST_INSTANCE: u32 = 8;

impl Params {
    pub(super) fn new(
        viewport: ViewportRect,
        clip: Mat4,
        (previous_clip, lod_history_valid): (Option<Mat4>, bool),
        (multi_draw, shared_first_instance): (bool, bool),
        camera_origin: Vec3,
        min_screen_pixels: f32,
        (instance_count, argument_count, slot_stride): (u32, u32, u32),
    ) -> Self {
        Self {
            viewport_origin: [viewport.physical_x, viewport.physical_y],
            instance_count,
            argument_count,
            current_clip: clip.to_cols_array_2d(),
            previous_clip: previous_clip.unwrap_or(clip).to_cols_array_2d(),
            camera_origin: camera_origin.to_array(),
            min_screen_pixels,
            viewport_size: [
                viewport.physical_width as f32,
                viewport.physical_height as f32,
            ],
            flags: u32::from(previous_clip.is_some())
                | (u32::from(lod_history_valid) << 1)
                | (u32::from(multi_draw) << 2)
                | (u32::from(shared_first_instance) * SHARED_FIRST_INSTANCE),
            slot_stride,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct InstanceBounds {
    minimum: [f32; 3],
    draw_slot: u32,
    maximum: [f32; 3],
    lod_group_plus_one: u32,
}

impl InstanceBounds {
    /// Stamp the view-local argument index without modifying the shared host rows.
    pub(in crate::gpu) fn with_lod_group(self, lod_group_plus_one: u32) -> Self {
        Self {
            lod_group_plus_one,
            ..self
        }
    }

    pub(in crate::gpu) fn shadow(self, group_index: u32) -> super::ShadowInstanceBounds {
        super::ShadowInstanceBounds {
            minimum: self.minimum,
            maximum: self.maximum,
            draw_slot: self.draw_slot,
            group_index,
        }
    }

    /// Packs an axis-aligned bounding box with its draw slot and LOD group index.
    pub(in crate::gpu) fn from_aabb(
        bounds: Aabb3d,
        draw_slot: u32,
        lod_group_plus_one: u32,
    ) -> Self {
        Self {
            minimum: bounds.min().to_array(),
            maximum: bounds.max().to_array(),
            draw_slot,
            lod_group_plus_one,
        }
    }

    /// Reconstructs the world-space AABB for CPU frustum checks (e.g. mip demand estimation).
    pub(in crate::gpu) fn aabb(self) -> Option<Aabb3d> {
        Aabb3d::new(
            Vec3::from_array(self.minimum),
            Vec3::from_array(self.maximum),
        )
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct DrawTemplate {
    index_count: u32,
    first_index: u32,
    base_vertex: i32,
    bounds_base: u32,
    slot_base: u32,
    instance_count: u32,
    submesh_count: u32,
    view_instance_base: u32,
    lod_level: u32,
    lod_count: u32,
    lod_hysteresis: f32,
    lod_transition_width: f32,
    lod1_transition: [f32; 2],
    lod2_transition: [f32; 2],
}

#[derive(Default)]
pub(in crate::gpu) struct CullScratch {
    pub(in crate::gpu) bounds: Vec<InstanceBounds>,
    templates: Vec<DrawTemplate>,
    pub(in crate::gpu) slot_stride: u32,
    pub(in crate::gpu) layout_signature: u64,
}

#[derive(Clone, Copy)]
pub(in crate::gpu) struct LodTemplateConfig {
    pub(in crate::gpu) level: u32,
    pub(in crate::gpu) count: u32,
    pub(in crate::gpu) transitions: [[f32; 2]; 2],
    pub(in crate::gpu) hysteresis: f32,
    pub(in crate::gpu) transition_width: f32,
}

impl CullScratch {
    pub(in crate::gpu) fn clear_templates(&mut self) {
        self.templates.clear();
    }

    pub(in crate::gpu) fn reserve_templates(
        &mut self,
        count: usize,
    ) -> Result<(), WgpuRenderError> {
        self.templates
            .try_reserve(count)
            .map_err(|_| WgpuRenderError::Capacity("3D indexed indirect commands"))
    }

    pub(in crate::gpu) fn write_commands(
        &mut self,
        mesh: &nara_asset::model::MeshAsset,
        id: IndirectBatch,
        bounds_base: u32,
        instances: std::ops::Range<u32>,
        (base, vertex): (u32, i32),
        lod: LodTemplateConfig,
    ) {
        let submeshes = index_ranges(mesh).count();
        let start = id.argument as usize;
        self.templates.resize(
            self.templates.len().max(start + submeshes),
            DrawTemplate::zeroed(),
        );
        for (index, range) in index_ranges(mesh).enumerate() {
            self.templates[start + index] = DrawTemplate {
                index_count: range.end - range.start,
                first_index: base + range.start,
                base_vertex: vertex,
                bounds_base,
                slot_base: id.instance_base,
                instance_count: instances.len() as u32,
                submesh_count: if index == 0 { submeshes as u32 } else { 0 },
                view_instance_base: instances.start,
                lod_level: lod.level,
                lod_count: lod.count,
                lod_hysteresis: lod.hysteresis,
                lod_transition_width: lod.transition_width,
                lod1_transition: lod.transitions[0],
                lod2_transition: lod.transitions[1],
            };
        }
    }

    pub(in crate::gpu) fn argument_count(&self) -> u32 {
        self.templates.len() as u32
    }
}

pub(super) const INSTANCE_STRIDE: u64 = size_of::<InstanceBounds>() as u64;
// The primary and recovery streams each reserve the same worst-case budget.
pub(super) fn argument_stride(layout: CommandLayout) -> u64 {
    (2 * layout.stride()).max(size_of::<DrawTemplate>() as u64)
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct Capacities {
    instances: u64,
    slots: u64,
    arguments: u64,
}

impl Capacities {
    fn grow(
        self,
        storage: u64,
        instances: u32,
        slots: u32,
        arguments: u32,
        layout: CommandLayout,
    ) -> Result<Self, WgpuRenderError> {
        let capacity = |required: u32, stride, current| {
            let required = u64::from(required);
            let max = storage / stride;
            if required > max || max == 0 {
                return Err(WgpuRenderError::Capacity("3D culling buffers"));
            }
            Ok(u64::max(
                current,
                required.max(64).next_power_of_two().min(max),
            ))
        };
        Ok(Self {
            instances: capacity(instances, INSTANCE_STRIDE, self.instances)?,
            slots: capacity(slots, 2 * super::INDIRECT_INSTANCE_STRIDE, self.slots)?,
            arguments: capacity(arguments, argument_stride(layout), self.arguments)?,
        })
    }
}

#[derive(Default)]
pub(super) struct UploadCache {
    pub(super) bytes: Vec<u8>,
    #[cfg(test)]
    writes: usize,
}

impl UploadCache {
    pub(super) fn write(
        &mut self,
        context: &mut RenderPassContext<'_>,
        buffer: &wgpu::Buffer,
        bytes: &[u8],
    ) {
        if self.bytes != bytes {
            context.write_buffer(buffer, 0, bytes);
            self.bytes.clear();
            self.bytes.extend_from_slice(bytes);
            #[cfg(test)]
            {
                self.writes += 1;
            }
        }
    }
}

pub(super) struct CullBuffers {
    pub(super) runs: Option<RunBuffer>,
    capacities: Capacities,
    bounds: wgpu::Buffer,
    templates: wgpu::Buffer,
    pub(super) params: wgpu::Buffer,
    pub(super) arguments: wgpu::Buffer,
    pub(super) flags: wgpu::Buffer,
    pub(super) slots: wgpu::Buffer,
    pub(super) lod_history: wgpu::Buffer,
    pub(super) lod_history_generation: u64,
    bounds_upload: UploadCache,
    templates_upload: UploadCache,
    params_upload: UploadCache,
    bind_group: Option<(wgpu::TextureView, wgpu::BindGroup)>,
}

impl CullBuffers {
    #[cfg(test)]
    pub(super) fn static_upload_counts(&self) -> (usize, usize) {
        (self.bounds_upload.writes, self.templates_upload.writes)
    }

    pub(super) fn fit<'a>(
        slot: &'a mut Option<Self>,
        context: &mut RenderPassContext<'_>,
        instances: u32,
        slots: u32,
        arguments: u32,
        layout: CommandLayout,
    ) -> Result<(&'a mut Self, bool), WgpuRenderError> {
        let old = slot
            .as_ref()
            .map_or(Capacities::default(), |buffers| buffers.capacities);
        if u64::from(instances) <= old.instances
            && u64::from(slots) <= old.slots
            && u64::from(arguments) <= old.arguments
        {
            return Ok((slot.as_mut().ok_or(missing_cull_data())?, false));
        }
        let limits = context.device.limits();
        let capacity = old.grow(
            limits
                .max_buffer_size
                .min(limits.max_storage_buffer_binding_size),
            instances,
            slots,
            arguments,
            layout,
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
        let instance_buffers =
            |make: &mut dyn FnMut(&'static str, u64, wgpu::BufferUsages) -> wgpu::Buffer| {
                (
                    make(
                        "nara_3d_cull_bounds",
                        capacity.instances * INSTANCE_STRIDE,
                        upload,
                    ),
                    make("nara_3d_cull_candidates", capacity.instances * 4, output),
                    make("nara_3d_cull_lod_history", capacity.instances * 4, output),
                )
            };
        let slot_buffer =
            |make: &mut dyn FnMut(&'static str, u64, wgpu::BufferUsages) -> wgpu::Buffer| {
                make(
                    "nara_3d_cull_slots",
                    capacity.slots * 2 * super::INDIRECT_INSTANCE_STRIDE,
                    output | wgpu::BufferUsages::VERTEX,
                )
            };
        let command_buffers =
            |make: &mut dyn FnMut(&'static str, u64, wgpu::BufferUsages) -> wgpu::Buffer| {
                (
                    make(
                        "nara_3d_cull_templates",
                        capacity.arguments * size_of::<DrawTemplate>() as u64,
                        upload,
                    ),
                    make(
                        "nara_3d_cull_arguments",
                        capacity.arguments * 2 * layout.stride(),
                        output | wgpu::BufferUsages::INDIRECT,
                    ),
                )
            };
        let history_reset = slot.is_none() || capacity.instances != old.instances;
        if let Some(buffers) = slot {
            if capacity.instances != old.instances {
                (buffers.bounds, buffers.flags, buffers.lod_history) = instance_buffers(&mut make);
                buffers.lod_history_generation = buffers.lod_history_generation.wrapping_add(1);
                buffers.bounds_upload.bytes.clear();
            }
            if capacity.slots != old.slots {
                buffers.slots = slot_buffer(&mut make);
            }
            if capacity.arguments != old.arguments {
                (buffers.templates, buffers.arguments) = command_buffers(&mut make);
                buffers.templates_upload.bytes.clear();
                buffers.runs = None;
            }
            buffers.capacities = capacity;
            buffers.bind_group = None;
        } else {
            let (bounds, flags, lod_history) = instance_buffers(&mut make);
            let slots = slot_buffer(&mut make);
            let (templates, arguments) = command_buffers(&mut make);
            *slot = Some(Self {
                runs: None,
                capacities: capacity,
                bounds,
                flags,
                slots,
                lod_history,
                lod_history_generation: 1,
                templates,
                arguments,
                params: make(
                    "nara_3d_cull_params",
                    size_of::<Params>() as u64,
                    wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                ),
                bounds_upload: UploadCache::default(),
                templates_upload: UploadCache::default(),
                params_upload: UploadCache::default(),
                bind_group: None,
            });
        }
        Ok((slot.as_mut().ok_or(missing_cull_data())?, history_reset))
    }

    pub(super) fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        scratch: &CullScratch,
        params: Params,
    ) {
        self.params_upload
            .write(context, &self.params, bytemuck::bytes_of(&params));
        self.bounds_upload
            .write(context, &self.bounds, bytemuck::cast_slice(&scratch.bounds));
        self.templates_upload.write(
            context,
            &self.templates,
            bytemuck::cast_slice(&scratch.templates),
        );
    }

    pub(super) fn bind(
        &mut self,
        device: &wgpu::Device,
        pipeline: &CullPipeline,
        pyramid: &wgpu::TextureView,
    ) {
        if self
            .bind_group
            .as_ref()
            .is_some_and(|(bound, _)| bound == pyramid)
        {
            return;
        }
        use nara_render_core::gpu::{bind_group, binding};
        let group = bind_group(
            device,
            "nara_3d_culling",
            &pipeline.layout,
            &[
                binding(0, self.params.as_entire_binding()),
                binding(1, self.bounds.as_entire_binding()),
                binding(2, self.templates.as_entire_binding()),
                binding(3, self.arguments.as_entire_binding()),
                binding(4, self.flags.as_entire_binding()),
                binding(5, wgpu::BindingResource::TextureView(pyramid)),
                binding(6, self.slots.as_entire_binding()),
                binding(7, self.lod_history.as_entire_binding()),
            ],
        );
        self.bind_group = Some((pyramid.clone(), group));
    }
}

pub(super) struct CullPipeline {
    layout: wgpu::BindGroupLayout,
    shader: wgpu::ShaderModule,
    cache: Option<wgpu::PipelineCache>,
    runs: std::sync::OnceLock<RunPipeline>,
    variants: [std::sync::OnceLock<wgpu::ComputePipeline>; 4],
}

impl CullPipeline {
    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        use super::{BufferBindingType::Uniform, READ, WRITE, cull_buffer};
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_3d_culling"),
            entries: &[
                cull_buffer(0, Uniform, size_of::<Params>() as u64),
                cull_buffer(1, READ, size_of::<InstanceBounds>() as u64),
                cull_buffer(2, READ, size_of::<DrawTemplate>() as u64),
                cull_buffer(3, WRITE, ARG_STRIDE),
                cull_buffer(4, WRITE, size_of::<u32>() as u64),
                sampled_texture_layout(
                    5,
                    wgpu::TextureSampleType::Float { filterable: false },
                    false,
                ),
                cull_buffer(6, WRITE, super::INDIRECT_INSTANCE_STRIDE),
                cull_buffer(7, WRITE, size_of::<u32>() as u64),
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_3d_culling"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(PBR_CULL())),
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
            .get_or_init(|| RunPipeline::new(device, &self.shader, self.cache.as_ref(), false))
    }
    pub(super) fn pipeline(&self, device: &wgpu::Device, index: usize) -> &wgpu::ComputePipeline {
        let entry = [
            "cull_main",
            "cull_recover",
            "compact_main",
            "compact_recovered",
        ][index];
        self.variants[index].get_or_init(|| {
            compute_pipeline(
                device,
                &self.shader,
                &self.layout,
                entry,
                self.cache.as_ref(),
            )
        })
    }
    pub(super) fn resident(&self, index: usize) -> bool {
        self.variants[index].get().is_some()
    }

    pub(super) fn dispatch(
        &self,
        context: &mut RenderPassContext<'_>,
        buffers: &CullBuffers,
        (instances, arguments): (u32, u32),
        recover: bool,
    ) -> Result<(), WgpuRenderError> {
        let (_, group) = buffers.bind_group.as_ref().ok_or(missing_cull_data())?;
        let classify = self.pipeline(context.device, usize::from(recover));
        let compact = self.pipeline(context.device, 2 + usize::from(recover));
        let max_groups = context.device.limits().max_compute_workgroups_per_dimension;
        let mut pass = context
            .encoder
            .begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_3d_cull"),
                timestamp_writes: None,
            });
        pass.set_bind_group(0, group, &[]);
        let mut dispatch = |pipeline, workgroups: u32| {
            let x = workgroups.min(max_groups);
            pass.set_pipeline(pipeline);
            pass.dispatch_workgroups(x, workgroups.div_ceil(x), 1);
        };
        dispatch(
            classify,
            dispatch::dispatch_workgroups_1d(instances, PBR_CULL_CULL_MAIN_WORKGROUP_SIZE)[0],
        );
        dispatch(compact, arguments);
        if let Some(runs) = &buffers.runs {
            runs.dispatch(
                &mut pass,
                self.run_pipeline(context.device),
                recover,
                1,
                max_groups,
            );
        }
        Ok(())
    }
}
#[cfg(test)]
#[path = "../../../tests/unit/gpu/gpu_driven/cull.rs"]
mod tests;
