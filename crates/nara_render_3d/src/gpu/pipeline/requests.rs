use std::collections::{HashMap, HashSet};

use nara_ecs::Entity;

use crate::{
    CameraShading3d, Material3d,
    gpu::{batch::ViewBatches, scene::Scene, shadows},
};

use super::{DrawLayer, DrawPass, MeshPipeline, PassPipeline};

#[derive(Default)]
pub(in crate::gpu) struct MaterialRequests(pub(super) HashMap<Entity, MaterialRequest>);

pub(super) struct MaterialRequest {
    pub(super) material: Material3d,
    pub(super) recorded: HashSet<PassPipeline>,
    pub(super) candidate: HashSet<PassPipeline>,
    pub(super) scene_color: bool,
    pub(super) reload_failed: bool,
    #[cfg(not(target_family = "wasm"))]
    pub(super) shader_reloaded: bool,
}

impl MaterialRequests {
    pub(in crate::gpu) fn capture_opaque_replay(
        &mut self,
        scene: &Scene,
        view: &ViewBatches,
        pass: DrawPass,
        cloud: bool,
        instances: &[u32],
    ) {
        let wireframe = view.shading == CameraShading3d::Wireframe;
        for batch in view.all_opaque() {
            for &index in &instances[batch.instances.start as usize..batch.instances.end as usize] {
                self.add(scene, index as usize, pass, (wireframe, cloud));
            }
        }
    }

    pub(in crate::gpu) fn capture(
        &mut self,
        scene: &Scene,
        view: &ViewBatches,
        (format, samples): (wgpu::TextureFormat, crate::MsaaSamples),
        (outlines, cloud): (bool, bool),
        instances: &[u32],
    ) {
        let wireframe = view.shading == CameraShading3d::Wireframe;
        let color = if wireframe {
            DrawPass::Wireframe(format, samples)
        } else {
            DrawPass::Scene(format, samples)
        };
        // Planning may provisionally batch entities that ultimately select different materials.
        let members = |range: std::ops::Range<u32>| {
            instances[range.start as usize..range.end as usize]
                .iter()
                .map(|&index| index as usize)
        };
        for batch in view.all() {
            for index in members(batch.instances.clone()) {
                self.add(
                    scene,
                    index,
                    DrawPass::Depth(samples, wireframe),
                    (wireframe, false),
                );
                self.add(scene, index, color, (wireframe, cloud));
            }
        }
        if outlines {
            for batch in &view.outlines {
                for index in members(batch.instances.clone()) {
                    self.add(scene, index, DrawPass::Outline(samples), (wireframe, false));
                }
            }
        }
        if view.shadows.cascades.is_some() || view.shadows.local.is_some() {
            for &index in &scene.instances.order {
                let draw = &scene.instances.draws[index];
                if view.visibility.includes(draw) && shadows::casts_shadow(scene, draw) {
                    self.add(scene, index, DrawPass::Shadow, (wireframe, false));
                }
            }
        }
    }

    pub(in crate::gpu) fn add(
        &mut self,
        scene: &Scene,
        index: usize,
        pass: DrawPass,
        (wireframe, cloud): (bool, bool),
    ) {
        let draw = &scene.instances.draws[index];
        let material = scene.instances.materials.get(draw.material);
        if let Some(custom) = &material.custom {
            let request = self
                .0
                .entry(draw.entity)
                .or_insert_with(|| MaterialRequest {
                    material: custom.clone(),
                    recorded: HashSet::new(),
                    candidate: HashSet::new(),
                    scene_color: draw.route.scene_color,
                    reload_failed: scene.instances.live_materials.reload_failed(custom),
                    #[cfg(not(target_family = "wasm"))]
                    shader_reloaded: scene.instances.live_materials.shader_reloaded(custom),
                });
            let mesh = MeshPipeline::for_draw(draw, material.alpha);
            let occluded =
                matches!(pass, DrawPass::Outline(_)) && scene.outline(index) == Some(true);
            let add = |passes: &mut HashSet<PassPipeline>, scene_color| {
                let mut mesh = mesh;
                if matches!(pass, DrawPass::Shadow) {
                    mesh.alpha = shadows::coverage_alpha(mesh.alpha, draw.route.stock_transmission);
                }
                let layer = DrawLayer::new(material.alpha, scene_color, wireframe);
                if !matches!(pass, DrawPass::Depth(..)) || layer == DrawLayer::Opaque {
                    passes.insert(PassPipeline::new(pass, mesh, occluded, layer).with_cloud(cloud));
                }
            };
            add(&mut request.recorded, draw.route.scene_color);
            add(&mut request.candidate, custom.options().uses_scene_color);
        }
    }
}
