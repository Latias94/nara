use super::{
    Frame, MAX_FRAME_BYTES, MAX_RESULTS, ProjectToolSession, ProjectToolsError as Error,
    RequestFence, Result, ToolReply, ToolRequest,
};
use crate::workflow::{Completion, retire_group};
use nara_cook::process::SupervisedProcess;
use nara_core::{ProjectWorkspaceLayout, fs::SafeDir};
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Write},
    sync::mpsc::{self, SyncSender},
    thread,
    time::{Duration, Instant},
};

const POLL: Duration = Duration::from_millis(5);
const MAX_STDERR: usize = 16 * 1024;
const MAX_CANCELLED: usize = 8;

pub(super) struct PreparedRequest {
    fence: RequestFence,
    request: ToolRequest,
    bytes: Vec<u8>,
}

pub(super) struct Worker {
    input: Option<SyncSender<Vec<u8>>>,
    process: Option<SupervisedProcess>,
    retirement: Retirement,
    writer: Option<Completion<()>>,
    fence: RequestFence,
    timeout: Duration,
    partial: Vec<u8>,
    cancelled: VecDeque<RequestFence>,
    stderr: Vec<u8>,
    pub(super) pending: Option<(ToolRequest, Instant)>,
}

impl Worker {
    pub(super) fn spawn(session: &ProjectToolSession) -> Result<Self> {
        Self::spawn_with_retirement(session, retire_group)
    }

    fn spawn_with_retirement(
        session: &ProjectToolSession,
        retire: impl FnOnce(&mut SupervisedProcess) -> std::process::ExitStatus + Send + 'static,
    ) -> Result<Self> {
        let root = SafeDir::open_root(&session.project)?;
        let lease = root
            .ensure_nested_dir(ProjectWorkspaceLayout::LOCKS_COMPONENTS)?
            .lock_file(ProjectWorkspaceLayout::TOOLS_LOCK_FILE)?;
        lease.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => Error::Busy,
            std::fs::TryLockError::Error(error) => Error::Io(error),
        })?;
        let executable = session.project.join(&session.executable).canonicalize()?;
        // Allow a query and cancellation per tracked fence plus the active query.
        let (input, frames) = mpsc::sync_channel::<Vec<u8>>(2 * MAX_CANCELLED + 1);
        // Reserve the reaper before creating any native resource.
        let retirement = Retirement::start(lease, retire)?;
        let (connect, pipe) = mpsc::sync_channel::<io::PipeWriter>(1);
        let writer = Completion::spawn("nara-tools-stdin", move || {
            let Ok(mut pipe) = pipe.recv() else { return };
            for frame in frames {
                if pipe.write_all(&frame).is_err() {
                    break;
                }
            }
        })?;
        let process = SupervisedProcess::spawn_with_stdin(
            &session.project,
            &executable,
            &session.arguments,
            &[],
            |pipe| {
                connect
                    .send(pipe)
                    .map_err(|_| io::ErrorKind::BrokenPipe.into())
            },
        )?;
        Ok(Self {
            process: Some(process),
            input: Some(input),
            retirement,
            writer: Some(writer),
            timeout: session.timeout,
            fence: RequestFence {
                session: session.session,
                generation: session.generation,
                request_id: 0,
            },
            partial: vec![],
            cancelled: VecDeque::new(),
            stderr: vec![],
            pending: None,
        })
    }

    pub(super) fn prepare(&self, request: ToolRequest) -> Result<PreparedRequest> {
        let fence = RequestFence {
            request_id: self.fence.request_id + 1,
            ..self.fence
        };
        let mut bytes = serde_json::to_vec(&Frame {
            fence,
            body: &request,
        })?;
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(Error::Budget);
        }
        bytes.push(b'\n');
        Ok(PreparedRequest {
            fence,
            request,
            bytes,
        })
    }

    fn enqueue(&mut self, prepared: PreparedRequest) -> Result<ToolRequest> {
        self.input
            .as_ref()
            .ok_or(Error::Dead)?
            .try_send(prepared.bytes)
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => Error::Budget,
                mpsc::TrySendError::Disconnected(_) => self.exited(),
            })?;
        self.fence = prepared.fence;
        Ok(prepared.request)
    }

    pub(super) fn notify(&mut self, request: ToolRequest) -> Result<()> {
        let prepared = self.prepare(request)?;
        self.enqueue(prepared)?;
        Ok(())
    }

    pub(super) fn cancel(&mut self, original: RequestFence) -> Result<()> {
        self.notify(ToolRequest::Cancel { original })?;
        self.pending = None;
        if self.cancelled.len() == MAX_CANCELLED {
            self.cancelled.pop_front();
        }
        self.cancelled.push_back(original);
        Ok(())
    }

    pub(super) fn begin(&mut self, prepared: PreparedRequest) -> Result<RequestFence> {
        let request = self.enqueue(prepared)?;
        self.pending = Some((request, Instant::now()));
        Ok(self.fence)
    }

    pub(super) fn check(&self, fence: RequestFence) -> Result<()> {
        if self.pending.is_some() && self.fence == fence {
            Ok(())
        } else {
            Err(Error::Fenced)
        }
    }

    pub(super) fn exchange(&mut self, request: ToolRequest) -> Result<ToolReply> {
        let prepared = self.prepare(request)?;
        self.begin(prepared)?;
        self.receive()
    }

    fn exited(&self) -> Error {
        Error::Exited {
            stderr: String::from_utf8_lossy(&self.stderr).into_owned(),
        }
    }

    pub(super) fn receive(&mut self) -> Result<ToolReply> {
        let (request, start) = self.pending.take().ok_or(Error::Fenced)?;
        // Each cancelled fence admits one bounded frame. Other stale or duplicate
        // replies share one extra frame, including its JSON-lines delimiter.
        let mut stale_bytes = MAX_FRAME_BYTES + 1;
        while start.elapsed() < self.timeout {
            let mut reply = None;
            let exit = self
                .process
                .as_mut()
                .ok_or(Error::Dead)?
                .poll_raw(
                    |chunk| {
                        for part in chunk.split_inclusive(|&b| b == b'\n') {
                            let payload = part.strip_suffix(b"\n").unwrap_or(part);
                            if self.partial.len() + payload.len() > MAX_FRAME_BYTES {
                                return Err(io::ErrorKind::FileTooLarge.into());
                            }
                            self.partial.extend_from_slice(payload);
                            if !part.ends_with(b"\n") {
                                continue;
                            }
                            let frame: Frame<ToolReply> =
                                serde_json::from_slice(&self.partial).map_err(io::Error::other)?;
                            let wire_bytes = self.partial.len() + 1;
                            self.partial.clear();
                            if frame.fence == self.fence && reply.is_none() {
                                reply = Some(frame.body);
                            } else if let Some(index) =
                                self.cancelled.iter().position(|&id| id == frame.fence)
                            {
                                self.cancelled.remove(index);
                            } else {
                                stale_bytes = stale_bytes
                                    .checked_sub(wire_bytes)
                                    .ok_or(io::ErrorKind::FileTooLarge)?;
                            }
                        }
                        Ok(())
                    },
                    |chunk| {
                        let keep = chunk.len().min(MAX_STDERR - self.stderr.len());
                        self.stderr.extend_from_slice(&chunk[..keep]);
                        Ok(())
                    },
                )
                .map_err(|error| match error.kind() {
                    io::ErrorKind::FileTooLarge => Error::Budget,
                    _ => Error::Io(error),
                })?;
            if exit.is_some() || self.process.as_mut().ok_or(Error::Dead)?.leader_exited()? {
                return Err(self.exited());
            }
            if let Some(reply) = reply {
                validate_reply(&request, &reply)?;
                return Ok(reply);
            }
            thread::sleep(POLL);
        }
        Err(Error::TimedOut)
    }

    pub(super) fn shutdown(&mut self) -> Result<()> {
        let start = Instant::now();
        while start.elapsed() < self.timeout.min(Duration::from_secs(1)) {
            if let Some(status) = self
                .process
                .as_mut()
                .ok_or(Error::Dead)?
                .poll_raw(|_| Ok(()), |_| Ok(()))?
            {
                return if status.success() {
                    Ok(())
                } else {
                    Err(self.exited())
                };
            }
            thread::sleep(POLL);
        }
        Err(Error::TimedOut)
    }
}

struct Retirement {
    send: SyncSender<(SupervisedProcess, Completion<()>)>,
    done: Completion<()>,
}

impl Retirement {
    fn start(
        lease: File,
        retire: impl FnOnce(&mut SupervisedProcess) -> std::process::ExitStatus + Send + 'static,
    ) -> io::Result<Self> {
        let (send, receive) = mpsc::sync_channel::<(SupervisedProcess, Completion<()>)>(1);
        let done = Completion::spawn("nara-tools-retire", move || {
            let _lease = lease;
            if let Ok((mut process, writer)) = receive.recv() {
                retire(&mut process);
                drop(process);
                let _ = writer.wait_until(Instant::now() + Duration::from_millis(250));
            }
        })?;
        Ok(Self { send, done })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        drop(self.input.take());
        if let Some(unit) = self.process.take().zip(self.writer.take()) {
            let _ = self.retirement.send.send(unit);
            let _ = self
                .retirement
                .done
                .wait_until(Instant::now() + Duration::from_millis(750));
        }
    }
}

fn validate_reply(request: &ToolRequest, reply: &ToolReply) -> Result<()> {
    match (request, reply) {
        (ToolRequest::Hello { .. }, ToolReply::Hello { .. })
        | (ToolRequest::Describe, ToolReply::Describe { .. })
        | (ToolRequest::Query { .. }, ToolReply::Query { .. }) => Ok(()),
        (ToolRequest::Validate { .. }, ToolReply::Validate { diagnostics }) => {
            if diagnostics.len() > MAX_RESULTS {
                return Err(Error::Budget);
            }
            Ok(())
        }
        (
            ToolRequest::Plan { scope },
            ToolReply::Plan {
                scope: returned,
                edits,
            },
        ) => {
            if edits.len() > MAX_RESULTS {
                return Err(Error::Budget);
            }
            if scope != returned
                || scope.document_stamp.trim().is_empty()
                || edits.iter().any(|edit| {
                    !scope.targets.contains(&edit.target)
                        || !scope.permissions.contains(&edit.permission)
                })
            {
                return Err(Error::InvalidReply);
            }
            Ok(())
        }
        (
            ToolRequest::Status { original },
            ToolReply::Status {
                original: returned, ..
            },
        ) if original == returned => Ok(()),
        _ => Err(Error::InvalidReply),
    }
}

#[test]
fn project_lease_outlives_worker_drop_timeout() {
    // The test binary doubles as a worker that ignores stdin closure.
    if std::path::Path::new("hold-project-worker").exists() {
        let live = File::create("worker.lock").unwrap();
        live.lock().unwrap();
        File::create("worker-ready").unwrap();
        thread::park_timeout(Duration::from_secs(30));
        return;
    }
    let root = tempfile::tempdir().unwrap();
    File::create(root.path().join("hold-project-worker")).unwrap();
    let session = ProjectToolSession::new(
        root.path(),
        "test",
        &std::env::current_exe().unwrap(),
        &[
            "--exact".into(),
            "workflow::project_tools::transport::project_lease_outlives_worker_drop_timeout".into(),
        ],
        Duration::from_secs(1),
    );
    let (release, wait) = mpsc::channel();
    let (ended, done) = mpsc::channel();
    let worker = Worker::spawn_with_retirement(&session, move |process| {
        wait.recv().unwrap();
        let exit = retire_group(process);
        ended.send(()).unwrap();
        exit
    })
    .unwrap();
    let ready = Instant::now() + Duration::from_secs(5);
    while !root.path().join("worker-ready").exists() {
        assert!(Instant::now() < ready);
        thread::sleep(POLL);
    }
    drop(worker);
    let live = File::open(root.path().join("worker.lock")).unwrap();
    assert!(matches!(
        live.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    let mut second = ProjectToolSession::new(
        root.path(),
        "test",
        std::path::Path::new("missing"),
        &[],
        Duration::from_secs(1),
    );
    assert!(matches!(
        second.start(super::ProjectTrust::Trusted),
        Err(Error::Busy)
    ));
    release.send(()).unwrap();
    done.recv_timeout(Duration::from_secs(5)).unwrap();
    live.try_lock().unwrap();
    let end = Instant::now() + Duration::from_secs(2);
    loop {
        match second.start(super::ProjectTrust::Trusted) {
            Err(Error::Busy) if Instant::now() < end => thread::yield_now(),
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => break,
            other => panic!("unexpected lock result: {other:?}"),
        }
    }
}
