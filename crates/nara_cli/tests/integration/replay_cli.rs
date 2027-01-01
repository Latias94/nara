use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use nara_input::replay::REPLAY_REPORT_SCHEMA_VERSION;
use serde_json::{Value, json};

use nara_cook::test_fixtures::FixtureTarget;

fn log() -> Value {
    let ticks: Vec<_> = (1..=4)
        .map(|tick| {
            json!({
                "tick": tick, "delta": { "secs": 0, "nanos": 16_000_000 },
                "digest": vec![tick; 32], "actions": { "held": [], "edges": [] },
                "sample": {
                    "events": if tick == 3 { vec![json!({"kind": "checkpoint"})] } else { vec![] },
                    "quantities": [{"name": "position", "unit": "m", "value": {"scalar": f64::from(tick)}}],
                },
            })
        })
        .collect();
    json!({
        "schema_version": 1,
        "ticks": ticks,
        "metadata": {"seed": 11, "scene_fingerprint": "room-v1"}
    })
}

fn cli(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nara"));
    command.current_dir(root);
    command
}

fn payload(output: &Output, success: bool) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.success(), success, "{stdout}\n{stderr}");
    let report: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}\nstdout: {stdout}\nstderr: {stderr}"));
    assert_eq!(report["schema_version"], REPLAY_REPORT_SCHEMA_VERSION);
    assert_eq!(report["ok"], success);
    report
}

fn write_log(root: &Path, name: &str, value: &Value) {
    fs::write(root.join(name), serde_json::to_vec(value).unwrap()).unwrap();
}

fn compare(root: &Path, success: bool) -> Value {
    let output = cli(root)
        .args([
            "replay",
            "compare",
            "expected.json",
            "actual.json",
            "--json",
        ])
        .env("CARGO", root.join("unavailable-cargo"))
        .output()
        .unwrap();
    payload(&output, success)
}

#[test]
fn compare_reports_exact_first_digest_difference() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let expected = log();
    write_log(root, "expected.json", &expected);
    write_log(root, "actual.json", &expected);
    let report = compare(root, true);
    assert_eq!(report["status"], "matched");
    assert_eq!(report["verified_ticks"], 4);

    let mut actual = expected;
    actual["ticks"][2]["digest"][31] = json!(255);
    actual["ticks"][3]["digest"][31] = json!(254);
    write_log(root, "actual.json", &actual);
    let report = compare(root, false);
    assert_eq!(report["status"], "diverged");
    assert_eq!(report["divergence"]["tick"], 3);
    assert_eq!(
        report["divergence"]["actual_digest"],
        format!("{}ff", "03".repeat(31))
    );
    assert_eq!(report["diagnostics"][0]["code"], "nara.replay.diverged");
}

#[test]
fn tolerance_compare_is_read_only_and_reports_quantities_and_causal_order() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let expected = log();
    write_log(root, "expected.json", &expected);
    let mut actual = expected.clone();
    actual["ticks"][2]["digest"][0] = json!(255);
    actual["ticks"][2]["sample"]["quantities"][0]["value"]["scalar"] = json!(3.125);
    write_log(root, "actual.json", &actual);
    let compare = |arguments: &[&str], success| {
        let output = cli(root)
            .env("CARGO", root.join("unavailable-cargo"))
            .args([
                "replay",
                "compare",
                "expected.json",
                "actual.json",
                "--json",
                "--tier",
                "tolerance",
            ])
            .args(arguments)
            .output()
            .unwrap();
        payload(&output, success)
    };
    let report = compare(&["--tolerance", "position[m]=0.125"], true);
    assert_eq!(report["tier"], "cross_isa_tolerance");
    let report = compare(&["--tolerance", "position=0.1"], false);
    assert_eq!(
        report["divergence"]["detail"]["reason"],
        "tolerance_exceeded"
    );
    assert_eq!(report["divergence"]["detail"]["absolute_error"], 0.125);
    actual["ticks"][2]["sample"]["events"][0]["kind"] = json!("wrong-checkpoint");
    write_log(root, "actual.json", &actual);
    let report = compare(&["--default-tolerance", "10"], false);
    assert_eq!(report["divergence"]["kind"], "causal_event");
    assert_eq!(
        report["divergence"]["detail"]["expected"]["kind"],
        "checkpoint"
    );
    assert_eq!(
        fs::read(root.join("actual.json")).unwrap(),
        serde_json::to_vec(&actual).unwrap()
    );
    assert_eq!(
        fs::read(root.join("expected.json")).unwrap(),
        serde_json::to_vec(&expected).unwrap()
    );
    assert_eq!(fs::read_dir(root).unwrap().count(), 2);
}

#[test]
fn compare_distinguishes_time_length_and_provenance() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let expected = log();
    write_log(root, "expected.json", &expected);

    let mut actual = expected.clone();
    actual["ticks"][1]["delta"]["nanos"] = json!(17_000_000);
    write_log(root, "actual.json", &actual);
    let report = compare(root, false);
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.replay.time_mismatch"
    );
    assert_eq!(report["divergence"]["tick"], 2);
    assert_eq!(report["divergence"]["actual_delta_ns"], 17_000_000);

    actual = expected.clone();
    actual["ticks"].as_array_mut().unwrap().pop();
    write_log(root, "actual.json", &actual);
    let report = compare(root, false);
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.replay.length_mismatch"
    );
    assert_eq!(report["divergence"]["tick"], 4);
    assert_eq!(report["actual_tick_count"], 3);

    actual = expected;
    actual["metadata"]["scene_fingerprint"] = json!("room-v2");
    write_log(root, "actual.json", &actual);
    let report = compare(root, true);
    assert_eq!(report["status"], "matched");
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.replay.metadata_mismatch"
    );
    assert_eq!(report["metadata_mismatches"], json!(["scene_fingerprint"]));
}

#[test]
fn compare_reports_the_first_empty_display_frame_difference() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    for (expected_frames, actual_frames, expected_frame, actual_frame) in [
        (json!([]), json!(["active"]), Value::Null, json!("active")),
        (
            json!(["active", "paused"]),
            json!(["paused", "active"]),
            json!("active"),
            json!("paused"),
        ),
    ] {
        let mut expected = log();
        let mut actual = expected.clone();
        let expected_count = expected_frames.as_array().unwrap().len();
        let actual_count = actual_frames.as_array().unwrap().len();
        expected["ticks"][1]["preceding_empty_frames"] = expected_frames;
        actual["ticks"][1]["preceding_empty_frames"] = actual_frames;
        write_log(root, "expected.json", &expected);
        write_log(root, "actual.json", &actual);
        let report = compare(root, false);
        assert_eq!(report["status"], "time_mismatch");
        assert_eq!(report["verified_ticks"], 1);
        assert_eq!(report["divergence"]["tick"], 2);
        assert_eq!(
            report["divergence"]["detail"],
            json!({
                "type": "empty_frames",
                "index": 0,
                "expected_count": expected_count,
                "actual_count": actual_count,
                "expected": expected_frame,
                "actual": actual_frame,
            })
        );
        assert_eq!(
            report["diagnostics"][0]["code"],
            "nara.replay.time_mismatch"
        );
        assert_eq!(
            report["diagnostics"][0]["message"],
            "Preceding empty display frames differ at tick 2"
        );
    }
}

#[test]
fn compare_rejects_malformed_and_oversized_logs() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    write_log(root, "expected.json", &log());
    let actual = root.join("actual.json");
    fs::write(&actual, b"{malformed").unwrap();
    let report = compare(root, false);
    assert_eq!(report["status"], "invalid_log");
    assert_eq!(report["diagnostics"][0]["code"], "nara.replay.invalid_log");
    fs::File::create(actual)
        .unwrap()
        .set_len(64 * 1024 * 1024 + 1)
        .unwrap();
    let report = compare(root, false);
    assert!(
        report["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("64 MiB")
    );
}

#[cfg(feature = "delivery")]
#[test]
fn replay_metadata_round_trips_through_postcard_with_bounded_fields() {
    use nara_input::replay::ReplayMetadata;
    use nara_reflect::runtime_wire::{decode_postcard_prefix, encode_postcard};

    let metadata = ReplayMetadata {
        seed: Some(u64::MAX),
        scene_fingerprint: Some("scene".into()),
        cook_fingerprint: Some("cook".into()),
        physics_engine: Some("rapier".into()),
        physics_version: Some("0.36.1".into()),
        physics_features: vec!["enhanced-determinism".into()],
        physics_math: Some("scalar".into()),
        physics_solver_lanes: Some(1),
        target_triple: Some("wasm32-unknown-unknown".into()),
        build_profile: Some("release".into()),
        asset_fingerprints: [("asset".into(), "hash".into())].into(),
    };
    let bytes = encode_postcard(&metadata).unwrap();
    let (decoded, rest) = decode_postcard_prefix::<ReplayMetadata>(&bytes).unwrap();
    assert_eq!(decoded, metadata);
    assert!(rest.is_empty());

    let mut oversized = metadata;
    oversized.target_triple = Some("x".repeat(ReplayMetadata::MAX_STRING_BYTES + 1));
    let bytes = encode_postcard(&oversized).unwrap();
    assert!(decode_postcard_prefix::<ReplayMetadata>(&bytes).is_err());
}

#[test]
fn replay_rejects_missing_and_unknown_subcommands() {
    let fixture = tempfile::tempdir().unwrap();
    for arguments in [
        ["replay"].as_slice(),
        &["replay", ".", "--trusted", "--log", "expected.json"],
        &["replay", "rn", "--help"],
    ] {
        let output = cli(fixture.path()).args(arguments).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains("replay"));
    }
}

#[test]
fn execution_requires_trust_and_validates_the_log_before_building() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let output = cli(root)
        .args([
            "replay",
            "run",
            "--log",
            "missing.json",
            "--json",
            "--",
            "--trusted",
        ])
        .output()
        .unwrap();
    assert_eq!(
        payload(&output, false)["diagnostics"][0]["code"],
        "nara.replay.untrusted_project"
    );
    let output = cli(root)
        .args([
            "replay",
            "run",
            "--trusted",
            "--log",
            "missing.json",
            "--json",
        ])
        .output()
        .unwrap();
    let report = payload(&output, false);
    assert_eq!(report["status"], "invalid_log");
    assert_eq!(report["diagnostics"][0]["code"], "nara.replay.invalid_log");

    let mut invalid = log();
    invalid["ticks"].as_array_mut().unwrap().remove(1);
    write_log(root, "invalid.json", &invalid);
    let output = cli(root)
        .args([
            "replay",
            "run",
            "--trusted",
            "--log",
            "invalid.json",
            "--json",
        ])
        .output()
        .unwrap();
    let report = payload(&output, false);
    assert_eq!(report["status"], "invalid_log");
    assert_eq!(report["divergence"]["tick"], 2);
    assert_eq!(report["expected_tick_count"], 3);
    assert_eq!(report["actual_tick_count"], 0);
    assert!(report["actual_metadata"]["seed"].is_null());
}

#[test]
fn trusted_fixture_verifies_and_reports_a_live_tick_three_divergence() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let dependencies = ["nara_app", "nara_ecs", "nara_input"].map(|name| {
        let path = serde_json::to_string(&crates.join(name)).unwrap();
        let features = if name == "nara_input" {
            ", features = ['replay', 'serde']"
        } else {
            ""
        };
        format!("{name} = {{ path = {path}{features} }}")
    });
    fs::write(root.join("Cargo.toml"), format!(
        "[package]\nname = 'replay-fixture'\nversion = '0.1.0'\nedition = '2024'\ndefault-run = 'replay-fixture'\n\n[workspace]\n\n[[bin]]\nname = 'replay-fixture'\npath = 'main.rs'\nrequired-features = ['probe']\n\n[features]\nprobe = []\n\n[dependencies]\nserde_json = '1'\n{}\n",
        dependencies.join("\n"),
    )).unwrap();
    fs::write(
        root.join("main.rs"),
        include_str!("../fixtures/replay_probe.rs"),
    )
    .unwrap();
    fs::copy(
        crates.parent().unwrap().join("Cargo.lock"),
        root.join("Cargo.lock"),
    )
    .unwrap();
    write_log(root, "expected.json", &log());
    let target = FixtureTarget::new("replay-native");
    let fixture_cli = || {
        let mut command = cli(root);
        command.env("CARGO_TARGET_DIR", target.as_ref());
        command
    };
    // Both commands see the caller's baseline even when the project contains a decoy.
    let caller = tempfile::tempdir().unwrap();
    write_log(caller.path(), "expected.json", &log());
    write_log(caller.path(), "actual.json", &log());
    fs::write(root.join("expected.json"), "invalid").unwrap();
    let relative = caller.path().join("games/demo");
    fs::create_dir_all(&relative).unwrap();
    for file in ["main.rs", "Cargo.toml", "Cargo.lock", "expected.json"] {
        fs::copy(root.join(file), relative.join(file)).unwrap();
    }
    for args in [
        &["compare", "expected.json", "actual.json"][..],
        &[
            "run",
            "--log",
            "expected.json",
            "--trusted",
            "--bin",
            "replay-fixture",
        ],
    ] {
        let out = fixture_cli()
            .current_dir(caller.path())
            .args(["-p", "games/demo", "replay"])
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        assert_eq!(payload(&out, true)["verified_ticks"], 4);
    }
    write_log(root, "expected.json", &log());
    let run = |extra: &[&str]| {
        fixture_cli()
            .args([
                "replay",
                "run",
                "--trusted",
                "--log",
                "expected.json",
                "--bin",
                "replay-fixture",
                "--json",
            ])
            .args(extra)
            .output()
            .unwrap()
    };
    for (extra, matches, crash, tolerance) in [
        (&[][..], true, false, false),
        (&["--", "--diverge"][..], false, false, false),
        (
            &["--", "--diverge", "--fail-after-report"][..],
            false,
            true,
            false,
        ),
        (
            &[
                "--tier",
                "tolerance",
                "--tolerance",
                "position[m]=1",
                "--",
                "--diverge",
            ][..],
            true,
            false,
            true,
        ),
        (
            &[
                "--tier",
                "tolerance",
                "--default-tolerance",
                "0.1",
                "--",
                "--diverge",
            ][..],
            false,
            false,
            true,
        ),
    ] {
        let output = run(extra);
        let report = payload(&output, matches);
        assert_eq!(
            report["tier"],
            if tolerance {
                "cross_isa_tolerance"
            } else {
                "bit_exact"
            }
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("fixture stdout") && stderr.contains("fixture stderr"),
            "{stderr}"
        );
        let exchange = stderr
            .lines()
            .find_map(|line| line.strip_prefix("replay report path: "))
            .unwrap();
        assert!(!Path::new(exchange).parent().unwrap().exists());
        if matches {
            assert_eq!(report["status"], "matched");
            assert_eq!(report["verified_ticks"], 4);
        } else {
            assert_eq!(report["status"], "diverged");
            assert_eq!(report["verified_ticks"], 2);
            assert_eq!(report["divergence"]["tick"], 3);
            assert_eq!(report["divergence"]["actual_digest"], "04".repeat(32));
            if tolerance {
                assert_eq!(
                    report["divergence"]["detail"]["reason"],
                    "tolerance_exceeded"
                );
            }
        }
        assert_eq!(
            report["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| {
                    entry["code"] == "nara.replay.probe_failed"
                        && entry["message"].as_str().unwrap().contains("42")
                }),
            crash
        );
    }
    let invalid = payload(&run(&["--", "--invalid-sample"]), false);
    assert_eq!(invalid["status"], "invalid_sample");
    assert_eq!(invalid["verified_ticks"], 2);
    assert_eq!(invalid["actual_tick_count"], 3);
    assert_eq!(invalid["divergence"]["tick"], 3);
    assert_eq!(
        invalid["divergence"]["detail"]["reason"],
        "missing simulation state for fixture position"
    );
    let mut offset = log();
    for tick in offset["ticks"].as_array_mut().unwrap() {
        tick["tick"] = json!(tick["tick"].as_u64().unwrap() + 1);
    }
    write_log(root, "expected.json", &offset);
    let mismatch = payload(&run(&[]), false);
    assert_eq!(mismatch["status"], "time_mismatch");
    assert_eq!(mismatch["actual_tick_count"], 1);
    assert_eq!(mismatch["divergence"]["expected_tick"], 2);
    assert_eq!(mismatch["divergence"]["actual_tick"], 1);
    assert_eq!(mismatch["divergence"]["actual_delta_ns"], 16_000_000);

    let verify = || {
        fixture_cli()
            .args([
                "verify",
                "gameplay",
                "--trusted",
                "--log",
                "expected.json",
                "--json",
            ])
            .output()
            .unwrap()
    };
    let failed = verify();
    assert_eq!(failed.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert_eq!(report["ok"], false);
    assert_eq!(report["failure_kind"], "domain");
    assert_eq!(report["gameplay"]["divergence"]["expected_tick"], 2);
    write_log(root, "expected.json", &log());
    let passed = verify();
    assert_eq!(passed.status.code(), Some(0));
    let report: Value = serde_json::from_slice(&passed.stdout).unwrap();
    assert_eq!(report["ok"], true);
    assert_eq!(report["gameplay"]["verified_ticks"], 4);

    // A successful gameplay probe may be combined with an offline budget report.
    // An otherwise successful verification must never publish over either baseline.
    write_log(root, "replay.json", &log());
    fs::write(
        root.join("nara.toml"),
        "[project]\nname='Replay fixture'\nversion='0.1.0'\n[verify.budget]\nmax_entities=3\n",
    )
    .unwrap();
    fs::write(root.join("snapshot.json"), r#"{"entity_count": 3}"#).unwrap();
    let combined = |destination: &str, extra: &[&str]| {
        let output = fixture_cli()
            .args([
                "verify",
                "gameplay",
                "--trusted",
                "--budget",
                "--budget-report",
                "snapshot.json",
                "--trace-out",
                destination,
                "--json",
            ])
            .args(extra)
            .output()
            .unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["gameplay"]["ok"], true, "{report}");
        assert_eq!(report["gameplay"]["verified_ticks"], 4);
        (output.status.code().unwrap(), report)
    };
    let (exit, report) = combined("capture.json", &[]);
    assert_eq!(exit, 0, "{report}");
    assert_eq!(report["budget"]["ok"], true);
    for (baseline, extra) in [
        ("replay.json", &[][..]),
        ("expected.json", &["--log", "expected.json"][..]),
    ] {
        let before = fs::read(root.join(baseline)).unwrap();
        let (exit, report) = combined(baseline, extra);
        assert_eq!(exit, 3, "{report}");
        assert!(
            report["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|diagnostic| diagnostic["code"] == "nara.verify.budget_trace_write")
        );
        assert_eq!(fs::read(root.join(baseline)).unwrap(), before);
    }
}

#[test]
fn trusted_wasm_replay_steps_both_physics_dimensions_and_compares_on_the_host() {
    let target = "wasm32-unknown-unknown";
    let target_lib = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args(["--print", "target-libdir", "--target", target])
        .output();
    let target_ready = target_lib.is_ok_and(|result| {
        result.status.success()
            && fs::read_dir(String::from_utf8_lossy(&result.stdout).trim()).is_ok_and(
                |mut entries| {
                    entries.any(|entry| {
                        entry.is_ok_and(|entry| {
                            let name = entry.file_name();
                            let name = name.to_string_lossy();
                            name.starts_with("libcore-") && name.ends_with(".rlib")
                        })
                    })
                },
            )
    });
    let missing_tools: Vec<_> = ["node", "wasm-bindgen"]
        .into_iter()
        .filter(|tool| {
            !Command::new(tool)
                .arg("--version")
                .output()
                .is_ok_and(|result| result.status.success())
        })
        .collect();
    if !target_ready || !missing_tools.is_empty() {
        let reason = format!(
            "Wasm replay prerequisites: {target} installed = {target_ready}, unavailable tools = {missing_tools:?}"
        );
        assert_ne!(
            std::env::var_os("NARA_REQUIRE_WASM_REPLAY").as_deref(),
            Some(OsStr::new("1")),
            "{reason}"
        );
        eprintln!("{reason}");
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let workspace = crates.parent().unwrap();
    let dependencies = [
        "nara_app",
        "nara_core",
        "nara_input",
        "nara_physics2d",
        "nara_physics3d",
        "nara_scene",
    ]
    .map(|name| {
        let path = serde_json::to_string(&crates.join(name)).unwrap();
        let features = if name == "nara_input" {
            ", features = ['replay', 'serde']"
        } else {
            ""
        };
        format!("{name} = {{ path = {path}{features} }}")
    });
    fs::write(root.join("Cargo.toml"), format!(
        "[package]\nname = 'wasm-replay-fixture'\nversion = '0.1.0'\nedition = '2024'\n\n[workspace]\n\n[profile.dev]\ndebug = 0\n\n[[bin]]\nname = 'wasm-replay-fixture'\npath = 'main.rs'\n\n[dependencies]\nserde_json = {{ version = '1', features = ['float_roundtrip'] }}\n{}\n\n[target.'cfg(target_arch = \"wasm32\")'.dependencies]\nwasm-bindgen = '0.2'\n",
        dependencies.join("\n"),
    )).unwrap();
    fs::write(
        root.join("main.rs"),
        include_str!("../fixtures/wasm_replay_probe.rs"),
    )
    .unwrap();
    fs::copy(workspace.join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
    let builds = FixtureTarget::new("replay-wasm");
    let host = build_wasm_fixture(root, builds.as_ref(), &[]);
    let guest = build_wasm_fixture(root, builds.as_ref(), &["--target", target]);
    let ticks: Vec<_> = (1..=75).map(|tick| json!({
        "tick": tick, "delta": {"secs": 0, "nanos": 16_666_667}, "digest": vec![0; 32],
        "actions": {"held": if tick == 40 { vec![json!([0, "push", "gameplay", {"Button": true}])] } else { vec![] }, "edges": []},
    })).collect();
    write_log(
        root,
        "template.json",
        &json!({"schema_version": 1, "ticks": ticks}),
    );
    let result = Command::new(host)
        .current_dir(root)
        .args(["template.json", "expected.json"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let run = |args: &[&str]| {
        cli(root)
            .env("CARGO", root.join("unavailable-cargo"))
            .args([
                "replay",
                "run",
                "--log",
                "expected.json",
                "--json",
                "--wasm",
            ])
            .arg(&guest)
            .args(args)
            .output()
            .unwrap()
    };
    let denied = payload(&run(&[]), false);
    assert_eq!(
        denied["diagnostics"][0]["code"],
        "nara.replay.untrusted_project"
    );
    let tolerance = payload(
        &run(&[
            "--trusted",
            "--tier",
            "tolerance",
            "--default-tolerance",
            "0.00001",
        ]),
        true,
    );
    assert_eq!(tolerance["verified_ticks"].as_u64(), Some(75));
    assert_eq!(tolerance["metadata_mismatches"], json!(["target_triple"]));
    fs::write(
        root.join("runner.cjs"),
        nara_project::workflow::replay::WASM_REPLAY_RUNNER,
    )
    .unwrap();
    let bindings = Command::new("wasm-bindgen")
        .current_dir(root)
        .args([
            "--target",
            "nodejs",
            "--no-typescript",
            "--out-dir",
            ".",
            "--out-name",
            "guest",
        ])
        .arg(&guest)
        .output()
        .unwrap();
    assert!(
        bindings.status.success(),
        "{}",
        String::from_utf8_lossy(&bindings.stderr)
    );
    let recorded = Command::new("node")
        .current_dir(root)
        .arg("runner.cjs")
        .arg(root.join("guest.js"))
        .args(["template.json", "wasm-baseline.json"])
        .output()
        .unwrap();
    assert!(
        recorded.status.success(),
        "{}",
        String::from_utf8_lossy(&recorded.stderr)
    );
    fs::copy(root.join("wasm-baseline.json"), root.join("expected.json")).unwrap();
    let exact = payload(&run(&["--trusted", "--tier", "bit-exact"]), true);
    assert_eq!(exact["verified_ticks"], 75);
    let mut baseline: Value =
        serde_json::from_slice(&fs::read(root.join("expected.json")).unwrap()).unwrap();
    assert_eq!(baseline["ticks"][39]["sample"]["events"][0]["kind"], "push");
    let mut shifted = baseline.clone();
    for entry in shifted["ticks"].as_array_mut().unwrap() {
        entry["tick"] = json!(entry["tick"].as_u64().unwrap() + 1);
    }
    let mut dropped_edge = baseline.clone();
    dropped_edge["ticks"][5]["actions"]["edges"] = json!([{
        "seat": 0, "action": "drop-in-guest", "context": "gameplay",
        "phase": "Started", "value": {"Button": true}, "binding": null,
    }]);
    for args in [
        &["--trusted", "--tier", "bit-exact"][..],
        &[
            "--trusted",
            "--tier",
            "tolerance",
            "--default-tolerance",
            "0.00001",
        ][..],
    ] {
        write_log(root, "expected.json", &dropped_edge);
        let mismatch = payload(&run(args), false);
        assert_eq!(mismatch["divergence"]["kind"], "input");
        assert_eq!(mismatch["divergence"]["tick"], 6);
        assert_eq!(mismatch["verified_ticks"], 5);

        write_log(root, "expected.json", &shifted);
        let output = run(args);
        let mismatch = payload(&output, false);
        assert_eq!(
            mismatch["diagnostics"][0]["code"],
            "nara.replay.wasm_runner_failed"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("expected tick 2") && stderr.contains("got 1"),
            "{stderr}"
        );
    }
    baseline["ticks"][39]["digest"][0] =
        json!(u8::try_from(baseline["ticks"][39]["digest"][0].as_u64().unwrap()).unwrap() ^ 1);
    write_log(root, "expected.json", &baseline);
    let tolerance = payload(
        &run(&[
            "--trusted",
            "--tier",
            "tolerance",
            "--default-tolerance",
            "0.00001",
        ]),
        true,
    );
    assert_eq!(tolerance["verified_ticks"], 75);
    assert_eq!(
        payload(&run(&["--trusted"]), false)["divergence"]["kind"],
        "digest"
    );
    baseline["ticks"][39]["sample"]["events"][0]["kind"] = json!("different-push");
    write_log(root, "expected.json", &baseline);
    let causal = payload(
        &run(&[
            "--trusted",
            "--tier",
            "tolerance",
            "--default-tolerance",
            "1",
        ]),
        false,
    );
    assert_eq!(causal["divergence"]["kind"], "causal_event");
    assert_eq!(causal["divergence"]["tick"], 40);
}

fn build_wasm_fixture(root: &Path, target_dir: &Path, args: &[&str]) -> PathBuf {
    let output = Command::new(env!("CARGO"))
        .current_dir(root)
        .env("CARGO_TARGET_DIR", target_dir)
        .args(["build", "--message-format=json-render-diagnostics"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
        .unwrap()
}
