use std::collections::{HashMap, HashSet};

use nara_ecs::Entity;

use crate::{
    CameraShading3d, ShaderMaterial3d,
    gpu::{batch::ViewBatches, scene::Scene, shadows},
};

use super::{DrawLayer, DrawPass, MeshPipeline, PassPipeline};

#[derive(Clone, Copy, PartialEq)]
struct RequestInput {
    entity: Entity,
    index: usize,
    generation: u64,
    reload_failed: bool,
    #[cfg(not(target_family = "wasm"))]
    shader_reloaded: bool,
    scene_color: bool,
    uses_tier2: bool,
    transmission: bool,
    mesh: MeshPipeline,
    pass: DrawPass,
    wireframe: bool,
    cloud: bool,
    indirect: bool,
    spec: super::PbrSpecialization,
    occluded: bool,
}

#[derive(Default)]
pub(in crate::gpu) struct MaterialRequests {
    inputs: Vec<RequestInput>,
    previous: Vec<RequestInput>,
    views: Vec<(CameraShading3d, bool, bool, bool)>,
    previous_views: Vec<(CameraShading3d, bool, bool, bool)>,
    spare: Vec<(HashSet<PassPipeline>, HashSet<PassPipeline>)>,
    pub(in crate::gpu) specialization: super::PbrSpecialization,
    pub(super) by_entity: HashMap<Entity, MaterialRequest>,
    #[cfg(test)]
    pub(in crate::gpu) insertions: usize,
}

pub(super) struct MaterialRequest {
    pub(super) index: usize,
    pub(super) uses_tier2: bool,
    pub(super) material: ShaderMaterial3d,
    pub(super) recorded: HashSet<PassPipeline>,
    pub(super) candidate: HashSet<PassPipeline>,
    pub(super) scene_color: bool,
    pub(super) reload_failed: bool,
    #[cfg(not(target_family = "wasm"))]
    pub(super) shader_reloaded: bool,
}

impl MaterialRequests {
    #[cfg(all(test, feature = "shader-reflect"))]
    pub(in crate::gpu) fn capacities(&self, entity: Entity) -> (usize, Option<(usize, usize)>) {
        (
            self.by_entity.capacity(),
            self.by_entity
                .get(&entity)
                .map(|r| (r.recorded.capacity(), r.candidate.capacity())),
        )
    }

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
                    (wireframe, cloud, view.view_reflected),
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
                    (false, false, view.view_reflected),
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
        self.views.push((
            view.shading,
            outlines,
            view.shadows.cascades.is_some(),
            view.shadows.local.is_some(),
        ));
        let wireframe = view.shading == CameraShading3d::Wireframe;
        for sample in &view.materials {
            let index = sample.index;
            self.add(
                scene,
                index,
                DrawPass::Depth(samples, wireframe),
                (wireframe, false, view.view_reflected),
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
                (wireframe, cloud, view.view_reflected),
                sample.mesh.indirect,
            );
        }
        if outlines {
            for &index in view.outline_materials.values() {
                self.add(
                    scene,
                    index,
                    DrawPass::Outline(samples),
                    (wireframe, false, view.view_reflected),
                    false,
                );
            }
        }
        if view.shadows.cascades.is_some() || view.shadows.local.is_some() {
            for &index in &view.shadow_materials {
                self.add(
                    scene,
                    index,
                    DrawPass::Shadow,
                    (wireframe, false, false),
                    true,
                );
            }
        }
    }

    pub(in crate::gpu) fn add(
        &mut self,
        scene: &Scene,
        index: usize,
        pass: DrawPass,
        (wireframe, cloud, view_reflected): (bool, bool, bool),
        indirect: bool,
    ) {
        let draw = &scene.instances.draws[index];
        let material = scene.instances.materials.get(draw.material);
        if let Some(custom) = &material.custom {
            #[cfg(test)]
            {
                self.insertions += 1;
            }
            let live = &scene.instances.live_materials;
            self.inputs.push(RequestInput {
                entity: draw.entity,
                index,
                generation: custom.material_gen(),
                reload_failed: live.reload_failed(custom),
                #[cfg(not(target_family = "wasm"))]
                shader_reloaded: live.shader_reloaded(custom),
                scene_color: draw.route.scene_color,
                uses_tier2: material.uses_tier2,
                transmission: draw.route.stock_transmission,
                mesh: MeshPipeline::for_draw(draw, material.alpha).for_view(view_reflected),
                pass,
                wireframe,
                cloud,
                indirect,
                spec: if matches!(pass, DrawPass::Probe) {
                    scene.probe_specialization
                } else {
                    self.specialization
                },
                occluded: matches!(pass, DrawPass::Outline(_))
                    && scene.outline(index) == Some(true),
            });
        }
    }

    pub(in crate::gpu) fn begin(&mut self) {
        self.specialization = Default::default();
        self.inputs.clear();
        self.views.clear();
    }

    pub(in crate::gpu) fn invalidate(&mut self) {
        self.previous.clear();
        self.by_entity.clear();
    }

    // Compare exact inputs across every view, including probe, decal and replay passes.
    // Pipeline promotion and resource readiness still run every frame.
    pub(in crate::gpu) fn finish(&mut self, scene: &Scene) -> bool {
        if self.inputs == self.previous && self.views == self.previous_views {
            return false;
        }
        self.previous.clone_from(&self.inputs);
        self.previous_views.clone_from(&self.views);
        for (_, mut old) in self.by_entity.drain() {
            old.recorded.clear();
            old.candidate.clear();
            self.spare.push((old.recorded, old.candidate));
        }
        for input in &self.inputs {
            let RequestInput {
                mesh,
                pass,
                wireframe,
                cloud,
                indirect,
                spec,
                occluded,
                ..
            } = *input;
            let request = self.by_entity.entry(input.entity).or_insert_with(|| {
                let (recorded, candidate) = self.spare.pop().unwrap_or_default();
                let draw = &scene.instances.draws[input.index];
                let material = scene.instances.materials.get(draw.material);
                MaterialRequest {
                    index: input.index,
                    uses_tier2: input.uses_tier2,
                    material: material
                        .custom
                        .as_ref()
                        .expect("captured custom material")
                        .clone(),
                    recorded,
                    candidate,
                    scene_color: input.scene_color,
                    reload_failed: input.reload_failed,
                    #[cfg(not(target_family = "wasm"))]
                    shader_reloaded: input.shader_reloaded,
                }
            });
            let add = |passes: &mut HashSet<PassPipeline>, scene_color| {
                let layer = DrawLayer::new(mesh.alpha, scene_color, wireframe);
                let mut mesh = mesh;
                if matches!(pass, DrawPass::Shadow) {
                    mesh.alpha = shadows::coverage_alpha(mesh.alpha, input.transmission);
                }
                if !matches!(pass, DrawPass::Depth(..)) || layer == DrawLayer::Opaque {
                    let pipeline = PassPipeline::new(pass, mesh, occluded, layer)
                        .with_cloud(cloud)
                        .specialized(spec.with(super::PbrSpecialization::TIER2, input.uses_tier2));
                    if indirect && let Some(variant) = pipeline.indirect_variant() {
                        passes.insert(variant);
                        if !matches!(pass, DrawPass::Shadow) {
                            return;
                        }
                    }
                    passes.insert(pipeline);
                }
            };
            add(&mut request.recorded, input.scene_color);
            add(
                &mut request.candidate,
                request.material.options().uses_scene_color,
            );
        }
        true
    }
}
