//! Early view operations and auxiliary compute, copy and fullscreen passes.

use super::*;

impl Gpu3dPass {
    /// Steps without geometry run before material selection and frame uploads.
    pub(super) fn record_early(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: ViewStepId,
        pass: ViewPassResources<'_>,
        temporal: crate::ViewTemporalContext,
    ) -> GpuResult<bool> {
        if step == schedule::AUTO_EXPOSURE {
            let settings = self.target_captures.active().scene.views.get(&view.id);
            let color = pass.read(GraphResourceKey::SCENE_COLOR)?;
            if let Some(exposure) = settings.and_then(|settings| settings.auto_exposure) {
                context.record_scope("3d.auto_exposure", |context| {
                    self.device_data(context.gpu_context())?
                        .auto_exposure
                        .get_or_insert_with(|| {
                            auto_exposure::Exposure::new(context.device, context.pipeline_cache())
                        })
                        .record(
                            context,
                            view,
                            color,
                            temporal,
                            exposure,
                            pass.write(auto_exposure::OUTPUT)?
                                .texture
                                .required("missing display exposure")?,
                        )
                })?;
            }
            return Ok(true);
        }
        if matches!(
            step,
            schedule::VIEW_METADATA | schedule::CLEAR | schedule::CLEAR_VIEWPORT
        ) {
            self.mesh_presentation
                .record(context.frame, view.id, &self.scene.instances, None);
            if step == schedule::VIEW_METADATA {
                return Ok(true);
            }
            let target = pass.write(GraphResourceKey::SCENE_COLOR)?.target;
            if step == schedule::CLEAR {
                begin_color_pass(context, target.view, "nara_3d_clear", color_load(view.load));
                return Ok(true);
            }
            let Some(color) = view.load.clear_color() else {
                return Ok(true);
            };
            let frame = self.frame;
            let gpu = self.device_data(context.gpu_context())?;
            let preserve_outside = pass.has_read(GraphResourceKey::SCENE_COLOR);
            gpu.raster_msaa(context.device).clear_viewport_color(
                context,
                target,
                view.viewport,
                color,
                preserve_outside,
                frame,
            )?;
            return Ok(true);
        }
        if step == schedule::DEPTH_COPY {
            let source = pass
                .read(texture::DEPTH)?
                .texture
                .ok_or(WgpuRenderError::DeviceLost)?;
            let target = pass
                .write(texture::DEPTH)?
                .texture
                .ok_or(WgpuRenderError::DeviceLost)?;
            context.encoder.copy_texture_to_texture(
                source.as_image_copy(),
                target.as_image_copy(),
                source.size(),
            );
            return Ok(true);
        }

        Ok(false)
    }
}

/// Resources for fullscreen and compute work. These steps never need mesh uploads.
pub(super) struct AuxiliaryPass<'a> {
    pub(super) gpu: &'a mut crate::gpu::DeviceData,
    pub(super) driven: &'a mut crate::gpu::gpu_driven::GpuDriven,
    pub(super) gi: &'a mut crate::gpu::gi_status::GiDiagnostics,
    pub(super) scene: crate::gpu::scene::Scene<'a>,
    pub(super) batches: &'a crate::gpu::batch::ViewBatches,
    pub(super) draw_indices: &'a [u32],
    pub(super) recording: &'a mut crate::gpu::ViewRecording,
    pub(super) feature_base: FeatureViewBase<'a>,
    pub(super) jitter: crate::ViewJitter3d,
    pub(super) frame: u64,
}

impl AuxiliaryPass<'_> {
    pub(super) fn record(
        self,
        context: &mut RenderPassContext<'_>,
        step: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> GpuResult<bool> {
        let Self {
            gpu,
            driven,
            gi,
            scene,
            batches,
            draw_indices,
            recording,
            feature_base,
            jitter,
            frame,
        } = self;
        let view = feature_base.view;
        let temporal = feature_base.frame_context.temporal;
        let samples = feature_base.samples;
        let settings = scene.views.get(&view.id);
        let output = |key| {
            pass.has_write(key)
                .then(|| pass.write(key).map(|t| t.target))
                .transpose()
        };
        let input = |key| pass.has_read(key).then(|| pass.read(key)).transpose();
        match step {
            schedule::XRAY_COMPOSITE => {
                let preserve_msaa = !pass.write_is_discardable(texture::COLOR);
                gpu.xray.record(
                    context,
                    view.viewport,
                    (
                        pass.read(texture::XRAY_COLOR)?,
                        pass.read(texture::XRAY_DEPTH)?,
                        pass.read(texture::DEPTH)?,
                    ),
                    (
                        pass.write(texture::COLOR)?.target,
                        output(texture::RESOLVE_COLOR)?,
                    ),
                    (samples.count(), raster::resolve_store(preserve_msaa)),
                );
                return Ok(true);
            }
            schedule::OIT_COMPOSITE | schedule::OIT_REACTIVE => {
                let mask = nara_render_core::gpu::REACTIVE_MASK;
                let reactive = step == schedule::OIT_REACTIVE;
                gpu.oit.record(
                    context,
                    view.viewport,
                    (
                        pass.read(texture::OIT_ACCUM)?,
                        pass.read(texture::OIT_REVEAL)?,
                    ),
                    (
                        pass.write(if reactive { mask } else { texture::COLOR })?
                            .target,
                        output(texture::RESOLVE_COLOR)?,
                    ),
                    (
                        if reactive { 1 } else { samples.count() },
                        !reactive || pass.has_read(mask),
                    ),
                );
                return Ok(true);
            }
            schedule::CULL_MAIN => {
                crate::gpu::gpu_driven::cull_main(
                    driven,
                    context,
                    (view, samples, jitter),
                    (batches, &scene, draw_indices),
                    &mut gpu.vertex_scratch,
                )?;
            }
            schedule::CULL_RECOVER | schedule::DEPTH_RECOVER | schedule::HIZ_HISTORY
                if !driven.has_previous(context, view.id) =>
            {
                return Ok(true);
            }
            schedule::CULL_RECOVER => driven.recover(context, view.id)?,
            schedule::HIZ_PASS_ONE | schedule::HIZ_HISTORY => {
                let depth = pass.read(texture::DEPTH)?;
                let input = (depth.target, depth.allocation_id);
                driven.record_hiz(context, view.id, input, samples == MsaaSamples::X4)?;
            }
            schedule::GTAO | schedule::GTAO_BLUR => {
                context.insert_debug_marker("3d.gtao");
                let pipelines = gpu.gtao.get_or_insert_with(|| {
                    GtaoPipelines::new(context.device, context.pipeline_cache())
                });
                let depth_res = pass.read(texture::DEPTH)?;
                let depth = depth_res.target;
                let depth_alloc = depth_res.allocation_id;
                let output = pass
                    .write(if step == schedule::GTAO {
                        texture::GTAO_RAW
                    } else {
                        texture::GTAO
                    })?
                    .target;
                if step == schedule::GTAO {
                    let fallback = gpu
                        .screen_fallbacks
                        .get_or_insert_with(|| crate::ScreenLightingFallbacks::for_pass(context));
                    let (admission, evaluation) = pipelines.evaluate(
                        context,
                        (
                            view,
                            jitter,
                            temporal,
                            settings.and_then(|s| s.camera_position),
                        ),
                        (
                            settings.and_then(|settings| settings.gtao),
                            settings.and_then(|settings| settings.ssil),
                        ),
                        (depth, depth_alloc, output),
                        &fallback.indirect,
                    )?;
                    recording.gtao = Some(evaluation);
                    if let Some(status) = gi.pending.get_mut(&view.id) {
                        status.ssil_active = admission == SsilHistoryAdmission::Reserved;
                        if admission == SsilHistoryAdmission::Exhausted {
                            status.degrade(crate::Gi3dIssue::SsilHistoryExhausted);
                        }
                    }
                    Ok(())
                } else {
                    let raw_res = pass.read(texture::GTAO_RAW)?;
                    pipelines.blur(
                        context,
                        view,
                        (depth, depth_alloc),
                        (raw_res.target, raw_res.allocation_id),
                        output,
                        recording
                            .gtao
                            .take()
                            .required("3D GTAO blur requires evaluation of the same view")?,
                    )
                }?;
            }
            schedule::OPAQUE_HISTORY => {
                let fallback = gpu
                    .screen_fallbacks
                    .get_or_insert_with(|| crate::ScreenLightingFallbacks::for_pass(context));
                let pipelines = gpu.gtao.get_or_insert_with(|| {
                    GtaoPipelines::new(context.device, context.pipeline_cache())
                });
                pipelines.capture(
                    context,
                    view,
                    OpaqueHistoryInputs {
                        jitter,
                        depth: pass.read(texture::DEPTH)?,
                        opaque_color: pass.read(texture::OPAQUE_COLOR)?,
                        indirect: input(texture::GTAO)?,
                    },
                    feature_base.fog_uniform[4][3],
                    &fallback.indirect,
                )?;
            }
            schedule::IBL_BAKE => {
                let scratch = pass
                    .write(texture::ENVIRONMENT_BAKE)?
                    .texture
                    .ok_or(WgpuRenderError::DeviceLost)?;
                let environments = scene.environments(context.device, Some(&gpu.ibl));
                gpu.ibl
                    .bake_environments(context, scratch, environments, |id| {
                        scene.camera_environment(id)
                    })?;
            }
            schedule::SSR_DELTA => gpu.apply_ssr_delta(context, view, pass)?,
            schedule::MSAA_SEED | schedule::SCENE_COLOR_COPY | schedule::EXPORT_REACTIVE => {
                let source = pass.read(texture::COPY_SOURCE)?;
                gpu.raster_msaa(context.device).copy_color_region(
                    context,
                    (source.target, source.allocation_id),
                    pass.write(texture::COPY_DESTINATION)?.target,
                    if step == schedule::MSAA_SEED { 4 } else { 1 },
                    frame,
                    (step == schedule::EXPORT_REACTIVE)
                        .then(|| (view.viewport, pass.has_read(texture::COPY_DESTINATION))),
                )?;
            }
            schedule::DEPTH_RESOLVE | schedule::DEPTH_RESOLVE_LOAD => {
                gpu.raster_msaa(context.device).resolve_depth(
                    context,
                    pass.read(texture::DEPTH)?,
                    pass.write(texture::DEPTH)?.target,
                    step == schedule::DEPTH_RESOLVE_LOAD,
                    view.viewport,
                );
                return Ok(true);
            }
            schedule::FEATURE_DEPTH_SURFACES => {
                gpu.normal.feature_surfaces(
                    context,
                    (view, jitter),
                    FeatureSurfaceInputs {
                        depth: pass.read(texture::DEPTH)?,
                        prior_depth: pass.read(texture::DEPTH_SNAPSHOT)?,
                        normal: output(texture::NORMAL)?,
                        velocity: output(texture::VELOCITY)?,
                        motion: recording
                            .motion
                            .get_mut()
                            .as_ref()
                            .map(|geometry| (geometry.view(), geometry.residency())),
                    },
                )?;
            }
            schedule::NORMAL | schedule::NORMAL_LOAD => {
                gpu.normal.record(
                    context,
                    (view, jitter),
                    (
                        pass.read(texture::DEPTH)?,
                        pass.write(texture::NORMAL)?.target,
                    ),
                    step == schedule::NORMAL_LOAD,
                )?;
            }
            schedule::SSR_RESOLVE | schedule::SHADING_NORMALS_RESOLVE => {
                let output = if step == schedule::SSR_RESOLVE {
                    SurfaceReplay::Reflectance
                } else {
                    SurfaceReplay::Normals
                };
                gpu.resolve_surface_replay(context, view, pass, output)?;
            }
            schedule::OUTLINE_CLEAR => {
                gpu.raster_msaa(context.device).clear_outline(
                    context,
                    pass.write(texture::OUTLINE)?.target,
                    view.viewport,
                );
                return Ok(true);
            }
            schedule::BLOOM_MASK_RESOLVE | schedule::BLOOM_MASK_RESOLVE_LOAD => {
                gpu.raster_msaa(context.device).resolve_min_mask(
                    context,
                    pass.read(texture::COPY_SOURCE)?,
                    pass.write(texture::BLOOM_MASK)?.target,
                    step == schedule::BLOOM_MASK_RESOLVE_LOAD,
                    view.viewport,
                );
                return Ok(true);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
