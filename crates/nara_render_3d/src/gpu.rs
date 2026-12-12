use std::{cell::RefCell, collections::HashMap, task::Waker};

use crate::{
    BaseColorRenderImage, MsaaSamples, RenderFeature3d, RenderFeature3dStage, RenderFeature3dView,
    ViewJitters3d,
    vfx::{Billboard3d, ParticleEmitter3d, Trail3d, VfxScene},
};
use nara_asset::AssetProductRef;
use nara_ecs::{
    Entity, EntityRef, World,
    bevy_ecs::{
        query::{QueryState, ReadOnlyQueryData},
        world::WorldId,
    },
};
use nara_pbr_shader::{Material3dShaderAsset, PsoManifest};
use nara_render_core::{
    Extent2d, ExtractedView, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    gpu::{
        GpuContext, GpuEpoch, GpuMeshCache, PersistentPipelineCache, WgpuRenderError,
        begin_raster_pass, depth_attachment, premultiplied_clear_color,
    },
};
use nara_scene::spatial::GlobalTransform3d;

mod auto_exposure;
mod batch;
mod clusters;
mod custom_bindings;
mod decals;
mod draw;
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
mod record;
mod reflectance;
mod reflections;
mod scene;
mod schedule;
mod shadow_pass;
mod shadows;
mod vfx;
mod view_pass;

use batch::{ViewBatches, ViewDraws};
use clusters::ClusterLists;
use custom_bindings::CustomBindings;
use decals::{DecalScene, GpuDecals};
use draw::{DrawCommand, DrawPass};
use frame::{FrameData, GeometryBindings, InstanceBuffer};
use gpu_driven::{GpuDriven, IndirectView};
pub use gpu_driven::{GpuDrivenConfig, GpuDrivenMode, GpuDrivenStats};
use gtao::GtaoPipelines;
use ibl::IblCache;
use lightmap::{LightmapCache, LightmapViews};
use lod::LodViews;
use material::ImageBindings;
use mesh::{MeshKey, Vertex};
use mesh_pool::MeshPool;
use msaa::MsaaPipelines;
use pipeline::{DEPTH_FORMAT, MaterialRequests, Pipelines};
pub use pipeline::{PsoPrewarmReport, PsoPrewarmTarget};
use pso_delivery::StartupPrewarm;
pub use pso_delivery::configure_pso_prewarm;
#[cfg(any(unix, windows))]
pub use pso_delivery::read_pso_manifest;
use raster::{ColorBindings, ShadowFallback};
use reflections::ProbeBuffer;
use scene::{Background, Scene};
use shadow_pass::ShadowCommand;
use vfx::GpuVfx;
use view_pass::TargetCaptures;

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
    wind_authored: bool,
    wind_noise: Option<crate::wind::WindNoise>,
    extraction_started: bool,
    batch_extracted: bool,
    fallback_planning_target: Option<RenderTarget>,
    fallback_material_requests: HashMap<RenderTarget, MaterialRequests>,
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
    csm_views: Vec<RenderViewId>,
    normal_views: Vec<RenderViewId>,
    shadow_texture_limit: Option<u32>,
    active_features_for_target: bool,
    features_extracted_for_submission: bool,
    startup_prewarm: Option<StartupPrewarm>,
    redraw_waker: Option<Waker>,
    features: [Vec<Box<dyn RenderFeature3d>>; 4],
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
        use nara_pbr_shader::builtin::{
            PBR, PBR_FALLBACK_FULL, PBR_FALLBACK_FULL_NO_CLOUD, PBR_FALLBACK_LEAN,
            PBR_FALLBACK_UNLIT, PBR_NO_CLOUD, PBR_TRANSMISSION, PBR_TRANSMISSION_NO_CLOUD,
            PBR_VIEW_FULL, PBR_VIEW_FULL_CLOUD, PBR_VIEW_FULL_CLOUD_WIND, PBR_VIEW_FULL_WIND,
            PBR_VIEW_LEAN, PBR_VIEW_LEAN_WIND, PBR_VIEW_UNLIT, PBR_VIEW_UNLIT_WIND,
        };
        let mut fingerprint = blake3::Hasher::new();
        fingerprint.update(b"nara.pso.3d.v2");
        for source in [
            PBR,
            PBR_NO_CLOUD,
            PBR_FALLBACK_FULL,
            PBR_FALLBACK_FULL_NO_CLOUD,
            PBR_FALLBACK_LEAN,
            PBR_FALLBACK_UNLIT,
            PBR_TRANSMISSION,
            PBR_TRANSMISSION_NO_CLOUD,
            PBR_VIEW_FULL,
            PBR_VIEW_FULL_CLOUD,
            PBR_VIEW_FULL_WIND,
            PBR_VIEW_FULL_CLOUD_WIND,
            PBR_VIEW_LEAN,
            PBR_VIEW_LEAN_WIND,
            PBR_VIEW_UNLIT,
            PBR_VIEW_UNLIT_WIND,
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

    fn reset_device_epoch(&mut self, context: &GpuContext) {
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
    }

    fn device_data(&mut self, context: &GpuContext) -> &mut DeviceData {
        self.reset_device_epoch(context);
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
        self.features[stage as usize].push(Box::new(feature));
    }

    fn feature_stages(&self) -> [&[Box<dyn RenderFeature3d>]; 4] {
        self.features.each_ref().map(Vec::as_slice)
    }

    fn features_mut(&mut self) -> impl Iterator<Item = &mut Box<dyn RenderFeature3d>> {
        self.features.iter_mut().flatten()
    }

    fn clear_feature_caches(&mut self) {
        for feature in self.features_mut() {
            feature.clear_caches();
        }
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
    surface_replay_resolve: [Option<wgpu::RenderPipeline>; 2],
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
            surface_replay_resolve: [None, None],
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
}

#[derive(Clone, Copy)]
pub(super) struct FeatureViewBase<'a> {
    wind: (crate::WorldWind3d, bool, f32, &'a crate::wind::WindNoise),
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
            wind: self.wind.3.view(self.wind.0, self.wind.1, self.wind.2),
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
    cloud_shadow: bool,
    surface_replay: bool,
    seed_prior: bool,
    frame: u64,
}

impl<'a> ViewRecord<'a> {
    fn mesh_draw_context(self) -> (&'a Scene, Option<&'a MeshPool>, u64, bool, bool) {
        (
            self.scene,
            self.pool,
            self.frame,
            self.batches.shading == crate::CameraShading3d::Wireframe,
            self.cloud_shadow,
        )
    }
}

type FeatureSlice<'a> = &'a mut [Box<dyn RenderFeature3d>];

fn dispatch_compute(
    encoder: &mut wgpu::CommandEncoder,
    label: Option<&str>,
    pipeline: &wgpu::ComputePipeline,
    group: &wgpu::BindGroup,
    [width, height, depth]: [u32; 3],
) {
    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
        label,
        timestamp_writes: None,
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, group, &[]);
    pass.dispatch_workgroups(width, height, depth);
}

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
    begin_raster_pass(
        encoder,
        label,
        &[],
        Some(depth_attachment(depth, Some(load), wgpu::StoreOp::Store)),
    )
}

#[cfg(test)]
#[path = "../tests/unit/gpu/inline_tests.rs"]
mod tests;
