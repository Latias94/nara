use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap, HashSet},
};

use nara_asset::{AssetLoadError, AssetProductRef, NpakEntryKind, RuntimeAssetSource};
use nara_pbr_shader::{PsoAlphaMode, PsoManifest, PsoManifestEntry, Shader3dAsset};
use nara_render_core::gpu::{
    GpuContext, GpuEpoch, PsoPrewarmQueue, RenderPassRegistry, WgpuRenderError,
};

use super::pipeline::{MaterialPipelineKey, PassPipeline, PipelineKey, WarmCapacity};
use super::{
    Gpu3dPass, MsaaSamples, PsoPrewarmDemand, PsoPrewarmOutcome as Outcome, PsoPrewarmReport,
    PsoPrewarmTarget,
};
use super::{gpu_driven::ShadowCullStage, reflectance::SurfaceReplay};

// Keep view combinations intact. Two cameras must not warm each other's outputs.
type ViewDemand = (wgpu::TextureFormat, MsaaSamples, PsoPrewarmDemand);
type WarmedTarget = HashMap<ViewDemand, BTreeSet<PsoManifestEntry>>;

#[derive(Default)]
struct Planned {
    // A coarse key cannot reconstruct which views originally requested a bit.
    requested: WarmedTarget,
    seen: WarmedTarget,
    pending: WarmedTarget,
}

impl Planned {
    fn schedule(
        &mut self,
        policy: super::PbrSpecializationPolicy,
        mut view: ViewDemand,
        row: PsoManifestEntry,
    ) {
        let mut demand = view.2;
        if !demand.wireframe && row.passes.contains(nara_pbr_shader::PsoPassMask::MESH) {
            demand.specialization = policy.resolve(demand.specialization);
        } else {
            demand.specialization = demand
                .specialization
                .with(super::PbrSpecialization::LIGHTING_BITS, false);
        }
        view.2 = demand.for_row(&row);
        if self.seen.entry(view).or_default().insert(row) {
            self.pending.entry(view).or_default().insert(row);
        }
    }
}

// Both automatic tiers can share a cooked stock row. The actual draw selects
// its tier, while custom shaders retain the layout identified by their digest.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct WarmMaterial {
    pub(super) shader: Option<[u8; 32]>,
    pub(super) alpha: PsoAlphaMode,
    pub(super) topology: wgpu::PrimitiveTopology,
    pub(super) double_sided: bool,
    pub(super) scene_color: bool,
}

impl From<PsoManifestEntry> for WarmMaterial {
    fn from(row: PsoManifestEntry) -> Self {
        Self {
            shader: row.custom_shader.and(row.shader_digest),
            alpha: row.alpha,
            topology: nara_render_core::gpu::mesh_asset::primitive_topology(row.topology),
            double_sided: row.double_sided,
            scene_color: row.uses_scene_color,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Auxiliary {
    Driven(usize),
    ShadowCull(ShadowCullStage),
    OitComposite(wgpu::TextureFormat, u32),
    SurfaceResolve(SurfaceReplay),
    SsrDelta,
    Gtao(usize),
    Motion(super::motion::Fullscreen),
    DepthResolve,
    DepthClear,
    OutlineClear,
    Color(wgpu::TextureFormat, u32, Option<bool>),
    FeatureSurface(bool, bool),
    MrtClear(wgpu::TextureFormat, super::pipeline::OpaqueMrt),
    Normal,
    Exposure(usize),
    Scalar,
}

impl super::pipeline::ViewPrewarm {
    pub(super) fn steps(
        &self,
        format: wgpu::TextureFormat,
        samples: MsaaSamples,
        mut emit: impl FnMut(Auxiliary),
    ) {
        if self.shadow_cull {
            for stage in ShadowCullStage::ALL {
                emit(Auxiliary::ShadowCull(stage));
            }
        }
        if self.oit {
            emit(Auxiliary::OitComposite(format, samples.count()));
        }
        if self.surface_resolve && samples == MsaaSamples::X4 {
            for output in [SurfaceReplay::Reflectance, SurfaceReplay::Normals] {
                emit(Auxiliary::SurfaceResolve(output));
            }
        }
    }
}

enum PrewarmKey3d {
    Auxiliary(Auxiliary),
    Mesh(MaterialPipelineKey, PassPipeline),
    Effect(crate::EffectPsoRecipeKey3d),
}
impl From<(MaterialPipelineKey, PassPipeline)> for PrewarmKey3d {
    fn from((key, pass): (MaterialPipelineKey, PassPipeline)) -> Self {
        Self::Mesh(key, pass)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Priority {
    StartupCritical,
    BackgroundLazy,
    DrawRequired,
}

#[derive(Default)]
struct Lane {
    target: RefCell<Planned>,
    capacity: WarmCapacity,
    queue: PsoPrewarmQueue<PrewarmKey3d>,
    recipes: RefCell<Vec<crate::EffectPsoRecipeKey3d>>,
    scratch: RefCell<Vec<crate::EffectPsoRecipeKey3d>>,
    auxiliary: RefCell<Vec<Auxiliary>>,
    scheduled_auxiliary: HashSet<Auxiliary>,
    scheduled: HashSet<crate::EffectPsoRecipeKey3d>,
    report: PsoPrewarmReport,
}

impl Lane {
    fn plan_step(&self, key: Auxiliary) {
        let mut keys = self.auxiliary.borrow_mut();
        if !keys.contains(&key) {
            keys.push(key);
        }
    }

    fn recover(&mut self) -> usize {
        let mut recovered = std::collections::VecDeque::new();
        self.capacity.recover(&mut recovered);
        let count = recovered.len();
        if count != 0 {
            self.queue
                .begin()
                .extend(recovered.into_iter().map(PrewarmKey3d::from));
        }
        count
    }

    fn reset_epoch(&mut self) {
        self.capacity = Default::default();
        self.queue = Default::default();
        self.scheduled.clear();
        self.scheduled_auxiliary.clear();
        self.report = Default::default();
        let target = self.target.get_mut();
        target.pending.clone_from(&target.seen);
    }
}

#[derive(Default)]
pub(super) struct StartupPrewarm {
    policy: super::PbrSpecializationPolicy,
    pub(super) manifest: PsoManifest,
    inventory: HashMap<WarmMaterial, Vec<PsoManifestEntry>>,
    source: Option<RuntimeAssetSource>,
    unresolved: HashSet<(AssetProductRef, [u8; 32])>,
    failed: HashSet<(AssetProductRef, [u8; 32])>,
    shaders: HashMap<[u8; 32], Shader3dAsset>,
    critical: Lane,
    background: Lane,
    pub(super) submitted: bool,
    epoch: Option<GpuEpoch>,

    #[cfg(test)]
    pub(super) runs: usize,
    #[cfg(test)]
    pub(super) rows_processed: usize,
}

impl StartupPrewarm {
    pub(super) fn pinned_shaders(
        &self,
    ) -> impl Iterator<Item = ([u8; 32], Option<&nara_pbr_shader::Material3dResourceLayout>)> {
        // Extracted shader aliases accumulate across frames. Only the manifest and
        // outstanding work in either lane need their GPU modules kept alive.
        let inventory = self
            .inventory
            .keys()
            .filter(|_| !self.submitted)
            .filter_map(|row| row.shader);
        let pending = [&self.critical, &self.background]
            .into_iter()
            .flat_map(|lane| {
                lane.queue.pending().filter_map(|item| match item {
                    PrewarmKey3d::Mesh(key, _) => key.digest(),
                    PrewarmKey3d::Effect(_) | PrewarmKey3d::Auxiliary(_) => None,
                })
            });
        inventory.chain(pending).map(|digest| {
            let layout = self
                .shaders
                .get(&digest)
                .map(|asset| asset.compiled().resource_layout());
            (digest, layout)
        })
    }

    pub(super) fn set_policy(&mut self, policy: super::PbrSpecializationPolicy) {
        self.policy = policy;
        self.invalidate_epoch();
        for lane in [&mut self.critical, &mut self.background] {
            let requested = std::mem::take(&mut lane.target.get_mut().requested);
            // Lighting policy only changes mesh specializations.
            let auxiliary = std::mem::take(&mut lane.auxiliary);
            *lane = Lane {
                auxiliary,
                ..Default::default()
            };
            let planned = lane.target.get_mut();
            for (&view, rows) in &requested {
                for &row in rows {
                    planned.schedule(policy, view, row);
                }
            }
            planned.requested = requested;
        }
    }

    pub(super) fn invalidate_epoch(&mut self) {
        self.epoch = None;
        self.submitted = false;
        // Reports are observable before the next scheduler slice replays the demands.
        self.critical.report = Default::default();
        self.background.report = Default::default();
    }

    pub(super) fn plan(
        &self,
        format: wgpu::TextureFormat,
        samples: MsaaSamples,
        demand: PsoPrewarmDemand,
        material: WarmMaterial,
    ) {
        self.plan_for(&self.critical, format, samples, demand, material);
    }

    fn plan_for(
        &self,
        lane: &Lane,
        format: wgpu::TextureFormat,
        samples: MsaaSamples,
        demand: PsoPrewarmDemand,
        material: WarmMaterial,
    ) {
        if let Some(rows) = self.inventory.get(&material) {
            let view = (format, samples, demand);
            let mut planned = lane.target.borrow_mut();
            for &row in rows {
                if planned.requested.entry(view).or_default().insert(row) {
                    planned.schedule(self.policy, view, row);
                    let plan = super::pipeline::ViewPrewarm::for_manifest(&[row], Some(demand));
                    plan.steps(format, samples, |step| lane.plan_step(step));
                }
            }
        }
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn shader_counts(&self) -> (usize, usize) {
        (self.shaders.len(), self.unresolved.len())
    }

    #[cfg(all(test, feature = "shader-reflect", not(target_family = "wasm")))]
    pub(super) fn stock_mesh_count(&self) -> usize {
        self.critical
            .capacity
            .resident
            .keys()
            .filter(|key| key.1.digest().is_none() && matches!(key.0, PassPipeline::Mesh(..)))
            .count()
    }

    fn resolve_resident(&mut self) {
        let mut changed = HashSet::new();
        self.resolve_products(&mut changed);
        self.replan(&changed);
    }

    fn resolve_products(&mut self, changed: &mut HashSet<[u8; 32]>) {
        let Some(source) = &self.source else { return };
        let backend = source.backend();
        self.unresolved.retain(|&(reference, digest)| {
            if self.shaders.contains_key(&digest) {
                return false;
            }
            let shader = match backend.read_resident(reference, Some(NpakEntryKind::Shader3d)) {
                Ok(payload) => Shader3dAsset::from_cooked(&payload.bytes).ok(),
                Err(AssetLoadError::NotResident { .. }) => return true,
                Err(_) => None,
            };
            if let Some(shader) = shader.filter(|s| s.compiled().digest() == digest) {
                self.shaders.insert(digest, shader);
            } else {
                self.failed.insert((reference, digest));
            }
            changed.insert(digest);
            false
        });
    }

    fn replan(&mut self, changed: &HashSet<[u8; 32]>) {
        if changed.is_empty() {
            return;
        }
        self.unresolved
            .retain(|(_, digest)| !self.shaders.contains_key(digest));
        // One verified product can supply all aliases, including rows from earlier views.
        for lane in [&mut self.critical, &mut self.background] {
            let target = lane.target.get_mut();
            for (&view, rows) in &target.seen {
                for &row in rows {
                    if row.custom_shader.is_some()
                        && row.shader_digest.is_some_and(|id| changed.contains(&id))
                    {
                        target.pending.entry(view).or_default().insert(row);
                    }
                }
            }
        }
    }
}

impl Gpu3dPass {
    /// Queues stock pipelines for each GPU epoch. Also queues custom
    /// pipelines as their validated shaders become resident.
    pub fn set_pso_manifest(&mut self, manifest: PsoManifest, source: &RuntimeAssetSource) {
        self.install_pso_manifest(manifest, Some(source.clone()), HashMap::new());
    }

    /// Queues a manifest backed by already-validated custom shaders without re-encoding or
    /// re-validating them through a [`RuntimeAssetSource`].
    pub fn set_pso_manifest_with_shaders(
        &mut self,
        manifest: PsoManifest,
        shaders: impl IntoIterator<Item = (AssetProductRef, Shader3dAsset)>,
    ) {
        self.install_pso_manifest(manifest, None, shaders.into_iter().collect());
    }

    fn install_pso_manifest(
        &mut self,
        manifest: PsoManifest,
        source: Option<RuntimeAssetSource>,
        preloaded: HashMap<AssetProductRef, Shader3dAsset>,
    ) {
        self.clear_prewarming();
        let mut warm = StartupPrewarm {
            policy: self.specialization_policy,
            manifest: manifest.clone(),
            source,
            ..Default::default()
        };
        for &row in manifest.entries() {
            if let (Some(reference), Some(digest)) = (row.custom_shader, row.shader_digest) {
                match preloaded.get(&reference) {
                    Some(shader) if shader.compiled().digest() == digest => {
                        warm.shaders.insert(digest, shader.clone());
                    }
                    Some(_) => {
                        warm.failed.insert((reference, digest));
                    }
                    None if warm.source.is_some() => {
                        warm.unresolved.insert((reference, digest));
                    }
                    None => {}
                }
            }
            warm.inventory.entry(row.into()).or_default().push(row);
        }
        self.startup_prewarm = Some(warm);
    }

    /// Latest inventory for the active GPU epoch, including keys awaiting validation.
    pub fn startup_prewarm_report(&self) -> Option<PsoPrewarmReport> {
        self.startup_prewarm
            .as_ref()
            .map(|warm| warm.critical.report)
    }

    pub(super) fn starting_pso(&self) -> bool {
        self.startup_prewarm
            .as_ref()
            .is_some_and(|warm| !warm.submitted)
    }

    // Resource preparation needs the recording context. Never expose an unvalidated
    // startup stock handle when this is the first point at which fallback is known.
    pub(super) fn prepare_fallbacks(
        &mut self,
        gpu: &GpuContext,
        keys: HashSet<PipelineKey>,
    ) -> Result<(), WgpuRenderError> {
        let frame = self.frame;
        if !self.starting_pso() {
            let pipelines = &mut self.device_data(gpu)?.pipelines;
            pipelines.reserve_keys(&keys);
            for key in keys {
                pipelines.prewarm_one(key.1, None, key.0, frame, false);
            }
            return Ok(());
        }
        let lane = &mut self
            .startup_prewarm
            .as_mut()
            .expect("startup inventory")
            .critical;
        for key in &keys {
            if lane.capacity.insert(key.clone()) {
                lane.queue
                    .begin()
                    .push_back(PrewarmKey3d::Mesh(key.1.clone(), key.0));
            }
        }
        // WebGPU scopes resolve asynchronously. Resume on the next host slice, before
        // surface acquisition. GpuBoundaryBusy aborts the entire submission, including RTTs.
        #[cfg(target_family = "wasm")]
        if !lane.queue.is_idle() {
            return Err(WgpuRenderError::GpuBoundaryBusy);
        }
        self.step_startup_prewarm(gpu, None)?;
        let pipelines = &mut self.device_data(gpu)?.pipelines;
        for key in keys {
            if let Some(error) = pipelines.failed_singleton(&key) {
                return Err(error);
            }
            if !pipelines.is_resident(&key, frame) {
                return Err(WgpuRenderError::GpuBoundaryBusy);
            }
        }
        Ok(())
    }

    pub(super) fn prewarm_incremental(&mut self, gpu: &GpuContext) -> Result<(), WgpuRenderError> {
        self.advance_prewarm(
            gpu,
            if self.starting_pso() {
                Priority::StartupCritical
            } else {
                Priority::DrawRequired
            },
            None,
        )
        .map(|_| ())
    }

    /// Declare a specific first-frame product before its shader is resident. Graph capture
    /// independently contributes the drawable passes, including any replay requirements.
    pub fn queue_startup_pso_material(
        &self,
        format: wgpu::TextureFormat,
        samples: MsaaSamples,
        demand: PsoPrewarmDemand,
        entry: PsoManifestEntry,
    ) {
        if let Some(warm) = &self.startup_prewarm {
            warm.plan(format, samples, demand, entry.into());
        }
    }

    // Keep graph order while deduplicating physical attachment variants across cameras.
    pub(super) fn plan_step(&self, key: Auxiliary) {
        if let Some(warm) = &self.startup_prewarm {
            warm.critical.plan_step(key);
        }
    }

    pub(super) fn plan_auxiliary(
        &self,
        batches: &super::batch::ViewBatches,
        gtao: bool,
        history: bool,
    ) {
        if (batches.shadows.cascades.is_some() || batches.shadows.local.is_some())
            && self.driven.shadow_limits().is_some()
        {
            for stage in ShadowCullStage::ALL {
                self.plan_step(Auxiliary::ShadowCull(stage));
            }
        }
        if batches.indirect_arguments != 0 {
            for index in 0..7 {
                self.plan_step(Auxiliary::Driven(index));
            }
        }
        if gtao {
            self.plan_step(Auxiliary::Gtao(0));
            self.plan_step(Auxiliary::Gtao(1));
        }
        if history {
            self.plan_step(Auxiliary::Gtao(2));
        }
        if batches.has_pbr {
            self.plan_step(Auxiliary::Scalar);
        }
    }

    pub(super) fn plan_effects(
        &self,
        format: wgpu::TextureFormat,
        samples: MsaaSamples,
        background: bool,
    ) {
        let Some(warm) = &self.startup_prewarm else {
            return;
        };
        let view = crate::EffectPsoView3d {
            color_format: format,
            depth_format: Some(wgpu::TextureFormat::Depth32Float),
            sample_count: samples.count(),
        };
        let lane = if background {
            &warm.background
        } else {
            &warm.critical
        };
        let mut recipes = lane.scratch.borrow_mut();
        if let Some(owner) = &self.effects {
            owner.collect_pso_recipes(&view, &mut recipes);
        }
        for feature in self
            .pre_visibility
            .iter()
            .chain(self.features.iter().flatten())
        {
            feature.collect_pso_recipes(&view, &mut recipes);
        }
        let mut requested = lane.recipes.borrow_mut();
        for recipe in recipes.drain(..) {
            if !requested.contains(&recipe) {
                requested.push(recipe);
            }
        }
    }

    /// Declare an unconsumed future view. Only explicit background slices dispatch this work.
    pub fn queue_background_pso_view(
        &self,
        format: wgpu::TextureFormat,
        samples: MsaaSamples,
        demand: PsoPrewarmDemand,
    ) {
        self.plan_effects(format, samples, true);
        if let Some(warm) = &self.startup_prewarm {
            for &material in warm.inventory.keys() {
                warm.plan_for(&warm.background, format, samples, demand, material);
            }
        }
    }

    /// Called outside recording by hosts with spare time. Background stock still uses validation.
    pub fn step_background_prewarm(
        &mut self,
        gpu: &GpuContext,
        budget: usize,
    ) -> Result<Option<PsoPrewarmReport>, WgpuRenderError> {
        self.advance_prewarm(gpu, Priority::BackgroundLazy, Some(budget))
    }

    pub(super) fn step_startup_prewarm(
        &mut self,
        gpu: &GpuContext,
        budget: Option<usize>,
    ) -> Result<Option<PsoPrewarmReport>, WgpuRenderError> {
        self.advance_prewarm(gpu, Priority::StartupCritical, budget)
    }

    fn advance_prewarm(
        &mut self,
        gpu: &GpuContext,
        priority: Priority,
        budget: Option<usize>,
    ) -> Result<Option<PsoPrewarmReport>, WgpuRenderError> {
        if self.startup_prewarm.is_none() {
            self.reset_device_epoch(gpu);
            return Ok(None);
        }
        if gpu.is_lost() {
            return Err(WgpuRenderError::DeviceLost);
        }

        self.device_data(gpu)?;
        self.driven.prepare_device(gpu);
        let prewarm = self
            .startup_prewarm
            .as_mut()
            .expect("startup prewarm configured");
        if prewarm.epoch != Some(gpu.epoch()) {
            prewarm.epoch = Some(gpu.epoch());
            prewarm.critical.reset_epoch();
            prewarm.background.reset_epoch();
            prewarm.submitted = false;
        }
        // An extracted product is also a verified alias for matching cooked rows. Keep
        // only compiled shader data, never its instance resources, across scheduler slices.
        let mut changed = HashSet::new();
        for requests in self.target_captures.concrete() {
            for (digest, material) in requests.shaders.drain() {
                if let std::collections::hash_map::Entry::Vacant(slot) =
                    prewarm.shaders.entry(digest)
                    && material.shader().digest() == digest
                {
                    slot.insert(Shader3dAsset::from_compiled(material.shader().clone()));
                    changed.insert(digest);
                }
            }
        }
        prewarm.replan(&changed);
        prewarm.resolve_resident();
        // PipelineValidation owns the same-frame guard and clears it on explicit wake.
        if let Some(device) = self.gpu.as_mut() {
            device.pipelines.poll_groups(self.frame);
        }
        let background = priority == Priority::BackgroundLazy;
        let lane = if background {
            &mut prewarm.background
        } else {
            &mut prewarm.critical
        };
        if !background {
            if let Some(device) = &mut self.gpu {
                device
                    .pipelines
                    .probe_demands(self.target_captures.probe_demands());
            }
            for requests in self.target_captures.concrete() {
                requests.enqueue_for(
                    self.gpu.as_ref().map(|gpu| &gpu.pipelines),
                    &mut lane.capacity,
                    &mut lane.queue,
                );
            }
        }
        if let Some(device) = self.gpu.as_mut()
            && (!prewarm.submitted || priority != Priority::DrawRequired)
        {
            lane.capacity.resident.retain(|key, &mut hit| {
                if device.pipelines.is_resident(key, self.frame) {
                    return true;
                }
                lane.queue
                    .requeue_resident(PrewarmKey3d::Mesh(key.1.clone(), key.0), hit);
                false
            });
        }
        for &key in lane.auxiliary.get_mut().iter() {
            if (key != Auxiliary::Scalar || gpu.capabilities().supports_compute_storage_textures())
                && (!matches!(key, Auxiliary::ShadowCull(_))
                    || self.driven.shadow_limits().is_some())
                && lane.scheduled_auxiliary.insert(key)
            {
                lane.queue.begin().push_back(PrewarmKey3d::Auxiliary(key));
            }
        }
        for &recipe in lane.recipes.get_mut().iter() {
            if lane.scheduled.insert(recipe) {
                lane.queue.begin().push_back(PrewarmKey3d::Effect(recipe));
            }
        }
        if lane.target.get_mut().pending.is_empty() && lane.queue.is_idle() && lane.recover() == 0 {
            return Ok(None);
        }

        let mut prewarm = self
            .startup_prewarm
            .take()
            .expect("startup prewarm configured");
        let frame = self.frame;
        let result = (|| {
            let lane = if background {
                &mut prewarm.background
            } else {
                &mut prewarm.critical
            };
            let target = lane.target.get_mut();
            if !target.pending.is_empty() {
                #[cfg(test)]
                {
                    prewarm.runs += 1;
                }
                let mut queue = std::collections::VecDeque::new();
                let mut plan = super::pipeline::WarmPlan::new(self.specialization_policy);
                for (&view, rows) in &target.pending {
                    let (format, samples, demand) = view;
                    let prewarm_target = PsoPrewarmTarget {
                        color_formats: vec![format],
                        sample_counts: vec![samples],
                    };
                    let entries: Vec<_> = rows.iter().copied().collect();
                    #[cfg(test)]
                    {
                        prewarm.rows_processed += entries.len();
                    }
                    let indirect = self.driven.supports_indirect();
                    plan.collect(
                        &entries,
                        &prewarm_target,
                        |reference, digest| {
                            prewarm.shaders.get(&digest).ok_or_else(|| {
                                if prewarm.failed.contains(&(reference, digest)) {
                                    Outcome::Failed
                                } else if prewarm.unresolved.contains(&(reference, digest)) {
                                    Outcome::WaitingAssets
                                } else {
                                    Outcome::Unsupported
                                }
                            })
                        },
                        indirect,
                        Some(demand),
                    );
                }
                self.device_data(gpu)?.pipelines.enqueue_prewarm(
                    plan,
                    &mut lane.capacity,
                    &mut queue,
                );
                lane.queue
                    .begin()
                    .extend(queue.into_iter().map(PrewarmKey3d::from));
                target.pending.clear();
            }
            let device = self.gpu.as_mut().expect("prewarm initialized");
            let pipelines = &mut device.pipelines;
            lane.recover();
            pipelines.ensure_prewarm_capacity(&lane.capacity);
            let mut report = lane.queue.step_retryable(budget, |item, allow_dispatch| {
                let (key, pass) = match item {
                    PrewarmKey3d::Mesh(key, pass) => (key, pass),
                    PrewarmKey3d::Auxiliary(key) => {
                        // Internal synchronous pipelines never enter the validation list.
                        if !allow_dispatch {
                            return Some(Outcome::Failed);
                        }
                        let cache = device.pipeline_cache.as_ref().or(gpu.pipeline_cache());
                        let start = nara_app::profiling::TraceInstant::now();
                        let d = gpu.device();
                        let (name, cache_hit) = match *key {
                            Auxiliary::Driven(i) => {
                                ("gpu_driven", self.driven.prewarm_variant(d, cache, i))
                            }
                            Auxiliary::ShadowCull(stage) => (
                                "shadow_cull",
                                self.driven.prewarm_shadow_cull(d, cache, stage),
                            ),
                            Auxiliary::OitComposite(format, samples) => (
                                "oit_composite",
                                device.oit.prewarm(d, cache, format, samples),
                            ),
                            Auxiliary::SsrDelta => {
                                ("ssr_delta", pipelines.ssr_delta_pipelines(d, cache).1)
                            }
                            Auxiliary::SurfaceResolve(output) => (
                                "surface_resolve",
                                output
                                    .resolve_pipeline(&mut device.surface_replay_resolve, d, cache)
                                    .1,
                            ),
                            Auxiliary::Gtao(i) => (
                                "gtao",
                                device
                                    .gtao
                                    .get_or_insert_with(|| super::GtaoPipelines::new(d, cache))
                                    .prewarm(d, i),
                            ),
                            Auxiliary::Motion(mode) => (
                                "motion_surface",
                                device.motion.prewarm_surface(d, cache, mode),
                            ),
                            Auxiliary::Normal => ("normal", device.normal.prewarm(d, cache)),
                            Auxiliary::Exposure(index) => (
                                "auto_exposure",
                                device
                                    .auto_exposure
                                    .get_or_insert_with(|| {
                                        super::auto_exposure::Exposure::new(d, cache)
                                    })
                                    .prewarm(d, index),
                            ),
                            Auxiliary::FeatureSurface(normal, velocity) => {
                                match device.normal.prewarm_feature(d, cache, normal, velocity) {
                                    Ok((_, hit)) => ("feature_surface", hit),
                                    Err(_) => return Some(Outcome::Unsupported),
                                }
                            }
                            Auxiliary::MrtClear(format, mrt) => {
                                match pipelines.mrt_clear_pipeline(format, mrt, frame) {
                                    Ok((_, hit)) => ("mrt_clear", hit),
                                    Err(_) => return Some(Outcome::Failed),
                                }
                            }
                            Auxiliary::Color(format, samples, clear) => match device
                                .msaa
                                .get_or_insert_with(|| super::MsaaPipelines::new(d, cache))
                                .prewarm_color(format, samples, clear, frame)
                            {
                                Ok(hit) => ("msaa_color", hit),
                                Err(_) => return Some(Outcome::Failed),
                            },
                            Auxiliary::DepthResolve
                            | Auxiliary::DepthClear
                            | Auxiliary::OutlineClear => {
                                let msaa = device
                                    .msaa
                                    .get_or_insert_with(|| super::MsaaPipelines::new(d, cache));
                                match *key {
                                    Auxiliary::DepthResolve => {
                                        ("depth_resolve", msaa.prewarm_depth(d))
                                    }
                                    Auxiliary::DepthClear => {
                                        ("depth_clear", msaa.prewarm_depth_clear(d))
                                    }
                                    _ => ("outline_clear", msaa.prewarm_outline_clear(d)),
                                }
                            }
                            Auxiliary::Scalar => (
                                "scalar_packer",
                                device.images.prewarm_scalar_packer(d, cache),
                            ),
                        };
                        let outcome = Outcome::Resident { cache_hit };
                        pipelines.effect_outcome(name, true, outcome, start.elapsed().as_nanos());
                        return Some(outcome);
                    }
                    PrewarmKey3d::Effect(recipe) => {
                        let ctx = crate::EffectPsoContext3d {
                            per_sample_shading: gpu
                                .adapter()
                                .get_downlevel_capabilities()
                                .flags
                                .contains(wgpu::DownlevelFlags::MULTISAMPLED_SHADING),
                            device: gpu.device(),
                            scene_lighting_layout: Some(
                                pipelines.view_layout(super::pipeline::PbrViewLayoutKey::LIT),
                            ),
                            pipeline_cache: device.pipeline_cache.as_ref().or(gpu.pipeline_cache()),
                            allow_dispatch,
                        };
                        let start = nara_app::profiling::TraceInstant::now();
                        let mut outcome =
                            self.effects.as_mut().map_or(Outcome::Unsupported, |owner| {
                                owner.prewarm_pso(&ctx, recipe)
                            });
                        for feature in self
                            .pre_visibility
                            .iter_mut()
                            .chain(self.features.iter_mut().flatten())
                        {
                            if outcome != Outcome::Unsupported {
                                break;
                            }
                            outcome = feature.prewarm_pso(&ctx, recipe);
                        }
                        pipelines.effect_outcome(
                            recipe.owner.0,
                            allow_dispatch,
                            outcome,
                            start.elapsed().as_nanos(),
                        );
                        return Some(outcome);
                    }
                };
                let physical = PipelineKey(*pass, key.clone());
                if !allow_dispatch {
                    if pipelines.is_resident(&physical, frame) {
                        lane.capacity.resident.insert(physical, false);
                        return Some(Outcome::Resident { cache_hit: false });
                    }
                    if !pipelines.prewarm_pending(&physical, frame) {
                        lane.capacity.reject(physical);
                        return Some(Outcome::Failed);
                    }
                    return Some(Outcome::Pending);
                }
                let shader = key
                    .digest()
                    .and_then(|id| prewarm.shaders.get(&id).map(Shader3dAsset::compiled))
                    .filter(|shader| key.matches_custom(shader));
                let result = pipelines.prewarm_one(
                    key.clone(),
                    shader,
                    *pass,
                    frame,
                    priority != Priority::DrawRequired,
                );
                match result {
                    Outcome::Failed | Outcome::Unsupported => lane.capacity.reject(physical),
                    // No tracked validation means the worker queue was full.
                    Outcome::Pending if !pipelines.prewarm_pending(&physical, frame) => {
                        return None;
                    }
                    Outcome::Pending | Outcome::WaitingAssets => {}
                    Outcome::Resident { cache_hit } => {
                        lane.capacity.resident.insert(physical, cache_hit);
                    }
                }
                Some(result)
            });
            report.enqueue(lane.recover());
            lane.capacity.add_unavailable(&mut report);
            if background {
                report.blocking = 0;
            }
            lane.report = report;
            Ok((priority != Priority::DrawRequired
                && (report.blocking > 0 || report.settled > 0 || background))
                .then_some(report))
        })();
        self.startup_prewarm = Some(prewarm);
        result
    }
}

/// Installs an optional prewarm inventory after the application's 3D render plugin is added.
pub fn configure_pso_prewarm(
    world: &mut nara_ecs::World,
    manifest: Option<PsoManifest>,
    source: &RuntimeAssetSource,
) -> Result<(), WgpuRenderError> {
    let pass = world
        .get_non_send_mut::<RenderPassRegistry>()
        .and_then(|passes| {
            passes
                .into_inner()
                .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        });
    if let Some(pass) = pass {
        if manifest.is_some()
            || pass.effects.is_some()
            || !pass.pre_visibility.is_empty()
            || pass.features.iter().any(|stage| !stage.is_empty())
        {
            pass.set_pso_manifest(manifest.unwrap_or_default(), source);
        }
    } else if manifest.is_some() {
        return Err(WgpuRenderError::InvalidTarget(
            "3D startup prewarm requires the registered 3D pass",
        ));
    }
    Ok(())
}

#[cfg(any(unix, windows))]
mod native {
    use std::{
        fs::File,
        io::{self, Read},
        path::Path,
    };

    use nara_pbr_shader::{MAX_PSO_MANIFEST_COOKED_BYTES, PSO_MANIFEST_COOKED};

    use super::PsoManifest;

    /// Loads the optional cooked pipeline inventory beside a native archive.
    pub fn read_pso_manifest(directory: &Path) -> io::Result<Option<PsoManifest>> {
        let file = match File::open(directory.join(PSO_MANIFEST_COOKED)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(MAX_PSO_MANIFEST_COOKED_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        PsoManifest::from_cooked(&bytes)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

#[cfg(any(unix, windows))]
pub use native::read_pso_manifest;

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/material_shader_delivery.rs"]
mod tests;
