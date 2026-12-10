use std::{cell::RefCell, collections::HashMap, ops::Range, sync::Arc, task::Waker};

use crate::{
    BaseColorRenderImage, LodGroup3d, MaterialLayoutTier, Mesh3d, MsaaSamples, Render3dShared,
    RenderFeature3d, RenderFeature3dStage, RenderFeature3dView, ViewJitters3d,
    material::MATERIAL_BIND_GROUP,
    vfx::{Billboard3d, ParticleEmitter3d, Trail3d, VfxScene},
};
use nara_asset::{AssetProductRef, Handle};
use nara_ecs::{
    Entity, EntityRef, World,
    bevy_ecs::{
        change_detection::Tick,
        query::{QueryState, ReadOnlyQueryData},
        world::WorldId,
    },
};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderImage2d, RenderPresentationStamp,
    RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    gpu::{
        GpuContext, GpuEpoch, GpuMesh, GpuMeshCache, GraphPass, PersistentPipelineCache,
        RenderPassContext, RenderViewPass, View3dMetadata, ViewGraph, WgpuRenderError,
        begin_color_pass, premultiplied_clear_color,
    },
    material::{Material3dShaderAsset, PsoManifest},
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::GlobalTransform3d;

mod auto_exposure;
mod batch;
mod clusters;
mod custom_bindings;
mod decals;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/unit/gpu/extension_render_tests.rs"]
mod extension_render_tests;
mod fog;
mod frame;
mod frame_images;
mod gpu_driven;
mod gtao;
mod ibl;
mod instances;
mod lighting;
mod lightmap;
mod local_shadows;
mod lod;
mod material;
mod mesh;
mod mesh_pool;
mod morph;
mod motion;
mod msaa;
mod pipeline;

pub(crate) mod presentation;
mod pso_delivery;
mod raster;
#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/common/mod.rs"]
mod readback;
mod reflectance;
mod reflections;
mod scene;
mod schedule;
mod shadow_pass;
mod shadows;
mod vfx;

use batch::{CullAdmission, DrawBatch, DrawLayer, ViewBatches, ViewDraws};
use clusters::ClusterLists;
use custom_bindings::{CustomBindings, SceneColorViews};
use decals::{DecalScene, DecalTargets, GpuDecals};
use frame::{FrameData, GeometryBindings, InstanceBuffer};
use gpu_driven::{GpuDriven, IndirectView};
pub use gpu_driven::{GpuDrivenConfig, GpuDrivenMode, GpuDrivenStats};
use gtao::GtaoPipelines;
use ibl::IblCache;
use lightmap::{LightmapCache, LightmapViews};
use lod::LodViews;
use material::{Alpha, ImageBindings};
use mesh::{MeshKey, Vertex, index_ranges, mesh_upload, pack_vertices, upload_wireframe_indices};
use mesh_pool::{MeshPool, PooledMesh};
use msaa::MsaaPipelines;
use pipeline::{DEPTH_FORMAT, MaterialRequests, MeshPipeline, PassPipeline, Pipelines};
pub use pipeline::{PsoPrewarmReport, PsoPrewarmTarget};
use pso_delivery::StartupPrewarm;
pub use pso_delivery::configure_pso_prewarm;
#[cfg(any(unix, windows))]
pub use pso_delivery::{open_archive_with_pso, read_pso_manifest};
use raster::{ColorBindings, DepthPhase, ShadowFallback};
use reflections::ProbeBuffer;
use scene::{Background, CapturedScene, Scene};
use shadow_pass::ShadowCommand;
use vfx::GpuVfx;

pub(crate) struct CachedQuery<D: ReadOnlyQueryData>(Option<(WorldId, QueryState<D>)>);

impl<D: ReadOnlyQueryData> Default for CachedQuery<D> {
    fn default() -> Self {
        Self(None)
    }
}

impl<D: ReadOnlyQueryData> CachedQuery<D> {
    pub(crate) fn iter<'w, 's>(
        &'s mut self,
        world: &'w World,
    ) -> impl Iterator<Item = D::Item<'w, 's>> {
        let id = world.id();
        match &mut self.0 {
            Some((cached, state)) if *cached == id => state.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|state| (id, state)),
        }
        self.0
            .iter()
            .flat_map(move |(_, state)| state.iter_manual(world))
    }
}

#[derive(Default)]
pub(crate) struct VfxQueries {
    pub(crate) billboards: CachedQuery<(
        EntityRef<'static>,
        &'static Billboard3d,
        &'static GlobalTransform3d,
    )>,
    pub(crate) emitters: CachedQuery<(EntityRef<'static>, &'static ParticleEmitter3d)>,
    pub(crate) trails: CachedQuery<(EntityRef<'static>, &'static Trail3d)>,
}

/// Native metallic-roughness rendering for the host's ordered 3D views.
#[derive(Default)]
pub struct Gpu3dPass {
    frame: u64,
    wind: crate::WorldWind3d,
    wind_time: f32,
    wind_noise: Option<crate::wind::WindNoise>,
    extraction_started: bool,
    frame_images: CachedQuery<(EntityRef<'static>, &'static BaseColorRenderImage)>,
    lod_views: LodViews,
    lightmap_views: RefCell<LightmapViews>,
    view_jitters: ViewJitters3d,
    motion: motion::MotionFrame,

    mesh_presentation: presentation::MeshPresentation,
    target_captures: TargetCaptures,
    scene: Scene,
    vfx_scene: VfxScene,
    vfx_queries: VfxQueries,
    decal_scene: DecalScene,
    vfx: GpuVfx,
    gpu_particles_installed: bool,
    decals: GpuDecals,
    draws: ViewDraws,
    light_clusters: ClusterLists,
    upload_bytes: Vec<u8>,
    uploaded: Option<FrameData>,
    gpu: Option<DeviceData>,
    driven: GpuDriven,
    pipeline_cache: Option<PersistentPipelineCache>,
    material_requests: RefCell<MaterialRequests>,
    shared_plans: RefCell<HashMap<RenderViewId, schedule::SharedPlan>>,
    selected_for_target: bool,
    publish_csm: bool,
    shadow_texture_limit: Option<u32>,
    active_features_for_target: bool,
    features_extracted_for_submission: bool,
    startup_prewarm: Option<StartupPrewarm>,
    redraw_waker: Option<Waker>,
    after_opaque: Vec<Box<dyn RenderFeature3d>>,
    before_transparent: Vec<Box<dyn RenderFeature3d>>,
    opaque_composite: Vec<Box<dyn RenderFeature3d>>,
    after_transparent: Vec<Box<dyn RenderFeature3d>>,
}

#[derive(Default)]
struct TargetCaptures {
    stamp: Option<(WorldId, Tick)>,
    active: Option<usize>,
    used: usize,
    targets: Vec<CapturedTarget>,
}

#[derive(Default)]
struct CapturedTarget {
    views: Option<Arc<[ExtractedView]>>,
    outlines: bool,
    scene: CapturedScene,
    draws: ViewDraws,
}

impl CapturedTarget {
    fn swap(&mut self, scene: &mut CapturedScene, draws: &mut ViewDraws) {
        std::mem::swap(&mut self.scene, scene);
        std::mem::swap(&mut self.draws, draws);
    }
}

impl TargetCaptures {
    fn clear(&mut self) {
        self.targets.truncate(self.used);
        for target in &mut self.targets {
            target.views = None;
            target.scene.clear();
        }
        if self.targets.is_empty() {
            self.targets.shrink_to_fit();
        }
        self.stamp = None;
        self.active = None;
        self.used = 0;
    }

    fn select(
        &mut self,
        frame: &RenderFramePacket,
        outlines: bool,
        scene: &mut CapturedScene,
        draws: &mut ViewDraws,
    ) -> bool {
        // Resolving target dependencies clones packets and keeps their shared view slices.
        let found = self.targets[..self.used].iter().position(|target| {
            target
                .views
                .as_deref()
                .is_some_and(|views| std::ptr::eq(views, frame.views()))
        });
        let index = found.unwrap_or_else(|| {
            let index = self.used;
            self.used += 1;
            if index == self.targets.len() {
                self.targets.push(CapturedTarget::default());
            }
            self.targets[index].views = Some(frame.shared_views());
            index
        });
        if let Some(previous) = self.active.replace(index)
            && previous != index
        {
            self.targets[previous].swap(scene, draws);
            self.targets[index].swap(scene, draws);
        }
        let target = &mut self.targets[index];
        let reused = found.is_some() && target.outlines == outlines;
        target.outlines = outlines;
        reused
    }
}

impl Gpu3dPass {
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

    /// Supplies the persistent driver cache used by subsequent pipeline creation on its device.
    pub fn set_pipeline_cache(&mut self, cache: Option<PersistentPipelineCache>) {
        if let Some(gpu) = &mut self.gpu {
            gpu.pipelines.set_pipeline_cache(
                cache
                    .as_ref()
                    .and_then(|cache| cache.pipeline_cache_for(&gpu.device))
                    .cloned(),
            );
        }
        self.pipeline_cache = cache;
    }

    /// Warms the same pipeline cache used to draw a view. Pending browser validation is
    /// serviced at frame boundaries and can also be polled by calling this method again.
    pub fn prewarm_pso_manifest<'a>(
        &mut self,
        context: &GpuContext,
        manifest: &PsoManifest,
        target: &PsoPrewarmTarget,
        resolve_shader: impl Fn(AssetProductRef) -> Option<&'a Material3dShaderAsset>,
    ) -> Result<PsoPrewarmReport, WgpuRenderError> {
        let frame = self.frame;
        if context.is_lost() {
            return Err(WgpuRenderError::DeviceLost);
        }
        self.driven.prepare_device(context);
        let indirect = self.driven.supports_indirect();
        let gpu = self.device_data(context);
        gpu.pipelines.poll_groups(frame);
        Ok(gpu
            .pipelines
            .prewarm(manifest, target, resolve_shader, frame, indirect))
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
    pub fn pso_shader_fingerprint(manifest: &PsoManifest) -> blake3::Hash {
        use nara_render_core::shader::builtin::{
            PBR, PBR_FALLBACK_FULL, PBR_FALLBACK_LEAN, PBR_FALLBACK_UNLIT, PBR_TRANSMISSION,
        };
        let mut fingerprint = blake3::Hasher::new();
        fingerprint.update(b"nara.pso.3d.v1");
        for source in [
            PBR,
            PBR_FALLBACK_FULL,
            PBR_FALLBACK_LEAN,
            PBR_FALLBACK_UNLIT,
            PBR_TRANSMISSION,
        ] {
            fingerprint.update(blake3::hash(source.as_bytes()).as_bytes());
        }
        for digest in manifest
            .entries()
            .iter()
            .filter_map(|entry| entry.shader_digest)
        {
            fingerprint.update(&digest);
        }
        fingerprint.finalize()
    }

    /// Returns the validation rejection for the latest requested material generation of an entity.
    #[must_use]
    pub fn material_pipeline_error(&self, entity: Entity) -> Option<&WgpuRenderError> {
        self.gpu.as_ref()?.pipelines.rejection(entity)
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

    /// Discards temporal occlusion history for a camera cut that reuses a view ID.
    pub fn reset_hiz_history(&mut self, target: RenderTarget, view: RenderViewId) {
        self.driven.reset_history(target, view);
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    fn cull_test_buffers(
        &self,
        target: RenderTarget,
        view: RenderViewId,
    ) -> Option<(&wgpu::Buffer, &wgpu::Buffer, usize, usize)> {
        self.driven.test_buffers(target, view)
    }

    fn publish_submitted_target(&mut self, world: &World, frame: &RenderFramePacket) {
        self.view_jitters.lock().finish(frame, true);
        self.motion.history.finish(frame, true);
        for feature in self.features_mut() {
            feature.finish_target(frame, true);
        }
        // A 2D-only submission skips view preparation. Let features see an actual submitted
        // packet once so idle resources can age even when the same packet is submitted again.
        if !self.features_extracted_for_submission
            && frame.presentation_stamp().submission_id.is_some()
        {
            self.extract_features(world, frame);
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.ibl.submitted(frame);
            gpu.images.finish_target(frame, true);
        }
        let pool = self.driven.pool.stats();
        self.driven.publish(frame, pool);
    }

    fn device_data(&mut self, context: &GpuContext) -> &mut DeviceData {
        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.epoch != context.epoch())
        {
            // Keep the current graph's requests. They describe CPU data for the new device.
            self.gpu = None;
            self.uploaded = None;
            self.pipeline_cache = None;
            self.clear_feature_caches();
        }
        let waker = self.redraw_waker.clone();
        self.gpu.get_or_insert_with(|| {
            let cache = self
                .pipeline_cache
                .as_ref()
                .and_then(|cache| cache.pipeline_cache_for(context.device()))
                .cloned();
            let mut gpu = DeviceData::new(context, cache);
            gpu.pipelines.redraw_waker = waker.or_else(|| gpu.context_waker.clone());
            gpu
        })
    }

    /// Adds a feature in registration order within its stage, for every 3D view.
    /// In an app plugin, access the 3D pass through `RenderPassRegistry::view_pass_mut`
    /// after `Render3dPlugin` registers it. A custom host can configure its pass before registration.
    pub fn register_feature(&mut self, stage: RenderFeature3dStage, feature: impl RenderFeature3d) {
        match stage {
            RenderFeature3dStage::AfterOpaque => &mut self.after_opaque,
            RenderFeature3dStage::BeforeTransparent => &mut self.before_transparent,
            RenderFeature3dStage::OpaqueComposite => &mut self.opaque_composite,
            RenderFeature3dStage::AfterTransparent => &mut self.after_transparent,
        }
        .push(Box::new(feature));
    }

    fn feature_stages(&self) -> [&[Box<dyn RenderFeature3d>]; 4] {
        [
            &self.after_opaque,
            &self.before_transparent,
            &self.opaque_composite,
            &self.after_transparent,
        ]
    }

    fn feature_csm_requested(&self, view: &ExtractedView) -> bool {
        feature_csm_requested(self.feature_stages(), view)
    }

    fn features_mut(&mut self) -> impl Iterator<Item = &mut Box<dyn RenderFeature3d>> {
        self.after_opaque
            .iter_mut()
            .chain(&mut self.before_transparent)
            .chain(&mut self.opaque_composite)
            .chain(&mut self.after_transparent)
    }

    fn clear_feature_caches(&mut self) {
        for feature in self.features_mut() {
            feature.clear_caches();
        }
    }

    fn capture_draws(&mut self, world: &World, frame: &RenderFramePacket, outlines: bool) {
        if let Some(stamp) = self.target_captures.stamp {
            if stamp != (world.id(), world.read_change_tick()) {
                self.target_captures.clear();
            } else if self.target_captures.select(
                frame,
                outlines,
                &mut self.scene.target,
                &mut self.draws,
            ) {
                return;
            }
        }
        self.scene.capture(world, frame, outlines, &self.lod_views);
        if self.scene.instances.draws.is_empty()
            && let Some(gpu) = &mut self.gpu
            && gpu.instances.release_resident()
        {
            gpu.clear_instance_bindings();
            self.driven.pool = MeshPool::default();
            self.draws = ViewDraws::default();
            self.upload_bytes = Vec::new();
        }
        let frame_number = self
            .frame
            .saturating_add(u64::from(self.extraction_started));
        let culling = self.driven.cull_limits().map(|limits| CullAdmission {
            limits,
            pool: &mut self.driven.pool,
            frame: frame_number,
        });
        self.draws.prepare(&self.scene, frame, culling);
    }

    fn prepare_target(&mut self, world: &World, frame: &RenderFramePacket, outlines: bool) {
        self.uploaded = None;
        self.selected_for_target = false;
        self.shared_plans.get_mut().clear();
        self.wind = crate::WorldWind3d::from_world(world)
            .unwrap_or_default()
            .sanitized();
        self.wind_time = frame
            .captured_time()
            .map(|time| time.virtual_time())
            .or_else(|| world.get_resource::<nara_app::VirtualTime>().copied())
            .map_or(0.0, |time| time.elapsed_seconds() as f32);
        self.capture_draws(world, frame, outlines);
        if let Some(gpu) = &mut self.gpu {
            gpu.probe_buffer.clear_target();
        }
        let layers = self
            .scene
            .views
            .values()
            .fold(RenderLayers::NONE, |layers, view| layers.union(view.layers));
        self.vfx_scene
            .capture_with_queries(world, layers, &mut self.vfx_queries);
        if !self.gpu_particles_installed {
            self.register_feature(
                RenderFeature3dStage::AfterTransparent,
                vfx::gpu_particles::GpuParticles::default(),
            );
            self.gpu_particles_installed = true;
        }
        self.active_features_for_target = self.capture_features(world, frame, self.publish_csm);
        self.scene.capture_probes(world, &self.draws);
        let decal_frusta = frame.views().iter().filter_map(|view| {
            let batches = self.draws.view(view.id).ok()?;
            let after_opaque = self
                .after_opaque
                .iter()
                .any(|feature| feature.is_active_for_view(view));
            if !batches.has_decal_receivers(after_opaque) {
                return None;
            }
            Some((batches.layers, batches.frustum))
        });
        self.decal_scene.capture(world, decal_frusta);
    }

    fn extract_features(&mut self, world: &World, frame: &RenderFramePacket) {
        self.features_extracted_for_submission |=
            frame.presentation_stamp().submission_id.is_some();
        for feature in self.features_mut() {
            feature.extract(world, frame);
        }
    }

    fn capture_features(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        publish_csm: bool,
    ) -> bool {
        self.extract_features(world, frame);
        let resolution = self
            .scene
            .shadow_config
            .cascade_resolution
            .min(self.shadow_texture_limit.unwrap_or(u32::MAX));
        self.draws.capture_features(
            &self.scene,
            frame.views(),
            [
                &self.after_opaque,
                &self.before_transparent,
                &self.opaque_composite,
                &self.after_transparent,
            ],
            (resolution, publish_csm),
        )
    }
}

impl RenderViewPass for Gpu3dPass {
    fn prepare_device(&mut self, gpu: &GpuContext) {
        if self
            .gpu
            .as_ref()
            .is_some_and(|cached| cached.epoch != gpu.epoch())
        {
            self.gpu = None;
            self.uploaded = None;
            self.pipeline_cache = None;
            self.clear_feature_caches();
        }
        self.shadow_texture_limit = Some(gpu.device().limits().max_texture_dimension_2d);
        self.driven.prepare_device(gpu);
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        for feature in self.features_mut() {
            feature.begin_frame_extraction(world, frames, complete);
        }
        self.mesh_presentation.set_enabled(world);
        self.view_jitters
            .lock()
            .stage_retirements(world, frames, complete);
        self.motion
            .history
            .stage_retirements(world, frames, complete);
        self.driven.requested = world
            .get_resource::<GpuDrivenConfig>()
            .copied()
            .unwrap_or_default()
            .mode;
        self.driven.stage_retirements(frames, complete);
        *self.material_requests.get_mut() = MaterialRequests::default();
        self.lod_views.capture(world, frames, complete);
        self.lightmap_views.get_mut().clear();
        self.scene.instances.lods.prune(world, &self.lod_views);
        let has_views = !self.lod_views.is_empty();
        self.extraction_started = true;
        self.target_captures.clear();
        if self
            .scene
            .instances
            .world()
            .is_some_and(|previous| !has_views || previous != world.id())
        {
            let instances = if self.scene.instances.world() == Some(world.id()) {
                self.scene.instances.take_history()
            } else {
                Default::default()
            };
            if self.scene.instances.world() != Some(world.id()) {
                self.driven.clear_views();
            }
            self.driven.pool = MeshPool::default();
            self.scene = Scene::default();
            self.scene.instances = instances;
            self.draws = ViewDraws::default();
            self.target_captures = TargetCaptures::default();
            self.vfx_scene = VfxScene::default();
            self.decal_scene = DecalScene::default();
            self.upload_bytes = Vec::new();
            self.uploaded = None;
            if let Some(gpu) = &mut self.gpu {
                gpu.instances = InstanceBuffer::default();
                gpu.clear_instance_bindings();
                gpu.pipelines.clear_material_groups();
            }
        }
        self.scene.instances.last_good.clear();
        if let Some(gpu) = &mut self.gpu {
            gpu.ibl.prune_captures(world);
            gpu.pipelines
                .capture_last_good(world, &mut self.scene.instances.last_good);
        }
        self.extract_probe_lods(world, frames);
        self.scene.instances.begin_extraction();
        self.driven.pool.prune(self.frame.saturating_add(1));
    }

    fn begin_frame(&mut self) {
        if !std::mem::take(&mut self.extraction_started) {
            self.target_captures.clear();
            self.lod_views.clear();
            self.lightmap_views.get_mut().clear();
            self.scene.instances.begin_extraction();
        }
        self.frame = self.frame.saturating_add(1);
        self.features_extracted_for_submission = false;

        self.mesh_presentation.abort_recording();
        self.uploaded = None;
        self.vfx.begin_frame(self.frame);
        self.driven.begin_frame();
        if let Some(gpu) = &mut self.gpu {
            gpu.pipelines.begin_frame(self.frame);
            // A probe-only mesh may be visible on just one face of an amortized cycle.
            let mesh_grace = if self.lod_views.probes.is_empty() {
                3
            } else {
                u64::from(ibl::CUBE_LAYERS)
            };
            gpu.meshes.prune(self.frame, mesh_grace);
            gpu.geometry.begin_frame(self.frame);
            gpu.motion.prune(self.frame);
            gpu.normal.prune(self.frame);
            gpu.images.begin_frame(self.frame);
            gpu.custom_bindings.begin_frame(self.frame);
            gpu.ibl.begin_frame();
            gpu.lightmaps.begin_frame();
            gpu.color_bindings = None;
        }
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.view_jitters.lock().finish_retirements(submitted);
        self.motion.history.finish_retirements(submitted);
        self.driven.finish_retirements(submitted);
        for feature in self.features_mut() {
            feature.finish_frame_extraction(submitted);
        }
    }

    fn on_removed(&mut self) {
        *self.view_jitters.lock() = Default::default();
        self.motion.history = Default::default();
    }

    fn abort_frame(&mut self) {
        self.view_jitters.lock().abort();
        self.motion.history.abort();
        self.mesh_presentation.abort_recording();
        self.target_captures.clear();
        *self.material_requests.get_mut() = MaterialRequests::default();
        self.uploaded = None;
        self.vfx.abort_frame();
        self.driven.abort_frame();
        if let Some(gpu) = &mut self.gpu {
            gpu.ibl.abort_frame();
            gpu.images.abort_frame();
            gpu.probe_buffer.clear_target();
            if let Some(gtao) = &mut gpu.gtao {
                gtao.clear_pending();
            }
            gpu.color_bindings = None;
            gpu.commands.clear();
            gpu.shadow_commands.clear();
        }
    }

    fn finish_unpresented_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        self.view_jitters.lock().finish(frame, false);
        self.motion.history.finish(frame, false);
        for feature in self.features_mut() {
            feature.finish_target(frame, submitted);
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.images.finish_target(frame, submitted);
            if submitted {
                gpu.ibl.submitted(frame);
            } else {
                gpu.ibl.discard(
                    frame.target().logical_id(),
                    Some(frame.presentation_stamp()),
                );
            }
        }
    }

    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        if self.lod_views.is_empty() {
            self.lod_views.capture(world, &[frame], false);
            self.extract_probe_lods(world, &[frame]);
        }
        self.publish_csm = false;
        self.prepare_target(
            world,
            frame,
            frame.post_process_mode() == nara_render_core::PostProcessMode::Inherit,
        );
    }

    fn prepare_with_shared_transients(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        has_consumer: &dyn Fn(&'static str) -> bool,
    ) {
        self.publish_csm = has_consumer(Render3dShared::CSM_LABEL);
        self.prepare_target(world, frame, has_consumer(crate::Outline3d::MASK_LABEL));
    }

    fn frame_image_reads(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        device: &wgpu::Device,
        has_consumer: &dyn Fn(&'static str) -> bool,
        read: &mut dyn FnMut(Handle<RenderImage2d>),
    ) -> Result<(), WgpuRenderError> {
        if !self.frame_images.iter(world).any(|(entity, _)| {
            entity.contains::<Mesh3d>()
                || entity.contains::<LodGroup3d>()
                || entity.contains::<crate::MultiMesh3d>()
        }) {
            return Ok(());
        }
        let stamp = (world.id(), world.read_change_tick());
        if self.extraction_started && self.target_captures.stamp != Some(stamp) {
            self.target_captures.clear();
            self.target_captures.stamp = Some(stamp);
        }
        self.capture_draws(world, frame, has_consumer(crate::Outline3d::MASK_LABEL));
        if self
            .before_transparent
            .iter()
            .chain(&self.opaque_composite)
            .chain(&self.after_transparent)
            .any(|feature| feature.needs_scene_lighting())
        {
            // Lighting-only views can also sample masked casters' frame images via shadows.
            self.capture_features(world, frame, has_consumer(Render3dShared::CSM_LABEL));
        }
        frame_images::declare(&self.scene, &self.draws, device, read)
    }

    fn requires_linear_scene(&self) -> bool {
        self.active_features_for_target
            || self.draws.uses_scene_color()
            || self.scene.views.values().any(|view| {
                view.auto_exposure.is_some()
                    || matches!(view.background, Some(Background::Atmosphere(_)))
            })
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        schedule::plan(self, graph, view)?;
        if self
            .scene
            .views
            .get(&view.id)
            .is_some_and(|settings| settings.auto_exposure.is_some())
        {
            graph.read_final_color(
                nara_render_core::graph::PassId("nara.3d.auto_exposure"),
                schedule::AUTO_EXPOSURE,
            );
        }
        Ok(())
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: u8,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let settings = self.scene.target.views.get(&view.id);
        let jitter = settings.and_then(|settings| settings.jitter);
        if self.view_jitters.needs_sample(view.id, jitter.is_some()) {
            let camera = self.draws.view(view.id)?.camera;
            let temporal = camera.prepare_temporal(context, view, context.target.extent, settings);
            self.view_jitters
                .record(context.frame, view, temporal, jitter);
        }
        if step == schedule::AUTO_EXPOSURE {
            let batches = self.draws.view(view.id)?;
            let settings = self.scene.views.get(&view.id);
            let color = pass.read(0)?.target;
            let temporal = batches
                .camera
                .prepare_temporal(context, view, color.extent, settings);
            if let Some(exposure) = settings.and_then(|settings| settings.auto_exposure) {
                self.device_data(context.gpu_context())
                    .auto_exposure
                    .get_or_insert_with(|| auto_exposure::Exposure::new(context.device))
                    .record(context, view, color.view, temporal, exposure)?;
            }
            return Ok(());
        }
        if matches!(step, schedule::FEATURE_SCRATCH | schedule::SHARED_RESERVE) {
            return Ok(());
        }
        if step == schedule::CLEAR {
            let target = pass.write(0)?.target;
            if let Ok(batches) = self.draws.view(view.id) {
                let settings = self.scene.views.get(&view.id);
                let _ = batches
                    .camera
                    .prepare_temporal(context, view, target.extent, settings);
            }
            begin_color_pass(
                context.encoder,
                target.view,
                "nara_3d_clear",
                color_load(view.load),
            );
            return Ok(());
        }
        if step == schedule::CLEAR_VIEWPORT {
            let target = pass.write(0)?.target;
            if let Ok(batches) = self.draws.view(view.id) {
                let settings = self.scene.views.get(&view.id);
                let _ = batches
                    .camera
                    .prepare_temporal(context, view, target.extent, settings);
            }
            let Some(color) = view.load.clear_color() else {
                return Ok(());
            };
            self.device_data(context.gpu_context());
            let gpu = self.gpu.as_mut().expect("3D device data initialized");
            let preserve_outside = pass.read(0).is_ok();
            return gpu
                .msaa
                .get_or_insert_with(|| MsaaPipelines::new(context.device))
                .clear_viewport_color(
                    context,
                    target,
                    view.viewport,
                    color,
                    preserve_outside,
                    self.frame,
                );
        }
        if step == schedule::DEPTH_COPY {
            let source = pass.read(0)?.texture.ok_or(WgpuRenderError::DeviceLost)?;
            let target = pass.write(0)?.texture.ok_or(WgpuRenderError::DeviceLost)?;
            let extent = pass.read(0)?.target.extent;
            context.encoder.copy_texture_to_texture(
                source.as_image_copy(),
                target.as_image_copy(),
                wgpu::Extent3d {
                    width: extent.width,
                    height: extent.height,
                    depth_or_array_layers: 1,
                },
            );
            return Ok(());
        }
        if !self.selected_for_target {
            self.prewarm_startup(context.gpu_context())?;
            self.device_data(context.gpu_context());
            let gpu = self.gpu.as_mut().expect("3D device data initialized");
            let requests = std::mem::take(self.material_requests.get_mut());
            gpu.pipelines
                .select_groups(requests, context, &mut gpu.images, self.frame);
            self.draws
                .select_materials(&self.scene, |entity, material| {
                    gpu.pipelines.frame_material(entity, material)
                });
            self.driven
                .record_counts(context.frame, &self.draws, &self.scene);
            self.selected_for_target = true;
        }
        if step == schedule::PROBE_CAPTURE {
            return self.record_probe_capture(context, pass);
        }
        let batches = self.draws.view(view.id)?;
        let settings = self.scene.target.views.get(&view.id);
        let samples = settings.map_or(MsaaSamples::Off, |view| view.samples);
        let transparent =
            !batches.transparent().is_empty() || self.vfx_scene.has_layers(batches.layers);
        let csm_consumer = self.publish_csm || self.feature_csm_requested(view);
        let active_cascades = batches.cascades_for(
            &self.scene,
            shadows::resolution(self.scene.shadow_config, context.device),
            csm_consumer,
        );
        let [opaque, before, composite, after] = self
            .feature_stages()
            .map(|features| schedule::StageNeeds::new(features, view, active_cascades.is_some()));
        let before_transparent = before.active || composite.active;
        let after_transparent = after.active;
        let feature_depth = opaque.depth_prepass
            || before.depth_prepass
            || composite.depth_prepass
            || after.depth_prepass;
        let feature_needs_scene_color = before.scene_color || after.scene_color;
        let wants_scene_color = batches.uses_scene_color || feature_needs_scene_color;
        let continues_color = !batches.scene_color_opaque().is_empty()
            || before_transparent
            || transparent
            || after_transparent;
        if step == schedule::DEPTH && batches.opaque().is_empty() && !feature_depth {
            begin_depth_pass(
                context.encoder,
                "nara_3d_depth_prepass",
                pass.write(0)?.target.view,
            );
            return Ok(());
        }

        let attachment_extent = context
            .frame
            .world_canvas()
            .map_or(context.frame.target().extent(), |canvas| canvas.extent());
        let inv = nara_core::Vec2::new(
            attachment_extent.width as f32,
            attachment_extent.height as f32,
        )
        .recip();
        let vp_origin = nara_core::Vec2::new(
            view.viewport.physical_x as f32,
            view.viewport.physical_y as f32,
        );
        let vp_size = nara_core::Vec2::new(
            view.viewport.physical_width as f32,
            view.viewport.physical_height as f32,
        );
        let bounds_min = (vp_origin + 0.5) * inv;
        let bounds_max = (vp_origin + vp_size - 0.5) * inv;
        let scene_color_bounds =
            nara_core::Vec4::new(bounds_min.x, bounds_min.y, bounds_max.x, bounds_max.y);
        let feature_lighting = self.scene.feature_lighting(view.id);
        let temporal = batches
            .camera
            .prepare_temporal(context, view, attachment_extent, settings);
        let jitter = self.view_jitters.get(view.id).unwrap_or_default();
        let mapping = batches.camera.mapping;
        let view_proj = jitter.raster_clip(mapping.world_to_clip_matrix());
        let inv_view_proj = jitter.raster_clip_inverse(mapping.clip_to_world_matrix());
        if context.view_3d_metadata(view.id).is_none() {
            let view_fog = self.scene.view_fog(view.id, batches.camera);
            let (fog_color, fog_params, fog_mode) = view_fog.metadata_fields();
            context.publish_view_3d_metadata(
                view.id,
                View3dMetadata {
                    view_proj,
                    inv_view_proj,
                    projection: jitter.raster_clip(batches.camera.post_projection(settings)),
                    jitter_pixels: jitter.current_pixels,
                    camera_position: batches.camera.position(settings),
                    viewport: view.viewport,
                    attachment_extent,
                    scene_color_bounds,
                    sun_direction: feature_lighting.sun_direction,
                    sun_radiance: feature_lighting.sun_radiance,
                    ambient_color: feature_lighting.ambient_color,
                    sky_horizon: feature_lighting.sky_horizon,
                    sky_zenith: feature_lighting.sky_zenith,
                    fog_color,
                    fog_params,
                    fog_mode,
                    temporal,
                },
            );
        }
        if step == schedule::MOTION_BACKGROUND {
            let inputs = motion::MotionInputs::new(
                batches.camera,
                settings,
                jitter,
                temporal,
                (self.wind, self.wind_time),
            );
            let gpu = self.gpu.as_mut().expect("3D device data initialized");
            return gpu.record_motion_background(
                context,
                view,
                pass,
                inputs,
                &mut self.motion,
                self.frame,
            );
        }
        if step == schedule::MOTION_RESOLVE {
            let gpu = self.gpu.as_mut().expect("3D device data initialized");
            return gpu.motion.resolve(context, view, pass, self.frame);
        }
        if step == schedule::DECALS {
            let resolve = (samples == MsaaSamples::X4 && (!continues_color || wants_scene_color))
                .then(|| pass.write(1))
                .transpose()?
                .map(|output| output.target);
            return self.decals.record(
                context,
                &self.decal_scene,
                (view, batches.layers, jitter),
                self.scene.view_fog(view.id, batches.camera),
                DecalTargets {
                    depth: pass.read(0)?.target,
                    color: pass.write(0)?.target,
                    resolve,
                    preserve_color: continues_color,
                    excluded: batches
                        .has_decal_exclusions
                        .then(|| pass.read(2))
                        .transpose()?
                        .map(|read| read.target),
                },
                self.frame,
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
        let shared_plan = if matches!(
            step,
            schedule::SHARED_PREPARE
                | schedule::OPAQUE
                | schedule::BEFORE_TRANSPARENT
                | schedule::OPAQUE_COMPOSITE
                | schedule::AFTER_TRANSPARENT
        ) {
            let cached = self.shared_plans.borrow().get(&view.id).cloned();
            if let Some(plan) = cached {
                plan
            } else {
                let plan = schedule::SharedPlan::new(
                    self.feature_stages(),
                    view,
                    active_cascades.is_some(),
                )?;
                self.shared_plans.borrow_mut().insert(view.id, plan.clone());
                plan
            }
        } else {
            schedule::SharedPlan::default()
        };
        let scratch_count = match step {
            schedule::OPAQUE => {
                schedule::scratch_count(&self.after_opaque, view, active_cascades.is_some())
            }
            schedule::BEFORE_TRANSPARENT => {
                schedule::scratch_count(&self.before_transparent, view, active_cascades.is_some())
            }
            schedule::OPAQUE_COMPOSITE => {
                schedule::scratch_count(&self.opaque_composite, view, active_cascades.is_some())
            }
            schedule::AFTER_TRANSPARENT => {
                schedule::scratch_count(&self.after_transparent, view, active_cascades.is_some())
            }
            _ => 0,
        };
        let cloud_shadow =
            schedule::cloud_projection(self.feature_stages(), view, active_cascades.is_some()).map(
                |projection| projection.with_default_direction(feature_lighting.sun_direction),
            );
        let shared_textures = shared_plan.textures(pass, scratch_count)?;
        let feature_base = FeatureViewBase {
            wind: (self.wind, self.wind_time, wind_noise),
            cloud_shadow,
            shared: &shared_textures,
            froxel_range: shared_plan.fog_range,
            view,
            view_proj,
            inv_view_proj,
            camera_position: batches.camera.position(settings),
            raster_relative_world_to_clip: jitter.raster_clip(
                batches
                    .camera
                    .relative_clip(batches.camera.relative_origin(settings)),
            ),
            prev_raster_relative_world_to_clip: nara_core::Mat4::from_translation(
                jitter.previous_ndc.extend(0.0),
            ) * temporal.prev_relative_world_to_clip,
            camera: batches.camera,
            temporal,
            attachment_extent,
            scene_color_bounds,
            samples,
            lighting: feature_lighting,
            fog_uniform: bytemuck::cast(self.scene.view_fog(view.id, batches.camera)),
            active_cascades,
        };
        if step == schedule::SHARED_PREPARE {
            let feature_view = feature_base.build(context.target.format, None, None, None);
            let mut gpu = crate::RenderFeature3dPrepare {
                context,
                scratch: None,
                shared: &shared_textures,
                scene_lighting_layout: None,
            };
            let stages = [
                &mut self.after_opaque,
                &mut self.before_transparent,
                &mut self.opaque_composite,
                &mut self.after_transparent,
            ];
            for (stage, index) in shared_plan.order {
                stages[stage][index].prepare_shared_textures(&feature_view, &mut gpu)?;
            }
            return Ok(());
        }
        let late_stage = match step {
            schedule::BEFORE_TRANSPARENT => Some((
                "nara_3d_before_transparent",
                before,
                !composite.active && !transparent && !after_transparent,
                &mut self.before_transparent,
            )),
            schedule::OPAQUE_COMPOSITE => Some((
                "nara_3d_opaque_composite",
                composite,
                !transparent && !after_transparent,
                &mut self.opaque_composite,
            )),
            schedule::AFTER_TRANSPARENT => Some((
                "nara_3d_after_transparent",
                after,
                true,
                &mut self.after_transparent,
            )),
            _ => None,
        };
        if let Some((label, needs, final_color, features)) = late_stage {
            let gpu = self.gpu.as_mut().expect("3D device data initialized");
            let scene_lighting = if needs.scene_lighting {
                let bindings = gpu
                    .color_bindings
                    .as_ref()
                    .and_then(|bindings| bindings.lean.as_ref())
                    .map(|group| (&gpu.pipelines.view_layout, group));
                Some(bindings.ok_or(WgpuRenderError::InvalidTarget(
                    "3D feature stage requires scene lighting bindings",
                ))?)
            } else {
                None
            };
            let light_cookies = if raster::feature_uses_directional_cookies(
                features,
                view,
                active_cascades.is_some(),
            ) {
                let data = self
                    .uploaded
                    .as_ref()
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "3D feature stage requires uploaded light cookies",
                    ))?;
                Some(data.feature_light_cookies(view.id, gpu.lightmaps.view(context, true))?)
            } else {
                None
            };
            return raster::record_feature_stage(
                context,
                pass,
                raster::FeatureStageRecord {
                    label,
                    resolves: samples == MsaaSamples::X4 && final_color,
                    needs,
                    read_only_depth: step == schedule::OPAQUE_COMPOSITE,
                    scene_lighting,
                    light_cookies,
                },
                feature_base,
                features,
            );
        }
        let decals = schedule::has_decals(self, batches, opaque.active);
        let gpu = self.gpu.as_mut().expect("3D device data initialized");

        match step {
            schedule::CULL_MAIN => {
                return self.driven.cull_main(
                    context,
                    (view, samples),
                    (batches, &self.scene, &self.draws.instances),
                    &mut gpu.vertex_scratch,
                );
            }
            schedule::HIZ_PASS_ONE => {
                return self.driven.record_hiz(
                    context,
                    view.id,
                    (pass.read(0)?.target, pass.read_residency(0)),
                    samples,
                );
            }
            schedule::CULL_RECOVER | schedule::DEPTH_RECOVER | schedule::HIZ_HISTORY
                if !self.driven.has_previous(context, view.id) =>
            {
                return Ok(());
            }
            schedule::CULL_RECOVER => return self.driven.recover(context, view.id),
            schedule::HIZ_HISTORY => {
                return self.driven.record_hiz(
                    context,
                    view.id,
                    (pass.read(0)?.target, pass.read_residency(0)),
                    samples,
                );
            }
            schedule::GTAO | schedule::GTAO_BLUR => {
                let ao =
                    settings
                        .and_then(|view| view.gtao)
                        .ok_or(WgpuRenderError::InvalidTarget(
                            "3D GTAO pass requires camera settings",
                        ))?;
                let pipelines = gpu
                    .gtao
                    .get_or_insert_with(|| GtaoPipelines::new(context.device));
                let depth = pass.read(0)?.target;
                let output = pass.write(0)?.target;
                return if step == schedule::GTAO {
                    pipelines.evaluate(context, (view, jitter), ao, depth, output)
                } else {
                    pipelines.blur(context, view, depth, pass.read(1)?.target, output)
                };
            }
            schedule::IBL_BAKE => {
                let scratch = pass.write(0)?.texture.ok_or(WgpuRenderError::DeviceLost)?;
                let environments = self.scene.environments(context.device, Some(&gpu.ibl));
                for source in environments.sources(&self.scene) {
                    gpu.ibl
                        .bake(context, source, scratch, environments.keys())?;
                }
                return Ok(());
            }
            schedule::MSAA_SEED | schedule::SCENE_COLOR_COPY => {
                return gpu
                    .msaa
                    .get_or_insert_with(|| MsaaPipelines::new(context.device))
                    .copy_color(
                        context,
                        pass.read(0)?.target,
                        pass.write(0)?.target,
                        if step == schedule::MSAA_SEED {
                            MsaaSamples::X4
                        } else {
                            MsaaSamples::Off
                        },
                        self.frame,
                    );
            }
            schedule::DEPTH_RESOLVE | schedule::DEPTH_RESOLVE_LOAD => {
                gpu.msaa
                    .get_or_insert_with(|| MsaaPipelines::new(context.device))
                    .resolve_depth(
                        context,
                        pass.read(0)?.target,
                        pass.write(0)?.target,
                        step == schedule::DEPTH_RESOLVE_LOAD,
                    );
                return Ok(());
            }
            schedule::NORMAL | schedule::NORMAL_LOAD => {
                return gpu
                    .normal
                    .record(context, (view, jitter), pass, step, self.frame);
            }
            schedule::SSR_RESOLVE => return gpu.resolve_reflectance(context, view, pass),
            schedule::OUTLINE_CLEAR => {
                gpu.msaa
                    .get_or_insert_with(|| MsaaPipelines::new(context.device))
                    .clear_outline(context, pass.write(0)?.target, view.viewport);
                return Ok(());
            }
            _ => {}
        }

        let depth_clear = (step == schedule::DEPTH_LOAD).then(|| {
            gpu.msaa
                .get_or_insert_with(|| MsaaPipelines::new(context.device))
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
                pass.write(0)?.target.view,
                wgpu::LoadOp::Load,
            );
            set_viewport(&mut raster, view.viewport);
            raster.set_pipeline(clear);
            raster.draw(0..3, 0..1);
            drop(raster);
            context.record_draw_calls(1);
            return Ok(());
        }

        if self.uploaded.is_none() {
            self.motion.prepare_morphs(
                context,
                &self.scene.target.views,
                &mut self.scene.instances,
                &self.draws,
            )?;
            gpu.lightmaps.prepare(
                context,
                &mut self.scene.instances,
                self.lightmap_views.get_mut(),
            );
            let environments = self.scene.environments(context.device, Some(&gpu.ibl));
            for request in environments.captures(&self.scene) {
                gpu.ibl
                    .restore_capture(context, request.key, environments.keys())?;
            }
            let instances = gpu.instances.upload(context, &mut self.scene.instances)?;
            self.uploaded = Some(FrameData::upload(
                context,
                &gpu.pipelines,
                (&self.scene, &gpu.lightmaps, &gpu.ibl),
                &self.draws,
                &mut self.light_clusters,
                &mut self.upload_bytes,
                (
                    instances,
                    &mut gpu.geometry,
                    wind_noise.view(self.wind, self.wind_time),
                    |view: &ExtractedView| {
                        self.publish_csm
                            || feature_csm_requested(
                                [
                                    &self.after_opaque,
                                    &self.before_transparent,
                                    &self.opaque_composite,
                                    &self.after_transparent,
                                ],
                                view,
                            )
                    },
                    |view, has_csm| {
                        schedule::cloud_projection(
                            [
                                &self.after_opaque,
                                &self.before_transparent,
                                &self.opaque_composite,
                                &self.after_transparent,
                            ],
                            view,
                            has_csm,
                        )
                    },
                    |view| {
                        self.opaque_composite
                            .iter()
                            .filter(|feature| feature.is_active_for_view(view))
                            .find_map(|feature| feature.froxel_fog_range(view))
                            .unwrap_or_default()
                    },
                ),
            )?);
        }
        let data = self
            .uploaded
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D view requires uploaded frame data",
            ))?;
        let indirect = (batches.indirect_arguments != 0
            && matches!(
                step,
                schedule::DEPTH | schedule::DEPTH_LOAD | schedule::DEPTH_RECOVER | schedule::OPAQUE
            ))
        .then(|| self.driven.indirect(context, view.id))
        .transpose()?;
        let seed_prior = matches!(view.load, ViewLoadOp::Load)
            || (matches!(view.load, ViewLoadOp::ClearViewport(_))
                && context
                    .frame
                    .views()
                    .iter()
                    .position(|candidate| candidate.id == view.id)
                    .is_some_and(|index| index > 0));
        let record = ViewRecord {
            indirect,
            pool: self.driven.cull_limits().map(|_| &self.driven.pool),
            scene: &self.scene,
            batches,
            draw_indices: &self.draws.instances,
            data,
            view,
            background,
            samples,
            decals,
            before_transparent,
            transparent,
            after_transparent,
            feature_needs_scene_color,
            after_opaque_needs_cascades: opaque.cascades,
            after_opaque: opaque.active,
            gtao: schedule::needs_gtao(batches, settings, feature_depth),
            ssr: settings.is_some_and(|settings| settings.ssr) && !batches.all_opaque().is_empty(),
            seed_prior,
            frame: self.frame,
        };
        let mut phases = [
            &mut self.after_opaque[..],
            &mut self.before_transparent[..],
            &mut self.opaque_composite[..],
            &mut self.after_transparent[..],
        ];
        match step {
            schedule::REFLECTANCE => gpu.record_reflectance(context, record, pass),
            schedule::MOTION | schedule::MOTION_LOAD => {
                let inputs = motion::MotionInputs::new(
                    batches.camera,
                    settings,
                    jitter,
                    temporal,
                    (self.wind, self.wind_time),
                );
                gpu.record_motion(
                    context,
                    record,
                    pass,
                    inputs,
                    &mut self.motion,
                    step == schedule::MOTION_LOAD,
                )
            }
            schedule::CSM => gpu.record_cascades(context, record, pass, feature_base, &mut phases),
            schedule::ATLAS => gpu.record_atlas(context, record, pass),
            schedule::DEPTH | schedule::DEPTH_LOAD => gpu.record_depth(
                context,
                record,
                pass,
                DepthPhase::Main(depth_clear.as_ref()),
                feature_depth.then_some((feature_base, &mut phases[..])),
            ),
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
                gpu.record_opaque(context, record, pass, feature_base, &mut self.after_opaque)?;

                self.mesh_presentation.record(
                    context.frame,
                    view.id,
                    &self.scene.instances,
                    batches.mesh_slots(&self.draws.instances),
                );
                Ok(())
            }
            schedule::SCENE_COLOR_OPAQUE => gpu.record_scene_color_opaque(context, record, pass),
            schedule::TRANSPARENT => {
                let vfx = self.vfx.prepare(
                    context,
                    &self.vfx_scene,
                    (view, batches.layers, jitter),
                    pass,
                    self.scene.view_fog(view.id, batches.camera),
                    self.frame,
                )?;
                gpu.record_transparent(context, record, pass, vfx)
            }
            _ => Err(WgpuRenderError::InvalidTarget("unknown 3D graph step")),
        }
    }

    fn presentation_hook(
        &mut self,
    ) -> Option<&mut dyn nara_render_core::gpu::RenderPresentationHook> {
        Some(self)
    }

    fn clear_caches(&mut self) {
        *self.view_jitters.lock() = Default::default();
        self.motion = motion::MotionFrame::default();
        self.wind_noise = None;
        {
            self.mesh_presentation = presentation::MeshPresentation::default();
        }
        self.target_captures.clear();
        *self.material_requests.get_mut() = MaterialRequests::default();
        self.scene.instances.last_good.clear();
        self.gpu = None;
        self.pipeline_cache = None;
        self.uploaded = None;
        self.driven = GpuDriven::default();
        self.vfx.clear_caches();
        self.decals.clear_caches();
        self.clear_feature_caches();
    }
}

impl nara_render_core::gpu::RenderPresentationHook for Gpu3dPass {
    fn on_window_submitted(&mut self, world: &World, frame: &RenderFramePacket) {
        self.publish_submitted_target(world, frame);

        self.mesh_presentation.window_submitted(frame);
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

        self.mesh_presentation.discard(target, stamp);
    }

    fn on_presented(
        &mut self,
        _world: &mut World,
        _frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError> {
        self.mesh_presentation.present_window(_world, _frame);
        Ok(())
    }

    fn on_image_submitted(&mut self, world: &World, frame: &RenderFramePacket) {
        self.publish_submitted_target(world, frame);

        self.mesh_presentation.submit_image(world, frame);
    }

    fn on_image_invalidated(
        &mut self,
        _world: &World,
        image: Handle<RenderImage2d>,
        stamp: Option<RenderPresentationStamp>,
    ) {
        let target = RenderTarget::Image(image);
        self.view_jitters.lock().retire_target(target, stamp);
        self.motion.history.retire_target(target, stamp);
        for feature in self.features_mut() {
            feature.retire_targets(&|candidate, submitted| {
                candidate == target && stamp.is_none_or(|stamp| stamp == submitted)
            });
        }
        if let Some(gpu) = &mut self.gpu {
            gpu.ibl.discard(target, stamp);
        }
        if self.driven.retire_target(target, stamp) {
            self.scene.instances.lods.retire_target(target);
        }

        self.mesh_presentation.invalidate(_world, target, stamp);
    }

    fn on_surface_invalidated(&mut self, _world: &mut World, window: nara_window::WindowId) {
        let target = RenderTarget::Window(window);
        self.view_jitters.lock().retire_target(target, None);
        self.motion.history.retire_target(target, None);
        self.driven.retire_target(target, None);
        self.scene.instances.lods.retire_target(target);
        for feature in self.features_mut() {
            feature.retire_targets(&|candidate, _| candidate == target);
        }

        self.mesh_presentation.invalidate(_world, target, None);
    }

    fn on_surface_detached(&mut self, _world: &mut World) {
        self.view_jitters.lock().retire_windows();
        self.motion.history.retire_windows();
        self.scene.instances.lods.clear_history();
        for feature in self.features_mut() {
            feature.retire_targets(&|target, _| target.window_id(None).is_some());
        }

        self.mesh_presentation.detach(_world);
    }
}

fn validate_viewport(viewport: ViewportRect, extent: Extent2d) -> Result<(), WgpuRenderError> {
    if viewport.extent().is_empty()
        || u64::from(viewport.physical_x) + u64::from(viewport.physical_width)
            > u64::from(extent.width)
        || u64::from(viewport.physical_y) + u64::from(viewport.physical_height)
            > u64::from(extent.height)
    {
        return Err(WgpuRenderError::InvalidTarget(
            "3D viewport is empty or outside its attachment",
        ));
    }
    Ok(())
}

struct DeviceData {
    auto_exposure: Option<auto_exposure::Exposure>,
    epoch: GpuEpoch,
    device: wgpu::Device,
    context_waker: Option<Waker>,
    pipelines: Pipelines,
    meshes: GpuMeshCache<MeshKey>,
    instances: InstanceBuffer,
    geometry: GeometryBindings,
    vertex_scratch: Vec<Vertex>,
    images: ImageBindings,
    custom_bindings: CustomBindings,
    commands: Vec<DrawCommand>,
    shadow_commands: Vec<ShadowCommand>,
    shadow_fallback: Option<ShadowFallback>,
    empty_froxel_lut: wgpu::TextureView,
    color_bindings: Option<ColorBindings>,
    ibl: IblCache,
    lightmaps: LightmapCache,
    probe_buffer: ProbeBuffer,
    gtao: Option<GtaoPipelines>,
    normal: gtao::NormalPipelines,
    reflectance_resolve: Option<wgpu::RenderPipeline>,
    msaa: Option<MsaaPipelines>,
    motion: motion::MotionPipelines,
}

impl DeviceData {
    fn new(context: &GpuContext, pipeline_cache: Option<wgpu::PipelineCache>) -> Self {
        let device = context.device();
        Self {
            epoch: context.epoch(),
            device: device.clone(),
            context_waker: context.callbacks().redraw_waker(),
            pipelines: Pipelines::new(device, pipeline_cache),
            auto_exposure: None,
            meshes: GpuMeshCache::new(device, 1024),
            instances: InstanceBuffer::default(),
            geometry: GeometryBindings::default(),
            vertex_scratch: Vec::new(),
            images: ImageBindings::new(),
            custom_bindings: CustomBindings::default(),
            commands: Vec::new(),
            shadow_commands: Vec::new(),
            shadow_fallback: None,
            empty_froxel_lut: fog::empty_froxel_lut(device),
            color_bindings: None,
            ibl: IblCache::default(),
            lightmaps: LightmapCache::default(),
            probe_buffer: ProbeBuffer::default(),
            gtao: None,
            normal: gtao::NormalPipelines::default(),
            reflectance_resolve: None,
            msaa: None,
            motion: motion::MotionPipelines::default(),
        }
    }

    fn clear_instance_bindings(&mut self) {
        self.geometry = GeometryBindings::default();
        self.meshes.clear();
        self.vertex_scratch = Vec::new();
        self.commands = Vec::new();
        self.shadow_commands = Vec::new();
        self.color_bindings = None;
    }

    fn command(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        index: usize,
        pass: DrawPass,
        scene_color: Option<&wgpu::TextureView>,
        indirect: bool,
    ) -> Result<DrawCommand, WgpuRenderError> {
        self.command_for(
            context,
            (
                record.scene,
                record.pool,
                record.frame,
                record.batches.shading == crate::CameraShading3d::Wireframe,
            ),
            index,
            pass,
            (scene_color, None),
            indirect,
        )
    }

    fn command_for(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (scene, pool, frame, wireframe): (&Scene, Option<&MeshPool>, u64, bool),
        index: usize,
        pass: DrawPass,
        scene_color: SceneColorViews<'_>,
        indirect: bool,
    ) -> Result<DrawCommand, WgpuRenderError> {
        let draw = &scene.instances.draws[index];
        let material = scene.instances.materials.get(draw.material);
        let alpha = if matches!(pass, DrawPass::Shadow) {
            shadows::coverage_alpha(material.alpha, draw.route.stock_transmission)
        } else {
            material.alpha
        };
        let key = MeshPipeline {
            indirect,
            ..MeshPipeline::for_draw(draw, alpha)
        };
        let occluded = matches!(pass, DrawPass::Outline(_)) && scene.outline(index) == Some(true);
        let layer = DrawLayer::new(key.alpha, draw.route.scene_color, wireframe);
        let kind = PassPipeline::new(pass, key, occluded, layer);
        let (prepared, custom_group) =
            self.material_pipeline(context, kind, draw, material, scene_color, frame)?;
        let tier = prepared.tier;
        let textures = (pass.uses_surface(key.alpha) && !matches!(pass, DrawPass::Motion(_, true)))
            .then(|| {
                self.images.material(
                    context,
                    (tier, self.pipelines.material_layout(tier)),
                    &material.images,
                    frame,
                )
            })
            .transpose()?;
        let wireframe_edges = matches!(pass, DrawPass::Wireframe(..) | DrawPass::Motion(_, true))
            && key.topology == wgpu::PrimitiveTopology::TriangleList;
        let pooled = if wireframe_edges {
            None
        } else {
            pool.and_then(|pool| pool.resident(&draw.mesh))
        };
        let mesh = if let Some(mesh) = pooled {
            CommandMesh::Pooled(mesh)
        } else {
            let mut mesh = if let Some(mesh) = self.meshes.resident(&draw.mesh, frame) {
                mesh
            } else {
                pack_vertices(&draw.mesh.0, &mut self.vertex_scratch);
                let upload = mesh_upload(&draw.mesh.0, &self.vertex_scratch);
                self.meshes
                    .get_or_upload(context, draw.mesh.clone(), upload, frame)?
            };
            if wireframe_edges && mesh.wireframe_indices.is_none() {
                mesh.wireframe_indices = Some(self.meshes.wireframe_indices(
                    context,
                    &draw.mesh,
                    frame,
                    |context, mesh| upload_wireframe_indices(context, &draw.mesh.0, mesh),
                )?);
            }
            CommandMesh::Standalone(mesh)
        };
        Ok(DrawCommand {
            index,
            mesh,
            pipeline: prepared.pipeline,
            textures,
            custom_group,
            view_tier: tier,
            transmission: prepared.transmission,
            wireframe_edges,
        })
    }

    fn prepare_commands(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        batches: &[DrawBatch],
        pass: DrawPass,
        scene_color: Option<&wgpu::TextureView>,
        recovery: bool,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_color_commands(
            context,
            record,
            batches,
            pass,
            (scene_color, None),
            recovery,
        )
    }

    fn prepare_color_commands(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        batches: &[DrawBatch],
        pass: DrawPass,
        scene_color: SceneColorViews<'_>,
        recovery: bool,
    ) -> Result<(), WgpuRenderError> {
        self.commands.clear();
        self.commands
            .try_reserve(batches.len())
            .map_err(|_| WgpuRenderError::Capacity("3D draw commands"))?;
        for batch in batches
            .iter()
            .filter(|batch| !recovery || batch.indirect.is_some())
        {
            let indirect = batch.indirect.is_some() && record.indirect.is_some();
            let command = self.command_for(
                context,
                (
                    record.scene,
                    record.pool,
                    record.frame,
                    record.batches.shading == crate::CameraShading3d::Wireframe,
                ),
                batch.draw,
                pass,
                scene_color,
                indirect,
            )?;
            self.commands.push(command);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct FeatureViewBase<'a> {
    wind: (crate::WorldWind3d, f32, &'a crate::wind::WindNoise),
    cloud_shadow: Option<crate::CloudShadowProjection>,
    shared: &'a [crate::render_feature::SharedTexture<'a>],
    froxel_range: [f32; 4],
    view: &'a ExtractedView,
    view_proj: nara_core::Mat4,
    inv_view_proj: nara_core::Mat4,
    camera_position: nara_core::Vec3,
    camera: scene::Camera,
    raster_relative_world_to_clip: nara_core::Mat4,
    prev_raster_relative_world_to_clip: nara_core::Mat4,
    attachment_extent: Extent2d,
    scene_color_bounds: nara_core::Vec4,
    samples: MsaaSamples,
    lighting: crate::RenderFeature3dLighting,
    fog_uniform: [[f32; 4]; 5],
    active_cascades: Option<&'a shadows::Cascades>,
    temporal: nara_render_core::gpu::ViewTemporalContext,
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
            view_proj: self.view_proj,
            inv_view_proj: self.inv_view_proj,
            raster_relative_world_to_clip: self.raster_relative_world_to_clip,
            prev_raster_relative_world_to_clip: self.prev_raster_relative_world_to_clip,
            camera_position: self.camera_position,
            viewport: self.view.viewport,
            attachment_extent: self.attachment_extent,
            scene_color_bounds: self.scene_color_bounds,
            color_format: format,
            depth_format: DEPTH_FORMAT,
            sample_count: self.samples.count(),
            opaque_scene_color,
            opaque_depth,
            raster_depth: None,
            raster_depth_residency: None,
            froxel_range: self.froxel_range,
            shadow_cascades: shadow_map
                .zip(self.active_cascades)
                .map(|(map, cascades)| cascades.to_feature_cascades(map, self.camera)),
            scene_lighting_group: None,
            light_cookies: None,
            lighting: self.lighting,
            wind: self.wind.2.view(self.wind.0, self.wind.1),
            cloud_shadow: self.cloud_shadow,
            shared: self.shared,
            opaque_scene_color_residency: None,
            opaque_depth_residency: None,
            shadow_cascades_residency: None,
            ambient_visibility: None,
            fog_uniform: self.fog_uniform,
            eye: self.camera.eye,
            forward: self.camera.forward,
            temporal: self.temporal,
        }
    }
}

#[derive(Clone, Copy)]
struct ViewRecord<'a> {
    scene: &'a Scene,
    batches: &'a ViewBatches,
    draw_indices: &'a [u32],
    data: &'a FrameData,
    indirect: Option<IndirectView<'a>>,
    pool: Option<&'a MeshPool>,
    view: &'a ExtractedView,
    background: Option<&'a Background>,
    samples: MsaaSamples,
    decals: bool,
    before_transparent: bool,
    transparent: bool,
    after_transparent: bool,
    feature_needs_scene_color: bool,
    after_opaque_needs_cascades: bool,
    after_opaque: bool,
    gtao: bool,
    ssr: bool,
    seed_prior: bool,
    frame: u64,
}

type FeatureSlice<'a> = &'a mut [Box<dyn RenderFeature3d>];

fn feature_csm_requested(stages: [&[Box<dyn RenderFeature3d>]; 4], view: &ExtractedView) -> bool {
    stages.into_iter().enumerate().any(|(stage, features)| {
        features.iter().any(|feature| {
            feature.is_active_for_view(view)
                && (feature.needs_shadow_cascades()
                    || feature.requires_shadow_cascades()
                    || (stage != 0 && feature.needs_scene_lighting()))
        })
    })
}

fn color_load(load: ViewLoadOp) -> wgpu::LoadOp<wgpu::Color> {
    match load {
        ViewLoadOp::Clear(color) | ViewLoadOp::ClearViewport(color) => {
            wgpu::LoadOp::Clear(premultiplied_clear_color(color))
        }
        ViewLoadOp::Load => wgpu::LoadOp::Load,
    }
}

fn set_viewport(pass: &mut wgpu::RenderPass<'_>, viewport: ViewportRect) {
    pass.set_viewport(
        viewport.physical_x as f32,
        viewport.physical_y as f32,
        viewport.physical_width as f32,
        viewport.physical_height as f32,
        0.0,
        1.0,
    );
    pass.set_scissor_rect(
        viewport.physical_x,
        viewport.physical_y,
        viewport.physical_width,
        viewport.physical_height,
    );
}

fn begin_depth_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    label: &str,
    depth: &wgpu::TextureView,
) -> wgpu::RenderPass<'a> {
    begin_depth_pass_with_load(encoder, label, depth, wgpu::LoadOp::Clear(0.0))
}

fn begin_depth_pass_with_load<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    label: &str,
    depth: &wgpu::TextureView,
    load: wgpu::LoadOp<f32>,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
            view: depth,
            depth_ops: Some(wgpu::Operations {
                load,
                store: wgpu::StoreOp::Store,
            }),
            stencil_ops: None,
        }),
        ..Default::default()
    })
}

#[derive(Clone, Copy)]
enum DrawPass {
    Scene(wgpu::TextureFormat, MsaaSamples),
    Probe,
    Wireframe(wgpu::TextureFormat, MsaaSamples),
    Depth(MsaaSamples, bool),
    Motion(MsaaSamples, bool),
    Reflectance(MsaaSamples),
    Outline(MsaaSamples),
    Shadow,
}

impl DrawPass {
    fn uses_surface(self, alpha: Alpha) -> bool {
        match self {
            Self::Scene(..) | Self::Probe | Self::Reflectance(..) => true,
            Self::Wireframe(..) => false,
            Self::Depth(..) | Self::Motion(..) | Self::Shadow => alpha == Alpha::Mask,
            Self::Outline(..) => alpha != Alpha::Opaque,
        }
    }
}

enum CommandMesh {
    Pooled(PooledMesh),
    Standalone(GpuMesh),
}

struct DrawCommand {
    index: usize,
    mesh: CommandMesh,
    pipeline: wgpu::RenderPipeline,
    textures: Option<wgpu::BindGroup>,
    custom_group: Option<wgpu::BindGroup>,
    view_tier: MaterialLayoutTier,
    transmission: bool,
    wireframe_edges: bool,
}

impl DrawCommand {
    fn draw(&self, pass: &mut wgpu::RenderPass<'_>, scene: &Scene, instances: Range<u32>) -> usize {
        self.bind_pipeline(pass);
        match &self.mesh {
            CommandMesh::Pooled(mesh) => mesh.bind(pass, false),
            CommandMesh::Standalone(mesh) => {
                let indices = if self.wireframe_edges {
                    &mesh.wireframe_indices
                } else {
                    &mesh.indices
                };
                let Some(indices) = indices.as_ref().filter(|indices| indices.count != 0) else {
                    return 0;
                };
                pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                pass.set_index_buffer(indices.buffer.slice(..), indices.format);
                if self.wireframe_edges {
                    pass.draw_indexed(0..indices.count, 0, instances);
                    return 1;
                }
            }
        }
        let mut draws = 0;
        for range in index_ranges(&scene.instances.draws[self.index].mesh.0) {
            pass.draw_indexed(range, 0, instances.clone());
            draws += 1;
        }
        draws
    }

    fn draw_batch(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        record: ViewRecord<'_>,
        batch: &DrawBatch,
        recovery: bool,
    ) -> usize {
        let Some((indirect, first)) = record.indirect.zip(batch.indirect) else {
            return self.draw(pass, record.scene, batch.instances.clone());
        };
        let CommandMesh::Pooled(mesh) = &self.mesh else {
            return 0;
        };
        self.bind_pipeline(pass);
        if indirect.clear_custom_group {
            pass.set_bind_group(MATERIAL_BIND_GROUP, None, &[]);
        }
        mesh.bind(pass, true);
        let submeshes =
            index_ranges(&record.scene.instances.draws[self.index].mesh.0).count() as u32;
        indirect.draw(
            pass,
            first,
            submeshes,
            batch.instances.len() as u32,
            recovery,
        )
    }

    fn bind_pipeline(&self, pass: &mut wgpu::RenderPass<'_>) {
        pass.set_pipeline(&self.pipeline);
        if let Some(textures) = &self.textures {
            pass.set_bind_group(2, textures, &[]);
        }
        if let Some(custom) = &self.custom_group {
            pass.set_bind_group(MATERIAL_BIND_GROUP, custom, &[]);
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/gpu/inline_tests.rs"]
mod tests;
