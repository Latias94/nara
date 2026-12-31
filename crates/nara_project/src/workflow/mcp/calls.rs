use super::*;

impl Session<'_> {
    pub(super) fn handle(
        &mut self,
        call: Call,
        cancelled: &AtomicBool,
        shutdown: &AtomicBool,
        output: &mut impl Write,
    ) -> io::Result<()> {
        let Call { id, method, params } = call;
        if params
            .as_ref()
            .is_some_and(|params| !(params.is_object() || params.is_array()))
        {
            return rpc::send_error(
                output,
                id.as_ref().unwrap_or(&Value::Null),
                RpcError::new(RpcCode::InvalidParams, "Invalid params"),
            );
        }
        let Some(id) = id else {
            if method == "notifications/initialized" && self.lifecycle == Lifecycle::Initializing {
                self.lifecycle = Lifecycle::Ready;
            }
            return Ok(());
        };

        let params = params.unwrap_or(Value::Null);
        let result = match method.as_str() {
            "initialize" => self.initialize(params),
            "ping" => Ok(json!({})),
            "tools/list" | "tools/call" if self.lifecycle != Lifecycle::Ready => Err(
                RpcError::new(RpcCode::NotInitialized, "MCP session is not initialized"),
            ),
            "tools/list" => Ok(json!({
                "tools": Tool::ALL.into_iter().map(|tool| tool.definition(self.options)).collect::<Vec<_>>(),
            })),
            "tools/call" => match ToolCall::parse(params) {
                Ok(mut call) => {
                    let mut control = ToolControl::new(cancelled, TOOL_TIMEOUT);
                    control.shutdown = Some(shutdown);
                    let detail = call.take_detail();
                    let perf = call.arguments["view"] == "perf";
                    let causal = rpc::causal_call(call.tool, &call.arguments);
                    let cap = rpc::call_cap(matches!(detail, Ok(true)), causal);
                    let mut result = match detail {
                        Ok(_) => self.call_tool(call.tool, call.arguments, &control),
                        Err(output) => output,
                    };
                    match call.tool {
                        Tool::Observe if causal => {
                            rpc::fit_causal(&id, &mut result, &self.ops, cap)
                        }
                        Tool::Observe if perf => rpc::fit_perf(&id, &mut result, cap),
                        Tool::Events => control::fit_events(&id, &mut result, cap),
                        Tool::Read => rpc::fit_report_page(&id, &mut result, cap),
                        _ => {}
                    }
                    return rpc::send_tool(output, &id, call.tool, &result, &self.ops, cap);
                }
                Err(error) => Err(error),
            },
            _ => Err(RpcError::new(RpcCode::MethodNotFound, "Method not found")),
        };
        match result {
            Ok(result) => rpc::send_result(output, &id, &result),
            Err(error) => rpc::send_error(output, &id, error),
        }
    }

    fn initialize(&mut self, params: Value) -> Result<Value, RpcError> {
        if self.lifecycle != Lifecycle::New {
            return Err(RpcError::new(
                RpcCode::InvalidRequest,
                "MCP session is already initialized",
            ));
        }
        let params = serde_json::from_value::<Initialize>(params)
            .map_err(|_| RpcError::new(RpcCode::InvalidParams, "Invalid initialize parameters"))?;
        if params.client_info.name.is_empty() || params.client_info.version.is_empty() {
            return Err(RpcError::new(
                RpcCode::InvalidParams,
                "Invalid MCP client identity",
            ));
        }
        // MCP negotiation returns a supported version when the requested version is unknown.
        let protocol_version = match params.protocol_version.as_str() {
            "2025-06-18" => "2025-06-18",
            _ => PROTOCOL_VERSION,
        };
        self.lifecycle = Lifecycle::Initializing;
        Ok(json!({
            "protocolVersion": protocol_version,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "nara", "version": env!("CARGO_PKG_VERSION") },
        }))
    }

    pub(super) fn record_outcome(&self, tool: Tool, args: &Value, result: &ToolOutput) {
        if matches!(tool, Tool::Events | Tool::Read | Tool::Find)
            || (tool == Tool::Session && args["op"] == "status")
        {
            return;
        }
        if let Some(channel) =
            event_channel(tool, args).or_else(|| (!result.ok).then_some(EventChannel::Lifecycle))
        {
            record_outcome(
                &self.spool,
                channel,
                if matches!(tool, Tool::Run | Tool::Observe) {
                    tool.name()
                } else {
                    args["op"].as_str().unwrap_or(tool.name())
                },
                result,
            );
        }
    }

    pub(super) fn check_cooldown(&self, tool: Tool, arguments: &Value) -> Result<u64, ToolOutput> {
        let name = tool.name();
        let mut hasher = DefaultHasher::new();
        arguments.hash(&mut hasher);
        let fingerprint = hasher.finish();
        let previous = self.cooldowns.get(name);
        if let Some(previous) = previous.filter(|previous| previous.arguments == fingerprint)
            && let Some(delay) = previous.retry_at.checked_duration_since(Instant::now())
        {
            let millis = (delay.as_millis() + 1) as u64;
            let mut result = ToolOutput::failed(Diagnostic::error(
                "nara.mcp.infrastructure_cooldown",
                "mcp",
                format!("{name} can retry in {millis} ms after repeated infrastructure failures."),
            ));
            result.value["retry_after_ms"] = json!(millis);
            return Err(result);
        }
        Ok(fingerprint)
    }

    pub(super) fn call_tool(
        &mut self,
        tool: Tool,
        mut arguments: Value,
        control: &ToolControl<'_>,
    ) -> ToolOutput {
        if let Some(interrupted) = control.stop_before_tool(tool) {
            return interrupted;
        }
        if !arguments.is_object() {
            return ToolOutput::invalid("Tool arguments must be a JSON object");
        }
        let async_flag = match async_mode(tool, &arguments) {
            Ok(flag) => flag,
            Err(error) => return error,
        };
        tools::take(&mut arguments, "async");
        if let Some(denial) = tool.access_denial(self.options, &arguments) {
            self.record_outcome(tool, &arguments, &denial);
            return denial;
        }
        let control_result = match tool {
            Tool::Session => Some(self.session_action(arguments.clone())),
            Tool::Events => Some(self.event_page(arguments.clone())),
            Tool::Read if arguments.get("proposal_id").is_none() => {
                Some(self.read_report(arguments.clone()))
            }
            Tool::Edit
                if arguments["op"] != "submit_proposal"
                    && arguments.get("proposal_id").is_none() =>
            {
                Some(
                    self.edits
                        .execute(self.project, self.editor_ipc_dir, arguments.clone()),
                )
            }
            Tool::Checkpoint if arguments["op"] != "replay" && async_flag => {
                return self.async_checkpoint(arguments);
            }
            _ if self.uses_game(tool, &arguments)
                || (tool == Tool::Capture && arguments["mode"] == "live") =>
            {
                Some(self.managed_command(tool, &arguments, control))
            }
            _ => None,
        };
        if let Some(result) = control_result {
            self.record_outcome(tool, &arguments, &result);
            return result;
        }
        if async_flag {
            let project = self.project.to_path_buf();
            let options = *self.options;
            let editor_dir = self.editor_ipc_dir.map(Path::to_path_buf);
            let channel = event_channel(tool, &arguments).unwrap_or(EventChannel::Lifecycle);
            let selector = match tool {
                Tool::Verify => "suite",
                Tool::Capture => "mode",
                _ => "op",
            };
            let kind = arguments[selector]
                .as_str()
                .filter(|text| text.len() <= 32)
                .map_or_else(
                    || tool.name().to_owned(),
                    |op| format!("{}:{op}", tool.name()),
                );
            return self.background(kind, channel, move |control| {
                tool.execute(
                    &project,
                    &options,
                    editor_dir.as_deref(),
                    arguments,
                    control,
                )
            });
        }
        let fingerprint = match self.check_cooldown(tool, &arguments) {
            Ok(key) => key,
            Err(result) => return result,
        };
        let channel = event_channel(tool, &arguments);
        let tool_control = ToolControl {
            events: Some(&self.spool),
            ..ToolControl::new(control.cancelled, control.timeout)
        };
        let tool_control = ToolControl {
            shutdown: control.shutdown,
            deadline: control.deadline,
            ..tool_control
        };
        let result = tool.execute(
            self.project,
            self.options,
            self.editor_ipc_dir,
            arguments,
            &tool_control,
        );
        self.finish_call(tool, channel, Some(fingerprint), &result);
        result
    }
    pub(super) fn finish_call(
        &mut self,
        tool: Tool,
        channel: Option<EventChannel>,
        fingerprint: Option<u64>,
        result: &ToolOutput,
    ) {
        if let Some(channel) = channel.or_else(|| (!result.ok).then_some(EventChannel::Lifecycle)) {
            record_outcome(&self.spool, channel, tool.name(), result);
        }
        let Some(fingerprint) = fingerprint else {
            return;
        };
        let name = tool.name();
        let previous = self.cooldowns.get(name);
        if result.infrastructure_failure() {
            self.cooldowns.insert(
                name,
                ToolCooldown::record(fingerprint, previous, Instant::now()),
            );
        } else if previous.is_some_and(|previous| previous.arguments == fingerprint) {
            self.cooldowns.remove(name);
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Initialize {
    protocol_version: String,
    #[serde(rename = "capabilities")]
    _capabilities: Map<String, Value>,
    client_info: ClientInfo,
}

#[derive(Deserialize)]
struct ClientInfo {
    name: String,
    version: String,
}

pub(super) struct ToolCall {
    pub(super) tool: Tool,
    pub(super) arguments: Value,
}

impl ToolCall {
    pub(super) fn take_detail(&mut self) -> Result<bool, ToolOutput> {
        let detail = arguments::take(&mut self.arguments, "detail");
        match detail.as_str() {
            Some("focused") => Ok(true),
            Some("summary") => Ok(false),
            None if detail.is_null() => Ok(false),
            _ => Err(ToolOutput::invalid("detail must be summary or focused")),
        }
    }

    pub(super) fn parse(params: Value) -> Result<Self, RpcError> {
        #[derive(Deserialize)]
        struct Params {
            name: String,
            #[serde(default)]
            arguments: Option<Value>,
        }

        let params = serde_json::from_value::<Params>(params)
            .map_err(|_| RpcError::new(RpcCode::InvalidParams, "Invalid tools/call parameters"))?;
        let tool = Tool::ALL
            .into_iter()
            .find(|tool| tool.name() == params.name)
            .ok_or_else(|| RpcError::new(RpcCode::InvalidParams, "Unknown tool"))?;
        let arguments = params.arguments.unwrap_or_else(|| json!({}));
        if arguments::optional_bool(&arguments, "async").is_err() {
            return Err(RpcError::new(
                RpcCode::InvalidParams,
                "async must be a boolean",
            ));
        }
        Ok(Self { tool, arguments })
    }
}
pub(super) fn async_mode(tool: Tool, args: &Value) -> Result<bool, ToolOutput> {
    let requested = arguments::optional_bool(args, "async")?.unwrap_or_default();
    if requested
        && !matches!(
            tool,
            Tool::Asset | Tool::Capture | Tool::Verify | Tool::Checkpoint
        )
    {
        return Err(ToolOutput::invalid("This tool does not accept async"));
    }
    Ok(requested)
}

pub(super) fn should_run_non_blocking(tool: Tool, args: &Value) -> bool {
    match tool {
        Tool::Read => args.get("proposal_id").is_some(),
        Tool::Edit => {
            args["op"] == "submit_proposal"
                || args.get("proposal_id").is_some()
                || args["op"] == "commit"
        }
        Tool::Session | Tool::Events => false,
        Tool::Capture => args["mode"] != "live",
        _ => true,
    }
}

pub(super) fn event_channel(tool: Tool, args: &Value) -> Option<EventChannel> {
    match tool {
        Tool::Asset
            if matches!(
                args["op"].as_str(),
                Some("cook" | "bake_lighting" | "schema_refresh")
            ) =>
        {
            Some(EventChannel::BuildStage)
        }
        Tool::Asset => Some(EventChannel::Asset),
        Tool::Inspect if matches!(args["kind"].as_str(), Some("asset" | "probe" | "plan")) => {
            Some(EventChannel::Asset)
        }
        Tool::Verify | Tool::Checkpoint => Some(EventChannel::Runtime),
        Tool::Session | Tool::Capture => Some(EventChannel::Lifecycle),
        _ => None,
    }
}
