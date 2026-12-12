//! Project-scoped Model Context Protocol over newline-delimited JSON-RPC on stdio.

mod editor;
mod rpc;
mod tools;

use std::{
    collections::BTreeMap,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, BufRead, Write},
    path::Path,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use self::{
    rpc::{Call, RpcError},
    tools::{Tool, ToolOutput},
};

/// Process-level grants. Tool arguments cannot change either grant.
#[derive(Clone, Copy, Debug, Default)]
pub struct McpOptions {
    pub trusted: bool,
    pub editor_ipc: bool,
}

/// Serves a single MCP session until stdin closes. Each reply is flushed to stdout.
/// Editor calls additionally use `NARA_EDITOR_IPC_DIR`, the absolute runtime parent passed to
/// the editor host. The host publishes discovery under its `nara-editor-control` subdirectory.
pub fn serve(project: &Path, options: &McpOptions) -> io::Result<()> {
    serve_io(
        project,
        options,
        None,
        io::stdin().lock(),
        io::stdout().lock(),
    )
}

/// Serves a single MCP session over caller-supplied streams.
///
/// When `editor_ipc_dir` is `Some`, editor tools read the private `nara-editor-control` discovery
/// directory under that absolute runtime parent instead of `NARA_EDITOR_IPC_DIR`.
pub fn serve_io(
    project: &Path,
    options: &McpOptions,
    editor_ipc_dir: Option<&Path>,
    mut input: impl BufRead,
    mut output: impl Write,
) -> io::Result<()> {
    if options.editor_ipc && !options.trusted {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "--editor-ipc requires --trusted",
        ));
    }
    let mut session = Session {
        project,
        options,
        editor_ipc_dir,
        lifecycle: Lifecycle::New,
        cooldowns: BTreeMap::new(),
    };
    let mut line = Vec::new();
    while let Some(fits) = rpc::read_line(&mut input, &mut line)? {
        let call = if fits {
            serde_json::from_slice(&line)
                .map_err(|_| RpcError::new(-32700, "Parse error"))
                .and_then(Call::parse)
        } else {
            Err(RpcError::new(-32600, "Request too large"))
        };
        match call {
            Ok(call) => session.handle(call, &mut output)?,
            Err(error) => rpc::send_error(&mut output, &Value::Null, error)?,
        }
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
enum Lifecycle {
    New,
    Initializing,
    Ready,
}

struct Session<'a> {
    project: &'a Path,
    options: &'a McpOptions,
    editor_ipc_dir: Option<&'a Path>,
    lifecycle: Lifecycle,
    cooldowns: BTreeMap<&'static str, ToolCooldown>,
}

struct ToolCooldown {
    arguments: u64,
    failures: u8,
    retry_at: Instant,
}

impl ToolCooldown {
    fn record(arguments: u64, previous: Option<&Self>, now: Instant) -> Self {
        let failures = previous
            .filter(|state| state.arguments == arguments)
            .map_or(1, |state| (state.failures + 1).min(7));
        let delay = if failures == 1 {
            0
        } else {
            250 * (1 << (failures - 2))
        };
        Self {
            arguments,
            failures,
            retry_at: now + Duration::from_millis(delay),
        }
    }
}

const PROTOCOL_VERSION: &str = "2025-11-25";

#[cfg(test)]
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

#[cfg(test)]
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

impl Session<'_> {
    fn handle(&mut self, call: Call, output: &mut impl Write) -> io::Result<()> {
        let Call { id, method, params } = call;
        if params
            .as_ref()
            .is_some_and(|params| !(params.is_object() || params.is_array()))
        {
            return rpc::send_error(
                output,
                id.as_ref().unwrap_or(&Value::Null),
                RpcError::new(-32602, "Invalid params"),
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
            "tools/list" | "tools/call" if self.lifecycle != Lifecycle::Ready => {
                Err(RpcError::new(-32002, "MCP session is not initialized"))
            }
            "tools/list" => Ok(json!({
                "tools": Tool::ALL.into_iter().filter_map(|tool| tool.definition(self.options)).collect::<Vec<_>>(),
            })),
            "tools/call" => match ToolCall::parse(params) {
                Ok(call) => {
                    let result = self.call_tool(call.tool, call.arguments);
                    return rpc::send_tool(output, &id, call.tool, &result);
                }
                Err(error) => Err(error),
            },
            _ => Err(RpcError::new(-32601, "Method not found")),
        };
        match result {
            Ok(result) => rpc::send_result(output, &id, &result),
            Err(error) => rpc::send_error(output, &id, error),
        }
    }

    fn initialize(&mut self, params: Value) -> Result<Value, RpcError> {
        if self.lifecycle != Lifecycle::New {
            return Err(RpcError::new(-32600, "MCP session is already initialized"));
        }
        let params = serde_json::from_value::<Initialize>(params)
            .map_err(|_| RpcError::new(-32602, "Invalid initialize parameters"))?;
        if params.client_info.name.is_empty() || params.client_info.version.is_empty() {
            return Err(RpcError::new(-32602, "Invalid MCP client identity"));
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

    fn call_tool(&mut self, tool: Tool, arguments: Value) -> ToolOutput {
        if let Some(denial) = tool.access_denial(self.options) {
            return denial;
        }
        let name = tool.name();
        let mut hasher = DefaultHasher::new();
        arguments.hash(&mut hasher);
        let fingerprint = hasher.finish();
        let previous = self.cooldowns.get(name);
        if let Some(previous) = previous.filter(|previous| previous.arguments == fingerprint)
            && let Some(delay) = previous.retry_at.checked_duration_since(Instant::now())
        {
            let millis = (delay.as_millis() + 1) as u64;
            let mut result = ToolOutput::failed(super::diagnostics::Diagnostic::error(
                "nara.mcp.infrastructure_cooldown",
                "mcp",
                format!("{name} can retry in {millis} ms after repeated infrastructure failures."),
            ));
            result.value["retry_after_ms"] = json!(millis);
            return result;
        }
        let result = tool.execute(
            self.project,
            self.editor_ipc_dir,
            self.options.trusted,
            arguments,
        );
        if result.infrastructure_failure() {
            self.cooldowns.insert(
                name,
                ToolCooldown::record(fingerprint, previous, Instant::now()),
            );
        } else if previous.is_some_and(|previous| previous.arguments == fingerprint) {
            self.cooldowns.remove(name);
        }
        result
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

struct ToolCall {
    tool: Tool,
    arguments: Value,
}

impl ToolCall {
    fn parse(params: Value) -> Result<Self, RpcError> {
        #[derive(Deserialize)]
        struct Params {
            name: String,
            #[serde(default)]
            arguments: Option<Value>,
        }

        let params = serde_json::from_value::<Params>(params)
            .map_err(|_| RpcError::new(-32602, "Invalid tools/call parameters"))?;
        let tool = Tool::ALL
            .into_iter()
            .find(|tool| tool.name() == params.name)
            .ok_or_else(|| RpcError::new(-32602, "Unknown tool"))?;
        Ok(Self {
            tool,
            arguments: params.arguments.unwrap_or_else(|| json!({})),
        })
    }
}
