use crate::{material::Material2dDeclaration, sprite_render::batching::PreparedMaterial2d};
use nara_render_core::gpu::WgpuRenderError;

use super::super::view_uniform::VIEW_UNIFORM_BYTES;
use super::LightingTier;

pub(in super::super) fn validate_capture(
    material: &PreparedMaterial2d,
) -> Result<(), WgpuRenderError> {
    let declaration = material.binding.generation().declaration();
    let valid = material.binding.uniform_bytes().len()
        == declaration.parameters().byte_size() as usize
        && material.textures.len() == declaration.textures().len()
        && material
            .textures
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0)
        && declaration.textures().iter().all(|texture| {
            material
                .binding
                .textures()
                .get(texture.id())
                .is_some_and(|handle| {
                    material.textures.iter().any(|(binding, image)| {
                        *binding == texture.binding() && image.matches_ref(handle)
                    })
                })
        });
    if valid {
        Ok(())
    } else {
        Err(WgpuRenderError::Validation(format!(
            "material {:?} capture does not match its uniform and texture declarations",
            declaration.id(),
        )))
    }
}

// The dynamic vertex entry consumes two streams, ten attributes and at
// most eight varyings. Its maps use the stock forward lighting group.
pub(super) fn validate_dynamic(limits: &wgpu::Limits) -> Result<(), WgpuRenderError> {
    if limits.max_vertex_attributes < 10
        || limits.max_vertex_buffers < 2
        || limits.max_inter_stage_shader_variables < 8
        || limits.max_bind_groups_plus_vertex_buffers < 6
    {
        return Err(WgpuRenderError::Capacity(
            "dynamic 2D vertex interface exceeds device limits",
        ));
    }
    Ok(())
}

pub(super) fn validate_device(
    declaration: &Material2dDeclaration,
    limits: &wgpu::Limits,
    draw: super::DrawPipelineKey,
) -> Result<(), WgpuRenderError> {
    let (lighting_textures, lighting_storage): (u64, u64) = match draw.lighting_tier {
        LightingTier::Tiled => (5, 3),
        LightingTier::Raster => (6, 0),
        LightingTier::Unlit => (0, 0),
    };
    let skinned = u64::from(draw.projection == super::Projection::SkinnedMesh);
    let mesh = u64::from(draw.projection == super::Projection::Mesh) + skinned;
    let uniform = u64::from(declaration.parameters().byte_size()).max(VIEW_UNIFORM_BYTES);
    let max_binding = declaration
        .textures()
        .iter()
        .map(|texture| texture.binding())
        .max()
        .unwrap_or(0)
        .max(if lighting_textures > 0 { 12 } else { 1 });
    let extra = u64::from(lighting_textures > 0);
    for (limit, required, available) in [
        (
            "max_uniform_buffer_binding_size",
            uniform,
            limits.max_uniform_buffer_binding_size,
        ),
        ("max_buffer_size", uniform, limits.max_buffer_size),
        (
            "max_sampled_textures_per_shader_stage",
            declaration.textures().len() as u64 + 1 + lighting_textures,
            u64::from(limits.max_sampled_textures_per_shader_stage),
        ),
        (
            "max_bindings_per_bind_group",
            u64::from(max_binding) + 1,
            u64::from(limits.max_bindings_per_bind_group),
        ),
        (
            "max_bind_groups",
            3 + extra,
            u64::from(limits.max_bind_groups),
        ),
        (
            "max_inter_stage_shader_variables",
            8,
            u64::from(limits.max_inter_stage_shader_variables),
        ),
        (
            "max_vertex_attributes",
            if mesh != 0 { 13 } else { 10 },
            u64::from(limits.max_vertex_attributes),
        ),
        (
            "max_vertex_buffers",
            2 + mesh,
            u64::from(limits.max_vertex_buffers),
        ),
        (
            "max_bind_groups_plus_vertex_buffers",
            5 + extra + mesh,
            u64::from(limits.max_bind_groups_plus_vertex_buffers),
        ),
        (
            "max_uniform_buffers_per_shader_stage",
            2 + 2 * extra,
            u64::from(limits.max_uniform_buffers_per_shader_stage),
        ),
        (
            "max_dynamic_uniform_buffers_per_pipeline_layout",
            extra,
            u64::from(limits.max_dynamic_uniform_buffers_per_pipeline_layout),
        ),
        (
            "max_samplers_per_shader_stage",
            1,
            u64::from(limits.max_samplers_per_shader_stage),
        ),
        (
            "max_storage_buffers_per_shader_stage",
            lighting_storage.max(skinned),
            u64::from(limits.max_storage_buffers_per_shader_stage),
        ),
    ] {
        if required > available {
            return Err(WgpuRenderError::Validation(format!(
                "material {:?} requires {limit} >= {required}, device enables {available}",
                declaration.id(),
            )));
        }
    }
    Ok(())
}
