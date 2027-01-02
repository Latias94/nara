use super::*;
use crate::gpu::pipeline::{
    MaterialLayoutTier, MeshPsoDemand, OpaqueMrt, PbrSpecialization, PbrSpecializationPolicy,
};
use std::cmp::Ordering;

// The scheduler can stop between any two keys. Keep each material contiguous and
// compare the physical pass fields, independent of hash seeds and insertion order.
fn material_order(a: &MaterialPipelineKey, b: &MaterialPipelineKey) -> Ordering {
    let key = |m: &MaterialPipelineKey| {
        (
            m.tier as u8,
            m.bindless,
            m.fallback,
            m.transmission,
            m.digest(),
        )
    };
    key(a)
        .cmp(&key(b))
        .then_with(|| match (&a.custom, &b.custom) {
            (Some(a), Some(b)) if a.layout != b.layout => {
                format!("{:?}", a.layout.bindings()).cmp(&format!("{:?}", b.layout.bindings()))
            }
            _ => Ordering::Equal,
        })
}

fn pass_order(pass: PassPipeline) -> impl Ord {
    use PassPipeline::*;
    let (kind, mesh, format, samples, layer, mode, flag) = match pass {
        Mesh(m, f, s, l, _, _, cloud) => (0, Some(m), Some(f), s, Some(l), 0, cloud),
        Wireframe(m, f, s) => (1, Some(m), Some(f), s, None, 0, false),
        Sky(f, s, atmosphere, _) => (2, None, Some(f), s, None, 0, atmosphere),
        Depth(m, s, biased) => (3, Some(m), None, s, None, 0, biased),
        Motion(m, s, wire) => (4, Some(m), None, s, None, 0, wire),
        SurfaceReplay(m, s, output, cloud) => (5, Some(m), None, s, None, output as u8, cloud),
        Outline(m, s, occluded) => (6, Some(m), None, s, None, 0, occluded),
        MToonOutline(m, f, s, l, cloud) => (7, Some(m), Some(f), s, Some(l), 0, cloud),
        XRaySilhouette(m, f, s) => (8, Some(m), Some(f), s, None, 0, false),
        Shadow(m) => (9, Some(m), None, MsaaSamples::Off, None, 0, false),
        BloomMask(m, s, outline) => (10, Some(m), None, s, None, u8::from(outline), false),
    };
    let mesh = mesh.map(|m| {
        (
            m.stream as u8,
            m.topology as u32,
            m.alpha,
            m.dithered,
            m.double_sided,
            m.reflected,
            m.indirect,
            m.has_aux,
        )
    });
    let mrt = pass.mrt();
    (
        kind,
        mesh,
        samples.count(),
        layer,
        mode,
        flag,
        pass.specialization().0,
        mrt.normal,
        mrt.velocity,
        format.map(|f| format!("{f:?}")),
    )
}

impl PipelineKey {
    pub(in crate::gpu) fn order_prewarm(keys: &mut [Self]) {
        keys.sort_unstable_by(|a, b| material_order(&a.1, &b.1));
        for group in keys.chunk_by_mut(|a, b| a.1 == b.1) {
            group.sort_by_cached_key(|key| pass_order(key.0));
        }
    }
}

// A missing or invalid shader has no runtime layout yet. Deduplicate by cooked identity and
// specialized pass until the shader can be resolved to concrete pipeline keys.
type ShaderId = (Option<[u8; 32]>, MaterialLayoutTier, bool, bool);
type Variant = (ShaderId, PassPipeline);

#[derive(Default)]
pub(super) struct WarmGroup<'a> {
    pub(super) shader: Option<&'a CompiledMaterial3d>,
    pub(super) passes: HashSet<PassPipeline>,
}

#[derive(Default)]
pub(in crate::gpu) struct WarmPlan<'a> {
    pub(in crate::gpu) limits: Option<nara_render_core::gpu::DeviceCapabilityLimits>,
    policy: PbrSpecializationPolicy,
    groups: HashMap<MaterialPipelineKey, WarmGroup<'a>>,
    shaders: HashMap<ShaderId, Result<&'a CompiledMaterial3d, Outcome>>,
    requested: HashMap<Variant, HashSet<PipelineKey>>,
}

/// Concrete requests from one compiled target, including graph-only passes absent from NPSO v1.
#[derive(Default)]
pub(in crate::gpu) struct Concrete {
    // Keep the physical passes after enqueue_for drains the startup inventory.
    bindful: HashSet<PipelineKey>,
    pub(super) keys: HashSet<PipelineKey>,
    draws: HashMap<crate::gpu::instances::MaterialId, DrawRequirements>,
    pub(in crate::gpu) shaders: HashMap<[u8; 32], crate::ShaderMaterial3d>,
}

#[derive(Default)]
struct DrawRequirements {
    required: HashSet<PipelineKey>,
    stock: HashSet<PipelineKey>,
    recorded: HashSet<PassPipeline>,
    scene_color: bool,
}

impl Concrete {
    pub(in crate::gpu) fn bindful_fallbacks(&self) -> impl Iterator<Item = PipelineKey> + '_ {
        self.bindful.iter().cloned()
    }

    pub(in crate::gpu::pipeline) fn capture(
        &mut self,
        entity: &crate::gpu::instances::MaterialId,
        material: &crate::gpu::instances::Material,
        bindless: bool,
        pass: PassPipeline,
        transmission: bool,
    ) {
        let mut stock = MaterialPipelineKey::stock(
            material.tier(),
            material.custom.is_some(),
            material.uses_tier2,
        );
        stock.bindless = bindless;
        stock.transmission = transmission && matches!(pass, PassPipeline::Mesh(..));
        let stock = stock.physical(pass);
        if stock.1.bindless {
            let mut fallback = stock.clone();
            fallback.1.bindless = false;
            self.bindful.insert(fallback);
        }
        if let Some(custom) = &material.custom {
            self.shaders
                .entry(custom.digest())
                .or_insert_with(|| custom.clone());
            let draw = self.draws.entry(entity.clone()).or_default();
            draw.recorded.insert(pass);
            draw.scene_color = custom.options().uses_scene_color;
        }
        let Some(custom) = material
            .custom
            .as_ref()
            .filter(|m| pass.uses_hooks(m.shader()))
        else {
            self.keys.insert(stock);
            return;
        };
        let draw = self.draws.entry(entity.clone()).or_default();
        draw.stock.insert(stock);
        let key = MaterialPipelineKey::custom(custom.shader());
        let pass = pass.for_tier(key.tier);
        if custom.shader_asset().is_some() {
            draw.required
                .extend(pass.mrt_variants().map(|p| key.clone().physical(p)));
        } else {
            draw.required.insert(key.physical(pass));
        }
    }

    pub(in crate::gpu) fn sky(
        &mut self,
        format: wgpu::TextureFormat,
        samples: MsaaSamples,
        atmosphere: bool,
        mrt: OpaqueMrt,
    ) {
        self.keys.insert(
            MaterialPipelineKey::stock(MaterialLayoutTier::FullPbr, false, true)
                .physical(PassPipeline::Sky(format, samples, atmosphere, mrt)),
        );
    }

    #[cfg(test)]
    pub(in crate::gpu) fn enqueue(
        &mut self,
        capacity: &mut WarmCapacity,
        queue: &mut nara_render_core::gpu::PsoPrewarmQueue<(MaterialPipelineKey, PassPipeline)>,
    ) {
        Self::enqueue_for([self], None, capacity, queue);
    }

    pub(in crate::gpu) fn enqueue_for<'a, K: From<(MaterialPipelineKey, PassPipeline)>>(
        targets: impl IntoIterator<Item = &'a mut Self>,
        pipelines: Option<&Pipelines>,
        capacity: &mut WarmCapacity,
        queue: &mut nara_render_core::gpu::PsoPrewarmQueue<K>,
    ) {
        let mut pending = Vec::new();
        for target in targets {
            for (entity, draw) in target.draws.drain() {
                // Promotion is atomic within one entity on one target. Another entity using
                // this shader may have a smaller, already drawable group.
                if !pipelines
                    .is_some_and(|p| p.covers_draw(entity, draw.scene_color, &draw.recorded))
                {
                    for required in &draw.required {
                        capacity.depend(required.clone(), &draw.stock);
                    }
                }
                target.keys.extend(draw.required);
            }
            // A browser cannot compile newly demoted variants synchronously during recording.
            #[cfg(target_family = "wasm")]
            target.keys.extend(target.bindful.iter().cloned());
            pending.extend(
                target
                    .keys
                    .drain()
                    .filter(|key| capacity.insert(key.clone())),
            );
        }
        PipelineKey::order_prewarm(&mut pending);
        for key in pending {
            queue.begin().push_back((key.1, key.0).into());
        }
    }
}

/// Keys accumulated across incremental startup submissions in this GPU epoch.
#[derive(Default)]
pub(in crate::gpu) struct WarmCapacity {
    pub(super) keys: HashSet<PipelineKey>,
    pub(super) unavailable: HashMap<Variant, Outcome>,
    // A rejected pass prevents promotion of the whole material group.
    fallbacks: HashMap<PipelineKey, HashSet<PipelineKey>>,
    failed: HashSet<PipelineKey>,
    pub(in crate::gpu) resident: HashMap<PipelineKey, bool>,
}

impl WarmCapacity {
    pub(in crate::gpu) fn add_unavailable(&self, report: &mut PsoPrewarmReport) {
        for &outcome in self.unavailable.values() {
            report.record(outcome, 1);
        }
    }

    pub(super) fn depend(&mut self, key: PipelineKey, stock: &HashSet<PipelineKey>) {
        self.fallbacks
            .entry(key)
            .or_default()
            .extend(stock.iter().cloned());
    }

    pub(in crate::gpu) fn reject(&mut self, key: PipelineKey) {
        self.failed.insert(key);
    }

    pub(in crate::gpu) fn recover(
        &mut self,
        queue: &mut VecDeque<(MaterialPipelineKey, PassPipeline)>,
    ) {
        let mut pending = Vec::new();
        for failed in &self.failed {
            if let Some(stock) = self.fallbacks.get(failed) {
                for key in stock {
                    if self.keys.insert(key.clone()) {
                        pending.push(key.clone());
                    }
                }
            }
        }
        PipelineKey::order_prewarm(&mut pending);
        queue.extend(pending.into_iter().map(|key| (key.1, key.0)));
    }

    pub(in crate::gpu) fn insert(&mut self, key: PipelineKey) -> bool {
        self.keys.insert(key)
    }
}

impl<'a> WarmPlan<'a> {
    pub(in crate::gpu) fn new(policy: PbrSpecializationPolicy) -> Self {
        Self {
            policy,
            ..Default::default()
        }
    }

    pub(in crate::gpu) fn collect(
        &mut self,
        entries: &[PsoManifestEntry],
        target: &PsoPrewarmTarget,
        resolve_shader: impl Fn(AssetProductRef, [u8; 32]) -> Result<&'a Shader3dAsset, Outcome>,
        indirect: bool,
        demand: Option<PsoPrewarmDemand>,
    ) {
        if target.color_formats.is_empty() || target.sample_counts.is_empty() {
            return;
        }
        for entry in entries {
            let full = entry.tier == MaterialLayoutTier::FullPbr;
            let custom = entry.custom_shader.is_some();
            let id = (
                entry.shader_digest,
                entry.tier,
                entry.uses_scene_color,
                custom,
            );
            let transmission = entry.uses_scene_color && (!custom || full);
            let mut passes = expand(entry, target, indirect, transmission, demand, self.policy);
            if let (Some(view), Some(limits)) = (demand, self.limits) {
                let mut fallback = Vec::new();
                for &pass in &passes {
                    if let PassPipeline::Mesh(
                        mesh,
                        format,
                        samples,
                        DrawLayer::Opaque,
                        spec,
                        outputs,
                        cloud,
                    ) = pass
                    {
                        let mrt = if samples == MsaaSamples::Off {
                            view.mrt.admitted(format, &limits, |_| {})
                        } else {
                            OpaqueMrt::COLOR
                        };
                        // Retain a rejected original for the per-key diagnostic.
                        if mrt != outputs {
                            fallback.push(PassPipeline::Mesh(
                                mesh,
                                format,
                                samples,
                                DrawLayer::Opaque,
                                spec,
                                mrt,
                                cloud,
                            ));
                        }
                        if view.mrt.normal && !mrt.normal {
                            fallback.push(PassPipeline::SurfaceReplay(
                                mesh,
                                samples,
                                crate::gpu::reflectance::SurfaceReplay::Normals,
                                cloud,
                            ));
                        }
                        if view.mrt.velocity && !mrt.velocity {
                            fallback.push(PassPipeline::Motion(mesh, samples, false));
                        }
                    }
                }
                passes.extend(fallback);
            }
            // Cook records the authored tier. Only a concrete view identifies the base layers.
            let layered = demand
                .unwrap_or_default()
                .for_row(entry)
                .specialization
                .contains(PbrSpecialization::TIER2);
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
                self.shaders.insert(id, Err(Outcome::Failed));
                for pass in passes {
                    self.requested.entry((id, pass)).or_default();
                }
                continue;
            }
            if let Some(reference) = entry.custom_shader {
                let resolved = entry
                    .shader_digest
                    .ok_or(Outcome::Failed)
                    .and_then(|digest| resolve_shader(reference, digest))
                    .and_then(|asset| {
                        let shader = asset.compiled();
                        let options = shader.options();
                        (entry.shader_digest == Some(shader.digest())
                            && entry.tier == options.tier
                            && entry.uses_scene_color == options.uses_scene_color)
                            .then_some(shader)
                            .ok_or(Outcome::Failed)
                    });
                // A verified alias wins, then a retryable source, then a permanent failure.
                let best = self.shaders.entry(id).or_insert(resolved);
                if best.is_err()
                    && (resolved.is_ok()
                        || matches!(resolved, Err(Outcome::WaitingAssets))
                        || matches!(best, Err(Outcome::Unsupported)))
                {
                    *best = resolved;
                }
            }
            for &tier2 in tiers {
                let stock = MaterialPipelineKey::stock(entry.tier, custom, tier2);
                let specialized = passes.iter().map(|&pass| {
                    pass.specialized(pass.specialization().with(PbrSpecialization::TIER2, tier2))
                });
                for pass in specialized {
                    let key = MaterialPipelineKey {
                        transmission: !custom
                            && transmission
                            && matches!(pass, PassPipeline::Mesh(..)),
                        ..stock.clone()
                    };
                    let stock = key.physical(pass);
                    if custom {
                        self.requested.entry((id, pass)).or_default().insert(stock);
                    } else {
                        self.stock(stock);
                    }
                }
            }
        }
    }

    pub(super) fn stock(&mut self, PipelineKey(pass, key): PipelineKey) {
        self.groups.entry(key).or_default().passes.insert(pass);
    }

    // Before finish resolves custom shaders, groups contains only authored stock requests.
    // A missing or hookless custom shader can share their lean key but is never bindless.
    pub(super) fn with_bindless_stock(mut self, supported: bool) -> Self {
        let mut key = MaterialPipelineKey::stock(MaterialLayoutTier::LeanPbr, false, false);
        if supported && let Some(stock) = self.groups.get(&key) {
            let passes: HashSet<_> = stock
                .passes
                .iter()
                .copied()
                .filter(|pass| pass.uses_material_group())
                .collect();
            if !passes.is_empty() {
                key.bindless = true;
                self.groups.insert(
                    key,
                    WarmGroup {
                        shader: None,
                        passes,
                    },
                );
            }
        }
        self
    }

    // Resolve after all views have supplied their aliases. Only replace exact requested
    // variants, leaving other layouts and passes in the epoch inventory untouched.
    pub(super) fn finish(
        mut self,
        capacity: &mut WarmCapacity,
    ) -> HashMap<MaterialPipelineKey, WarmGroup<'a>> {
        for ((id, pass), stock) in std::mem::take(&mut self.requested) {
            match self.shaders[&id] {
                Ok(shader) => {
                    capacity.unavailable.remove(&(id, pass));
                    if pass.uses_hooks(shader) {
                        let key = MaterialPipelineKey::custom(shader);
                        capacity.depend(key.clone().physical(pass), &stock);
                        let group = self.groups.entry(key).or_default();
                        group.shader = Some(shader);
                        group.passes.insert(pass.for_tier(shader.options().tier));
                        continue;
                    }
                }
                Err(reason) => {
                    capacity.unavailable.insert((id, pass), reason);
                }
            }
            for key in stock {
                self.stock(key);
            }
        }
        self.groups
    }

    pub(super) fn ordered_groups(
        self,
        capacity: &mut WarmCapacity,
    ) -> Vec<(MaterialPipelineKey, WarmGroup<'a>)> {
        let mut groups: Vec<_> = self.finish(capacity).into_iter().collect();
        groups.sort_unstable_by(|a, b| material_order(&a.0, &b.0));
        groups
    }

    pub(super) fn enqueue_into(
        self,
        capacity: &mut WarmCapacity,
        queue: &mut VecDeque<(MaterialPipelineKey, PassPipeline)>,
    ) -> usize {
        let mut added = 0;
        for (key, group) in self.ordered_groups(capacity) {
            let mut passes: Vec<_> = group.passes.into_iter().collect();
            passes.sort_by_cached_key(|&pass| pass_order(pass));
            for pass in passes {
                if capacity.insert(PipelineKey(pass, key.clone())) {
                    queue.push_back((key.clone(), pass));
                    added += 1;
                }
            }
        }
        added
    }
}

pub(super) fn expand(
    entry: &PsoManifestEntry,
    target: &PsoPrewarmTarget,
    indirect: bool,
    transmission: bool,
    demand: Option<PsoPrewarmDemand>,
    policy: PbrSpecializationPolicy,
) -> HashSet<PassPipeline> {
    let mesh = MeshPipeline {
        topology: nara_render_core::gpu::mesh_asset::primitive_topology(entry.topology),
        alpha: entry.alpha,
        dithered: false,
        reflected: false,
        double_sided: entry.double_sided,
        indirect: false,
        stream: crate::gpu::pipeline::VertexStream::Rest,
        has_aux: false,
    };
    let mut variants = HashSet::new();
    let choices = |value| match value {
        None => &[false, true][..],
        Some(true) => &[true],
        Some(false) => &[false],
    };
    let spec = policy.resolve(demand.unwrap_or_default().specialization);
    for &reflected in choices(demand.map(|d| d.reflected)) {
        for &dithered in choices(demand.map(|d| d.dithered)) {
            let mesh = MeshPipeline {
                reflected,
                dithered,
                ..mesh
            };
            let view = demand.unwrap_or_default();
            let mut add = |pass, occluded, z_write, transmission| {
                let modes = if matches!(pass, DrawPass::Shadow) {
                    choices(Some(indirect && view.shadows == ShadowDemand::Both))
                } else if indirect && !entry.uses_scene_color && mesh.alpha.blend().is_none() {
                    choices(demand.map(|d| d.indirect))
                } else {
                    &[false]
                };
                for &has_aux in choices(demand.map(|d| d.has_aux)) {
                    for &indirect in modes {
                        let input = MeshPsoDemand {
                            mesh: MeshPipeline {
                                has_aux,
                                indirect,
                                ..mesh
                            },
                            pass,
                            occluded,
                            transmission,
                            transparent_with_z_write: z_write,
                            wireframe: matches!(
                                pass,
                                DrawPass::Wireframe(..) | DrawPass::Depth(_, true)
                            ),
                            cloud: view.cloud_shadow,
                            view_reflected: view.view_reflected,
                            indirect_lod_dither: false,
                        };
                        input.resolve(entry.uses_scene_color).visit(
                            spec,
                            Some(entry.tier),
                            |pass| {
                                if demand.is_some() {
                                    variants.insert(pass);
                                } else {
                                    for pass in pass.mrt_variants() {
                                        variants.insert(pass);
                                        if entry.tier != MaterialLayoutTier::UnlitCustom {
                                            variants.insert(pass.with_cloud(true));
                                        }
                                    }
                                }
                            },
                        );
                    }
                }
            };
            if entry.passes.contains(PsoPassMask::SHADOW) && view.shadows != ShadowDemand::Disabled
            {
                add(DrawPass::Shadow, false, false, transmission);
                if transmission && entry.custom_shader.is_some() {
                    add(DrawPass::Shadow, false, false, false);
                }
            }
            let wireframe =
                entry.passes.contains(PsoPassMask::WIREFRAME) && demand.is_none_or(|d| d.wireframe);
            let mesh_pass = entry.passes.contains(PsoPassMask::MESH) && !view.wireframe;
            let mtoon = entry.tier == MaterialLayoutTier::MToon;
            let outline =
                mtoon && entry.passes.contains(PsoPassMask::MTOON_OUTLINE) && !view.wireframe;
            let blend = mesh.alpha.blend().is_some();
            // The manifest omits transparency mode and queue offset. Eligible stock blends
            // can use either sorted rendering or the fixed single-sample OIT attachments.
            if supports_oit(entry) {
                if mesh_pass {
                    add(DrawPass::Oit, false, false, false);
                }
                if outline {
                    add(DrawPass::OIT_OUTLINE, false, false, false);
                }
            }
            for &samples in &target.sample_counts {
                if entry.passes.contains(PsoPassMask::DEPTH) && !view.wireframe {
                    add(DrawPass::Depth(samples, false), false, false, false);
                }
                if wireframe && !blend {
                    add(DrawPass::Depth(samples, true), false, false, false);
                }
                if entry.passes.contains(PsoPassMask::OUTLINE) {
                    let modes: &[bool] = match view.outline {
                        OutlineDemand::Both => &[false, true],
                        OutlineDemand::Visible => &[false],
                        OutlineDemand::Occluded => &[true],
                        OutlineDemand::None => &[],
                    };
                    for &occluded in modes {
                        add(DrawPass::Outline(samples), occluded, false, false);
                    }
                }
                for &format in &target.color_formats {
                    let mrt = if samples == MsaaSamples::Off && !blend {
                        view.mrt
                    } else {
                        OpaqueMrt::COLOR
                    };
                    // MToon blend rows do not encode Z-write. Cover both sorted layers.
                    for &z_write in choices((!mtoon || !blend).then_some(false)) {
                        if mesh_pass {
                            add(
                                DrawPass::Scene(format, samples, mrt),
                                false,
                                z_write,
                                transmission,
                            );
                        }
                        if outline {
                            let layer = DrawLayer::for_material(mesh.alpha, false, z_write, false);
                            add(
                                DrawPass::MToonOutline(format, samples, layer),
                                false,
                                z_write,
                                false,
                            );
                        }
                    }
                    if wireframe {
                        add(DrawPass::Wireframe(format, samples), false, false, false);
                    }
                }
            }
        }
    }
    variants
}
