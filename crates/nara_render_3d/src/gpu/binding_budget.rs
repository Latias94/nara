use nara_render_core::gpu::{
    DeviceCapabilityLimits, GpuContext, PipelineRequirements, PipelineRequirementsExt,
    PipelineTarget, device_capability_limits, storage_access_supported,
};
use wgpu::{BindGroupLayoutEntry, BindingType, TextureFormat};

pub(super) fn limits(gpu: &GpuContext) -> DeviceCapabilityLimits {
    let mut caps = device_capability_limits(
        &gpu.device().limits(),
        gpu.adapter().get_downlevel_capabilities().flags,
        gpu.device().features(),
    );
    caps.compute &= gpu.capabilities().supports_compute();
    caps
}

/// Check every visible entry, including unused bindings, across a pipeline's groups.
pub fn assert_webgpu_core_layout(name: &str, groups: &[&[BindGroupLayoutEntry]]) {
    let req = PipelineRequirements::from_bind_group_layouts(groups);
    for (stage, c) in [
        ("vertex", req.vertex),
        ("fragment", req.fragment),
        ("compute", req.compute),
    ] {
        nara_pbr_shader::binding_budget::assert_webgpu_core_counts(
            &format!("{name}/{stage} layout"),
            [
                c.sampled_textures,
                c.samplers,
                c.storage_buffers + c.writable_storage_buffers,
                c.storage_textures + c.writable_storage_textures,
                c.uniform_buffers,
            ],
        );
    }
}

use super::pipeline::PipelineSkip3d as Skip;

pub(super) fn raster(
    colors: &[TextureFormat],
    groups: &[&[BindGroupLayoutEntry]],
) -> PipelineRequirements {
    PipelineTarget::Raster {
        colors,
        depth: None,
        samples: 1,
        vertex_buffers: 0,
    }
    .requirements(groups)
}

pub(super) fn compute(
    entries: &[BindGroupLayoutEntry],
    size: [u32; 3],
    bytes: u32,
) -> PipelineRequirements {
    PipelineRequirements {
        workgroup_size: Some(size),
        workgroup_storage_bytes: Some(bytes),
        ..PipelineTarget::Compute.requirements(&[entries])
    }
}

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

pub(super) fn storage(
    entries: &[BindGroupLayoutEntry],
    caps: impl Fn(TextureFormat) -> wgpu::TextureFormatFeatures,
) -> Result<(), Skip> {
    for entry in entries {
        if let BindingType::StorageTexture { format, access, .. } = entry.ty
            && !storage_access_supported(caps(format), access)
        {
            return Err(Skip::Storage(format, access));
        }
    }
    Ok(())
}

pub(super) fn scalar(gpu: &GpuContext) -> Result<(), Skip> {
    let entries = super::material::ScalarPacker::entries();
    storage(&entries, |f| formats(gpu, f))?;
    compute(
        &entries,
        crate::shader::builtin::PBR_PACK_LAYER_PACK_WORKGROUP_SIZE,
        0,
    )
    .check(&limits(gpu))
    .map_err(Skip::Layout)
}
