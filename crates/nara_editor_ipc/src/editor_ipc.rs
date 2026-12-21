//! Editor Control wire requests and the native client. The server feature adds host dispatch.

pub use nara_dev_protocol::editor_ipc::{
    EDITOR_IPC_DIR_ENV, EditorControlEnvelope, EditorControlReply, EditorControlRequest,
    EditorControlResponse, EditorIpcErrorCode, PlayEpochFence, PlaySamplePhaseWire, ProposalOpWire,
    ProposalStateWire, SubmitProposalWire, default_host_runtime_dir,
    transport::{EditorControlClient, EditorIpcError},
};

#[cfg(feature = "server")]
mod play_proxy;
#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
pub use server::{EditorControlInbox, EditorControlServer, EditorPlayRequest, EditorPlayService};
