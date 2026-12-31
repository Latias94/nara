/// Opens GPU passes while preserving the recording context's profiling policy.
pub trait PassEncoder {
    fn begin_render_pass<'a>(
        &'a mut self,
        descriptor: &wgpu::RenderPassDescriptor<'_>,
    ) -> wgpu::RenderPass<'a>;
    fn begin_compute_pass<'a>(
        &'a mut self,
        descriptor: &wgpu::ComputePassDescriptor<'_>,
    ) -> wgpu::ComputePass<'a>;
}

#[cfg(debug_assertions)]
fn debug_assert_transient_ops<T>(ops: &wgpu::Operations<T>, aspect: &str) {
    debug_assert!(
        !matches!(ops.load, wgpu::LoadOp::Load),
        "transient {aspect} cannot load"
    );
    debug_assert_eq!(
        ops.store,
        wgpu::StoreOp::Discard,
        "transient {aspect} must discard"
    );
}

#[cfg(debug_assertions)]
fn debug_assert_transient_color(color: &wgpu::RenderPassColorAttachment<'_>) {
    use wgpu::TextureUsages as Usage;
    if color
        .view
        .texture()
        .usage()
        .contains(Usage::TRANSIENT_ATTACHMENT)
    {
        debug_assert_transient_ops(&color.ops, "color");
    }
    if let Some(target) = color.resolve_target {
        debug_assert!(
            !target
                .texture()
                .usage()
                .contains(Usage::TRANSIENT_ATTACHMENT),
            "resolve target cannot be transient"
        );
    }
}

#[cfg(debug_assertions)]
fn debug_assert_transient_depth_stencil(attachment: &wgpu::RenderPassDepthStencilAttachment<'_>) {
    let texture = attachment.view.texture();
    if !texture
        .usage()
        .contains(wgpu::TextureUsages::TRANSIENT_ATTACHMENT)
    {
        return;
    }
    let format = texture.format();
    if let Some(ops) = &attachment.depth_ops {
        debug_assert_transient_ops(ops, "depth");
    } else {
        debug_assert!(
            !format.has_depth_aspect(),
            "transient depth cannot be read-only"
        );
    }
    if let Some(ops) = &attachment.stencil_ops {
        debug_assert_transient_ops(ops, "stencil");
    } else {
        debug_assert!(
            !format.has_stencil_aspect(),
            "transient stencil cannot be read-only"
        );
    }
}

#[cfg(debug_assertions)]
pub(super) fn debug_assert_transient_pass(desc: &wgpu::RenderPassDescriptor<'_>) {
    for color in desc.color_attachments.iter().flatten() {
        debug_assert_transient_color(color);
    }
    if let Some(attachment) = &desc.depth_stencil_attachment {
        debug_assert_transient_depth_stencil(attachment);
    }
}

impl PassEncoder for wgpu::CommandEncoder {
    fn begin_render_pass<'a>(
        &'a mut self,
        descriptor: &wgpu::RenderPassDescriptor<'_>,
    ) -> wgpu::RenderPass<'a> {
        #[cfg(debug_assertions)]
        debug_assert_transient_pass(descriptor);
        self.begin_render_pass(descriptor)
    }
    fn begin_compute_pass<'a>(
        &'a mut self,
        descriptor: &wgpu::ComputePassDescriptor<'_>,
    ) -> wgpu::ComputePass<'a> {
        self.begin_compute_pass(descriptor)
    }
}

// All renderer-owned contexts attach the same pair of queries. Explicit caller
// timestamps take precedence, and shipping builds forward descriptors unchanged.
macro_rules! impl_pass_encoder {
    ($context:ty $(, $param:ident)?) => {
        impl $(<$param>)? $context {
            pub fn begin_render_pass<'a>(
                &'a mut self,
                descriptor: &wgpu::RenderPassDescriptor<'_>,
            ) -> wgpu::RenderPass<'a> {
                #[cfg(debug_assertions)]
                $crate::gpu::descriptor::debug_assert_transient_pass(descriptor);
                #[cfg(feature = "timestamp-support")]
                if descriptor.timestamp_writes.is_none()
                    && let Some(timing) = self.timing.as_mut()
                    && let Some((query_set, start, end)) = timing.allocate_pass_timestamps()
                {
                    return self.encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        timestamp_writes: Some(wgpu::RenderPassTimestampWrites {
                            query_set,
                            beginning_of_pass_write_index: Some(start),
                            end_of_pass_write_index: Some(end),
                        }),
                        ..descriptor.clone()
                    });
                }
                self.encoder.begin_render_pass(descriptor)
            }

            pub fn begin_compute_pass<'a>(
                &'a mut self,
                descriptor: &wgpu::ComputePassDescriptor<'_>,
            ) -> wgpu::ComputePass<'a> {
                #[cfg(feature = "timestamp-support")]
                if descriptor.timestamp_writes.is_none()
                    && let Some(timing) = self.timing.as_mut()
                    && let Some((query_set, start, end)) = timing.allocate_pass_timestamps()
                {
                    return self.encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        timestamp_writes: Some(wgpu::ComputePassTimestampWrites {
                            query_set,
                            beginning_of_pass_write_index: Some(start),
                            end_of_pass_write_index: Some(end),
                        }),
                        ..descriptor.clone()
                    });
                }
                self.encoder.begin_compute_pass(descriptor)
            }
        }
        impl $(<$param>)? $crate::gpu::PassEncoder for $context {
            fn begin_render_pass<'a>(
                &'a mut self,
                descriptor: &wgpu::RenderPassDescriptor<'_>,
            ) -> wgpu::RenderPass<'a> {
                self.begin_render_pass(descriptor)
            }
            fn begin_compute_pass<'a>(
                &'a mut self,
                descriptor: &wgpu::ComputePassDescriptor<'_>,
            ) -> wgpu::ComputePass<'a> {
                self.begin_compute_pass(descriptor)
            }
        }
    };
}
pub(super) use impl_pass_encoder;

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
            cache: Default::default(),
        }
    }

    /// Attaches an optional driver pipeline cache handle to this descriptor.
    #[must_use]
    pub const fn with_cache(mut self, cache: Option<&'a wgpu::PipelineCache>) -> Self {
        self.cache = cache;
        self
    }

    pub fn create(self, device: &wgpu::Device) -> wgpu::RenderPipeline {
        self.create_with_fragment_constants(device, &[])
    }

    /// Specializes only the fragment stage. Vertex and coverage pipelines keep their defaults.
    pub fn create_with_fragment_constants(
        self,
        device: &wgpu::Device,
        constants: &[(&str, f64)],
    ) -> wgpu::RenderPipeline {
        super::GpuContext::create_render_pipeline(
            device,
            &wgpu::RenderPipelineDescriptor {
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
                    compilation_options: wgpu::PipelineCompilationOptions {
                        constants,
                        ..Default::default()
                    },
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
            },
        )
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
    bind_group_with_kind(
        device,
        super::work::next_bind_group(device),
        label,
        layout,
        entries,
    )
}

/// Creates a bind group and charges its allocation to the selected submission budget.
pub fn bind_group_with_kind(
    device: &wgpu::Device,
    kind: super::BindGroupKind,
    label: &str,
    layout: &wgpu::BindGroupLayout,
    entries: &[wgpu::BindGroupEntry<'_>],
) -> wgpu::BindGroup {
    super::work::observe_bind_group(device, kind);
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
    let attachment = wgpu::RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: resolve.map(|(target, _)| target),
        ops: wgpu::Operations {
            load,
            store: resolve.map_or(wgpu::StoreOp::Store, |(_, store)| store),
        },
    };
    #[cfg(debug_assertions)]
    debug_assert_transient_color(&attachment);
    Some(attachment)
}

/// Uses read-only depth when no load operation is supplied.
pub fn depth_attachment(
    view: &wgpu::TextureView,
    load: Option<wgpu::LoadOp<f32>>,
    store: wgpu::StoreOp,
) -> wgpu::RenderPassDepthStencilAttachment<'_> {
    let attachment = wgpu::RenderPassDepthStencilAttachment {
        view,
        depth_ops: load.map(|load| wgpu::Operations { load, store }),
        stencil_ops: None,
    };
    #[cfg(debug_assertions)]
    debug_assert_transient_depth_stencil(&attachment);
    attachment
}

pub fn begin_raster_pass<'a>(
    encoder: &'a mut (impl PassEncoder + ?Sized),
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

pub fn set_viewport(pass: &mut wgpu::RenderPass<'_>, viewport: crate::ViewportRect) {
    pass.set_viewport(
        viewport.physical_x as f32,
        viewport.physical_y as f32,
        viewport.physical_width as f32,
        viewport.physical_height as f32,
        0.0,
        1.0,
    );
    pass.set_scissor_rect(
        viewport.physical_x,
        viewport.physical_y,
        viewport.physical_width,
        viewport.physical_height,
    );
}

pub fn depth_state(
    format: wgpu::TextureFormat,
    write: bool,
    compare: wgpu::CompareFunction,
) -> wgpu::DepthStencilState {
    wgpu::DepthStencilState {
        format,
        depth_write_enabled: Some(write),
        depth_compare: Some(compare),
        stencil: Default::default(),
        bias: Default::default(),
    }
}

pub fn begin_depth_pass_with_load<'a>(
    encoder: &'a mut (impl PassEncoder + ?Sized),
    label: &str,
    depth: &wgpu::TextureView,
    load: wgpu::LoadOp<f32>,
) -> wgpu::RenderPass<'a> {
    begin_raster_pass(
        encoder,
        label,
        &[],
        Some(depth_attachment(depth, Some(load), wgpu::StoreOp::Store)),
    )
}

pub fn sampled_texture_layout(
    binding: u32,
    sample_type: wgpu::TextureSampleType,
    multisampled: bool,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Texture {
            sample_type,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled,
        },
        count: None,
    }
}

pub fn compute_pipeline(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    layout: &wgpu::BindGroupLayout,
    entry: &str,
    cache: Option<&wgpu::PipelineCache>,
) -> wgpu::ComputePipeline {
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(entry),
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    });
    super::work::create_compute_pipeline(
        device,
        &wgpu::ComputePipelineDescriptor {
            label: Some(entry),
            layout: Some(&layout),
            module,
            entry_point: Some(entry),
            compilation_options: Default::default(),
            cache,
        },
    )
}

pub fn dispatch_compute(
    encoder: &mut (impl PassEncoder + ?Sized),
    label: Option<&str>,
    pipeline: &wgpu::ComputePipeline,
    group: &wgpu::BindGroup,
    [width, height, depth]: [u32; 3],
) {
    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
        label,
        timestamp_writes: None,
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, group, &[]);
    pass.dispatch_workgroups(width, height, depth);
}
/// Composites fragment output using the material's declared alpha representation.
pub const fn material_blend_state(mode: nara_asset::BlendMode) -> wgpu::BlendState {
    use nara_asset::BlendMode;
    use wgpu::{BlendComponent, BlendFactor, BlendOperation, BlendState};

    match mode {
        BlendMode::Straight => BlendState::ALPHA_BLENDING,
        BlendMode::Premultiplied => BlendState::PREMULTIPLIED_ALPHA_BLENDING,
        BlendMode::Additive => BlendState {
            color: BlendComponent {
                src_factor: BlendFactor::SrcAlpha,
                dst_factor: BlendFactor::One,
                operation: BlendOperation::Add,
            },
            alpha: BlendComponent::OVER,
        },
    }
}

/// Validates a nonempty physical viewport against its attachment extent.
pub fn validate_viewport(
    viewport: crate::ViewportRect,
    extent: crate::Extent2d,
) -> Result<(), super::WgpuRenderError> {
    if viewport.extent().is_empty()
        || u64::from(viewport.physical_x) + u64::from(viewport.physical_width)
            > u64::from(extent.width)
        || u64::from(viewport.physical_y) + u64::from(viewport.physical_height)
            > u64::from(extent.height)
    {
        return Err(super::WgpuRenderError::InvalidTarget(
            "viewport is empty or outside its attachment",
        ));
    }
    Ok(())
}

impl super::GpuContext {
    /// Charges custom raster pipeline creation to the current recording on this device.
    pub fn create_render_pipeline(
        device: &wgpu::Device,
        descriptor: &wgpu::RenderPipelineDescriptor<'_>,
    ) -> wgpu::RenderPipeline {
        super::work::observe_work(device, |work| work.created_pipeline_calls += 1);
        device.create_render_pipeline(descriptor)
    }

    /// Charges a raw descriptor just like the typed layout helpers.
    pub fn create_bind_group(
        device: &wgpu::Device,
        descriptor: &wgpu::BindGroupDescriptor<'_>,
    ) -> wgpu::BindGroup {
        super::work::observe_bind_group(device, super::work::next_bind_group(device));
        device.create_bind_group(descriptor)
    }
}
