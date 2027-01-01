use super::*;

pub(super) fn rpc_error(error: DevSessionError, unknown: bool) -> (ToolOutput, bool) {
    use DevSessionError as E;
    let (code, dead) = match &error {
        E::RuntimeRejected { code, .. } => (
            match code.as_str() {
                "budget_too_small"
                | "fault_injection_unavailable"
                | "invalid_causal_query"
                | "invalid_fault_arguments"
                | "application_suspended"
                | "invalid_synthetic_input"
                | "synthetic_input_unavailable"
                | "invalid_run"
                | "invalid_resume"
                | "resume_requires_authority"
                | "fence_mismatch"
                | "unsupported_patch"
                | "unsupported_sync"
                | "busy"
                | "lease_required"
                | "invalid_request"
                | "unsupported_view"
                | "observe_failed"
                | "response_too_large"
                | "runtime_scope"
                | "runtime_fault"
                | "condition_failed"
                | "interrupted"
                | "history_unavailable"
                | "step_failed"
                | "step_rejected"
                | "replay_failed" => code.as_str(),
                _ => "request_rejected",
            },
            false,
        ),
        E::Rejected(_) => ("request_rejected", false),
        E::InvalidSpec(_) => ("invalid_arguments", false),
        E::LeaseRequired => ("lease_required", false),
        E::ControlTimedOut | E::StartupTimedOut(_) => ("nara.mcp.timeout", false),
        E::Cancelled => ("nara.mcp.cancelled", false),
        E::Closed | E::ExitedEarly(_) => ("session_closed", true),
        E::Io(_) => ("session_transport", false),
        E::UnsupportedTakeover { .. } => ("unsupported_takeover", true),
    };
    let mut out = ToolOutput::error(
        code,
        if unknown {
            "No mutation receipt. Check the outcome before retrying."
        } else {
            "Session request failed."
        },
    );
    if unknown {
        out.value["outcome_unknown"] = json!(true);
        out = out.executed(crate::workflow::operation::Execution::unknown());
    }
    (out, dead || unknown)
}

pub(super) fn launch(
    project: PathBuf,
    mode: DevLaunchMode,
    existing: Option<(PathBuf, Arc<PlayArtifacts>)>,
    control: &ToolControl<'_>,
    send: &mpsc::SyncSender<Game>,
) -> ToolOutput {
    let (executable, artifacts) = match existing {
        Some(existing) => existing,
        None => {
            let package = match CargoPackage::read(&project) {
                Ok(package) => package,
                Err(error) => return ToolOutput::failed(Diagnostic::from(&error)),
            };
            let binary = package.default_binary();
            let features = package.supervised_features(binary);
            let artifacts = match PlayArtifacts::create_in(&project) {
                Ok(artifacts) => Arc::new(artifacts),
                Err(error) => return session_error(error),
            };
            let request = BuildRequest {
                features: &features,
                artifact_directory: Some(artifacts.path()),
                ..BuildRequest::new(&project, package.name(), binary)
            };
            match build_interruptible(
                &request,
                ProjectTrust::Trusted,
                || control.stop(),
                |event| tools::build_event(control, event),
            ) {
                Ok(executable) => (executable, artifacts),
                Err(error) => return ToolOutput::failed(Diagnostic::from(&error)),
            }
        }
    };
    if let Some(result) = control.stop_before_tool(Tool::Session) {
        return result;
    }
    let spec = DevSessionSpec {
        executable: executable.clone(),
        args: Vec::new(),
        working_dir: project,
        launch: DevLaunchConfig::new(mode),
        startup_timeout: Duration::from_secs(10),
        extra_env: Vec::new(),
    };
    let deadline = Instant::now() + spec.startup_timeout;
    let mut host = match DevSession::spawn_guarded(
        spec,
        "nara-mcp",
        || control.stop(),
        Some(Box::new(Arc::clone(&artifacts))),
    ) {
        Ok(host) => host,
        Err(error) => return session_error(error),
    };
    let paused = match host.observe_state_until(deadline, || control.stop()) {
        Ok(status) => status.stamp.paused,
        Err(error) => return session_error(error),
    };
    let readiness = host.last_readiness();
    if let Some(result) = control.stop_before_tool(Tool::Session) {
        return result;
    }
    let Some(spool) = control.events else {
        return inactive();
    };
    let host = Arc::new(std::sync::Mutex::new(host));
    if send
        .send(Game {
            host,
            spool: spool.clone(),
            mode,
            executable,
            artifacts,
            paused,
            control_gen: 0,
        })
        .is_err()
    {
        return inactive();
    }
    ToolOutput::report(
        &json!({"state": if paused { "paused" } else { "running" }, "readiness": readiness}),
        &[],
    )
}

pub(super) fn session_error(error: impl Into<DevSessionError>) -> ToolOutput {
    rpc_error(error.into(), false).0
}

pub(super) fn pause_game(
    game: &mut Game,
    pause: bool,
    cancel: impl Fn() -> bool,
) -> (ToolOutput, bool) {
    let paused = {
        let mut host = match game.host() {
            Ok(host) => host,
            Err(error) => return rpc_error(error, true),
        };
        match host.set_pause_cancellable(pause, cancel) {
            Ok(paused) => paused,
            Err(error) => return rpc_error(error, host.outcome_unknown()),
        }
    };
    game.control_gen += 1;
    game.paused = paused;
    (
        ToolOutput::report(
            &json!({ "state": if paused { "paused" } else { "running" } }),
            &[],
        ),
        false,
    )
}

pub(in crate::workflow::mcp) fn execute_game_rpc(
    game: &mut Game,
    tool: Tool,
    args: &Value,
    cancel: impl Fn() -> bool,
) -> (ToolOutput, bool) {
    if tool == Tool::Session {
        let Ok(args) = serde_json::from_value::<SessionArgs>(args.clone()) else {
            return (ToolOutput::invalid("Invalid session arguments"), false);
        };
        return pause_game(game, matches!(args.op, SessionOp::Pause), cancel);
    }
    match game.host() {
        Ok(mut host) => execute_rpc(&mut host, &game.spool, tool, args, cancel),
        Err(error) => rpc_error(error, true),
    }
}

pub(in crate::workflow::mcp) fn execute_rpc(
    host: &mut DevSession,
    spool: &EventSpool,
    tool: Tool,
    args: &Value,
    cancel: impl Fn() -> bool,
) -> (ToolOutput, bool) {
    let method = tool.name().trim_start_matches("nara_");
    let result = host.command_cancellable(method, args.clone(), cancel);
    let _ = host.drain_events(spool);
    match result {
        Ok(mut outcome) => {
            if tool == Tool::Run {
                // Gameplay replay arguments belong to the recording transport, not diagnostic storage.
                if let Some(records) = outcome.value["replay_records"].as_array_mut() {
                    for record in records {
                        record["args"] = json!({});
                    }
                }
                if let Some(inputs) = outcome.value["input_receipts"].as_array_mut() {
                    for input in inputs {
                        input["detail"] = Value::Null;
                    }
                }
                if let Some(actions) = outcome.value["action_receipts"].as_array_mut() {
                    for receipt in actions {
                        receipt["error"] = Value::Null;
                        let value = &mut receipt["value"];
                        if value.is_object() {
                            nara_dev_protocol::session_rpc::project_causal(value);
                        } else if !value.is_number() && !value.is_boolean() {
                            *value = Value::Null;
                        }
                    }
                }
                if !outcome.ok {
                    outcome.message = Some("Run failed".into());
                }
            }
            let diagnostic = outcome
                .error_code
                .map(|code| Diagnostic::error(code, method, outcome.message.unwrap_or_default()));
            let mut output = ToolOutput::report(&outcome.value, diagnostic.as_slice());
            if let Some(execution) = outcome.execution {
                output = output.executed(execution);
            }
            (output, false)
        }
        Err(error) => rpc_error(error, host.outcome_unknown()),
    }
}
