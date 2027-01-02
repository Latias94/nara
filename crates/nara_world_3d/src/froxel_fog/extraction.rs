use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
};

use bytemuck::{Pod, Zeroable};
use nara_core::{Aabb3d, Affine3A, Mat4, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{AtmosphereLut, TemporalJitter3d};
use nara_render_core::{ExtractedView, RenderFramePacket, RenderViewId, ViewMapping3d};
use nara_render_data::RenderLayers;
#[cfg(test)]
use nara_scene::WorldOriginOffset3d;
use nara_scene::spatial::wind3d::EnvironmentSnapshot3d;
use nara_scene::spatial::{Frustum, GlobalTransform, InheritedVisibility};

use nara_render_data_3d::{
    FogNoiseSpace3d, FogVolumeNoise3d, SubmersionState3d, WaterlineProfile3d, WorldBudgetCount3d,
};

use super::{FogVolume3d, FogVolumeBlend3d, MAX_FOG_VOLUMES, VolumetricFog3d};
use crate::gpu::{Surface, SurfaceExtraction};

#[derive(Default)]
pub(super) struct FogExtraction {
    settings: crate::gpu::ComponentQuery<VolumetricFog3d>,
    global: nara_ecs::CachedQuery<(Entity, &'static VolumetricFog3d)>,
    local: nara_ecs::CachedQuery<(
        Entity,
        &'static FogVolume3d,
        &'static GlobalTransform,
        &'static InheritedVisibility,
    )>,
    surfaces: SurfaceExtraction<FogVolume3d>,
    columns: columns::WaterColumns,
    pub views: HashMap<RenderViewId, FogView>,
    volume_candidates: Vec<Candidate>,
    warned_overlap: bool,
    pub volume_stats: WorldBudgetCount3d,
}

pub(super) struct FogView {
    pub medium: AtmosphereLut,
    pub waterline: WaterlineProfile3d,
    pub air_aerial_enabled: bool,
    pub sky: Option<nara_render_data_3d::atmosphere3d::AtmosphereParams>,
    pub environment_intensity: f32,
    pub has_image_skybox: bool,
    pub settings: VolumetricFog3d,
    pub layers: RenderLayers,
    pub volumes: Vec<Candidate>,
    pub noise_revision: Option<u64>,
    pub elapsed: f64,
    pub stats: WorldBudgetCount3d,
}

impl FogView {
    pub(super) fn range(&self) -> [f32; 4] {
        let VolumetricFog3d {
            near_plane: near,
            max_distance: far,
            depth_distribution,
            ..
        } = self.settings;
        [near, far, depth_distribution, ((far - near) / near).ln_1p()]
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct GpuFogVolume {
    relative_to_unit: [[f32; 4]; 4],
    albedo_density: [f32; 4],
    emissive_edge: [f32; 4],
    shape_blend_phase: [f32; 4],
}

pub(super) struct Candidate {
    nearest: f64,
    entity: Entity,
    pub bounds: Aabb3d,
    pub volume: GpuFogVolume,
    pub noise: Option<FogVolumeNoise3d>,
}

// Phase and strength vary continuously. Only changes to the source reset history.
fn noise_revision(volumes: &[Candidate]) -> Option<u64> {
    let mut revision = None;
    for candidate in volumes {
        if let Some(noise) = candidate.noise {
            let hash = revision.get_or_insert_with(DefaultHasher::new);
            candidate.entity.hash(hash);
            (noise.space as u32, noise.channel as u32).hash(hash);
        }
    }
    revision.map(|hash| hash.finish())
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct GpuNoise {
    scale_strength: [f32; 4],
    phase_contrast: [f32; 4],
    channel_space: [u32; 4],
}

impl GpuNoise {
    pub fn pack(noise: Option<FogVolumeNoise3d>, origin: [f64; 3], elapsed: f64) -> Self {
        let Some(n) = noise else {
            return Self::zeroed();
        };
        let phase = Vec3::from_array(std::array::from_fn(|axis| {
            let anchor = if n.space == FogNoiseSpace3d::WorldAnchored {
                origin[axis]
            } else {
                0.0
            };
            let advection = f64::from(n.velocity[axis]) * elapsed;
            ((anchor - advection) * f64::from(n.scale[axis]) + f64::from(n.offset[axis]))
                .rem_euclid(1.0) as f32
        }));
        Self {
            scale_strength: n.scale.extend(n.strength).to_array(),
            phase_contrast: phase.extend(n.contrast).to_array(),
            channel_space: [n.channel as u32, n.space as u32, 0, 0],
        }
    }
}

#[path = "columns.rs"]
mod columns;

fn medium(
    settings: VolumetricFog3d,
    range: [f32; 4],
    waterline: &WaterlineProfile3d,
) -> AtmosphereLut {
    let mut lut = AtmosphereLut {
        range,
        ..Default::default()
    };
    let sigma = waterline
        .optics
        .absorption
        .map(|x| crate::gpu::finite(x, 0.).clamp(0., 65504.));
    let depth = match waterline.state {
        SubmersionState3d::FullySubmerged => waterline.camera_depth.max(0.01),
        SubmersionState3d::Straddling => waterline.max_submersion_depth.max(0.01),
        SubmersionState3d::Dry => 0.0,
    };
    let downward = (-sigma * depth).exp();
    let shallow = waterline.optics.shallow_color;
    let deep = waterline.optics.deep_color;
    let tint = (deep + (shallow - deep) * downward) * downward;

    match waterline.state {
        SubmersionState3d::FullySubmerged => {
            lut.extinction = sigma.extend(0.).to_array();
            lut.water = tint.extend(depth).to_array();
            lut.horizon = [0., 1., 0., 1.];
        }
        SubmersionState3d::Straddling => {
            // Water-2A (P1-1 & P1-9): Keep air-side aerial perspective extinction intact in
            // `lut.extinction`, store underwater tint in `lut.water`, and allocate 2 extra Z planes
            // (`horizon[3] = 2.0`): plane `slices` = directional source, plane `slices + 1` =
            // per-column RGB extinction + `is_wet` flag so transparent PBR, VFX, and GPU particles
            // reconstruct underwater Beer-Lambert extinction accurately during Straddling.
            if settings.aerial_perspective.enabled {
                let a = settings.aerial_perspective;
                lut.extinction = a
                    .rayleigh_extinction_per_meter
                    .to_vec3()
                    .extend(a.mie_extinction_per_meter)
                    .to_array();
                lut.horizon = [
                    a.horizon_blend_start,
                    a.horizon_blend_end,
                    a.horizon_blend_strength,
                    2.,
                ];
            } else {
                lut.horizon = [0., 1., 0., 2.];
            }
            lut.water = tint.extend(depth).to_array();
        }
        SubmersionState3d::Dry => {
            if settings.aerial_perspective.enabled {
                let a = settings.aerial_perspective;
                lut.extinction = a
                    .rayleigh_extinction_per_meter
                    .to_vec3()
                    .extend(a.mie_extinction_per_meter)
                    .to_array();
                lut.horizon = [
                    a.horizon_blend_start,
                    a.horizon_blend_end,
                    a.horizon_blend_strength,
                    1.,
                ];
            }
        }
    }
    lut
}

impl FogExtraction {
    pub(super) fn has_demand(&mut self, world: &World) -> bool {
        let has_layers = |entity| world.get::<RenderLayers>(entity) != Some(&RenderLayers::NONE);
        let global = self.global.iter(world).any(|(entity, fog)| {
            let fog = fog.sanitized();
            fog.enabled
                && has_layers(entity)
                && (fog.aerial_perspective.enabled
                    || (fog.base_density > 0.0
                        && (fog.extinction_scale > 0.0
                            || fog.emissive_color.to_vec3().max_element() > 0.0)))
                && world
                    .get::<InheritedVisibility>(entity)
                    .is_none_or(|v| v.get())
        });
        global
            || self.columns.has_demand(world)
            || world.contains_resource::<crate::HydrologyField3d>()
            || self
                .local
                .iter(world)
                .any(|(entity, volume, transform, visible)| {
                    let volume = volume.sanitized();
                    visible.get()
                        && has_layers(entity)
                        && volume.density > 0.0
                        && volume.half_extents.min_element() > 0.0
                        && Surface::new(
                            entity,
                            (),
                            world
                                .get_resource::<nara_render_data::CameraPresentationPoses>()
                                .map_or_else(
                                    || transform.affine(),
                                    |poses| poses.resolve(entity, transform),
                                ),
                        )
                        .is_some()
                })
    }
    pub fn capture(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.volume_stats = WorldBudgetCount3d::default();
        self.surfaces.capture(world, frames);
        let environment = EnvironmentSnapshot3d::capture(world);
        let elapsed = nara_render_core::water_elapsed_from_time(
            world,
            frames.first().and_then(|frame| frame.captured_time()),
        );
        self.columns.capture(world, frames, environment, elapsed);
        self.views
            .retain(|id, _| self.surfaces.view_layers.contains_key(id));

        for view in frames.iter().flat_map(|frame| frame.views()) {
            let Some(visibility) = self.surfaces.view_layers.get(&view.id) else {
                continue;
            };
            if crate::gpu::is_debug_view(world, view) {
                self.views.remove(&view.id);
                continue;
            }
            let layers = visibility.layers();
            let atmosphere = self
                .settings
                .first_enabled(world, |entity, fog| {
                    fog.enabled
                        && visibility.sees(
                            entity,
                            world
                                .get::<RenderLayers>(entity)
                                .copied()
                                .unwrap_or(RenderLayers::ALL),
                        )
                        && world
                            .get::<InheritedVisibility>(entity)
                            .is_none_or(|visibility| visibility.get())
                })
                .map(|(_, fog)| fog.sanitized());
            let mut settings = atmosphere.unwrap_or_else(|| VolumetricFog3d {
                base_density: 0.0,
                ..Default::default()
            });
            let bounds = view.mapping_3d().and_then(|mapping| {
                let jitter = TemporalJitter3d::for_camera(world, view.camera_entity);
                ViewBounds::new(world, view, mapping, jitter)
            });
            let Some(bounds) = bounds else {
                self.views.remove(&view.id);
                continue;
            };
            let waterline =
                self.columns
                    .probe(world, view, bounds.origin, bounds.forward, visibility);
            let air_aerial_enabled = settings.aerial_perspective.enabled
                && waterline.state != SubmersionState3d::FullySubmerged;
            match waterline.state {
                SubmersionState3d::FullySubmerged => {
                    settings.aerial_perspective.enabled = false;
                    settings.near_plane = bounds.near.max(0.01);
                }
                SubmersionState3d::Straddling => {
                    // Water-2A (P1-1): Keep air-side aerial perspective enabled during Straddling!
                    settings.near_plane = bounds.near.max(0.01);
                }
                SubmersionState3d::Dry => {
                    settings.near_plane = settings.near_plane.max(bounds.near);
                }
            }
            settings.max_distance = settings.max_distance.min(bounds.far);
            if settings.near_plane >= settings.max_distance {
                self.views.remove(&view.id);
                continue;
            }
            self.volume_candidates.clear();
            self.volume_candidates
                .extend(self.surfaces.surfaces.iter().filter_map(|surface| {
                    let mask = world
                        .get::<RenderLayers>(surface.entity)
                        .copied()
                        .unwrap_or_default();
                    if !visibility.sees(surface.entity, mask) {
                        return None;
                    }
                    bounds.volume(surface, settings)
                }));
            let submitted = self.volume_candidates.len();
            let cmp = |a: &Candidate, b: &Candidate| {
                a.nearest
                    .total_cmp(&b.nearest)
                    .then_with(|| a.entity.cmp(&b.entity))
            };
            if submitted > MAX_FOG_VOLUMES {
                self.volume_candidates
                    .select_nth_unstable_by(MAX_FOG_VOLUMES, cmp);
                self.volume_candidates.truncate(MAX_FOG_VOLUMES);
            }
            self.volume_candidates.sort_unstable_by(cmp);
            let applied = self.volume_candidates.len();
            let stats = WorldBudgetCount3d::new(submitted, applied);
            self.volume_stats.record(submitted, applied);
            let has_global_fog = settings.base_density > 0.0
                && (settings.extinction_scale > 0.0
                    || settings.emissive_color.to_vec3().max_element() > 0.0);
            let has_local_fog = self.volume_candidates.iter().any(|candidate| {
                let volume = &candidate.volume;
                volume.albedo_density[3] > 0.0
                    && (settings.extinction_scale > 0.0
                        || volume.emissive_edge[..3]
                            .iter()
                            .any(|channel| *channel > 0.0))
            });
            if !waterline.state.is_wet()
                && !has_global_fog
                && !has_local_fog
                && !settings.aerial_perspective.enabled
            {
                self.views.remove(&view.id);
                continue;
            }
            if settings.aerial_perspective.enabled
                && !self.warned_overlap
                && world
                    .get::<nara_render_3d::Fog3d>(view.camera_entity)
                    .is_some()
            {
                self.warned_overlap = true;
                nara_app::diagnostics::emit_diagnostic_to_tracing(&nara_core::Diagnostic {
                    severity: nara_core::DiagnosticSeverity::Warning,
                    code: Some("aerial_fog_overlap".into()),
                    message: format!(
                        "Camera {:?} combines Fog3d with VolumetricFog3d aerial perspective. Both attenuate distant geometry.",
                        view.camera_entity
                    ),
                    location: None,
                });
            }
            let captured = self.views.entry(view.id).or_insert_with(|| FogView {
                medium: AtmosphereLut::default(),
                waterline: WaterlineProfile3d::default(),
                air_aerial_enabled: false,
                sky: None,
                environment_intensity: 1.0,
                has_image_skybox: false,
                volumes: Vec::new(),
                noise_revision: None,
                elapsed: 0.0,
                layers,
                settings,
                stats,
            });
            captured.sky = nara_render_3d::atmospheric_sky_for_view(world, view.camera_entity)
                .map(|(_, sky)| (&sky).into());
            captured.environment_intensity =
                nara_render_data_3d::atmosphere3d::environment_intensity(
                    world
                        .get::<nara_render_3d::EnvironmentSettings3d>(view.camera_entity)
                        .copied()
                        .unwrap_or_default(),
                );
            captured.has_image_skybox = captured.sky.is_none()
                && (world
                    .get::<nara_render_3d::EnvironmentMap>(view.camera_entity)
                    .is_some()
                    || world
                        .get::<nara_render_3d::Skybox>(view.camera_entity)
                        .is_some_and(|skybox| skybox.image.is_some()));
            captured.settings = settings;
            captured.layers = layers;
            captured.stats = stats;
            captured.volumes.clear();
            captured.volumes.append(&mut self.volume_candidates);
            captured.noise_revision = noise_revision(&captured.volumes);
            captured.waterline = waterline;
            captured.air_aerial_enabled = air_aerial_enabled;
            captured.medium = medium(settings, captured.range(), &waterline);
            captured.elapsed = elapsed;
        }
    }
}

struct ViewBounds {
    origin: Vec3,
    forward: Vec3,
    clip: Frustum,
    near: f32,
    far: f32,
}

impl ViewBounds {
    fn new(
        world: &World,
        view: &ExtractedView,
        mapping: ViewMapping3d,
        jitter: Option<TemporalJitter3d>,
    ) -> Option<Self> {
        let world_clip = mapping.world_to_clip_matrix();
        let eye = mapping.clip_to_world_matrix().z_axis;
        let origin = mapping.camera_world_position().or_else(|| {
            if eye.w != 0.0 {
                Some(eye.truncate() / eye.w)
            } else {
                world
                    .get::<GlobalTransform>(view.camera_entity)
                    .map(|global| {
                        world
                            .get_resource::<nara_render_data::CameraPresentationPoses>()
                            .map_or_else(
                                || global.affine(),
                                |poses| poses.resolve(view.camera_entity, global),
                            )
                            .translation
                            .into()
                    })
                    .or_else(|| mapping.ray(Vec2::ZERO).map(|ray| ray.origin()))
            }
        })?;
        let clip = mapping.relative_world_to_clip_matrix().unwrap_or_else(|| {
            let mut clip = world_clip;
            clip.w_axis = (world_clip.as_dmat4() * origin.as_dvec3().extend(1.0)).as_vec4();
            if eye.w != 0.0 {
                clip.w_axis.x = 0.0;
                clip.w_axis.y = 0.0;
                clip.w_axis.w = 0.0;
            }
            clip
        });
        // An oblique near plane describes visibility, not the camera basis.
        let forward = mapping
            .world_to_view_normal_matrix()
            .map(|basis| -basis.transpose().z_axis)
            .or_else(|| mapping.ray(Vec2::ZERO).map(|ray| ray.direction()))?
            .try_normalize()?;
        let range = world
            .get::<crate::gpu::CameraDepthRange>(view.camera_entity)
            .copied()
            .unwrap_or_else(|| crate::gpu::CameraDepthRange::along(clip, forward));
        // Allow the extreme Halton offsets while culling from the stable view projection.
        let scale = jitter.map_or(0.0, |jitter| jitter.finite_scale().abs());
        let padded = Mat4::from_scale(Vec3::new(
            (1.0 + scale / view.viewport.physical_width as f32).recip(),
            (1.0 + scale / view.viewport.physical_height as f32).recip(),
            1.0,
        )) * clip;
        Some(Self {
            origin,
            forward,
            clip: Frustum::from_clip_matrix(padded)?,
            near: range.near,
            far: range.far,
        })
    }

    fn volume(
        &self,
        surface: &Surface<FogVolume3d>,
        settings: VolumetricFog3d,
    ) -> Option<Candidate> {
        let volume = surface.component.sanitized();
        if volume.half_extents.min_element() == 0.0
            || (volume.density == 0.0 && volume.blend_mode != FogVolumeBlend3d::Override)
        {
            return None;
        }
        let offset = surface.world_from_local.translation.as_dvec3() - self.origin.as_dvec3();
        let mut relative_from_local = surface.world_from_local;
        relative_from_local.translation = offset.as_vec3().into();
        let bounds = Aabb3d::new(-volume.half_extents, volume.half_extents)?
            .transformed(relative_from_local)?;
        let center = bounds.center();
        let half = bounds.half_extents();
        let depth = center.dot(self.forward);
        let radius = half.dot(self.forward.abs());
        if depth - radius > settings.max_distance
            || depth + radius < settings.near_plane
            || !self.clip.intersects_aabb(bounds)
        {
            return None;
        }

        let unit_from_local = Affine3A::from_scale(volume.half_extents.recip());
        let mut local_from_relative = surface.local_from_world;
        local_from_relative.translation = (-surface.local_from_world.matrix3.as_dmat3() * offset)
            .as_vec3()
            .into();
        let relative_to_unit = Mat4::from(unit_from_local * local_from_relative);
        if !relative_to_unit.is_finite() {
            return None;
        }
        let nearest = (center.abs() - half).max(Vec3::ZERO).as_dvec3();
        Some(Candidate {
            nearest: nearest.length_squared(),
            entity: surface.entity,
            bounds,
            noise: volume.noise,
            volume: GpuFogVolume {
                relative_to_unit: relative_to_unit.to_cols_array_2d(),
                albedo_density: volume.albedo.to_vec3().extend(volume.density).to_array(),
                emissive_edge: volume
                    .emissive
                    .to_vec3()
                    .extend(volume.edge_falloff)
                    .to_array(),
                shape_blend_phase: [
                    volume.shape as u32 as f32,
                    volume.blend_mode as u32 as f32,
                    volume.anisotropy_override.unwrap_or(settings.anisotropy),
                    0.0,
                ],
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_render_core::{Extent2d, ViewportRect};
    use nara_render_data::CameraProjection;

    #[test]
    fn diagnostic_cameras_skip_fog_and_godrays_without_affecting_other_views() {
        use nara_render_3d::{DirectionalLight, RenderFeature3d};
        use nara_render_data_3d::RenderDebugView3d;

        let mut world = World::new();
        world.spawn(VolumetricFog3d::default());
        world.spawn(DirectionalLight {
            shadows_enabled: true,
            intensity: 1.,
            ..Default::default()
        });
        let cameras = [(); 2].map(|_| world.spawn(crate::VolumetricGodrays3d::default()).id());
        let mapping = CameraProjection::default()
            .view_mapping(Mat4::IDENTITY, ViewportRect::new(0, 0, 32, 32).unwrap())
            .unwrap();
        let frame = crate::gpu::test_frame(&world, cameras.map(|camera| (camera, mapping)));
        let mut fog = crate::VolumetricFogFeature3d::default();
        let mut rays = crate::VolumetricGodraysFeature3d::default();
        for mode in [
            RenderDebugView3d::None,
            RenderDebugView3d::ShadowCascades,
            RenderDebugView3d::ClusterDensity,
            RenderDebugView3d::LodLevel,
            RenderDebugView3d::None,
        ] {
            world.entity_mut(cameras[0]).insert(mode);
            for feature in [&mut fog as &mut dyn RenderFeature3d, &mut rays] {
                feature.inspect_demand(&world, &[&frame]);
                assert_eq!(
                    feature.is_active_for_view(&frame.views()[0]),
                    mode == RenderDebugView3d::None,
                    "{} {mode:?}",
                    feature.name()
                );
                assert!(feature.is_active_for_view(&frame.views()[1]));
            }
        }
    }

    #[test]
    fn oblique_reflections_use_the_camera_axis_for_volume_depth() {
        let mut world = World::new();
        let camera = world.spawn_empty().id();
        let extent = Extent2d::new(128, 128).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let rig =
            crate::WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent)
                .unwrap();
        let pose = Mat4::from_rotation_translation(
            nara_core::Quat::from_rotation_x(-0.5_f32.atan()),
            Vec3::new(0., 3., 6.),
        );
        for projection in [
            CameraProjection::Perspective {
                fov_y: 0.7,
                near: 0.1,
                far: None,
            },
            CameraProjection::Orthographic {
                zoom: 1.,
                height: 6.,
                near: 0.1,
                far: 100.,
            },
        ] {
            let main = crate::gpu::test_frame(
                &world,
                [(camera, projection.view_mapping(pose, viewport).unwrap())],
            );
            let reflected = rig
                .prepare_reflection_view(
                    &mut world,
                    &main.views()[0],
                    nara_render_core::RenderFrameSourceGeneration::try_acquire().unwrap(),
                    0,
                )
                .unwrap();
            let view = &reflected.view;
            let mapping = view.mapping_3d().unwrap();
            let bounds = ViewBounds::new(&world, view, mapping, None).unwrap();
            let forward = -reflected.world_from_camera.z_axis.truncate();
            assert!(bounds.forward.abs_diff_eq(forward, 1e-5));
            assert!((bounds.near - 0.1).abs() < 1e-4);
            match projection {
                CameraProjection::Orthographic { .. } => assert!((bounds.far - 100.).abs() < 1e-3),
                _ => assert_eq!(bounds.far, f32::INFINITY),
            }
            let point = reflected.world_from_camera.w_axis.truncate() + forward * 20.;
            assert!(((point - bounds.origin).dot(bounds.forward) - 20.).abs() < 1e-4);
            let local = world
                .spawn((
                    FogVolume3d {
                        density: 0.3,
                        ..Default::default()
                    },
                    GlobalTransform::from(nara_scene::spatial::Transform::from_translation(point)),
                    InheritedVisibility::VISIBLE,
                ))
                .id();
            let frame = crate::gpu::test_frame(&world, [(view.camera_entity, mapping)]);
            let mut extraction = FogExtraction::default();
            extraction.capture(&world, &[&frame]);
            assert_eq!(
                extraction.views[&frame.views()[0].id].volumes[0].entity,
                local
            );
            world.despawn(local);
        }
    }
    #[test]
    fn underwater_demand_tracks_visible_water_and_excludes_virtual_eyes() {
        let mut world = World::new();
        let camera = world.spawn_empty().id();
        let mirror = world.spawn(crate::PlanarReflectionGuard).id();
        let water = crate::Water3d {
            wave_amplitude: 0.,
            absorption: Vec3::new(0.8, 0.3, 0.14),
            ..Default::default()
        };
        let entity = world
            .spawn((
                water,
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
            ))
            .id();
        let mapping = |x, y| {
            CameraProjection::default()
                .view_mapping(
                    Mat4::from_translation(Vec3::new(x, y, 0.)),
                    ViewportRect::new(0, 0, 32, 32).unwrap(),
                )
                .unwrap()
        };
        world.spawn(VolumetricFog3d {
            near_plane: 5.,
            base_density: 0.,
            ..Default::default()
        });
        let below = mapping(0., -2.);
        let frame = crate::gpu::test_frame(&world, [(camera, below), (mirror, below)]);
        let mut extraction = FogExtraction::default();
        extraction.capture(&world, &[&frame]);
        assert_eq!(extraction.views.len(), 1);
        let medium = extraction.views[&frame.views()[0].id].medium;
        assert_eq!(medium.water[3], 2.);
        assert!((0.01..1.).contains(&medium.range[0]));
        assert_eq!(medium.extinction, [0.8, 0.3, 0.14, 0.]);
        let downward = (-2.0 * water.absorption.x).exp();
        let tint = water.deep_color.r + (water.shallow_color.r - water.deep_color.r) * downward;
        assert!((medium.water[0] - tint * downward).abs() < 1e-6);
        let pocket = world
            .spawn((
                crate::WaterExclusion3d {
                    render_layers: RenderLayers::layer(2),
                    ..Default::default()
                },
                GlobalTransform::from(nara_scene::spatial::Transform::from_xyz(0., -2., 0.)),
                InheritedVisibility::VISIBLE,
                nara_scene::spatial::Visibility::Visible,
            ))
            .id();
        extraction.capture(&world, &[&frame]);
        assert_eq!(extraction.views.len(), 1);
        world
            .get_mut::<crate::WaterExclusion3d>(pocket)
            .unwrap()
            .render_layers = RenderLayers::ALL;
        extraction.capture(&world, &[&frame]);
        assert!(extraction.views.is_empty());
        // An exempt exclusion uses absolute coordinates after a world rebase.
        world.insert_resource(WorldOriginOffset3d {
            accumulated_offset: [1000., 0., 0.],
            ..Default::default()
        });
        world
            .entity_mut(pocket)
            .insert(nara_scene::spatial::OriginExempt);
        extraction.capture(&world, &[&frame]);
        assert_eq!(extraction.views.len(), 1);
        world.entity_mut(pocket).insert(GlobalTransform::from(
            nara_scene::spatial::Transform::from_xyz(1000., -2., 0.),
        ));
        extraction.capture(&world, &[&frame]);
        assert!(extraction.views.is_empty());
        world.despawn(pocket);
        for dry in [mapping(0., 1.), mapping(100., -2.)] {
            let frame = crate::gpu::test_frame(&world, [(camera, dry)]);
            extraction.capture(&world, &[&frame]);
            assert!(extraction.views.is_empty());
        }
        world
            .get_mut::<crate::Water3d>(entity)
            .unwrap()
            .render_layers = RenderLayers::NONE;
        extraction.capture(&world, &[&frame]);
        assert!(extraction.views.is_empty());
    }

    #[test]
    fn hydrology_only_river_activates_medium_inside_the_channel() {
        let mut world = World::new();
        let camera = world.spawn_empty().id();
        let river = crate::WaterPreset3d::MountainRiver.river([Vec3::NEG_Z * 5., Vec3::Z * 5.]);
        let mut field = crate::HydrologyField3d::default();
        field.rebuild([&river], [], Default::default());
        world.insert_resource(field);
        let mapping = CameraProjection::default()
            .view_mapping(
                Mat4::from_translation(-Vec3::Y * 0.2),
                ViewportRect::new(0, 0, 32, 32).unwrap(),
            )
            .unwrap();
        let frame = crate::gpu::test_frame(&world, [(camera, mapping)]);
        let mut extraction = FogExtraction::default();
        extraction.capture(&world, &[&frame]);
        let medium = extraction.views[&frame.views()[0].id].medium;
        assert!((medium.water[3] - 0.2).abs() < 1e-4);
        assert_eq!(
            medium.extinction,
            crate::WaterPreset3d::MountainRiver
                .water()
                .absorption
                .extend(0.)
                .to_array()
        );
    }

    #[test]
    fn river_bed_layers_and_live_exclusions_bound_submersion() {
        let mut world = World::new();
        let camera = world.spawn(RenderLayers::layer(2)).id();
        let river = |layer, height| {
            let mut river =
                crate::WaterPreset3d::MountainRiver.river([Vec3::NEG_Z * 5., Vec3::Z * 5.]);
            river.render_layers = RenderLayers::layer(layer);
            for point in &mut river.points {
                point.position.y = height;
                point.bed_depth = 1.;
            }
            river
        };
        let mut extraction = FogExtraction::default();
        assert!(!extraction.has_demand(&world));
        let hidden = world.spawn(river(1, 0.3)).id();
        let visible = world.spawn(river(2, 0.)).id();
        assert!(extraction.has_demand(&world));
        let frame = |world: &World, height| {
            crate::gpu::test_frame(
                world,
                [(
                    camera,
                    CameraProjection::default()
                        .view_mapping(
                            Mat4::from_translation(Vec3::Y * height),
                            ViewportRect::new(0, 0, 32, 32).unwrap(),
                        )
                        .unwrap(),
                )],
            )
        };
        extraction.capture(&world, &[&frame(&world, -2.)]);
        assert!(extraction.views.is_empty());
        let wet = frame(&world, -0.5);
        extraction.capture(&world, &[&wet]);
        assert!((extraction.views[&wet.views()[0].id].medium.water[3] - 0.5).abs() < 1e-5);
        let pocket = world
            .spawn((
                crate::WaterExclusion3d {
                    render_layers: RenderLayers::layer(2),
                    ..Default::default()
                },
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
                nara_scene::spatial::Visibility::Visible,
            ))
            .id();
        extraction.capture(&world, &[&wet]);
        assert!(extraction.views.is_empty());
        world.despawn(visible);
        world.despawn(hidden);
        assert!(!extraction.has_demand(&world));

        let mut field = crate::HydrologyField3d::default();
        field.rebuild([&river(1, 0.3), &river(2, 0.)], [], Default::default());
        world.insert_resource(field);
        extraction.capture(&world, &[&wet]);
        assert!(extraction.views.is_empty());
        world.despawn(pocket);
        extraction.capture(&world, &[&wet]);
        assert!((extraction.views[&wet.views()[0].id].medium.water[3] - 0.5).abs() < 1e-5);
    }

    #[test]
    fn aerial_only_demand_resolves_camera_sky_and_warns_once() {
        let mut world = World::new();
        let sky = nara_render_3d::AtmosphericSky3d::CLEAR;
        let camera = world.spawn((sky, nara_render_3d::Fog3d::default())).id();
        let mapping = CameraProjection::default()
            .view_mapping(Mat4::IDENTITY, ViewportRect::new(0, 0, 32, 32).unwrap())
            .unwrap();
        let frame = crate::gpu::test_frame(&world, [(camera, mapping)]);
        let mut fog = VolumetricFog3d {
            base_density: 0.,
            extinction_scale: 0.,
            ..Default::default()
        };
        fog.aerial_perspective.enabled = true;
        let entity = world.spawn(fog).id();
        let mut extraction = FogExtraction::default();
        assert!(extraction.has_demand(&world));
        extraction.capture(&world, &[&frame]);
        assert!(extraction.warned_overlap);
        let lut = extraction.views[&frame.views()[0].id].medium;
        assert_eq!(lut.range[1], 160.);
        assert_eq!(
            lut.extinction[..3],
            fog.aerial_perspective
                .rayleigh_extinction_per_meter
                .to_vec3()
                .to_array()
        );
        assert!(lut.extinction[2] > lut.extinction[0]);
        assert!(extraction.views[&frame.views()[0].id].sky.is_some());
        world
            .entity_mut(camera)
            .remove::<nara_render_3d::AtmosphericSky3d>()
            .insert(nara_render_3d::Skybox::default());
        extraction.capture(&world, &[&frame]);
        assert!(extraction.views[&frame.views()[0].id].sky.is_none());
        world
            .get_mut::<VolumetricFog3d>(entity)
            .unwrap()
            .aerial_perspective
            .enabled = false;
        extraction.capture(&world, &[&frame]);
        assert!(!extraction.has_demand(&world));
        assert!(extraction.views.is_empty());
    }

    #[test]
    fn fog_demand_uses_presented_pose() {
        let mut world = World::new();
        let local = world
            .spawn((
                FogVolume3d {
                    density: 0.3,
                    ..Default::default()
                },
                GlobalTransform::from_affine(nara_core::Affine3A::from_scale(Vec3::ZERO)),
                InheritedVisibility::VISIBLE,
            ))
            .id();
        let mut poses = nara_render_data::CameraPresentationPoses::default();
        poses.insert_pose(local, nara_core::Affine3A::IDENTITY);
        world.insert_resource(poses);
        assert!(FogExtraction::default().has_demand(&world));
    }

    #[test]
    fn excluded_local_and_global_media_never_enter_selection() {
        use nara_render_data_3d::CameraEntityExclusions3d;
        let mut world = World::new();
        let global = world
            .spawn(VolumetricFog3d {
                enabled: true,
                base_density: 0.1,
                ..Default::default()
            })
            .id();
        let local = world
            .spawn((
                FogVolume3d {
                    density: 0.3,
                    ..Default::default()
                },
                GlobalTransform::from(nara_scene::spatial::Transform::from_xyz(0.0, 0.0, -5.0)),
                InheritedVisibility::VISIBLE,
            ))
            .id();
        let camera = world.spawn_empty().id();
        let mapping = CameraProjection::default()
            .view_mapping(Mat4::IDENTITY, ViewportRect::new(0, 0, 32, 32).unwrap())
            .unwrap();
        let frame = crate::gpu::test_frame(&world, [(camera, mapping)]);
        let mut extraction = FogExtraction::default();
        for (excluded, density, count) in [
            (vec![global], 0.0, 1),
            (vec![local], 0.1, 0),
            (vec![global, local], 0.0, 0),
        ] {
            world
                .entity_mut(camera)
                .insert(CameraEntityExclusions3d(excluded.into_iter().collect()));
            extraction.capture(&world, &[&frame]);
            assert_eq!(extraction.views.is_empty(), density == 0.0 && count == 0);
            if let Some(view) = extraction.views.get(&frame.views()[0].id) {
                assert_eq!(view.settings.base_density, density);
                assert_eq!(view.volumes.len(), count);
            }
        }
    }

    #[test]
    fn unlayered_global_fog_reaches_other_layers_but_respects_exclusions() {
        use nara_render_data_3d::CameraEntityExclusions3d;
        let mut world = World::new();
        let camera = world.spawn_empty().id();
        let fog = world.spawn(VolumetricFog3d::default()).id();
        let mapping = CameraProjection::default()
            .view_mapping(Mat4::IDENTITY, ViewportRect::new(0, 0, 32, 32).unwrap())
            .unwrap();
        let mut extraction = FogExtraction::default();
        let mut capture = |world: &World| {
            let frame = crate::gpu::test_frame(world, [(camera, mapping)]);
            extraction.capture(world, &[&frame]);
            !extraction.views.is_empty()
        };
        world.entity_mut(camera).insert(RenderLayers::layer(1));
        assert!(capture(&world));
        world.entity_mut(fog).insert(RenderLayers::DEFAULT);
        assert!(!capture(&world));
        world.entity_mut(fog).remove::<RenderLayers>();
        world
            .entity_mut(camera)
            .insert(CameraEntityExclusions3d([fog].into_iter().collect()));
        assert!(!capture(&world));
    }

    #[test]
    fn history_tracks_discrete_noise_changes_only() {
        let mut volumes = [Candidate {
            nearest: 0.0,
            entity: Entity::PLACEHOLDER,
            bounds: Aabb3d::new(-Vec3::ONE, Vec3::ONE).unwrap(),
            volume: GpuFogVolume::zeroed(),
            noise: None,
        }];
        assert_eq!(noise_revision(&volumes), None);
        volumes[0].noise = Some(FogVolumeNoise3d::default());
        let initial = noise_revision(&volumes).unwrap();
        let noise = volumes[0].noise.as_mut().unwrap();
        noise.strength = 0.1;
        noise.velocity = Vec3::Y;
        noise.offset = Vec3::splat(0.25);
        assert_eq!(noise_revision(&volumes), Some(initial));
        volumes[0].noise.as_mut().unwrap().channel = nara_render_data_3d::FogNoiseChannel3d::Alpha;
        let alpha = noise_revision(&volumes).unwrap();
        assert_ne!(initial, alpha);
        volumes[0].noise.as_mut().unwrap().space = FogNoiseSpace3d::LocalAnchored;
        assert_ne!(noise_revision(&volumes), Some(alpha));
    }

    #[test]
    fn xyz_noise_phase_preserves_submetre_detail_across_rebases() {
        let mut n = FogVolumeNoise3d {
            scale: Vec3::new(0.7, -0.33, 1.25),
            velocity: Vec3::new(0.1, 0.3, -0.25),
            ..Default::default()
        };
        let elapsed = 123456.75;
        let origin = [50000.123456, -50000.765432, 50000.000012];
        let packed = GpuNoise::pack(Some(n), origin, elapsed);
        for (i, value) in origin.into_iter().enumerate() {
            let expected = ((value - elapsed * f64::from(n.velocity[i])) * f64::from(n.scale[i]))
                .rem_euclid(1.0);
            assert_eq!(packed.phase_contrast[i], expected as f32);
        }
        n.space = FogNoiseSpace3d::LocalAnchored;
        assert_eq!(
            GpuNoise::pack(Some(n), origin, elapsed).phase_contrast,
            GpuNoise::pack(Some(n), [0.0; 3], elapsed).phase_contrast
        );
    }

    #[test]
    fn fog_volume_overflow_tracks_submitted_and_dropped_and_keeps_nearest() {
        let mut world = World::new();
        let camera = world.spawn_empty().id();
        let viewport = ViewportRect::from_extent(Extent2d::new(64, 64).unwrap()).unwrap();
        let mapping = CameraProjection::Perspective {
            fov_y: std::f32::consts::FRAC_PI_3,
            near: 0.1,
            far: Some(400.0),
        }
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap();
        let frame = crate::gpu::test_frame(&world, [(camera, mapping)]);
        let total = MAX_FOG_VOLUMES + 7;
        for i in 0..total {
            // Place volumes farther first so nearest volumes have the highest entity indices.
            let z = -(10.0 + (total - i) as f32 * 2.0);
            world.spawn((
                FogVolume3d {
                    half_extents: Vec3::splat(1.0),
                    density: 0.25,
                    ..Default::default()
                },
                GlobalTransform::from(nara_scene::spatial::Transform::from_xyz(0.0, 0.0, z)),
                InheritedVisibility::VISIBLE,
            ));
        }
        let mut extraction = FogExtraction::default();
        extraction.capture(&world, &[&frame]);
        assert_eq!(
            extraction.volume_stats,
            WorldBudgetCount3d::new(total, MAX_FOG_VOLUMES)
        );
        assert_eq!(extraction.volume_stats.dropped(), 7);
        let view = &extraction.views[&frame.views()[0].id];
        assert_eq!(view.volumes.len(), MAX_FOG_VOLUMES);
        assert_eq!(view.stats, WorldBudgetCount3d::new(total, MAX_FOG_VOLUMES));
    }
}
