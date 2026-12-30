use nara_render_core::gpu::{
    DeviceCapabilityLimits, GpuContext, PipelineRequirements, StageRequirements,
    device_capability_limits,
};
use wgpu::{BindGroupLayoutEntry, BindingType, BufferBindingType, ShaderStages, TextureFormat};

pub(super) fn limits(gpu: &GpuContext) -> DeviceCapabilityLimits {
    let mut caps = device_capability_limits(
        &gpu.device().limits(),
        gpu.adapter().get_downlevel_capabilities().flags,
        gpu.device().features(),
    );
    caps.compute &= gpu.capabilities().supports_compute();
    caps
}

/// Accumulate visibility, including unused entries, once per actual group layout.
pub(super) fn add_group(req: &mut PipelineRequirements, entries: &[BindGroupLayoutEntry]) {
    req.bind_groups += 1;
    for entry in entries {
        req.max_binding_index = req.max_binding_index.max(Some(entry.binding));
        if let BindingType::Buffer {
            ty,
            has_dynamic_offset: true,
            ..
        } = entry.ty
        {
            match ty {
                BufferBindingType::Uniform => req.dynamic_uniform_buffers += 1,
                _ => req.dynamic_storage_buffers += 1,
            }
        }
        for (stage, counts) in [
            (ShaderStages::VERTEX, &mut req.vertex),
            (ShaderStages::FRAGMENT, &mut req.fragment),
            (ShaderStages::COMPUTE, &mut req.compute),
        ] {
            if !entry.visibility.contains(stage) {
                continue;
            }
            let count = match entry.ty {
                BindingType::Texture { .. } => &mut counts.sampled_textures,
                BindingType::Sampler(_) => &mut counts.samplers,
                BindingType::Buffer {
                    ty: BufferBindingType::Uniform,
                    ..
                } => &mut counts.uniform_buffers,
                BindingType::Buffer {
                    ty: BufferBindingType::Storage { read_only: true },
                    ..
                } => &mut counts.storage_buffers,
                BindingType::Buffer { .. } => &mut counts.writable_storage_buffers,
                BindingType::StorageTexture {
                    access: wgpu::StorageTextureAccess::ReadOnly,
                    ..
                } => &mut counts.storage_textures,
                BindingType::StorageTexture { .. } => &mut counts.writable_storage_textures,
                _ => unreachable!("unaccounted 3D binding {entry:?}"),
            };
            *count += entry.count.map_or(1, |n| n.get());
        }
    }
}

/// Check every visible entry, including unused bindings, across a pipeline's groups.
pub fn assert_webgpu_core_layout(name: &str, groups: &[&[BindGroupLayoutEntry]]) {
    let mut req = PipelineRequirements::default();
    for entries in groups {
        add_group(&mut req, entries);
    }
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

pub(super) fn colors(formats: &[TextureFormat]) -> PipelineRequirements {
    PipelineRequirements {
        color_attachments: formats.len() as u32,
        color_bytes_per_sample: formats.iter().fold(0u32, |bytes, format| {
            bytes
                .next_multiple_of(format.target_component_alignment().unwrap_or(1))
                .saturating_add(format.target_pixel_byte_cost().unwrap_or(0))
        }),
        ..Default::default()
    }
}

// The compute entry points use one group. Binding indices may be sparse.
pub(super) fn compute(last: u32, compute: StageRequirements) -> PipelineRequirements {
    PipelineRequirements {
        compute,
        bind_groups: 1,
        max_binding_index: Some(last),
        requires_compute: true,
        ..Default::default()
    }
}

pub(super) fn cluster() -> PipelineRequirements {
    compute(
        2,
        StageRequirements {
            storage_buffers: 1,
            writable_storage_buffers: 2,
            ..Default::default()
        },
    )
}

pub(super) fn storage_image(last: u32, sampled_textures: u32) -> PipelineRequirements {
    compute(
        last,
        StageRequirements {
            sampled_textures,
            uniform_buffers: 1,
            writable_storage_textures: 1,
            ..Default::default()
        },
    )
}

pub(super) fn gtao(index: usize) -> PipelineRequirements {
    use TextureFormat::*;
    let (entry, formats): (_, &[_]) = match index {
        0 => ("fs_gtao", &[Rgba16Float]),
        1 => ("fs_gtao_blur", &[Rgba16Float]),
        _ => ("fs_opaque_history", &[Rgba16Float, R32Float, Rgba16Float]),
    };
    let mut req = colors(formats);
    add_group(&mut req, &super::gtao::layout_entries(entry));
    req
}

pub(super) fn culling() -> [PipelineRequirements; 4] {
    let cull = |last, read, write, textures| {
        compute(
            last,
            StageRequirements {
                storage_buffers: read,
                writable_storage_buffers: write,
                sampled_textures: textures,
                uniform_buffers: 1,
                ..Default::default()
            },
        )
    };
    [
        cull(7, 2, 4, 1),
        cull(6, 4, 2, 0),
        compute(
            1,
            StageRequirements {
                sampled_textures: 1,
                writable_storage_textures: 1,
                ..Default::default()
            },
        ),
        cull(8, 1, 1, 0),
    ]
}

pub(super) fn scalar(gpu: &GpuContext) -> Result<(), super::pipeline::PipelineSkip3d> {
    let req = storage_image(2, 1);
    compute_pass(
        gpu,
        req,
        crate::shader::builtin::PBR_PACK_LAYER_PACK_WORKGROUP_SIZE,
    )
}

pub(super) fn exposure(gpu: &GpuContext) -> Result<(), super::pipeline::PipelineSkip3d> {
    use crate::shader::builtin::*;
    let (build, adapt) = super::auto_exposure::layout_entries();
    for (entries, size) in [
        (
            build.as_slice(),
            AUTO_EXPOSURE_BUILD_HISTOGRAM_WORKGROUP_SIZE,
        ),
        (
            adapt.as_slice(),
            AUTO_EXPOSURE_ADAPT_EXPOSURE_WORKGROUP_SIZE,
        ),
    ] {
        let mut req = PipelineRequirements::default();
        add_group(&mut req, entries);
        compute_pass(gpu, req, size)?;
    }
    Ok(())
}

fn compute_pass(
    gpu: &GpuContext,
    req: PipelineRequirements,
    size: [u32; 3],
) -> Result<(), super::pipeline::PipelineSkip3d> {
    use super::pipeline::PipelineSkip3d;
    req.check(&limits(gpu)).map_err(PipelineSkip3d::Layout)?;
    let l = gpu.device().limits();
    if size[0] > l.max_compute_workgroup_size_x
        || size[1] > l.max_compute_workgroup_size_y
        || size[2] > l.max_compute_workgroup_size_z
        || size.iter().product::<u32>() > l.max_compute_invocations_per_workgroup
    {
        return Err(PipelineSkip3d::Workgroup(size));
    }
    Ok(())
}
