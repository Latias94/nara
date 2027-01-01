#[cfg(test)]
use runtime::rpc_error;
mod lifecycle;
mod runtime;
pub(super) use runtime::execute_game_rpc;
use runtime::{execute_rpc, launch, pause_game, session_error};
#[cfg(test)]
use std::thread;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    BackgroundOpManager, Diagnostic, EventChannel, EventLevel, EventSpool, Lifecycle, McpOptions,
    Session, TOOL_TIMEOUT, Tool, ToolControl, record_outcome, rpc,
    tools::{self, ToolOutput, with_args},
};
use crate::dev_session::rebuild::CleanupGuard;
use crate::workflow::{
    CargoPackage, Completion, DevLaunchConfig, DevLaunchMode, DevSession, DevSessionError,
    DevSessionSpec,
    events::DEFAULT_EVENT_SPOOL_CAPACITY,
    ops::{BackgroundOpStatus, ManagerError},
};
use nara_cook::{
    cargo::{BuildRequest, build_interruptible},
    process::ProjectTrust,
};

#[derive(Default)]
pub(super) struct Managed {
    generation: Generation,
    session_gen: u64,
    editor_status: Option<(Instant, Value)>,
    editor_poll: Option<Completion<Value>>,
    runtime_poll: Option<Completion<(u64, u64, Option<bool>)>>,
    retiring: Arc<AtomicUsize>,
    retirement_failed: Arc<AtomicBool>,
    shutdown_started: bool,
    cached_losses: u64,
}

#[derive(Default)]
enum Generation {
    #[default]
    Idle,
    Starting {
        op_id: String,
        candidate: mpsc::Receiver<Game>,
        previous: Option<Box<Game>>,
        cancelled: bool,
    },
    Active(Box<Game>),
    BorrowedForRpc {
        cancel: Arc<AtomicBool>,
        job: Option<AsyncGame>,
        retire: bool,
    },
    Retiring,
}

struct AsyncGame {
    op_id: String,
    receiver: mpsc::Receiver<Option<Box<Game>>>,
}

impl Managed {
    fn active(&self) -> Option<&Game> {
        match &self.generation {
            Generation::Active(game) => Some(game),
            _ => None,
        }
    }
    fn active_mut(&mut self) -> Option<&mut Game> {
        match &mut self.generation {
            Generation::Active(game) => Some(game),
            _ => None,
        }
    }
    fn take_active(&mut self) -> Option<Box<Game>> {
        self.active()?;
        let Generation::Active(game) = std::mem::take(&mut self.generation) else {
            unreachable!()
        };
        Some(game)
    }
    fn cancel_op(&mut self, target: &str) -> bool {
        match &mut self.generation {
            Generation::Starting {
                op_id, cancelled, ..
            } if op_id == target => *cancelled = true,
            Generation::BorrowedForRpc {
                cancel,
                job: Some(job),
                ..
            } if job.op_id == target => cancel.store(true, Ordering::Release),
            _ => return false,
        }
        true
    }
}

/// Owns an MCP play staging directory together with an exclusive `.active` lease so
/// `nara clean --run` / `nara clean --all` skips the directory while the build or session
/// is live (including across `SessionOp::Restart` reuse).
pub(super) struct PlayArtifacts {
    lease: Option<fs::File>,
    dir: Option<tempfile::TempDir>,
    coordinated: bool,
}

impl Drop for PlayArtifacts {
    fn drop(&mut self) {
        let Some(dir) = self.dir.take() else { return };
        let _guard = if self.coordinated {
            let Some(guard) = dir
                .path()
                .parent()
                .and_then(|run| CleanupGuard::for_state_child(run).ok())
            else {
                // A later coordinated clean can reclaim this inactive directory.
                let _ = dir.keep();
                return;
            };
            Some(guard)
        } else {
            None
        };
        // Windows requires the lease handle closed before recursive removal.
        drop(self.lease.take());
        drop(dir);
    }
}

impl PlayArtifacts {
    pub(super) fn create_in(project: &Path) -> io::Result<Self> {
        let _guard = CleanupGuard::acquire(project)?;
        nara_core::fs::SafeDir::open_root(project)?
            .ensure_nested_dir(nara_core::ProjectWorkspaceLayout::RUN_COMPONENTS)?;
        let layout = nara_core::ProjectWorkspaceLayout::new(project);
        let run_dir = &layout.run_dir();
        let dir = nara_cook::process::private_tempdir_in(
            run_dir,
            nara_core::ProjectWorkspaceLayout::MCP_PLAY_DIR_PREFIX,
        )?;
        Self::with_lease(dir, true)
    }

    #[cfg(test)]
    pub(super) fn new_temp() -> io::Result<Self> {
        Self::with_lease(tempfile::tempdir()?, false)
    }

    fn with_lease(dir: tempfile::TempDir, coordinated: bool) -> io::Result<Self> {
        let lease = fs::File::create_new(dir.path().join(".active"))?;
        lease.try_lock()?;
        Ok(Self {
            lease: Some(lease),
            dir: Some(dir),
            coordinated,
        })
    }

    pub(super) fn path(&self) -> &Path {
        self.dir.as_ref().expect("live artifacts").path()
    }
}

pub(super) struct Game {
    host: Arc<std::sync::Mutex<DevSession>>,
    spool: EventSpool,
    mode: DevLaunchMode,
    executable: PathBuf,
    artifacts: Arc<PlayArtifacts>,
    paused: bool,
    control_gen: u64,
}

impl Game {
    fn host(&self) -> Result<std::sync::MutexGuard<'_, DevSession>, DevSessionError> {
        // The previous request may have mutated the game without publishing a receipt.
        self.host.lock().map_err(|_| DevSessionError::Closed)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionArgs {
    op: SessionOp,
    op_id: Option<String>,
    mode: Option<DevLaunchMode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum SessionOp {
    Start,
    Status,
    Pause,
    Resume,
    Restart,
    Rebuild,
    Cancel,
    Stop,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct EventsArgs {
    since: u64,
    limit: Option<usize>,
    channels: Option<Vec<EventChannel>>,
    level: Option<EventLevel>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    report_id: String,
    expected_revision: Option<String>,
    #[serde(default)]
    cursor: usize,
    max_bytes: Option<usize>,
}

impl<'a> Session<'a> {
    #[cfg(test)]
    pub(super) fn new(
        project: &'a Path,
        options: &'a McpOptions,
        editor_ipc_dir: Option<&'a Path>,
    ) -> Self {
        Self::with_shutdown(
            project,
            options,
            editor_ipc_dir,
            Arc::new(AtomicBool::new(false)),
        )
    }

    pub(super) fn with_shutdown(
        project: &'a Path,
        options: &'a McpOptions,
        editor_ipc_dir: Option<&'a Path>,
        shutdown: Arc<AtomicBool>,
    ) -> Self {
        let layout = nara_core::ProjectWorkspaceLayout::new(project);
        let path = layout.session_events();
        let capacity = DEFAULT_EVENT_SPOOL_CAPACITY;
        let readable = fs::metadata(&path).is_ok_and(|meta| {
            meta.is_file() && meta.len() <= crate::dev_session::events::MAX_SPOOL_FILE_BYTES
        }) && nara_core::fs::CanonicalPath::resolve_existing(&path)
            .ok()
            .zip(nara_core::fs::CanonicalPath::resolve_existing(project).ok())
            .is_some_and(|(path, root)| root.contains(&path));
        let writable_path = project.is_dir()
            && [
                layout.state_dir(),
                layout.run_dir(),
                layout.session_dir(),
                path.clone(),
            ]
            .iter()
            .all(|candidate| match nara_core::fs::is_link_at(candidate) {
                Ok(link) => !link,
                Err(e) => e.kind() == io::ErrorKind::NotFound,
            });
        let durable = if options.trusted && writable_path && (readable || !path.exists()) {
            EventSpool::for_control(&path, capacity).ok()
        } else {
            None
        };
        let spool = durable
            .or_else(|| {
                readable
                    .then(|| {
                        EventSpool::snapshot_with_timeout(&path, capacity, Duration::ZERO).ok()
                    })
                    .flatten()
            })
            .unwrap_or_else(|| EventSpool::in_memory(capacity));
        Self {
            project,
            options,
            editor_ipc_dir,
            lifecycle: Lifecycle::New,
            ingress: 0,
            stopped_through: 0,
            cooldowns: BTreeMap::new(),
            ops: BackgroundOpManager::new(),
            spool,
            permit: None,
            workers: Arc::default(),
            worker_cancel: None,
            shutdown,
            managed: Managed {
                session_gen: 1,
                ..Default::default()
            },
            edits: Default::default(),
        }
    }

    pub(super) fn background(
        &self,
        kind: impl Into<String>,
        channel: EventChannel,
        work: impl FnOnce(&ToolControl<'_>) -> ToolOutput + Send + 'static,
    ) -> ToolOutput {
        let kind = kind.into();
        if self.workers.load(Ordering::Acquire) >= 16 && kind != "stop" {
            return ToolOutput::error(
                "nara.mcp.operations_busy",
                "The background operation queue is full.",
            );
        }
        self.workers.fetch_add(1, Ordering::AcqRel);
        let worker = Worker(Arc::clone(&self.workers));
        let spool = self.spool.clone();
        let permit = self.permit.clone();
        let status = self.ops.spawn_with_execution(kind.clone(), move |cancel| {
            let _permit = permit;
            let _worker = worker;
            let mut control = ToolControl::new(&cancel, TOOL_TIMEOUT);
            control.events = Some(&spool);
            control.event(channel, EventLevel::Info, &format!("{kind} started"));
            let result = work(&control);
            record_outcome(&spool, channel, &kind, &result);
            let mut payload = result.value;
            payload["summary"] = json!(format!(
                "{kind} {}",
                if result.ok { "completed" } else { "failed" }
            ));
            (
                if result.ok { Ok(payload) } else { Err(payload) },
                result.execution.map(|execution| *execution),
            )
        });
        let status = match status {
            Ok(status) => status,
            Err(error) => return operation_fault(error),
        };
        if status.state == crate::workflow::ops::BackgroundOpState::Failed {
            return ToolOutput::error(
                "nara.mcp.report_unavailable",
                status
                    .summary
                    .unwrap_or_else(|| "Background worker unavailable".into()),
            );
        }
        ToolOutput::report(
            &json!({ "async": true, "op_id": status.op_id, "state": status.state }),
            &[],
        )
    }

    fn interrupt_worker(&mut self, shutdown: bool) -> bool {
        if let Some(cancel) = &self.worker_cancel {
            cancel.store(true, Ordering::Release);
        }
        match &mut self.managed.generation {
            Generation::BorrowedForRpc {
                cancel,
                job,
                retire,
            } if shutdown || job.is_none() => {
                *retire = true;
                cancel.store(true, Ordering::Release);
                true
            }
            Generation::Starting { cancelled, .. } if shutdown => {
                *cancelled = true;
                true
            }
            _ => false,
        }
    }

    fn stop_current(&mut self) -> Option<ToolOutput> {
        self.interrupt_worker(true);
        let game = match &mut self.managed.generation {
            Generation::Starting { previous, .. } => previous.take(),
            Generation::Active(_) => {
                let game = self.managed.take_active();
                self.managed.generation = Generation::Retiring;
                game
            }
            _ => None,
        };
        game.map(|game| self.retire(*game))
    }

    pub(super) fn session_action(&mut self, args: Value) -> ToolOutput {
        with_args(args, |args: SessionArgs| match args.op {
            SessionOp::Status => {
                self.accept_game();
                self.refresh_status();
                let Ok(operations) = self.ops.list_ops() else {
                    return operation_fault(ManagerError::Unavailable);
                };
                let stopping = self.stopping();
                let operations = operations
                    .into_iter()
                    .filter(|op| args.op_id.as_ref().is_none_or(|id| op.op_id == *id))
                    .map(operation_status)
                    .collect::<Vec<_>>();
                let (state, readiness) = match self.managed.active() {
                    Some(game) => (
                        if game.paused { "paused" } else { "running" },
                        game.host.try_lock().ok().map(|host| host.last_readiness()),
                    ),
                    None if stopping => ("stopping", None),
                    None if matches!(
                        self.managed.generation,
                        Generation::BorrowedForRpc { .. }
                    ) =>
                    {
                        ("busy", None)
                    }
                    None if matches!(self.managed.generation, Generation::Starting { .. }) => {
                        ("starting", None)
                    }
                    None => ("inactive", None),
                };
                let mut result = ToolOutput::report(
                    &json!({
                        "state": state, "readiness": readiness, "ops": operations,
                        "dropped_count": self.managed.cached_losses,
                        "retiring": stopping,
                    }),
                    &[],
                );
                if self.options.editor_ipc {
                    result.value["editor_play"] = self.editor_status();
                }
                result
            }
            SessionOp::Cancel => {
                let mut interrupted = false;
                let cancelled = match args.op_id.as_deref() {
                    Some(id) => match self.ops.cancel(id) {
                        Ok(Some((status, changed))) => {
                            interrupted = changed && self.managed.cancel_op(id);
                            vec![status]
                        }
                        Ok(None) => return ToolOutput::invalid("Unknown op_id"),
                        Err(error) => return operation_fault(error),
                    },
                    None => {
                        let Ok(cancelled) = self.ops.cancel_all() else {
                            return operation_fault(ManagerError::Unavailable);
                        };
                        for status in &cancelled {
                            interrupted |= self.managed.cancel_op(&status.op_id);
                        }
                        interrupted |= self.interrupt_worker(false);
                        cancelled
                    }
                };
                if interrupted || self.stopping() {
                    return ToolOutput::report(&json!({"state":"stopping","ops": cancelled}), &[]);
                }
                ToolOutput::report(&json!({"ops": cancelled}), &[])
            }
            SessionOp::Stop => {
                self.stopped_through = self.ingress;
                self.accept_game();
                let cancelled = self.ops.cancel_all();
                let stopped = self.stop_current();
                let Ok(cancelled) = cancelled else {
                    return operation_fault(ManagerError::Unavailable);
                };
                stopped.unwrap_or_else(|| ToolOutput::report(
                    &json!({"state": if self.stopping() {"stopping"} else {"inactive"}, "ops": cancelled}), &[]))
            }
            SessionOp::Start | SessionOp::Restart | SessionOp::Rebuild => {
                self.start(args.op, args.mode)
            }
            SessionOp::Pause | SessionOp::Resume => {
                self.accept_game();
                let Some(game) = self.managed.active_mut() else {
                    return self.unavailable();
                };
                let (output, dead) =
                    pause_game(game, matches!(args.op, SessionOp::Pause), || false);
                if dead {
                    self.managed.generation = Generation::Idle;
                }
                output
            }
        })
    }

    pub(super) fn uses_game(&mut self, tool: Tool, args: &Value) -> bool {
        match tool {
            Tool::Run | Tool::Sync => true,
            Tool::Session => matches!(args["op"].as_str(), Some("pause" | "resume")),
            Tool::Patch => args.get("proposal").is_none(),
            Tool::Checkpoint => args["op"] != "replay",
            Tool::Observe => {
                self.accept_game();
                !self.options.editor_ipc
                    || (!matches!(self.managed.generation, Generation::Idle)
                        && !args.as_object().is_some_and(|fields| {
                            fields.keys().any(|k| k.starts_with("expected_editor_"))
                        }))
            }
            _ => false,
        }
    }

    pub(super) fn async_checkpoint(&mut self, args: Value) -> ToolOutput {
        if self.workers.load(Ordering::Acquire) >= 16 {
            return ToolOutput::error(
                "nara.mcp.operations_busy",
                "The background operation queue is full.",
            );
        }
        let cancel = Arc::default();
        let Some((mut game, _)) = self.take_active_game(&cancel) else {
            return self.unavailable();
        };
        let (send, receive) = mpsc::sync_channel(1);
        let output = self.background("checkpoint", EventChannel::Runtime, move |control| {
            let (result, dead) = execute_game_rpc(&mut game, Tool::Checkpoint, &args, || {
                control.stop() || cancel.load(Ordering::Acquire)
            });
            let _ = send.send((!dead).then(|| Box::new(game)));
            result
        });
        if let Some(op_id) = output.value["op_id"].as_str() {
            let Generation::BorrowedForRpc { job, .. } = &mut self.managed.generation else {
                unreachable!()
            };
            *job = Some(AsyncGame {
                op_id: op_id.into(),
                receiver: receive,
            });
        } else {
            self.managed.generation = self.vacant();
        }
        output
    }

    pub(super) fn managed_command(
        &mut self,
        tool: Tool,
        args: &Value,
        control: &ToolControl<'_>,
    ) -> ToolOutput {
        self.accept_game();
        let Some(game) = self.managed.active_mut() else {
            return self.unavailable();
        };
        if tool == Tool::Capture {
            return ToolOutput::unsupported("No live capture provider.");
        }
        let (output, dead) = match game.host() {
            Ok(mut host) => execute_rpc(&mut host, &self.spool, tool, args, || control.stop()),
            Err(error) => runtime::rpc_error(error, true),
        };
        if dead {
            self.managed.generation = Generation::Idle;
        }
        output
    }

    pub(super) fn event_page(&mut self, args: Value) -> ToolOutput {
        self.accept_game();
        if let Some(game) = self.managed.active()
            && let Ok(mut host) = game.host.try_lock()
        {
            let _ = host.drain_events(&self.spool);
        }
        with_args(args, |args: EventsArgs| {
            let page = self.spool.query(
                args.since,
                args.limit.unwrap_or(16),
                args.channels.as_deref(),
                args.level,
            );
            let mut output = ToolOutput::report(&page, &[]);
            if self.spool.history_pending() {
                output.value["history_pending"] = json!(true);
            }
            let warnings = self.spool.durability_warnings();
            if warnings != 0 {
                output.value["durability_warnings"] = json!(warnings);
            }
            output
        })
    }

    pub(super) fn read_report(&self, args: Value) -> ToolOutput {
        with_args(args, |args: ReadArgs| {
            match self.ops.read_report_page(
                &args.report_id,
                args.expected_revision.as_deref(),
                args.cursor,
                args.max_bytes.unwrap_or(2048),
            ) {
                Ok(page) => ToolOutput::report(&page, &[]),
                Err(error) => ToolOutput::error("nara.mcp.report_unavailable", error),
            }
        })
    }
}

impl Session<'_> {
    pub(super) fn shutdown_until(
        &mut self,
        active: Option<super::InFlightCall>,
        deadline: Instant,
    ) -> io::Result<()> {
        if self.managed.shutdown_started {
            return Ok(());
        }
        self.managed.shutdown_started = true;
        self.shutdown.store(true, Ordering::Release);
        let mut registry_faulted = self.ops.cancel_all().is_err();
        self.stop_current();
        let mut clean = true;
        if let Some(job) = active {
            job.cancelled.store(true, Ordering::Release);
            // After timeout the worker still owns the game and drops any late result.
            match job.done.wait_until(deadline) {
                Ok(super::InFlightResult::Game(_, _, Some(game))) => {
                    self.retire(*game);
                }
                Ok(_) => (),
                Err(_) => clean = false,
            }
        }
        if let Some(handle) = self.managed.editor_poll.take() {
            clean &= handle.wait_until(deadline).is_ok();
        }
        if let Some(handle) = self.managed.runtime_poll.take() {
            clean &= handle.wait_until(deadline).is_ok();
        }
        match self
            .ops
            .wait_all(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(done) => clean &= done,
            Err(_) => registry_faulted = true,
        }
        self.accept_game();
        self.stop_current();
        match self
            .ops
            .wait_all(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(done) => clean &= done,
            Err(_) => registry_faulted = true,
        }
        if registry_faulted {
            return Err(io::Error::other(ManagerError::Unavailable));
        }
        if !clean || Instant::now() > deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "MCP workers or supervised processes did not retire by the shutdown deadline",
            ));
        }
        if self.managed.retirement_failed.load(Ordering::Acquire) {
            return Err(io::Error::other("MCP session retirement failed"));
        }
        Ok(())
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if !self.managed.shutdown_started {
            let _ = self.shutdown_until(None, Instant::now() + super::SHUTDOWN_TIMEOUT);
        }
    }
}

fn operation_fault(error: ManagerError) -> ToolOutput {
    let mut out = ToolOutput::error("nara.mcp.operations_unavailable", error.to_string());
    if error == ManagerError::TrackingLost {
        out.value["outcome_unknown"] = json!(true);
        out = out.executed(crate::workflow::operation::Execution::unknown());
    }
    out
}

struct Worker(Arc<AtomicUsize>);

impl Drop for Worker {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn operation_status(status: BackgroundOpStatus) -> Value {
    let mut value = json!(status);
    if let Some(revision) = &status.report_revision {
        value["revision"] = json!(revision);
    }
    value
}

pub(super) fn inactive() -> ToolOutput {
    ToolOutput::error("session_inactive", "No supervised session is active.")
}

pub(super) fn fit_events(id: &Value, result: &mut ToolOutput, cap: usize) {
    while !rpc::fits_tool(id, result, cap) {
        let Some(events) = result.value["events"]
            .as_array_mut()
            .filter(|events| events.len() > 1)
        else {
            break;
        };
        events.truncate(events.len().div_ceil(2));
        result.value["next_cursor"] = events
            .last()
            .map_or(Value::Null, |event| event["seq"].clone());
        result.value["has_more"] = json!(true);
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/managed_rpc.rs"]
mod managed_rpc;
