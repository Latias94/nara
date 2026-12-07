use std::{borrow::Cow, mem::size_of, num::NonZeroU64};

use bytemuck::{Pod, Zeroable};
use nara_core::Mat4;
use nara_render_core::{
    ViewportRect,
    gpu::{RenderPassContext, WgpuRenderError},
    shader::builtin::PBR_CULL,
};
use wgpu::util::DrawIndexedIndirectArgs;

use super::{
    super::{
        batch::ViewBatches,
        mesh::{Vertex, index_ranges},
        mesh_pool::MeshPool,
        scene::Scene,
    },
    missing_cull_data,
};

pub(super) const ARG_STRIDE: u64 = size_of::<DrawIndexedIndirectArgs>() as u64;
const WORKGROUP_SIZE: u32 = 64;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Params {
    viewport_origin: [u32; 2],
    instance_count: u32,
    argument_count: u32,
    current_clip: [[f32; 4]; 4],
    previous_clip: [[f32; 4]; 4],
    previous_valid: u32,
    padding: [u32; 3],
}

impl Params {
    pub(super) fn new(
        viewport: ViewportRect,
        clip: Mat4,
        previous_clip: Option<Mat4>,
        instance_count: u32,
        argument_count: u32,
    ) -> Self {
        Self {
            viewport_origin: [viewport.physical_x, viewport.physical_y],
            instance_count,
            argument_count,
            current_clip: clip.to_cols_array_2d(),
            previous_clip: previous_clip.unwrap_or(clip).to_cols_array_2d(),
            previous_valid: u32::from(previous_clip.is_some()),
            padding: [0; 3],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct InstanceBounds {
    minimum: [f32; 3],
    first_argument: u32,
    maximum: [f32; 3],
    argument_count: u32,
}

#[derive(Default)]
pub(super) struct CullScratch {
    pub(super) bounds: Vec<InstanceBounds>,
    templates: Vec<DrawIndexedIndirectArgs>,
}

impl CullScratch {
    pub(super) fn fill(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (batches, scene, slots): (&ViewBatches, &Scene, &[u32]),
        (pool, vertices): (&mut MeshPool, &mut Vec<Vertex>),
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        self.bounds.clear();
        self.templates.clear();
        let eligible = batches
            .opaque()
            .iter()
            .filter_map(|batch| batch.indirect.map(|first| (batch, first)));
        self.bounds
            .try_reserve(
                eligible
                    .clone()
                    .map(|(batch, _)| batch.instances.len())
                    .sum(),
            )
            .map_err(|_| WgpuRenderError::Capacity("3D culling bounds"))?;
        self.templates
            .try_reserve(batches.indirect_arguments as usize)
            .map_err(|_| WgpuRenderError::Capacity("3D indexed indirect commands"))?;
        for (batch, first) in eligible {
            let mesh = &scene.instances.draws[batch.draw].mesh;
            let pooled = pool
                .get_or_upload(context, mesh, frame, vertices)?
                .ok_or(missing_cull_data())?;
            debug_assert_eq!(pooled.local_bounds, mesh.0.bounds());
            debug_assert_eq!(first as usize, self.templates.len());
            let argument_count = index_ranges(&mesh.0).count() as u32;
            let instances = &slots[batch.instances.start as usize..batch.instances.end as usize];
            for &instance in instances {
                let draw = &scene.instances.draws[instance as usize];
                let bounds = draw.bounds.ok_or(missing_cull_data())?;
                self.bounds.push(InstanceBounds {
                    minimum: bounds.min().to_array(),
                    first_argument: self.templates.len() as u32,
                    maximum: bounds.max().to_array(),
                    argument_count,
                });
                self.templates
                    .extend(index_ranges(&mesh.0).map(|range| DrawIndexedIndirectArgs {
                        index_count: range.end - range.start,
                        instance_count: 0,
                        first_index: pooled.first_index() + range.start,
                        base_vertex: pooled.base_vertex(),
                        first_instance: 0,
                    }));
            }
        }
        Ok(())
    }
}

pub(super) struct CullBuffers {
    bounds: wgpu::Buffer,
    templates: wgpu::Buffer,
    pub(super) params: wgpu::Buffer,
    pub(super) arguments: wgpu::Buffer,
    pub(super) flags: wgpu::Buffer,
    bind_group: Option<(wgpu::TextureView, wgpu::BindGroup)>,
}

impl CullBuffers {
    pub(super) fn fit<'a>(
        slot: &'a mut Option<Self>,
        context: &mut RenderPassContext<'_>,
        instances: u32,
        arguments: u32,
    ) -> Result<&'a mut Self, WgpuRenderError> {
        let bounds_stride = size_of::<InstanceBounds>() as u64;
        if slot.as_ref().is_none_or(|buffers| {
            buffers.bounds.size() / bounds_stride < u64::from(instances)
                || buffers.arguments.size() / (2 * ARG_STRIDE) < u64::from(arguments)
        }) {
            let limits = context.device.limits();
            let storage = limits
                .max_buffer_size
                .min(limits.max_storage_buffer_binding_size);
            let capacity = |required: u32, stride| {
                let required = u64::from(required);
                let max = storage / stride;
                (required <= max)
                    .then(|| required.max(64).next_power_of_two().min(max))
                    .ok_or(WgpuRenderError::Capacity("3D culling buffers"))
            };
            let instance_capacity = capacity(instances, bounds_stride)?;
            let argument_capacity = capacity(arguments, 2 * ARG_STRIDE)?;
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
            *slot = Some(Self {
                bounds: make(
                    "nara_3d_cull_bounds",
                    instance_capacity * bounds_stride,
                    upload,
                ),
                templates: make(
                    "nara_3d_cull_templates",
                    argument_capacity * ARG_STRIDE,
                    upload,
                ),
                params: make(
                    "nara_3d_cull_params",
                    size_of::<Params>() as u64,
                    wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                ),
                arguments: make(
                    "nara_3d_cull_arguments",
                    argument_capacity * 2 * ARG_STRIDE,
                    output | wgpu::BufferUsages::INDIRECT,
                ),
                flags: make(
                    "nara_3d_cull_candidates",
                    instance_capacity * size_of::<u32>() as u64,
                    output,
                ),
                bind_group: None,
            });
        }
        slot.as_mut().ok_or(missing_cull_data())
    }

    pub(super) fn upload(
        &self,
        context: &mut RenderPassContext<'_>,
        scratch: &CullScratch,
        params: Params,
    ) {
        context.write_buffer(&self.params, 0, bytemuck::bytes_of(&params));
        context.write_buffer(&self.bounds, 0, bytemuck::cast_slice(&scratch.bounds));
        context.write_buffer(&self.templates, 0, bytemuck::cast_slice(&scratch.templates));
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
        ];
        let entries = std::array::from_fn::<_, 6, _>(|binding| wgpu::BindGroupEntry {
            binding: binding as u32,
            resource: entries[binding].clone(),
        });
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nara_3d_culling"),
            layout: &pipeline.layout,
            entries: &entries,
        });
        self.bind_group = Some((pyramid.clone(), group));
    }
}

pub(super) struct CullPipeline {
    layout: wgpu::BindGroupLayout,
    main: wgpu::ComputePipeline,
    recover: wgpu::ComputePipeline,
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
                storage(2, true, ARG_STRIDE),
                storage(3, false, ARG_STRIDE),
                storage(4, false, size_of::<u32>() as u64),
                super::hiz::sampled_texture(
                    5,
                    wgpu::TextureSampleType::Float { filterable: false },
                    false,
                ),
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_3d_culling"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(PBR_CULL)),
        });
        let main = super::hiz::compute_pipeline(device, &shader, &layout, "cull_main");
        let recover = super::hiz::compute_pipeline(device, &shader, &layout, "cull_recover");
        Self {
            layout,
            main,
            recover,
        }
    }

    pub(super) fn dispatch(
        &self,
        context: &mut RenderPassContext<'_>,
        buffers: &CullBuffers,
        instances: u32,
        recover: bool,
    ) -> Result<(), WgpuRenderError> {
        let (_, group) = buffers.bind_group.as_ref().ok_or(missing_cull_data())?;
        let groups = instances.div_ceil(WORKGROUP_SIZE);
        let x = groups.min(context.device.limits().max_compute_workgroups_per_dimension);
        let y = groups.div_ceil(x);
        let pipeline = if recover { &self.recover } else { &self.main };
        super::hiz::dispatch(context, pipeline, group, x, y);
        Ok(())
    }
}
