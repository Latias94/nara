use std::{
    collections::{HashMap, HashSet},
    task::Poll,
};

use nara_asset::AssetProductRef;
use nara_pbr_shader::{
    CompiledMaterial3d, Material3dShaderAsset, PsoManifest, PsoManifestEntry, PsoPassMask,
    stock_shader_digest,
};

use super::{
    DrawLayer, DrawPass, MaterialPipelineKey, MeshPipeline, MsaaSamples, PassPipeline, PipelineKey,
    Pipelines, groups::GroupShader,
};

/// Color attachments and MSAA modes the host plans to render.
#[derive(Clone, Debug, Default)]
pub struct PsoPrewarmTarget {
    pub color_formats: Vec<wgpu::TextureFormat>,
    pub sample_counts: Vec<MsaaSamples>,
}

/// One exact mesh and lighting configuration. A bare target enumerates all mesh variants.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PsoPrewarmDemand {
    pub mrt: super::OpaqueMrt,
    pub reflected: bool,
    pub dithered: bool,
    pub has_aux: bool,
    pub indirect: bool,
    pub cloud_shadow: bool,
    pub wireframe: bool,
    pub specialization: super::PbrSpecialization,
}

macro_rules! lighting_option {
    ($name:ident, $bit:ident) => {
        #[must_use]
        pub fn $name(mut self, enabled: bool) -> Self {
            self.specialization = self
                .specialization
                .with(super::PbrSpecialization::$bit, enabled);
            self
        }
    };
}

impl PsoPrewarmDemand {
    lighting_option!(tier2, TIER2);
    lighting_option!(area_lights, AREA_LIGHTS);
    lighting_option!(local_shadows, LOCAL_SHADOWS);
    lighting_option!(cookies, COOKIES);
    lighting_option!(directional_shadow, DIRECTIONAL_SHADOW);
    lighting_option!(gi, GI);
    lighting_option!(probes, PROBES);
    lighting_option!(fog, FOG);
}

impl PsoPrewarmTarget {
    /// Start with a direct color-only view and enable the features used by that view.
    pub fn view(&self) -> PsoPrewarmDemand {
        PsoPrewarmDemand::default()
    }
}

/// Counts distinct pipeline variants in the expanded manifest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PsoPrewarmReport {
    pub compiled: usize,
    pub cache_hits: usize,
    /// Variants with an unavailable shader or validation still in flight.
    pub skipped: usize,
    pub failed: usize,
}

#[derive(Default)]
struct WarmGroup<'a> {
    shader: Option<&'a CompiledMaterial3d>,
    passes: HashSet<PassPipeline>,
}

impl Pipelines {
    pub(in crate::gpu) fn prewarm<'a>(
        &mut self,
        manifest: &PsoManifest,
        target: &PsoPrewarmTarget,
        resolve_shader: impl Fn(AssetProductRef) -> Option<&'a Material3dShaderAsset>,
        frame: u64,
        indirect: bool,
        demand: Option<PsoPrewarmDemand>,
    ) -> PsoPrewarmReport {
        let mut groups = HashMap::<MaterialPipelineKey, WarmGroup<'_>>::new();
        let mut report = PsoPrewarmReport::default();
        if target.color_formats.is_empty() || target.sample_counts.is_empty() {
            return report;
        }
        for entry in manifest.entries() {
            let transmission = entry.uses_scene_color
                && (entry.custom_shader.is_none()
                    || entry.tier == super::MaterialLayoutTier::FullPbr);
            let passes = expand(entry, target, indirect, transmission, demand);
            let tier = match (entry.tier, demand) {
                (super::MaterialLayoutTier::FullPbr, Some(view))
                    if !view
                        .specialization
                        .contains(super::PbrSpecialization::TIER2)
                        && !(entry.custom_shader.is_none() && transmission) =>
                {
                    super::MaterialLayoutTier::LeanPbr
                }
                _ => entry.tier,
            };
            let fallback = MaterialPipelineKey {
                tier,
                custom: None,
                fallback: entry.custom_shader.is_some() && tier == entry.tier,
                transmission: false,
            };
            if let Some(reference) = entry.custom_shader {
                // Fallbacks must be resident even when the custom shader is unavailable or
                // its browser validation is still in flight.
                groups
                    .entry(fallback)
                    .or_default()
                    .passes
                    .extend(passes.iter().map(|pass| pass.for_tier(tier)));
                let Some(asset) = resolve_shader(reference) else {
                    report.skipped += passes.len();
                    continue;
                };
                let shader = asset.compiled();
                let options = shader.options();
                if entry.shader_digest != Some(shader.digest())
                    || options.tier != entry.tier
                    || options.uses_scene_color != entry.uses_scene_color
                {
                    report.failed += passes.len();
                    continue;
                }
                let group = groups
                    .entry(MaterialPipelineKey::custom(shader))
                    .or_default();
                group.shader = Some(shader);
                group
                    .passes
                    .extend(passes.into_iter().filter(|pass| pass.uses_hooks(shader)));
            } else {
                let digest = stock_shader_digest(entry.tier);
                if (transmission && entry.tier != super::MaterialLayoutTier::FullPbr)
                    || entry
                        .shader_digest
                        .is_some_and(|candidate| candidate != digest)
                {
                    report.failed += passes.len();
                    continue;
                }
                for pass in passes {
                    let key = MaterialPipelineKey {
                        transmission: transmission && matches!(pass, PassPipeline::Mesh(..)),
                        ..fallback.clone()
                    };
                    groups.entry(key).or_default().passes.insert(pass);
                }
            }
        }
        let mut depth = 0;
        let mut color = 0;
        for group in groups.values() {
            for pass in &group.passes {
                if matches!(pass, PassPipeline::Depth(..)) {
                    depth += 1;
                } else {
                    color += 1;
                }
            }
        }
        self.depth_entries.ensure_capacity(depth);
        self.entries.ensure_capacity(color);
        for (key, group) in groups {
            self.prewarm_group(key, group, frame, &mut report);
        }
        report
    }

    fn prewarm_group(
        &mut self,
        key: MaterialPipelineKey,
        mut group: WarmGroup<'_>,
        frame: u64,
        report: &mut PsoPrewarmReport,
    ) {
        let count = group.passes.len();
        group.passes.retain(|&pass| {
            self.cache(pass)
                .resident(&PipelineKey(pass, key.clone()), frame)
                .is_none()
        });
        report.cache_hits += count - group.passes.len();
        let (failed, pending) = self.tracked_prewarm_passes(&key, &mut group.passes, frame);
        report.failed += failed;
        report.skipped += pending;
        let remaining = group.passes.len();
        if remaining == 0 {
            return;
        }
        let shader = group.shader.map_or(GroupShader::Stock, GroupShader::Custom);
        match self.ensure_group(key, shader, group.passes, None, (frame, true)) {
            Poll::Ready(Ok(_)) => report.compiled += remaining,
            Poll::Ready(Err(_)) => report.failed += remaining,
            Poll::Pending => report.skipped += remaining,
        }
    }
}

fn expand(
    entry: &PsoManifestEntry,
    target: &PsoPrewarmTarget,
    indirect: bool,
    transmission: bool,
    demand: Option<PsoPrewarmDemand>,
) -> HashSet<PassPipeline> {
    let mesh = MeshPipeline {
        topology: nara_render_core::gpu::mesh_asset::primitive_topology(entry.topology),
        alpha: entry.alpha,
        dithered: false,
        reflected: false,
        double_sided: entry.double_sided,
        indirect: false,
        has_aux: false,
    };
    let mut variants = HashSet::new();
    let choices = |value| match value {
        None => &[false, true][..],
        Some(true) => &[true],
        Some(false) => &[false],
    };
    let tier2 = entry.tier == super::MaterialLayoutTier::FullPbr
        && (entry.custom_shader.is_none() || transmission);
    let mut spec = demand.unwrap_or_default().specialization;
    if demand.is_none() || (entry.custom_shader.is_none() && transmission) {
        spec = spec.with(super::PbrSpecialization::TIER2, tier2);
    }
    for &reflected in choices(demand.map(|d| d.reflected)) {
        for &dithered in choices(demand.map(|d| d.dithered)) {
            let mesh = MeshPipeline {
                reflected,
                dithered,
                ..mesh
            };
            let layer = DrawLayer::new(mesh.alpha, entry.uses_scene_color, false);
            let mut add = |pass, key: MeshPipeline, occluded| {
                for &has_aux in choices(demand.map(|d| d.has_aux)) {
                    let pipeline =
                        PassPipeline::new(pass, MeshPipeline { has_aux, ..key }, occluded, layer)
                            .specialized(spec)
                            .for_tier(entry.tier);
                    if let Some(view) = demand {
                        let pipeline = pipeline
                            .with_cloud(
                                matches!(pipeline, PassPipeline::Mesh(..)) && view.cloud_shadow,
                            )
                            .for_tier(entry.tier);
                        let pipeline = if view.indirect
                            && indirect
                            && !entry.uses_scene_color
                            && mesh.alpha.blend().is_none()
                        {
                            pipeline.indirect_variant().unwrap_or(pipeline)
                        } else {
                            pipeline
                        };
                        variants.insert(pipeline);
                    } else {
                        variants.extend(pipeline.mrt_variants());
                    }
                }
            };
            if entry.passes.contains(PsoPassMask::SHADOW) {
                let alpha = crate::gpu::shadows::coverage_alpha(mesh.alpha, transmission);
                add(DrawPass::Shadow, MeshPipeline { alpha, ..mesh }, false);
                if transmission && entry.custom_shader.is_some() && alpha != mesh.alpha {
                    add(DrawPass::Shadow, mesh, false);
                }
            }
            let wireframe =
                entry.passes.contains(PsoPassMask::WIREFRAME) && demand.is_none_or(|d| d.wireframe);
            for &samples in &target.sample_counts {
                if entry.passes.contains(PsoPassMask::DEPTH) && demand.is_none_or(|d| !d.wireframe)
                {
                    add(DrawPass::Depth(samples, false), mesh, false);
                }
                if wireframe && mesh.alpha.blend().is_none() {
                    add(DrawPass::Depth(samples, true), mesh, false);
                }
                if entry.passes.contains(PsoPassMask::OUTLINE) {
                    for occluded in [false, true] {
                        add(DrawPass::Outline(samples), mesh, occluded);
                    }
                }
                for &format in &target.color_formats {
                    if entry.passes.contains(PsoPassMask::MESH)
                        && demand.is_none_or(|d| !d.wireframe)
                    {
                        add(
                            DrawPass::Scene(
                                format,
                                samples,
                                if samples == MsaaSamples::Off && mesh.alpha.blend().is_none() {
                                    demand.map_or(super::OpaqueMrt::COLOR, |d| d.mrt)
                                } else {
                                    super::OpaqueMrt::COLOR
                                },
                            ),
                            mesh,
                            false,
                        );
                    }
                    if wireframe {
                        add(DrawPass::Wireframe(format, samples), mesh, false);
                    }
                }
            }
        }
    }
    if demand.is_none() && indirect && !entry.uses_scene_color && mesh.alpha.blend().is_none() {
        let indirect_variants: Vec<_> = variants
            .iter()
            .filter_map(|pass| pass.indirect_variant())
            .collect();
        variants.extend(indirect_variants);
    }
    if demand.is_none() && entry.tier != super::MaterialLayoutTier::UnlitCustom {
        let cloudy: Vec<_> = variants
            .iter()
            .copied()
            .filter(|pass| matches!(pass, PassPipeline::Mesh(..)))
            .map(|pass| pass.with_cloud(true))
            .collect();
        variants.extend(cloudy);
    }
    variants
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/pipeline/prewarm.rs"]
mod tests;
