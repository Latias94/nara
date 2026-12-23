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

#[cfg(not(target_family = "wasm"))]
mod gpu_tests {
    use std::{
        f32::consts::FRAC_PI_2,
        future::Future,
        pin::pin,
        sync::{Arc, Mutex, mpsc},
        task::{Context, Poll, Waker},
    };

    use nara_asset::model::{Material3dAsset, Material3dDescriptor};
    use nara_core::Vec2;
    use nara_ecs::{Entity, World};
    use nara_render_3d::{
        CameraProjection, Gpu3dPass, Mesh3d, MsaaSamples, ProceduralSky, RenderFeature3d,
        RenderFeature3dLighting, Skybox, StandardMaterial, geometry,
    };
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
        RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId,
        ViewLoadOp, ViewportRect, build_image_render_frame_packet,
        gpu::{
            GpuContext, GpuDeviceErrors, GpuDeviceRequirements, RenderInput, RenderReport,
            Renderer, WgpuImageOutput, WgpuRenderError, post_process::HdrSettings,
        },
        graph::PassId,
    };
    use nara_scene::spatial::InheritedVisibility;

    use super::*;

    const SIDE: u32 = 129;
    const TIMEOUT: Duration = Duration::from_secs(30);
    const BAKE: PassId = PassId("3d.ibl_bake");
    const REJECTED: &str = "test rejected the atmospheric update";

    #[derive(Default)]
    struct LightingProbe {
        samples: Vec<RenderFeature3dLighting>,
        reject: bool,
        busy_camera: Option<Entity>,
    }

    struct SkyProbe(Arc<Mutex<LightingProbe>>);

    impl RenderFeature3d for SkyProbe {
        fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
            nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterOpaque,
            )
        }

        fn draw(
            &mut self,
            _pass: &mut wgpu::RenderPass<'_>,
            board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            let view = board.attachments();
            assert_eq!(view.color_format, wgpu::TextureFormat::Rgba16Float);
            let mut probe = self.0.lock().unwrap();
            probe.samples.push(view.lighting);
            if std::mem::take(&mut probe.reject) {
                return Err(WgpuRenderError::InvalidTarget(REJECTED));
            }
            if probe.busy_camera == Some(view.view.camera_entity) {
                probe.busy_camera = None;
                return Err(WgpuRenderError::TargetsBusy);
            }
            Ok(())
        }
    }

    struct Offscreen {
        gpu: GpuContext,
        renderer: Renderer,
        image: RenderImagePacket,
        generation: RenderFrameSourceGeneration,
        frame: u64,
    }

    impl Offscreen {
        fn new(width: u32, pass: Gpu3dPass) -> Self {
            let gpu = GpuContext::request_with_requirements(
                wgpu::Instance::new(
                    wgpu::InstanceDescriptor::new_without_display_handle_from_env(),
                ),
                None,
                GpuDeviceRequirements {
                    required_limits: wgpu::Limits::default(),
                    ..Default::default()
                },
            )
            .unwrap();
            Self::with_gpu(gpu, width, pass)
        }

        fn with_gpu(gpu: GpuContext, width: u32, pass: Gpu3dPass) -> Self {
            eprintln!("Adapter: {:?}", gpu.adapter().get_info());
            let mut renderer = Renderer::new(gpu.clone());
            renderer
                .passes_mut()
                .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
                .unwrap();
            let extent = Extent2d::new(width, SIDE).unwrap();
            Self {
                gpu,
                renderer,
                image: RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
                    .unwrap(),
                generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
                frame: 0,
            }
        }

        fn camera(
            &self,
            entity: Entity,
            order: i32,
            direction: Vec3,
            eye: Vec3,
            fov_y: f32,
        ) -> ExtractedView {
            let viewport = ViewportRect::new(order as u32 * SIDE, 0, SIDE, SIDE).unwrap();
            let up = if direction.y.abs() > 0.999 {
                Vec3::Z
            } else {
                Vec3::Y
            };
            let pose = Transform::from_looking_to(eye, direction, up).unwrap();
            let projection = CameraProjection::Perspective {
                fov_y,
                near: 0.1,
                far: None,
            };
            ExtractedView {
                view_layers: nara_render_core::RenderLayerMask::DEFAULT,
                id: RenderViewId::try_acquire().unwrap(),
                camera_entity: entity,
                target: RenderTarget::Image(self.image.image()),
                order,
                viewport,
                mapping: projection
                    .view_mapping(pose.matrix(), viewport)
                    .unwrap()
                    .into(),
                load: if order == 0 {
                    ViewLoadOp::Clear(Color::BLACK)
                } else {
                    ViewLoadOp::Load
                },
            }
        }

        fn render(
            &mut self,
            world: &World,
            views: &[ExtractedView],
        ) -> Result<(WgpuImageOutput, RenderReport), WgpuRenderError> {
            let mut extracted = ExtractedViews::default();
            for &view in views {
                extracted.push(view);
            }
            self.frame += 1;
            let packet = build_image_render_frame_packet(
                self.generation,
                self.frame,
                &extracted,
                self.image,
            )
            .unwrap()
            .unwrap();
            let (output, report) = self
                .renderer
                .render_to_image(world, &RenderInput::capture(world, packet))?;
            self.wait(report.submission.clone());
            self.renderer.check_errors()?;
            Ok((output, report))
        }

        fn wait(&self, submission: wgpu::SubmissionIndex) {
            self.gpu
                .device()
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    timeout: Some(TIMEOUT),
                })
                .unwrap();
        }

        fn pixels(&self, output: &WgpuImageOutput) -> Vec<[u8; 4]> {
            let extent = output.extent();
            let stride = (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let buffer = self.gpu.device().create_buffer(&wgpu::BufferDescriptor {
                label: Some("atmosphere_readback"),
                size: u64::from(stride) * u64::from(extent.height),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut encoder = self
                .gpu
                .device()
                .create_command_encoder(&Default::default());
            encoder.copy_texture_to_buffer(
                output.native_texture().unwrap().as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        bytes_per_row: Some(stride),
                        ..Default::default()
                    },
                },
                wgpu::Extent3d {
                    width: extent.width,
                    height: extent.height,
                    depth_or_array_layers: 1,
                },
            );
            let submission = self.gpu.queue().submit([encoder.finish()]);
            let (send, receive) = mpsc::channel();
            let slice = buffer.slice(..);
            slice.map_async(wgpu::MapMode::Read, move |result| {
                send.send(result).unwrap()
            });
            self.wait(submission);
            receive.recv_timeout(TIMEOUT).unwrap().unwrap();
            let data = slice.get_mapped_range().unwrap();
            let pixels = data
                .chunks_exact(stride as usize)
                .flat_map(|row| {
                    bytemuck::cast_slice::<_, [u8; 4]>(&row[..extent.width as usize * 4])
                })
                .copied()
                .collect();
            drop(data);
            buffer.unmap();
            pixels
        }
    }

    fn device_without_bc() -> GpuContext {
        #[derive(Default)]
        struct SharedErrors(Mutex<Option<String>>);

        impl GpuDeviceErrors for SharedErrors {
            fn observe_error(&self, _: &mut u64) -> Option<String> {
                self.0.lock().unwrap().take()
            }

            fn on_device_lost(&self, _: &Arc<dyn Fn() + Send + Sync>) {}
        }

        fn ready<T>(request: impl Future<Output = T>) -> T {
            let Poll::Ready(result) = pin!(request).poll(&mut Context::from_waker(Waker::noop()))
            else {
                panic!("expected a synchronous native WGPU request");
            };
            result
        }

        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter = ready(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) = ready(adapter.request_device(&Default::default())).unwrap();
        assert!(
            !device
                .features()
                .contains(wgpu::Features::TEXTURE_COMPRESSION_BC)
        );
        let errors = Arc::new(SharedErrors::default());
        let take_error = errors.clone();
        device.on_uncaptured_error(Arc::new(move |error| {
            *take_error.0.lock().unwrap() = Some(error.to_string());
        }));
        GpuContext::from_shared(instance, adapter, device, queue, errors)
    }

    fn center(pixels: &[[u8; 4]], width: u32, view: u32) -> [u8; 4] {
        pixels[(SIDE / 2 * width + view * SIDE + SIDE / 2) as usize]
    }

    fn capture(name: &str, pixels: &[[u8; 4]]) {
        if let Some(directory) = std::env::var_os("NARA_ATMOSPHERE_TEST_CAPTURES") {
            let path = std::path::Path::new(&directory).join(format!("{name}.png"));
            nara_render_host::write_rgba8_png(path, SIDE, SIDE, bytemuck::cast_slice(pixels))
                .unwrap();
        }
    }

    fn record_sky() -> (Gpu3dPass, Arc<Mutex<LightingProbe>>) {
        let probe = Arc::new(Mutex::new(LightingProbe::default()));
        let mut pass = Gpu3dPass::default();
        pass.register_feature(SkyProbe(probe.clone()));
        (pass, probe)
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn split_view_sky_is_blue_at_noon_and_warm_at_sunset_with_off_and_x4() {
        let (pass, probe) = record_sky();
        let mut render = Offscreen::new(2 * SIDE, pass);
        let mut world = World::new();
        let noon = AtmosphericSky3d::noon();
        let dusk = AtmosphericSky3d::sunset();
        let gradient = ProceduralSky {
            horizon: Color::rgb(0.0, 1.0, 0.0),
            zenith: Color::rgb(0.0, 1.0, 0.0),
            ground: Color::rgb(0.0, 1.0, 0.0),
        };
        let a = world
            .spawn((
                HdrSettings::linear(),
                Camera::pbr_3d(),
                noon,
                gradient,
                EnvironmentSettings3d {
                    intensity: 0.5,
                    ..Default::default()
                },
            ))
            .id();
        let b = world
            .spawn((
                HdrSettings::linear(),
                Camera {
                    pipeline: nara_render_data::CameraPipeline::Pbr3d(
                        nara_render_data::Pbr3dCameraConfig {
                            msaa: MsaaSamples::X4,
                            ..Default::default()
                        },
                    ),

                    ..Camera::pbr_3d()
                },
                dusk,
                gradient,
                Skybox {
                    color: Color::rgb(1.0, 0.0, 1.0),
                    ..Default::default()
                },
            ))
            .id();
        let clear_sky = Vec3::new(-noon.sun_direction.x, 0.5, -noon.sun_direction.z).normalize();
        let views = [
            render.camera(a, 0, clear_sky, Vec3::ZERO, 0.85),
            render.camera(
                b,
                1,
                Vec3::new(dusk.sun_direction.x, 0.035, dusk.sun_direction.z).normalize(),
                Vec3::ZERO,
                0.85,
            ),
        ];
        let (output, report) = render.render(&world, &views).unwrap();
        let target = RenderFrameTarget::Image(render.image);
        assert_eq!(
            report
                .pass_ids(target)
                .iter()
                .filter(|&&id| id == BAKE)
                .count(),
            1
        );
        let pixels = render.pixels(&output);
        let blue = center(&pixels, 2 * SIDE, 0);
        let warm = center(&pixels, 2 * SIDE, 1);
        assert!(blue[2] > blue[0] + 20 && blue[3] == 255, "noon: {blue:?}");
        assert!(warm[0] > warm[2] + 20 && warm[3] == 255, "sunset: {warm:?}");
        {
            let probe = probe.lock().unwrap();
            assert_eq!(probe.samples.len(), 2);
            for (sample, (sky, intensity)) in probe.samples.iter().zip([(noon, 0.5), (dusk, 1.0)]) {
                let (horizon, zenith) = sky.sample_horizon_zenith();
                assert!(
                    sample
                        .sky_horizon
                        .to_vec3()
                        .abs_diff_eq(horizon * intensity, 1e-6)
                );
                assert!(
                    sample
                        .sky_zenith
                        .to_vec3()
                        .abs_diff_eq(zenith * intensity, 1e-6)
                );
            }
        }
        drop(output);
        for (camera, intensity) in [(a, 1.0), (b, 0.0)] {
            world.entity_mut(camera).insert(EnvironmentSettings3d {
                intensity,
                ..Default::default()
            });
        }
        let (output, report) = render.render(&world, &views).unwrap();
        assert!(!report.pass_ids(target).contains(&BAKE));
        let pixels = render.pixels(&output);
        let bright = center(&pixels, 2 * SIDE, 0);
        assert!(bright[2] > blue[2], "{bright:?} versus {blue:?}");
        assert_eq!(center(&pixels, 2 * SIDE, 1), [0, 0, 0, 255]);
        let probe = probe.lock().unwrap();
        assert_eq!(probe.samples[3].sky_horizon, nara_core::LinearRgb::BLACK);
        assert_eq!(probe.samples[3].sky_zenith, nara_core::LinearRgb::BLACK);
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn midnight_is_dark_with_stars_and_a_phased_moon() {
        let mut render = Offscreen::new(SIDE, Gpu3dPass::default());
        let mut world = World::new();
        let midnight = AtmosphericSky3d {
            moon_phase: 0.5,
            ..AtmosphericSky3d::midnight()
        };
        let camera = world
            .spawn((HdrSettings::linear(), Camera::pbr_3d(), midnight))
            .id();
        let views = [render.camera(camera, 0, midnight.moon_direction, Vec3::ZERO, 0.7)];
        let (output, _) = render.render(&world, &views).unwrap();
        let full = render.pixels(&output);
        drop(output);
        {
            let mut sky = world.get_mut::<AtmosphericSky3d>(camera).unwrap();
            sky.moon_phase = 0.0;
            sky.star_intensity = 0.0;
        }
        let (output, _) = render.render(&world, &views).unwrap();
        let dark = render.pixels(&output);
        let moon = center(&full, SIDE, 0)[2];
        assert!(moon > center(&dark, SIDE, 0)[2] + 60, "moon: {moon}");
        let mut stars = 0;
        let mut sum = 0u64;
        for (i, (&lit, unlit)) in full.iter().zip(dark).enumerate() {
            sum += u64::from(lit[0]) + u64::from(lit[1]) + u64::from(lit[2]);
            let x = i as u32 % SIDE;
            let y = i as u32 / SIDE;
            if (x.abs_diff(SIDE / 2) > 20 || y.abs_diff(SIDE / 2) > 20) && lit[2] > unlit[2] + 14 {
                stars += 1;
            }
        }
        assert!(stars >= 8, "bright stars: {stars}");
        assert!(
            sum < u64::from(SIDE * SIDE * 3 * 32),
            "mean night RGB is too high: {sum}"
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn twilight_attenuates_stars_once_without_invalidating_the_ibl_key() {
        let mut render = Offscreen::new(SIDE, Gpu3dPass::default());
        render.image = render
            .image
            .with_post_process_mode(nara_render_core::PostProcessMode::Disabled);
        let mut world = World::new();
        let mut sky = AtmosphericSky3d {
            ibl_update_interval_frames: 1,
            sun_intensity: 0.0,
            moon_intensity: 0.0,
            moon_angular_radius: 0.0001,
            star_intensity: 0.0,
            milky_way_intensity: 0.0,
            cirrus_coverage: 0.0,
            ..AtmosphericSky3d::midnight()
        };
        let mut cycle = DayNightCycle3d {
            day_of_year: 172.0 - 365.2422 * 0.25,
            time_of_day_hours: 0.0,
            ..Default::default()
        };
        cycle.apply_to_sky(&mut sky);
        let sidereal_angle = sky.sidereal_angle_rad;
        let camera = world.spawn((Camera::pbr_3d(), sky)).id();
        let views = [render.camera(camera, 0, Vec3::Y, Vec3::ZERO, 0.7)];
        let target = RenderFrameTarget::Image(render.image);
        let blue_energy = |pixels: &[[u8; 4]]| {
            pixels
                .iter()
                .map(|pixel| {
                    let srgb = f64::from(pixel[2]) / 255.0;
                    if srgb <= 0.04045 {
                        srgb / 12.92
                    } else {
                        ((srgb + 0.055) / 1.055).powf(2.4)
                    }
                })
                .sum::<f64>()
        };
        let (output, _) = render.render(&world, &views).unwrap();
        let dark = blue_energy(&render.pixels(&output));
        drop(output);
        let mut night_energy = 0.0;
        sky.star_intensity = 0.37;
        for (time, expect_bake) in [(0.0, true), (18.65, true), (18.67, false)] {
            cycle.time_of_day_hours = time;
            cycle.apply_to_sky(&mut sky);
            sky.sidereal_angle_rad = sidereal_angle;
            world.entity_mut(camera).insert(sky);
            let (output, report) = render.render(&world, &views).unwrap();
            assert_eq!(report.pass_ids(target).contains(&BAKE), expect_bake);
            let energy = blue_energy(&render.pixels(&output)) - dark;
            if time == 0.0 {
                night_energy = energy;
                assert!(night_energy > 0.0);
            } else {
                let expected = f64::from(cycle.evaluate().star_visibility);
                let observed = energy / night_energy;
                assert!(
                    (observed - expected).abs() < 0.04,
                    "{observed} versus {expected}"
                );
            }
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn sidereal_rotation_turns_the_starfield_about_the_celestial_pole() {
        let mut render = Offscreen::new(SIDE, Gpu3dPass::default());
        let mut world = World::new();
        let mut sky = AtmosphericSky3d {
            sun_direction: Vec3::NEG_Y,
            moon_direction: Vec3::NEG_Y,
            star_intensity: 2.0,
            sidereal_angle_rad: 0.0,
            observer_latitude_rad: FRAC_PI_2,
            milky_way_intensity: 0.0,
            cirrus_coverage: 0.0,
            ibl_update_interval_frames: 1,
            ..AtmosphericSky3d::midnight()
        };
        let camera = world.spawn((Camera::pbr_3d(), sky)).id();
        let views = [render.camera(camera, 0, Vec3::Y, Vec3::ZERO, 0.9)];
        let (output, _) = render.render(&world, &views).unwrap();
        let initial = render.pixels(&output);
        drop(output);
        sky.sidereal_angle_rad = FRAC_PI_2;
        world.entity_mut(camera).insert(sky);
        let (output, report) = render.render(&world, &views).unwrap();
        let shifted = render.pixels(&output);
        assert!(
            report
                .pass_ids(RenderFrameTarget::Image(render.image))
                .contains(&BAKE)
        );

        let side = SIDE as usize;
        let mut bright = 0;
        let mut rotated = 0;
        let mut moved = 0;
        for (index, pixel) in shifted
            .iter()
            .enumerate()
            .filter(|(_, pixel)| pixel[2] > 26)
        {
            let (column, row) = (index % side, index / side);
            let reference = initial[column * side + side - 1 - row];
            bright += 1;
            rotated += usize::from(pixel[2].abs_diff(reference[2]) < 10);
            moved += usize::from(initial[index][2] < 16);
        }
        assert!(
            bright > 20 && rotated * 10 > bright * 8 && moved * 2 > bright,
            "bright={bright}, matching the quarter turn={rotated}, moved={moved}"
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn milky_way_forms_a_band_and_fades_with_moon_occlusion_and_twilight() {
        let mut render = Offscreen::new(SIDE, Gpu3dPass::default());
        let mut world = World::new();
        let mut sky = AtmosphericSky3d {
            sun_direction: Vec3::NEG_Y,
            sun_intensity: 0.0,
            moon_direction: Vec3::NEG_Y,
            moon_intensity: 0.0,
            star_intensity: 0.0,
            sidereal_angle_rad: (-0.873437_f32).atan2(-0.054876),
            observer_latitude_rad: (-0.483835_f32).asin(),
            milky_way_intensity: 0.0,
            cirrus_coverage: 0.0,
            ..AtmosphericSky3d::midnight()
        };
        let camera = world.spawn((Camera::pbr_3d(), sky)).id();
        let views = [render.camera(camera, 0, Vec3::Y, Vec3::ZERO, 1.32)];
        let mut draw = |sky| {
            world.entity_mut(camera).insert(sky);
            let (output, _) = render.render(&world, &views).unwrap();
            render.pixels(&output)
        };
        let dark = draw(sky);
        sky.milky_way_intensity = 1.0;
        let band = draw(sky);
        let glowing = band
            .iter()
            .zip(&dark)
            .filter(|(lit, base)| lit[2] > base[2] + 6)
            .count();
        assert!(
            glowing > 1000 && glowing < band.len() / 2,
            "glowing pixels: {glowing}"
        );
        assert!(center(&band, SIDE, 0)[0] > center(&dark, SIDE, 0)[0] + 10);
        sky.star_intensity = 1.0;
        capture("milky-way-and-stars", &draw(sky));
        sky.star_intensity = 0.0;
        sky.moon_direction = Vec3::Y;
        sky.moon_angular_radius = 0.085;
        let occulted = draw(sky);
        assert_eq!(center(&occulted, SIDE, 0), center(&dark, SIDE, 0));
        sky.sun_direction = Vec3::new(1.0, -0.02, 0.0).normalize();
        let twilight = draw(sky);
        assert!(
            twilight.iter().eq(&dark),
            "the galactic band survived twilight"
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn cirrus_changes_the_sunset_and_advects_while_the_horizon_stays_clear() {
        let mut render = Offscreen::new(SIDE, Gpu3dPass::default());
        let mut world = World::new();
        let mut sky = AtmosphericSky3d {
            cirrus_coverage: 0.0,
            ibl_update_interval_frames: 1,
            ..AtmosphericSky3d::sunset()
        };
        let camera = world.spawn((Camera::pbr_3d(), sky)).id();
        let direction = Vec3::new(sky.sun_direction.x, 0.31, sky.sun_direction.z).normalize();
        let views = [render.camera(camera, 0, direction, Vec3::ZERO, 0.88)];
        let target = RenderFrameTarget::Image(render.image);
        let mut draw = |sky| {
            world.entity_mut(camera).insert(sky);
            let (output, report) = render.render(&world, &views).unwrap();
            assert!(report.pass_ids(target).contains(&BAKE));
            render.pixels(&output)
        };
        let clear = draw(sky);
        sky.cirrus_coverage = 0.52;
        let lit = draw(sky);
        let warmer = lit
            .iter()
            .zip(&clear)
            .filter(|(cloud, sky)| {
                let red = i16::from(cloud[0]) - i16::from(sky[0]);
                let blue = i16::from(cloud[2]) - i16::from(sky[2]);
                red > 7 && red > blue + 5
            })
            .count();
        assert!(warmer > 300, "warm illuminated cirrus pixels: {warmer}");
        let horizon = lit.len() - SIDE as usize * 5;
        assert_eq!(&lit[horizon..], &clear[horizon..]);
        sky.cirrus_wind_offset = Vec2::new(3250.0, 1900.0);
        let drifted = draw(sky);
        let changed = drifted
            .iter()
            .zip(&lit)
            .filter(|(after, before)| after[0].abs_diff(before[0]) > 8)
            .count();
        assert!(changed > 300, "advected cirrus pixels: {changed}");
        capture("sunset-without-cirrus", &clear);
        capture("sunset-with-cirrus", &lit);
        capture("sunset-drifted-cirrus", &drifted);
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    #[cfg(feature = "shader-reflect")]
    fn discarded_scalar_atlas_is_repacked_for_a_sibling_with_exact_repeated_texels() {
        use nara_asset::{
            AssetProductRef, AssetServer, Assets,
            image::{
                AddressMode, ImageAsset, ImageColorSpace, ImageExtent, ImageFormat,
                SamplerDescriptor,
            },
            model::TextureBinding3d,
        };
        use nara_render_3d::ShaderMaterial3d;
        use nara_scene::spatial::GlobalTransform;

        let (pass, probe) = record_sky();
        let mut render = Offscreen::with_gpu(device_without_bc(), SIDE, pass);
        render.image = render
            .image
            .with_post_process_mode(nara_render_core::PostProcessMode::Disabled);
        let mut world = World::new();
        let mut texture = |key: u8, extent: ImageExtent, mips, channel, values: &[u8]| {
            let image = AssetProductRef::from_bytes([key; 32]).unwrap();
            let handle = world
                .get_resource_or_init::<AssetServer>()
                .reserve_product::<ImageAsset>(image)
                .unwrap();
            let bytes = values
                .iter()
                .flat_map(|&value| {
                    let mut texel = [0, 0, 0, 255];
                    texel[channel] = value;
                    texel
                })
                .collect();
            let asset = ImageAsset::with_mips(
                extent,
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                mips,
                bytes,
            )
            .unwrap();
            world
                .get_resource_or_init::<Assets<ImageAsset>>()
                .insert(handle, asset);
            TextureBinding3d {
                texture: image.into(),
                sampler: SamplerDescriptor {
                    address_mode_u: AddressMode::Repeat,
                    address_mode_v: AddressMode::Repeat,
                    ..SamplerDescriptor::NEAREST_CLAMP
                },
                uv_set: nara_asset::model::TextureUvSet::Uv0,
                uv_transform: nara_asset::model::UvTransform2d::IDENTITY,
            }
        };
        let amount = texture(
            1,
            ImageExtent::new(3, 2),
            2,
            0,
            &[20, 80, 140, 50, 110, 170, 61],
        );
        let roughness = texture(
            2,
            ImageExtent::new(1, 5),
            3,
            1,
            &[10, 30, 90, 150, 210, 31, 130, 72],
        );
        let sheen = texture(3, ImageExtent::new(2, 1), 2, 3, &[45, 190, 83]);
        let material = Material3dAsset::new(Material3dDescriptor {
            clearcoat_texture: Some(amount),
            clearcoat_roughness_texture: Some(roughness),
            sheen_roughness_texture: Some(sheen),
            ..Default::default()
        })
        .unwrap();
        let shader = ShaderMaterial3d::from_wgsl(
            r"
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    let sources = surfaces[draws[0].surface_index].layer_sources;
    let coat = sources[0];
    let rough = sources[1];
    let sheen = sources[2];
    if input.screen_uv.x < 0.5 {
        return vec3f(scalar_lod(coat, vec2f(1.51, -0.20), 0.0),
            scalar_lod(rough, vec2f(-1.1, 2.49), 0.0),
            scalar_lod(sheen, vec2f(2.76, 0.1), 0.0));
    }
    return vec3f(scalar_lod(coat, vec2f(1.51, -0.20), 1.0),
        scalar_lod(rough, vec2f(-1.1, 2.76), 1.0),
        scalar_lod(sheen, vec2f(2.76, 0.1), 1.0));
}",
        )
        .unwrap();
        let pose = Transform {
            rotation: nara_core::Quat::from_rotation_x(std::f32::consts::FRAC_PI_2),
            ..Transform::from_translation(Vec3::NEG_Z * 3.0)
        };
        world.spawn((
            Mesh3d::from_mesh(geometry::plane(nara_core::Vec2::splat(3.0)).unwrap()),
            GlobalTransform::from_transform(pose),
            StandardMaterial::from_asset(Arc::new(material)),
            shader,
        ));
        let first_camera = world.spawn(Camera::pbr_3d()).id();
        let sibling_camera = world.spawn(Camera::pbr_3d()).id();
        let sibling = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            render.image.extent(),
        )
        .unwrap()
        .with_post_process_mode(nara_render_core::PostProcessMode::Disabled);
        let mut views = ExtractedViews::default();
        views.push(render.camera(first_camera, 0, Vec3::NEG_Z, Vec3::ZERO, 0.85));
        views.push(ExtractedView {
            target: RenderTarget::Image(sibling.image()),
            ..render.camera(sibling_camera, 0, Vec3::NEG_Z, Vec3::ZERO, 0.85)
        });
        let mut frame = RenderFrameBuilder::new(render.generation, 1, &views);
        frame.add_image(render.image);
        frame.add_image(sibling);
        probe.lock().unwrap().busy_camera = Some(first_camera);
        let output = render
            .renderer
            .render_frame(&world, &frame.build().unwrap(), &[])
            .unwrap();
        render.wait(output.report.submission.clone());
        render.renderer.check_errors().unwrap();
        assert!(probe.lock().unwrap().busy_camera.is_none());
        assert_eq!(output.images.len(), 1);
        assert_eq!(output.images[0].0, sibling);
        let pixels = render.pixels(&output.images[0].1);
        for (x, expected) in [(SIDE / 4, [110u8, 90, 190]), (3 * SIDE / 4, [61, 130, 83])] {
            let pixel = pixels[((SIDE / 2) * SIDE + x) as usize];
            for (actual, linear) in pixel.into_iter().zip(expected) {
                let srgb = (1.055 * (f32::from(linear) / 255.0).powf(1.0 / 2.4) - 0.055) * 255.0;
                assert!(
                    (f32::from(actual) - srgb).abs() <= 1.0,
                    "x={x}: {pixel:?}, expected linear {expected:?}"
                );
            }
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn discarded_target_reuses_only_matching_sibling_sky_content() {
        let (pass, probe) = record_sky();
        let mut render = Offscreen::with_gpu(device_without_bc(), SIDE, pass);
        let mut world = World::new();
        let sky = AtmosphericSky3d {
            ibl_update_interval_frames: 1,
            ..AtmosphericSky3d::noon()
        };
        let camera = world
            .spawn((HdrSettings::linear(), Camera::pbr_3d(), sky))
            .id();
        let sibling = world
            .spawn((
                HdrSettings::linear(),
                Camera::pbr_3d(),
                AtmosphericSky3d::noon(),
            ))
            .id();
        let target = RenderFrameTarget::Image(render.image);
        let other = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            render.image.extent(),
        )
        .unwrap();
        let view = render.camera(camera, 0, Vec3::Y, Vec3::ZERO, 0.85);
        let other_view = ExtractedView {
            target: RenderTarget::Image(other.image()),
            ..render.camera(sibling, 0, Vec3::Y, Vec3::ZERO, 0.85)
        };
        let mut extracted = ExtractedViews::default();
        extracted.push(view);
        extracted.push(other_view);

        let dusk = AtmosphericSky3d {
            ibl_update_interval_frames: 1,
            ..AtmosphericSky3d::sunset()
        };
        for (sky, expect_sibling_bake, expect_retry_bake) in
            [(sky, true, false), (dusk, false, true)]
        {
            world.entity_mut(camera).insert(sky);
            probe.lock().unwrap().busy_camera = Some(camera);
            render.frame += 1;
            let mut frame = RenderFrameBuilder::new(render.generation, render.frame, &extracted);
            frame.add_image(render.image);
            frame.add_image(other);
            let output = render
                .renderer
                .render_frame(&world, &frame.build().unwrap(), &[])
                .unwrap();
            render.wait(output.report.submission.clone());
            render.renderer.check_errors().unwrap();
            assert_eq!(output.images.len(), 1);
            assert_eq!(output.images[0].0, other);
            assert!(output.report.pass_ids(target).is_empty());
            assert_eq!(
                output
                    .report
                    .pass_ids(RenderFrameTarget::Image(other))
                    .contains(&BAKE),
                expect_sibling_bake
            );
            assert!(probe.lock().unwrap().busy_camera.is_none());
            drop(output);

            let (_, retry) = render.render(&world, &[view]).unwrap();
            // The sibling submitted noon successfully. A retry needs a new bake only at dusk.
            assert_eq!(retry.pass_ids(target).contains(&BAKE), expect_retry_bake);
            let (_, steady) = render.render(&world, &[view]).unwrap();
            assert!(!steady.pass_ids(target).contains(&BAKE));
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn subtexel_sun_and_moon_deposit_radiance_in_the_ibl_cube() {
        let mut render = Offscreen::new(SIDE, Gpu3dPass::default());
        let mut world = World::new();
        // +Y hits the common corner of four texels on a 256 x 256 face.
        let sky = AtmosphericSky3d {
            sun_direction: Vec3::Y,
            sun_angular_radius: 0.0005,
            sun_color: Color::rgb(1.0, 0.0, 0.0),
            sun_intensity: 32.0,
            moon_direction: Vec3::Y,
            moon_angular_radius: 0.0005,
            moon_color: Color::rgb(0.0, 0.0, 1.0),
            moon_intensity: 32.0,
            moon_phase: 0.5,
            star_intensity: 0.0,
            rayleigh_scattering: Vec3::ZERO,
            mie_scattering: 0.0,
            ozone_absorption: Vec3::ZERO,
            ground_albedo: Color::BLACK,
            ..AtmosphericSky3d::noon()
        };
        let camera = world
            .spawn((HdrSettings::linear(), Camera::pbr_3d(), sky))
            .id();
        let material = Material3dAsset::new(Material3dDescriptor {
            base_color: Color::WHITE,
            metallic: 1.0,
            roughness: 0.05,
            ..Default::default()
        })
        .unwrap();
        world.spawn((
            Mesh3d::from_mesh(geometry::sphere(1.0, 64, 32).unwrap()),
            StandardMaterial::from_asset(Arc::new(material)),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let view = render.camera(camera, 0, Vec3::NEG_Y, Vec3::Y * 3.0, 0.85);
        let (output, report) = render.render(&world, &[view]).unwrap();
        assert_eq!(
            report.world_instances(RenderFrameTarget::Image(render.image)),
            1
        );
        let pixel = center(&render.pixels(&output), SIDE, 0);
        assert!(
            pixel[0] > pixel[1] + 15 && pixel[2] > pixel[1] + 15,
            "{pixel:?}"
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn metal_reflections_update_in_place_and_steady_frames_allocate_nothing() {
        let (pass, probe) = record_sky();
        let mut render = Offscreen::new(SIDE, pass);
        let mut world = World::new();
        let noon = AtmosphericSky3d::noon();
        let dusk = AtmosphericSky3d::sunset();
        let camera = world
            .spawn((HdrSettings::linear(), Camera::pbr_3d(), noon))
            .id();
        let material = Material3dAsset::new(Material3dDescriptor {
            base_color: Color::WHITE,
            metallic: 1.0,
            roughness: 0.05,
            ..Default::default()
        })
        .unwrap();
        world.spawn((
            Mesh3d::from_mesh(geometry::sphere(1.0, 64, 32).unwrap()),
            StandardMaterial::from_asset(Arc::new(material)),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let reflection = Vec3::new(dusk.sun_direction.x, 0.055, dusk.sun_direction.z).normalize();
        let views = [render.camera(camera, 0, -reflection, reflection * 3.0, 0.85)];
        let target = RenderFrameTarget::Image(render.image);
        let (output, first) = render.render(&world, &views).unwrap();
        assert!(first.pass_ids(target).contains(&BAKE));
        assert_eq!(first.world_instances(target), 1);
        let cool = center(&render.pixels(&output), SIDE, 0);
        assert!(cool[2] > cool[0] + 10, "cool noon reflection: {cool:?}");
        drop(output);
        world.entity_mut(camera).insert(dusk);
        for _ in 0..7 {
            let (_, report) = render.render(&world, &views).unwrap();
            assert!(!report.pass_ids(target).contains(&BAKE));
        }
        probe.lock().unwrap().reject = true;
        assert!(matches!(
            render.render(&world, &views),
            Err(WgpuRenderError::InvalidTarget(REJECTED))
        ));
        let (output, update) = render.render(&world, &views).unwrap();
        assert!(update.pass_ids(target).contains(&BAKE));
        let warm = center(&render.pixels(&output), SIDE, 0);
        assert!(warm[0] > warm[2] + 20, "warm sunset reflection: {warm:?}");
        drop(output);
        let mut sky = world.get_mut::<AtmosphericSky3d>(camera).unwrap();
        sky.sun_direction = nara_core::Quat::from_rotation_y(0.01) * sky.sun_direction;
        for _ in 0..8 {
            let (_, report) = render.render(&world, &views).unwrap();
            assert!(!report.pass_ids(target).contains(&BAKE));
        }
        for _ in 0..8 {
            let (_, report) = render.render(&world, &views).unwrap();
            assert!(!report.pass_ids(target).contains(&BAKE));
            assert_eq!(report.work.created_buffer_calls, 0);
            assert_eq!(report.work.created_texture_calls, 0);
        }
        let mut sky = world.get_mut::<AtmosphericSky3d>(camera).unwrap();
        sky.sun_direction = nara_core::Quat::from_rotation_y(0.035) * sky.sun_direction;
        let (_, report) = render.render(&world, &views).unwrap();
        assert!(report.pass_ids(target).contains(&BAKE));
        assert_eq!(report.work.created_buffer_calls, 0);
        assert_eq!(report.work.created_texture_calls, 0);
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn shared_dual_camera_dynamic_sky_recycles_slots_without_steady_allocations() {
        let mut render = Offscreen::new(SIDE, Gpu3dPass::default());
        let mut world = World::new();
        let make_sky = |sun_angle: f32| AtmosphericSky3d {
            ibl_update_interval_frames: 1,
            sun_direction: nara_core::Quat::from_rotation_y(sun_angle)
                * AtmosphericSky3d::noon().sun_direction,
            ..AtmosphericSky3d::noon()
        };
        let main_cam = world
            .spawn((HdrSettings::linear(), Camera::pbr_3d(), make_sky(0.0)))
            .id();
        let refl_cam = world
            .spawn((HdrSettings::linear(), Camera::pbr_3d(), make_sky(0.0)))
            .id();
        let material = Material3dAsset::new(Material3dDescriptor {
            base_color: Color::WHITE,
            metallic: 1.0,
            roughness: 0.1,
            ..Default::default()
        })
        .unwrap();
        world.spawn((
            Mesh3d::from_mesh(geometry::sphere(1.0, 32, 16).unwrap()),
            StandardMaterial::from_asset(Arc::new(material)),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let other = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            render.image.extent(),
        )
        .unwrap();
        let main_view = render.camera(main_cam, 0, Vec3::NEG_Z, Vec3::Z * 3.0, 0.85);
        let refl_view = ExtractedView {
            target: RenderTarget::Image(other.image()),
            ..render.camera(refl_cam, 0, Vec3::NEG_Z, Vec3::Z * 3.0, 0.85)
        };
        let mut extracted = ExtractedViews::default();
        extracted.push(refl_view);
        extracted.push(main_view);

        // Warm up two sky states so both ping-pong atlas slots and irradiance buffers are resident.
        for angle in [0.0_f32, 0.4] {
            let sky = make_sky(angle);
            world.entity_mut(main_cam).insert(sky);
            world.entity_mut(refl_cam).insert(sky);
            render.frame += 1;
            let mut frame = RenderFrameBuilder::new(render.generation, render.frame, &extracted);
            frame.add_image(other);
            frame.add_image(render.image);
            let output = render
                .renderer
                .render_frame(&world, &frame.build().unwrap(), &[])
                .unwrap();
            render.wait(output.report.submission.clone());
            render.renderer.check_errors().unwrap();
        }

        // Subsequent transitions across both cameras must recycle orphaned slots with zero allocs.
        for angle in [0.8_f32, 1.2, 1.6, 2.0] {
            let sky = make_sky(angle);
            world.entity_mut(main_cam).insert(sky);
            world.entity_mut(refl_cam).insert(sky);
            render.frame += 1;
            let mut frame = RenderFrameBuilder::new(render.generation, render.frame, &extracted);
            frame.add_image(other);
            frame.add_image(render.image);
            let output = render
                .renderer
                .render_frame(&world, &frame.build().unwrap(), &[])
                .unwrap();
            render.wait(output.report.submission.clone());
            render.renderer.check_errors().unwrap();
            assert!(
                output
                    .report
                    .pass_ids(RenderFrameTarget::Image(other))
                    .contains(&BAKE),
                "reflection target should bake the new shared sky at angle={angle}"
            );
            assert_eq!(
                output.report.work.created_buffer_calls, 0,
                "angle={angle}: {:?}",
                output.report.work
            );
            assert_eq!(
                output.report.work.created_texture_calls, 0,
                "angle={angle}: {:?}",
                output.report.work
            );
            drop(output);

            // Next steady frame at the same angle skips baking on both targets.
            render.frame += 1;
            let mut steady = RenderFrameBuilder::new(render.generation, render.frame, &extracted);
            steady.add_image(other);
            steady.add_image(render.image);
            let steady_output = render
                .renderer
                .render_frame(&world, &steady.build().unwrap(), &[])
                .unwrap();
            render.wait(steady_output.report.submission.clone());
            render.renderer.check_errors().unwrap();
            assert!(
                !steady_output
                    .report
                    .pass_ids(RenderFrameTarget::Image(other))
                    .contains(&BAKE)
                    && !steady_output
                        .report
                        .pass_ids(RenderFrameTarget::Image(render.image))
                        .contains(&BAKE),
                "steady frame should reuse cached sky on both targets at angle={angle}"
            );
            assert_eq!(steady_output.report.work.created_buffer_calls, 0);
            assert_eq!(steady_output.report.work.created_texture_calls, 0);
        }
    }
}
