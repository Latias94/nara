//! Project-scoped Model Context Protocol over newline-delimited JSON-RPC on stdio.

mod control;
mod editor;
mod rpc;
mod tools;

use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, BufRead, BufReader, Write},
    panic::resume_unwind,
    path::Path,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use self::{
    rpc::{Call, RpcError},
    tools::{Tool, ToolOutput},
};
use super::{
    diagnostics::Diagnostic,
    events::{EventChannel, EventLevel, EventSpool, EventStamp},
    ops::BackgroundOpManager,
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
        BufReader::new(io::stdin()),
        io::stdout().lock(),
    )
}

/// Serves a single MCP session over caller-supplied streams.
/// On an output error the session returns immediately and signals shutdown. The input thread
/// can outlive the session until its current blocking read completes.
///
/// When `editor_ipc_dir` is `Some`, editor tools read the private `nara-editor-control` discovery
/// directory under that absolute runtime parent instead of `NARA_EDITOR_IPC_DIR`.
pub fn serve_io(
    project: &Path,
    options: &McpOptions,
    editor_ipc_dir: Option<&Path>,
    input: impl BufRead + Send + 'static,
    mut output: impl Write,
) -> io::Result<()> {
    if options.editor_ipc && !options.trusted {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "--editor-ipc requires --trusted",
        ));
    }
    let (send, receive) = mpsc::sync_channel(REQUEST_QUEUE_CAPACITY);
    let (reply, replies) = mpsc::sync_channel(REPLY_QUEUE_CAPACITY);
    let reply = Arc::new(reply);
    let shutdown = Arc::new(AtomicBool::new(false));
    let _shutdown = ShutdownOnDrop(Arc::clone(&shutdown));
    let reader_shutdown = Arc::clone(&shutdown);
    // The input reader cannot keep the reply stream open after the session executor exits.
    let rejected = Arc::downgrade(&reply);
    let reader = thread::Builder::new()
        .name("nara-mcp-input".into())
        .spawn(move || {
            read_calls(input, send, &reader_shutdown, |id, error| {
                let Some(rejected) = rejected.upgrade() else {
                    return Err(io::ErrorKind::BrokenPipe.into());
                };
                rejected
                    .try_send(Reply::Rejected(id, error))
                    .map_err(|error| {
                        match error {
                            mpsc::TrySendError::Full(_) => {
                                // Stop reading and drop the request sender. The executor
                                // still owes replies for all previously accepted calls.
                                io::Error::new(io::ErrorKind::WouldBlock, "MCP reply queue is full")
                            }
                            mpsc::TrySendError::Disconnected(_) => {
                                reader_shutdown.store(true, Ordering::Relaxed);
                                io::ErrorKind::BrokenPipe.into()
                            }
                        }
                    })
            })
        })?;
    let project = project.to_path_buf();
    let options = *options;
    let editor_ipc_dir = editor_ipc_dir.map(Path::to_path_buf);
    let executor = thread::Builder::new()
        .name("nara-mcp-session".into())
        .spawn(move || -> io::Result<()> {
            let shutdown = ShutdownOnDrop(shutdown);
            let mut session = Session::new(&project, &options, editor_ipc_dir.as_deref());
            let mut active: Option<InFlightCall> = None;
            let mut deferred = VecDeque::<IncomingCall>::new();
            let mut input_open = true;
            while !shutdown.0.load(Ordering::Relaxed) {
                if let Some(job) = active.as_mut() {
                    if let Ok(finished) = job.done.try_recv() {
                        let job = active.take().unwrap();
                        if let Some(handle) = job.handle {
                            let _ = handle.join();
                        }
                        let mut bytes = Vec::new();
                        session.complete_in_flight(job.meta, finished, &mut bytes)?;
                        if !bytes.is_empty() && reply.send(Reply::Encoded(bytes)).is_err() {
                            break;
                        }
                        continue;
                    }
                    if input_open {
                        match receive.recv_timeout(Duration::from_millis(10)) {
                            Ok(incoming) => {
                                if is_fast_control_call(&incoming.0) {
                                    let cancels_sync = incoming.0.as_ref().is_ok_and(|call| {
                                        call.method == "tools/call"
                                            && call.params.as_ref().is_some_and(|p| {
                                                p["name"] == "nara_session"
                                                    && matches!(
                                                        p["arguments"]["op"].as_str(),
                                                        Some("stop")
                                                    )
                                                    || (p["name"] == "nara_session"
                                                        && p["arguments"]["op"] == "cancel"
                                                        && p["arguments"]["op_id"].is_null())
                                            })
                                    });
                                    if cancels_sync {
                                        job.cancelled.store(true, Ordering::Release);
                                    }
                                    let mut bytes = Vec::new();
                                    match incoming.0 {
                                        Ok(call) => session.handle(
                                            call,
                                            &incoming.1,
                                            &shutdown.0,
                                            &mut bytes,
                                        )?,
                                        Err(error) => {
                                            rpc::send_error(&mut bytes, &Value::Null, error)?
                                        }
                                    }
                                    if !bytes.is_empty()
                                        && reply.send(Reply::Encoded(bytes)).is_err()
                                    {
                                        break;
                                    }
                                } else {
                                    deferred.push_back(incoming);
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => input_open = false,
                        }
                    } else {
                        match job.done.recv_timeout(Duration::from_millis(10)) {
                            Ok(finished) => {
                                let job = active.take().unwrap();
                                if let Some(handle) = job.handle {
                                    let _ = handle.join();
                                }
                                let mut bytes = Vec::new();
                                session.complete_in_flight(job.meta, finished, &mut bytes)?;
                                if !bytes.is_empty() && reply.send(Reply::Encoded(bytes)).is_err() {
                                    break;
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => {
                                let job = active.take().unwrap();
                                if let Some(handle) = job.handle {
                                    let _ = handle.join();
                                }
                            }
                        }
                    }
                    continue;
                }

                let incoming = if let Some(queued) = deferred.pop_front() {
                    queued
                } else if input_open {
                    match receive.recv_timeout(Duration::from_millis(100)) {
                        Ok(request) => request,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    break;
                };
                if shutdown.0.load(Ordering::Relaxed) {
                    break;
                }
                let (call, cancelled) = incoming;
                let mut bytes = Vec::new();
                match call {
                    Ok(call) => {
                        active =
                            session.handle_or_spawn(call, &cancelled, &shutdown.0, &mut bytes)?;
                    }
                    Err(error) => rpc::send_error(&mut bytes, &Value::Null, error)?,
                }
                if !bytes.is_empty() && reply.send(Reply::Encoded(bytes)).is_err() {
                    break;
                }
            }
            if let Some(job) = active.take() {
                job.cancelled.store(true, Ordering::Release);
                if let Some(handle) = job.handle {
                    let _ = handle.join();
                }
            }
            Ok(())
        })?;
    let mut write_error = None;
    for reply in replies {
        let step = match reply {
            Reply::Encoded(bytes) => output.write_all(&bytes).and_then(|()| output.flush()),
            Reply::Rejected(id, error) => rpc::send_error(&mut output, &id, error),
        };
        if let Err(error) = step {
            write_error = Some(error);
            break;
        }
    }
    // Join the executor so it always signals background cancellation, even on a pipe failure.
    _shutdown.0.store(true, Ordering::Relaxed);
    let executor_result = match executor.join() {
        Ok(result) => result,
        Err(panic) => resume_unwind(panic),
    };
    if let Some(error) = write_error {
        return Err(error);
    }
    executor_result?;
    reader
        .join()
        .map_err(|_| io::Error::other("MCP input reader panicked"))?
}

// Keep ordinary pipelined bursts in executor order even if the reader runs first.
// Both queues stay bounded, with overload and cancellation handled by the reader.
const REQUEST_QUEUE_CAPACITY: usize = 64;
const REPLY_QUEUE_CAPACITY: usize = 64;

struct ShutdownOnDrop(Arc<AtomicBool>);

impl Drop for ShutdownOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

enum Reply {
    Encoded(Vec<u8>),
    Rejected(Value, RpcError),
}

struct InFlightMeta {
    id: Value,
    tool: Tool,
    cap: usize,
    fingerprint: Option<u64>,
    channel: Option<EventChannel>,
}

enum InFlightResult {
    Tool(ToolOutput),
    Run(ToolOutput, Option<Box<control::Game>>),
}

struct InFlightCall {
    meta: InFlightMeta,
    cancelled: Arc<AtomicBool>,
    done: mpsc::Receiver<InFlightResult>,
    handle: Option<thread::JoinHandle<()>>,
}

fn is_fast_control_call(call: &Result<Call, RpcError>) -> bool {
    let Ok(call) = call else {
        return true;
    };
    match call.method.as_str() {
        "ping" | "tools/list" => true,
        "tools/call" => {
            let Some(params) = call.params.as_ref() else {
                return false;
            };
            let args = params.get("arguments");
            match params["name"].as_str() {
                Some("nara_events") => true,
                Some("nara_read") => args.is_none_or(|a| a.get("proposal_id").is_none()),
                Some("nara_session") => args.is_some_and(|a| {
                    matches!(a["op"].as_str(), Some("status" | "cancel" | "stop"))
                }),
                _ => false,
            }
        }
        _ => false,
    }
}

type IncomingCall = (Result<Call, RpcError>, Arc<AtomicBool>);

fn read_calls(
    mut input: impl BufRead,
    send: mpsc::SyncSender<IncomingCall>,
    shutdown: &AtomicBool,
    mut reject: impl FnMut(Value, RpcError) -> io::Result<()>,
) -> io::Result<()> {
    let mut pending = HashMap::<Value, Weak<AtomicBool>>::new();
    let mut line = Vec::new();
    while !shutdown.load(Ordering::Relaxed)
        && let Some(fits) = rpc::read_line(&mut input, &mut line)?
    {
        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        let call = if fits {
            serde_json::from_slice(&line)
                .map_err(|_| RpcError::new(-32700, "Parse error"))
                .and_then(Call::parse)
        } else {
            Err(RpcError::new(-32600, "Request too large"))
        };
        if let Ok(call) = &call
            && call.id.is_none()
            && call.method == "notifications/cancelled"
        {
            if let Some(flag) = call
                .params
                .as_ref()
                .and_then(|params| params.get("requestId"))
                .and_then(|id| pending.get(id))
                .and_then(Weak::upgrade)
            {
                flag.store(true, Ordering::Relaxed);
            }
            continue;
        }
        let tool_id = call
            .as_ref()
            .ok()
            .filter(|call| call.method == "tools/call")
            .and_then(|call| call.id.clone());
        let cancelled = Arc::new(AtomicBool::new(false));
        match send.try_send((call, Arc::clone(&cancelled))) {
            Ok(()) if let Some(id) = tool_id => {
                pending.retain(|_, flag| flag.strong_count() > 0);
                pending.insert(id, Arc::downgrade(&cancelled));
            }
            Ok(()) => {}
            Err(mpsc::TrySendError::Disconnected(_)) => break,
            Err(mpsc::TrySendError::Full((call, _))) => match call {
                Ok(call) => {
                    if let Some(id) = call.id {
                        reject(
                            id,
                            RpcError::new(-32001, "MCP request queue is full. Retry later."),
                        )?;
                    }
                }
                Err(error) => reject(Value::Null, error)?,
            },
        }
    }
    Ok(())
}

const TOOL_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Copy)]
enum ToolInterruption {
    Cancelled,
    TimedOut,
}

struct ToolControl<'a> {
    cancelled: &'a AtomicBool,
    shutdown: Option<&'a AtomicBool>,
    deadline: Instant,
    timeout: Duration,
    interruption: Cell<Option<ToolInterruption>>,
    events: Option<&'a EventSpool>,
}

impl<'a> ToolControl<'a> {
    fn new(cancelled: &'a AtomicBool, timeout: Duration) -> Self {
        Self {
            cancelled,
            shutdown: None,
            timeout,
            deadline: Instant::now() + timeout,
            interruption: Cell::new(None),
            events: None,
        }
    }

    #[cfg(feature = "delivery")]
    fn with_timeout(&self, timeout: Duration) -> Self {
        Self {
            shutdown: self.shutdown,
            events: self.events,
            ..Self::new(self.cancelled, timeout)
        }
    }

    fn event(&self, channel: EventChannel, level: EventLevel, message: &str) {
        if let Some(spool) = self.events {
            record(spool, channel, level, message);
        }
    }

    fn stop(&self) -> bool {
        if self.interruption.get().is_none() {
            if self.cancelled.load(Ordering::Relaxed)
                || self
                    .shutdown
                    .is_some_and(|shutdown| shutdown.load(Ordering::Relaxed))
            {
                self.interruption.set(Some(ToolInterruption::Cancelled));
            } else if Instant::now() >= self.deadline {
                self.interruption.set(Some(ToolInterruption::TimedOut));
            }
        }
        self.interruption.get().is_some()
    }

    fn interruption_diagnostic(&self, tool: Tool) -> Option<Diagnostic> {
        Some(match self.interruption.get()? {
            ToolInterruption::Cancelled => Diagnostic::error(
                "nara.mcp.cancelled",
                "mcp",
                format!("{} was cancelled", tool.name()),
            ),
            ToolInterruption::TimedOut => Diagnostic::error(
                "nara.mcp.timeout",
                "mcp",
                format!("{} exceeded its {:?} time limit", tool.name(), self.timeout),
            ),
        })
    }

    fn stop_before_tool(&self, tool: Tool) -> Option<ToolOutput> {
        self.stop();
        self.interruption_diagnostic(tool).map(ToolOutput::failed)
    }

    fn finish(&self, tool: Tool, mut output: ToolOutput) -> ToolOutput {
        self.stop();
        let Some(diagnostic) = self.interruption_diagnostic(tool) else {
            return output;
        };
        output.ok = false;
        output.value["ok"] = json!(false);
        if let Some(diagnostics) = output.value["diagnostics"].as_array_mut() {
            diagnostics.insert(0, json!(diagnostic));
        } else {
            output.value["diagnostics"] = json!([diagnostic]);
        }
        output
    }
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
    ops: BackgroundOpManager,
    spool: EventSpool,
    recovered: Vec<super::events::EventRecord>,
    workers: Arc<AtomicUsize>,
    managed: control::Managed,
    edits: editor::Transactions,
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
#[path = "../../tests/unit/mcp.rs"]
mod tests;

impl Session<'_> {
    fn handle_or_spawn(
        &mut self,
        call: Call,
        cancelled: &Arc<AtomicBool>,
        shutdown: &Arc<AtomicBool>,
        output: &mut impl Write,
    ) -> io::Result<Option<InFlightCall>> {
        if self.lifecycle == Lifecycle::Ready
            && call.id.is_some()
            && call.method == "tools/call"
            && let Some(params) = call.params.as_ref()
            && params.is_object()
            && let Ok(mut parsed) = ToolCall::parse(params.clone())
        {
            let detail = tools::take(&mut parsed.arguments, "detail");
            let valid_detail = detail.is_null() || detail == "summary" || detail == "focused";
            let is_async = parsed.arguments.get("async") == Some(&json!(true));
            let slow_sync = valid_detail
                && !is_async
                && parsed.arguments.is_object()
                && parsed
                    .tool
                    .access_denial(self.options, &parsed.arguments)
                    .is_none()
                && should_run_non_blocking(parsed.tool, &parsed.arguments, self.options);
            if slow_sync {
                let id = call.id.clone().unwrap();
                let cap = rpc::response_cap(detail == "focused");
                if parsed.tool == Tool::Run {
                    let Some(mut game) = self.take_active_game() else {
                        let result = control::inactive();
                        self.record_outcome(parsed.tool, &parsed.arguments, &result);
                        rpc::send_tool(output, &id, parsed.tool, &result, &self.ops, cap)?;
                        return Ok(None);
                    };
                    let args = parsed.arguments;
                    let (tx, rx) = mpsc::sync_channel(1);
                    let handle = thread::Builder::new()
                        .name("nara-mcp-run".into())
                        .spawn(move || {
                            let (out, dead) = control::execute_game_run(&mut game, &args);
                            let _ =
                                tx.send(InFlightResult::Run(out, (!dead).then(|| Box::new(game))));
                        })
                        .ok();
                    if handle.is_some() {
                        return Ok(Some(InFlightCall {
                            meta: InFlightMeta {
                                id,
                                tool: parsed.tool,
                                cap,
                                fingerprint: None,
                                channel: None,
                            },
                            cancelled: Arc::clone(cancelled),
                            done: rx,
                            handle,
                        }));
                    }
                } else {
                    let _ = tools::take(&mut parsed.arguments, "async");
                    let name = parsed.tool.name();
                    let mut hasher = DefaultHasher::new();
                    parsed.arguments.hash(&mut hasher);
                    let fingerprint = hasher.finish();
                    let previous = self.cooldowns.get(name);
                    if let Some(previous) = previous.filter(|p| p.arguments == fingerprint)
                        && let Some(delay) =
                            previous.retry_at.checked_duration_since(Instant::now())
                    {
                        let millis = (delay.as_millis() + 1) as u64;
                        let mut result = ToolOutput::failed(super::diagnostics::Diagnostic::error(
                            "nara.mcp.infrastructure_cooldown",
                            "mcp",
                            format!(
                                "{name} can retry in {millis} ms after repeated infrastructure failures."
                            ),
                        ));
                        result.value["retry_after_ms"] = json!(millis);
                        rpc::send_tool(output, &id, parsed.tool, &result, &self.ops, cap)?;
                        return Ok(None);
                    }
                    let channel = event_channel(parsed.tool, &parsed.arguments);
                    let project = self.project.to_path_buf();
                    let options = *self.options;
                    let editor_dir = self.editor_ipc_dir.map(Path::to_path_buf);
                    let spool = self.spool.clone();
                    let cancel_flag = Arc::clone(cancelled);
                    let shutdown_flag = Arc::clone(shutdown);
                    let tool = parsed.tool;
                    let args = parsed.arguments;
                    let (tx, rx) = mpsc::sync_channel(1);
                    let handle = thread::Builder::new()
                        .name("nara-mcp-tool".into())
                        .spawn(move || {
                            let mut tc = ToolControl::new(&cancel_flag, TOOL_TIMEOUT);
                            tc.shutdown = Some(&shutdown_flag);
                            tc.events = Some(&spool);
                            let out =
                                tool.execute(&project, &options, editor_dir.as_deref(), args, &tc);
                            let _ = tx.send(InFlightResult::Tool(out));
                        })
                        .ok();
                    if handle.is_some() {
                        return Ok(Some(InFlightCall {
                            meta: InFlightMeta {
                                id,
                                tool,
                                cap,
                                fingerprint: Some(fingerprint),
                                channel,
                            },
                            cancelled: Arc::clone(cancelled),
                            done: rx,
                            handle,
                        }));
                    }
                }
            }
        }
        self.handle(call, cancelled, shutdown, output)?;
        Ok(None)
    }

    fn complete_in_flight(
        &mut self,
        meta: InFlightMeta,
        finished: InFlightResult,
        output: &mut impl Write,
    ) -> io::Result<()> {
        let result = match finished {
            InFlightResult::Tool(result) => {
                if let Some(channel) = meta
                    .channel
                    .or_else(|| (!result.ok).then_some(EventChannel::Lifecycle))
                {
                    record_outcome(&self.spool, channel, meta.tool.name(), &result);
                }
                if let Some(fingerprint) = meta.fingerprint {
                    let name = meta.tool.name();
                    let previous = self.cooldowns.get(name);
                    if result.infrastructure_failure() {
                        self.cooldowns.insert(
                            name,
                            ToolCooldown::record(fingerprint, previous, Instant::now()),
                        );
                    } else if previous.is_some_and(|p| p.arguments == fingerprint) {
                        self.cooldowns.remove(name);
                    }
                }
                result
            }
            InFlightResult::Run(result, game) => {
                self.restore_active_game(game.map(|game| *game));
                if !result.ok {
                    record_outcome(
                        &self.spool,
                        EventChannel::Lifecycle,
                        meta.tool.name(),
                        &result,
                    );
                }
                result
            }
        };
        rpc::send_tool(output, &meta.id, meta.tool, &result, &self.ops, meta.cap)
    }

    fn handle(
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
                "tools": Tool::ALL.into_iter().map(|tool| tool.definition(self.options)).collect::<Vec<_>>(),
            })),
            "tools/call" => match ToolCall::parse(params) {
                Ok(mut call) => {
                    let mut control = ToolControl::new(cancelled, TOOL_TIMEOUT);
                    control.shutdown = Some(shutdown);
                    let detail = tools::take(&mut call.arguments, "detail");
                    let cap = rpc::response_cap(detail == "focused");
                    let mut result =
                        if detail.is_null() || detail == "summary" || detail == "focused" {
                            self.call_tool(call.tool, call.arguments, &control)
                        } else {
                            ToolOutput::invalid("detail must be summary or focused")
                        };
                    match call.tool {
                        Tool::Events => control::fit_events(&id, &mut result, cap),
                        Tool::Read => rpc::fit_report_page(&id, &mut result, cap),
                        _ => {}
                    }
                    return rpc::send_tool(output, &id, call.tool, &result, &self.ops, cap);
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

    fn record_outcome(&self, tool: Tool, args: &Value, result: &ToolOutput) {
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
                args["op"].as_str().unwrap_or(tool.name()),
                result,
            );
        }
    }

    fn call_tool(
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
        let async_flag = tools::take(&mut arguments, "async");
        if !async_flag.is_null() && !async_flag.is_boolean() {
            return ToolOutput::invalid("async must be a boolean");
        }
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
            Tool::Run | Tool::Sync => Some(self.managed_command(tool, &arguments)),
            Tool::Observe if !self.options.editor_ipc => {
                Some(self.managed_command(tool, &arguments))
            }
            Tool::Patch if arguments.get("proposal").is_none() => {
                Some(self.managed_command(tool, &arguments))
            }
            Tool::Capture if arguments["mode"] == "live" => {
                Some(self.managed_command(tool, &arguments))
            }
            Tool::Checkpoint if arguments["op"] == "rollback" => {
                Some(self.managed_command(tool, &arguments))
            }
            _ => None,
        };
        if let Some(result) = control_result {
            self.record_outcome(tool, &arguments, &result);
            return result;
        }
        if async_flag == true {
            if !matches!(
                tool,
                Tool::Asset | Tool::Capture | Tool::Verify | Tool::Checkpoint
            ) {
                return ToolOutput::invalid("This tool does not accept async");
            }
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
        if let Some(channel) = channel.or_else(|| (!result.ok).then_some(EventChannel::Lifecycle)) {
            record_outcome(&self.spool, channel, tool.name(), &result);
        }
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
        let arguments = params.arguments.unwrap_or_else(|| json!({}));
        if !arguments["async"].is_null() && !arguments["async"].is_boolean() {
            return Err(RpcError::new(-32602, "async must be a boolean"));
        }
        Ok(Self { tool, arguments })
    }
}
fn should_run_non_blocking(tool: Tool, args: &Value, options: &McpOptions) -> bool {
    match tool {
        Tool::Asset => matches!(
            args["op"].as_str(),
            Some(
                "probe"
                    | "cook"
                    | "bake_lighting"
                    | "schema_refresh"
                    | "sprite_atlas"
                    | "shader_check"
            )
        ),
        Tool::Capture => matches!(args["mode"].as_str(), Some("offline" | "ui_preview")),
        Tool::Verify => !matches!(args["suite"].as_str(), Some("check")),
        Tool::Checkpoint => args["op"] == "replay",
        Tool::Run => matches!(
            args["op"].as_str(),
            Some("step_fixed" | "step_until" | "host_frame")
        ),
        Tool::Observe => options.editor_ipc,
        Tool::Edit => args["op"] == "submit_proposal" || args.get("proposal_id").is_some(),
        Tool::Patch => args.get("proposal").is_some(),
        Tool::Read => args.get("proposal_id").is_some(),
        _ => false,
    }
}

fn event_channel(tool: Tool, args: &Value) -> Option<EventChannel> {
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

fn record(spool: &EventSpool, channel: EventChannel, level: EventLevel, message: &str) {
    spool.push(
        channel,
        level,
        &EventStamp::default(),
        None,
        message.chars().take(240).collect::<String>(),
        None,
    );
}

fn record_outcome(spool: &EventSpool, channel: EventChannel, operation: &str, result: &ToolOutput) {
    let (level, outcome) = if result.ok {
        (EventLevel::Info, "completed")
    } else {
        (EventLevel::Error, "failed")
    };
    let detail = result.value["diagnostics"][0]["message"]
        .as_str()
        .unwrap_or_default();
    record(
        spool,
        channel,
        level,
        &format!("{operation} {outcome}. {detail}"),
    );
}
