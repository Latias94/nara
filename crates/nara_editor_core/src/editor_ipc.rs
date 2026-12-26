//! Editor Control wire requests, native client, and host dispatch.

pub use nara_dev_protocol::editor_ipc::{
    AuthoringConflictKind, AuthoringConflictWire, ComponentProvenanceWire,
    DEFAULT_PREFAB_PROVENANCE_LIMIT, EDITOR_IPC_DIR_ENV, EditorControlEnvelope, EditorControlReply,
    EditorControlRequest, EditorControlResponse, EditorIpcErrorCode, EntityPrefabProvenanceWire,
    FieldLayerContributionWire, MAX_AUTHORING_LEASE_PATHS, MAX_AUTHORING_LEASE_TTL_MS,
    MAX_PREFAB_PROVENANCE_BYTES, MAX_PREFAB_PROVENANCE_LIMIT, PlayEpochFence, PlaySamplePhaseWire,
    PrefabEdgeKindWire, PrefabGraphEdgeWire, PrefabProvenanceReplyWire, ProposalOpWire,
    ProposalStateWire, QueryPrefabProvenanceWire, SubmitProposalWire, default_host_runtime_dir,
    transport::{EditorControlClient, EditorIpcError},
};

mod authoring;
pub use authoring::AuthoringEditorState;
mod play_proxy;
mod server;
pub use server::{EditorControlInbox, EditorControlServer, EditorPlayRequest, EditorPlayService};
