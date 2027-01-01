use std::{cell::RefCell, task::Waker};

use crate::{
    FeatureFlags, MsaaSamples, RenderEffects3d, RenderFeature3d, RenderFeature3dView, ViewJitters3d,
};
use nara_asset::AssetProductRef;
use nara_ecs::{CachedQuery, Entity};
use nara_pbr_shader::{PsoManifest, Shader3dAsset};
use nara_render_core::{
    ExtractedView, RenderTarget, RenderViewId, ViewLoadOp,
    gpu::{
        GpuContext, GpuEpoch, PersistentPipelineCache, WgpuRenderError, begin_depth_pass_with_load,
        premultiplied_clear_color, set_viewport, validate_viewport,
    },
};

type GpuResult<T = ()> = Result<T, WgpuRenderError>;

/// A missing resource promised by the view plan is a target error.
trait Required<T> {
    fn required(self, reason: &'static str) -> GpuResult<T>;
}

impl<T> Required<T> for Option<T> {
    fn required(self, reason: &'static str) -> GpuResult<T> {
        self.ok_or(WgpuRenderError::InvalidTarget(reason))
    }
}

fn presentation_pose(
    world: &nara_ecs::World,
    entity: Entity,
    transform: &nara_scene::spatial::GlobalTransform,
) -> nara_core::Affine3A {
    world
        .get_resource::<nara_render_data::CameraPresentationPoses>()
        .map_or_else(
            || transform.affine(),
            |poses| poses.resolve(entity, transform),
        )
}

/// The same ordered partition is used by parallel extraction and serial Wasm.
fn map_chunks<T: Sync, U: Default + Send>(
    input: &[T],
    out: &mut Vec<U>,
    chunk: usize,
    parallel: bool,
    evaluate: impl Fn(&T) -> U + Sync,
) {
    out.clear();
    out.resize_with(input.len(), U::default);
    let fill = |(src, dst): (&[T], &mut [U])| {
        for (from, to) in src.iter().zip(dst) {
            *to = evaluate(from);
        }
    };
    let chunks = input.chunks(chunk).zip(out.chunks_mut(chunk));
    #[cfg(not(target_arch = "wasm32"))]
    if parallel {
        let fill = &fill;
        nara_app::tasks::compute_pool().scope(|scope| {
            for pair in chunks {
                scope.spawn(async move { fill(pair) });
            }
        });
        return;
    }
    #[cfg(target_arch = "wasm32")]
    let _ = parallel;
    chunks.for_each(fill);
}

mod auto_exposure;
mod binding_budget;
mod bindings;
mod gtao;
mod reflection_probe;
mod selection;
pub use binding_budget::assert_webgpu_core_layout;
pub use reflection_probe::ReflectionProbe3d;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/unit/gpu/auto_exposure.rs"]
mod auto_exposure_tests;
mod batch;
#[cfg(test)]
#[path = "../tests/unit/extract/camera/presentation.rs"]
mod camera_presentation;
pub mod clusters;
mod custom_bindings;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/unit/gpu/detail_showcase.rs"]
mod detail_showcase;
mod draw;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/unit/gpu/extension_render_tests.rs"]
mod extension_render_tests;
pub mod fog;
mod frame;
mod frame_images;
pub(crate) mod gi_status;
mod gpu_driven;
pub(super) mod ibl;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/unit/gpu/ibl_capture_tests.rs"]
mod ibl_capture_tests;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/unit/gpu/ibl_render_tests.rs"]
mod ibl_render_tests;
mod instances;
pub(crate) mod lighting;
mod lightmap;
mod local_shadows;
mod lod;
mod material;
mod mesh_replay;
mod morph;
mod motion;
mod obb;
pub use obb::ObbInverseAxes;
mod oit;
mod pipeline;
pub use pipeline::scene_lighting_layout_entries;

pub(crate) mod presentation;
mod pso_delivery;
mod raster;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/common/mod.rs"]
mod readback;
mod record;
mod reflectance;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/unit/gpu/reflections/tests.rs"]
mod reflection_tests;
pub mod rt_scene;
mod scene;
pub use nara_render_data_3d::ViewVisibility;
pub use selection::{SelectionMask3dPass, SelectionMesh3d, SelectionSnapshot3d};
mod schedule;
mod shadow_pass;
mod shadows;
pub mod skinning;
mod view_pass;

use batch::{ViewBatches, ViewDraws};
use clusters::ClusterLists;
use custom_bindings::CustomBindings;
use draw::{DrawCommand, DrawPass, MeshDrawContext};
use frame::{FrameData, GeometryBindings, InstanceBuffer};
pub use gpu_driven::GpuDrivenConfig;
use gpu_driven::{GpuDriven, IndirectView};
use gtao::GtaoPipelines;
pub(super) mod screen_lighting;
use ibl::IblRenderer;
pub use instances::MultiMesh3dUpdateMetrics;
pub use lightmap::{LightAtlasAdmission, LightAtlasDrop, LightAtlasFallback, LightAtlasSource};
use lightmap::{LightmapCache, LightmapViews};
use lod::LodViews;
use material::ImageBindings;
pub use material::ScalarAtlasStats;
use nara_render_core::gpu::MsaaPipelines;
use nara_render_core::gpu::mesh_asset::{MeshPool, Vertex};
pub use nara_render_core::gpu::{GpuDrivenMode, GpuDrivenStats};
pub use nara_render_core::gpu::{PsoPrewarmOutcome, PsoPrewarmReport};
pub use nara_render_settings::{BindlessAdmissionStats, MaterialSubmissionStats};
use pipeline::{DEPTH_FORMAT, MaterialRequests, Pipelines};
pub use pipeline::{
    PbrSpecialization, PbrSpecializationPolicy, PipelineSkip3d, PsoPrewarmDemand, PsoPrewarmTarget,
};
use pso_delivery::StartupPrewarm;
pub use pso_delivery::configure_pso_prewarm;
#[cfg(any(unix, windows))]
pub use pso_delivery::read_pso_manifest;
use raster::ColorBindings;
pub use scene::CameraGeometry3d;
use scene::{Background, Scene};
use shadow_pass::ShadowCommand;
use shadows::ShadowFallback;
pub use shadows::{CascadeRedraw, CascadeStats};
use view_pass::FrameTargets;

/// Reports missing inputs for a registered HDR effect which consumes resolved depth.
/// The predicate is also consulted when the device cannot plan linear effects at all.
pub struct DepthEffectDiagnostics {
    pub demand: &'static str,
    pub requested:
        fn(&nara_ecs::World, &nara_render_core::RenderFramePacket, &ExtractedView) -> bool,
    pub missing_inputs: fn(),
}

impl DepthEffectDiagnostics {
    /// Check the candidate before shared-resource resolution can discard it.
    pub fn inputs_available(&self, hdr: bool, depth: bool) -> bool {
        if !hdr || !depth {
            (self.missing_inputs)();
            return false;
        }
        true
    }
}

/// Native metallic-roughness rendering for the host's ordered 3D views.
#[derive(Default)]
pub struct Gpu3dPass {
    disable_pre_skin: bool,
    specialization_policy: PbrSpecializationPolicy,
    depth_effect_diagnostics: Vec<DepthEffectDiagnostics>,
    has_hdr_format: bool,
    view_support: scene::ViewSupport,
    view_skips:
        view_pass::PlanState<std::collections::BTreeMap<&'static str, pipeline::PipelineSkip3d>>,
    #[cfg(test)]
    force_bindful: bool,
    frame: u64,
    wind_noise: Option<crate::wind::WindNoise>,
    wind_history: nara_render_core::gpu::ViewHistory<crate::wind::CommittedWind>,
    extraction_started: bool,
    lod_views: LodViews,
    lightmap_views: RefCell<LightmapViews>,
    view_jitters: ViewJitters3d,
    motion: motion::MotionFrame,
    csm: nara_render_core::gpu::ViewHistory<shadows::Cache>,

    mesh_presentation: presentation::MeshPresentation,
    target_captures: FrameTargets,
    scene: scene::SceneWorld,
    effects: Option<Box<dyn RenderEffects3d>>,
    light_clusters: ClusterLists,
    upload_bytes: Vec<u8>,
    gpu: Option<DeviceData>,
    driven: GpuDriven,
    #[cfg(not(target_family = "wasm"))]
    automatic_rt: Option<rt_scene::automatic::AutomaticRt>,
    pipeline_cache: Option<PersistentPipelineCache>,

    shadow_texture_limit: Option<u32>,
    gi: gi_status::GiDiagnostics,
    startup_prewarm: Option<StartupPrewarm>,
    redraw_waker: Option<Waker>,
    memory_budget: Option<nara_render_core::gpu::RenderMemoryBudget>,
    features: [Vec<Box<dyn RenderFeature3d>>; 4],
    pre_visibility: Vec<Box<dyn RenderFeature3d>>,
}

impl Gpu3dPass {
    /// Register a diagnostic alongside its pipeline-specific post-process pass.
    pub fn add_depth_effect_diagnostics(&mut self, check: DepthEffectDiagnostics) {
        self.depth_effect_diagnostics.push(check);
    }

    /// Returns a copy of the latest instance work counters.
    #[must_use]
    pub fn multi_mesh_update_metrics(&self) -> MultiMesh3dUpdateMetrics {
        MultiMesh3dUpdateMetrics {
            motion_upload_bytes: self.motion.pose_upload_bytes,
            ..self.scene.instances.metrics_snapshot()
        }
    }

    /// Returns the last lightmap and light-cookie admission report on the active device.
    pub fn light_atlas_admission(&self) -> Option<&LightAtlasAdmission> {
        self.gpu.as_ref().map(|gpu| gpu.lightmaps.admission())
    }

    /// Returns scalar atlas residency on the current device, including pending and in-flight work.
    pub fn scalar_atlas_stats(&self) -> Option<ScalarAtlasStats> {
        self.gpu.as_ref().map(|gpu| gpu.images.scalar_stats())
    }

    pub(crate) fn with_view_jitters(view_jitters: ViewJitters3d) -> Self {
        Self {
            view_jitters,
            ..Self::default()
        }
    }

    /// Accesses this renderer's per-view jitter samples during and after submission.
    #[must_use]
    pub const fn view_jitters(&self) -> &ViewJitters3d {
        &self.view_jitters
    }

    pub fn specialization_policy(&self) -> PbrSpecializationPolicy {
        self.specialization_policy
    }

    /// Change between frames. A new policy starts a fresh pipeline epoch and
    /// replays explicit prewarm requests from their original view requirements.
    pub fn set_specialization_policy(&mut self, policy: PbrSpecializationPolicy) {
        if self.specialization_policy == policy {
            return;
        }
        self.specialization_policy = policy;
        if let Some(warm) = &mut self.startup_prewarm {
            warm.set_policy(policy);
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.pipelines.reset_for_specialization_policy();
        }
        self.target_captures.invalidate_pipelines();
        self.scene.instances.last_good.clear();
    }

    /// Supplies the persistent driver cache used by subsequent pipeline creation on its device.
    pub fn set_pipeline_cache(&mut self, cache: Option<PersistentPipelineCache>) {
        if let Some(gpu) = &mut self.gpu {
            let resolved = cache
                .as_ref()
                .and_then(|cache| cache.pipeline_cache_for(&gpu.device))
                .cloned();
            gpu.pipeline_cache = resolved.clone();
            gpu.pipelines.set_pipeline_cache(resolved);
        }
        self.pipeline_cache = cache;
    }

    /// Stock draw misses since device initialization or the last policy change.
    pub fn stock_draw_pipeline_misses(&self) -> usize {
        self.gpu
            .as_ref()
            .map_or(0, |device| device.pipelines.stock_draw_misses)
    }

    /// Warms mesh variants with the base lighting specialization resolved by the active policy.
    /// For dynamic lighting, pass `Some(demand)` to [`Self::prewarm_pso_view`]. Pending browser
    /// validation is serviced at frame boundaries or by calling this method again.
    pub fn prewarm_pso_manifest<'a>(
        &mut self,
        context: &GpuContext,
        manifest: &PsoManifest,
        target: &PsoPrewarmTarget,
        resolve_shader: impl Fn(AssetProductRef) -> Option<&'a Shader3dAsset>,
    ) -> GpuResult<PsoPrewarmReport> {
        self.prewarm_pso_view(context, manifest, target, None, resolve_shader)
    }

    /// Prewarm one planned view. `None` enumerates mesh variants at the active policy's base
    /// lighting specialization. Pass `Some(demand)` for views with dynamic lighting features.
    pub fn prewarm_pso_view<'a>(
        &mut self,
        context: &GpuContext,
        manifest: &PsoManifest,
        target: &PsoPrewarmTarget,
        demand: Option<PsoPrewarmDemand>,
        resolve_shader: impl Fn(AssetProductRef) -> Option<&'a Shader3dAsset>,
    ) -> GpuResult<PsoPrewarmReport> {
        self.prewarm_pso_views(
            context,
            [(manifest, target.clone(), demand)],
            resolve_shader,
        )
    }

    /// Expand all requested views into one inventory so shared variants count only once.
    pub fn prewarm_pso_views<'a, 'm>(
        &mut self,
        context: &GpuContext,
        views: impl IntoIterator<Item = (&'m PsoManifest, PsoPrewarmTarget, Option<PsoPrewarmDemand>)>,
        resolve_shader: impl Fn(AssetProductRef) -> Option<&'a Shader3dAsset>,
    ) -> GpuResult<PsoPrewarmReport> {
        let start = nara_app::profiling::TraceInstant::now();
        if context.is_lost() {
            return Err(WgpuRenderError::DeviceLost);
        }
        let frame = self.frame;
        self.device_data(context)?.pipelines.poll_groups(frame);
        self.driven.prepare_device(context);
        let indirect = self.driven.supports_indirect();
        let gpu = self.gpu.as_mut().expect("3D device data initialized");
        let mut plan = pipeline::WarmPlan::new(self.specialization_policy);
        let support = scene::ViewSupport::new(context);
        plan.limits = Some(support.limits);
        let mut diagnostics = Vec::new();
        let mut steps = std::collections::HashSet::new();
        for (manifest, target, demand) in views {
            let rows = manifest.entries();
            for &format in &target.color_formats {
                for &requested in &target.sample_counts {
                    let mut samples = requested;
                    if samples == MsaaSamples::X4
                        && let Some(view) = demand
                        && let Some(f) = support
                            .for_format(context, format)
                            .msaa_error(view.mrt.velocity, view.needs_outline(rows))
                    {
                        samples = MsaaSamples::Off;
                        gpu.pipelines
                            .stats
                            .skipped
                            .insert("msaa", pipeline::PipelineSkip3d::Msaa(f));
                        diagnostics.push(PsoPrewarmOutcome::Unsupported);
                    }
                    let target = PsoPrewarmTarget {
                        color_formats: vec![format],
                        sample_counts: vec![samples],
                    };
                    Self::prepare_prewarm(rows, format, samples, demand, indirect, &mut steps);
                    plan.collect(
                        rows,
                        &target,
                        |reference, _| {
                            resolve_shader(reference).ok_or(PsoPrewarmOutcome::Unsupported)
                        },
                        indirect,
                        demand,
                    );
                }
            }
        }
        for step in steps {
            let outcome = step.prewarm(gpu, &mut self.driven, context, frame);
            if matches!(
                outcome,
                PsoPrewarmOutcome::Unsupported | PsoPrewarmOutcome::Failed
            ) {
                diagnostics.push(outcome);
            }
        }
        let mut report = gpu
            .pipelines
            .submit_prewarm(plan, frame, &mut Default::default());
        for outcome in diagnostics {
            report.record(outcome, 1);
        }
        report.elapsed_ms = start.elapsed().as_millis() as u64;
        Ok(report)
    }

    fn prepare_prewarm(
        entries: &[nara_pbr_shader::PsoManifestEntry],
        format: wgpu::TextureFormat,
        samples: MsaaSamples,
        demand: Option<PsoPrewarmDemand>,
        indirect: bool,
        steps: &mut std::collections::HashSet<pso_delivery::Auxiliary>,
    ) {
        let warm_opaque = samples == MsaaSamples::Off
            && entries.iter().any(|entry| {
                entry.passes.contains(nara_pbr_shader::PsoPassMask::MESH)
                    && entry.alpha.blend().is_none()
            });
        use pso_delivery::Auxiliary::*;
        let velocity = demand.is_none_or(|d| d.mrt.velocity);
        pipeline::ViewPrewarm::for_manifest(entries, demand).steps(format, samples, |key| {
            steps.insert(key);
        });
        if samples == MsaaSamples::X4 {
            steps.insert(DepthResolve);
            if velocity {
                steps.extend([
                    Motion(motion::Fullscreen::SurfaceMsaa),
                    Motion(motion::Fullscreen::Resolve),
                ]);
            }
        }
        if warm_opaque {
            if indirect && demand.is_none_or(|d| d.indirect) {
                steps.extend((0..7).map(Driven));
            }
            if entries
                .iter()
                .any(|e| e.tier == nara_pbr_shader::MaterialLayoutTier::FullPbr)
            {
                steps.insert(Scalar);
            }
            if velocity {
                steps.insert(Motion(motion::Fullscreen::Surface));
            }
            steps.extend((0..3).map(Gtao));
        }
    }

    /// Clears startup prewarming and its pending or failed validation.
    /// Admitted pipelines remain cached.
    pub fn clear_prewarming(&mut self) {
        self.startup_prewarm = None;
        if let Some(gpu) = &mut self.gpu {
            gpu.pipelines.clear_prewarming();
        }
    }

    /// Supplies a host redraw waker for pending validation and staged material resources.
    /// With no override, the renderer uses its GPU context's host wake hook when available.
    pub fn set_redraw_waker(&mut self, waker: Option<Waker>) {
        self.redraw_waker = waker;
        if let Some(gpu) = &mut self.gpu {
            gpu.pipelines.redraw_waker = self
                .redraw_waker
                .clone()
                .or_else(|| gpu.context_waker.clone());
        }
    }

    /// Derives a driver-cache fingerprint from the stock shaders and a cooked shader inventory.
    #[must_use]
    pub fn pso_shader_fingerprint(&self, manifest: &PsoManifest) -> blake3::Hash {
        self.fingerprint_with_replays(manifest, Self::replay_sources())
    }

    fn replay_sources() -> [&'static str; 12] {
        [
            crate::shader::builtin::normal_material(),
            crate::shader::builtin::mrt_normal(),
            crate::shader::builtin::mrt_velocity(),
            crate::shader::builtin::mrt_both(),
            crate::shader::builtin::mrt_glass_normal(),
            crate::shader::builtin::mrt_glass_both(),
            crate::shader::builtin::reflectance_full(),
            crate::shader::builtin::reflectance_lean(),
            crate::shader::builtin::reflectance_unlit(),
            crate::shader::builtin::motion_material(),
            crate::shader::builtin::motion_material_msaa(),
            crate::shader::builtin::transparent_material(),
        ]
    }

    fn fingerprint_with_replays(
        &self,
        manifest: &PsoManifest,
        replays: [&str; 12],
    ) -> blake3::Hash {
        use nara_pbr_shader::builtin::{
            MTOON, MTOON_NO_CLOUD, MTOON_OUTLINE, MTOON_OUTLINE_NO_CLOUD, PBR, PBR_FALLBACK_FULL,
            PBR_FALLBACK_FULL_NO_CLOUD, PBR_FALLBACK_UNLIT, PBR_LEAN, PBR_LEAN_NO_CLOUD,
            PBR_NO_CLOUD, PBR_TRANSMISSION, PBR_TRANSMISSION_NO_CLOUD, PBR_VIEW_FULL,
            PBR_VIEW_FULL_CLOUD, PBR_VIEW_FULL_CLOUD_WIND, PBR_VIEW_FULL_WIND, PBR_VIEW_LEAN,
            PBR_VIEW_LEAN_CLOUD, PBR_VIEW_LEAN_CLOUD_WIND, PBR_VIEW_LEAN_WIND, PBR_VIEW_UNLIT,
            PBR_VIEW_UNLIT_WIND,
        };
        let mut fingerprint = blake3::Hasher::new();
        fingerprint.update(b"nara.pso.3d.v1");
        for source in [
            MTOON(),
            MTOON_NO_CLOUD(),
            MTOON_OUTLINE(),
            MTOON_OUTLINE_NO_CLOUD(),
            PBR(),
            PBR_NO_CLOUD(),
            PBR_FALLBACK_FULL(),
            PBR_FALLBACK_FULL_NO_CLOUD(),
            PBR_LEAN(),
            PBR_LEAN_NO_CLOUD(),
            PBR_VIEW_LEAN_CLOUD(),
            PBR_VIEW_LEAN_CLOUD_WIND(),
            PBR_FALLBACK_UNLIT(),
            PBR_TRANSMISSION(),
            PBR_TRANSMISSION_NO_CLOUD(),
            PBR_VIEW_FULL(),
            PBR_VIEW_FULL_CLOUD(),
            PBR_VIEW_FULL_WIND(),
            PBR_VIEW_FULL_CLOUD_WIND(),
            PBR_VIEW_LEAN(),
            PBR_VIEW_LEAN_WIND(),
            PBR_VIEW_UNLIT(),
            PBR_VIEW_UNLIT_WIND(),
        ]
        .into_iter()
        .chain(replays)
        {
            fingerprint.update(blake3::hash(source.as_bytes()).as_bytes());
        }
        for digest in manifest
            .entries()
            .iter()
            .filter_map(|entry| entry.shader_digest)
        {
            fingerprint.update(&digest);
        }
        if let Some(owner) = &self.effects {
            fingerprint.update(&owner.pso_shader_fingerprint());
        }
        for feature in self
            .pre_visibility
            .iter()
            .chain(self.features.iter().flatten())
        {
            fingerprint.update(&feature.pso_shader_fingerprint());
        }
        fingerprint.finalize()
    }

    /// Returns the validation rejection for the latest requested material generation of an entity.
    #[must_use]
    pub fn material_pipeline_error(&self, entity: Entity) -> Option<&WgpuRenderError> {
        self.scene
            .instances
            .binding_errors()
            .find_map(|(id, e)| (id == entity).then_some(e))
            .or_else(|| self.gpu.as_ref()?.pipelines.rejection(entity))
    }

    /// Returns statistics for the latest submitted frame of this target and view.
    #[must_use]
    pub fn gpu_driven_stats(
        &self,
        target: RenderTarget,
        view: RenderViewId,
    ) -> Option<GpuDrivenStats> {
        self.driven.stats(target, view)
    }

    /// Actual mesh calls in the latest submitted frame for this target and view.
    #[must_use]
    pub fn view_submission_stats(
        &self,
        target: RenderTarget,
        view: RenderViewId,
    ) -> Option<MaterialSubmissionStats> {
        self.driven.submission_stats(target, view)
    }

    /// Discards temporal occlusion history for a camera cut that reuses a view ID.
    pub fn reset_hiz_history(&mut self, target: RenderTarget, view: RenderViewId) {
        self.driven.reset_history(target, view);
    }

    fn reset_device_epoch(&mut self, context: &GpuContext) {
        // Frame extraction can bind RT before the first DeviceData allocation.
        #[cfg(not(target_family = "wasm"))]
        if let Some(rt) = &mut self.automatic_rt {
            rt.invalidate_if_stale(context);
        }
        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.epoch != context.epoch())
        {
            self.reset_device_state();
        }
    }

    fn reset_device_state(&mut self) {
        self.light_clusters.clear_gpu();
        if let Some(warm) = &mut self.startup_prewarm {
            warm.invalidate_epoch();
        }
        self.target_captures.invalidate_pipelines();
        self.scene.instances.last_good.clear();
        self.gpu = None;
        self.motion = Default::default();
        self.wind_history = Default::default();
        self.csm = Default::default();
        self.pipeline_cache = None;
        if let Some(effects) = &mut self.effects {
            effects.clear_caches();
        }
        self.clear_feature_caches();
    }

    fn device_data(&mut self, context: &GpuContext) -> GpuResult<&mut DeviceData> {
        self.reset_device_epoch(context);
        if let Some(ref mut gpu) = self.gpu {
            return Ok(gpu);
        }
        let cache = self
            .pipeline_cache
            .as_ref()
            .and_then(|cache| cache.pipeline_cache_for(context.device()))
            .or_else(|| context.pipeline_cache())
            .cloned();
        let mut gpu = DeviceData::new(context, cache)?;
        if let Some(budget) = self.memory_budget {
            gpu.apply_memory_budget(budget);
        }
        gpu.pipelines.redraw_waker = self
            .redraw_waker
            .clone()
            .or_else(|| gpu.context_waker.clone());
        Ok(self.gpu.insert(gpu))
    }

    /// Adds a feature for every 3D view. Ordinary and [`FeatureFlags::LATE_DRAW`] features
    /// each run in registration order, with the ordinary features first within the stage.
    /// Use [`crate::RenderFeature3dAppExt::add_render_feature_3d`] from an app plugin.
    /// A custom host can configure its pass before registration.
    pub fn register_feature(&mut self, feature: impl RenderFeature3d) {
        let descriptor = feature.descriptor();
        if descriptor.stage == crate::RenderFeature3dStage::PreVisibility {
            self.pre_visibility.push(Box::new(feature));
            return;
        }
        let features = &mut self.features[descriptor.stage as usize];
        let index = if descriptor.flags.contains(FeatureFlags::LATE_DRAW) {
            features.len()
        } else {
            features.partition_point(|feature| {
                !feature.descriptor().flags.contains(FeatureFlags::LATE_DRAW)
            })
        };
        features.insert(index, Box::new(feature));
    }

    /// Supplies the projections and depth-sorted draws for this pipeline.
    pub fn set_effects(&mut self, effects: impl RenderEffects3d) {
        self.effects = Some(Box::new(effects));
    }

    fn has_decals(&self, batches: &ViewBatches, after_opaque: bool) -> bool {
        batches.has_decal_receivers(after_opaque)
            && self.effects.as_ref().is_some_and(|effects| {
                effects.has_decals(&batches.visibility, &batches.cull.decal_frustum())
            })
    }

    fn has_transparency_effects(&self, batches: &ViewBatches) -> bool {
        self.effects
            .as_ref()
            .is_some_and(|effects| effects.has_transparency(&batches.visibility))
    }

    fn feature_stages(&self) -> [&[Box<dyn RenderFeature3d>]; 4] {
        self.features.each_ref().map(Vec::as_slice)
    }

    fn submission_features_mut(&mut self) -> impl Iterator<Item = &mut Box<dyn RenderFeature3d>> {
        self.pre_visibility
            .iter_mut()
            .chain(self.features.iter_mut().flatten())
    }

    fn clear_feature_caches(&mut self) {
        for feature in self.submission_features_mut() {
            feature.clear_caches();
        }
    }
}

struct DeviceData {
    auto_exposure: Option<auto_exposure::Exposure>,
    epoch: GpuEpoch,
    device: wgpu::Device,
    pipeline_cache: Option<wgpu::PipelineCache>,
    context_waker: Option<Waker>,
    pipelines: Pipelines,
    instances: InstanceBuffer,
    geometry: GeometryBindings,
    vertex_scratch: Vec<Vertex>,
    images: ImageBindings,
    custom_bindings: CustomBindings,
    commands: Vec<DrawCommand>,
    shadow_commands: Vec<ShadowCommand>,
    indirect_shadow_groups: Vec<shadow_pass::IndirectShadowGroup>,
    indirect_shadow_map: std::collections::HashMap<shadow_pass::IndirectShadowKey, usize>,
    pending_shadow_groups: Vec<shadow_pass::PendingIndirectGroup>,
    shadow_fallback: Option<ShadowFallback>,
    empty_froxel_lut: Option<wgpu::TextureView>,
    screen_fallbacks: Option<screen_lighting::ScreenLightingFallbacks>,
    transmission: batch::TransmissionScratch,
    ibl: IblRenderer,
    lightmaps: LightmapCache,
    gtao: Option<GtaoPipelines>,
    normal: gtao::NormalPipelines,
    surface_replay_resolve: [Option<reflectance::ResolvePipeline>; 2],
    surface_resolve_groups: bindings::PassBindings,
    sky_groups: bindings::PassBindings,
    msaa: Option<MsaaPipelines>,
    oit: oit::OitComposite,
    motion: motion::MotionPipelines,
    pre_skin: skinning::PreSkinRuntime,
}

impl DeviceData {
    /// Returns whether the frame's deformation recording was rolled back.
    fn finish_target(
        &mut self,
        frame: &nara_render_core::RenderFramePacket,
        submitted: bool,
        table: &mut instances::InstanceTable,
    ) -> bool {
        self.images.finish_target(frame, submitted);
        self.ibl.finish_target(frame, submitted);
        let stamp = (frame.target().logical_id(), frame.presentation_stamp());
        if submitted {
            self.pre_skin.submit_target(stamp);
        } else {
            self.geometry.discard_recording();
            if self.pre_skin.discard_target(stamp) {
                self.instances.set_baked(table, Default::default());
                return true;
            }
        }
        false
    }

    fn abort_frame(&mut self, table: &mut instances::InstanceTable) {
        self.images.abort_frame();
        self.ibl.abort_frame();
        self.geometry.discard_recording();
        if self.pre_skin.discard_pending() {
            self.instances.set_baked(table, Default::default());
        }
        self.commands.clear();
        self.shadow_commands.clear();
    }

    fn apply_memory_budget(&mut self, budget: nara_render_core::gpu::RenderMemoryBudget) {
        self.images
            .set_scalar_budget_bytes(budget.resolved_scalar_atlas_budget_bytes());
        self.ibl
            .set_capture_budget(budget.reflection_capture_budget_bytes);
    }

    fn new(context: &GpuContext, pipeline_cache: Option<wgpu::PipelineCache>) -> GpuResult<Self> {
        let device = context.device();
        pipeline::validate_geometry_limits(&device.limits())?;
        Ok(Self {
            epoch: context.epoch(),
            device: device.clone(),
            pipeline_cache: pipeline_cache.clone(),
            context_waker: context.callbacks().redraw_waker(),
            pipelines: Pipelines::new(context, pipeline_cache),
            auto_exposure: None,
            instances: InstanceBuffer::default(),
            geometry: GeometryBindings::default(),
            vertex_scratch: Vec::new(),
            images: ImageBindings::new(),
            custom_bindings: CustomBindings::default(),
            commands: Vec::new(),
            shadow_commands: Vec::new(),
            indirect_shadow_groups: Vec::new(),
            indirect_shadow_map: Default::default(),
            pending_shadow_groups: Vec::new(),
            shadow_fallback: None,
            empty_froxel_lut: binding_budget::storage(&[fog::froxel_lut_layout(21)], |f| {
                binding_budget::formats(context, f)
            })
            .ok()
            .map(|_| fog::empty_froxel_lut(device)),
            screen_fallbacks: None,
            transmission: Default::default(),
            ibl: IblRenderer::default(),
            lightmaps: LightmapCache::default(),
            gtao: None,
            normal: gtao::NormalPipelines::default(),
            surface_replay_resolve: [None, None],
            surface_resolve_groups: bindings::PassBindings::new(256, 4),
            sky_groups: Default::default(),
            msaa: None,
            oit: oit::OitComposite::default(),
            motion: motion::MotionPipelines::default(),
            pre_skin: Default::default(),
        })
    }

    fn clear_instance_bindings(&mut self) {
        self.pre_skin = Default::default();
        self.geometry = GeometryBindings::default();
        self.vertex_scratch = Vec::new();
        self.commands = Vec::new();
        self.shadow_commands = Vec::new();
        self.indirect_shadow_groups = Vec::new();
        self.indirect_shadow_map.clear();
        self.pending_shadow_groups = Vec::new();
    }
}

#[derive(Clone, Copy)]
pub(super) struct FeatureViewBase<'a> {
    view: &'a ExtractedView,
    camera_origin_exempt: bool,
    frame_context: &'a nara_render_core::gpu::ViewFrameContext3d,
    camera: scene::ViewGeometry,
    raster_relative_world_to_clip: nara_core::Mat4,
    prev_raster_relative_world_to_clip: nara_core::Mat4,
    samples: MsaaSamples,
    lighting: crate::RenderFeature3dLighting,
    fog_uniform: [[f32; 4]; 5],
    active_cascades: Option<&'a shadows::Cascades>,
}

impl<'a> FeatureViewBase<'a> {
    pub(super) fn build<'v>(
        self,
        format: wgpu::TextureFormat,
        opaque_scene_color: Option<&'v wgpu::TextureView>,
        opaque_depth: Option<&'v wgpu::TextureView>,
        shadow_map: Option<&'v wgpu::TextureView>,
    ) -> RenderFeature3dView<'v>
    where
        'a: 'v,
    {
        RenderFeature3dView {
            view: self.view,
            camera_origin_exempt: self.camera_origin_exempt,
            viewport: self.view.viewport,
            raster_relative_world_to_clip: self.raster_relative_world_to_clip,
            prev_raster_relative_world_to_clip: self.prev_raster_relative_world_to_clip,
            color_format: format,
            depth_format: DEPTH_FORMAT,
            sample_count: self.samples.count(),
            opaque_scene_color,
            opaque_depth,
            raster_depth: None,
            raster_depth_residency: None,
            shadow_cascades: shadow_map
                .zip(self.active_cascades)
                .map(|(map, cascades)| cascades.to_feature_cascades(map, self.camera)),
            scene_lighting_group: None,
            light_cookies: None,
            lighting: self.lighting,
            opaque_scene_color_residency: None,
            opaque_depth_residency: None,
            shadow_cascades_residency: None,
            screen_indirect_ao: None,
            screen_indirect_ao_residency: None,
            contact_shadows: None,
            contact_shadows_residency: None,
            directional_shadow_caster: self.active_cascades.map(shadows::Cascades::caster),
            fog_uniform: self.fog_uniform,
            eye: self.camera.eye,
            forward: self.camera.forward,
            frame: self.frame_context,
        }
    }
}

/// Bindings produced by one view step and consumed by later steps of that view.
#[derive(Default)]
struct ViewRecording {
    submission: std::cell::Cell<MaterialSubmissionStats>,
    color: RefCell<Option<ColorBindings>>,
    motion: RefCell<Option<motion::MotionGeometry>>,
    gtao: Option<gtao::Evaluation>,
}

#[derive(Clone, Copy)]
struct ViewRecord<'a> {
    raster_clip: nara_core::Mat4,
    scene: &'a Scene<'a>,
    batches: &'a ViewBatches,
    draw_indices: &'a [u32],
    data: &'a FrameData,
    indirect: Option<IndirectView<'a>>,
    pool: Option<&'a MeshPool>,
    view: &'a ExtractedView,
    background: Option<&'a Background>,
    samples: MsaaSamples,
    plan: &'a schedule::chains::ViewPlan3d,
    recording: &'a ViewRecording,
    csm: Option<&'a shadows::Depth>,
    after_opaque_needs_cascades: bool,
    cloud_shadow: bool,
    frame: u64,
}

impl<'a> ViewRecord<'a> {
    fn mesh_draw_context(self) -> MeshDrawContext<'a> {
        MeshDrawContext {
            scene: self.scene,
            pool: self.pool,
            frame: self.frame,
            wireframe: self.batches.shading == crate::CameraShading3d::Wireframe,
            cloud: self.cloud_shadow,
            view_reflected: self.batches.view_reflected,
        }
    }
}

type FeatureSlice<'a> = &'a mut [Box<dyn RenderFeature3d>];

fn color_load(load: ViewLoadOp) -> wgpu::LoadOp<wgpu::Color> {
    match load {
        ViewLoadOp::Clear(color) | ViewLoadOp::ClearViewport(color) => {
            wgpu::LoadOp::Clear(premultiplied_clear_color(color))
        }
        ViewLoadOp::Load => wgpu::LoadOp::Load,
    }
}

fn begin_depth_pass<'a>(
    encoder: &'a mut (impl nara_render_core::gpu::PassEncoder + ?Sized),
    label: &str,
    depth: &wgpu::TextureView,
) -> wgpu::RenderPass<'a> {
    begin_depth_pass_with_load(encoder, label, depth, wgpu::LoadOp::Clear(0.0))
}

#[cfg(test)]
#[path = "../tests/unit/gpu/inline_tests.rs"]
mod tests;
