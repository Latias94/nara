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
        assert_eq!(json["exit_code"], expected);
        if expected != 0 {
            assert_eq!(
                json["failure_kind"],
                if expected == 1 { "domain" } else { "usage" }
            );
        }
        json
    };
    let mut image = RgbaImage::from_pixel(9, 9, Rgba([100, 100, 100, 255]));
    image.save(&actual).unwrap();
    image.save(&golden).unwrap();
    let exact: VisualDiffReport = serde_json::from_value(run(&[], 0)).unwrap();
    assert!(exact.passed && exact.psnr_db.is_infinite());
    image.put_pixel(8, 8, Rgba([101, 100, 100, 255]));
    image.save(&actual).unwrap();
    let failed: VisualDiffReport = serde_json::from_value(run(&["--out", "diff.png"], 1)).unwrap();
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

#[test]
fn json_lines_usage_error_has_a_diagnostic_and_a_summary() {
    let output = Command::new(env!("CARGO_BIN_EXE_nara-shot"))
        .args(["diff", "--bogus", "--format", "json-lines"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stderr.is_empty());
    let rows: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows[0]["type"], "diagnostic");
    assert_eq!(rows[1]["type"], "summary");
    assert_eq!(rows[1]["exit_code"], 2);
    assert_eq!(rows[1]["failure_kind"], "usage");
}

#[test]
fn diff_io_errors_and_invalid_outputs_keep_their_class_in_both_formats() {
    let dir = tempfile::tempdir().unwrap();
    RgbaImage::new(1, 1)
        .save(dir.path().join("input.png"))
        .unwrap();
    std::fs::create_dir(dir.path().join("directory.png")).unwrap();
    std::fs::write(dir.path().join("broken.png"), b"broken").unwrap();
    for (args, code, kind) in [
        (&["missing.png"][..], 3, "tool"),
        (&["broken.png"], 3, "tool"),
        (&["input.png", "--out", "missing/heat.png"], 3, "tool"),
        (&["input.png", "--out", "directory.png"], 3, "tool"),
        (&["input.png", "--out", "input.png"], 2, "usage"),
        (&["input.png", "--out", "bad.jpg"], 2, "usage"),
    ] {
        for format in ["json", "json-lines"] {
            let output = Command::new(env!("CARGO_BIN_EXE_nara-shot"))
                .current_dir(dir.path())
                .args(["diff", "input.png"])
                .args(args)
                .args(["--format", format])
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
            let rows: Vec<serde_json::Value> = String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let summary = rows.last().unwrap();
            assert_eq!(summary["ok"], false);
            assert_eq!(summary["exit_code"], code);
            assert_eq!(summary["failure_kind"], kind);
            if format == "json-lines" {
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0]["type"], "diagnostic");
                assert_eq!(summary["type"], "summary");
            } else {
                assert_eq!(rows.len(), 1);
                assert_eq!(summary["diagnostics"].as_array().unwrap().len(), 1);
            }
        }
    }
}
