use super::*;
use nara_asset::image::ImageAsset;
use std::sync::Arc;

#[test]
fn local_light_falloff_matches_the_shader_inside_and_outside_the_cone() {
    let range = 0.25;
    let color = Vec3::ONE;
    let layers = RenderLayers::DEFAULT;
    let point = Light::local(Vec3::ZERO, range, color, None, layers, false).unwrap();
    let near = point.samples_at(Vec3::X * 0.05).next().unwrap().radiance;
    let expect = (1.0_f32 - (0.05_f32 / range).powi(4)).powi(2) / 0.01;
    assert!((near.x - expect).abs() < 1e-4);
    assert!(point.samples_at(Vec3::X * range).next().is_none());

    let (inner, outer) = (0.2_f32, 0.6_f32);
    let spot = Light::local(
        Vec3::ZERO,
        range,
        color,
        Some((Vec3::X, inner, outer)),
        layers,
        false,
    )
    .unwrap();
    let angle = 0.4_f32;
    let sample = Vec3::new(angle.cos(), angle.sin(), 0.0) * 0.05;
    let penumbra = spot.samples_at(sample).next().unwrap().radiance;
    let ramp = (angle.cos() - outer.cos()) / (inner.cos() - outer.cos());
    assert!((penumbra.x - expect * ramp.powi(2)).abs() < 2e-4);
    assert!(spot.samples_at(Vec3::Y * 0.05).next().is_none());
}

#[test]
fn cookie_uvs_filter_linear_rgb_with_shader_addressing() {
    use nara_asset::image::{ImageColorSpace, ImageExtent, ImageFormat};
    use nara_core::{Affine3A, Color};
    use nara_render_data_3d::LightCookie3d;

    use super::super::light::Cookie;

    let image = Arc::new(
        ImageAsset::new(
            ImageExtent::new(2, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            vec![128, 0, 0, 0, 0, 255, 0, 255],
        )
        .unwrap(),
    );
    let cookie = |component| Cookie::new(Arc::clone(&image), &component, Affine3A::IDENTITY);
    let red = Vec3::X * Color::from_srgb_u8(128, 0, 0, 255).r;
    let directional = Light::directional(Vec3::NEG_Z, Vec3::ONE, RenderLayers::DEFAULT, false)
        .with_cookie(cookie(LightCookie3d {
            directional_tile_size: Vec2::splat(2.0),
            uv_scale: Vec2::new(-1.0, 1.0),
            intensity: 0.5,
            ..Default::default()
        }));
    let filtered = |origin| directional.samples_at(origin).next().unwrap().radiance;
    assert!(filtered(Vec3::ZERO).abs_diff_eq(Vec3::ONE.lerp((red + Vec3::Y) * 0.5, 0.5), 1e-6));
    let green = Vec3::ONE.lerp(Vec3::Y, 0.5);
    assert_eq!(filtered(Vec3::NEG_X * 0.5), green);
    assert_eq!(filtered(Vec3::X * 1.5), green);

    for (cone, expected) in [(None, red), (Some((Vec3::NEG_Z, 0.25, 0.5)), Vec3::ZERO)] {
        let light = Light::local(
            Vec3::ZERO,
            5.0,
            Vec3::ONE,
            cone,
            RenderLayers::DEFAULT,
            false,
        )
        .unwrap();
        let original = light.samples_at(Vec3::NEG_Z).next().unwrap().radiance;
        let projected = light.with_cookie(cookie(LightCookie3d {
            uv_offset: Vec2::X * 1.5,
            ..Default::default()
        }));
        let filtered = projected.samples_at(Vec3::NEG_Z).next().unwrap().radiance;
        assert!(filtered.abs_diff_eq(original * expected, 1e-6));
    }
}

#[test]
fn direct_light_walk_polls_even_when_all_lights_are_filtered_out() {
    let lights = (0..80)
        .map(|_| Light::directional(Vec3::NEG_Z, Vec3::ONE, RenderLayers::DEFAULT, false))
        .collect();
    let tracer = Tracer::new(Vec::new(), lights, Vec::new(), (1, 1, true), 1, &|| false).unwrap();
    let polls = std::cell::Cell::new(0);
    let stop = || {
        polls.set(polls.get() + 1);
        polls.get() == 2
    };
    let result = tracer.probe_direct(
        Vec3::ZERO,
        RenderLayers::NONE,
        RenderLayers::NONE,
        &stop,
        |_| panic!(),
    );
    assert!(matches!(result, Err(BakeError::Interrupted)));
}

#[test]
fn unbounded_gltf_and_overflowing_extents_bypass_the_local_tree() {
    let layers = RenderLayers::DEFAULT;
    let local =
        |position, range| Light::local(position, range, Vec3::ONE, None, layers, false).unwrap();
    let tracer = Tracer::new(
        vec![],
        vec![
            local(Vec3::ZERO, f32::MAX),
            local(Vec3::splat(f32::MAX), 10.),
            local(Vec3::ZERO, 4.),
        ],
        vec![],
        (1, 0, true),
        1,
        &|| false,
    )
    .unwrap();
    assert_eq!(tracer.global, [0, 1]);
    assert_eq!(tracer.local, [2]);
    let sample = tracer.lights[0].samples_at(Vec3::X).next().unwrap();
    assert_eq!(sample.distance, 1.);
    assert_eq!(sample.radiance, Vec3::ONE);
}

#[test]
fn sh_repair_zeros_invalid_lanes_and_preserves_signed_lobes() {
    let mut bands = [Vec3::new(f32::NAN, -2., f32::MAX); 4];
    bands[3] = Vec3::new(f32::INFINITY, f32::NEG_INFINITY, -f32::MAX);
    sanitize_bands(&mut bands);
    assert_eq!(bands[0], Vec3::Z * nara_core::MAX_HALF_FLOAT);
    assert_eq!(bands[1], Vec3::new(0., -2., nara_core::MAX_HALF_FLOAT));
    assert_eq!(bands[3], Vec3::NEG_Z * nara_core::MAX_HALF_FLOAT);
}

#[test]
fn probe_and_cube_bound_accumulated_ambient_per_channel() {
    let layers = RenderLayers::DEFAULT;
    let ambient = vec![(
        layers,
        Vec3::new(f32::NAN, f32::INFINITY, nara_core::MAX_HALF_FLOAT),
    )];
    let tracer = Tracer::new(vec![], vec![], ambient, (1, 0, true), 1, &|| false).unwrap();
    let sh = tracer
        .probe(Vec3::ZERO, 0, layers, layers, &Environment::None, &|| false)
        .unwrap();
    assert_eq!(sh.coefficients()[0], [0., 0., nara_core::MAX_HALF_FLOAT]);
    assert!(
        sh.coefficients()
            .iter()
            .flatten()
            .all(|v| v.is_finite() && v.abs() <= nara_core::MAX_HALF_FLOAT)
    );
    let cube = tracer
        .ambient_cube(Vec3::ZERO, 0, layers, layers, &Environment::None, &|| false)
        .unwrap();
    assert_eq!(cube, [Vec3::Z * nara_core::MAX_HALF_FLOAT; 6]);
}
