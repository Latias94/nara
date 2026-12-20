use crate::{material::Material2dDeclaration, sprite_render::batching::PreparedMaterial2d};
use nara_render_core::gpu::WgpuRenderError;

use super::super::view_uniform::VIEW_UNIFORM_BYTES;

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

pub(super) fn validate_device(
    declaration: &Material2dDeclaration,
    limits: &wgpu::Limits,
    draw: super::DrawPipelineKey,
) -> Result<(), WgpuRenderError> {
    let normal_mapped = draw.normal_mapped || draw.flat_lit;
    let skinned = u64::from(draw.projection == super::Projection::SkinnedMesh);
    let mesh = u64::from(draw.projection == super::Projection::Mesh) + skinned;
    let uniform = u64::from(declaration.parameters().byte_size()).max(VIEW_UNIFORM_BYTES);
    let max_binding = declaration
        .textures()
        .iter()
        .map(|texture| texture.binding())
        .max()
        .unwrap_or(0)
        .max(if normal_mapped { 6 } else { 1 });
    let extra = u64::from(normal_mapped);
    for (limit, required, available) in [
        (
            "max_uniform_buffer_binding_size",
            uniform,
            limits.max_uniform_buffer_binding_size,
        ),
        ("max_buffer_size", uniform, limits.max_buffer_size),
        (
            "max_sampled_textures_per_shader_stage",
            declaration.textures().len() as u64 + 1 + 2 * extra,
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
            "max_vertex_buffers",
            1 + mesh,
            u64::from(limits.max_vertex_buffers),
        ),
        (
            "max_bind_groups_plus_vertex_buffers",
            4 + extra + mesh,
            u64::from(limits.max_bind_groups_plus_vertex_buffers),
        ),
        (
            "max_uniform_buffers_per_shader_stage",
            2 + extra,
            u64::from(limits.max_uniform_buffers_per_shader_stage),
        ),
        (
            "max_samplers_per_shader_stage",
            1,
            u64::from(limits.max_samplers_per_shader_stage),
        ),
        (
            "max_storage_buffers_per_shader_stage",
            (2 * extra).max(skinned),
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
