//! Feature hooks, scratch inputs and stage recording.

use super::*;

pub(in crate::gpu) struct FeatureStageRecord<'a> {
    pub(in crate::gpu) csm: Option<&'a crate::gpu::shadows::Depth>,
    pub(in crate::gpu) label: &'static str,
    pub(in crate::gpu) resolves: bool,
    pub(in crate::gpu) resolve_store: wgpu::StoreOp,
    pub(in crate::gpu) read_only_depth: bool,
    pub(in crate::gpu) scene_lighting: Option<(&'a wgpu::BindGroupLayout, &'a wgpu::BindGroup)>,
    pub(in crate::gpu) light_cookies: Option<crate::RenderFeature3dLightCookies<'a>>,
}

pub(in crate::gpu) fn feature_uses_directional_cookies(
    features: &[Box<dyn RenderFeature3d>],
    view: &nara_render_core::ExtractedView,
    has_csm: bool,
) -> bool {
    features.iter().any(|feature| {
        feature
            .descriptor()
            .flags
            .contains(crate::FeatureFlags::DIRECTIONAL_COOKIES)
            && schedule::feature_active(feature.as_ref(), view, has_csm)
    })
}

pub(in crate::gpu) fn record_feature_stage_filtered(
    context: &mut RenderPassContext<'_>,
    graph: ViewPassResources<'_>,
    stage: FeatureStageRecord<'_>,
    feature_base: FeatureViewBase<'_>,
    features: &mut [Box<dyn RenderFeature3d>],
    metadata: &mut ViewMetadata,
    opaque_depth_filter: Option<bool>,
) -> GpuResult {
    let mut attachments = ColorAttachments::new(
        graph,
        stage.resolves,
        wgpu::LoadOp::Load,
        !stage.read_only_depth,
        OpaqueMrt::COLOR,
    )?;
    attachments.resolve_store = stage.resolve_store;
    let snapshot = |key| graph.has_read(key).then(|| graph.read(key)).transpose();
    let color = snapshot(texture::OPAQUE_COLOR)?;
    let depth = snapshot(texture::DEPTH_SNAPSHOT)?;
    let shadow = stage.csm;
    let mut view = feature_base.build(
        attachments.color.format,
        color.map(|texture| texture.target.view),
        depth.map(|texture| texture.target.view),
        shadow.map(|d| &d.view),
    );
    if stage.read_only_depth {
        view.raster_depth = Some(attachments.depth);
        view.raster_depth_residency = graph.read(texture::DEPTH)?.allocation_id;
    }
    view.opaque_scene_color_residency = color.and_then(|texture| texture.allocation_id);
    view.opaque_depth_residency = depth.and_then(|texture| texture.allocation_id);
    view.shadow_cascades_residency = shadow.map(|d| d.id.id());
    crate::gpu::screen_lighting::feature_inputs(&mut view, graph)?;
    view.scene_lighting_group = stage.scene_lighting.map(|(_, group)| group);
    view.light_cookies = stage.light_cookies;
    prepare_features_filtered(
        context,
        &view,
        features,
        graph,
        metadata,
        stage.scene_lighting.map(|(layout, _)| layout),
        opaque_depth_filter,
    )?;
    let mut pass = attachments.begin(context, stage.label);
    draw_features_filtered(
        &mut pass,
        &view,
        features,
        graph,
        metadata,
        opaque_depth_filter,
    )
}

/// Feature slots are global for stability tracking, but blackboard indices are stage-local.
pub(in crate::gpu) struct FeatureOperation<'a, 'view, 'features> {
    pub(in crate::gpu) features: &'a mut [FeatureSlice<'features>],
    pub(in crate::gpu) metadata: &'a mut crate::ViewMetadata,
    pub(in crate::gpu) graph: ViewPassResources<'view>,
    pub(in crate::gpu) camera: &'a crate::RenderFeature3dView<'view>,
}

impl FeatureOperation<'_, '_, '_> {
    pub(in crate::gpu) fn visit(
        &mut self,
        hook: FeatureHook,
        enabled: impl Fn(usize, &dyn crate::RenderFeature3d) -> bool,
        mut call: impl FnMut(
            &mut dyn crate::RenderFeature3d,
            &mut crate::ViewBlackboard<'_, '_>,
        ) -> GpuResult,
    ) -> GpuResult {
        for (slot, (index, feature)) in self
            .features
            .iter_mut()
            .flat_map(|stage| stage.iter_mut().enumerate())
            .enumerate()
        {
            if enabled(slot, feature.as_ref()) {
                let mut board = crate::ViewBlackboard::new(
                    self.metadata,
                    self.graph,
                    self.camera,
                    feature.as_ref(),
                    index,
                    hook,
                );
                call(feature.as_mut(), &mut board)?;
            }
        }
        Ok(())
    }

    pub(super) fn color_filtered(
        &mut self,
        hook: FeatureHook,
        opaque_depth_filter: Option<bool>,
        mut call: impl FnMut(&mut dyn RenderFeature3d, &mut ViewBlackboard<'_, '_>) -> GpuResult,
    ) -> GpuResult {
        let view = self.camera;
        let active = |_: usize, f: &dyn RenderFeature3d| {
            schedule::raster_feature_active(f, view.view, view.shadow_cascades.is_some())
                && opaque_depth_filter.is_none_or(|want| {
                    f.descriptor()
                        .flags
                        .contains(crate::FeatureFlags::OPAQUE_DEPTH)
                        == want
                })
        };
        self.visit(hook, active, |f, board| call(f, board))
    }
}

pub(super) fn prepare_features_filtered(
    context: &mut RenderPassContext<'_>,
    camera: &RenderFeature3dView<'_>,
    features: FeatureSlice<'_>,
    graph: ViewPassResources<'_>,
    metadata: &mut ViewMetadata,
    scene_lighting_layout: Option<&wgpu::BindGroupLayout>,
    opaque_depth_filter: Option<bool>,
) -> GpuResult {
    FeatureOperation {
        features: &mut [features],
        metadata,
        graph,
        camera,
    }
    .color_filtered(
        FeatureHook::Prepare,
        opaque_depth_filter,
        |feature, board| {
            let key = texture::FEATURE_SCRATCH.indexed(board.location.index);
            let scratch = graph
                .has_read(key)
                .then(|| graph.read(key))
                .transpose()?
                .and_then(|texture| Some((texture.target.view, texture.allocation_id?)));
            context.record_scope(feature.name(), |context| {
                feature.prepare(
                    &mut RenderFeature3dPrepare {
                        context,
                        scratch,
                        scene_lighting_layout,
                    },
                    board,
                )
            })
        },
    )
}

pub(super) fn draw_features_filtered(
    pass: &mut wgpu::RenderPass<'_>,
    camera: &RenderFeature3dView<'_>,
    features: FeatureSlice<'_>,
    graph: ViewPassResources<'_>,
    metadata: &mut ViewMetadata,
    opaque_depth_filter: Option<bool>,
) -> GpuResult {
    FeatureOperation {
        features: &mut [features],
        metadata,
        graph,
        camera,
    }
    .color_filtered(FeatureHook::Draw, opaque_depth_filter, |feature, board| {
        set_viewport(pass, camera.viewport);
        feature.draw(pass, board)
    })
}
