#![cfg(any(feature = "image-import", feature = "mip-bake"))]

use nara_asset::image::{
    ImageAsset, ImageColorSpace, ImageExtent, ImageFlags, ImageFormat, ImageMipFilter,
};

fn covered(bytes: &[u8], cutoff: f32) -> u64 {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| f32::from(pixel[3]) / 255.0 >= cutoff)
        .count() as u64
}

#[test]
fn sparse_cutouts_preserve_base_coverage_across_mips() {
    let pixels: Vec<_> = (0..64_usize)
        .flat_map(|index| {
            let (x, y) = (index % 8, index / 8);
            let alpha = if x.is_multiple_of(2) && y.is_multiple_of(2) {
                255
            } else if x < 4 && y < 4 {
                64
            } else {
                0
            };
            [96, (index * 3) as u8, 192, alpha]
        })
        .collect();
    for color_space in [ImageColorSpace::Linear, ImageColorSpace::Srgb] {
        let base = ImageAsset::new(
            ImageExtent::new(8, 8),
            ImageFormat::Rgba8,
            color_space,
            pixels.clone(),
        )
        .unwrap();
        let color = base.clone().generate_mips(ImageMipFilter::Color).unwrap();
        let masked = base.clone().generate_alpha_coverage_mips(0.5).unwrap();
        assert_eq!(masked, base.generate_alpha_coverage_mips(0.5).unwrap());
        assert_eq!(masked.pixels(), pixels);
        let coverage = |image: &ImageAsset| {
            image
                .mips()
                .map(|mip| covered(mip.bytes, 0.5))
                .collect::<Vec<_>>()
        };
        assert_eq!(coverage(&color), [16, 0, 0, 0]);
        assert_eq!(coverage(&masked), [16, 4, 1, 0]);
    }
}

#[test]
fn straight_alpha_coverage_ignores_transparent_magenta_at_every_mip() {
    let green = [0, 255, 0, 255];
    let magenta = [255, 0, 255, 0];
    let pixels = [
        green, green, green, magenta, green, magenta, magenta, magenta,
    ];
    for color_space in [ImageColorSpace::Linear, ImageColorSpace::Srgb] {
        let base = ImageAsset::new(
            ImageExtent::new(4, 2),
            ImageFormat::Rgba8,
            color_space,
            pixels.as_flattened().to_vec(),
        )
        .unwrap();
        let image = base
            .generate_mips(ImageMipFilter::AlphaCoverage { cutoff: 0.75 })
            .unwrap();
        let mut mips = image.mips();
        assert_eq!(mips.next().unwrap().bytes, pixels.as_flattened());
        assert_eq!(mips.next().unwrap().bytes, [0, 255, 0, 192, 0, 255, 0, 64]);
        assert_eq!(mips.next().unwrap().bytes, [0, 255, 0, 128]);
    }
}

#[test]
fn straight_alpha_coverage_weights_translucent_colors_in_linear_light() {
    let image = ImageAsset::new(
        ImageExtent::new(2, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255, 0, 0, 255, 0, 255, 0, 85],
    )
    .unwrap()
    .generate_alpha_coverage_mips(0.5)
    .unwrap();
    assert_eq!(image.mips().last().unwrap().bytes, [225, 137, 0, 170]);
}

#[test]
fn every_mip_chooses_the_closest_attainable_coverage_on_odd_extents() {
    for extent in [
        ImageExtent::new(1, 17),
        ImageExtent::new(5, 3),
        ImageExtent::new(7, 9),
        ImageExtent::new(8, 8),
    ] {
        let alpha_codes = [0, 1, 4, 63, 127, 128, 129, 191, 254, 255];
        let pixels = (0..extent.pixel_count() as usize)
            .flat_map(|i| {
                [
                    30,
                    80,
                    150,
                    alpha_codes[(i * 7 + i / 3) % alpha_codes.len()],
                ]
            })
            .collect();
        let base =
            ImageAsset::new(extent, ImageFormat::Rgba8, ImageColorSpace::Linear, pixels).unwrap();
        let color = base.clone().generate_mips(ImageMipFilter::Color).unwrap();
        for cutoff in [0.0001, 0.2, 0.5, 0.75, 0.9, 1.0] {
            let masked = base.clone().generate_alpha_coverage_mips(cutoff).unwrap();
            for (ordinary, corrected) in color.mips().zip(masked.mips()).skip(1) {
                let target = covered(base.pixels(), cutoff) * ordinary.extent.pixel_count();
                let error = |count: u64| (count * extent.pixel_count()).abs_diff(target);
                // Enumerate the possible passing sets under uniform scaling. Zero alpha never
                // passes a positive cutoff and equal alpha codes must cross it together.
                let best = (1..=256)
                    .map(|threshold| {
                        error(
                            ordinary
                                .bytes
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .filter(|pixel| u16::from(pixel[3]) >= threshold)
                                .count() as u64,
                        )
                    })
                    .min()
                    .unwrap();
                assert_eq!(
                    error(covered(corrected.bytes, cutoff)),
                    best,
                    "{extent:?} -> {:?}, cutoff {cutoff}",
                    corrected.extent,
                );
            }
        }
    }
}

#[test]
fn tied_coarse_texels_choose_the_nearer_coverage_and_keep_equal_error_unchanged() {
    for (alphas, cutoff, expected) in [
        ([255, 0, 0, 0], 0.2, 50),
        ([255, 255, 255, 0], 1.0, 255),
        ([255, 255, 0, 0], 0.5, 128),
        ([255, 255, 0, 0], 0.75, 128),
    ] {
        let pixels = alphas
            .into_iter()
            .flat_map(|alpha| [0, 0, 0, alpha])
            .collect();
        let image = ImageAsset::new(
            ImageExtent::new(2, 2),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            pixels,
        )
        .unwrap()
        .generate_alpha_coverage_mips(cutoff)
        .unwrap();
        assert_eq!(image.mips().last().unwrap().bytes[3], expected);
    }
}

#[test]
fn cutoff_sanitization_and_inclusive_rgba8_boundaries_are_deterministic() {
    let base = ImageAsset::new(
        ImageExtent::new(2, 2),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        [128, 128, 128, 0]
            .into_iter()
            .flat_map(|alpha| [0, 0, 0, alpha])
            .collect(),
    )
    .unwrap();
    let bake = |cutoff| base.clone().generate_alpha_coverage_mips(cutoff).unwrap();
    for cutoff in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert_eq!(bake(cutoff), bake(0.5));
    }
    assert_eq!(bake(-1.0), bake(0.0));
    assert_eq!(bake(2.0), bake(1.0));
    assert_eq!(
        bake(0.0),
        base.clone().generate_mips(ImageMipFilter::Color).unwrap()
    );
    let cutoff = f32::from(128_u8) / 255.0;
    assert_eq!(bake(cutoff).mips().last().unwrap().bytes[3], 128);
    let higher = f32::from_bits(cutoff.to_bits() + 1);
    assert_eq!(bake(higher).mips().last().unwrap().bytes[3], 96);
}

#[test]
fn premultiplied_rgb_follows_the_actual_alpha_scale_in_linear_light() {
    for color_space in [ImageColorSpace::Linear, ImageColorSpace::Srgb] {
        let opaque = match color_space {
            ImageColorSpace::Linear => [255, 128, 64, 255],
            ImageColorSpace::Srgb => [255, 188, 137, 255],
        };
        for (alphas, cutoff, expected_alpha) in [
            ([255, 255, 255, 0], 1.0, 255),
            ([255, 0, 0, 0], 0.2, 50),
            ([255, 0, 0, 0], 1.0 / 255.0, 0),
        ] {
            let pixels = alphas
                .into_iter()
                .flat_map(|alpha| if alpha == 0 { [0; 4] } else { opaque })
                .collect();
            let base = ImageAsset::new(
                ImageExtent::new(2, 2),
                ImageFormat::Rgba8,
                color_space,
                pixels,
            )
            .unwrap()
            .with_flags(ImageFlags::PREMULTIPLIED_ALPHA);
            let image = base.clone().generate_alpha_coverage_mips(cutoff).unwrap();
            assert_eq!(image.flags(), ImageFlags::PREMULTIPLIED_ALPHA);
            assert_eq!(image.pixels(), base.pixels());
            let mip = image.mips().last().unwrap();
            assert_eq!(mip.bytes[3], expected_alpha);
            if expected_alpha == 0 {
                assert_eq!(mip.bytes, [0; 4]);
                continue;
            }
            for (&channel, expected) in mip.bytes[..3].iter().zip([1.0, 0.5, 0.25]) {
                let value = f64::from(channel) / 255.0;
                let linear = match color_space {
                    ImageColorSpace::Linear => value,
                    ImageColorSpace::Srgb if value <= 0.04045 => value / 12.92,
                    ImageColorSpace::Srgb => ((value + 0.055) / 1.055).powf(2.4),
                };
                let straight = linear / (f64::from(expected_alpha) / 255.0);
                assert!(
                    (straight - expected).abs() < 0.03,
                    "{color_space:?}: {straight}"
                );
            }
        }
    }
}
