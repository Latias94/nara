use std::{collections::HashMap, sync::Arc};

use nara_asset::RuntimeAssetSource;

use crate::RenderViewId;

use crate::gpu::{
    FrameRingBuffer, GpuContext, GpuEpoch, GpuImageCache, GpuSubmission, PooledTextureDescriptor,
    SamplerCache, TextureCache, TextureLease, View3dMetadata, WgpuNativeWorkStats, WgpuRenderError,
    work::GpuBoundary,
};

/// GPU resources reused by all passes on a renderer.
pub struct GpuFrameResources {
    pub(super) uploads: FrameRingBuffer,
    pub(super) images: GpuImageCache,
    pub(super) samplers: SamplerCache,
    pub(super) frame: u64,
    pub(in crate::gpu) view_3d_metadata: HashMap<RenderViewId, View3dMetadata>,
    pub(in crate::gpu) textures: TextureCache,
    transients: Vec<Arc<TextureLease>>,
}

impl GpuFrameResources {
    pub fn new(context: &GpuContext) -> Self {
        Self {
            uploads: FrameRingBuffer::default(),
            images: GpuImageCache::new(context, "nara_sampled_image", 1024),
            samplers: SamplerCache::new(context.device()),
            frame: 0,
            view_3d_metadata: HashMap::new(),
            textures: TextureCache::default(),
            transients: Vec::new(),
        }
    }

    pub fn begin_frame(&mut self, epoch: GpuEpoch) {
        self.view_3d_metadata.clear();
        self.frame = self.frame.saturating_add(1);
        self.images
            .retain(|_, used_at| self.frame.saturating_sub(used_at) <= 3);
        self.uploads.begin_frame(epoch);
    }

    pub(in crate::gpu) fn set_asset_source(&mut self, source: Option<&RuntimeAssetSource>) {
        self.images.set_asset_source(source);
    }

    pub(in crate::gpu) fn discard_caches(&mut self) {
        self.images.clear();
        self.samplers.clear();
        self.uploads = FrameRingBuffer::default();
        self.textures.reset();
    }

    pub(in crate::gpu) fn retain_transients(&self, retained: &mut Vec<Box<dyn Send + Sync>>) {
        retained.extend(
            self.transients
                .iter()
                .cloned()
                .map(|lease| Box::new(lease) as Box<dyn Send + Sync>),
        );
    }

    pub(in crate::gpu) fn end_frame(
        &mut self,
        context: &GpuContext,
        owner: &GpuBoundary<'_>,
        submission: Option<&GpuSubmission>,
        upload_retirement: Option<&GpuSubmission>,
    ) {
        self.uploads
            .end_frame(context, owner, submission.or(upload_retirement));
        if submission.is_none() {
            for lease in &self.transients {
                lease.discard();
            }
        }
        self.transients.clear();
    }

    pub(in crate::gpu) fn graph_textures(
        &mut self,
        gpu: &GpuContext,
        descriptors: &[PooledTextureDescriptor],
        work: &mut WgpuNativeWorkStats,
    ) -> Result<Vec<Arc<TextureLease>>, WgpuRenderError> {
        let mut slots = Vec::with_capacity(descriptors.len());
        for descriptor in descriptors {
            let descriptor = descriptor.normalized();
            let reusable = descriptor
                .can_alias()
                .then(|| {
                    self.transients.iter().find(|lease| {
                        Arc::strong_count(lease) == 1 && lease.descriptor() == descriptor
                    })
                })
                .flatten();
            let lease = if let Some(lease) = reusable {
                Arc::clone(lease)
            } else {
                let lease = self.textures.acquire(gpu, descriptor, work)?;
                self.transients.push(Arc::clone(&lease));
                lease
            };
            slots.push(lease);
        }
        Ok(slots)
    }
}

pub(in crate::gpu) fn create_sampled_texture(
    device: &wgpu::Device,
    label: &str,
    size: wgpu::Extent3d,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    })
}

pub const fn texture_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

pub const fn sampler_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    }
}
