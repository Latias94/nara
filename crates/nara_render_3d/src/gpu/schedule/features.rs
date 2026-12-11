use super::*;

const COMPOSITE_STAGE: usize = RenderFeature3dStage::OpaqueComposite as usize;

pub(in crate::gpu) fn feature_stage(step: u8) -> Option<RenderFeature3dStage> {
    match step {
        OPAQUE => Some(RenderFeature3dStage::AfterOpaque),
        BEFORE_TRANSPARENT => Some(RenderFeature3dStage::BeforeTransparent),
        OPAQUE_COMPOSITE => Some(RenderFeature3dStage::OpaqueComposite),
        AFTER_TRANSPARENT => Some(RenderFeature3dStage::AfterTransparent),
        _ => None,
    }
}

#[derive(Clone, Default)]
pub(in crate::gpu) struct SharedPlan {
    outputs: Vec<(&'static str, PooledTextureDescriptor, bool)>,
    pub(in crate::gpu) fog_range: [f32; 4],
    pub(in crate::gpu) order: Vec<(usize, usize)>,
}

impl SharedPlan {
    pub(in crate::gpu) fn new(
        stages: [&[Box<dyn RenderFeature3d>]; 4],
        view: &ExtractedView,
        has_csm: bool,
    ) -> Result<Self, WgpuRenderError> {
        let mut plan = Self::default();
        let mut pending = Vec::new();
        for (stage, features) in stages.iter().enumerate() {
            for (index, feature) in features.iter().enumerate() {
                if !feature_active(feature.as_ref(), view, has_csm) {
                    continue;
                }
                let outputs = feature.shared_texture_outputs(view);
                let late = stage == COMPOSITE_STAGE;
                if outputs.is_empty() && feature.shared_texture_inputs().is_empty() {
                    continue;
                }
                for &(label, descriptor) in &outputs {
                    if plan.outputs.iter().any(|entry| entry.0 == label) {
                        return Err(WgpuRenderError::InvalidTarget(
                            "duplicate 3D shared texture producer",
                        ));
                    }
                    if label == crate::CLOUD_SHADOW_LABEL
                        && (descriptor.dimension != wgpu::TextureDimension::D2
                            || descriptor.size.depth_or_array_layers != 1
                            || descriptor.sample_count != 1
                            || descriptor.view_dimension.is_some_and(|dimension| {
                                dimension != wgpu::TextureViewDimension::D2
                            })
                            || !descriptor
                                .usage
                                .contains(wgpu::TextureUsages::TEXTURE_BINDING)
                            || !matches!(
                                descriptor.format.sample_type(None, None),
                                Some(wgpu::TextureSampleType::Float { filterable: true })
                            ))
                    {
                        return Err(WgpuRenderError::InvalidTarget(
                            "cloud shadow requires a filterable 2D texture",
                        ));
                    }
                    if label == Render3dShared::FROXEL_FOG_LABEL {
                        if !late
                            || descriptor.dimension != wgpu::TextureDimension::D3
                            || descriptor.format != wgpu::TextureFormat::Rgba16Float
                            || descriptor.sample_count != 1
                            || !descriptor
                                .usage
                                .contains(wgpu::TextureUsages::STORAGE_BINDING)
                        {
                            return Err(WgpuRenderError::InvalidTarget(
                                "invalid 3D froxel fog LUT",
                            ));
                        }
                        plan.fog_range = feature.froxel_fog_range(view).ok_or(
                            WgpuRenderError::InvalidTarget("missing 3D froxel fog range"),
                        )?;
                    }
                    plan.outputs.push((label, descriptor, late));
                }
                pending.push(((stage, index), feature.shared_texture_inputs(), outputs));
            }
        }
        let mut ready = Vec::new();
        // Composite-stage producers run in registration order after all early producers.
        let (late, mut early): (Vec<_>, Vec<_>) = pending
            .into_iter()
            .partition(|((stage, _), _, _)| *stage == COMPOSITE_STAGE);
        while !early.is_empty() {
            let index = early
                .iter()
                .position(|(_, inputs, _)| {
                    inputs.iter().all(|label| {
                        ready.contains(label) || !plan.outputs.iter().any(|entry| entry.0 == *label)
                    })
                })
                .ok_or(WgpuRenderError::InvalidTarget(
                    "unavailable early 3D shared texture dependency",
                ))?;
            let (feature, _, outputs) = early.remove(index);
            ready.extend(outputs.into_iter().map(|entry| entry.0));
            plan.order.push(feature);
        }
        for (_, inputs, outputs) in late {
            if inputs.iter().any(|label| {
                !ready.contains(label) && plan.outputs.iter().any(|entry| entry.0 == *label)
            }) {
                return Err(WgpuRenderError::InvalidTarget(
                    "unavailable 3D composite texture dependency",
                ));
            }
            ready.extend(outputs.into_iter().map(|entry| entry.0));
        }
        Ok(plan)
    }

    pub(super) fn declare(&self, graph: &mut ViewGraph<'_>) -> Vec<ResourceId> {
        let mut shared: Vec<_> = self
            .outputs
            .iter()
            .map(|&(label, descriptor, _)| graph.transient(label, descriptor))
            .collect();
        if !shared.is_empty() {
            graph.add_pass(PassId("3d.shared_reserve"), SHARED_RESERVE, &[], &shared);
        }
        if !self.order.is_empty() {
            let mut written = Vec::new();
            let reserved = shared.clone();
            for (id, &(_, _, late)) in shared.iter_mut().zip(&self.outputs) {
                if !late {
                    *id = graph.next_version(*id);
                    written.push(*id);
                }
            }
            graph.add_pass(
                PassId("3d.shared_prepare"),
                SHARED_PREPARE,
                &reserved,
                &written,
            );
        }
        shared
    }

    pub(super) fn write_composite(
        &self,
        graph: &mut ViewGraph<'_>,
        shared: &mut [ResourceId],
        writes: &mut Vec<ResourceId>,
    ) {
        for (id, &(_, _, late)) in shared.iter_mut().zip(&self.outputs) {
            if late {
                *id = graph.next_version(*id);
                writes.push(*id);
            }
        }
    }

    pub(in crate::gpu) fn textures<'a>(
        &self,
        graph: nara_render_core::gpu::GraphPass<'a>,
        scratch_count: usize,
    ) -> Result<Vec<crate::render_feature::SharedTexture<'a>>, WgpuRenderError> {
        if self.outputs.is_empty() {
            return Ok(Vec::new());
        }
        let count = (0..).take_while(|&index| graph.read(index).is_ok()).count();
        let start = count
            .checked_sub(self.outputs.len() + scratch_count)
            .ok_or(WgpuRenderError::InvalidTarget("missing 3D shared textures"))?;
        self.outputs
            .iter()
            .enumerate()
            .map(|(index, &(label, _, _))| {
                let index = start + index;
                let view = graph.read(index)?.target.view;
                let residency =
                    graph
                        .read_residency(index)
                        .ok_or(WgpuRenderError::InvalidTarget(
                            "3D shared texture must be pooled",
                        ))?;
                Ok((label, view, residency))
            })
            .collect()
    }
}

pub(in crate::gpu) fn cloud_projection(
    stages: [&[Box<dyn RenderFeature3d>]; 4],
    view: &ExtractedView,
    has_csm: bool,
) -> Option<crate::CloudShadowProjection> {
    stages
        .into_iter()
        .flatten()
        .filter(|feature| feature_active(feature.as_ref(), view, has_csm))
        .find(|feature| {
            feature
                .shared_texture_outputs(view)
                .iter()
                .any(|entry| entry.0 == crate::CLOUD_SHADOW_LABEL)
        })
        .and_then(|feature| feature.cloud_shadow_projection(view))
}

pub(in crate::gpu) fn scratch_count(
    features: &[Box<dyn RenderFeature3d>],
    view: &ExtractedView,
    has_csm: bool,
) -> usize {
    features
        .iter()
        .filter(|feature| {
            feature_active(feature.as_ref(), view, has_csm)
                && feature.scratch_texture(view).is_some()
        })
        .count()
}

pub(in crate::gpu) fn feature_active(
    feature: &dyn RenderFeature3d,
    view: &ExtractedView,
    has_csm: bool,
) -> bool {
    feature.is_active_for_view(view) && (has_csm || !feature.requires_shadow_cascades())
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
            needs.scene_color |= feature.needs_scene_color();
            needs.opaque_depth |= feature.needs_opaque_depth();
            needs.scene_lighting |= feature.needs_scene_lighting();
            needs.cascades |=
                has_csm && (feature.needs_shadow_cascades() || feature.requires_shadow_cascades());
            needs.depth_prepass |= feature.participates_in_depth_prepass();
        }
        needs
    }
}

pub(super) fn with_feature_scratch(
    graph: &mut ViewGraph<'_>,
    view: &ExtractedView,
    features: &[Box<dyn RenderFeature3d>],
    has_csm: bool,
    inputs: &[ResourceId],
) -> Vec<ResourceId> {
    let mut reads = inputs.to_vec();
    reads.extend(
        features
            .iter()
            .filter(|feature| feature_active(feature.as_ref(), view, has_csm))
            .filter_map(|feature| feature.scratch_texture(view))
            .map(|descriptor| graph.transient("3d.feature_scratch", descriptor)),
    );
    let scratch = &reads[inputs.len()..];
    if !scratch.is_empty() {
        // Reserve these allocations. Their contents stay private to the feature's
        // preparation and draw, both recorded inside the consuming graph node.
        graph.add_pass(PassId("3d.feature_scratch"), FEATURE_SCRATCH, &[], scratch);
    }
    reads
}
