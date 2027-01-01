use std::{
    fs,
    io::{self, Cursor, Write},
    path::{Path, PathBuf},
};

use crate::shot::wire::{CaptureComparison, CaptureComparisonBudgets, CapturePixelSummary};
use image::{
    DynamicImage, ImageDecoder, ImageEncoder, Limits, RgbaImage,
    codecs::png::{PngDecoder, PngEncoder},
};
use nara_core::{
    identity::try_uuid_v7,
    vfs::{open_regular, sync_parent_directory, write_atomic},
};
use nara_dev_protocol::visual_verification::{Budget, ColorConversion};

const MAX_REFERENCE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum PixelError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Png(#[from] image::ImageError),
    #[error("capture is blank (no visible scene or UI draws, uniform color or fully transparent)")]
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
    let bytes = nara_core::vfs::open_and_read_bounded(path, MAX_REFERENCE_BYTES)?;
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

/// Inspect alpha before opaque conversion discards it, then check the displayed color.
pub fn convert_view(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    conversion: ColorConversion,
) -> Result<(), PixelError> {
    validate_raw(pixels, width, height)?;
    convert(pixels, conversion);
    let pixels = pixels.as_chunks::<4>().0;
    if pixels.iter().all(|pixel| pixel == &pixels[0]) {
        return Err(PixelError::Blank);
    }
    Ok(())
}

pub fn validate_content(world_instances: usize, ui_draws: usize) -> Result<(), PixelError> {
    if world_instances == 0 && ui_draws == 0 {
        return Err(PixelError::Blank);
    }
    Ok(())
}

fn validate_raw(pixels: &[u8], width: u32, height: u32) -> Result<(), PixelError> {
    if !(1..=4096).contains(&width)
        || !(1..=4096).contains(&height)
        || pixels.len() != (width * height * 4) as usize
    {
        return Err(PixelError::InvalidRgba(width, height));
    }
    let pixels = pixels.as_chunks::<4>().0;
    if pixels.iter().all(|pixel| pixel[3] == 0) {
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

/// Private sibling of a validated destination. Drop removes abandoned staging files.
struct StagedPng(PathBuf);

impl StagedPng {
    fn create(
        target: &Path,
        write: impl FnOnce(&mut fs::File) -> io::Result<()>,
    ) -> io::Result<Self> {
        let path = target.with_file_name(format!(".nara-shot-{}.tmp", try_uuid_v7()?));
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        let guard = Self(path);
        write(&mut file)?;
        file.sync_all()?;
        Ok(guard)
    }
}

impl Drop for StagedPng {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.0);
        }
    }
}

/// All views and attachments share the primary PNG's already validated directory.
/// Each publication is atomic. Keep backups until the last publication succeeds.
#[derive(Default)]
pub struct PngBatch {
    files: Vec<PendingPng>,
}

struct OriginalBackup {
    path: PathBuf,
    needed: bool,
}
impl Drop for OriginalBackup {
    fn drop(&mut self) {
        if !self.needed {
            let _ = fs::remove_file(&self.path);
        }
    }
}
#[derive(Debug)]
pub struct RestoreFailure {
    pub target: PathBuf,
    pub backup: Option<PathBuf>,
    pub error: io::Error,
}
#[derive(Debug, thiserror::Error)]
pub enum BatchFailure {
    #[error("PNG publish failed for {target:?}: {source}, rollback failures: {rollback:?}")]
    Publish {
        target: PathBuf,
        source: io::Error,
        rollback: Vec<RestoreFailure>,
    },
    #[error("PNG directory sync failed for {target:?}: {source}, rollback failures: {rollback:?}")]
    Sync {
        target: PathBuf,
        source: io::Error,
        rollback: Vec<RestoreFailure>,
    },
}
struct PendingPng {
    target: PathBuf,
    staged: StagedPng,
    backup: Option<OriginalBackup>,
}

impl PendingPng {
    fn prepare(&mut self) -> io::Result<()> {
        match open_regular(&self.target) {
            Ok(_) => {
                let path = self
                    .target
                    .with_file_name(format!(".nara-shot-{}.bak", try_uuid_v7()?));
                fs::hard_link(&self.target, &path)?;
                self.backup = Some(OriginalBackup {
                    path,
                    needed: false,
                });
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
    fn publish(&mut self) -> io::Result<()> {
        if let Some(backup) = &mut self.backup {
            fs::rename(&self.staged.0, &self.target)?;
            backup.needed = true;
            Ok(())
        } else {
            fs::hard_link(&self.staged.0, &self.target)
        }
    }
}

impl PngBatch {
    fn stage(&mut self, target: &Path, png: &[u8]) -> io::Result<()> {
        let staged = StagedPng::create(target, |file| file.write_all(png))?;
        self.files.push(PendingPng {
            target: target.to_owned(),
            staged,
            backup: None,
        });
        Ok(())
    }

    pub fn commit(self) -> io::Result<()> {
        self.commit_with(|from, to| fs::rename(from, to))
    }
    fn commit_with(mut self, restore: impl Fn(&Path, &Path) -> io::Result<()>) -> io::Result<()> {
        let mut targets = std::collections::HashSet::new();
        let mut published = 0;
        let result = (|| {
            for file in &mut self.files {
                if !targets.insert(file.target.clone()) {
                    return Err((
                        false,
                        file.target.clone(),
                        io::Error::new(io::ErrorKind::AlreadyExists, "duplicate PNG target"),
                    ));
                }
            }
            for file in &mut self.files {
                file.prepare()
                    .map_err(|e| (false, file.target.clone(), e))?;
            }
            for file in &mut self.files {
                file.publish()
                    .map_err(|e| (false, file.target.clone(), e))?;
                published += 1;
            }
            let mut synced = std::collections::HashSet::new();
            for file in &self.files {
                if synced.insert(file.target.parent()) {
                    sync_parent_directory(&file.target)
                        .map_err(|e| (true, file.target.clone(), e))?;
                }
            }
            Ok(())
        })();
        if let Err((sync, target, source)) = result {
            let mut rollback = Vec::new();
            for file in self.files[..published].iter_mut().rev() {
                let outcome = match &mut file.backup {
                    Some(b) => restore(&b.path, &file.target).map(|()| b.needed = false),
                    None => fs::remove_file(&file.target),
                };
                if let Err(error) = outcome {
                    rollback.push(RestoreFailure {
                        target: file.target.clone(),
                        backup: file.backup.as_ref().map(|b| b.path.clone()),
                        error,
                    });
                }
            }
            return Err(io::Error::new(
                source.kind(),
                if sync {
                    BatchFailure::Sync {
                        target,
                        source,
                        rollback,
                    }
                } else {
                    BatchFailure::Publish {
                        target,
                        source,
                        rollback,
                    }
                },
            ));
        }
        for backup in self.files.iter_mut().filter_map(|f| f.backup.as_mut()) {
            backup.needed = false;
        }
        Ok(())
    }
}

pub fn write_png(
    batch: Option<&mut PngBatch>,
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
    match batch {
        Some(batch) => batch.stage(path, &png)?,
        None => write_atomic(path, &png)?,
    }
    Ok(blake3::hash(&png).to_hex().to_string())
}

pub fn convert(pixels: &mut [u8], conversion: ColorConversion) {
    if conversion == ColorConversion::Opaque {
        for [_, _, _, alpha] in pixels.as_chunks_mut::<4>().0 {
            *alpha = 255;
        }
        return;
    }
    nara_render_host::png::unpremultiply_srgb_rgba8(pixels);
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
    let mut exceeded = Vec::new();
    let (mean, ratio) = if pixels.is_empty() || pixels.len() != reference.as_raw().len() {
        exceeded.push("invalid_pixel_count".into());
        (0.0, 0.0)
    } else {
        (
            total as f64 / pixels.len() as f64,
            outliers as f64 / (pixels.len() / 4) as f64,
        )
    };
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

    fn validate_pixels(pixels: &[u8], width: u32, height: u32) -> Result<(), PixelError> {
        convert_view(
            &mut pixels.to_vec(),
            width,
            height,
            ColorConversion::Straight,
        )
    }

    #[test]
    fn acceptance_requires_scene_or_hud_and_observable_pixels() {
        assert!(validate_content(0, 0).is_err());
        assert!(validate_content(0, 1).is_ok());
        assert!(validate_content(1, 0).is_ok());
        let mut flat = [0, 0, 0, 255, 0, 0, 0, 255];
        assert!(convert_view(&mut flat, 2, 1, ColorConversion::Straight).is_err());
        flat[0] = 255;
        convert_view(&mut flat, 2, 1, ColorConversion::Straight).unwrap();
    }
    #[test]
    fn opaque_conversion_cannot_hide_transparency_or_create_a_uniform_view() {
        let mut transparent = [1, 2, 3, 0, 4, 5, 6, 0];
        assert!(matches!(
            convert_view(&mut transparent, 2, 1, ColorConversion::Opaque),
            Err(PixelError::Blank)
        ));
        assert_eq!(transparent, [1, 2, 3, 0, 4, 5, 6, 0]);
        let mut alpha_only = [1, 2, 3, 10, 1, 2, 3, 30];
        assert!(matches!(
            convert_view(&mut alpha_only, 2, 1, ColorConversion::Opaque),
            Err(PixelError::Blank)
        ));
    }

    #[test]
    fn strict_batch_publishes_only_after_all_views_pass_and_cleans_staging() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first.png");
        let second = temp.path().join("second.png");
        let original = b"\x89PNG\r\n\x1a\noriginal";
        std::fs::write(&first, original).unwrap();
        let valid = [1, 2, 3, 255, 4, 5, 6, 255];
        let capture = |last: [u8; 8]| -> Result<(), PixelError> {
            let mut batch = PngBatch::default();
            for (path, pixels) in [(&first, valid), (&second, last)] {
                validate_pixels(&pixels, 2, 1)?;
                write_png(
                    Some(&mut batch),
                    path,
                    &pixels,
                    2,
                    1,
                    image::ExtendedColorType::Rgba8,
                    true,
                )?;
                assert_eq!(std::fs::read(&first).unwrap(), original);
                assert!(!second.exists());
            }
            Ok(batch.commit()?)
        };
        assert!(matches!(capture([0; 8]), Err(PixelError::Blank)));
        assert_eq!(std::fs::read(&first).unwrap(), original);
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
        capture(valid).unwrap();
        for path in [&first, &second] {
            assert_eq!(read_reference(path, 2, 1).unwrap().as_raw(), &valid);
        }
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 2);
    }

    #[test]
    fn rollback_preserves_permissions_and_identity() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("old.png");
        let alias = dir.path().join("alias");
        fs::write(&original, b"old").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&original, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let perms = fs::metadata(&original).unwrap().permissions();
        fs::hard_link(&original, &alias).unwrap();
        let mut batch = PngBatch::default();
        batch.stage(&original, b"new").unwrap();
        batch
            .stage(&dir.path().join("missing.png"), b"missing")
            .unwrap();
        fs::remove_file(&batch.files[1].staged.0).unwrap();
        assert!(batch.commit().is_err());
        assert_eq!(fs::read(&original).unwrap(), b"old");
        assert_eq!(fs::metadata(&original).unwrap().permissions(), perms);
        fs::write(alias, b"linked").unwrap();
        assert_eq!(fs::read(original).unwrap(), b"linked");
    }
    #[test]
    fn failed_restore_keeps_original_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("original.png");
        fs::write(&path, b"original").unwrap();
        let mut batch = PngBatch::default();
        batch.stage(&path, b"new").unwrap();
        batch
            .stage(&dir.path().join("missing.png"), b"missing")
            .unwrap();
        fs::remove_file(&batch.files[1].staged.0).unwrap();
        let err = batch
            .commit_with(|_, _| Err(io::ErrorKind::PermissionDenied.into()))
            .unwrap_err();
        let BatchFailure::Publish { rollback, .. } = err
            .get_ref()
            .unwrap()
            .downcast_ref::<BatchFailure>()
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(rollback.len(), 1);
        assert_eq!(rollback[0].target, path);
        assert_eq!(
            fs::read(rollback[0].backup.as_ref().unwrap()).unwrap(),
            b"original"
        );
    }
    #[test]
    fn strict_batch_rolls_back_a_failed_rename() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("previous.png");
        let new_file = temp.path().join("new.png");
        std::fs::write(&original, b"old").unwrap();
        let mut batch = PngBatch::default();
        batch.stage(&original, b"replacement").unwrap();
        batch.stage(&new_file, b"new").unwrap();
        // Duplicate targets fail before publishing either file.
        batch.stage(&new_file, b"duplicate").unwrap();
        assert!(batch.commit().is_err());
        assert_eq!(std::fs::read(&original).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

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
    fn empty_or_truncated_buffers_cannot_pass_comparison() {
        let reference = RgbaImage::new(2, 1);
        let budget = Budget {
            channel_tolerance: 0,
            max_channel_diff: None,
            max_mean_abs_error: None,
            max_outlier_ratio: None,
        };
        for pixels in [&[][..], &[0; 3], &[0; 4]] {
            let report = compare(pixels, &reference, Path::new("reference.png"), budget);
            assert!(!report.passed);
            assert_eq!(report.exceeded_budgets, ["invalid_pixel_count"]);
            assert!(report.mean_abs_error.is_finite() && report.outlier_ratio.is_finite());
        }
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
