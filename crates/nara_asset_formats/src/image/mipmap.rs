use std::sync::Arc;

#[cfg(feature = "mip-bake")]
use block_compression::{BC7Settings, CompressionVariant, encode::compress_rgba8};

use super::{
    ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageExtent, ImageFlags, ImageFormat,
    f16_to_f32, f32_to_f16,
};

#[cfg(test)]
#[path = "../../tests/unit/mipmap.rs"]
mod tests;

impl ImageAsset {
    /// Bleeds straight RGB into transparent texels independently on each resident RGBA8 level.
    /// Call after mip generation and coverage adjustment, before any lossy encoding.
    pub fn dilate_transparent_rgb(self, radius_px: u8) -> Result<Self, ImageAssetCreateError> {
        if self.format != ImageFormat::Rgba8 {
            return Err(ImageAssetCreateError::InvalidMipSource);
        }
        if self.flags.contains(ImageFlags::PREMULTIPLIED_ALPHA) {
            return Err(ImageAssetCreateError::PremultipliedDilation);
        }
        self.extent.validate_bake_extent()?;
        let super::ImageStorage::Resident(storage) = self.storage else {
            return Err(ImageAssetCreateError::InvalidMipSource);
        };
        if radius_px == 0 {
            return Ok(Self {
                storage: super::ImageStorage::Resident(storage),
                ..self
            });
        }
        let mut pixels = Arc::unwrap_or_clone(storage.packed);
        let mut remaining = pixels.as_mut_slice();
        for level in 0..self.mip_level_count {
            let extent = self.extent.mip_extent(level).expect("validated mip count");
            let (mip, rest) = remaining.split_at_mut(extent.pixel_count() as usize * 4);
            dilate_transparent_rgb(extent, mip, self.color_space, self.flags, radius_px)?;
            remaining = rest;
        }
        Self::with_mips_and_flags(
            self.extent,
            self.format,
            self.color_space,
            self.flags,
            self.mip_level_count,
            pixels,
        )
    }

    /// Generates color mips and scales each level's alpha to approximate the base level's
    /// fraction of texels at or above `cutoff`. A level keeps its original alpha when it already
    /// has a closest achievable coverage. Straight RGB is averaged in linear light, weighted
    /// by each texel's unscaled alpha. A footprint with zero total alpha produces black RGB.
    /// Premultiplied RGB follows the adjusted alpha in linear light.
    ///
    /// Finite cutoffs are clamped to `[0, 1]`. Nonfinite cutoffs use `0.5`.
    pub fn generate_alpha_coverage_mips(self, cutoff: f32) -> Result<Self, ImageAssetCreateError> {
        let filter = if self.flags.contains(ImageFlags::PREMULTIPLIED_ALPHA) {
            Rgba8Filter::Color
        } else {
            Rgba8Filter::AlphaWeightedColor
        };
        let image = self.generate_rgba8_mips(filter)?;
        let cutoff = if cutoff.is_finite() {
            cutoff.clamp(0.0, 1.0)
        } else {
            0.5
        };
        if image.mip_level_count == 1 || cutoff == 0.0 {
            return Ok(image);
        }
        // Use the inclusive alpha test on normalized RGBA8 values, including exact code boundaries.
        let cutoff = (1..=u8::MAX)
            .find(|&alpha| f32::from(alpha) / 255.0 >= cutoff)
            .unwrap_or(u8::MAX);
        let mut pixels = match image.storage {
            super::ImageStorage::Resident(pixels) => Arc::unwrap_or_clone(pixels.packed),
            super::ImageStorage::Streamable(_) => {
                return Err(ImageAssetCreateError::InvalidMipSource);
            }
        };
        preserve_alpha_coverage(
            image.extent,
            &mut pixels,
            image.color_space,
            image.flags,
            cutoff,
        );
        Self::with_mips_and_flags(
            image.extent,
            image.format,
            image.color_space,
            image.flags,
            image.mip_level_count,
            pixels,
        )
    }
}

/// Fills up to `radius_px` eight-connected rings in one packed RGBA8 level.
/// Averages neighbor RGB in linear light for sRGB images and in stored units for linear images.
/// Alpha is never modified.
pub fn dilate_transparent_rgb(
    extent: ImageExtent,
    rgba: &mut [u8],
    color_space: ImageColorSpace,
    flags: ImageFlags,
    radius_px: u8,
) -> Result<(), ImageAssetCreateError> {
    if flags.contains(ImageFlags::PREMULTIPLIED_ALPHA) {
        return Err(ImageAssetCreateError::PremultipliedDilation);
    }
    super::layout::validate_mip(extent, ImageFormat::Rgba8, rgba)?;
    if radius_px == 0 {
        return Ok(());
    }
    let pixels = rgba.as_chunks_mut::<4>().0;
    let (width, height) = (extent.width as usize, extent.height as usize);
    let total = pixels.len();
    // 0 = empty, 1 = filled (readable), 2 = queued in current/next frontier.
    let mut state = Vec::new();
    state
        .try_reserve_exact(total)
        .map_err(|_| ImageAssetCreateError::AllocationFailed { bytes: total })?;
    let mut filled_count = 0usize;
    for pixel in pixels.iter() {
        let filled = u8::from(pixel[3] != 0);
        filled_count += usize::from(filled);
        state.push(filled);
    }
    if filled_count == 0 || filled_count == total {
        return Ok(());
    }
    let srgb_table: Option<[f64; 256]> = (color_space == ImageColorSpace::Srgb)
        .then(|| std::array::from_fn(|code| srgb_to_linear(code as f64 / 255.0)));

    let mut frontier: Vec<usize> = Vec::new();
    let mut next_frontier: Vec<usize> = Vec::new();
    let push_index = |vec: &mut Vec<usize>, idx: usize| -> Result<(), ImageAssetCreateError> {
        if vec.len() == vec.capacity() {
            vec.try_reserve(1)
                .map_err(|_| ImageAssetCreateError::AllocationFailed {
                    bytes: vec
                        .len()
                        .saturating_add(1)
                        .saturating_mul(std::mem::size_of::<usize>()),
                })?;
        }
        vec.push(idx);
        Ok(())
    };

    // Seed ring 0: every empty pixel with at least one 8-connected filled neighbor.
    for y in 0..height {
        let y0 = y.saturating_sub(1);
        let y1 = (y + 1).min(height - 1);
        for x in 0..width {
            let i = y * width + x;
            if state[i] != 0 {
                continue;
            }
            let x0 = x.saturating_sub(1);
            let x1 = (x + 1).min(width - 1);
            let mut touches_filled = false;
            'neighbors: for ny in y0..=y1 {
                let row = ny * width;
                for nx in x0..=x1 {
                    if state[row + nx] == 1 {
                        touches_filled = true;
                        break 'neighbors;
                    }
                }
            }
            if touches_filled {
                state[i] = 2;
                push_index(&mut frontier, i)?;
            }
        }
    }

    for ring in 0..radius_px {
        if frontier.is_empty() {
            break;
        }
        // Only previous-ring (`state == 1`) pixels are read, so writing RGB in place is exact.
        for &i in &frontier {
            let (x, y) = (i % width, i / width);
            let y0 = y.saturating_sub(1);
            let y1 = (y + 1).min(height - 1);
            let x0 = x.saturating_sub(1);
            let x1 = (x + 1).min(width - 1);
            if let Some(table) = &srgb_table {
                let mut sum = [0.0f64; 3];
                let mut count = 0u32;
                for ny in y0..=y1 {
                    let row = ny * width;
                    for nx in x0..=x1 {
                        let j = row + nx;
                        if state[j] == 1 {
                            let neighbor = pixels[j];
                            sum[0] += table[usize::from(neighbor[0])];
                            sum[1] += table[usize::from(neighbor[1])];
                            sum[2] += table[usize::from(neighbor[2])];
                            count += 1;
                        }
                    }
                }
                let inv = 1.0 / f64::from(count);
                pixels[i][..3]
                    .copy_from_slice(&sum.map(|v| (linear_to_srgb(v * inv) * 255.0).round() as u8));
            } else {
                let mut sum = [0u16; 3];
                let mut count = 0u16;
                for ny in y0..=y1 {
                    let row = ny * width;
                    for nx in x0..=x1 {
                        let j = row + nx;
                        if state[j] == 1 {
                            for (total, value) in sum.iter_mut().zip(pixels[j]) {
                                *total += u16::from(value);
                            }
                            count += 1;
                        }
                    }
                }
                pixels[i][..3].copy_from_slice(&sum.map(|v| ((v + count / 2) / count) as u8));
            }
        }
        for &i in &frontier {
            state[i] = 1;
        }
        if ring + 1 < radius_px {
            next_frontier.clear();
            for &i in &frontier {
                let (x, y) = (i % width, i / width);
                let y0 = y.saturating_sub(1);
                let y1 = (y + 1).min(height - 1);
                let x0 = x.saturating_sub(1);
                let x1 = (x + 1).min(width - 1);
                for ny in y0..=y1 {
                    let row = ny * width;
                    for nx in x0..=x1 {
                        let j = row + nx;
                        if state[j] == 0 {
                            state[j] = 2;
                            push_index(&mut next_frontier, j)?;
                        }
                    }
                }
            }
            std::mem::swap(&mut frontier, &mut next_frontier);
        }
    }
    Ok(())
}

#[cfg(feature = "mip-bake")]
pub(super) fn bc_variant(format: ImageFormat) -> Result<CompressionVariant, ImageAssetCreateError> {
    match format {
        ImageFormat::Bc4 => Ok(CompressionVariant::BC4),
        ImageFormat::Bc5 => Ok(CompressionVariant::BC5),
        ImageFormat::Bc7 => Ok(CompressionVariant::BC7(BC7Settings::alpha_basic())),
        _ => Err(ImageAssetCreateError::UnsupportedBlockCodec { format }),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Rgba8Filter {
    Color,
    Normal,
    AlphaWeightedColor,
}

pub(super) fn pixel_buffer(bytes: usize) -> Result<Vec<u8>, ImageAssetCreateError> {
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(bytes)
        .map_err(|_| ImageAssetCreateError::AllocationFailed { bytes })?;
    Ok(buffer)
}

/// Resamples a validated RGBA8 level to its floor-halved successor with a box filter.
pub(super) fn downsample_rgba8(
    extent: ImageExtent,
    pixels: &[u8],
    color_space: ImageColorSpace,
    filter: Rgba8Filter,
) -> Result<Vec<u8>, ImageAssetCreateError> {
    let width = (extent.width / 2).max(1);
    let height = (extent.height / 2).max(1);
    let source_width = extent.width as usize;
    let (pixels, _) = pixels.as_chunks::<4>();
    let srgb_table: Option<[f64; 256]> = (color_space == ImageColorSpace::Srgb
        && filter != Rgba8Filter::Normal)
        .then(|| std::array::from_fn(|code| srgb_to_linear(code as f64 / 255.0)));
    let alpha_weighted = filter == Rgba8Filter::AlphaWeightedColor;
    let area = f64::from(extent.width) * f64::from(extent.height);
    let mut result = pixel_buffer(width as usize * height as usize * 4)?;

    for dst_y in 0..height {
        for dst_x in 0..width {
            let mut sum = [0.0; 4];
            for (src_y, weight_y) in box_taps(dst_y, extent.height, height) {
                for (src_x, weight_x) in box_taps(dst_x, extent.width, width) {
                    let pixel = pixels[src_y * source_width + src_x];
                    let weight = (weight_x * weight_y) as f64;
                    let alpha_weight = f64::from(pixel[3]) * weight;
                    let rgb_weight = if alpha_weighted { alpha_weight } else { weight };
                    for channel in 0..3 {
                        let value = srgb_table.as_ref().map_or_else(
                            || f64::from(pixel[channel]),
                            |table| table[usize::from(pixel[channel])],
                        );
                        sum[channel] += value * rgb_weight;
                    }
                    sum[3] += alpha_weight;
                }
            }
            let [red, green, blue, alpha] = sum;
            let rgb_area = if alpha_weighted && alpha > 0.0 {
                alpha
            } else {
                area
            };
            let rgb = [red, green, blue].map(|value| value / rgb_area);
            let [red, green, blue] = if filter == Rgba8Filter::Normal {
                normalize_normal(rgb)
            } else if srgb_table.is_some() {
                rgb.map(|value| (linear_to_srgb(value) * 255.0).round() as u8)
            } else {
                rgb.map(|value| value.round() as u8)
            };
            result.extend_from_slice(&[red, green, blue, (alpha / area).round() as u8]);
        }
    }
    Ok(result)
}

/// Resamples a validated linear RGBA16F level to its floor-halved successor with an area-weighted
/// linear `f64` box filter, clamping RGB to `[0.0, 65504.0]` and alpha to `[0.0, 1.0]`.
pub(super) fn downsample_rgba16f(
    extent: ImageExtent,
    pixels: &[u8],
) -> Result<Vec<u8>, ImageAssetCreateError> {
    const MAX_HDR_HALF: f64 = nara_core::MAX_HALF_FLOAT as f64;
    let width = (extent.width / 2).max(1);
    let height = (extent.height / 2).max(1);
    let source_width = extent.width as usize;
    let (pixels, remainder) = pixels.as_chunks::<8>();
    if !remainder.is_empty() || pixels.len() != extent.pixel_count() as usize {
        return Err(ImageAssetCreateError::InvalidHdrPixel);
    }
    let area = f64::from(extent.width) * f64::from(extent.height);
    let mut result = pixel_buffer(width as usize * height as usize * 8)?;

    for dst_y in 0..height {
        for dst_x in 0..width {
            let mut sum = [0.0_f64; 4];
            for (src_y, weight_y) in box_taps(dst_y, extent.height, height) {
                for (src_x, weight_x) in box_taps(dst_x, extent.width, width) {
                    let pixel = pixels[src_y * source_width + src_x];
                    let weight = (weight_x * weight_y) as f64;
                    for channel in 0..4 {
                        let bits = u16::from_le_bytes([pixel[channel * 2], pixel[channel * 2 + 1]]);
                        let value = f64::from(f16_to_f32(bits));
                        if !value.is_finite() {
                            return Err(ImageAssetCreateError::InvalidHdrPixel);
                        }
                        sum[channel] += value * weight;
                    }
                }
            }
            for (channel, total) in sum.into_iter().enumerate() {
                let avg = total / area;
                if !avg.is_finite() {
                    return Err(ImageAssetCreateError::InvalidHdrPixel);
                }
                let limit = if channel < 3 { MAX_HDR_HALF } else { 1.0 };
                let clamped = avg.clamp(0.0, limit) as f32;
                result.extend_from_slice(&f32_to_f16(clamped).to_le_bytes());
            }
        }
    }
    Ok(result)
}

const ALPHA_SCALE_ONE: u64 = 1 << 24;

/// Adjusts a complete RGBA8 mip chain against its untouched base coverage. Filtering the whole
/// chain before this pass keeps one level's correction from biasing the next level's averages.
fn preserve_alpha_coverage(
    extent: ImageExtent,
    pixels: &mut [u8],
    color_space: ImageColorSpace,
    flags: ImageFlags,
    cutoff: u8,
) {
    let base_count = extent.pixel_count();
    let (base, mut remaining) = pixels.split_at_mut(base_count as usize * 4);
    let base_covered = base
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[3] >= cutoff)
        .count() as u64;
    let premultiplied = flags.contains(ImageFlags::PREMULTIPLIED_ALPHA);
    for level in 1..extent.mip_level_count() {
        let mip = extent.mip_extent(level).expect("validated mip count");
        let (bytes, rest) = remaining.split_at_mut(mip.pixel_count() as usize * 4);
        remaining = rest;
        let (pixels, _) = bytes.as_chunks_mut::<4>();
        let scale = alpha_coverage_scale(pixels, cutoff, base_count, base_covered);
        if scale == ALPHA_SCALE_ONE && !premultiplied {
            continue;
        }
        for pixel in pixels {
            let alpha = ((u64::from(pixel[3]) * scale + ALPHA_SCALE_ONE / 2) / ALPHA_SCALE_ONE)
                .min(255) as u8;
            if premultiplied && (alpha != pixel[3] || alpha == 0) {
                rescale_premultiplied_rgb(pixel, alpha, color_space);
            }
            pixel[3] = alpha;
        }
    }
}

fn alpha_coverage_scale(pixels: &[[u8; 4]], cutoff: u8, base_count: u64, base_covered: u64) -> u64 {
    let mut counts = [0_u64; 257];
    for pixel in pixels {
        counts[usize::from(pixel[3])] += 1;
    }
    for alpha in (1..256).rev() {
        counts[alpha] += counts[alpha + 1];
    }
    // Rounding the scaled alpha to RGBA8 passes at (cutoff - 0.5) code units. The
    // fixed-point scale resolves every crossing for input codes 1 through 255.
    let boundary = u64::from(cutoff) * ALPHA_SCALE_ONE - ALPHA_SCALE_ONE / 2;
    let coverage = |scale: u64| {
        if scale == 0 {
            return 0;
        }
        counts[boundary.div_ceil(scale).min(256) as usize] * base_count
    };
    // Compare exact coverage ratios without rounding the target to a whole texel.
    let target = base_covered * pixels.len() as u64;
    let current = coverage(ALPHA_SCALE_ONE);
    if current == target {
        return ALPHA_SCALE_ONE;
    }
    let max_scale = u64::from(cutoff) * ALPHA_SCALE_ONE;
    let crossing = first_scale(0, max_scale, |scale| coverage(scale) >= target);
    let below = coverage(crossing.saturating_sub(1));
    let above = coverage(crossing);
    // Equal alpha codes can make the coverage jump across the target on coarse mips.
    let best_coverage = if below.abs_diff(target) <= above.abs_diff(target) {
        below
    } else {
        above
    };
    if current.abs_diff(target) <= best_coverage.abs_diff(target) {
        return ALPHA_SCALE_ONE;
    }
    // Within the chosen coverage plateau, keep the scale as close to unity as possible.
    if best_coverage > current {
        first_scale(ALPHA_SCALE_ONE, max_scale, |scale| {
            coverage(scale) >= best_coverage
        })
    } else {
        first_scale(0, ALPHA_SCALE_ONE, |scale| coverage(scale) > best_coverage) - 1
    }
}

fn first_scale(mut low: u64, mut high: u64, accepts: impl Fn(u64) -> bool) -> u64 {
    while low < high {
        let mid = low + (high - low) / 2;
        if accepts(mid) {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    low
}

fn rescale_premultiplied_rgb(pixel: &mut [u8; 4], alpha: u8, color_space: ImageColorSpace) {
    if pixel[3] == 0 || alpha == 0 {
        pixel[..3].fill(0);
        return;
    }
    // Use the actual quantized and saturated alpha ratio. RGB is premultiplied in linear light.
    let ratio = f64::from(alpha) / f64::from(pixel[3]);
    let limit = f64::from(alpha) / 255.0;
    for channel in &mut pixel[..3] {
        let encoded = f64::from(*channel) / 255.0;
        let adjusted = match color_space {
            ImageColorSpace::Linear => (encoded * ratio).min(limit),
            ImageColorSpace::Srgb => linear_to_srgb((srgb_to_linear(encoded) * ratio).min(limit)),
        };
        *channel = (adjusted * 255.0).round() as u8;
    }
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
pub(super) fn encode_blocks(
    extent: ImageExtent,
    pixels: &[u8],
    variant: CompressionVariant,
) -> Vec<u8> {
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
        for (row_index, row) in block.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let start = (top + row_index).min(height - 1) * width + left;
            let (valid, padding) = row.split_at_mut(valid_width);
            valid.copy_from_slice(&pixels[start..start + valid_width]);
            padding.fill(pixels[start + valid_width - 1]);
        }
        compress_rgba8(variant, block.as_flattened(), compressed, 4, 4, 16);
    }
    result
}
