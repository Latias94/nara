use std::collections::{HashMap, HashSet};

use crate::gpu::instances::MaterialId;

use crate::{
    CameraShading3d, ShaderMaterial3d,
    gpu::{batch::ViewBatches, scene::Scene},
};

use super::{DrawLayer, DrawPass, MeshPsoDemand, PassPipeline};

#[derive(Clone, PartialEq)]
struct RequestInput {
    static_shadow: bool,
    id: MaterialId,
    material_slot: usize,
    generation: u64,
    reload_failed: bool,
    #[cfg(not(target_family = "wasm"))]
    shader_reloaded: bool,
    scene_color: bool,
    shape: RequestShape,
}

#[derive(Clone, Copy, PartialEq)]
struct RequestShape {
    pre_skin: bool,
    deformable: bool,
    uses_tier2: bool,
    demand: MeshPsoDemand,
    spec: super::ResolvedLighting,
}

#[derive(Default)]
pub(in crate::gpu) struct MaterialRequests {
    pub(in crate::gpu) probes: HashSet<super::ProbeDemand>,
    pub(in crate::gpu) concrete: Option<super::Concrete>,
    pub(in crate::gpu) indirect_shadows: bool,
    lit: bool,
    pub(in crate::gpu) pre_skin: bool,
    inputs: Vec<RequestInput>,
    previous: Vec<RequestInput>,
    views: Vec<(crate::gpu::scene::EffectiveShading, bool, bool, bool)>,
    previous_views: Vec<(crate::gpu::scene::EffectiveShading, bool, bool, bool)>,
    spare: Vec<(HashSet<PassPipeline>, HashSet<PassPipeline>)>,
    pub(in crate::gpu) specialization: super::ResolvedLighting,
    pub(in crate::gpu) probe_specialization: super::ResolvedLighting,
    pub(super) by_material: HashMap<MaterialId, MaterialRequest>,
    #[cfg(test)]
    pub(in crate::gpu) insertions: usize,
}

pub(super) struct MaterialRequest {
    pub(super) static_shadow: bool,
    pub(super) material_slot: usize,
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
        let flags = (
            view.shading == CameraShading3d::Wireframe,
            cloud,
            view.view_reflected,
        );
        let reactive = matches!(
            pass,
            DrawPass::SurfaceReplay(_, crate::gpu::reflectance::SurfaceReplay::Reactive)
        );
        if self.concrete.is_some() {
            for batch in if reactive {
                view.reactive_materials()
            } else {
                view.surface_batches(true)
            } {
                self.add_stock(scene, batch, pass, flags);
            }
        }
        for sample in &view.materials {
            if (reactive && sample.layer >= DrawLayer::SceneColorOpaque)
                || (!reactive && sample.layer <= DrawLayer::TransparentWithZWrite)
            {
                self.add(scene, sample.index, pass, flags, sample.mesh.indirect);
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
        (outlines, cloud, bloom_mask): (bool, bool, bool),
    ) {
        self.lit = view.effective_shading().is_lit();
        self.views.push((
            view.effective_shading(),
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
        let flags = (wireframe, cloud, view.view_reflected);
        let plain = (wireframe, false, view.view_reflected);
        let depth = DrawPass::Depth(samples, wireframe);
        let outline = DrawPass::Outline(samples);
        let xray = DrawPass::XRaySilhouette(format, samples);
        let bloom_pass = DrawPass::BloomMask(samples, false);
        if self.concrete.is_some() {
            let toon = crate::gpu::batch::draws_mtoon_outlines(view.shading);
            for batch in view.all() {
                if batch.layer == DrawLayer::Opaque {
                    self.add_stock(scene, batch, depth, flags);
                }
                self.add_stock(scene, batch, color_pass(batch.layer), flags);
                if toon
                    && batch.layer >= DrawLayer::TransparentWithZWrite
                    && crate::gpu::draw::has_mtoon_outline_draw(scene, view.shading, batch)
                {
                    self.add(
                        scene,
                        batch.draw,
                        DrawPass::outline(format, samples, batch.layer),
                        flags,
                        batch.indirect.is_some(),
                    );
                }
            }
            if toon {
                let pass = DrawPass::outline(format, samples, DrawLayer::Opaque);
                for batch in &view.mtoon_outlines {
                    self.add(scene, batch.draw, pass, flags, batch.indirect.is_some());
                }
            }
            if outlines {
                for batch in &view.outlines {
                    self.add_stock(scene, batch, outline, plain);
                }
            }
            for batch in &view.xray_silhouettes {
                self.add_stock(scene, batch, xray, plain);
            }
            if bloom_mask {
                let bloom_outline = DrawPass::BloomMask(samples, true);
                for batch in &view.bloom_masks {
                    self.add_stock(scene, batch, bloom_pass, plain);
                    if toon && crate::gpu::draw::has_mtoon_outline_draw(scene, view.shading, batch)
                    {
                        self.add(
                            scene,
                            batch.draw,
                            bloom_outline,
                            plain,
                            batch.indirect.is_some(),
                        );
                    }
                }
            }
        }
        for sample in &view.materials {
            let indirect = sample.mesh.indirect;
            self.add(scene, sample.index, depth, plain, indirect);
            self.add(
                scene,
                sample.index,
                color_pass(sample.layer),
                flags,
                indirect,
            );
        }
        if outlines {
            for &index in view.outline_materials.values() {
                self.add(scene, index, outline, plain, false);
            }
        }
        for &index in view.xray_materials.values() {
            self.add(scene, index, xray, plain, false);
        }
        if bloom_mask {
            for (&(_, mesh), &index) in &view.bloom_mask_materials {
                self.add(scene, index, bloom_pass, plain, mesh.indirect);
            }
        }
        if view.shadows.cascades.is_some() || view.shadows.local.is_some() {
            let shadow = (wireframe, false, false);
            for &index in &view.shadow_materials {
                self.add(
                    scene,
                    index,
                    DrawPass::Shadow,
                    shadow,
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
        flags: (bool, bool, bool),
        indirect: bool,
    ) {
        let draw = &scene.instances.draws[index];
        let slots = indirect || pass.cpu_slots(scene, draw);
        let outline = matches!(
            pass,
            DrawPass::MToonOutline(..) | DrawPass::BloomMask(_, true)
        );
        if !outline
            || scene
                .instances
                .materials
                .get(draw.material)
                .has_mtoon_outline()
        {
            self.add_level(scene, (index, draw), pass, flags, slots);
        }
        if draw.multi.is_some() && (slots || pass == DrawPass::Shadow) {
            for level in scene.instances.multi_lods(draw.entity) {
                let lod = level.draw(draw);
                if outline
                    && !scene
                        .instances
                        .materials
                        .get(lod.material)
                        .has_mtoon_outline()
                {
                    continue;
                }
                if matches!(pass, DrawPass::XRaySilhouette(..))
                    && scene
                        .instances
                        .materials
                        .get(lod.material)
                        .alpha
                        .blend()
                        .is_some()
                {
                    continue;
                }
                self.add_level(
                    scene,
                    (index, &lod),
                    pass,
                    flags,
                    slots || (pass == DrawPass::Shadow && level.material_id().is_some()),
                );
            }
        }
    }

    fn add_level(
        &mut self,
        scene: &Scene,
        (index, draw): (usize, &crate::gpu::instances::Draw),
        pass: DrawPass,
        flags: (bool, bool, bool),
        indirect: bool,
    ) {
        let material = scene.instances.materials.get(draw.material);
        let spec = if matches!(pass, DrawPass::Probe) {
            self.probe_specialization
        } else {
            self.specialization
        };
        let shape = RequestShape {
            pre_skin: self.pre_skin,
            deformable: draw.multi.is_none()
                && (draw.mesh.0.attributes().skin.is_some()
                    || !draw.mesh.0.morph_targets().is_empty()),
            demand: MeshPsoDemand::for_draw(scene, (index, draw), pass, flags, indirect),
            spec,
            uses_tier2: material.uses_tier2,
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
                    &draw.material_id,
                    material,
                    scene.bindless.contains(draw.material),
                    kind,
                    self.lit
                        && material.custom.is_none()
                        && shape.demand.transmission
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
                static_shadow: pass == DrawPass::Shadow
                    && scene.instances.is_static_shadow_caster(draw),
                id: draw.material_id.clone(),
                material_slot: draw.material,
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
            let request = self.by_material.entry(input.id.clone()).or_insert_with(|| {
                let (recorded, candidate) = self.spare.pop().unwrap_or_default();
                let material = scene.instances.materials.get(input.material_slot);
                MaterialRequest {
                    static_shadow: false,
                    material_slot: input.material_slot,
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
            request.static_shadow |= input.static_shadow;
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
        let spec = self.spec.for_mesh(self.uses_tier2);
        self.demand
            .resolve(scene_color)
            .visit(spec, None, &mut emit);
        if self.pre_skin && self.deformable {
            let mut direct = self.demand;
            direct.mesh.indirect = false;
            let baked = direct
                .with_stream(super::VertexStream::Deformed)
                .resolve(scene_color);
            let motion = baked.primary.uses_motion();
            baked.visit(spec, None, &mut emit);
            if motion {
                direct
                    .with_stream(super::VertexStream::History)
                    .resolve(scene_color)
                    .visit(spec, None, emit);
            }
        }
    }
}

#[test]
fn single_vertex_buffer_preserves_rest_material_request() {
    use super::{MeshPipeline, VertexStream};
    for buffers in [1, 4] {
        let limits = nara_render_core::gpu::device_capability_limits(
            &wgpu::Limits {
                max_vertex_buffers: buffers,
                ..Default::default()
            },
            wgpu::DownlevelFlags::all(),
            wgpu::Features::empty(),
        );
        let shape = RequestShape {
            pre_skin: crate::gpu::skinning::supported(&limits),
            deformable: true,
            uses_tier2: false,
            spec: Default::default(),
            demand: MeshPsoDemand {
                mesh: MeshPipeline {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    alpha: nara_pbr_shader::PsoAlphaMode::Opaque,
                    dithered: false,
                    double_sided: false,
                    reflected: false,
                    indirect: false,
                    has_aux: false,
                    stream: VertexStream::Rest,
                },
                pass: DrawPass::Motion(crate::MsaaSamples::Off, false),
                transmission: false,
                transparent_with_z_write: false,
                wireframe: false,
                cloud: false,
                view_reflected: false,
                indirect_lod_dither: false,
                occluded: false,
            },
        };
        let mut streams = vec![];
        shape.visit(false, |pass| streams.push(pass.mesh().unwrap().stream));
        assert!(streams[0] == VertexStream::Rest);
        assert_eq!(streams.len(), if buffers == 1 { 1 } else { 3 });
    }
}
