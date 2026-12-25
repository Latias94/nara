#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::process::Command;

use image::{Rgba, RgbaImage};
use nara_dev_capture::diff::VisualDiffReport;

#[test]
fn diff_status_and_machine_output_agree() {
    let dir = tempfile::tempdir().unwrap();
    let actual = dir.path().join("actual.png");
    let golden = dir.path().join("golden.png");
    let run = |extra: &[&str], expected: i32| {
        let output = Command::new(env!("CARGO_BIN_EXE_nara-shot"))
            .current_dir(dir.path())
            .args(["diff", "actual.png", "golden.png", "--json"])
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(expected), "{output:?}");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["ok"], expected == 0);
        assert_eq!(json["schema_version"], 1);
        json
    };
    let mut image = RgbaImage::from_pixel(9, 9, Rgba([100, 100, 100, 255]));
    image.save(&actual).unwrap();
    image.save(&golden).unwrap();
    let exact: VisualDiffReport = serde_json::from_value(run(&[], 0)).unwrap();
    assert!(exact.passed && exact.psnr_db.is_infinite());
    image.put_pixel(8, 8, Rgba([101, 100, 100, 255]));
    image.save(&actual).unwrap();
    let failed: VisualDiffReport =
        serde_json::from_value(run(&["--out-diff", "diff.png"], 1)).unwrap();
    assert!(!failed.passed);
    assert_eq!(failed.mismatch_pixels, 1);
    assert!(dir.path().join("diff.png").is_file());
    run(
        &[
            "--min-ssim",
            "0.985",
            "--max-mae",
            "0.02",
            "--max-mismatch-ratio",
            "0.01",
            "--channel-tolerance",
            "4",
        ],
        0,
    );
    run(&["--max-mae", "NaN"], 2);
    RgbaImage::new(1, 1).save(&actual).unwrap();
    let error = run(&[], 1);
    assert_eq!(error["diagnostics"][0]["code"], "nara.shot.diff_failed");
}
