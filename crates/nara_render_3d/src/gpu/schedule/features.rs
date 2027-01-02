use super::*;
use crate::gpu::{GpuResult, Required};
use crate::{FeatureFlags, FeatureHook, FeatureLocation, FeatureTextureErrorKind as ErrorKind};

#[cfg(test)]
#[path = "../../../tests/unit/gpu/feature_schedule.rs"]
mod tests;

const COLOR_STEPS: [ViewStepId; 4] = [
    OPAQUE,
    BEFORE_TRANSPARENT,
    OPAQUE_COMPOSITE,
    AFTER_TRANSPARENT,
];

pub(in crate::gpu) fn feature_stage(step: ViewStepId) -> Option<RenderFeature3dStage> {
    match step {
        OPAQUE | OPAQUE_PROJECT => Some(RenderFeature3dStage::AfterOpaque),
        BEFORE_TRANSPARENT => Some(RenderFeature3dStage::BeforeTransparent),
        OPAQUE_COMPOSITE => Some(RenderFeature3dStage::OpaqueComposite),
        AFTER_TRANSPARENT => Some(RenderFeature3dStage::AfterTransparent),
        _ => None,
    }
}

impl FeatureLocation {
    fn step(self, opaque_project: bool) -> ViewStepId {
        match self.hook {
            FeatureHook::ShadowPrepare | FeatureHook::ShadowDraw => CSM,
            FeatureHook::DepthPrepare | FeatureHook::DepthDraw => DEPTH,
            FeatureHook::Compute => SHARED_PREPARE,
            FeatureHook::Prepare | FeatureHook::Draw => {
                if self.stage == RenderFeature3dStage::AfterOpaque && opaque_project {
                    OPAQUE_PROJECT
                } else {
                    COLOR_STEPS[self.stage as usize]
                }
            }
            FeatureHook::LocalShadow => ATLAS,
            FeatureHook::Cull => CULL_MAIN,
            FeatureHook::Motion => MOTION,
            FeatureHook::Transparent => TRANSPARENT,
        }
    }

    fn execution_order(
        self,
        opaque_project: bool,
    ) -> (usize, FeatureHook, RenderFeature3dStage, usize) {
        let phase = match self.step(opaque_project) {
            CSM => 0,
            ATLAS => 1,
            CULL_MAIN => 2,
            DEPTH => 3,
            SHARED_PREPARE => 4,
            OPAQUE => 5,
            OPAQUE_PROJECT => 6,
            BEFORE_TRANSPARENT => 7,
            OPAQUE_COMPOSITE => 8,
            TRANSPARENT => 9,
            AFTER_TRANSPARENT => 10,
            _ => 11,
        };
        (phase, self.hook, self.stage, self.index)
    }
}

#[derive(Default)]
pub(in crate::gpu) struct SharedPlan {
    outputs: Vec<(GraphResourceKey, PooledTextureDescriptor)>,
    submission_textures: Vec<GraphResourceKey>,
    reads: Vec<(ViewStepId, GraphResourceKey)>,

    pub(super) motion_inputs: bool,
    pub(super) surface_writes: FeatureFlags,
    pub(in crate::gpu) metadata: crate::ViewMetadata,
    pub(in crate::gpu) order: Vec<(usize, usize)>,
    pub(in crate::gpu) stages: [StageNeeds; 4],
    pub(in crate::gpu) screen_depth: bool,
    pub(in crate::gpu) opaque_history: bool,
    opaque_project_indices: Vec<usize>,
}

impl SharedPlan {
    #[cfg(test)]
    pub(in crate::gpu) fn new(
        stages: [&[Box<dyn RenderFeature3d>]; 4],
        view: &ExtractedView,
        has_csm: bool,
    ) -> GpuResult<Self> {
        Self::with_submission_textures(stages, view, has_csm, Default::default(), |_| false)
    }

    pub(super) fn with_submission_textures(
        stages: [&[Box<dyn RenderFeature3d>]; 4],
        view: &ExtractedView,
        has_csm: bool,
        metadata: crate::ViewMetadata,
        published: impl Fn(GraphResourceKey) -> bool,
    ) -> GpuResult<Self> {
        let mut plan = Self {
            metadata,
            stages: stages.map(|features| StageNeeds::new(features, view, has_csm)),
            ..Self::default()
        };
        let mut inputs = Vec::new();
        let mut compute = Vec::new();
        for features in stages {
            for (index, feature) in features.iter().enumerate() {
                let declared = feature.descriptor();
                validate_compute_only(feature.as_ref(), declared)?;
                if !feature_active(feature.as_ref(), view, has_csm) {
                    continue;
                }
                plan.surface_writes |= declared.flags
                    & (FeatureFlags::WRITE_SURFACE_NORMALS
                        | FeatureFlags::WRITE_SURFACE_VELOCITY
                        | FeatureFlags::WRITE_REACTIVE_MASK);
                if feature.writes_bloom_mask_for_view(view) {
                    plan.surface_writes |= FeatureFlags::WRITE_BLOOM_MASK;
                }
                plan.screen_depth |= declared.flags.contains(FeatureFlags::SCREEN_DEPTH);
                plan.opaque_history |= declared.flags.contains(FeatureFlags::OPAQUE_HISTORY);
                if declared.stage == RenderFeature3dStage::AfterOpaque
                    && declared.flags.contains(FeatureFlags::OPAQUE_DEPTH)
                    && !declared.flags.contains(FeatureFlags::COMPUTE_ONLY)
                {
                    plan.opaque_project_indices.push(index);
                }
                let location = |hook| FeatureLocation {
                    feature: feature.name(),
                    stage: declared.stage,
                    hook,
                    index,
                };
                let mut runs_compute = declared.flags.contains(FeatureFlags::EARLY_COMPUTE);
                for output in declared.shared_writes {
                    let producer = location(output.hook);
                    if texture::reserved(output.key) {
                        return Err(plan
                            .metadata
                            .texture_error(output.key, producer, ErrorKind::ReservedAttachment)
                            .into());
                    }
                    // Cascade preparation may never run when all layers are reused or inactive.
                    if !matches!(
                        output.hook,
                        FeatureHook::Compute | FeatureHook::DepthPrepare | FeatureHook::Prepare
                    ) {
                        return Err(plan
                            .metadata
                            .texture_error(output.key, producer, ErrorKind::InvalidWriteHook)
                            .into());
                    }
                    if !hook_enabled(output.hook, declared.flags, has_csm) {
                        continue;
                    }
                    let Some(descriptor) = feature.texture_descriptor(view, output.key) else {
                        continue;
                    };
                    if plan.metadata.producers.contains_key(&output.key) || published(output.key) {
                        return Err(plan
                            .metadata
                            .texture_error(output.key, producer, ErrorKind::DuplicateProducer)
                            .into());
                    }
                    plan.metadata.producers.insert(output.key, producer);
                    plan.outputs.push((output.key, descriptor));
                    runs_compute |= output.hook == FeatureHook::Compute;
                }
                for input in declared
                    .shared_reads
                    .iter()
                    .filter(|input| hook_enabled(input.hook, declared.flags, has_csm))
                {
                    plan.motion_inputs |= input.hook == FeatureHook::Motion;
                    inputs.push((
                        *input,
                        location(input.hook),
                        declared.flags.contains(FeatureFlags::SHARED_SIMULATION),
                    ));
                    runs_compute |= input.hook == FeatureHook::Compute;
                }
                if runs_compute {
                    compute.push(location(FeatureHook::Compute));
                }
                feature.publish_view_metadata(view, &mut plan.metadata);
            }
        }
        let mut compute_dependencies = Vec::new();
        for (input, consumer, simulation) in inputs {
            let consumer_is_project = consumer.stage == RenderFeature3dStage::AfterOpaque
                && plan.opaque_project_indices.contains(&consumer.index);
            let Some(&producer) = plan.metadata.producers.get(&input.key) else {
                let local = [plan.metadata.field_key(input.key)];
                let keys = plan
                    .metadata
                    .scopes
                    .get(&input.key)
                    .filter(|_| simulation)
                    .map_or(local.as_slice(), Vec::as_slice);
                let mut found = false;
                for &key in keys.iter().filter(|&&key| published(key)) {
                    if !plan.submission_textures.contains(&key) {
                        plan.submission_textures.push(key);
                    }
                    plan.reads.push((consumer.step(consumer_is_project), key));
                    found = true;
                }
                if found {
                    continue;
                }
                if input.optional {
                    continue;
                }
                return Err(plan
                    .metadata
                    .texture_error(input.key, consumer, ErrorKind::MissingProducer)
                    .into());
            };
            let producer_is_project = producer.stage == RenderFeature3dStage::AfterOpaque
                && plan.opaque_project_indices.contains(&producer.index);
            if producer.hook == FeatureHook::Compute && consumer.hook == FeatureHook::Compute {
                compute_dependencies.push((input.key, producer, consumer));
            } else if producer.execution_order(producer_is_project)
                >= consumer.execution_order(consumer_is_project)
            {
                return Err(plan
                    .metadata
                    .texture_error(input.key, consumer, ErrorKind::PrematureRead)
                    .into());
            }
            plan.reads
                .push((consumer.step(consumer_is_project), input.key));
        }
        while !compute.is_empty() {
            let next = compute.iter().position(|feature| {
                !compute_dependencies
                    .iter()
                    .any(|&(_, _, consumer)| consumer == *feature)
            });
            let Some(next) = next else {
                let &(key, _, consumer) = &compute_dependencies[0];
                return Err(plan
                    .metadata
                    .texture_error(key, consumer, ErrorKind::Cycle)
                    .into());
            };
            let feature = compute.remove(next);
            compute_dependencies.retain(|&(_, producer, _)| producer != feature);
            plan.order.push((feature.stage as usize, feature.index));
        }
        plan.validate_extensions(view)?;
        Ok(plan)
    }

    fn validate_extensions(&self, view: &ExtractedView) -> GpuResult {
        for &(key, descriptor) in &self.outputs {
            let contact = key == Render3dShared::CONTACT_SHADOWS;
            if !contact && key != Render3dShared::SCREEN_INDIRECT {
                continue;
            }
            let producer = self.metadata.producers[&key];
            if let Err(kind) = validate_screen_output(view, producer.hook, descriptor, contact) {
                return Err(self.metadata.texture_error(key, producer, kind).into());
            }
        }
        if let Some(mask) = self.metadata.get::<crate::ProjectedLightMask>() {
            let compatible = self.outputs.iter().any(|&(key, descriptor)| {
                key == mask.texture
                    && self.metadata.producers[&key].hook == FeatureHook::Compute
                    && descriptor.dimension == wgpu::TextureDimension::D2
                    && descriptor.size.depth_or_array_layers == 1
                    && descriptor.sample_count == 1
                    && descriptor
                        .view_dimension
                        .is_none_or(|dimension| dimension == wgpu::TextureViewDimension::D2)
                    && descriptor
                        .usage
                        .contains(wgpu::TextureUsages::TEXTURE_BINDING)
                    && matches!(
                        descriptor.format.sample_type(None, None),
                        Some(wgpu::TextureSampleType::Float { filterable: true })
                    )
            });
            if !compatible {
                return Err(WgpuRenderError::InvalidTarget(
                    "projected light mask requires an early filterable 2D texture",
                ));
            }
        }
        if let Some(&(key, descriptor)) = self
            .outputs
            .iter()
            .find(|entry| entry.0 == crate::AtmosphereLut::TEXTURE)
        {
            let producer = self.metadata.producers[&key];
            if producer.step(false) != OPAQUE_COMPOSITE
                || producer.hook != FeatureHook::Prepare
                || descriptor.dimension != wgpu::TextureDimension::D3
                || descriptor.format != wgpu::TextureFormat::Rgba16Float
                || descriptor.sample_count != 1
                || !descriptor.usage.contains(
                    wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
                )
                || self.metadata.get::<crate::AtmosphereLut>().is_none()
            {
                return Err(WgpuRenderError::InvalidTarget(
                    "invalid atmosphere scattering LUT",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn declare(
        &self,
        graph: &mut ViewGraph<'_>,
    ) -> GpuResult<Vec<(GraphResourceKey, GraphTextureHandle)>> {
        let mut handles: Vec<_> = self
            .outputs
            .iter()
            .map(|&(key, descriptor)| (key, graph.transient(key, descriptor)))
            .collect();
        for &key in &self.submission_textures {
            let handle = graph
                .submission_texture(key)
                .required("missing world field in the submission graph")?;
            handles.push((key, handle));
        }
        Ok(handles)
    }

    pub(super) fn bindings(
        &self,
        step: ViewStepId,
        shared: &[(GraphResourceKey, GraphTextureHandle)],
    ) -> (Vec<GraphTextureHandle>, Vec<GraphTextureHandle>) {
        let (mut reads, mut writes) = (Vec::new(), Vec::new());
        for &(key, handle) in shared {
            let producer = self.metadata.producers.get(&key);
            let producer_is_project = producer.is_some_and(|p| {
                p.stage == RenderFeature3dStage::AfterOpaque
                    && self.opaque_project_indices.contains(&p.index)
            });
            if producer.is_some_and(|producer| producer.step(producer_is_project) == step) {
                writes.push(handle);
            } else if self.reads.contains(&(step, key))
                || producer.is_some() && self.stock_reads(step, key)
            {
                reads.push(handle);
            }
        }
        (reads, writes)
    }

    fn stock_reads(&self, step: ViewStepId, key: GraphResourceKey) -> bool {
        // Stock PBR bindings retain the projected mask through late features and replays.
        let cloud = self
            .metadata
            .get::<crate::ProjectedLightMask>()
            .is_some_and(|mask| mask.texture == key);
        (cloud
            || matches!(
                key,
                Render3dShared::CONTACT_SHADOWS | Render3dShared::SCREEN_INDIRECT
            ))
            && (COLOR_STEPS.contains(&step)
                || matches!(
                    step,
                    OPAQUE_PROJECT
                        | MTOON_OUTLINE
                        | SCENE_COLOR_OPAQUE
                        | TRANSPARENT_Z_WRITE
                        | TRANSPARENT_PRE_OIT
                        | TRANSPARENT
                        | SHADING_NORMALS
                        | FINAL_SHADING_NORMALS
                        | MATERIAL_REACTIVE
                        | REFLECTANCE
                ))
            // The composite installs the fog binding only for subsequent draws.
            || key == crate::AtmosphereLut::TEXTURE
                && matches!(
                    step,
                    TRANSPARENT_Z_WRITE
                        | TRANSPARENT_PRE_OIT
                        | TRANSPARENT
                        | AFTER_TRANSPARENT
                        | FINAL_SHADING_NORMALS
                        | MATERIAL_REACTIVE
                )
    }
}

fn validate_screen_output(
    view: &ExtractedView,
    hook: FeatureHook,
    descriptor: PooledTextureDescriptor,
    contact: bool,
) -> Result<(), ErrorKind> {
    use wgpu::TextureUsages as Usage;
    if hook != FeatureHook::Compute {
        return Err(ErrorKind::InvalidWriteHook);
    }
    if descriptor.dimension != wgpu::TextureDimension::D2
        || descriptor.size.depth_or_array_layers != 1
        || descriptor
            .view_dimension
            .is_some_and(|dim| dim != wgpu::TextureViewDimension::D2)
        || descriptor.view_aspect != wgpu::TextureAspect::All
    {
        return Err(ErrorKind::InvalidDimension);
    }
    if descriptor.sample_count != 1 {
        return Err(ErrorKind::InvalidSampleCount);
    }
    if descriptor.mip_level_count != 1 {
        return Err(ErrorKind::InvalidMipCount);
    }
    let format_ok = if contact {
        descriptor.format == wgpu::TextureFormat::R32Float
    } else {
        descriptor.format.sample_type(None, None)
            == Some(wgpu::TextureSampleType::Float { filterable: true })
    };
    if !format_ok {
        return Err(ErrorKind::InvalidFormat);
    }
    let usage = descriptor.usage;
    if !descriptor
        .format
        .guaranteed_format_features(wgpu::Features::empty())
        .allowed_usages
        .contains(usage)
        || (contact && !usage.contains(Usage::STORAGE_BINDING))
        || (!contact
            && (!usage.contains(Usage::TEXTURE_BINDING)
                || !usage.intersects(
                    Usage::STORAGE_BINDING | Usage::RENDER_ATTACHMENT | Usage::COPY_DST,
                )))
    {
        return Err(ErrorKind::InvalidUsage);
    }
    let viewport = view.viewport;
    if viewport
        .physical_x
        .checked_add(viewport.physical_width)
        .is_none_or(|x| x > descriptor.size.width)
        || viewport
            .physical_y
            .checked_add(viewport.physical_height)
            .is_none_or(|y| y > descriptor.size.height)
    {
        return Err(ErrorKind::InvalidExtent);
    }
    Ok(())
}

fn validate_compute_only(
    feature: &dyn RenderFeature3d,
    descriptor: crate::FeatureDescriptor,
) -> GpuResult {
    if !descriptor.flags.contains(FeatureFlags::COMPUTE_ONLY) {
        return Ok(());
    }
    let flags = descriptor.flags
        & (FeatureFlags::SCENE_COLOR
            | FeatureFlags::OPAQUE_DEPTH
            | FeatureFlags::SCENE_LIGHTING
            | FeatureFlags::DIRECTIONAL_COOKIES
            | FeatureFlags::DEPTH_PREPASS
            | FeatureFlags::CAST_SHADOWS
            | FeatureFlags::CAST_LOCAL_SHADOWS
            | FeatureFlags::WRITE_SURFACE_NORMALS
            | FeatureFlags::WRITE_SURFACE_VELOCITY
            | FeatureFlags::WRITE_REACTIVE_MASK
            | FeatureFlags::WRITE_BLOOM_MASK
            | FeatureFlags::LATE_DRAW);
    let hook = descriptor
        .shared_reads
        .iter()
        .map(|input| input.hook)
        .chain(descriptor.shared_writes.iter().map(|output| output.hook))
        .find(|hook| *hook != FeatureHook::Compute);
    if !flags.is_empty() || hook.is_some() {
        return Err(WgpuRenderError::Pass(std::sync::Arc::new(
            crate::ComputeOnlyFeatureError {
                feature: feature.name(),
                flags,
                hook,
            },
        )));
    }
    Ok(())
}

fn hook_enabled(hook: FeatureHook, flags: FeatureFlags, has_csm: bool) -> bool {
    match hook {
        FeatureHook::ShadowPrepare | FeatureHook::ShadowDraw => {
            has_csm && flags.contains(FeatureFlags::CAST_SHADOWS)
        }
        FeatureHook::DepthPrepare | FeatureHook::DepthDraw => {
            flags.contains(FeatureFlags::DEPTH_PREPASS)
        }
        _ => true,
    }
}
pub(in crate::gpu) fn feature_active(
    feature: &dyn RenderFeature3d,
    view: &ExtractedView,
    has_csm: bool,
) -> bool {
    feature.is_active_for_view(view)
        && (has_csm
            || !feature
                .descriptor()
                .flags
                .contains(crate::FeatureFlags::REQUIRE_SHADOW_CASCADES))
}

pub(in crate::gpu) fn raster_feature_active(
    feature: &dyn RenderFeature3d,
    view: &ExtractedView,
    has_csm: bool,
) -> bool {
    feature_active(feature, view, has_csm)
        && !feature
            .descriptor()
            .flags
            .contains(FeatureFlags::COMPUTE_ONLY)
}

#[derive(Clone, Copy, Default)]
pub(in crate::gpu) struct StageNeeds {
    pub active: bool,
    pub scene_color: bool,
    pub opaque_depth: bool,
    pub opaque_depth_writers: bool,
    pub scene_lighting: bool,
    pub cascades: bool,
    pub depth_prepass: bool,
}

impl StageNeeds {
    pub(in crate::gpu) fn new(
        features: &[Box<dyn RenderFeature3d>],
        view: &ExtractedView,
        has_csm: bool,
    ) -> Self {
        let mut active = false;
        let mut scene_lighting = false;
        let mut opaque_depth_writers = false;
        let flags = features
            .iter()
            .filter(|feature| raster_feature_active(feature.as_ref(), view, has_csm))
            .fold(FeatureFlags::empty(), |flags, feature| {
                active = true;
                scene_lighting |= feature.needs_scene_lighting_for_view(view);
                let f = feature.descriptor().flags;
                if !f.contains(FeatureFlags::OPAQUE_DEPTH) {
                    opaque_depth_writers = true;
                }
                flags | f
            });
        Self {
            active,
            scene_color: flags.contains(FeatureFlags::SCENE_COLOR),
            opaque_depth: flags.contains(FeatureFlags::OPAQUE_DEPTH),
            opaque_depth_writers,
            scene_lighting,
            cascades: has_csm
                && flags.intersects(
                    FeatureFlags::SHADOW_CASCADES | FeatureFlags::REQUIRE_SHADOW_CASCADES,
                ),
            depth_prepass: flags.contains(FeatureFlags::DEPTH_PREPASS),
        }
    }
}

pub(super) fn with_feature_scratch(
    graph: &mut ViewGraph<'_>,
    view: &ExtractedView,
    features: &[Box<dyn RenderFeature3d>],
    has_csm: bool,
    inputs: &[GraphTextureHandle],
) -> Vec<GraphTextureHandle> {
    with_feature_scratch_filtered(graph, view, features, has_csm, inputs, None)
}

pub(super) fn with_feature_scratch_filtered(
    graph: &mut ViewGraph<'_>,
    view: &ExtractedView,
    features: &[Box<dyn RenderFeature3d>],
    has_csm: bool,
    inputs: &[GraphTextureHandle],
    opaque_depth_filter: Option<bool>,
) -> Vec<GraphTextureHandle> {
    let capacity = ExtractedView {
        viewport: nara_render_core::ViewportRect::from_extent(graph.render_region().allocation)
            .expect("validated allocation"),
        ..*view
    };
    let mut reads = inputs.to_vec();
    reads.extend(
        features
            .iter()
            .enumerate()
            .filter(|(_, feature)| {
                raster_feature_active(feature.as_ref(), view, has_csm)
                    && opaque_depth_filter.is_none_or(|want| {
                        feature
                            .descriptor()
                            .flags
                            .contains(FeatureFlags::OPAQUE_DEPTH)
                            == want
                    })
            })
            .filter_map(|(index, feature)| {
                feature.scratch_texture(&capacity).map(|descriptor| {
                    graph.transient(texture::FEATURE_SCRATCH.indexed(index), descriptor)
                })
            }),
    );
    let scratch = &reads[inputs.len()..];
    if !scratch.is_empty() {
        // Reserve these allocations. Their contents stay private to the feature's
        // preparation and draw, both recorded inside the consuming graph node.
        graph.add_pass(PassId("3d.feature_scratch"), FEATURE_SCRATCH, &[], scratch);
    }
    reads
}
