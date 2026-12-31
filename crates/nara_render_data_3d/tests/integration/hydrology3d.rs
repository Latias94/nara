use nara_core::{Affine3A, Vec2, Vec3};
use nara_render_data_3d::{
    HydrologyField3d, HydrologySample3d, HydrologyWaterBody3d, River3d, RiverControlPoint3d,
    Water3d,
};
use nara_scene::EnvironmentFrame3d;

#[test]
fn dry_volumes_follow_affine_transforms_layers_and_world_rebases() {
    use nara_core::Quat;
    use nara_render_data::RenderLayers;
    use nara_render_data_3d::{WaterExclusion3d, WaterExclusionShape3d};
    let transform = Affine3A::from_scale_rotation_translation(
        Vec3::new(2.0, 1.5, 0.5),
        Quat::from_rotation_x(0.45),
        Vec3::new(0.0, -0.25, 3.0),
    );
    let origin = [1.0e9, 0.0, -1.0e9];
    let point = |local| {
        let p = transform.transform_point3(local).to_array();
        std::array::from_fn(|i| origin[i] + f64::from(p[i]))
    };
    let mut field = HydrologyField3d::default();
    field.rebuild(
        [],
        [HydrologyWaterBody3d {
            water: Water3d::default()
                .with_infinite_ocean(true)
                .with_wave_amplitude(0.0),
            world_from_local: Affine3A::IDENTITY,
            origin_offset: origin,
            seconds: 0.0,
            wind: None,
        }],
        EnvironmentFrame3d::default(),
    );
    let mut volume = WaterExclusion3d::default();
    let inverse = transform.inverse();
    let center = point(Vec3::ZERO);
    let corner = point(Vec3::new(0.8, 0.0, 0.8));
    field.set_exclusions(origin, [(volume, inverse)]);
    assert!(field.is_excluded(corner));
    assert!(field.sample(center).is_none());
    assert!(field.sample_mean_water(center).is_none());
    assert!(field.sample_with_vertical_speed(center).is_none());
    assert!(field.sample(point(Vec3::Y * 1.01)).is_some());
    volume.shape = WaterExclusionShape3d::Cylinder {
        radius: 1.0,
        half_height: 1.0,
    };
    field.set_exclusions(origin, [(volume, inverse)]);
    assert!(!field.is_excluded(corner));
    assert!(field.is_excluded(center));
    assert!(!volume.contains_world_point(Vec3::ZERO, Affine3A::from_scale(Vec3::ZERO)));
    assert!(!volume.contains_world_point(Vec3::ZERO, Affine3A::from_translation(Vec3::NAN)));
    volume.render_layers = RenderLayers::layer(1);
    field.set_exclusions(origin, [(volume, inverse)]);
    assert!(field.sample(center).unwrap().submerged);
    volume.enabled = false;
    field.set_exclusions(origin, [(volume, inverse)]);
    assert!(!field.is_excluded(center));
}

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
        nara_render_data_3d::WaterWaveModel::Gerstner,
        nara_render_data_3d::WaterWaveModel::FftSpectrum(
            nara_render_data_3d::OceanSpectrumConfig::default(),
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

#[test]
fn prepared_ocean_reuses_one_spectrum_for_a_thousand_field_probes() {
    use nara_render_data_3d::{OceanSpectrumConfig, WaterWaveModel};
    let body = HydrologyWaterBody3d {
        water: Water3d::default()
            .with_infinite_ocean(true)
            .with_wave_model(WaterWaveModel::FftSpectrum(OceanSpectrumConfig::default())),
        world_from_local: Affine3A::IDENTITY,
        origin_offset: [0.0; 3],
        seconds: 12.5,
        wind: None,
    };
    let positive = HydrologyWaterBody3d {
        water: Water3d::default(),
        ..body
    };
    let mirrored = HydrologyWaterBody3d {
        water: Water3d::default().with_size(-positive.water.size),
        ..body
    };
    let point = [1.25, 0.0, 2.0];
    assert_eq!(
        positive.evaluate(point).unwrap(),
        mirrored.evaluate(point).unwrap()
    );
    let mut field = HydrologyField3d::default();
    field.rebuild([], [body], EnvironmentFrame3d::default());
    let expected = body.evaluate([0.0; 3]).unwrap().0;
    assert_eq!(field.sample([0.0; 3]), Some(expected));
    let allocations = super::DECODE_ALLOCATIONS.with(|count| {
        count.set(Some(0));
        for i in 0..1000 {
            let sample = field.sample([i as f64 * 0.02, 0.0, 0.5]).unwrap();
            assert!(sample.surface_y.is_finite());
        }
        count.take().unwrap()
    });
    assert_eq!(allocations, 0);
    for scale in [Vec3::new(0., 1., 1.), Vec3::new(1., 1., 0.)] {
        let singular = HydrologyWaterBody3d {
            world_from_local: Affine3A::from_scale(scale),
            ..body
        };
        assert!(singular.evaluate([0.0; 3]).is_none());
    }
}

#[test]
fn frozen_river_includes_freeboard_only_in_surface_queries() {
    let mut river = River3d::default();
    for p in &mut river.points {
        p.flow_speed = 0.0;
        p.bed_depth = 0.4;
    }
    let mut frame = EnvironmentFrame3d {
        temperature_c: -16.0,
        ..Default::default()
    };
    frame.surface_targets.frost = 1.;
    let mut field = HydrologyField3d::default();
    field.rebuild([&river], [], frame);
    let at = [0., 0.001, 4.];
    let mean = field.sample_mean_water(at).unwrap();
    let frozen = field.sample_river(at).unwrap();
    assert!(frozen.submerged && !mean.submerged);
    assert_eq!(
        frozen.surface_y,
        mean.surface_y
            + f64::from(mean.ice_thickness) * f64::from(HydrologySample3d::ICE_FREEBOARD_RATIO)
    );
    assert_eq!(Some(frozen), field.sample(at));
    assert_eq!(field.sample_river([0., f64::NAN, 4.]), None);
}
