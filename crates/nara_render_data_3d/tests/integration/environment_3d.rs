use std::mem::{align_of, offset_of, size_of};

use nara_core::{Vec2, Vec3};
use nara_render_data::GlobalShaderParams;
use nara_render_data_3d::AtmosphericSky3d;
use nara_scene::spatial::Transform;
use nara_scene::spatial::wind3d::EnvironmentSnapshot3d;
use nara_scene::{
    EnvironmentFrame3d, EnvironmentHistory3d, SurfaceAccumulationTargets3d, WindPhase3d,
    WorldWind3d,
};

#[test]
fn atmospheric_sun_points_back_along_the_directional_light() {
    let to_sun = Vec3::new(2.0, 3.0, -1.0).normalize();
    let light = Transform::from_looking_to(Vec3::new(4.0, 10.0, 5.0), -to_sun, Vec3::Y)
        .unwrap()
        .with_scale(Vec3::splat(2.0));
    let sky = AtmosphericSky3d::from_directional_light_transform(&light);
    assert!(sky.sun_direction.abs_diff_eq(to_sun, 1e-6));
    assert_eq!(
        sky,
        AtmosphericSky3d {
            sun_direction: light.back(),
            ..AtmosphericSky3d::default()
        }
    );
}

#[test]
fn global_shader_params_packs_six_aligned_wgsl_vec4_lanes() {
    assert_eq!(align_of::<GlobalShaderParams>(), 16);
    assert_eq!(size_of::<GlobalShaderParams>(), 96);
    assert_eq!(
        [
            offset_of!(GlobalShaderParams, wind),
            offset_of!(GlobalShaderParams, wind_motion),
            offset_of!(GlobalShaderParams, wind_tile),
            offset_of!(GlobalShaderParams, climate_weights),
            offset_of!(GlobalShaderParams, environment_scalars),
            offset_of!(GlobalShaderParams, surface_targets),
        ],
        [0, 16, 32, 48, 64, 80]
    );
    let mut frame = EnvironmentFrame3d::from_cyclic_phase(2.5);
    frame.temperature_c = -12.0;
    frame.moisture = 0.75;
    frame.precipitation = 0.125;
    frame.surface_targets = SurfaceAccumulationTargets3d {
        snow: 0.5,
        wetness: 0.25,
        litter: 0.125,
        frost: 1.0,
    };
    let shader = GlobalShaderParams::from_environment(&frame, [0.0; 3]);
    assert_eq!(shader.climate_weights, [0.0, 0.0, 0.5, 0.5]);
    assert_eq!(shader.environment_scalars, [2.5, -12.0, 0.75, 0.125]);
    assert_eq!(shader.surface_targets, [0.5, 0.25, 0.125, 1.0]);
}

#[test]
fn shader_handoff_preserves_continuous_wind_and_a_shared_world_tile() {
    let wind = WorldWind3d {
        direction: Vec2::X,
        speed: 2.0,
        noise_scale: 64.0,
        ..Default::default()
    };
    let mut history = EnvironmentHistory3d::new(EnvironmentFrame3d {
        wind,
        ..Default::default()
    });
    history.advance(10_000.0);
    let origin = [1.0e10, 70.0, 100.0];
    let old = GlobalShaderParams::from_environment(history.current(), origin);
    assert_eq!(GlobalShaderParams::new(wind, 10_000.0, origin), old);
    let mut frame = *history.current();
    frame.wind.speed = 8.0;
    frame.wind.gust_frequency = 3.0;
    history.advance_with(frame, 0.25);
    let current = GlobalShaderParams::from_environment(history.current(), origin);
    let second_view =
        GlobalShaderParams::from_environment(history.current(), [origin[0] + 64.0, 0.0, origin[2]]);
    assert_eq!(old.wind_tile[0] - current.wind_tile[0], 2.0 / 64.0);
    assert_eq!(current, second_view);
    assert_eq!(history.previous().wind.speed, 2.0);
}

#[test]
fn integrated_tree_gust_does_not_snap_when_frequency_changes() {
    let mut wind = WorldWind3d {
        gust_frequency: 0.25,
        ..Default::default()
    };
    let phase = WindPhase3d::at_time(&wind, 9.0);
    let original = EnvironmentSnapshot3d::resolve(None, Some(&phase), || Some(wind));
    let before = GlobalShaderParams::from_environment(&original.current(50.0), [0.0; 3]);
    wind.gust_frequency = 1.5;
    let changed = EnvironmentSnapshot3d::resolve(None, Some(&phase), || Some(wind));
    let after = GlobalShaderParams::from_environment(&changed.current(50.0), [0.0; 3]);
    assert_eq!(before, after);
    assert_eq!(after.wind_motion[0], 0.25);
    let mut advanced = phase;
    advanced.advance(&wind, 0.125);
    let mut history = EnvironmentHistory3d::new(original.current(50.0));
    history.advance_with(changed.current(50.0), 0.125);
    let standalone = EnvironmentSnapshot3d::resolve(None, Some(&advanced), || Some(wind));
    let unified = EnvironmentSnapshot3d::resolve(Some(&history), Some(&phase), || unreachable!());
    let current = GlobalShaderParams::from_environment(&unified.current(50.0), [0.0; 3]);
    assert_eq!(
        current,
        GlobalShaderParams::from_environment(&standalone.current(50.0), [0.0; 3])
    );
    assert_eq!(current.wind_motion[0], 0.4375);
}
