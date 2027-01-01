use std::time::Duration;

use nara_app::{App, CoreStage};
use nara_asset::AssetPlugin;
use nara_core::{Color, Quat, Vec3};
use nara_ecs::{ChildOf, Component, IntoScheduleConfigs, Query, With};
use nara_render_3d::{
    AmbientLight, AtmosphericSky3d, Camera, DayNightCycle3d, DayNightMoonLight, DayNightSunLight,
    DirectionalLight, EnvironmentSettings3d, Fog3d, Render3dCorePlugin, Skybox,
    atmospheric_sky_for_view,
};
use nara_render_core::RenderPlugin;
use nara_scene::spatial::{GlobalTransform, SpatialPlugin, SpatialSet, Transform, Visibility};

#[test]
fn solar_path_crosses_east_and_west_at_the_equinox() {
    let cycle = DayNightCycle3d {
        day_of_year: 172.0 - 365.2422 * 0.25,
        ..Default::default()
    };
    let [dawn, noon, sunset, midnight] = [6.0, 12.0, 18.0, 0.0].map(|time_of_day_hours| {
        DayNightCycle3d {
            time_of_day_hours,
            ..cycle
        }
        .evaluate()
    });
    assert!(dawn.sun_direction.abs_diff_eq(Vec3::X, 1e-5));
    assert!(sunset.sun_direction.abs_diff_eq(Vec3::NEG_X, 1e-5));
    assert!((noon.sun_elevation_rad.to_degrees() - 55.0).abs() < 0.001);
    assert!((midnight.sun_elevation_rad.to_degrees() + 55.0).abs() < 0.001);
    assert!(noon.sun_intensity > sunset.sun_intensity);
    assert_eq!(midnight.sun_intensity, 0.0);
    assert_eq!(noon.star_visibility, 0.0);
    assert_eq!(midnight.star_visibility, 1.0);
    assert!(noon.ambient_intensity > midnight.ambient_intensity);
    assert!(sunset.horizon_fog_color.r > sunset.horizon_fog_color.b);
}

#[test]
fn orbit_wraps_and_full_moon_is_opposite_the_sun() {
    let cycle = DayNightCycle3d {
        time_of_day_hours: 0.0,
        lunar_day: 29.53059 * 0.5,
        ..Default::default()
    };
    let full = cycle.evaluate();
    assert_eq!(full.moon_phase, 0.5);
    assert!(full.moon_direction.abs_diff_eq(-full.sun_direction, 1e-5));
    assert!(full.moon_intensity > 0.0);
    for time_of_day_hours in [-24.0, 24.0, 48.0] {
        assert_eq!(
            DayNightCycle3d {
                time_of_day_hours,
                ..cycle
            }
            .evaluate(),
            full
        );
    }
    let new = DayNightCycle3d {
        lunar_day: 29.53059,
        ..cycle
    }
    .evaluate();
    assert_eq!(new.moon_phase, 0.0);
    assert_eq!(new.moon_intensity, 0.0);
    assert!(new.moon_direction.abs_diff_eq(new.sun_direction, 1e-5));
    let quarter = DayNightCycle3d {
        lunar_day: -29.53059 * 0.25,
        ..cycle
    }
    .evaluate();
    assert!((quarter.moon_phase - 0.75).abs() < 1e-6);

    let mut sky = AtmosphericSky3d::noon();
    cycle.apply_to_sky(&mut sky);
    assert!(sky.sun_direction.abs_diff_eq(full.sun_direction, 1e-6));
    assert!(sky.moon_direction.abs_diff_eq(full.moon_direction, 1e-6));
    assert_eq!(sky.moon_phase, full.moon_phase);
}

#[test]
fn intermediate_moon_phase_uses_equatorial_right_ascension() {
    let sample = DayNightCycle3d {
        time_of_day_hours: 9.0,
        axial_tilt_deg: 23.44,
        lunar_day: 29.53059 / 8.0,
        ..Default::default()
    }
    .evaluate();
    assert_eq!(sample.moon_phase, 0.125);
    // Ecliptic longitude 135 degrees, local sidereal angle 45 degrees, latitude 35 degrees.
    let expected = Vec3::new(0.958_738_57, 0.127_535_6, -0.254_076_8);
    assert!(
        sample.moon_direction.abs_diff_eq(expected, 1e-6),
        "{sample:?}"
    );
}

#[test]
fn sidereal_frame_tracks_solar_time_season_and_latitude() {
    use std::f32::consts::{FRAC_PI_2, TAU};

    let mut cycle = DayNightCycle3d {
        time_of_day_hours: 12.0,
        day_of_year: 172.0 - 365.2422 * 0.25,
        latitude_deg: -31.0,
        ..Default::default()
    };
    let mut sky = AtmosphericSky3d::default();
    cycle.apply_to_sky(&mut sky);
    let equinox = sky.sidereal_angle_rad;
    assert!(equinox.min(TAU - equinox) < 1e-6);
    assert_eq!(sky.observer_latitude_rad, (-31.0_f32).to_radians());
    cycle.time_of_day_hours = 18.0;
    cycle.apply_to_sky(&mut sky);
    assert!((sky.sidereal_angle_rad - FRAC_PI_2).abs() < 1e-6);

    cycle.time_of_day_hours = 12.0;
    cycle.day_of_year = 172.0;
    cycle.latitude_deg = 120.0;
    cycle.apply_to_sky(&mut sky);
    assert_eq!(sky.observer_latitude_rad, FRAC_PI_2);
    assert!((sky.sidereal_angle_rad - FRAC_PI_2).abs() < 1e-6);
}

#[test]
fn nonfinite_orbital_and_atmospheric_inputs_have_finite_fallbacks() {
    let cycle = DayNightCycle3d {
        time_of_day_hours: f32::NAN,
        day_length_seconds: f32::NEG_INFINITY,
        latitude_deg: f32::INFINITY,
        axial_tilt_deg: f32::NAN,
        day_of_year: f32::NEG_INFINITY,
        lunar_day: f32::INFINITY,
        ..Default::default()
    };
    assert_eq!(cycle.evaluate(), DayNightCycle3d::default().evaluate());

    let sky = AtmosphericSky3d {
        sun_direction: Vec3::ZERO,
        moon_direction: Vec3::splat(f32::NAN),
        sun_color: Color::rgb(f32::INFINITY, 0.5, f32::NAN),
        moon_phase: f32::NEG_INFINITY,
        rayleigh_scattering: Vec3::splat(f32::INFINITY),
        mie_scattering: f32::NEG_INFINITY,
        mie_anisotropy: f32::NAN,
        ozone_absorption: Vec3::splat(f32::NAN),
        turbidity: f32::MAX,
        exposure: f32::NAN,
        ..Default::default()
    };
    let (horizon, zenith) = sky.sample_horizon_zenith();
    for sample in [horizon, zenith] {
        assert!(sample.is_finite());
        assert!(sample.min_element() >= 0.0);
    }
    let (horizon, zenith) = AtmosphericSky3d::sunset().sample_horizon_zenith();
    assert!(horizon.x > horizon.z, "{horizon}");
    assert!(zenith.is_finite());
}

fn day_night_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        Render3dCorePlugin,
    ))
    .unwrap();
    app
}

#[test]
fn plugin_advances_and_drives_camera_and_lights_before_extraction() {
    let mut app = day_night_app();
    let world = app.world_mut().unwrap();
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            AtmosphericSky3d::noon(),
            Fog3d::default(),
            DayNightCycle3d {
                time_of_day_hours: 23.5,
                day_length_seconds: 6.0,
                ..Default::default()
            },
        ))
        .id();
    let sun = world
        .spawn((DayNightSunLight, DirectionalLight::default()))
        .id();
    let moon = world
        .spawn((DayNightMoonLight, DirectionalLight::default()))
        .id();
    let ambient = world.spawn(AmbientLight::default()).id();

    app.update_with_delta(Duration::from_millis(250)).unwrap();
    let world = app.world();
    let cycle = world.get::<DayNightCycle3d>(camera).unwrap();
    assert_eq!(cycle.time_of_day_hours, 0.5);
    let sample = cycle.evaluate();
    let sky = world.get::<AtmosphericSky3d>(camera).unwrap();
    assert!(sky.sun_direction.abs_diff_eq(sample.sun_direction, 1e-6));
    assert!(sky.moon_direction.abs_diff_eq(sample.moon_direction, 1e-6));
    assert_eq!(
        world.get::<Fog3d>(camera).unwrap().color,
        sample.horizon_fog_color
    );
    assert_eq!(
        world.get::<AmbientLight>(ambient).unwrap().color,
        sample.ambient_color
    );
    for (entity, direction, intensity) in [
        (sun, sample.sun_direction, sample.sun_intensity),
        (moon, sample.moon_direction, sample.moon_intensity),
    ] {
        assert_eq!(
            world.get::<DirectionalLight>(entity).unwrap().intensity,
            intensity
        );
        assert!(
            world
                .get::<Transform>(entity)
                .unwrap()
                .translation
                .abs_diff_eq(direction, 1e-5)
        );
        assert!(
            world
                .get::<GlobalTransform>(entity)
                .unwrap()
                .forward()
                .abs_diff_eq(-direction, 1e-5)
        );
    }

    let world = app.world_mut().unwrap();
    let mut cycle = world.get_mut::<DayNightCycle3d>(camera).unwrap();
    cycle.paused = true;
    cycle.drive_fog = false;
    cycle.drive_ambient = false;
    cycle.time_of_day_hours = 12.0;
    app.update_with_delta(Duration::from_millis(250)).unwrap();
    let world = app.world();
    assert_eq!(
        world
            .get::<DayNightCycle3d>(camera)
            .unwrap()
            .time_of_day_hours,
        12.0
    );
    assert_eq!(
        world.get::<Fog3d>(camera).unwrap().color,
        sample.horizon_fog_color
    );
    assert_eq!(
        world.get::<AmbientLight>(ambient).unwrap().color,
        sample.ambient_color
    );
    assert!(world.get::<DirectionalLight>(sun).unwrap().intensity > 0.0);
}

#[test]
fn standalone_cycle_drives_fog_on_active_cameras() {
    let mut app = day_night_app();
    let world = app.world_mut().unwrap();
    let cycle = DayNightCycle3d {
        time_of_day_hours: 7.0,
        paused: true,
        ..Default::default()
    };
    let environment = world.spawn(cycle).id();
    let fog = Fog3d {
        color: Color::BLACK,
        ..Default::default()
    };
    let active = world.spawn((Camera::pbr_3d(), fog)).id();
    let disabled = world
        .spawn((
            Camera {
                enabled: false,
                ..Camera::pbr_3d()
            },
            fog,
        ))
        .id();
    let hidden = world
        .spawn((Camera::pbr_3d(), fog, Visibility::Hidden))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let expected = Fog3d {
        color: cycle.evaluate().horizon_fog_color,
        ..fog
    };
    assert_ne!(expected.color, fog.color);
    assert_eq!(app.world().get::<Fog3d>(active), Some(&expected));
    assert_eq!(app.world().get::<Fog3d>(disabled), Some(&fog));
    assert_eq!(app.world().get::<Fog3d>(hidden), Some(&fog));

    let world = app.world_mut().unwrap();
    let mut cycle = world.get_mut::<DayNightCycle3d>(environment).unwrap();
    cycle.drive_fog = false;
    cycle.time_of_day_hours = 12.0;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().get::<Fog3d>(active), Some(&expected));
}

#[test]
fn standalone_cycle_supplies_the_sky_and_lights_with_per_camera_overrides() {
    let mut app = day_night_app();
    let world = app.world_mut().unwrap();
    let cycle = DayNightCycle3d {
        time_of_day_hours: 7.0,
        day_length_seconds: 6.0,
        ..Default::default()
    };
    let camera_cycle = DayNightCycle3d {
        time_of_day_hours: 12.0,
        paused: true,
        ..cycle
    };
    let hidden = world.spawn(Visibility::Hidden).id();
    world.spawn((camera_cycle, ChildOf(hidden)));
    let overridden = world.spawn((Camera::pbr_3d(), camera_cycle)).id();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let authored = world.spawn((Camera::pbr_3d(), Skybox::default())).id();
    let environment = world
        .spawn((cycle, AtmosphericSky3d::CLEAR, Visibility::Visible))
        .id();
    let other = world.spawn((camera_cycle, AtmosphericSky3d::CLEAR)).id();
    let sun = world.spawn(DayNightSunLight).id();

    app.update_with_delta(Duration::from_millis(250)).unwrap();
    let world = app.world();
    let cycle = world.get::<DayNightCycle3d>(environment).unwrap();
    assert_eq!(cycle.time_of_day_hours, 8.0);
    let sample = cycle.evaluate();
    let (owner, sky) = atmospheric_sky_for_view(world, camera).unwrap();
    assert_eq!(owner, environment);
    assert!(sky.sun_direction.abs_diff_eq(sample.sun_direction, 1e-6));
    assert_eq!(
        world.get::<DirectionalLight>(sun).unwrap().intensity,
        sample.sun_intensity
    );
    assert!(
        world
            .get::<GlobalTransform>(sun)
            .unwrap()
            .forward()
            .abs_diff_eq(-sample.sun_direction, 1e-5)
    );
    let (owner, sky) = atmospheric_sky_for_view(world, overridden).unwrap();
    assert_eq!(owner, overridden);
    assert!(
        sky.sun_direction
            .abs_diff_eq(camera_cycle.evaluate().sun_direction, 1e-6)
    );
    assert!(atmospheric_sky_for_view(world, authored).is_none());

    app.world_mut()
        .unwrap()
        .entity_mut(environment)
        .insert(Visibility::Hidden);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        atmospheric_sky_for_view(app.world(), camera).unwrap().0,
        other
    );
}

#[test]
fn celestial_lighting_uses_the_camera_sky_even_with_zero_sun_intensity() {
    let mut app = day_night_app();
    let world = app.world_mut().unwrap();
    let cycle = DayNightCycle3d {
        paused: true,
        time_of_day_hours: 12.0,
        ..Default::default()
    };
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            cycle,
            AtmosphericSky3d {
                sun_intensity: 0.0,
                sun_color: Color::rgb(0.25, f32::NAN, 0.0),
                ..AtmosphericSky3d::noon()
            },
            Fog3d::default(),
        ))
        .id();
    let sun = world.spawn(DayNightSunLight).id();
    let ambient = world.spawn(AmbientLight::default()).id();

    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let light = world.get::<DirectionalLight>(sun).unwrap();
    assert_eq!(light.intensity, 0.0);
    assert_eq!(light.color.b, 0.0);
    assert!(light.color.g.is_finite());
    let default_sky = cycle.evaluate();
    assert!(default_sky.sun_intensity > 0.0);
    let (horizon, _) = world
        .get::<AtmosphericSky3d>(camera)
        .unwrap()
        .sample_horizon_zenith();
    assert_eq!(
        world.get::<Fog3d>(camera).unwrap().color,
        Color::rgb(horizon.x, horizon.y, horizon.z)
    );
    assert!(
        world.get::<AmbientLight>(ambient).unwrap().intensity
            < default_sky.ambient_intensity * 0.01
    );
}

#[test]
fn the_day_clock_retains_fractional_steps_and_accepts_external_edits() {
    let mut app = day_night_app();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((
            Camera::pbr_3d(),
            DayNightCycle3d {
                time_of_day_hours: 20.0,
                day_length_seconds: 86_400.0,
                ..Default::default()
            },
        ))
        .id();
    let delta = Duration::from_nanos(16_666_667);
    for start in [20.0, 23.9999] {
        app.world_mut()
            .unwrap()
            .get_mut::<DayNightCycle3d>(camera)
            .unwrap()
            .time_of_day_hours = start;
        for _ in 0..60 {
            app.update_with_delta(delta).unwrap();
        }
        let expected = (f64::from(start) + 60.0 * delta.as_secs_f64() / 3600.0).rem_euclid(24.0);
        assert_eq!(
            app.world()
                .get::<DayNightCycle3d>(camera)
                .unwrap()
                .time_of_day_hours,
            expected as f32
        );
    }
}

#[test]
fn parented_celestial_lights_use_the_current_ancestor_transform() {
    #[derive(Component)]
    struct Rotating;

    let mut app = day_night_app();
    app.add_systems(
        CoreStage::Extract,
        (|mut parents: Query<&mut Transform, With<Rotating>>| {
            for mut parent in &mut parents {
                parent.rotation *= Quat::from_rotation_y(0.8);
            }
        })
        .before(SpatialSet::ExtractPropagate),
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let cycle = DayNightCycle3d {
        paused: true,
        ..Default::default()
    };
    world.spawn((Camera::pbr_3d(), cycle));
    let ancestor = world
        .spawn((
            Rotating,
            Transform::from_translation(Vec3::new(1.0, 2.0, 3.0)),
        ))
        .id();
    let parent = world
        .spawn((
            ChildOf(ancestor),
            Transform::from_translation(Vec3::X).with_scale(Vec3::new(2.0, 1.0, 0.5)),
        ))
        .id();
    let sun = world.spawn((DayNightSunLight, ChildOf(parent))).id();
    let moon = world.spawn((DayNightMoonLight, ChildOf(parent))).id();
    let expected = cycle.evaluate();

    for _ in 0..3 {
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        for (light, direction) in [
            (sun, expected.sun_direction),
            (moon, expected.moon_direction),
        ] {
            let world_pose = app.world().get::<GlobalTransform>(light).unwrap();
            assert!(world_pose.translation().abs_diff_eq(direction, 1e-5));
            let forward = world_pose
                .affine()
                .transform_vector3(Vec3::NEG_Z)
                .normalize();
            assert!(
                forward.abs_diff_eq(-direction, 1e-5),
                "{forward} versus {direction}"
            );
        }
    }
}

#[test]
fn shared_lights_follow_the_first_enabled_and_visible_camera() {
    let mut app = day_night_app();
    let world = app.world_mut().unwrap();
    let cycle_at = |time_of_day_hours| DayNightCycle3d {
        time_of_day_hours,
        paused: true,
        ..Default::default()
    };
    world.spawn((
        Camera {
            enabled: false,
            ..Camera::pbr_3d()
        },
        cycle_at(0.0),
    ));
    let hidden = world.spawn((Transform::default(), Visibility::Hidden)).id();
    world.spawn((Camera::pbr_3d(), cycle_at(7.0), ChildOf(hidden)));
    let visible_cycle = cycle_at(12.0);
    let first_visible = world.spawn((Camera::pbr_3d(), visible_cycle)).id();
    let later_cycle = cycle_at(16.0);
    world.spawn((Camera::pbr_3d(), later_cycle, Fog3d::default()));
    let sun = world.spawn(DayNightSunLight).id();
    for (disable, expected) in [(false, visible_cycle), (true, later_cycle)] {
        if disable {
            app.world_mut()
                .unwrap()
                .get_mut::<Camera>(first_visible)
                .unwrap()
                .enabled = false;
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        let pose = app.world().get::<GlobalTransform>(sun).unwrap();
        assert!(
            pose.forward()
                .abs_diff_eq(-expected.evaluate().sun_direction, 1e-5)
        );
    }
}

#[test]
fn auto_fog_scales_the_sky_horizon_by_environment_intensity() {
    let mut app = day_night_app();
    let world = app.world_mut().unwrap();
    let cameras = [0.0, 0.4].map(|intensity| {
        world
            .spawn((
                Camera::pbr_3d(),
                AtmosphericSky3d::sunset(),
                DayNightCycle3d {
                    time_of_day_hours: 17.92,
                    paused: true,
                    ..Default::default()
                },
                Fog3d::default(),
                EnvironmentSettings3d {
                    intensity,
                    ..Default::default()
                },
            ))
            .id()
    });
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    for (camera, intensity) in cameras.into_iter().zip([0.0, 0.4]) {
        let (horizon, _) = world
            .get::<AtmosphericSky3d>(camera)
            .unwrap()
            .sample_horizon_zenith();
        let scaled = horizon * intensity;
        assert_eq!(
            world.get::<Fog3d>(camera).unwrap().color,
            Color::rgb(scaled.x, scaled.y, scaled.z)
        );
    }
}

#[test]
fn twilight_visibility_preserves_authored_star_brightness() {
    let mut app = day_night_app();
    let world = app.world_mut().unwrap();
    let cycle = DayNightCycle3d {
        paused: true,
        day_of_year: 172.0 - 365.2422 * 0.25,
        time_of_day_hours: 0.0,
        ..Default::default()
    };
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            cycle,
            AtmosphericSky3d {
                star_intensity: 0.0,
                ..AtmosphericSky3d::midnight()
            },
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(cycle.evaluate().star_visibility, 1.0);
    assert_eq!(
        app.world()
            .get::<AtmosphericSky3d>(camera)
            .unwrap()
            .star_intensity,
        0.0
    );

    let twilight = DayNightCycle3d {
        time_of_day_hours: 18.65,
        ..cycle
    };
    let visibility = twilight.evaluate().star_visibility;
    assert!(visibility > 0.0 && visibility < 1.0);
    let world = app.world_mut().unwrap();
    let mut sky = *world.get::<AtmosphericSky3d>(camera).unwrap();
    sky.star_intensity = 0.37;
    twilight.apply_to_sky(&mut sky);
    assert_eq!(sky.star_intensity, 0.37);
    world.entity_mut(camera).insert((twilight, sky));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .get::<AtmosphericSky3d>(camera)
            .unwrap()
            .star_intensity,
        0.37
    );
}
