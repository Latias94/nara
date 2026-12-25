//! Editor Control wire requests, native client, and host dispatch.

pub use nara_dev_protocol::editor_ipc::{
    AuthoringConflictKind, AuthoringConflictWire, EDITOR_IPC_DIR_ENV, EditorControlEnvelope,
    EditorControlReply, EditorControlRequest, EditorControlResponse, EditorIpcErrorCode,
    MAX_AUTHORING_LEASE_PATHS, MAX_AUTHORING_LEASE_TTL_MS, PlayEpochFence, PlaySamplePhaseWire,
    ProposalOpWire, ProposalStateWire, SubmitProposalWire, default_host_runtime_dir,
    transport::{EditorControlClient, EditorIpcError},
};

mod authoring;
pub use authoring::AuthoringEditorState;
mod play_proxy;
mod server;
pub use server::{EditorControlInbox, EditorControlServer, EditorPlayRequest, EditorPlayService};
