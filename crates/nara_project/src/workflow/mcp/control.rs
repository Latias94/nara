use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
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
    CargoPackage, DevLaunchConfig, DevLaunchMode, DevSession, DevSessionError, DevSessionSpec,
    events::DEFAULT_EVENT_SPOOL_CAPACITY, ops::BackgroundOpStatus,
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
    editor_poll: Option<thread::JoinHandle<Value>>,
    runtime_poll: Option<thread::JoinHandle<(u64, u64, Option<bool>)>>,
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
    fn host(&self) -> std::sync::MutexGuard<'_, DevSession> {
        self.host.lock().unwrap_or_else(|e| e.into_inner())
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
        let readable = fs::metadata(&path)
            .is_ok_and(|meta| meta.is_file() && meta.len() <= 8 * 1024 * 1024)
            && nara_core::fs::CanonicalPath::resolve_existing(&path)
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
            .all(|candidate| !nara_core::fs::is_link_at(candidate).unwrap_or(false));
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
                let operations = self.ops.list_ops();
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
                        Some((status, changed)) => {
                            interrupted = changed && self.managed.cancel_op(id);
                            vec![status]
                        }
                        None => return ToolOutput::invalid("Unknown op_id"),
                    },
                    None => {
                        let cancelled = self.ops.cancel_all();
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
                self.stop_current().unwrap_or_else(|| ToolOutput::report(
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

    fn stopping(&self) -> bool {
        self.managed.retiring.load(Ordering::Acquire) != 0
            || match &self.managed.generation {
                Generation::Starting { cancelled, .. } => *cancelled,
                Generation::BorrowedForRpc { retire, .. } => *retire,
                Generation::Retiring => true,
                _ => false,
            }
    }

    pub(super) fn unavailable(&self) -> ToolOutput {
        if matches!(self.managed.generation, Generation::Idle) {
            inactive()
        } else {
            ToolOutput::error("session_busy", "The supervised session is busy.")
        }
    }

    pub(super) fn accept_game(&mut self) {
        match &mut self.managed.generation {
            Generation::Retiring if self.managed.retiring.load(Ordering::Acquire) == 0 => {
                self.managed.generation = Generation::Idle
            }
            Generation::BorrowedForRpc { job: Some(job), .. } => {
                if self
                    .ops
                    .status(&job.op_id)
                    .is_none_or(|s| s.finished_ms.is_some())
                {
                    let game = job.receiver.try_recv().ok().flatten();
                    self.restore_active_game(self.managed.session_gen, game);
                }
            }
            Generation::Starting {
                op_id,
                candidate,
                previous,
                cancelled,
            } => {
                let status = self.ops.status(op_id);
                if status.as_ref().is_some_and(|s| s.finished_ms.is_none()) {
                    return;
                }
                // The launch thread sends before reporting its final timeout/cancellation check.
                let accepted = status
                    .is_some_and(|s| s.state == crate::workflow::ops::BackgroundOpState::Completed);
                let old = previous.take();
                let next = match candidate.try_recv() {
                    Ok(game) if *cancelled || !accepted => {
                        self.retire(game);
                        old
                    }
                    Ok(game) => {
                        self.managed.session_gen += 1;
                        if let Some(game) = old {
                            self.retire(*game);
                        }
                        Some(Box::new(game))
                    }
                    Err(_) => old,
                };
                self.managed.generation = next.map_or_else(|| self.vacant(), Generation::Active);
            }
            _ => (),
        }
        // Poll without waiting for a worker that currently owns the channel.
        let exited = self.managed.active().and_then(|game| {
            let mut host = game.host.try_lock().ok()?;
            match host.poll_exit() {
                Ok(Some(status)) => Some(format!("managed game exited ({status})")),
                Ok(None) => None,
                Err(error) => Some(format!("managed game poll failed: {error}")),
            }
        });
        if let Some(reason) = exited
            && let Some(game) = self.managed.take_active()
        {
            self.managed.generation = Generation::Retiring;
            self.retire_with_reason(*game, Some(reason));
        }
    }

    // Policy pause may change outside MCP. Refresh on a worker and publish only to
    // the generation that initiated the observation. Never wait on the control lane.
    fn refresh_status(&mut self) {
        if let Some(count) = self.spool.cached_losses() {
            self.managed.cached_losses = count;
        }
        if self
            .managed
            .runtime_poll
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
        {
            match self.managed.runtime_poll.take().unwrap().join() {
                Ok((generation, control_gen, Some(paused)))
                    if generation == self.managed.session_gen =>
                {
                    if let Some(game) = self.managed.active_mut()
                        && game.control_gen == control_gen
                    {
                        game.paused = paused;
                    }
                }
                Err(_) => self
                    .managed
                    .retirement_failed
                    .store(true, Ordering::Release),
                _ => (),
            }
        }
        if self.managed.runtime_poll.is_none()
            && let Some(game) = self.managed.active()
        {
            let control_gen = game.control_gen;
            let host = Arc::downgrade(&game.host);
            let artifacts = game.artifacts.clone();
            let generation = self.managed.session_gen;
            let spool = self.spool.clone();
            self.managed.runtime_poll = thread::Builder::new()
                .name("nara-mcp-runtime-status".into())
                .spawn(move || {
                    let _artifacts = artifacts;
                    let paused = host.upgrade().and_then(|host| {
                        let mut host = host.try_lock().ok()?;
                        let status = host.poll_status();
                        let _ = host.drain_events(&spool);
                        status.ok().map(|value| value.stamp.paused)
                    });
                    (generation, control_gen, paused)
                })
                .ok();
        }
    }

    fn editor_status(&mut self) -> Value {
        if self
            .managed
            .editor_poll
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
        {
            match self.managed.editor_poll.take().unwrap().join() {
                Ok(status) => self.managed.editor_status = Some((Instant::now(), status)),
                Err(_) => self
                    .managed
                    .retirement_failed
                    .store(true, Ordering::Release),
            }
        }
        if self.managed.editor_poll.is_none()
            && self
                .managed
                .editor_status
                .as_ref()
                .is_none_or(|(time, _)| time.elapsed() > Duration::from_millis(250))
        {
            let project = self.project.to_path_buf();
            let options = *self.options;
            let editor_dir = self.editor_ipc_dir.map(Path::to_path_buf);
            let shutdown = Arc::clone(&self.shutdown);
            self.managed.editor_poll = thread::Builder::new()
                .name("nara-mcp-editor-status".into())
                .spawn(move || {
                    let control = ToolControl::new(&shutdown, TOOL_TIMEOUT);
                    let status = Tool::Observe.execute(
                        &project,
                        &options,
                        editor_dir.as_deref(),
                        json!({"view":"status"}),
                        &control,
                    );
                    status.value
                })
                .ok();
        }
        self.managed
            .editor_status
            .as_ref()
            .map_or_else(|| json!({"state":"pending"}), |(_, status)| status.clone())
    }

    fn start(&mut self, op: SessionOp, mode: Option<DevLaunchMode>) -> ToolOutput {
        self.accept_game();
        if self.stopping()
            || !matches!(
                self.managed.generation,
                Generation::Idle | Generation::Active(_)
            )
            || (matches!(op, SessionOp::Start) && self.managed.active().is_some())
        {
            return ToolOutput::invalid("A managed session is already starting or running");
        }
        let project = self.project.to_path_buf();
        let active = self.managed.active();
        let mode = mode
            .or_else(|| active.map(|game| game.mode))
            .unwrap_or(DevLaunchMode::Headless);
        let existing = if matches!(op, SessionOp::Restart) {
            active.map(|game| (game.executable.clone(), Arc::clone(&game.artifacts)))
        } else {
            None
        };
        let kind = match op {
            SessionOp::Restart => "restart",
            SessionOp::Rebuild => "rebuild",
            _ => "start",
        };
        let (send, receive) = mpsc::sync_channel(1);
        let output = self.background(kind, EventChannel::BuildStage, move |control| {
            if let Some(result) = control.stop_before_tool(Tool::Session) {
                return result;
            }
            let result = launch(project, mode, existing, control, &send);
            control.finish(Tool::Session, result)
        });
        if let Some(id) = output.value["op_id"].as_str() {
            self.managed.generation = Generation::Starting {
                op_id: id.into(),
                candidate: receive,
                previous: self.managed.take_active(),
                cancelled: false,
            };
        }
        output
    }

    pub(super) fn take_active_game(&mut self, cancel: &Arc<AtomicBool>) -> Option<(Game, u64)> {
        self.accept_game();
        let game = self.managed.take_active()?;
        self.managed.generation = Generation::BorrowedForRpc {
            cancel: cancel.clone(),
            job: None,
            retire: false,
        };
        Some((*game, self.managed.session_gen))
    }

    fn vacant(&self) -> Generation {
        if self.managed.retiring.load(Ordering::Acquire) == 0 {
            Generation::Idle
        } else {
            Generation::Retiring
        }
    }

    pub(super) fn restore_active_game(&mut self, generation: u64, game: Option<Box<Game>>) {
        if generation != self.managed.session_gen {
            return;
        }
        let Generation::BorrowedForRpc { retire, .. } = self.managed.generation else {
            return;
        };
        if let Some(game) = game {
            if !retire {
                self.managed.generation = Generation::Active(game);
                return;
            }
            self.retire(*game);
        }
        self.managed.generation = self.vacant();
    }

    fn retire(&self, game: Game) -> ToolOutput {
        self.retire_with_reason(game, None)
    }

    fn retire_with_reason(&self, game: Game, reason: Option<String>) -> ToolOutput {
        self.managed.retiring.fetch_add(1, Ordering::AcqRel);
        let retirement = Worker(self.managed.retiring.clone());
        let failed = self.managed.retirement_failed.clone();
        self.background("stop", EventChannel::Lifecycle, move |control| {
            // The guard outlives the process even if stop fails or unwinds.
            let _retirement = retirement;
            let game = game;
            let result = game.host().stop();
            let _ = game.host().drain_events(&game.spool);
            if let Some(reason) = reason {
                control.event(EventChannel::Lifecycle, EventLevel::Warning, &reason);
            }
            if result.is_err() {
                failed.store(true, Ordering::Release);
            }
            match result {
                Ok(outcome) => ToolOutput::report(
                    &json!({"state":"inactive", "stop":format!("{outcome:?}")}),
                    &[],
                ),
                Err(error) => session_error(error),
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
        let (output, dead) =
            execute_rpc(&mut game.host(), &self.spool, tool, args, || control.stop());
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
        self.ops.cancel_all();
        self.stop_current();
        let mut clean = true;
        if let Some(job) = active {
            job.cancelled.store(true, Ordering::Release);
            clean &= join_until(job.handle, deadline);
            // A late send after timeout is dropped on the worker, which still owns the game.
            if let Ok(super::InFlightResult::Game(_, _, Some(game))) = job.done.try_recv() {
                self.retire(*game);
            }
            drop(job.done);
        }
        if let Some(handle) = self.managed.editor_poll.take() {
            clean &= join_until(handle, deadline);
        }
        if let Some(handle) = self.managed.runtime_poll.take() {
            clean &= join_until(handle, deadline);
        }
        clean &= self
            .ops
            .wait_all(deadline.saturating_duration_since(Instant::now()));
        self.accept_game();
        self.stop_current();
        clean &= self
            .ops
            .wait_all(deadline.saturating_duration_since(Instant::now()));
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

fn join_until<T>(handle: thread::JoinHandle<T>, deadline: Instant) -> bool {
    while !handle.is_finished() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        thread::sleep(Duration::from_millis(2).min(remaining));
    }
    handle.join().is_ok()
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if !self.managed.shutdown_started {
            let _ = self.shutdown_until(None, Instant::now() + super::SHUTDOWN_TIMEOUT);
        }
    }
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

fn rpc_error(error: DevSessionError, unknown: bool) -> (ToolOutput, bool) {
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

fn launch(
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
    let mut host = match DevSession::spawn_supervised(spec, "nara-mcp", || control.stop()) {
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

fn session_error(error: impl Into<DevSessionError>) -> ToolOutput {
    rpc_error(error.into(), false).0
}

fn pause_game(game: &mut Game, pause: bool, cancel: impl Fn() -> bool) -> (ToolOutput, bool) {
    let result = game.host().set_pause_cancellable(pause, cancel);
    match result {
        Ok(paused) => {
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
        Err(error) => rpc_error(error, game.host().outcome_unknown()),
    }
}

pub(super) fn execute_game_rpc(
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
    execute_rpc(&mut game.host(), &game.spool, tool, args, cancel)
}

pub(super) fn execute_rpc(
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
