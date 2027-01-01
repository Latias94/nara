#[cfg(feature = "mip-bake")]
use block_compression::decode::decompress_blocks_as_rgba8;

use super::*;

#[test]
fn odd_box_footprints_share_a_middle_texel_and_include_the_last_row_and_column() {
    let mut pixels = [[0; 4]; 15];
    pixels[12] = [0, 255, 0, 255];
    pixels[14] = [255, 0, 0, 255];
    assert_eq!(
        downsample_rgba8(
            ImageExtent::new(5, 3),
            pixels.as_flattened(),
            ImageColorSpace::Linear,
            Rgba8Filter::Color,
        )
        .unwrap(),
        [0, 17, 0, 17, 34, 17, 0, 51],
    );
}

#[test]
fn a_single_column_remains_one_texel_wide() {
    let pixels = [[0; 4], [0; 4], [255; 4], [0; 4], [0; 4]];
    assert_eq!(
        downsample_rgba8(
            ImageExtent::new(1, 5),
            pixels.as_flattened(),
            ImageColorSpace::Linear,
            Rgba8Filter::Color,
        )
        .unwrap(),
        [51; 8],
    );
}

#[test]
fn srgb_averages_rgb_in_linear_light_and_alpha_as_linear_coverage() {
    let extent = ImageExtent::new(2, 1);
    let pixels = [0, 10, 64, 0, 255, 10, 64, 255];
    assert_eq!(
        downsample_rgba8(extent, &pixels, ImageColorSpace::Srgb, Rgba8Filter::Color).unwrap(),
        [188, 10, 64, 128],
    );
    assert_eq!(
        downsample_rgba8(extent, &pixels, ImageColorSpace::Linear, Rgba8Filter::Color).unwrap(),
        [128, 10, 64, 128],
    );
}

#[test]
fn normal_mip_renormalizes_the_vector_without_changing_alpha_filtering() {
    let pixels = [255, 128, 128, 13, 128, 255, 128, 213];
    assert_eq!(
        downsample_rgba8(
            ImageExtent::new(2, 1),
            &pixels,
            ImageColorSpace::Linear,
            Rgba8Filter::Normal,
        )
        .unwrap(),
        [218, 218, 128, 113],
    );
}

#[test]
fn canceled_normals_use_positive_z() {
    for pixels in [
        [255, 128, 127, 10, 0, 127, 128, 30],
        [255, 128, 128, 10, 0, 128, 128, 30],
    ] {
        assert_eq!(
            downsample_rgba8(
                ImageExtent::new(2, 1),
                &pixels,
                ImageColorSpace::Linear,
                Rgba8Filter::Normal,
            )
            .unwrap(),
            [128, 128, 255, 20],
        );
    }
}

#[test]
#[cfg(feature = "mip-bake")]
fn a_single_texel_fills_one_bc_block() {
    assert_bc_round_trip(ImageExtent::new(1, 1), &[[47, 163, 209, 93]], 1);
}

#[test]
#[cfg(feature = "mip-bake")]
fn odd_bc_extent_preserves_block_order_and_replicates_both_edges() {
    let colors = [
        [29, 173, 224, 242],
        [200, 53, 30, 101],
        [91, 202, 44, 57],
        [243, 115, 108, 211],
    ];
    let pixels: [[u8; 4]; 49] = std::array::from_fn(|index| {
        let column = index % 7;
        let row = index / 7;
        let color = colors[(row / 4) * 2 + column / 4];
        if column == 6 || row == 6 {
            color.map(|value| value - 16)
        } else {
            color
        }
    });
    assert_bc_round_trip(ImageExtent::new(7, 7), &pixels, 4);
}

#[cfg(feature = "mip-bake")]
fn assert_bc_round_trip(extent: ImageExtent, pixels: &[[u8; 4]], block_count: usize) {
    let padded_width = extent.width.next_multiple_of(4);
    let padded_height = extent.height.next_multiple_of(4);
    let mut decoded = vec![0; padded_width as usize * padded_height as usize * 4];
    for (format, variant, block_size, channels, tolerance) in [
        (ImageFormat::Bc4, CompressionVariant::BC4, 8, 1, 0),
        (ImageFormat::Bc5, CompressionVariant::BC5, 16, 2, 0),
        (
            ImageFormat::Bc7,
            CompressionVariant::BC7(BC7Settings::alpha_basic()),
            16,
            4,
            2,
        ),
    ] {
        let blocks = encode_blocks(extent, pixels.as_flattened(), bc_variant(format).unwrap());
        assert_eq!(blocks.len(), block_count * block_size, "{format:?}");
        decompress_blocks_as_rgba8(variant, padded_width, padded_height, &blocks, &mut decoded);
        for (index, pixel) in decoded.as_chunks::<4>().0.iter().enumerate() {
            let column = index % padded_width as usize;
            let row = index / padded_width as usize;
            let src_column = column.min(extent.width as usize - 1);
            let src_row = row.min(extent.height as usize - 1);
            let expected = pixels[src_row * extent.width as usize + src_column];
            for (channel, (&actual, &expected)) in pixel[..channels]
                .iter()
                .zip(&expected[..channels])
                .enumerate()
            {
                assert!(
                    actual.abs_diff(expected) <= tolerance,
                    "{format:?} at ({column}, {row}) channel {channel}: {actual} != {expected}",
                );
            }
        }
    }
}

#[test]
fn odd_hdr_box_footprint_averages_linear_radiance_above_one() {
    let mut pixels = Vec::with_capacity(5 * 3 * 8);
    for idx in 0..15 {
        let px = match idx {
            12 => [0.0_f32, 15.0, 0.0, 1.0],
            14 => [30.0_f32, 0.0, 0.0, 1.0],
            _ => [0.0_f32, 0.0, 0.0, 0.0],
        };
        for lane in px {
            pixels.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
        }
    }
    let mip = downsample_rgba16f(ImageExtent::new(5, 3), &pixels).unwrap();
    assert_eq!(mip.len(), 2 * 8);
    let unpack = |chunk: &[u8]| -> [f32; 4] {
        std::array::from_fn(|c| f16_to_f32(u16::from_le_bytes([chunk[c * 2], chunk[c * 2 + 1]])))
    };
    let left = unpack(&mip[0..8]);
    let right = unpack(&mip[8..16]);
    assert!((left[1] - 1.0).abs() < 0.01, "left: {left:?}");
    assert!((right[0] - 4.0).abs() < 0.02, "right: {right:?}");
    assert!((right[1] - 1.0).abs() < 0.01, "right: {right:?}");
    assert!((right[3] - 0.2).abs() < 0.01, "right alpha: {right:?}");
}

#[test]
fn cpu_coverage_then_dilation_propagates_independently_on_every_level() {
    use crate::image::ImageMipFilter;
    let mut pixels = [0, 0, 0, 0].repeat(16);
    pixels[..4].copy_from_slice(&[7, 91, 235, 255]);
    let image = ImageAsset::new(
        ImageExtent::new(16, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixels,
    )
    .unwrap();
    let chain = image
        .generate_mips(ImageMipFilter::AlphaCoverage { cutoff: 0.5 })
        .unwrap();
    let dilated = chain.clone().dilate_transparent_rgb(2).unwrap();
    assert_eq!(dilated.mips().len(), 5);
    for (before, after) in chain.mips().zip(dilated.mips()) {
        for (i, (src, dst)) in before
            .bytes
            .as_chunks::<4>()
            .0
            .iter()
            .zip(after.bytes.as_chunks::<4>().0)
            .enumerate()
        {
            assert_eq!(src[3], dst[3]);
            assert_eq!(dst[..3], if i <= 2 { [7, 91, 235] } else { [0; 3] });
        }
    }
    let pma = chain.with_flags(ImageFlags::PREMULTIPLIED_ALPHA);
    assert!(matches!(
        pma.dilate_transparent_rgb(1),
        Err(ImageAssetCreateError::PremultipliedDilation)
    ));
}

#[test]
fn cpu_dilation_averages_diagonal_neighbors_and_validates_the_slice() {
    let extent = ImageExtent::new(3, 3);
    let mut pixels = [[0; 4]; 9];
    pixels[0] = [100, 0, 0, 1];
    pixels[8] = [0, 200, 0, 255];
    dilate_transparent_rgb(
        extent,
        pixels.as_flattened_mut(),
        ImageColorSpace::Linear,
        ImageFlags::empty(),
        1,
    )
    .unwrap();
    assert_eq!(pixels[4], [50, 100, 0, 0]);
    assert_eq!(pixels[2], [0; 4]);
    assert!(matches!(
        dilate_transparent_rgb(
            extent,
            &mut [],
            ImageColorSpace::Linear,
            ImageFlags::empty(),
            1
        ),
        Err(ImageAssetCreateError::PixelLengthMismatch { .. })
    ));

    // sRGB dilation averages neighbors in linear light instead of raw sRGB codes.
    let mut srgb = [[0, 0, 0, 255], [0, 0, 0, 0], [255, 0, 0, 255]];
    dilate_transparent_rgb(
        ImageExtent::new(3, 1),
        srgb.as_flattened_mut(),
        ImageColorSpace::Srgb,
        ImageFlags::empty(),
        1,
    )
    .unwrap();
    assert_eq!(srgb[1], [188, 0, 0, 0]);
}

#[test]
fn cpu_mips_support_hdr_and_keep_quarter_coverage_below_cutoff_at_one_texel() {
    use crate::image::ImageMipFilter;
    let extent = ImageExtent::new(2, 2);
    let hdr = ImageAsset::new(
        extent,
        ImageFormat::Rgba16Float,
        ImageColorSpace::Linear,
        vec![0; 32],
    )
    .unwrap();
    assert_eq!(
        hdr.generate_mips(ImageMipFilter::Color)
            .unwrap()
            .mips()
            .len(),
        2
    );
    let mut pixels = vec![0; 16];
    pixels[3] = 255;
    let mask = ImageAsset::new(extent, ImageFormat::Rgba8, ImageColorSpace::Linear, pixels)
        .unwrap()
        .generate_alpha_coverage_mips(0.5)
        .unwrap();
    assert!(mask.mips().last().unwrap().bytes[3] < 128);
}
