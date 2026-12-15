use nara_asset::Handle;
use nara_core::Affine3A;
use nara_pbr_shader::PsoAlphaMode;
use nara_render_core::{RenderImage2d, gpu::WgpuRenderError};
use nara_scene::spatial::Frustum;

use crate::CameraShading3d;

use super::{ViewDraws, instances::Material, scene::Scene, shadows};

fn custom_targets(material: &Material) -> impl Iterator<Item = Handle<RenderImage2d>> {
    material
        .custom
        .iter()
        .flat_map(crate::Material3d::textures)
        .filter_map(nara_asset::TextureRef::target)
}

pub(super) fn declare(
    scene: &Scene,
    draws: &ViewDraws,
    device: &wgpu::Device,
    read: &mut dyn FnMut(Handle<RenderImage2d>),
) -> Result<(), WgpuRenderError> {
    for &id in &scene.view_order {
        let view = draws.view(id)?;
        let wireframe = view.shading == CameraShading3d::Wireframe;
        for batch in view.all() {
            let material = scene
                .instances
                .materials
                .get(scene.instances.draws[batch.draw].material);
            if !wireframe || material.alpha == PsoAlphaMode::Mask {
                material.images.targets().for_each(&mut *read);
            }
            custom_targets(material).for_each(&mut *read);
        }
        if wireframe {
            for batch in &view.outlines {
                let material = scene
                    .instances
                    .materials
                    .get(scene.instances.draws[batch.draw].material);
                if material.alpha.blend().is_some() {
                    material.images.targets().for_each(&mut *read);
                }
            }
        }
    }

    // Masked casters sample base color in shadow maps even outside the camera's frustum.
    if !draws.needs_lighting()
        || !scene
            .instances
            .materials
            .entries
            .iter()
            .flatten()
            .any(|material| {
                (material.alpha == PsoAlphaMode::Mask && material.images.targets().next().is_some())
                    || custom_targets(material).next().is_some()
            })
    {
        return Ok(());
    }
    let mut frusta = Vec::new();
    for &id in &scene.view_order {
        let view = draws.view(id)?;
        let cascades = view.cascades(scene, shadows::resolution(scene.shadow_config, device));
        let locals = view.local_shadows(scene, id, device.limits().max_texture_dimension_2d);
        let matrices = cascades
            .into_iter()
            .flat_map(|cascades| &cascades.matrices)
            .chain(locals.into_iter().flat_map(|locals| &locals.matrices));
        frusta.extend(matrices.copied().filter_map(|projection| {
            Frustum::from_clip_matrix(projection.relative)
                .map(|frustum| (&view.visibility, frustum, projection.origin))
        }));
    }
    for draw in &scene.instances.draws {
        let material = scene.instances.materials.get(draw.material);
        let targets = material
            .images
            .targets()
            .filter(|_| material.alpha == PsoAlphaMode::Mask);
        let custom = custom_targets(material);
        if (targets.clone().next().is_some() || custom_targets(material).next().is_some())
            && shadows::casts_shadow(scene, draw)
            && frusta.iter().any(|(visibility, frustum, origin)| {
                visibility.includes(draw)
                    && draw
                        .bounds
                        .and_then(|bounds| bounds.transformed(Affine3A::from_translation(-*origin)))
                        .is_none_or(|bounds| frustum.intersects_aabb(bounds))
            })
        {
            targets.chain(custom).for_each(&mut *read);
        }
    }
    Ok(())
}
