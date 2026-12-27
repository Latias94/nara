use std::collections::{HashMap, HashSet};

use crate::gpu::instances::MaterialId;

use crate::{
    CameraShading3d, ShaderMaterial3d,
    gpu::{batch::ViewBatches, scene::Scene, shadows},
};

use super::{DrawLayer, DrawPass, MeshPipeline, PassPipeline};

#[derive(Clone, Copy, PartialEq)]
struct RequestInput {
    id: MaterialId,
    index: usize,
    generation: u64,
    reload_failed: bool,
    #[cfg(not(target_family = "wasm"))]
    shader_reloaded: bool,
    scene_color: bool,
    shape: RequestShape,
}

#[derive(Clone, Copy, PartialEq)]
struct RequestShape {
    uses_tier2: bool,
    transmission: bool,
    transparent_with_z_write: bool,
    mesh: MeshPipeline,
    pass: DrawPass,
    wireframe: bool,
    cloud: bool,
    indirect: bool,
    indirect_lod_dither: bool,
    spec: super::ResolvedLighting,
    occluded: bool,
}

#[derive(Default)]
pub(in crate::gpu) struct MaterialRequests {
    pub(in crate::gpu) probes: HashSet<super::ProbeDemand>,
    pub(in crate::gpu) concrete: Option<super::Concrete>,
    pub(in crate::gpu) indirect_shadows: bool,
    lit: bool,
    inputs: Vec<RequestInput>,
    previous: Vec<RequestInput>,
    views: Vec<(CameraShading3d, bool, bool, bool)>,
    previous_views: Vec<(CameraShading3d, bool, bool, bool)>,
    spare: Vec<(HashSet<PassPipeline>, HashSet<PassPipeline>)>,
    pub(in crate::gpu) specialization: super::ResolvedLighting,
    pub(in crate::gpu) probe_specialization: super::ResolvedLighting,
    pub(super) by_material: HashMap<MaterialId, MaterialRequest>,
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
    pub(in crate::gpu) fn capacities(
        &self,
        entity: nara_ecs::Entity,
    ) -> (usize, Option<(usize, usize)>) {
        (
            self.by_material.capacity(),
            self.by_material
                .get(&(entity, crate::gpu::instances::MaterialVariantKey::Ecs))
                .map(|r| (r.recorded.capacity(), r.candidate.capacity())),
        )
    }

    #[cfg(test)]
    pub(in crate::gpu) fn requested_shader(&self, id: MaterialId) -> Option<&ShaderMaterial3d> {
        self.by_material.get(&id).map(|request| &request.material)
    }

    pub(in crate::gpu) fn capture_opaque_replay(
        &mut self,
        scene: &Scene,
        view: &ViewBatches,
        pass: DrawPass,
        cloud: bool,
    ) {
        let wireframe = view.shading == CameraShading3d::Wireframe;
        if self.concrete.is_some() {
            for batch in view.all_opaque() {
                self.add_stock(scene, batch, pass, (wireframe, cloud, view.view_reflected));
            }
        }
        for sample in &view.materials {
            if sample.layer < DrawLayer::TransparentWithZWrite {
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

    fn add_stock(
        &mut self,
        scene: &Scene,
        batch: &crate::gpu::batch::DrawBatch,
        pass: DrawPass,
        flags: (bool, bool, bool),
    ) {
        let draw = &scene.instances.draws[batch.draw];
        if scene
            .instances
            .materials
            .get(draw.material)
            .custom
            .is_none()
        {
            self.add(scene, batch.draw, pass, flags, batch.indirect.is_some());
        }
    }

    pub(in crate::gpu) fn capture(
        &mut self,
        scene: &Scene,
        view: &ViewBatches,
        (format, samples, mrt): (wgpu::TextureFormat, crate::MsaaSamples, super::OpaqueMrt),
        (outlines, cloud): (bool, bool),
    ) {
        self.lit = view.shading == CameraShading3d::Lit;
        self.views.push((
            view.shading,
            outlines,
            view.shadows.cascades.is_some(),
            view.shadows.local.is_some(),
        ));
        let wireframe = view.shading == CameraShading3d::Wireframe;
        let color_pass = |layer| {
            if wireframe {
                DrawPass::Wireframe(format, samples)
            } else if layer == DrawLayer::Oit {
                DrawPass::Oit
            } else if matches!(
                layer,
                DrawLayer::Transparent | DrawLayer::TransparentWithZWrite
            ) {
                DrawPass::Scene(format, samples, super::OpaqueMrt::COLOR)
            } else {
                DrawPass::Scene(format, samples, mrt)
            }
        };
        if self.concrete.is_some() {
            let draws_mtoon = crate::gpu::batch::draws_mtoon_outlines(view.shading);
            for batch in view.all() {
                let flags = (wireframe, cloud, view.view_reflected);
                if batch.layer == DrawLayer::Opaque {
                    self.add_stock(scene, batch, DrawPass::Depth(samples, wireframe), flags);
                }
                let pass = color_pass(batch.layer);
                self.add_stock(scene, batch, pass, flags);
                if draws_mtoon
                    && batch.layer >= DrawLayer::TransparentWithZWrite
                    && crate::gpu::draw::has_mtoon_outline_draw(scene, view.shading, batch)
                {
                    let outline_pass = if batch.layer == DrawLayer::Oit {
                        DrawPass::MToonOutline(
                            crate::gpu::oit::ACCUM_FORMAT,
                            crate::MsaaSamples::Off,
                            DrawLayer::Oit,
                        )
                    } else {
                        DrawPass::MToonOutline(format, samples, batch.layer)
                    };
                    self.add_stock(
                        scene,
                        batch,
                        outline_pass,
                        (false, cloud, view.view_reflected),
                    );
                }
            }
            if draws_mtoon {
                for batch in &view.mtoon_outlines {
                    self.add_stock(
                        scene,
                        batch,
                        DrawPass::MToonOutline(format, samples, DrawLayer::Opaque),
                        (false, cloud, view.view_reflected),
                    );
                }
            }
            if outlines {
                for batch in &view.outlines {
                    self.add_stock(
                        scene,
                        batch,
                        DrawPass::Outline(samples),
                        (wireframe, false, view.view_reflected),
                    );
                }
            }
        }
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
                color_pass(sample.layer),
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
                    self.indirect_shadows,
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
        let spec = if matches!(pass, DrawPass::Probe) {
            self.probe_specialization
        } else {
            self.specialization
        };
        let mesh = MeshPipeline::for_draw(draw, material.alpha).for_view(view_reflected);
        let occluded = matches!(pass, DrawPass::Outline(_)) && scene.outline(index) == Some(true);
        let indirect_lod_dither =
            crate::gpu::draw::uses_indirect_lod_dither(scene, draw, pass, indirect);
        let shape = RequestShape {
            mesh,
            pass,
            wireframe,
            cloud,
            indirect,
            indirect_lod_dither,
            spec,
            occluded,
            uses_tier2: material.uses_tier2,
            transmission: draw.route.stock_transmission,
            transparent_with_z_write: material.transparent_with_z_write(),
        };
        if matches!(pass, DrawPass::Probe) {
            // Capture provenance without splitting a physical pipeline shared with a camera.
            shape.visit(draw.route.scene_color, |kind| {
                let stock = super::MaterialPipelineKey::stock(
                    material.tier(),
                    material.custom.is_some(),
                    material.uses_tier2,
                );
                self.probes.insert((stock.physical(kind).0, None));
                if let Some(custom) = &material.custom {
                    let kind = kind.for_tier(material.tier());
                    self.probes.insert((kind, Some(custom.digest())));
                    if custom.shader_asset().is_some() {
                        self.probes
                            .extend(kind.mrt_variants().map(|p| (p, Some(custom.digest()))));
                    }
                }
            });
        }
        if let Some(warm) = &mut self.concrete {
            shape.visit(draw.route.scene_color, |kind| {
                warm.capture(
                    draw.material_id,
                    material,
                    kind,
                    self.lit
                        && material.custom.is_none()
                        && shape.transmission
                        && matches!(pass, DrawPass::Scene(..)),
                );
            });
        }
        if let Some(custom) = &material.custom {
            #[cfg(test)]
            {
                self.insertions += 1;
            }
            let live = &scene.instances.live_materials;
            self.inputs.push(RequestInput {
                id: draw.material_id,
                index,
                generation: custom.material_gen(),
                reload_failed: live.reload_failed(custom),
                #[cfg(not(target_family = "wasm"))]
                shader_reloaded: live.shader_reloaded(custom),
                scene_color: draw.route.scene_color,
                shape,
            });
        }
    }

    pub(in crate::gpu) fn begin(&mut self) {
        self.specialization = Default::default();
        self.probes.clear();
        self.inputs.clear();
        self.views.clear();
    }

    pub(in crate::gpu) fn invalidate(&mut self) {
        self.previous.clear();
        self.by_material.clear();
    }

    // Compare exact inputs across every view, including probe, decal and replay passes.
    // Pipeline promotion and resource readiness still run every frame.
    pub(in crate::gpu) fn finish(&mut self, scene: &Scene) -> bool {
        if self.inputs == self.previous && self.views == self.previous_views {
            return false;
        }
        self.previous.clone_from(&self.inputs);
        self.previous_views.clone_from(&self.views);
        for (_, mut old) in self.by_material.drain() {
            old.recorded.clear();
            old.candidate.clear();
            self.spare.push((old.recorded, old.candidate));
        }
        for input in &self.inputs {
            let request = self.by_material.entry(input.id).or_insert_with(|| {
                let (recorded, candidate) = self.spare.pop().unwrap_or_default();
                let draw = &scene.instances.draws[input.index];
                let material = scene.instances.materials.get(draw.material);
                MaterialRequest {
                    index: input.index,
                    uses_tier2: input.shape.uses_tier2,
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
                input.shape.visit(scene_color, |pass| {
                    passes.insert(pass);
                });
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

impl RequestShape {
    fn visit(self, scene_color: bool, mut emit: impl FnMut(PassPipeline)) {
        let Self {
            mesh,
            pass,
            wireframe,
            cloud,
            indirect,
            indirect_lod_dither,
            spec,
            occluded,
            transparent_with_z_write,
            ..
        } = self;
        let layer =
            DrawLayer::for_material(mesh.alpha, scene_color, transparent_with_z_write, wireframe);
        let mut mesh = mesh;
        if matches!(pass, DrawPass::Shadow) {
            mesh.alpha = shadows::coverage_alpha(mesh.alpha, self.transmission);
        }
        if !matches!(pass, DrawPass::Depth(..)) || layer == DrawLayer::Opaque {
            let pipeline = PassPipeline::new(pass, mesh, occluded, layer)
                .with_cloud(cloud)
                .specialized(spec.for_mesh(self.uses_tier2));
            if indirect && let Some(variant) = pipeline.indirect_variant() {
                let variant = if indirect_lod_dither {
                    PassPipeline::new(
                        pass,
                        MeshPipeline {
                            dithered: true,
                            ..mesh
                        },
                        occluded,
                        layer,
                    )
                    .with_cloud(cloud)
                    .specialized(spec.for_mesh(self.uses_tier2))
                    .indirect_variant()
                    .unwrap_or(variant)
                } else {
                    variant
                };
                emit(variant);
                if !matches!(pass, DrawPass::Shadow) {
                    return;
                }
            }
            emit(pipeline);
        }
    }
}
