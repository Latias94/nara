use crate::gpu::{GpuResult, Required};
use std::{
    collections::{
        HashMap, HashSet,
        hash_map::{DefaultHasher, Entry},
    },
    hash::{Hash, Hasher},
    sync::Arc,
    task::Poll,
};

use crate::gpu::instances::MaterialId;
use nara_ecs::{Entity, World};
#[cfg(feature = "shader-reflect")]
use nara_pbr_shader::Material3dBindingKind;
#[cfg(not(feature = "shader-reflect"))]
use nara_pbr_shader::ShaderCompileError;
use nara_render_core::gpu::RenderPassContext;
#[cfg(not(target_family = "wasm"))]
use nara_render_core::gpu::validate_custom_pipeline;

use crate::ShaderMaterial3d;

#[cfg(not(target_family = "wasm"))]
use super::create_custom_layout;
#[cfg(feature = "shader-reflect")]
use super::custom_entry;
use super::{
    CompiledMaterial3d, CustomPipelineKey, MaterialLayoutTier, MaterialPipelineKey, PassPipeline,
    PbrViewLayoutKey, PipelineKey, Pipelines, PreparedPipeline, ReplayShaders, WgpuRenderError,
    compiler::PipelineCompiler,
    promotion::{Promotion, ValidationState, resource_readiness},
    requests::{MaterialRequest, MaterialRequests},
};
use crate::gpu::{
    custom_bindings::{PreparedResourceKey, PreparedResources},
    material::ImageBindings,
    motion::MotionMaterial,
};

#[derive(Clone, PartialEq, Eq, Hash)]
pub(in crate::gpu) enum FrameMaterial {
    Stock,
    Fallback(MaterialLayoutTier),
    Custom(u64),
    Parameters(MaterialId),
}

impl FrameMaterial {
    pub(in crate::gpu) fn requested(entity: &MaterialId, material: &ShaderMaterial3d) -> Self {
        // Parameter bindings include the entity's current and previous motion values.
        if material.resource_layout().uniform_size().is_some() {
            Self::Parameters(entity.clone())
        } else {
            Self::Custom(material.material_gen())
        }
    }
}
/// The same material can require different pipelines for different targets.
#[derive(Clone, Default)]
pub(in crate::gpu) struct MaterialSelection(HashMap<MaterialId, ValidatedMaterial>);

#[derive(Clone)]
struct ValidatedMaterial {
    material: ShaderMaterial3d,
    resources: Arc<PreparedResources>,
    pipelines: Arc<PipelineGroup>,
}

#[derive(Default)]
pub(super) struct MaterialState {
    uses_tier2: bool,
    promotion: Promotion<ValidatedMaterial>,
    waiting_resources: bool,
    resource_error: Option<((u64, bool), WgpuRenderError)>,
}

/// The owning `Pipelines` belongs to exactly one `GpuEpoch`.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct GroupKey {
    material: MaterialPipelineKey,
    passes: PassSet,
}

#[derive(Clone, PartialEq, Eq)]
struct PassSet(HashSet<PassPipeline>);

impl Hash for PassSet {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Required passes are a set, independent of the order in which views request them.
        self.0.len().hash(state);
        self.0
            .iter()
            .fold(0, |set, pass| {
                let mut hasher = DefaultHasher::new();
                pass.hash(&mut hasher);
                set ^ hasher.finish()
            })
            .hash(state);
    }
}

pub(super) struct TrackedGroup {
    batch: super::telemetry::Batch,
    validation: ValidationState<Arc<PipelineGroup>>,
    #[cfg(not(target_family = "wasm"))]
    native_replacement: bool,
    used: u64,
    prewarm: bool,
    draw_requested: bool,
}

pub(super) struct PipelineGroup {
    material: MaterialPipelineKey,
    passes: HashMap<PassPipeline, PreparedPipeline>,
}

impl PassPipeline {
    fn speculative(self) -> bool {
        self.mesh()
            .is_some_and(|mesh| mesh.stream != super::VertexStream::Rest)
    }
}

impl PipelineGroup {
    fn covers(
        &self,
        shader: &CompiledMaterial3d,
        passes: &HashSet<PassPipeline>,
        live: bool,
        pipelines: &Pipelines,
    ) -> bool {
        self.material == MaterialPipelineKey::custom(shader)
            && passes.iter().all(|pass| {
                if !pass.uses_hooks(shader) {
                    return true;
                }
                let pass = pass.for_tier(self.material.tier);
                if !self.passes.contains_key(&pass)
                    && pass.speculative()
                    && pipelines.check(pass, &self.material, Some(shader)).is_err()
                {
                    return true;
                }
                if live {
                    pass.mrt_variants().all(|variant| {
                        self.passes.contains_key(&variant)
                            || variant != pass
                                && pipelines
                                    .check(variant, &self.material, Some(shader))
                                    .is_err()
                    })
                } else {
                    self.passes.contains_key(&pass)
                }
            })
    }
}

impl MaterialPipelineKey {
    pub(super) fn physical(mut self, pass: PassPipeline) -> PipelineKey {
        self.bindless &= pass.uses_material_group();
        if self.tier == MaterialLayoutTier::LeanPbr
            && !self.transmission
            && !matches!(pass, PassPipeline::Sky(..))
        {
            self.fallback = false;
        }
        PipelineKey(pass.for_tier(self.tier), self)
    }

    // Hookless passes and pending materials use the same stock pipeline as prewarming.
    pub(super) fn stock(tier: MaterialLayoutTier, custom: bool, tier2: bool) -> Self {
        let lean = tier == MaterialLayoutTier::FullPbr && !tier2;
        Self {
            tier: if lean {
                MaterialLayoutTier::LeanPbr
            } else {
                tier
            },
            custom: None,
            bindless: false,
            fallback: custom && !lean && tier != MaterialLayoutTier::LeanPbr,
            transmission: false,
        }
    }

    pub(super) fn custom(shader: &CompiledMaterial3d) -> Self {
        Self {
            tier: shader.options().tier,
            bindless: false,
            custom: Some(CustomPipelineKey {
                digest: shader.digest(),
                layout: shader.resource_layout().clone(),
            }),
            fallback: false,
            transmission: false,
        }
    }

    pub(in crate::gpu) fn digest(&self) -> Option<[u8; 32]> {
        self.custom.as_ref().map(|key| key.digest)
    }

    pub(in crate::gpu) fn matches_custom(&self, shader: &CompiledMaterial3d) -> bool {
        self.custom.as_ref().is_some_and(|key| {
            key.digest == shader.digest() && key.layout == *shader.resource_layout()
        })
    }
}

pub(in crate::gpu) struct DrawPipeline {
    pub pipeline: wgpu::RenderPipeline,
    pub layout: Option<wgpu::BindGroupLayout>,
    pub tier: MaterialLayoutTier,
    pub view: PbrViewLayoutKey,
    pub previous_parameters: Option<u32>,
}

type ResourceResults = HashMap<Arc<PreparedResourceKey>, GpuResult<Arc<PreparedResources>>>;

#[derive(Clone, Copy)]
pub(super) enum GroupShader<'a> {
    Stock,
    IncrementalStock,
    Custom(&'a CompiledMaterial3d),
    Live(&'a CompiledMaterial3d),
    #[cfg(not(target_family = "wasm"))]
    NativeReplacement(&'a Arc<CompiledMaterial3d>),
}

impl<'a> GroupShader<'a> {
    fn for_material(material: &'a ShaderMaterial3d) -> Self {
        if material.shader_asset().is_some() {
            Self::Live(material.shader())
        } else {
            Self::Custom(material.shader())
        }
    }

    // Incremental warmup runs before drawing. Its stock key must be drawable immediately.
    fn synchronous_web_stock(self, prewarm: bool) -> bool {
        matches!(self, Self::IncrementalStock) || (!prewarm && matches!(self, Self::Stock))
    }

    fn compiled(self) -> Option<&'a CompiledMaterial3d> {
        match self {
            Self::Stock | Self::IncrementalStock => None,
            Self::Custom(shader) | Self::Live(shader) => Some(shader),
            #[cfg(not(target_family = "wasm"))]
            Self::NativeReplacement(shader) => Some(shader),
        }
    }
}

impl Pipelines {
    pub(in crate::gpu) fn capture_last_good(
        &mut self,
        world: &World,
        options: &mut HashMap<MaterialId, ShaderMaterial3d>,
    ) {
        self.promotions.retain(|(entity, variant), state| {
            variant.retained(
                world,
                *entity,
                state
                    .promotion
                    .active
                    .as_ref()
                    .map(|active| &active.material),
            )
        });
        options.extend(self.promotions.iter().filter_map(|(entity, state)| {
            Some((
                entity.clone(),
                state.promotion.active.as_ref()?.material.clone(),
            ))
        }));
    }

    pub(super) fn prune_custom_shaders(
        &mut self,
        frame: u64,
        startup: Option<&crate::gpu::StartupPrewarm>,
    ) {
        const RETAIN_FRAMES: u64 = 64;
        const MAX_UNPINNED: usize = 256;
        let expired = |used| frame.saturating_sub(used) > RETAIN_FRAMES;
        if self.custom_shaders.len() <= MAX_UNPINNED
            && !self
                .custom_shaders
                .values()
                .any(|entry| expired(entry.used))
            && !self.custom_layouts.values().any(|(_, used)| expired(*used))
        {
            return;
        }

        // Resident PSOs can draw without revisiting the compiler. Pin both cloud
        // variants and their layouts until their last owner releases them.
        let promoted = self
            .promotions
            .values()
            .filter_map(|state| Some(&state.promotion.active.as_ref()?.pipelines.material));
        let groups = self
            .groups
            .keys()
            .chain(&self.pending_groups)
            .map(|key| &key.material);
        let materials = promoted.chain(groups).filter_map(|material| {
            let custom = material.custom.as_ref()?;
            Some((custom.digest, Some(&custom.layout)))
        });
        let mut pinned = HashSet::new();
        for (digest, layout) in
            materials.chain(startup.into_iter().flat_map(|warm| warm.pinned_shaders()))
        {
            pinned.insert(digest);
            if let Some((_, used)) = layout.and_then(|layout| self.custom_layouts.get_mut(layout)) {
                *used = frame;
            }
        }
        self.custom_layouts.retain(|_, (_, used)| !expired(*used));
        let mut candidates = Vec::new();
        self.custom_shaders.retain(|&key, entry| {
            if pinned.contains(&key.0) {
                entry.used = frame;
            } else if expired(entry.used) {
                return false;
            } else {
                candidates.push((entry.used, key));
            }
            true
        });
        if candidates.len() > MAX_UNPINNED {
            let excess = candidates.len() - MAX_UNPINNED;
            candidates.select_nth_unstable(excess);
            for (_, key) in &candidates[..excess] {
                self.custom_shaders.remove(key);
            }
        }
    }

    pub(in crate::gpu) fn clear_material_groups(&mut self) {
        self.promotions.clear();
        self.material_selection = None;
        self.groups.retain(|_, group| {
            group.draw_requested = false;
            group.prewarm
        });
    }

    #[cfg(all(test, feature = "shader-reflect", not(target_family = "wasm")))]
    pub(in crate::gpu) fn replacement_pending(&self) -> bool {
        self.groups
            .values()
            .any(|group| group.native_replacement && group.validation.is_pending())
    }

    pub(super) fn covers_draw(
        &self,
        entity: MaterialId,
        scene_color: bool,
        recorded: &HashSet<PassPipeline>,
    ) -> bool {
        self.promotions
            .get(&entity)
            .and_then(|s| s.promotion.active.as_ref())
            .is_some_and(|active| {
                active.material.options().uses_scene_color == scene_color
                    && active.pipelines.covers(
                        active.material.shader(),
                        recorded,
                        active.material.shader_asset().is_some(),
                        self,
                    )
            })
    }

    pub(in crate::gpu) fn select_groups(
        &mut self,
        requests: &MaterialRequests,
        selection: &mut Arc<MaterialSelection>,
        scene: &crate::gpu::scene::Scene,
        context: &mut RenderPassContext<'_>,
        images: &mut ImageBindings,
        frame: u64,
    ) -> HashSet<PipelineKey> {
        self.material_selection = None;
        let selected_materials = &mut Arc::make_mut(selection).0;
        selected_materials.clear();
        let mut fallback = HashSet::new();
        let mut resources = ResourceResults::new();
        for (entity, request) in &requests.by_material {
            let mut state = self.promotions.remove(entity).unwrap_or_default();
            state.uses_tier2 = request.uses_tier2;
            let mut prepared = |material: &ShaderMaterial3d| {
                let key = Arc::new(PreparedResourceKey::new(material));
                resources
                    .entry(Arc::clone(&key))
                    .or_insert_with(|| {
                        PreparedResources::prepare(context, images, material, key, frame)
                            .map(Arc::new)
                    })
                    .clone()
            };
            state.waiting_resources = false;
            let candidate = match scene.instances.blocked_shader(entity) {
                Some(Some(error)) => Poll::Ready(Err(error.clone())),
                Some(None) => {
                    state.waiting_resources = true;
                    Poll::Pending
                }
                None => self.candidate(request, &mut state, &mut prepared, frame),
            };
            let mut previous_route = None;
            if let Poll::Ready(Ok(next)) = &candidate
                && let Some(active) = &state.promotion.active
                && next.material.options().uses_scene_color
                    != active.material.options().uses_scene_color
            {
                previous_route = Some(active.clone());
                self.wake_redraw();
            }
            state.promotion.apply(candidate);
            if let Some(mut selected) = state
                .promotion
                .active
                .iter()
                .chain(&previous_route)
                .find(|active| active.material.options().uses_scene_color == request.scene_color)
                .cloned()
            {
                match self.material_group(
                    GroupShader::for_material(&selected.material),
                    &request.recorded,
                    Some(&selected.pipelines),
                    frame,
                ) {
                    Poll::Ready(Ok(group)) => {
                        selected.pipelines = group;
                        if let Some(active) = &mut state.promotion.active
                            && active.material.material_gen() == selected.material.material_gen()
                        {
                            active.pipelines = Arc::clone(&selected.pipelines);
                        }
                        // Promotion retains the validated base. Replay this draw's current
                        // parameters even when a candidate was rejected or is still pending.
                        let draw = &scene.instances.draws[request.index];
                        let material = scene.instances.materials.get(draw.material);
                        if let Some(animated) = material.apply_parameters(&selected.material) {
                            selected.material = animated;
                        }
                        selected
                            .resources
                            .keep_alive(context, images, &selected.material, frame);
                        selected_materials.insert(entity.clone(), selected);
                    }
                    Poll::Ready(Err(error)) => {
                        state.promotion.rejection.get_or_insert(error);
                    }
                    Poll::Pending => {}
                }
            }
            if !selected_materials.contains_key(entity) {
                if let Some(active) = &state.promotion.active {
                    active
                        .resources
                        .keep_alive(context, images, &active.material, frame);
                }
                // Resource uploads and live parameter validation can still reject an otherwise
                // resident group. Only prepare the recorded route when no last-good covers it.
                let stock = MaterialPipelineKey::stock(
                    request.material.options().tier,
                    true,
                    request.uses_tier2,
                );
                for &pass in &request.recorded {
                    let key = stock.clone().physical(pass);
                    fallback.insert(key);
                }
            }
            self.promotions.insert(entity.clone(), state);
        }
        self.material_selection = Some(Arc::clone(selection));
        fallback
    }

    fn selected_material(&self, entity: &MaterialId) -> Option<&ValidatedMaterial> {
        self.material_selection.as_ref()?.0.get(entity)
    }

    fn candidate(
        &mut self,
        request: &MaterialRequest,
        state: &mut MaterialState,
        prepare: &mut impl FnMut(&ShaderMaterial3d) -> GpuResult<Arc<PreparedResources>>,
        frame: u64,
    ) -> Poll<GpuResult<ValidatedMaterial>> {
        let requested = &request.material;
        let active = state.promotion.active.as_ref();
        let last_good = active.filter(|_| request.reload_failed);
        let generation = (requested.material_gen(), last_good.is_some());
        if let Some((rejected, error)) = &state.resource_error
            && *rejected == generation
        {
            return Poll::Ready(Err(error.clone()));
        }
        state.resource_error = None;
        let mut remember = |error: WgpuRenderError| {
            state.resource_error = Some((generation, error.clone()));
            error
        };
        let mut invalid = |message| remember(WgpuRenderError::Validation(message));
        let rebound;
        let material = if let Some(last_good) = last_good {
            rebound = last_good
                .material
                .with_resources_from(requested)
                .map_err(|e| invalid(e.to_string()))?;
            if last_good
                .resources
                .matches(rebound.resource_layout(), &rebound)
                && last_good.material.uniform_data() == rebound.uniform_data()
            {
                return Poll::Pending;
            }
            &rebound
        } else {
            requested
        };
        material
            .validate_live_parameters()
            .map_err(|e| invalid(e.to_string()))?;
        let shader = GroupShader::for_material(material);
        #[cfg(not(target_family = "wasm"))]
        let shader = if last_good.is_none()
            && (request.shader_reloaded
                || material.shader_asset().is_some()
                    && active.is_some_and(|active| active.material.digest() != material.digest()))
        {
            GroupShader::NativeReplacement(material.shared_shader())
        } else {
            shader
        };
        let passes = if last_good.is_some() {
            &request.recorded
        } else {
            &request.candidate
        };
        let pipelines = std::task::ready!(self.material_group(
            shader,
            passes,
            active.map(|active| &active.pipelines),
            frame
        ))?;
        let resources = match active.filter(|active| {
            active
                .resources
                .matches(material.resource_layout(), material)
        }) {
            Some(active) => Arc::clone(&active.resources),
            None => match resource_readiness(prepare(material)) {
                Poll::Ready(Ok(resources)) => resources,
                Poll::Ready(Err(error)) => return Poll::Ready(Err(remember(error))),
                Poll::Pending => {
                    state.waiting_resources = true;
                    self.wake_redraw();
                    return Poll::Pending;
                }
            },
        };
        Poll::Ready(Ok(ValidatedMaterial {
            material: material.clone(),
            resources,
            pipelines,
        }))
    }

    pub(in crate::gpu) fn rejections(
        &self,
    ) -> impl Iterator<Item = (Entity, &WgpuRenderError)> + '_ {
        self.promotions
            .iter()
            .filter_map(|(entity, state)| Some((entity.0, state.promotion.rejection.as_ref()?)))
    }

    pub(in crate::gpu) fn rejection(&self, entity: Entity) -> Option<&WgpuRenderError> {
        self.rejections()
            .find_map(|(id, e)| (id == entity).then_some(e))
    }

    pub(in crate::gpu) fn selected_resources(
        &self,
        entity: &MaterialId,
    ) -> Option<&PreparedResources> {
        Some(&self.selected_material(entity)?.resources)
    }

    pub(in crate::gpu) fn selected_parameters(&self, entity: &MaterialId) -> Option<&Arc<[u8]>> {
        self.selected_material(entity)?.material.uniform_data()
    }

    pub(in crate::gpu) fn motion_material(&self, entity: &MaterialId) -> Option<MotionMaterial> {
        let selected = self.selected_material(entity)?;
        selected
            .material
            .shader()
            .hooks()
            .vertex_displace
            .then(|| MotionMaterial {
                shader: selected.material.digest(),
                resources: Arc::clone(selected.resources.key()),
                parameters: selected
                    .material
                    .shader()
                    .previous_parameters_binding()
                    .and_then(|_| selected.material.uniform_data().cloned()),
            })
    }

    pub(in crate::gpu) fn frame_material(
        &self,
        entity: &MaterialId,
        requested: &ShaderMaterial3d,
    ) -> FrameMaterial {
        self.selected_material(entity).map_or(
            FrameMaterial::Fallback(self.fallback_tier(entity, requested.options().tier)),
            |active| FrameMaterial::requested(entity, &active.material),
        )
    }

    fn fallback_tier(&self, entity: &MaterialId, tier: MaterialLayoutTier) -> MaterialLayoutTier {
        if tier == MaterialLayoutTier::FullPbr
            && self
                .promotions
                .get(entity)
                .is_some_and(|state| !state.uses_tier2)
        {
            MaterialLayoutTier::LeanPbr
        } else {
            tier
        }
    }

    pub(in crate::gpu) fn draw(
        &mut self,
        kind: PassPipeline,
        entity: &MaterialId,
        (requested_tier, custom, bindless): (MaterialLayoutTier, bool, bool),
        frame: u64,
    ) -> GpuResult<DrawPipeline> {
        let mut tier = requested_tier;
        let uses_tier2 = if custom {
            self.promotions
                .get(entity)
                .is_some_and(|state| state.uses_tier2)
        } else {
            tier == MaterialLayoutTier::FullPbr
        };
        let kind = kind.specialized(self.view_specialization.for_mesh(uses_tier2));
        if custom && let Some(active) = self.selected_material(entity) {
            tier = active.material.options().tier;
            if kind.uses_hooks(active.material.shader()) {
                let (pipeline, layout) = active
                    .pipelines
                    .passes
                    .get(&kind.for_tier(tier))
                    .required("a 3D draw pass was missing from its validated material group")?;
                return Ok(DrawPipeline {
                    pipeline: pipeline.clone(),
                    layout: layout.clone(),
                    tier,
                    view: kind.view_key(tier, active.material.shader().view_resources(), false),
                    previous_parameters: previous_parameters(kind, active.material.shader()),
                });
            }
        }
        if custom
            && self.selected_material(entity).is_none()
            && self
                .promotions
                .get(entity)
                .is_none_or(|s| s.promotion.rejection.is_none())
            && !self
                .promotions
                .get(entity)
                .is_some_and(|s| s.waiting_resources)
        {
            self.stats.unexpected_fallback_draws += 1;
        }
        let mut stock = MaterialPipelineKey::stock(tier, custom, uses_tier2);
        stock.bindless = bindless;
        self.stock_draw(kind, stock, frame)
    }

    pub(in crate::gpu) fn transmission(
        &mut self,
        kind: PassPipeline,
        frame: u64,
    ) -> GpuResult<DrawPipeline> {
        let tier = MaterialLayoutTier::FullPbr;
        let kind = kind.specialized(self.view_specialization.for_mesh(true));
        let mut stock = MaterialPipelineKey::stock(tier, false, true);
        stock.transmission = true;
        self.stock_draw(kind, stock, frame)
    }

    fn stock_draw(
        &mut self,
        kind: PassPipeline,
        stock: MaterialPipelineKey,
        frame: u64,
    ) -> GpuResult<DrawPipeline> {
        let tier = stock.tier;
        let view = kind.view_key(tier, Default::default(), stock.transmission);
        let (pipeline, layout) = self.stock_pipeline(kind, stock, frame)?;
        Ok(DrawPipeline {
            pipeline,
            layout,
            tier,
            view,
            previous_parameters: None,
        })
    }

    fn material_group(
        &mut self,
        source: GroupShader<'_>,
        passes: &HashSet<PassPipeline>,
        active: Option<&Arc<PipelineGroup>>,
        frame: u64,
    ) -> Poll<GpuResult<Arc<PipelineGroup>>> {
        let shader = source.compiled().expect("material group requires a shader");
        let live = !matches!(source, GroupShader::Custom(_));
        if let Some(active) = active.filter(|active| active.covers(shader, passes, live, self)) {
            return Poll::Ready(Ok(Arc::clone(active)));
        }
        let material = MaterialPipelineKey::custom(shader);
        let passes = passes
            .iter()
            .copied()
            .filter(|pass| pass.uses_hooks(shader))
            .map(|pass| pass.for_tier(shader.options().tier))
            .filter(|pass| {
                !pass.speculative() || self.check(*pass, &material, Some(shader)).is_ok()
            });
        // A live group must stay drawable across output changes while a replacement validates.
        let passes = if live {
            let pipelines = &*self;
            passes
                .flat_map(|pass| {
                    pass.mrt_variants().filter(move |&variant| {
                        variant == pass
                            || pipelines
                                .check(variant, &MaterialPipelineKey::custom(shader), Some(shader))
                                .is_ok()
                    })
                })
                .collect()
        } else {
            passes.collect()
        };
        self.ensure_group(
            MaterialPipelineKey::custom(shader),
            source,
            passes,
            active,
            (frame, false),
        )
    }

    pub(in crate::gpu) fn failed_singleton(&self, key: &PipelineKey) -> Option<WgpuRenderError> {
        self.groups.iter().find_map(|(group, state)| {
            if state.prewarm
                && group.passes.0.len() == 1
                && group.material == key.1
                && group.passes.0.contains(&key.0)
                && let ValidationState::Ready(Err(error)) = &state.validation
            {
                return Some(error.clone());
            }
            None
        })
    }

    pub(super) fn tracked_prewarm_passes(
        &mut self,
        material: &MaterialPipelineKey,
        remaining: &mut HashSet<PassPipeline>,
        frame: u64,
    ) -> (usize, usize) {
        let mut remove_passes = |matches: fn(&TrackedGroup) -> bool| {
            let before = remaining.len();
            for (key, group) in &mut self.groups {
                if key.material != *material
                    || (!group.validation.is_pending() && key.passes.0.len() != 1)
                    || !matches(group)
                {
                    continue;
                }
                let unclaimed = remaining.len();
                remaining.retain(|pass| !key.passes.0.contains(pass));
                if remaining.len() != unclaimed {
                    group.used = frame;
                    group.prewarm |= group.validation.is_pending();
                }
            }
            before - remaining.len()
        };
        let failed = remove_passes(|group| {
            let prewarm_failure = group.prewarm;
            #[cfg(not(target_family = "wasm"))]
            let prewarm_failure = prewarm_failure || group.native_replacement;
            prewarm_failure && matches!(group.validation, ValidationState::Ready(Err(_)))
        });
        let pending = remove_passes(|group| group.validation.is_pending());
        (failed, pending)
    }

    pub(super) fn ensure_group(
        &mut self,
        material: MaterialPipelineKey,
        shader: GroupShader<'_>,
        passes: HashSet<PassPipeline>,
        active: Option<&Arc<PipelineGroup>>,
        (frame, prewarm): (u64, bool),
    ) -> Poll<GpuResult<Arc<PipelineGroup>>> {
        let key = GroupKey {
            material,
            passes: PassSet(passes),
        };
        if let Some(group) = self.groups.get_mut(&key) {
            group.used = frame;
            group.draw_requested |= !prewarm;
            group.prewarm |= prewarm && !matches!(group.validation, ValidationState::Ready(Ok(_)));
            #[cfg(not(target_family = "wasm"))]
            if group.native_replacement && !group.validation.is_pending() {
                group.prewarm = false;
            }
            return group.validation.result();
        }
        let mut group = PipelineGroup {
            material: key.material.clone(),
            passes: HashMap::new(),
        };
        let mut missing = Vec::new();
        for &pass in &key.passes.0 {
            let resident = active
                .filter(|active| active.material == key.material)
                .and_then(|active| active.passes.get(&pass).cloned())
                .or_else(|| {
                    let pipeline = self
                        .cache(pass)
                        .resident(&PipelineKey(pass, key.material.clone()), frame);
                    if pipeline.is_some() {
                        self.telemetry.hit(pass, key.material.digest());
                    }
                    pipeline
                });
            if let Some(pipeline) = resident {
                group.passes.insert(pass, pipeline);
            } else {
                self.admit(pass, &key.material, shader.compiled())?;
                missing.push(pass);
            }
        }
        if !prewarm && key.material.custom.is_some() {
            self.stats.custom_missing_keys += missing.len();
            self.stats.replay_missing_keys += missing
                .iter()
                .filter(|pass| matches!(pass, PassPipeline::SurfaceReplay(..)))
                .count();
        }
        if missing.is_empty() {
            return Poll::Ready(Ok(Arc::new(group)));
        }
        #[cfg(not(target_family = "wasm"))]
        let mut native_replacement = false;
        let mut waiting = false;
        for (other, group) in &mut self.groups {
            if other.material != key.material {
                continue;
            }
            #[cfg(not(target_family = "wasm"))]
            {
                // Additional passes can still need a job after shared passes finish.
                native_replacement |= group.native_replacement;
            }
            if !prewarm
                && group.prewarm
                && other.passes.0.len() == 1
                && let ValidationState::Ready(Err(error)) = &group.validation
                && missing.iter().any(|pass| other.passes.0.contains(pass))
            {
                // A failed singleton prewarm also rejects larger draw groups containing it.
                return Poll::Ready(Err(error.clone()));
            }
            if !prewarm
                && group.validation.is_pending()
                // A changed MRT demand must not promote a candidate while the
                // previous draw request for the same shader is still validating.
                && (group.draw_requested || missing.iter().any(|pass| other.passes.0.contains(pass)))
            {
                group.used = frame;
                group.draw_requested = true;
                waiting = true;
            }
        }
        if waiting {
            return Poll::Pending;
        }
        let batch = self.telemetry.batch(
            prewarm && !matches!(shader, GroupShader::IncrementalStock),
            key.material.digest(),
        );
        #[cfg(not(target_family = "wasm"))]
        if let Some(shader) = match shader {
            GroupShader::NativeReplacement(shader) => Some(Arc::clone(shader)),
            GroupShader::Custom(shader) | GroupShader::Live(shader) if native_replacement => {
                Some(Arc::new(shader.clone()))
            }
            _ => None,
        } {
            let Some(validation) = self.compile_replacement(group, shader, missing, frame, &batch)
            else {
                return Poll::Pending;
            };
            if let ValidationState::Ready(Err(err)) = validation {
                return Poll::Ready(Err(err));
            }
            self.groups.insert(
                key,
                TrackedGroup {
                    batch,
                    validation,
                    native_replacement: true,
                    used: frame,
                    prewarm,
                    draw_requested: !prewarm,
                },
            );
            return Poll::Pending;
        }
        let synchronous = cfg!(target_family = "wasm") && shader.synchronous_web_stock(prewarm);
        let shader = shader.compiled();
        let device = self.device.clone();
        let create = || {
            self.compile_group(&mut group, shader, missing, frame, &batch)?;
            Ok(Arc::new(group))
        };
        let state = if synchronous {
            ValidationState::Ready(create())
        } else {
            ValidationState::start(&device, create)
        };
        #[cfg(test)]
        let state = match state {
            ValidationState::Ready(Ok(group)) => {
                let validation = if shader.is_some() {
                    self.test_validation.take()
                } else {
                    self.test_stock_validation.take()
                };
                match validation {
                    Some(validation) => ValidationState::pending(group, validation),
                    None => ValidationState::Ready(Ok(group)),
                }
            }
            state => state,
        };
        let mut validation = state;
        let _ = validation.poll(frame, self.redraw_waker.as_ref());
        let result = validation.result();
        if !synchronous && let Poll::Ready(outcome) = &result {
            batch.settle(outcome.is_ok());
        }
        if let Poll::Ready(Ok(group)) = &result {
            self.publish_group(group, frame);
        }
        if !prewarm || !matches!(result, Poll::Ready(Ok(_))) {
            self.groups.insert(
                key,
                TrackedGroup {
                    batch,
                    validation,
                    #[cfg(not(target_family = "wasm"))]
                    native_replacement: false,
                    used: frame,
                    prewarm,
                    draw_requested: !prewarm,
                },
            );
        }
        result
    }

    pub(in crate::gpu) fn poll_groups(&mut self, frame: u64) {
        self.groups
            .retain(|_, group| group.prewarm || frame.saturating_sub(group.used) <= 3);
        self.pending_groups.extend(
            self.groups
                .iter()
                .filter(|(_, group)| group.validation.is_pending())
                .map(|(key, _)| key.clone()),
        );
        while let Some(key) = self.pending_groups.pop() {
            let Some(mut group) = self.groups.remove(&key) else {
                continue;
            };
            if let Poll::Ready(outcome) = group.validation.poll(frame, self.redraw_waker.as_ref()) {
                group.batch.settle(outcome.is_ok());
            }
            #[cfg(not(target_family = "wasm"))]
            if group.native_replacement && !group.validation.is_pending() {
                group.prewarm = false;
                // Keep the result available for draw requests and prewarm reports.
                group.used = frame;
            }
            if let ValidationState::Ready(Ok(ready)) = &group.validation {
                self.publish_group(ready, frame);
                if !group.draw_requested {
                    continue;
                }
                group.prewarm = false;
            }
            self.groups.insert(key, group);
        }
    }

    pub(in crate::gpu) fn clear_prewarming(&mut self) {
        self.groups.retain(|_, group| {
            group.prewarm = false;
            group.draw_requested
        });
    }

    fn compile_group(
        &mut self,
        group: &mut PipelineGroup,
        shader: Option<&CompiledMaterial3d>,
        missing: Vec<PassPipeline>,
        frame: u64,
        batch: &super::telemetry::Batch,
    ) -> GpuResult {
        if let Some(shader) = shader {
            let layout = self.custom_layout(shader.resource_layout(), frame)?;
            let views = self.custom_views(&missing, shader);

            #[cfg(test)]
            self.creations.set(self.creations.get() + missing.len());
            self.pipeline_compiler(&group.material, batch, &missing)
                .compile_custom(
                    group,
                    shader,
                    views,
                    layout,
                    &mut self.custom_shaders,
                    frame,
                )?;
        } else {
            for pass in missing {
                let prepared = self.create_stock_pipeline(pass, &group.material, batch);
                group.passes.insert(pass, prepared);
            }
        }
        Ok(())
    }

    fn custom_views(
        &self,
        passes: &[PassPipeline],
        shader: &CompiledMaterial3d,
    ) -> Vec<CustomView> {
        passes
            .iter()
            .map(|&pass| {
                let key = pass.view_key(shader.options().tier, shader.view_resources(), false);
                (pass, key, self.view_layout(key).clone())
            })
            .collect()
    }

    #[cfg(not(target_family = "wasm"))]
    fn compile_replacement(
        &mut self,
        mut group: PipelineGroup,
        shader: Arc<CompiledMaterial3d>,
        missing: Vec<PassPipeline>,
        frame: u64,
        batch: &super::telemetry::Batch,
    ) -> Option<ValidationState<Arc<PipelineGroup>>> {
        let views = self.custom_views(&missing, &shader);
        let compiler = self.pipeline_compiler(&group.material, batch, &missing);
        let cached_layout = self.cached_custom_layout(shader.resource_layout(), frame);
        ValidationState::queue(frame, self.redraw_waker.as_ref(), move || {
            validate_custom_pipeline(&compiler.device, || {
                let layout = match cached_layout {
                    Some(layout) => Some(layout),
                    None => create_custom_layout(&compiler.device, shader.resource_layout())?,
                };
                compiler.compile_custom(
                    &mut group,
                    &shader,
                    views,
                    layout,
                    &mut HashMap::new(),
                    frame,
                )?;
                Ok(Arc::new(group))
            })?
        })
    }
    fn publish_group(&mut self, group: &PipelineGroup, frame: u64) {
        for (&pass, prepared) in &group.passes {
            if !pass.uses_motion()
                && let Some(layout) = &prepared.1
                && let Some(custom) = &group.material.custom
                && self.custom_layouts.len() < 1024
                && let Entry::Vacant(entry) = self.custom_layouts.entry(custom.layout.clone())
            {
                entry.insert((layout.clone(), frame));
            }
            let key = PipelineKey(pass, group.material.clone());
            let _ = self
                .cache(pass)
                .get_or_try_create(key, frame, |_| Ok(prepared.clone()));
        }
    }

    fn wake_redraw(&self) {
        if let Some(waker) = &self.redraw_waker {
            waker.wake_by_ref();
        }
    }
}

pub(super) struct CustomShaderEntry {
    source: String,
    module: wgpu::ShaderModule,
    replays: ReplayShaders,
    pub(super) used: u64,
}

type CustomView = (PassPipeline, PbrViewLayoutKey, wgpu::BindGroupLayout);

pub(super) fn previous_parameters(pass: PassPipeline, shader: &CompiledMaterial3d) -> Option<u32> {
    if pass.uses_motion() {
        shader.previous_parameters_binding()
    } else {
        None
    }
}

impl PipelineCompiler {
    fn compile_custom(
        &self,
        group: &mut PipelineGroup,
        shader: &CompiledMaterial3d,
        views: Vec<CustomView>,
        layout: Option<wgpu::BindGroupLayout>,
        variants: &mut HashMap<([u8; 32], bool), CustomShaderEntry>,
        frame: u64,
    ) -> GpuResult {
        #[cfg(feature = "shader-reflect")]
        let mut motion_layout = None;
        for (pass, key, view) in views {
            let CustomShaderEntry {
                source,
                module,
                replays,
                used,
            } = variants
                .entry((shader.digest(), key.cloud_shadow))
                .or_insert_with(|| {
                    let source = shader.gpu_source(key.cloud_shadow);
                    let module = crate::gpu::bindings::shader(
                        &self.device,
                        "nara_custom_material_3d",
                        source.as_str(),
                    );
                    CustomShaderEntry {
                        source,
                        module,
                        replays: ReplayShaders::for_material(shader),
                        used: frame,
                    }
                });
            *used = frame;
            let (replay, layout) = match previous_parameters(pass, shader) {
                #[cfg(feature = "shader-reflect")]
                Some(binding) => {
                    if motion_layout.is_none() {
                        motion_layout = Some(self.create_motion_layout(shader, binding)?);
                    }
                    let replay = replays.parameter_motion(&self.device, shader, source, pass)?;
                    (Some(replay), motion_layout.as_ref())
                }
                #[cfg(not(feature = "shader-reflect"))]
                Some(_) => {
                    return Err(WgpuRenderError::Pass(Arc::new(
                        ShaderCompileError::RequiresShaderReflect,
                    )));
                }
                None => (
                    replays.for_pass(&self.device, pass, group.material.tier, source, false),
                    layout.as_ref(),
                ),
            };
            let pipeline = self.create(pass, &view, module, layout, replay);
            group.passes.insert(pass, (pipeline, layout.cloned()));
        }
        Ok(())
    }

    #[cfg(feature = "shader-reflect")]
    fn create_motion_layout(
        &self,
        shader: &CompiledMaterial3d,
        binding: u32,
    ) -> GpuResult<wgpu::BindGroupLayout> {
        let resources = shader.resource_layout();
        if binding >= self.device.limits().max_bindings_per_bind_group {
            return Err(WgpuRenderError::Capacity(
                "3D motion material bind group layout",
            ));
        }
        let min_size = resources
            .uniform_size()
            .expect("motion parameters have a uniform");
        let mut entries = super::custom_entries(resources);
        entries.push(wgpu::BindGroupLayoutEntry {
            visibility: wgpu::ShaderStages::VERTEX,
            ..custom_entry(binding, Material3dBindingKind::Uniform { min_size })
        });
        Ok(crate::gpu::bindings::layout(
            &self.device,
            "nara_3d_material_motion",
            &entries,
        ))
    }
}

#[cfg(all(test, not(target_family = "wasm"), feature = "shader-reflect"))]
#[path = "../../../tests/unit/gpu/extension_render_tests/pso/native_groups.rs"]
mod tests;
