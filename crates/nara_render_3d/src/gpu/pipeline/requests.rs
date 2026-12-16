use std::collections::{HashMap, HashSet};

use nara_ecs::Entity;

use crate::{
    CameraShading3d, Material3d,
    gpu::{batch::ViewBatches, scene::Scene, shadows},
};

use super::{DrawLayer, DrawPass, MeshPipeline, PassPipeline};

#[derive(Default)]
pub(in crate::gpu) struct MaterialRequests {
    pub(in crate::gpu) specialization: super::PbrSpecialization,
    pub(super) by_entity: HashMap<Entity, MaterialRequest>,
    #[cfg(test)]
    pub(in crate::gpu) insertions: usize,
}

pub(super) struct MaterialRequest {
    pub(super) uses_tier2: bool,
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
    ) {
        let wireframe = view.shading == CameraShading3d::Wireframe;
        for sample in &view.materials {
            if sample.layer < DrawLayer::Transparent {
                self.add(
                    scene,
                    sample.index,
                    pass,
                    (wireframe, cloud),
                    sample.mesh.indirect,
                );
            }
        }
    }

    // The exclusion mask replays only excluded runs, directly from the original instance stream.
    pub(in crate::gpu) fn capture_decal_exclusions(
        &mut self,
        scene: &Scene,
        view: &ViewBatches,
        indices: &[u32],
        samples: crate::MsaaSamples,
    ) {
        for batch in view.opaque() {
            if batch.indirect.is_some() && batch.has_decal_exclusions(scene, indices) {
                self.add(
                    scene,
                    batch.draw,
                    DrawPass::Depth(samples, false),
                    (false, false),
                    false,
                );
            }
        }
    }

    pub(in crate::gpu) fn capture(
        &mut self,
        scene: &Scene,
        view: &ViewBatches,
        (format, samples, mrt): (wgpu::TextureFormat, crate::MsaaSamples, super::OpaqueMrt),
        (outlines, cloud): (bool, bool),
    ) {
        let wireframe = view.shading == CameraShading3d::Wireframe;
        for sample in &view.materials {
            let index = sample.index;
            self.add(
                scene,
                index,
                DrawPass::Depth(samples, wireframe),
                (wireframe, false),
                sample.mesh.indirect,
            );
            self.add(
                scene,
                index,
                if wireframe {
                    DrawPass::Wireframe(format, samples)
                } else if sample.layer == DrawLayer::Transparent {
                    DrawPass::Scene(format, samples, super::OpaqueMrt::COLOR)
                } else {
                    DrawPass::Scene(format, samples, mrt)
                },
                (wireframe, cloud),
                sample.mesh.indirect,
            );
        }
        if outlines {
            for &index in view.outline_materials.values() {
                self.add(
                    scene,
                    index,
                    DrawPass::Outline(samples),
                    (wireframe, false),
                    false,
                );
            }
        }
        if view.shadows.cascades.is_some() || view.shadows.local.is_some() {
            for &index in &view.shadow_materials {
                self.add(scene, index, DrawPass::Shadow, (wireframe, false), true);
            }
        }
    }

    pub(in crate::gpu) fn add(
        &mut self,
        scene: &Scene,
        index: usize,
        pass: DrawPass,
        (wireframe, cloud): (bool, bool),
        indirect: bool,
    ) {
        let draw = &scene.instances.draws[index];
        let material = scene.instances.materials.get(draw.material);
        if let Some(custom) = &material.custom {
            #[cfg(test)]
            {
                self.insertions += 1;
            }
            let request = self
                .by_entity
                .entry(draw.entity)
                .or_insert_with(|| MaterialRequest {
                    uses_tier2: material.uses_tier2,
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
                    let spec = if matches!(pass, DrawPass::Probe) {
                        scene.probe_specialization
                    } else {
                        self.specialization
                    };
                    let pipeline = PassPipeline::new(pass, mesh, occluded, layer)
                        .with_cloud(cloud)
                        .specialized(
                            spec.with(super::PbrSpecialization::TIER2, material.uses_tier2),
                        );
                    if indirect && let Some(variant) = pipeline.indirect_variant() {
                        passes.insert(variant);
                        if !matches!(pass, DrawPass::Shadow) {
                            return;
                        }
                    }
                    passes.insert(pipeline);
                }
            };
            add(&mut request.recorded, draw.route.scene_color);
            add(&mut request.candidate, custom.options().uses_scene_color);
        }
    }
}
