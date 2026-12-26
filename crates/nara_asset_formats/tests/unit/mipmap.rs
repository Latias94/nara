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
