use super::{
    Frame, MAX_FRAME_BYTES, MAX_RESULTS, ProjectToolSession, ProjectToolsError as Error,
    RequestFence, Result, ToolReply, ToolRequest,
};
use nara_cook::process::SupervisedProcess;
use nara_core::fs::SafeDir;
use std::{
    fs::File,
    io::{self, Write},
    sync::mpsc::{self, SyncSender},
    thread,
    time::{Duration, Instant},
};

const POLL: Duration = Duration::from_millis(5);
const MAX_STDERR: usize = 16 * 1024;

pub(super) struct Worker {
    process: SupervisedProcess,
    input: SyncSender<Vec<u8>>,
    _lease: File,
    fence: RequestFence,
    timeout: Duration,
    partial: Vec<u8>,
    stderr: Vec<u8>,
    pub(super) pending: Option<(ToolRequest, Instant)>,
}

impl Worker {
    pub(super) fn spawn(session: &ProjectToolSession) -> Result<Self> {
        let root = SafeDir::open_root(&session.project)?;
        let lease = root.ensure_dir(".nara")?.lock_file("tools.lock")?;
        lease.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => Error::Busy,
            std::fs::TryLockError::Error(error) => Error::Io(error),
        })?;
        let executable = session.project.join(&session.executable).canonicalize()?;
        let (input, frames) = mpsc::sync_channel::<Vec<u8>>(4);
        let process = SupervisedProcess::spawn_with_stdin(
            &session.project,
            &executable,
            &session.arguments,
            &[],
            |mut pipe| {
                // Never block the supervisor on a full stdin pipe. Closing the sender
                // and reaping the group release both possible writer waits.
                thread::Builder::new()
                    .name("nara-tools-stdin".into())
                    .spawn(move || {
                        for frame in frames {
                            if pipe.write_all(&frame).is_err() {
                                break;
                            }
                        }
                    })?;
                Ok(())
            },
        )?;
        Ok(Self {
            process,
            input,
            _lease: lease,
            timeout: session.timeout,
            fence: RequestFence {
                session: session.session,
                generation: session.generation,
                request_id: 0,
            },
            partial: vec![],
            stderr: vec![],
            pending: None,
        })
    }

    pub(super) fn notify(&mut self, request: ToolRequest) -> Result<()> {
        self.send(&request)
    }

    fn send(&mut self, request: &ToolRequest) -> Result<()> {
        self.fence.request_id += 1;
        let mut bytes = serde_json::to_vec(&Frame {
            fence: self.fence,
            body: request,
        })?;
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(Error::Budget);
        }
        bytes.push(b'\n');
        self.input.try_send(bytes).map_err(|error| match error {
            mpsc::TrySendError::Full(_) => Error::Budget,
            mpsc::TrySendError::Disconnected(_) => self.exited(),
        })
    }

    pub(super) fn begin(&mut self, request: ToolRequest) -> Result<RequestFence> {
        self.send(&request)?;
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
        self.begin(request)?;
        self.receive()
    }

    fn exited(&self) -> Error {
        Error::Exited {
            stderr: String::from_utf8_lossy(&self.stderr).into_owned(),
        }
    }

    pub(super) fn receive(&mut self) -> Result<ToolReply> {
        let (request, start) = self.pending.take().ok_or(Error::Fenced)?;
        let mut remaining = MAX_FRAME_BYTES * 2;
        while start.elapsed() < self.timeout {
            let mut reply = None;
            let exit = self
                .process
                .poll_raw(
                    |chunk| {
                        remaining = remaining
                            .checked_sub(chunk.len())
                            .ok_or(io::ErrorKind::FileTooLarge)?;
                        for part in chunk.split_inclusive(|&b| b == b'\n') {
                            if self.partial.len() + part.len() > MAX_FRAME_BYTES + 1 {
                                return Err(io::ErrorKind::FileTooLarge.into());
                            }
                            self.partial.extend_from_slice(part);
                            if part.ends_with(b"\n") {
                                let frame: Frame<ToolReply> = serde_json::from_slice(&self.partial)
                                    .map_err(io::Error::other)?;
                                self.partial.clear();
                                if frame.fence == self.fence && reply.is_none() {
                                    reply = Some(frame.body);
                                }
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
            if exit.is_some() || self.process.leader_exited()? {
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
            if let Some(status) = self.process.poll_raw(|_| Ok(()), |_| Ok(()))? {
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

impl Drop for Worker {
    fn drop(&mut self) {
        // Keep the per-project lease until the native supervisor has reaped the group.
        let _ = self.process.wait(|| true, &mut |_| {});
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
