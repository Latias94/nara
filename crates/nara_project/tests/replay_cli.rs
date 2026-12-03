#![cfg(all(
    feature = "replay",
    any(target_os = "linux", target_os = "macos", windows)
))]

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use serde_json::{Value, json};

fn log() -> Value {
    let ticks: Vec<_> = (1..=4)
        .map(|tick| {
            json!({
                "tick": tick, "delta": { "secs": 0, "nanos": 16_000_000 },
                "digest": vec![tick; 32], "actions": { "held": [], "edges": [] },
            })
        })
        .collect();
    json!({"ticks": ticks, "metadata": {"seed": 11, "scene_fingerprint": "room-v1"}})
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
    assert_eq!(report["schema_version"], 1);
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

#[test]
fn execution_requires_trust_and_validates_the_log_before_building() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let output = cli(root)
        .args([
            "replay",
            ".",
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
            ".",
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
            ".",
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
        "[package]\nname = 'replay-fixture'\nversion = '0.1.0'\nedition = '2024'\n\n[workspace]\n\n[[bin]]\nname = 'replay-fixture'\npath = 'main.rs'\nrequired-features = ['probe']\n\n[features]\nprobe = []\n\n[dependencies]\nserde_json = '1'\n{}\n",
        dependencies.join("\n"),
    )).unwrap();
    fs::write(
        root.join("main.rs"),
        include_str!("fixtures/replay_probe.rs"),
    )
    .unwrap();
    fs::copy(
        crates.parent().unwrap().join("Cargo.lock"),
        root.join("Cargo.lock"),
    )
    .unwrap();
    write_log(root, "expected.json", &log());
    for (extra, matches, crash) in [
        (&[][..], true, false),
        (&["--", "--diverge"][..], false, false),
        (&["--", "--diverge", "--fail-after-report"][..], false, true),
    ] {
        let output = cli(root)
            .env("CARGO_TARGET_DIR", root.join("cargo-target"))
            .env("CARGO_BUILD_JOBS", "1")
            .args([
                "replay",
                ".",
                "--trusted",
                "--log",
                "expected.json",
                "--bin",
                "replay-fixture",
                "--json",
            ])
            .args(extra)
            .output()
            .unwrap();
        let report = payload(&output, matches);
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
}
