//! Shared offscreen PNG verification helpers for Nara showcase examples.
//!
//! Keeps `--verify --output-dir <dir>` consistent across native hardware GPUs and
//! CI software Vulkan without duplicating readback checks or PNG serialization.

#![allow(dead_code)]

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use nara::render_core::Extent2d;
use nara::render_wgpu::{OffscreenRunner, write_rgba8_png};

pub type CaptureResult<T> = Result<T, Box<dyn Error>>;

/// Resolves the output directory for `--verify`, creating it when requested.
pub fn prepare_output_dir(output_dir: Option<&Path>) -> CaptureResult<Option<PathBuf>> {
    match output_dir {
        Some(dir) => {
            fs::create_dir_all(dir)?;
            Ok(Some(dir.to_path_buf()))
        }
        None => Ok(None),
    }
}

/// Drives `warmup` headless frames without GPU readback, steps one rendered frame,
/// reads back the primary render target, validates non-blank pixel variance, and
/// writes `<dir>/<filename>` when `output_dir` is `Some`.
pub fn capture_shot(
    runner: &mut OffscreenRunner,
    extent: Extent2d,
    warmup_frames: u32,
    dt: Duration,
    output_dir: Option<&Path>,
    filename: &str,
) -> CaptureResult<Vec<u8>> {
    for _ in 0..warmup_frames {
        runner.runtime_mut().drive(dt)?;
    }
    let frame = runner.step_frames(1, dt)?;
    let rgba = runner.readback_primary(&frame)?;
    validate_rgba(&rgba, extent, filename)?;
    if let Some(dir) = output_dir {
        write_rgba8_png(dir.join(filename), extent.width, extent.height, &rgba)?;
    }
    Ok(rgba)
}

/// Checks that an RGBA8 readback buffer matches `extent` and is visually non-uniform.
pub fn validate_rgba(rgba: &[u8], extent: Extent2d, label: &str) -> CaptureResult<()> {
    let expected_bytes = (extent.width as usize)
        .checked_mul(extent.height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or("offscreen frame dimensions overflow RGBA byte count")?;
    if rgba.len() != expected_bytes || extent.width == 0 || extent.height == 0 {
        return Err(format!(
            "{label}: unexpected RGBA buffer size {} for {}x{}",
            rgba.len(),
            extent.width,
            extent.height
        )
        .into());
    }
    ensure_non_blank(rgba, label)
}

fn ensure_non_blank(rgba: &[u8], label: &str) -> CaptureResult<()> {
    let pixels = rgba.len() / 4;
    if pixels == 0 {
        return Err(format!("{label}: empty frame").into());
    }
    let pixels_rgba = rgba.as_chunks::<4>().0;
    for channel in 0..3 {
        let sum: u64 = pixels_rgba.iter().map(|px| u64::from(px[channel])).sum();
        let mean = (sum / pixels as u64) as i16;
        let varied = pixels_rgba
            .iter()
            .filter(|px| (i16::from(px[channel]) - mean).abs() > 4)
            .count();
        if varied >= (pixels / 100).max(1) {
            return Ok(());
        }
    }
    Err(format!("{label}: captured frame is blank or nearly uniform").into())
}
