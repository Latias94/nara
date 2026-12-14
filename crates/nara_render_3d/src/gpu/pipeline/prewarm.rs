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
    ) -> PsoPrewarmReport {
        let mut groups = HashMap::<MaterialPipelineKey, WarmGroup<'_>>::new();
        let mut report = PsoPrewarmReport::default();
        if target.color_formats.is_empty() || target.sample_counts.is_empty() {
            return report;
        }
        for entry in manifest.entries() {
            let transmission = entry.custom_shader.is_none() && entry.uses_scene_color;
            let passes = expand(entry, target, indirect, transmission);
            let fallback = MaterialPipelineKey {
                tier: entry.tier,
                custom: None,
                fallback: entry.custom_shader.is_some(),
                transmission: false,
            };
            if let Some(reference) = entry.custom_shader {
                // Fallbacks must be resident even when the custom shader is unavailable or
                // its browser validation is still in flight.
                groups
                    .entry(fallback)
                    .or_default()
                    .passes
                    .extend(passes.iter().copied());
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
    for reflected in [false, true] {
        for dithered in [false, true] {
            let mesh = MeshPipeline {
                reflected,
                dithered,
                ..mesh
            };
            let layer = DrawLayer::new(mesh.alpha, entry.uses_scene_color, false);
            let mut add = |pass, key: MeshPipeline, occluded| {
                for has_aux in [false, true] {
                    variants.insert(PassPipeline::new(
                        pass,
                        MeshPipeline { has_aux, ..key },
                        occluded,
                        layer,
                    ));
                }
            };
            if entry.passes.contains(PsoPassMask::SHADOW) {
                let alpha = crate::gpu::shadows::coverage_alpha(mesh.alpha, transmission);
                add(DrawPass::Shadow, MeshPipeline { alpha, ..mesh }, false);
            }
            let wireframe = entry.passes.contains(PsoPassMask::WIREFRAME);
            for &samples in &target.sample_counts {
                if entry.passes.contains(PsoPassMask::DEPTH) {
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
                    if entry.passes.contains(PsoPassMask::MESH) {
                        add(DrawPass::Scene(format, samples), mesh, false);
                    }
                    if wireframe {
                        add(DrawPass::Wireframe(format, samples), mesh, false);
                    }
                }
            }
        }
    }
    if indirect
        && entry.tier == super::MaterialLayoutTier::FullPbr
        && entry.custom_shader.is_none()
        && !entry.uses_scene_color
        && mesh.alpha.blend().is_none()
    {
        let indirect_variants: Vec<_> = variants
            .iter()
            .filter_map(|pass| match *pass {
                PassPipeline::Mesh(mut mesh, format, samples, DrawLayer::Opaque, cloud)
                    if !mesh.has_aux =>
                {
                    mesh.indirect = true;
                    Some(PassPipeline::Mesh(
                        mesh,
                        format,
                        samples,
                        DrawLayer::Opaque,
                        cloud,
                    ))
                }
                PassPipeline::Depth(mut mesh, samples, false) if !mesh.has_aux => {
                    mesh.indirect = true;
                    Some(PassPipeline::Depth(mesh, samples, false))
                }
                _ => None,
            })
            .collect();
        variants.extend(indirect_variants);
    }
    if entry.tier == super::MaterialLayoutTier::FullPbr {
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
