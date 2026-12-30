//! Project-scoped Model Context Protocol over newline-delimited JSON-RPC on stdio.

mod control;
mod editor;
mod rpc;
mod tools;

/// Query the running editor using the same read-only IPC request as nara_inspect.
pub fn prefab_provenance(
    project: &Path,
    document_id: nara_core::DocumentId,
    entity: Option<nara_core::EntityUuid>,
) -> super::operation::Outcome {
    let args = serde_json::from_value(json!({"document_id":document_id,"entity":entity}))?;
    let output = editor::prefab_provenance(project, None, args);
    super::operation::Report::from_output(&output.value)
}

use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, BufRead, BufReader, Write},
    panic::resume_unwind,
    path::Path,
    sync::{
        Arc, Mutex, Weak,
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
/// On output failure the session cancels and waits for bounded shutdown. The input thread
/// can outlive the session until its current blocking read completes.
///
/// When `editor_ipc_dir` is `Some`, editor tools read the private `nara-editor-control` discovery
/// directory under that absolute runtime parent instead of `NARA_EDITOR_IPC_DIR`.
pub fn serve_io(
    project: &Path,
    options: &McpOptions,
    editor_ipc_dir: Option<&Path>,
    input: impl BufRead + Send + 'static,
    output: impl Write,
) -> io::Result<()> {
    serve_io_with_shutdown(
        project,
        options,
        editor_ipc_dir,
        input,
        output,
        Arc::new(AtomicBool::new(false)),
    )
}

fn serve_io_with_shutdown(
    project: &Path,
    options: &McpOptions,
    editor_ipc_dir: Option<&Path>,
    input: impl BufRead + Send + 'static,
    mut output: impl Write,
    shutdown: Arc<AtomicBool>,
) -> io::Result<()> {
    let project = std::path::absolute(project)?;
    if options.editor_ipc && !options.trusted {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "--editor-ipc requires --trusted",
        ));
    }
    // One FIFO establishes handshake order. Each lane retains its own budget.
    let (send, receive) = mpsc::sync_channel(3 * REQUEST_QUEUE_CAPACITY);
    let (reply, replies) = mpsc::sync_channel(REPLY_QUEUE_CAPACITY);
    let reply = Arc::new(reply);
    let _shutdown = ShutdownOnDrop(Arc::clone(&shutdown));
    let reader_shutdown = Arc::clone(&shutdown);
    let eof_observed = Arc::new(AtomicBool::new(false));
    let reader_eof = Arc::clone(&eof_observed);
    // The input reader cannot keep the reply stream open after the session executor exits.
    let rejected = Arc::downgrade(&reply);
    let reader = thread::Builder::new()
        .name("nara-mcp-input".into())
        .spawn(move || {
            read_calls(input, send, &reader_shutdown, &reader_eof, |id, error| {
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
                                reader_shutdown.store(true, Ordering::Release);
                                io::ErrorKind::BrokenPipe.into()
                            }
                        }
                    })
            })
        })?;
    let options = *options;
    let editor_ipc_dir = editor_ipc_dir.map(Path::to_path_buf);
    let executor = thread::Builder::new()
        .name("nara-mcp-session".into())
        .spawn(move || -> io::Result<()> {
            let shutdown = ShutdownOnDrop(shutdown);
            let mut session = Session::with_shutdown(
                &project,
                &options,
                editor_ipc_dir.as_deref(),
                Arc::clone(&shutdown.0),
            );
            let mut active = None;
            let mut deadline = None;
            let result = session.dispatch(receive, &reply, &mut active, &mut deadline);
            let retired = session.shutdown_until(
                active,
                deadline.unwrap_or_else(|| Instant::now() + SHUTDOWN_TIMEOUT),
            );
            retired.and(result)
        })?;
    let mut write_error = None;
    for reply in &replies {
        let step = match reply {
            Reply::Encoded(bytes) => output.write_all(&bytes).and_then(|()| output.flush()),
            Reply::Rejected(id, error) => rpc::send_error(&mut output, &id, error),
        };
        if let Err(error) = step {
            write_error = Some(error);
            break;
        }
    }
    drop(replies);
    // Dropping the receiver also releases an executor blocked on a full reply queue.
    _shutdown.0.store(true, Ordering::Release);
    let executor_result = match executor.join() {
        Ok(result) => result,
        Err(panic) => resume_unwind(panic),
    };
    if let Some(error) = write_error {
        return Err(error);
    }
    executor_result?;
    if eof_observed.load(Ordering::Acquire) {
        return reader
            .join()
            .map_err(|_| io::Error::other("MCP input reader panicked"))?;
    }
    // On non-EOF shutdown, stdin may still be blocked in a synchronous read. Poll briefly so
    // any reader I/O error still propagates without hanging indefinitely on an open pipe.
    let deadline = Instant::now() + Duration::from_millis(50);
    while !reader.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }
    if reader.is_finished() {
        return reader
            .join()
            .map_err(|_| io::Error::other("MCP input reader panicked"))?;
    }
    Ok(())
}

// Keep ordinary pipelined bursts in executor order even if the reader runs first.
// All lanes stay bounded, with overload and cancellation handled by the reader.
const REQUEST_QUEUE_CAPACITY: usize = 64;
const REPLY_QUEUE_CAPACITY: usize = 64;

struct ShutdownOnDrop(Arc<AtomicBool>);

impl Drop for ShutdownOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

enum Reply {
    Encoded(Vec<u8>),
    Rejected(Value, RpcError),
}

struct InFlightMeta {
    causal: bool,
    perf: bool,
    id: Value,
    tool: Tool,
    cap: usize,
    fingerprint: Option<u64>,
    channel: Option<EventChannel>,
}

enum InFlightResult {
    Tool(ToolOutput),
    Edit(ToolOutput, editor::Transactions),
    Game(ToolOutput, u64, Option<Box<control::Game>>),
}

struct InFlightCall {
    _permit: Option<Arc<Permit>>,
    meta: InFlightMeta,
    cancelled: Arc<AtomicBool>,
    done: mpsc::Receiver<InFlightResult>,
    handle: thread::JoinHandle<()>,
}

fn is_fast_control_call(call: &Result<Call, RpcError>) -> bool {
    let Ok(call) = call else {
        return true;
    };
    match call.method.as_str() {
        "initialize" | "notifications/initialized" | "ping" | "tools/list" => true,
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

const REQUEST_BUDGET_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
struct Usage {
    count: usize,
    bytes: usize,
}

#[derive(Default, Clone)]
struct Budget(Arc<Mutex<Usage>>);

struct Permit {
    budget: Budget,
    bytes: usize,
}

impl Budget {
    fn reserve(&self, bytes: usize) -> Option<Arc<Permit>> {
        let mut usage = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if usage.count >= REQUEST_QUEUE_CAPACITY || bytes > REQUEST_BUDGET_BYTES - usage.bytes {
            return None;
        }
        usage.count += 1;
        usage.bytes += bytes;
        Some(Arc::new(Permit {
            budget: self.clone(),
            bytes,
        }))
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut usage = self.budget.0.lock().unwrap_or_else(|e| e.into_inner());
        usage.count -= 1;
        usage.bytes -= self.bytes;
    }
}

struct Admission {
    sequence: u64,
    lane: Lane,
    cancelled: Arc<AtomicBool>,
    permit: Arc<Permit>,
}

impl std::ops::Deref for Admission {
    type Target = AtomicBool;
    fn deref(&self) -> &AtomicBool {
        &self.cancelled
    }
}

type IncomingCall = (Result<Call, RpcError>, Admission);
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    Emergency,
    Control,
    Ordinary,
}

fn session_op(call: &Result<Call, RpcError>) -> Option<&str> {
    let call = call.as_ref().ok()?;
    let params = call.params.as_ref()?;
    if call.method != "tools/call" || params["name"] != "nara_session" {
        return None;
    }
    params["arguments"]["op"].as_str()
}

const CONTROL_BURST: usize = 8;
#[derive(Default)]
struct Schedule {
    waiting: VecDeque<IncomingCall>,
    streak: usize,
}
impl Schedule {
    fn next(&mut self, ready: bool, busy: bool) -> Option<IncomingCall> {
        if !ready {
            return self.waiting.pop_front();
        }
        let first = |lane| self.waiting.iter().position(|(_, a)| a.lane == lane);
        let ordinary = if busy { None } else { first(Lane::Ordinary) };
        let index = first(Lane::Emergency)
            .or_else(|| ordinary.filter(|_| self.streak >= CONTROL_BURST))
            .or_else(|| first(Lane::Control))
            .or(ordinary)?;
        let item = self.waiting.remove(index)?;
        match item.1.lane {
            Lane::Control => self.streak = (self.streak + 1).min(CONTROL_BURST),
            Lane::Ordinary => self.streak = 0,
            Lane::Emergency => (),
        }
        Some(item)
    }
}

fn read_calls(
    mut input: impl BufRead,
    send: mpsc::SyncSender<IncomingCall>,
    shutdown: &AtomicBool,
    eof_observed: &AtomicBool,
    mut reject: impl FnMut(Value, RpcError) -> io::Result<()>,
) -> io::Result<()> {
    let emergency = Budget::default();
    let mut sequence = 0;
    let ordinary = Budget::default();
    let control = Budget::default();
    let mut pending = HashMap::<Value, Weak<AtomicBool>>::new();
    let mut line = Vec::new();
    while !shutdown.load(Ordering::Acquire) {
        let Some(fits) = rpc::read_line(&mut input, &mut line)? else {
            eof_observed.store(true, Ordering::Release);
            break;
        };
        if shutdown.load(Ordering::Acquire) {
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
        sequence += 1;
        let (lane, budget) = if matches!(session_op(&call), Some("stop" | "cancel")) {
            (Lane::Emergency, &emergency)
        } else if is_fast_control_call(&call) {
            (Lane::Control, &control)
        } else {
            (Lane::Ordinary, &ordinary)
        };
        // Dispatch can retain the parsed arguments alongside the original request.
        // Charge both before ingress, including the cancellation registry's ID copy.
        let bytes = call
            .as_ref()
            .map_or(0, Call::retained_bytes)
            .saturating_mul(2);
        let rejected = if let Some(permit) = budget.reserve(bytes) {
            match send.try_send((
                call,
                Admission {
                    sequence,
                    lane,
                    cancelled: cancelled.clone(),
                    permit,
                },
            )) {
                Ok(()) => {
                    if let Some(id) = tool_id {
                        pending.retain(|_, flag| flag.strong_count() > 0);
                        pending.insert(id, Arc::downgrade(&cancelled));
                    }
                    continue;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => break,
                Err(mpsc::TrySendError::Full((call, _))) => call,
            }
        } else {
            call
        };
        match rejected {
            Ok(call) => {
                if let Some(id) = call.id {
                    reject(
                        id,
                        RpcError::new(-32001, "MCP request queue is full. Retry later."),
                    )?;
                }
            }
            Err(error) => reject(Value::Null, error)?,
        }
    }
    Ok(())
}

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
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
        // A completed publish wins a race with cancellation of the RPC reply.
        if output
            .execution
            .as_ref()
            .is_some_and(|e| e.applied == Some(true) || e.needs_recovery)
        {
            return output;
        }
        self.stop();
        let Some(diagnostic) = self.interruption_diagnostic(tool) else {
            return output;
        };
        output.ok = false;
        if let Some(execution) = &output.execution {
            execution.attach(&mut output.value, true, None);
        }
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
    ingress: u64,
    stopped_through: u64,
    cooldowns: BTreeMap<&'static str, ToolCooldown>,
    ops: BackgroundOpManager,
    spool: EventSpool,
    permit: Option<Arc<Permit>>,
    workers: Arc<AtomicUsize>,
    worker_cancel: Option<Arc<AtomicBool>>,
    shutdown: Arc<AtomicBool>,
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
    fn dispatch(
        &mut self,
        receive: mpsc::Receiver<IncomingCall>,
        reply: &mpsc::SyncSender<Reply>,
        active: &mut Option<InFlightCall>,
        drain_deadline: &mut Option<Instant>,
    ) -> io::Result<()> {
        let wait = Duration::from_millis(5);
        let shutdown = self.shutdown.clone();
        let mut queue = Schedule::default();
        while !shutdown.load(Ordering::Acquire) {
            if let Some(job) = active.as_ref()
                && job.handle.is_finished()
            {
                match job.done.try_recv() {
                    Ok(finished) => {
                        let job = active.take().unwrap();
                        job.handle
                            .join()
                            .map_err(|_| io::Error::other("MCP worker panicked"))?;
                        let mut bytes = vec![];
                        self.complete_in_flight(job.meta, finished, &mut bytes)?;
                        if reply.send(Reply::Encoded(bytes)).is_err() {
                            break;
                        }
                        continue;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        return Err(io::Error::other("MCP worker exited without replying"));
                    }
                    Err(mpsc::TryRecvError::Empty) => (),
                }
            }
            // Permits remain charged in the scheduler, so draining ingress is bounded.
            loop {
                match receive.try_recv() {
                    Ok(item) => queue.waiting.push_back(item),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        drain_deadline.get_or_insert_with(|| Instant::now() + SHUTDOWN_TIMEOUT);
                        break;
                    }
                }
            }
            if drain_deadline.is_some_and(|end| Instant::now() >= end) {
                let reject = |id| {
                    let _ = reply.send(Reply::Rejected(
                        id,
                        RpcError::new(-32000, "MCP request cancelled at shutdown"),
                    ));
                };
                if let Some(job) = active.as_ref() {
                    job.cancelled.store(true, Ordering::Release);
                    reject(job.meta.id.clone());
                }
                for (call, _) in queue.waiting {
                    if let Ok(Call { id: Some(id), .. }) = call {
                        reject(id);
                    }
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "MCP request did not finish on EOF",
                ));
            }
            let Some((call, admission)) =
                queue.next(self.lifecycle == Lifecycle::Ready, active.is_some())
            else {
                if drain_deadline.is_some() {
                    if active.is_none() {
                        break;
                    }
                    thread::sleep(wait);
                } else if let Ok(item) = receive.recv_timeout(wait) {
                    queue.waiting.push_back(item);
                }
                continue;
            };
            self.ingress = admission.sequence;
            if self.ingress < self.stopped_through
                && matches!(session_op(&call), Some("start" | "restart" | "rebuild"))
            {
                admission.store(true, Ordering::Release);
            }
            let mut bytes = Vec::new();
            self.permit = Some(admission.permit);
            match call {
                Ok(call) if active.is_some() => {
                    self.handle(call, &admission.cancelled, &shutdown, &mut bytes)?
                }
                Ok(call) => {
                    *active =
                        self.handle_or_spawn(call, &admission.cancelled, &shutdown, &mut bytes)?
                }
                Err(error) => rpc::send_error(&mut bytes, &Value::Null, error)?,
            }
            self.permit = None;
            if !bytes.is_empty() && reply.send(Reply::Encoded(bytes)).is_err() {
                break;
            }
        }
        Ok(())
    }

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
            let async_mode = async_mode(parsed.tool, &parsed.arguments);
            let managed = self.uses_game(parsed.tool, &parsed.arguments);
            let slow_sync = !cancelled.load(Ordering::Acquire)
                && valid_detail
                && matches!(async_mode, Ok(false))
                && parsed.arguments.is_object()
                && parsed
                    .tool
                    .access_denial(self.options, &parsed.arguments)
                    .is_none()
                && (managed || should_run_non_blocking(parsed.tool, &parsed.arguments));
            if slow_sync {
                let id = call.id.clone().unwrap();
                let causal = rpc::causal_call(parsed.tool, &parsed.arguments);
                let cap = rpc::call_cap(detail == "focused", causal);
                let tool = parsed.tool;
                let _ = tools::take(&mut parsed.arguments, "async");
                let cancel_flag = Arc::clone(cancelled);
                let shutdown_flag = Arc::clone(shutdown);
                let (tx, rx) = mpsc::sync_channel(1);
                let mut meta = InFlightMeta {
                    causal,
                    perf: parsed.tool == Tool::Observe && parsed.arguments["view"] == "perf",
                    id,
                    tool,
                    cap,
                    fingerprint: None,
                    channel: None,
                };
                let handle = if managed {
                    let Some((mut game, generation)) = self.take_active_game(cancelled) else {
                        let result = self.unavailable();
                        self.record_outcome(parsed.tool, &parsed.arguments, &result);
                        rpc::send_tool(output, &meta.id, tool, &result, &self.ops, cap)?;
                        return Ok(None);
                    };
                    meta.channel = event_channel(tool, &parsed.arguments);
                    thread::Builder::new()
                        .name(tool.name().into())
                        .spawn(move || {
                            let (out, dead) = control::execute_game_rpc(
                                &mut game,
                                tool,
                                &parsed.arguments,
                                || {
                                    cancel_flag.load(Ordering::Acquire)
                                        || shutdown_flag.load(Ordering::Acquire)
                                },
                            );
                            let _ = tx.send(InFlightResult::Game(
                                out,
                                generation,
                                (!dead).then(|| Box::new(game)),
                            ));
                        })?
                } else {
                    let fingerprint = match self.check_cooldown(tool, &parsed.arguments) {
                        Ok(key) => key,
                        Err(result) => {
                            rpc::send_tool(output, &meta.id, tool, &result, &self.ops, cap)?;
                            return Ok(None);
                        }
                    };
                    let channel = event_channel(parsed.tool, &parsed.arguments);
                    let project = self.project.to_path_buf();
                    let options = *self.options;
                    let editor_dir = self.editor_ipc_dir.map(Path::to_path_buf);
                    let spool = self.spool.clone();
                    self.worker_cancel = Some(cancelled.clone());
                    meta.channel = channel;
                    meta.fingerprint = Some(fingerprint);
                    let mut transaction = (tool == Tool::Edit
                        && parsed.arguments["op"] == "commit"
                        && parsed.arguments.get("proposal_id").is_none())
                    .then(|| std::mem::take(&mut self.edits));
                    let args = parsed.arguments;
                    thread::Builder::new()
                        .name("nara-mcp-tool".into())
                        .spawn(move || {
                            let mut tc = ToolControl::new(&cancel_flag, TOOL_TIMEOUT);
                            tc.shutdown = Some(&shutdown_flag);
                            tc.events = Some(&spool);
                            if let Some(mut edits) = transaction.take() {
                                let out = tc.stop_before_tool(tool).unwrap_or_else(|| {
                                    edits.execute(&project, editor_dir.as_deref(), args)
                                });
                                let _ = tx.send(InFlightResult::Edit(out, edits));
                                return;
                            }
                            let out =
                                tool.execute(&project, &options, editor_dir.as_deref(), args, &tc);
                            let _ = tx.send(InFlightResult::Tool(out));
                        })?
                };
                return Ok(Some(InFlightCall {
                    _permit: self.permit.clone(),
                    meta,
                    cancelled: cancelled.clone(),
                    done: rx,
                    handle,
                }));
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
        self.worker_cancel = None;
        let mut result = match finished {
            InFlightResult::Tool(result) => result,
            InFlightResult::Edit(result, edits) => {
                self.edits = edits;
                result
            }
            InFlightResult::Game(result, generation, game) => {
                self.restore_active_game(generation, game);
                result
            }
        };
        if meta.perf && !meta.causal {
            rpc::fit_perf(&meta.id, &mut result, meta.cap);
        } else if meta.causal {
            rpc::fit_causal(&meta.id, &mut result, &self.ops, meta.cap);
        }
        self.finish_call(meta.tool, meta.channel, meta.fingerprint, &result);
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
                    let perf = call.arguments["view"] == "perf";
                    let causal = rpc::causal_call(call.tool, &call.arguments);
                    let cap = rpc::call_cap(detail == "focused", causal);
                    let mut result =
                        if detail.is_null() || detail == "summary" || detail == "focused" {
                            self.call_tool(call.tool, call.arguments, &control)
                        } else {
                            ToolOutput::invalid("detail must be summary or focused")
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
                if matches!(tool, Tool::Run | Tool::Observe) {
                    tool.name()
                } else {
                    args["op"].as_str().unwrap_or(tool.name())
                },
                result,
            );
        }
    }

    fn check_cooldown(&self, tool: Tool, arguments: &Value) -> Result<u64, ToolOutput> {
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
            return Err(result);
        }
        Ok(fingerprint)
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
    fn finish_call(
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
fn async_mode(tool: Tool, args: &Value) -> Result<bool, ToolOutput> {
    match args.get("async") {
        None | Some(Value::Bool(false)) => Ok(false),
        Some(Value::Bool(true))
            if matches!(
                tool,
                Tool::Asset | Tool::Capture | Tool::Verify | Tool::Checkpoint
            ) =>
        {
            Ok(true)
        }
        Some(Value::Bool(true)) => Err(ToolOutput::invalid("This tool does not accept async")),
        _ => Err(ToolOutput::invalid("async must be a boolean")),
    }
}

fn should_run_non_blocking(tool: Tool, args: &Value) -> bool {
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

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[test]
    fn ordinary_permits_follow_active_work_and_control_has_reserved_capacity() {
        let (send, calls) = mpsc::sync_channel(3 * REQUEST_QUEUE_CAPACITY);
        let mut input = String::new();
        for id in 0..=REQUEST_QUEUE_CAPACITY {
            input.push_str(&format!("{}\n", json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"nara_verify"}})));
        }
        for op in ["status", "cancel", "stop"] {
            input.push_str(&format!("{}\n", json!({"jsonrpc":"2.0","id":op,"method":"tools/call","params":{"name":"nara_session","arguments":{"op":op}}})));
        }
        input.push_str(&format!(
            "{}\n",
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":0}})
        ));
        let mut rejected = vec![];
        read_calls(
            io::Cursor::new(input),
            send,
            &AtomicBool::default(),
            &AtomicBool::default(),
            |id, _| {
                rejected.push(id);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(rejected, [json!(REQUEST_QUEUE_CAPACITY)]);
        let (_, active) = calls.recv().unwrap();
        assert!(active.load(Ordering::Acquire));
        let budget = active.permit.budget.clone();
        assert!(budget.reserve(1).is_none());
        let (controls, calls): (Vec<_>, Vec<_>) = calls
            .into_iter()
            .partition(|(_, a)| a.lane != Lane::Ordinary);
        assert_eq!(controls.len(), 3);
        drop(active);
        assert!(budget.reserve(1).is_some());
        assert_eq!(calls.len(), REQUEST_QUEUE_CAPACITY - 1);
        drop(calls);
        let call =
            Call::parse(json!({"jsonrpc":"2.0","method":"tools/call","params":[null, null, null]}))
                .ok()
                .unwrap();
        let bytes = call.retained_bytes();
        assert!(bytes > 3 * size_of::<Value>());
        let held = budget.reserve(REQUEST_BUDGET_BYTES - bytes + 1).unwrap();
        assert!(budget.reserve(bytes).is_none());
        drop(held);
        assert!(budget.reserve(REQUEST_BUDGET_BYTES).is_some());
    }
}
