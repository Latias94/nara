//! Independent analytical checks for the CPU texture pipeline.
#![forbid(unsafe_code)]
use nara_asset_formats::image::{ImageAsset, ImageColorSpace, ImageFormat};
use nara_core::{Color, Vec2};
use nara_texture_gen::{noise::*, sdf::*, *};
use std::f64::consts::TAU;

fn linear(image: &ImageAsset) -> &[u8] {
    assert_eq!(image.format(), ImageFormat::Rgba8);
    assert_eq!(image.color_space(), ImageColorSpace::Linear);
    image.pixels()
}

#[test]
fn analytical_uv_derivatives_match_every_texel() {
    const A: f64 = 0.31;
    const B: f64 = 0.17;
    const S: f64 = 1.3;
    let field = Field2d::from_fn(256, 256, |u, v| {
        (A * (TAU * f64::from(u)).sin() + B * (TAU * f64::from(v)).cos()) as f32
    })
    .unwrap();
    let image = height_to_normal(&field, S as f32, WrapMode::Repeat).unwrap();
    let pixels = linear(&image);
    assert_eq!(pixels.len(), 256 * 256 * 4);
    for (i, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let u = ((i % 256) as f64 + 0.5) / 256.;
        let v = ((i / 256) as f64 + 0.5) / 256.;
        let x = -S * A * TAU * (TAU * u).cos();
        let y = S * B * TAU * (TAU * v).sin();
        let norm = (x * x + y * y + 1.).sqrt();
        let squared_error = [x, y, 1.]
            .iter()
            .zip(pixel)
            .map(|(expected, &byte)| {
                let actual = f64::from(byte) * 2. / 255. - 1.;
                (actual - expected / norm).powi(2)
            })
            .sum::<f64>();
        assert!(squared_error.sqrt() <= 2. / 255., "pixel {i}: {pixel:?}");
        assert_eq!(pixel[3], 255);
    }
}

fn config(seed: u32) -> Fbm {
    Fbm {
        period_x: 7,
        period_y: 11,
        octaves: 5,
        lacunarity: 2,
        gain: 0.5,
        seed,
    }
}
fn samples(u: f64, v: f64, seed: u32) -> ([f32; 7], u32) {
    let site = periodic_worley(u, v, 7, 11, seed);
    assert!(site.f1 >= 0. && site.f2 >= site.f1);
    (
        [
            periodic_value(u, v, 7, 11, seed),
            periodic_gradient(u, v, 7, 11, seed),
            periodic_fbm(u, v, config(seed)),
            periodic_ridged_fbm(u, v, config(seed)),
            site.f1,
            site.f2,
            site.edge_distance(),
        ],
        site.cell_id,
    )
}
#[test]
fn periodic_shifts_and_continuous_seams() {
    let mut worst = 0.0f32;
    for i in 0..257 {
        let u = i as f64 / 257.;
        let v = ((i * 103) % 257) as f64 / 257.;
        for (x, y, a, b) in [
            (u, v, u + 1., v),
            (u, v, u, v + 1.),
            (u, v, u - 3., v + 5.),
            (0., v, 1., v),
            (u, 0., u, 1.),
            (1e-9, v, 1. - 1e-9, v),
            (u, 1e-9, u, 1. - 1e-9),
        ] {
            let (s, id) = samples(x, y, u32::MAX);
            let (t, other) = samples(a, b, u32::MAX);
            assert_eq!(id, other);
            for (left, right) in s.into_iter().zip(t) {
                assert!(left.is_finite() && right.is_finite());
                worst = worst.max((left - right).abs());
            }
        }
    }
    assert!(worst <= 1e-6, "largest seam or shift error {worst}");
}
#[test]
fn every_noise_channel_varies_across_sites_and_seeds() {
    let mut sum = [0.; 7];
    let mut square = [0.; 7];
    let mut difference = [0.; 7];
    for i in 0..1024 {
        let u = (f64::from(i % 32) + 0.5) / 32.;
        let v = (f64::from(i / 32) + 0.5) / 32.;
        let (a, _) = samples(u, v, 13);
        let (b, _) = samples(u, v, 359);
        for j in 0..7 {
            sum[j] += a[j];
            square[j] += a[j] * a[j];
            difference[j] += (a[j] - b[j]).powi(2);
        }
    }
    for j in 0..7 {
        assert!(
            square[j] / 1024. - (sum[j] / 1024.).powi(2) > 0.001,
            "constant channel {j}"
        );
        assert!(difference[j] / 1024. > 0.001, "unseeded channel {j}");
    }
}
#[test]
fn octave_controls_and_lattice_corners_have_known_values() {
    let (u, v) = (0.125, 0.375);
    let params = Fbm {
        octaves: 2,
        lacunarity: 3,
        gain: 0.25,
        ..config(9)
    };
    let first = periodic_gradient(u, v, 7, 11, 9);
    let second = periodic_gradient(u, v, 21, 33, 10);
    let expected = (first + 0.25 * second) / 1.25;
    assert!((periodic_fbm(u, v, params) - expected).abs() < 1e-6);
    let ridge = |x: f32| (1. - x.abs()).powi(2);
    let expected = (ridge(first) + 0.25 * ridge(second)) / 1.25;
    assert!((periodic_ridged_fbm(u, v, params) - expected).abs() < 1e-6);
    assert_eq!(periodic_gradient(u, v, 8, 16, 9), 0.);
    assert_eq!(periodic_value(u, v, 8, 16, 9), hash_unit(1, 6, 9));
}

#[test]
fn worley_matches_brute_force_periodic_site_distances() {
    for (w, h) in [(1, 1), (2, 5), (9, 3)] {
        for i in 0..61 {
            let u = f64::from(i) / 61.;
            let v = 1. - u;
            let mut distances = Vec::new();
            for y in -3..h + 3 {
                for x in -3..w + 3 {
                    let seed = |s| {
                        f64::from(hash_unit(
                            i32::rem_euclid(x, w) as u32,
                            i32::rem_euclid(y, h) as u32,
                            s,
                        ))
                    };
                    let dx = u * f64::from(w) - f64::from(x) - 0.2 - 0.6 * seed(42);
                    let dy = v * f64::from(h) - f64::from(y) - 0.2 - 0.6 * seed(44);
                    distances.push(dx.hypot(dy));
                }
            }
            distances.sort_by(f64::total_cmp);
            let site = periodic_worley(u, v, w as u32, h as u32, 42);
            assert!((f64::from(site.f1) - distances[0]).abs() < 1e-6);
            assert!((f64::from(site.f2) - distances[1]).abs() < 1e-6);
        }
    }
}
#[test]
fn stripe_counts_preserve_float_bits_and_normal_bytes() {
    let evaluate = |threads| {
        let make = |seed| {
            Field2d::from_fn_threads(137, 83, threads, |u, v| periodic_fbm(u, v, config(seed)))
                .unwrap()
        };
        let base = make(12);
        let warped = base
            .domain_warp(&make(85), &make(8), 0.06, WrapMode::Repeat)
            .unwrap();
        let result = warped
            .gaussian_blur_separable(3, 1.3, WrapMode::Repeat)
            .unwrap()
            .normalize()
            .unwrap();
        let mut hash = blake3::Hasher::new();
        for f in [&base, &warped, &result] {
            for value in f.values() {
                hash.update(&value.to_le_bytes());
            }
        }
        hash.update(linear(
            &height_to_normal(&result, 0.2, WrapMode::Repeat).unwrap(),
        ));
        hash.finalize()
    };
    let reference = evaluate(1);
    for threads in [4, 8] {
        assert_eq!(reference, evaluate(threads));
    }
}
#[test]
fn dimensions_rejected_before_evaluation_or_allocation() {
    for (w, h) in [
        (0, 0),
        (1, 0),
        (0, 17),
        (16384, 16384),
        (8193, 1),
        (1, 8193),
        (4096, 4097),
        (8192, 2049),
        (u32::MAX, u32::MAX),
    ] {
        assert!(
            matches!(Field2d::from_fn_threads(w,h,4,|_,_|panic!("invalid tile evaluated")),Err(TextureGenError::InvalidDimensions{width,height}) if (width,height)==(w,h))
        );
        assert!(matches!(
            Canvas2d::new(w, h),
            Err(TextureGenError::InvalidDimensions { .. })
        ));
    }
    assert_eq!(
        TileDomain::new(8192, 2048, WrapMode::Repeat)
            .unwrap()
            .pixel_count(),
        16 * 1024 * 1024
    );
}
#[test]
fn packed_channels_are_linear_straight_and_aligned() {
    let ao = Field2d::new(2, 1, 0.25).unwrap();
    let roughness = Field2d::from_fn(2, 1, |u, _| u).unwrap();
    let metallic = Field2d::new(2, 1, 0.5).unwrap();
    let orm = PackedOrm {
        ao: Some(&ao),
        roughness: &roughness,
        metallic: Some(&metallic),
    }
    .pack()
    .unwrap();
    assert_eq!(linear(&orm), [64, 64, 128, 255, 64, 191, 128, 255]);
    let defaults = PackedOrm {
        ao: None,
        roughness: &roughness,
        metallic: None,
    }
    .pack()
    .unwrap();
    assert_eq!(linear(&defaults), [255, 64, 0, 255, 255, 191, 0, 255]);
    let mut canvas = Canvas2d::new(2, 1).unwrap();
    canvas.fill_color(Color::rgba(0.1, 0.5, 0.8, 0.));
    let spec = pack_specular_roughness_2d(&canvas, &roughness).unwrap();
    assert_eq!(linear(&spec), [26, 128, 204, 64, 26, 128, 204, 191]);
    let wrong = Field2d::new(1, 2, 0.).unwrap();
    assert!(pack_specular_roughness_2d(&canvas, &wrong).is_err());
    assert!(
        PackedOrm {
            ao: Some(&wrong),
            roughness: &roughness,
            metallic: None
        }
        .pack()
        .is_err()
    );
}
#[cfg(feature = "render-data")]
#[test]
fn light_surface_keeps_exact_inline_assets_and_parameters() {
    let field = Field2d::new(1, 1, 0.75).unwrap();
    let normal = height_to_normal(&field, 1., WrapMode::Clamp).unwrap();
    let mut canvas = Canvas2d::new(1, 1).unwrap();
    canvas.fill_color(Color::CYAN);
    let spec = pack_specular_roughness_2d(&canvas, &field).unwrap();
    let mask = field.to_height_alpha_image().unwrap();
    let surface = pack_light_surface_2d(normal, spec, mask, 1.5, Color::YELLOW, 0.35);
    for (slot, expected) in [
        (surface.normal_map, [128, 128, 255, 255]),
        (surface.specular_roughness_map, [0, 255, 255, 191]),
        (surface.mask_map, [255, 255, 255, 191]),
    ] {
        assert_eq!(linear(slot.unwrap().inline_asset().unwrap()), expected);
    }
    assert_eq!(
        (surface.normal_scale, surface.specular, surface.roughness),
        (1.5, Color::YELLOW, 0.35)
    );
}
#[test]
fn circle_bevel_faces_outward_with_green_up_and_flat_interior() {
    let alpha = Field2d::from_sdf(65, 65, |p| sd_circle(p - Vec2::splat(32.5), 20.25))
        .unwrap()
        .coverage_mask(1.)
        .unwrap();
    let normal = alpha_to_bevel_normal(&alpha, 4., 1.5).unwrap();
    let pixels = linear(&normal);
    let at = |x: usize, y: usize| &pixels[(y * 65 + x) * 4..][..4];
    assert_eq!(at(32, 32), [128, 128, 255, 255]);
    assert_eq!(at(0, 0), [128, 128, 255, 255]);
    assert!(at(12, 32)[0] < 70 && at(52, 32)[0] > 185);
    assert!(at(32, 12)[1] > 185 && at(32, 52)[1] < 70);
    assert!(at(52, 32)[0] > at(50, 32)[0] && at(50, 32)[0] > at(48, 32)[0]);
}

#[test]
fn sampling_warp_filters_and_scalar_ops_use_pixel_centers() {
    let repeat = WrapMode::Repeat;
    let clamp = WrapMode::Clamp;
    let domain = TileDomain::new(4, 2, repeat).unwrap();
    assert_eq!(domain.pixel_center(0, 1), (0.125, 0.75));
    assert_eq!(domain.wrap_index(-1, -3), 7);
    let field = Field2d::from_fn(4, 2, |u, v| 4. * u + 8. * v - 2.5).unwrap();
    assert_eq!(field.values(), [0., 1., 2., 3., 4., 5., 6., 7.]);
    assert_eq!(field.sample_bilinear(0., 0., repeat), 3.5);
    assert_eq!(field.sample_bilinear(0., 0., clamp), 0.);
    assert_eq!(field.sample_bilinear(-0.125, 1.25, repeat), 3.);
    let zeros = Field2d::new(4, 2, 0.).unwrap();
    let ones = zeros.invert().unwrap();
    let warped = field.domain_warp(&ones, &zeros, 0.25, repeat).unwrap();
    assert_eq!(warped.values(), [1., 2., 3., 0., 5., 6., 7., 4.]);
    let delta = warped.combine(&field, |a, b| a - b).unwrap();
    assert_eq!(
        delta.clamp(-1., 0.).unwrap().values(),
        [0., 0., 0., -1., 0., 0., 0., -1.]
    );
    assert_eq!(field.smoothstep(1., 3.).unwrap().values()[2], 0.5);
    assert!(field.clamp(2., 1.).is_err());
    assert!(
        field
            .combine(&Field2d::new(2, 4, 0.).unwrap(), f32::max)
            .is_err()
    );
    let plane = Field2d::from_fn(5, 5, |u, v| 5. * u + 10. * v).unwrap();
    let (dx, dy) = plane.sobel_gradient(clamp).unwrap();
    assert_eq!((dx.values()[12], dy.values()[12]), (1., 2.));
    let mut impulse = Field2d::new(5, 5, 0.).unwrap();
    impulse.values_mut()[0] = 1.;
    let blur = impulse.box_blur(1, repeat).unwrap();
    assert_eq!(blur.values()[24], 1. / 9.);
    let gaussian = impulse.gaussian_blur_separable(2, 1., repeat).unwrap();
    assert!((gaussian.values().iter().sum::<f32>() - 1.).abs() < 1e-6);
    assert!(
        gaussian.values()[0] > gaussian.values()[1] && gaussian.values()[1] > gaussian.values()[2]
    );
}

#[test]
fn signed_distances_and_csg_preserve_boundaries() {
    let origin = Vec2::ZERO;
    assert_eq!(sd_box(origin, Vec2::new(2., 1.)), -1.);
    assert!(sd_rounded_box(Vec2::X, Vec2::ONE, 0.2).abs() < 1e-6);
    assert_eq!(sd_segment(Vec2::X, origin, origin), 1.);
    assert_eq!(sd_capsule(Vec2::Y, -Vec2::X, Vec2::X, 1.), 0.);
    assert_eq!(sd_ring(Vec2::X, 1., 0.5), -0.5);
    assert!((sd_regular_polygon(origin, 2., 3) + 1.).abs() < 1e-5);
    assert!((sd_regular_polygon(Vec2::ONE, 2.0_f32.sqrt(), 4)).abs() < 1e-5);
    assert_eq!(
        op_repeat_tile(Vec2::new(-3., 5.), Vec2::splat(4.)),
        Vec2::ONE
    );
    assert_eq!(op_union(-1., 1.), -1.);
    assert_eq!(op_intersect(-1., 1.), 1.);
    assert_eq!(op_subtract(-1., -2.), 2.);
    assert_eq!(op_smooth_union(0., 0., 1.), -0.25);
    assert_eq!(op_smooth_subtract(0., 0., 1.), 0.25);
    assert_eq!(op_round(1., 0.5), 0.5);
    assert_eq!(coverage(0., 1.), 0.5);
}

#[test]
fn blend_modes_handle_overlap_and_unassociated_alpha() {
    use BlendMode2d::*;
    let a = Color::rgb(0.25, 0.75, 0.);
    let b = Color::rgb(0.5, 0.5, 0.);
    for (mode, r, g) in [
        (Normal, 0.5, 0.5),
        (Multiply, 0.125, 0.375),
        (Add, 0.75, 1.),
        (Screen, 0.625, 0.875),
        (Overlay, 0.25, 0.75),
        (Max, 0.5, 0.75),
        (Min, 0.25, 0.5),
    ] {
        assert_eq!(mode.blend(a, b), Color::rgb(r, g, 0.));
        assert_eq!(mode.blend(Color::TRANSPARENT, b), b);
    }
    let mut dst = Canvas2d::new(1, 1).unwrap();
    dst.fill_color(Color::rgba(1., 0., 0., 0.5));
    let mut src = Canvas2d::new(1, 1).unwrap();
    src.fill_color(Color::BLUE);
    dst.blend_layer(&src, Normal, 0.5).unwrap();
    assert_eq!(dst.pixels()[0], Color::rgba(1. / 3., 0., 2. / 3., 0.75));
    let field = Field2d::new(1, 1, 0.5).unwrap();
    let gray = field.to_grayscale_image(ImageColorSpace::Srgb).unwrap();
    assert_eq!(gray.pixels(), [188, 188, 188, 255]);
    dst.fill_from_field(&field, |x| Color::rgba(x, 0., 0., x))
        .unwrap();
    dst.apply_palette_map(|p| Color { b: p.r, ..p });
    assert_eq!(
        dst.into_image_asset(ImageColorSpace::Srgb)
            .unwrap()
            .pixels(),
        [188, 0, 188, 128]
    );
}

#[test]
fn circle_distance_preserves_small_offsets_and_large_radii() {
    assert!(sd_circle(Vec2::new(1e-23, 0.), 1e-24) > 0.);
    assert_eq!(sd_circle(Vec2::new(f32::MAX, 0.), f32::MAX), 0.);
}

#[test]
fn distant_disc_preserves_full_coverage_at_the_last_interior_pixel() {
    let mut canvas = Canvas2d::new(11, 1).unwrap();
    canvas.draw_disc(Vec2::new(-16_777_216., 0.5), 16_777_226., Color::WHITE);
    assert_eq!(canvas.pixels()[9].a, 1.);
    assert_eq!(canvas.pixels()[10].a, 0.);
}

#[test]
fn raster_shapes_clip_and_match_coverage_masks() {
    let mut canvas = Canvas2d::new(5, 5).unwrap();
    let center = Vec2::splat(2.5);
    canvas.fill_gradient_linear(Vec2::ZERO, Vec2::new(5., 0.), Color::BLACK, Color::WHITE);
    assert_eq!(canvas.pixels()[12].r, 0.5);
    canvas.fill_gradient_radial(center, 2., Color::WHITE, Color::BLACK);
    assert_eq!(canvas.pixels()[12], Color::WHITE);
    assert_eq!(canvas.pixels()[0], Color::BLACK);
    canvas.fill_color(Color::TRANSPARENT);
    canvas.draw_disc(center, 2., Color::BLUE);
    let mut stamp = Canvas2d::new(5, 5).unwrap();
    let circle = Field2d::from_sdf(5, 5, |p| sd_circle(p - center, 2.)).unwrap();
    stamp
        .stamp_sdf_mask(&circle, Color::BLUE, BlendMode2d::Normal)
        .unwrap();
    assert_eq!(canvas.pixels(), stamp.pixels());
    canvas.draw_rect(-Vec2::ONE, Vec2::ONE, Color::RED);
    assert_eq!(canvas.pixels()[0], Color::RED);
    canvas.draw_line_aa(Vec2::new(0., 2.5), Vec2::new(5., 2.5), 2., Color::GREEN);
    assert_eq!(canvas.pixels()[12], Color::GREEN);
    assert_eq!(canvas.pixels()[7].g, 0.5);
}

#[test]
fn extreme_finite_fields_survive_remapping_and_blurring() {
    let mut field = Field2d::new(3, 1, 0.).unwrap();
    field
        .values_mut()
        .copy_from_slice(&[f32::MIN, 0., f32::MAX]);
    let normalized = field.normalize().unwrap();
    assert_eq!(normalized.values(), [0., 0.5, 1.]);
    assert_eq!(
        normalized
            .remap(0., 1., f32::MIN, f32::MAX)
            .unwrap()
            .values(),
        field.values()
    );
    for wrap in [WrapMode::Clamp, WrapMode::Repeat] {
        let full = Field2d::new(3, 2, f32::MAX).unwrap();
        assert_eq!(
            full.box_blur(MAX_TEXTURE_GEN_DIM, wrap).unwrap().values(),
            full.values()
        );
        assert_eq!(
            full.gaussian_blur_separable(8, 2., wrap).unwrap().values(),
            full.values()
        );
        assert!(matches!(
            full.gaussian_blur_separable(257, 2., wrap),
            Err(TextureGenError::InvalidParameter(_))
        ));
    }
}

#[test]
fn gaussian_budget_limits_total_work_even_with_a_valid_radius() {
    let field = Field2d::new(1024, 1024, 0.).unwrap();
    assert!(matches!(
        field.gaussian_blur_separable(128, 1., WrapMode::Repeat),
        Err(TextureGenError::InvalidParameter(_))
    ));
}

#[test]
fn sliding_box_matches_direct_samples_across_multiple_wraps() {
    let field = Field2d::from_fn(5, 3, |u, v| 3. * u - v).unwrap();
    for wrap in [WrapMode::Clamp, WrapMode::Repeat] {
        for r in [0, 1, 2, 5, 13] {
            let blur = field.box_blur(r as u32, wrap).unwrap();
            for y in 0..3 {
                for x in 0..5 {
                    let mut sum = 0.;
                    for j in -r..=r {
                        for i in -r..=r {
                            sum += f64::from(field.get(x + i, y + j, wrap));
                        }
                    }
                    let expected = sum / f64::from((2 * r + 1) * (2 * r + 1));
                    assert!((expected - f64::from(blur.get(x, y, wrap))).abs() < 1e-6);
                }
            }
        }
    }
}

#[test]
fn whole_period_warps_preserve_texels_before_interpolation() {
    let field = Field2d::from_fn(37, 7, |u, v| u - v).unwrap();
    let ones = Field2d::new(37, 7, 1.).unwrap();
    for strength in [16_777_216., -16_777_216., f32::MAX] {
        let warped = field
            .domain_warp(&ones, &ones, strength, WrapMode::Repeat)
            .unwrap();
        assert_eq!(warped.values(), field.values());
    }
}

#[test]
fn non_finite_inputs_fail_before_blending_warping_or_packing() {
    let good = Field2d::new(2, 1, 1.).unwrap();
    let mut dst = Canvas2d::new(2, 1).unwrap();
    let mut src = Canvas2d::new(2, 1).unwrap();
    src.fill_color(Color::WHITE);
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(dst.blend_layer(&src, BlendMode2d::Normal, value).is_err());
        assert_eq!(dst.pixels(), [Color::TRANSPARENT; 2]);
        let mut bad = Field2d::new(2, 1, 1.).unwrap();
        bad.values_mut()[1] = value;
        for wrap in [WrapMode::Clamp, WrapMode::Repeat] {
            assert!(good.domain_warp(&good, &good, value, wrap).is_err());
            assert!(good.domain_warp(&bad, &good, 0., wrap).is_err());
            assert!(good.domain_warp(&good, &bad, 1., wrap).is_err());
            assert!(height_to_normal(&bad, 1., wrap).is_err());
        }
        assert!(alpha_to_bevel_normal(&bad, 1., 1.).is_err());
        for [ao, roughness, metal] in [
            [&bad, &good, &good],
            [&good, &bad, &good],
            [&good, &good, &bad],
        ] {
            assert!(
                PackedOrm {
                    ao: Some(ao),
                    roughness,
                    metallic: Some(metal)
                }
                .pack()
                .is_err()
            );
        }
        assert!(pack_specular_roughness_2d(&src, &bad).is_err());
        src.pixels_mut()[1].b = value;
        assert!(pack_specular_roughness_2d(&src, &good).is_err());
        src.fill_color(Color::WHITE);
    }
}
