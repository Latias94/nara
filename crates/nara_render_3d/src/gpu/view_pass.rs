use crate::gpu::{GpuResult, Required};
use nara_render_core::gpu::ViewStepId;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard},
};

use nara_asset::Handle;
use nara_ecs::{
    World,
    bevy_ecs::{change_detection::Tick, world::WorldId},
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderFrameTarget, RenderImage2d, RenderPresentationStamp,
    RenderTarget, RenderViewId,
    gpu::{
        GpuContext, GpuTelemetry, RenderMemoryBudget, RenderPassContext, RenderPresentationHook,
        RenderShaderErrors, RenderViewPass, SubmissionGraph, SubmissionPassContext, ViewGraph,
        ViewPassResources, WgpuRenderError,
    },
};
use nara_render_data::RenderLayers;

use crate::{Render3dShared, RenderFeature3dStage};

use super::{
    Gpu3dPass, GpuDriven, GpuDrivenConfig, InstanceBuffer, MaterialRequests, MeshPool, ViewDraws,
    batch::CullAdmission,
    frame_images, presentation,
    scene::{Background, CapturedScene},
    schedule,
};

/// Planning is shared across graph declarations. Recording has exclusive access
/// and can bypass the lock once all declarations have completed.
#[derive(Default)]
pub(super) struct PlanState<T>(Mutex<T>);

impl<T> From<T> for PlanState<T> {
    fn from(value: T) -> Self {
        Self(Mutex::new(value))
    }
}

impl<T> PlanState<T> {
    pub(super) fn borrow(&self) -> impl std::ops::Deref<Target = T> + '_ {
        self.borrow_mut()
    }

    pub(super) fn borrow_mut(&self) -> MutexGuard<'_, T> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn get_mut(&mut self) -> &mut T {
        self.0
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Default)]
pub(super) struct FrameTargets {
    stamp: Option<(WorldId, Tick)>,
    active: Option<RenderTarget>,
    targets: HashMap<RenderTarget, Box<CapturedTarget>>,
}

#[derive(Default)]
pub(super) struct CapturedTarget {
    target: Option<RenderFrameTarget>,
    views: Option<Arc<[ExtractedView]>>,
    outlines: bool,
    pub(super) camera_layers: bool,
    override_generation: u64,
    pub(super) scene: CapturedScene,
    pub(super) draws: ViewDraws,
    pub(super) material_requests: PlanState<MaterialRequests>,
    pub(super) plans: PlanState<HashMap<RenderViewId, schedule::PlannedView>>,
    pub(super) wind: crate::wind::ExtractedWind3d,
    pub(super) uploaded: Option<super::FrameData>,
    #[cfg(not(target_family = "wasm"))]
    pub(super) depth_stats:
        HashMap<RenderViewId, Arc<std::sync::OnceLock<super::MaterialSubmissionStats>>>,
    pub(super) selected: bool,
    pub(super) selection: Arc<super::pipeline::MaterialSelection>,
    pub(super) active_features_for_target: bool,
}

impl CapturedTarget {
    pub(super) fn matches(&self, target: RenderFrameTarget) -> bool {
        self.target == Some(target) && self.views.is_some()
    }
    fn reset(&mut self) {
        self.views = None;
        self.scene.clear();
        self.plans.get_mut().clear();
        #[cfg(not(target_family = "wasm"))]
        self.depth_stats.clear();
        self.active_features_for_target = false;
        self.selected = false;
        self.uploaded = None;
        self.draws.inspected_image_reads = None;
        let requests = self.material_requests.get_mut();
        requests.begin();
        requests.concrete = None;
    }
}

impl FrameTargets {
    pub(super) fn probe_demands(&mut self) -> impl Iterator<Item = super::pipeline::ProbeDemand> {
        self.targets
            .values_mut()
            .filter(|t| t.views.is_some())
            .flat_map(|target| target.material_requests.get_mut().probes.drain())
    }

    pub(super) fn concrete(&mut self) -> impl Iterator<Item = &mut super::pipeline::Concrete> {
        self.targets
            .values_mut()
            .filter(|t| t.views.is_some())
            .filter_map(|target| target.material_requests.get_mut().concrete.as_mut())
    }

    pub(super) fn current(&self) -> Option<&CapturedTarget> {
        self.targets.get(&self.active?).map(Box::as_ref)
    }

    pub(super) fn for_recording(&self, target: RenderFrameTarget) -> GpuResult<&CapturedTarget> {
        self.current()
            .filter(|capture| capture.matches(target))
            .required("missing 3D target capture")
    }

    pub(super) fn active(&self) -> &CapturedTarget {
        self.current()
            .expect("3D target selected during extraction")
    }

    pub(super) fn active_mut(&mut self) -> &mut CapturedTarget {
        self.targets
            .get_mut(&self.active.expect("selected target"))
            .expect("captured target")
    }

    pub(super) fn invalidate_materials(&mut self, retired: impl Fn(RenderTarget) -> bool) {
        for (&key, capture) in &mut self.targets {
            if retired(key) {
                capture.material_requests.get_mut().invalidate();
            }
        }
    }

    // Device handles must never survive a pipeline epoch change. Retain the CPU
    // capture and graph inputs in case device initialization occurs during recording.
    pub(super) fn invalidate_pipelines(&mut self) {
        for capture in self.targets.values_mut() {
            capture.material_requests.get_mut().invalidate();
            capture.uploaded = None;
            capture.selection = Default::default();
            capture.selected = false;
            for view in capture.plans.get_mut().values_mut() {
                view.recording = Default::default();
            }
        }
    }

    pub(super) fn clear(&mut self) {
        // Retain allocations and material history for one extraction, keyed by identity.
        self.targets.retain(|_, capture| {
            let used = capture.views.is_some();
            capture.reset();
            used
        });
        self.stamp = None;
        self.active = None;
    }

    fn prepare(&mut self, frame: &RenderFramePacket, outlines: bool) -> bool {
        let key = frame.target().logical_id();
        self.active = Some(key);
        let capture = self.targets.entry(key).or_default();
        capture.camera_layers =
            frame.post_process_mode() == nara_render_core::PostProcessMode::Inherit;
        let same = capture.target == Some(frame.target())
            && capture.override_generation == frame.override_generation()
            && capture.views.as_deref() == Some(frame.views());
        if !same {
            capture.reset();
            capture.target = Some(frame.target());
            capture.override_generation = frame.override_generation();
            capture.views = Some(frame.shared_views());
        }
        let reused = same && capture.outlines == outlines;
        capture.outlines = outlines;
        reused
    }

    pub(super) fn scenes(&self) -> impl Iterator<Item = &CapturedScene> {
        self.targets
            .values()
            .filter(|capture| capture.views.is_some())
            .map(|capture| &capture.scene)
    }

    fn select(&mut self, target: RenderFrameTarget) {
        let key = target.logical_id();
        self.active = self
            .targets
            .get(&key)
            .filter(|t| t.matches(target))
            .map(|_| key);
    }

    fn discard(&mut self, target: RenderFrameTarget) {
        let key = target.logical_id();
        if let Some(capture) = self.targets.get_mut(&key)
            && capture.target == Some(target)
        {
            capture.reset();
            if self.active == Some(key) {
                self.active = None;
            }
        }
    }
}

impl Gpu3dPass {
    fn reset_update_metrics(&mut self) {
        *self.scene.instances.metrics() = Default::default();
        self.motion.pose_upload_bytes = 0;
    }

    fn retire_target(
        &mut self,
        world: &World,
        target: RenderTarget,
        stamp: Option<RenderPresentationStamp>,
    ) {
        let same = |candidate| candidate == target;
        let matches =
            |candidate, submitted| same(candidate) && stamp.is_none_or(|stamp| stamp == submitted);
        self.target_captures.invalidate_materials(same);
        self.gi.retire(matches);
        self.view_jitters.lock().retire_target(target, stamp);
        self.motion.history.retire_target(target, stamp);
        self.csm.retire_target(target, stamp);
        for feature in self.submission_features_mut() {
            feature.retire_targets(&matches);
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.ibl.discard(target, stamp);
            gpu.custom_bindings.retire_targets(same);
        }
        if self.driven.retire_target(target, stamp) || matches!(target, RenderTarget::Window(_)) {
            self.scene.instances.lods.retire_targets(same);
        }

        presentation::MeshPresentation::invalidate(world, target, stamp);
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, publish: bool, submitted: bool) {
        self.gi.finish(frame, publish);
        self.scene
            .instances
            .lods
            .finish_target(frame.target().logical_id(), publish);
        self.view_jitters.lock().finish(frame, publish);
        self.motion.history.finish(frame, publish);
        self.csm.finish(frame, publish);
        if let Some(capture) = self
            .target_captures
            .targets
            .get(&frame.target().logical_id())
        {
            for view in capture.views.as_deref().unwrap_or_default() {
                self.csm.take_recycled(view.id);
            }
        }
        for feature in self.submission_features_mut() {
            feature.finish_target(frame, submitted);
            feature.finish_target_publication(frame, publish);
        }
    }

    fn publish_submitted_target(&mut self, frame: &RenderFramePacket) {
        if self
            .target_captures
            .targets
            .get(&frame.target().logical_id())
            .is_some_and(|t| t.views.is_some())
            && let Some(warm) = &mut self.startup_prewarm
        {
            warm.submitted = true;
        }
        self.finish_target(frame, true, true);
        if let Some(gpu) = &mut self.gpu {
            gpu.finish_target(frame, true, &mut self.scene.instances);
        }
        let pool = self.driven.pool.stats();
        let capture = self
            .target_captures
            .targets
            .get(&frame.target().logical_id())
            .filter(|c| c.matches(frame.target()));
        let Some(capture) = capture else { return };
        let views = capture.views.as_deref().unwrap_or_default();
        self.driven.publish(frame, views, pool, |id| {
            let mut stats = capture
                .plans
                .borrow()
                .get(&id)
                .map(|plan| plan.recording.submission.get())
                .unwrap_or_default();
            #[cfg(not(target_family = "wasm"))]
            if let Some(delta) = capture.depth_stats.get(&id).and_then(|slot| slot.get()) {
                super::record::add_draw_stats(&mut stats, *delta);
            }
            stats.draw_batches = capture.draws.view(id).map_or(0, |view| view.all().len());
            stats.surface_upload_bytes = capture
                .uploaded
                .as_ref()
                .map_or(0, |data| data.surface_upload_bytes);
            stats.bindless = capture.scene.bindless.stats();
            stats
        });
    }

    fn capture_draws(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        has_consumer: &dyn Fn(RenderViewId, &'static str) -> bool,
    ) {
        let outlines = frame
            .views()
            .iter()
            .any(|v| has_consumer(v.id, crate::Outline3d::MASK_LABEL));
        let stamp = (world.id(), world.read_change_tick());
        // begin_frame_extraction already retired the preceding frame. Clearing
        // twice would truncate the retained target slots before their first use.
        if self.target_captures.stamp.is_some_and(|old| old != stamp) {
            self.target_captures.clear();
        }
        self.target_captures.stamp = Some(stamp);
        let reused = self.target_captures.prepare(frame, outlines);
        if !reused {
            let starting = self.starting_pso();
            let capture = self.target_captures.active_mut();
            let inspected = capture.draws.inspected_image_reads.take();
            self.scene
                .capture(&mut capture.scene, world, frame, outlines, &self.lod_views);
            let mut skip = |name, reason| {
                self.view_skips.get_mut().insert(name, reason);
            };
            if capture.scene.transparency != crate::TransparencyMode::Sorted
                && let Some(reason) = self.view_support.oit_error
            {
                skip("oit", reason);
                capture.scene.transparency = crate::TransparencyMode::Sorted;
            }
            capture.scene.disable_ibl =
                !self.view_support.storage_compute || self.view_support.ibl_unsupported;
            use nara_render_core::gpu::post_process::{MOTION_VECTORS_DEMAND, TEMPORAL_AA_DEMAND};
            let render_config = nara_render_settings::ResolvedRenderConfig::for_world(world);
            // Visibility, raster uploads and temporal metadata must agree before batching.
            for view in frame.views() {
                let Some(settings) = capture.scene.views.get_mut(&view.id) else {
                    continue;
                };
                let velocity_demand = has_consumer(view.id, MOTION_VECTORS_DEMAND);
                settings.motion_vectors = world
                    .get::<crate::MotionVectors3d>(view.camera_entity)
                    .map_or(velocity_demand, |motion| motion.enabled);
                settings.taa = settings.motion_vectors && has_consumer(view.id, TEMPORAL_AA_DEMAND);
                settings.ssr = settings.shading == crate::CameraShading3d::Lit
                    && has_consumer(view.id, Render3dShared::SSR_SURFACE_LABEL);
                settings.resolve_device_settings(self.view_support, outlines, &mut skip);
                settings.apply_render_policy(render_config, &mut skip);
            }
            if self.scene.instances.draws.is_empty()
                && let Some(gpu) = &mut self.gpu
                && gpu.instances.release_resident()
            {
                gpu.clear_instance_bindings();
                // The old instance table still held mesh keys during the initial prune.
                self.driven.pool.prune(self.frame);
                capture.draws = ViewDraws::default();
                self.upload_bytes = Vec::new();
            }
            let min_screen_pixels = self.driven.config.resolved_min_screen_pixels();
            capture.draws.stock_shadows = starting;
            let culling = self.driven.cull_limits().map(|limits| CullAdmission {
                limits,
                pool: &mut self.driven.pool,
                frame: self.frame,
            });
            capture
                .scene
                .bindless
                .plan(&self.scene.instances.materials, self.view_support.bindless);
            capture.draws.prepare(
                &self.scene.view(&capture.scene),
                frame,
                culling,
                min_screen_pixels,
            );
            capture.draws.inspected_image_reads = inspected;
        }
        self.target_captures
            .active_mut()
            .draws
            .update_effect_lighting(frame, |view| {
                self.effects
                    .as_ref()
                    .is_some_and(|e| e.inspect_lighting_demand_for_view(world, view))
            });
        self.refresh_shadows(world, frame, has_consumer);
    }

    fn refresh_shadows(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        has_consumer: &dyn Fn(RenderViewId, &'static str) -> bool,
    ) {
        let capture = self.target_captures.active_mut();

        let changed = capture.draws.plan_shadows_with_static_cache(
            &self.scene.view(&capture.scene),
            frame.views(),
            self.features.each_ref().map(Vec::as_slice),
            self.shadow_texture_limit.unwrap_or(u32::MAX),
            |v| has_consumer(v.id, Render3dShared::CSM_LABEL),
            |v| {
                let cut = capture.scene.views.get(&v.id).and_then(|s| s.cut);
                let lighting_cut = world
                    .get::<crate::CameraLightingCut3d>(v.camera_entity)
                    .map(|c| c.revision());
                let hint = self
                    .csm
                    .submitted(v.id)
                    .and_then(|sample| sample.plan_hint(frame, v, cut, lighting_cut));
                (hint, lighting_cut)
            },
        );
        if changed && let Some(inspected) = &capture.draws.inspected_image_reads {
            let mut reads = HashSet::new();
            let result = frame_images::declare(
                &self.scene.view(&capture.scene),
                &capture.draws,
                &mut |image| {
                    reads.insert(image);
                },
            );
            capture.draws.shadow_image_reads_changed = result.is_err() || reads != *inspected;
        }
    }

    pub(super) fn validate_shadow_image_reads(&self) -> GpuResult {
        let capture = self
            .target_captures
            .current()
            .required("missing 3D target capture")?;
        if capture.draws.shadow_image_reads_changed {
            return Err(WgpuRenderError::InvalidTarget(
                "3D feature changed shadow image reads after demand inspection",
            ));
        }
        Ok(())
    }

    pub(super) fn inspect_image_reads(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        has_consumer: &dyn Fn(RenderViewId, &'static str) -> bool,
        read: &mut dyn FnMut(Handle<RenderImage2d>),
    ) -> GpuResult {
        self.capture_draws(world, frame, has_consumer);
        let mut reads = HashSet::new();
        let capture = self.target_captures.active_mut();
        frame_images::declare(
            &self.scene.view(&capture.scene),
            &capture.draws,
            &mut |image| {
                if reads.insert(image) {
                    read(image);
                }
            },
        )?;
        capture.draws.inspected_image_reads = Some(reads);
        capture.draws.shadow_image_reads_changed = false;
        Ok(())
    }

    fn prepare_target(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        has_consumer: &dyn Fn(RenderViewId, &'static str) -> bool,
    ) {
        // 1. Establish visibility and receiver batches, reusing any RTT inspection.
        self.capture_draws(world, frame, has_consumer);

        let capture = self.target_captures.active();
        // 2. Extract effects once against those batches and freeze demand for every view.
        if let Some(effects) = &mut self.effects {
            let layers = capture
                .scene
                .views
                .values()
                .fold(RenderLayers::NONE, |layers, view| {
                    layers.union(view.visibility.layers)
                });
            let mut receivers = frame.views().iter().filter_map(|view| {
                let batches = capture.draws.view(view.id).ok()?;
                let after_opaque = self.features[RenderFeature3dStage::AfterOpaque as usize]
                    .iter()
                    .any(|feature| feature.is_active_for_view(view));
                batches
                    .has_decal_receivers(after_opaque)
                    .then_some((batches.visibility.layers, batches.cull.decal_frustum()))
            });
            let target = frame.target().logical_id();
            let eligible = |entity, layers, bounds: Option<nara_core::BoundingSphere>| {
                frame.composited_views().iter().any(|view| {
                    capture.draws.view(view.id).is_ok_and(|batch| {
                        batch.visibility.sees(entity, layers)
                            && bounds.is_none_or(|sphere| batch.cull.intersects_sphere(sphere))
                    })
                })
            };
            effects.extract(world, target, layers, &eligible, &mut receivers);
            effects.select_target(target);
            if self
                .target_captures
                .active_mut()
                .draws
                .update_effect_lighting(frame, |view| effects.needs_scene_lighting_for_view(view))
            {
                self.refresh_shadows(world, frame, has_consumer);
            }
        }

        // 3. All downstream decisions observe the same final shadow plan.
        self.finalize_target_plan(world, frame);
    }

    fn finalize_target_plan(&mut self, world: &World, frame: &RenderFramePacket) {
        if !self.has_hdr_format
            && frame.post_process_mode() == nara_render_core::PostProcessMode::Inherit
        {
            for check in &self.depth_effect_diagnostics {
                if frame.views().iter().any(|view| {
                    view.mapping_3d().is_some() && (check.requested)(world, frame, view)
                }) {
                    check.inputs_available(false, true);
                }
            }
        }
        let starting = self.starting_pso();
        let capture = self.target_captures.active_mut();
        capture.plans.get_mut().clear();
        #[cfg(not(target_family = "wasm"))]
        capture.depth_stats.clear();
        capture.selected = false;
        capture.uploaded = None;
        capture.wind = crate::wind::ExtractedWind3d::capture(world);
        for view in frame
            .views()
            .iter()
            .filter(|view| view.mapping_3d().is_some())
        {
            if let Some(settings) = capture.scene.views.get_mut(&view.id) {
                // Match the scheduler's raster admission after shadow planning. An admitted
                // OPAQUE_DEPTH feature requests its own resolved depth in that same stage.
                let has_csm = capture
                    .draws
                    .view(view.id)
                    .is_ok_and(|b| b.shadows.cascades.is_some());
                let revisions = self.features.iter().flatten().filter_map(|feature| {
                    let revision = feature.lighting_history_key(view)?;
                    schedule::raster_feature_active(feature.as_ref(), view, has_csm)
                        .then(|| (feature.name(), revision))
                });
                settings.lighting_cut = Some(super::scene::lighting_revision(
                    world,
                    frame,
                    view,
                    settings.fog,
                    revisions,
                ));
            }
        }
        capture.active_features_for_target = frame.views().iter().any(|view| {
            capture.draws.view(view.id).is_ok_and(|b| {
                self.features.iter().flatten().any(|f| {
                    schedule::feature_active(f.as_ref(), view, b.shadows.cascades.is_some())
                })
            })
        });
        self.scene
            .capture_probes(&mut capture.scene, world, &capture.draws);
        {
            let requests = capture.material_requests.get_mut();
            requests.begin();
            requests.pre_skin =
                !self.disable_pre_skin && super::skinning::supported(&self.view_support.limits);
            // Capture lights and lightmaps are known only after capture_probes.
            // Freeze the same lighting for request deduplication and face recording.
            requests.probe_specialization = super::pipeline::ResolvedLighting::new(
                self.specialization_policy,
                capture.scene.probe_specialization,
            );
            requests.concrete = starting.then(Default::default);
        }
        self.prepare_gi_status(world, frame);
    }
}

impl RenderViewPass for Gpu3dPass {
    #[cfg(not(target_family = "wasm"))]
    fn pipelined_transfer(
        &self,
    ) -> Option<nara_render_core::gpu::post_process::RenderViewPassTransfer> {
        Some(|pass| {
            let pass: Box<dyn std::any::Any> = pass;
            pass.downcast::<Self>().expect("registered pass type")
        })
    }

    fn pipeline_cache_fingerprint(&self) -> Option<[u8; 32]> {
        let empty = Default::default();
        Some(
            self.pso_shader_fingerprint(
                self.startup_prewarm
                    .as_ref()
                    .map_or(&empty, |warm| &warm.manifest),
            )
            .into(),
        )
    }

    fn collect_telemetry(&self, telemetry: &mut GpuTelemetry, errors: &mut RenderShaderErrors) {
        telemetry
            .gpu_driven_stats
            .extend(self.driven.published_stats());
        if let Some(gpu) = &self.gpu {
            for (entity, error) in self
                .scene
                .instances
                .binding_errors()
                .chain(gpu.pipelines.rejections())
            {
                errors
                    .material_pipeline_errors
                    .entry(entity)
                    .or_insert_with(|| error.clone());
            }
        }
    }

    fn prepare_device(&mut self, gpu: &GpuContext) {
        self.reset_device_epoch(gpu);
        self.view_support = super::scene::ViewSupport::new(gpu);
        #[cfg(test)]
        if self.force_bindful {
            self.view_support.bindless = None;
        }
        let backend = gpu.adapter().get_info().backend;
        for feature in self.submission_features_mut() {
            feature.prepare_device(gpu.capabilities(), backend);
        }
        self.has_hdr_format = !self.depth_effect_diagnostics.is_empty()
            && gpu.linear_scene_format()
                == Some(nara_render_core::gpu::post_process::HDR_SCENE_FORMAT);
        self.shadow_texture_limit = Some(gpu.device().limits().max_texture_dimension_2d);
        self.driven.prepare_device(gpu);
        #[cfg(not(target_family = "wasm"))]
        if let Some(rt) = &mut self.automatic_rt {
            rt.prepare_device(gpu);
        }
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.view_skips.get_mut().clear();
        self.gi.pending.clear();
        self.reset_update_metrics();
        self.gi.prune_dead(world);
        for feature in self.submission_features_mut() {
            feature.begin_frame_extraction(world, frames, complete);
            feature.inspect_demand(world, frames);
        }
        self.mesh_presentation.set_enabled(world);
        let retained = |target| {
            world
                .get_resource::<nara_render_core::RenderImageTargets>()
                .is_some_and(|targets| targets.is_retained_target(target))
        };
        let alive = |camera| {
            world
                .get::<crate::Camera>(camera)
                .and_then(crate::Camera::pbr)
                .is_some()
        };
        self.view_jitters
            .lock()
            .stage_retirements_retaining(alive, frames, complete, retained);
        self.motion
            .history
            .stage_retirements_retaining(alive, frames, complete, retained);
        // Manual views have no camera identity. ECS identities survive camera removal.
        use nara_render_core::view::CameraViewIdentity;
        type Identity = CameraViewIdentity<crate::Camera>;
        let manual = |e| world.entities().contains(e) && world.get::<Identity>(e).is_none();
        self.csm
            .stage_retirements_retaining(|e| alive(e) || manual(e), frames, complete, retained);
        self.driven.config = world
            .get_resource::<GpuDrivenConfig>()
            .copied()
            .unwrap_or_default();
        self.driven
            .stage_retirements_retaining(frames, complete, retained);
        self.lod_views.capture(world, frames, complete);
        self.lightmap_views.get_mut().clear();
        let has_views = !self.lod_views.is_empty();
        self.extraction_started = true;
        self.target_captures.clear();
        let previous_world = self.scene.instances.world();
        if !has_views || previous_world.is_some_and(|previous| previous != world.id()) {
            self.light_clusters.clear_gpu();
        }
        if previous_world.is_some_and(|previous| !has_views || previous != world.id()) {
            let instances = if previous_world == Some(world.id()) {
                self.scene.instances.take_history()
            } else {
                self.driven.clear_views();
                self.motion = Default::default();
                self.csm = Default::default();
                self.gi = Default::default();
                Default::default()
            };
            self.driven.pool = MeshPool::default();
            self.scene.reset(instances);

            self.target_captures = FrameTargets::default();
            self.upload_bytes = Vec::new();

            if let Some(gpu) = &mut self.gpu {
                gpu.instances = InstanceBuffer::default();
                gpu.clear_instance_bindings();
                gpu.pipelines.clear_material_groups();
            }
        }
        // A world change or the last view retiring can replace the pool above.
        #[cfg(not(target_family = "wasm"))]
        if let Some(rt) = &mut self.automatic_rt {
            rt.bind(world, &self.driven.pool);
        }
        self.scene.instances.lods.prune(world, &self.lod_views);
        self.scene.instances.last_good.clear();
        if let Some(gpu) = &mut self.gpu {
            gpu.pipelines
                .capture_last_good(world, &mut self.scene.instances.last_good);
        }
        self.scene.reflection_extractor.capture_lods(
            world,
            frames,
            self.gpu.as_mut().map(|gpu| &mut gpu.ibl),
            &mut self.lod_views.probes,
        );
        self.scene.instances.begin_extraction();
        self.driven.pool.prune(self.frame.saturating_add(1));
        let budget = RenderMemoryBudget::effective(world);
        self.driven.set_pool_budget(budget.mesh_pool_max_bytes);
        self.memory_budget = Some(budget);
        if let Some(gpu) = &mut self.gpu {
            gpu.apply_memory_budget(budget);
        }
    }

    fn begin_frame(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.frame = self.frame.saturating_add(1);
        let inspected = std::mem::take(&mut self.extraction_started);
        if !inspected {
            self.lightmap_views.get_mut().clear();
            self.view_skips.get_mut().clear();
            self.reset_update_metrics();
            self.target_captures.clear();
            self.lod_views.capture(world, frames, false);
            self.scene.instances.begin_extraction();
        }
        for feature in self.submission_features_mut() {
            if inspected {
                feature.extract_inspected(world, frames);
            } else {
                feature.extract(world, frames);
            }
        }

        self.mesh_presentation.abort_recording();

        if let Some(effects) = &mut self.effects {
            effects.begin_frame(self.frame, frames);
        }
        self.driven.begin_frame();
        if let Some(gpu) = &mut self.gpu {
            gpu.pipelines
                .begin_frame(self.frame, self.startup_prewarm.as_ref());
            gpu.geometry.begin_frame(self.frame);
            gpu.motion.prune(self.frame);
            if let Some(exposure) = &mut gpu.auto_exposure {
                exposure.begin_frame();
            }
            if let Some(gtao) = &mut gpu.gtao {
                gtao.begin_frame();
            }
            if let Some(msaa) = &mut gpu.msaa {
                msaa.begin_frame();
            }
            gpu.normal.begin_frame();
            gpu.sky_groups.begin_frame();
            gpu.surface_resolve_groups.begin_frame();
            gpu.images.begin_frame(self.frame);
            gpu.custom_bindings.begin_frame(world, self.frame);
            gpu.ibl.begin_frame();
            gpu.lightmaps.begin_frame();
        }
    }

    fn begin_target(&mut self, target: RenderFrameTarget) {
        self.target_captures.select(target);
        if let Some(effects) = &mut self.effects {
            effects.select_target(target.logical_id());
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.pipelines.material_selection = self
                .target_captures
                .current()
                .filter(|capture| capture.selected)
                .map(|capture| Arc::clone(&capture.selection));
            gpu.ibl.begin_target();
        }
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        // Successful targets publish their observations after frame extraction finishes.
        if !submitted {
            self.gi.pending.clear();
            if self.target_captures.stamp.is_some() {
                self.target_captures.clear();
            }
            // Target validation can reject a plan after inspecting its draws, before begin_frame.
            if self.extraction_started {
                self.reset_update_metrics();
            }
        }
        self.extraction_started = false;
        self.view_jitters.lock().finish_retirements(submitted);
        self.motion.history.finish_retirements(submitted);
        self.csm.finish_retirements(submitted);
        self.driven.finish_retirements(submitted);
        self.scene.instances.lods.finish_extraction(submitted);
        // The renderer settles extraction even after abort_frame or early validation
        // failure. This is the sole commit/rollback callback for submission features.
        for feature in self.submission_features_mut() {
            feature.finish_frame_extraction(submitted);
        }
    }

    fn on_removed(&mut self) {
        self.light_clusters.clear_gpu();
        #[cfg(not(target_family = "wasm"))]
        if let Some(rt) = &mut self.automatic_rt {
            *rt = Default::default();
        }
        self.view_skips.get_mut().clear();
        self.gi = Default::default();
        *self.view_jitters.lock() = Default::default();
        self.motion.history = Default::default();
        self.csm = Default::default();
    }

    fn abort_frame(&mut self) {
        self.lightmap_views.get_mut().clear();
        self.motion.history.recording = None;
        self.gi.pending.clear();
        self.view_jitters.lock().abort();
        self.motion.history.abort();
        self.csm.abort();
        for capture in self.target_captures.targets.values() {
            for view in capture.views.as_deref().unwrap_or_default() {
                self.csm.take_recycled(view.id);
            }
        }
        self.scene.instances.lods.finish_extraction(false);
        self.mesh_presentation.abort_recording();
        self.target_captures.clear();

        if let Some(effects) = &mut self.effects {
            effects.abort_frame();
        }
        self.driven.abort_frame();
        if let Some(gpu) = &mut self.gpu {
            gpu.abort_frame(&mut self.scene.instances);
        }
    }

    fn finish_unpresented_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        self.driven.discard(frame);
        self.finish_target(frame, false, submitted);
        self.target_captures.discard(frame.target());
        if submitted {
            self.csm.retire_target(frame.temporal_target(), None);
        }
        if let Some(gpu) = &mut self.gpu
            && gpu.finish_target(frame, submitted, &mut self.scene.instances)
        {
            self.motion.history.recording = None;
        }
    }

    fn extract(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        has_consumer: &dyn Fn(RenderViewId, &'static str) -> bool,
    ) {
        self.prepare_target(world, frame, has_consumer);
    }

    fn collect_mip_demands(&self, out: &mut Vec<nara_render_core::gpu::ImageMipDemand>) {
        fn emit_scene(scene: &CapturedScene, out: &mut Vec<nara_render_core::gpu::ImageMipDemand>) {
            for view in scene.views.values() {
                if let Some(Background::Skybox {
                    image: Some(image), ..
                }) = &view.background
                {
                    out.push(nara_render_core::gpu::ImageMipDemand::pinned(
                        image.content_hash(),
                    ));
                }
            }
        }
        for capture in self
            .target_captures
            .targets
            .values()
            .filter(|t| t.views.is_some())
        {
            out.extend(capture.draws.mip_demands.values().copied());
            emit_scene(&capture.scene, out);
        }
    }

    fn frame_image_reads(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        _device: &wgpu::Device,
        has_consumer: &dyn Fn(RenderViewId, &'static str) -> bool,
        read: &mut dyn FnMut(Handle<RenderImage2d>),
    ) -> GpuResult {
        self.inspect_image_reads(world, frame, has_consumer, read)
    }

    fn requires_linear_scene(&self) -> bool {
        let Some(capture) = self.target_captures.current() else {
            return false;
        };
        capture.active_features_for_target
            || capture.draws.uses_scene_color()
            || capture.scene.views.values().any(|view| {
                view.auto_exposure.is_some()
                    || view.ssil.is_some()
                    || matches!(view.background, Some(Background::Atmosphere(_)))
            })
    }

    fn plan_submission(&self, graph: &mut SubmissionGraph<'_>) -> GpuResult {
        schedule::plan_pre_visibility(graph, &self.pre_visibility)
    }

    fn record_submission(
        &mut self,
        context: &mut SubmissionPassContext<'_>,
        step: usize,
    ) -> GpuResult {
        self.record_pre_visibility(context, step)
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> GpuResult {
        self.validate_shadow_image_reads()?;
        schedule::plan(self, graph, view)?;
        // Missing shared writers remove the candidate before its record hook runs.
        for check in &self.depth_effect_diagnostics {
            if graph.has_shared_transient_consumer(check.demand) {
                check.inputs_available(
                    self.has_hdr_format,
                    graph.has_shared_transient_producer(Render3dShared::DEPTH_LABEL),
                );
            }
        }
        if self
            .target_captures
            .active()
            .scene
            .views
            .get(&view.id)
            .is_some_and(|settings| settings.auto_exposure.is_some())
        {
            for i in 0..2 {
                self.plan_step(super::pso_delivery::Auxiliary::Exposure(i));
            }
            graph.history_textures([super::auto_exposure::history_texture()], false);
            graph.read_final_color(
                nara_render_core::graph::PassId("nara.3d.auto_exposure"),
                schedule::AUTO_EXPOSURE,
            );
        }
        Ok(())
    }

    fn has_startup_prewarm(&self) -> bool {
        self.startup_prewarm.is_some()
    }

    fn prepare_draw_pipelines(&mut self, gpu: &GpuContext) -> GpuResult {
        self.prewarm_incremental(gpu)?;
        let starting = self.starting_pso();
        if starting
            && self
                .startup_prewarm_report()
                .is_some_and(|r| r.validating != 0)
        {
            return Err(WgpuRenderError::GpuBoundaryBusy);
        }
        if let Some(device) = &mut self.gpu {
            device.pipelines.begin_recording(starting);
        }
        Ok(())
    }

    fn step_startup_prewarm(
        &mut self,
        gpu: &GpuContext,
        budget: Option<usize>,
    ) -> GpuResult<Option<nara_render_core::gpu::PsoPrewarmReport>> {
        Ok(self
            .step_startup_prewarm(gpu, budget)?
            .filter(|report| report.blocking > 0))
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> GpuResult {
        self.record_step(context, view, step, pass)
    }

    fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
        Some(self)
    }

    fn clear_caches(&mut self) {
        self.view_skips.get_mut().clear();
        self.gi = Default::default();
        *self.view_jitters.lock() = Default::default();
        self.lightmap_views.get_mut().clear();
        self.wind_noise = None;
        self.mesh_presentation = presentation::MeshPresentation::default();
        self.target_captures = FrameTargets::default();
        self.reset_device_state();
        self.driven = GpuDriven::default();
        #[cfg(not(target_family = "wasm"))]
        if let Some(rt) = &mut self.automatic_rt {
            *rt = Default::default();
        }
    }
}

impl RenderPresentationHook for Gpu3dPass {
    fn on_window_submitted(&mut self, _: &World, frame: &RenderFramePacket) {
        self.publish_submitted_target(frame);
    }

    fn on_window_discarded(
        &mut self,
        window: nara_window::WindowId,
        stamp: RenderPresentationStamp,
    ) {
        let target = RenderTarget::Window(window);
        if let Some(gpu) = &mut self.gpu {
            gpu.ibl.discard(target, Some(stamp));
        }
        for feature in self.submission_features_mut() {
            feature.discard_presentation(target, stamp);
        }
    }

    fn on_presented(&mut self, _world: &mut World, _frame: &RenderFramePacket) -> GpuResult {
        Ok(())
    }

    fn on_image_submitted(&mut self, _world: &World, frame: &RenderFramePacket) {
        self.publish_submitted_target(frame);
    }

    fn collect_target_presentation(
        &mut self,
        frame: &RenderFramePacket,
        snapshots: &mut nara_render_core::gpu::TargetPresentations,
    ) {
        self.mesh_presentation.collect(frame, snapshots);
    }

    fn on_image_invalidated(
        &mut self,
        world: &World,
        image: Handle<RenderImage2d>,
        stamp: Option<RenderPresentationStamp>,
    ) {
        self.retire_target(world, RenderTarget::Image(image), stamp);
    }

    fn on_surface_invalidated(&mut self, world: &mut World, window: nara_window::WindowId) {
        self.retire_target(world, RenderTarget::Window(window), None);
    }

    fn on_surface_detached(&mut self, _world: &mut World) {
        let window_target = |target: RenderTarget| target.window_id(None).is_some();
        self.target_captures.invalidate_materials(window_target);
        self.gi.retire(|target, _| window_target(target));
        self.view_jitters.lock().retire_windows();
        self.motion.history.retire_windows();
        self.csm.retire_windows();
        self.driven.retire_targets(window_target, None);
        self.scene.instances.lods.retire_targets(window_target);
        for feature in self.submission_features_mut() {
            feature.retire_targets(&|target, _| window_target(target));
        }

        if let Some(gpu) = &mut self.gpu {
            gpu.ibl.discard_matching(window_target);
            gpu.custom_bindings.retire_targets(window_target);
        }
        self.mesh_presentation.detach(_world);
    }
}
