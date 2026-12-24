//! Editor Control wire requests and the native client. The server feature adds host dispatch.

pub use nara_dev_protocol::editor_ipc::{
    AuthoringConflictKind, AuthoringConflictWire, EDITOR_IPC_DIR_ENV, EditorControlEnvelope,
    EditorControlReply, EditorControlRequest, EditorControlResponse, EditorIpcErrorCode,
    MAX_AUTHORING_LEASE_PATHS, MAX_AUTHORING_LEASE_TTL_MS, PlayEpochFence, PlaySamplePhaseWire,
    ProposalOpWire, ProposalStateWire, SubmitProposalWire, default_host_runtime_dir,
    transport::{EditorControlClient, EditorIpcError},
};

#[cfg(feature = "server")]
mod authoring;
#[cfg(feature = "server")]
pub use authoring::AuthoringEditorState;
#[cfg(feature = "server")]
mod play_proxy;
#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
pub use server::{EditorControlInbox, EditorControlServer, EditorPlayRequest, EditorPlayService};
