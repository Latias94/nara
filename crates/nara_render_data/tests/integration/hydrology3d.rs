use nara_core::{Affine3A, Vec2, Vec3};
use nara_render_data::{
    HydrologyField3d, HydrologySample3d, HydrologyWaterBody3d, River3d, Water3d,
};
use nara_scene::EnvironmentFrame3d;

#[test]
fn hydrology_stops_at_the_ribbon_endpoints() {
    let mut field = HydrologyField3d::default();
    let river = River3d::default();
    field.rebuild([&river], [], EnvironmentFrame3d::default());
    for z in [-1.0, 9.0] {
        assert!(field.sample_river([0.0, 0.0, z]).is_none());
    }
    for z in [0.0, 8.0] {
        assert_eq!(
            field.sample_river([0.0, 0.0, z]).unwrap().flow_velocity,
            Vec2::Y
        );
    }
}

#[test]
fn hydrology_skips_subnormal_xz_segments() {
    let mut field = HydrologyField3d::default();
    let mut river = River3d::default();
    river.points[1].position = Vec3::new(0.0, 1.0, 1.0e-24);
    field.rebuild([&river], [], EnvironmentFrame3d::default());
    assert!(field.river_bounds().is_none());
    assert!(field.sample_river([0.0, 0.0, 0.0]).is_none());

    let mut valid = River3d::default();
    valid.points[0].position.x = 4.0;
    valid.points[1].position.x = 4.0;
    field.rebuild([&river, &valid], [], EnvironmentFrame3d::default());
    let sample = field.sample_river([4.0, 0.0, 4.0]).unwrap();
    assert!(sample.surface_y.is_finite() && sample.flow_velocity.is_finite());
}

#[test]
fn winter_wave_thickness_matches_the_calm_gpu_field_and_attenuates_buoyancy() {
    let mut frame = EnvironmentFrame3d {
        temperature_c: -16.0,
        ..Default::default()
    };
    frame.surface_targets.frost = 1.0;
    let mut field = HydrologyField3d::default();
    let point = [0.0, 0.0, 2.0];
    for wave_model in [
        nara_render_data::WaterWaveModel::Gerstner,
        nara_render_data::WaterWaveModel::FftSpectrum(
            nara_render_data::OceanSpectrumConfig::default(),
        ),
    ] {
        let body = HydrologyWaterBody3d {
            water: Water3d {
                size: Vec2::splat(5.0),
                wave_amplitude: 0.12,
                wave_model,
                ..Default::default()
            },
            world_from_local: Affine3A::IDENTITY,
            origin_offset: [0.0; 3],
            seconds: 2.75,
            wind: None,
        };
        let (animated, wave) = body.evaluate(point).unwrap();
        assert!(animated.flow_velocity.length() > 0.01);
        assert!(animated.surface_y.abs() > 0.001);
        field.rebuild([], [body.calm()], frame);
        let gpu = field.sample_mean_water(point).unwrap();
        field.rebuild([], [body], frame);
        let (cpu, vertical_speed) = field.sample_with_vertical_speed(point).unwrap();
        assert_eq!(cpu.ice_thickness, gpu.ice_thickness);
        assert!(gpu.ice_thickness > 0.0);
        let transmission = 1.0 - (gpu.ice_thickness / 0.18).clamp(0.0, 1.0);
        assert!(transmission > 0.0 && transmission < 1.0);
        let freeboard =
            f64::from(gpu.ice_thickness) * f64::from(HydrologySample3d::ICE_FREEBOARD_RATIO);
        let expected = gpu.surface_y
            + (animated.surface_y - gpu.surface_y) * f64::from(transmission)
            + freeboard;
        assert!((cpu.surface_y - expected).abs() < 1.0e-9);
        assert_eq!(vertical_speed, wave.velocity.y * transmission);
    }
}
