//! Compare decoded, straight RGBA8 pixels in encoded color space.

use std::{io::Cursor, path::Path};

use image::{
    DynamicImage, ImageEncoder, Limits, RgbaImage,
    codecs::png::{PngDecoder, PngEncoder},
};
use nara_core::vfs::{open_and_read_bounded, write_atomic};
use nara_dev_protocol::visual_verification::{OutputValidationError, validate_png_output};
pub use nara_dev_protocol::visual_verification::{VisualDiffReport, VisualTolerance};

#[derive(Debug, thiserror::Error)]
pub enum VisualDiffError {
    #[error(
        "expected two nonempty {width}x{height} RGBA8 buffers, got {actual} and {golden} bytes"
    )]
    InvalidBuffers {
        width: u32,
        height: u32,
        actual: usize,
        golden: usize,
    },
    #[error("image dimensions differ: actual {actual:?}, golden {golden:?}")]
    Dimensions {
        actual: (u32, u32),
        golden: (u32, u32),
    },
    #[error("expected min_ssim in [-1, 1] and MAE and mismatch limits in [0, 1]")]
    InvalidTolerance,
    #[error(transparent)]
    InvalidOutput(std::io::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Png(#[from] image::ImageError),
}

/// Failure category shared by diff callers, independent of the output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisualDiffFailure {
    Domain,
    Usage,
    Tool,
}

impl VisualDiffError {
    pub fn failure_kind(&self) -> VisualDiffFailure {
        match self {
            Self::Dimensions { .. } => VisualDiffFailure::Domain,
            Self::InvalidTolerance | Self::InvalidBuffers { .. } | Self::InvalidOutput(_) => {
                VisualDiffFailure::Usage
            }
            Self::Io(_) | Self::Png(_) => VisualDiffFailure::Tool,
        }
    }
}

// Rec. 709 luma on sRGB code values, normalized to the unit interval.
fn luma([r, g, b, _]: [u8; 4]) -> f64 {
    (2126.0 * f64::from(r) + 7152.0 * f64::from(g) + 722.0 * f64::from(b)) / 2_550_000.0
}

#[derive(Default)]
struct Block {
    count: u32,
    x: f64,
    y: f64,
    xx: f64,
    yy: f64,
    xy: f64,
}

impl Block {
    fn add(&mut self, x: f64, y: f64) {
        self.count += 1;
        self.x += x;
        self.y += y;
        self.xx += x * x;
        self.yy += y * y;
        self.xy += x * y;
    }

    fn ssim(&self) -> f64 {
        const C1: f64 = 0.01 * 0.01;
        const C2: f64 = 0.03 * 0.03;
        let n = f64::from(self.count);
        let (x, y) = (self.x / n, self.y / n);
        let (vx, vy) = (self.xx / n - x * x, self.yy / n - y * y);
        let covariance = self.xy / n - x * y;
        let luminance = (2.0 * x * y + C1) / (x * x + y * y + C1);
        let structure = (2.0 * covariance + C2) / (vx + vy + C2);
        (luminance * structure).clamp(-1.0, 1.0)
    }
}

/// Compute population SSIM on non-overlapping 8x8 blocks, weighting partial
/// edge blocks by pixel count. Threshold failures return a report with passed=false.
pub fn compare_rgba8(
    actual: &[u8],
    golden: &[u8],
    width: u32,
    height: u32,
    tolerance: VisualTolerance,
) -> Result<VisualDiffReport, VisualDiffError> {
    let count = u64::from(width) * u64::from(height);
    if count == 0
        || actual.len() != golden.len()
        || count.checked_mul(4) != Some(actual.len() as u64)
    {
        return Err(VisualDiffError::InvalidBuffers {
            width,
            height,
            actual: actual.len(),
            golden: golden.len(),
        });
    }
    if !tolerance.is_valid() {
        return Err(VisualDiffError::InvalidTolerance);
    }
    let actual = actual.as_chunks::<4>().0;
    let golden = golden.as_chunks::<4>().0;
    let (w, h) = (width as usize, height as usize);
    let mut sums = [0_u64; 4];
    let mut squares = 0_u64;
    let mut luma_error = 0.0;
    let mut similarity = 0.0;
    let mut max_channel_delta = 0;
    let mut mismatch_pixels = 0;
    for top in (0..h).step_by(8) {
        for left in (0..w).step_by(8) {
            let mut block = Block::default();
            for row in top..(top + 8).min(h) {
                for col in left..(left + 8).min(w) {
                    let i = row * w + col;
                    let (a, b) = (actual[i], golden[i]);
                    let mut peak = 0;
                    for ((sum, x), y) in sums.iter_mut().zip(a).zip(b) {
                        let delta = x.abs_diff(y);
                        peak = peak.max(delta);
                        *sum += u64::from(delta);
                        squares += u64::from(delta).pow(2);
                    }
                    max_channel_delta = max_channel_delta.max(peak);
                    mismatch_pixels += u64::from(peak > tolerance.channel_tolerance);
                    let (x, y) = (luma(a), luma(b));
                    block.add(x, y);
                    luma_error += (x - y).abs();
                }
            }
            similarity += block.ssim() * f64::from(block.count);
        }
    }
    let n = count as f64;
    let channel_mae = sums.map(|sum| sum as f64 / (255.0 * n));
    let mae = channel_mae.iter().sum::<f64>() / 4.0;
    let rmse = (squares as f64 / (4.0 * n)).sqrt() / 255.0;
    let psnr_db = if squares == 0 {
        f64::INFINITY
    } else {
        -20.0 * rmse.log10()
    };
    let ssim = similarity / n;
    let mismatch_ratio = mismatch_pixels as f64 / n;
    let mut failure_reasons = Vec::new();
    if ssim < tolerance.min_ssim {
        failure_reasons.push(format!("SSIM {ssim} below {}", tolerance.min_ssim));
    }
    if mae > tolerance.max_mae {
        failure_reasons.push(format!("MAE {mae} exceeds {}", tolerance.max_mae));
    }
    if mismatch_ratio > tolerance.max_mismatch_ratio {
        failure_reasons.push(format!(
            "mismatch ratio {mismatch_ratio} exceeds {}",
            tolerance.max_mismatch_ratio
        ));
    }
    Ok(VisualDiffReport {
        width,
        height,
        tolerance,
        channel_mae,
        luma_mae: luma_error / n,
        mae,
        rmse,
        psnr_db,
        ssim,
        max_channel_delta,
        mismatch_pixels,
        mismatch_ratio,
        passed: failure_reasons.is_empty(),
        failure_reasons,
        diff_image_path: None,
    })
}

fn heatmap(actual: &[u8], golden: &[u8]) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(actual.len());
    for (a, b) in actual
        .as_chunks::<4>()
        .0
        .iter()
        .zip(golden.as_chunks::<4>().0)
    {
        let peak = a
            .iter()
            .zip(b)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or_default();
        let color = match peak {
            0 => {
                let dim = (luma(*b) * 255.0 * 0.3).round() as u8;
                [dim, dim, dim, 255]
            }
            1..=64 => [255, 255 - (peak - 1) * 2, 0, 255],
            _ => {
                let t = f64::from(peak - 64) / 191.0;
                [
                    255,
                    (129.0 * (1.0 - t)).round() as u8,
                    (255.0 * t).round() as u8,
                    255,
                ]
            }
        };
        pixels.extend_from_slice(&color);
    }
    pixels
}

fn read_png(path: &Path) -> Result<RgbaImage, VisualDiffError> {
    let bytes = open_and_read_bounded(path, 64 * 1024 * 1024)?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(128 * 1024 * 1024);
    let decoder = PngDecoder::with_limits(Cursor::new(bytes), limits)?;
    Ok(DynamicImage::from_decoder(decoder)?.into_rgba8())
}

/// Compare two PNGs within the capture tool's decode limits. An optional heatmap
/// displays every nonzero delta, including changes within the tolerance budget.
pub fn assert_png_matches(
    actual_path: &Path,
    golden_path: &Path,
    tolerance: VisualTolerance,
    diff_out: Option<&Path>,
) -> Result<VisualDiffReport, VisualDiffError> {
    if !tolerance.is_valid() {
        return Err(VisualDiffError::InvalidTolerance);
    }
    let actual = read_png(actual_path)?;
    let golden = read_png(golden_path)?;
    if actual.dimensions() != golden.dimensions() {
        return Err(VisualDiffError::Dimensions {
            actual: actual.dimensions(),
            golden: golden.dimensions(),
        });
    }
    let (width, height) = actual.dimensions();
    let mut report = compare_rgba8(&actual, &golden, width, height, tolerance)?;
    if let Some(path) = diff_out {
        let dest =
            validate_png_output(path, &[actual_path, golden_path]).map_err(|err| match err {
                OutputValidationError::InvalidRequest(error) => VisualDiffError::InvalidOutput(
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, error),
                ),
                OutputValidationError::Io(error) => VisualDiffError::Io(error),
            })?;
        let mut png = Vec::new();
        PngEncoder::new(&mut png).write_image(
            &heatmap(&actual, &golden),
            width,
            height,
            image::ExtendedColorType::Rgba8,
        )?;
        write_atomic(&dest, &png)?;
        report.diff_image_path = Some(path.to_owned());
    }
    Ok(report)
}

#[cfg(test)]
mod tests;
