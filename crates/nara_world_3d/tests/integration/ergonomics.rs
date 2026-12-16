use nara_core::{Vec2, Vec3};
use nara_render_data::RenderQualityTier;
use nara_world_3d::{
    FoliageField3d, Heightfield3dAsset, Terrain3d, VolumetricClouds3d, VolumetricGodrays3d, Water3d,
};

#[test]
fn flat_terrain_and_invalid_queries() {
    let terrain = Terrain3d::new(Heightfield3dAsset::flat(2, 2, Vec2::splat(4.0), 7.0).unwrap());
    for (x, z) in [(0., 0.), (2., -2.), (-1.99, 1.99)] {
        assert_eq!(terrain.sample_height_and_normal(x, z), Some((7., Vec3::Y)));
    }
    for bad in [-2.001, 2.001, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert_eq!(terrain.sample_normal(bad, 0.), None);
        assert_eq!(terrain.sample_height_and_normal(0., bad), None);
    }
}

#[test]
fn anisotropic_grid_preserves_both_slopes_at_edges_and_corners() {
    let terrain = Terrain3d::new(
        Heightfield3dAsset::from_fn(3, 5, Vec2::new(8., 2.), 2., |x, z| x - 1.5 * z).unwrap(),
    );
    let expected = Vec3::new(-2., 1., 3.).normalize();
    for x in [-4., -3.75, 0., 1.25, 4.] {
        for z in [-1., -0.75, 0., 0.25, 1.] {
            let (height, normal) = terrain.sample_height_and_normal(x, z).unwrap();
            assert_eq!(height, 2. * x - 3. * z);
            assert_eq!(terrain.sample_normal(x, z), Some(normal));
            assert!(normal.abs_diff_eq(expected, 1e-6));
            assert!(normal.is_normalized() && normal.y > 0.);
        }
    }
}

#[test]
fn central_difference_smooths_a_ridge_and_handles_steep_edges() {
    let field = Heightfield3dAsset::from_fn(3, 3, Vec2::splat(2.), 1., |x, _| -x.abs()).unwrap();
    assert_eq!(Terrain3d::new(field).sample_normal(0., 0.), Some(Vec3::Y));
    let steep =
        Heightfield3dAsset::new(2, 2, Vec2::ONE, 1., [-3e38, 3e38, -3e38, 3e38].into()).unwrap();
    let normal = Terrain3d::new(steep).sample_normal(0.5, 0.).unwrap();
    assert!(normal.is_normalized() && normal.y > 0. && normal.x < 0.);
}

#[test]
fn quality_scales_sampling_budgets_without_changing_the_weather() {
    let clouds = VolumetricClouds3d::default()
        .with_coverage(0.4)
        .with_ray_steps(40)
        .with_light_steps(6);
    let rays = VolumetricGodrays3d::default()
        .with_intensity(0.3)
        .with_ray_steps(32);
    let water = Water3d::default()
        .with_subdivisions(64)
        .with_ssr_strength(0.2);
    let field = Heightfield3dAsset::flat(2, 2, Vec2::ONE, 0.).unwrap();
    let grass = FoliageField3d::new(field.into())
        .with_view_distance(100.)
        .with_lod_distance(40.)
        .with_spacing(0.5)
        .with_max_blades(1000)
        .with_cast_shadows(false);
    for (index, tier) in RenderQualityTier::ALL.into_iter().enumerate() {
        let clouds = clouds.with_quality_tier(tier);
        assert_eq!(clouds.coverage, 0.4);
        assert_eq!(clouds.ray_steps, [20, 30, 40, 60][index]);
        assert_eq!(clouds.light_steps, [3, 5, 6, 9][index]);
        assert_eq!(clouds.resolution_scale, [0.25, 0.375, 0.5, 0.75][index]);
        let rays = rays.with_quality_tier(tier);
        assert_eq!(rays.enabled, tier.godrays_enabled());
        assert_eq!(rays.ray_steps, tier.godrays_ray_steps());
        assert_eq!(rays.resolution_scale, tier.godrays_resolution_scale());
        assert_eq!(rays, rays.with_quality_tier(tier).sanitized());
        assert_eq!(
            rays,
            rays.with_quality_tier(RenderQualityTier::Low)
                .with_quality_tier(tier)
        );
        assert_eq!(rays.intensity, 0.3);
        let water = water.with_quality_tier(tier);
        assert_eq!(water.subdivisions, [32, 48, 64, 96][index]);
        assert_eq!(water.ssr_strength, 0.2);
        let settings = grass.clone().with_quality_tier(tier).settings;
        assert_eq!(settings.max_blades, [350, 650, 1000, 1250][index]);
        assert_eq!(settings.view_distance, [50., 75., 100., 125.][index]);
        assert_eq!(settings.lod_distance, [20., 30., 40., 50.][index]);
        assert!((settings.spacing.powi(2) * tier.foliage_density_scale() - 0.25).abs() < 1e-6);
        assert!(!settings.cast_shadows);
    }
}

#[test]
fn foliage_scaling_keeps_extreme_distances_finite() {
    let field = FoliageField3d::new(
        Heightfield3dAsset::flat(2, 2, Vec2::ONE, 0.)
            .unwrap()
            .into(),
    );
    for value in [f32::MAX, 3e38, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        for tier in RenderQualityTier::ALL {
            let mut baseline = field
                .clone()
                .with_view_distance(value)
                .with_lod_distance(value)
                .with_spacing(value);
            baseline.settings.shadow_distance = Some(value);
            let scaled = baseline.with_quality_tier(tier).settings;
            assert!((0.1..=100_000.).contains(&scaled.view_distance));
            assert!((0.0..=scaled.view_distance).contains(&scaled.lod_distance));
            assert!((0.1..=scaled.view_distance).contains(&scaled.shadow_distance.unwrap()));
            assert!(scaled.spacing.is_finite() && scaled.spacing >= 0.01);
            if value.is_finite() {
                assert_eq!(scaled.view_distance, 100_000.);
            }
        }
    }
}

#[test]
fn terrain_differences_preserve_fractional_slopes_above_large_altitudes() {
    let flat = Terrain3d::new(Heightfield3dAsset::flat(3, 4, Vec2::new(7., 5.), 3e38).unwrap());
    assert_eq!(flat.sample_normal(1.3, -1.7), Some(Vec3::Y));
    let base = 8_388_608.;
    let terrain = Terrain3d::new(
        Heightfield3dAsset::new(
            2,
            3,
            Vec2::new(2., 1.),
            1.,
            [base, base + 1., base + 2., base + 2., base + 3., base + 4.].into(),
        )
        .unwrap(),
    );
    for (x, z) in [(-0.75, -0.25), (0.75, 0.25), (0., 0.), (1., 0.5)] {
        let (height, normal) = terrain.sample_height_and_normal(x, z).unwrap();
        assert_eq!(Some(height), terrain.sample_height(x, z));
        assert!(
            normal.abs_diff_eq(Vec3::new(-1., 1., -2.).normalize(), 1e-6),
            "{normal:?}"
        );
    }
}

#[test]
fn subnormal_terrain_extents_keep_a_nonzero_grid_step() {
    let terrain = Terrain3d::new(
        Heightfield3dAsset::new(
            2,
            3,
            Vec2::new(f32::from_bits(1), 1.),
            1.,
            [0., 1., 2., 0., 1., 2.].into(),
        )
        .unwrap(),
    );
    let (height, normal) = terrain.sample_height_and_normal(0., 0.).unwrap();
    assert_eq!(height, 1.);
    assert!(normal.is_normalized() && normal.y > 0. && normal.x == -1.);
}
