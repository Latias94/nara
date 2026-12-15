use nara_render_core::gpu::mesh_asset::{MeshPool, Vertex, index_ranges};
use nara_render_core::gpu::{compute_pipeline, dispatch_compute, sampled_texture_layout};
use std::{borrow::Cow, mem::size_of, num::NonZeroU64};

use crate::shader::builtin::PBR_CULL;
use bytemuck::{Pod, Zeroable};
use nara_core::{Mat4, Vec3};
use nara_render_core::{
    ViewportRect,
    gpu::{RenderPassContext, WgpuRenderError},
};
use wgpu::util::DrawIndexedIndirectArgs;

use super::{
    super::{batch::ViewBatches, scene::Scene},
    missing_cull_data,
};

pub(super) const ARG_STRIDE: u64 = size_of::<DrawIndexedIndirectArgs>() as u64;
use crate::shader::builtin::{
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
    previous_valid: u32,
    slot_stride: u32,
}

impl Params {
    pub(super) fn new(
        viewport: ViewportRect,
        clip: Mat4,
        previous_clip: Option<Mat4>,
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
            previous_valid: u32::from(previous_clip.is_some()),
            slot_stride,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct InstanceBounds {
    minimum: [f32; 3],
    draw_slot: u32,
    maximum: [f32; 3],
    lod_group_plus_one: u32,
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
    _pad0: u32,
    _pad1: u32,
    lod1_transition: [f32; 2],
    lod2_transition: [f32; 2],
}

#[derive(Default)]
pub(super) struct CullScratch {
    pub(super) bounds: Vec<InstanceBounds>,
    templates: Vec<DrawTemplate>,
    pub(super) slot_stride: u32,
}

impl CullScratch {
    pub(super) fn fill(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (batches, scene, slots): (&ViewBatches, &Scene, &[u32]),
        (pool, vertices): (&mut MeshPool, &mut Vec<Vertex>),
    ) -> Result<(), WgpuRenderError> {
        self.bounds.clear();
        self.templates.clear();
        let eligible = batches
            .opaque()
            .iter()
            .filter_map(|batch| batch.indirect.map(|first| (batch, first)));
        let total: usize = eligible
            .clone()
            .map(|(batch, _)| batch.instances.len())
            .sum();
        self.bounds
            .try_reserve(total)
            .map_err(|_| WgpuRenderError::Capacity("3D culling bounds"))?;
        self.templates
            .try_reserve(batches.indirect_arguments as usize)
            .map_err(|_| WgpuRenderError::Capacity("3D indexed indirect commands"))?;
        for (batch, indirect) in eligible {
            let mesh = &scene.instances.draws[batch.draw].mesh;
            let pooled = pool
                .upload(context, mesh, vertices)?
                .ok_or(missing_cull_data())?;
            debug_assert_eq!(pooled.local_bounds, mesh.0.bounds());
            debug_assert_eq!(indirect.argument as usize, self.templates.len());
            debug_assert_eq!(indirect.instance_base as usize, self.bounds.len());
            let ranges = index_ranges(&mesh.0);
            let submesh_count = index_ranges(&mesh.0).count() as u32;
            let instances = &slots[batch.instances.start as usize..batch.instances.end as usize];
            self.templates
                .extend(ranges.enumerate().map(|(submesh, range)| DrawTemplate {
                    index_count: range.end - range.start,
                    first_index: pooled.first_index() + range.start,
                    base_vertex: pooled.base_vertex(),
                    bounds_base: indirect.instance_base,
                    slot_base: indirect.instance_base,
                    instance_count: instances.len() as u32,
                    submesh_count: if submesh == 0 { submesh_count } else { 0 },
                    view_instance_base: batch.instances.start,
                    lod_level: 0,
                    lod_count: 1,
                    _pad0: 0,
                    _pad1: 0,
                    lod1_transition: [f32::INFINITY, 0.0],
                    lod2_transition: [f32::INFINITY, 0.0],
                }));
            for &instance in instances {
                let bounds = scene.instances.draws[instance as usize]
                    .bounds
                    .ok_or(missing_cull_data())?;
                self.bounds.push(InstanceBounds {
                    minimum: bounds.min().to_array(),
                    draw_slot: instance,
                    maximum: bounds.max().to_array(),
                    lod_group_plus_one: 0,
                });
            }
        }
        self.slot_stride = self.bounds.len() as u32;
        Ok(())
    }
}

pub(super) const INSTANCE_STRIDE: u64 = size_of::<InstanceBounds>() as u64;
// Two indirect command regions followed by the optional native draw count regions.
pub(super) const COMMAND_BYTES: u64 = 4 * ARG_STRIDE;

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
            arguments: capacity(arguments, COMMAND_BYTES, self.arguments)?,
        })
    }
}

#[derive(Default)]
pub(super) struct UploadCache {
    pub(super) bytes: Vec<u8>,
    #[cfg(test)]
    pub(super) writes: usize,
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
    capacities: Capacities,
    bounds: wgpu::Buffer,
    templates: wgpu::Buffer,
    pub(super) params: wgpu::Buffer,
    pub(super) arguments: wgpu::Buffer,
    pub(super) flags: wgpu::Buffer,
    pub(super) slots: wgpu::Buffer,
    bounds_upload: UploadCache,
    templates_upload: UploadCache,
    params_upload: UploadCache,
    bind_group: Option<(wgpu::TextureView, wgpu::BindGroup)>,
}

impl CullBuffers {
    pub(super) fn fit<'a>(
        slot: &'a mut Option<Self>,
        context: &mut RenderPassContext<'_>,
        instances: u32,
        slots: u32,
        arguments: u32,
    ) -> Result<&'a mut Self, WgpuRenderError> {
        let old = slot
            .as_ref()
            .map_or(Capacities::default(), |buffers| buffers.capacities);
        if u64::from(instances) <= old.instances
            && u64::from(slots) <= old.slots
            && u64::from(arguments) <= old.arguments
        {
            return slot.as_mut().ok_or(missing_cull_data());
        }
        let limits = context.device.limits();
        let capacity = old.grow(
            limits
                .max_buffer_size
                .min(limits.max_storage_buffer_binding_size),
            instances,
            slots,
            arguments,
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
                        capacity.arguments * COMMAND_BYTES,
                        output | wgpu::BufferUsages::INDIRECT,
                    ),
                )
            };
        if let Some(buffers) = slot {
            if capacity.instances != old.instances {
                (buffers.bounds, buffers.flags) = instance_buffers(&mut make);
                buffers.bounds_upload.bytes.clear();
            }
            if capacity.slots != old.slots {
                buffers.slots = slot_buffer(&mut make);
            }
            if capacity.arguments != old.arguments {
                (buffers.templates, buffers.arguments) = command_buffers(&mut make);
                buffers.templates_upload.bytes.clear();
            }
            buffers.capacities = capacity;
            buffers.bind_group = None;
        } else {
            let (bounds, flags) = instance_buffers(&mut make);
            let slots = slot_buffer(&mut make);
            let (templates, arguments) = command_buffers(&mut make);
            *slot = Some(Self {
                capacities: capacity,
                bounds,
                flags,
                slots,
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
        slot.as_mut().ok_or(missing_cull_data())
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
        let entries = [
            self.params.as_entire_binding(),
            self.bounds.as_entire_binding(),
            self.templates.as_entire_binding(),
            self.arguments.as_entire_binding(),
            self.flags.as_entire_binding(),
            wgpu::BindingResource::TextureView(pyramid),
            self.slots.as_entire_binding(),
        ];
        let entries = std::array::from_fn::<_, 7, _>(|binding| wgpu::BindGroupEntry {
            binding: binding as u32,
            resource: entries[binding].clone(),
        });
        let group = nara_render_core::gpu::GpuContext::create_bind_group(
            device,
            &wgpu::BindGroupDescriptor {
                label: Some("nara_3d_culling"),
                layout: &pipeline.layout,
                entries: &entries,
            },
        );
        self.bind_group = Some((pyramid.clone(), group));
    }
}

pub(super) struct CullPipeline {
    layout: wgpu::BindGroupLayout,
    main: wgpu::ComputePipeline,
    recover: wgpu::ComputePipeline,
    compact: wgpu::ComputePipeline,
    compact_recovered: wgpu::ComputePipeline,
}

impl CullPipeline {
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
            label: Some("nara_3d_culling"),
            entries: &[
                buffer(
                    0,
                    wgpu::BufferBindingType::Uniform,
                    size_of::<Params>() as u64,
                ),
                storage(1, true, size_of::<InstanceBounds>() as u64),
                storage(2, true, size_of::<DrawTemplate>() as u64),
                storage(3, false, ARG_STRIDE),
                storage(4, false, size_of::<u32>() as u64),
                sampled_texture_layout(
                    5,
                    wgpu::TextureSampleType::Float { filterable: false },
                    false,
                ),
                storage(6, false, super::INDIRECT_INSTANCE_STRIDE),
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_3d_culling"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(PBR_CULL)),
        });
        let main = compute_pipeline(device, &shader, &layout, "cull_main");
        let recover = compute_pipeline(device, &shader, &layout, "cull_recover");
        let compact = compute_pipeline(device, &shader, &layout, "compact_main");
        let compact_recovered = compute_pipeline(device, &shader, &layout, "compact_recovered");
        Self {
            layout,
            main,
            recover,
            compact,
            compact_recovered,
        }
    }

    pub(super) fn dispatch(
        &self,
        context: &mut RenderPassContext<'_>,
        buffers: &CullBuffers,
        (instances, arguments): (u32, u32),
        recover: bool,
    ) -> Result<(), WgpuRenderError> {
        let (_, group) = buffers.bind_group.as_ref().ok_or(missing_cull_data())?;
        let (classify, compact) = if recover {
            (&self.recover, &self.compact_recovered)
        } else {
            (&self.main, &self.compact)
        };
        let max_groups = context.device.limits().max_compute_workgroups_per_dimension;
        let mut dispatch = |pipeline, workgroups: u32| {
            let x = workgroups.min(max_groups);
            dispatch_compute(
                context.encoder,
                Some("nara_3d_cull"),
                pipeline,
                group,
                [x, workgroups.div_ceil(x), 1],
            );
        };
        dispatch(
            classify,
            dispatch::dispatch_workgroups_1d(instances, PBR_CULL_CULL_MAIN_WORKGROUP_SIZE)[0],
        );
        dispatch(compact, arguments);
        Ok(())
    }
}
#[cfg(test)]
#[path = "../../../tests/unit/gpu/gpu_driven/cull.rs"]
mod tests;
