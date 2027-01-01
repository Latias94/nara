use crate::gpu::GpuResult;
use nara_asset::Handle;
use nara_pbr_shader::PsoAlphaMode;
use nara_render_core::RenderImage2d;

use crate::CameraShading3d;

use super::{ViewDraws, instances::Material, scene::Scene, shadows};

fn custom_targets(material: &Material) -> impl Iterator<Item = Handle<RenderImage2d>> {
    material
        .custom
        .iter()
        .flat_map(crate::ShaderMaterial3d::textures)
        .filter_map(nara_asset::TextureRef::target)
}

pub(super) fn declare(
    scene: &Scene,
    draws: &ViewDraws,
    read: &mut dyn FnMut(Handle<RenderImage2d>),
) -> GpuResult {
    // Avoid scanning every instance for each shadowed view in scenes without RTT materials.
    let has_targets = scene
        .instances
        .materials
        .entries
        .iter()
        .flatten()
        .any(|m| m.images.targets().next().is_some() || custom_targets(m).next().is_some());
    if !has_targets {
        return Ok(());
    }
    for &id in &scene.view_order {
        let view = draws.view(id)?;
        let wireframe = view.shading == CameraShading3d::Wireframe;
        for batch in view.all() {
            let draw = &scene.instances.draws[batch.draw];
            for (material, _) in scene.instances.draw_materials(draw) {
                if !wireframe || material.alpha == PsoAlphaMode::Mask {
                    material.images.targets().for_each(&mut *read);
                }
                custom_targets(material).for_each(&mut *read);
            }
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
        let plan = &view.shadows;
        if plan.cascades.is_none() && plan.local.is_none() {
            continue;
        }
        let frusta: Vec<_> = plan.frusta(false).collect();
        for (draw, slots) in scene.instances.host_spans() {
            let needs_target = scene.instances.draw_materials(draw).any(|(m, tx)| {
                shadows::coverage_alpha(m.alpha, tx) == PsoAlphaMode::Mask || m.custom.is_some()
            });
            let padding = if plan.cascades.is_some() && draw.multi.is_some() {
                scene
                    .instances
                    .shadow_proxy(draw.entity)
                    .map_or(0.0, |proxy| proxy.padding)
            } else {
                0.0
            };
            if needs_target
                && view.visibility.sees(draw.entity, draw.layers)
                && shadows::casts_shadow(scene, draw)
                && slots
                    .iter()
                    .any(|&slot| plan.intersects(&scene.instances.draws[slot], &frusta, padding))
            {
                for (material, tx) in scene.instances.draw_materials(draw) {
                    if shadows::coverage_alpha(material.alpha, tx) == PsoAlphaMode::Mask {
                        material.images.targets().for_each(&mut *read);
                    }
                    custom_targets(material).for_each(&mut *read);
                }
            }
        }
    }
    Ok(())
}
