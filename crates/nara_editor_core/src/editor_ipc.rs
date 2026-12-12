//! Owner-private Editor Control IPC for a host that owns the workspace and supervised Play.
//!
//! Call [`EditorControlServer::poll`] from the host tick after polling supervised Play. The
//! authenticated transport exposes authoring submissions and read-only Play requests. Human
//! decisions use [`PrefabApplyWorkspace::decide_proposal`] in the host process.

mod play_proxy;
mod transport;

use std::path::Path;

use nara_dev_protocol::editor_ipc::{
    EDITOR_IPC_PROTOCOL_VERSION, EditorControlRequest, EditorControlResponse,
    EditorIpcEndpointRecord, EditorIpcErrorCode, MAX_PROPOSAL_ID_BYTES,
};

use self::{
    play_proxy::{PlayFence, PlayProxy, PlayRead},
    transport::{ControlTransport, ReplyPort},
};
use crate::{
    PrefabApplyWorkspace,
    play::PlayModeSession,
    spatial_ai::{ProposalError, ProposalStatus},
};

pub use transport::{EditorControlClient, discovery_path, workspace_hash};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct EditorIpcError {
    pub code: EditorIpcErrorCode,
    pub message: String,
}

impl EditorIpcError {
    pub fn new(code: EditorIpcErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn into_response(self) -> EditorControlResponse {
        EditorControlResponse::Error {
            code: self.code,
            message: self.message,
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
    play_proxy: PlayProxy,
    play_reply: Option<ReplyPort>,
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
            play_proxy: PlayProxy::default(),
            play_reply: None,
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
        workspace: &mut PrefabApplyWorkspace,
        mut play: Option<&mut PlayModeSession>,
    ) {
        let _ = workspace.poll_gizmo_lease();
        if let Some(response) = self.play_proxy.poll(play.as_deref_mut())
            && let Some(reply) = self.play_reply.take()
        {
            reply.send(response);
        }
        for (envelope, reply) in self.transport.drain() {
            let play_read = match envelope.request {
                EditorControlRequest::Ping => {
                    reply.send(EditorControlResponse::Pong {
                        boot_epoch: self.endpoint().boot_epoch,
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
            match self.play_proxy.start(play.as_deref_mut(), play_read) {
                Ok(Some(response)) => reply.send(response),
                Ok(None) => self.play_reply = Some(reply),
                Err(error) => reply.send(error.into_response()),
            }
        }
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
