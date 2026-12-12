#![cfg(all(
    feature = "replay",
    any(target_os = "linux", target_os = "macos", windows)
))]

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
            if let Some(result) = reply.pointer("/result/structuredContent") {
                let text = reply["result"]["content"][0]["text"].as_str().unwrap();
                if result.to_string().len() <= 64 * 1024 {
                    assert_eq!(&serde_json::from_str::<Value>(text).unwrap(), result);
                }
                assert_eq!(reply["result"]["isError"], !result["ok"].as_bool().unwrap());
            }
            reply
        })
        .collect()
}

fn structured(reply: &Value) -> &Value {
    reply
        .pointer("/result/structuredContent")
        .unwrap_or_else(|| panic!("{reply}"))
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
                "nara_bake_lighting",
                json!({"dry_run": true, "samples": 0}),
            ),
            call(
                3,
                "nara_bake_lighting",
                json!({"dry_run": true, "samples": 1}),
            ),
        ],
    );
    assert_eq!(structured(&replies[1])["ok"], false);
    let report = structured(&replies[2]);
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
        call(4, "nara_inspect_project", json!({})),
        call(5, "nara_check", json!({})),
        call(6, "nara_verify", json!({ "suite": "static" })),
        call(7, "nara_verify", json!({ "suite": "gameplay" })),
        json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "nara_cook" } }),
    ];
    for (id, name) in (8..).zip([
        "nara_shot",
        "nara_cook",
        "nara_editor_submit_proposal",
        "nara_editor_proposal_status",
        "nara_editor_live_snapshot",
        "nara_schema_refresh",
    ]) {
        calls.push(call(
            id,
            name,
            json!({ "trusted": true, "editor_ipc": true }),
        ));
    }
    calls.push(call(14, "nara_check", json!({"fix_sidecars":true})));
    calls.push(call(
        15,
        "nara_verify",
        json!({"suite":"static", "trace_out":"write.json"}),
    ));
    let replies = run(root, &[], &calls);
    assert_eq!(replies.len(), 16);
    assert_eq!(replies[0]["error"]["code"], -32002);
    assert_eq!(replies[1]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(replies[1]["result"]["capabilities"], json!({ "tools": {} }));
    let tools = replies[2]["result"]["tools"].as_array().unwrap();
    assert_eq!(
        tools.len(),
        if cfg!(feature = "delivery") { 15 } else { 12 }
    );
    assert!(
        tools
            .iter()
            .all(|tool| tool["inputSchema"]["type"] == "object")
    );
    for name in [
        "nara_inspect_project",
        "nara_inspect_asset",
        "nara_inspect_scene",
        "nara_spatial_query",
        "nara_schema_example",
        "nara_schema_list",
        "nara_check",
    ] {
        assert!(
            tools
                .iter()
                .any(|tool| tool["name"] == name && tool["annotations"]["readOnlyHint"] == true)
        );
    }
    assert_eq!(
        tools
            .iter()
            .filter(|tool| tool["_meta"]["nara.dev/enabled"] == true)
            .count(),
        8
    );
    assert_eq!(replies[3]["result"], json!({}));
    for reply in &replies[4..7] {
        assert_eq!(structured(reply)["ok"], false);
        assert!(
            structured(reply)["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|note| note["code"] == "nara.assets.missing_sidecar")
        );
    }
    assert_eq!(structured(&replies[6])["exit_code"], 2);
    for reply in &replies[7..] {
        assert_eq!(
            structured(reply)["diagnostics"][0]["code"],
            "nara.mcp.trust_required"
        );
    }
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
            call(2, "nara_editor_live_snapshot", json!({})),
            call(3, "nara_verify", json!({ "suite": "static" })),
        ],
    );
    assert_eq!(
        structured(&replies[1])["diagnostics"][0]["code"],
        "nara.mcp.editor_ipc_disabled"
    );
    assert!(structured(&replies[2])["badges"].is_object());
    assert_eq!(structured(&replies[2])["exit_code"], 2);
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
            call(2, "nara_check", json!({"fix_sidecars":true})),
        ],
    );
    let report = structured(&replies[1]);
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
            call(2, "nara_check", json!({})),
            request(3, "ping", json!({})),
        ],
    );
    let report = structured(&replies[1]);
    assert_eq!(report["truncated"], true);
    assert_eq!(report["ok"], false);
    assert_eq!(report["diagnostic_count"], 1_500);
    assert!(report["total_bytes"].as_u64().unwrap() > 262_144);
    assert!(report["hint"].as_str().unwrap().contains("nara check"));
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.assets.missing_sidecar"
    );
    assert_eq!(replies[2]["id"], 3);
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
    let inspect = |id, asset| call(id, "nara_inspect_asset", json!({"asset": asset}));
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
                "nara_schema_list",
                json!({"component_prefix": "nara.Transform"}),
            ),
        ],
    );
    for response in &replies[1..5] {
        let report = structured(response);
        assert_eq!(report["ok"], false);
        assert!(
            report["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains("missing.bin")
        );
    }
    for response in &replies[5..7] {
        assert_eq!(structured(response)["ok"], true);
        assert_eq!(structured(response)["asset_id"], asset_id);
    }
    let fields = structured(&replies[7]);
    assert_eq!(fields["ok"], true);
    let components = fields["components"].as_array().unwrap();
    assert!(components.contains(&json!("nara.Transform2d")));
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
        structured(&replies[1])["diagnostics"][0]["code"],
        "nara.verify.budget_exceeded"
    );
    let passed = structured(&replies[4]);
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
            (id: "{entity}", name: "Marker", components: {{"nara.Transform2d": ()}}),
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
            call(2, "nara_inspect_scene", json!({ "scene": scene })),
            call(
                3,
                "nara_inspect_scene",
                json!({ "scene": scene, "spatial_digest": true }),
            ),
            call(
                4,
                "nara_spatial_query",
                json!({ "scene": scene, "query": {
            "kind": "raycast_2d", "origin": [1, 2], "direction": [0, -1], "max_distance": 10,
        } }),
            ),
            call(
                5,
                "nara_schema_example",
                json!({ "component_type": "nara.Transform2d" }),
            ),
        ],
    );
    let scene = structured(&replies[1]);
    let digest = structured(&replies[2]);
    let query = structured(&replies[3]);
    let schema = structured(&replies[4]);
    for report in [scene, digest, query, schema] {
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
            .contains("nara.Transform2d")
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
