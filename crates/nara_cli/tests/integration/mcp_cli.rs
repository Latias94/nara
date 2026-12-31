use std::{
    fs,
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
    thread,
};

use serde_json::{Value, json};

fn project(root: &Path) {
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname = 'MCP fixture'\nversion = '1.0.0'\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'mcp-fixture'\nversion = '1.0.0'\n",
    )
    .unwrap();
}

fn request(id: u32, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn call(id: u32, name: &str, args: Value) -> Value {
    request(id, "tools/call", json!({ "name": name, "arguments": args }))
}

fn initialize() -> Value {
    request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": { "name": "fixture", "version": "1" },
        }),
    )
}

fn initialized() -> Value {
    json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
}

fn run(project: &Path, flags: &[&str], requests: &[Value]) -> Vec<Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(project)
        .args(["mcp", "serve"])
        .args(flags)
        .env("CARGO", project.join("unexpected-cargo"))
        .env("NARA_EDITOR_IPC_DIR", project.join("unexpected-discovery"))
        .env("NARA_SHARED_CACHE_MODE", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let output = thread::scope(|scope| {
        let feed = scope.spawn(move || {
            for request in requests {
                writeln!(input, "{request}").unwrap();
            }
        });
        let output = child.wait_with_output().unwrap();
        feed.join().unwrap();
        output
    });
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    stdout
        .lines()
        .map(|line| {
            assert!(
                line.len() < 262_144,
                "response occupied {} bytes",
                line.len() + 1
            );
            let reply: Value = serde_json::from_str(line).unwrap();
            assert_eq!(reply["jsonrpc"], "2.0");
            assert!(
                reply.pointer("/result/structuredContent").is_none(),
                "single-copy MCP payload must omit structuredContent: {reply}"
            );
            if let Some(text) = reply
                .pointer("/result/content/0/text")
                .and_then(Value::as_str)
            {
                let parsed: Value = serde_json::from_str(text).unwrap();
                assert_eq!(reply["result"]["isError"], !parsed["ok"].as_bool().unwrap());
            }
            reply
        })
        .collect()
}

fn payload(reply: &Value) -> Value {
    assert!(
        reply.pointer("/result/structuredContent").is_none(),
        "single-copy MCP payload must omit structuredContent: {reply}"
    );
    let content = reply
        .pointer("/result/content")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("{reply}"));
    assert_eq!(content.len(), 1, "{reply}");
    assert_eq!(content[0]["type"], "text", "{reply}");
    let text = content[0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{reply}"));
    serde_json::from_str(text).unwrap_or_else(|error| panic!("{error}: {text}"))
}

#[cfg(feature = "delivery")]
#[test]
fn trusted_bake_dry_run_uses_the_configured_scene_path_without_writing_assets() {
    const SCENE: &str = "0193a100-1111-7000-8000-000000000001";
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    let manifest = root.join("nara.toml");
    let config = fs::read_to_string(&manifest).unwrap();
    fs::write(
        manifest,
        format!("{config}\n[delivery]\nscenes = ['entry.scene.ron']\n"),
    )
    .unwrap();
    fs::write(
        root.join("assets/entry.scene.ron"),
        format!(r#"Scene(version: 1, id: "{SCENE}", entities: [])"#),
    )
    .unwrap();
    fs::write(
        root.join("assets/entry.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SCENE}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();
    let replies = run(
        root,
        &["--trusted"],
        &[
            initialize(),
            initialized(),
            call(
                2,
                "nara_asset",
                json!({"op": "bake_lighting", "options": {"dry_run": true, "samples": 0}}),
            ),
            call(
                3,
                "nara_asset",
                json!({"op": "bake_lighting", "options": {"dry_run": true, "samples": 1}}),
            ),
        ],
    );
    assert_eq!(payload(&replies[1])["ok"], false);
    let report = payload(&replies[2]);
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["scenes"][0]["asset_id"], SCENE);
    assert!(!root.join("assets/baked-lighting").exists());
}

#[test]
fn lifecycle_advertises_tools_and_enforces_stdio_trust() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    fs::write(root.join("assets/uncataloged.bin"), b"fixture").unwrap();

    let mut calls = vec![
        request(0, "tools/list", json!({})),
        initialize(),
        initialized(),
        request(2, "tools/list", json!({})),
        request(3, "ping", json!({})),
        call(4, "nara_inspect", json!({"kind": "project"})),
        call(5, "nara_verify", json!({"suite": "check"})),
        call(6, "nara_verify", json!({"suite": "static"})),
        call(7, "nara_verify", json!({"suite": "gameplay"})),
        json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "nara_asset", "arguments": { "op": "cook" } } }),
    ];
    for (id, (name, args)) in (8..).zip([
        ("nara_capture", json!({"mode": "offline", "trusted": true})),
        ("nara_asset", json!({"op": "cook", "trusted": true})),
        (
            "nara_edit",
            json!({"op": "submit_proposal", "trusted": true, "editor_ipc": true}),
        ),
        (
            "nara_read",
            json!({"proposal_id": "p1", "trusted": true, "editor_ipc": true}),
        ),
        (
            "nara_observe",
            json!({"expected_editor_boot_epoch": 1, "trusted": true, "editor_ipc": true}),
        ),
        (
            "nara_asset",
            json!({"op": "schema_refresh", "trusted": true}),
        ),
        (
            "nara_verify",
            json!({"suite": "check", "fix_sidecars": true}),
        ),
        (
            "nara_verify",
            json!({"suite": "static", "trace_out": "write.json"}),
        ),
        ("nara_checkpoint", json!({"op": "replay"})),
    ]) {
        calls.push(call(id, name, args));
    }
    calls.push(call(17, "nara_check", json!({})));
    calls.push(call(18, "nara_inspect_project", json!({})));

    let replies = run(root, &[], &calls);
    assert_eq!(replies.len(), 19);
    assert_eq!(replies[0]["error"]["code"], -32002);
    assert_eq!(replies[1]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(replies[1]["result"]["capabilities"], json!({ "tools": {} }));
    let tools_wire = serde_json::to_string(&replies[2]).unwrap();
    assert!(
        tools_wire.len() <= 16 * 1024 - 4096,
        "tools/list wire payload must stay within 12 KiB, got {} bytes",
        tools_wire.len()
    );
    let tools = replies[2]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 14);
    assert!(
        tools
            .iter()
            .all(|tool| tool["inputSchema"]["type"] == "object")
    );
    for name in [
        "nara_find",
        "nara_inspect",
        "nara_observe",
        "nara_events",
        "nara_read",
    ] {
        assert!(
            tools
                .iter()
                .any(|tool| tool["name"] == name && tool["annotations"]["readOnlyHint"] == true),
            "expected readOnlyHint on {name}"
        );
    }
    assert_eq!(
        tools
            .iter()
            .filter(|tool| tool["_meta"]["nara.dev/enabled"] == true)
            .count(),
        10
    );
    assert_eq!(replies[3]["result"], json!({}));
    for reply in &replies[4..7] {
        let report = payload(reply);
        assert_eq!(report["ok"], false, "{report}");
        assert!(
            report["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|note| note["code"] == "nara.assets.missing_sidecar"),
            "{report}"
        );
    }
    assert_eq!(payload(&replies[6])["exit_code"], 1);
    for reply in &replies[7..17] {
        let report = payload(reply);
        assert_eq!(
            report["diagnostics"][0]["code"], "nara.mcp.trust_required",
            "{report}"
        );
    }
    assert_eq!(replies[17]["error"]["code"], -32602);
    assert_eq!(replies[18]["error"]["code"], -32602);
    assert!(!root.join("assets/uncataloged.bin.meta").exists());
    assert!(!root.join(".nara").exists());
    assert!(!root.join("unexpected-discovery").exists());
    assert!(!root.join("write.json").exists());
    assert_eq!(fs::read_dir(root.join("assets")).unwrap().count(), 1);

    let replies = run(
        root,
        &["--trusted"],
        &[
            initialize(),
            initialized(),
            call(2, "nara_edit", json!({"op": "submit_proposal"})),
            call(3, "nara_observe", json!({"expected_editor_boot_epoch": 1})),
            call(4, "nara_verify", json!({"suite": "static"})),
        ],
    );
    assert_eq!(
        payload(&replies[1])["diagnostics"][0]["code"],
        "nara.mcp.editor_ipc_disabled"
    );
    assert_eq!(
        payload(&replies[2])["diagnostics"][0]["code"],
        "nara.mcp.editor_ipc_disabled"
    );
    let verify = payload(&replies[3]);
    assert!(verify["badges"].is_object());
    assert_eq!(verify["exit_code"], 1);
}

#[test]
fn trusted_check_fixes_assets_despite_other_authoring_issues() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    fs::write(root.join("assets/ordinary.bin"), b"fixture").unwrap();
    fs::write(root.join("assets/ambiguous.csv"), b"id,text\na,hello\n").unwrap();
    let replies = run(
        root,
        &["--trusted"],
        &[
            initialize(),
            initialized(),
            call(
                2,
                "nara_verify",
                json!({"suite": "check", "fix_sidecars": true}),
            ),
        ],
    );
    let report = payload(&replies[1]);
    assert_eq!(report["ok"], false);
    let hint = report["diagnostics"].to_string();
    assert!(
        hint.contains("nara.csv-table") && hint.contains("nara.csv-loc"),
        "{hint}"
    );
    assert!(root.join("assets/ordinary.bin.meta").is_file());
    assert!(!root.join("assets/ambiguous.csv.meta").exists());
}

#[test]
fn json_rpc_accepts_only_structured_explicit_params() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    let mut requests = vec![
        initialize(),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized", "params": null }),
        request(2, "tools/list", json!({})),
        initialized(),
        json!({ "jsonrpc": "2.0", "method": "ping", "params": [] }),
        json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }),
        request(4, "ping", json!([])),
        request(5, "tools/list", json!({})),
    ];
    for (id, invalid) in (6..).zip([Value::Null, json!("text"), json!(7), json!(true)]) {
        requests.push(request(id, "ping", invalid.clone()));
        requests.push(request(id + 4, "tools/list", invalid));
    }
    let replies = run(root, &[], &requests);
    assert_eq!(replies.len(), 14);
    assert_eq!(replies[1]["id"], Value::Null);
    assert_eq!(replies[1]["error"]["code"], -32602);
    assert_eq!(replies[2]["error"]["code"], -32002);
    assert_eq!(replies[3]["result"], json!({}));
    assert_eq!(replies[4]["result"], json!({}));
    assert!(replies[5]["result"]["tools"].is_array());
    for (reply, request) in replies[6..].iter().zip(&requests[8..]) {
        assert_eq!(reply["id"], request["id"]);
        assert_eq!(reply["error"]["code"], -32602);
    }
}

#[test]
fn large_results_are_bounded_and_keep_error_status() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    for index in 0..1_500 {
        fs::write(
            root.join(format!(
                "assets/unknown-with-long-source-name-{index:03}.bin"
            )),
            b"fixture",
        )
        .unwrap();
    }
    let replies = run(
        root,
        &[],
        &[
            initialize(),
            initialized(),
            call(2, "nara_verify", json!({"suite": "check"})),
            request(3, "ping", json!({})),
        ],
    );
    // Ping has a dedicated control queue and may overtake the verification report.
    assert_eq!(replies.len(), 3);
    let verify = replies.iter().find(|reply| reply["id"] == 2).unwrap();
    let ping = replies.iter().find(|reply| reply["id"] == 3).unwrap();
    assert_eq!(ping["result"], json!({}));
    let wire_bytes = serde_json::to_string(verify).unwrap().len();
    assert!(
        wire_bytes <= 4096,
        "summary response exceeded 4 KiB cap: {wire_bytes}"
    );
    let report = payload(verify);
    assert_eq!(report["truncated"], true, "{report}");
    assert_eq!(report["ok"], false, "{report}");
    assert!(report["total_bytes"].as_u64().unwrap() > 262_144);
    assert!(report["report_id"].is_string());
    assert!(report["revision"].is_string());
    assert!(report["hint"].as_str().unwrap().contains("nara_read"));
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.assets.missing_sidecar"
    );
}

#[test]
fn diagnostic_failures_leave_the_tool_available_in_the_same_session() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    let asset_id = "00000000-0000-4000-8000-000000000141";
    fs::write(root.join("assets/data.bin"), b"fixture").unwrap();
    fs::write(
        root.join("assets/data.bin.meta"),
        format!(r#"(id: "{asset_id}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    let inspect = |id, asset| {
        call(
            id,
            "nara_inspect",
            json!({"kind": "asset", "target": asset}),
        )
    };
    let replies = run(
        root,
        &[],
        &[
            initialize(),
            initialized(),
            inspect(2, "missing.bin"),
            inspect(3, "missing.bin"),
            inspect(4, "missing.bin"),
            inspect(5, "missing.bin"),
            inspect(6, "data.bin"),
            inspect(7, asset_id),
            call(
                8,
                "nara_inspect",
                json!({"kind": "schema", "prefix": "nara.Transform"}),
            ),
        ],
    );
    for response in &replies[1..5] {
        let report = payload(response);
        assert_eq!(report["ok"], false);
        assert!(
            report["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains("missing.bin")
        );
    }
    for response in &replies[5..7] {
        let report = payload(response);
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["asset_id"], asset_id);
    }
    let fields = payload(&replies[7]);
    assert_eq!(fields["ok"], true, "{fields}");
    let components = fields["components"].as_array().unwrap();
    assert!(components.contains(&json!("nara.Transform")));
    assert!(
        components
            .iter()
            .all(|id| id.as_str().unwrap().starts_with("nara.Transform"))
    );
}

#[test]
fn budget_suite_uses_the_verifiers_snapshot_contract() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    fs::write(
        root.join("sample.json"),
        r#"{"schema_version":1,"entity_count":10}"#,
    )
    .unwrap();
    let budget = |id, maximum| {
        call(
            id,
            "nara_verify",
            json!({"suite": "budget", "budget_report": "sample.json", "budget_limits": {"max_entities": maximum}}),
        )
    };
    let replies = run(
        root,
        &["--trusted"],
        &[
            initialize(),
            initialized(),
            budget(2, 3),
            budget(3, 3),
            budget(4, 3),
            budget(5, 10),
        ],
    );
    assert_eq!(
        payload(&replies[1])["diagnostics"][0]["code"],
        "nara.verify.budget_exceeded"
    );
    let passed = payload(&replies[4]);
    assert_eq!(passed["ok"], true);
    assert_eq!(passed["budget"]["checks"][0]["observed"], 10);
}

#[test]
fn scene_digest_query_and_schema_share_headless_workflows() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    let scene = "level.scene.ron";
    let document = "00000000-0000-4000-8000-000000000101";
    let entity = "00000000-0000-4000-8000-000000000102";
    fs::write(
        root.join("assets").join(scene),
        format!(
            r#"
        Scene(version: 1, id: "{document}", entities: [
            (id: "{entity}", name: "Camera", components: {{
                "nara.Transform": (), "nara.Camera": (),
            }}),
        ])"#
        ),
    )
    .unwrap();
    fs::write(
        root.join("assets").join(format!("{scene}.meta")),
        format!(
            r#"
        AssetMeta(id: "{document}", importer: "nara.scene", settings: ())"#
        ),
    )
    .unwrap();
    let replies = run(
        root,
        &[],
        &[
            initialize(),
            initialized(),
            call(
                2,
                "nara_inspect",
                json!({ "kind": "scene", "scene": scene }),
            ),
            call(
                3,
                "nara_inspect",
                json!({ "kind": "scene", "scene": scene, "spatial_digest": true }),
            ),
            call(
                4,
                "nara_inspect",
                json!({ "kind": "space", "scene": scene, "query": {
                    "kind": "raycast_2d", "origin": [1, 2], "direction": [0, -1], "max_distance": 10,
                } }),
            ),
            call(
                5,
                "nara_inspect",
                json!({ "kind": "schema", "target": "nara.Transform" }),
            ),
        ],
    );
    let scene = payload(&replies[1]);
    let digest = payload(&replies[2]);
    let query = payload(&replies[3]);
    let schema = payload(&replies[4]);
    for report in [&scene, &digest, &query, &schema] {
        assert_eq!(report["ok"], true, "{report}");
    }
    assert_eq!(scene["entities"][0]["id"], entity);
    assert_eq!(digest["coord_system"], "right_handed_xy");
    assert_eq!(digest["unit_scale_meters"], 1.0);
    assert_eq!(digest["scene_rev"], query["scene_rev"]);
    assert_eq!(query["result"]["kind"], "unknown");
    assert!(
        schema["example_ron"]
            .as_str()
            .unwrap()
            .contains("nara.Transform")
    );
    assert!(!root.join(".nara").exists());
}

#[test]
fn mcp_asset_probe_runs_isolated_nara_worker_subprocess_and_serves_contracts() {
    let outer = tempfile::tempdir().unwrap();
    let root = outer.path().join("project");
    fs::create_dir(&root).unwrap();
    project(&root);

    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    png.extend_from_slice(&32u32.to_be_bytes());
    png.extend_from_slice(&16u32.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    fs::write(root.join("assets/ok.png"), &png).unwrap();
    fs::write(outer.path().join("outside.png"), &png).unwrap();
    png[16..20].copy_from_slice(&100_000u32.to_be_bytes());
    fs::write(root.join("assets/bomb.png"), &png).unwrap();

    let replies = run(
        &root,
        &[],
        &[
            initialize(),
            initialized(),
            call(
                2,
                "nara_find",
                json!({"topic": "explain", "query": "nara.probe.resource_limit"}),
            ),
            call(3, "nara_asset", json!({"op": "probe", "path": "ok.png"})),
            call(4, "nara_asset", json!({"op": "probe", "path": "bomb.png"})),
            call(
                5,
                "nara_asset",
                json!({"op": "probe", "path": "../outside.png"}),
            ),
        ],
    );
    let explained = payload(&replies[1]);
    assert_eq!(explained["ok"], true, "{explained}");
    assert_eq!(explained["code"], "nara.probe.resource_limit");

    let ok_probe = payload(&replies[2]);
    assert_eq!(ok_probe["ok"], true, "{ok_probe}");
    assert_eq!(ok_probe["status"], "ok");
    assert_eq!(ok_probe["image"]["width"], 32);
    assert_eq!(ok_probe["image"]["height"], 16);

    let bomb_probe = payload(&replies[3]);
    assert_eq!(bomb_probe["ok"], false, "{bomb_probe}");
    assert_eq!(bomb_probe["status"], "resource_limit");

    let escape_probe = payload(&replies[4]);
    assert_eq!(escape_probe["ok"], false, "{escape_probe}");
    assert_eq!(
        escape_probe["diagnostics"][0]["code"],
        "nara.probe.path_outside_root"
    );
    assert!(!root.join(".nara").exists());
}

#[test]
fn json_rpc_recovers_from_invalid_and_oversized_messages() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let mut child = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(root)
        .args(["mcp", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let output = thread::scope(|scope| {
        let feed = scope.spawn(move || {
            input.write_all(b"{malformed}\n[]\n").unwrap();
            input.write_all(&vec![b' '; 4 * 1024 * 1024 + 1]).unwrap();
            input.write_all(b"\n").unwrap();
            writeln!(input, "{}\r", initialize()).unwrap();
            writeln!(input, "{}\r", initialized()).unwrap();
            writeln!(input, "{}", request(2, "ping", json!({}))).unwrap();
        });
        let output = child.wait_with_output().unwrap();
        feed.join().unwrap();
        output
    });
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let replies = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(replies.len(), 5);
    assert_eq!(replies[0]["error"]["code"], -32700);
    assert_eq!(replies[1]["error"]["code"], -32600);
    assert_eq!(replies[2]["error"]["message"], "Request too large");
    assert_eq!(replies[3]["id"], 1);
    assert_eq!(replies[4]["id"], 2);
}

#[cfg(feature = "delivery")]
#[test]
fn cli_and_mcp_dispatch_ui_preview_and_validate_the_request() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root);
    fs::write(
        root.join("hud.fret"),
        "@fret(1)\nexport component Hud() { frame() }",
    )
    .unwrap();
    let helper = super::cli_json::shot_probe(root);
    let capture = |flags: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_nara"))
            .current_dir(root)
            .args(["capture", "ui", "hud.fret", "--json"])
            .args(flags)
            .output()
            .unwrap()
    };
    let output = capture(&[
        "--out", "cli.png", "--width", "8", "--height", "8", "--scale", "2", "--helper", &helper,
    ]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success(), "{report}");
    assert_eq!(report["domain"], "ui_preview");
    assert_eq!(report["ui_preview"]["physical_width"], 16);
    let warning = &report["diagnostics"][0];
    assert_eq!(warning["line"], 2);
    assert_eq!(warning["suggestion"], "use intrinsic height");
    let denied = capture(&[
        "--out",
        "strict.png",
        "--width",
        "8",
        "--height",
        "8",
        "--scale",
        "2",
        "--helper",
        &helper,
        "--deny-warnings",
    ]);
    assert_eq!(denied.status.code(), Some(1));
    assert!(root.join("cli.png").is_file());
    assert_eq!(capture(&[]).status.code(), Some(2));
    assert_eq!(
        capture(&["--offline", "--out", "invalid.png"])
            .status
            .code(),
        Some(2)
    );
    let args = json!({"mode":"ui_preview", "fret_file":"hud.fret", "out":"mcp.png", "width":8, "height":8, "scale":2, "helper":helper});
    let mut calls = vec![
        initialize(),
        initialized(),
        call(2, "nara_capture", args.clone()),
    ];
    for (id, field, value) in [
        (3, "scale", json!(5)),
        (4, "timeout_secs", json!(0)),
        (5, "scene", json!("unexpected")),
        (6, "helper", json!("missing")),
    ] {
        let mut invalid = args.clone();
        invalid[field] = value;
        calls.push(call(id, "nara_capture", invalid));
    }
    calls.push(call(
        7,
        "nara_capture",
        json!({"mode":"ui_preview","out":"x.png"}),
    ));
    let replies = run(root, &["--trusted"], &calls);
    let response = |id: u32| payload(replies.iter().find(|r| r["id"] == id).unwrap());
    let preview = response(2);
    assert_eq!(preview["ok"], true, "{preview}");
    let e = &preview["ui_preview"];
    assert!(Path::new(e["out"].as_str().unwrap()).ends_with("mcp.png"));
    assert!(root.join("mcp.png").is_file());
    assert_eq!(e["inspect"]["total_nodes"], 42);
    assert_eq!(e["inspect"]["overlap_count"], 173);
    assert_eq!(&preview["diagnostics"][0], warning);
    assert!(e["inspect"].get("nodes").is_none());
    for id in [3, 4, 5, 7] {
        let error = response(id);
        assert_eq!(
            error["diagnostics"][0]["code"], "nara.mcp.invalid_arguments",
            "{error}"
        );
    }
    assert_eq!(
        response(6)["diagnostics"][0]["code"],
        "nara.shot.helper_missing"
    );
}

#[cfg(feature = "delivery")]
#[test]
fn ui_preview_shares_one_deadline_across_both_helper_invocations() {
    use super::process::Process;
    use std::{io::Read, net::TcpListener, time::Duration};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root);
    fs::write(
        root.join("hud.fret"),
        "@fret(1)\nexport component Hud() { frame() }",
    )
    .unwrap();
    let helper = super::cli_json::shot_probe(root);
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    fs::write(
        root.join("tools/handshake"),
        listener.local_addr().unwrap().to_string(),
    )
    .unwrap();
    let process = Process::spawn(
        Command::new(env!("CARGO_BIN_EXE_nara"))
            .current_dir(root)
            .args([
                "capture",
                "ui",
                "hud.fret",
                "--json",
                "--out",
                "late.png",
                "--width",
                "8",
                "--height",
                "8",
                "--scale",
                "2",
                "--helper",
                &helper,
                "--timeout",
                "2s",
            ]),
    );
    // Hold each invocation for less than its own timeout. Only the shared deadline
    // can expire before the second release. EOF signals helper termination.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(2) {
            if tx.send(stream).is_err() {
                break;
            }
        }
    });
    for stage in [1, 0] {
        let mut stream = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(1250)))
            .unwrap();
        let mut flag = [0];
        stream.read_exact(&mut flag).unwrap();
        assert_eq!(flag[0], stage);
        match stream.read(&mut flag) {
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                stream.write_all(&[1]).unwrap()
            }
            Ok(0) if stage == 0 => {}
            Err(e)
                if stage == 0
                    && matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                    ) => {}
            other => panic!("unexpected handshake result {other:?}"),
        }
    }
    let late = process.finish(Duration::from_secs(5));
    assert_eq!(late.status.code(), Some(3));
    let reply: Value = serde_json::from_slice(&late.stdout).unwrap();
    assert_eq!(reply["diagnostics"][0]["code"], "nara.shot.helper_timeout");
    assert!(!root.join("late.png").exists());
}

#[cfg(feature = "delivery")]
#[test]
fn trusted_asset_operations_share_the_cli_workflows() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root);
    fs::write(
        root.join("assets/a.png"),
        nara_asset::image::encode_rgba8_png(2, 2, &[255; 16]).unwrap(),
    )
    .unwrap();
    fs::write(root.join("assets/a.png.meta"),r#"AssetMeta(id: "0193f100-2222-7000-8000-000000000042", importer: "nara.image", settings: (color_space: Srgb))"#).unwrap();
    let replies = run(
        root,
        &["--trusted"],
        &[
            initialize(),
            initialized(),
            call(
                2,
                "nara_asset",
                json!({"op":"apply","path":"assets/a.png","options":{"settings":"(color_space: Linear)","overwrite":true}}),
            ),
        ],
    );
    let applied = payload(&replies[1]);
    assert_eq!(applied["receipt"]["applied"], true, "{applied}");
    assert!(
        fs::read_to_string(root.join("assets/a.png.meta"))
            .unwrap()
            .contains("Linear")
    );
    let replies = run(
        root,
        &["--trusted"],
        &[
            initialize(),
            initialized(),
            call(
                2,
                "nara_asset",
                json!({"op":"sprite_slice","path":"assets/a.png","options":{"cols":2,"rows":1,"out":"assets/a.flipbook.ron"}}),
            ),
        ],
    );
    let sliced = payload(&replies[1]);
    assert_eq!(sliced["receipt"]["applied"], true, "{sliced}");
    assert!(root.join("assets/a.flipbook.ron").is_file());
}
