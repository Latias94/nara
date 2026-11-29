#[cfg(feature = "mip-bake")]
use block_compression::{BC7Settings, CompressionVariant, encode::compress_rgba8};

#[cfg(feature = "mip-bake")]
use super::ImageFormat;
use super::{ImageColorSpace, ImageExtent};

#[cfg(test)]
mod tests;

/// Resamples a validated RGBA8 level to its floor-halved successor with a box filter.
pub(super) fn downsample_rgba8(
    extent: ImageExtent,
    pixels: &[u8],
    color_space: ImageColorSpace,
    normal_map: bool,
) -> Vec<u8> {
    let width = (extent.width / 2).max(1);
    let height = (extent.height / 2).max(1);
    let source_width = extent.width as usize;
    let (pixels, _) = pixels.as_chunks::<4>();
    let srgb_table: Option<[f64; 256]> = (color_space == ImageColorSpace::Srgb && !normal_map)
        .then(|| std::array::from_fn(|code| srgb_to_linear(code as f64 / 255.0)));
    let area = f64::from(extent.width) * f64::from(extent.height);
    let mut result = Vec::with_capacity(width as usize * height as usize * 4);

    for dst_y in 0..height {
        for dst_x in 0..width {
            let mut sum = [0.0; 4];
            for (src_y, weight_y) in box_taps(dst_y, extent.height, height) {
                for (src_x, weight_x) in box_taps(dst_x, extent.width, width) {
                    let pixel = pixels[src_y * source_width + src_x];
                    let weight = (weight_x * weight_y) as f64;
                    for channel in 0..3 {
                        let value = srgb_table.as_ref().map_or_else(
                            || f64::from(pixel[channel]),
                            |table| table[usize::from(pixel[channel])],
                        );
                        sum[channel] += value * weight;
                    }
                    sum[3] += f64::from(pixel[3]) * weight;
                }
            }
            let [red, green, blue, alpha] = sum.map(|value| value / area);
            let rgb = [red, green, blue];
            let [red, green, blue] = if normal_map {
                normalize_normal(rgb)
            } else if srgb_table.is_some() {
                rgb.map(|value| (linear_to_srgb(value) * 255.0).round() as u8)
            } else {
                rgb.map(|value| value.round() as u8)
            };
            result.extend_from_slice(&[red, green, blue, alpha.round() as u8]);
        }
    }
    result
}

/// In scaled coordinates, a source texel spans `target` units and a target texel spans `source`.
fn box_taps(index: u32, source: u32, target: u32) -> impl Iterator<Item = (usize, u64)> {
    let source = u64::from(source);
    let target = u64::from(target);
    let start = u64::from(index) * source;
    let end = start + source;
    (start / target..end.div_ceil(target)).map(move |sample| {
        let sample_start = sample * target;
        let overlap = end.min(sample_start + target) - start.max(sample_start);
        (sample as usize, overlap)
    })
}

fn srgb_to_linear(value: f64) -> f64 {
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(value: f64) -> f64 {
    if value <= 0.0031308 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

/// Renormalizes the signed RGB average, choosing +Z when only quantization noise remains.
fn normalize_normal(rgb: [f64; 3]) -> [u8; 3] {
    let normal = rgb.map(|value| 2.0 * value - 255.0);
    let length = normal.iter().map(|value| value * value).sum::<f64>().sqrt();
    // One code step spans two units in the signed representation above.
    if length < 2.0 {
        return [128, 128, 255];
    }
    normal.map(|value| (127.5 + 127.5 * (value / length)).round() as u8)
}

/// Encodes a validated RGBA8 level in row-major 4×4 blocks, clamping partial blocks to the edge.
#[cfg(feature = "mip-bake")]
pub(super) fn encode_blocks(extent: ImageExtent, pixels: &[u8], format: ImageFormat) -> Vec<u8> {
    let variant = match format {
        ImageFormat::Bc4 => CompressionVariant::BC4,
        ImageFormat::Bc5 => CompressionVariant::BC5,
        ImageFormat::Bc7 => CompressionVariant::BC7(BC7Settings::alpha_basic()),
        ImageFormat::Rgba8 => unreachable!("block encoding requires a compressed image format"),
    };
    let width = extent.width as usize;
    let height = extent.height as usize;
    let (pixels, _) = pixels.as_chunks::<4>();
    let block_columns = width.div_ceil(4);
    let mut result = vec![0; variant.blocks_byte_size(extent.width, extent.height)];
    let mut block = [[0; 4]; 16];
    for (index, compressed) in result
        .chunks_exact_mut(variant.blocks_byte_size(4, 4))
        .enumerate()
    {
        let left = index % block_columns * 4;
        let top = index / block_columns * 4;
        let valid_width = (width - left).min(4);
        for (row_index, row) in block.chunks_exact_mut(4).enumerate() {
            let start = (top + row_index).min(height - 1) * width + left;
            let (valid, padding) = row.split_at_mut(valid_width);
            valid.copy_from_slice(&pixels[start..start + valid_width]);
            padding.fill(pixels[start + valid_width - 1]);
        }
        compress_rgba8(variant, block.as_flattened(), compressed, 4, 4, 16);
    }
    result
}
