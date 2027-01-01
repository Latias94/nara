use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
use nara_core::{Color, Vec2, Vec3};
use nara_render_3d::{IrradianceSh3d, LightmapAtlas3d, LightmapUvRect};

#[test]
fn lightmap_atlas_and_uv_rect_validate_inputs() {
    let extent = ImageExtent::new(2, 2);
    let layer0 = vec![[1.0, 0.25, 0.0, 1.0]; 4];
    let layer1 = vec![[0.0, 0.5, 2.0, 1.0]; 4];
    let atlas = LightmapAtlas3d::from_hdr_pixels(extent, vec![layer0, layer1]).unwrap();
    assert_eq!(atlas.extent(), extent);
    assert_eq!(atlas.layer_count(), 2);

    // Rejects empty layers, NaN, negative, and > MAX_HALF.
    assert!(LightmapAtlas3d::from_hdr_pixels(extent, vec![]).is_err());
    assert!(
        LightmapAtlas3d::from_hdr_pixels(extent, vec![vec![[-0.1, 0.0, 0.0, 1.0]; 4]]).is_err()
    );
    assert!(
        LightmapAtlas3d::from_hdr_pixels(extent, vec![vec![[f32::NAN, 0.0, 0.0, 1.0]; 4]]).is_err()
    );
    assert!(
        LightmapAtlas3d::from_hdr_pixels(extent, vec![vec![[70_000.0, 0.0, 0.0, 1.0]; 4]]).is_err()
    );

    // RGBA8 sRGB + linear pages with matching extent succeed; mismatched extent rejected.
    let img_srgb = ImageAsset::new(
        extent,
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        [255, 128, 0, 255].repeat(4),
    )
    .unwrap();
    let img_lin = ImageAsset::new(
        extent,
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        [64, 128, 255, 255].repeat(4),
    )
    .unwrap();
    let rgba_atlas = LightmapAtlas3d::from_images(vec![img_srgb, img_lin]).unwrap();
    assert_eq!(rgba_atlas.layer_count(), 2);
    assert_ne!(rgba_atlas.generation(), atlas.generation());

    let wrong_extent = ImageAsset::new(
        ImageExtent::new(4, 2),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![0; 4 * 2 * 4],
    )
    .unwrap();
    assert!(
        LightmapAtlas3d::from_images(vec![
            wrong_extent.clone(),
            ImageAsset::new(
                extent,
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                vec![0; 16],
            )
            .unwrap()
        ])
        .is_err()
    );

    assert!(LightmapUvRect::FULL.is_valid());
    assert!(LightmapUvRect::new(Vec2::new(0.25, 0.5), Vec2::new(0.5, 0.5)).is_some());
    assert!(LightmapUvRect::new(Vec2::new(0.6, 0.0), Vec2::new(0.5, 0.5)).is_none());
    assert!(LightmapUvRect::new(Vec2::new(-0.1, 0.0), Vec2::new(0.5, 0.5)).is_none());
    assert!(LightmapUvRect::new(Vec2::ZERO, Vec2::new(0.0, 0.5)).is_none());
}

#[test]
fn irradiance_sh_l2_evaluates_constant_hemisphere_and_directional_accurately() {
    let constant = IrradianceSh3d::from_constant(Color::rgb(0.4, 0.7, 0.2));
    for normal in [
        Vec3::X,
        Vec3::NEG_X,
        Vec3::Y,
        Vec3::NEG_Y,
        Vec3::Z,
        Vec3::NEG_Z,
    ] {
        let eval = constant.evaluate(normal);
        assert!(
            eval.abs_diff_eq(Vec3::new(0.4, 0.7, 0.2), 1e-4),
            "constant SH mismatch for {normal}: {eval}"
        );
    }

    let hemi =
        IrradianceSh3d::from_hemisphere(Color::rgb(0.0, 1.0, 0.0), Color::rgb(1.0, 0.0, 0.0));
    let up = hemi.evaluate(Vec3::Y);
    let down = hemi.evaluate(Vec3::NEG_Y);
    let horizon = hemi.evaluate(Vec3::X);
    assert!(up.abs_diff_eq(Vec3::new(0.0, 1.0, 0.0), 1e-4), "{up}");
    assert!(down.abs_diff_eq(Vec3::new(1.0, 0.0, 0.0), 1e-4), "{down}");
    assert!(
        horizon.abs_diff_eq(Vec3::new(0.5, 0.5, 0.0), 1e-4),
        "{horizon}"
    );

    let sun = IrradianceSh3d::from_directional(Vec3::Y, Vec3::new(2.0, 1.0, 0.5));
    let lit = sun.evaluate(Vec3::Y);
    let back = sun.evaluate(Vec3::NEG_Y);
    let pi_sq = std::f32::consts::PI * std::f32::consts::PI;
    assert!(
        lit.abs_diff_eq(Vec3::new(2.0, 1.0, 0.5) * (17.0 / (16.0 * pi_sq)), 1e-5),
        "lit={lit}"
    );
    assert!(
        back.abs_diff_eq(Vec3::new(2.0, 1.0, 0.5) * (1.0 / (16.0 * pi_sq)), 1e-5),
        "back={back}"
    );
    assert_eq!(
        IrradianceSh3d::from_directional(Vec3::ZERO, Vec3::ONE),
        IrradianceSh3d::ZERO
    );

    let blended = constant.lerp(hemi, 0.5).scale(2.0);
    let expected = (constant.evaluate(Vec3::Y).lerp(hemi.evaluate(Vec3::Y), 0.5)) * 2.0;
    assert!(blended.evaluate(Vec3::Y).abs_diff_eq(expected, 1e-4));
}
