use nara_asset::Handle;
use nara_render_core::{RenderImage2d, gpu::WgpuRenderError};
use nara_scene::spatial::Frustum;

use crate::CameraShading3d;

use super::{
    ViewDraws,
    local_shadows::AtlasLayout,
    material::Alpha,
    scene::{LightData, Scene},
    shadows,
};

pub(super) fn declare(
    scene: &Scene,
    draws: &ViewDraws,
    device: &wgpu::Device,
    read: &mut dyn FnMut(Handle<RenderImage2d>),
) -> Result<(), WgpuRenderError> {
    for &id in &scene.view_order {
        let view = draws.view(id)?;
        let wireframe = view.shading == CameraShading3d::Wireframe;
        for batch in view.opaque().iter().chain(view.transparent()) {
            let material = scene
                .instances
                .materials
                .get(scene.instances.draws[batch.draw].material);
            if let Some(image) = material.images.render_image
                && (!wireframe || material.alpha == Alpha::Mask)
            {
                read(image);
            }
        }
        if wireframe {
            for batch in &view.outlines {
                let material = scene
                    .instances
                    .materials
                    .get(scene.instances.draws[batch.draw].material);
                if let Some(image) = material.images.render_image
                    && material.alpha == Alpha::Blend
                {
                    read(image);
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
            .any(|material| material.alpha == Alpha::Mask && material.images.render_image.is_some())
    {
        return Ok(());
    }
    let mut frusta = Vec::new();
    for &id in &scene.view_order {
        if let Some(cascades) = draws.view(id)?.cascades(scene, shadows::resolution(device)) {
            frusta.extend(
                cascades
                    .matrices
                    .into_iter()
                    .filter_map(Frustum::from_clip_matrix),
            );
        }
    }
    if AtlasLayout::for_scene(scene, device)?.is_some() {
        for light in scene.lights.iter().filter_map(LightData::local_shadow) {
            frusta.extend(light.projections()?.filter_map(Frustum::from_clip_matrix));
        }
    }
    for draw in &scene.instances.draws {
        let material = scene.instances.materials.get(draw.material);
        if let Some(image) = material.images.render_image
            && material.alpha == Alpha::Mask
            && shadows::casts_shadow(scene, draw)
            && frusta.iter().any(|frustum| {
                draw.bounds
                    .is_none_or(|bounds| frustum.intersects_aabb(bounds))
            })
        {
            read(image);
        }
    }
    Ok(())
}
