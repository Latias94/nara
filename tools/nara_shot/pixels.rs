use std::{io::Cursor, path::Path};

use crate::wire::{CaptureComparison, CaptureComparisonBudgets, CapturePixelSummary};
use image::{
    DynamicImage, ImageDecoder, ImageEncoder, Limits, RgbaImage,
    codecs::png::{PngDecoder, PngEncoder},
};
use nara::core::vfs::write_atomic;
use nara_dev_protocol::visual_verification::{Budget, ColorConversion};

const MAX_REFERENCE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum PixelError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Png(#[from] image::ImageError),
    #[error("strict PNG capture is blank (uniform color or fully transparent)")]
    Blank,
    #[error("strict PNG capture has invalid RGBA dimensions or byte length ({0} x {1})")]
    InvalidRgba(u32, u32),
    #[error("strict PNG integrity check failed (incomplete PNG or pixel mismatch)")]
    Integrity,
    #[error("image is {actual:?}, expected {expected:?}")]
    Dimensions {
        expected: (u32, u32),
        actual: (u32, u32),
    },
}

pub fn read_reference(path: &Path, width: u32, height: u32) -> Result<RgbaImage, PixelError> {
    let bytes = nara::core::vfs::open_and_read_bounded(path, MAX_REFERENCE_BYTES)?;
    decode_reference(&bytes, width, height)
}

fn decode_reference(bytes: &[u8], width: u32, height: u32) -> Result<RgbaImage, PixelError> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(128 * 1024 * 1024);
    let decoder = PngDecoder::with_limits(Cursor::new(bytes), limits)?;
    let actual = decoder.dimensions();
    if actual != (width, height) {
        return Err(PixelError::Dimensions {
            expected: (width, height),
            actual,
        });
    }
    Ok(DynamicImage::from_decoder(decoder)?.into_rgba8())
}

/// Validate the converted view before publishing any of its attachments.
pub fn validate_pixels(pixels: &[u8], width: u32, height: u32) -> Result<(), PixelError> {
    if !(1..=4096).contains(&width)
        || !(1..=4096).contains(&height)
        || pixels.len() != (width * height * 4) as usize
    {
        return Err(PixelError::InvalidRgba(width, height));
    }
    let pixels = pixels.as_chunks::<4>().0;
    if pixels.iter().all(|pixel| pixel == &pixels[0]) || pixels.iter().all(|pixel| pixel[3] == 0) {
        return Err(PixelError::Blank);
    }
    Ok(())
}

fn validate_encoded_png(
    png: &[u8],
    pixels: &[u8],
    width: u32,
    height: u32,
) -> Result<(), PixelError> {
    if !png.ends_with(b"\0\0\0\0IEND\xaeB`\x82")
        || decode_reference(png, width, height)?.as_raw() != pixels
    {
        return Err(PixelError::Integrity);
    }
    Ok(())
}

pub fn write_png(
    path: &Path,
    pixels: &[u8],
    width: u32,
    height: u32,
    color_type: image::ExtendedColorType,
    strict: bool,
) -> Result<String, PixelError> {
    let mut png = Vec::new();
    PngEncoder::new(&mut png).write_image(pixels, width, height, color_type)?;
    if strict {
        validate_encoded_png(&png, pixels, width, height)?;
    }
    write_atomic(path, &png)?;
    Ok(blake3::hash(&png).to_hex().to_string())
}

pub fn convert(pixels: &mut [u8], conversion: ColorConversion) {
    if conversion == ColorConversion::Opaque {
        for [_, _, _, alpha] in pixels.as_chunks_mut::<4>().0 {
            *alpha = 255;
        }
        return;
    }
    let linear = std::array::from_fn::<_, 256, _>(|index| {
        let encoded = index as f32 / 255.0;
        if encoded <= 0.04045 {
            encoded / 12.92
        } else {
            ((encoded + 0.055) / 1.055).powf(2.4)
        }
    });
    for [red, green, blue, alpha] in pixels.as_chunks_mut::<4>().0 {
        if *alpha == 255 {
            continue;
        }
        for channel in [red, green, blue] {
            if *alpha == 0 {
                *channel = 0;
                continue;
            }
            let value =
                (linear[usize::from(*channel)] / (f32::from(*alpha) / 255.0)).clamp(0.0, 1.0);
            let encoded = if value <= 0.0031308 {
                value * 12.92
            } else {
                1.055 * value.powf(1.0 / 2.4) - 0.055
            };
            *channel = (encoded * 255.0).round() as u8;
        }
    }
}

pub fn summarize(pixels: &[u8]) -> CapturePixelSummary {
    let (non_black, non_transparent) = pixels.as_chunks::<4>().0.iter().fold(
        (0, 0),
        |(non_black, non_transparent), [red, green, blue, alpha]| {
            (
                non_black + usize::from(*red != 0 || *green != 0 || *blue != 0),
                non_transparent + usize::from(*alpha != 0),
            )
        },
    );
    CapturePixelSummary {
        non_black_pixels: non_black as u64,
        non_transparent_pixels: non_transparent as u64,
    }
}

pub fn compare(
    pixels: &[u8],
    reference: &RgbaImage,
    path: &Path,
    budget: Budget,
) -> CaptureComparison {
    let (mut largest, mut total, mut outliers) = (0, 0_u64, 0);
    for (actual, expected) in pixels.as_chunks::<4>().0.iter().zip(reference.pixels()) {
        let diff =
            std::array::from_fn::<_, 4, _>(|channel| actual[channel].abs_diff(expected.0[channel]));
        let peak = diff.into_iter().max().unwrap_or_default();
        largest = largest.max(peak);
        total += diff.into_iter().map(u64::from).sum::<u64>();
        outliers += usize::from(peak > budget.channel_tolerance);
    }
    let mean = total as f64 / pixels.len() as f64;
    let ratio = outliers as f64 / (pixels.len() / 4) as f64;
    let mut exceeded = Vec::new();
    if budget.max_channel_diff.is_some_and(|limit| largest > limit) {
        exceeded.push("max_channel_diff".into());
    }
    if budget.max_mean_abs_error.is_some_and(|limit| mean > limit) {
        exceeded.push("max_mean_abs_error".into());
    }
    if budget.max_outlier_ratio.is_some_and(|limit| ratio > limit) {
        exceeded.push("max_outlier_ratio".into());
    }
    CaptureComparison {
        reference: path.to_string_lossy().into_owned(),
        passed: exceeded.is_empty(),
        exceeded_budgets: exceeded,
        channel_tolerance: budget.channel_tolerance,
        max_channel_diff: largest,
        mean_abs_error: mean,
        outlier_pixels: outliers as u64,
        outlier_ratio: ratio,
        budgets: CaptureComparisonBudgets {
            max_channel_diff: budget.max_channel_diff,
            max_mean_abs_error: budget.max_mean_abs_error,
            max_outlier_ratio: budget.max_outlier_ratio,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_rejects_uniform_transparent_and_malformed_views() {
        for pixels in [[0; 8], [255; 8], [1, 2, 3, 0, 4, 5, 6, 0]] {
            assert!(matches!(
                validate_pixels(&pixels, 2, 1),
                Err(PixelError::Blank)
            ));
        }
        assert!(matches!(
            validate_pixels(&[], 0, 1),
            Err(PixelError::InvalidRgba(..))
        ));
        assert!(matches!(
            validate_pixels(&[0; 7], 2, 1),
            Err(PixelError::InvalidRgba(..))
        ));
    }

    #[test]
    fn strict_accepts_valid_png_and_rejects_corruption() {
        let pixels = [1, 2, 3, 255, 4, 5, 6, 255];
        validate_pixels(&pixels, 2, 1).unwrap();
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(&pixels, 2, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        validate_encoded_png(&png, &pixels, 2, 1).unwrap();
        assert!(validate_encoded_png(&png, &pixels, 1, 2).is_err());
        assert!(validate_encoded_png(&png, &[0; 8], 2, 1).is_err());
        png.pop();
        assert!(validate_encoded_png(&png, &pixels, 2, 1).is_err());
    }

    #[test]
    fn unpremultiplication_operates_in_linear_space() {
        let mut pixels = [188, 137, 0, 128, 4, 5, 6, 0, 9, 8, 7, 255];
        convert(&mut pixels, ColorConversion::Straight);
        assert_eq!(pixels, [255, 187, 0, 128, 0, 0, 0, 0, 9, 8, 7, 255]);
        assert_eq!(
            summarize(&pixels),
            CapturePixelSummary {
                non_black_pixels: 2,
                non_transparent_pixels: 2
            }
        );
    }

    #[test]
    fn compositing_over_black_keeps_srgb_channels_and_makes_alpha_opaque() {
        let mut pixels = [188, 137, 0, 128, 0, 0, 0, 0];
        convert(&mut pixels, ColorConversion::Opaque);
        assert_eq!(pixels, [188, 137, 0, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn reference_dimensions_are_bounded_before_decoding() {
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(&vec![0; 4097 * 4], 4097, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        assert!(matches!(
            decode_reference(&png, 4097, 1),
            Err(PixelError::Png(image::ImageError::Limits(_)))
        ));
    }

    #[test]
    fn comparisons_use_all_four_channels_and_independent_budgets() {
        let reference = RgbaImage::from_pixel(2, 1, image::Rgba([0, 0, 0, 255]));
        let actual = [2, 0, 0, 255, 0, 0, 0, 251];
        let budget = Budget {
            channel_tolerance: 2,
            max_channel_diff: Some(4),
            max_mean_abs_error: Some(0.75),
            max_outlier_ratio: Some(0.5),
        };
        let path = Path::new("reference.png");
        let report = compare(&actual, &reference, path, budget);
        assert!(report.passed);
        assert_eq!(report.max_channel_diff, 4);
        assert_eq!(report.mean_abs_error, 0.75);
        assert_eq!(report.outlier_ratio, 0.5);
        let stricter = Budget {
            max_channel_diff: Some(3),
            max_mean_abs_error: Some(0.74),
            max_outlier_ratio: Some(0.49),
            ..budget
        };
        assert_eq!(
            compare(&actual, &reference, path, stricter).exceeded_budgets,
            [
                "max_channel_diff",
                "max_mean_abs_error",
                "max_outlier_ratio"
            ]
        );
    }
}
