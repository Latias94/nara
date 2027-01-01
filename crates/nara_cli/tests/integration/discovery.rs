use serde_json::Value;
use std::process::Command;

#[test]
fn usage_is_machine_readable_before_the_game_argument_separator() {
    for args in [
        "check --bogus --json",
        "--json check --format human",
        "check --format json --scope invalid",
        "-q check -v --json",
        "--format=json asset apply hero.png",
        "check --dry-run --json",
        "--json replay run",
        "--format json-lines check --bad",
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_nara"))
            .args(args.split_whitespace())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args} {out:?}");
        assert!(out.stderr.is_empty(), "{args} {out:?}");
        let summary: Value =
            serde_json::from_str(String::from_utf8_lossy(&out.stdout).lines().last().unwrap())
                .unwrap();
        assert_eq!(summary["exit_code"], 2);
        assert_eq!(summary["failure_kind"], "usage");
    }
    for args in ["check --format human --bad", "run --bad -- --json"] {
        let out = Command::new(env!("CARGO_BIN_EXE_nara"))
            .args(args.split_whitespace())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn mutations_keep_root_data_and_report_recovery_state() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir(root.join("assets")).unwrap();
    std::fs::write(
        root.join("nara.toml"),
        "[project]\nname='Example'\nversion='0.1.0'\n",
    )
    .unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='example'\nversion='0.1.0'\n",
    )
    .unwrap();
    for args in [
        "clean --dry-run",
        "asset cp assets/a.png assets/b.png --dry-run",
        "codegen --check",
        "session pause",
        "check --fix --dry-run",
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_nara"))
            .current_dir(root)
            .args(args.split_whitespace())
            .arg("--json")
            .output()
            .unwrap();
        let data: Value = serde_json::from_slice(&out.stdout).unwrap();
        for key in [
            "outcome",
            "applied",
            "outcome_unknown",
            "needs_recovery",
            "retry_safe",
            "transaction_id",
            "next_command",
        ] {
            assert!(data["receipt"].get(key).is_some(), "{args} {data}");
        }
        if args == "clean --dry-run" {
            assert_eq!(data["dry_run"], true);
            assert_eq!(data["receipt"]["applied"], false);
        }
    }
}

#[test]
fn shell_completions_only_expose_public_commands() {
    for shell in ["bash", "fish", "zsh", "powershell"] {
        let out = Command::new(env!("CARGO_BIN_EXE_nara"))
            .args(["completions", shell])
            .output()
            .unwrap();
        assert!(out.status.success(), "{shell} {out:?}");
        let script = String::from_utf8(out.stdout).unwrap();
        assert!(script.contains("check"), "{shell}");
        assert!(!script.contains("__probe-worker"), "{shell}");
    }
}

#[test]
fn explicit_project_overrides_the_environment_on_either_side_of_a_subcommand() {
    let tmp = tempfile::tempdir().unwrap();
    for name in ["env-game", "flag-game"] {
        let root = tmp.path().join(name);
        std::fs::create_dir_all(root.join("assets")).unwrap();
        std::fs::write(
            root.join("nara.toml"),
            "[project]\nname='Example'\nversion='0.1.0'\n",
        )
        .unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='example'\nversion='0.1.0'\n",
        )
        .unwrap();
    }
    for (args, expected) in [
        ("clean", "env-game"),
        ("-p flag-game clean", "flag-game"),
        ("clean --project flag-game", "flag-game"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_nara"))
            .current_dir(tmp.path())
            .env("NARA_PROJECT_ROOT", "env-game")
            .args(args.split_whitespace())
            .args(["--dry-run", "--json"])
            .output()
            .unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(output.status.success(), "{args} {report}");
        assert_eq!(
            std::path::Path::new(report["project"].as_str().unwrap()),
            crate::canonical_cwd(tmp.path()).join(expected)
        );
    }
}
