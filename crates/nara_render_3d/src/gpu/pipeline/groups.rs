use std::{
    collections::{
        HashMap, HashSet,
        hash_map::{DefaultHasher, Entry},
    },
    hash::{Hash, Hasher},
    sync::Arc,
    task::Poll,
};

use nara_ecs::{Entity, World};
use nara_render_core::{gpu::RenderPassContext, material::Material3dOptions};
#[cfg(not(target_family = "wasm"))]
use nara_render_core::{gpu::validate_custom_pipeline, shader::NativePipelineJob};

use crate::{CameraShading3d, Material3d};

#[cfg(not(target_family = "wasm"))]
use super::create_custom_layout;
use super::{
    CompiledMaterial3d, CustomPipelineKey, DrawLayer, DrawPass, MaterialLayoutTier,
    MaterialPipelineKey, MeshPipeline, PassPipeline, PipelineKey, Pipelines, PreparedPipeline,
    ReplayShaders, WgpuRenderError,
    promotion::{Promotion, ValidationState, resource_readiness},
};
use crate::gpu::{
    batch::ViewBatches,
    custom_bindings::{PreparedResourceKey, PreparedResources},
    material::ImageBindings,
    scene::Scene,
    shadows,
};

#[derive(Default)]
pub(in crate::gpu) struct MaterialRequests(HashMap<Entity, MaterialRequest>);

struct MaterialRequest {
    material: Material3d,
    recorded: HashSet<PassPipeline>,
    candidate: HashSet<PassPipeline>,
    scene_color: bool,
    reload_failed: bool,
    #[cfg(not(target_family = "wasm"))]
    shader_reloaded: bool,
}

impl MaterialRequests {
    pub(in crate::gpu) fn capture_opaque_replay(
        &mut self,
        scene: &Scene,
        view: &ViewBatches,
        pass: DrawPass,
        instances: &[u32],
    ) {
        let wireframe = view.shading == CameraShading3d::Wireframe;
        for batch in view.all_opaque() {
            for &index in &instances[batch.instances.start as usize..batch.instances.end as usize] {
                self.add(scene, index as usize, pass, wireframe);
            }
        }
    }

    pub(in crate::gpu) fn capture(
        &mut self,
        scene: &Scene,
        view: &ViewBatches,
        (format, samples): (wgpu::TextureFormat, crate::MsaaSamples),
        (shadows, outlines): (bool, bool),
        instances: &[u32],
    ) {
        let wireframe = view.shading == CameraShading3d::Wireframe;
        let color = if wireframe {
            DrawPass::Wireframe(format, samples)
        } else {
            DrawPass::Scene(format, samples)
        };
        // Planning may provisionally batch entities that ultimately select different materials.
        let members = |range: std::ops::Range<u32>| {
            instances[range.start as usize..range.end as usize]
                .iter()
                .map(|&index| index as usize)
        };
        for batch in view.all() {
            for index in members(batch.instances.clone()) {
                self.add(scene, index, DrawPass::Depth(samples, wireframe), wireframe);
                self.add(scene, index, color, wireframe);
            }
        }
        if outlines {
            for batch in &view.outlines {
                for index in members(batch.instances.clone()) {
                    self.add(scene, index, DrawPass::Outline(samples), wireframe);
                }
            }
        }
        if shadows {
            for &index in &scene.instances.order {
                let draw = &scene.instances.draws[index];
                if view.layers.intersects(draw.layers) && shadows::casts_shadow(scene, draw) {
                    self.add(scene, index, DrawPass::Shadow, wireframe);
                }
            }
        }
    }

    pub(in crate::gpu) fn add(
        &mut self,
        scene: &Scene,
        index: usize,
        pass: DrawPass,
        wireframe: bool,
    ) {
        let draw = &scene.instances.draws[index];
        let material = scene.instances.materials.get(draw.material);
        if let Some(custom) = &material.custom {
            let request = self
                .0
                .entry(draw.entity)
                .or_insert_with(|| MaterialRequest {
                    material: custom.clone(),
                    recorded: HashSet::new(),
                    candidate: HashSet::new(),
                    scene_color: draw.route.scene_color,
                    reload_failed: scene.instances.live_materials.reload_failed(custom),
                    #[cfg(not(target_family = "wasm"))]
                    shader_reloaded: scene.instances.live_materials.shader_reloaded(custom),
                });
            let mesh = MeshPipeline::for_draw(draw, material.alpha);
            let occluded =
                matches!(pass, DrawPass::Outline(_)) && scene.outline(index) == Some(true);
            let add = |passes: &mut HashSet<PassPipeline>, scene_color| {
                let layer = DrawLayer::new(material.alpha, scene_color, wireframe);
                if !matches!(pass, DrawPass::Depth(..)) || layer == DrawLayer::Opaque {
                    passes.insert(PassPipeline::new(pass, mesh, occluded, layer));
                }
            };
            add(&mut request.recorded, draw.route.scene_color);
            add(&mut request.candidate, custom.options().uses_scene_color);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::gpu) enum FrameMaterial {
    Stock,
    Fallback(MaterialLayoutTier),
    Custom(u64),
}

#[derive(Clone)]
pub(super) struct ValidatedMaterial {
    material: Material3d,
    resources: Arc<PreparedResources>,
    pipelines: Arc<PipelineGroup>,
}

#[derive(Default)]
pub(super) struct MaterialState {
    promotion: Promotion<ValidatedMaterial>,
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

impl PipelineGroup {
    fn covers(&self, shader: &CompiledMaterial3d, passes: &HashSet<PassPipeline>) -> bool {
        self.material == MaterialPipelineKey::custom(shader)
            && passes
                .iter()
                .all(|pass| !pass.uses_hooks(shader) || self.passes.contains_key(pass))
    }
}

impl MaterialPipelineKey {
    pub(super) fn custom(shader: &CompiledMaterial3d) -> Self {
        Self {
            tier: shader.options().tier,
            custom: Some(CustomPipelineKey {
                digest: shader.digest(),
                layout: shader.resource_layout().clone(),
            }),
            fallback: false,
            transmission: false,
        }
    }
}

pub(in crate::gpu) struct DrawPipeline {
    pub pipeline: wgpu::RenderPipeline,
    pub layout: Option<wgpu::BindGroupLayout>,
    pub tier: MaterialLayoutTier,
    pub transmission: bool,
}

type ResourceResults =
    HashMap<Arc<PreparedResourceKey>, Result<Arc<PreparedResources>, WgpuRenderError>>;

#[derive(Clone, Copy)]
pub(super) enum GroupShader<'a> {
    Stock,
    Custom(&'a CompiledMaterial3d),
    #[cfg(not(target_family = "wasm"))]
    NativeReplacement(&'a Arc<CompiledMaterial3d>),
}

impl<'a> GroupShader<'a> {
    fn compiled(self) -> Option<&'a CompiledMaterial3d> {
        match self {
            Self::Stock => None,
            Self::Custom(shader) => Some(shader),
            #[cfg(not(target_family = "wasm"))]
            Self::NativeReplacement(shader) => Some(shader),
        }
    }
}

impl Pipelines {
    pub(in crate::gpu) fn capture_last_good(
        &mut self,
        world: &World,
        options: &mut HashMap<Entity, Material3dOptions>,
    ) {
        self.promotions.retain(|entity, state| {
            world.get::<Material3d>(*entity).is_some_and(|authored| {
                state
                    .promotion
                    .active
                    .as_ref()
                    .is_none_or(|active| active.material.matches_resident_shader(authored, world))
            })
        });
        options.extend(self.promotions.iter().filter_map(|(&entity, state)| {
            Some((entity, state.promotion.active.as_ref()?.material.options()))
        }));
    }

    pub(in crate::gpu) fn clear_material_groups(&mut self) {
        self.promotions.clear();
        self.material_selection.clear();
        self.groups.retain(|_, group| {
            group.draw_requested = false;
            group.prewarm
        });
    }

    pub(in crate::gpu) fn select_groups(
        &mut self,
        requests: MaterialRequests,
        context: &mut RenderPassContext<'_>,
        images: &mut ImageBindings,
        frame: u64,
    ) {
        let mut resources = ResourceResults::new();
        for (entity, request) in requests.0 {
            self.material_selection.remove(&entity);
            let mut state = self.promotions.remove(&entity).unwrap_or_default();
            let mut prepared = |material: &Material3d| {
                let key = Arc::new(PreparedResourceKey::new(material));
                resources
                    .entry(Arc::clone(&key))
                    .or_insert_with(|| {
                        PreparedResources::prepare(context, images, material, key, frame)
                            .map(Arc::new)
                    })
                    .clone()
            };
            let candidate = self.candidate(&request, &mut state, &mut prepared, frame);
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
                    GroupShader::Custom(selected.material.shader()),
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
                        self.material_selection.insert(entity, selected);
                    }
                    Poll::Ready(Err(error)) => {
                        state.promotion.rejection.get_or_insert(error);
                    }
                    Poll::Pending => {}
                }
            }
            self.promotions.insert(entity, state);
        }
    }

    fn candidate(
        &mut self,
        request: &MaterialRequest,
        state: &mut MaterialState,
        prepare: &mut impl FnMut(&Material3d) -> Result<Arc<PreparedResources>, WgpuRenderError>,
        frame: u64,
    ) -> Poll<Result<ValidatedMaterial, WgpuRenderError>> {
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
        let rebound;
        let material = if let Some(last_good) = last_good {
            if last_good
                .resources
                .matches(last_good.material.resource_layout(), requested)
            {
                return Poll::Pending;
            }
            rebound = last_good.material.with_resources_from(requested);
            &rebound
        } else {
            requested
        };
        if let Err(error) = material.validate_live_parameters() {
            let error = WgpuRenderError::Validation(error.to_string());
            state.resource_error = Some((generation, error.clone()));
            return Poll::Ready(Err(error));
        }
        let shader = GroupShader::Custom(material.shader());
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
        let pipelines = match self.material_group(
            shader,
            passes,
            active.map(|active| &active.pipelines),
            frame,
        ) {
            Poll::Ready(Ok(pipelines)) => pipelines,
            Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
            Poll::Pending => return Poll::Pending,
        };
        let resources = match active.filter(|active| {
            active
                .resources
                .matches(material.resource_layout(), material)
        }) {
            Some(active) => Arc::clone(&active.resources),
            None => match resource_readiness(prepare(material)) {
                Poll::Ready(Ok(resources)) => resources,
                Poll::Ready(Err(error)) => {
                    state.resource_error = Some((generation, error.clone()));
                    return Poll::Ready(Err(error));
                }
                Poll::Pending => {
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

    pub(in crate::gpu) fn rejection(&self, entity: Entity) -> Option<&WgpuRenderError> {
        self.promotions.get(&entity)?.promotion.rejection.as_ref()
    }

    pub(in crate::gpu) fn selected_resources(&self, entity: Entity) -> Option<&PreparedResources> {
        Some(&self.material_selection.get(&entity)?.resources)
    }

    pub(in crate::gpu) fn motion_material(
        &self,
        entity: Entity,
    ) -> Option<([u8; 32], Arc<PreparedResourceKey>)> {
        let selected = self.material_selection.get(&entity)?;
        selected.material.shader().hooks().vertex_displace.then(|| {
            (
                selected.material.digest(),
                Arc::clone(selected.resources.key()),
            )
        })
    }

    pub(in crate::gpu) fn frame_material(
        &self,
        entity: Entity,
        requested: &Material3d,
    ) -> FrameMaterial {
        self.material_selection.get(&entity).map_or(
            FrameMaterial::Fallback(requested.options().tier),
            |active| FrameMaterial::Custom(active.material.material_gen()),
        )
    }

    pub(in crate::gpu) fn draw(
        &mut self,
        kind: PassPipeline,
        entity: Entity,
        (requested_tier, custom): (MaterialLayoutTier, bool),
        frame: u64,
    ) -> Result<DrawPipeline, WgpuRenderError> {
        let mut tier = requested_tier;
        if custom && let Some(active) = self.material_selection.get(&entity) {
            tier = active.material.options().tier;
            if kind.uses_hooks(active.material.shader()) {
                let (pipeline, layout) =
                    active
                        .pipelines
                        .passes
                        .get(&kind)
                        .ok_or(WgpuRenderError::InvalidTarget(
                            "a 3D draw pass was missing from its validated material group",
                        ))?;
                return Ok(DrawPipeline {
                    pipeline: pipeline.clone(),
                    layout: layout.clone(),
                    tier,
                    transmission: false,
                });
            }
        }
        let (pipeline, layout) = self.fallback(kind, tier, custom, frame)?;
        Ok(DrawPipeline {
            pipeline,
            layout,
            tier,
            transmission: false,
        })
    }

    pub(in crate::gpu) fn transmission(
        &mut self,
        kind: PassPipeline,
        frame: u64,
    ) -> Result<DrawPipeline, WgpuRenderError> {
        let tier = MaterialLayoutTier::FullPbr;
        let (pipeline, layout) = self.stock_pipeline(kind, tier, false, true, frame)?;
        Ok(DrawPipeline {
            pipeline,
            layout,
            tier,
            transmission: true,
        })
    }

    fn material_group(
        &mut self,
        source: GroupShader<'_>,
        passes: &HashSet<PassPipeline>,
        active: Option<&Arc<PipelineGroup>>,
        frame: u64,
    ) -> Poll<Result<Arc<PipelineGroup>, WgpuRenderError>> {
        let shader = source.compiled().expect("material group requires a shader");
        if let Some(active) = active.filter(|active| active.covers(shader, passes)) {
            return Poll::Ready(Ok(Arc::clone(active)));
        }
        self.ensure_group(
            MaterialPipelineKey::custom(shader),
            source,
            passes
                .iter()
                .copied()
                .filter(|pass| pass.uses_hooks(shader))
                .collect(),
            active,
            (frame, false),
        )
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
                if key.material != *material || !matches(group) {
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
    ) -> Poll<Result<Arc<PipelineGroup>, WgpuRenderError>> {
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
                    self.cache(pass)
                        .resident(&PipelineKey(pass, key.material.clone()), frame)
                });
            if let Some(pipeline) = resident {
                group.passes.insert(pass, pipeline);
            } else {
                missing.push(pass);
            }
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
                && group.validation.is_pending()
                && missing.iter().any(|pass| other.passes.0.contains(pass))
            {
                group.used = frame;
                group.draw_requested = true;
                waiting = true;
            }
        }
        if waiting {
            return Poll::Pending;
        }
        #[cfg(not(target_family = "wasm"))]
        if let Some(shader) = match shader {
            GroupShader::NativeReplacement(shader) => Some(Arc::clone(shader)),
            GroupShader::Custom(shader) if native_replacement => Some(Arc::new(shader.clone())),
            _ => None,
        } {
            let job = match self.compile_replacement(group, shader, missing, frame) {
                Ok(job) => job,
                Err(WgpuRenderError::TargetsBusy) => {
                    self.wake_redraw();
                    return Poll::Pending;
                }
                Err(error) => return Poll::Ready(Err(error)),
            };
            self.groups.insert(
                key,
                TrackedGroup {
                    validation: ValidationState::Compiling {
                        job,
                        last_poll: frame,
                    },
                    native_replacement: true,
                    used: frame,
                    prewarm,
                    draw_requested: !prewarm,
                },
            );
            return Poll::Pending;
        }
        let shader = shader.compiled();
        let device = self.device.clone();
        let create = || {
            self.compile_group(&mut group, shader, missing, frame)?;
            Ok(Arc::new(group))
        };
        let state = ValidationState::start(&device, create);
        #[cfg(test)]
        let state = match state {
            ValidationState::Ready(Ok(group)) if shader.is_some() => {
                match self.test_validation.take() {
                    Some(validation) => ValidationState::Pending(group, validation),
                    None => ValidationState::Ready(Ok(group)),
                }
            }
            state => state,
        };
        let validation = state.poll(self.redraw_waker.as_ref());
        let result = validation.result();
        if let Poll::Ready(Ok(group)) = &result {
            self.publish_group(group, frame);
        }
        if !prewarm || !matches!(result, Poll::Ready(Ok(_))) {
            self.groups.insert(
                key,
                TrackedGroup {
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
            #[cfg(not(target_family = "wasm"))]
            let validation = group
                .validation
                .poll_frame(frame, self.redraw_waker.as_ref());
            #[cfg(target_family = "wasm")]
            let validation = group.validation.poll(self.redraw_waker.as_ref());
            group.validation = validation;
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
    ) -> Result<(), WgpuRenderError> {
        if group.material.transmission {
            group.passes.extend(
                missing
                    .into_iter()
                    .map(|pass| (pass, self.create_transmission_pipeline(pass))),
            );
            return Ok(());
        }
        let replay_source = shader.map_or_else(
            || super::fallback_source(group.material.tier),
            CompiledMaterial3d::source,
        );
        let (shader, layout) = if let Some(shader) = shader {
            let layout = self.custom_layout(shader.resource_layout(), frame)?;
            (create_shader(&self.device, shader), layout)
        } else {
            (
                self.stock_shader(group.material.tier, group.material.fallback),
                None,
            )
        };
        let mut replay_shaders = ReplayShaders::default();
        for pass in missing {
            let replay = replay_shaders.for_pass(
                &self.device,
                pass,
                group.material.tier,
                Some(replay_source),
            );
            let pipeline =
                self.create_pipeline(pass, group.material.tier, &shader, layout.as_ref(), replay);
            group.passes.insert(pass, (pipeline, layout.clone()));
        }
        Ok(())
    }

    #[cfg(not(target_family = "wasm"))]
    fn compile_replacement(
        &mut self,
        mut group: PipelineGroup,
        shader: Arc<CompiledMaterial3d>,
        missing: Vec<PassPipeline>,
        frame: u64,
    ) -> Result<NativePipelineJob<Arc<PipelineGroup>>, WgpuRenderError> {
        let needs_motion = missing
            .iter()
            .any(|pass| matches!(pass, PassPipeline::Motion(..)));
        let compiler = self.pipeline_compiler(group.material.tier, needs_motion);
        let cached_layout = self.cached_custom_layout(shader.resource_layout(), frame);
        let job = NativePipelineJob::start(move || {
            validate_custom_pipeline(&compiler.device, || {
                let layout = match cached_layout {
                    Some(layout) => Some(layout),
                    None => create_custom_layout(&compiler.device, shader.resource_layout())?,
                };
                let mut replay_shaders = ReplayShaders::default();
                let source = shader.source();
                let shader = create_shader(&compiler.device, &shader);
                for pass in missing {
                    let replay = replay_shaders.for_pass(
                        &compiler.device,
                        pass,
                        group.material.tier,
                        Some(source),
                    );
                    let pipeline = compiler.create(pass, &shader, layout.as_ref(), replay);
                    group.passes.insert(pass, (pipeline, layout.clone()));
                }
                Ok(Arc::new(group))
            })?
        })?;
        // If the worker already finished, schedule the frame that will publish its result.
        job.set_waker(self.redraw_waker.as_ref());
        Ok(job)
    }

    fn publish_group(&mut self, group: &PipelineGroup, frame: u64) {
        for (&pass, prepared) in &group.passes {
            if let Some(layout) = &prepared.1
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

fn create_shader(device: &wgpu::Device, shader: &CompiledMaterial3d) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("nara_custom_material_3d"),
        source: wgpu::ShaderSource::Wgsl(shader.source().into()),
    })
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../../tests/unit/gpu/extension_render_tests/pso/native_groups.rs"]
mod tests;
