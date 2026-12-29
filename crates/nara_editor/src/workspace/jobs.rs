use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, Thread},
    time::Duration,
};

use nara_core::{AssetId, Diagnostic, DiagnosticSeverity};
use nara_editor_core::{
    EditorRegistry,
    editor_ipc::{EditorPlayRequest, EditorPlayService},
    play::{
        BuildError, BuildEvent, BuildRequest, LiveFieldAddress, LiveReply, LiveRequestTicket,
        OutputLine, OutputStream, PlayBaselineSnapshot, PlayControl, PlayError, PlayModeSession,
        PlayState, PostPlayReview, flatten_snapshot,
    },
};
use nara_project::{
    EditorPlayMode,
    workflow::{
        CargoPackage, ProjectTrust, SCHEMA_BINARY, SchemaCacheError, read_project_manifest,
        refresh_schema_interruptible,
    },
};
use nara_reflect::ComponentFieldPath;
use nara_reflect::ComponentSchemaCatalog;
use nara_scene::authoring::{SceneDocument, builtin_component_schemas};

pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

pub enum Message {
    Started(Sender<PlayRequest>),
    Sample(Box<InspectorSample>),
    Schema(ComponentSchemaCatalog),
    Play {
        mode: EditorPlayMode,
        state: PlayState,
        pending: Option<PlayControl>,
        steps: u64,
    },
    PlayControlResult {
        control: PlayControl,
        result: Result<(), String>,
    },
    Review(Box<PostPlayReview>),
    Finished(Result<(), String>),
}

pub enum PlayRequest {
    Ipc(EditorPlayRequest),
    Describe,
    Read(u64, LiveFieldAddress, Vec<ComponentFieldPath>),
}
pub struct InspectorSample {
    pub reply: Result<LiveReply, String>,
    pub baseline: Option<PlayBaselineSnapshot>,
    pub writes: BTreeMap<ComponentFieldPath, nara_editor_core::play::LiveWriteState>,
}
#[derive(Default)]
struct Requests {
    ipc: EditorPlayService,
    inspector: Option<LiveRequestTicket>,
    inspector_paths: Vec<ComponentFieldPath>,
}
impl Requests {
    fn poll(&mut self, play: &mut PlayModeSession, rx: &Receiver<PlayRequest>, sink: &MessageSink) {
        const TIMEOUT: Duration = Duration::from_secs(2);
        self.ipc.poll(Some(play));
        if let Some(ticket) = self.inspector
            && let Some(reply) = play.take_live_reply(ticket)
        {
            self.inspector = None;
            let baseline = if matches!(reply, Ok(LiveReply::Capabilities(_))) {
                play.play_baseline().cloned()
            } else {
                None
            };
            sink.send(Message::Sample(Box::new(InspectorSample {
                writes: match &reply {
                    Ok(LiveReply::Field(sample)) => self
                        .inspector_paths
                        .drain(..)
                        .filter_map(|path| {
                            let address = LiveFieldAddress {
                                path,
                                ..sample.field.clone()
                            };
                            play.live_write_state(&address)
                                .map(|state| (address.path, state))
                        })
                        .collect(),
                    _ => BTreeMap::new(),
                },
                reply: reply.map_err(|error| error.to_string()),
                baseline,
            })));
        }
        for request in rx.try_iter() {
            let result = match request {
                PlayRequest::Ipc(request) => {
                    self.ipc.start(Some(play), request);
                    continue;
                }
                PlayRequest::Describe => play.describe_live_capabilities(TIMEOUT),
                PlayRequest::Read(epoch, field, paths) => {
                    self.inspector_paths = paths;
                    play.read_live_field(epoch, field, TIMEOUT)
                }
            };
            match result {
                Ok(ticket) => self.inspector = Some(ticket),
                Err(error) => sink.send(Message::Sample(Box::new(InspectorSample {
                    reply: Err(error.to_string()),
                    baseline: None,
                    writes: BTreeMap::new(),
                }))),
            }
        }
    }
}
const MAX_LINES: usize = 2048;
const MAX_BYTES: usize = 512 * 1024;
#[derive(Default)]
pub struct Logs {
    pub lines: Vec<Diagnostic>,
    bytes: usize,
    pub omitted: usize,
}
impl Logs {
    fn push(&mut self, line: Diagnostic) {
        let bytes = line.message.capacity()
            + line.code.as_ref().map_or(0, String::capacity)
            + line.location.as_ref().map_or(0, |loc| loc.path.capacity());
        if self.lines.len() >= MAX_LINES || bytes > MAX_BYTES - self.bytes {
            self.omitted = self.omitted.saturating_add(1);
        } else {
            self.bytes += bytes;
            self.lines.push(line);
        }
    }
}
const PERF_CAPACITY: usize = 240;

#[derive(Default)]
struct PlayQueue {
    samples: std::collections::VecDeque<nara_editor_core::play::PerfSummaryV2>,
    latest: Option<nara_telemetry::FrameKey>,
    cleared: Option<nara_telemetry::FrameKey>,
    dropped: u64,
}

impl PlayQueue {
    fn push(&mut self, sample: nara_editor_core::play::PerfSummaryV2) {
        let key = sample.key;
        let same_source = |k: nara_telemetry::FrameKey| {
            k.session_epoch == key.session_epoch && k.source == key.source
        };
        if self
            .cleared
            .is_some_and(|k| same_source(k) && key.sequence <= k.sequence)
        {
            return;
        }
        if self
            .latest
            .is_none_or(|k| !same_source(k) || key.sequence > k.sequence)
        {
            self.latest = Some(key);
        }
        if self.samples.len() == PERF_CAPACITY {
            self.samples.pop_front();
            self.dropped += 1;
        }
        self.samples.push_back(sample);
    }
}

#[derive(Clone, Default)]
pub(crate) struct PlayFeed(Arc<Mutex<PlayQueue>>);

impl PlayFeed {
    pub(crate) fn receive(
        &self,
        session: u64,
        frame: &nara_editor_core::play::DevChannelFrame,
    ) -> bool {
        let Some(mut sample) = nara_editor_core::play::PerfSummaryV2::decode(frame) else {
            return false;
        };
        sample.key.session_epoch = session;
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(sample);
        true
    }

    pub(crate) fn clear(&self) {
        let mut feed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        feed.cleared = feed.latest;
        feed.samples.clear();
        feed.dropped = 0;
    }

    pub(crate) fn drain(&self, history: &mut nara_editor_core::ProfilerHistory) -> bool {
        let (samples, dropped) = {
            let mut feed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if feed.samples.is_empty() {
                return false;
            }
            (std::mem::take(&mut feed.samples), feed.dropped)
        };
        for mut sample in samples {
            sample.dropped = sample.dropped.saturating_add(dropped);
            history.push(sample.into());
        }
        true
    }
}

#[derive(Default)]
struct Output {
    logs: Mutex<Logs>,
    wake_pending: AtomicBool,
}

pub struct Job {
    messages: Receiver<Message>,
    output: Arc<Output>,
    controls: Sender<PlayControl>,
    cancel: Arc<AtomicBool>,
    thread: Arc<std::sync::OnceLock<Thread>>,
}

impl Job {
    pub(super) fn refresh(
        scheduler: &super::Submitter,
        project: PathBuf,
        trust: ProjectTrust,
        wake: Option<WakeCallback>,
    ) -> io::Result<Self> {
        Self::spawn(scheduler, "Schema", wake, move |cancel, _, messages| {
            if let Some(schema) = discover_schema(&project, trust, cancel, messages)? {
                messages.send(Message::Schema(schema));
            }
            Ok(())
        })
    }

    pub(super) fn play(
        scheduler: &super::Submitter,
        project: PathBuf,
        document: SceneDocument,
        prefabs: BTreeMap<AssetId, SceneDocument>,
        mut schemas: ComponentSchemaCatalog,
        trust: ProjectTrust,
        (wake, perf): (Option<WakeCallback>, PlayFeed),
    ) -> io::Result<Self> {
        Self::spawn(
            scheduler,
            "Play",
            wake,
            move |cancel, controls, messages| {
                let document = if read_project_manifest(&project)?.editor.play
                    == EditorPlayMode::Snapshot
                {
                    match flatten_snapshot(&document, &prefabs, &schemas)? {
                        Some(snapshot) => snapshot,
                        None => {
                            let Some(project_schemas) =
                                discover_schema(&project, trust, cancel, messages)?
                            else {
                                return Ok(());
                            };
                            let registry = EditorRegistry::new(
                                builtin_component_schemas()?,
                                project_schemas.clone(),
                            )?;
                            schemas = registry.catalog().clone();
                            let snapshot = flatten_snapshot(&document, &prefabs, &schemas)?
                            .ok_or_else(|| anyhow::anyhow!("The captured prefab instances contain components the project Schema cannot decode"))?;
                            messages.send(Message::Schema(project_schemas));
                            snapshot
                        }
                    }
                } else {
                    document
                };
                let play = match PlayModeSession::start(
                    &project,
                    &document,
                    schemas.components(),
                    trust,
                    || cancel.load(Ordering::Relaxed),
                    |event| build_message(messages, event),
                ) {
                    Err(PlayError::Cancelled) => return Ok(()),
                    result => result?,
                };
                Self::supervise(play, cancel, controls, messages, &perf)
            },
        )
    }

    fn supervise(
        mut play: PlayModeSession,
        cancel: &AtomicBool,
        controls: Receiver<PlayControl>,
        messages: &MessageSink,
        perf: &PlayFeed,
    ) -> anyhow::Result<()> {
        let mode = play.mode();
        let (tx, rx) = mpsc::channel();
        let mut requests = Requests::default();
        messages.send(Message::Started(tx));
        let session = play.local_session_id();
        let receive = |frame| {
            if perf.receive(session, &frame) {
                messages.notify();
            }
        };
        let mut previous = None;
        let result = loop {
            if cancel.load(Ordering::Relaxed) {
                break Ok(());
            }

            let delivered = deliver_controls(&controls, messages, |control| play.control(control));
            let state =
                match play.poll_with_channel_frames(|line| process_line(messages, line), receive) {
                    Ok(state) => state,
                    Err(error) => break Err(error.into()),
                };
            requests.poll(&mut play, &rx, messages);
            let now = (state, play.pending_control(), play.completed_steps());
            if delivered || previous != Some(now) {
                messages.send(Message::Play {
                    mode,
                    state,
                    pending: now.1,
                    steps: now.2,
                });
                previous = Some(now);
            }
            if let PlayState::Exited(status) = state {
                break if status.success() {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("Game exited with {status}"))
                };
            }
            thread::park_timeout(Duration::from_millis(16));
        };
        drop(requests);
        // Close the request channel before the potentially blocking process stop.
        for request in rx.try_iter() {
            if let PlayRequest::Ipc(request) = request {
                request.inactive();
            }
        }
        drop(rx);
        if !matches!(play.state(), PlayState::Exited(_)) {
            play.stop_with_channel_frames(|line| process_line(messages, line), receive)?;
        }
        if let Some(review) = play.take_post_play_review() {
            messages.send(Message::Review(Box::new(review)));
        }
        result
    }

    fn spawn(
        scheduler: &super::Submitter,
        label: &str,
        wake: Option<WakeCallback>,
        work: impl FnOnce(&AtomicBool, Receiver<PlayControl>, &MessageSink) -> anyhow::Result<()>
        + Send
        + 'static,
    ) -> io::Result<Self> {
        let (messages, output) = mpsc::channel();
        let (controls, input) = mpsc::channel();
        let shared = Arc::new(Output::default());
        let sink = MessageSink {
            tx: messages,
            wake,
            output: shared.clone(),
        };
        let thread = Arc::new(std::sync::OnceLock::new());
        let worker = thread.clone();
        let task = scheduler.submit(
            nara_editor_core::JobLane::ExclusiveProcess,
            None,
            label,
            move |context| {
                let _ = worker.set(thread::current());
                let result =
                    work(&context.cancellation, input, &sink).map_err(|error| format!("{error:#}"));
                sink.send(Message::Finished(result));
                super::Background::Process
            },
        );
        Ok(Self {
            messages: output,
            output: shared,
            controls,
            cancel: task.cancellation,
            thread,
        })
    }

    pub fn drain(&self) -> (Vec<Message>, Logs) {
        // Rearm before reading either lane so a racing producer cannot lose a wake.
        self.output.wake_pending.store(false, Ordering::Release);
        let mut status = Vec::new();
        loop {
            match self.messages.try_recv() {
                Ok(message @ Message::Finished(_)) => {
                    status.push(message);
                    break;
                }
                Ok(message) => status.push(message),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    let result = if self.cancel.load(Ordering::Acquire) {
                        Ok(())
                    } else {
                        Err("The project worker exited unexpectedly".into())
                    };
                    status.push(Message::Finished(result));
                    break;
                }
            }
        }
        let logs = std::mem::take(
            &mut *self
                .output
                .logs
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        (status, logs)
    }
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(worker) = self.thread.get() {
            worker.unpark();
        }
    }

    pub fn control(&self, control: PlayControl) -> io::Result<()> {
        self.controls.send(control).map_err(|_| {
            io::Error::new(io::ErrorKind::BrokenPipe, "the Play worker has stopped")
        })?;
        if let Some(worker) = self.thread.get() {
            worker.unpark();
        }
        Ok(())
    }
}

struct MessageSink {
    output: Arc<Output>,
    tx: Sender<Message>,
    wake: Option<WakeCallback>,
}

impl MessageSink {
    fn send(&self, message: Message) {
        if self.tx.send(message).is_ok() {
            self.notify();
        }
    }
    fn log(&self, line: Diagnostic) {
        self.output
            .logs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line);
        self.notify();
    }
    fn notify(&self) {
        if !self.output.wake_pending.swap(true, Ordering::AcqRel)
            && let Some(wake) = &self.wake
        {
            wake();
        }
    }
}

fn discover_schema(
    project: &std::path::Path,
    trust: ProjectTrust,
    cancel: &AtomicBool,
    messages: &MessageSink,
) -> anyhow::Result<Option<ComponentSchemaCatalog>> {
    let package = CargoPackage::read(project)?;
    let features = package
        .required_features(SCHEMA_BINARY)
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let request = BuildRequest {
        features: &features,
        ..BuildRequest::new(project, package.name(), SCHEMA_BINARY)
    };
    match refresh_schema_interruptible(
        &request,
        trust,
        || cancel.load(Ordering::Relaxed),
        |event| build_message(messages, event),
    ) {
        Err(SchemaCacheError::Interrupted | SchemaCacheError::Build(BuildError::Interrupted)) => {
            Ok(None)
        }
        result => Ok(Some(result?)),
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.stop();
    }
}

fn deliver_controls(
    controls: &Receiver<PlayControl>,
    messages: &MessageSink,
    mut deliver: impl FnMut(PlayControl) -> Result<(), PlayError>,
) -> bool {
    let mut delivered = false;
    for control in controls.try_iter() {
        let result = deliver(control).map_err(|error| error.to_string());
        delivered |= result.is_ok();
        messages.send(Message::PlayControlResult { control, result });
    }
    delivered
}

fn build_message(messages: &MessageSink, event: BuildEvent) {
    match event {
        BuildEvent::Output(line) => process_line(messages, line),
        BuildEvent::Diagnostic { diagnostic, .. } => {
            messages.log(diagnostic.diagnostic());
        }
    }
}

fn process_line(messages: &MessageSink, line: OutputLine) {
    let severity = match line.stream {
        OutputStream::Stdout => DiagnosticSeverity::Info,
        OutputStream::Stderr => DiagnosticSeverity::Warning,
    };
    messages.log(Diagnostic {
        severity,
        message: line.text,
        code: None,
        location: None,
    });
}

#[derive(Default)]
struct RetirementHandles {
    pending: Vec<thread::JoinHandle<()>>,
    joining: usize,
}

struct JoiningBatch<'a> {
    handles: &'a Mutex<RetirementHandles>,
    remaining: std::vec::IntoIter<thread::JoinHandle<()>>,
    count: usize,
}

impl Drop for JoiningBatch<'_> {
    fn drop(&mut self) {
        let mut handles = self.handles.lock().unwrap_or_else(PoisonError::into_inner);
        handles.joining -= self.count;
        handles.pending.extend(self.remaining.by_ref());
    }
}

/// Shared by every workspace opened by one editor host.
#[derive(Clone, Default)]
pub(crate) struct RetirementTracker {
    handles: Arc<Mutex<RetirementHandles>>,
    draining: Arc<Mutex<Vec<(PathBuf, nara_core::fs::PublishGate)>>>,
}

impl RetirementTracker {
    pub(super) fn retire_project(
        &self,
        root: PathBuf,
        gate: nara_core::fs::PublishGate,
        finish: impl FnOnce() + Send + 'static,
    ) {
        let draining = self.draining.clone();
        draining
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((root.clone(), gate.clone()));
        self.reap(move || {
            gate.synchronize();
            let mut pending = draining.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(index) = pending.iter().position(|(path, _)| path == &root) {
                pending.swap_remove(index);
            }
            drop(pending);
            finish();
        });
    }

    pub(super) fn before_open(&self, root: &std::path::Path) -> io::Result<()> {
        let root = nara_core::fs::CanonicalPath::resolve_existing(root)?;
        let pending = self
            .draining
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for (path, gate) in pending {
            if nara_core::vfs::same_path(&root, &path) {
                gate.synchronize();
            }
        }
        Ok(())
    }

    pub(crate) fn reap(&self, finish: impl FnOnce() + Send + 'static) {
        // Transfer the closure only after thread creation succeeds. If the OS refuses a new
        // thread, finish synchronously so a supervised process is never orphaned.
        let (tx, rx) = mpsc::sync_channel::<Box<dyn FnOnce() + Send + 'static>>(1);
        match thread::Builder::new()
            .name("nara-editor-retire".into())
            .spawn(move || {
                if let Ok(finish) = rx.recv() {
                    finish();
                }
            }) {
            Ok(handle) => {
                // Register before the callback can run or poll the exit barrier.
                self.handles
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pending
                    .push(handle);
                if let Err(mpsc::SendError(finish)) = tx.send(Box::new(finish)) {
                    finish();
                }
            }
            Err(error) => {
                eprintln!("Could not start editor retirement thread: {error}");
                finish();
            }
        }
    }

    pub(crate) fn reap_finished(&self) -> bool {
        let finished = {
            let mut handles = self.handles.lock().unwrap_or_else(PoisonError::into_inner);
            let finished: Vec<_> = handles
                .pending
                .extract_if(.., |h| h.is_finished())
                .collect();
            if finished.is_empty() {
                return handles.pending.is_empty() && handles.joining == 0;
            }
            handles.joining += finished.len();
            finished
        };
        // Joining and dropping a panic payload can run arbitrary, even reentrant, cleanup.
        let mut batch = JoiningBatch {
            handles: &self.handles,
            count: finished.len(),
            remaining: finished.into_iter(),
        };
        for handle in batch.remaining.by_ref() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(handle.join())));
        }
        drop(batch);
        let handles = self.handles.lock().unwrap_or_else(PoisonError::into_inner);
        handles.pending.is_empty() && handles.joining == 0
    }

    pub(crate) fn wait(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while !self.reap_finished() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
        true
    }
}

#[test]
fn exit_waits_for_previous_and_current_workspace_retirements() {
    let app = RetirementTracker::default();
    let (release, gate) = mpsc::channel();
    let (tx, rx) = mpsc::channel();
    app.clone().reap(move || gate.recv().unwrap());
    app.reap(move || tx.send(()).unwrap());
    rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(!app.wait(Duration::ZERO));
    release.send(()).unwrap();
    assert!(app.wait(Duration::from_secs(2)));
}

#[cfg(test)]
mod tests {
    use super::*;

    struct PanicCleanup(Option<Box<dyn FnOnce() + Send>>);

    impl Drop for PanicCleanup {
        fn drop(&mut self) {
            self.0.take().unwrap()();
        }
    }

    #[test]
    fn panicking_payload_drop_does_not_strand_the_retirement_batch() {
        let tracker = RetirementTracker::default();
        let (tx, rx) = mpsc::channel();
        for i in 0..2 {
            let tx = tx.clone();
            tracker.reap(move || {
                std::panic::panic_any(PanicCleanup(Some(Box::new(move || {
                    tx.send(i).unwrap();
                    assert_ne!(i, 0, "secondary panic during payload cleanup");
                }))));
            });
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !tracker
            .handles
            .lock()
            .unwrap()
            .pending
            .iter()
            .all(thread::JoinHandle::is_finished)
        {
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        assert!(tracker.reap_finished());
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [0, 1]);
        assert!(tracker.wait(Duration::ZERO));
    }

    #[test]
    fn retirement_panic_cleanup_can_reenter_and_register_another_job() {
        let tracker = RetirementTracker::default();
        let nested = tracker.clone();
        let (release, gate) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        tracker.reap(move || {
            std::panic::panic_any(PanicCleanup(Some(Box::new(move || {
                assert!(nested.handles.try_lock().is_ok());
                assert!(!nested.reap_finished());
                nested.reap(move || gate.recv().unwrap());
                tx.send(()).unwrap();
            }))));
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            assert!(!tracker.reap_finished());
            if rx.try_recv().is_ok() {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        assert!(!tracker.wait(Duration::ZERO));
        release.send(()).unwrap();
        assert!(tracker.wait(Duration::from_secs(5)));
    }

    #[test]
    fn concurrent_retirement_registration_during_join_keeps_exit_barrier_closed() {
        let tracker = RetirementTracker::default();
        let timeout = Duration::from_secs(5);
        let (entered, cleanup) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        tracker.reap(move || {
            std::panic::panic_any(PanicCleanup(Some(Box::new(move || {
                entered.send(()).unwrap();
                gate.recv_timeout(timeout).unwrap();
            }))));
        });
        let other = tracker.clone();
        let waiter = thread::spawn(move || other.wait(timeout));
        cleanup.recv_timeout(timeout).unwrap();
        assert!(!tracker.reap_finished());
        let (finish, job) = mpsc::channel();
        tracker.reap(move || job.recv_timeout(timeout).unwrap());
        release.send(()).unwrap();
        assert!(!tracker.reap_finished());
        finish.send(()).unwrap();
        assert!(waiter.join().unwrap());
        assert!(tracker.reap_finished());
    }

    fn step_sample(session_epoch: u64, sequence: u64) -> nara_editor_core::play::PerfSummaryV2 {
        use nara_telemetry::*;
        let capture = PerfCapture {
            frames: vec![FrameSample {
                key: FrameKey {
                    session_epoch,
                    sequence,
                    source: FrameSource::Runtime(1),
                },
                ..Default::default()
            }],
            ..Default::default()
        };
        nara_editor_core::play::PerfSummaryV2::sample(&capture, true, 0).unwrap()
    }

    #[test]
    fn rapid_play_steps_survive_finished_before_console_sync() {
        use crate::workspace::{JobKind, JobOrigin, ProjectJob, fixture};
        let (root, mut ws) = fixture();
        let perf = ws.play_perf.clone();
        let worker = Job::spawn(
            &ws.scheduler.submitter(),
            "Play",
            None,
            move |_, _, sink| {
                for n in 1..=3 {
                    perf.0.lock().unwrap().push(step_sample(4, n));
                    sink.notify();
                }
                Ok(())
            },
        )
        .unwrap();
        ws.job = Some(ProjectJob {
            origin: std::rc::Rc::new(JobOrigin {
                kind: JobKind::Play,
                directory: root.path().to_owned(),
            }),
            worker,
        });
        ws.scheduler
            .wait_for_lane(nara_editor_core::JobLane::ExclusiveProcess);
        ws.poll_background(false);
        assert!(ws.job.is_none());
        let mut history = Default::default();
        assert!(ws.play_perf.drain(&mut history));
        assert_eq!(
            history
                .capture()
                .frames
                .iter()
                .map(|f| f.key.sequence)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert!(!ws.play_perf.drain(&mut history));
    }

    #[test]
    fn clear_watermark_rejects_queued_and_late_steps_but_accepts_new_sessions() {
        let (_root, ws) = crate::workspace::fixture();
        let push = |epoch, n| ws.play_perf.0.lock().unwrap().push(step_sample(epoch, n));
        for n in 1..=242 {
            push(1, n);
        }
        let mut history = Default::default();
        assert!(ws.play_perf.drain(&mut history));
        assert_eq!(history.len(), PERF_CAPACITY);
        assert_eq!(history.latest().unwrap().runtime_window.unwrap().dropped, 2);
        push(1, 243);
        ws.play_perf.clear();
        history.clear();
        push(1, 242);
        push(1, 243);
        assert!(!ws.play_perf.drain(&mut history));
        assert!(history.is_empty());
        push(1, 244);
        assert!(ws.play_perf.drain(&mut history));
        assert_eq!(history.latest().unwrap().evidence.key.sequence, 244);
        push(2, 1);
        assert!(ws.play_perf.drain(&mut history));
        assert_eq!(history.latest().unwrap().evidence.key.session_epoch, 2);
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn control_delivery_reports_rejections_even_without_play_progress() {
        let (input, controls) = mpsc::channel();
        let (tx, output) = mpsc::channel();
        let sink = MessageSink {
            tx,
            wake: None,
            output: Arc::default(),
        };
        input.send(PlayControl::Step).unwrap();
        let delivered = deliver_controls(&controls, &sink, |control| {
            Err(PlayError::ControlUnavailable(control, PlayState::Running))
        });
        assert!(!delivered);
        assert!(matches!(
            output.try_recv().unwrap(),
            Message::PlayControlResult {
                control: PlayControl::Step,
                result: Err(_),
            }
        ));

        input.send(PlayControl::Pause).unwrap();
        assert!(deliver_controls(&controls, &sink, |_| Ok(())));
        assert!(matches!(
            output.try_recv().unwrap(),
            Message::PlayControlResult {
                control: PlayControl::Pause,
                result: Ok(()),
            }
        ));
    }

    #[test]
    fn log_flood_bounds_both_budgets_and_keeps_status_ahead_of_logs() {
        use std::sync::atomic::AtomicUsize;
        for (size, kept) in [(1, MAX_LINES), (1024, MAX_BYTES / 1024), (MAX_BYTES + 1, 0)] {
            let wakes = Arc::new(AtomicUsize::new(0));
            let count = wakes.clone();
            let lines = if kept == 0 { 3 } else { 10000 };
            let scheduler = super::super::Scheduler::new().unwrap();
            let job = Job::spawn(
                &scheduler.submitter(),
                "test",
                Some(Arc::new(move || {
                    count.fetch_add(1, Ordering::Relaxed);
                })),
                move |_, _, sink| {
                    for _ in 0..lines {
                        process_line(
                            sink,
                            OutputLine {
                                stream: OutputStream::Stdout,
                                text: "x".repeat(size),
                            },
                        );
                    }
                    sink.send(Message::PlayControlResult {
                        control: PlayControl::Pause,
                        result: Ok(()),
                    });
                    Ok(())
                },
            )
            .unwrap();
            scheduler.wait_for_lane(nara_editor_core::JobLane::ExclusiveProcess);
            let (status, logs) = job.drain();
            assert!(matches!(
                &status[..],
                [Message::PlayControlResult { .. }, Message::Finished(Ok(()))]
            ));
            assert_eq!(wakes.load(Ordering::Relaxed), 1);
            assert_eq!(logs.lines.len(), kept);
            assert!(logs.bytes <= MAX_BYTES);
            assert_eq!(logs.omitted, lines - kept);
        }
    }
    #[test]
    fn stop_and_drop_unpark_active_worker_and_drain_rearms_wakes() {
        for stop in [true, false] {
            let (tx, rx) = mpsc::channel();
            let scheduler = super::super::Scheduler::new().unwrap();
            let job = Job::spawn(
                &scheduler.submitter(),
                "test",
                Some(Arc::new(move || tx.send(()).unwrap())),
                |cancel, controls, sink| {
                    process_line(
                        sink,
                        OutputLine {
                            stream: OutputStream::Stdout,
                            text: "started".into(),
                        },
                    );
                    let control = controls.recv_timeout(Duration::from_secs(2))?;
                    sink.send(Message::PlayControlResult {
                        control,
                        result: Ok(()),
                    });
                    while !cancel.load(Ordering::Relaxed) {
                        thread::park();
                    }
                    Ok(())
                },
            )
            .unwrap();
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(job.drain().1.lines.len(), 1);
            job.control(PlayControl::Step).unwrap();
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(job.drain().0.len(), 1);
            if stop {
                job.stop();
            }
            drop(job);
            scheduler.wait_for_lane(nara_editor_core::JobLane::ExclusiveProcess);
        }
    }

    #[test]
    fn active_play_process_is_reaped_on_stop_and_drop() {
        const CHILD: &str = "nara-play-worker-test-child";
        if std::path::Path::new(CHILD).is_file() {
            // The parent must stop this supervised game before its watchdog fires.
            thread::park_timeout(Duration::from_secs(20));
            panic!("supervisor failed to stop the game");
        }
        for explicit_stop in [true, false] {
            let root = tempfile::tempdir().unwrap();
            std::fs::write(root.path().join(CHILD), []).unwrap();
            let project = root.path().to_owned();
            let (tx, rx) = mpsc::channel();
            let mut scheduler = super::super::Scheduler::new().unwrap();
            let job = Job::spawn(
                &scheduler.submitter(),
                "test",
                None,
                move |cancel, controls, sink| {
                    let play = PlayModeSession::launch_external(
                    &project,
                    &std::env::current_exe()?,
                    &[
                        "--exact".into(),
                        "workspace::jobs::tests::active_play_process_is_reaped_on_stop_and_drop"
                            .into(),
                    ],
                    ProjectTrust::Trusted,
                )?;
                    let result = Job::supervise(play, cancel, controls, sink, &Default::default());
                    tx.send(result.is_ok()).unwrap();
                    result
                },
            )
            .unwrap();
            let timeout = Duration::from_secs(5);
            assert!(matches!(
                job.messages.recv_timeout(timeout),
                Ok(Message::Started(_))
            ));
            assert!(matches!(
                job.messages.recv_timeout(timeout),
                Ok(Message::Play {
                    state: PlayState::Running,
                    ..
                })
            ));
            let start = std::time::Instant::now();
            if explicit_stop {
                job.stop();
            }
            drop(job);
            assert!(start.elapsed() < timeout);
            let tracker = RetirementTracker::default();
            tracker.reap(scheduler.retire());
            assert!(tracker.wait(timeout));
            assert!(rx.try_recv().unwrap());
        }
    }

    #[test]
    fn poisoned_retirement_tracker_completes_shutdown_without_aborting() {
        let tracker = RetirementTracker::default();
        let handles = tracker.handles.clone();
        let draining = tracker.draining.clone();
        let _ = thread::spawn(move || {
            let _guard = handles.lock().unwrap();
            panic!("poison handles mutex");
        })
        .join();
        let _ = thread::spawn(move || {
            let _guard = draining.lock().unwrap();
            panic!("poison draining mutex");
        })
        .join();
        assert!(tracker.handles.is_poisoned());
        assert!(tracker.draining.is_poisoned());

        let dir = tempfile::tempdir().unwrap();
        let gate = nara_core::fs::PublishGate::default();
        gate.revoke();
        let (tx, rx) = mpsc::channel();
        tracker.retire_project(dir.path().to_path_buf(), gate, move || {
            tx.send(()).unwrap();
        });
        tracker.before_open(dir.path()).unwrap();
        assert!(tracker.wait(Duration::from_secs(2)));
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }
}
