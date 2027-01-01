#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use nara_project::workflow::{
    diagnostics::{Diagnostic, DiagnosticSeverity},
    verify::BudgetSnapshot,
};

use nara::app::profiling::RuntimeBudgetSnapshot;
use nara::render_wgpu::GpuTimingState;
use nara_dev_capture::shot::budget::{BudgetCapture, GpuTimingCounts, report, sample};
use nara_dev_protocol::visual_verification::CaptureAdapter;

#[test]
fn output_matches_the_verifier_snapshot_schema() {
    let runtime = RuntimeBudgetSnapshot {
        frame_index: 9,
        cpu_frame_ms: 4.25,
        gpu_frame_ms: Some(1.5),
        entity_count: 12,
        archetype_count: 5,
        gpu_created_buffers: 0,
        gpu_created_textures: 1,
        gpu_idle_texture_bytes: 64,
        gpu_active_textures: 2,
        resident_asset_bytes: None,
    };
    let snapshot = sample(runtime, 3, Some(1_048_576));
    let decoded: BudgetSnapshot = serde_json::from_value(snapshot.clone()).unwrap();
    assert_eq!(
        decoded,
        BudgetSnapshot {
            schema_version: Some(1),
            frame_index: Some(9),
            cpu_frame_ms: Some(4.25),
            fixed_sim_ms: None,
            present_wait_ms: None,
            gpu_frame_ms: Some(1.5),
            entity_count: Some(12),
            archetype_count: Some(5),
            gpu_created_buffers: Some(0),
            gpu_created_textures: Some(1),
            gpu_idle_texture_bytes: Some(64),
            gpu_active_textures: Some(2),
            resident_asset_bytes: None,
            vram_bytes: Some(1_048_576),
            resident_asset_count: Some(3),
        }
    );
    let mut capture = BudgetCapture {
        ok: true,
        scene_id: "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
        archive_blake3: "0".repeat(64),
        adapter: CaptureAdapter {
            name: "Fixture".into(),
            backend: "vulkan".into(),
            device_type: "DiscreteGpu".into(),
            vendor_id: 0,
            device_id: 0,
            driver: String::new(),
            driver_info: String::new(),
        },
        skipped_component_count: 0,
        skipped_dependency_count: 0,
        samples: vec![snapshot, sample(runtime, 4, None)],
        gpu_timing: GpuTimingCounts {
            collected: 2,
            ..Default::default()
        },
        diagnostics: Vec::new(),
    };
    let series = serde_json::to_value(report(&capture)).unwrap();
    assert_eq!(series["schema_version"], 1);
    assert_eq!(series["scene_id"], "0193a100-1111-7000-8000-000000000001");
    assert_eq!(series["archive_blake3"], "0".repeat(64));
    assert_eq!(series["adapter"]["name"], "Fixture");
    assert_eq!(series["skipped_component_count"], 0);
    assert_eq!(series["skipped_dependency_count"], 0);
    let diagnostics: Vec<Diagnostic> =
        serde_json::from_value(series["diagnostics"].clone()).unwrap();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code, "nara.shot.gpu_timing.collected");
    assert_eq!(diagnostics[0].severity, DiagnosticSeverity::Info);
    assert_eq!(diagnostics[0].stage, "budget");
    assert_eq!(series["diagnostics"][0]["sample_count"], 2);
    let decoded: Vec<BudgetSnapshot> = serde_json::from_value(series["snapshots"].clone()).unwrap();
    assert_eq!(decoded.len(), 2);
    assert_eq!(decoded[1].vram_bytes, None);
    assert_eq!(decoded[1].resident_asset_count, Some(4));
    use nara_dev_protocol::visual_verification::{CaptureDiagnostic, CaptureSeverity};
    use nara_project::workflow::{
        shot::budget_capture_report,
        verify::{BudgetOptions, VerifyOptions, VerifySuite, verify_project},
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("series.json");
    for strict in [false, true] {
        if strict {
            capture.ok = false;
            capture.skipped_component_count = 1;
            capture.diagnostics.push(CaptureDiagnostic {
                code: "nara.shot.skipped_component".into(),
                stage: "shot".into(),
                severity: CaptureSeverity::Error,
                message: "Skipped component".into(),
                asset_id: None,
            });
        }
        let bytes = serde_json::to_vec(&report(&capture)).unwrap();
        let result = budget_capture_report(
            serde_json::from_slice(&bytes).unwrap(),
            Some(i32::from(strict)),
        )
        .unwrap();
        assert_eq!(result.failure.is_some(), strict);
        assert_eq!(result.sample_counts["nara.shot.gpu_timing.collected"], 2);
        let mut outer = result.data;
        outer["suppressed_count"] = 0.into();
        outer["diagnostics"] = serde_json::to_value(result.diagnostics).unwrap();
        for encoded in [bytes, serde_json::to_vec(&outer).unwrap()] {
            std::fs::write(&path, encoded).unwrap();
            let mut opts = BudgetOptions {
                report_file: Some(path.clone()),
                strict,
                ..Default::default()
            };
            opts.limits.max_entities = Some(20);
            let checked = verify_project(
                dir.path(),
                &VerifyOptions {
                    suite: VerifySuite::Budget,
                    budget: Some(opts),
                    ..Default::default()
                },
                || false,
                |_| {},
                |_| {},
            );
            assert!(checked.budget.is_some(), "{:?}", checked.diagnostics);
            assert_eq!(checked.ok, !strict, "{:?}", checked.diagnostics);
        }
    }
}

#[test]
fn missing_gpu_timing_reports_its_availability() {
    assert!(sample(RuntimeBudgetSnapshot::default(), 0, None)["gpu_frame_ms"].is_null());
    for (state, wire) in [
        (GpuTimingState::NotCompiled, "not_compiled"),
        (GpuTimingState::Unsupported, "unsupported"),
        (GpuTimingState::Pending, "pending"),
    ] {
        let mut counts = GpuTimingCounts::default();
        counts.record(state);
        let entries: Vec<_> = counts.diagnostics().collect();
        assert_eq!(entries.len(), 1);
        let entry: Diagnostic =
            serde_json::from_value(serde_json::to_value(&entries[0]).unwrap()).unwrap();
        assert_eq!(entry.code, format!("nara.shot.gpu_timing.{wire}"));
        assert_eq!(entry.severity, DiagnosticSeverity::Info);
    }
}

#[test]
fn usage_errors_keep_machine_format() {
    for args in [
        "--json budget --json",
        "--format=json budget --format human",
        "budget --camera-2d --json",
        "budget --camera-3d --format=json-lines",
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_nara-shot"))
            .args(args.split_whitespace())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        let last = std::str::from_utf8(&out.stdout)
            .unwrap()
            .lines()
            .last()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(last).unwrap()["exit_code"],
            2
        );
    }
}

#[test]
fn invalid_outputs_and_selectors_are_classified_before_gpu_setup() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("scene.npak");
    std::fs::write(&archive, b"archive").unwrap();
    std::fs::hard_link(&archive, dir.path().join("profile.json")).unwrap();
    for (args, code, kind) in [
        (
            &[
                "budget",
                "--archive",
                "scene.npak",
                "--profile-out",
                "profile.json",
            ][..],
            2,
            "usage",
        ),
        (&["budget", "--scene", "  "], 2, "usage"),
        (
            &["budget", "--archive", "scene.npak", "--profile-out", "."],
            3,
            "tool",
        ),
        (
            &[
                "scene",
                "--archive",
                "scene.npak",
                "--out",
                "same.png",
                "--compare",
                "same.png",
                "--max-channel-diff",
                "0",
            ],
            2,
            "usage",
        ),
        (
            &[
                "scene",
                "--archive",
                "scene.npak",
                "--out",
                "missing/view.png",
            ],
            3,
            "tool",
        ),
    ] {
        for format in ["json", "json-lines"] {
            let output = std::process::Command::new(env!("CARGO_BIN_EXE_nara-shot"))
                .current_dir(dir.path())
                .args(args)
                .args(["--format", format])
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(code), "{output:?}");
            let lines = String::from_utf8(output.stdout).unwrap();
            let summary: serde_json::Value =
                serde_json::from_str(lines.lines().last().unwrap()).unwrap();
            assert_eq!(summary["exit_code"], code);
            assert_eq!(summary["failure_kind"], kind);
            assert_eq!(summary["ok"], false);
            let diagnostic = if format == "json-lines" {
                assert_eq!(summary["type"], "summary");
                let diagnostic: serde_json::Value =
                    serde_json::from_str(lines.lines().next().unwrap()).unwrap();
                assert_eq!(diagnostic["type"], "diagnostic");
                diagnostic
            } else {
                assert_eq!(summary["diagnostics"].as_array().unwrap().len(), 1);
                summary["diagnostics"][0].clone()
            };
            if args.contains(&"--compare") {
                assert_eq!(diagnostic["code"], "nara.shot.invalid_arguments");
                assert!(diagnostic["message"].as_str().unwrap().contains("distinct"));
            } else if args.contains(&"--profile-out") && code == 3 {
                assert_eq!(diagnostic["code"], "nara.shot.profile_output_failed");
            }
        }
    }
    assert_eq!(std::fs::read(&archive).unwrap(), b"archive");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}
