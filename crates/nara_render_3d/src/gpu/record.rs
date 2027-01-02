use crate::gpu::{GpuResult, Required};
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

mod auxiliary;
mod mesh_passes;
#[cfg(not(target_family = "wasm"))]
use mesh_passes::{eligible_depth, record_camera_depth};
impl Gpu3dPass {
    pub(super) fn record_pre_visibility(
        &mut self,
        context: &mut SubmissionPassContext<'_>,
        step: usize,
    ) -> GpuResult {
        self.pre_visibility
            .get_mut(step)
            .required("missing PreVisibility feature in the submission graph")?
            .record_pre_visibility(context)
    }

    fn prepare_view_metadata(
        &self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
    ) -> GpuResult<ViewFrameContext3d> {
        if let Some(metadata) = context.view_frame_context_3d(view.id) {
            return Ok(*metadata);
        }
        let capture = self.target_captures.active();
        let camera = capture.draws.view(view.id)?.camera;
        let settings = capture.scene.views.get(&view.id);
        let plan = context
            .view_plan(view.id)
            .required("missing 3D view resolution")?;
        let attachment_extent = plan.resolution.render_allocation;
        let temporal =
            super::scene::prepare_temporal(camera, context, view, attachment_extent, settings);
        let jitter_settings = settings.and_then(super::scene::ViewSettings::effective_jitter);
        if super::scene::temporal_kernel(&plan) || plan.sampling.current.phase_count > 1 {
            self.view_jitters
                .stage_plan(context.frame, view, temporal, &plan)?;
        } else if self
            .view_jitters
            .needs_sample(view.id, jitter_settings.is_some())
        {
            self.view_jitters
                .record(context.frame, view, temporal, jitter_settings);
        }
        let jitter = self.view_jitters.get(view.id).unwrap_or_default();
        let viewport = plan.resolution.render_rect;
        let (bounds, _) = super::scene::scene_viewport(viewport, attachment_extent);
        let lighting = capture.scene.feature_lighting(view.id);
        let view_fog = capture.scene.view_fog(view.id, camera);
        let (fog_color, fog_params, fog_mode) = view_fog.metadata_fields();
        let origin = camera.relative_origin(settings.and_then(|settings| settings.camera_position));
        let projection = jitter.raster_clip(super::scene::post_projection(camera, settings));
        let current = jitter.raster_clip(camera.relative_clip(origin));
        let previous = nara_core::Mat4::from_translation(jitter.previous_ndc.extend(0.0))
            * super::scene::rebase_clip(
                temporal.prev_relative_world_to_clip,
                origin,
                temporal.prev_origin,
            );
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
        context.publish_view_pre_exposure(view.id, view_fog.pre_exposure());
        Ok(metadata)
    }

    pub(super) fn record_step(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> GpuResult {
        nara_app::profile_scope!("nara.render3d.record_step", ?step);
        if step == schedule::FEATURE_SCRATCH {
            return Ok(());
        }
        let selected = self
            .target_captures
            .for_recording(context.frame.target())?
            .selected;
        // Frame uploads and morph packing cover the entire packet. Publish each
        // camera exactly once before either consumer can observe the packet.
        if context.view_frame_context_3d(view.id).is_none() {
            for camera in context
                .frame
                .views()
                .iter()
                .filter(|v| v.mapping_3d().is_some())
            {
                if context.view_frame_context_3d(camera.id).is_none() {
                    self.prepare_view_metadata(context, camera)?;
                    if let Some(tx) = context.view_plan(camera.id).and_then(|p| p.transaction) {
                        let capture = self.target_captures.active();
                        let fog = self
                            .scene
                            .view(&capture.scene)
                            .view_fog(camera.id, capture.draws.view(camera.id)?.camera);
                        self.exposures.stage(tx, fog.pre_exposure())?;
                        for feature in self.features.iter_mut().flatten() {
                            feature.stage_view_history(tx)?;
                        }
                    }
                }
            }
        }
        let metadata = *context
            .view_frame_context_3d(view.id)
            .required("missing 3D view metadata")?;
        let temporal = metadata.temporal;

        if self.record_early(context, view, step, pass, temporal)? {
            return Ok(());
        }
        if !selected {
            self.select_target_materials(context)?;
        }
        self.prepare_skinning(context)?;
        let history = &self.motion.history;
        let previous = history.prior(context, view, temporal);
        let gpu = self.gpu.as_mut().required("missing 3D device data")?;
        gpu.pre_skin.history_matches = previous.is_some_and(|sample| {
            sample.frame.is_some() && sample.frame == history.submitted_frame
        });
        if step == schedule::PROBE_CAPTURE {
            gpu.pipelines.view_specialization = self
                .target_captures
                .active()
                .material_requests
                .borrow()
                .probe_specialization;
            return self.record_probe_capture(context, pass, temporal.time_seconds);
        }
        let (capture, shared_upload) = self.target_captures.recording_parts();
        let batches = capture.draws.view(view.id)?;
        let settings = capture.scene.views.get(&view.id);
        let active_cascades = batches.shadows.cascades.as_ref();
        let plans = capture.plans.get_mut();
        let plan = plans.get_mut(&view.id).required("missing 3D view plan")?;
        let topology = plan.topology;
        let samples = topology.color.samples;
        let shared_plan = &mut plan.shared;
        let [opaque, before, composite, after] = shared_plan.stages;

        // Only the owner selects specializations. Workers receive resolved pipelines
        // and bind groups and never consult this cursor or the mutable view plan.

        gpu.pipelines.view_specialization = *shared_plan
            .metadata
            .get::<super::pipeline::ResolvedLighting>()
            .expect("planned mesh lighting");

        let feature_depth = topology.steps.feature_depth;
        if step == schedule::DEPTH && batches.opaque().is_empty() && !feature_depth {
            begin_depth_pass(
                context,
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
            return gpu.record_motion_background(
                context,
                view,
                pass,
                motion_inputs(),
                &mut self.motion,
            );
        }
        if step == schedule::MOTION_RESOLVE {
            return gpu.motion.resolve(context, view, pass);
        }
        let output = |key| {
            pass.has_write(key)
                .then(|| pass.write(key).map(|t| t.target))
                .transpose()
        };
        let input = |key| pass.has_read(key).then(|| pass.read(key)).transpose();
        let effect_view = EffectView3d {
            scene_lighting_layout: None,
            scene_lighting_group: None,
            view,
            visibility: &batches.visibility,
            raster_origin: batches.cull.origin,
            jitter,
            fog: capture.scene.view_fog(view.id, batches.camera),
            frame: self.frame,
        };
        if step == schedule::DECALS {
            let depth = pass.read(texture::DEPTH)?;
            let excluded = input(texture::DECAL_EXCLUSIONS)?;
            let effects = self.effects.as_mut().expect("planned decal effects");
            return effects.record_decals(
                context,
                effect_view,
                DecalTargets3d {
                    depth: depth.target,
                    depth_residency: depth.allocation_id,
                    color: pass.write(texture::COLOR)?.target,
                    resolve: output(texture::RESOLVE_COLOR)?,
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
            let extracted_wind = capture.wind.at_time(temporal.time_seconds);
            let camera_origin_exempt =
                settings.is_some_and(|settings| settings.camera_origin_exempt);
            let view_origin = batches
                .camera
                .relative_origin(settings.and_then(|s| s.camera_position));
            let view_wind_origin =
                crate::wind::wind_origin(&temporal, view_origin, camera_origin_exempt);
            let previous_wind = self.wind_history.prior(context, view, temporal).copied();
            self.wind_history.record(
                context,
                view,
                temporal,
                crate::wind::CommittedWind {
                    environment: extracted_wind.current(),
                    view_origin: view_wind_origin,
                },
            )?;
            shared_plan
                .metadata
                .insert(wind_noise.view_with_previous(extracted_wind, previous_wind));
            if let Some(mask) = shared_plan.metadata.get::<ProjectedLightMask>().copied() {
                shared_plan
                    .metadata
                    .insert(mask.with_default_direction(feature_lighting.sun_direction));
            }
        }
        let feature_base = FeatureViewBase {
            plan: context
                .view_plan(view.id)
                .required("missing 3D view resolution")?,
            view,
            camera_origin_exempt: settings.is_some_and(|settings| settings.camera_origin_exempt),
            frame_context: &metadata,
            raster_relative_world_to_clip: jitter.raster_clip(batches.cull.clip),
            prev_raster_relative_world_to_clip: nara_core::Mat4::from_translation(
                jitter.previous_ndc.extend(0.0),
            ) * temporal.prev_relative_world_to_clip,
            camera: batches.camera,
            samples,
            lighting: feature_lighting,
            fog_uniform: bytemuck::cast(effect_view.fog),
            active_cascades,
        };
        let surface_output = if step == schedule::FEATURE_NORMAL_MSAA {
            Some((
                crate::FeatureSurfaceOutputs::Normals,
                Render3dShared::NORMAL_LABEL,
                samples.count(),
            ))
        } else if step == schedule::FEATURE_VELOCITY_MSAA {
            Some((
                crate::FeatureSurfaceOutputs::Velocity,
                Render3dShared::VELOCITY_LABEL,
                samples.count(),
            ))
        } else if step == schedule::FEATURE_BLOOM_MASK_MSAA {
            Some((
                crate::FeatureSurfaceOutputs::BloomMask,
                Render3dShared::BLOOM_MASK_LABEL,
                samples.count(),
            ))
        } else {
            schedule::SURFACES
                .into_iter()
                .find(|(_, label, _)| step == ViewStepId::new(label))
                .map(|(output, label, _)| (output, label, 1))
        };
        if let Some((output, label, sample_count)) = surface_output {
            use crate::FeatureSurfaceOutputs::*;
            if output == Velocity && temporal.reset_geometry {
                return Ok(());
            }
            let key = GraphResourceKey::new("nara.3d", label);
            let target = pass.write(key)?.target;
            let depth = pass.read(texture::DEPTH)?;
            let mut attachments = feature_base.build(target.format, None, None, None);
            attachments.sample_count = sample_count;
            attachments.raster_depth = Some(depth.target.view);
            attachments.raster_depth_residency = depth.allocation_id;
            let cascades = active_cascades.is_some();
            let active = |f: &&mut Box<dyn crate::RenderFeature3d>| {
                let flag_ok = if output == BloomMask {
                    f.writes_bloom_mask_for_view(view)
                } else {
                    f.descriptor().flags.contains(output.flag())
                };
                flag_ok && schedule::raster_feature_active(f.as_ref(), view, cascades)
            };
            let mut prepare = feature_prepare(context);
            for feature in self.features.iter_mut().flatten().filter(active) {
                feature.prepare_surface_output(output, &mut prepare, &attachments)?;
            }
            let preserve = pass.has_read(key);
            let load = if preserve {
                wgpu::LoadOp::Load
            } else if output == BloomMask {
                wgpu::LoadOp::Clear(wgpu::Color::WHITE)
            } else {
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
            };
            let depth = depth_attachment(depth.target.view, None, wgpu::StoreOp::Store);
            let mut raster = begin_raster_pass(
                context,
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
            let active = |_: usize, feature: &dyn crate::RenderFeature3d| {
                feature
                    .descriptor()
                    .shared_reads
                    .iter()
                    .any(|read| read.hook == hook)
                    && schedule::feature_active(feature, view, active_cascades.is_some())
            };
            raster::FeatureOperation {
                features: &mut self.features.each_mut().map(Vec::as_mut_slice),
                metadata: &mut shared_plan.metadata,
                graph: pass,
                camera: &feature_view,
            }
            .visit(hook, active, |f, board| {
                f.prepare_pass_inputs(hook, &mut gpu, board)
            })?;
        }
        if step == schedule::MOTION_INPUTS {
            return Ok(());
        }
        if step == schedule::SHARED_PREPARE {
            let depth = input(texture::DEPTH)?;
            let mut feature_view = feature_base.build(
                context.target.format,
                None,
                depth.map(|read| read.target.view),
                None,
            );
            feature_view.opaque_depth_residency = depth.and_then(|read| read.allocation_id);
            super::screen_lighting::feature_inputs(&mut feature_view, pass)?;
            let mut gpu_prepare = crate::RenderFeature3dPrepare {
                context,
                scratch: None,
                scene_lighting_layout: Some(
                    gpu.pipelines
                        .view_layout(super::pipeline::PbrViewLayoutKey::LIT),
                ),
            };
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
                gpu_prepare.record_scope(feature.name(), |gpu| feature.compute(gpu, &mut board))?;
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
            schedule::OPAQUE_PROJECT => Some(("nara_3d_after_opaque_project", opaque)),
            schedule::BEFORE_TRANSPARENT => Some(("nara_3d_before_transparent", before)),
            schedule::OPAQUE_COMPOSITE => Some(("nara_3d_opaque_composite", composite)),
            schedule::AFTER_TRANSPARENT => Some(("nara_3d_after_transparent", after)),
            _ => None,
        };
        if let Some(((label, needs), stage)) = late_stage.zip(stage) {
            let features = &mut self.features[stage as usize];
            let scene_lighting = if needs.scene_lighting {
                let key = super::pipeline::PbrViewLayoutKey::LIT;
                let bindings = plan
                    .recording
                    .color
                    .get_mut()
                    .as_ref()
                    .required("3D feature stage requires scene lighting bindings")?;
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
                    .required("3D feature stage requires uploaded light cookies")?;
                Some(data.feature_light_cookies(view.id, gpu.lightmaps.view(context, true))?)
            } else {
                None
            };
            let is_opaque_project = step == schedule::OPAQUE_PROJECT;
            let preserve_msaa = !pass.write_is_discardable(texture::COLOR)
                || (is_opaque_project
                    && (topology.steps.scene_color_opaque
                        || topology.steps.reflectance
                        || topology.color.continues_after_opaque));
            raster::record_feature_stage_filtered(
                context,
                pass,
                raster::FeatureStageRecord {
                    label,
                    csm: self
                        .csm
                        .staged(view.id)
                        .filter(|_| needs.cascades || needs.scene_lighting)
                        .map(|cache| &*cache.depth),
                    resolves: if is_opaque_project {
                        pass.has_write(texture::RESOLVE_COLOR)
                    } else {
                        topology.feature_resolves(step)
                    },
                    resolve_store: raster::resolve_store(preserve_msaa),
                    read_only_depth: step == schedule::OPAQUE_COMPOSITE || is_opaque_project,
                    scene_lighting,
                    light_cookies,
                },
                feature_base,
                features,
                &mut shared_plan.metadata,
                is_opaque_project.then_some(true),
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
                            .required("missing atmosphere view")?,
                        view.id,
                    )?;
                }
            }
            return Ok(());
        }

        let auxiliary = auxiliary::AuxiliaryPass {
            gpu,
            driven: &mut self.driven,
            gi: &mut self.gi,
            scene: self.scene.view(&capture.scene),
            batches,
            draw_indices: &capture.draws.instances,
            recording: &mut plan.recording,
            feature_base,
            jitter,
            frame: self.frame,
        };
        if auxiliary.record(context, step, pass)? {
            return Ok(());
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
                context,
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
                    shared_upload,
                    &self.view_jitters,
                    &mut gpu.geometry,
                    wind_noise.view(capture.wind.at_time(temporal.time_seconds)),
                    |view| plans.get(&view.id).map(|plan| &plan.shared.metadata),
                ),
            )?);
        }
        let data = capture
            .uploaded
            .as_ref()
            .required("3D view requires uploaded frame data")?;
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
        let plan = plans.get_mut(&view.id).required("missing 3D view plan")?;
        let scene = self.scene.view(&capture.scene);
        let record = ViewRecord {
            raster_clip: feature_base.raster_relative_world_to_clip,
            indirect: None,
            pool: None,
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
                (&mut self.csm, self.memory_budget.unwrap_or_default()),
            );
        }
        let indirect = (topology.steps.indirect && mesh_passes::uses_indirect(step))
            .then(|| self.driven.indirect(context, view.id))
            .transpose()?;
        let record = ViewRecord {
            indirect,
            pool: self.driven.cull_limits().map(|_| &self.driven.pool),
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
            schedule::MATERIAL_REACTIVE => {
                gpu.record_surface_replay(context, record, pass, SurfaceReplay::Reactive, true)
            }
            schedule::REFLECTANCE => gpu.record_surface_replay(
                context,
                record,
                pass,
                if topology.depth.reflection_depth.is_some() {
                    SurfaceReplay::Center
                } else {
                    SurfaceReplay::Reflectance
                },
                false,
            ),
            schedule::SHADING_NORMALS | schedule::FINAL_SHADING_NORMALS => gpu
                .record_surface_replay(
                    context,
                    record,
                    pass,
                    SurfaceReplay::Normals,
                    step == schedule::FINAL_SHADING_NORMALS,
                ),
            schedule::MOTION_SEED | schedule::MOTION_OPAQUE | schedule::MOTION => context
                .record_scope("3d.motion", |context| {
                    gpu.record_motion(
                        context,
                        record,
                        pass,
                        motion_inputs(),
                        &mut self.motion,
                        step,
                    )
                }),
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
            schedule::BLOOM_MASK_FIRST | schedule::BLOOM_MASK_NEXT => {
                gpu.record_bloom_mask(context, record, pass, step == schedule::BLOOM_MASK_FIRST)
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
            schedule::MTOON_OUTLINE
            | schedule::XRAY_SILHOUETTE
            | schedule::SCENE_COLOR_OPAQUE
            | schedule::TRANSPARENT_Z_WRITE
            | schedule::TRANSPARENT_PRE_OIT
            | schedule::OIT_ACCUM => gpu.record_color_step(context, record, pass, step),
            schedule::TRANSPARENT => {
                record.draw_transparent(gpu, context, pass, &mut self.effects, effect_view)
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
