/// A raster pipeline with explicit shader entry points and attachment state.
pub struct RasterPipeline<'a> {
    pub label: &'a str,
    pub vertex: (&'a wgpu::ShaderModule, &'a str),
    pub fragment: Option<(&'a wgpu::ShaderModule, &'a str)>,
    pub colors: &'a [Option<wgpu::ColorTargetState>],
    pub buffers: &'a [Option<wgpu::VertexBufferLayout<'a>>],
    pub primitive: wgpu::PrimitiveState,
    pub depth: Option<wgpu::DepthStencilState>,
    pub samples: u32,
    pub layout: Option<&'a wgpu::PipelineLayout>,
    pub cache: Option<&'a wgpu::PipelineCache>,
}

impl<'a> RasterPipeline<'a> {
    /// Describes a single-sample full-screen triangle without vertex buffers or depth.
    pub fn fullscreen(
        label: &'a str,
        shader: &'a wgpu::ShaderModule,
        fragment: &'a str,
        colors: &'a [Option<wgpu::ColorTargetState>],
    ) -> Self {
        Self {
            label,
            vertex: (shader, "vs_fullscreen"),
            fragment: Some((shader, fragment)),
            colors,
            buffers: &[],
            primitive: Default::default(),
            depth: None,
            samples: 1,
            layout: None,
            cache: None,
        }
    }

    pub fn create(self, device: &wgpu::Device) -> wgpu::RenderPipeline {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(self.label),
            layout: self.layout,
            vertex: wgpu::VertexState {
                module: self.vertex.0,
                entry_point: Some(self.vertex.1),
                compilation_options: Default::default(),
                buffers: self.buffers,
            },
            fragment: self.fragment.map(|(module, entry)| wgpu::FragmentState {
                module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                targets: self.colors,
            }),
            primitive: self.primitive,
            depth_stencil: self.depth,
            multisample: wgpu::MultisampleState {
                count: self.samples,
                ..Default::default()
            },
            multiview_mask: None,
            cache: self.cache,
        })
    }
}

pub fn binding(binding: u32, resource: wgpu::BindingResource<'_>) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry { binding, resource }
}

pub fn bind_group(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::BindGroupLayout,
    entries: &[wgpu::BindGroupEntry<'_>],
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(label),
        layout,
        entries,
    })
}

pub fn texture_binding(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    self::binding(binding, wgpu::BindingResource::TextureView(view))
}

pub fn sampler_binding(binding: u32, sampler: &wgpu::Sampler) -> wgpu::BindGroupEntry<'_> {
    self::binding(binding, wgpu::BindingResource::Sampler(sampler))
}

pub fn buffer_binding(
    binding: u32,
    buffer: &wgpu::Buffer,
    offset: u64,
    size: Option<wgpu::BufferSize>,
) -> wgpu::BindGroupEntry<'_> {
    self::binding(
        binding,
        wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer,
            offset,
            size,
        }),
    )
}

/// Stores color unless the multisample attachment is resolved and no longer needed.
pub fn color_attachment<'a>(
    view: &'a wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
    resolve: Option<(&'a wgpu::TextureView, wgpu::StoreOp)>,
) -> Option<wgpu::RenderPassColorAttachment<'a>> {
    Some(wgpu::RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: resolve.map(|(target, _)| target),
        ops: wgpu::Operations {
            load,
            store: resolve.map_or(wgpu::StoreOp::Store, |(_, store)| store),
        },
    })
}

/// Uses read-only depth when no load operation is supplied.
pub fn depth_attachment(
    view: &wgpu::TextureView,
    load: Option<wgpu::LoadOp<f32>>,
    store: wgpu::StoreOp,
) -> wgpu::RenderPassDepthStencilAttachment<'_> {
    wgpu::RenderPassDepthStencilAttachment {
        view,
        depth_ops: load.map(|load| wgpu::Operations { load, store }),
        stencil_ops: None,
    }
}

pub fn begin_raster_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    label: &str,
    colors: &[Option<wgpu::RenderPassColorAttachment<'_>>],
    depth: Option<wgpu::RenderPassDepthStencilAttachment<'_>>,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: colors,
        depth_stencil_attachment: depth,
        ..Default::default()
    })
}
