use super::*;
use nara_render_core::gpu::PassEncoder;

/// Storage-texture-free 1x1 zero fallback sample texture used when a field disables trails,
/// a reflection view has no matching consumer ring, or the device lacks compute storage textures.
pub(super) struct TrailFallbackTexture {
    pub(super) epoch: GpuEpoch,
    pub(super) texture: MeteredAllocation<wgpu::Texture>,
    pub(super) view: wgpu::TextureView,
}

impl TrailFallbackTexture {
    pub(super) fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>) -> Result<Self, WgpuRenderError> {
        let allocation = gpu.uploads().create_texture(
            &wgpu::TextureDescriptor {
                label: Some("nara_foliage3d_trail_fallback"),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            },
            None,
        )?;
        let texture = allocation.get(gpu.epoch)?;
        gpu.uploads().write_texture(
            texture.as_image_copy(),
            &[0u8; 8],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(8),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Ok(Self {
            epoch: gpu.epoch,
            texture: allocation,
            view,
        })
    }
}

pub(super) struct TrailGpuState {
    pub(super) epoch: GpuEpoch,
    pub(super) pipeline: wgpu::ComputePipeline,
    pub(super) compute_layout: wgpu::BindGroupLayout,
    pub(super) dispatches: Vec<wgpu::BindGroup>,
    pub(super) rings: ViewResourceMap<TrailRingKey, TrailRing>,
    pub(super) budget: GpuByteBudget,
}

impl TrailGpuState {
    pub(super) fn new(gpu: &mut impl TrailEncodeTarget, budget: GpuByteBudget) -> Self {
        let device = gpu.device();
        let epoch = gpu.gpu_context().epoch();
        let entries = trail_compute_layout_entries();
        let compute_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_foliage3d_trail_compute"),
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_foliage3d_trail_compute"),
            bind_group_layouts: &[Some(&compute_layout)],
            immediate_size: 0,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_foliage3d_trail"),
            source: wgpu::ShaderSource::Wgsl(FOLIAGE_TRAIL_3D().into()),
        });
        let pipeline = create_compute_pipeline(
            device,
            &wgpu::ComputePipelineDescriptor {
                label: Some("cs_trail"),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some("cs_trail"),
                compilation_options: Default::default(),
                cache: gpu.pipeline_cache(),
            },
        );
        Self {
            epoch,
            pipeline,
            compute_layout,
            dispatches: Vec::new(),
            rings: Default::default(),
            budget,
        }
    }
}

pub(in crate::foliage::feature) fn trail_compute_layout_entries() -> [wgpu::BindGroupLayoutEntry; 4]
{
    [
        buffer_layout(
            0,
            wgpu::ShaderStages::COMPUTE,
            wgpu::BufferBindingType::Uniform,
        ),
        buffer_layout(
            1,
            wgpu::ShaderStages::COMPUTE,
            wgpu::BufferBindingType::Storage { read_only: true },
        ),
        texture_layout(
            2,
            wgpu::ShaderStages::COMPUTE,
            wgpu::TextureSampleType::Float { filterable: false },
            wgpu::TextureViewDimension::D2,
        ),
        storage_image_layout(3),
    ]
}

pub(in crate::foliage::feature) fn trail_clamp_sampler(device: &wgpu::Device) -> wgpu::Sampler {
    device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("nara_foliage3d_trail_clamp"),
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        address_mode_w: wgpu::AddressMode::ClampToEdge,
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    })
}

pub(in crate::foliage::feature) fn trail_motion_layout_entries() -> [wgpu::BindGroupLayoutEntry; 2]
{
    let vertex = wgpu::ShaderStages::VERTEX;
    [
        texture_layout(
            3,
            vertex,
            wgpu::TextureSampleType::Float { filterable: true },
            wgpu::TextureViewDimension::D2,
        ),
        sampler_layout(4, vertex, wgpu::SamplerBindingType::Filtering),
    ]
}

pub(in crate::foliage::feature) trait TrailEncodeTarget {
    fn record_trail(&mut self, record: impl FnOnce(&mut dyn PassEncoder));
    fn uploads(&mut self) -> PassUploads<'_>;
    fn gpu_context(&self) -> &GpuContext;
    fn device(&self) -> &wgpu::Device;
    fn pipeline_cache(&self) -> Option<&wgpu::PipelineCache>;
    fn encoder(&mut self) -> &mut wgpu::CommandEncoder;
    fn upload_buffer(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError>;
}

impl TrailEncodeTarget for SubmissionPassContext<'_> {
    fn record_trail(&mut self, record: impl FnOnce(&mut dyn PassEncoder)) {
        // PreVisibility already scopes the entire producer under its feature name.
        record(self);
    }
    fn uploads(&mut self) -> PassUploads<'_> {
        SubmissionPassContext::uploads(self)
    }
    fn gpu_context(&self) -> &GpuContext {
        SubmissionPassContext::gpu_context(self)
    }
    fn device(&self) -> &wgpu::Device {
        SubmissionPassContext::device(self)
    }
    fn pipeline_cache(&self) -> Option<&wgpu::PipelineCache> {
        SubmissionPassContext::pipeline_cache(self)
    }
    fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
        self.encoder
    }
    fn upload_buffer(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        SubmissionPassContext::upload_buffer(self, label, usage, bytes)
    }
}

impl TrailEncodeTarget for RenderFeature3dPrepare<'_, '_> {
    fn record_trail(&mut self, record: impl FnOnce(&mut dyn PassEncoder)) {
        self.record_scope("world.foliage.trail", |gpu| record(gpu));
    }
    fn uploads(&mut self) -> PassUploads<'_> {
        nara_render_core::gpu::RenderPassContext::uploads(self)
    }
    fn gpu_context(&self) -> &GpuContext {
        nara_render_core::gpu::RenderPassContext::gpu_context(self)
    }
    fn device(&self) -> &wgpu::Device {
        RenderFeature3dPrepare::device(self)
    }
    fn pipeline_cache(&self) -> Option<&wgpu::PipelineCache> {
        nara_render_core::gpu::RenderPassContext::pipeline_cache(self)
    }
    fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
        RenderFeature3dPrepare::encoder(self)
    }
    fn upload_buffer(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        nara_render_core::gpu::RenderPassContext::upload_buffer(self, label, usage, bytes)
    }
}
