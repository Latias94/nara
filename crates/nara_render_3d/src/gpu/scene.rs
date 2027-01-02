use std::{
    collections::{HashMap, HashSet},
    ops::Deref,
    sync::OnceLock,
};

use bytemuck::{Pod, Zeroable};
use nara_asset::image::ImageAsset;
use nara_core::{Color, Mat4, Vec2, Vec3};
use nara_ecs::{
    Entity, World,
    bevy_ecs::{change_detection::Tick, world::WorldId},
};
use nara_render_core::{
    Extent2d, ExtractedView, MAX_VIEWS_PER_TARGET, RenderFramePacket, RenderViewId, ViewLoadOp,
    ViewportRect,
};
use nara_render_data::{GlobalShaderParams, RenderLayers};
use nara_scene::{
    components::EnvironmentMapSource,
    spatial::{Children, GlobalTransform, WorldOriginOffset3d, is_origin_exempt},
};

use crate::{
    Camera, CameraShading3d, EnvironmentMap, EnvironmentSettings3d, Fog3d, GtaoSettings,
    ModelNode3d, ModelScene3d, MsaaSamples, Outline3d, ProceduralSky, RadianceMap,
    RenderDebugView3d, ShadowConfig3d, Skybox, resolve_image_product,
    sky::{environment_intensity, scale_atmosphere_radiance},
};

use super::{
    CachedQuery,
    batch::ViewDraws,
    clusters::ClusterView,
    fog::ViewFog,
    ibl::{
        AmbientCube, AmbientExtractor, AmbientGridIssues, AtmosphericEnvironment, Environments,
        IblRenderer, IblSource, IrradianceExtractor, IrradianceProbe, Probe, ReflectionExtractor,
    },
    instances::{Draw, InstanceTable, pack_outline_color},
    lighting::{SceneLights, ViewLights},
    lod::LodViews,
    shadows::CASCADE_COUNT,
};

pub(super) use nara_render_data_3d::ViewVisibility;

pub(super) type Matrix = [[f32; 4]; 4];

pub use nara_render_data_3d::view_geometry::CameraGeometry3d;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct ViewData {
    pub(super) world_to_clip: Matrix,
    pub(super) clip_to_world: Matrix,
    pub(super) eye: [f32; 4],
    pub(super) forward: [f32; 4],
    pub(super) ambient: [f32; 4],
    pub(super) sky_color: [f32; 4],
    pub(super) counts: [u32; 4],
    pub(super) shadow_matrices: [Matrix; CASCADE_COUNT],
    pub(super) shadow_splits: [f32; 4],
    pub(super) shadow_depth_axis: [f32; 4],
    pub(super) shadow_texel_sizes: [f32; 4],
    pub(super) shadow_inverse_depth_spans: [f32; 4],
    sky_zenith: [f32; 4],
    sky_ground: [f32; 4],
    pub(super) fog: ViewFog,
    pub(super) cluster: ClusterView,
    // Camera reflection slot index, probe cluster word offset + 1, shading mode, outline RGBA8.
    pub(super) reflection_view: [u32; 4],
    pub(super) environment: [f32; 4],
    scene_color_bounds: [f32; 4],
    attachment_inverse_size: [f32; 4],
    // --- Wave 10B-1: Temporal & Camera-Relative ---
    pub(super) prev_world_to_clip: Matrix,
    pub(super) temporal: [f32; 4],
    pub(super) camera_world_origin: [f32; 4],
    pub(super) globals: GlobalShaderParams,
    pub(super) cloud_shadow_bounds: [f32; 4],
    pub(super) cloud_shadow_direction: [f32; 4],
    pub decal_view: [u32; 4],
    pub(super) cutaway_floor: [f32; 4],
    pub(super) cutaway_sightline: [f32; 4],
}

impl ViewData {
    pub(super) fn set_relative_fog(&mut self, origin: Vec3) {
        self.fog = self.fog.relative_to(origin);
    }

    pub(super) fn set_scene_color_viewport(&mut self, viewport: ViewportRect, extent: Extent2d) {
        let (bounds, inverse) = scene_viewport(viewport, extent);
        self.scene_color_bounds = bounds;
        self.attachment_inverse_size = [inverse.x, inverse.y, 0.0, 0.0];
    }
}

pub(super) fn scene_viewport(viewport: ViewportRect, extent: Extent2d) -> ([f32; 4], Vec2) {
    let inverse = Vec2::new(extent.width as f32, extent.height as f32).recip();
    let origin = Vec2::new(viewport.physical_x as f32, viewport.physical_y as f32);
    let size = Vec2::new(
        viewport.physical_width as f32,
        viewport.physical_height as f32,
    );
    // Bound bilinear filtering to the centers of the outermost viewport pixels.
    let min = (origin + 0.5) * inverse;
    let max = (origin + size - 0.5) * inverse;
    ([min.x, min.y, max.x, max.y], inverse)
}

#[derive(Default)]
struct WorldSceneCache {
    stamp: Option<(WorldId, Tick)>,
    synced: bool,
    area_layers: Vec<RenderLayers>,
    shadow_config: Option<ShadowConfig3d>,
    has_lightmaps: Option<bool>,
    bindless_limits: Option<Option<(u32, u32)>>,
    bindless: super::material::BindlessPlan,
}

#[derive(Default)]
pub(super) struct SceneWorld {
    cache: WorldSceneCache,
    pub(super) cpu_visibility: nara_render_data_3d::VisibilityScene3d,
    pub(super) instances: InstanceTable,

    outline_markers: CachedQuery<(Entity, &'static Outline3d)>,
    outlined: Option<HashMap<Entity, Outline3d>>,
    xray_markers: CachedQuery<(Entity, &'static crate::OccludedSilhouette3d)>,
    xrays: Option<HashMap<Entity, crate::OccludedSilhouette3d>>,
    light_scene: SceneLights,
    area_lights: CachedQuery<(nara_ecs::EntityRef<'static>, &'static crate::AreaLight3d)>,
    pub(super) reflection_extractor: ReflectionExtractor,
    irradiance_extractor: IrradianceExtractor,
    ambient_extractor: AmbientExtractor,
}

#[derive(Default)]
pub(super) struct CapturedScene {
    pub(super) bindless: super::material::BindlessPlan,
    pub(super) has_outlines: bool,
    pub(super) has_xrays: bool,
    pub(super) first_outline_view: usize,
    pub(super) views: HashMap<RenderViewId, ViewSettings>,
    debug_views: HashMap<RenderViewId, RenderDebugView3d>,
    pub(super) view_order: Vec<RenderViewId>,
    lights: HashMap<RenderLayers, ViewLights>,
    area_layers: Vec<RenderLayers>,
    has_lightmaps: bool,
    pub(super) probe_specialization: super::pipeline::PbrSpecialization,
    pub(super) quality: crate::RenderQualityTier,
    pub(super) shadow_config: ShadowConfig3d,
    pub(super) shadow_filter: crate::ShadowFilterMode,
    pub(super) transparency: crate::TransparencyMode,
    pub(super) world_origin: WorldOriginOffset3d,
    pub(super) disable_ibl: bool,
    environments: OnceLock<Environments>,
    probes: Vec<Probe>,
    pub(super) irradiance_probes: Vec<IrradianceProbe>,
    pub(super) ambient_cubes: Vec<AmbientCube>,
    pub(super) ambient_issues: AmbientGridIssues,
}

impl CapturedScene {
    pub(super) fn effective_shading(&self, id: RenderViewId) -> EffectiveShading {
        EffectiveShading {
            camera: self
                .views
                .get(&id)
                .map_or(CameraShading3d::Lit, |s| s.shading),
            debug: self.debug_views.get(&id).copied().unwrap_or_default(),
        }
    }

    pub(super) fn camera_origin(&self, id: RenderViewId) -> nara_scene::WorldOriginOffset3d {
        if self.views.get(&id).is_some_and(|s| s.camera_origin_exempt) {
            Default::default()
        } else {
            self.world_origin
        }
    }

    pub(super) fn clear(&mut self) {
        self.has_outlines = false;
        self.has_xrays = false;
        self.views.clear();
        self.debug_views.clear();
        self.view_order.clear();
        self.lights.clear();
        self.area_layers.clear();
        self.probe_specialization = Default::default();
        self.environments.take();
        self.probes.clear();
        self.irradiance_probes.clear();
        self.ambient_cubes.clear();
    }
}

/// Borrowed join for batching and encoding. Neither owner moves on target switches.
pub(super) struct Scene<'a> {
    world: &'a SceneWorld,
    pub(super) target: &'a CapturedScene,
    pub(super) instances: &'a InstanceTable,
    pub(super) cpu_visibility: &'a nara_render_data_3d::VisibilityScene3d,
}

impl Deref for Scene<'_> {
    type Target = CapturedScene;

    fn deref(&self) -> &Self::Target {
        self.target
    }
}

#[derive(Default, Clone, Copy)]
pub(super) struct ViewSupport {
    pub(super) limits: nara_render_core::gpu::DeviceCapabilityLimits,
    pub(super) bindless: Option<(u32, u32)>,
    pub(super) ibl_unsupported: bool,
    ssr_error: Option<super::pipeline::PipelineSkip3d>,
    msaa_scene: bool,
    msaa_velocity: bool,
    msaa_outline: bool,
    pub(super) oit_error: Option<super::pipeline::PipelineSkip3d>,
    motion_error: Option<super::pipeline::PipelineSkip3d>,
    gtao_error: Option<super::pipeline::PipelineSkip3d>,
    pub(super) history_error: Option<super::pipeline::PipelineSkip3d>,
    exposure_error: Option<super::pipeline::PipelineSkip3d>,
    scene_format: Option<wgpu::TextureFormat>,
    pub(super) transient_saves_memory: bool,
    pub(super) storage_compute: bool,
}

impl ViewSupport {
    pub(super) fn msaa_error(self, motion: bool, outline: bool) -> Option<wgpu::TextureFormat> {
        if !self.msaa_scene {
            Some(self.scene_format.unwrap_or(super::pipeline::DEPTH_FORMAT))
        } else if motion && !self.msaa_velocity {
            Some(super::motion::MSAA_FORMAT)
        } else if outline && !self.msaa_outline {
            Some(super::pipeline::OUTLINE_FORMAT)
        } else {
            None
        }
    }
    pub(super) fn for_format(
        mut self,
        gpu: &nara_render_core::gpu::GpuContext,
        format: wgpu::TextureFormat,
    ) -> Self {
        self.scene_format = Some(format);
        self.msaa_scene = gpu.capabilities().msaa_4x
            && gpu.supports_msaa_4x(&[format, super::pipeline::DEPTH_FORMAT]);
        self
    }

    pub(super) fn new(gpu: &nara_render_core::gpu::GpuContext) -> Self {
        let caps = gpu.capabilities();
        let limits = super::binding_budget::limits(gpu);
        use super::{
            binding_budget::raster, motion::Fullscreen::*, pipeline::PipelineSkip3d::Layout,
            pso_delivery::Auxiliary::*,
        };
        let check = |key: super::pso_delivery::Auxiliary| key.check(gpu, &limits).1;
        let scene_format = gpu.linear_scene_format();
        let format = scene_format.unwrap_or(super::reflectance::FORMAT);
        Self {
            limits,
            oit_error: raster(&[super::oit::ACCUM_FORMAT, super::oit::REVEAL_FORMAT], &[])
                .check(&limits)
                .map_err(Layout)
                .and_then(|_| check(OitComposite(format, 1)))
                .err(),
            motion_error: super::pipeline::motion_requirements()
                .check(&limits)
                .map_err(Layout)
                .and_then(|_| check(Motion(Surface)))
                .err(),
            gtao_error: check(Gtao(0)).and_then(|_| check(Gtao(1))).err(),
            history_error: check(Gtao(2)).err(),
            exposure_error: check(Exposure(0)).and_then(|_| check(Exposure(1))).err(),
            ssr_error: super::reflectance::check(gpu, &limits).err(),
            ibl_unsupported: !super::ibl::supported(gpu),
            scene_format,
            bindless: super::material::bindless_limits(gpu),
            msaa_scene: caps.msaa_4x
                && scene_format.is_some_and(|color| {
                    gpu.supports_msaa_4x(&[color, super::pipeline::DEPTH_FORMAT])
                }),
            msaa_velocity: check(Motion(SurfaceMsaa)).is_ok() && check(Motion(Resolve)).is_ok(),
            msaa_outline: gpu.supports_msaa_4x(&[super::pipeline::OUTLINE_FORMAT]),
            transient_saves_memory: gpu.transient_saves_memory(),
            storage_compute: caps.supports_compute_storage_textures(),
        }
    }
}

/// Diagnostics override both the shader selector and the ordinary raster path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct EffectiveShading {
    pub(super) camera: CameraShading3d,
    pub(super) debug: RenderDebugView3d,
}

impl EffectiveShading {
    pub(super) fn is_lit(self) -> bool {
        self.debug == RenderDebugView3d::None && self.camera == CameraShading3d::Lit
    }

    pub(super) fn uses_pbr_lit_layout(self) -> bool {
        self.uses_shadow_cascades() || self.uses_clusters()
    }

    pub(super) fn uses_shadow_cascades(self) -> bool {
        self.is_lit() || self.debug == RenderDebugView3d::ShadowCascades
    }

    pub(super) fn uses_clusters(self) -> bool {
        self.is_lit() || self.debug == RenderDebugView3d::ClusterDensity
    }

    pub(super) fn uses_gtao(self) -> bool {
        self.debug == RenderDebugView3d::None && self.camera.uses_gtao()
    }

    pub(super) fn raster(self) -> CameraShading3d {
        match self.debug {
            RenderDebugView3d::None => self.camera,
            _ => CameraShading3d::Unlit,
        }
    }
}

pub(super) struct ViewSettings {
    pub(super) shadows: crate::CameraShadows3d,
    pub(super) portals: bool,
    pub(super) samples: MsaaSamples,
    pub(super) shading: CameraShading3d,
    pub(super) background: Option<Background>,
    pub(super) camera_position: Option<Vec3>,
    pub(super) camera_origin_exempt: bool,
    pub(super) gtao: Option<GtaoSettings>,
    pub(super) ssil: Option<nara_render_data_3d::SsilSettings>,
    pub(super) visibility: ViewVisibility,
    pub(super) cut: Option<u64>,
    pub(super) lighting_cut: Option<u64>,
    pub(super) jitter: Option<crate::TemporalJitter3d>,
    pub(super) motion_vectors: bool,
    pub(super) ssr: bool,
    ssr_with_msaa: bool,
    pub(super) outline: crate::OutlineSettings3d,
    pub(super) tactical_cutaway: Option<crate::TacticalCutawaySettings3d>,
    pub(super) taa: bool,
    pub(super) auto_exposure: Option<crate::AutoExposure3d>,
    pub(super) fog: Option<Fog3d>,
    exposure: f32,
    environment: EnvironmentSettings3d,
}

impl ViewSettings {
    pub(super) fn resolve_device_settings(
        &mut self,
        support: ViewSupport,
        outline: bool,
        mut skip: impl FnMut(&'static str, super::pipeline::PipelineSkip3d),
    ) {
        use super::pipeline::PipelineSkip3d::Msaa;
        if self.motion_vectors
            && let Some(reason) = support.motion_error
        {
            skip("motion", reason);
            self.motion_vectors = false;
            self.taa = false;
        }
        if (self.gtao.is_some() || self.ssil.is_some())
            && let Some(reason) = support.gtao_error
        {
            skip("gtao", reason);
            self.gtao = None;
            self.ssil = None;
        }
        if self.ssil.is_some()
            && let Some(reason) = support.history_error
        {
            skip("opaque_history", reason);
            self.ssil = None;
        }
        if self.ssr
            && let Some(reason) = support.ssr_error
        {
            skip("reflectance", reason);
            self.ssr = false;
        }
        if self.auto_exposure.is_some()
            && let Some(reason) = support.exposure_error
        {
            skip("auto_exposure", reason);
            self.auto_exposure = None;
        }
        if self.samples == MsaaSamples::X4
            && let Some(format) = support.msaa_error(self.motion_vectors, outline)
        {
            skip("msaa", Msaa(format));
            self.samples = MsaaSamples::Off;
        }
        if !support.storage_compute {
            self.auto_exposure = None;
            self.ssr = false;
        }
    }

    pub(super) fn apply_render_policy(
        &mut self,
        config: nara_render_settings::ResolvedRenderConfig,
        mut skip: impl FnMut(&'static str, super::pipeline::PipelineSkip3d),
    ) {
        self.ssr_with_msaa = config.allows_ssr(true);
        if !self.ssr {
            return;
        }
        if config.quality == crate::RenderQualityTier::Low {
            skip("reflectance", super::pipeline::PipelineSkip3d::Quality);
            self.ssr = false;
        }
    }

    pub(super) fn produces_ssr(&self, sample_count: u32) -> bool {
        self.ssr && (sample_count == 1 || self.ssr_with_msaa)
    }

    pub(super) fn effective_jitter(&self) -> Option<crate::TemporalJitter3d> {
        self.jitter.and_then(|jitter| jitter.effective(self.taa))
    }
}

pub(super) enum Background {
    Atmosphere(AtmosphericEnvironment),
    Skybox {
        color: Color,
        image: Option<ImageAsset>,
        procedural: Option<ProceduralSky>,
        hdr: Option<RadianceMap>,
    },
}

impl Background {
    fn capture(world: &World, camera: Entity) -> Option<Self> {
        if let Some((entity, sky)) = crate::atmospheric_sky_for_view(world, camera) {
            return Some(Self::Atmosphere(AtmosphericEnvironment::new(
                world.id(),
                entity,
                &sky,
            )));
        }
        let runtime_environment = world.get::<EnvironmentMap>(camera);
        let hdr = runtime_environment
            .and_then(EnvironmentMap::radiance)
            .cloned();
        let sky = world.get::<Skybox>(camera);
        let procedural = world.get::<ProceduralSky>(camera).copied();
        let environment = world.get::<EnvironmentMapSource>(camera);
        let image = if hdr.is_none() {
            runtime_environment
                .and_then(|map| map.image(world))
                .or_else(|| {
                    environment
                        .and_then(|source| resolve_image_product(world, source.image))
                        .filter(|image| EnvironmentMap::is_valid_image(image))
                })
                .or_else(|| {
                    sky?.image
                        .as_ref()?
                        .resolve(world)
                        .filter(|image| EnvironmentMap::is_valid_image(image))
                })
                .cloned()
        } else {
            None
        };
        (sky.is_some()
            || procedural.is_some()
            || hdr.is_some()
            || image.is_some()
            || environment.is_some())
        .then(|| Self::Skybox {
            color: sky.map_or_else(|| Skybox::default().color, |sky| sky.color),
            image,
            procedural: procedural.or_else(|| sky?.procedural),
            hdr,
        })
    }

    pub(super) fn is_opaque(&self) -> bool {
        match self {
            Self::Atmosphere(_)
            | Self::Skybox { hdr: Some(_), .. }
            | Self::Skybox { image: Some(_), .. } => true,
            Self::Skybox {
                procedural: Some(sky),
                ..
            } => [sky.horizon, sky.zenith, sky.ground]
                .iter()
                .all(|&color| sky_color(color)[3] == 1.0),
            Self::Skybox { color, .. } => sky_color(*color)[3] == 1.0,
        }
    }

    pub(super) fn ibl_source(&self) -> Option<IblSource<'_>> {
        match self {
            Self::Atmosphere(sky) => Some(IblSource::Atmospheric(sky)),
            Self::Skybox { hdr, image, .. } => hdr
                .as_ref()
                .map(IblSource::Hdr)
                .or_else(|| image.as_ref().map(IblSource::Ldr)),
        }
    }
}

// The renderer compares this key only against the last successful submission for this view.
// Keep continuous weights and fog parameters out of both geometry and lighting cuts.
pub(super) fn lighting_revision(
    world: &World,
    frame: &RenderFramePacket,
    view: &ExtractedView,
    fog: Option<Fog3d>,
    admitted_features: impl Iterator<Item = (&'static str, u64)>,
) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut key = DefaultHasher::new();
    world
        .get::<crate::CameraLightingCut3d>(view.camera_entity)
        .map(|cut| cut.revision())
        .hash(&mut key);
    world
        .get::<crate::PbrViewInheritance>(view.camera_entity)
        .map(|parent| parent.consumer)
        .hash(&mut key);
    fog.map(|fog| std::mem::discriminant(&fog.mode))
        .hash(&mut key);
    for (feature, revision) in admitted_features {
        (feature, revision).hash(&mut key);
    }
    let grading = frame
        .view_override::<nara_render_data::ColorGradingSettings>(view.id)
        .or_else(|| world.get(view.camera_entity))
        .filter(|g| g.enabled);
    // Grading ranks the same two LUTs differently as their continuous weights cross.
    let mut luts = [
        grading.and_then(|g| g.lut.as_ref()),
        grading.and_then(|g| g.secondary_lut.as_ref()),
    ]
    .map(|lut| {
        let lut = lut?;
        let resolved = nara_asset::AssetResolver::resolve(world, Some(lut.image()));
        let image = resolved.value?;
        if !lut.accepts(image) {
            return None;
        }
        let mut identity = DefaultHasher::new();
        resolved.handle.hash(&mut identity);
        std::mem::discriminant(&lut.domain).hash(&mut identity);
        image.content_hash().hash(&mut identity);
        Some(identity.finish())
    });
    luts.sort_unstable();
    luts[1].hash(&mut key);
    if luts[0].is_some() && luts[0] != luts[1] {
        luts[0].hash(&mut key);
    }
    key.finish()
}

impl SceneWorld {
    pub(super) fn view<'a>(&'a self, target: &'a CapturedScene) -> Scene<'a> {
        Scene {
            world: self,
            target,
            instances: &self.instances,
            cpu_visibility: &self.cpu_visibility,
        }
    }

    pub(super) fn reset(&mut self, instances: InstanceTable) {
        let reflection_extractor = std::mem::take(&mut self.reflection_extractor);
        *self = Self::default();
        self.instances = instances;
        self.reflection_extractor = reflection_extractor;
        self.begin_extraction();
    }

    pub(super) fn begin_extraction(&mut self) {
        // Direct World users can mutate components between submissions without advancing Tick.
        self.cache.synced = false;
        self.instances.begin_extraction();
    }

    pub(super) fn plan_bindless(&mut self, target: &mut CapturedScene, limits: Option<(u32, u32)>) {
        if self.cache.bindless_limits != Some(limits) {
            self.cache.bindless.plan(&self.instances.materials, limits);
            self.cache.bindless_limits = Some(limits);
        }
        target.bindless.copy_admission_from(&self.cache.bindless);
    }

    pub(super) fn capture(
        &mut self,
        target: &mut CapturedScene,
        world: &World,
        frame: &RenderFramePacket,
        outlines: bool,
        submission_views: &LodViews,
    ) {
        nara_app::profile_scope!("nara.render3d.scene_prepare");
        target.clear();
        target.world_origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        if frame.override_generation() != 0
            || world.contains_resource::<nara_render_core::view::RenderWorldOrigin>()
        {
            target.world_origin.accumulated_offset = frame.resolve_world_origin(world);
        }
        for view in frame
            .views()
            .iter()
            .filter(|view| view.mapping_3d().is_some())
        {
            let camera = world
                .get::<Camera>(view.camera_entity)
                .and_then(Camera::pbr);
            let samples = camera.map_or(MsaaSamples::Off, |camera| camera.msaa);
            let effective = EffectiveShading {
                camera: camera.map_or(CameraShading3d::Lit, |camera| camera.shading),
                debug: world
                    .get::<RenderDebugView3d>(view.camera_entity)
                    .copied()
                    .unwrap_or_default(),
            };
            if effective.debug != RenderDebugView3d::None {
                target.debug_views.insert(view.id, effective.debug);
            }
            // Existing consumers of this field (including SSR) require an ordinary raster mode.
            let shading = effective.raster();
            let background = Background::capture(world, view.camera_entity);
            let fog = frame
                .view_override::<nara_render_data_3d::ResolvedAtmosphere>(view.id)
                .map_or_else(
                    || crate::fog_for_view(world, view.camera_entity),
                    |value| value.fog.map(Into::into),
                );
            target.view_order.push(view.id);
            target.views.insert(
                view.id,
                ViewSettings {
                    shadows: world
                        .get::<crate::CameraShadows3d>(view.camera_entity)
                        .copied()
                        .unwrap_or_default(),
                    portals: world
                        .get::<crate::PortalVisibilityCamera3d>(view.camera_entity)
                        .is_some(),
                    samples,
                    shading,
                    background,
                    camera_position: view
                        .mapping_3d()
                        .and_then(|mapping| mapping.camera_world_position())
                        .or_else(|| {
                            let global = world.get::<GlobalTransform>(view.camera_entity)?;
                            let pose =
                                crate::gpu::presentation_pose(world, view.camera_entity, global);
                            Some(pose.translation.into())
                        }),
                    camera_origin_exempt: is_origin_exempt(
                        world,
                        world
                            .get::<crate::PbrViewInheritance>(view.camera_entity)
                            .map_or(view.camera_entity, |parent| parent.camera),
                    ),
                    gtao: world
                        .get::<GtaoSettings>(view.camera_entity)
                        .copied()
                        .filter(|settings| effective.uses_gtao() && settings.is_active()),
                    ssil: world
                        .get::<nara_render_data_3d::SsilSettings>(view.camera_entity)
                        .copied()
                        .map(nara_render_data_3d::SsilSettings::sanitized)
                        .filter(|settings| shading == CameraShading3d::Lit && settings.is_active()),
                    fog: fog.filter(|_| effective.debug == RenderDebugView3d::None),
                    visibility: ViewVisibility::capture(world, view),
                    cut: camera
                        .and_then(|camera| camera.history_cut)
                        .into_iter()
                        .chain(world.get::<crate::CameraCut3d>(view.camera_entity).copied())
                        .map(crate::CameraCut3d::revision)
                        .max(),
                    lighting_cut: None,
                    jitter: world
                        .get::<crate::TemporalJitter3d>(view.camera_entity)
                        .copied()
                        .filter(|jitter| jitter.enabled),
                    motion_vectors: false,
                    taa: false,
                    outline: world
                        .get::<crate::OutlineSettings3d>(view.camera_entity)
                        .copied()
                        .unwrap_or_default(),
                    tactical_cutaway: world
                        .get::<crate::TacticalCutawaySettings3d>(view.camera_entity)
                        .copied()
                        .filter(crate::TacticalCutawaySettings3d::is_active),
                    ssr: false,
                    ssr_with_msaa: false,
                    auto_exposure: world
                        .get::<crate::AutoExposure3d>(view.camera_entity)
                        .copied()
                        .map(|mut exposure| {
                            let compensation = camera.map_or(0.0, |camera| camera.exposure);
                            if compensation.is_finite() {
                                exposure.exposure_compensation_ev += compensation;
                            }
                            exposure
                        })
                        .filter(|settings| {
                            effective.debug == RenderDebugView3d::None
                                && settings.enabled
                                && frame.post_process_mode()
                                    == nara_render_core::PostProcessMode::Inherit
                        }),
                    exposure: camera.map_or(0.0, |camera| camera.exposure),
                    environment: world
                        .get::<EnvironmentSettings3d>(view.camera_entity)
                        .or_else(|| {
                            world
                                .get::<EnvironmentSettings3d>(crate::sky::scene_environment(world)?)
                        })
                        .copied()
                        .unwrap_or_default(),
                },
            );
        }
        if target.views.is_empty() {
            return;
        }

        let mut target_views = LodViews::default();
        let views = if submission_views.is_empty() {
            target_views.capture(world, &[frame], false);
            self.begin_extraction();
            &target_views
        } else {
            submission_views
        };
        let stamp = (world.id(), world.read_change_tick());
        let cache = &mut self.cache;
        if !cache.synced || cache.stamp != Some(stamp) {
            self.cpu_visibility.capture(world);
            cache.area_layers.clear();
            cache.area_layers.extend(
                self.area_lights
                    .iter(world)
                    .filter(|(entity, light)| light.visible && super::lighting::visible(entity))
                    .map(|(entity, light)| {
                        entity
                            .get::<RenderLayers>()
                            .copied()
                            .unwrap_or(light.layers)
                    }),
            );
            cache.shadow_config = None;
            cache.stamp = Some(stamp);
            cache.synced = true;
        }
        if self
            .instances
            .sync_with_inheritance(world, views, |camera| {
                world
                    .get::<crate::PbrViewInheritance>(camera)
                    .map(|source| (source.consumer, source.camera))
            })
        {
            self.outlined = None;
            self.xrays = None;
            cache.has_lightmaps = None;
            cache.bindless_limits = None;
        }
        if outlines {
            // A later scene clear replaces the entire attachment, including earlier view color.
            target.first_outline_view = frame
                .views()
                .iter()
                .rposition(|view| matches!(view.load, ViewLoadOp::Clear(_)))
                .unwrap_or(0);
            let outlined = self
                .outlined
                .get_or_insert_with(|| capture_outlines(world, self.outline_markers.iter(world)));
            target.has_outlines =
                !outlined.is_empty() && self.instances.set_outline_colors(outlined);
        }
        let xrays = self
            .xrays
            .get_or_insert_with(|| capture_xrays(world, self.xray_markers.iter(world)));
        target.has_xrays = !xrays.is_empty() && self.instances.set_xray_params(xrays);
        target.quality = nara_render_settings::ResolvedRenderConfig::for_world(world).quality;
        target.shadow_filter = world.get_resource().copied().unwrap_or_default();
        target.transparency = world.get_resource().copied().unwrap_or_default();
        target.shadow_config = world
            .get_resource::<ShadowConfig3d>()
            .copied()
            .unwrap_or_default()
            .resolved();
        target.has_lightmaps = *cache.has_lightmaps.get_or_insert_with(|| {
            super::instances::has_lightmaps(world)
                && self.instances.draws.iter().any(Draw::has_lightmap_request)
        });
        target.area_layers.clone_from(&cache.area_layers);
        if cache.shadow_config != Some(target.shadow_config) {
            self.light_scene.capture(
                world,
                target.shadow_config,
                nara_app::diagnostics::emit_diagnostic_to_tracing,
                super::lightmap::shadowmask_key,
            );
            cache.shadow_config = Some(target.shadow_config);
        }
        for view in target.views.values() {
            target
                .lights
                .entry(view.visibility.layers)
                .or_insert_with(|| self.light_scene.for_layers(view.visibility.layers));
        }
    }
}

impl CapturedScene {
    pub(super) fn specialization(
        &self,
        id: RenderViewId,
        view: &super::batch::ViewBatches,
    ) -> super::pipeline::PbrSpecialization {
        use super::pipeline::PbrSpecialization as Spec;
        if view.debug != RenderDebugView3d::None {
            return Spec::default().with(Spec::DIRECTIONAL_SHADOW, view.shadows.cascades.is_some());
        }
        let layers = view.visibility.layers;
        let settings = self.views.get(&id);
        let mask = self
            .view_order
            .iter()
            .position(|&candidate| candidate == id)
            .map_or(0, |index| 1u32 << index);
        let spatial = !self.ambient_cubes.is_empty()
            || self
                .irradiance_probes
                .iter()
                .any(|probe| probe.views() & mask != 0);
        Spec::default()
            .with(
                Spec::AREA_LIGHTS,
                self.area_layers.iter().any(|&v| v.intersects(layers)),
            )
            .with(
                Spec::COOKIES,
                self.lighting(layers)
                    .visible_cookies(|_, _| true)
                    .next()
                    .is_some(),
            )
            .with(Spec::DIRECTIONAL_SHADOW, view.shadows.cascades.is_some())
            .with(Spec::LOCAL_SHADOWS, view.shadows.local.is_some())
            .with(
                Spec::GI,
                self.has_lightmaps || spatial || settings.is_some_and(|s| s.ssil.is_some()),
            )
            .with(
                Spec::PROBES,
                self.probes.iter().any(|probe| probe.views() & mask != 0),
            )
            .with(
                Spec::FOG,
                settings.is_some_and(|s| s.fog.is_some() && s.shading == CameraShading3d::Lit),
            )
    }

    pub(super) fn lighting(&self, layers: RenderLayers) -> &ViewLights {
        static EMPTY: ViewLights = ViewLights::EMPTY;
        self.lights.get(&layers).unwrap_or(&EMPTY)
    }
}

impl Scene<'_> {
    pub(super) fn capture_lighting(&self, layers: RenderLayers) -> ViewLights {
        self.world.light_scene.for_layers(layers)
    }

    pub(super) fn outline(&self, slot: usize) -> Option<bool> {
        self.world
            .outlined
            .as_ref()?
            .get(&self.instances.draws[slot].entity)
            .map(|outline| outline.occluded)
            .filter(|_| self.has_outlines)
    }

    pub(super) fn xray_entity(&self, entity: Entity) -> bool {
        self.has_xrays
            && self
                .world
                .xrays
                .as_ref()
                .and_then(|map| map.get(&entity))
                .is_some_and(crate::OccludedSilhouette3d::is_active)
    }

    pub(super) fn xray(&self, slot: usize) -> bool {
        self.xray_entity(self.instances.draws[slot].entity)
    }
}

impl SceneWorld {
    pub(super) fn capture_probes(
        &mut self,
        target: &mut CapturedScene,
        world: &World,
        draws: &ViewDraws,
    ) {
        target.environments.take();
        target.probes.clear();
        target.probe_specialization = Default::default();
        target.irradiance_probes.clear();
        target.ambient_cubes.clear();
        target.ambient_issues = Default::default();
        let lit_views: [_; MAX_VIEWS_PER_TARGET] = std::array::from_fn(|index| {
            let &id = target.view_order.get(index)?;
            let view = draws.view(id).ok()?;
            (view.debug == RenderDebugView3d::None && view.needs_lighting())
                .then_some((view.visibility.layers, view.cull))
        });
        let views = lit_views.iter().enumerate().filter_map(|(index, view)| {
            view.map(|(layers, frustum)| (1 << index, layers, frustum))
        });
        if views.clone().next().is_some() {
            if !target.disable_ibl {
                self.reflection_extractor
                    .capture(world, views, &mut target.probes);
            }
            // Capture faces share the same material groups. They have no shadow maps,
            // fog, screen lighting or recursive reflection probes.
            use super::pipeline::PbrSpecialization as Spec;
            let mut area = false;
            let mut cookies = false;
            for request in target.probes.iter().filter_map(Probe::capture_request) {
                let layers = request.settings().capture_layers;
                area |= target.area_layers.iter().any(|&v| v.intersects(layers));
                cookies |= self
                    .light_scene
                    .for_layers(layers)
                    .visible_cookies(|_, _| true)
                    .next()
                    .is_some();
            }
            target.probe_specialization = Spec::default()
                .with(Spec::AREA_LIGHTS, area)
                .with(Spec::COOKIES, cookies)
                .with(Spec::GI, target.has_lightmaps);
            self.irradiance_extractor
                .capture(world, &lit_views, &mut target.irradiance_probes);
            target.ambient_issues = self.ambient_extractor.capture(
                world,
                target.world_origin,
                &lit_views,
                &mut target.ambient_cubes,
            );
        }
    }
}

impl CapturedScene {
    pub(super) fn camera_environment(&self, id: RenderViewId) -> Option<IblSource<'_>> {
        if self.disable_ibl {
            return None;
        }
        self.views
            .get(&id)
            .and_then(|view| view.background.as_ref())
            .and_then(Background::ibl_source)
    }

    pub(super) fn environments(
        &self,
        device: &wgpu::Device,
        ibl: Option<&IblRenderer>,
    ) -> &Environments {
        self.environments.get_or_init(|| {
            Environments::new(
                &self.view_order,
                &self.probes,
                |id| self.camera_environment(id),
                device,
                ibl,
            )
        })
    }

    pub(super) fn view_fog(&self, id: RenderViewId, camera: ViewGeometry) -> ViewFog {
        let Some(settings) = self.views.get(&id) else {
            return ViewFog::default();
        };
        let mut fog = ViewFog::default();
        if settings.shading == CameraShading3d::Lit
            && let Some(mut source) = settings.fog
        {
            let toward_sun = self.lighting(settings.visibility.layers).sun_direction();
            if !settings.camera_origin_exempt {
                source.base_height = (f64::from(source.base_height)
                    - self.world_origin.accumulated_offset[1])
                    as f32;
            }
            fog = ViewFog::new(source, camera.near_center, toward_sun);
        }
        fog.with_exposure(if settings.auto_exposure.is_some() {
            0.0
        } else {
            settings.exposure
        })
    }

    pub(super) fn feature_lighting(&self, id: RenderViewId) -> crate::RenderFeature3dLighting {
        let settings = self.views.get(&id);
        let layers = settings.map_or(RenderLayers::DEFAULT, |view| view.visibility.layers);
        let lights = self.lighting(layers);
        let fallback = Vec3::new(0.35, -0.85, -0.40).normalize();
        let sun_direction = (-lights.sun_direction()).normalize_or(fallback);
        let sun_radiance = if lights.directional_count() > 0 {
            Vec3::from_array(lights.data()[0].radiance)
        } else {
            Vec3::ZERO
        };
        let (sky_horizon, sky_zenith) = match settings.and_then(|view| view.background.as_ref()) {
            Some(Background::Atmosphere(sky)) => {
                let intensity =
                    settings.map_or(1.0, |view| environment_intensity(view.environment));
                let (horizon, zenith) = sky.params().sample_horizon_zenith();
                (
                    scale_atmosphere_radiance(horizon, intensity),
                    scale_atmosphere_radiance(zenith, intensity),
                )
            }
            Some(Background::Skybox {
                procedural: Some(sky),
                ..
            }) => (
                Vec3::from_slice(&sky_color(sky.horizon)),
                Vec3::from_slice(&sky_color(sky.zenith)),
            ),
            Some(Background::Skybox { color, .. }) => {
                let rgb = Vec3::from_slice(&sky_color(*color));
                (rgb, rgb)
            }
            None => (Vec3::ZERO, Vec3::ZERO),
        };
        crate::RenderFeature3dLighting {
            sun_direction,
            sun_radiance: sun_radiance.into(),
            ambient_color: lights.ambient().into(),
            sky_horizon: sky_horizon.into(),
            sky_zenith: sky_zenith.into(),
            fog: settings.and_then(|view| view.fog),
        }
    }

    pub(super) fn view_data(&self, view: &ExtractedView, camera: ViewGeometry) -> ViewData {
        let settings = self.views.get(&view.id);
        let lights =
            self.lighting(settings.map_or(RenderLayers::DEFAULT, |view| view.visibility.layers));
        let environment =
            settings.map_or_else(EnvironmentSettings3d::default, |view| view.environment);
        let intensity = environment_intensity(environment);
        let (sin, cos) = if environment.rotation_y.is_finite() {
            environment.rotation_y.sin_cos()
        } else {
            (0.0, 1.0)
        };
        let mut data = ViewData {
            world_to_clip: camera.mapping.world_to_clip_matrix().to_cols_array_2d(),
            clip_to_world: camera.mapping.clip_to_world_matrix().to_cols_array_2d(),
            eye: camera.eye.to_array(),
            forward: camera.forward.extend(0.0).to_array(),
            ambient: lights.ambient().extend(0.0).to_array(),
            counts: [
                lights.data().len() as u32,
                0,
                0,
                lights.directional_count() as u32,
            ],
            fog: self.view_fog(view.id, camera),
            environment: [intensity, sin, cos, 0.0],
            reflection_view: [
                0,
                0,
                {
                    let mode = self.effective_shading(view.id);
                    mode.debug.shading_id(mode.camera)
                },
                settings.map_or(0, |view| pack_outline_color(view.outline.color)),
            ],
            ..ViewData::zeroed()
        };
        match settings.and_then(|view| view.background.as_ref()) {
            Some(Background::Atmosphere(_)) => {
                // Atmospheric IBL uses the HDR cube path in mesh shading. Its orientation is
                // tied to the world-space sun and moon used by the analytic background.
                data.counts[1] = 3;
                data.environment = [intensity, 0.0, 1.0, 0.0];
            }
            Some(Background::Skybox {
                color,
                image,
                procedural,
                hdr,
            }) => {
                data.sky_color = sky_color(*color);
                if hdr.is_some() {
                    data.counts[1] = 3;
                } else if image.is_some() {
                    data.counts[1] = 1;
                } else if let Some(procedural) = procedural {
                    data.counts[1] = 2;
                    data.sky_color = sky_color(procedural.horizon);
                    data.sky_zenith = sky_color(procedural.zenith);
                    data.sky_ground = sky_color(procedural.ground);
                }
            }
            None => {}
        }
        // The fourth environment lane carries the PBR mip LOD bias in stops.
        data.environment[3] = 0.0;
        data
    }
}

fn capture_outlines<'a>(
    world: &World,
    markers: impl Iterator<Item = (Entity, &'a Outline3d)>,
) -> HashMap<Entity, Outline3d> {
    let mut outlined = HashMap::new();
    let mut scopes = HashMap::new();
    for (entity, marker) in markers {
        outlined.insert(entity, *marker);
        if world.get::<ModelScene3d>(entity).is_some() || world.get::<ModelNode3d>(entity).is_some()
        {
            scopes.insert(entity, *marker);
        }
    }
    let mut pending = Vec::new();
    let mut visited = HashSet::new();
    for (&root, &outline) in &scopes {
        if let Some(children) = world.get::<Children>(root) {
            pending.extend(children.iter().copied());
        }
        while let Some(entity) = pending.pop() {
            if !scopes.contains_key(&entity) && visited.insert(entity) {
                outlined.entry(entity).or_insert(outline);
                if let Some(children) = world.get::<Children>(entity) {
                    pending.extend(children.iter().copied());
                }
            }
        }
    }
    outlined
}

fn capture_xrays<'a>(
    world: &World,
    markers: impl Iterator<Item = (Entity, &'a crate::OccludedSilhouette3d)>,
) -> HashMap<Entity, crate::OccludedSilhouette3d> {
    let mut xrays = HashMap::new();
    let mut scopes = HashMap::new();
    for (entity, marker) in markers {
        if !marker.is_active() {
            continue;
        }
        xrays.insert(entity, *marker);
        if world.get::<ModelScene3d>(entity).is_some() || world.get::<ModelNode3d>(entity).is_some()
        {
            scopes.insert(entity, *marker);
        }
    }
    let mut pending = Vec::new();
    let mut visited = HashSet::new();
    for (&root, &silhouette) in &scopes {
        if let Some(children) = world.get::<Children>(root) {
            pending.extend(children.iter().copied());
        }
        while let Some(entity) = pending.pop() {
            if !scopes.contains_key(&entity) && visited.insert(entity) {
                xrays.entry(entity).or_insert(silhouette);
                if let Some(children) = world.get::<Children>(entity) {
                    pending.extend(children.iter().copied());
                }
            }
        }
    }
    xrays
}

fn color_array(color: Color) -> [f32; 4] {
    [color.r, color.g, color.b, color.a]
}

fn sky_color(color: Color) -> [f32; 4] {
    let [r, g, b, a] = color_array(color).map(|value| {
        if value.is_finite() {
            value.max(0.0)
        } else {
            0.0
        }
    });
    [r, g, b, a.min(1.0)]
}

pub(super) fn post_projection(camera: ViewGeometry, settings: Option<&ViewSettings>) -> Mat4 {
    camera.mapping.view_to_clip_matrix().unwrap_or_else(|| {
        let origin = camera.relative_origin(settings.and_then(|settings| settings.camera_position));
        camera.relative_clip(origin) * Mat4::from_mat3(camera.world_to_view_normal().transpose())
    })
}

// The implicit native plan carries sample_count=1 regardless of the camera's MSAA.
pub(super) fn admitted_samples(
    plan: &nara_render_core::gpu::ResolvedViewPlan,
    native: crate::MsaaSamples,
) -> u32 {
    if *plan == nara_render_core::gpu::ResolvedViewPlan::native(plan.resolution) {
        native.count()
    } else {
        plan.sample_count
    }
}

pub(super) fn temporal_kernel(plan: &nara_render_core::gpu::ResolvedViewPlan) -> bool {
    use nara_render_core::gpu::ReconstructionMode::*;
    matches!(
        plan.reconstruction,
        BuiltinTier0 | BuiltinTier1 | External(_)
    )
}

pub(super) fn rebase_clip(
    previous: nara_core::Mat4,
    origin: Vec3,
    prior_origin: Vec3,
) -> nara_core::Mat4 {
    let translation =
        previous.as_dmat4() * (origin.as_dvec3() - prior_origin.as_dvec3()).extend(1.0);
    nara_core::Mat4 {
        w_axis: translation.as_vec4(),
        ..previous
    }
}

pub(super) fn prepare_temporal(
    camera: ViewGeometry,
    context: &mut nara_render_core::gpu::RenderPassContext<'_>,
    view: &ExtractedView,
    extent: Extent2d,
    settings: Option<&ViewSettings>,
) -> nara_render_core::gpu::ViewTemporalContext {
    // The temporal discontinuity check needs the stable camera projection.
    let world_to_clip = camera.mapping.world_to_clip_matrix();
    let origin = camera.relative_origin(settings.and_then(|settings| settings.camera_position));
    let relative_world_to_clip = camera.relative_clip(origin);
    let plan = context.view_plan(view.id);
    let mut temporal = context.prepare_view_temporal(
        view,
        settings
            .map_or(RenderLayers::DEFAULT, |settings| settings.visibility.layers)
            .0,
        nara_render_core::gpu::ViewTemporalCamera {
            world_to_clip,
            relative_world_to_clip,
            projection: camera.mapping.view_to_clip_matrix(),
            position: origin,
            forward: camera.forward,
            right: relative_world_to_clip.row(0).truncate().normalize_or_zero(),
            extent: plan.map_or(extent, |p| p.resolution.display_allocation),
            viewport: plan.map_or(view.viewport, |p| p.resolution.display_rect),
        },
        settings.is_some_and(|s| s.camera_origin_exempt),
        nara_render_core::gpu::ViewTemporalCuts {
            // Even Off must publish a key so a return from multisampling resets history.
            geometry: settings.map(|settings| {
                use std::hash::{DefaultHasher, Hash, Hasher};
                let mut key = DefaultHasher::new();
                let samples = plan.map_or(settings.samples.count(), |p| {
                    admitted_samples(&p, settings.samples)
                });
                (settings.cut, samples).hash(&mut key);
                key.finish()
            }),
            lighting: settings.and_then(|settings| settings.lighting_cut),
            upscaler: None,
        },
    );
    if let Some(p) = plan {
        temporal.reset_geometry |= p.reset.geometry;
        temporal.reset_lighting |= temporal.reset_geometry || p.reset.lighting;
    }
    temporal
}

pub(super) use CameraGeometry3d as ViewGeometry;

#[cfg(test)]
#[path = "../../tests/unit/gpu/scene/inline_tests.rs"]
mod tests;
