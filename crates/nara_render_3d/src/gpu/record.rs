use nara_render_core::{
    ExtractedView,
    gpu::{
        GraphResourceKey, RenderPassContext, SubmissionPassContext, ViewFrameContext3d,
        ViewPassResources, ViewStepId, WgpuRenderError, begin_color_pass, begin_raster_pass,
        color_attachment, depth_attachment,
    },
};

use crate::{
    DecalTargets3d, EffectView3d, FeatureHook, MsaaSamples, ProjectedLightMask, Render3dShared,
    ViewBlackboard, WindField3d,
};

use super::{
    FeatureViewBase, FrameData, Gpu3dPass, GtaoPipelines, ViewRecord, auto_exposure,
    begin_depth_pass, begin_depth_pass_with_load, color_load,
    gtao::{FeatureSurfaceInputs, OpaqueHistoryInputs, SsilHistoryAdmission},
    motion,
    raster::{self, DepthPhase},
    reflectance::SurfaceReplay,
    schedule::{self, texture},
    set_viewport,
};

impl Gpu3dPass {
    pub(super) fn record_pre_visibility(
        &mut self,
        context: &mut SubmissionPassContext<'_>,
        step: usize,
    ) -> Result<(), WgpuRenderError> {
        self.pre_visibility
            .get_mut(step)
            .ok_or(WgpuRenderError::InvalidTarget(
                "missing PreVisibility feature in the submission graph",
            ))?
            .record_pre_visibility(context)
    }

    fn prepare_view_metadata(
        &self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
    ) -> Result<ViewFrameContext3d, WgpuRenderError> {
        if let Some(metadata) = context.view_frame_context_3d(view.id) {
            return Ok(*metadata);
        }
        let capture = self.target_captures.active();
        let camera = capture.draws.view(view.id)?.camera;
        let settings = capture.scene.views.get(&view.id);
        let attachment_extent = context.target.extent;
        let temporal =
            super::scene::prepare_temporal(camera, context, view, attachment_extent, settings);
        let jitter_settings = settings.and_then(super::scene::ViewSettings::effective_jitter);
        if self
            .view_jitters
            .needs_sample(view.id, jitter_settings.is_some())
        {
            self.view_jitters
                .record(context.frame, view, temporal, jitter_settings);
        }
        let jitter = self.view_jitters.get(view.id).unwrap_or_default();
        let viewport = view.viewport;
        let (bounds, _) = super::scene::scene_viewport(viewport, attachment_extent);
        let lighting = capture.scene.feature_lighting(view.id);
        let (fog_color, fog_params, fog_mode) =
            capture.scene.view_fog(view.id, camera).metadata_fields();
        let origin = camera.relative_origin(settings.and_then(|settings| settings.camera_position));
        let projection = jitter.raster_clip(super::scene::post_projection(camera, settings));
        let current = jitter.raster_clip(camera.relative_clip(origin));
        let delta = (origin.as_dvec3() - temporal.prev_origin.as_dvec3()).as_vec3();
        let previous = nara_core::Mat4::from_translation(jitter.previous_ndc.extend(0.0))
            * temporal.prev_relative_world_to_clip
            * nara_core::Mat4::from_translation(delta);
        let metadata = ViewFrameContext3d {
            view_proj: jitter.raster_clip(camera.mapping.world_to_clip_matrix()),
            inv_view_proj: jitter.raster_clip_inverse(camera.mapping.clip_to_world_matrix()),
            projection,
            previous_jitter_pixels: jitter.previous_pixels,
            view_to_prev_clip: previous * current.inverse() * projection,
            jitter_pixels: jitter.current_pixels,
            camera_position: origin,
            viewport,
            attachment_extent,
            scene_color_bounds: bounds.into(),
            sun_direction: lighting.sun_direction,
            sun_radiance: lighting.sun_radiance,
            ambient_color: lighting.ambient_color,
            sky_horizon: lighting.sky_horizon,
            sky_zenith: lighting.sky_zenith,
            fog_color,
            fog_params,
            fog_mode,
            temporal,
        };
        context.publish_view_frame_context_3d(view.id, metadata);
        Ok(metadata)
    }

    pub(super) fn record_step(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        nara_app::profile_scope!("nara.render3d.record_step", ?step);
        if step == schedule::FEATURE_SCRATCH {
            return Ok(());
        }
        let capture = self.target_captures.for_recording(context.frame.target())?;
        let metadata = self.prepare_view_metadata(context, view)?;
        let temporal = metadata.temporal;
        if step == schedule::AUTO_EXPOSURE {
            let settings = capture.scene.views.get(&view.id);
            let color = pass.read(GraphResourceKey::SCENE_COLOR)?;
            if let Some(exposure) = settings.and_then(|settings| settings.auto_exposure) {
                context.record_scope("3d.auto_exposure", |context| {
                    self.device_data(context.gpu_context())?
                        .auto_exposure
                        .get_or_insert_with(|| {
                            auto_exposure::Exposure::new(context.device, context.pipeline_cache())
                        })
                        .record(context, view, color, temporal, exposure)
                })?;
            }
            return Ok(());
        }
        if matches!(
            step,
            schedule::VIEW_METADATA | schedule::CLEAR | schedule::CLEAR_VIEWPORT
        ) {
            self.mesh_presentation
                .record(context.frame, view.id, &self.scene.instances, None);
            if step == schedule::VIEW_METADATA {
                return Ok(());
            }
            let target = pass.write(GraphResourceKey::SCENE_COLOR)?.target;
            if step == schedule::CLEAR {
                begin_color_pass(
                    context.encoder,
                    target.view,
                    "nara_3d_clear",
                    color_load(view.load),
                );
                return Ok(());
            }
            let Some(color) = view.load.clear_color() else {
                return Ok(());
            };
            self.device_data(context.gpu_context())?;
            let gpu = self.gpu.as_mut().expect("3D device data initialized");
            let preserve_outside = pass.has_read(GraphResourceKey::SCENE_COLOR);
            return gpu.raster_msaa(context.device).clear_viewport_color(
                context,
                target,
                view.viewport,
                color,
                preserve_outside,
                self.frame,
            );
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
            return Ok(());
        }
        if !capture.selected {
            self.device_data(context.gpu_context())?;
            let gpu = self.gpu.as_mut().expect("3D device data initialized");
            let capture = self.target_captures.active_mut();
            let scene = self.scene.view(&capture.scene);
            let mut requests = capture.material_requests.borrow_mut();
            gpu.pipelines.probe_demands(requests.probes.drain());
            requests.finish(&scene);
            let fallback = gpu.pipelines.select_groups(
                &requests,
                &mut capture.selection,
                &scene,
                context,
                &mut gpu.images,
                self.frame,
            );
            drop(requests);
            if !fallback.is_empty() {
                self.prepare_fallbacks(context.gpu_context(), fallback)?;
            }
            let gpu = self.gpu.as_mut().expect("3D device data initialized");
            let capture = self.target_captures.active_mut();
            gpu.images.prepare_bindless(
                context,
                &self.scene.instances.materials,
                &mut capture.scene.bindless,
                gpu.pipelines.material_lean_bindless_layout.as_ref(),
                self.frame,
            )?;
            let scene = self.scene.view(&capture.scene);
            capture
                .draws
                .select_materials(&scene, Some(&self.driven.pool), |entity, material| {
                    gpu.pipelines.frame_material(entity, material)
                });
            super::gpu_driven::record_counts(
                &mut self.driven,
                context.frame,
                &capture.draws,
                &scene,
            );
            capture.selected = true;
        }
        self.prepare_skinning(context)?;
        let history = &self.motion.history;
        let previous = history.previous(context.frame, view, temporal);
        let gpu = self.gpu.as_mut().expect("3D device prepared");
        gpu.pre_skin.history_matches = previous.is_some_and(|sample| {
            sample.frame.is_some() && sample.frame == history.submitted_frame
        });
        if step == schedule::PROBE_CAPTURE {
            self.gpu
                .as_mut()
                .expect("3D device data initialized")
                .pipelines
                .view_specialization = self
                .target_captures
                .active()
                .material_requests
                .borrow()
                .probe_specialization;
            return self.record_probe_capture(context, pass, temporal.time_seconds);
        }
        let capture = self.target_captures.active_mut();
        let batches = capture.draws.view(view.id)?;
        let settings = capture.scene.views.get(&view.id);
        let active_cascades = batches.shadows.cascades.as_ref();
        let plans = capture.plans.get_mut();
        let plan = plans
            .get_mut(&view.id)
            .ok_or(WgpuRenderError::InvalidTarget("missing 3D view plan"))?;
        let topology = plan.topology;
        let samples = topology.color.samples;
        let shared_plan = &mut plan.shared;
        let [opaque, before, composite, after] = shared_plan.stages;

        // Only the owner selects specializations. Workers receive resolved pipelines
        // and bind groups and never consult this cursor or the mutable view plan.

        self.gpu
            .as_mut()
            .expect("3D device data initialized")
            .pipelines
            .view_specialization = *shared_plan
            .metadata
            .get::<super::pipeline::ResolvedLighting>()
            .expect("planned mesh lighting");

        let feature_depth = topology.steps.feature_depth;
        if step == schedule::DEPTH && batches.opaque().is_empty() && !feature_depth {
            begin_depth_pass(
                context.encoder,
                "nara_3d_depth_prepass",
                pass.write(texture::DEPTH)?.target.view,
            );
            return Ok(());
        }

        let feature_lighting = capture.scene.feature_lighting(view.id);
        let jitter = self.view_jitters.get(view.id).unwrap_or_default();
        let motion_inputs = || {
            motion::MotionInputs::new(
                batches.camera,
                settings,
                jitter,
                temporal,
                capture.wind.at_time(temporal.time_seconds),
            )
        };
        if step == schedule::MOTION_BACKGROUND {
            context.insert_debug_marker("3d.motion.background");
            let gpu = self.gpu.as_mut().expect("3D device data initialized");
            return gpu.record_motion_background(
                context,
                view,
                pass,
                motion_inputs(),
                &mut self.motion,
            );
        }
        if step == schedule::MOTION_RESOLVE {
            let gpu = self.gpu.as_mut().expect("3D device data initialized");
            return gpu.motion.resolve(context, view, pass);
        }
        if step == schedule::DECALS {
            let resolve = pass
                .has_write(texture::RESOLVE_COLOR)
                .then(|| pass.write(texture::RESOLVE_COLOR))
                .transpose()?
                .map(|output| output.target);
            let depth = pass.read(texture::DEPTH)?;
            let excluded = topology
                .steps
                .decal_exclusions
                .then(|| pass.read(texture::DECAL_EXCLUSIONS))
                .transpose()?;
            let effects = self.effects.as_mut().expect("planned decal effects");
            return effects.record_decals(
                context,
                EffectView3d {
                    scene_lighting_layout: None,
                    scene_lighting_group: None,
                    view,
                    visibility: &batches.visibility,
                    jitter,
                    fog: capture.scene.view_fog(view.id, batches.camera),
                    frame: self.frame,
                },
                DecalTargets3d {
                    depth: depth.target,
                    depth_residency: depth.allocation_id,
                    color: pass.write(texture::COLOR)?.target,
                    resolve,
                    preserve_color: topology.color.preserve_decal_color,
                    excluded: excluded.as_ref().map(|read| read.target),
                    excluded_residency: excluded.and_then(|read| read.allocation_id),
                },
            );
        }
        let background = settings.and_then(|view| view.background.as_ref());
        if self
            .wind_noise
            .as_ref()
            .is_none_or(|noise| noise.epoch != context.epoch)
        {
            self.wind_noise = Some(crate::wind::WindNoise::new(context));
        }
        let wind_noise = self
            .wind_noise
            .as_ref()
            .expect("3D wind texture initialized");
        let stage = schedule::feature_stage(step);
        let cloud_shadow = shared_plan.metadata.get::<ProjectedLightMask>().is_some();

        if shared_plan.metadata.get::<WindField3d>().is_none() {
            shared_plan
                .metadata
                .insert(wind_noise.view(capture.wind.at_time(temporal.time_seconds)));
            if let Some(mask) = shared_plan.metadata.get::<ProjectedLightMask>().copied() {
                shared_plan
                    .metadata
                    .insert(mask.with_default_direction(feature_lighting.sun_direction));
            }
        }
        let feature_base = FeatureViewBase {
            view,
            camera_origin_exempt: settings.is_some_and(|settings| settings.camera_origin_exempt),
            frame_context: &metadata,
            raster_relative_world_to_clip: jitter
                .raster_clip(batches.camera.relative_clip(metadata.camera_position)),
            prev_raster_relative_world_to_clip: nara_core::Mat4::from_translation(
                jitter.previous_ndc.extend(0.0),
            ) * temporal.prev_relative_world_to_clip,
            camera: batches.camera,
            samples,
            lighting: feature_lighting,
            fog_uniform: bytemuck::cast(capture.scene.view_fog(view.id, batches.camera)),
            active_cascades,
        };
        if let Some((output, label, _)) = schedule::SURFACES
            .into_iter()
            .find(|(_, label, _)| step == ViewStepId::new(label))
        {
            use crate::FeatureSurfaceOutputs::*;
            if output == Velocity && temporal.reset_geometry {
                return Ok(());
            }
            let key = GraphResourceKey::new("nara.3d", label);
            let target = pass.write(key)?.target;
            let depth = pass.read(texture::DEPTH)?;
            let mut attachments = feature_base.build(target.format, None, None, None);
            attachments.sample_count = 1;
            attachments.raster_depth = Some(depth.target.view);
            attachments.raster_depth_residency = depth.allocation_id;
            let cascades = active_cascades.is_some();
            let active = |f: &&mut Box<dyn crate::RenderFeature3d>| {
                schedule::surface_feature(f.as_ref(), view, cascades)
            };
            let mut prepare = feature_prepare(context);
            for feature in self.features.iter_mut().flatten().filter(active) {
                feature.prepare_surface_output(output, &mut prepare, &attachments)?;
            }
            let preserve = pass.has_read(key);
            let load = if preserve {
                wgpu::LoadOp::Load
            } else {
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
            };
            if output == ReactiveMask && preserve {
                let gpu = self.gpu.as_mut().expect("initialized");
                gpu.raster_msaa(context.device).clear_viewport_color(
                    context,
                    target,
                    view.viewport,
                    nara_core::Color::BLACK,
                    true,
                    self.frame,
                )?;
            }
            let depth = depth_attachment(depth.target.view, None, wgpu::StoreOp::Store);
            let mut raster = begin_raster_pass(
                context.encoder,
                label,
                &[color_attachment(target.view, load, None)],
                Some(depth),
            );
            for feature in self.features.iter_mut().flatten().filter(active) {
                set_viewport(&mut raster, view.viewport);
                feature.draw_surface_output(output, &mut raster, &attachments)?;
            }
            return Ok(());
        }
        let input_hook = match step {
            schedule::ATLAS => Some(FeatureHook::LocalShadow),
            schedule::CULL_MAIN => Some(FeatureHook::Cull),
            schedule::MOTION | schedule::MOTION_INPUTS => Some(FeatureHook::Motion),
            _ if topology.first_transparent == Some(step) => Some(FeatureHook::Transparent),
            _ => None,
        };
        if let Some(hook) = input_hook {
            let feature_view = feature_base.build(context.target.format, None, None, None);
            let mut gpu = feature_prepare(context);
            for stage in &mut self.features {
                for (index, feature) in stage.iter_mut().enumerate().filter(|(_, feature)| {
                    feature
                        .descriptor()
                        .shared_reads
                        .iter()
                        .any(|read| read.hook == hook)
                        && schedule::feature_active(
                            feature.as_ref(),
                            view,
                            active_cascades.is_some(),
                        )
                }) {
                    let mut board = ViewBlackboard::new(
                        &mut shared_plan.metadata,
                        pass,
                        &feature_view,
                        feature.as_ref(),
                        index,
                        hook,
                    );
                    feature.prepare_pass_inputs(hook, &mut gpu, &mut board)?;
                }
            }
        }
        if step == schedule::MOTION_INPUTS {
            return Ok(());
        }
        if step == schedule::SHARED_PREPARE {
            let depth = pass
                .has_read(texture::DEPTH)
                .then(|| pass.read(texture::DEPTH))
                .transpose()?;
            let mut feature_view = feature_base.build(
                context.target.format,
                None,
                depth.map(|read| read.target.view),
                None,
            );
            feature_view.opaque_depth_residency = depth.and_then(|read| read.allocation_id);
            super::screen_lighting::feature_inputs(&mut feature_view, pass)?;
            let mut gpu = feature_prepare(context);
            for &(stage, index) in &shared_plan.order {
                let feature = &mut self.features[stage][index];
                let mut board = ViewBlackboard::new(
                    &mut shared_plan.metadata,
                    pass,
                    &feature_view,
                    feature.as_ref(),
                    index,
                    FeatureHook::Compute,
                );
                feature.compute(&mut gpu, &mut board)?;
            }
            if let Some(status) = self.gi.pending.get_mut(&view.id) {
                status.contact_shadows_active = pass.has_write(Render3dShared::CONTACT_SHADOWS);
                status.diffuse_probes_active = shared_plan
                    .metadata
                    .get::<super::gi_status::DdgiProbeState>()
                    .map_or_else(
                        || pass.has_write(Render3dShared::SCREEN_INDIRECT),
                        |state| state.0,
                    );
                if let Some(budget) = shared_plan
                    .metadata
                    .get::<super::gi_status::DdgiHistoryBudget>()
                {
                    status.diffuse_probes_active = budget.0;
                    status.degrade(crate::Gi3dIssue::DdgiHistoryBudget);
                }
            }
            return Ok(());
        }
        let late_stage = match step {
            schedule::BEFORE_TRANSPARENT => Some(("nara_3d_before_transparent", before)),
            schedule::OPAQUE_COMPOSITE => Some(("nara_3d_opaque_composite", composite)),
            schedule::AFTER_TRANSPARENT => Some(("nara_3d_after_transparent", after)),
            _ => None,
        };
        if let Some(((label, needs), stage)) = late_stage.zip(stage) {
            let features = &mut self.features[stage as usize];
            let gpu = self.gpu.as_mut().expect("3D device data initialized");
            let scene_lighting = if needs.scene_lighting {
                let key = super::pipeline::PbrViewLayoutKey::LIT;
                let bindings = plan.recording.color.get_mut().as_ref().ok_or(
                    WgpuRenderError::InvalidTarget(
                        "3D feature stage requires scene lighting bindings",
                    ),
                )?;
                Some((gpu.pipelines.view_layout(key), bindings.groups.get(key)?))
            } else {
                None
            };
            let light_cookies = if raster::feature_uses_directional_cookies(
                features,
                view,
                active_cascades.is_some(),
            ) {
                let data = capture
                    .uploaded
                    .as_ref()
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "3D feature stage requires uploaded light cookies",
                    ))?;
                Some(data.feature_light_cookies(view.id, gpu.lightmaps.view(context, true))?)
            } else {
                None
            };
            raster::record_feature_stage(
                context,
                pass,
                raster::FeatureStageRecord {
                    pool: &self.driven.pool,
                    label,
                    csm: self
                        .csm
                        .staged(view.id)
                        .filter(|_| needs.cascades || needs.scene_lighting)
                        .map(|cache| &*cache.depth),
                    resolves: topology.feature_resolves(step),
                    read_only_depth: step == schedule::OPAQUE_COMPOSITE,
                    scene_lighting,
                    light_cookies,
                },
                feature_base,
                features,
                &mut shared_plan.metadata,
            )?;
            // Prepare only after the producing pass is closed. Later consumers may have
            // no mesh batches of their own to trigger a material layout change.
            if step == schedule::OPAQUE_COMPOSITE
                && pass.has_write(crate::AtmosphereLut::TEXTURE)
                && let Some(bindings) = plan.recording.color.get_mut().as_mut()
            {
                bindings.set_fog(pass.write(crate::AtmosphereLut::TEXTURE)?);
                if batches.shadows.feature_lighting {
                    bindings.ensure_lit(
                        context,
                        &gpu.pipelines,
                        capture
                            .uploaded
                            .as_ref()
                            .ok_or(WgpuRenderError::InvalidTarget("missing atmosphere view"))?,
                        view.id,
                    )?;
                }
            }
            return Ok(());
        }
        let gpu = self.gpu.as_mut().expect("3D device data initialized");

        match step {
            schedule::OIT_COMPOSITE => {
                let resolve = pass
                    .has_write(texture::RESOLVE_COLOR)
                    .then(|| {
                        pass.write(texture::RESOLVE_COLOR)
                            .map(|texture| texture.target)
                    })
                    .transpose()?;
                gpu.oit.record(
                    context,
                    view.viewport,
                    (
                        pass.read(texture::OIT_ACCUM)?,
                        pass.read(texture::OIT_REVEAL)?,
                    ),
                    (pass.write(texture::COLOR)?.target, resolve),
                    samples.count(),
                );
                return Ok(());
            }
            schedule::CULL_MAIN => {
                return super::gpu_driven::cull_main(
                    &mut self.driven,
                    context,
                    (view, samples),
                    (
                        batches,
                        &self.scene.view(&capture.scene),
                        &capture.draws.instances,
                    ),
                    &mut gpu.vertex_scratch,
                );
            }
            schedule::CULL_RECOVER | schedule::DEPTH_RECOVER | schedule::HIZ_HISTORY
                if !self.driven.has_previous(context, view.id) =>
            {
                return Ok(());
            }
            schedule::CULL_RECOVER => return self.driven.recover(context, view.id),
            schedule::HIZ_PASS_ONE | schedule::HIZ_HISTORY => {
                let depth = pass.read(texture::DEPTH)?;
                let input = (depth.target, depth.allocation_id);
                return self
                    .driven
                    .record_hiz(context, view.id, input, samples == MsaaSamples::X4);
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
                return if step == schedule::GTAO {
                    let fallback = gpu.screen_fallbacks.get_or_insert_with(|| {
                        crate::ScreenLightingFallbacks::new(context.device, context.queue)
                    });
                    let (admission, evaluation) = pipelines.evaluate(
                        context,
                        (view, jitter, temporal),
                        (
                            settings.and_then(|settings| settings.gtao),
                            settings.and_then(|settings| settings.ssil),
                        ),
                        (depth, depth_alloc, output),
                        &fallback.indirect,
                    )?;
                    plan.recording.gtao = Some(evaluation);
                    if let Some(status) = self.gi.pending.get_mut(&view.id) {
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
                        plan.recording
                            .gtao
                            .take()
                            .ok_or(WgpuRenderError::InvalidTarget(
                                "3D GTAO blur requires evaluation of the same view",
                            ))?,
                    )
                };
            }
            schedule::OPAQUE_HISTORY => {
                let fallback = gpu.screen_fallbacks.get_or_insert_with(|| {
                    crate::ScreenLightingFallbacks::new(context.device, context.queue)
                });
                let pipelines = gpu.gtao.get_or_insert_with(|| {
                    GtaoPipelines::new(context.device, context.pipeline_cache())
                });
                return pipelines.capture(
                    context,
                    view,
                    OpaqueHistoryInputs {
                        depth: pass.read(texture::DEPTH)?,
                        opaque_color: pass.read(texture::OPAQUE_COLOR)?,
                        indirect: pass
                            .has_read(texture::GTAO)
                            .then(|| pass.read(texture::GTAO))
                            .transpose()?,
                    },
                    feature_base.fog_uniform[4][3],
                    &fallback.indirect,
                );
            }
            schedule::IBL_BAKE => {
                let scratch = pass
                    .write(texture::ENVIRONMENT_BAKE)?
                    .texture
                    .ok_or(WgpuRenderError::DeviceLost)?;
                let environments = capture.scene.environments(context.device, Some(&gpu.ibl));
                return gpu
                    .ibl
                    .bake_environments(context, scratch, environments, |id| {
                        capture.scene.camera_environment(id)
                    });
            }
            schedule::SSR_DELTA => return gpu.apply_ssr_delta(context, view, pass),
            schedule::MSAA_SEED | schedule::SCENE_COLOR_COPY => {
                let source = pass.read(texture::COPY_SOURCE)?;
                return gpu.raster_msaa(context.device).copy_color_with_allocation(
                    context,
                    (source.target, source.allocation_id),
                    pass.write(texture::COPY_DESTINATION)?.target,
                    if step == schedule::MSAA_SEED { 4 } else { 1 },
                    self.frame,
                );
            }
            schedule::DEPTH_RESOLVE | schedule::DEPTH_RESOLVE_LOAD => {
                gpu.raster_msaa(context.device).resolve_depth(
                    context,
                    pass.read(texture::DEPTH)?,
                    pass.write(texture::DEPTH)?.target,
                    step == schedule::DEPTH_RESOLVE_LOAD,
                );
                return Ok(());
            }
            schedule::FEATURE_DEPTH_SURFACES => {
                return gpu.normal.feature_surfaces(
                    context,
                    (view, jitter),
                    FeatureSurfaceInputs {
                        depth: pass.read(texture::DEPTH)?,
                        prior_depth: pass.read(texture::DEPTH_SNAPSHOT)?,
                        normal: pass
                            .has_write(texture::NORMAL)
                            .then(|| pass.write(texture::NORMAL).map(|texture| texture.target))
                            .transpose()?,
                        velocity: pass
                            .has_write(texture::VELOCITY)
                            .then(|| pass.write(texture::VELOCITY).map(|texture| texture.target))
                            .transpose()?,
                        motion: plan
                            .recording
                            .motion
                            .get_mut()
                            .as_ref()
                            .map(|geometry| (geometry.view(), geometry.residency())),
                    },
                );
            }
            schedule::NORMAL | schedule::NORMAL_LOAD => {
                return gpu.normal.record(
                    context,
                    (view, jitter),
                    (
                        pass.read(texture::DEPTH)?,
                        pass.write(texture::NORMAL)?.target,
                    ),
                    step == schedule::NORMAL_LOAD,
                );
            }
            schedule::SSR_RESOLVE | schedule::SHADING_NORMALS_RESOLVE => {
                let output = if step == schedule::SSR_RESOLVE {
                    SurfaceReplay::Reflectance
                } else {
                    SurfaceReplay::Normals
                };
                return gpu.resolve_surface_replay(context, view, pass, output);
            }
            schedule::OUTLINE_CLEAR => {
                gpu.raster_msaa(context.device).clear_outline(
                    context,
                    pass.write(texture::OUTLINE)?.target,
                    view.viewport,
                );
                return Ok(());
            }
            _ => {}
        }

        let depth_clear = (step == schedule::DEPTH_LOAD).then(|| {
            gpu.raster_msaa(context.device)
                .depth_clear(context.device)
                .clone()
        });
        if !feature_depth
            && batches.opaque().is_empty()
            && let Some(clear) = &depth_clear
        {
            let mut raster = begin_depth_pass_with_load(
                context.encoder,
                "nara_3d_depth_prepass",
                pass.write(texture::DEPTH)?.target.view,
                wgpu::LoadOp::Load,
            );
            set_viewport(&mut raster, view.viewport);
            raster.set_pipeline(clear);
            raster.draw(0..3, 0..1);
            drop(raster);
            context.record_draw_calls(1);
            return Ok(());
        }

        if capture.uploaded.is_none() {
            self.motion.prepare_morphs(
                context,
                &capture.scene.views,
                &mut self.scene.instances,
                &capture.draws,
            )?;
            gpu.lightmaps.prepare(
                context,
                &mut self.scene.instances,
                self.lightmap_views.get_mut(),
            );
            let instances = gpu
                .instances
                .upload_camera(context, &mut self.scene.instances)?;
            capture.uploaded = Some(FrameData::upload(
                context,
                &gpu.pipelines,
                (
                    &self.scene.view(&capture.scene),
                    &gpu.lightmaps,
                    &mut gpu.ibl,
                    self.effects
                        .as_ref()
                        .map_or(&[][..], |e| e.lit_decals_snapshot()),
                ),
                &capture.draws,
                &mut self.light_clusters,
                &mut self.upload_bytes,
                (
                    instances,
                    &mut gpu.geometry,
                    wind_noise.view(capture.wind.at_time(temporal.time_seconds)),
                    |view| plans.get(&view.id).map(|plan| &plan.shared.metadata),
                ),
            )?);
        }
        let data = capture
            .uploaded
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D view requires uploaded frame data",
            ))?;
        #[cfg(not(target_family = "wasm"))]
        let parallel_depth = matches!(step, schedule::DEPTH | schedule::DEPTH_LOAD)
            && pass.threading_mode()
                == nara_render_settings::RenderThreadingMode::SameFrameParallel
            && eligible_depth(batches, &topology)
            && plans.iter().any(|(&id, other)| {
                id != view.id
                    && capture
                        .draws
                        .view(id)
                        .is_ok_and(|other_batches| eligible_depth(other_batches, &other.topology))
            });
        let plan = plans.get_mut(&view.id).expect("planned view");
        let scene = self.scene.view(&capture.scene);
        let record = ViewRecord {
            indirect: None,
            pool: None,
            use_pooled_draws: self.driven.cull_limits().is_some(),
            csm: None,
            scene: &scene,
            batches,
            draw_indices: &capture.draws.instances,
            data,
            view,
            background,
            samples,
            plan: &plan.topology,
            recording: &plan.recording,
            after_opaque_needs_cascades: opaque.cascades,
            cloud_shadow,
            frame: self.frame,
        };
        let extensions = &mut plan.shared.metadata;
        let mut phases = self.features.each_mut().map(Vec::as_mut_slice);
        if matches!(step, schedule::CSM | schedule::ATLAS) {
            let hooks = (feature_base, &mut phases[..], extensions);
            return gpu.record_shadows(
                context,
                record,
                &mut self.driven,
                pass,
                hooks,
                &mut self.csm,
            );
        }
        let indirect = (topology.steps.indirect
            && matches!(
                step,
                schedule::DEPTH
                    | schedule::DEPTH_LOAD
                    | schedule::DEPTH_RECOVER
                    | schedule::OPAQUE
                    | schedule::MTOON_OUTLINE
                    | schedule::MOTION
                    | schedule::REFLECTANCE
                    | schedule::SHADING_NORMALS
            ))
        .then(|| self.driven.indirect(context, view.id))
        .transpose()?;
        let record = ViewRecord {
            indirect,
            pool: Some(&self.driven.pool),
            csm: self.csm.staged(view.id).map(|cache| &*cache.depth),
            ..record
        };
        #[cfg(not(target_family = "wasm"))]
        if parallel_depth {
            let stats = std::sync::Arc::new(std::sync::OnceLock::new());
            capture.depth_stats.insert(view.id, stats.clone());
            return record_camera_depth(gpu, context, record, pass, depth_clear, stats);
        }
        match step {
            schedule::REFLECTANCE => gpu.record_surface_replay(
                context,
                record,
                pass,
                if topology.depth.reflection_depth.is_some() {
                    SurfaceReplay::Center
                } else {
                    SurfaceReplay::Reflectance
                },
            ),
            schedule::SHADING_NORMALS => {
                gpu.record_surface_replay(context, record, pass, SurfaceReplay::Normals)
            }
            schedule::MOTION_SEED | schedule::MOTION => {
                context.record_scope("3d.motion", |context| {
                    gpu.record_motion(
                        context,
                        record,
                        pass,
                        motion_inputs(),
                        &mut self.motion,
                        step == schedule::MOTION_SEED,
                    )
                })
            }
            schedule::CSM | schedule::ATLAS => unreachable!("shadow steps handled above"),
            schedule::DEPTH | schedule::DEPTH_LOAD => {
                context.record_sampled_scope("3d.depth", |context| {
                    gpu.record_depth(
                        context,
                        record,
                        pass,
                        DepthPhase::Main(depth_clear.as_ref()),
                        feature_depth.then_some((feature_base, &mut phases[..], extensions)),
                    )
                })
            }
            schedule::DEPTH_RECOVER => {
                gpu.record_depth(context, record, pass, DepthPhase::Recovery, None)
            }
            schedule::DECAL_EXCLUSIONS => {
                gpu.record_depth(context, record, pass, DepthPhase::DecalExclusions, None)
            }
            schedule::OUTLINE_FIRST | schedule::OUTLINE_NEXT => {
                gpu.record_outline(context, record, pass, step == schedule::OUTLINE_FIRST)
            }
            schedule::OPAQUE => {
                gpu.record_opaque(context, record, pass, feature_base, phases[0], extensions)?;
                if let Some(status) = self.gi.pending.get_mut(&view.id)
                    && let Some(index) = capture
                        .scene
                        .view_order
                        .iter()
                        .position(|&id| id == view.id)
                {
                    let (count, dropped) = gpu.ibl.ambient_coverage(index);
                    status.ambient_cube_grids = count;
                    if dropped {
                        status.degrade(crate::Gi3dIssue::AmbientCubeBudget);
                    }
                }

                self.mesh_presentation.record(
                    context.frame,
                    view.id,
                    &self.scene.instances,
                    Some((batches, &capture.draws.instances)),
                );
                Ok(())
            }
            schedule::MTOON_OUTLINE => gpu.record_mtoon_outline(context, record, pass),
            schedule::SCENE_COLOR_OPAQUE => gpu.record_scene_color_opaque(context, record, pass),
            schedule::TRANSPARENT_Z_WRITE => {
                gpu.record_transparent_z_write(context, record, pass, topology.later_transparent)
            }
            schedule::TRANSPARENT_PRE_OIT => gpu.record_transparent_pre_oit(context, record, pass),
            schedule::OIT_ACCUM => gpu.record_oit_accum(context, record, pass),
            schedule::TRANSPARENT => {
                let effects = if let Some(effects) = &mut self.effects
                    && topology.steps.transparency_effects
                {
                    let depth = pass.read(texture::DEPTH)?;
                    let key = super::pipeline::PbrViewLayoutKey::LIT;
                    let mut color = record.recording.color.borrow_mut();
                    let group = if batches.effect_lighting {
                        let bindings = color.as_mut().ok_or(WgpuRenderError::InvalidTarget(
                            "missing transparent lighting",
                        ))?;
                        bindings.ensure_lit(context, &gpu.pipelines, data, view.id)?;
                        Some(bindings.groups.get(key)?)
                    } else {
                        None
                    };
                    effects.prepare_transparency(
                        context,
                        EffectView3d {
                            scene_lighting_layout: group.map(|_| gpu.pipelines.view_layout(key)),
                            scene_lighting_group: group,
                            view,
                            visibility: &batches.visibility,
                            jitter,
                            fog: capture.scene.view_fog(view.id, batches.camera),
                            frame: self.frame,
                        },
                        pass.write(texture::COLOR)?.target,
                        depth.target,
                        depth.allocation_id,
                    )?
                } else {
                    None
                };
                gpu.record_transparent(context, record, pass, effects)
            }
            _ => Err(WgpuRenderError::InvalidTarget("unknown 3D graph step")),
        }
    }
}

pub(super) fn feature_prepare<'a, 'frame>(
    context: &'a mut RenderPassContext<'frame>,
) -> crate::RenderFeature3dPrepare<'a, 'frame> {
    crate::RenderFeature3dPrepare {
        context,
        scratch: None,
        scene_lighting_layout: None,
    }
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn dispatch_commands(tasks: Vec<Box<dyn FnOnce() + Send + '_>>) {
    nara_app::tasks::compute_pool().scope(|scope| {
        for task in tasks {
            scope.spawn(async move { task() });
        }
    });
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn add_draw_stats(
    total: &mut super::MaterialSubmissionStats,
    delta: super::MaterialSubmissionStats,
) {
    total.direct_draw_calls += delta.direct_draw_calls;
    total.indirect_draw_calls += delta.indirect_draw_calls;
    total.indirect_slot_binds += delta.indirect_slot_binds;
    total.native_mdi_calls += delta.native_mdi_calls;
    total.pipeline_binds += delta.pipeline_binds;
    total.material_group_binds += delta.material_group_binds;
    total.custom_group_binds += delta.custom_group_binds;
    total.mesh_page_binds += delta.mesh_page_binds;
}

#[cfg(not(target_family = "wasm"))]
fn eligible_depth(
    batches: &super::batch::ViewBatches,
    plan: &schedule::chains::ViewPlan3d,
) -> bool {
    !plan.steps.feature_depth
        && !plan.steps.indirect
        && plan.steps.empty_step.is_none()
        && batches.shading != crate::CameraShading3d::Wireframe
        && batches.opaque().len() >= 16
}

/// Freeze the direct depth replay after pipeline selection and uploads. Other
/// camera steps may now reuse the owner's command scratch and change lighting.
#[cfg(not(target_family = "wasm"))]
fn record_camera_depth(
    gpu: &mut super::DeviceData,
    context: &mut RenderPassContext<'_>,
    record: ViewRecord<'_>,
    graph: ViewPassResources<'_>,
    clear: Option<wgpu::RenderPipeline>,
    stats: std::sync::Arc<std::sync::OnceLock<super::MaterialSubmissionStats>>,
) -> Result<(), WgpuRenderError> {
    let batches = record.batches.opaque();
    let groups = gpu.prepare_camera_replay(
        context,
        record,
        batches,
        super::DrawPass::Depth(record.samples, false),
        (None, None),
    )?;
    let depth = graph.write(texture::DEPTH)?.target.view.clone();
    let viewport = record.view.viewport;
    let geometry = record.data.geometry.clone();
    let commands = std::mem::take(&mut gpu.commands);
    let meshes: Vec<_> = batches
        .iter()
        .map(|batch| {
            (
                record.scene.instances.draws[batch.draw].mesh.0.clone(),
                batch.instances.clone(),
            )
        })
        .collect();
    graph.record_view_commands(
        context,
        "3d.depth",
        2,
        commands.len(),
        dispatch_commands,
        move |encoder| {
            let load = if clear.is_some() {
                wgpu::LoadOp::Load
            } else {
                wgpu::LoadOp::Clear(0.)
            };
            let mut pass =
                begin_depth_pass_with_load(encoder, "nara_3d_depth_prepass", &depth, load);
            set_viewport(&mut pass, viewport);
            let mut draws = 0;
            if let Some(clear) = clear {
                pass.set_pipeline(&clear);
                pass.draw(0..3, 0..1);
                draws += 1;
            }
            pass.set_bind_group(1, &geometry, &[]);
            let mut state = super::draw::DrawState::default();
            let mut bound = None;
            for command in &commands {
                if bound != Some(command.view) {
                    pass.set_bind_group(0, groups.get(command.view)?, &[]);
                    bound = Some(command.view);
                }
                let (mesh, instances) = &meshes[command.batch];
                for (command, instances) in command.direct_commands(instances.clone()) {
                    if !command.bind_mesh_level(&mut state, &mut pass, 0, None) {
                        continue;
                    }
                    for range in nara_render_core::gpu::mesh_asset::index_ranges(mesh) {
                        pass.draw_indexed(range, 0, instances.clone());
                        state.stats.direct_draw_calls += 1;
                        draws += 1;
                    }
                }
            }
            stats.set(state.stats).expect("single depth replay");
            Ok(draws)
        },
    )
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn parallel_camera_depth_and_cascades_match_serial_draw_stats() {
    use crate::{CameraProjection, DirectionalLight, Mesh3d, ShadowConfig3d, geometry};
    use nara_core::{Color, Mat4, Vec3};
    use nara_ecs::{Schedule, World};
    use nara_render_core::{
        Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
        RenderLayerMask, RenderTarget, RenderViewId, ViewPipelineId, ViewportRect,
        build_image_render_frame_packet,
        gpu::{GpuContext, RenderInput, Renderer},
    };
    use nara_render_settings::{
        GpuDrivenConfig, GpuDrivenMode, RenderThreadingConfig, RenderThreadingMode,
    };
    use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    descriptor.backend_options.noop.features = Some(wgpu::Features::empty());
    let gpu = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig {
        mode: GpuDrivenMode::CpuDirect,
        ..Default::default()
    });
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 128,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
        Transform::default(),
    ));
    // Distinct meshes keep the commands separate after instance batching.
    for i in 0..48 {
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.1 + i as f32 * 0.001)).unwrap()),
            Transform::from_translation(Vec3::new(0., 0., -1. - (i % 14) as f32)),
        ));
    }
    let extent = Extent2d::new(32, 32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let image = image.with_post_process_mode(nara_render_core::PostProcessMode::Disabled);
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    let target = RenderTarget::Image(image.image());
    for order in 0..2 {
        let mapping = CameraProjection::Orthographic {
            zoom: 1.,
            height: 3.2,
            near: 0.25,
            far: 16.,
        }
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap();
        views.push(ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            world.spawn_empty().id(),
            RenderLayerMask::DEFAULT,
            target,
            viewport,
            mapping,
            order,
            (order == 0).then_some(Color::BLACK),
        ));
    }
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let pipeline = ViewPipelineId::RENDER_3D;
    let mut render = |mode| {
        world.insert_resource(RenderThreadingConfig::new(mode));
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(pipeline, Gpu3dPass::default())
            .unwrap();
        let input = RenderInput::capture(&world, packet.clone());
        let (_, report) = renderer.render_to_image(&world, &input).unwrap();
        renderer.poll_gpu().unwrap();
        renderer.check_errors().unwrap();
        assert_eq!(report.threading_status.effective, mode);
        if mode == RenderThreadingMode::SameFrameParallel {
            assert_eq!(
                report.threading_status.parallel_encoders,
                2 * (super::shadows::CASCADE_COUNT as u32 + 1)
            );
        }
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(pipeline)
            .unwrap();
        let stats: Vec<_> = packet
            .views()
            .iter()
            .map(|view| pass.view_submission_stats(target, view.id).unwrap())
            .collect();
        (report.draw_calls(packet.target()), stats, report.work)
    };
    let serial = render(RenderThreadingMode::SingleThreaded);
    let parallel = render(RenderThreadingMode::SameFrameParallel);
    assert_eq!(parallel, serial);
}
