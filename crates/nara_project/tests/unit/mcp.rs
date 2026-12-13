use super::*;

#[test]
fn untrusted_calls_are_rejected_before_tool_execution() {
    let options = McpOptions::default();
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
            let result = session.call_tool(tool, json!({}));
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
        let reply = session.call_tool(Tool::Verify, args.clone());
        assert_eq!(
            reply.value["diagnostics"][0]["code"],
            "nara.verify.budget_helper_io"
        );
    }
    let reply = session.call_tool(Tool::Verify, args);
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
        );
        assert_eq!(
            reply.value["diagnostics"][0]["code"],
            "nara.verify.budget_exceeded"
        );
    }
}
