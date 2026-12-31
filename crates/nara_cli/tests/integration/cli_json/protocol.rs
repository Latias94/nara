use super::*;

#[test]
fn schema_prints_the_catalog_by_default_and_an_envelope_with_json() {
    use nara_cook::schema::SCHEMA_CACHE_PATH;
    use nara_reflect::ComponentSchemaCatalog;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(SCHEMA_CACHE_PATH);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let expected = ComponentSchemaCatalog::default().to_json_string().unwrap();
    fs::write(&path, &expected).unwrap();
    let output = cli(root.path())
        .args(["inspect", "schema"])
        .bounded_output();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim_end(),
        expected
    );
    assert!(output.stderr.is_empty());
    let output = cli(root.path())
        .args(["inspect", "schema", "--json"])
        .bounded_output();
    let report = payload(&output, true);
    assert_eq!(
        report["catalog"],
        serde_json::from_str::<Value>(&expected).unwrap()
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn json_usage_errors_have_a_payload() {
    let root = tempfile::tempdir().unwrap();
    for arguments in [
        ["inspect", ".", "--scene", "level", "--asset", "model"].as_slice(),
        &["verify", "unknown"],
        &["replay", "rn"],
        &["new", "fixture"],
        &["inspect", "schema", "--bad-flag"],
        &["check", "--color", "invalid"],
        &["check", "-q", "-v"],
    ] {
        let output = cli(root.path())
            .args(arguments)
            .arg("--json")
            .bounded_output();
        assert_eq!(output.status.code(), Some(2), "{arguments:?}");
        let failed = payload(&output, false);
        assert_eq!(failed["ok"], false);
        assert_eq!(
            failed["diagnostics"][0]["code"],
            "nara.cli.invalid_arguments"
        );
    }

    let output = cli(root.path())
        .args(["verify", "unknown"])
        .bounded_output();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unrecognized subcommand 'unknown'"),
        "{stderr}"
    );
}

#[test]
fn retired_commands_are_never_aliases() {
    let root = tempfile::tempdir().unwrap();
    let help = cli(root.path()).arg("--help").bounded_output();
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(!help.contains("__probe-worker"));
    for old in [
        "dev",
        "play",
        "cook",
        "shot",
        "schema",
        "bake-lighting",
        "migrate camera",
        "migrate spatial",
        "build cook",
        "build export",
        "build ui",
        "build codegen",
        "build bake-lighting",
        "verify replay",
        "session cancel",
        "check .",
        "run --supervised",
        "capture --session 1",
    ] {
        let output = cli(root.path())
            .args(old.split_whitespace())
            .arg("--json")
            .bounded_output();
        assert_eq!(output.status.code(), Some(2), "{old}");
        assert_eq!(payload(&output, false)["failure_kind"], "usage");
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn global_formats_limit_and_preview_preserve_exit_and_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, "");
    for name in ["z.bin", "a.bin"] {
        fs::write(root.join("assets").join(name), b"data").unwrap();
    }
    let before = directory_contents(root);
    let output = cli(root)
        .args([
            "--project=.",
            "--format",
            "json",
            "check",
            "--fix",
            "--dry-run",
            "--max-diagnostics=1",
            "--color=always",
            "-v",
        ])
        .bounded_output();
    let report = payload(&output, false);
    assert!(!output.stderr.is_empty());
    assert_eq!(
        report["would_create"],
        serde_json::json!(["assets/a.bin.meta", "assets/z.bin.meta"])
    );
    assert_eq!(report["suppressed_count"], 1);
    assert_eq!(report["diagnostics"][0]["path"], "assets/a.bin");
    let output = cli(root)
        .args([
            "-q",
            "check",
            "--format=json-lines",
            "--max-diagnostics",
            "1",
        ])
        .bounded_output();
    let records = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["type"], "diagnostic");
    assert_eq!(records[1]["type"], "summary");
    assert_eq!(records[1]["suppressed_count"], 1);
    assert_eq!(records[1]["ok"], false);
    assert_eq!(records[1]["exit_code"], 1);
    let output = cli(root)
        .args(["--json", "check", "--max-diagnostics=0"])
        .bounded_output();
    assert_eq!(output.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["suppressed_count"], 2);
    assert_eq!(before, directory_contents(root));
    fs::write(root.join("nara.toml"), "invalid manifest here").unwrap();
    for format in ["human", "short"] {
        for color in ["never", "auto"] {
            let out = cli(root)
                .env_remove("NO_COLOR")
                .args(["--color", color, "check", "--format", format])
                .bounded_output();
            let err = String::from_utf8(out.stderr).unwrap();
            assert!(!err.contains("\x1b["));
            assert!(err.contains("nara.toml:1:"), "{err}");
            if format == "human" {
                for s in [
                    "-->",
                    "invalid manifest here",
                    "^",
                    "nara explain",
                    "aborting due to",
                ] {
                    assert!(err.contains(s), "{err}");
                }
            } else {
                assert!(err.contains(": error["), "{err}");
            }
        }
    }
}

#[test]
fn catalog_and_session_cli_report_actual_state() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let run = |args: &[&str]| cli(root).arg("--json").args(args).bounded_output();
    assert_eq!(
        payload(&run(&["explain", "nara.assets.missing_sidecar"]), true)["code"],
        "nara.assets.missing_sidecar"
    );
    let unknown = run(&["explain", "nara.assets.missing_sideca"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(
        payload(&unknown, false)["suggestions"]
            .to_string()
            .contains("missing_sidecar")
    );
    assert!(
        run(&["find", "api", "Window", "--limit=1"])
            .status
            .success()
    );
    assert_eq!(run(&["run"]).status.code(), Some(3));
    assert_eq!(
        payload(&run(&["session", "status"]), true)["attached"],
        false
    );
    assert_eq!(
        payload(&run(&["session", "events"]), true)["events"],
        serde_json::json!([])
    );
    assert!(!root.join(".nara").exists());
    use nara_project::workflow::events::*;
    let spool = EventSpool::with_file(
        nara_core::ProjectWorkspaceLayout::new(root).session_events(),
        10,
    )
    .unwrap();
    for channel in [
        EventChannel::Runtime,
        EventChannel::Asset,
        EventChannel::Runtime,
        EventChannel::Runtime,
    ] {
        spool.push(
            channel,
            EventLevel::Info,
            &EventStamp::default(),
            None,
            "entry",
            None,
        );
    }
    let page = payload(
        &run(&[
            "session",
            "events",
            "--channel=runtime",
            "--since=1",
            "--limit=1",
        ]),
        true,
    );
    assert_eq!(page["next_cursor"], 3);
    assert_eq!(page["has_more"], true);
    #[cfg(feature = "delivery")]
    {
        let r = run(&["capture", "--session", "1", "--out", "shot.png"]);
        assert_eq!(r.status.code(), Some(2));
        assert_eq!(payload(&r, false)["failure_kind"], "usage");
    }
}

#[test]
fn wave_102a_requests_parse_before_dispatch_and_preserve_the_envelope() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, "");
    let run = |args: &[&str], expected| {
        let out = cli(root).args(args).arg("--json").bounded_output();
        let report = payload(&out, false);
        assert_eq!(out.status.code(), Some(expected), "{args:?} {report}");
        report
    };
    let r = run(
        &[
            "session",
            "rebuild",
            "--mode",
            "reconstruction",
            "--drive=host-frame",
            "--replay",
            "baseline.json",
            "--target-tick",
            "12",
            "--bin",
            "game",
            "--release",
        ],
        3,
    );
    assert_eq!(r["diagnostics"][0]["code"], "nara.session.disconnected");
    for op in ["mv", "cp", "apply"] {
        let mut args = if op == "apply" {
            vec![
                "asset",
                op,
                "assets/a.png",
                "--overwrite",
                "--dry-run",
                "--editor-ipc-dir",
                "ipc",
                "--settings",
                "()",
                "--target-height=1.5",
            ]
        } else {
            vec![
                "asset",
                op,
                "assets/a.png",
                "assets/b.png",
                "--overwrite",
                "--dry-run",
                "--editor-ipc-dir",
                "ipc",
            ]
        };
        let r = run(&args, 3);
        assert_eq!(r["action"], op);
        assert_eq!(r["overwrite"], true);
        assert_eq!(r["editor_ipc"], "ipc");
        assert_eq!(r["diagnostics"][0]["code"], "nara.editor.lease_failed");
        if op == "apply" {
            assert_eq!(r["settings"], "()");
            assert_eq!(r["target_height"], 1.5);
        }
        args.clear();
    }
    let r = run(&["codegen", "--check", "--editor-ipc-dir", "ipc"], 1);
    assert_eq!(r["check"], true);
    assert_eq!(r["editor_ipc"], "ipc");
    assert_eq!(r["diagnostics"][0]["code"], "nara.codegen.out_of_date");

    let r = run(&["codegen", "--editor-ipc-dir", "ipc"], 3);
    assert_eq!(r["check"], false);
    assert_eq!(r["editor_ipc"], "ipc");
    assert_eq!(r["diagnostics"][0]["code"], "nara.codegen.failed");
    for args in [
        &[
            "replay",
            "run",
            "--log",
            "x",
            "--mode",
            "regression",
            "--drive",
            "per-tick",
            "--continue-ticks",
            "1",
        ][..],
        &[
            "replay",
            "run",
            "--log=x",
            "--mode=reconstruction",
            "--drive=batch",
        ],
    ] {
        let r = run(args, 3);
        assert_eq!(r["diagnostics"][0]["code"], "nara.replay.untrusted_project");
    }
    for args in [
        &["asset", "apply", "a", "--target-height", "NaN"][..],
        &["asset", "apply", "assets/a.png", "assets/b.png"],
        &["session", "rebuild", "--mode", "unsafe"],
        &["replay", "run", "--log=x", "--drive", "unknown"],
        &["replay", "run", "--log=x", "--continue-ticks=0"],
    ] {
        run(args, 2);
    }
}

#[test]
fn resumable_log_is_relative_to_cwd_and_io_is_a_tool_error() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("game")).unwrap();
    project(&root.join("game"), "");
    let run = || {
        cli(root)
            .args([
                "replay",
                "run",
                "-p",
                "game",
                "--trusted",
                "--log",
                "log.json",
                "--drive",
                "batch",
                "--json",
            ])
            .bounded_output()
    };
    let missing = run();
    assert_eq!(
        payload(&missing, false)["diagnostics"][0]["code"],
        "nara.replay.log_read"
    );
    assert_eq!(missing.status.code(), Some(3));
    fs::write(root.join("log.json"), "invalid").unwrap();
    let malformed = run();
    assert_eq!(
        payload(&malformed, false)["diagnostics"][0]["code"],
        "nara.replay.invalid_log"
    );
    assert_eq!(malformed.status.code(), Some(1));
}

#[test]
fn rejected_globals_and_ambiguous_find_never_write() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for dir in ["A", "B"] {
        let path = root.join(dir);
        fs::create_dir(&path).unwrap();
        project(&path, "");
        fs::create_dir_all(path.join(".nara/derived/import-cache")).unwrap();
        fs::write(path.join(".nara/derived/import-cache/marker"), "keep").unwrap();
    }
    project(root, "");
    fs::write(
        root.join("assets/new.png"),
        include_bytes!("../../fixtures/power-cell.png"),
    )
    .unwrap();
    let before = directory_contents(root);
    for command in [
        "-p A clean -p B --all --json",
        "--project=A clean --project B --all --json",
        "-pA asset mv assets/new.png assets/moved.png -pB --json",
        "-q check --quiet --json",
        "--verbose check -v --json",
        "--deny-warnings check --deny-warnings --json",
        "--color=auto check --color=never --json",
        "-qpA clean --project=B --all --json",
        "--format=json check --format=human --scope scenes --fix",
        "--trusted check --trusted --json",
        "--json find --json",
        "find typo keyword --json",
        "capture scene -o x.png --camera-2d --json",
        "capture scene -o x.png --camera-3d --format=json-lines",
    ] {
        let out = cli(root).args(command.split_whitespace()).bounded_output();
        assert_eq!(out.status.code(), Some(2), "{command}");
        let last = std::str::from_utf8(&out.stdout)
            .unwrap()
            .lines()
            .last()
            .unwrap();
        assert_eq!(serde_json::from_str::<Value>(last).unwrap()["exit_code"], 2);
    }
    assert_eq!(directory_contents(root), before);
}
