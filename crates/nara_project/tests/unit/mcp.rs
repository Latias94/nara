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
    read_calls(input, send, &AtomicBool::new(false), |_, _| {
        panic!("unexpected rejected request")
    })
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
        read_calls(input, send, &AtomicBool::new(false), |id, error| {
            rpc::send_error(&mut output, &id, error)
        })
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
    read_calls(input, send, &shutdown, |_, _| {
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
fn tool_list_is_exact_and_below_eight_kib() {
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
    assert!(bytes < 8192);
    let (long_id_bytes, _) = request(
        &mut session,
        json!("\u{0001}".repeat(256)),
        "tools/list",
        json!({}),
    );
    assert!(long_id_bytes < 8192, "{long_id_bytes}");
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
    assert_eq!(cancelled["ops"][0]["state"], "cancelled");
    assert!(before.elapsed() < Duration::from_millis(50));
    release.send(()).unwrap();
    assert!(done.recv_timeout(Duration::from_secs(2)).unwrap());
}

#[test]
fn event_cursor_keeps_order_and_recovers_read_only_after_a_partial_write() {
    use crate::workflow::events::DEFAULT_EVENT_SPOOL_CAPACITY;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".nara/session-events.jsonl");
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
    assert!(session.ops.list_ops().is_empty());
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
    assert_eq!(output["status"], "ok", "{output}");
    assert_eq!(output["image"]["width"], 32);
    let (_, output) = call(
        &mut session,
        "nara_asset",
        json!({"op":"probe","path":"bomb.png"}),
    );
    assert_eq!(output["status"], "resource_limit", "{output}");
    assert_eq!(output["ok"], false);
    let (_, output) = call(
        &mut session,
        "nara_inspect",
        json!({"kind":"asset","target":"bomb.png"}),
    );
    assert_eq!(output["status"], "resource_limit", "{output}");
    assert!(!root.join(".nara").exists());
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
                ok: true,
                value: json!({"ok":true,"diagnostics":[]}),
            },
        );
        assert!(!output.ok);
        assert_eq!(output.value["diagnostics"][0]["code"], code);
    }
}
