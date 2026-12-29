use nara_render_core::{
    Extent2d,
    gpu::{RenderPassContext, bind_group, binding, create_compute_pipeline, texture_layout_entry},
};

use super::{BindingCache, CameraDraw, UNIFORM_SIZE, input_layout};
use nara_render_core::gpu::ray_tracing::{RtGeometryMeta, RtSceneSnapshot};

pub(super) struct SsrKernel {
    pipeline: wgpu::ComputePipeline,
    pipeline_rt: Option<wgpu::ComputePipeline>,
    scenes: BindingCache<wgpu::Buffer, wgpu::BindGroup>,
    layout: wgpu::BindGroupLayout,
    bindings: BindingCache<[wgpu::TextureView; 7], wgpu::BindGroup>,
}

pub(super) fn ssr_layout_entries() -> Vec<wgpu::BindGroupLayoutEntry> {
    let mut entries = input_layout(wgpu::ShaderStages::COMPUTE).to_vec();
    let mut history = texture_layout_entry(7);
    history.visibility = wgpu::ShaderStages::COMPUTE;
    entries.push(history);
    entries.push(wgpu::BindGroupLayoutEntry {
        binding: 8,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: wgpu::TextureFormat::Rgba16Float,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
        count: None,
    });
    entries
}

fn pipeline(
    device: &wgpu::Device,
    cache: Option<&wgpu::PipelineCache>,
    label: &str,
    source: &str,
    layouts: &[Option<&wgpu::BindGroupLayout>],
) -> wgpu::ComputePipeline {
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: layouts,
        immediate_size: 0,
    });
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    create_compute_pipeline(
        device,
        &wgpu::ComputePipelineDescriptor {
            label: Some(label),
            module: &module,
            layout: Some(&pipeline_layout),
            entry_point: Some("cs_ssr"),
            compilation_options: Default::default(),
            cache,
        },
    )
}

fn hybrid(
    context: &RenderPassContext<'_>,
    inputs: &wgpu::BindGroupLayout,
) -> wgpu::ComputePipeline {
    let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
        binding,
        ty,
        visibility: wgpu::ShaderStages::COMPUTE,
        count: None,
    };
    let scene = context
        .device
        .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_ssr_rt_scene"),
            entries: &[
                entry(
                    0,
                    wgpu::BindingType::AccelerationStructure {
                        vertex_return: false,
                    },
                ),
                entry(
                    1,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(size_of::<RtGeometryMeta>() as u64),
                    },
                ),
            ],
        });
    pipeline(
        context.device,
        context.pipeline_cache(),
        "nara_ssr_rt",
        crate::builtin::SSR_RT(),
        &[Some(inputs), Some(&scene)],
    )
}

impl SsrKernel {
    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_ssr_layout"),
            entries: &ssr_layout_entries(),
        });
        let pipeline = pipeline(
            device,
            cache,
            "nara_ssr",
            crate::builtin::SSR(),
            &[Some(&layout)],
        );
        Self {
            pipeline,
            pipeline_rt: None,
            scenes: BindingCache::default(),
            layout,
            bindings: BindingCache::default(),
        }
    }

    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.bindings.prune(frame);
        self.scenes.prune(frame);
    }
    pub(super) fn clear_bindings(&mut self) {
        self.bindings.clear();
    }
}

impl CameraDraw<'_> {
    pub(in crate::camera) fn dispatch_ssr(
        &mut self,
        context: &mut RenderPassContext<'_>,
        extent: Extent2d,
        scene: Option<&RtSceneSnapshot>,
        textures: [&wgpu::TextureView; 7],
    ) {
        use wgpu::BindingResource::{Buffer, Sampler, TextureView};
        let device = &mut *self.device;
        let ssr = device.ssr.as_mut().expect("SSR compute kernel");
        let group =
            ssr.bindings
                .get_or_create(&textures.map(Clone::clone), self.frame, || {
                    context.record_post_process_bind_group_creation();
                    let mut entries = Vec::with_capacity(9);
                    entries.extend([
                        binding(
                            0,
                            Buffer(wgpu::BufferBinding {
                                buffer: &device.uniforms,
                                offset: 0,
                                size: UNIFORM_SIZE,
                            }),
                        ),
                        binding(1, TextureView(textures[0])),
                        binding(2, Sampler(&device.sampler)),
                    ]);
                    entries.extend(
                        textures[1..].iter().enumerate().map(|(index, texture)| {
                            binding(3 + index as u32, TextureView(texture))
                        }),
                    );
                    bind_group(context.device, "nara_ssr", &ssr.layout, &entries)
                });
        let (pipeline, scene_group, [x, y, _]) = if let Some(scene) = scene {
            let pipeline = ssr
                .pipeline_rt
                .get_or_insert_with(|| hybrid(context, &ssr.layout));
            // Each builder slot pairs its TLAS with one metadata buffer.
            let group = ssr
                .scenes
                .get_or_create(&scene.meta_buffer, self.frame, || {
                    context.record_post_process_bind_group_creation();
                    bind_group(
                        context.device,
                        "nara_ssr_rt_scene",
                        &pipeline.get_bind_group_layout(1),
                        &[
                            binding(0, scene.tlas.as_binding()),
                            binding(1, scene.meta_buffer.as_entire_binding()),
                        ],
                    )
                });
            (
                &*pipeline,
                Some(group),
                crate::builtin::SSR_RT_CS_SSR_WORKGROUP_SIZE,
            )
        } else {
            ssr.scenes.clear();
            (
                &ssr.pipeline,
                None,
                crate::builtin::SSR_CS_SSR_WORKGROUP_SIZE,
            )
        };
        context.insert_debug_marker("3d.ssr.trace");
        let mut pass = context
            .encoder
            .begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_ssr"),
                timestamp_writes: None,
            });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, group, &[self.dynamic_offset]);
        if let Some(scene) = scene_group {
            pass.set_bind_group(1, scene, &[]);
        }
        pass.dispatch_workgroups(extent.width.div_ceil(x), extent.height.div_ceil(y), 1);
    }
}
