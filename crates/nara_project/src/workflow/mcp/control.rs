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
    active: Option<Game>,
    session_gen: u64,
    stopped_gen: u64,
    stop_requested: Arc<AtomicBool>,
    in_flight: Option<(u64, Arc<AtomicBool>)>,
    pending: Option<(String, mpsc::Receiver<Game>)>,
    editor_status: Option<(Instant, Value)>,
    editor_poll: Option<mpsc::Receiver<Value>>,
}

impl Managed {
    fn interrupt(&mut self) -> bool {
        let Some((generation, cancel)) = &self.in_flight else {
            return false;
        };
        self.stopped_gen = *generation;
        self.stop_requested.store(true, Ordering::Release);
        cancel.store(true, Ordering::Release);
        true
    }
}

/// Owns an MCP play staging directory together with an exclusive `.active` lease so
/// `nara clean --run` / `nara clean --all` skips the directory while the build or session
/// is live (including across `SessionOp::Restart` reuse).
pub(super) struct PlayArtifacts {
    // Release the `.active` handle before `TempDir` removes the staging directory on Windows.
    _lease: fs::File,
    dir: tempfile::TempDir,
}

impl PlayArtifacts {
    pub(super) fn create_in(run_dir: &Path) -> io::Result<Self> {
        let dir = nara_cook::process::private_tempdir_in(
            run_dir,
            nara_core::ProjectWorkspaceLayout::MCP_PLAY_DIR_PREFIX,
        )?;
        Self::with_lease(dir)
    }

    #[cfg(test)]
    pub(super) fn new_temp() -> io::Result<Self> {
        Self::with_lease(tempfile::tempdir()?)
    }

    fn with_lease(dir: tempfile::TempDir) -> io::Result<Self> {
        let lease = fs::File::create_new(dir.path().join(".active"))?;
        lease.try_lock()?;
        Ok(Self { _lease: lease, dir })
    }

    pub(super) fn path(&self) -> &Path {
        self.dir.path()
    }
}

pub(super) struct Game {
    host: Arc<std::sync::Mutex<DevSession>>,
    spool: EventSpool,
    mode: DevLaunchMode,
    executable: PathBuf,
    artifacts: Arc<PlayArtifacts>,
    paused: bool,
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
            EventSpool::with_file(&path, capacity).ok()
        } else {
            None
        };
        let spool = durable
            .or_else(|| {
                readable
                    .then(|| EventSpool::snapshot(&path, capacity).ok())
                    .flatten()
            })
            .unwrap_or_else(|| EventSpool::in_memory(capacity));
        Self {
            project,
            options,
            editor_ipc_dir,
            lifecycle: Lifecycle::New,
            cooldowns: BTreeMap::new(),
            ops: BackgroundOpManager::new(),
            spool,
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
        let status = self.ops.spawn(kind.clone(), move |cancel| {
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
            if result.ok { Ok(payload) } else { Err(payload) }
        });
        ToolOutput::report(
            &json!({ "async": true, "op_id": status.op_id, "state": status.state }),
            &[],
        )
    }

    fn interrupt_worker(&mut self) -> bool {
        if let Some(cancel) = &self.worker_cancel {
            cancel.store(true, Ordering::Release);
        }
        self.managed.interrupt()
    }

    pub(super) fn session_action(&mut self, args: Value) -> ToolOutput {
        with_args(args, |args: SessionArgs| match args.op {
            SessionOp::Status => {
                self.accept_game();
                let operations = self.ops.list_ops();
                let stopping = operations
                    .iter()
                    .any(|op| op.kind == "stop" && op.finished_ms.is_none());
                let operations = operations
                    .into_iter()
                    .filter(|op| args.op_id.as_ref().is_none_or(|id| op.op_id == *id))
                    .map(operation_status)
                    .collect::<Vec<_>>();
                let (state, readiness) = match &mut self.managed.active {
                    Some(game) => match game.host.try_lock() {
                        Ok(mut host) => {
                            // Policy owners can acquire or release pause without a control command.
                            match host.observe_state() {
                                Ok(status) => game.paused = status.stamp.paused,
                                Err(error) => return session_error(error),
                            }
                            (
                                if game.paused { "paused" } else { "running" },
                                Some(host.last_readiness()),
                            )
                        }
                        Err(_) => ("busy", None),
                    },
                    None if stopping
                        || self.managed.in_flight.is_some()
                            && self.managed.stop_requested.load(Ordering::Acquire) =>
                    {
                        ("stopping", None)
                    }
                    None if self.managed.in_flight.is_some() => ("busy", None),
                    None if self.managed.pending.is_some() => ("starting", None),
                    None => ("inactive", None),
                };
                let mut result = ToolOutput::report(
                    &json!({
                        "state": state, "readiness": readiness, "ops": operations,
                        "dropped_count": self.spool.dropped_count(),
                    }),
                    &[],
                );
                if self.options.editor_ipc {
                    result.value["editor_play"] = self.editor_status();
                }
                result
            }
            SessionOp::Cancel => {
                self.accept_game();
                let cancelled = match args.op_id.as_deref() {
                    Some(id) => match self.ops.cancel(id) {
                        Some(status) => vec![status],
                        None => return ToolOutput::invalid("Unknown op_id"),
                    },
                    None => self.ops.cancel_all(),
                };
                if self
                    .managed
                    .pending
                    .as_ref()
                    .is_some_and(|(id, _)| args.op_id.as_ref().is_none_or(|target| target == id))
                {
                    self.managed.pending = None;
                }
                if args.op_id.is_none() && self.interrupt_worker() {
                    return ToolOutput::report(&json!({"state":"stopping","ops": cancelled}), &[]);
                }
                ToolOutput::report(&json!({"ops": cancelled}), &[])
            }
            SessionOp::Stop => {
                self.accept_game();
                let cancelled = self.ops.cancel_all();
                self.managed.pending = None;
                let stopping = self.interrupt_worker();
                if let Some(game) = self.managed.active.take() {
                    self.retire(game)
                } else {
                    ToolOutput::report(
                        &json!({"state": if stopping {"stopping"} else {"inactive"}, "ops": cancelled}),
                        &[],
                    )
                }
            }
            SessionOp::Start | SessionOp::Restart | SessionOp::Rebuild => {
                self.start(args.op, args.mode)
            }
            SessionOp::Pause | SessionOp::Resume => {
                self.accept_game();
                let Some(game) = &mut self.managed.active else {
                    return inactive();
                };
                let pause = matches!(args.op, SessionOp::Pause);
                let result = if pause {
                    game.host().pause().map(|()| true)
                } else {
                    game.host().resume_effectively_paused()
                };
                game.paused = match result {
                    Ok(paused) => paused,
                    Err(error) => {
                        if is_terminal_session_error(&error) {
                            self.managed.active = None;
                        }
                        return session_error(error);
                    }
                };
                ToolOutput::report(
                    &json!({ "state": if game.paused { "paused" } else { "running" } }),
                    &[],
                )
            }
        })
    }

    fn accept_game(&mut self) {
        if let Some((_, receiver)) = &self.managed.pending {
            match receiver.try_recv() {
                Ok(game) => {
                    self.managed.interrupt();
                    self.managed.session_gen += 1;
                    if let Some(old) = self.managed.active.replace(game) {
                        self.retire(old);
                    }
                    self.managed.pending = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.managed.pending = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        // Poll without waiting for a worker that currently owns the channel.
        let exited = self.managed.active.as_ref().and_then(|game| {
            let mut host = game.host.try_lock().ok()?;
            let _ = host.drain_events(&self.spool);
            match host.poll_exit() {
                Ok(Some(status)) => Some(format!("managed game exited ({status})")),
                Ok(None) => None,
                Err(error) => Some(format!("managed game poll failed: {error}")),
            }
        });
        if let Some(reason) = exited {
            self.managed.active = None;
            super::record(
                &self.spool,
                EventChannel::Lifecycle,
                EventLevel::Warning,
                &reason,
            );
        }
    }

    fn editor_status(&mut self) -> Value {
        if let Some(receiver) = &self.managed.editor_poll {
            match receiver.try_recv() {
                Ok(status) => {
                    self.managed.editor_poll = None;
                    self.managed.editor_status = Some((Instant::now(), status));
                }
                Err(mpsc::TryRecvError::Disconnected) => self.managed.editor_poll = None,
                Err(mpsc::TryRecvError::Empty) => {}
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
            let (send, receive) = mpsc::sync_channel(1);
            let _ = thread::Builder::new()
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
                    let _ = send.send(status.value);
                });
            self.managed.editor_poll = Some(receive);
        }
        self.managed
            .editor_status
            .as_ref()
            .map_or_else(|| json!({"state":"pending"}), |(_, status)| status.clone())
    }

    fn start(&mut self, op: SessionOp, mode: Option<DevLaunchMode>) -> ToolOutput {
        self.accept_game();
        if self.managed.pending.is_some()
            || (matches!(op, SessionOp::Start) && self.managed.active.is_some())
        {
            return ToolOutput::invalid("A managed session is already starting or running");
        }
        let project = self.project.to_path_buf();
        let active = self.managed.active.as_ref();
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
            self.managed.pending = Some((id.into(), receive));
        }
        output
    }

    pub(super) fn take_active_game(
        &mut self,
        cancel: &Arc<AtomicBool>,
    ) -> Option<(Game, u64, Arc<AtomicBool>)> {
        self.accept_game();
        let game = self.managed.active.take()?;
        let generation = self.managed.session_gen;
        self.managed.stop_requested = Arc::default();
        self.managed.in_flight = Some((generation, cancel.clone()));
        Some((game, generation, self.managed.stop_requested.clone()))
    }

    pub(super) fn restore_active_game(&mut self, generation: u64, game: Option<Box<Game>>) {
        let Some((_, cancel)) = self.managed.in_flight.take() else {
            return;
        };
        if let Some(game) = game {
            if self.managed.stopped_gen < generation
                && generation == self.managed.session_gen
                && !cancel.load(Ordering::Acquire)
            {
                self.managed.active = Some(*game);
            } else {
                self.retire(*game);
            }
        }
    }

    fn retire(&self, game: Game) -> ToolOutput {
        self.background("stop", EventChannel::Lifecycle, move |_| {
            match game.host().stop() {
                Ok(outcome) => ToolOutput::report(
                    &json!({"state":"inactive", "stop":format!("{outcome:?}")}),
                    &[],
                ),
                Err(error) => session_error(error),
            }
        })
    }

    pub(super) fn managed_command(&mut self, tool: Tool, args: &Value) -> ToolOutput {
        self.accept_game();
        let Some(game) = &mut self.managed.active else {
            return inactive();
        };
        if tool == Tool::Capture {
            return ToolOutput::unsupported("No live capture provider.");
        }
        let (output, dead) = execute_rpc(&mut game.host(), &self.spool, tool, args, || false);
        if dead {
            self.managed.active = None;
        }
        output
    }

    pub(super) fn event_page(&mut self, args: Value) -> ToolOutput {
        self.accept_game();
        with_args(args, |args: EventsArgs| {
            let page = self.spool.query(
                args.since,
                args.limit.unwrap_or(16),
                args.channels.as_deref(),
                args.level,
            );
            ToolOutput::report(&page, &[])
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

impl Drop for Session<'_> {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.ops.cancel_all();
        if let Some((_, receiver)) = self.managed.pending.take()
            && let Ok(game) = receiver.try_recv()
        {
            let _ = game.host().stop();
        }
        if let Some(game) = self.managed.active.take() {
            let _ = game.host().stop();
        }
        let _ = self.ops.wait_all(Duration::from_secs(5));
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

fn is_terminal_session_error(error: &DevSessionError) -> bool {
    !matches!(
        error,
        DevSessionError::Rejected(_)
            | DevSessionError::InvalidSpec(_)
            | DevSessionError::LeaseRequired
    )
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
            let layout = nara_core::ProjectWorkspaceLayout::new(&project);
            let run_dir = layout.run_dir();
            if let Err(error) = nara_core::fs::SafeDir::open_root(&project).and_then(|root| {
                root.ensure_nested_dir(nara_core::ProjectWorkspaceLayout::RUN_COMPONENTS)
            }) {
                return session_error(error);
            }
            let artifacts = match PlayArtifacts::create_in(&run_dir) {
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
    let mut host = match DevSession::spawn(spec) {
        Ok(host) => host,
        Err(error) => return session_error(error),
    };
    if let Err(error) = host.acquire_mutation_lease("nara-mcp") {
        return session_error(error);
    }
    let paused = match host.observe_state() {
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
            host: host.clone(),
            spool: spool.clone(),
            mode,
            executable,
            artifacts,
            paused,
        })
        .is_err()
    {
        return inactive();
    }
    spool.bind_session(&host);
    ToolOutput::report(
        &json!({"state": if paused { "paused" } else { "running" }, "readiness": readiness}),
        &[],
    )
}

fn session_error(error: impl std::fmt::Display) -> ToolOutput {
    ToolOutput::error("nara.mcp.session", error.to_string())
}

pub(super) fn execute_game_rpc(
    game: &Game,
    tool: Tool,
    args: &Value,
    cancel: impl Fn() -> bool,
) -> (ToolOutput, bool) {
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
            (
                ToolOutput::report(&outcome.value, diagnostic.as_slice()),
                false,
            )
        }
        Err(DevSessionError::Cancelled) => (
            ToolOutput::error("nara.mcp.cancelled", "Session request cancelled"),
            true,
        ),
        Err(error)
            if rpc::causal_call(tool, args)
                || tool == Tool::Run
                || (tool == Tool::Observe
                    && matches!(
                        args["view"].as_str(),
                        None | Some("ui" | "audio" | "status" | "perf" | "snapshot")
                    )) =>
        {
            let code = match &error {
                DevSessionError::Rejected(message) => message
                    .split_once(':')
                    .map(|(code, _)| code)
                    .filter(|code| {
                        matches!(
                            *code,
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
                        )
                    })
                    .unwrap_or("request_rejected"),
                _ => "invalid_arguments",
            };
            (
                ToolOutput::error(code, "Session request rejected"),
                is_terminal_session_error(&error),
            )
        }
        Err(DevSessionError::InvalidSpec(message)) => (ToolOutput::invalid(message), false),
        Err(error) => {
            let dead = is_terminal_session_error(&error);
            (session_error(error), dead)
        }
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
