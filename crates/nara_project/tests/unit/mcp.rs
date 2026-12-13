use super::*;

#[test]
fn cancellation_notification_targets_the_matching_request() {
    let (send, receive) = mpsc::sync_channel(4);
    let input = std::io::Cursor::new(b"\
        {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\"}\n\
        {\"jsonrpc\":\"2.0\",\"id\":\"next\",\"method\":\"tools/call\"}\n\
        {\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":1}}\n");
    read_calls(input, send).unwrap();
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

#[test]
fn repeated_infrastructure_failures_back_off_but_budget_violations_retry() {
    let cancelled = AtomicBool::new(false);
    let control = ToolControl::new(&cancelled, TOOL_TIMEOUT);
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("nara.toml"), "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nscenes = ['0193f300-657f-7000-8000-000000000101']\n[verify.budget]\nmax_entities = 1\n").unwrap();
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
}
