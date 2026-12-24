use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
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
use crate::{
    play::{BuildRequest, ProjectTrust, build_interruptible},
    workflow::{
        CargoPackage, DevLaunchConfig, DevLaunchMode, DevSession, DevSessionSpec,
        MAX_STEP_FIXED_TICKS,
        events::{DEFAULT_EVENT_SPOOL_CAPACITY, read_spool_file},
        ops::BackgroundOpStatus,
    },
};

#[derive(Default)]
pub(super) struct Managed {
    active: Option<Game>,
    pending: Option<(String, mpsc::Receiver<Game>)>,
    editor_status: Option<(Instant, Value)>,
    editor_poll: Option<mpsc::Receiver<Value>>,
}

struct Game {
    host: DevSession,
    mode: DevLaunchMode,
    executable: PathBuf,
    artifacts: Arc<tempfile::TempDir>,
    paused: bool,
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
    pub(super) fn new(
        project: &'a Path,
        options: &'a McpOptions,
        editor_ipc_dir: Option<&'a Path>,
    ) -> Self {
        let path = project.join(".nara/session-events.jsonl");
        let capacity = DEFAULT_EVENT_SPOOL_CAPACITY;
        let readable = fs::metadata(&path)
            .is_ok_and(|meta| meta.is_file() && meta.len() <= 8 * 1024 * 1024)
            && path
                .canonicalize()
                .ok()
                .zip(project.canonicalize().ok())
                .is_some_and(|(path, root)| path.starts_with(root));
        let parent = project.join(".nara");
        let writable_path = project.is_dir()
            && !nara_core::fs::is_link_at(&parent).unwrap_or(false)
            && !nara_core::fs::is_link_at(&path).unwrap_or(false);
        let durable = if options.trusted
            && writable_path
            && ((readable && finish_crash_line(&path).is_ok()) || !path.exists())
        {
            EventSpool::with_file(&path, capacity).ok()
        } else {
            None
        };
        let mut recovered = Vec::new();
        let spool = durable.unwrap_or_else(|| {
            if readable {
                recovered = read_spool_file(&path).unwrap_or_default();
                recovered.sort_by_key(|entry| entry.seq);
            }
            let spool = EventSpool::in_memory(capacity);
            let discard = recovered.len().saturating_sub(capacity);
            spool.record_external_drops(
                recovered
                    .first()
                    .map_or(0, |entry| entry.seq.saturating_sub(1))
                    + discard as u64,
            );
            recovered.drain(..discard);
            spool
        });
        if spool.file_path().is_some()
            && let Some(first) = spool.query(0, 1, None, None).events.first()
        {
            spool.record_external_drops(first.seq.saturating_sub(1 + spool.dropped_count()));
        }
        Self {
            project,
            options,
            editor_ipc_dir,
            lifecycle: Lifecycle::New,
            cooldowns: BTreeMap::new(),
            ops: BackgroundOpManager::new(),
            spool,
            recovered,
            workers: Arc::default(),
            managed: Managed::default(),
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

    pub(super) fn session_action(&mut self, args: Value) -> ToolOutput {
        with_args(args, |args: SessionArgs| match args.op {
            SessionOp::Status => {
                self.accept_game();
                let operations = self
                    .ops
                    .list_ops()
                    .into_iter()
                    .filter(|op| args.op_id.as_ref().is_none_or(|id| op.op_id == *id))
                    .map(operation_status)
                    .collect::<Vec<_>>();
                let (state, readiness) = match &self.managed.active {
                    Some(game) => (
                        if game.paused { "paused" } else { "running" },
                        Some(game.host.last_readiness()),
                    ),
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
                ToolOutput::report(&json!({"ops": cancelled}), &[])
            }
            SessionOp::Stop => {
                self.accept_game();
                let cancelled = self.ops.cancel_all();
                self.managed.pending = None;
                if let Some(mut game) = self.managed.active.take() {
                    self.background("stop", EventChannel::Lifecycle, move |_| {
                        match game.host.stop() {
                            Ok(outcome) => ToolOutput::report(
                                &json!({"state": "inactive", "stop": format!("{outcome:?}")}),
                                &[],
                            ),
                            Err(error) => session_error(error),
                        }
                    })
                } else {
                    ToolOutput::report(&json!({"state": "inactive", "ops": cancelled}), &[])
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
                    game.host.pause()
                } else {
                    game.host.resume()
                };
                if let Err(error) = result {
                    return session_error(error);
                }
                game.paused = pause;
                ToolOutput::report(
                    &json!({ "state": if pause { "paused" } else { "running" } }),
                    &[],
                )
            }
        })
    }

    fn accept_game(&mut self) {
        if let Some((_, receiver)) = &self.managed.pending {
            match receiver.try_recv() {
                Ok(game) => {
                    if let Some(mut old) = self.managed.active.replace(game) {
                        self.background("stop", EventChannel::Lifecycle, move |_| {
                            match old.host.stop() {
                                Ok(_) => ToolOutput::report(&json!({}), &[]),
                                Err(error) => session_error(error),
                            }
                        });
                    }
                    self.managed.pending = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.managed.pending = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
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
            let (send, receive) = mpsc::sync_channel(1);
            let _ = thread::Builder::new()
                .name("nara-mcp-editor-status".into())
                .spawn(move || {
                    let cancelled = AtomicBool::new(false);
                    let control = ToolControl::new(&cancelled, TOOL_TIMEOUT);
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

    pub(super) fn managed_command(&mut self, tool: Tool, args: &Value) -> ToolOutput {
        self.accept_game();
        let Some(game) = &mut self.managed.active else {
            return inactive();
        };
        if tool == Tool::Observe && matches!(args["view"].as_str(), Some("status") | None) {
            return ToolOutput::report(
                &json!({ "readiness": game.host.last_readiness(), "paused": game.paused, "mode": game.mode }),
                &[],
            );
        }
        if tool != Tool::Run {
            return ToolOutput::unsupported(
                "The supervised host has no provider for this operation.",
            );
        }
        let (result, ticks) = match args["op"].as_str() {
            Some("step_fixed" | "step_until") => {
                let Some(ticks) = args["ticks"]
                    .as_u64()
                    .and_then(|ticks| u32::try_from(ticks).ok())
                    .filter(|ticks| (1..=MAX_STEP_FIXED_TICKS).contains(ticks))
                else {
                    return ToolOutput::invalid(format!(
                        "ticks must be in 1..={MAX_STEP_FIXED_TICKS}"
                    ));
                };
                (game.host.step_fixed(ticks), Some(ticks))
            }
            Some("host_frame") => (game.host.step_host_frame(), None),
            Some("input" | "action") => {
                return ToolOutput::unsupported(
                    "The supervised host has no input or action request.",
                );
            }
            _ => return ToolOutput::invalid("Unknown run operation"),
        };
        match result {
            Ok(()) => ToolOutput::report(
                &json!({"op": args["op"], "ticks": ticks, "readiness": game.host.last_readiness()}),
                &[],
            ),
            Err(error) => session_error(error),
        }
    }

    pub(super) fn event_page(&self, args: Value) -> ToolOutput {
        with_args(args, |args: EventsArgs| {
            let offset = self.recovered.last().map_or(0, |event| event.seq);
            let limit = args.limit.unwrap_or(16).clamp(1, 256);
            let mut page = self.spool.query(
                args.since.saturating_sub(offset),
                limit,
                args.channels.as_deref(),
                args.level,
            );
            for event in &mut page.events {
                event.seq = event.seq.saturating_add(offset);
            }
            let live = page.events;
            page.events = self
                .recovered
                .iter()
                .filter(|entry| entry.seq > args.since)
                .filter(|entry| {
                    args.channels
                        .as_ref()
                        .is_none_or(|allowed| allowed.contains(&entry.channel))
                })
                .filter(|entry| args.level.is_none_or(|level| entry.level <= level))
                .take(limit + 1)
                .cloned()
                .chain(live)
                .collect();
            page.has_more |= page.events.len() > limit;
            page.events.truncate(limit);
            page.next_cursor = page.events.last().map_or(args.since, |event| event.seq);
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
        self.ops.cancel_all();
        if let Some(mut game) = self.managed.active.take() {
            let _ = game.host.stop();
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
    if status.report_id.is_some() {
        value["revision"] = json!(format!("{}-rev1", status.op_id));
    }
    value
}

fn launch(
    project: PathBuf,
    mode: DevLaunchMode,
    existing: Option<(PathBuf, Arc<tempfile::TempDir>)>,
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
            let features = package
                .required_features(binary)
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            let state = project.join(".nara");
            if let Err(error) = nara_core::fs::SafeDir::open_root(&project)
                .and_then(|root| root.ensure_dir(".nara"))
            {
                return session_error(error);
            }
            let artifacts = match nara_cook::process::private_tempdir_in(&state, "mcp-play-") {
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
    let readiness = host.last_readiness();
    if let Some(result) = control.stop_before_tool(Tool::Session) {
        return result;
    }
    if send
        .send(Game {
            host,
            mode,
            executable,
            artifacts,
            paused: false,
        })
        .is_err()
    {
        return inactive();
    }
    ToolOutput::report(&json!({"state": "running", "readiness": readiness}), &[])
}

fn session_error(error: impl std::fmt::Display) -> ToolOutput {
    ToolOutput::error("nara.mcp.session", error.to_string())
}

fn inactive() -> ToolOutput {
    ToolOutput::error("session_inactive", "No supervised session is active.")
}

fn finish_crash_line(path: &Path) -> std::io::Result<()> {
    let mut file = OpenOptions::new().read(true).append(true).open(path)?;
    if file.metadata()?.len() > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            file.write_all(b"\n")?;
        }
    }
    Ok(())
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
