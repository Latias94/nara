use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use nara_ecs::{Entity, World};
#[cfg(not(target_family = "wasm"))]
use nara_render_core::gpu::validate_custom_pipeline;
use nara_render_core::material::Material3dOptions;

use crate::{CameraShading3d, Material3d};

use super::{
    Alpha, CompiledMaterial3d, CustomPipelineKey, DrawPass, GpuEpoch, MaterialLayoutTier,
    MaterialPipelineKey, MeshPipeline, PassPipeline, PipelineKey, Pipelines, PreparedPipeline,
    WgpuRenderError,
    promotion::{Fence, Promotion},
};
use crate::gpu::{batch::ViewBatches, frame::validate_material_resources, scene::Scene, shadows};

#[derive(Default)]
pub(in crate::gpu) struct MaterialRequests(HashMap<Entity, MaterialRequest>);

struct MaterialRequest {
    material: Material3d,
    recorded: HashSet<PassPipeline>,
    candidate: HashSet<PassPipeline>,
    scene_color: bool,
}

impl MaterialRequests {
    pub(in crate::gpu) fn capture(
        &mut self,
        scene: &Scene,
        view: &ViewBatches,
        (format, samples): (wgpu::TextureFormat, crate::MsaaSamples),
        shadows: bool,
    ) {
        let wireframe = view.shading == CameraShading3d::Wireframe;
        let color = if wireframe {
            DrawPass::Wireframe(format, samples)
        } else {
            DrawPass::Scene(format, samples)
        };
        for batch in view.opaque().iter().chain(view.transparent()) {
            self.add(scene, batch.draw, DrawPass::Depth(samples, wireframe));
            self.add(scene, batch.draw, color);
        }
        for batch in &view.outlines {
            self.add(scene, batch.draw, DrawPass::Outline(samples));
        }
        if shadows {
            for &index in &scene.instances.order {
                let draw = &scene.instances.draws[index];
                if view.layers.intersects(draw.layers) && shadows::casts_shadow(scene, draw) {
                    self.add(scene, index, DrawPass::Shadow);
                }
            }
        }
    }

    fn add(&mut self, scene: &Scene, index: usize, pass: DrawPass) {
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
                });
            let mesh = MeshPipeline::for_draw(draw, material.alpha);
            let occluded =
                matches!(pass, DrawPass::Outline(_)) && scene.outline(index) == Some(true);
            let add = |passes: &mut HashSet<PassPipeline>, after_opaque: bool| {
                if !matches!(pass, DrawPass::Depth(..)) || !after_opaque {
                    passes.insert(PassPipeline::new(pass, mesh, occluded, after_opaque));
                }
            };
            add(&mut request.recorded, draw.after_opaque(material.alpha));
            add(
                &mut request.candidate,
                material.alpha == Alpha::Blend || custom.options().uses_scene_color,
            );
        }
    }
}

pub(super) struct ValidatedMaterial {
    material: Material3d,
    pipelines: PipelineGroup,
}

#[derive(Default)]
pub(super) struct MaterialState {
    requested: Promotion<Arc<ValidatedMaterial>>,
    expansion: Option<Expansion>,
}

struct Expansion {
    fence: Fence,
    passes: HashSet<PassPipeline>,
    promotion: Promotion<Arc<ValidatedMaterial>>,
}

pub(super) struct PipelineGroup {
    material: MaterialPipelineKey,
    passes: HashMap<PassPipeline, PreparedPipeline>,
    created: usize,
}

impl PipelineGroup {
    fn covers(&self, shader: &CompiledMaterial3d, passes: &HashSet<PassPipeline>) -> bool {
        passes
            .iter()
            .all(|pass| !pass.uses_hooks(shader) || self.passes.contains_key(pass))
    }

    pub(super) fn counts(&self) -> (usize, usize) {
        (self.created, self.passes.len() - self.created)
    }
}

#[cfg(target_family = "wasm")]
#[derive(Default)]
pub(super) struct PrewarmValidation {
    pub groups: HashMap<
        MaterialPipelineKey,
        (
            HashSet<PassPipeline>,
            PipelineGroup,
            super::promotion::Validation,
        ),
    >,
}

pub(super) enum GroupValidation<T> {
    Ready(Result<T, WgpuRenderError>),
    #[cfg(target_family = "wasm")]
    Pending(T, super::promotion::Validation),
}

pub(super) fn validate_group<T>(
    device: &wgpu::Device,
    create: impl FnOnce() -> Result<T, WgpuRenderError>,
) -> GroupValidation<T> {
    #[cfg(not(target_family = "wasm"))]
    {
        GroupValidation::Ready(validate_custom_pipeline(device, create).and_then(|result| result))
    }
    #[cfg(target_family = "wasm")]
    {
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let result = create();
        let validation = scope.pop();
        match result {
            Ok(group) => GroupValidation::Pending(
                group,
                Box::pin(async move {
                    validation.await.map_or(Ok(()), |error| {
                        Err(WgpuRenderError::Validation(error.to_string()))
                    })
                }),
            ),
            Err(error) => GroupValidation::Ready(Err(error)),
        }
    }
}

impl MaterialPipelineKey {
    pub(super) fn custom(shader: &CompiledMaterial3d) -> Self {
        let tier = shader.options().tier;
        Self {
            tier,
            custom: Some(CustomPipelineKey {
                digest: shader.digest(),
                tier,
                layout: shader.resource_layout().clone(),
            }),
            fallback: false,
        }
    }
}

pub(in crate::gpu) struct DrawPipeline {
    pub pipeline: wgpu::RenderPipeline,
    pub layout: Option<wgpu::BindGroupLayout>,
    pub tier: MaterialLayoutTier,
}

impl Pipelines {
    pub(in crate::gpu) fn capture_last_good(
        &mut self,
        world: &World,
        options: &mut HashMap<Entity, Material3dOptions>,
    ) {
        self.promotions
            .retain(|entity, _| world.get::<Material3d>(*entity).is_some());
        options.extend(self.promotions.iter().filter_map(|(&entity, state)| {
            let (_, active) = state.requested.active.as_ref()?;
            Some((entity, active.material.options()))
        }));
    }

    pub(in crate::gpu) fn clear_material_groups(&mut self) {
        self.promotions.clear();
        self.material_selection.clear();
    }

    pub(in crate::gpu) fn select_groups(
        &mut self,
        requests: MaterialRequests,
        epoch: GpuEpoch,
        frame: u64,
    ) {
        if self.epoch != Some(epoch) {
            self.clear_material_groups();
            self.epoch = Some(epoch);
        }
        for (entity, request) in requests.0 {
            let fence = Fence {
                epoch,
                entity,
                generation: request.material.material_gen(),
                digest: request.material.digest(),
            };
            let mut state = self.promotions.remove(&entity).unwrap_or_default();
            state.requested.request(fence);
            let previous = state.requested.active.clone();
            let existing = previous
                .as_ref()
                .filter(|(old, _)| *old == fence)
                .map(|(_, group)| group.as_ref());
            self.advance_material_group(
                &mut state.requested,
                fence,
                &request.material,
                &request.candidate,
                existing,
                frame,
            );
            // A scene-color transition changes graph edges and the depth comparison.
            // Use the old group for this graph and the promoted group on the next graph.
            let render_group =
                state
                    .requested
                    .active
                    .as_ref()
                    .and_then(|(active_fence, active)| {
                        if active.material.options().uses_scene_color == request.scene_color {
                            Some((*active_fence, Arc::clone(active)))
                        } else {
                            previous
                        }
                    });
            if let Some((active_fence, group)) = render_group {
                let selected = if group
                    .pipelines
                    .covers(group.material.shader(), &request.recorded)
                {
                    state.expansion = None;
                    Some(group)
                } else if active_fence != fence {
                    self.expand_last_good(&mut state, active_fence, group, &request.recorded, frame)
                } else {
                    // The candidate for this generation already handles these new passes.
                    state.expansion = None;
                    None
                };
                if let Some(group) = selected {
                    self.material_selection.insert(entity, group);
                }
            } else {
                state.expansion = None;
            }
            self.promotions.insert(entity, state);
        }
    }

    fn advance_material_group(
        &mut self,
        promotion: &mut Promotion<Arc<ValidatedMaterial>>,
        fence: Fence,
        material: &Material3d,
        passes: &HashSet<PassPipeline>,
        existing: Option<&ValidatedMaterial>,
        frame: u64,
    ) {
        let mut promoted = false;
        if promotion.needs_candidate(|group| group.pipelines.covers(material.shader(), passes)) {
            let device = self.device.clone();
            let candidate = validate_group(&device, || {
                let pipelines = self.create_custom_group(
                    material.shader(),
                    passes,
                    existing.map(|group| &group.pipelines),
                    frame,
                )?;
                validate_material_resources(material, &device.limits())?;
                Ok(Arc::new(ValidatedMaterial {
                    material: material.clone(),
                    pipelines,
                }))
            });
            match candidate {
                GroupValidation::Ready(result) => promoted = promotion.finish(fence, result),
                #[cfg(target_family = "wasm")]
                GroupValidation::Pending(group, validation) => {
                    promotion.start(fence, group, validation)
                }
            }
        }
        promoted |= promotion.poll();
        if promoted && let Some((_, active)) = &promotion.active {
            self.publish_group(&active.pipelines, frame);
        }
    }

    fn expand_last_good(
        &mut self,
        state: &mut MaterialState,
        fence: Fence,
        group: Arc<ValidatedMaterial>,
        passes: &HashSet<PassPipeline>,
        frame: u64,
    ) -> Option<Arc<ValidatedMaterial>> {
        // A view may request a new format, sample count, or pass while a replacement is
        // pending or rejected. Validate the missing variants using the admitted shader.
        if !state
            .expansion
            .as_ref()
            .is_some_and(|expansion| expansion.fence == fence && expansion.passes == *passes)
        {
            let mut promotion = Promotion::default();
            promotion.request(fence);
            state.expansion = Some(Expansion {
                fence,
                passes: passes.clone(),
                promotion,
            });
        }
        let expansion = state.expansion.as_mut()?;
        self.advance_material_group(
            &mut expansion.promotion,
            fence,
            &group.material,
            passes,
            Some(&group),
            frame,
        );
        let (_, expanded) = expansion.promotion.active.take()?;
        if state
            .requested
            .active
            .as_ref()
            .is_some_and(|(active, _)| *active == fence)
        {
            state.requested.active = Some((fence, Arc::clone(&expanded)));
        }
        state.expansion = None;
        Some(expanded)
    }

    pub(in crate::gpu) fn rejection(&self, entity: Entity) -> Option<&WgpuRenderError> {
        self.promotions.get(&entity)?.requested.rejection.as_ref()
    }

    fn active_for_frame(&self, entity: Entity) -> Option<&ValidatedMaterial> {
        self.material_selection.get(&entity).map(Arc::as_ref)
    }

    pub(in crate::gpu) fn selected_material(&self, entity: Entity) -> Option<&Material3d> {
        Some(&self.active_for_frame(entity)?.material)
    }

    pub(in crate::gpu) fn draw(
        &mut self,
        kind: PassPipeline,
        entity: Entity,
        (requested_tier, custom): (MaterialLayoutTier, bool),
        frame: u64,
    ) -> Result<DrawPipeline, WgpuRenderError> {
        let mut tier = requested_tier;
        if custom && let Some(active) = self.active_for_frame(entity) {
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
                });
            }
        }
        let (pipeline, layout) = self.fallback(kind, tier, custom, frame)?;
        Ok(DrawPipeline {
            pipeline,
            layout,
            tier,
        })
    }

    fn create_custom_group(
        &mut self,
        shader: &CompiledMaterial3d,
        passes: &HashSet<PassPipeline>,
        existing: Option<&PipelineGroup>,
        frame: u64,
    ) -> Result<PipelineGroup, WgpuRenderError> {
        let mut group = self.create_group(
            MaterialPipelineKey::custom(shader),
            Some(shader),
            passes.iter().copied().filter(|pass| {
                pass.uses_hooks(shader)
                    && existing.is_none_or(|group| !group.passes.contains_key(pass))
            }),
            frame,
        )?;
        if let Some(existing) = existing {
            group.passes.extend(
                existing
                    .passes
                    .iter()
                    .map(|(&pass, prepared)| (pass, prepared.clone())),
            );
        }
        Ok(group)
    }

    pub(super) fn create_group(
        &mut self,
        material: MaterialPipelineKey,
        shader: Option<&CompiledMaterial3d>,
        passes: impl IntoIterator<Item = PassPipeline>,
        frame: u64,
    ) -> Result<PipelineGroup, WgpuRenderError> {
        let mut pipelines = HashMap::new();
        let mut missing = Vec::new();
        for pass in passes {
            let key = PipelineKey(pass, material.clone());
            if let Some(pipeline) = self.cache(pass).resident(&key, frame) {
                pipelines.insert(pass, pipeline);
            } else {
                missing.push(pass);
            }
        }
        let created = missing.len();
        if created != 0 {
            let (shader, layout) = if let Some(shader) = shader {
                let layout = self.custom_layout(shader.resource_layout(), frame)?;
                (
                    self.device
                        .create_shader_module(wgpu::ShaderModuleDescriptor {
                            label: Some("nara_custom_material_3d"),
                            source: wgpu::ShaderSource::Wgsl(shader.source().into()),
                        }),
                    layout,
                )
            } else {
                (self.stock_shader(material.tier, material.fallback), None)
            };
            for pass in missing {
                let pipeline = self.create_pipeline(pass, material.tier, &shader, layout.as_ref());
                pipelines.insert(pass, (pipeline, layout.clone()));
            }
        }
        Ok(PipelineGroup {
            material,
            passes: pipelines,
            created,
        })
    }

    pub(super) fn publish_group(&mut self, group: &PipelineGroup, frame: u64) {
        for (&pass, prepared) in &group.passes {
            if let Some(layout) = &prepared.1
                && let Some(custom) = &group.material.custom
                && self.custom_layouts.len() < 1024
            {
                self.custom_layouts
                    .insert(custom.layout.clone(), (layout.clone(), frame));
            }
            let key = PipelineKey(pass, group.material.clone());
            let _ = self
                .cache(pass)
                .get_or_try_create(key, frame, |_| Ok(prepared.clone()));
        }
    }
}
