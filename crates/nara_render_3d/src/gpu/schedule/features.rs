use super::*;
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
        OPAQUE => Some(RenderFeature3dStage::AfterOpaque),
        BEFORE_TRANSPARENT => Some(RenderFeature3dStage::BeforeTransparent),
        OPAQUE_COMPOSITE => Some(RenderFeature3dStage::OpaqueComposite),
        AFTER_TRANSPARENT => Some(RenderFeature3dStage::AfterTransparent),
        _ => None,
    }
}

impl FeatureLocation {
    fn step(self) -> ViewStepId {
        match self.hook {
            FeatureHook::ShadowPrepare | FeatureHook::ShadowDraw => CSM,
            FeatureHook::DepthPrepare | FeatureHook::DepthDraw => DEPTH,
            FeatureHook::Compute => SHARED_PREPARE,
            FeatureHook::Prepare | FeatureHook::Draw => COLOR_STEPS[self.stage as usize],
        }
    }

    fn execution_order(self) -> (usize, FeatureHook, RenderFeature3dStage, usize) {
        let phase = match self.step() {
            CSM => 0,
            DEPTH => 1,
            SHARED_PREPARE => 2,
            _ => 3 + self.stage as usize,
        };
        (phase, self.hook, self.stage, self.index)
    }
}

#[derive(Default)]
pub(in crate::gpu) struct SharedPlan {
    outputs: Vec<(GraphResourceKey, PooledTextureDescriptor)>,
    reads: Vec<(ViewStepId, GraphResourceKey)>,
    pub(in crate::gpu) metadata: crate::ViewMetadata,
    pub(in crate::gpu) order: Vec<(usize, usize)>,
    pub(in crate::gpu) stages: [StageNeeds; 4],
    pub(in crate::gpu) screen_depth: bool,
    pub(in crate::gpu) opaque_history: bool,
}

impl SharedPlan {
    pub(in crate::gpu) fn new(
        stages: [&[Box<dyn RenderFeature3d>]; 4],
        view: &ExtractedView,
        has_csm: bool,
    ) -> Result<Self, WgpuRenderError> {
        let mut plan = Self {
            stages: stages.map(|features| StageNeeds::new(features, view, has_csm)),
            ..Self::default()
        };
        let mut inputs = Vec::new();
        let mut compute = Vec::new();
        for features in stages {
            for (index, feature) in features.iter().enumerate() {
                if !feature_active(feature.as_ref(), view, has_csm) {
                    continue;
                }
                let declared = feature.descriptor();
                plan.screen_depth |= declared.flags.contains(FeatureFlags::SCREEN_DEPTH);
                plan.opaque_history |= declared.flags.contains(FeatureFlags::OPAQUE_HISTORY);
                let location = |hook| FeatureLocation {
                    feature: feature.name(),
                    stage: declared.stage,
                    hook,
                    index,
                };
                let mut runs_compute = declared.flags.contains(FeatureFlags::EARLY_COMPUTE);
                for output in declared
                    .shared_writes
                    .iter()
                    .filter(|output| hook_enabled(output.hook, declared.flags, has_csm))
                {
                    let producer = location(output.hook);
                    if matches!(
                        output.hook,
                        FeatureHook::ShadowDraw | FeatureHook::DepthDraw | FeatureHook::Draw
                    ) {
                        return Err(plan
                            .metadata
                            .texture_error(output.key, producer, ErrorKind::InvalidWriteHook)
                            .into());
                    }
                    let Some(descriptor) = feature.texture_descriptor(view, output.key) else {
                        continue;
                    };
                    if plan.metadata.producers.contains_key(&output.key) {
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
                    inputs.push((*input, location(input.hook)));
                    runs_compute |= input.hook == FeatureHook::Compute;
                }
                if runs_compute {
                    compute.push(location(FeatureHook::Compute));
                }
                feature.publish_view_metadata(view, &mut plan.metadata);
            }
        }
        let mut compute_dependencies = Vec::new();
        for (input, consumer) in inputs {
            let Some(&producer) = plan.metadata.producers.get(&input.key) else {
                if input.optional {
                    continue;
                }
                return Err(plan
                    .metadata
                    .texture_error(input.key, consumer, ErrorKind::MissingProducer)
                    .into());
            };
            if producer.hook == FeatureHook::Compute && consumer.hook == FeatureHook::Compute {
                compute_dependencies.push((input.key, producer, consumer));
            } else if producer.execution_order() >= consumer.execution_order() {
                return Err(plan
                    .metadata
                    .texture_error(input.key, consumer, ErrorKind::PrematureRead)
                    .into());
            }
            plan.reads.push((consumer.step(), input.key));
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
        plan.validate_extensions()?;
        Ok(plan)
    }

    fn validate_extensions(&self) -> Result<(), WgpuRenderError> {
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
            if producer.step() != OPAQUE_COMPOSITE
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
    ) -> Vec<(GraphResourceKey, GraphTextureHandle)> {
        self.outputs
            .iter()
            .map(|&(key, descriptor)| (key, graph.transient(key, descriptor)))
            .collect()
    }

    pub(super) fn bindings(
        &self,
        step: ViewStepId,
        shared: &[(GraphResourceKey, GraphTextureHandle)],
    ) -> (Vec<GraphTextureHandle>, Vec<GraphTextureHandle>) {
        let (mut reads, mut writes) = (Vec::new(), Vec::new());
        for &(key, handle) in shared {
            if self.metadata.producers[&key].step() == step {
                writes.push(handle);
            } else if self.reads.contains(&(step, key)) || self.stock_reads(step, key) {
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
                    SCENE_COLOR_OPAQUE | TRANSPARENT | SHADING_NORMALS | REFLECTANCE
                ))
            || key == crate::AtmosphereLut::TEXTURE
                && matches!(step, TRANSPARENT | AFTER_TRANSPARENT | SHADING_NORMALS)
    }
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

#[derive(Clone, Copy, Default)]
pub(in crate::gpu) struct StageNeeds {
    pub active: bool,
    pub scene_color: bool,
    pub opaque_depth: bool,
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
        let flags = features
            .iter()
            .filter(|feature| {
                feature_active(feature.as_ref(), view, has_csm)
                    && !feature
                        .descriptor()
                        .flags
                        .contains(FeatureFlags::COMPUTE_ONLY)
            })
            .fold(FeatureFlags::empty(), |flags, feature| {
                active = true;
                flags | feature.descriptor().flags
            });
        Self {
            active,
            scene_color: flags.contains(FeatureFlags::SCENE_COLOR),
            opaque_depth: flags.contains(FeatureFlags::OPAQUE_DEPTH),
            scene_lighting: flags.contains(FeatureFlags::SCENE_LIGHTING),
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
    let mut reads = inputs.to_vec();
    reads.extend(
        features
            .iter()
            .enumerate()
            .filter(|(_, feature)| feature_active(feature.as_ref(), view, has_csm))
            .filter_map(|(index, feature)| {
                feature.scratch_texture(view).map(|descriptor| {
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
