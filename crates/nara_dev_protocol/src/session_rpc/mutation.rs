use super::{SessionFence, SessionSampleStamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchOperationKey {
    pub session_epoch: u64,
    pub caller_id: u64,
    pub op_id: u64,
    #[serde(default)]
    pub request_digest: Option<[u8; 32]>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchAtomicity {
    #[default]
    AllOrNothing,
    Batch,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchFieldEdit {
    pub scene_instance: Option<u64>,
    pub entity: String,
    pub component: String,
    pub path: String,
    pub value: Value,
    #[serde(default)]
    pub expected_value: Option<Value>,
    #[serde(default)]
    pub expected_field_version: Option<u64>,
}

/// Globally unique live identity for one instance inside a `MultiMesh3d` entity.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultiMeshInstanceAddress {
    pub session_epoch: u64,
    pub scene_instance: u64,
    pub entity_uuid: String,
    pub instance_index: u32,
    pub instance_revision: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum PatchOp {
    FieldWrite {
        key: PatchOperationKey,
        #[serde(default)]
        fence: SessionFence,
        #[serde(default)]
        expected_revision: Option<u64>,
        #[serde(default)]
        atomicity: PatchAtomicity,
        edits: Vec<PatchFieldEdit>,
    },
    MultiMeshWrite {
        key: PatchOperationKey,
        #[serde(default)]
        fence: SessionFence,
        target: MultiMeshInstanceAddress,
        #[serde(default)]
        transform: Option<[f32; 16]>,
        #[serde(default)]
        color: Option<[f32; 4]>,
        #[serde(default)]
        custom: Option<[f32; 4]>,
    },
    FieldRevert {
        key: PatchOperationKey,
        target_operation: PatchOperationKey,
        #[serde(default)]
        fence: SessionFence,
    },
    LookupOp {
        key: PatchOperationKey,
    },
}

impl PatchOp {
    /// Deterministic BLAKE3 digest over the canonical operation payload, excluding the
    /// operation's own `key.request_digest` field so callers can compute and embed it cleanly.
    pub fn digest(&self) -> io::Result<[u8; 32]> {
        let mut canonical = self.clone();
        match &mut canonical {
            Self::FieldWrite { key, .. }
            | Self::MultiMeshWrite { key, .. }
            | Self::FieldRevert { key, .. }
            | Self::LookupOp { key } => {
                key.request_digest = None;
            }
        }
        let bytes = serde_json::to_vec(&canonical)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(*blake3::hash(&bytes).as_bytes())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchRequest {
    pub lease_id: u64,
    pub op: PatchOp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchOutcomeStatus {
    Applied,
    Reverted,
    Rejected,
    Recorded,
    NotFoundOrExpired,
    Expired,
    AlreadyReverted,
    StaleRevision,
    DigestMismatch,
    SessionMismatch,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldVersionEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene_instance: Option<u64>,
    pub entity: String,
    pub component: String,
    pub path: String,
    pub field_version: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PatchResponse {
    pub stamp: SessionSampleStamp,
    pub status: PatchOutcomeStatus,
    pub committed_prefix: u32,
    pub failed_index: Option<u32>,
    pub error: Option<String>,
    pub field_versions: Vec<FieldVersionEntry>,
}

// ---------------------------------------------------------------------------
// Sync (5-Layer Reload Proof Receipt: Request -> Product -> Consumer -> Renderer -> Output)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReloadSyncStage {
    Observed,
    Applied,
    Presented,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReloadSyncStatus {
    Ok,
    Partial,
    Rejected,
    TimedOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReloadSyncReason {
    UnsupportedMode,
    Unchanged,
    SnapshotOverride,
    Superseded,
    Deferred,
    ConsumerRejected,
    RendererFallback,
    DeviceLost,
    Timeout,
    MissingWatcher,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReloadProductProof {
    pub source_id: String,
    pub product_ref: String,
    pub published_version: Option<u64>,
    pub status: ReloadSyncStatus,
    pub reason: Option<ReloadSyncReason>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReloadConsumerProof {
    pub consumer_id: u64,
    pub kind: String,
    pub accepted: bool,
    pub reason: Option<ReloadSyncReason>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReloadSyncReceipt {
    pub request_id: u64,
    pub target_stage: ReloadSyncStage,
    pub reached_stage: Option<ReloadSyncStage>,
    pub status: ReloadSyncStatus,
    pub reason: Option<ReloadSyncReason>,
    pub input_generation: u64,
    pub products: Vec<ReloadProductProof>,
    pub consumers: Vec<ReloadConsumerProof>,
    pub renderer_generation: Option<u64>,
    pub output_frame_index: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncRequest {
    pub lease_id: u64,
    pub target_stage: ReloadSyncStage,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

// ---------------------------------------------------------------------------
// Checkpoint (Honest Admission-Gated Same-World Rollback)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum CheckpointOp {
    Capabilities,
    Capture {
        #[serde(default)]
        label: Option<String>,
    },
    Rollback {
        checkpoint_id: u64,
    },
    Drop {
        checkpoint_id: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointRequest {
    pub lease_id: Option<u64>,
    pub op: CheckpointOp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncompatiblePluginInfo {
    pub plugin_id: String,
    pub compatibility: String,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackAdmissionReport {
    pub admitted: bool,
    pub registered_checkpoints: usize,
    pub world_tainted: bool,
    pub incompatible_plugins: Vec<IncompatiblePluginInfo>,
    pub unknown_plugins: Vec<String>,
    #[serde(default)]
    pub uncovered_checkpointable_plugins: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointOutcomeStatus {
    Capabilities,
    Captured,
    Restored,
    Dropped,
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointResponse {
    pub stamp: SessionSampleStamp,
    pub status: CheckpointOutcomeStatus,
    pub checkpoint_id: Option<u64>,
    pub admission: RollbackAdmissionReport,
    pub reason: Option<String>,
    pub recommend_disposable_session: bool,
}
