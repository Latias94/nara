use std::{
    fs,
    io::{Read as _, Write as _},
    path::Path,
    process::{Command, Output},
};

use nara_manifest::{BudgetLimits, ProjectManifest};
use nara_project::workflow::verify::{
    BudgetOptions, BudgetSnapshot, BudgetValue, VerifyOptions, VerifySuite, verify_project,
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
    verify_command(root, ".").args(args).output().unwrap()
}

fn verify_command(root: &Path, project: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nara"));
    command
        .current_dir(root)
        .env("CARGO", root.join("no-cargo"))
        .args(["verify", "--project", project, "--json"]);
    command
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
    assert_eq!(
        value["failure_kind"],
        match exit {
            0 => Value::Null,
            1 => json!("domain"),
            2 => json!("usage"),
            3 => json!("tool"),
            _ => panic!("invalid exit code {exit}"),
        }
    );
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
    fs::write(root.path().join("budget.trace.json"), "previous capture").unwrap();
    let report = verify(
        root.path(),
        &[
            "budget",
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
            "verdict": "passed", "gpu_coverage_bps": 10000, "hitches": [],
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
        &["budget", "--budget-report", "budget.trace.json"],
        0,
    );
    assert_eq!(replayed["budget"], report["budget"]);
}

#[test]
fn strict_budget_requires_zero_skips_and_reports_capture_provenance() {
    let fixture = fixture(LIMITS);
    let root = fixture.path();
    let verify_report = |strict, code| {
        let mut args = vec!["budget", "--budget-report", "evidence.json"];
        if strict {
            args.push("--strict");
        }
        verify(root, &args, code)
    };
    let mut report = json!({
        "schema_version": 1,
        "ok": true,
        "scene_id": "0193f300-657f-7000-8000-000000000101",
        "archive_blake3": "1".repeat(64),
        "adapter": {"name":"Fixture", "backend":"vulkan", "device_type":"integrated_gpu",
            "vendor_id":0, "device_id":0, "driver":"", "driver_info":""},
        "snapshots": [serde_json::from_str::<Value>(SNAPSHOT).unwrap()],
    });
    let write = |report: &Value| fs::write(root.join("evidence.json"), report.to_string()).unwrap();
    write(&report);
    assert_eq!(
        verify_report(true, 1)["diagnostics"][0]["code"],
        "nara.verify.budget_skip_counts_missing"
    );
    for (components, dependencies) in [(2, 0), (0, 1)] {
        report["skipped_component_count"] = json!(components);
        report["skipped_dependency_count"] = json!(dependencies);
        write(&report);
        assert_eq!(verify_report(false, 0)["budget"]["ok"], true);
        let strict = verify_report(true, 1);
        assert_eq!(strict["budget"]["ok"], false);
        assert_eq!(
            strict["diagnostics"][0]["code"],
            "nara.verify.budget_skipped_content"
        );
        let capture = &strict["budget"]["capture"];
        for field in [
            "scene_id",
            "archive_blake3",
            "adapter",
            "skipped_component_count",
            "skipped_dependency_count",
        ] {
            assert_eq!(capture[field], report[field]);
        }
    }
    report["skipped_component_count"] = json!(0);
    report["skipped_dependency_count"] = json!(0);
    write(&report);
    assert_eq!(verify_report(true, 0)["budget"]["ok"], true);
    verify(root, &["--strict"], 2);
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
            &["budget", flag, limit, "--budget-report", "snapshot.json"],
            1,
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
                "budget",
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
        "[verify.budget]\nmax_objects = 10\n",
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
        ("invalid.json", r#"{"max_vram_mb": 1e300}"#),
        ("invalid.json", r#"{"max_frame_p95_ms": 1e20}"#),
        ("invalid.json", r#"{"min_gpu_coverage_bps": 10001}"#),
    ] {
        fs::write(root.join(file), source).unwrap();
        let report = verify(
            root,
            &[
                "budget",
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
        assert_eq!(
            report["diagnostics"][0]["path"],
            serde_json::json!(root.join(file))
        );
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
                "budget",
                "--budget-report",
                "bad.json",
                "--trace-out",
                "invalid.trace.json",
            ],
            1,
        );
        assert_eq!(report["diagnostics"][0]["code"], code);
        assert_eq!(
            report["diagnostics"][0]["path"],
            serde_json::json!(root.join("bad.json"))
        );
        assert!(!root.join("invalid.trace.json").exists());
    }
}

#[test]
fn cli_requires_named_budget_fields_and_one_evidence_envelope() {
    let root = fixture("[verify.budget]\nmax_entities = 25\n");
    let root = root.path();
    for config in [
        "[null,null,null,25,null]",
        r#"{"max_entities":999,"max_entities":25}"#,
    ] {
        fs::write(root.join("limits.json"), config).unwrap();
        let report = verify(
            root,
            &[
                "budget",
                "--budget-report",
                "snapshot.json",
                "--budget-file",
                "limits.json",
            ],
            1,
        );
        assert_eq!(
            report["diagnostics"][0]["code"],
            "nara.verify.budget_config_invalid"
        );
    }

    for (source, code, duplicate) in [
        (
            r#"{"snapshots":[{"entity_count":1}],"exit_code":1,"ok":true}"#,
            "nara.verify.budget_report_invalid",
            false,
        ),
        (
            r#"{"snapshots":[{"entity_count":1}],"exit_code":0,"ok":true,"failure_kind":"domain"}"#,
            "nara.verify.budget_report_invalid",
            false,
        ),
        (
            r#"{"snapshots":[{"entity_count":1}],"exit_code":0,"ok":true,"surprise":true}"#,
            "nara.verify.budget_report_invalid",
            false,
        ),
        (
            r#"{"snapshots":[[null,null,null,null,25]]}"#,
            "nara.verify.budget_report_invalid",
            false,
        ),
        (
            r#"{"snapshots":[{"entity_count":999,"entity_count":25}]}"#,
            "nara.verify.budget_report_invalid",
            true,
        ),
        (
            r#"{"traceEvents":[{"args":{"entity_count":999,"entity_count":25},"name":"nara.runtime_budget","cat":"budget","ph":"C","ts":0,"pid":1,"tid":1}]}"#,
            "nara.verify.budget_trace_invalid",
            true,
        ),
        (
            r#"{"snapshots":[{"entity_count":999}],"traceEvents":[{"args":{"entity_count":25},"name":"nara.runtime_budget","cat":"budget","ph":"C","ts":0,"pid":1,"tid":1}]}"#,
            "nara.verify.budget_report_invalid",
            false,
        ),
    ] {
        fs::write(root.join("strict.json"), source).unwrap();
        let report = verify(
            root,
            &[
                "budget",
                "--budget-report",
                "strict.json",
                "--trace-out",
                "unused.trace.json",
            ],
            1,
        );
        assert_eq!(report["diagnostics"][0]["code"], code);
        if duplicate {
            let message = report["diagnostics"][0]["message"].as_str().unwrap();
            assert!(
                message.contains("duplicate field `entity_count`"),
                "{message}"
            );
            assert!(
                message.contains("line") && message.contains("column"),
                "{message}"
            );
        }
        assert!(!root.join("unused.trace.json").exists());
    }
}

#[test]
fn cli_bounds_sparse_snapshots_and_non_sample_trace_events() {
    let root = fixture("[verify.budget]\nmax_entities = 25\n");
    let root = root.path();
    for (prefix, sample, count, code) in [
        (
            r#"{"snapshots":["#,
            r#"{"entity_count":25},"#,
            100_000,
            "nara.verify.budget_report_invalid",
        ),
        (
            r#"{"traceEvents":[{"name":"nara.runtime_budget","cat":"budget","ph":"C","ts":0,"pid":1,"tid":1,"args":{"entity_count":25}},"#,
            r#"{"name":"other","cat":"other","ph":"C","ts":0,"pid":1,"tid":1,"args":{}},"#,
            200_000,
            "nara.verify.budget_trace_invalid",
        ),
    ] {
        let source = format!(
            "{prefix}{}{}]}}",
            sample.repeat(count),
            sample.trim_end_matches(',')
        );
        fs::write(root.join("too-many.json"), source).unwrap();
        let report = verify(root, &["budget", "--budget-report", "too-many.json"], 1);
        assert_eq!(report["diagnostics"][0]["code"], code);
        assert!(
            report["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains("too many")
        );
        assert!(report.get("budget").is_none());
    }
}

#[test]
fn cli_never_replaces_a_trace_with_evidence_it_cannot_read_back() {
    const LIMIT: usize = 64 * 1024 * 1024;
    let root = fixture("[verify.budget]\nmax_entities = 25\n");
    let root = root.path();
    let prefix = br#"{"traceEvents":[{"args":{"entity_count":25},"name":"nara.runtime_budget","cat":"budget","ph":"C","ts":0,"pid":1,"tid":1}],"padding":""#;
    let mut file = fs::File::create(root.join("at-limit.json")).unwrap();
    file.write_all(prefix).unwrap();
    std::io::copy(
        &mut std::io::repeat(b'x').take((LIMIT - prefix.len() - 2) as u64),
        &mut file,
    )
    .unwrap();
    file.write_all(b"\"}").unwrap();
    drop(file);
    fs::write(root.join("capture.json"), "previous capture").unwrap();
    verify(root, &["budget", "--budget-report", "at-limit.json"], 0);
    let report = verify(
        root,
        &[
            "budget",
            "--budget-report",
            "at-limit.json",
            "--trace-out",
            "capture.json",
        ],
        3,
    );
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.verify.budget_trace_write"
    );
    assert!(
        report["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("67108864")
    );
    assert_eq!(
        fs::read_to_string(root.join("capture.json")).unwrap(),
        "previous capture"
    );
    assert!(!fs::read_dir(root).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".stage-")
    }));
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
        scope_index: 0,
        parent: None,
        depth: 0,
        cpu_start_us: 150,
        cpu_duration_us: 50,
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
            "budget",
            "--budget-report",
            "runtime.trace.json",
            "--max-frame-p95-ms",
            "12.25",
            "--max-entities",
            &runtime.entity_count.to_string(),
            "--trace-out",
            "annotated.trace.json",
        ],
        1,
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
    let args = [
        "budget",
        "--budget-report",
        "captured.json",
        "--max-resident-assets",
        "7",
    ];
    verify(root.path(), &args, 0);
    let output = verify_command(root.path(), "no-such-project")
        .args(args)
        .output()
        .unwrap();
    let report = payload(&output, 3);
    assert_eq!(report["diagnostics"][0]["code"], "nara.manifest.read");
    assert!(report.get("budget").is_none());
}

#[cfg(unix)]
#[test]
fn cli_rejects_budget_fifos_without_waiting_for_a_writer() {
    use std::{
        ffi::CString,
        os::unix::ffi::OsStrExt as _,
        process::Stdio,
        thread,
        time::{Duration, Instant},
    };

    let root = fixture(LIMITS);
    let fifo = CString::new(root.path().join("input.json").as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    for (args, code) in [
        (
            [
                "--budget-report",
                "input.json",
                "--budget-file",
                "unused.json",
            ],
            "nara.verify.budget_report_read",
        ),
        (
            [
                "--budget-report",
                "snapshot.json",
                "--budget-file",
                "input.json",
            ],
            "nara.verify.budget_config_read",
        ),
    ] {
        fs::write(root.path().join("unused.json"), "{}").unwrap();
        let mut child = verify_command(root.path(), ".")
            .arg("budget")
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("verify blocked on a FIFO");
            }
            thread::sleep(Duration::from_millis(2));
        }
        let report = payload(&child.wait_with_output().unwrap(), 3);
        assert_eq!(report["diagnostics"][0]["code"], code);
    }
}

#[test]
fn cli_rejects_non_regular_budget_inputs() {
    let root = fixture(LIMITS);
    fs::create_dir(root.path().join("directory.json")).unwrap();
    let inputs = [
        "directory.json",
        #[cfg(windows)]
        r"\\.\NUL",
    ];
    for input in inputs {
        for (args, code) in [
            (
                &["budget", "--budget-report", input][..],
                "nara.verify.budget_report_read",
            ),
            (
                &[
                    "budget",
                    "--budget-report",
                    "snapshot.json",
                    "--budget-file",
                    input,
                ][..],
                "nara.verify.budget_config_read",
            ),
        ] {
            let report = verify(root.path(), args, 3);
            assert_eq!(report["diagnostics"][0]["code"], code);
        }
    }
}

#[test]
fn cli_rejects_trace_destinations_that_name_verification_inputs() {
    let root = fixture(LIMITS);
    let root = root.path();
    let config = r#"{"max_vram_mb":8.5}"#;
    fs::write(root.join("limits.json"), config).unwrap();
    let manifest = fs::read_to_string(root.join("nara.toml")).unwrap();
    let layout = nara_core::ProjectWorkspaceLayout::new(root);
    fs::create_dir_all(layout.cook_dir()).unwrap();
    fs::write(layout.cook_archive(), "active archive").unwrap();
    fs::hard_link(layout.cook_archive(), root.join("archive-alias")).unwrap();
    let archive_rel = nara_core::ProjectWorkspaceLayout::COOK_ARCHIVE_REL;
    for (destination, input, contents) in [
        ("./snapshot.json", "snapshot.json", SNAPSHOT),
        ("nara.toml", "nara.toml", manifest.as_str()),
        ("limits.json", "limits.json", config),
        (archive_rel, archive_rel, "active archive"),
        ("archive-alias", archive_rel, "active archive"),
    ] {
        let report = verify(
            root,
            &[
                "budget",
                "--budget-report",
                "snapshot.json",
                "--budget-file",
                "limits.json",
                "--trace-out",
                destination,
            ],
            3,
        );
        assert_eq!(
            report["diagnostics"][0]["code"],
            "nara.verify.budget_trace_write"
        );
        assert_eq!(
            report["diagnostics"][0]["path"],
            serde_json::json!(root.join(destination))
        );
        assert_eq!(fs::read_to_string(root.join(input)).unwrap(), contents);
    }
}

#[test]
fn cli_protects_the_default_and_explicit_gameplay_logs() {
    let root = fixture(LIMITS);
    let root = root.path();
    let default = br#"{"schema_version":1,"ticks":[],"metadata":{"seed":1}}"#;
    let explicit = br#"{"schema_version":1,"ticks":[],"metadata":{"seed":2}}"#;
    fs::write(root.join("replay.json"), default).unwrap();
    fs::write(root.join("other.json"), explicit).unwrap();
    fs::hard_link(root.join("replay.json"), root.join("linked.json")).unwrap();
    for (target, replay_args, original, seed) in [
        ("./replay.json", &[][..], default, 1),
        ("linked.json", &[][..], default, 1),
        ("./other.json", &["--log", "other.json"][..], explicit, 2),
    ] {
        let report = payload(
            &verify_command(root, ".")
                .args([
                    "gameplay",
                    "--trusted",
                    "--budget",
                    "--budget-report",
                    "snapshot.json",
                    "--trace-out",
                    target,
                ])
                .args(replay_args)
                .output()
                .unwrap(),
            3,
        );
        assert!(
            report["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| {
                    entry["code"] == "nara.verify.budget_trace_write"
                        && entry["path"] == serde_json::json!(root.join(target))
                })
        );
        assert_eq!(report["gameplay"]["expected_metadata"]["seed"], seed);
        assert_eq!(fs::read(root.join(target)).unwrap().as_slice(), original);
    }
}

#[test]
fn workflow_keeps_one_shot_cancellation_through_the_trace_commit() {
    let root = fixture(LIMITS);
    let root = root.path();
    let trace = root.join("capture.json");
    let options = VerifyOptions {
        suite: VerifySuite::Budget,
        budget: Some(BudgetOptions {
            report_file: Some(root.join("snapshot.json")),
            trace_out: Some(trace.clone()),
            ..BudgetOptions::default()
        }),
        ..VerifyOptions::default()
    };
    for pulse in 2..=4 {
        fs::write(&trace, "previous capture").unwrap();
        let mut polls = 0;
        let report = verify_project(
            root,
            &options,
            || {
                polls += 1;
                polls == pulse
            },
            |_| {},
            |_| {},
        );
        assert_eq!(report.exit_code(), 3, "pulse at poll {pulse}");
        assert_eq!(report.diagnostics[0].code, "nara.verify.interrupted");
        assert_eq!(fs::read_to_string(&trace).unwrap(), "previous capture");
    }
}

#[test]
fn workflow_does_not_redirect_trace_after_the_output_parent_is_replaced() {
    let root = fixture(LIMITS);
    let root = root.path();
    let parent = root.join("output");
    let original_parent = root.join("original");
    let replacement = root.join("replacement");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&replacement).unwrap();
    fs::write(replacement.join("trace.json"), SNAPSHOT).unwrap();
    let options = VerifyOptions {
        suite: VerifySuite::Budget,
        budget: Some(BudgetOptions {
            report_file: Some(replacement.join("trace.json")),
            trace_out: Some(parent.join("trace.json")),
            ..BudgetOptions::default()
        }),
        ..VerifyOptions::default()
    };
    let mut polls = 0;
    let report = verify_project(
        root,
        &options,
        || {
            polls += 1;
            if polls == 3 {
                fs::rename(&parent, &original_parent).unwrap();
                fs::create_dir(&parent).unwrap();
                fs::hard_link(replacement.join("trace.json"), parent.join("trace.json")).unwrap();
            }
            false
        },
        |_| {},
        |_| {},
    );
    assert_eq!(report.exit_code(), 3);
    assert_eq!(report.diagnostics[0].code, "nara.verify.budget_trace_write");
    assert_eq!(
        fs::read_to_string(parent.join("trace.json")).unwrap(),
        SNAPSHOT
    );
    assert_eq!(fs::read_dir(original_parent).unwrap().count(), 0);
}

#[test]
fn workflow_rechecks_the_protected_file_identity_before_replacing_a_trace() {
    let root = fixture(LIMITS);
    let root = root.path();
    let existing = root.join("trace.json");
    let input = root.join("snapshot.json");
    fs::write(&existing, "previous capture").unwrap();
    let options = VerifyOptions {
        suite: VerifySuite::Budget,
        budget: Some(BudgetOptions {
            report_file: Some(input.clone()),
            trace_out: Some(existing.clone()),
            ..BudgetOptions::default()
        }),
        ..VerifyOptions::default()
    };
    let mut polls = 0;
    let report = verify_project(
        root,
        &options,
        || {
            polls += 1;
            if polls == 4 {
                fs::rename(&input, root.join("original-input.json")).unwrap();
                fs::hard_link(&existing, &input).unwrap();
            }
            false
        },
        |_| {},
        |_| {},
    );
    assert_eq!(report.exit_code(), 3);
    assert_eq!(report.diagnostics[0].code, "nara.verify.budget_trace_write");
    assert_eq!(fs::read_to_string(&existing).unwrap(), "previous capture");
    assert_eq!(fs::read_to_string(&input).unwrap(), "previous capture");
    assert_eq!(
        fs::read_to_string(root.join("original-input.json")).unwrap(),
        SNAPSHOT
    );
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
    assert_eq!(report.exit_code(), 1);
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
    assert_eq!(report.exit_code(), 3);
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
fn live_budget_requires_trust_before_reading_limits() {
    let root = fixture("");
    let report = verify(root.path(), &["budget"], 3);
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.verify.helper_untrusted"
    );
}

#[test]
fn cli_runs_only_trusted_budget_probes_and_requires_a_successful_capture() {
    const LIVE: &str = "0193f300-657f-7000-8000-000000000101";
    const FAILING: &str = "0193f300-657f-7000-8000-000000000102";
    let root = fixture(&format!(
        "{LIMITS}\n[delivery]\nscenes = ['assets/live.scene.ron']\n"
    ));
    let root = root.path();
    fs::create_dir(root.join("assets")).unwrap();
    for (name, id) in [("live", LIVE), ("fail", FAILING)] {
        fs::write(
            root.join(format!("assets/{name}.scene.ron")),
            format!(r#"Scene(version: 1, id: "{id}", entities: [])"#),
        )
        .unwrap();
        fs::write(
            root.join(format!("assets/{name}.scene.ron.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "nara.scene", settings: ())"#),
        )
        .unwrap();
    }
    let helper_path = format!(
        "tools with spaces/budget-probe{}",
        std::env::consts::EXE_SUFFIX
    );
    fs::create_dir(root.join("tools with spaces")).unwrap();
    let source = root.join("budget_probe.rs");
    fs::write(&source, include_str!("../fixtures/budget_probe.rs")).unwrap();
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

    let report = verify(root, &["budget", "--helper", &helper_path], 3);
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.verify.helper_untrusted"
    );
    assert!(!root.join("budget-probe-ran").exists());

    let output = invoke(
        root,
        &[
            "budget",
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
        LIVE
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(&format!("Budget probe measured {LIVE}"))
    );
    let trace = trace(root, "live.trace.json");
    assert_eq!(trace["traceEvents"][2]["args"]["passed"], 5);

    let incomplete = verify(
        root,
        &["budget", "--trusted", "--helper", &helper_path, "--strict"],
        1,
    );
    assert_eq!(incomplete["budget"]["ok"], false);
    assert_eq!(
        incomplete["budget"]["capture"]["skipped_component_count"],
        2
    );
    assert_eq!(
        incomplete["budget"]["capture"]["skipped_dependency_count"],
        1
    );
    assert!(
        incomplete["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["code"] == "nara.shot.skipped_component")
    );

    let missing = verify(
        root,
        &["budget", "--trusted", "--helper", "missing-helper.exe"],
        3,
    );
    assert_eq!(
        missing["diagnostics"][0]["code"],
        "nara.verify.budget_helper_io"
    );

    verify(root, &["budget", "--trusted", "--helper", &helper_path], 0);
    assert_eq!(
        fs::read_to_string(root.join("budget-probe-ran")).unwrap(),
        LIVE
    );

    let report = verify(
        root,
        &[
            "budget",
            "--trusted",
            "--helper",
            &helper_path,
            "--scene",
            "fail.scene.ron",
        ],
        3,
    );
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.verify.budget_helper_failed"
    );
    assert!(report.get("budget").is_none());

    for (scene, exit, issue) in [
        (Some(LIVE), 0, None),
        (Some(FAILING), 1, Some("nara.verify.budget_scene_mismatch")),
        (None, 1, Some("nara.verify.budget_scene_missing")),
    ] {
        let mut evidence = json!({
            "schema_version": 1,
            "skipped_component_count": 0,
            "skipped_dependency_count": 0,
            "snapshots": [serde_json::from_str::<Value>(SNAPSHOT).unwrap()],
        });
        if let Some(scene) = scene {
            evidence["scene_id"] = json!(scene);
        }
        fs::write(
            root.join("budget-probe-evidence.json"),
            evidence.to_string(),
        )
        .unwrap();
        for source in [
            &["--helper", &helper_path, "--trusted"][..],
            &["--budget-report", "budget-probe-evidence.json"],
        ] {
            let mut args = vec!["budget", "--strict", "--scene", LIVE];
            args.extend_from_slice(source);
            let report = verify(root, &args, exit);
            assert_eq!(report["budget"]["ok"], exit == 0);
            assert_eq!(report["diagnostics"][0]["code"].as_str(), issue);
        }
    }
}

#[cfg(feature = "delivery")]
#[test]
fn cli_runs_perf_capture_and_live_budget_with_the_same_helper() {
    use nara_cook::{
        delivery::cook_capture_archive, process::ProjectTrust, project::read_manifest_config,
    };

    const SCENE: &str = "0193f300-657f-7000-8000-000000000101";
    let root =
        fixture("[verify.budget]\nmax_entities = 25\n[delivery]\nscenes = ['chosen.scene.ron']\n");
    let root = root.path();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'verify-fixture'\nversion = '0.1.0'\n[workspace]\n",
    )
    .unwrap();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("assets/chosen.scene.ron"),
        format!(r#"Scene(version: 1, id: "{SCENE}", entities: [])"#),
    )
    .unwrap();
    fs::write(
        root.join("assets/chosen.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SCENE}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();
    let (archive, _) = cook_capture_archive(
        root,
        read_manifest_config(root).unwrap(),
        SCENE.parse().unwrap(),
        ProjectTrust::Untrusted,
        || false,
        |_| {},
    )
    .unwrap();
    let archive = fs::read(archive).unwrap();
    let archive_hash = blake3::hash(&archive).to_hex().to_string();
    fs::write(root.join("expected-capture.npak"), archive).unwrap();
    let image = include_bytes!("../fixtures/power-cell.png");
    fs::write(root.join("capture-fixture.png"), image).unwrap();
    let mut view = json!({
        "out":"__capture_out__", "image_blake3":blake3::hash(image).to_hex().to_string(),
        "camera":{"source":"authored","order":0,"viewport":{"x":0,"y":0,"width":320,"height":180},
            "dimension":"2d","center":[0,0],"zoom":1,"viewport_height":180,
            "world_from_camera":[1,0,0,1,0,0],"world_to_clip":[1,0,0,0,1,0,0,0,1]},
        "pixel_summary":{"non_black_pixels":0,"non_transparent_pixels":0}
    });
    let mut capture = view.clone();
    view["index"] = json!(1);
    view["draw_calls"] = json!(4);
    capture.as_object_mut().unwrap().extend(
        json!({
            "ok":true, "schema_version":1, "diagnostics":[],
            "scene_id":SCENE,"scene_path":"chosen.scene.ron","archive_blake3":archive_hash,
            "width":320,"height":180,"steps":1,"frames":3,"fixed_dt_ns":16666667,
            "color_conversion":"srgb-straight","default_light_applied":false,
            "adapter":{"name":"Fixture","backend":"vulkan","device_type":"integrated_gpu",
                "vendor_id":0,"device_id":0,"driver":"","driver_info":""},
            "skipped_components":[],"views":[view],
            "frame_metrics":(0..3).map(|index| json!({
                "frame_index":index,"draw_calls":4,"view_draw_calls":[4],"world_instances":4,
                "graph_passes":1,"render_ns":200,
            })).collect::<Vec<_>>(),
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    fs::write(root.join("capture-report.json"), capture.to_string()).unwrap();

    let helper = format!("verify-probe{}", std::env::consts::EXE_SUFFIX);
    let source = root.join("verify_probe.rs");
    fs::write(&source, include_str!("../fixtures/verify_probe.rs")).unwrap();
    let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compiled = Command::new(compiler)
        .env("SHOT_TEST_VERSION", env!("CARGO_PKG_VERSION"))
        .args(["--edition=2024", "-o"])
        .arg(root.join(&helper))
        .arg(source)
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let report = verify(
        root,
        &[
            "perf",
            "--budget",
            "--helper",
            &helper,
            "--trusted",
            "--max-draw-calls",
            "4",
            "--max-frame-ns",
            "200",
        ],
        0,
    );
    assert_eq!(report["perf"]["max_draw_calls"], 4);
    assert_eq!(report["perf"]["max_frame_ns"], 200);
    assert_eq!(report["perf"]["capture_archives"][SCENE], archive_hash);
    assert_eq!(report["budget"]["checks"][0]["observed"], 11);
    fs::write(root.join("runtime.json"), r#"{"max_frame_p95_ms":0}"#).unwrap();
    let all = verify(
        root,
        &[
            "all",
            "--budget-file",
            "runtime.json",
            "--trusted",
            "--helper",
            &helper,
        ],
        1,
    );
    assert_eq!(all["budget"]["ok"], false, "{all}");
    assert!(root.join("perf-probe-ran").exists());
    assert_eq!(
        fs::read_to_string(root.join("live-budget-probe-ran")).unwrap(),
        SCENE
    );
}

#[test]
fn cli_perf_suite_merges_budget_file_and_skips_capture_without_capture_budgets() {
    let root = fixture("");
    let root = root.path();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'perf-budget-fixture'\nversion = '0.1.0'\n[workspace]\n",
    )
    .unwrap();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(root.join("assets/a.txt"), "one").unwrap();
    fs::write(
        root.join("assets/a.txt.meta"),
        r#"AssetMeta(id: "0193f300-657f-7000-8000-000000000201", importer: "nara.raw", settings: ())"#,
    )
    .unwrap();
    fs::write(root.join("assets/b.txt"), "two").unwrap();
    fs::write(
        root.join("assets/b.txt.meta"),
        r#"AssetMeta(id: "0193f300-657f-7000-8000-000000000202", importer: "nara.raw", settings: ())"#,
    )
    .unwrap();
    fs::write(
        root.join("perf-limits.json"),
        r#"{"max_assets": 1, "max_vram_mb": 16.0}"#,
    )
    .unwrap();

    // --budget-file must feed perf budgets even when nara.toml has no [verify.budget].
    let failed = verify(root, &["perf", "--budget-file", "perf-limits.json"], 1);
    assert_eq!(failed["perf"]["budgets"]["max_assets"], 1);
    assert!(failed.get("budget").is_none());
    assert!(
        failed["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diag| diag["code"] == "nara.verify.budget_exceeded" && diag["slot"] == "assets")
    );

    // Passing --trusted with non-capture perf limits must not fail looking for nara-shot.
    let passed = verify(root, &["perf", "--trusted", "--max-assets", "2"], 0);
    assert_eq!(passed["perf"]["authored_assets"], 2);
    assert_eq!(passed["perf"]["max_draw_calls"], Value::Null);
    assert!(
        passed["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .all(|diag| diag["severity"] != "error")
    );
}

#[test]
fn cli_hitch_and_coverage_gates_use_full_frame_evidence() {
    let root = fixture("");
    let run = |sample: Value, exit| {
        fs::write(root.path().join("snapshot.json"), sample.to_string()).unwrap();
        verify(
            root.path(),
            &[
                "budget",
                "--budget-report",
                "snapshot.json",
                "--budget-file",
                "limits.json",
            ],
            exit,
        )["budget"]
            .clone()
    };
    let limits = root.path().join("limits.json");
    let spec = json!({
        "max_hitches": 0,
        "hitch_limits_ns": [5_000_000, 5_000_000, 5_000_000, 5_000_000],
        "min_gpu_coverage_bps": 10_000,
    });
    fs::write(&limits, spec.to_string()).unwrap();
    let budget = run(
        json!({"cpu_frame_ms":9,"fixed_sim_ms":1,"gpu_frame_ms":1,"present_wait_ms":0}),
        1,
    );
    assert_eq!(budget["verdict"], "exceeded");
    assert_eq!(budget["gpu_coverage_bps"], 10000);
    assert_eq!(budget["hitches"][0]["primary"], "cpu_work");
    assert_eq!(budget["ok"], false);
    fs::write(limits, r#"{"min_gpu_coverage_bps":1}"#).unwrap();
    let missing = run(json!({"cpu_frame_ms":9}), 3);
    assert_eq!(missing["gpu_coverage_bps"], 0);
    assert_eq!(missing["verdict"], "insufficient_evidence");
}

#[test]
fn cli_never_rounds_up_fractional_upper_limits() {
    let root = fixture("");
    fs::write(
        root.path().join("snapshot.json"),
        r#"{"vram_bytes":1048577,"cpu_frame_ms":1.000001}"#,
    )
    .unwrap();
    let report = verify(
        root.path(),
        &[
            "budget",
            "--budget-report",
            "snapshot.json",
            "--max-vram-mb",
            "1.0000007",
            "--max-frame-p95-ms",
            "1.0000007",
        ],
        1,
    );
    let checks = report["budget"]["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 2);
    for check in checks {
        assert_eq!(check["ok"], false);
        assert!(check["observed"].as_f64().unwrap() > check["limit"].as_f64().unwrap());
    }
}

#[test]
fn cli_trace_cpu_spans_are_independent_of_counter_count() {
    let root = fixture("");
    let span = |dur| json!({"ph":"X","name":"frame","cat":"nara_app::profiling","ts":dur,"dur":dur,"pid":1,"tid":1,"args":{}});
    let counter = json!({"ph":"C","name":"nara.runtime_budget","cat":"budget","ts":0,"pid":1,"tid":1,"args":{"entity_count":7}});
    fs::write(
        root.path().join("snapshot.json"),
        json!({"traceEvents":[counter,span(1000),span(9000)]}).to_string(),
    )
    .unwrap();
    let report = verify(
        root.path(),
        &[
            "budget",
            "--budget-report",
            "snapshot.json",
            "--max-frame-p95-ms",
            "9",
            "--max-entities",
            "7",
        ],
        0,
    );
    assert_eq!(report["budget"]["frame_sample_count"], 2);
    assert_eq!(report["budget"]["checks"][0]["observed"], 9.0);
}
