//! Project-scoped Model Context Protocol over newline-delimited JSON-RPC on stdio.

mod arguments;
mod calls;
mod dispatch;
mod output;
use calls::{ToolCall, async_mode, event_channel, should_run_non_blocking};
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
    output::ToolOutput,
    rpc::{Call, RpcCode, RpcError},
    tools::Tool,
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
    // A stalled pipe must never hold Rust's global stdout lock during teardown.
    #[cfg(unix)]
    let output = std::fs::File::from(std::os::fd::AsFd::as_fd(&io::stdout()).try_clone_to_owned()?);
    #[cfg(windows)]
    let output = std::fs::File::from(
        std::os::windows::io::AsHandle::as_handle(&io::stdout()).try_clone_to_owned()?,
    );
    serve_io_with_shutdown(
        project,
        options,
        None,
        BufReader::new(io::stdin()),
        output,
        Arc::default(),
    )
}

/// Serves a single MCP session over caller-supplied streams.
/// On output failure the session cancels and waits for bounded shutdown. The input thread
/// can outlive the session until its current blocking read completes. Borrowed or non-Send
/// writers run on the calling thread and must bound their own writes and flushes. The
/// executor still observes EOF independently. The stdio entry point isolates both streams.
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
    serve_session(
        project,
        options,
        editor_ipc_dir,
        input,
        Arc::default(),
        |replies, _, _| {
            let mut output = output;
            replies
                .into_iter()
                .try_for_each(|reply| write_reply(&mut output, reply))
        },
    )
}

fn write_reply(output: &mut impl Write, reply: Reply) -> io::Result<()> {
    match reply {
        Reply::Encoded(bytes) => output.write_all(&bytes).and_then(|()| output.flush()),
        Reply::Rejected(id, error) => rpc::send_error(output, &id, error),
    }
}

fn receive_until_close<T>(
    stream: &mpsc::Receiver<T>,
    closing: &AtomicBool,
    deadline: &std::sync::OnceLock<Instant>,
) -> io::Result<Option<T>> {
    loop {
        if closing.load(Ordering::Acquire) {
            deadline.get_or_init(|| Instant::now() + SHUTDOWN_TIMEOUT);
        }
        if deadline.get().is_some_and(|end| Instant::now() >= *end) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match stream.recv_timeout(Duration::from_millis(5)) {
            Ok(value) => return Ok(Some(value)),
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
        }
    }
}

fn serve_io_with_shutdown(
    project: &Path,
    options: &McpOptions,
    editor_ipc_dir: Option<&Path>,
    input: impl BufRead + Send + 'static,
    output: impl Write + Send + 'static,
    shutdown: Arc<AtomicBool>,
) -> io::Result<()> {
    serve_session(
        project,
        options,
        editor_ipc_dir,
        input,
        shutdown,
        |replies, closing, deadline| {
            // The coordinator owns the response queue. A stuck writer can retain
            // only the one frame already being written, never the remaining replies.
            let (write, frames) = mpsc::sync_channel(1);
            let (flushed, acknowledgements) = mpsc::sync_channel(1);
            let writer = super::Completion::spawn("nara-mcp-output", move || {
                let mut output = output;
                for frame in frames {
                    write_reply(&mut output, frame)?;
                    if flushed.try_send(()).is_err() {
                        break;
                    }
                }
                Ok(())
            })?;
            while let Some(reply) = receive_until_close(&replies, closing, deadline)? {
                if write.try_send(reply).is_err()
                    || receive_until_close(&acknowledgements, closing, deadline)?.is_none()
                {
                    break;
                }
            }
            drop(write);
            drop(replies);
            let end = *deadline.get_or_init(|| Instant::now() + SHUTDOWN_TIMEOUT);
            writer.wait_until(end)?
        },
    )
}

fn serve_session(
    project: &Path,
    options: &McpOptions,
    editor_ipc_dir: Option<&Path>,
    input: impl BufRead + Send + 'static,
    shutdown: Arc<AtomicBool>,
    write: impl FnOnce(
        mpsc::Receiver<Reply>,
        &AtomicBool,
        &std::sync::OnceLock<Instant>,
    ) -> io::Result<()>,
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
    let deadline = Arc::new(std::sync::OnceLock::new());
    let reader_deadline = Arc::clone(&deadline);
    let reader = super::Completion::spawn("nara-mcp-input", move || {
        let result = read_calls(input, send, &reader_shutdown, &reader_eof, |id, error| {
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
        });
        reader_deadline.get_or_init(|| Instant::now() + SHUTDOWN_TIMEOUT);
        result
    })?;
    let options = *options;
    let editor_ipc_dir = editor_ipc_dir.map(Path::to_path_buf);
    let executor = super::Completion::spawn("nara-mcp-session", move || -> io::Result<()> {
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
    let written = write(replies, &_shutdown.0, &deadline);
    _shutdown.0.store(true, Ordering::Release);
    let deadline = *deadline.get_or_init(|| Instant::now() + SHUTDOWN_TIMEOUT);
    let executor_result = executor.wait_until(deadline);
    written?;
    executor_result??;
    if eof_observed.load(Ordering::Acquire) {
        return reader.wait_until(deadline)?;
    }
    // A caller-supplied synchronous reader may still be blocked. Propagate an
    // actual read timeout, but do not treat an open input pipe as an error.
    match reader.wait_until(deadline.min(Instant::now() + Duration::from_millis(50))) {
        Err(error) if error.kind() == io::ErrorKind::TimedOut => Ok(()),
        other => other?,
    }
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
    done: super::Completion<InFlightResult>,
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

#[derive(Debug, PartialEq, Eq)]
enum ReserveError {
    Full,
    Poisoned,
}

impl Budget {
    fn reserve(&self, bytes: usize) -> Result<Arc<Permit>, ReserveError> {
        // A torn count cannot be reconstructed from outstanding Arc clones.
        // Leave this lane poisoned (closed) for the rest of the connection.
        let mut usage = self.0.lock().map_err(|_| ReserveError::Poisoned)?;
        if usage.count >= REQUEST_QUEUE_CAPACITY
            || bytes > REQUEST_BUDGET_BYTES.saturating_sub(usage.bytes)
        {
            return Err(ReserveError::Full);
        }
        usage.count += 1;
        usage.bytes += bytes;
        Ok(Arc::new(Permit {
            budget: self.clone(),
            bytes,
        }))
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        // Never debit interrupted accounting, including during unwinding.
        if let Ok(mut usage) = self.budget.0.lock() {
            usage.count -= 1;
            usage.bytes -= self.bytes;
        }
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
                .map_err(|_| RpcError::new(RpcCode::Parse, "Parse error"))
                .and_then(Call::parse)
        } else {
            Err(RpcError::new(RpcCode::InvalidRequest, "Request too large"))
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
        let rejected = match budget.reserve(bytes) {
            Ok(permit) => {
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
            }
            Err(ReserveError::Full) => call,
            Err(ReserveError::Poisoned) => {
                if let Ok(Call { id: Some(id), .. }) = call {
                    reject(
                        id,
                        RpcError::new(
                            RpcCode::Server,
                            "MCP request accounting failed. Session closed.",
                        ),
                    )?;
                }
                return Err(io::Error::other("MCP request accounting poisoned"));
            }
        };
        match rejected {
            Ok(call) => {
                if let Some(id) = call.id {
                    reject(
                        id,
                        RpcError::new(
                            RpcCode::QueueFull,
                            "MCP request queue is full. Retry later.",
                        ),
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
    fn capture(&self, timeout: Duration, run: impl FnOnce(&Self) -> ToolOutput) -> ToolOutput {
        // The protocol has validated the timeout. Anchor it to the original start
        // so validation, the helper and the final receipt share one budget.
        let control = Self {
            cancelled: self.cancelled,
            shutdown: self.shutdown,
            timeout,
            deadline: self.deadline - self.timeout + timeout,
            interruption: Cell::new(None),
            events: self.events,
        };
        if let Some(interrupted) = control.stop_before_tool(Tool::Capture) {
            return interrupted;
        }
        control.finish(Tool::Capture, run(&control))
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
    fn poisoned_permit_lane_stays_closed_even_after_final_release() {
        let budget = Budget::default();
        let permit = budget.reserve(42).unwrap();
        let _ = std::panic::catch_unwind(|| {
            let mut usage = budget.0.lock().unwrap();
            usage.bytes = 0;
            panic!("torn debit");
        });
        drop(permit);
        assert!(matches!(budget.reserve(1), Err(ReserveError::Poisoned)));
        assert!(Budget::default().reserve(REQUEST_BUDGET_BYTES).is_ok());
    }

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
        assert!(matches!(budget.reserve(1), Err(ReserveError::Full)));
        let (controls, calls): (Vec<_>, Vec<_>) = calls
            .into_iter()
            .partition(|(_, a)| a.lane != Lane::Ordinary);
        assert_eq!(controls.len(), 3);
        drop(active);
        assert!(budget.reserve(1).is_ok());
        assert_eq!(calls.len(), REQUEST_QUEUE_CAPACITY - 1);
        drop(calls);
        let call =
            Call::parse(json!({"jsonrpc":"2.0","method":"tools/call","params":[null, null, null]}))
                .ok()
                .unwrap();
        let bytes = call.retained_bytes();
        assert!(bytes > 3 * size_of::<Value>());
        let held = budget.reserve(REQUEST_BUDGET_BYTES - bytes + 1).unwrap();
        assert!(matches!(budget.reserve(bytes), Err(ReserveError::Full)));
        drop(held);
        assert!(budget.reserve(REQUEST_BUDGET_BYTES).is_ok());
    }
}
