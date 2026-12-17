use std::{
    collections::{HashMap, HashSet, VecDeque},
    task::Poll,
};

use nara_asset::AssetProductRef;
use nara_pbr_shader::{
    CompiledMaterial3d, Material3dShaderAsset, PsoManifestEntry, PsoPassMask, stock_shader_digest,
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

/// Shadow caster admission is independent of the main camera's draw mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ShadowDemand {
    Disabled,
    Direct,
    /// Both modes can occur within one shadow atlas when the indirect budget fills.
    #[default]
    Both,
}

/// Outline occlusion modes required by a draw or view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OutlineDemand {
    None,
    Visible,
    Occluded,
    #[default]
    Both,
}

/// One exact mesh and lighting configuration. A bare target enumerates all mesh variants.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PsoPrewarmDemand {
    pub mrt: super::OpaqueMrt,
    pub reflected: bool,
    pub dithered: bool,
    pub has_aux: bool,
    pub indirect: bool,
    pub shadows: ShadowDemand,
    pub outline: OutlineDemand,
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

#[derive(Default)]
pub(in crate::gpu) struct WarmPlan<'a> {
    groups: HashMap<MaterialPipelineKey, WarmGroup<'a>>,
    report: PsoPrewarmReport,
}

/// Keys accumulated across incremental startup submissions in this GPU epoch.
#[derive(Default)]
pub(in crate::gpu) struct WarmCapacity {
    keys: HashSet<PipelineKey>,
    depth: usize,
}

impl WarmCapacity {
    pub(super) fn insert(&mut self, key: PipelineKey) -> bool {
        let is_depth = matches!(key.0, PassPipeline::Depth(..) | PassPipeline::Motion(..));
        if self.keys.insert(key) {
            self.depth += usize::from(is_depth);
            true
        } else {
            false
        }
    }
}

impl<'a> WarmPlan<'a> {
    pub(in crate::gpu) fn collect(
        &mut self,
        entries: &[PsoManifestEntry],
        target: &PsoPrewarmTarget,
        resolve_shader: impl Fn(AssetProductRef) -> Option<&'a Material3dShaderAsset>,
        indirect: bool,
        demand: Option<PsoPrewarmDemand>,
    ) {
        if target.color_formats.is_empty() || target.sample_counts.is_empty() {
            return;
        }
        for entry in entries {
            let full = entry.tier == super::MaterialLayoutTier::FullPbr;
            let custom = entry.custom_shader.is_some();
            let transmission = entry.uses_scene_color && (!custom || full);
            let passes = expand(entry, target, indirect, transmission, demand);
            // Cook records the authored tier. Only a concrete view identifies the base layers.
            let layered = full
                && ((!custom && transmission)
                    || demand.is_some_and(|view| {
                        view.specialization
                            .contains(super::PbrSpecialization::TIER2)
                    }));
            let tiers = if demand.is_none() && full && (custom || !transmission) {
                &[false, true][..]
            } else {
                std::slice::from_ref(&layered)
            };
            if !custom
                && ((transmission && !full)
                    || entry
                        .shader_digest
                        .is_some_and(|digest| digest != stock_shader_digest(entry.tier)))
            {
                self.report.failed += passes.len();
                continue;
            }
            let resolved = entry.custom_shader.map(&resolve_shader);
            for &tier2 in tiers {
                let stock = MaterialPipelineKey::stock(entry.tier, custom, tier2);
                let specialized = passes.iter().map(|&pass| {
                    pass.specialized(
                        pass.specialization()
                            .with(super::PbrSpecialization::TIER2, tier2),
                    )
                });
                for pass in specialized.clone() {
                    let key = MaterialPipelineKey {
                        transmission: !custom
                            && transmission
                            && matches!(pass, PassPipeline::Mesh(..)),
                        ..stock.clone()
                    };
                    self.groups
                        .entry(key)
                        .or_default()
                        .passes
                        .insert(pass.for_tier(stock.tier));
                }
                let Some(asset) = resolved else {
                    continue;
                };
                let Some(asset) = asset else {
                    self.report.skipped += passes.len();
                    continue;
                };
                let shader = asset.compiled();
                let options = shader.options();
                if entry.shader_digest != Some(shader.digest())
                    || options.tier != entry.tier
                    || options.uses_scene_color != entry.uses_scene_color
                {
                    self.report.failed += passes.len();
                    continue;
                }
                let group = self
                    .groups
                    .entry(MaterialPipelineKey::custom(shader))
                    .or_default();
                group.shader = Some(shader);
                group
                    .passes
                    .extend(specialized.filter(|pass| pass.uses_hooks(shader)));
            }
        }
    }
    pub(super) fn enqueue_into(
        self,
        capacity: &mut WarmCapacity,
        queue: &mut VecDeque<(MaterialPipelineKey, PassPipeline)>,
    ) -> usize {
        let mut added = 0;
        for (key, group) in self.groups {
            for pass in group.passes {
                if capacity.insert(PipelineKey(pass, key.clone())) {
                    queue.push_back((key.clone(), pass));
                    added += 1;
                }
            }
        }
        added
    }
}

impl Pipelines {
    fn ensure_prewarm_capacity(&mut self, capacity: &WarmCapacity) {
        self.depth_entries.ensure_capacity(capacity.depth);
        self.entries
            .ensure_capacity(capacity.keys.len() - capacity.depth);
    }

    pub(in crate::gpu) fn submit_prewarm(
        &mut self,
        plan: WarmPlan<'_>,
        frame: u64,
        capacity: &mut WarmCapacity,
    ) -> PsoPrewarmReport {
        let WarmPlan { groups, mut report } = plan;
        for (key, group) in &groups {
            for &pass in &group.passes {
                capacity.insert(PipelineKey(pass, key.clone()));
            }
        }
        self.ensure_prewarm_capacity(capacity);
        for (key, group) in groups {
            self.prewarm_group(key, group, frame, &mut report);
        }
        report
    }

    pub(in crate::gpu) fn enqueue_prewarm(
        &mut self,
        plan: WarmPlan<'_>,
        capacity: &mut WarmCapacity,
        queue: &mut VecDeque<(MaterialPipelineKey, PassPipeline)>,
    ) -> usize {
        let added = plan.enqueue_into(capacity, queue);
        self.ensure_prewarm_capacity(capacity);
        added
    }

    pub(in crate::gpu) fn prewarm_one(
        &mut self,
        key: MaterialPipelineKey,
        shader: Option<&CompiledMaterial3d>,
        pass: PassPipeline,
        frame: u64,
    ) -> bool {
        if (key.is_custom() && shader.is_none())
            || self
                .cache(pass)
                .resident(&PipelineKey(pass, key.clone()), frame)
                .is_some()
        {
            return false;
        }
        let mut passes = HashSet::from([pass]);
        let (failed, pending) = self.tracked_prewarm_passes(&key, &mut passes, frame);
        if failed > 0 || pending > 0 || passes.is_empty() {
            return false;
        }
        let shader = shader.map_or(GroupShader::Stock, GroupShader::Custom);
        let _ = self.ensure_group(key, shader, passes, None, (frame, true));
        true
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
    let spec = demand.unwrap_or_default().specialization;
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
                        // Shadow caster admission uses its own limits and instance stream.
                        if matches!(pass, DrawPass::Shadow) {
                            if indirect && view.shadows == ShadowDemand::Both {
                                variants.extend(pipeline.indirect_variant());
                            }
                            variants.insert(pipeline);
                            continue;
                        }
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
            if entry.passes.contains(PsoPassMask::SHADOW)
                && demand.is_none_or(|view| view.shadows != ShadowDemand::Disabled)
            {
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
                    let modes: &[bool] = match demand.map(|d| d.outline) {
                        None | Some(OutlineDemand::Both) => &[false, true],
                        Some(OutlineDemand::Visible) => &[false],
                        Some(OutlineDemand::Occluded) => &[true],
                        Some(OutlineDemand::None) => &[],
                    };
                    for &occluded in modes {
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
