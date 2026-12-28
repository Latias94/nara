#![cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::process::Command;

#[test]
fn session_verbs_validate_json_before_attaching() {
    let tmp = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_nara"))
            .current_dir(tmp.path())
            .args(["session"])
            .args(args)
            .arg("--json")
            .output()
            .unwrap()
    };
    // Foreground supervisors have no background op registry, even when attached.
    for args in [&["cancel"][..], &["cancel", "--op", "job-1"]] {
        let result = run(args);
        assert!(!result.status.success());
        let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        let diagnostic = &report["diagnostics"][0];
        assert_eq!(diagnostic["code"], "nara.session.unsupported");
        assert!(
            diagnostic["message"]
                .as_str()
                .unwrap()
                .contains("originating MCP session")
        );
    }
    for args in [
        &[
            "observe",
            "--view",
            "sightline",
            "--filter",
            r#"{"sightline":{"target_entity":"hero"}}"#,
        ][..],
        &[
            "run",
            "--op",
            "step_until",
            "--ticks",
            "4",
            "--payload",
            r#"{"condition":{"kind":"fixed_tick","target":4}}"#,
        ],
        &[
            "run",
            "--op",
            "action",
            "--payload",
            r#"{"action_id":"test"}"#,
        ],
        &[
            "patch",
            "--op",
            "lookup_op",
            "--payload",
            r#"{"key":{"session_epoch":1,"caller_id":1,"op_id":2}}"#,
        ],
        &[
            "sync",
            "--stage",
            "applied",
            "--path",
            "a",
            "--path",
            "b",
            "--timeout-ms",
            "25",
        ],
        &["checkpoint", "--op", "rollback", "--checkpoint-id", "9"],
    ] {
        let result = run(args);
        assert!(
            String::from_utf8_lossy(&result.stdout).contains("nara.session.disconnected"),
            "{args:?} {result:?}"
        );
    }
    for args in [
        &["observe", "--filter", "{}"][..],
        &["observe", "--view", "invalid"],
        &["run", "--op", "step_until", "--ticks", "2"],
        &["patch", "--patch", "{}"],
        &["sync", "--stage", "done"],
        &["checkpoint", "--op", "rollback"],
        &["checkpoint", "--op", "replay"],
    ] {
        assert_eq!(run(args).status.code(), Some(2), "{args:?}");
    }
}
