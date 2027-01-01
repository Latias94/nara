use super::*;

#[test]
fn pipelined_requests_keep_executor_order() {
    const BURST: usize = 64;
    const { assert!(REQUEST_QUEUE_CAPACITY >= BURST) };
    let input: String = (0..BURST)
        .map(|id| format!("{}\n", json!({"jsonrpc":"2.0","id":id,"method":"ping"})))
        .collect();
    let mut output = Vec::new();
    serve_io(
        Path::new("."),
        &McpOptions::default(),
        None,
        io::Cursor::new(input),
        &mut output,
    )
    .unwrap();
    let mut replies = std::str::from_utf8(&output).unwrap().lines();
    for id in 0..BURST {
        let reply: Value = serde_json::from_str(replies.next().unwrap()).unwrap();
        assert_eq!(reply, json!({"jsonrpc":"2.0","id":id,"result":{}}));
    }
    assert_eq!(replies.next(), None);
}

#[test]
fn mcp_dual_queue_saturation_preserves_accepted_replies() {
    struct Input(io::Cursor<String>, mpsc::Sender<()>);
    impl io::Read for Input {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }
    impl Drop for Input {
        fn drop(&mut self) {
            let _ = self.1.send(());
        }
    }
    struct Output(Option<mpsc::Receiver<()>>, Vec<u8>);
    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            // Hold the first write until the reader exhausts both bounded queues.
            if let Some(done) = self.0.take() {
                done.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            self.1.write(bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let (done, wait) = mpsc::channel();
    let input = (0..REQUEST_QUEUE_CAPACITY + REPLY_QUEUE_CAPACITY + 4)
        .map(|id| format!("{}\n", json!({"jsonrpc":"2.0","id":id,"method":"ping"})))
        .collect();
    let mut output = Output(Some(wait), Vec::new());
    let error = serve_io(
        Path::new("."),
        &McpOptions::default(),
        None,
        BufReader::new(Input(io::Cursor::new(input), done)),
        &mut output,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    let mut replies: Vec<Value> = serde_json::Deserializer::from_slice(&output.1)
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap();
    replies.sort_by_key(|r| r["id"].as_u64().unwrap());
    // The first 64 calls are always accepted. Later calls can alternate between
    // acceptance and rejection, but only the final unqueueable rejection is lost.
    assert!(replies.len() >= REQUEST_QUEUE_CAPACITY + REPLY_QUEUE_CAPACITY);
    for (id, reply) in replies.iter().enumerate() {
        assert_eq!(reply["id"], id);
        if id < REQUEST_QUEUE_CAPACITY || reply.get("result").is_some() {
            assert_eq!(reply["result"], json!({}));
        } else {
            assert_eq!(reply["error"]["code"], -32001);
        }
    }
}

#[test]
fn cancellation_notification_targets_the_matching_request() {
    let (send, receive) = mpsc::sync_channel(4);
    let input = std::io::Cursor::new(b"\
        {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\"}\n\
        {\"jsonrpc\":\"2.0\",\"id\":\"next\",\"method\":\"tools/call\"}\n\
        {\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1}}\n");
    read_calls(
        input,
        send,
        &AtomicBool::new(false),
        &AtomicBool::new(false),
        |_, _| panic!("unexpected rejected request"),
    )
    .unwrap();
    let received: Vec<_> = receive.into_iter().collect();
    assert_eq!(received.len(), 2);
    assert!(received[0].1.load(Ordering::Relaxed));
    assert!(!received[1].1.load(Ordering::Relaxed));
    let control = ToolControl::new(&received[0].1, TOOL_TIMEOUT);
    assert!(control.stop());
    let result = control.finish(
        Tool::Verify,
        ToolOutput {
            execution: None,
            ok: true,
            value: json!({"ok": true, "diagnostics": []}),
        },
    );
    assert_eq!(result.value["diagnostics"][0]["code"], "nara.mcp.cancelled");
}

#[test]
fn cancellation_passes_a_saturated_request_queue() {
    let (send, receive) = mpsc::sync_channel(1);
    let input = io::Cursor::new(b"\
        {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\"}\n\
        {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\"}\n\
        {\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1}}\n");
    let (done, result) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut output = Vec::new();
        read_calls(
            input,
            send,
            &AtomicBool::new(false),
            &AtomicBool::new(false),
            |id, error| rpc::send_error(&mut output, &id, error),
        )
        .unwrap();
        done.send(output).unwrap();
    });
    // Keep the queue full until the reader has consumed the cancellation notification.
    let output = result.recv_timeout(Duration::from_secs(5)).unwrap();
    reader.join().unwrap();
    let reply: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(reply["id"], 2);
    assert_eq!(reply["error"]["code"], -32001);
    let (call, cancelled) = receive.recv().unwrap();
    assert_eq!(call.ok().unwrap().id, Some(json!(1)));
    assert!(cancelled.load(Ordering::Relaxed));
}

#[test]
fn already_cancelled_check_never_writes_a_sidecar() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    std::fs::write(
        root.join("nara.toml"),
        "[project]\nname = 'MCP fixture'\nversion = '1.0.0'\n",
    )
    .unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'mcp-fixture'\nversion = '1.0.0'\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("assets")).unwrap();
    std::fs::write(root.join("assets/ordinary.bin"), b"fixture").unwrap();
    let options = McpOptions {
        trusted: true,
        ..Default::default()
    };
    let mut session = Session::new(root, &options, None);
    session.lifecycle = Lifecycle::Ready;
    let input = io::Cursor::new(b"\
        {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"nara_verify\",\"arguments\":{\"suite\":\"check\",\"fix_sidecars\":true}}}\n\
        {\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1}}\n");
    let (send, receive) = mpsc::sync_channel(1);
    let shutdown = AtomicBool::new(false);
    read_calls(input, send, &shutdown, &AtomicBool::new(false), |_, _| {
        panic!("unexpected rejected request")
    })
    .unwrap();
    let (call, cancelled) = receive.recv().unwrap();
    let mut response = Vec::new();
    session
        .handle(call.ok().unwrap(), &cancelled, &shutdown, &mut response)
        .unwrap();
    let reply: Value = serde_json::from_slice(&response).unwrap();
    assert_eq!(reply["result"]["isError"], true);
    assert_eq!(
        tool_value(&reply)["diagnostics"][0]["code"],
        "nara.mcp.cancelled"
    );
    assert!(!root.join("assets/ordinary.bin.meta").exists());

    #[cfg(feature = "delivery")]
    {
        let control = ToolControl::new(&shutdown, TOOL_TIMEOUT);
        session.call_tool(
            Tool::Verify,
            json!({"suite":"check","fix_sidecars":true}),
            &control,
        );
        assert!(root.join("assets/ordinary.bin.meta").is_file());
    }
}

#[test]
fn shutdown_guard_signals_the_reader_on_unwind() {
    let shutdown = Arc::new(AtomicBool::new(false));
    let result = std::panic::catch_unwind(|| {
        let _shutdown = ShutdownOnDrop(Arc::clone(&shutdown));
        panic!("session handler panic");
    });
    assert!(result.is_err());
    assert!(shutdown.load(Ordering::Relaxed));
}

fn tool_value(response: &Value) -> Value {
    assert!(
        response["result"].get("structuredContent").is_none(),
        "{response}"
    );
    let content = response["result"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "text");
    serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap()
}

fn request(session: &mut Session<'_>, id: Value, method: &str, params: Value) -> (usize, Value) {
    let mut bytes = Vec::new();
    let flag = AtomicBool::new(false);
    session
        .handle(
            Call {
                id: Some(id),
                method: method.into(),
                params: Some(params),
            },
            &flag,
            &flag,
            &mut bytes,
        )
        .unwrap();
    assert_eq!(bytes.last(), Some(&b'\n'));
    (bytes.len(), serde_json::from_slice(&bytes).unwrap())
}

fn call(session: &mut Session<'_>, tool: &str, args: Value) -> (usize, Value) {
    let (bytes, response) = request(
        session,
        json!(1),
        "tools/call",
        json!({"name":tool,"arguments":args}),
    );
    (bytes, tool_value(&response))
}

#[test]
fn tool_list_preserves_four_kib_headroom_with_escaped_id() {
    let options = McpOptions::default();
    let mut session = Session::new(Path::new("."), &options, None);
    session.lifecycle = Lifecycle::Ready;
    let (bytes, response) = request(&mut session, json!(1), "tools/list", json!({}));
    let tools = response["result"]["tools"].as_array().unwrap();
    let names = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "nara_find",
            "nara_inspect",
            "nara_session",
            "nara_observe",
            "nara_run",
            "nara_patch",
            "nara_sync",
            "nara_capture",
            "nara_events",
            "nara_read",
            "nara_edit",
            "nara_asset",
            "nara_verify",
            "nara_checkpoint"
        ]
    );
    println!(
        "tools/list: {} JSON bytes, {bytes} bytes including LF",
        bytes - 1
    );
    assert!(bytes <= 12 * 1024);
    let (long_id_bytes, long_id_response) = request(
        &mut session,
        json!("\u{0001}".repeat(256)),
        "tools/list",
        json!({}),
    );
    println!("tools/list with escaped ID: {long_id_bytes} bytes including LF");
    assert!(long_id_bytes <= 16 * 1024 - 4096, "{long_id_bytes}");
    assert_eq!(long_id_response["id"], "\u{0001}".repeat(256));
    assert_eq!(long_id_response["result"], response["result"]);
    let props = |name: &str| &tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"]["properties"];
    for (name, selector, choices, fields) in [
        (
            "nara_asset",
            "op",
            "apply sprite_slice aseprite_slices cook",
            "path options preset",
        ),
        (
            "nara_observe",
            "view",
            "route_clearance sightline ai",
            "filter fence max_bytes",
        ),
        (
            "nara_run",
            "op",
            "step_fixed step_until host_frame input action",
            "ticks condition inputs actions action_id",
        ),
        (
            "nara_patch",
            "op",
            "field_write multi_mesh_write field_revert lookup_op",
            "key target_operation proposal",
        ),
        (
            "nara_sync",
            "stage",
            "observed applied presented",
            "timeout_ms paths",
        ),
        (
            "nara_checkpoint",
            "op",
            "capabilities capture rollback drop replay",
            "checkpoint_id label",
        ),
    ] {
        let schema = props(name);
        for choice in choices.split_whitespace() {
            assert!(
                schema[selector]["enum"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(choice))
            );
        }
        for field in fields.split_whitespace() {
            assert!(schema.get(field).is_some(), "{name} {field}");
        }
    }
    let patch = props("nara_patch");
    assert_eq!(patch["target"]["type"], "object");
    for field in [
        "scene_instance",
        "entity_uuid",
        "component",
        "instance_index",
        "expected_revision",
        "instance_revision",
        "session_epoch",
    ] {
        let kind = if matches!(field, "entity_uuid" | "component") {
            "string"
        } else {
            "integer"
        };
        assert_eq!(patch["target"]["properties"][field]["type"], kind);
    }
    for (field, len) in [("transform", 16), ("color", 4), ("custom", 4)] {
        assert_eq!(
            patch[field],
            json!({"type":"array", "items":{"type":"number"}, "minItems":len,"maxItems":len})
        );
    }
    let capture = props("nara_capture");
    assert_eq!(capture["mode"]["enum"], json!(["offline", "ui_preview"]));
    assert_eq!(capture["fret_file"]["type"], "string");
    assert_eq!(capture["scale"]["type"], "number");
    assert!(tools.iter().all(|tool| {
        ["description", "inputSchema", "_meta", "annotations"]
            .iter()
            .all(|key| tool.get(key).is_some())
    }));
    for name in [
        "nara_inspect_project",
        "nara_inspect_asset",
        "nara_inspect_scene",
        "nara_spatial_query",
        "nara_schema_example",
        "nara_schema_list",
        "nara_schema_refresh",
        "nara_check",
        "nara_shot",
        "nara_cook",
        "nara_bake_lighting",
        "nara_editor_submit_proposal",
        "nara_editor_proposal_status",
        "nara_editor_live_snapshot",
    ] {
        let (_, response) = request(&mut session, json!(2), "tools/call", json!({"name": name}));
        assert_eq!(response["error"]["code"], -32602, "{name}");
    }
}

#[test]
fn oversized_payloads_are_single_copy_and_revision_pinned() {
    let options = McpOptions::default();
    let mut session = Session::new(Path::new("."), &options, None);
    session.lifecycle = Lifecycle::Ready;
    let result = ToolOutput::report(&json!({ "escaping": "雪\"\\\n\u{0001}".repeat(2600) }), &[]);
    let full = serde_json::to_string(&result.value).unwrap();
    for (focused, cap) in [(false, 4096), (true, 16384)] {
        let mut bytes = Vec::new();
        let id = json!("\u{0001}".repeat(256));
        rpc::send_tool(
            &mut bytes,
            &id,
            Tool::Inspect,
            &result,
            &session.ops,
            rpc::response_cap(focused),
        )
        .unwrap();
        assert!(bytes.len() <= cap, "{} > {cap}", bytes.len());
        let summary = tool_value(&serde_json::from_slice(&bytes).unwrap());
        assert_eq!(summary["truncated"], true);
        assert_eq!(summary["total_bytes"], full.len());
        assert!(summary["report_id"].is_string());
        let mut args = json!({"report_id":summary["report_id"], "expected_revision":"stale", "max_bytes":12288});
        let (_, stale) = call(&mut session, "nara_read", args.clone());
        assert_eq!(stale["ok"], false);
        args["expected_revision"] = summary["revision"].clone();
        args["detail"] = json!(if focused { "focused" } else { "summary" });
        let mut rebuilt = String::new();
        loop {
            args["cursor"] = json!(rebuilt.len());
            let (bytes, page) = request(
                &mut session,
                id.clone(),
                "tools/call",
                json!({"name":"nara_read","arguments":args}),
            );
            assert!(bytes <= cap);
            let page = tool_value(&page);
            let chunk = page["chunk"].as_str().unwrap();
            assert!(!chunk.is_empty());
            rebuilt.push_str(chunk);
            if page["has_more"] == false {
                break;
            }
            assert_eq!(page["next_cursor"], rebuilt.len());
        }
        assert_eq!(rebuilt, full);
    }
}

#[test]
fn inspection_uses_focused_wire_budget_when_requested() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .unwrap();
    std::fs::write(
        root.join("nara.toml"),
        "[project]\nname='Fixture'\nversion='0.1.0'\n",
    )
    .unwrap();
    let assets = root.join("assets");
    std::fs::create_dir(&assets).unwrap();
    for index in 0..40 {
        let id = format!("0193a100-1111-7000-8000-{index:012x}");
        std::fs::write(
            assets.join(format!("{index}.scene.ron")),
            format!(r#"Scene(version:1,id:"{id}",entities:[])"#),
        )
        .unwrap();
        std::fs::write(
            assets.join(format!("{index}.scene.ron.meta")),
            format!(r#"AssetMeta(id:"{id}",importer:"nara.scene",settings:())"#),
        )
        .unwrap();
    }
    let options = McpOptions::default();
    let mut session = Session::new(root, &options, None);
    session.lifecycle = Lifecycle::Ready;
    let (bytes, summary) = call(&mut session, "nara_inspect", json!({"kind":"project"}));
    assert!(bytes <= 4096);
    assert_eq!(summary["truncated"], true);
    let (bytes, focused) = call(
        &mut session,
        "nara_inspect",
        json!({"kind":"project","detail":"focused"}),
    );
    assert!((4097..=16384).contains(&bytes), "{bytes}");
    assert_eq!(focused["assets"].as_array().unwrap().len(), 40);
}

#[test]
fn control_plane_stays_available_while_background_work_is_held() {
    let options = McpOptions::default();
    let mut session = Session::new(Path::new("."), &options, None);
    session.lifecycle = Lifecycle::Ready;
    let (started, entered) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let (finished, done) = mpsc::channel();
    let before = Instant::now();
    let handle = session.background("held verification", EventChannel::Runtime, move |control| {
        control.event(EventChannel::Runtime, EventLevel::Info, "work started");
        started.send(()).unwrap();
        held.recv_timeout(Duration::from_secs(5)).unwrap();
        finished.send(control.stop()).unwrap();
        control.finish(Tool::Verify, ToolOutput::report(&json!({}), &[]))
    });
    assert!(before.elapsed() < Duration::from_millis(50));
    entered.recv_timeout(Duration::from_secs(2)).unwrap();
    let before = Instant::now();
    let (_, status) = call(
        &mut session,
        "nara_session",
        json!({"op":"status","op_id":handle.value["op_id"]}),
    );
    assert_eq!(status["ops"][0]["state"], "running");
    let (_, events) = call(&mut session, "nara_events", json!({"channels":["runtime"]}));
    assert!(
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["message"] == "work started")
    );
    let (_, cancelled) = call(
        &mut session,
        "nara_session",
        json!({"op":"cancel","op_id":handle.value["op_id"]}),
    );
    assert_eq!(cancelled["ops"][0]["state"], "cancel_requested");
    assert!(before.elapsed() < Duration::from_millis(50));
    release.send(()).unwrap();
    assert!(done.recv_timeout(Duration::from_secs(2)).unwrap());
}

#[test]
fn event_cursor_keeps_order_and_recovers_read_only_after_a_partial_write() {
    use crate::workflow::events::DEFAULT_EVENT_SPOOL_CAPACITY;
    let dir = tempfile::tempdir().unwrap();
    let path = nara_core::ProjectWorkspaceLayout::new(dir.path()).session_events();
    let trusted = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let writer = Session::new(dir.path(), &trusted, None);
    record(
        &writer.spool,
        EventChannel::Runtime,
        EventLevel::Debug,
        "debug",
    );
    record(
        &writer.spool,
        EventChannel::Asset,
        EventLevel::Info,
        "probe",
    );
    record(
        &writer.spool,
        EventChannel::Lifecycle,
        EventLevel::Error,
        "crash",
    );
    drop(writer);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(b"{\"seq\":").unwrap();
    drop(file);
    let original = std::fs::read(&path).unwrap();
    let untrusted = McpOptions::default();
    let mut reader = Session::new(dir.path(), &untrusted, None);
    reader.lifecycle = Lifecycle::Ready;
    record(
        &reader.spool,
        EventChannel::Lifecycle,
        EventLevel::Info,
        "live",
    );
    let (_, first) = call(
        &mut reader,
        "nara_events",
        json!({"limit":1,"level":"info"}),
    );
    assert_eq!(first["events"][0]["message"], "probe");
    assert_eq!(first["has_more"], true);
    let (_, second) = call(
        &mut reader,
        "nara_events",
        json!({"since":first["next_cursor"],"limit":2}),
    );
    assert_eq!(second["events"][0]["message"], "crash");
    assert_eq!(second["events"][1]["message"], "live");
    for _ in 0..DEFAULT_EVENT_SPOOL_CAPACITY {
        record(
            &reader.spool,
            EventChannel::Runtime,
            EventLevel::Info,
            "more",
        );
    }
    let (_, next) = call(
        &mut reader,
        "nara_events",
        json!({"since":second["next_cursor"],"limit":1}),
    );
    assert_eq!(next["dropped_count"], 1);
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
fn untrusted_calls_are_rejected_before_execution_or_async_dispatch() {
    let options = McpOptions::default();
    let flag = AtomicBool::new(false);
    let control = ToolControl::new(&flag, TOOL_TIMEOUT);
    let mut session = Session::new(Path::new("unopened-project"), &options, None);
    for (tool, args) in [
        (Tool::Asset, json!({"op":"schema_refresh","async":true})),
        (Tool::Capture, json!({"mode":"offline","async":true})),
        (Tool::Asset, json!({"op":"cook"})),
        (Tool::Asset, json!({"op":"bake_lighting"})),
        (Tool::Verify, json!({"suite":"check","fix_sidecars":true})),
        (Tool::Verify, json!({"suite":"gameplay","async":true})),
        (Tool::Edit, json!({"op":"submit_proposal"})),
        (Tool::Read, json!({"proposal_id":"existing"})),
        (Tool::Observe, json!({"expected_editor_boot_epoch":7})),
        (Tool::Checkpoint, json!({"op":"replay","async":true})),
    ] {
        let result = session.call_tool(tool, args, &control);
        assert_eq!(
            result.value["diagnostics"][0]["code"], "nara.mcp.trust_required",
            "{}",
            result.value
        );
    }
    assert!(session.ops.list_ops().unwrap().is_empty());
    let trusted = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("unopened-project");
    let mut session = Session::new(&missing, &trusted, None);
    let result = session.call_tool(Tool::Edit, json!({"op":"submit_proposal"}), &control);
    assert_eq!(
        result.value["diagnostics"][0]["code"],
        "nara.mcp.editor_ipc_disabled"
    );
    let ipc = McpOptions {
        trusted: false,
        editor_ipc: true,
    };
    let error = serve_io(Path::new("."), &ipc, None, io::Cursor::new([]), Vec::new()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

fn assert_worker_unavailable(output: &Value) {
    assert_eq!(output["ok"], false, "{output}");
    assert_eq!(
        output["diagnostics"][0]["code"], "nara.probe.worker_unavailable",
        "{output}"
    );
    assert!(output.get("image").is_none() && output.get("plan").is_none());
}

#[test]
fn media_inspection_and_planning_require_an_isolated_worker() {
    use crate::workflow::probe;
    let cancelled = AtomicBool::new(false);
    let control = ToolControl::new(&cancelled, TOOL_TIMEOUT);
    let request = probe::ProbeRequest {
        protocol_version: probe::PROBE_PROTOCOL_VERSION,
        path: "missing.png".into(),
        project_root: None,
        limits: probe::ProbeLimits::DEFAULT,
    };
    for plan in [false, true] {
        let output = tools::inspect_with_worker(None, &request, &control, plan);
        assert_worker_unavailable(&output.value);
    }
}

#[test]
fn untrusted_inspection_and_probe_skip_external_importer_registration() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::create_dir(root.join("assets")).unwrap();
    std::fs::write(root.join("nara.toml"), "[project]\nname='Fixture'\nversion='0.1.0'\n[plugins.external_importers]\ntools=[{tool_id='test.tool', executable='missing-helper', extensions=['foo'], version='1'}]\n").unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .unwrap();
    let mut header = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    header.extend_from_slice(&32u32.to_be_bytes());
    header.extend_from_slice(&32u32.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    std::fs::write(root.join("ok.png"), &header).unwrap();
    header[16..20].copy_from_slice(&100_000u32.to_be_bytes());
    std::fs::write(root.join("bomb.png"), &header).unwrap();
    let options = McpOptions::default();
    let mut session = Session::new(root, &options, None);
    session.lifecycle = Lifecycle::Ready;
    let (_, output) = call(&mut session, "nara_inspect", json!({"kind":"project"}));
    assert_eq!(output["ok"], true, "{output}");
    assert_eq!(output["external_importers_skipped"], true, "{output}");
    assert_eq!(output["name"], "Fixture");
    let (_, output) = call(
        &mut session,
        "nara_asset",
        json!({"op":"probe","path":"ok.png"}),
    );
    let has_worker = crate::workflow::probe::resolve_probe_worker_executable(None).is_some();
    if has_worker {
        assert_eq!(output["status"], "ok", "{output}");
        assert_eq!(output["image"]["width"], 32);
    } else {
        assert_worker_unavailable(&output);
    }
    let (_, output) = call(
        &mut session,
        "nara_asset",
        json!({"op":"probe","path":"bomb.png"}),
    );
    if has_worker {
        assert_eq!(output["status"], "resource_limit", "{output}");
    } else {
        assert_worker_unavailable(&output);
    }
    assert_eq!(output["ok"], false);
    let (_, output) = call(
        &mut session,
        "nara_inspect",
        json!({"kind":"asset","target":"bomb.png"}),
    );
    if has_worker {
        assert_eq!(output["status"], "resource_limit", "{output}");
    } else {
        assert_worker_unavailable(&output);
    }
    assert!(!root.join(".nara").exists());
}

#[test]
fn mcp_perf_health_limits_are_accepted_on_budget_suite() {
    let cancelled = AtomicBool::new(false);
    let control = ToolControl::new(&cancelled, TOOL_TIMEOUT);
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("report.json"),
        r#"{"health":{"io_queued":{"measured":5}}}"#,
    )
    .unwrap();
    let options = McpOptions {
        trusted: true,
        ..Default::default()
    };
    let mut session = Session::new(project.path(), &options, None);
    session.lifecycle = Lifecycle::Ready;
    let reply=session.call_tool(Tool::Verify,json!({"suite":"budget","budget_report":"report.json","budgets":{"health":{"max_io_queued":4}}}),&control);
    assert_eq!(reply.value["exit_code"], 1, "{}", reply.value);
    let check = &reply.value["budget"]["checks"][0];
    assert_eq!(check["metric"], "io_queued");
    assert_eq!(check["observed"], 5);
    assert_eq!(check["limit"], 4);
    assert_eq!(check["health_outcome"], "exceeded");
}

#[test]
fn repeated_infrastructure_failures_back_off_but_budget_violations_retry() {
    use nara_scene::authoring::SceneDocument;

    let cancelled = AtomicBool::new(false);
    let control = ToolControl::new(&cancelled, TOOL_TIMEOUT);
    let project = tempfile::tempdir().unwrap();
    let scene = "0193f300-657f-7000-8000-000000000101";
    let assets = project.path().join("assets");
    std::fs::create_dir(&assets).unwrap();
    SceneDocument::new(scene.parse().unwrap())
        .write(assets.join("level.scene.ron"))
        .unwrap();
    std::fs::write(
        assets.join("level.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{scene}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();
    std::fs::write(project.path().join("nara.toml"), format!("[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nscenes = ['{scene}']\n[verify.budget]\nmax_entities = 1\n")).unwrap();
    std::fs::write(project.path().join("report.json"), r#"{"entity_count":2}"#).unwrap();
    let options = McpOptions {
        trusted: true,
        ..Default::default()
    };
    let mut session = Session::new(project.path(), &options, None);
    session.lifecycle = Lifecycle::Ready;

    let args = json!({"suite": "budget", "helper": "missing-probe"});
    for _ in 0..2 {
        let reply = session.call_tool(Tool::Verify, args.clone(), &control);
        assert_eq!(
            reply.value["diagnostics"][0]["code"],
            "nara.verify.budget_helper_io"
        );
    }
    let reply = session.call_tool(Tool::Verify, args, &control);
    assert_eq!(
        reply.value["diagnostics"][0]["code"],
        "nara.mcp.infrastructure_cooldown"
    );
    assert!(
        reply.value["retry_after_ms"]
            .as_u64()
            .is_some_and(|delay| delay <= 251)
    );

    for _ in 0..4 {
        let reply = session.call_tool(
            Tool::Verify,
            json!({"suite": "budget", "budget_report": "report.json"}),
            &control,
        );
        assert_eq!(
            reply.value["diagnostics"][0]["code"],
            "nara.verify.budget_exceeded"
        );
    }
    let schema = Tool::Verify.definition(&options);
    assert_eq!(
        schema["inputSchema"]["properties"]["strict"]["type"],
        "boolean"
    );
    let strict = session.call_tool(
        Tool::Verify,
        json!({"suite": "budget", "budget_report": "report.json", "strict": true}),
        &control,
    );
    assert!(
        strict.value["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["code"] == "nara.verify.budget_skip_counts_missing")
    );
}

#[test]
fn output_error_returns_while_input_is_blocked() {
    struct Input {
        request: Option<&'static [u8]>,
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
        dropped: mpsc::Sender<()>,
    }

    impl io::Read for Input {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if let Some(mut request) = self.request.take() {
                return io::Read::read(&mut request, bytes);
            }
            self.entered.send(()).unwrap();
            let _ = self.release.recv();
            Ok(0)
        }
    }
    impl Drop for Input {
        fn drop(&mut self) {
            let _ = self.dropped.send(());
        }
    }
    struct Disconnected(mpsc::Receiver<()>);
    impl Write for Disconnected {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            self.0.recv_timeout(Duration::from_secs(5)).unwrap();
            Err(io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let (entered, blocked) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let (dropped, stopped) = mpsc::channel();
    let (result, finished) = mpsc::channel();
    let input = BufReader::new(Input {
        request: Some(b"invalid request\n"),
        entered,
        release: gate,
        dropped,
    });
    let server = thread::spawn(move || {
        let response = serve_io(
            Path::new("."),
            &McpOptions::default(),
            None,
            input,
            Disconnected(blocked),
        );
        result.send(response).unwrap();
    });
    let response = finished.recv_timeout(Duration::from_secs(5));
    drop(release);
    server.join().unwrap();
    stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        response.unwrap().unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
}

#[cfg(feature = "delivery")]
#[test]
fn bake_mode_conflicts_are_rejected_by_the_tool_before_project_io() {
    let cancelled = AtomicBool::new(false);
    let control = ToolControl::new(&cancelled, TOOL_TIMEOUT);
    let options = McpOptions {
        trusted: true,
        ..Default::default()
    };
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing-project");
    let mut session = Session::new(&missing, &options, None);
    session.lifecycle = Lifecycle::Ready;
    for mode in ["indirect", "mixed_shadowmask"] {
        let report = session.call_tool(
            Tool::Asset,
            json!({"op":"bake_lighting","options":{"mode": mode, "include_direct": true}}),
            &control,
        );
        assert_eq!(
            report.value["diagnostics"][0]["message"],
            "include_direct requires static when mode is specified"
        );
    }
}

#[test]
fn finish_polls_for_late_cancellation_and_timeout() {
    for (cancelled, timeout, code) in [
        (true, TOOL_TIMEOUT, "nara.mcp.cancelled"),
        (false, Duration::ZERO, "nara.mcp.timeout"),
    ] {
        let flag = AtomicBool::new(false);
        let control = ToolControl::new(&flag, timeout);
        flag.store(cancelled, Ordering::Relaxed);
        let output = control.finish(
            Tool::Inspect,
            ToolOutput {
                execution: None,
                ok: true,
                value: json!({"ok":true,"diagnostics":[]}),
            },
        );
        assert!(!output.ok);
        assert_eq!(output.value["diagnostics"][0]["code"], code);
    }
}

#[test]
fn slow_synchronous_tool_does_not_block_fast_control_calls() {
    use nara_dev_protocol::editor_ipc::transport::ControlTransport;
    use nara_dev_protocol::editor_ipc::{EditorIpcEndpointRecord, EditorIpcTransport};
    use std::net::{Ipv4Addr, TcpListener};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let host = ControlTransport::bind(root, root, 9).unwrap();
    let endpoint = EditorIpcEndpointRecord {
        transport: EditorIpcTransport::LoopbackTcp {
            port: listener.local_addr().unwrap().port(),
        },
        ..host.record().clone()
    };
    std::fs::write(
        host.discovery_path(),
        serde_json::to_vec(&json!({
            "endpoint": endpoint,
            "client_half_token_hex": "0123456789abcdef0123456789abcdef",
            "server_half_token_hex": "fedcba9876543210fedcba9876543210",
        }))
        .unwrap(),
    )
    .unwrap();

    // Hold the mock editor TCP connection open until the test confirms control calls beat it.
    let (accepted_tx, accepted_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let peer = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let _ = accepted_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
        drop(stream);
    });

    struct ChannelInput(mpsc::Receiver<Vec<u8>>, Vec<u8>, usize);
    impl io::Read for ChannelInput {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.2 >= self.1.len() {
                match self.0.recv() {
                    Ok(chunk) => {
                        self.1 = chunk;
                        self.2 = 0;
                    }
                    Err(_) => return Ok(0),
                }
            }
            let n = (self.1.len() - self.2).min(buf.len());
            buf[..n].copy_from_slice(&self.1[self.2..self.2 + n]);
            self.2 += n;
            Ok(n)
        }
    }
    struct ChannelOutput(mpsc::Sender<Value>, Vec<u8>);
    impl Write for ChannelOutput {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.1.extend_from_slice(bytes);
            while let Some(pos) = self.1.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.1.drain(..=pos).collect();
                if let Ok(value) = serde_json::from_slice::<Value>(&line) {
                    let _ = self.0.send(value);
                }
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let (in_tx, in_rx) = mpsc::channel();
    let (out_tx, out_rx) = mpsc::channel();
    let project = root.to_path_buf();
    let server = thread::spawn(move || {
        serve_io(
            &project,
            &McpOptions {
                trusted: true,
                editor_ipc: true,
            },
            Some(&project),
            BufReader::new(ChannelInput(in_rx, Vec::new(), 0)),
            ChannelOutput(out_tx, Vec::new()),
        )
    });

    let send = |v: Value| {
        in_tx.send(format!("{v}\n").into_bytes()).unwrap();
    };
    send(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}),
    );
    assert_eq!(
        out_rx.recv_timeout(Duration::from_secs(3)).unwrap()["id"],
        1
    );
    send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));

    // Dispatch a synchronous blocking Editor IPC call (no async:true).
    send(
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"nara_observe","arguments":{"view":"status"}}}),
    );
    accepted_rx.recv_timeout(Duration::from_secs(3)).unwrap();

    // Fast control calls must return immediately while call #2 is still blocked on IPC.
    let started = Instant::now();
    send(json!({"jsonrpc":"2.0","id":3,"method":"ping","params":{}}));
    send(
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"nara_session","arguments":{"op":"status"}}}),
    );
    send(
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"nara_events","arguments":{}}}),
    );
    let mut ids = Vec::new();
    for _ in 0..3 {
        let msg = out_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        ids.push(msg["id"].as_u64().unwrap());
    }
    assert_eq!(ids, vec![3, 4, 5]);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "fast control calls stalled behind slow sync tool: {:?}",
        started.elapsed()
    );

    let _ = release_tx.send(());
    let blocked_reply = out_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(blocked_reply["id"], 2);
    drop(in_tx);
    server.join().unwrap().unwrap();
    peer.join().unwrap();
}

#[test]
fn supervised_features_enables_editor_play_for_starters() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("starter-2d");
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    crate::workflow::create_project_with_template(
        &project_dir,
        "starter-2d",
        checkout,
        crate::workflow::StarterTemplate::TwoD,
    )
    .unwrap();
    let package = crate::workflow::CargoPackage::read(&project_dir).unwrap();
    let features = package.supervised_features(package.default_binary());
    assert!(
        features.contains(&"editor-play"),
        "expected editor-play in supervised features: {features:?}"
    );
}

#[test]
fn invalid_async_cannot_spawn_a_slow_capture() {
    let options = McpOptions::default();
    let mut session = Session::new(Path::new("."), &options, None);
    session.lifecycle = Lifecycle::Ready;
    let mut output = Vec::new();
    let flag = Arc::new(AtomicBool::new(false));
    let call = Call {
        id: Some(json!(9)),
        method: "tools/call".into(),
        params: Some(
            json!({"name":"nara_capture","arguments":{"mode":"ui_preview","async":"yes"}}),
        ),
    };
    assert!(
        session
            .handle_or_spawn(call, &flag, &flag, &mut output)
            .unwrap()
            .is_none()
    );
    let response: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(response["error"]["code"], -32602);
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("async")
    );
}

#[test]
fn mcp_inspect_asset_probes_hdr_and_exr_assets() {
    use std::fs;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname = 'HdrProbe'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'hdr-probe'\nversion = '0.1.0'\n",
    )
    .unwrap();

    const HDR_ID: &str = "0193a100-1111-7000-8000-000000000777";
    let mut hdr_bytes = b"#?RADIANCE\nFORMAT=32-bit_rle_rgbe\n\n-Y 2 +X 4\n".to_vec();
    hdr_bytes.extend_from_slice(&[128, 64, 32, 132].repeat(8));
    fs::write(root.join("assets/sky.hdr"), &hdr_bytes).unwrap();
    fs::write(
        root.join("assets/sky.hdr.meta"),
        format!(r#"AssetMeta(id: "{HDR_ID}", importer: "nara.hdr-image", settings: ())"#),
    )
    .unwrap();

    let options = McpOptions::default();
    let mut session = Session::new(root, &options, None);
    session.lifecycle = Lifecycle::Ready;
    let (_, value) = call(
        &mut session,
        "nara_inspect",
        json!({ "kind": "asset", "target": "assets/sky.hdr" }),
    );
    assert_eq!(value["asset_id"], HDR_ID, "{value}");
    assert_eq!(value["importer"], "nara.hdr-image", "{value}");
    if crate::workflow::probe::resolve_probe_worker_executable(None).is_none() {
        assert_worker_unavailable(&value);
        return;
    }
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["status"], "ok", "{value}");
    assert_eq!(value["image"]["format"], "hdr", "{value}");
    assert_eq!(value["image"]["width"], 4, "{value}");
    assert_eq!(value["image"]["height"], 2, "{value}");
}

#[test]
fn session_drop_waits_for_cancelled_background_ops_to_finish_cleanup() {
    let (cancelled_tx, cancelled_rx) = mpsc::sync_channel(0);
    let (release_tx, release_rx) = mpsc::channel();
    let (drop_done_tx, drop_done_rx) = mpsc::channel();
    let cleaned_up = Arc::new(AtomicBool::new(false));
    let cleaned_owner = Arc::clone(&cleaned_up);
    let owner = thread::spawn(move || {
        let dir = tempfile::tempdir().unwrap();
        let options = McpOptions::default();
        let (started_tx, started_rx) = mpsc::channel();
        let cleaned_worker = Arc::clone(&cleaned_owner);
        let session = Session::new(dir.path(), &options, None);
        session.background("cleanup-test", EventChannel::Lifecycle, move |control| {
            started_tx.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !control.stop() {
                assert!(Instant::now() < deadline, "session did not cancel worker");
                thread::sleep(Duration::from_millis(2));
            }
            assert!(control.cancelled.load(Ordering::Acquire));
            cancelled_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            cleaned_worker.store(true, Ordering::Release);
            ToolOutput::report(&json!({"cleaned": true}), &[])
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!cleaned_owner.load(Ordering::Acquire));
        drop(session);
        drop_done_tx.send(()).unwrap();
        assert!(cleaned_owner.load(Ordering::Acquire));
    });
    cancelled_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        drop_done_rx.recv_timeout(Duration::from_millis(50)),
        Err(mpsc::RecvTimeoutError::Timeout),
        "drop returned before worker teardown"
    );
    release_tx.send(()).unwrap();
    assert!(drop_done_rx.recv_timeout(Duration::from_secs(5)).is_ok());
    owner.join().unwrap();
    assert!(cleaned_up.load(Ordering::Acquire));
}

#[test]
fn non_eof_shutdown_returns_without_hanging_on_blocked_stdin() {
    struct BlockingInput {
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    impl io::Read for BlockingInput {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            let _ = self.entered.send(());
            let _ = self.release.recv();
            Ok(0)
        }
    }

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let shutdown = Arc::new(AtomicBool::new(false));
    let server_shutdown = Arc::clone(&shutdown);
    let (done_tx, done_rx) = mpsc::channel();

    let server = thread::spawn(move || {
        let result = serve_io_with_shutdown(
            Path::new("."),
            &McpOptions::default(),
            None,
            BufReader::new(BlockingInput {
                entered: entered_tx,
                release: release_rx,
            }),
            Vec::<u8>::new(),
            server_shutdown,
        );
        let _ = done_tx.send(result);
    });

    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    shutdown.store(true, Ordering::Release);
    let outcome = done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("serve_io must not hang on blocked stdin during non-EOF shutdown");
    assert!(outcome.is_ok(), "{outcome:?}");
    drop(release_tx);
    server.join().unwrap();
}

#[test]
fn mcp_inspect_prefab_provenance_routes_through_editor_ipc_and_keeps_tools_list_with_headroom() {
    use nara_core::{AssetId, DocumentId, EntityUuid};
    use nara_dev_protocol::editor_ipc::{
        ComponentProvenanceWire, EditorControlRequest, EditorControlResponse,
        EntityPrefabProvenanceWire, FieldLayerContributionWire, PrefabEdgeKindWire,
        PrefabGraphEdgeWire, PrefabProvenanceReplyWire, transport::ControlTransport,
    };

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let doc_id: DocumentId = "d1000000-0000-4000-8000-000000000001".parse().unwrap();
    let entity_id: EntityUuid = "e1000000-0000-4000-8000-000000000001".parse().unwrap();
    let variant_asset: AssetId = "a1000000-0000-4000-8000-000000000002".parse().unwrap();
    let base_asset: AssetId = "a1000000-0000-4000-8000-000000000001".parse().unwrap();

    let mut transport = ControlTransport::bind(root, root, 42).unwrap();
    let (stop, stopped) = mpsc::channel();
    let worker = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            for (envelope, reply) in transport.drain() {
                match envelope.request {
                    EditorControlRequest::QueryPrefabProvenance { query } => {
                        assert_eq!(query.document_id, doc_id);
                        assert_eq!(query.entity, Some(entity_id));
                        assert!(query.include_field_provenance);
                        let mut fields = BTreeMap::new();
                        fields.insert(
                            "slots[key=\"main_hand\"].damage".into(),
                            vec![FieldLayerContributionWire {
                                asset: Some(variant_asset),
                                kind: PrefabEdgeKindWire::Variant,
                                address: "game.Loadout::slots[key=\"main_hand\"].damage".into(),
                                overridden: true,
                            }],
                        );
                        let mut field_provenance = BTreeMap::new();
                        field_provenance
                            .insert("game.Loadout".into(), ComponentProvenanceWire { fields });
                        reply.send(EditorControlResponse::PrefabProvenance {
                            reply: PrefabProvenanceReplyWire {
                                document_id: doc_id,
                                prefab_chains: vec![vec![PrefabGraphEdgeWire {
                                    from: variant_asset,
                                    to: base_asset,
                                    kind: PrefabEdgeKindWire::Variant,
                                }]],
                                entities: vec![EntityPrefabProvenanceWire {
                                    entity: entity_id,
                                    prefab_root: Some(entity_id),
                                    prefab_asset: Some(variant_asset),
                                    child_path: Vec::new(),
                                    prefab_chain_id: Some(0),
                                    override_count: 1,
                                    field_provenance,
                                }],
                                total_entities: 1,
                                next_cursor: None,
                                truncated: false,
                            },
                        });
                    }
                    other => panic!("unexpected IPC request: {other:?}"),
                }
            }
            // drain() also advances authentication and flushes queued replies.
            assert!(Instant::now() < deadline, "editor IPC stalled");
            match stopped.recv_timeout(Duration::from_millis(2)) {
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    let options = McpOptions {
        trusted: true,
        editor_ipc: true,
    };
    let mut session = Session::new(root, &options, Some(root));
    session.lifecycle = Lifecycle::Ready;

    // Keep room for schema growth even with editor IPC enabled.
    let (list_bytes, _) = request(&mut session, json!(1), "tools/list", json!({}));
    assert!(
        list_bytes <= 16 * 1024 - 4096,
        "tools/list exceeded 12 KiB: {list_bytes}"
    );

    // 2. Call nara_inspect(kind: "prefab_provenance") over live Editor IPC!
    let (_, value) = call(
        &mut session,
        "nara_inspect",
        json!({
            "kind": "prefab_provenance",
            "query": {
                "document_id": doc_id.to_string(),
                "entity": entity_id.to_string(),
                "include_field_provenance": true,
                "limit": 16
            }
        }),
    );
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["type"], "prefab_provenance", "{value}");
    let reply = &value["reply"];
    assert_eq!(reply["document_id"], doc_id.to_string());
    assert_eq!(reply["total_entities"], 1);
    assert_eq!(reply["truncated"], false);
    assert_eq!(reply["prefab_chains"][0][0]["kind"], "variant");
    assert_eq!(reply["entities"][0]["entity"], entity_id.to_string());
    assert_eq!(reply["entities"][0]["override_count"], 1);
    assert_eq!(
        reply["entities"][0]["field_provenance"]["game.Loadout"]["fields"]["slots[key=\"main_hand\"].damage"]
            [0]["overridden"],
        true
    );

    stop.send(()).unwrap();
    worker.join().unwrap();
}

#[test]
fn mcp_inspect_prefab_provenance_requires_trusted_editor_ipc_even_without_document_id() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // Untrusted session must deny `kind: "prefab_provenance"` even when `query.document_id` is omitted.
    let untrusted_opts = McpOptions {
        trusted: false,
        editor_ipc: false,
    };
    let mut untrusted = Session::new(root, &untrusted_opts, Some(root));
    untrusted.lifecycle = Lifecycle::Ready;
    let (_, denied_untrusted) = call(
        &mut untrusted,
        "nara_inspect",
        json!({ "kind": "prefab_provenance", "query": {} }),
    );
    assert_eq!(denied_untrusted["ok"], false, "{denied_untrusted}");
    assert_eq!(
        denied_untrusted["diagnostics"][0]["code"],
        "nara.mcp.trust_required"
    );

    // Trusted session WITHOUT `--editor-ipc` must also deny `kind: "prefab_provenance"` without `document_id`.
    let no_ipc_opts = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut no_ipc = Session::new(root, &no_ipc_opts, Some(root));
    no_ipc.lifecycle = Lifecycle::Ready;
    let (_, denied_no_ipc) = call(
        &mut no_ipc,
        "nara_inspect",
        json!({ "kind": "prefab_provenance" }),
    );
    assert_eq!(denied_no_ipc["ok"], false, "{denied_no_ipc}");
    assert_eq!(
        denied_no_ipc["diagnostics"][0]["code"],
        "nara.mcp.editor_ipc_disabled"
    );
}

#[cfg(feature = "delivery")]
#[test]
fn graph_diagnostics_reach_shader_check_verify_and_inspect() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("assets")).unwrap();
    std::fs::write(
        root.join("nara.toml"),
        "[project]\nname='Graph'\nversion='1.0.0'\n",
    )
    .unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='graph-test'\nversion='1.0.0'\n",
    )
    .unwrap();
    let path = "assets/bad.vfxgraph.ron";
    std::fs::write(root.join(path),r#"(schema:1,emitters:{"rain":(events:[(trigger:OnDeath,target:"missing",spawn_count:1)])})"#).unwrap();
    std::fs::write(
        root.join(format!("{path}.meta")),
        r#"(id:"0193f300-657f-7000-8000-000000000505",importer:"nara.vfx-graph",settings:())"#,
    )
    .unwrap();
    let cancelled = AtomicBool::new(false);
    let control = ToolControl::new(&cancelled, TOOL_TIMEOUT);
    let options = McpOptions {
        trusted: true,
        ..Default::default()
    };
    for (tool, args) in [
        (Tool::Asset, json!({"op":"shader_check","path":path})),
        (Tool::Verify, json!({"suite":"check"})),
        (Tool::Inspect, json!({"kind":"asset","target":path})),
    ] {
        let report = tool.execute(root, &options, None, args, &control);
        assert!(!report.ok);
        assert!(report.value.get("receipt").is_none());
        assert!(
            report.value["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "nara.graph.event_target"
                    && d["path"] == path
                    && d["node_id"] == "rain"
                    && d["port"] == "events"),
            "{}",
            report.value
        );
    }
}

#[test]
fn inspect_preserves_ambiguous_graph_paths() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("assets/assets")).unwrap();
    std::fs::write(
        root.join("nara.toml"),
        "[project]\nname='Graph'\nversion='1.0.0'\n",
    )
    .unwrap();
    let target = "assets/effect.vfxgraph.ron";
    for (i, path) in [target.to_owned(), format!("assets/{target}")]
        .iter()
        .enumerate()
    {
        std::fs::write(root.join(path), r#"(schema:1,emitters:{"spark":()})"#).unwrap();
        std::fs::write(root.join(format!("{path}.meta")), format!(r#"(id:"0193f300-657f-7000-8000-00000000050{i}",importer:"nara.vfx-graph",settings:())"#)).unwrap();
    }
    let cancelled = AtomicBool::new(false);
    let result = Tool::Inspect.execute(
        root,
        &McpOptions::default(),
        None,
        json!({"kind":"asset","target":target}),
        &ToolControl::new(&cancelled, TOOL_TIMEOUT),
    );
    assert!(!result.ok);
    assert_eq!(
        result.value["diagnostics"][0]["code"], "nara.manifest.ambiguous_delivery_path",
        "{}",
        result.value
    );
}

#[test]
fn wave113_trusted_list_and_fault_admission() {
    let trusted = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = Session::new(Path::new("."), &trusted, None);
    session.lifecycle = Lifecycle::Ready;
    let critical = "\u{0001}".repeat(157) + "abcd";
    for id in [json!(1), json!(critical), json!("\u{0001}".repeat(256))] {
        let (size, response) = request(&mut session, id.clone(), "tools/list", json!({}));
        assert!(size <= 12 * 1024, "{size}");
        assert_eq!(response["id"], id);
        assert_eq!(response["result"]["tools"].as_array().unwrap().len(), 14);
    }
    let untrusted = McpOptions::default();
    for id in [
        "test.surface_lost",
        "test.device_lost",
        "test.application_suspend",
        "test.application_resume",
        "test.audio_interrupted",
        "test.audio_resume",
        "test.memory_pressure",
    ] {
        for args in [
            json!({"op":"action","action_id":id}),
            json!({"op":"action","action":{"action_id":id}}),
            json!({"op":"step_fixed","actions":[{"action_id":"game.ok"},{"action_id":id}]}),
            json!({"op":"step_until","actions":[{"action_id":id}]}),
        ] {
            assert!(Tool::Run.access_denial(&trusted, &args).is_none());
            assert_eq!(
                Tool::Run.access_denial(&untrusted, &args).unwrap().value["diagnostics"][0]["code"],
                "nara.mcp.trust_required"
            );
        }
    }
    assert!(
        Tool::Run
            .access_denial(&untrusted, &json!({"op":"action","action_id":"test.jump"}))
            .is_none()
    );
    assert_eq!(rpc::call_cap(true, false), 16384);
}

fn pipeline(input: Vec<Value>) -> mpsc::Receiver<IncomingCall> {
    let (tx, rx) = mpsc::sync_channel(64);
    let lines = input.iter().map(|v| format!("{v}\n")).collect::<String>();
    read_calls(
        io::Cursor::new(lines),
        tx,
        &AtomicBool::default(),
        &AtomicBool::default(),
        |_, _| panic!("rejected"),
    )
    .unwrap();
    rx
}
fn lifecycle_call(id: u64, op: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"nara_session","arguments":{"op":op}}})
}
#[test]
fn handshake_and_stop_fence_preloaded_lifecycle_calls() {
    let tmp = tempfile::tempdir().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = Session::new(tmp.path(), &options, None);
    let calls = pipeline(vec![
        lifecycle_call(0, "start"),
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":PROTOCOL_VERSION,"capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        lifecycle_call(2, "start"),
        lifecycle_call(3, "restart"),
        lifecycle_call(4, "rebuild"),
        lifecycle_call(5, "stop"),
    ]);
    let (tx, rx) = mpsc::sync_channel(10);
    session.dispatch(calls, &tx, &mut None, &mut None).unwrap();
    let mut replies = BTreeMap::new();
    for reply in rx.try_iter() {
        let Reply::Encoded(bytes) = reply else {
            panic!()
        };
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        replies.insert(reply["id"].as_u64().unwrap(), reply);
    }
    assert_eq!(replies[&0]["error"]["code"], -32002);
    assert_eq!(tool_value(&replies[&5])["state"], "inactive");
    for id in 2..=4 {
        assert_eq!(
            tool_value(&replies[&id])["diagnostics"][0]["code"],
            "nara.mcp.cancelled"
        );
    }
    assert!(session.ops.list_ops().unwrap().is_empty());
}
#[test]
fn control_streak_is_bounded_and_emergencies_stay_first() {
    let mut input = vec![lifecycle_call(1, "start")];
    input.extend((2..30).map(|id| lifecycle_call(id, "status")));
    input.push(lifecycle_call(30, "stop"));
    let mut q = Schedule {
        waiting: pipeline(input).into_iter().collect(),
        ..Default::default()
    };
    assert_eq!(q.next(true, true).unwrap().1.sequence, 30);
    for _ in 0..CONTROL_BURST {
        assert!(q.next(true, false).unwrap().1.lane == Lane::Control);
    }
    assert_eq!(q.next(true, false).unwrap().1.sequence, 1);
}
#[test]
fn edit_commit_rejects_async_before_selecting_the_worker() {
    let options = McpOptions {
        trusted: true,
        editor_ipc: true,
    };
    let tmp = tempfile::tempdir().unwrap();
    let mut session = Session::new(tmp.path(), &options, None);
    session.lifecycle = Lifecycle::Ready;
    for flag in [json!(true), json!("yes"), json!(false)] {
        let call = Call {
            id: Some(json!(1)),
            method: "tools/call".into(),
            params: Some(
                json!({"name":"nara_edit","arguments":{"op":"commit","transaction_id":1,"async":flag}}),
            ),
        };
        let mut bytes = vec![];
        let job = session
            .handle_or_spawn(call, &Arc::default(), &Arc::default(), &mut bytes)
            .unwrap();
        if flag == false {
            job.unwrap()
                .done
                .wait_until(Instant::now() + Duration::from_secs(4))
                .unwrap();
        } else if flag.is_string() {
            assert!(job.is_none());
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
                -32602
            );
        } else {
            assert!(job.is_none());
            assert!(
                tool_value(&serde_json::from_slice(&bytes).unwrap())
                    .to_string()
                    .contains("async")
            );
        }
    }
}

#[cfg(feature = "delivery")]
#[test]
fn inspect_2d_selects_real_named_products_without_publishing() {
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("nara.toml"),
        "[project]
name='Products'
version='0.1.0'
",
    )
    .unwrap();
    fs::write(root.join("assets/maps.ldtk"),json!({"defs":{"tilesets":[{"identifier":"A","uid":1,"tileGridSize":2,"pxWid":4,"pxHei":2,"relPath":"tiles.png"},{"identifier":"B","uid":72,"tileGridSize":2,"pxWid":4,"pxHei":2,"relPath":"tiles.png"}]},"levels":[]}).to_string()).unwrap();
    fs::write(
        root.join("assets/tiles.png"),
        nara_asset::image::encode_rgba8_png(4, 2, &[127; 32]).unwrap(),
    )
    .unwrap();
    for (n, path, importer) in [
        (1, "maps.ldtk", nara_asset::LDTK_IMPORTER),
        (2, "tiles.png", nara_asset::IMAGE_IMPORTER),
    ] {
        fs::write(root.join(format!("assets/{path}.meta")),format!(r#"(id:"0193a100-1111-7000-8000-00000000000{n}", importer:"{importer}",settings:())"#)).unwrap();
    }
    let options = McpOptions::default();
    let mut session = Session::new(root, &options, None);
    session.lifecycle = Lifecycle::Ready;
    for (suffix, kind) in [
        ("", "TileSet"),
        ("#tileset_72", "TileSet"),
        ("#tilemap", "Scene"),
        ("#sheet", "missing"),
    ] {
        let (_, result) = call(
            &mut session,
            "nara_inspect",
            json!({"kind":"asset","target":format!("maps.ldtk{suffix}")}),
        );
        if kind == "missing" {
            assert_eq!(result["ok"], false, "{result}");
            continue;
        }
        assert_eq!(result["product"]["kind"], kind, "{result}");
        assert_eq!(result["products"].as_array().unwrap().len(), 3);
        assert_eq!(
            result["product"]["name"],
            suffix.strip_prefix('#').unwrap_or("primary")
        );
    }
    assert!(!root.join(".nara").exists());
}

#[cfg(feature = "delivery")]
#[test]
fn embedded_relative_project_root_is_applied_once() {
    use std::{fs, process::Command};
    // Isolate cwd from other tests in the process.
    if std::env::var_os("NARA_RELATIVE_MCP_TEST").is_none() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("game/assets")).unwrap();
        let result = Command::new(std::env::current_exe().unwrap())
            .current_dir(tmp.path())
            .env("NARA_RELATIVE_MCP_TEST", "1")
            .args([
                "--exact",
                &format!(
                    "{}::embedded_relative_project_root_is_applied_once",
                    module_path!().split_once("::").unwrap().1
                ),
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(tmp.path().join("game/assets/out.flipbook.ron").exists());
        return;
    }
    fs::write(
        "game/assets/image.png",
        nara_asset::image::encode_rgba8_png(2, 2, &[255; 16]).unwrap(),
    )
    .unwrap();
    let input=[
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"nara_asset","arguments":{"op":"sprite_slice","path":"assets/image.png","options":{"out":"assets/out.flipbook.ron","rows":1,"cols":1}}}}),
    ].into_iter().map(|v|format!("{v}\n")).collect::<String>();
    let mut out = vec![];
    serve_io(
        Path::new("game"),
        &McpOptions {
            trusted: true,
            editor_ipc: false,
        },
        None,
        io::Cursor::new(input),
        &mut out,
    )
    .unwrap();
    assert!(
        Path::new("game/assets/out.flipbook.ron").is_file(),
        "{}",
        String::from_utf8_lossy(&out)
    );
    assert!(!Path::new("game/game").exists());
}

#[cfg(feature = "delivery")]
#[test]
fn cancelled_asset_publications_do_not_modify_sources() {
    use crate::workflow::asset::{
        SpriteOptions, TransactionOptions, sprite_controlled, transaction_controlled,
    };
    use std::{cell::Cell, fs};
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    fs::create_dir(project.join("assets")).unwrap();
    fs::write(
        project.join("nara.toml"),
        "[project]\nname='Fixture'\nversion='1.0.0'\n",
    )
    .unwrap();
    fs::write(
        project.join("assets/image.png"),
        nara_asset::image::encode_rgba8_png(2, 2, &[255; 16]).unwrap(),
    )
    .unwrap();
    let polls = Cell::new(0);
    let stop = || {
        polls.set(polls.get() + 1);
        polls.get() >= 3
    };
    let result = transaction_controlled(
        project,
        "apply",
        TransactionOptions {
            paths: vec!["assets/image.png".into()],
            settings: Some("(color_space: Linear)".into()),
            ..Default::default()
        },
        &stop,
    )
    .unwrap();
    assert!(
        result.failure.is_some() && polls.get() >= 3,
        "{:?}",
        result.diagnostics
    );
    assert!(!project.join("assets/image.png.meta").exists());
    polls.set(0);
    let result = sprite_controlled(
        project,
        "sprite-slice",
        SpriteOptions {
            paths: vec!["assets/image.png".into()],
            cols: Some(1),
            rows: Some(1),
            ..Default::default()
        },
        &stop,
    )
    .unwrap();
    assert!(result.failure.is_some() && polls.get() >= 3);
    assert!(!project.join("assets/image.flipbook.ron").exists());
}

#[cfg(feature = "delivery")]
#[test]
fn asset_cook_accepts_only_a_string_preset_and_reports_the_selected_package() {
    use std::fs;
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let id = "0193a100-1111-7000-8000-000000000042";
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .unwrap();
    fs::write(root.join("nara.toml"),format!("[project]\nname='Fixture'\nversion='0.1.0'\n[delivery]\nassets=['{id}']\n[delivery.presets.phone]\ntarget='host'\ntexture_profile='etc2'\n")).unwrap();
    fs::write(
        root.join("assets/test.png"),
        nara_asset::image::encode_rgba8_png(4, 4, &[127; 64]).unwrap(),
    )
    .unwrap();
    fs::write(
        root.join("assets/test.png.meta"),
        format!(r#"AssetMeta(id:"{id}",importer:"nara.image",settings:())"#),
    )
    .unwrap();
    let options = McpOptions {
        trusted: true,
        ..Default::default()
    };
    let mut session = Session::new(root, &options, None);
    session.lifecycle = Lifecycle::Ready;
    for args in [
        json!({"op":"cook","preset":null}),
        json!({"op":"cook","preset":42}),
        json!({"op":"cook","options":{"preset":"phone"}}),
        json!({"op":"plan","preset":"phone"}),
    ] {
        let (_, out) = call(&mut session, "nara_asset", args);
        assert_eq!(out["ok"], false, "{out}");
    }
    let (_, out) = call(
        &mut session,
        "nara_asset",
        json!({"op":"cook","preset":"phone"}),
    );
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(out["export_profile"]["preset"], "phone");
    assert_eq!(out["texture_package"]["required"]["etc2"], true);
    assert_eq!(out["texture_package"]["source"], out["archive"]);
    assert_eq!(
        out["texture_package"]["archive_digest"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
}

#[test]
fn eof_retires_executor_even_when_output_never_returns() {
    struct Stalled(mpsc::Sender<()>, mpsc::Receiver<()>);
    impl Write for Stalled {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let _ = self.0.send(());
            let _ = self.1.recv();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let (entered, writing) = mpsc::channel();
    let (release, stalled) = mpsc::channel();
    let (reader, mut stdin) = io::pipe().unwrap();
    let shutdown = Arc::new(AtomicBool::new(false));
    let flag = shutdown.clone();
    let server = crate::workflow::Completion::spawn("test-server", move || {
        serve_io_with_shutdown(
            Path::new("."),
            &McpOptions::default(),
            None,
            BufReader::new(reader),
            Stalled(entered, stalled),
            flag,
        )
    })
    .unwrap();
    writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":1,"method":"ping"})).unwrap();
    writing.recv_timeout(Duration::from_secs(2)).unwrap();
    writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":2,"method":"ping"})).unwrap();
    drop(stdin);
    let end = Instant::now() + SHUTDOWN_TIMEOUT + Duration::from_secs(1);
    let result = server.wait_until(end).unwrap();
    assert!(shutdown.load(Ordering::Acquire));
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    drop(release);
    // Releasing the stalled write after shutdown must not publish the queued reply.
    assert_eq!(
        writing.recv_timeout(Duration::from_secs(2)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn full_reply_queue_observes_eof_and_preserves_queued_calls() {
    let input = pipeline(vec![lifecycle_call(1, "status")]);
    let (tx, _rx) = mpsc::sync_channel(0);
    let mut schedule = Schedule::default();
    let mut deadline = None;
    schedule.ingest(&input, &mut deadline);
    assert!(deadline.is_some());
    let result = schedule.respond(
        &tx,
        vec![],
        &input,
        &AtomicBool::default(),
        &mut Some(Instant::now()),
    );
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert_eq!(schedule.waiting.len(), 1);
}
