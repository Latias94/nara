use std::f32::consts::PI;

use nara_core::Affine3A;
use nara_ecs::{
    Component, DetectChangesMut, Disabled, Entity, Has, Local, Query, Res, SystemParam,
    SystemResult, World,
    bevy_ecs::{entity::EntityHashMap, lifecycle::RemovedComponents, query::Allow},
};
use nara_render_data::{Camera, CameraProjection};
#[cfg(feature = "3d")]
use nara_render_data_3d::DepthOfFieldSettings;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

use crate::{CameraBrain, CameraLens, CameraPresentationPoses};

const MIN_FOCAL_LENGTH_MM: f32 = 1.0;
const MAX_FOCAL_LENGTH_MM: f32 = 1000.0;

impl CameraLens {
    /// Constructs a lens for a vertical field of view in radians and a sensor height in
    /// millimeters. The focal length is clamped to the supported lens range. Angles outside
    /// `(0, π)` use the default focal length.
    #[must_use]
    pub fn from_fov_y(fov_y: f32, sensor_height_mm: f32) -> Self {
        let mut lens = Self {
            sensor_height_mm,
            ..Self::default()
        }
        .sanitized();
        if 0.0 < fov_y && fov_y < PI {
            lens.focal_length_mm = (0.5 * lens.sensor_height_mm / (0.5 * fov_y).tan())
                .clamp(MIN_FOCAL_LENGTH_MM, MAX_FOCAL_LENGTH_MM);
        }
        lens
    }

    pub(crate) fn sanitized(self) -> Self {
        let defaults = Self::default();
        let finite = |value: f32, default, min, max| {
            if value.is_finite() && value > 0.0 {
                value.clamp(min, max)
            } else {
                default
            }
        };
        let focal_length_mm = finite(
            self.focal_length_mm,
            defaults.focal_length_mm,
            MIN_FOCAL_LENGTH_MM,
            MAX_FOCAL_LENGTH_MM,
        );
        Self {
            focal_length_mm,
            sensor_height_mm: finite(self.sensor_height_mm, defaults.sensor_height_mm, 1.0, 100.0),
            f_stop: finite(self.f_stop, defaults.f_stop, 0.5, 128.0),
            focus_distance: finite(
                self.focus_distance,
                defaults.focus_distance,
                focal_length_mm * 0.001 + 0.001,
                1e8,
            ),
        }
    }

    /// Vertical field of view in radians, derived from the focal length and sensor height.
    pub fn fov_y(self) -> f32 {
        let lens = self.sanitized();
        2.0 * (lens.sensor_height_mm / (2.0 * lens.focal_length_mm)).atan()
    }

    pub(crate) fn mix(self, other: Self, weight: f32) -> Self {
        let (a, b) = (self.sanitized(), other.sanitized());
        let log_lerp = |a: f32, b: f32| (a.ln() + (b.ln() - a.ln()) * weight).exp();
        Self {
            focal_length_mm: log_lerp(a.focal_length_mm, b.focal_length_mm),
            sensor_height_mm: a.sensor_height_mm
                + (b.sensor_height_mm - a.sensor_height_mm) * weight,
            f_stop: log_lerp(a.f_stop, b.f_stop),
            focus_distance: log_lerp(a.focus_distance, b.focus_distance),
        }
        .sanitized()
    }

    pub(crate) fn project(self, projection: CameraProjection) -> CameraProjection {
        match projection {
            CameraProjection::Perspective { near, far, .. } => CameraProjection::Perspective {
                fov_y: self.fov_y(),
                near,
                far,
            },
            projection => projection,
        }
    }

    #[cfg(feature = "3d")]
    fn dof(self, settings: DepthOfFieldSettings) -> DepthOfFieldSettings {
        let lens = self.sanitized();
        DepthOfFieldSettings {
            focus_distance: lens.focus_distance,
            aperture_f_stop: lens.f_stop,
            focal_length_mm: lens.focal_length_mm,
            ..settings
        }
    }
}

/// Uses a live entity to place the focal plane. Missing targets and targets behind the
/// camera use the authored focus distance.
#[derive(Debug, Default, Clone, Copy, Component)]
#[require(CameraLens)]
pub struct LensTrack {
    pub focus_target: Option<Entity>,
}

#[derive(SystemParam)]
pub struct LensTracks<'w, 's> {
    lenses: Query<
        'w,
        's,
        (&'static CameraLens, Option<&'static LensTrack>),
        nara_ecs::Without<crate::TelephotoRig>,
    >,
    poses: Query<'w, 's, &'static GlobalTransform>,
    presentation: Option<Res<'w, CameraPresentationPoses>>,
}

#[cfg(feature = "3d")]
type LensDof<'w> = Option<&'w mut DepthOfFieldSettings>;
#[cfg(not(feature = "3d"))]
type LensDof<'w> = ();

type LensCamera<'w> = (
    Entity,
    &'w Camera,
    &'w GlobalTransform,
    &'w InheritedVisibility,
    Option<&'w CameraBrain>,
    LensDof<'w>,
    Option<&'w nara_render_data::CameraBinding>,
);

type LensProjection<'w> = (
    Entity,
    &'w mut Camera,
    &'w InheritedVisibility,
    Option<&'w CameraLens>,
    Has<Disabled>,
    Option<&'w nara_render_data::CameraBinding>,
    Has<crate::TelephotoRig>,
    &'w nara_render_frame::CameraViewIdentity<Camera>,
);

impl LensTracks<'_, '_> {
    pub(crate) fn authored(&self, entity: Entity) -> Option<CameraLens> {
        self.lenses
            .get(entity)
            .ok()
            .map(|(lens, _)| lens.sanitized())
    }

    pub fn sample_presented(&self, entity: Entity, global: &GlobalTransform) -> Option<CameraLens> {
        let posed = |entity| self.presentation.as_ref()?.get(entity);
        self.sample_endpoint(entity, posed(entity).unwrap_or_else(|| global.affine()))
    }

    pub(crate) fn sample_endpoint(&self, entity: Entity, pose: Affine3A) -> Option<CameraLens> {
        let posed = |entity| self.presentation.as_ref()?.get(entity);
        self.sample_at(entity, pose, |target| {
            posed(target)
                .map(|pose| pose.translation.into())
                .or_else(|| {
                    self.poses
                        .get(target)
                        .ok()
                        .map(GlobalTransform::translation)
                })
        })
    }

    fn sample_at(
        &self,
        entity: Entity,
        pose: Affine3A,
        target_position: impl FnOnce(Entity) -> Option<nara_core::Vec3>,
    ) -> Option<CameraLens> {
        let (&lens, track) = self.lenses.get(entity).ok()?;
        let mut lens = lens.sanitized();
        if let Some(target) = track
            .and_then(|track| track.focus_target)
            .and_then(target_position)
            && pose.is_finite()
            && let determinant = pose.matrix3.determinant()
            && determinant.is_finite()
            && determinant != 0.0
        {
            let inverse = pose.inverse();
            // Subtract before rotating so an exact relative offset is not rounded again by a large
            // world-to-camera translation.
            let delta = target - nara_core::Vec3::from(pose.translation);
            let distance = -inverse.transform_vector3(delta).z;
            if inverse.is_finite() && distance.is_finite() && distance > 0.0 {
                lens.focus_distance = distance.clamp(lens.focal_length_mm * 0.001 + 0.001, 1e8);
            }
        }
        Some(lens)
    }
}

/// Applies lens optics to an active camera and its installed depth-of-field settings.
/// A directed camera's projection is published through the camera shot override.
pub fn sync_lens_to_camera(world: &mut World) -> SystemResult {
    sync_lens_projection(world)?;
    world.run_system_cached(sync_lens_dof)?;
    Ok(())
}

pub(crate) fn sync_lens_projection(world: &mut World) -> SystemResult {
    // Share a single perspective baseline across frame updates, exact steps, and extraction.
    world.run_system_cached(apply_lens_projection)?;
    Ok(())
}

fn apply_lens_projection(
    mut cameras: Query<LensProjection<'static>, Allow<Disabled>>,
    mut baselines: Local<EntityHashMap<(u64, f32)>>,
    mut removed: RemovedComponents<Camera>,
) {
    for entity in removed.read() {
        baselines.remove(&entity);
    }
    for (entity, camera, visibility, lens, disabled, binding, tele, identity) in &mut cameras {
        if baselines
            .get(&entity)
            .is_some_and(|(id, _)| *id != identity.incarnation())
        {
            baselines.remove(&entity);
        }
        if tele || camera.pbr().is_none() {
            baselines.remove(&entity);
            continue;
        }
        let CameraProjection::Perspective { fov_y, near, far } = camera.projection else {
            baselines.remove(&entity);
            continue;
        };
        let fov_y = match lens {
            Some(lens) if camera.is_active(binding, Some(visibility), disabled) => {
                baselines
                    .entry(entity)
                    .or_insert((identity.incarnation(), fov_y));
                lens.fov_y()
            }
            Some(_) => continue,
            None => {
                let Some((_, baseline)) = baselines.remove(&entity) else {
                    continue;
                };
                baseline
            }
        };
        camera
            .map_unchanged(|camera| &mut camera.projection)
            .set_if_neq(CameraProjection::Perspective { fov_y, near, far });
    }
}

/// Resolved optical fields for this extraction, independent of whether DoF is enabled.
#[derive(Default, nara_ecs::Resource)]
pub struct ResolvedCameraLenses(EntityHashMap<CameraLens>);

impl ResolvedCameraLenses {
    pub fn get(&self, camera: Entity) -> Option<CameraLens> {
        self.0.get(&camera).copied()
    }

    /// Payload for the PBR atmosphere pass. The consumer owns the blur budget.
    #[cfg(feature = "3d")]
    pub fn iter_dof(&self) -> impl Iterator<Item = (Entity, DepthOfFieldSettings)> + '_ {
        self.0
            .iter()
            .map(|(&entity, &lens)| (entity, lens.dof(DepthOfFieldSettings::default())))
    }
}

pub(crate) fn sync_lens_dof(
    tracks: LensTracks,
    mut resolved: Option<nara_ecs::ResMut<ResolvedCameraLenses>>,
    #[cfg(feature = "3d")] mut cameras: Query<LensCamera<'static>>,
    #[cfg(not(feature = "3d"))] cameras: Query<LensCamera<'static>>,
    #[cfg(feature = "3d")] mut baselines: Local<EntityHashMap<DepthOfFieldSettings>>,
    #[cfg(feature = "3d")] mut removed: RemovedComponents<DepthOfFieldSettings>,
) {
    #[cfg(feature = "3d")]
    for entity in removed.read() {
        baselines.remove(&entity);
    }
    if let Some(map) = resolved.as_mut() {
        map.0.clear();
    }
    #[cfg(feature = "3d")]
    let cameras_iter = &mut cameras;
    #[cfg(not(feature = "3d"))]
    let cameras_iter = &cameras;
    for (entity, camera, global, visibility, brain, dof, binding) in cameras_iter {
        #[cfg(not(feature = "3d"))]
        let _ = dof;
        if camera.pbr().is_none() || !camera.is_active(binding, Some(visibility), false) {
            continue;
        }
        let lens = brain
            .filter(|brain| brain.active().is_some() || brain.is_directed_blend())
            .and_then(CameraBrain::current_shot)
            .and_then(|shot| shot.lens)
            .or_else(|| tracks.sample_presented(entity, global));
        if let (Some(map), Some(lens)) = (resolved.as_mut(), lens) {
            map.0.insert(entity, lens);
        }
        #[cfg(feature = "3d")]
        if let Some(mut dof) = dof {
            if let Some(lens) = lens {
                baselines.entry(entity).or_insert(*dof);
                let settings = lens.dof(*dof);
                dof.set_if_neq(settings);
            } else if let Some(baseline) = baselines.remove(&entity) {
                dof.set_if_neq(DepthOfFieldSettings {
                    focus_distance: baseline.focus_distance,
                    aperture_f_stop: baseline.aperture_f_stop,
                    focal_length_mm: baseline.focal_length_mm,
                    ..*dof
                });
            }
        }
    }
}
