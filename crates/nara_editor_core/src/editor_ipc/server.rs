//! Owner-private Editor Control IPC for a host that owns the workspace and supervised Play.
//!
//! Call [`EditorControlServer::poll`] from the host tick after polling supervised Play. The
//! authenticated transport exposes authoring submissions and read-only Play requests. Human
//! decisions use [`ProposalWorkspace::decide_proposal`] in the host process.

use super::play_proxy::{PlayFence, PlayProxy, PlayRead};
use super::{
    AuthoringEditorState, EditorControlRequest, EditorControlResponse, EditorIpcError,
    authoring::AuthoringLeaseStore,
};
use crate::play::PlayModeSession;
use crate::spatial_ai::{ProposalError, ProposalStatus, ProposalWorkspace};
use nara_dev_protocol::editor_ipc::{
    EDITOR_IPC_PROTOCOL_VERSION, EditorControlEnvelope, EditorIpcEndpointRecord,
    EditorIpcErrorCode, MAX_PROPOSAL_ID_BYTES,
    transport::{ControlTransport, DiscoveredEndpoint, ReplyPort},
};
use std::{cell::RefCell, io, path::Path, sync::mpsc, thread::JoinHandle};

// The IPC closure owns both ends of the worker lifecycle. If spawning it fails,
// dropping the unstarted closure must still disconnect and join the wake thread.
struct WakeWorker {
    notify: Option<mpsc::SyncSender<()>>,
    handle: Option<JoinHandle<()>>,
}

impl WakeWorker {
    fn notify(&self) -> bool {
        self.notify.as_ref().is_some_and(|sender| {
            !matches!(
                sender.try_send(()),
                Err(mpsc::TrySendError::Disconnected(_))
            )
        })
    }
}

impl Drop for WakeWorker {
    fn drop(&mut self) {
        drop(self.notify.take());
        if let Some(wake_handle) = self.handle.take() {
            let _ = wake_handle.join();
        }
    }
}

impl From<ProposalError> for EditorIpcError {
    fn from(error: ProposalError) -> Self {
        Self::new(error.code, error.message)
    }
}

/// Publishes an endpoint and dispatches bounded batches of requests on the editor tick.
pub struct EditorControlServer {
    transport: ControlTransport,
    runtime_dir: std::path::PathBuf,
    workspace_root: std::path::PathBuf,
    service: EditorPlayService,
    authoring_leases: AuthoringLeaseStore,
}

impl EditorControlServer {
    /// `runtime_dir` is the host's native runtime parent. The transport creates and validates a
    /// user-private child directory. The host supplies its monotonically increasing boot epoch.
    pub fn bind(
        runtime_dir: &Path,
        workspace_root: &Path,
        boot_epoch: u64,
    ) -> Result<Self, EditorIpcError> {
        Ok(Self {
            transport: ControlTransport::bind(runtime_dir, workspace_root, boot_epoch)?,
            runtime_dir: runtime_dir.to_owned(),
            workspace_root: workspace_root.to_owned(),
            service: EditorPlayService::default(),
            authoring_leases: AuthoringLeaseStore::default(),
        })
    }

    /// Bind using a generation persisted across editor processes.
    pub fn bind_next(runtime_dir: &Path, workspace_root: &Path) -> Result<Self, EditorIpcError> {
        Ok(Self {
            transport: ControlTransport::bind_next(runtime_dir, workspace_root)?,
            runtime_dir: runtime_dir.to_owned(),
            workspace_root: workspace_root.to_owned(),
            service: EditorPlayService::default(),
            authoring_leases: AuthoringLeaseStore::default(),
        })
    }

    pub fn endpoint(&self) -> &EditorIpcEndpointRecord {
        self.transport.record()
    }

    pub fn discovery_path(&self) -> &Path {
        self.transport.discovery_path()
    }

    /// Drains available requests without waiting on a socket or on the Play channel. The host
    /// continues polling its own Play session and passes the current session on each editor tick.
    pub fn poll(&mut self, workspace: &mut ProposalWorkspace, play: Option<&mut PlayModeSession>) {
        self.poll_inner(workspace, play, None);
    }

    /// Check a project-relative path and its companion before a local write.
    pub fn has_active_write_lease(&mut self, path: &str) -> bool {
        self.authoring_leases.has_active_write_lease(path)
    }

    pub fn poll_with_authoring_state(
        &mut self,
        workspace: &mut ProposalWorkspace,
        play: Option<&mut PlayModeSession>,
        authoring_state: &AuthoringEditorState,
    ) {
        self.poll_inner(workspace, play, Some(authoring_state))
    }

    fn poll_inner(
        &mut self,
        workspace: &mut ProposalWorkspace,
        mut play: Option<&mut PlayModeSession>,
        authoring_state: Option<&AuthoringEditorState>,
    ) {
        self.service.poll(play.as_deref_mut());
        let boot_epoch = self.endpoint().boot_epoch;
        dispatch(
            workspace,
            boot_epoch,
            self.transport.drain(),
            |request| self.service.start(play.as_deref_mut(), request),
            &mut self.authoring_leases,
            authoring_state,
        );
    }

    /// Move the nonblocking transport off the UI thread. Its deadline exists only
    /// while an endpoint is published. Idle socket maintenance never redraws the UI.
    pub fn into_background(
        self,
        wake: impl Fn() + Send + 'static,
    ) -> std::io::Result<EditorControlInbox> {
        let endpoint = self.endpoint().clone();
        let path = self.discovery_path().to_owned();
        let (tx, rx) = mpsc::sync_channel(8);
        let (stop, shutdown) = mpsc::channel::<()>();
        // At most one additional wake is needed while the host is being notified.
        let (notify, notifications) = mpsc::sync_channel(1);
        let wake_handle = std::thread::Builder::new()
            .name("nara-editor-wake".into())
            .spawn(move || {
                while notifications.recv().is_ok() {
                    wake();
                }
            })?;
        let worker = WakeWorker {
            notify: Some(notify),
            handle: Some(wake_handle),
        };
        let mut transport = self.transport;
        let discovery = path.clone();
        let published = endpoint.clone();
        let (unpublished, removed) = mpsc::channel();
        let (released, stopped) = mpsc::channel();
        std::thread::Builder::new()
            .name("nara-editor-ipc".into())
            .spawn(move || {
                // The transport exposes a nonblocking drain but no readiness handle.
                // Accelerate active exchanges without a periodic UI wake.
                let mut last_request = None;
                loop {
                    let batch = transport.drain();
                    if !batch.is_empty() {
                        last_request = Some(std::time::Instant::now());
                        match tx.try_send(batch) {
                            Ok(()) => {
                                if !worker.notify() {
                                    break;
                                }
                            }
                            Err(mpsc::TrySendError::Disconnected(_)) => break,
                            Err(mpsc::TrySendError::Full(batch)) => {
                                for (_, port) in batch {
                                    port.send(
                                        EditorIpcError::new(
                                            EditorIpcErrorCode::Conflict,
                                            "Editor request queue is full",
                                        )
                                        .into_response(),
                                    );
                                }
                            }
                        }
                    }
                    let interval = if last_request
                        .is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(250))
                    {
                        5
                    } else {
                        75
                    };
                    if !matches!(
                        shutdown.recv_timeout(std::time::Duration::from_millis(interval)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                }
                drop(transport);
                // Publication::drop is best effort. A successor may already own the path.
                let cleanup = match nara_core::fs::is_link_at(&discovery) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error),
                    Ok(false) => {
                        if DiscoveredEndpoint::discover(&self.runtime_dir, &self.workspace_root)
                            .is_ok_and(|current| current.record() != &published)
                        {
                            Ok(())
                        } else if matches!(
                            nara_core::fs::is_link_at(&discovery),
                            Err(error) if error.kind() == io::ErrorKind::NotFound
                        ) {
                            // A successor exited and removed the discovery file during verification.
                            Ok(())
                        } else {
                            Err(io::Error::other("could not verify editor endpoint removal"))
                        }
                    }
                    Ok(true) => Err(io::Error::other("could not verify editor endpoint removal")),
                };
                let _ = unpublished.send(cleanup.as_ref().err().map(ToString::to_string));
                drop(worker);
                let _ = released.send(cleanup);
            })?;
        Ok(EditorControlInbox {
            endpoint,
            path,
            rx,
            pending: RefCell::default(),
            stop,
            removed,
            stopped: Some(stopped),
            authoring_leases: RefCell::new(self.authoring_leases),
        })
    }
}

type Batch = Vec<(EditorControlEnvelope, ReplyPort)>;

pub struct EditorControlInbox {
    endpoint: EditorIpcEndpointRecord,
    path: std::path::PathBuf,
    rx: mpsc::Receiver<Batch>,
    pending: RefCell<Option<Batch>>,
    stop: mpsc::Sender<()>,
    removed: mpsc::Receiver<Option<String>>,
    stopped: Option<mpsc::Receiver<std::io::Result<()>>>,
    authoring_leases: RefCell<AuthoringLeaseStore>,
}
impl Drop for EditorControlInbox {
    fn drop(&mut self) {
        if self.stopped.is_none() {
            return;
        }
        // A host wake may depend on the dropping thread. Wait only for removal,
        // allowing the discovery lock's two-second deadline plus scheduling slack.
        let _ = self.stop.send(());
        match self.removed.recv_timeout(std::time::Duration::from_secs(3)) {
            Ok(None) => {}
            Ok(Some(error)) => eprintln!("Editor IPC shutdown failed: {error}"),
            Err(error) => eprintln!("Editor IPC cleanup was not acknowledged: {error}"),
        }
    }
}
impl EditorControlInbox {
    /// Stop accepting requests and wait for endpoint cleanup and completion of all host wakes.
    /// A timeout leaves the completion available for a later wait.
    pub fn shutdown_timeout(&mut self, timeout: std::time::Duration) -> std::io::Result<()> {
        let Some(stopped) = &self.stopped else {
            return Ok(());
        };
        let _ = self.stop.send(());
        let result = match stopped.recv_timeout(timeout) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => return Err(std::io::ErrorKind::TimedOut.into()),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(std::io::Error::other(
                "editor transport exited without acknowledging cleanup",
            )),
        };
        self.stopped = None;
        result
    }

    /// Peek without losing the batch so an idle UI can skip inspecting every tab and history.
    pub fn has_pending(&self) -> bool {
        let mut pending = self.pending.borrow_mut();
        if pending.is_none() {
            *pending = self.rx.try_recv().ok();
        }
        pending.is_some()
    }

    pub fn discovery_path(&self) -> &Path {
        &self.path
    }
    pub fn endpoint(&self) -> &EditorIpcEndpointRecord {
        &self.endpoint
    }
    pub fn poll(
        &self,
        workspace: &mut ProposalWorkspace,
        forward: impl FnMut(EditorPlayRequest),
    ) -> bool {
        self.poll_inner(workspace, forward, None)
    }

    /// Check a project-relative path and its companion before a local write.
    pub fn has_active_write_lease(&self, path: &str) -> bool {
        self.authoring_leases
            .borrow_mut()
            .has_active_write_lease(path)
    }

    pub fn has_active_write_leases(&self) -> bool {
        !self.authoring_leases.borrow_mut().is_empty()
    }

    pub fn poll_with_authoring_state(
        &self,
        workspace: &mut ProposalWorkspace,
        forward: impl FnMut(EditorPlayRequest),
        authoring_state: &AuthoringEditorState,
    ) -> bool {
        self.poll_inner(workspace, forward, Some(authoring_state))
    }

    fn poll_inner(
        &self,
        workspace: &mut ProposalWorkspace,
        mut forward: impl FnMut(EditorPlayRequest),
        authoring_state: Option<&AuthoringEditorState>,
    ) -> bool {
        let mut changed = false;
        for batch in self
            .pending
            .take()
            .into_iter()
            .chain(self.rx.try_iter())
            .take(8)
        {
            dispatch(
                workspace,
                self.endpoint.boot_epoch,
                batch,
                &mut forward,
                &mut self.authoring_leases.borrow_mut(),
                authoring_state,
            );
            changed = true;
        }
        changed
    }
}

/// An authenticated read with a single-use reply port, transferable to the Play owner.
pub struct EditorPlayRequest(PlayRead, ReplyPort);
impl EditorPlayRequest {
    pub fn inactive(self) {
        EditorPlayService::default().start(None, self);
    }
}
#[derive(Default)]
pub struct EditorPlayService {
    proxy: PlayProxy,
    reply: Option<ReplyPort>,
}
impl EditorPlayService {
    pub fn poll(&mut self, play: Option<&mut PlayModeSession>) {
        if let Some(response) = self.proxy.poll(play)
            && let Some(port) = self.reply.take()
        {
            port.send(response);
        }
    }
    pub fn start(&mut self, play: Option<&mut PlayModeSession>, request: EditorPlayRequest) {
        let EditorPlayRequest(read, reply) = request;
        match self.proxy.start(play, read) {
            Ok(Some(response)) => reply.send(response),
            Ok(None) => self.reply = Some(reply),
            Err(error) => reply.send(error.into_response()),
        }
    }
}
impl Drop for EditorPlayService {
    fn drop(&mut self) {
        // No session poll or socket I/O here. ReplyPort only tries to enqueue the
        // terminal UnknownOutcome frame, even when the client has disconnected.
        self.poll(None);
    }
}

fn dispatch(
    workspace: &mut ProposalWorkspace,
    boot_epoch: u64,
    batch: Batch,
    mut forward: impl FnMut(EditorPlayRequest),
    authoring_leases: &mut AuthoringLeaseStore,
    authoring_state: Option<&AuthoringEditorState>,
) {
    let _ = workspace.poll_gizmo_lease();
    for (envelope, reply) in batch {
        let play_read = match envelope.request {
            EditorControlRequest::Ping => {
                reply.send(EditorControlResponse::Pong {
                    boot_epoch,
                    protocol_version: EDITOR_IPC_PROTOCOL_VERSION,
                });
                continue;
            }
            EditorControlRequest::SubmitProposal { proposal } => {
                reply.send(proposal_reply(
                    workspace.submit_proposal(proposal).map_err(Into::into),
                ));
                continue;
            }
            EditorControlRequest::GetProposalStatus { proposal_id } => {
                let status = if proposal_id.is_empty() {
                    Err(EditorIpcError::new(
                        EditorIpcErrorCode::InvalidRequest,
                        "a proposal ID is required",
                    ))
                } else if proposal_id.len() > MAX_PROPOSAL_ID_BYTES {
                    Err(EditorIpcError::new(
                        EditorIpcErrorCode::PayloadTooLarge,
                        "proposal ID exceeds its byte limit",
                    ))
                } else {
                    workspace.proposal_status(&proposal_id).map_err(Into::into)
                };
                reply.send(proposal_reply(status));
                continue;
            }
            EditorControlRequest::AcquireAuthoringLease {
                client_id,
                paths,
                ttl_ms,
            } => {
                let Some(authoring_state) = authoring_state else {
                    reply.send(EditorIpcError::new(
                        EditorIpcErrorCode::InvalidRequest,
                        "Authoring write-lease arbitration requires an editor authoring state snapshot",
                    ).into_response());
                    continue;
                };
                let response = authoring_leases
                    .acquire(authoring_state, client_id, paths, ttl_ms)
                    .unwrap_or_else(|error| error.into_response());
                reply.send(response);
                continue;
            }
            EditorControlRequest::ReleaseAuthoringLease { lease_id } => {
                reply.send(authoring_leases.release(lease_id));
                continue;
            }
            EditorControlRequest::QueryPrefabProvenance { query } => {
                let response = match workspace.query_prefab_provenance(&query) {
                    Ok(provenance) => EditorControlResponse::PrefabProvenance { reply: provenance },
                    Err((code, message)) => EditorIpcError::new(code, message).into_response(),
                };
                reply.send(response);
                continue;
            }
            EditorControlRequest::GetPlayStatus => PlayRead::Status,
            EditorControlRequest::ReadLiveSnapshot {
                expected_play_epoch,
                expected_control_gen,
                expected_fixed_tick,
                expected_sample_phase,
                max_bytes,
            } => PlayRead::Snapshot {
                expected: PlayFence {
                    session_epoch: expected_play_epoch,
                    control_gen: expected_control_gen,
                    fixed_tick: expected_fixed_tick,
                    sample_phase: expected_sample_phase,
                },
                max_bytes,
            },
        };
        forward(EditorPlayRequest(play_read, reply));
    }
}

fn proposal_reply(result: Result<ProposalStatus, EditorIpcError>) -> EditorControlResponse {
    match result {
        Ok(status) => EditorControlResponse::ProposalStatus {
            proposal_id: status.proposal_id,
            state: status.state,
            conflict_entities: status.conflict_entities,
            message: status.message,
        },
        Err(error) => error.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_ipc::EditorControlClient;
    use std::{thread, time::Duration};

    const TIMEOUT: Duration = Duration::from_secs(5);

    #[test]
    fn shutdown_waits_for_a_slow_wake_and_can_be_retried() {
        let root = tempfile::tempdir().unwrap();
        let server = EditorControlServer::bind(root.path(), root.path(), 1).unwrap();
        let (started, ready) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let mut inbox = server
            .into_background(move || {
                started.send(()).unwrap();
                resume.recv_timeout(TIMEOUT).unwrap();
                finished.send(()).unwrap();
            })
            .unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut client = EditorControlClient::connect(root.path(), root.path()).unwrap();
                let _ = client.request(EditorControlEnvelope {
                    request_id: 1,
                    request: EditorControlRequest::Ping,
                });
            });
            ready.recv_timeout(TIMEOUT).unwrap();
            assert_eq!(
                inbox
                    .shutdown_timeout(Duration::from_millis(100))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::TimedOut
            );
            release.send(()).unwrap();
            inbox.shutdown_timeout(TIMEOUT).unwrap();
            done.try_recv()
                .expect("shutdown returned before the wake finished");
        });
    }

    #[cfg(unix)]
    #[test]
    fn dangling_discovery_link_is_not_a_removed_endpoint() {
        let root = tempfile::tempdir().unwrap();
        let server = EditorControlServer::bind(root.path(), root.path(), 1).unwrap();
        let path = server.discovery_path().to_owned();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("missing", &path).unwrap();
        let mut inbox = server.into_background(|| {}).unwrap();
        assert!(inbox.shutdown_timeout(TIMEOUT).is_err());
        assert!(nara_core::fs::is_link_at(&path).unwrap());
    }
}
