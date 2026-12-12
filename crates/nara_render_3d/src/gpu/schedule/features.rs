use super::*;

const COMPOSITE_STAGE: usize = RenderFeature3dStage::OpaqueComposite as usize;

pub(in crate::gpu) fn feature_stage(step: ViewStepId) -> Option<RenderFeature3dStage> {
    match step {
        OPAQUE => Some(RenderFeature3dStage::AfterOpaque),
        BEFORE_TRANSPARENT => Some(RenderFeature3dStage::BeforeTransparent),
        OPAQUE_COMPOSITE => Some(RenderFeature3dStage::OpaqueComposite),
        AFTER_TRANSPARENT => Some(RenderFeature3dStage::AfterTransparent),
        _ => None,
    }
}

#[derive(Default)]
pub(in crate::gpu) struct SharedPlan {
    outputs: Vec<(GraphResourceKey, PooledTextureDescriptor, bool)>,
    pub(in crate::gpu) metadata: crate::ViewMetadata,
    pub(in crate::gpu) order: Vec<(usize, usize)>,
    pub(in crate::gpu) stages: [StageNeeds; 4],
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
        let mut pending = Vec::new();
        for (stage, features) in stages.iter().enumerate() {
            for (index, feature) in features.iter().enumerate() {
                if !feature_active(feature.as_ref(), view, has_csm) {
                    continue;
                }
                let declared = feature.descriptor();
                let late = stage == COMPOSITE_STAGE;
                let mut writes = Vec::new();
                for &key in declared.shared_writes {
                    let Some(descriptor) = feature.texture_descriptor(view, key) else {
                        continue;
                    };
                    if plan.outputs.iter().any(|entry| entry.0 == key) {
                        return Err(WgpuRenderError::InvalidTarget(
                            "duplicate 3D shared texture producer",
                        ));
                    }
                    plan.outputs.push((key, descriptor, late));
                    writes.push(key);
                }
                feature.publish_view_metadata(view, &mut plan.metadata);
                if !writes.is_empty()
                    || declared.flags.contains(crate::FeatureFlags::EARLY_COMPUTE)
                    || late
                {
                    pending.push(((stage, index), declared.shared_reads, writes));
                }
            }
        }
        plan.validate_extensions()?;
        let mut ready = Vec::new();
        let (late, mut early): (Vec<_>, Vec<_>) = pending
            .into_iter()
            .partition(|((stage, _), _, _)| *stage == COMPOSITE_STAGE);
        let available = |inputs: &[GraphResourceKey], ready: &[GraphResourceKey]| {
            inputs
                .iter()
                .all(|key| ready.contains(key) || !plan.outputs.iter().any(|entry| entry.0 == *key))
        };
        while !early.is_empty() {
            let index = early
                .iter()
                .position(|(_, inputs, _)| available(inputs, &ready))
                .ok_or(WgpuRenderError::InvalidTarget(
                    "unavailable early 3D shared texture dependency",
                ))?;
            let (feature, _, writes) = early.remove(index);
            ready.extend(writes);
            plan.order.push(feature);
        }
        for (_, inputs, writes) in late {
            if !available(inputs, &ready) {
                return Err(WgpuRenderError::InvalidTarget(
                    "unavailable 3D composite texture dependency",
                ));
            }
            ready.extend(writes);
        }
        Ok(plan)
    }

    fn validate_extensions(&self) -> Result<(), WgpuRenderError> {
        if let Some(mask) = self.metadata.get::<crate::ProjectedLightMask>() {
            let compatible = self.outputs.iter().any(|&(key, descriptor, late)| {
                key == mask.texture
                    && !late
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
        if let Some(&(_, descriptor, late)) = self
            .outputs
            .iter()
            .find(|entry| entry.0 == crate::AtmosphereLut::TEXTURE)
            && (!late
                || descriptor.dimension != wgpu::TextureDimension::D3
                || descriptor.format != wgpu::TextureFormat::Rgba16Float
                || descriptor.sample_count != 1
                || !descriptor.usage.contains(
                    wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
                )
                || self.metadata.get::<crate::AtmosphereLut>().is_none())
        {
            return Err(WgpuRenderError::InvalidTarget(
                "invalid atmosphere scattering LUT",
            ));
        }
        Ok(())
    }

    pub(super) fn declare(&self, graph: &mut ViewGraph<'_>) -> Vec<GraphTextureHandle> {
        let mut shared: Vec<_> = self
            .outputs
            .iter()
            .map(|&(key, descriptor, _)| graph.transient(key, descriptor))
            .collect();
        if !shared.is_empty() {
            graph.add_pass(PassId("3d.shared_reserve"), SHARED_RESERVE, &[], &shared);
        }
        if !self.order.is_empty() {
            let reserved = shared.clone();
            let written = self.advance_versions(graph, &mut shared, false);
            graph.add_pass(
                PassId("3d.shared_prepare"),
                SHARED_PREPARE,
                &reserved,
                &written,
            );
        }
        shared
    }

    pub(super) fn advance_versions(
        &self,
        graph: &mut ViewGraph<'_>,
        shared: &mut [GraphTextureHandle],
        composite: bool,
    ) -> Vec<GraphTextureHandle> {
        shared
            .iter_mut()
            .zip(&self.outputs)
            .filter_map(|(id, &(_, _, late))| {
                (late == composite).then(|| {
                    *id = graph.next_version(*id);
                    *id
                })
            })
            .collect()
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
        let mut needs = Self::default();
        for feature in features
            .iter()
            .filter(|f| feature_active(f.as_ref(), view, has_csm))
        {
            needs.active = true;
            needs.scene_color |= feature
                .descriptor()
                .flags
                .contains(crate::FeatureFlags::SCENE_COLOR);
            needs.opaque_depth |= feature
                .descriptor()
                .flags
                .contains(crate::FeatureFlags::OPAQUE_DEPTH);
            needs.scene_lighting |= feature
                .descriptor()
                .flags
                .contains(crate::FeatureFlags::SCENE_LIGHTING);
            needs.cascades |= has_csm
                && (feature
                    .descriptor()
                    .flags
                    .contains(crate::FeatureFlags::SHADOW_CASCADES)
                    || feature
                        .descriptor()
                        .flags
                        .contains(crate::FeatureFlags::REQUIRE_SHADOW_CASCADES));
            needs.depth_prepass |= feature
                .descriptor()
                .flags
                .contains(crate::FeatureFlags::DEPTH_PREPASS);
        }
        needs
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
