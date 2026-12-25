use crate::{
    AmbientLight, Camera, DirectionalLight, EnvironmentMap, EnvironmentSettings3d, Fog3d,
    ProceduralSky, Skybox,
};
use nara_app::VirtualTime;
use nara_core::Vec3;
use nara_ecs::{
    ChildOf, DetectChanges, DetectChangesMut, Entity, Has, Or, Query, Res, ResMut, Resource, With,
    Without, World, bevy_ecs::entity::EntityIndex,
};
pub(crate) use nara_render_data_3d::atmosphere3d::{
    AtmosphereParams, DayNightClock, environment_intensity, scale_atmosphere_radiance, unit,
};
pub use nara_render_data_3d::atmosphere3d::{
    AtmosphericSky3d, DayNightCycle3d, DayNightMoonLight, DayNightSample, DayNightSunLight,
};
use nara_scene::components::EnvironmentMapSource;
use nara_scene::spatial::{
    GlobalTransform, InheritedVisibility, SpatialPropagation, Transform, propagate_spatial,
};
#[derive(Default, PartialEq, Resource)]
pub(crate) struct SceneDayNight3d(Option<(Entity, AtmosphericSky3d)>);

struct DrivenEnvironment {
    key: (bool, EntityIndex),
    entity: Entity,
    sky: AtmosphericSky3d,
    sample: DayNightSample,
    drive_ambient: bool,
    drive_camera_fog: bool,
}

pub(crate) fn scene_environment(world: &World) -> Option<Entity> {
    world
        .get_resource::<SceneDayNight3d>()?
        .0
        .map(|(entity, _)| entity)
}

/// Resolves the atmospheric sky used by a view and the entity that owns its render history.
/// An explicit camera background takes precedence. Otherwise, cameras inherit the first
/// visible standalone cycle by entity index. A camera's own cycle can override its solar time.
pub fn atmospheric_sky_for_view(
    world: &World,
    camera: Entity,
) -> Option<(Entity, AtmosphericSky3d)> {
    if let Some(sky) = world.get::<AtmosphericSky3d>(camera) {
        return Some((camera, *sky));
    }
    if world.get::<Skybox>(camera).is_some()
        || world.get::<ProceduralSky>(camera).is_some()
        || world.get::<EnvironmentMap>(camera).is_some()
        || world.get::<EnvironmentMapSource>(camera).is_some()
    {
        return None;
    }
    let scene = world
        .get_resource::<SceneDayNight3d>()
        .and_then(|scene| scene.0);
    if let Some(cycle) = world.get::<DayNightCycle3d>(camera) {
        let mut sky = scene.map_or(AtmosphericSky3d::CLEAR, |(_, sky)| sky);
        cycle.apply_to_sky(&mut sky);
        return Some((camera, sky));
    }
    scene
}

type Cycles<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static DayNightCycle3d,
        Option<&'static Camera>,
        Option<&'static nara_render_data::CameraBinding>,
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
        &'static mut Transform,
        Option<&'static ChildOf>,
        Has<DayNightSunLight>,
    ),
    Or<(With<DayNightSunLight>, With<DayNightMoonLight>)>,
>;

pub(crate) fn advance_day_night(
    time: Res<VirtualTime>,
    mut clocks: Query<(&mut DayNightCycle3d, &mut DayNightClock)>,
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
    mut cycles: Cycles,
    mut lights: CelestialLights,
    mut ambient: Query<&mut AmbientLight>,
    mut camera_fog: Query<
        (
            &Camera,
            Option<&nara_render_data::CameraBinding>,
            &InheritedVisibility,
            &mut Fog3d,
        ),
        Without<DayNightCycle3d>,
    >,
    transforms: Query<&GlobalTransform>,
    mut scene: ResMut<SceneDayNight3d>,
) {
    let mut scene_cycle: Option<DrivenEnvironment> = None;
    for (entity, cycle, camera, binding, visibility, sky, fog, environment) in &mut cycles {
        if camera.is_some_and(|c| c.pbr().is_none()) {
            continue;
        }
        let mut snapshot = sky.as_deref().copied().unwrap_or(AtmosphericSky3d::CLEAR);
        cycle.apply_to_sky(&mut snapshot);
        if let Some(mut sky) = sky {
            sky.set_if_neq(snapshot);
        }
        let atmosphere = AtmosphereParams::from(&snapshot);
        let scale = environment_intensity(environment.copied().unwrap_or_default());
        let sample = atmosphere.day_night_sample(scale);
        let drive_camera_fog = cycle.drive_fog && camera.is_none() && fog.is_none();
        if cycle.drive_fog
            && let Some(mut fog) = fog
        {
            let updated = Fog3d {
                color: sample.horizon_fog_color,
                ..*fog
            };
            fog.set_if_neq(updated);
        }
        let key = (camera.is_some(), entity.index());
        if camera.is_none_or(|camera| camera.is_active(binding, Some(visibility), false))
            && visibility.get()
            && scene_cycle
                .as_ref()
                .is_none_or(|previous| key < previous.key)
        {
            scene_cycle = Some(DrivenEnvironment {
                key,
                entity,
                sky: snapshot,
                sample,
                drive_ambient: cycle.drive_ambient,
                drive_camera_fog,
            });
        }
    }
    scene.set_if_neq(SceneDayNight3d(scene_cycle.as_ref().and_then(
        |environment| (!environment.key.0).then_some((environment.entity, environment.sky)),
    )));
    let Some(DrivenEnvironment {
        sample,
        drive_ambient,
        drive_camera_fog,
        ..
    }) = scene_cycle
    else {
        return;
    };
    if drive_camera_fog {
        for (_, _, _, mut fog) in
            camera_fog
                .iter_mut()
                .filter(|(camera, binding, visibility, _)| {
                    camera.pbr().is_some() && camera.is_active(*binding, Some(visibility), false)
                })
        {
            let updated = Fog3d {
                color: sample.horizon_fog_color,
                ..*fog
            };
            fog.set_if_neq(updated);
        }
    }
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
        if let Some(pose) = Transform::from_looking_to(position, toward_origin, up) {
            transform.set_if_neq(pose);
        }
    }
}

// This second spatial pass publishes the local celestial light edits before view extraction.
pub(crate) fn propagate_celestial_lights(spatial: SpatialPropagation) {
    propagate_spatial(spatial);
}
