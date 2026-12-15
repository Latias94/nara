use nara_core::{Affine3A, Vec2, Vec3};
use nara_render_data::{
    HydrologyField3d, HydrologySample3d, HydrologyWaterBody3d, River3d, RiverControlPoint3d,
    Water3d,
};
use nara_scene::EnvironmentFrame3d;

#[test]
fn hydrology_stops_at_the_ribbon_endpoints() {
    let mut field = HydrologyField3d::default();
    let river = River3d::default();
    field.rebuild([&river], [], EnvironmentFrame3d::default());
    for z in [-1.0, -0.01, 8.01, 9.0] {
        for x in [0.0, 1.75] {
            assert!(field.sample_river([x, 0.0, z]).is_none());
        }
    }
    for z in [0.0, 8.0] {
        assert_eq!(
            field.sample_river([0.0, 0.0, z]).unwrap().flow_velocity,
            Vec2::Y
        );
    }
}

fn narrow_river(points: &[[f32; 2]]) -> River3d {
    River3d {
        points: points
            .iter()
            .map(|&[x, z]| RiverControlPoint3d {
                position: Vec3::new(x, 0.0, z),
                half_width: 0.25,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

#[test]
fn u_turn_is_wet_past_its_own_start_plane() {
    let river = narrow_river(&[[0.0, 0.0], [12.0, 0.0], [12.0, 5.0], [-6.0, 5.0]]);
    let mut field = HydrologyField3d::default();
    field.rebuild([&river], [], EnvironmentFrame3d::default());
    let point = river.sample(2.875).unwrap().position;
    assert!(point.x < 0.0);
    let sample = field.sample_river(point.as_dvec3().to_array()).unwrap();
    assert!((sample.bank_distance - 0.25).abs() < 1.0e-5);
    assert!(sample.flow_velocity.x < -0.95);
}

#[test]
fn switchback_covers_reaches_on_both_sides_of_its_end_planes() {
    let river = narrow_river(&[
        [0.0, 0.0],
        [9.0, 0.0],
        [9.0, 3.0],
        [-5.0, 3.0],
        [-5.0, 6.0],
        [2.0, 6.0],
    ]);
    let mut field = HydrologyField3d::default();
    field.rebuild([&river], [], EnvironmentFrame3d::default());
    for parameter in [0.25, 1.5, 2.875, 3.5, 4.5] {
        let point = river
            .sample(parameter)
            .unwrap()
            .position
            .as_dvec3()
            .to_array();
        assert!(
            field.sample_river(point).is_some(),
            "dry station {parameter}"
        );
    }
}

#[test]
fn narrow_river_preserves_exact_banks_at_two_to_the_twenty_fourth() {
    let anchor = f64::from(1_u32 << 24);
    let river = narrow_river(&[[anchor as f32, 0.0], [anchor as f32, 8.0]]);
    let mut field = HydrologyField3d::default();
    field.rebuild([&river], [], EnvironmentFrame3d::default());
    assert_eq!(
        field.river_bounds(),
        Some([[anchor - 0.25, -0.25], [anchor + 0.25, 8.25]])
    );
    for side in [-1.0, 1.0] {
        for (offset, expected) in [(0.125, Some(0.125)), (0.25, Some(0.0)), (0.375, None)] {
            let world = [anchor + side * offset, 0.0, 4.0];
            assert_eq!(
                field.sample_river(world).map(|sample| sample.bank_distance),
                expected
            );
        }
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
