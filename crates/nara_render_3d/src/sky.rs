use crate::{AmbientLight, Camera3d, DirectionalLight, EnvironmentSettings3d, Fog3d};
use nara_app::VirtualTime;
use nara_core::Vec3;
use nara_ecs::{
    ChildOf, Component, DetectChanges, DetectChangesMut, Entity, Has, Or, Query, Res, With,
};
pub(crate) use nara_render_data::atmosphere3d::{
    AtmosphereParams, DEFAULT_IBL_SUN_ANGLE, DayNightClock, environment_intensity,
    scale_atmosphere_radiance, unit,
};
pub use nara_render_data::atmosphere3d::{AtmosphericSky3d, DayNightCycle3d, DayNightSample};
use nara_scene::spatial::{
    GlobalTransform3d, InheritedVisibility, SpatialPropagation3d, Transform3d, propagate_spatial_3d,
};
/// Marks a directional light driven by the sun's ground-level illumination.
#[derive(Clone, Copy, Debug, Default, Component)]
#[require(DirectionalLight)]
pub struct DayNightSunLight;

/// Marks a directional light driven by the moon's ground-level illumination.
#[derive(Clone, Copy, Debug, Default, Component)]
#[require(DirectionalLight)]
pub struct DayNightMoonLight;

type CycleCamera<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static DayNightCycle3d,
        &'static Camera3d,
        &'static InheritedVisibility,
        Option<&'static mut AtmosphericSky3d>,
        Option<&'static mut Fog3d>,
        Option<&'static EnvironmentSettings3d>,
    ),
>;

type CelestialLights<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut DirectionalLight,
        &'static mut Transform3d,
        Option<&'static ChildOf>,
        Has<DayNightSunLight>,
    ),
    Or<(With<DayNightSunLight>, With<DayNightMoonLight>)>,
>;

pub(crate) fn advance_day_night(
    time: Res<VirtualTime>,
    mut clocks: Query<(&mut DayNightCycle3d, &mut DayNightClock), With<Camera3d>>,
) {
    for (mut cycle, mut clock) in &mut clocks {
        let (next, published_hours) =
            clock.step(&cycle, time.delta.as_secs_f64(), cycle.is_added());
        clock.set_if_neq(next);
        if cycle.time_of_day_hours != published_hours {
            cycle.time_of_day_hours = published_hours;
        }
    }
}

pub(crate) fn update_day_night(
    mut cameras: CycleCamera,
    mut lights: CelestialLights,
    mut ambient: Query<&mut AmbientLight>,
    transforms: Query<&GlobalTransform3d>,
) {
    let mut scene_cycle = None;
    for (entity, cycle, camera, visibility, sky, fog, environment) in &mut cameras {
        let mut snapshot = sky.as_deref().copied().unwrap_or(AtmosphericSky3d::CLEAR);
        cycle.apply_to_sky(&mut snapshot);
        if let Some(mut sky) = sky {
            sky.set_if_neq(snapshot);
        }
        let atmosphere = AtmosphereParams::from(&snapshot);
        let scale = environment_intensity(environment.copied().unwrap_or_default());
        let sample = atmosphere.day_night_sample(scale);
        if cycle.drive_fog
            && let Some(mut fog) = fog
        {
            let updated = Fog3d {
                color: sample.horizon_fog_color,
                ..*fog
            };
            fog.set_if_neq(updated);
        }
        if camera.enabled
            && visibility.get()
            && scene_cycle.is_none_or(|(key, _, _)| entity.index() < key)
        {
            scene_cycle = Some((entity.index(), sample, cycle.drive_ambient));
        }
    }
    let Some((_, sample, drive_ambient)) = scene_cycle else {
        return;
    };
    if drive_ambient {
        for mut light in &mut ambient {
            light.set_if_neq(AmbientLight {
                color: sample.ambient_color,
                intensity: sample.ambient_intensity,
            });
        }
    }
    for (mut light, mut transform, parent, sun) in &mut lights {
        let (direction, color, intensity) = if sun {
            (sample.sun_direction, sample.sun_color, sample.sun_intensity)
        } else {
            (
                sample.moon_direction,
                sample.moon_color,
                sample.moon_intensity,
            )
        };
        let updated = DirectionalLight {
            color,
            intensity,
            ..*light
        };
        light.set_if_neq(updated);
        let inverse_parent = parent
            .and_then(|parent| transforms.get(parent.parent()).ok())
            .map(|pose| pose.affine().inverse())
            .filter(|inverse| inverse.is_finite());
        let (position, toward_origin) = inverse_parent.map_or((direction, -direction), |inverse| {
            (
                inverse.transform_point3(direction),
                inverse.transform_vector3(-direction),
            )
        });
        let up = if unit(toward_origin, Vec3::Y).y.abs() > 0.999 {
            Vec3::Z
        } else {
            Vec3::Y
        };
        if let Some(pose) = Transform3d::looking_to(position, toward_origin, up) {
            transform.set_if_neq(pose);
        }
    }
}

// This second spatial pass publishes the local celestial light edits before view extraction.
pub(crate) fn propagate_celestial_lights(spatial: SpatialPropagation3d) {
    propagate_spatial_3d(spatial);
}
