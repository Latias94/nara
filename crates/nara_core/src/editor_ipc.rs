//! Shared wire DTOs for the user-private Editor Control IPC and AI proposal layer.
//!
//! Kept in `nara_core` so both `nara_project` (headless CLI / `nara mcp serve`) and
//! `nara_editor_core` (editor session & `spatial_ai`) share one wire contract without
//! introducing a `nara_project -> nara_editor_core` dependency cycle.
//!
//! Transport security contract:
//! - Prefer user-private OS IPC (Windows Named Pipe with owner-only DACL / Unix domain socket
//!   in a `0700` user runtime directory).
//! - When loopback TCP is used, store endpoint records in a user-private directory with owner-only
//!   permissions, perform mutual authentication bound to `(workspace_hash, owner_nonce, boot_epoch)`,
//!   publish atomically, and clean up conditionally by owner.
//! - Supervised Play's 1:1 `NDC1` dev channel remains owned exclusively by the supervisor;
//!   proxies forward `PlayEpochFence` and preserve `UnknownOutcome` receipts across Play restarts.

use std::collections::BTreeMap;

use crate::{DocumentId, EntityUuid, Quat, Vec3};

/// Wire protocol version for Editor Control IPC.
pub const EDITOR_IPC_PROTOCOL_VERSION: u32 = 1;

/// User-private transport endpoint advertised by an editor host.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EditorIpcTransport {
    /// Windows Named Pipe (`\\.\pipe\...`) secured by an owner-only DACL.
    NamedPipe { path: String },
    /// Unix domain socket stored inside a `0700` user runtime directory.
    UnixSocket { path: String },
    /// Loopback IPv4 TCP endpoint paired with mutual token handshake.
    LoopbackTcp { port: u16 },
}

/// Atomic endpoint discovery record published by an editor host in a user-private directory.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EditorIpcEndpointRecord {
    pub protocol_version: u32,
    /// Hex-encoded BLAKE3 digest of the canonical workspace root path.
    pub workspace_hash: String,
    /// Unique random nonce identifying the owning editor process instance.
    pub owner_nonce: String,
    /// Monotonic process boot epoch incremented on host restart.
    pub boot_epoch: u64,
    pub transport: EditorIpcTransport,
}

/// Mutual authentication frame sent when attaching a control client (e.g. `nara mcp serve`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EditorIpcHandshake {
    pub protocol_version: u32,
    pub workspace_hash: String,
    pub owner_nonce: String,
    pub boot_epoch: u64,
    /// 128-bit half-token (32 lowercase hex chars) for split mutual authentication.
    pub half_token_hex: String,
}

/// Supervised Play session fence forwarded through the editor proxy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlayEpochFence {
    pub session_epoch: u64,
    pub control_gen: u64,
    pub fixed_tick: u64,
}

/// Summary of deterministic verification checks attached to a proposal before human review.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VerifyBadgesWire {
    pub navmesh_reachable: Option<bool>,
    pub floating_count: Option<u32>,
    pub penetration_count: Option<u32>,
    pub draw_call_delta: Option<i32>,
}

/// Single authoring operation inside a non-destructive AI proposal batch.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ProposalOpWire {
    /// Updates a typed field using canonical `FieldPath` syntax and RON-encoded value payload.
    SetField {
        entity: EntityUuid,
        component: String,
        field_path: String,
        value_ron: String,
    },
    /// Updates local-space `Transform3d` pose directly.
    SetTransform3d {
        entity: EntityUuid,
        translation: Vec3,
        rotation: Quat,
        scale: Vec3,
    },
    /// Creates a new entity with optional parent and initial component RON payloads.
    CreateEntity {
        entity: EntityUuid,
        parent: Option<EntityUuid>,
        name: Option<String>,
        components_ron: BTreeMap<String, String>,
    },
    /// Deletes an existing entity (checked against subset dependency closure).
    DeleteEntity { entity: EntityUuid },
    /// Orthogonal bit-level patch for `SchemaKind::Bitmask` fields.
    PatchBitmask {
        entity: EntityUuid,
        component: String,
        field_path: String,
        set_bits: Vec<u8>,
        clear_bits: Vec<u8>,
    },
    /// Orthogonal set-delta patch for `SchemaKind::Set` fields.
    PatchSet {
        entity: EntityUuid,
        component: String,
        field_path: String,
        add: Vec<String>,
        remove: Vec<String>,
    },
}

/// Proposal submission payload routed from `nara mcp serve` into `nara_editor_core::spatial_ai`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SubmitProposalWire {
    pub proposal_id: String,
    pub document_id: DocumentId,
    /// Hex-encoded BLAKE3 digest of the scene state observed when drafting the proposal.
    pub base_scene_rev: String,
    /// Per-entity optimistic concurrency expectations (`EntityUuid -> BLAKE3 hex`).
    pub expected_entity_revs: BTreeMap<EntityUuid, String>,
    /// Additional spatial/ancestor entity revisions read during placement calculations.
    #[serde(default)]
    pub spatial_read_revs: BTreeMap<EntityUuid, String>,
    pub ops: Vec<ProposalOpWire>,
    #[serde(default)]
    pub verify_badges: Option<VerifyBadgesWire>,
    #[serde(default)]
    pub summary: Option<String>,
}

/// Human review decision applied to a queued proposal in the editor.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ProposalDecisionWire {
    AcceptAll {
        proposal_id: String,
    },
    AcceptSubset {
        proposal_id: String,
        accepted_entities: Vec<EntityUuid>,
    },
    PromoteToGizmo {
        proposal_id: String,
        entity: EntityUuid,
    },
    Reject {
        proposal_id: String,
    },
}

/// Lifecycle state of a proposal held in the editor's non-destructive `ProposalStore`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStateWire {
    Pending,
    DeferredByLease,
    AutoMergeable,
    Conflict,
    Accepted,
    Rejected,
    Stale,
}

/// Top-level control request over Editor Control IPC.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EditorControlRequest {
    Ping,
    GetPlayStatus,
    SubmitProposal {
        proposal: SubmitProposalWire,
    },
    GetProposalStatus {
        proposal_id: String,
    },
    ReadLiveSnapshot {
        expected_play_epoch: Option<u64>,
        max_bytes: u32,
    },
}

/// Top-level control response over Editor Control IPC.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EditorControlResponse {
    Pong {
        boot_epoch: u64,
        protocol_version: u32,
    },
    PlayStatus {
        active: bool,
        fence: Option<PlayEpochFence>,
    },
    ProposalStatus {
        proposal_id: String,
        state: ProposalStateWire,
        conflict_entities: Vec<EntityUuid>,
        message: Option<String>,
    },
    LiveSnapshot {
        fence: PlayEpochFence,
        payload_json: String,
    },
    Error {
        code: String,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proposal_and_ipc_wire_round_trip() {
        let entity = EntityUuid::try_from_uuid(uuid::Uuid::from_u128(1)).unwrap();
        let doc = DocumentId::try_from_uuid(uuid::Uuid::from_u128(2)).unwrap();
        let request = EditorControlRequest::SubmitProposal {
            proposal: SubmitProposalWire {
                proposal_id: "prop-01".to_owned(),
                document_id: doc,
                base_scene_rev: "abcd".to_owned(),
                expected_entity_revs: BTreeMap::from([(entity, "1234".to_owned())]),
                spatial_read_revs: BTreeMap::new(),
                ops: vec![
                    ProposalOpWire::SetTransform3d {
                        entity,
                        translation: Vec3::new(1.0, 2.0, 3.0),
                        rotation: Quat::IDENTITY,
                        scale: Vec3::ONE,
                    },
                    ProposalOpWire::PatchBitmask {
                        entity,
                        component: "nara.RenderLayers".to_owned(),
                        field_path: "bits".to_owned(),
                        set_bits: vec![2],
                        clear_bits: vec![0],
                    },
                ],
                verify_badges: Some(VerifyBadgesWire {
                    navmesh_reachable: Some(true),
                    floating_count: Some(0),
                    penetration_count: Some(0),
                    draw_call_delta: Some(1),
                }),
                summary: Some("place lamp".to_owned()),
            },
        };
        let encoded = serde_json::to_string(&request).unwrap();
        let decoded: EditorControlRequest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, request);
    }
}
