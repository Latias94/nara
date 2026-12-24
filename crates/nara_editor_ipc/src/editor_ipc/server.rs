//! Owner-private Editor Control IPC for a host that owns the workspace and supervised Play.
//!
//! Call [`EditorControlServer::poll`] from the host tick after polling supervised Play. The
//! authenticated transport exposes authoring submissions and read-only Play requests. Human
//! decisions use [`ProposalWorkspace::decide_proposal`] in the host process.

use std::{path::Path, sync::mpsc};

use super::{EditorControlRequest, EditorControlResponse, EditorIpcError};
use nara_dev_protocol::editor_ipc::{
    EDITOR_IPC_PROTOCOL_VERSION, EditorControlEnvelope, EditorIpcEndpointRecord,
    EditorIpcErrorCode, MAX_PROPOSAL_ID_BYTES,
    transport::{ControlTransport, ReplyPort},
};

use super::play_proxy::{PlayFence, PlayProxy, PlayRead};
use crate::spatial_ai::{ProposalError, ProposalStatus, ProposalWorkspace};
use nara_editor_play::play::PlayModeSession;

impl From<ProposalError> for EditorIpcError {
    fn from(error: ProposalError) -> Self {
        Self::new(error.code, error.message)
    }
}

/// Publishes an endpoint and dispatches bounded batches of requests on the editor tick.
pub struct EditorControlServer {
    transport: ControlTransport,
    service: EditorPlayService,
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
            service: EditorPlayService::default(),
        })
    }

    /// Bind using a generation persisted across editor processes.
    pub fn bind_next(runtime_dir: &Path, workspace_root: &Path) -> Result<Self, EditorIpcError> {
        Ok(Self {
            transport: ControlTransport::bind_next(runtime_dir, workspace_root)?,
            service: EditorPlayService::default(),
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
    pub fn poll(
        &mut self,
        workspace: &mut ProposalWorkspace,
        mut play: Option<&mut PlayModeSession>,
    ) {
        self.service.poll(play.as_deref_mut());
        let boot_epoch = self.endpoint().boot_epoch;
        dispatch(workspace, boot_epoch, self.transport.drain(), |request| {
            self.service.start(play.as_deref_mut(), request)
        });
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
        let mut transport = self.transport;
        let worker = std::thread::Builder::new()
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
                            Ok(()) => wake(),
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
            })?;
        Ok(EditorControlInbox {
            endpoint,
            path,
            rx,
            stop,
            worker: Some(worker),
        })
    }
}

type Batch = Vec<(EditorControlEnvelope, ReplyPort)>;

pub struct EditorControlInbox {
    endpoint: EditorIpcEndpointRecord,
    path: std::path::PathBuf,
    rx: mpsc::Receiver<Batch>,
    stop: mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Drop for EditorControlInbox {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
impl EditorControlInbox {
    pub fn discovery_path(&self) -> &Path {
        &self.path
    }
    pub fn endpoint(&self) -> &EditorIpcEndpointRecord {
        &self.endpoint
    }
    pub fn poll(
        &self,
        workspace: &mut ProposalWorkspace,
        mut forward: impl FnMut(EditorPlayRequest),
    ) -> bool {
        let mut changed = false;
        for batch in self.rx.try_iter().take(8) {
            dispatch(workspace, self.endpoint.boot_epoch, batch, &mut forward);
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
        self.poll(None);
    }
}

fn dispatch(
    workspace: &mut ProposalWorkspace,
    boot_epoch: u64,
    batch: Batch,
    mut forward: impl FnMut(EditorPlayRequest),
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
            EditorControlRequest::AcquireAuthoringLease { .. } => {
                reply.send(
                    EditorIpcError::new(
                        EditorIpcErrorCode::Conflict,
                        "authoring write-lease arbitration is not enabled on this server",
                    )
                    .into_response(),
                );
                continue;
            }
            EditorControlRequest::ReleaseAuthoringLease { lease_id } => {
                reply.send(EditorControlResponse::AuthoringLeaseReleased {
                    lease_id,
                    released: false,
                });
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
