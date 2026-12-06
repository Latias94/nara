use std::collections::{HashMap, HashSet};

use nara_asset::AssetProductRef;
use nara_render_core::material::{
    CompiledMaterial3d, Material3dShaderAsset, PsoAlphaMode, PsoManifest, PsoManifestEntry,
    PsoPassMask, stock_shader_digest,
};

use super::{
    Alpha, DrawPass, MaterialPipelineKey, MeshPipeline, MsaaSamples, PassPipeline, Pipelines,
    groups::{GroupValidation, validate_group},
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
    ) -> PsoPrewarmReport {
        let mut groups = HashMap::<MaterialPipelineKey, WarmGroup<'_>>::new();
        let mut report = PsoPrewarmReport::default();
        if target.color_formats.is_empty() || target.sample_counts.is_empty() {
            return report;
        }
        for entry in manifest.entries() {
            let passes = expand(entry, target);
            let shader = if let Some(reference) = entry.custom_shader {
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
                Some(shader)
            } else {
                if entry.uses_scene_color
                    || entry
                        .shader_digest
                        .is_some_and(|digest| digest != stock_shader_digest(entry.tier))
                {
                    report.failed += passes.len();
                    continue;
                }
                None
            };
            for pass in passes {
                let custom = shader.filter(|shader| pass.uses_hooks(shader));
                let key = custom.map_or(
                    MaterialPipelineKey {
                        tier: entry.tier,
                        custom: None,
                        fallback: shader.is_some(),
                    },
                    MaterialPipelineKey::custom,
                );
                let group = groups.entry(key).or_default();
                group.shader = custom;
                group.passes.insert(pass);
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
        group: WarmGroup<'_>,
        frame: u64,
        report: &mut PsoPrewarmReport,
    ) {
        #[cfg(target_family = "wasm")]
        if let Some((passes, prepared, future)) = self.prewarming.groups.remove(&key)
            && passes == group.passes
        {
            self.poll_prewarm(key, passes, prepared, future, frame, report);
            return;
        }
        let device = self.device.clone();
        let count = group.passes.len();
        let hits = group
            .passes
            .iter()
            .filter(|&&pass| {
                self.cache(pass)
                    .resident(&super::PipelineKey(pass, key.clone()), frame)
                    .is_some()
            })
            .count();
        if hits == count {
            report.cache_hits += hits;
            return;
        }
        match validate_group(&device, || {
            self.create_group(
                key.clone(),
                group.shader,
                group.passes.iter().copied(),
                frame,
            )
        }) {
            GroupValidation::Ready(Ok(prepared)) => {
                let (compiled, hits) = prepared.counts();
                report.compiled += compiled;
                report.cache_hits += hits;
                self.publish_group(&prepared, frame);
            }
            GroupValidation::Ready(Err(_)) => {
                report.cache_hits += hits;
                report.failed += count - hits;
            }
            #[cfg(target_family = "wasm")]
            GroupValidation::Pending(prepared, future) => {
                self.poll_prewarm(key, group.passes, prepared, future, frame, report);
            }
        }
    }

    #[cfg(target_family = "wasm")]
    fn poll_prewarm(
        &mut self,
        key: MaterialPipelineKey,
        passes: HashSet<PassPipeline>,
        prepared: super::groups::PipelineGroup,
        mut future: super::promotion::Validation,
        frame: u64,
        report: &mut PsoPrewarmReport,
    ) {
        use std::task::{Context, Poll, Waker};
        let (compiled, hits) = prepared.counts();
        report.cache_hits += hits;
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Pending => {
                report.skipped += compiled;
                self.prewarming
                    .groups
                    .insert(key, (passes, prepared, future));
            }
            Poll::Ready(Ok(())) => {
                report.compiled += compiled;
                self.publish_group(&prepared, frame);
            }
            Poll::Ready(Err(_)) => report.failed += compiled,
        }
    }
}

fn expand(entry: &PsoManifestEntry, target: &PsoPrewarmTarget) -> HashSet<PassPipeline> {
    let mesh = MeshPipeline {
        topology: MeshPipeline::topology(entry.topology),
        alpha: match entry.alpha {
            PsoAlphaMode::Opaque => Alpha::Opaque,
            PsoAlphaMode::Mask => Alpha::Mask,
            PsoAlphaMode::Blend => Alpha::Blend,
        },
        dithered: false,
        reflected: false,
        double_sided: entry.double_sided,
    };
    let mut variants = HashSet::new();
    let mut add = |flag, pass, occluded| {
        if entry.passes.contains(flag) {
            variants.insert(PassPipeline::new(
                pass,
                mesh,
                occluded,
                entry.uses_scene_color || mesh.alpha == Alpha::Blend,
            ));
        }
    };
    add(PsoPassMask::SHADOW, DrawPass::Shadow, false);
    for &samples in &target.sample_counts {
        add(PsoPassMask::DEPTH, DrawPass::Depth(samples, false), false);
        if entry.passes.contains(PsoPassMask::WIREFRAME) {
            add(PsoPassMask::DEPTH, DrawPass::Depth(samples, true), false);
        }
        for occluded in [false, true] {
            add(PsoPassMask::OUTLINE, DrawPass::Outline(samples), occluded);
        }
        for &format in &target.color_formats {
            add(PsoPassMask::MESH, DrawPass::Scene(format, samples), false);
            add(
                PsoPassMask::WIREFRAME,
                DrawPass::Wireframe(format, samples),
                false,
            );
        }
    }
    variants
}
