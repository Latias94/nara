#![cfg(all(
    feature = "replay",
    any(target_os = "linux", target_os = "macos", windows)
))]

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use nara_project::{
    BudgetLimits, ProjectManifest,
    workflow::verify::{
        BudgetOptions, BudgetSnapshot, BudgetValue, VerifyOptions, VerifySuite, verify_project,
    },
};
use serde_json::{Value, json};

const PROJECT: &str = "[project]\nname = 'Budget fixture'\nversion = '0.1.0'\n";
const LIMITS: &str = "[verify.budget]\nmax_vram_mb = 8.5\nmax_steady_gpu_allocs = 3\n\
    max_frame_p95_ms = 12.5\nmax_entities = 25\nmax_resident_assets = 7\n";
const SNAPSHOT: &str = r#"{
    "schema_version":1,"frame_index":21,"cpu_frame_ms":12.5,"gpu_frame_ms":2.5,
    "entity_count":25,"archetype_count":4,"gpu_created_buffers":1,"gpu_created_textures":2,
    "gpu_idle_texture_bytes":4096,"gpu_active_textures":8,"resident_asset_bytes":3072,
    "vram_bytes":8912896,"resident_asset_count":7
}"#;

fn fixture(limits: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("nara.toml"), format!("{PROJECT}{limits}")).unwrap();
    fs::write(root.path().join("snapshot.json"), SNAPSHOT).unwrap();
    root
}

fn invoke(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(root)
        .env("CARGO", root.join("no-cargo"))
        .args(["verify", ".", "--json"])
        .args(args)
        .output()
        .unwrap()
}

fn payload(output: &Output, exit: i32) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(exit), "{stdout}\n{stderr}");
    let value: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}\n{stdout}\n{stderr}"));
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["ok"], exit == 0);
    assert!(value["diagnostics"].is_array());
    value
}

fn verify(root: &Path, args: &[&str], exit: i32) -> Value {
    payload(&invoke(root, args), exit)
}

fn trace(root: &Path, name: &str) -> Value {
    let trace: Value = serde_json::from_slice(&fs::read(root.join(name)).unwrap()).unwrap();
    assert_eq!(trace["displayTimeUnit"], "ms");
    for event in trace["traceEvents"].as_array().unwrap() {
        assert!(event["ts"].is_u64());
        assert!(event["pid"].is_u64());
        assert!(event["tid"].is_u64());
        assert!(event["name"].is_string());
        assert!(event["cat"].is_string());
        assert!(event["args"].is_object());
        match event["ph"].as_str() {
            Some("X") => assert!(event["dur"].is_u64()),
            Some("C") => assert!(event.get("dur").is_none()),
            phase => panic!("unexpected event phase {phase:?}"),
        }
    }
    trace
}

#[test]
fn cli_checks_inclusive_project_limits_and_exports_replayable_trace() {
    let root = fixture(LIMITS);
    let report = verify(
        root.path(),
        &[
            "--budget",
            "--budget-report",
            "snapshot.json",
            "--trace-out",
            "budget.trace.json",
        ],
        0,
    );
    assert_eq!(report["suite"], "budget");
    assert_eq!(report["diagnostics"], json!([]));
    assert_eq!(
        report["budget"],
        json!({
            "ok": true,
            "snapshot_count": 1,
            "frame_sample_count": 1,
            "checks": [
                {"metric":"vram_mb","observed":8.5,"limit":8.5,"ok":true},
                {"metric":"steady_gpu_allocs","observed":3,"limit":3,"ok":true},
                {"metric":"frame_p95_ms","observed":12.5,"limit":12.5,"ok":true},
                {"metric":"entities","observed":25,"limit":25,"ok":true},
                {"metric":"resident_assets","observed":7,"limit":7,"ok":true}
            ]
        })
    );

    let trace = trace(root.path(), "budget.trace.json");
    let events = trace["traceEvents"].as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["name"], "frame");
    assert_eq!(events[0]["dur"], 12_500);
    assert_eq!(events[0]["args"]["frame"], 21);
    assert_eq!(events[1]["name"], "nara.runtime_budget");
    assert_eq!(events[1]["args"]["vram_bytes"], 8_912_896);
    assert_eq!(events[2]["name"], "nara.verify.budget");
    assert_eq!(events[2]["args"]["ok"], 1);
    assert_eq!(events[2]["args"]["passed"], 5);
    assert_eq!(events[2]["args"]["resident_assets_limit"], 7);
    let replayed = verify(
        root.path(),
        &["--budget", "--budget-report", "budget.trace.json"],
        0,
    );
    assert_eq!(replayed["budget"], report["budget"]);
}

#[test]
fn cli_returns_the_exact_diagnostic_for_each_isolated_threshold_failure() {
    let root = fixture(LIMITS);
    for (flag, limit, slot, observed, message) in [
        (
            "--max-vram-mb",
            "8.25",
            "vram_mb",
            json!(8.5),
            "vram_mb is 8.5, exceeding the budget of 8.25",
        ),
        (
            "--max-steady-gpu-allocs",
            "2",
            "steady_gpu_allocs",
            json!(3),
            "steady_gpu_allocs is 3, exceeding the budget of 2",
        ),
        (
            "--max-frame-p95-ms",
            "12.25",
            "frame_p95_ms",
            json!(12.5),
            "frame_p95_ms is 12.5, exceeding the budget of 12.25",
        ),
        (
            "--max-entities",
            "24",
            "entities",
            json!(25),
            "entities is 25, exceeding the budget of 24",
        ),
        (
            "--max-resident-assets",
            "6",
            "resident_assets",
            json!(7),
            "resident_assets is 7, exceeding the budget of 6",
        ),
    ] {
        // The position of --budget does not change how --max-entities is interpreted.
        let report = verify(
            root.path(),
            &[flag, limit, "--budget", "--budget-report", "snapshot.json"],
            2,
        );
        assert_eq!(
            report["diagnostics"],
            json!([{
                "code": "nara.verify.budget_exceeded", "severity": "error", "stage": "verify",
                "slot": slot, "message": message,
            }])
        );
        assert_eq!(report["budget"]["ok"], false);
        let failed: Vec<_> = report["budget"]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|check| check["ok"] == false)
            .collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0]["metric"], slot);
        assert_eq!(failed[0]["observed"], observed);
        assert_eq!(failed[0]["limit"].to_string(), limit);
    }
}

#[test]
fn cli_merges_ron_and_json_limits_per_metric_with_cli_precedence() {
    let root =
        fixture("[verify.budget]\nmax_vram_mb = 1.0\nmax_entities = 1\nmax_resident_assets = 7\n");
    let root = root.path();
    fs::write(
        root.join("limits.ron"),
        "(max_vram_mb: 8.5, max_entities: Some(24))",
    )
    .unwrap();
    fs::write(
        root.join("limits.json"),
        r#"{"max_vram_mb": 8.5, "max_entities": 24}"#,
    )
    .unwrap();
    for file in ["limits.ron", "limits.json"] {
        let report = verify(
            root,
            &[
                "--budget",
                "--budget-report",
                "snapshot.json",
                "--budget-file",
                file,
                "--max-entities",
                "25",
            ],
            0,
        );
        let checks = report["budget"]["checks"].as_array().unwrap();
        assert_eq!(checks.len(), 3);
        assert_eq!(checks[0]["limit"], 8.5);
        assert_eq!(checks[1]["limit"], 25);
        assert_eq!(checks[2]["limit"], 7);
    }
}

#[test]
fn budget_manifest_defaults_are_optional_and_strict() {
    assert!(
        ProjectManifest::parse_toml(PROJECT)
            .unwrap()
            .verify
            .is_none()
    );
    let manifest = ProjectManifest::parse_toml(&format!("{PROJECT}{LIMITS}")).unwrap();
    let limits = manifest.verify.unwrap().budget.unwrap();
    assert_eq!(limits.max_vram_mb, Some(8.5));
    assert_eq!(limits.max_entities, Some(25));
    for suffix in [
        "[verify]\ntrace = true\n",
        "[verify.budget]\nmax_assets = 10\n",
        "[verify.budget]\nmax_steady_gpu_allocs = -1\n",
        "[verify.budget]\nmax_vram_mb = inf\n",
        "[verify.budget]\nmax_frame_p95_ms = -0.5\n",
    ] {
        assert!(
            ProjectManifest::parse_toml(&format!("{PROJECT}{suffix}")).is_err(),
            "{suffix}"
        );
    }
}

#[test]
fn cli_rejects_malformed_config_snapshot_and_trace_with_typed_diagnostics() {
    let root = fixture(LIMITS);
    let root = root.path();
    for (file, source) in [
        ("invalid.ron", "(max_resident_assets: )"),
        ("invalid.ron", "(max_frame_p95_ms: NaN)"),
        ("invalid.json", r#"{"max_resident_asset": 6}"#),
    ] {
        fs::write(root.join(file), source).unwrap();
        let report = verify(
            root,
            &[
                "--budget",
                "--budget-report",
                "snapshot.json",
                "--budget-file",
                file,
            ],
            1,
        );
        assert_eq!(
            report["diagnostics"][0]["code"],
            "nara.verify.budget_config_invalid"
        );
        assert_eq!(report["diagnostics"][0]["path"], file);
        assert!(report.get("budget").is_none());
    }
    for (source, code) in [
        (
            r#"{"schema_version":2,"cpu_frame_ms":1.0}"#,
            "nara.verify.budget_report_invalid",
        ),
        (
            r#"{"gpu_created_buffers":18446744073709551615,"gpu_created_textures":1}"#,
            "nara.verify.budget_report_invalid",
        ),
        (
            r#"{"traceEvents":null}"#,
            "nara.verify.budget_trace_invalid",
        ),
        (
            r#"{"traceEvents":[{"name":"frame","cat":"nara_app::profiling","ph":"X","ts":0,"pid":1,"tid":1,"args":{}}]}"#,
            "nara.verify.budget_trace_invalid",
        ),
        (
            r#"{"traceEvents":[{"name":"nara.runtime_budget","cat":"budget","ph":"C","ts":0,"pid":1,"tid":1,"args":{"vram_bytes":"unknown"}}]}"#,
            "nara.verify.budget_trace_invalid",
        ),
    ] {
        fs::write(root.join("bad.json"), source).unwrap();
        let report = verify(
            root,
            &[
                "--budget",
                "--budget-report",
                "bad.json",
                "--trace-out",
                "invalid.trace.json",
            ],
            1,
        );
        assert_eq!(report["diagnostics"][0]["code"], code);
        assert_eq!(report["diagnostics"][0]["path"], "bad.json");
        assert!(!root.join("invalid.trace.json").exists());
    }
}

#[test]
fn cli_preserves_wave_11a_trace_events_and_uses_only_full_cpu_frames_for_p95() {
    use nara_app::profiling::{
        ChromeTraceRecorder, GpuTraceSpan, RuntimeBudgetSnapshot, TraceValue,
    };

    let root = fixture("");
    let root = root.path();
    let recorder = ChromeTraceRecorder::new(8);
    recorder.record_cpu_span(
        "frame",
        "nara_app::profiling",
        100,
        12_500,
        &[("frame", TraceValue::Unsigned(21))],
    );
    recorder.record_gpu_span(GpuTraceSpan {
        label: "opaque".into(),
        target: "primary".into(),
        start_us: 200,
        duration_us: 300,
        frame_index: 21,
    });
    let mut world = nara_ecs::World::new();
    let initial_entities = RuntimeBudgetSnapshot::from_world(&world, 0, 0.0).entity_count;
    for _ in 0..25 {
        world.spawn_empty();
    }
    let runtime = RuntimeBudgetSnapshot::from_world(&world, 21, 12.5);
    assert_eq!(runtime.entity_count, initial_entities + 25);
    recorder.record_counter(
        "nara.runtime_budget",
        "budget",
        550,
        &[("entity_count", TraceValue::Unsigned(runtime.entity_count))],
    );
    let input = recorder.to_chrome_trace_json();
    fs::write(root.join("runtime.trace.json"), &input).unwrap();
    let report = verify(
        root,
        &[
            "--budget",
            "--budget-report",
            "runtime.trace.json",
            "--max-frame-p95-ms",
            "12.25",
            "--max-entities",
            &runtime.entity_count.to_string(),
            "--trace-out",
            "annotated.trace.json",
        ],
        2,
    );
    assert_eq!(report["budget"]["checks"][0]["observed"], 12.5);
    assert_eq!(
        report["budget"]["checks"][1]["observed"],
        runtime.entity_count
    );
    assert_eq!(report["diagnostics"][0]["slot"], "frame_p95_ms");
    let input: Value = serde_json::from_str(&input).unwrap();
    let exported = trace(root, "annotated.trace.json");
    let events = exported["traceEvents"].as_array().unwrap();
    assert_eq!(&events[..3], input["traceEvents"].as_array().unwrap());
    assert_eq!(events[3]["ts"], 12_600);
    assert_eq!(events[3]["args"]["ok"], 0);
    assert_eq!(events[3]["args"]["failed"], 1);
    assert_eq!(events[3]["args"]["frame_p95_ms"], 12.5);
}

#[test]
fn cli_accepts_offline_report_without_a_project_manifest() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("captured.json"), SNAPSHOT).unwrap();
    verify(
        root.path(),
        &[
            "--budget",
            "--budget-report",
            "captured.json",
            "--max-resident-assets",
            "7",
        ],
        0,
    );
}

#[test]
fn cli_rejects_trace_destinations_that_name_verification_inputs() {
    let root = fixture(LIMITS);
    let root = root.path();
    let config = r#"{"max_vram_mb":8.5}"#;
    fs::write(root.join("limits.json"), config).unwrap();
    let manifest = fs::read_to_string(root.join("nara.toml")).unwrap();
    for (destination, input, contents) in [
        ("./snapshot.json", "snapshot.json", SNAPSHOT),
        ("nara.toml", "nara.toml", manifest.as_str()),
        ("limits.json", "limits.json", config),
    ] {
        let report = verify(
            root,
            &[
                "--budget",
                "--budget-report",
                "snapshot.json",
                "--budget-file",
                "limits.json",
                "--trace-out",
                destination,
            ],
            1,
        );
        assert_eq!(
            report["diagnostics"][0]["code"],
            "nara.verify.budget_trace_write"
        );
        assert_eq!(report["diagnostics"][0]["path"], destination);
        assert_eq!(fs::read_to_string(root.join(input)).unwrap(), contents);
    }
}

#[test]
fn workflow_checks_nearest_rank_p95_per_frame_allocation_peaks_and_exact_counts() {
    let root = fixture("");
    let root = root.path();
    let snapshots: Vec<_> = (1..=20)
        .rev()
        .map(|frame| BudgetSnapshot {
            frame_index: Some(frame),
            cpu_frame_ms: Some(if frame == 20 { 500.0 } else { frame as f64 }),
            gpu_created_buffers: Some(if frame == 1 { 4 } else { 0 }),
            gpu_created_textures: Some(if frame == 1 { 0 } else { 6 }),
            entity_count: Some(u64::MAX),
            ..BudgetSnapshot::default()
        })
        .collect();
    fs::write(
        root.join("series.json"),
        json!({"schema_version":1,"snapshots":snapshots}).to_string(),
    )
    .unwrap();
    let options = VerifyOptions {
        suite: VerifySuite::Budget,
        budget: Some(BudgetOptions {
            limits: BudgetLimits {
                max_frame_p95_ms: Some(19.0),
                max_steady_gpu_allocs: Some(6),
                max_entities: Some(u64::MAX - 1),
                ..BudgetLimits::default()
            },
            report_file: Some(root.join("series.json")),
            ..BudgetOptions::default()
        }),
        ..VerifyOptions::default()
    };
    let report = verify_project(root, &options, || false, |_| {}, |_| {});
    assert_eq!(report.exit_code(), 2);
    assert_eq!(report.diagnostics.len(), 1);
    assert_eq!(report.diagnostics[0].slot.as_deref(), Some("entities"));
    let budget = report.budget.unwrap();
    assert_eq!(budget.frame_sample_count, 20);
    assert_eq!(budget.checks[0].observed, Some(BudgetValue::Count(6)));
    assert!(budget.checks[0].ok);
    assert_eq!(budget.checks[1].observed, Some(BudgetValue::Number(19.0)));
    assert!(budget.checks[1].ok);
    assert_eq!(
        budget.checks[2].observed,
        Some(BudgetValue::Count(u64::MAX))
    );
    assert!(!budget.checks[2].ok);
}

#[test]
fn workflow_rejects_missing_or_partial_measurements_for_enabled_metrics() {
    let root = fixture(LIMITS);
    let root = root.path();
    let report_path = root.join("partial.json");
    fs::write(
        &report_path,
        json!({"snapshots": [serde_json::from_str::<Value>(SNAPSHOT).unwrap(), {
            "entity_count": 25, "gpu_active_textures": 8, "gpu_idle_texture_bytes": 65536,
            "resident_asset_bytes": 4096, "gpu_created_buffers": 0,
        }]})
        .to_string(),
    )
    .unwrap();
    let options = VerifyOptions {
        suite: VerifySuite::Budget,
        budget: Some(BudgetOptions {
            report_file: Some(report_path),
            ..BudgetOptions::default()
        }),
        ..VerifyOptions::default()
    };
    let report = verify_project(root, &options, || false, |_| {}, |_| {});
    assert_eq!(report.exit_code(), 1);
    let unavailable: Vec<_> = report
        .diagnostics
        .iter()
        .map(|diagnostic| {
            assert_eq!(diagnostic.code, "nara.verify.metric_unavailable");
            diagnostic.slot.as_deref().unwrap()
        })
        .collect();
    assert_eq!(unavailable.len(), 4);
    for metric in [
        "vram_mb",
        "steady_gpu_allocs",
        "frame_p95_ms",
        "resident_assets",
    ] {
        assert!(unavailable.contains(&metric));
    }
    let budget = report.budget.unwrap();
    assert_eq!(budget.snapshot_count, 2);
    assert_eq!(budget.frame_sample_count, 0);
    for check in budget.checks {
        assert_eq!(check.ok, check.metric == "entities");
        assert_eq!(check.observed.is_some(), check.ok);
    }
}

#[test]
fn cli_runs_only_trusted_budget_probes_and_requires_a_successful_capture() {
    let root = fixture(LIMITS);
    let root = root.path();
    let helper_path = format!(
        "tools with spaces/budget-probe{}",
        std::env::consts::EXE_SUFFIX
    );
    fs::create_dir(root.join("tools with spaces")).unwrap();
    let source = root.join("budget_probe.rs");
    fs::write(&source, include_str!("fixtures/budget_probe.rs")).unwrap();
    let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compiled = Command::new(compiler)
        .args(["--edition=2024", "-o"])
        .arg(root.join(&helper_path))
        .arg(source)
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let report = verify(root, &["--budget", "--helper", &helper_path], 1);
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.verify.helper_untrusted"
    );
    assert!(!root.join("budget-probe-ran").exists());

    let output = invoke(
        root,
        &[
            "--budget",
            "--trusted",
            "--helper",
            &helper_path,
            "--scene",
            "live.scene.ron",
            "--trace-out",
            "live.trace.json",
        ],
    );
    let report = payload(&output, 0);
    assert_eq!(report["budget"]["checks"][3]["observed"], 11);
    assert_eq!(
        fs::read_to_string(root.join("budget-probe-ran")).unwrap(),
        "live.scene.ron"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Budget probe measured live.scene.ron")
    );
    let trace = trace(root, "live.trace.json");
    assert_eq!(trace["traceEvents"][2]["args"]["passed"], 5);

    let report = verify(
        root,
        &[
            "--budget",
            "--trusted",
            "--helper",
            &helper_path,
            "--scene",
            "fail.scene.ron",
        ],
        1,
    );
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.verify.budget_helper_failed"
    );
    assert!(report.get("budget").is_none());
}
