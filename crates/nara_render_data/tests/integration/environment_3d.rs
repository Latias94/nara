use std::mem::{align_of, offset_of, size_of};

use nara_core::Vec2;
use nara_render_data::GlobalShaderParams;
use nara_scene::{
    EnvironmentFrame3d, EnvironmentHistory3d, SurfaceAccumulationTargets3d, WorldWind3d,
};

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
