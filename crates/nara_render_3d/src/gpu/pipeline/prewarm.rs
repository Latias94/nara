use std::{
    collections::{HashMap, HashSet, VecDeque},
    task::Poll,
};

use nara_asset::AssetProductRef;
use nara_pbr_shader::{
    CompiledMaterial3d, PsoManifestEntry, PsoPassMask, Shader3dAsset, stock_shader_digest,
};

use nara_render_core::gpu::{PsoPrewarmOutcome as Outcome, PsoPrewarmReport};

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

/// One exact mesh and lighting configuration. A bare target uses policy-resolved base lighting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PsoPrewarmDemand {
    pub mrt: super::OpaqueMrt,
    pub reflected: bool,
    pub view_reflected: bool,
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
    pub(in crate::gpu) fn needs_outline(self, entries: &[PsoManifestEntry]) -> bool {
        self.outline != OutlineDemand::None
            && entries
                .iter()
                .any(|r| r.passes.contains(PsoPassMask::OUTLINE))
    }

    // Non-mesh passes can still depend on the tier of a stock fallback.
    pub(in crate::gpu) fn for_row(mut self, row: &PsoManifestEntry) -> Self {
        use super::MaterialLayoutTier::*;
        match row.tier {
            UnlitCustom | MToon => {
                self.specialization = Default::default();
                self
            }
            LeanPbr => self.tier2(false),
            FullPbr if row.custom_shader.is_none() && row.uses_scene_color => self.tier2(true),
            FullPbr => self,
        }
    }

    lighting_option!(tier2, TIER2);
    lighting_option!(area_lights, AREA_LIGHTS);
    lighting_option!(local_shadows, LOCAL_SHADOWS);
    lighting_option!(cookies, COOKIES);
    lighting_option!(directional_shadow, DIRECTIONAL_SHADOW);
    lighting_option!(gi, GI);
    lighting_option!(probes, PROBES);
    lighting_option!(fog, FOG);
}

// A manifest has no post-process graph or transparency mode. Include the possible
// consumers of its admitted mesh rows. Live graph planning requests only actual passes.
#[derive(Default)]
pub(in crate::gpu) struct ViewPrewarm {
    pub(in crate::gpu) shadow_cull: bool,
    pub(in crate::gpu) oit: bool,
    pub(in crate::gpu) surface_resolve: bool,
}

impl ViewPrewarm {
    pub(in crate::gpu) fn for_manifest(
        entries: &[PsoManifestEntry],
        demand: Option<PsoPrewarmDemand>,
    ) -> Self {
        let mut plan = Self::default();
        for entry in entries {
            plan.shadow_cull |= entry.passes.contains(PsoPassMask::SHADOW)
                && demand.is_none_or(|view| view.shadows == ShadowDemand::Both);
            if entry.passes.contains(PsoPassMask::MESH) && demand.is_none_or(|view| !view.wireframe)
            {
                // Exact color-only mesh requests do not imply MSAA surface outputs.
                // The graph also schedules SSR independently when a consumer exists.
                plan.surface_resolve |=
                    entry.alpha.blend().is_none() && demand.is_none_or(|view| view.mrt.normal);
                plan.oit |= supports_oit(entry);
            }
        }
        plan
    }
}

impl PsoPrewarmTarget {
    /// Start with a direct color-only view and enable the features used by that view.
    pub fn view(&self) -> PsoPrewarmDemand {
        PsoPrewarmDemand::default()
    }
}

// A missing or invalid shader has no runtime layout yet. Deduplicate by cooked identity and
// specialized pass until the shader can be resolved to concrete pipeline keys.
type ShaderId = (Option<[u8; 32]>, super::MaterialLayoutTier, bool, bool);
type Variant = (ShaderId, PassPipeline);

#[derive(Default)]
struct WarmGroup<'a> {
    shader: Option<&'a CompiledMaterial3d>,
    passes: HashSet<PassPipeline>,
}

#[derive(Default)]
pub(in crate::gpu) struct WarmPlan<'a> {
    pub(in crate::gpu) limits: Option<nara_render_core::gpu::DeviceCapabilityLimits>,
    policy: super::PbrSpecializationPolicy,
    groups: HashMap<MaterialPipelineKey, WarmGroup<'a>>,
    shaders: HashMap<ShaderId, Result<&'a CompiledMaterial3d, Outcome>>,
    requested: HashMap<Variant, HashSet<PipelineKey>>,
}

/// Concrete requests from one compiled target, including graph-only passes absent from NPSO v1.
#[derive(Default)]
pub(in crate::gpu) struct Concrete {
    // Keep the physical passes after enqueue_for drains the startup inventory.
    bindful: HashSet<PipelineKey>,
    keys: HashSet<PipelineKey>,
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

    pub(super) fn capture(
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
        mrt: super::OpaqueMrt,
    ) {
        self.keys.insert(
            MaterialPipelineKey::stock(super::MaterialLayoutTier::FullPbr, false, true)
                .physical(PassPipeline::Sky(format, samples, atmosphere, mrt)),
        );
    }

    #[cfg(test)]
    pub(in crate::gpu) fn enqueue(
        &mut self,
        capacity: &mut WarmCapacity,
        queue: &mut nara_render_core::gpu::PsoPrewarmQueue<(MaterialPipelineKey, PassPipeline)>,
    ) {
        self.enqueue_for(None, capacity, queue);
    }

    pub(in crate::gpu) fn enqueue_for<K: From<(MaterialPipelineKey, PassPipeline)>>(
        &mut self,
        pipelines: Option<&Pipelines>,
        capacity: &mut WarmCapacity,
        queue: &mut nara_render_core::gpu::PsoPrewarmQueue<K>,
    ) {
        for (entity, draw) in self.draws.drain() {
            // Promotion is atomic within one entity on one target. Another entity using
            // this shader may have a smaller, already drawable group.
            if !pipelines.is_some_and(|p| p.covers_draw(entity, draw.scene_color, &draw.recorded)) {
                for required in &draw.required {
                    capacity.depend(required.clone(), &draw.stock);
                }
            }
            self.keys.extend(draw.required);
        }
        // A browser cannot compile newly demoted variants synchronously during recording.
        #[cfg(target_family = "wasm")]
        self.keys.extend(self.bindful.iter().cloned());
        for key in self.keys.drain() {
            if capacity.insert(key.clone()) {
                queue.begin().push_back((key.1, key.0).into());
            }
        }
    }
}

/// Keys accumulated across incremental startup submissions in this GPU epoch.
#[derive(Default)]
pub(in crate::gpu) struct WarmCapacity {
    keys: HashSet<PipelineKey>,
    unavailable: HashMap<Variant, Outcome>,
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

    fn depend(&mut self, key: PipelineKey, stock: &HashSet<PipelineKey>) {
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
        for failed in &self.failed {
            if let Some(stock) = self.fallbacks.get(failed) {
                for key in stock {
                    if self.keys.insert(key.clone()) {
                        queue.push_back((key.1.clone(), key.0));
                    }
                }
            }
        }
    }

    pub(in crate::gpu) fn insert(&mut self, key: PipelineKey) -> bool {
        self.keys.insert(key)
    }
}

impl<'a> WarmPlan<'a> {
    pub(in crate::gpu) fn new(policy: super::PbrSpecializationPolicy) -> Self {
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
            let full = entry.tier == super::MaterialLayoutTier::FullPbr;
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
                            super::OpaqueMrt::COLOR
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
                .contains(super::PbrSpecialization::TIER2);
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
                    pass.specialized(
                        pass.specialization()
                            .with(super::PbrSpecialization::TIER2, tier2),
                    )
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

    fn stock(&mut self, PipelineKey(pass, key): PipelineKey) {
        self.groups.entry(key).or_default().passes.insert(pass);
    }

    // Before finish resolves custom shaders, groups contains only authored stock requests.
    // A missing or hookless custom shader can share their lean key but is never bindless.
    fn with_bindless_stock(mut self, supported: bool) -> Self {
        let mut key = MaterialPipelineKey::stock(super::MaterialLayoutTier::LeanPbr, false, false);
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
    fn finish(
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

    pub(super) fn enqueue_into(
        self,
        capacity: &mut WarmCapacity,
        queue: &mut VecDeque<(MaterialPipelineKey, PassPipeline)>,
    ) -> usize {
        let mut added = 0;
        for (key, group) in self.finish(capacity) {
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

fn is_depth(key: &PipelineKey) -> bool {
    matches!(key.0, PassPipeline::Depth(..) | PassPipeline::Motion(..))
}

// Every scheduling lane and offline plan publishes to the same two device caches.
#[derive(Default)]
pub(super) struct Reservations {
    keys: HashSet<PipelineKey>,
    depth: usize,
}

impl Pipelines {
    fn reserve(&mut self, key: PipelineKey) {
        let depth = is_depth(&key);
        if self.reserved.keys.insert(key) {
            self.reserved.depth += usize::from(depth);
            self.depth_entries.ensure_capacity(self.reserved.depth);
            self.entries
                .ensure_capacity(self.reserved.keys.len() - self.reserved.depth);
        }
    }

    pub(in crate::gpu) fn is_resident(&mut self, key: &PipelineKey, frame: u64) -> bool {
        self.cache(key.0).resident(key, frame).is_some()
    }

    pub(in crate::gpu) fn submit_prewarm(
        &mut self,
        plan: WarmPlan<'_>,
        frame: u64,
        capacity: &mut WarmCapacity,
    ) -> PsoPrewarmReport {
        let groups = plan
            .with_bindless_stock(self.material_lean_bindless_layout.is_some())
            .finish(capacity);
        let mut report = PsoPrewarmReport::default();
        capacity.add_unavailable(&mut report);
        let mut recovery = VecDeque::new();
        for (key, group) in groups {
            let passes = group.passes.clone();
            let failed = report.failed;
            self.prewarm_group(key.clone(), group, frame, &mut report, capacity);
            if report.failed != failed {
                for pass in passes {
                    let physical = key.clone().physical(pass);
                    if self.failed_singleton(&physical).is_some() {
                        capacity.reject(physical);
                    }
                }
            }
        }
        capacity.recover(&mut recovery);
        for (key, pass) in recovery {
            report.record(self.prewarm_one(key, None, pass, frame, true), 1);
        }
        report
    }

    pub(in crate::gpu) fn enqueue_prewarm(
        &mut self,
        plan: WarmPlan<'_>,
        capacity: &mut WarmCapacity,
        queue: &mut VecDeque<(MaterialPipelineKey, PassPipeline)>,
    ) -> usize {
        plan.with_bindless_stock(self.material_lean_bindless_layout.is_some())
            .enqueue_into(capacity, queue)
    }

    /// Poll only. A failed multi-pass validation cannot leave a singleton waiting forever.
    pub(in crate::gpu) fn prewarm_pending(&mut self, key: &PipelineKey, frame: u64) -> bool {
        let (_, pending) = self.tracked_prewarm_passes(&key.1, &mut HashSet::from([key.0]), frame);
        pending != 0
    }

    pub(in crate::gpu) fn prewarm_one(
        &mut self,
        key: MaterialPipelineKey,
        shader: Option<&CompiledMaterial3d>,
        pass: PassPipeline,
        frame: u64,
        startup: bool,
    ) -> Outcome {
        if self
            .cache(pass)
            .resident(&PipelineKey(pass, key.clone()), frame)
            .is_some()
        {
            self.telemetry.hit(pass, key.digest());
            self.reserve(PipelineKey(pass, key));
            return Outcome::Resident { cache_hit: true };
        }
        if key.digest().is_some() && shader.is_none() || self.admit(pass, &key, shader).is_err() {
            return Outcome::Unsupported;
        }
        self.reserve(PipelineKey(pass, key.clone()));
        let mut passes = HashSet::from([pass]);
        let (failed, pending) = self.tracked_prewarm_passes(&key, &mut passes, frame);
        if failed > 0 {
            return Outcome::Failed;
        }
        if pending > 0 {
            return Outcome::Pending;
        }
        let stock = if startup {
            GroupShader::Stock
        } else {
            GroupShader::IncrementalStock
        };
        let shader = shader.map_or(stock, GroupShader::Custom);
        validation_outcome(self.ensure_group(key, shader, passes, None, (frame, true)))
    }

    fn prewarm_group(
        &mut self,
        key: MaterialPipelineKey,
        mut group: WarmGroup<'_>,
        frame: u64,
        report: &mut PsoPrewarmReport,
        capacity: &mut WarmCapacity,
    ) {
        group.passes.retain(|&pass| {
            let supported = self.admit(pass, &key, group.shader).is_ok();
            if supported {
                let physical = PipelineKey(pass, key.clone());
                capacity.insert(physical.clone());
                self.reserve(physical);
            } else {
                capacity.reject(key.clone().physical(pass));
                let invalid_color = pass
                    .targets()
                    .1
                    .into_iter()
                    .flatten()
                    .any(|t| t.format.is_depth_stencil_format());
                report.record(
                    if invalid_color {
                        Outcome::Failed
                    } else {
                        Outcome::Unsupported
                    },
                    1,
                );
            }
            supported
        });
        let count = group.passes.len();
        group.passes.retain(|&pass| {
            let hit = self
                .cache(pass)
                .resident(&PipelineKey(pass, key.clone()), frame)
                .is_some();
            if hit {
                self.telemetry.hit(pass, key.digest());
            }
            !hit
        });
        report.record(
            Outcome::Resident { cache_hit: true },
            count - group.passes.len(),
        );
        let (failed, pending) = self.tracked_prewarm_passes(&key, &mut group.passes, frame);
        report.record(Outcome::Failed, failed);
        report.record(Outcome::Pending, pending);
        let remaining = group.passes.len();
        if remaining == 0 {
            return;
        }
        let shader = group.shader.map_or(GroupShader::Stock, GroupShader::Custom);
        let outcome =
            validation_outcome(self.ensure_group(key, shader, group.passes, None, (frame, true)));
        report.record(outcome, remaining);
    }
}

fn validation_outcome<T, E>(result: Poll<Result<T, E>>) -> Outcome {
    match result {
        Poll::Ready(Ok(_)) => Outcome::Resident { cache_hit: false },
        Poll::Ready(Err(_)) => Outcome::Failed,
        Poll::Pending => Outcome::Pending,
    }
}

fn supports_oit(entry: &PsoManifestEntry) -> bool {
    use nara_asset::BlendMode;
    !entry.uses_scene_color
        && entry.custom_shader.is_none()
        && matches!(
            entry.alpha.blend(),
            Some(BlendMode::Straight | BlendMode::Premultiplied)
        )
}

fn expand(
    entry: &PsoManifestEntry,
    target: &PsoPrewarmTarget,
    indirect: bool,
    transmission: bool,
    demand: Option<PsoPrewarmDemand>,
    policy: super::PbrSpecializationPolicy,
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
                        let input = super::MeshPsoDemand {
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
                                        if entry.tier != super::MaterialLayoutTier::UnlitCustom {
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
            let mtoon = entry.tier == super::MaterialLayoutTier::MToon;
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
                        super::OpaqueMrt::COLOR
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

#[cfg(test)]
#[path = "../../../tests/unit/gpu/pipeline/prewarm.rs"]
mod tests;

#[cfg(test)]
mod bindless_tests {
    use super::*;
    use nara_asset::model::MeshTopology;
    use nara_pbr_shader::{MaterialLayoutTier, PsoAlphaMode};

    #[test]
    fn manifest_and_incremental_inventories_only_expand_stock_lean_meshes() {
        let stock = PsoManifestEntry {
            tier: MaterialLayoutTier::FullPbr,
            alpha: PsoAlphaMode::Opaque,
            topology: MeshTopology::TriangleList,
            double_sided: false,
            uses_scene_color: false,
            custom_shader: None,
            shader_digest: None,
            passes: PsoPassMask::MESH | PsoPassMask::DEPTH,
        };
        let target = PsoPrewarmTarget {
            color_formats: vec![wgpu::TextureFormat::Rgba16Float],
            sample_counts: vec![MsaaSamples::Off, MsaaSamples::X4],
        };
        let lean = PsoManifestEntry {
            tier: MaterialLayoutTier::LeanPbr,
            ..stock
        };
        let missing = PsoManifestEntry {
            custom_shader: Some(AssetProductRef::primary(
                "77777777-0000-4000-a000-000000000001".parse().unwrap(),
            )),
            shader_digest: Some([1; 32]),
            double_sided: true,
            ..lean
        };
        let mtoon = PsoManifestEntry {
            tier: MaterialLayoutTier::MToon,
            ..stock
        };
        for supported in [false, true] {
            for (entry, tier2, eligible) in [
                (stock, false, true),
                (lean, false, true),
                (stock, true, false),
                (mtoon, false, false),
                (missing, false, false),
            ] {
                let plan = || {
                    let mut plan = WarmPlan::default();
                    plan.collect(
                        &[entry],
                        &target,
                        |_, _| Err(Outcome::Unsupported),
                        false,
                        Some(target.view().tier2(tier2)),
                    );
                    plan.with_bindless_stock(supported)
                };
                let groups = plan().finish(&mut WarmCapacity::default());
                let mut queue = VecDeque::new();
                let mut capacity = WarmCapacity::default();
                let added = plan().enqueue_into(&mut capacity, &mut queue);
                assert_eq!(added, 4 + 2 * usize::from(supported && eligible));
                assert_eq!(
                    added,
                    groups.values().map(|g| g.passes.len()).sum::<usize>()
                );
                assert_eq!(plan().enqueue_into(&mut capacity, &mut queue), 0);
                for (key, pass) in queue {
                    assert!(groups[&key].passes.contains(&pass));
                    if key.bindless {
                        assert!(matches!(pass, PassPipeline::Mesh(..)));
                        assert_eq!(key.tier, MaterialLayoutTier::LeanPbr);
                    }
                }
            }
        }
    }

    #[test]
    fn bindless_only_splits_passes_with_a_material_group() {
        let stock = MaterialPipelineKey::stock(MaterialLayoutTier::LeanPbr, false, false);
        let bindless = MaterialPipelineKey {
            bindless: true,
            ..stock.clone()
        };
        for alpha in [PsoAlphaMode::Opaque, PsoAlphaMode::Mask] {
            let mesh = MeshPipeline {
                topology: wgpu::PrimitiveTopology::TriangleList,
                alpha,
                dithered: false,
                reflected: false,
                double_sided: false,
                indirect: false,
                stream: Default::default(),
                has_aux: false,
            };
            for pass in [
                PassPipeline::Depth(mesh, MsaaSamples::Off, false),
                PassPipeline::Shadow(mesh),
                PassPipeline::Motion(mesh, MsaaSamples::Off, false),
                PassPipeline::Outline(mesh, MsaaSamples::Off, false),
            ] {
                assert_eq!(
                    stock.clone().physical(pass) != bindless.clone().physical(pass),
                    alpha == PsoAlphaMode::Mask,
                );
            }
        }
    }
}

#[cfg(test)]
mod shadow_prewarm_tests {
    use nara_asset::model::MeshTopology;
    use nara_core::{Affine3A, Mat4, Vec2, Vec3};
    use nara_ecs::World;
    use nara_pbr_shader::{MaterialLayoutTier, PsoAlphaMode};
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderLayerMask, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
        build_image_render_frame_packet,
    };
    use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

    use super::*;
    use crate::{
        DirectionalLight, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d,
        StandardMaterial, geometry,
        gpu::{LodViews, MaterialRequests, batch::ViewDraws},
    };

    #[test]
    fn prewarm_dithered_shadow_demand_covers_runtime_direct_and_indirect_requests() {
        let quad = geometry::quad(Vec2::ONE).unwrap();
        let mut world = World::new();
        let extent = Extent2d::new(32, 32).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let target = RenderTarget::Image(image.image());
        let camera = world
            .spawn((
                crate::Camera {
                    target,
                    ..crate::Camera::pbr_3d()
                },
                Transform::IDENTITY,
            ))
            .id();
        let mut multi = MultiMesh3d::from_mesh(
            std::sync::Arc::clone(&quad),
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::NEG_Z * 5.0),
                ..Default::default()
            }])
            .unwrap(),
        );
        multi.lods = vec![MultiMeshLod3d {
            mesh: std::sync::Arc::clone(&quad).into(),
            min_distance: 8.0,
            max_screen_fraction: None,
        }];
        multi.lod_transition_width = 2.0;
        world.spawn((multi, StandardMaterial::default()));
        world.spawn((
            DirectionalLight {
                shadows_enabled: true,
                ..Default::default()
            },
            Transform::IDENTITY,
        ));
        register_spatial(&mut world);
        let mut schedule = nara_ecs::Schedule::default();
        schedule.add_systems(propagate_spatial);
        schedule.run(&mut world);

        let viewport = ViewportRect::from_extent(extent).unwrap();
        let projection = crate::CameraProjection::Orthographic {
            zoom: 1.0,
            height: 6.0,
            near: 0.1,
            far: 50.0,
        };
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target,
            order: 0,
            viewport,
            mapping: projection
                .view_mapping(Mat4::IDENTITY, viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(nara_core::Color::BLACK),
        });
        let frame = build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
            image,
        )
        .unwrap()
        .unwrap();

        let mut state = crate::gpu::scene::SceneWorld::default();
        let mut target = crate::gpu::scene::CapturedScene::default();
        state.instances.begin_extraction();
        state.capture(&mut target, &world, &frame, false, &LodViews::default());
        let scene = state.view(&target);
        let mut draws = ViewDraws::default();
        draws.prepare(&scene, &frame, None, 0.0);
        let view = draws.view(frame.views()[0].id).unwrap();
        let draw_index = view.opaque()[0].draw;

        let entry = PsoManifestEntry {
            tier: MaterialLayoutTier::LeanPbr,
            alpha: PsoAlphaMode::Opaque,
            topology: MeshTopology::TriangleList,
            double_sided: false,
            uses_scene_color: false,
            custom_shader: None,
            shader_digest: None,
            passes: PsoPassMask::SHADOW | PsoPassMask::DEPTH | PsoPassMask::MESH,
        };
        let prewarm_target = PsoPrewarmTarget {
            color_formats: vec![wgpu::TextureFormat::Rgba16Float],
            sample_counts: vec![MsaaSamples::Off],
        };

        for (shadow_demand, indirect_shadows) in [
            (ShadowDemand::Direct, false),
            (ShadowDemand::Both, false),
            (ShadowDemand::Both, true),
        ] {
            let mut requests = MaterialRequests::default();
            requests.concrete = Some(Default::default());
            requests.indirect_shadows = indirect_shadows;
            requests.add(
                &scene,
                draw_index,
                DrawPass::Shadow,
                (false, false, false),
                indirect_shadows,
            );
            let mut queue = nara_render_core::gpu::PsoPrewarmQueue::default();
            requests
                .concrete
                .unwrap()
                .enqueue(&mut WarmCapacity::default(), &mut queue);
            let runtime_shadows: HashSet<PassPipeline> = queue
                .begin()
                .drain(..)
                .map(|(_, pass)| pass)
                .filter(|pass| matches!(pass, PassPipeline::Shadow(..)))
                .collect();
            assert!(
                !runtime_shadows.is_empty(),
                "runtime shadow request set must be non-empty"
            );
            assert!(
                runtime_shadows
                    .iter()
                    .any(|p| matches!(p, PassPipeline::Shadow(k) if !k.dithered && !k.indirect)),
                "runtime direct shadow fallback must request the non-dithered direct shadow PSO"
            );

            let prewarmed = expand(
                &entry,
                &prewarm_target,
                true,
                false,
                Some(PsoPrewarmDemand {
                    indirect: true,
                    dithered: true,
                    shadows: shadow_demand,
                    ..Default::default()
                }),
                Default::default(),
            );
            for key in &runtime_shadows {
                assert!(
                    prewarmed.contains(key),
                    "prewarm ({shadow_demand:?}, indirect_shadows={indirect_shadows}) missed runtime shadow key"
                );
            }
            assert!(
                prewarmed
                    .iter()
                    .any(|p| matches!(p, PassPipeline::Shadow(k) if k.dithered && !k.indirect)),
                "prewarm ({shadow_demand:?}) must still cover inherently dithered direct shadow casters"
            );
        }
    }
}
