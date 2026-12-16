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
    let mut session = Session {
        project: root,
        options: &options,
        editor_ipc_dir: None,
        lifecycle: Lifecycle::Ready,
        cooldowns: BTreeMap::new(),
    };
    let input = io::Cursor::new(b"\
        {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"nara_check\",\"arguments\":{\"fix_sidecars\":true}}}\n\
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
        reply["result"]["structuredContent"]["diagnostics"][0]["code"],
        "nara.mcp.cancelled"
    );
    assert!(!root.join("assets/ordinary.bin.meta").exists());

    #[cfg(feature = "delivery")]
    {
        let control = ToolControl::new(&shutdown, TOOL_TIMEOUT);
        session.call_tool(Tool::Check, json!({"fix_sidecars":true}), &control);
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

#[test]
fn untrusted_calls_are_rejected_before_tool_execution() {
    let options = McpOptions::default();
    let cancelled = AtomicBool::new(false);
    let control = ToolControl::new(&cancelled, TOOL_TIMEOUT);
    let mut session = Session {
        project: Path::new("unopened-project"),
        options: &options,
        editor_ipc_dir: None,
        lifecycle: Lifecycle::Ready,
        cooldowns: BTreeMap::new(),
    };
    for tool in [
        Tool::SchemaRefresh,
        Tool::Shot,
        Tool::Cook,
        Tool::BakeLighting,
        Tool::SubmitProposal,
        Tool::ProposalStatus,
        Tool::LiveSnapshot,
    ] {
        for _ in 0..4 {
            let result = session.call_tool(tool, json!({}), &control);
            assert!(!result.ok);
            assert_eq!(
                result.value["diagnostics"][0]["code"],
                "nara.mcp.trust_required"
            );
        }
    }
}

#[cfg(feature = "delivery")]
#[test]
fn bake_lighting_input_schema_matches_options() {
    use nara_bake_lighting::{BakeLightingMode, BakeLightingOptions};

    let definition = Tool::BakeLighting
        .definition(&McpOptions::default())
        .unwrap();
    let schema = &definition["inputSchema"];
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["required"], json!([]));
    let args = json!({
        "scene": "level.scene.ron",
        "samples": 1,
        "bounces": 0,
        "atlas_size": 64,
        "output_dir": "baked",
        "mode": "mixed_shadowmask",
        "directional_lightmaps": true,
        "include_direct": false,
        "pin_baked": true,
        "dry_run": false,
    });
    let properties = schema["properties"].as_object().unwrap();
    assert!(properties.keys().eq(args.as_object().unwrap().keys()));
    for (name, value) in args.as_object().unwrap() {
        let expected = if value.is_boolean() {
            "boolean"
        } else if value.is_u64() {
            "integer"
        } else {
            "string"
        };
        assert_eq!(properties[name]["type"], expected, "{name}");
    }
    assert_eq!(
        properties["mode"]["enum"],
        json!(["indirect", "static", "mixed_shadowmask"])
    );
    let parsed: BakeLightingOptions = serde_json::from_value(args).unwrap();
    assert!(parsed.pin_baked && parsed.directional_lightmaps);
    assert_eq!(parsed.mode, BakeLightingMode::MixedShadowmask);

    let defaults: BakeLightingOptions = serde_json::from_value(json!({})).unwrap();
    let expected = json!({
        "samples": defaults.samples,
        "bounces": defaults.bounces,
        "atlas_size": defaults.atlas_size,
        "mode": defaults.mode,
        "directional_lightmaps": defaults.directional_lightmaps,
        "include_direct": defaults.include_direct,
        "pin_baked": defaults.pin_baked,
        "dry_run": defaults.dry_run,
    });
    for (name, value) in expected.as_object().unwrap() {
        assert_eq!(&properties[name]["default"], value, "{name}");
    }
}

#[test]
fn shot_schema_declares_require_gi() {
    let schema = Tool::Shot.definition(&McpOptions::default()).unwrap();
    let properties = schema["inputSchema"]["properties"].as_object().unwrap();
    assert_eq!(properties["require_gi"]["type"], "boolean");
    assert_eq!(properties["require_gi"]["default"], false);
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
    let mut session = Session {
        project: project.path(),
        options: &options,
        editor_ipc_dir: None,
        lifecycle: Lifecycle::Ready,
        cooldowns: BTreeMap::new(),
    };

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
    let schema = Tool::Verify.definition(&options).unwrap();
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
    let mut session = Session {
        project: Path::new("missing-project"),
        options: &options,
        editor_ipc_dir: None,
        lifecycle: Lifecycle::Ready,
        cooldowns: BTreeMap::new(),
    };
    for mode in ["indirect", "mixed_shadowmask"] {
        let report = session.call_tool(
            Tool::BakeLighting,
            json!({"mode": mode, "include_direct": true}),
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
            Tool::InspectProject,
            ToolOutput {
                ok: true,
                value: json!({"ok":true,"diagnostics":[]}),
            },
        );
        assert!(!output.ok);
        assert_eq!(output.value["diagnostics"][0]["code"], code);
    }
}
