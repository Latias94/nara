use super::*;

#[test]
fn identical_partial_blocks_are_exact_and_round_trip() {
    let pixels: Vec<_> = (0..=255_u8).cycle().take(11 * 9 * 4).collect();
    let report = compare_rgba8(&pixels, &pixels, 11, 9, VisualTolerance::strict()).unwrap();
    assert!(report.passed && report.failure_reasons.is_empty());
    assert_eq!(report.ssim, 1.0);
    assert_eq!(report.channel_mae, [0.0; 4]);
    assert_eq!((report.mae, report.luma_mae, report.rmse), (0.0, 0.0, 0.0));
    assert_eq!(report.psnr_db, f64::INFINITY);
    assert_eq!(report.mismatch_pixels, 0);
    let json = serde_json::to_string(&report).unwrap();
    let decoded: VisualDiffReport = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.psnr_db, f64::INFINITY);
}

#[test]
fn rounding_noise_and_tolerance_boundary() {
    let actual = [1, 1, 1, 255].repeat(64);
    let golden = [0, 0, 0, 255].repeat(64);
    let compare = |t| compare_rgba8(&actual, &golden, 8, 8, t).unwrap();
    assert!(compare(VisualTolerance::gpu_cross_vendor()).passed);
    let strict = compare(VisualTolerance::strict());
    assert!(!strict.passed);
    assert_eq!(strict.mismatch_pixels, 64);
    assert_eq!(strict.max_channel_delta, 1);
    assert_eq!(
        compare(VisualTolerance {
            channel_tolerance: 1,
            ..VisualTolerance::strict()
        })
        .mismatch_pixels,
        0
    );
}

#[test]
fn alpha_affects_rgba_error_but_not_luma() {
    let report = compare_rgba8(&[0, 0, 0, 255], &[0; 4], 1, 1, VisualTolerance::strict()).unwrap();
    assert_eq!(report.channel_mae, [0.0, 0.0, 0.0, 1.0]);
    assert_eq!(report.mae, 0.25);
    assert_eq!(report.rmse, 0.5);
    assert!((report.psnr_db - 6.0206).abs() < 1e-5);
    assert_eq!(report.ssim, 1.0);
    assert_eq!(report.luma_mae, 0.0);
    assert!(!report.passed);
}

#[test]
fn heatmap_exposes_subthreshold_changes_and_dims_unchanged_pixels() {
    let golden = [100, 100, 100, 255].repeat(4);
    let mut actual = golden.clone();
    actual[4] += 1;
    actual[8] += 64;
    actual[15] = 0;
    assert_eq!(
        heatmap(&actual, &golden),
        [
            30, 30, 30, 255, 255, 255, 0, 255, 255, 129, 0, 255, 255, 0, 255, 255
        ]
    );
}

#[test]
fn blocks_are_weighted_by_area_and_invalid_inputs_fail() {
    let mut actual = [0; 9 * 4];
    actual[32..].fill(255);
    let report = compare_rgba8(&actual, &[0; 36], 9, 1, VisualTolerance::strict()).unwrap();
    let last = 0.0001 / 1.0001;
    assert!((report.ssim - (8.0 + last) / 9.0).abs() < 1e-12);
    assert!(compare_rgba8(&[], &[], 0, 0, VisualTolerance::strict()).is_err());
    assert!(compare_rgba8(&[], &[], u32::MAX, u32::MAX, VisualTolerance::strict()).is_err());
    assert!(compare_rgba8(&[0; 4], &[0; 3], 1, 1, VisualTolerance::strict()).is_err());
    assert!(
        compare_rgba8(
            &[0; 4],
            &[0; 4],
            1,
            1,
            VisualTolerance {
                max_mae: f64::NAN,
                ..VisualTolerance::strict()
            }
        )
        .is_err()
    );
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn shifted_rectangle_heatmap_dimensions_and_protected_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("actual.png");
    let b = dir.path().join("golden.png");
    let diff = dir.path().join("diff.png");
    for (path, left) in [(&a, 4), (&b, 3)] {
        RgbaImage::from_fn(17, 11, |x, y| {
            let level = if (left..left + 6).contains(&x) && (2..8).contains(&y) {
                255
            } else {
                0
            };
            image::Rgba([level, level, level, 255])
        })
        .save(path)
        .unwrap();
    }
    let report = assert_png_matches(&a, &b, VisualTolerance::strict(), Some(&diff)).unwrap();
    assert!(!report.passed && report.ssim < 1.0);
    assert_eq!(report.failure_reasons.len(), 3);
    assert_eq!(report.mismatch_pixels, 12);
    assert_eq!(report.mismatch_ratio, 12.0 / 187.0);
    assert_eq!(report.diff_image_path.as_ref(), Some(&diff));
    for (x, y, pixel) in read_png(&diff).unwrap().enumerate_pixels() {
        let changed = (x == 3 || x == 9) && (2..8).contains(&y);
        assert_eq!(pixel.0 == [255, 0, 255, 255], changed);
        if !changed {
            assert_eq!(pixel[0], pixel[1]);
            assert!(pixel[0] <= 77);
        }
    }
    assert!(assert_png_matches(&a, &b, VisualTolerance::strict(), Some(&b)).is_err());
    RgbaImage::new(1, 1).save(&a).unwrap();
    assert!(matches!(
        assert_png_matches(&a, &b, VisualTolerance::strict(), None),
        Err(VisualDiffError::Dimensions {
            actual: (1, 1),
            golden: (17, 11)
        })
    ));
}
