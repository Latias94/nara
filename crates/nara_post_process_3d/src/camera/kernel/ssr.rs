use nara_render_core::{
    Extent2d,
    gpu::{RenderPassContext, bind_group, binding, create_compute_pipeline, texture_layout_entry},
};

use super::{BindingCache, CameraDraw, UNIFORM_SIZE, input_layout};

pub(super) struct SsrKernel {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    bindings: BindingCache<[wgpu::TextureView; 8], wgpu::BindGroup>,
}

pub(super) fn ssr_layout_entries() -> Vec<wgpu::BindGroupLayoutEntry> {
    let mut entries = input_layout(wgpu::ShaderStages::COMPUTE).to_vec();
    let mut history = texture_layout_entry(7);
    history.visibility = wgpu::ShaderStages::COMPUTE;
    entries.push(history);
    entries.extend([8, 9].map(|binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: wgpu::TextureFormat::Rgba16Float,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
        count: None,
    }));
    entries
}

impl SsrKernel {
    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_ssr_layout"),
            entries: &ssr_layout_entries(),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_ssr"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_ssr"),
            source: wgpu::ShaderSource::Wgsl(crate::builtin::SSR().into()),
        });
        let pipeline = create_compute_pipeline(
            device,
            &wgpu::ComputePipelineDescriptor {
                label: Some("nara_ssr"),
                module: &module,
                layout: Some(&pipeline_layout),
                entry_point: Some("cs_ssr"),
                compilation_options: Default::default(),
                cache,
            },
        );
        Self {
            pipeline,
            layout,
            bindings: BindingCache::default(),
        }
    }

    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.bindings.prune(frame);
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
        textures: [&wgpu::TextureView; 8],
    ) {
        use wgpu::BindingResource::{Buffer, Sampler, TextureView};
        let device = &mut *self.device;
        let ssr = device.ssr.as_mut().expect("SSR compute kernel");
        let group =
            ssr.bindings
                .get_or_create(&textures.map(Clone::clone), self.frame, || {
                    context.record_post_process_bind_group_creation();
                    let mut entries = Vec::with_capacity(10);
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
        let [x, y, _] = crate::builtin::SSR_CS_SSR_WORKGROUP_SIZE;
        context.insert_debug_marker("3d.ssr.trace");
        let mut pass = context
            .encoder
            .begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_ssr"),
                timestamp_writes: None,
            });
        pass.set_pipeline(&ssr.pipeline);
        pass.set_bind_group(0, group, &[self.dynamic_offset]);
        pass.dispatch_workgroups(extent.width.div_ceil(x), extent.height.div_ceil(y), 1);
    }
}
