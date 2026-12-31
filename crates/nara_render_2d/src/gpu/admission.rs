//! Shared admission for device-dependent attachments and reflected compute kernels.
use nara_render_core::gpu::{
    DeviceCapabilityLimits, GpuContext, PipelineRequirements, PipelineTarget, WgpuRenderError,
    device_capability_limits,
};
use wgpu::{BindGroupLayoutEntry, TextureFormat};

pub(super) fn limits(gpu: &GpuContext) -> DeviceCapabilityLimits {
    let mut caps = device_capability_limits(
        &gpu.device().limits(),
        gpu.adapter().get_downlevel_capabilities().flags,
        gpu.device().features(),
    );
    caps.compute &= gpu.capabilities().supports_compute();
    caps
}

// Match WGPU's device-effective format table, including downlevel backends.
pub(super) fn formats(gpu: &GpuContext, format: TextureFormat) -> wgpu::TextureFormatFeatures {
    let features = gpu.device().features();
    let adapter = gpu.adapter();
    if features.contains(wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES)
        || !adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::WEBGPU_TEXTURE_FORMAT_SUPPORT)
    {
        adapter.get_texture_format_features(format)
    } else {
        format.guaranteed_format_features(features)
    }
}

pub(super) fn raster(
    colors: &[TextureFormat],
    stencil: Option<TextureFormat>,
    samples: u32,
) -> PipelineTarget<'_> {
    PipelineTarget::Raster {
        colors,
        depth: stencil,
        samples,
        vertex_buffers: 0,
    }
}

pub(super) fn blendable(gpu: &GpuContext, format: TextureFormat) -> Result<(), WgpuRenderError> {
    if !formats(gpu, format)
        .flags
        .contains(wgpu::TextureFormatFeatureFlags::BLENDABLE)
    {
        return Err(WgpuRenderError::InvalidTarget(
            "2D attachment does not support blending",
        ));
    }
    Ok(())
}

pub(super) fn compute(
    entries: &[BindGroupLayoutEntry],
    entry: &nara_render_core::ComputeEntryReflection,
) -> PipelineRequirements {
    PipelineRequirements {
        workgroup_size: Some(entry.workgroup_size),
        workgroup_storage_bytes: Some(entry.workgroup_storage_bytes),
        ..PipelineTarget::Compute.requirements(&[entries])
    }
}

/// All 2D storage textures are sampled again by a later pass.
pub(super) fn storage(
    entries: &[BindGroupLayoutEntry],
    formats: impl Fn(TextureFormat) -> wgpu::TextureFormatFeatures,
) -> bool {
    entries.iter().all(|entry| {
        let wgpu::BindingType::StorageTexture { format, access, .. } = entry.ty else {
            return true;
        };
        let caps = formats(format);
        caps.allowed_usages
            .contains(wgpu::TextureUsages::TEXTURE_BINDING)
            && nara_render_core::gpu::storage_access_supported(caps, access)
    })
}
