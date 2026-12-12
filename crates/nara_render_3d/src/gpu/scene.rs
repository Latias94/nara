use std::{
    cell::OnceCell,
    collections::{HashMap, HashSet},
    ops::{Deref, Range},
};

use bytemuck::{Pod, Zeroable};
use nara_asset::{image::ImageAsset, model::VertexSkin};
use nara_core::{Aabb3d, Affine3A, Color, Mat3, Mat4, Vec2, Vec3, Vec4};
use nara_ecs::{Entity, World};
use nara_render_core::{
    Extent2d, ExtractedView, MAX_VIEWS_PER_TARGET, RenderFramePacket, RenderViewId, ViewLoadOp,
    ViewMapping3d, ViewportRect,
};
use nara_render_data::RenderLayers;
use nara_scene::{
    components::EnvironmentMapSource,
    spatial::{Children, GlobalTransform3d, WorldOriginOffset3d},
};

use crate::{
    Camera3d, CameraShading3d, EnvironmentMap, EnvironmentSettings3d, Fog3d, GtaoSettings,
    ModelNode3d, ModelScene3d, MsaaSamples, Outline3d, ProceduralSky, ShadowConfig3d, Skybox,
    resolve_image_product,
    sky::{environment_intensity, scale_atmosphere_radiance},
};

use super::{
    CachedQuery,
    batch::ViewDraws,
    clusters::ClusterView,
    fog::ViewFog,
    ibl::{AtmosphericEnvironment, IblCache, IblSource},
    instances::{InstanceTable, pack_outline_color},
    lighting::{SceneLights, ViewLights},
    lod::LodViews,
    reflections::{Environments, IrradianceExtractor, IrradianceProbe, Probe, ReflectionExtractor},
    shadows::CASCADE_COUNT,
};

pub(super) type Matrix = [[f32; 4]; 4];

/// Expresses an absolute projection in coordinates measured from `origin`.
pub(super) fn rebase_projection(clip: Mat4, origin: Vec3) -> Mat4 {
    let translation = clip.as_dmat4() * origin.as_dvec3().extend(1.0);
    Mat4::from_cols(clip.x_axis, clip.y_axis, clip.z_axis, translation.as_vec4())
}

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
    // Camera reflection slot index, probe cluster word offset, camera shading mode, outline RGBA8.
    pub(super) reflection_view: [u32; 4],
    environment: [f32; 4],
    scene_color_bounds: [f32; 4],
    attachment_inverse_size: [f32; 4],
    // --- Wave 10B-1: Temporal & Camera-Relative ---
    pub(super) prev_world_to_clip: Matrix,
    pub(super) temporal: [f32; 4],
    pub(super) camera_world_origin: [f32; 4],
    // --- Wave 10B-2: WorldWind3d & Cloud Shadow ---
    pub(super) wind_params: [f32; 4],
    pub(super) wind_motion: [f32; 4],
    pub(super) cloud_shadow_bounds: [f32; 4],
    pub(super) wind_uv_origin: [f32; 4],
    pub(super) cloud_shadow_direction: [f32; 4],
}

impl ViewData {
    pub(super) fn set_relative_fog(&mut self, origin: Vec3) {
        self.fog = self.fog.relative_to(origin);
    }

    pub(super) fn set_scene_color_viewport(&mut self, viewport: ViewportRect, extent: Extent2d) {
        let inverse = Vec2::new(extent.width as f32, extent.height as f32).recip();
        let origin = Vec2::new(viewport.physical_x as f32, viewport.physical_y as f32);
        let size = Vec2::new(
            viewport.physical_width as f32,
            viewport.physical_height as f32,
        );
        // Bound bilinear filtering to the centers of the outermost viewport pixels.
        let min = (origin + 0.5) * inverse;
        let max = (origin + size - 0.5) * inverse;
        self.scene_color_bounds = [min.x, min.y, max.x, max.y];
        self.attachment_inverse_size = [inverse.x, inverse.y, 0.0, 0.0];
    }
}

#[derive(Default)]
pub(super) struct Scene {
    pub(super) instances: InstanceTable,
    pub(super) target: CapturedScene,
    outline_markers: CachedQuery<(Entity, &'static Outline3d)>,
    outlined: Option<HashMap<Entity, Outline3d>>,
    light_scene: SceneLights,
    pub(super) reflection_extractor: ReflectionExtractor,
    irradiance_extractor: IrradianceExtractor,
}

#[derive(Default)]
pub(super) struct CapturedScene {
    pub(super) has_outlines: bool,
    pub(super) first_outline_view: usize,
    pub(super) views: HashMap<RenderViewId, ViewSettings>,
    pub(super) view_order: Vec<RenderViewId>,
    lights: HashMap<RenderLayers, ViewLights>,
    pub(super) shadow_config: ShadowConfig3d,
    pub(super) world_origin: WorldOriginOffset3d,
    environments: OnceCell<Environments>,
    pub(super) probes: Vec<Probe>,
    pub(super) irradiance_probes: Vec<IrradianceProbe>,
}

impl CapturedScene {
    pub(super) fn clear(&mut self) {
        self.has_outlines = false;
        self.views.clear();
        self.view_order.clear();
        self.lights.clear();
        self.environments.take();
        self.probes.clear();
        self.irradiance_probes.clear();
    }
}

impl Deref for Scene {
    type Target = CapturedScene;

    fn deref(&self) -> &Self::Target {
        &self.target
    }
}

pub(super) struct ViewSettings {
    pub(super) samples: MsaaSamples,
    pub(super) shading: CameraShading3d,
    pub(super) background: Option<Background>,
    pub(super) camera_position: Option<Vec3>,
    pub(super) gtao: Option<GtaoSettings>,
    pub(super) layers: RenderLayers,
    pub(super) cut: Option<u64>,
    pub(super) lighting_cut: Option<u64>,
    pub(super) jitter: Option<crate::TemporalJitter3d>,
    pub(super) motion_vectors: bool,
    pub(super) ssr: bool,
    pub(super) outline: crate::OutlineSettings3d,
    pub(super) taa: bool,
    pub(super) auto_exposure: Option<crate::AutoExposure3d>,
    fog: Option<Fog3d>,
    exposure: f32,
    environment: EnvironmentSettings3d,
}

pub(super) enum Background {
    Atmosphere(AtmosphericEnvironment),
    Skybox {
        color: Color,
        image: Option<ImageAsset>,
        procedural: Option<ProceduralSky>,
        hdr: Option<EnvironmentMap>,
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
        let hdr = world.get::<EnvironmentMap>(camera).cloned();
        let sky = world.get::<Skybox>(camera).copied();
        let procedural = world.get::<ProceduralSky>(camera).copied();
        let environment = world.get::<EnvironmentMapSource>(camera);
        (sky.is_some() || procedural.is_some() || hdr.is_some() || environment.is_some()).then(
            || {
                let sky = sky.unwrap_or_default();
                let image = if hdr.is_none() {
                    environment
                        .and_then(|source| resolve_image_product(world, source.image))
                        .or_else(|| sky.image.and_then(|image| image.resolve(world)))
                        .cloned()
                } else {
                    None
                };
                Self::Skybox {
                    color: sky.color,
                    image,
                    procedural: procedural.or(sky.procedural),
                    hdr,
                }
            },
        )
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

impl Scene {
    pub(super) fn reset(&mut self, instances: InstanceTable) {
        let cookie_warnings = std::mem::take(&mut self.light_scene.cookie_warnings);
        *self = Self::default();
        self.instances = instances;
        self.light_scene.cookie_warnings = cookie_warnings;
    }

    pub(super) fn capture(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        outlines: bool,
        submission_views: &LodViews,
    ) {
        self.target.clear();
        self.target.world_origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        for view in frame
            .views()
            .iter()
            .filter(|view| view.mapping_3d().is_some())
        {
            let camera = world.get::<Camera3d>(view.camera_entity);
            let samples = camera.map_or(MsaaSamples::Off, |camera| camera.msaa);
            let shading = camera.map_or(CameraShading3d::Lit, |camera| camera.shading);
            let background = Background::capture(world, view.camera_entity);
            let effects = frame.post_process_mode() == nara_render_core::PostProcessMode::Inherit;
            let motion_vectors = world
                .get::<crate::MotionVectors3d>(view.camera_entity)
                .is_some_and(|motion| motion.enabled);
            let taa = crate::motion::taa_active(world, frame, view);
            self.target.view_order.push(view.id);
            self.target.views.insert(
                view.id,
                ViewSettings {
                    samples,
                    shading,
                    background,
                    camera_position: world
                        .get::<GlobalTransform3d>(view.camera_entity)
                        .map(GlobalTransform3d::translation),
                    gtao: world
                        .get::<GtaoSettings>(view.camera_entity)
                        .copied()
                        .filter(|settings| shading.uses_gtao() && settings.is_active()),
                    fog: world.get::<Fog3d>(view.camera_entity).copied().or_else(|| {
                        world
                            .get::<Fog3d>(crate::sky::scene_environment(world)?)
                            .copied()
                    }),
                    layers: world
                        .get::<RenderLayers>(view.camera_entity)
                        .copied()
                        .unwrap_or_default(),
                    cut: camera
                        .and_then(|camera| camera.history_cut)
                        .into_iter()
                        .chain(world.get::<crate::CameraCut3d>(view.camera_entity).copied())
                        .map(crate::CameraCut3d::revision)
                        .max(),
                    lighting_cut: world
                        .get::<crate::CameraLightingCut3d>(view.camera_entity)
                        .map(|cut| cut.revision()),
                    jitter: crate::jitter_for_view(world, frame, view),
                    motion_vectors,
                    taa,
                    outline: world
                        .get::<crate::OutlineSettings3d>(view.camera_entity)
                        .copied()
                        .unwrap_or_default(),
                    ssr: effects
                        && shading == CameraShading3d::Lit
                        && world
                            .get::<crate::SsrSettings>(view.camera_entity)
                            .is_some_and(crate::SsrSettings::is_active),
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
                            settings.enabled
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
        if self.views.is_empty() {
            return;
        }
        let mut target_views = LodViews::default();
        let views = if submission_views.is_empty() {
            target_views.capture(world, &[frame], false);
            self.instances.begin_extraction();
            &target_views
        } else {
            submission_views
        };
        if self.instances.sync(world, views) {
            self.outlined = None;
        }
        if outlines {
            // A later scene clear replaces the entire attachment, including earlier view color.
            self.target.first_outline_view = frame
                .views()
                .iter()
                .rposition(|view| matches!(view.load, ViewLoadOp::Clear(_)))
                .unwrap_or(0);
            let outlined = self
                .outlined
                .get_or_insert_with(|| capture_outlines(world, self.outline_markers.iter(world)));
            self.instances.set_outline_colors(outlined);
            self.target.has_outlines = !outlined.is_empty()
                && self
                    .instances
                    .draws
                    .iter()
                    .any(|draw| outlined.contains_key(&draw.entity));
        }
        self.target.shadow_config = world
            .get_resource::<ShadowConfig3d>()
            .copied()
            .unwrap_or_default()
            .resolved();
        self.light_scene.capture(world, self.target.shadow_config);
        for view in self.target.views.values() {
            self.target
                .lights
                .entry(view.layers)
                .or_insert_with(|| self.light_scene.for_layers(view.layers));
        }
    }

    pub(super) fn lighting(&self, layers: RenderLayers) -> &ViewLights {
        static EMPTY: ViewLights = ViewLights::EMPTY;
        self.lights.get(&layers).unwrap_or(&EMPTY)
    }

    pub(super) fn capture_lighting(&self, layers: RenderLayers) -> ViewLights {
        self.light_scene.for_layers(layers)
    }

    pub(super) fn outline(&self, slot: usize) -> Option<bool> {
        self.outlined
            .as_ref()?
            .get(&self.instances.draws[slot].entity)
            .map(|outline| outline.occluded)
            .filter(|_| self.has_outlines)
    }

    pub(super) fn capture_probes(&mut self, world: &World, draws: &ViewDraws) {
        self.target.environments.take();
        self.target.probes.clear();
        self.target.irradiance_probes.clear();
        let lit_views: [_; MAX_VIEWS_PER_TARGET] = std::array::from_fn(|index| {
            let &id = self.view_order.get(index)?;
            let view = draws.view(id).ok()?;
            view.needs_lighting().then_some((view.layers, view.frustum))
        });
        let frusta = lit_views.iter().flatten().map(|(_, frustum)| frustum);
        if frusta.clone().next().is_some() {
            self.reflection_extractor
                .capture(world, frusta, &mut self.target.probes);
            self.irradiance_extractor.capture(
                world,
                &lit_views,
                &mut self.target.irradiance_probes,
            );
        }
    }

    pub(super) fn camera_environment(&self, id: RenderViewId) -> Option<IblSource<'_>> {
        self.views
            .get(&id)
            .and_then(|view| view.background.as_ref())
            .and_then(Background::ibl_source)
    }

    pub(super) fn environments(
        &self,
        device: &wgpu::Device,
        ibl: Option<&IblCache>,
    ) -> &Environments {
        self.environments
            .get_or_init(|| Environments::new(self, device, ibl))
    }

    pub(super) fn view_fog(&self, id: RenderViewId, camera: Camera) -> ViewFog {
        let Some(settings) = self.views.get(&id) else {
            return ViewFog::default();
        };
        let mut fog = ViewFog::default();
        if settings.shading == CameraShading3d::Lit
            && let Some(mut source) = settings.fog
        {
            let toward_sun = self.lighting(settings.layers).sun_direction();
            source.base_height =
                (f64::from(source.base_height) - self.world_origin.accumulated_offset[1]) as f32;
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
        let layers = settings.map_or(RenderLayers::DEFAULT, |view| view.layers);
        let lights = self.lighting(layers);
        let (sun_direction, sun_radiance) = if lights.directional_count > 0 {
            let sun = &lights.data[0];
            (
                Vec3::new(
                    sun.direction_outer[0],
                    sun.direction_outer[1],
                    sun.direction_outer[2],
                )
                .normalize_or(Vec3::new(0.35, -0.85, -0.40).normalize()),
                Vec3::from_array(sun.radiance),
            )
        } else {
            (Vec3::new(0.35, -0.85, -0.40).normalize(), Vec3::ZERO)
        };
        let (sky_horizon, sky_zenith) = match settings.and_then(|view| view.background.as_ref()) {
            Some(Background::Atmosphere(sky)) => {
                let intensity =
                    settings.map_or(1.0, |view| environment_intensity(view.environment));
                let (horizon, zenith) = sky.params.sample_horizon_zenith();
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
            sun_radiance,
            ambient_color: lights.ambient,
            sky_horizon,
            sky_zenith,
            fog: settings.and_then(|view| view.fog),
        }
    }

    pub(super) fn view_data(&self, view: &ExtractedView, camera: Camera) -> ViewData {
        let settings = self.views.get(&view.id);
        let lights = self.lighting(settings.map_or(RenderLayers::DEFAULT, |view| view.layers));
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
            ambient: lights.ambient.extend(0.0).to_array(),
            counts: [
                lights.data.len() as u32,
                0,
                0,
                lights.directional_count as u32,
            ],
            fog: self.view_fog(view.id, camera),
            environment: [intensity, sin, cos, 0.0],
            reflection_view: [
                0,
                0,
                settings.map_or(CameraShading3d::Lit, |view| view.shading) as u32,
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
        data.environment[3] = if settings.is_some_and(|view| view.taa) {
            -0.5
        } else {
            0.0
        };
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SkinWinding {
    Positive,
    UniformReflection(usize),
    Uncertain,
}

impl SkinWinding {
    pub(super) fn from_palette(
        palette: &[Mat4],
        joint_range: impl FnOnce() -> Range<usize>,
    ) -> Self {
        let determinant = |pose: Mat4| Mat3::from_mat4(pose).as_dmat3().determinant();
        if palette.iter().all(|&pose| determinant(pose) > 0.0) {
            return Self::Positive;
        }
        let joints = joint_range();
        let first_joint = joints.start;
        if joints.is_empty() || first_joint >= palette.len() {
            return Self::Positive;
        }
        // Reflected joints can blend into a positive determinant. Different translations can
        // also change triangle edges, so require one affine transform for the entire draw.
        if let Some([first, rest @ ..]) = palette.get(joints)
            && determinant(*first) < 0.0
            && rest.iter().all(|pose| pose == first)
        {
            return Self::UniformReflection(first_joint);
        }
        Self::Uncertain
    }
}

pub(super) fn skin_joint_range(skin: &[VertexSkin]) -> Range<usize> {
    let mut first = usize::MAX;
    let mut end = 0;
    for vertex in skin {
        for (joint, weight) in vertex.joints.into_iter().zip(vertex.weights) {
            if weight > 0.0 {
                let joint = usize::from(joint);
                first = first.min(joint);
                end = end.max(joint + 1);
            }
        }
    }
    first.min(end)..end
}

pub(super) fn skinned_bounds(bounds: Aabb3d, model: Affine3A, palette: &[Mat4]) -> Option<Aabb3d> {
    // Normalized nonnegative skin weights keep each vertex inside the union of the joint
    // bounds. Include the bind pose for vertices whose palette entries are unavailable.
    let bind_pose = bounds.transformed(model)?;
    let mut min = bind_pose.min();
    let mut max = bind_pose.max();
    for joint in palette {
        let posed = bounds.transformed(model * Affine3A::from_mat4(*joint))?;
        min = min.min(posed.min());
        max = max.max(posed.max());
    }
    Aabb3d::new(min, max)
}

#[derive(Clone, Copy)]
pub(super) struct Camera {
    pub(super) mapping: ViewMapping3d,
    pub(super) eye: Vec4,
    pub(super) forward: Vec3,
    pub(super) near_center: Vec3,
    pub(super) depth_axis: Vec3,
}

impl Camera {
    pub(super) fn new(mapping: ViewMapping3d) -> Option<Self> {
        let clip_to_world = mapping.clip_to_world_matrix();
        // At eye depth a perspective camera has clip W=0, whereas an orthographic
        // camera has constant clip W and maps this homogeneous point to a direction.
        let origin = clip_to_world.z_axis;
        let direction = mapping.ray(Vec2::ZERO)?;
        let clip = mapping.world_to_clip_matrix();
        let depth_axis = (clip.row(3) - clip.row(2)).truncate().try_normalize()?;
        let eye = if origin.w == 0.0 {
            Vec4::ZERO
        } else {
            origin / origin.w
        };
        eye.is_finite().then_some(Self {
            mapping,
            eye,
            forward: direction.direction(),
            near_center: direction.origin(),
            depth_axis,
        })
    }

    pub(super) fn relative_clip(self, origin: Vec3) -> Mat4 {
        if self.mapping.camera_world_position() == Some(origin)
            && let Some(relative) = self.mapping.relative_world_to_clip_matrix()
        {
            return relative;
        }
        let mut clip = rebase_projection(self.mapping.world_to_clip_matrix(), origin);
        if self.eye.w != 0.0 {
            // The eye of a perspective camera is at homogeneous clip (0, 0, z, 0).
            // Recover that relationship after cancellation in the extracted f32 matrix.
            clip.w_axis = Vec4::new(0.0, 0.0, clip.w_axis.z, 0.0);
        }
        clip
    }

    pub(super) fn world_to_view_normal(self) -> Mat3 {
        self.mapping
            .world_to_view_normal_matrix()
            .unwrap_or_else(|| {
                let inverse = self.mapping.clip_to_world_matrix();
                Mat3::from_cols(
                    inverse.x_axis.truncate().normalize_or_zero(),
                    inverse.y_axis.truncate().normalize_or_zero(),
                    -self.forward,
                )
                .transpose()
            })
    }

    pub(super) fn post_projection(self, settings: Option<&ViewSettings>) -> Mat4 {
        self.mapping.view_to_clip_matrix().unwrap_or_else(|| {
            let origin = self.relative_origin(settings);
            self.relative_clip(origin) * Mat4::from_mat3(self.world_to_view_normal().transpose())
        })
    }

    pub(super) fn prepare_temporal(
        self,
        context: &mut nara_render_core::gpu::RenderPassContext<'_>,
        view: &ExtractedView,
        extent: Extent2d,
        settings: Option<&ViewSettings>,
    ) -> nara_render_core::gpu::ViewTemporalContext {
        // The temporal discontinuity check needs the stable camera projection.
        let world_to_clip = self.mapping.world_to_clip_matrix();
        let origin = self.relative_origin(settings);
        let relative_world_to_clip = self.relative_clip(origin);
        context.prepare_view_temporal(
            view.id,
            nara_render_core::gpu::ViewTemporalCamera {
                world_to_clip,
                relative_world_to_clip,
                projection: self.mapping.view_to_clip_matrix(),
                position: origin,
                forward: self.forward,
                right: relative_world_to_clip.row(0).truncate().normalize_or_zero(),
                extent,
                viewport: view.viewport,
            },
            [
                settings.and_then(|settings| settings.cut),
                settings.and_then(|settings| settings.lighting_cut),
            ],
        )
    }

    pub(super) fn distance(self, world: Vec3) -> f32 {
        (world - self.near_center).dot(self.depth_axis)
    }

    /// World-space origin used as the camera-relative coordinate basis for this view.
    /// Always prefers the exact captured `ViewMapping3d::camera_world_position` (including shot
    /// overrides and local offsets) so `relative_clip` matches the origin-free projection.
    pub(super) fn relative_origin(self, settings: Option<&ViewSettings>) -> Vec3 {
        self.mapping.camera_world_position().unwrap_or_else(|| {
            if self.eye.w != 0.0 {
                self.eye.truncate()
            } else {
                settings
                    .and_then(|settings| settings.camera_position)
                    .unwrap_or(self.near_center)
            }
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/scene/inline_tests.rs"]
mod tests;
