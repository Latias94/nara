//! Shared wire DTOs for the user-private Editor Control IPC and AI proposal layer.
//!
//! Kept in `nara_dev_protocol` so both `nara_project` (headless CLI / `nara mcp serve`) and
//! `nara_editor_core` (editor session & `spatial_ai`) share one wire contract without
//! introducing a `nara_project -> nara_editor_core` dependency cycle.
//!
//! Transport security contract:
//! - Prefer user-private Unix domain sockets in a `0700` user runtime directory when the address
//!   fits within `sockaddr_un`.
//! - On Windows and long Unix paths, store endpoint records in a user-private directory with
//!   owner-only permissions / protected DACL, perform mutual authentication over loopback IPv4 TCP
//!   bound to `(workspace_hash, owner_nonce, boot_epoch)`, publish atomically, and clean up
//!   conditionally by owner.
//! - Supervised Play's 1:1 `NDC1` dev channel remains owned exclusively by the supervisor;
//!   proxies forward `PlayEpochFence` and preserve `UnknownOutcome` receipts across Play restarts.

#[cfg(all(
    feature = "editor-ipc-transport",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub mod transport;

use std::collections::BTreeMap;

use nara_core::{AssetId, DocumentId, EntityUuid, Quat, Vec3};

/// Environment variable naming the absolute parent directory for Editor Control IPC sockets
/// and endpoint discovery records.
pub use nara_core::paths::EDITOR_IPC_DIR_ENV;

/// Resolves the runtime parent directory for an editor host (`NARA_EDITOR_IPC_DIR` ->
/// `XDG_RUNTIME_DIR` -> `std::env::temp_dir()`).
///
/// Non-empty relative values in `NARA_EDITOR_IPC_DIR` are preserved (matching
/// [`explicit_client_runtime_dir`]) so host and lease callers reject them explicitly instead of
/// silently falling back to `XDG_RUNTIME_DIR` or `temp_dir()`.
#[cfg(any(unix, windows))]
#[must_use]
pub fn default_host_runtime_dir() -> std::path::PathBuf {
    resolve_host_runtime_dir(
        explicit_client_runtime_dir(None),
        nara_core::paths::editor_ipc_dir(),
    )
}

#[cfg(any(unix, windows))]
fn resolve_host_runtime_dir(
    explicit_env: Option<std::path::PathBuf>,
    fallback: Option<std::path::PathBuf>,
) -> std::path::PathBuf {
    explicit_env.or(fallback).unwrap_or_else(std::env::temp_dir)
}

/// Resolves the runtime parent directory for an attaching client (such as `nara mcp serve`).
///
/// Intentionally does **not** fall back to `XDG_RUNTIME_DIR` or `std::env::temp_dir()` so
/// headless clients only connect to an explicitly targeted runtime directory. Empty values are
/// treated as unset; non-empty relative paths are preserved so callers can reject them explicitly.
#[cfg(any(unix, windows))]
#[must_use]
pub fn explicit_client_runtime_dir(
    explicit: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    if let Some(path) = explicit {
        return (!path.as_os_str().is_empty()).then(|| path.to_path_buf());
    }
    std::env::var_os(EDITOR_IPC_DIR_ENV)
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
}

/// Wire protocol version for Editor Control IPC with unified spatial proposals.
pub const EDITOR_IPC_PROTOCOL_VERSION: u32 = 1;
/// Maximum encoded frame body size, excluding the length prefix.
pub const MAX_EDITOR_IPC_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Maximum UTF-8 byte length of the live snapshot before escaping it into a reply frame.
pub const MAX_LIVE_SNAPSHOT_BYTES: u32 = 2 * 1024 * 1024;
/// Maximum operations in a proposal.
pub const MAX_PROPOSAL_OPS: usize = 4_096;
/// Maximum total entries across both proposal revision maps.
pub const MAX_PROPOSAL_ENTITY_REVS: usize = 16_384;
/// Maximum UTF-8 byte length of a proposal ID.
pub const MAX_PROPOSAL_ID_BYTES: usize = 128;
/// Maximum number of project-relative paths in a single authoring write-lease request.
pub const MAX_AUTHORING_LEASE_PATHS: usize = 256;
/// Maximum TTL (ms) granted to an external authoring write lease.
pub const MAX_AUTHORING_LEASE_TTL_MS: u64 = 60_000;
/// Default page size for `QueryPrefabProvenance`.
pub const DEFAULT_PREFAB_PROVENANCE_LIMIT: u32 = 64;
/// Maximum page size for `QueryPrefabProvenance`.
pub const MAX_PREFAB_PROVENANCE_LIMIT: u32 = 256;
/// Maximum encoded reply bytes for `QueryPrefabProvenance` (kept well below the 4 MiB IPC frame limit).
pub const MAX_PREFAB_PROVENANCE_BYTES: u32 = MAX_LIVE_SNAPSHOT_BYTES;

/// Edge kind in a prefab inheritance or nested mount chain.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PrefabEdgeKindWire {
    Variant,
    Mount,
}

/// Directed edge inside a shared prefab provenance chain table.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct PrefabGraphEdgeWire {
    pub from: AssetId,
    pub to: AssetId,
    pub kind: PrefabEdgeKindWire,
}

/// One layer's contribution to an expanded component field.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FieldLayerContributionWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset: Option<AssetId>,
    pub kind: PrefabEdgeKindWire,
    pub address: String,
    pub overridden: bool,
}

/// Field-level provenance stack for one component on an expanded entity.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ComponentProvenanceWire {
    pub fields: BTreeMap<String, Vec<FieldLayerContributionWire>>,
}

/// Compact or field-level prefab provenance entry for one expanded entity.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EntityPrefabProvenanceWire {
    pub entity: EntityUuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefab_root: Option<EntityUuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefab_asset: Option<AssetId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub child_path: Vec<EntityUuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefab_chain_id: Option<u32>,
    #[serde(default)]
    pub override_count: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub field_provenance: BTreeMap<String, ComponentProvenanceWire>,
}

impl EntityPrefabProvenanceWire {
    /// Exact serialized JSON byte length of this single entity entry for O(N) pagination.
    #[must_use]
    pub fn encoded_json_bytes(&self) -> usize {
        serde_json::to_vec(self).map_or(usize::MAX, |bytes| bytes.len())
    }
}

/// Focused provenance query routed over Editor Control IPC (and headless MCP inspection).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QueryPrefabProvenanceWire {
    pub document_id: DocumentId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity: Option<EntityUuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    #[serde(default)]
    pub include_field_provenance: bool,
    #[serde(default)]
    pub cursor: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u32>,
}

impl QueryPrefabProvenanceWire {
    pub fn validate_bounds(&self) -> Result<(u32, u32), EditorIpcErrorCode> {
        let limit = self.limit.unwrap_or(DEFAULT_PREFAB_PROVENANCE_LIMIT);
        let max_bytes = self.max_bytes.unwrap_or(64 * 1024);
        if limit == 0 || max_bytes < 256 {
            return Err(EditorIpcErrorCode::InvalidRequest);
        }
        if limit > MAX_PREFAB_PROVENANCE_LIMIT || max_bytes > MAX_PREFAB_PROVENANCE_BYTES {
            return Err(EditorIpcErrorCode::PayloadTooLarge);
        }
        Ok((limit, max_bytes))
    }
}

/// Bounded paginated reply for [`EditorControlRequest::QueryPrefabProvenance`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PrefabProvenanceReplyWire {
    pub document_id: DocumentId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prefab_chains: Vec<Vec<PrefabGraphEdgeWire>>,
    pub entities: Vec<EntityPrefabProvenanceWire>,
    pub total_entities: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<u32>,
    #[serde(default)]
    pub truncated: bool,
}

impl PrefabProvenanceReplyWire {
    /// Exact serialized JSON byte length of this reply payload for strict IPC budget capping.
    #[must_use]
    pub fn encoded_json_bytes(&self) -> usize {
        serde_json::to_vec(self).map_or(usize::MAX, |bytes| bytes.len())
    }

    /// Exact serialized JSON byte length of one chain entry for O(N) incremental budget tracking.
    #[must_use]
    pub fn encoded_chain_json_bytes(chain: &[PrefabGraphEdgeWire]) -> usize {
        serde_json::to_vec(chain).map_or(usize::MAX, |bytes| bytes.len())
    }
}

/// Reason an active editor session blocks an external authoring write lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthoringConflictKind {
    /// An open editor tab has unsaved changes to this file or its paired asset.
    DirtyTab,
    /// An Inspector control currently holds an uncommitted draft edit for this document.
    InspectorDraft,
    /// An open document has active Undo/Redo history conflicting with an external rewrite.
    UndoHistoryConflict,
    /// A generated Rust source (`src/generated/*.rs`) conflicts with active editor state.
    GeneratedSourceOpen,
    /// Another external client currently holds an active authoring write lease on this path.
    ActiveWriteLease,
}

/// Structured conflict returned when an editor refuses an external authoring write lease.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AuthoringConflictWire {
    pub path: String,
    pub kind: AuthoringConflictKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_id: Option<DocumentId>,
    pub detail: String,
}

/// User-private transport endpoint advertised by an editor host.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EditorIpcTransport {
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

/// The host answers with the second token half and echoes the authenticated endpoint identity.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EditorIpcHandshakeAck {
    pub protocol_version: u32,
    pub workspace_hash: String,
    pub owner_nonce: String,
    pub boot_epoch: u64,
    pub half_token_hex: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditorIpcErrorCode {
    ProtocolMismatch,
    AuthFailed,
    InvalidFrame,
    PayloadTooLarge,
    InvalidRequest,
    NotFound,
    Conflict,
    PlayInactive,
    FenceMismatch,
    UnknownOutcome,
    Internal,
}

/// Sample phases shared with the supervised Play runtime bridge (`SamplePhase`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaySamplePhaseWire {
    PreFixed,
    PostFixed,
    Paused,
    PostPresent,
}

/// Complete supervised Play sample stamp returned by the editor proxy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlayEpochFence {
    pub session_epoch: u64,
    pub control_gen: u64,
    pub fixed_tick: u64,
    pub sample_phase: PlaySamplePhaseWire,
}

/// Summary of deterministic verification checks attached to a proposal before human review.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VerifyBadgesWire {
    /// The badges apply only while the current scene revision equals this revision.
    pub verified_scene_rev: Option<String>,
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
    /// Updates an entity's local-space `Transform`.
    SetTransform {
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

impl SubmitProposalWire {
    /// Checks proposal-specific limits after the transport has enforced the frame size.
    ///
    /// A proposal requires a nonempty ID, finite translation and scale, and a unit rotation
    /// quaternion. Exceeding a size cap returns [`EditorIpcErrorCode::PayloadTooLarge`].
    /// The two revision maps share one entry budget.
    pub fn validate_bounds(&self) -> Result<(), EditorIpcErrorCode> {
        if self.proposal_id.is_empty() {
            return Err(EditorIpcErrorCode::InvalidRequest);
        }
        if self.proposal_id.len() > MAX_PROPOSAL_ID_BYTES
            || self.ops.len() > MAX_PROPOSAL_OPS
            || self
                .expected_entity_revs
                .len()
                .saturating_add(self.spatial_read_revs.len())
                > MAX_PROPOSAL_ENTITY_REVS
        {
            return Err(EditorIpcErrorCode::PayloadTooLarge);
        }
        for op in &self.ops {
            if let ProposalOpWire::SetTransform {
                translation,
                rotation,
                scale,
                ..
            } = op
                && !(translation.is_finite() && rotation.is_normalized() && scale.is_finite())
            {
                return Err(EditorIpcErrorCode::InvalidRequest);
            }
        }
        Ok(())
    }

    /// Lowercase BLAKE3-256 of the versioned proposal payload.
    ///
    /// Validate bounds before comparing digests. `proposal_id` is the lookup key. When the key
    /// exists, a matching digest preserves its recorded state and any other digest is a
    /// [`EditorIpcErrorCode::Conflict`]. Maps are ordered by UUID or string and sequences keep
    /// their supplied order. RON strings are hashed as sent. Both signs of zero hash identically.
    #[must_use]
    pub fn canonical_digest(&self) -> String {
        let mut payload = ProposalPayload(b"nara.editor-ipc.proposal.v1\0".to_vec());
        payload
            .0
            .extend_from_slice(self.document_id.as_uuid().as_bytes());
        payload.text(&self.base_scene_rev);
        payload.revisions(&self.expected_entity_revs);
        payload.revisions(&self.spatial_read_revs);
        payload.count(self.ops.len());
        for op in &self.ops {
            payload.operation(op);
        }
        payload.option(self.summary.as_deref(), ProposalPayload::text);
        payload.option(self.verify_badges.as_ref(), |payload, badges| {
            payload.option(badges.verified_scene_rev.as_deref(), ProposalPayload::text);
            payload.option(badges.navmesh_reachable, |payload, value| {
                payload.0.push(u8::from(value));
            });
            payload.option(badges.floating_count, |payload, value| {
                payload.0.extend_from_slice(&value.to_le_bytes());
            });
            payload.option(badges.penetration_count, |payload, value| {
                payload.0.extend_from_slice(&value.to_le_bytes());
            });
            payload.option(badges.draw_call_delta, |payload, value| {
                payload.0.extend_from_slice(&value.to_le_bytes());
            });
        });
        blake3::hash(&payload.0).to_hex().to_string()
    }
}

// Counts and length prefixes are little-endian u64. IDs use canonical UUID bytes and the
// operation and option tags are u8. This byte layout is independent of the transport serializer.
struct ProposalPayload(Vec<u8>);

impl ProposalPayload {
    fn count(&mut self, count: usize) {
        self.0.extend_from_slice(&(count as u64).to_le_bytes());
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.count(bytes.len());
        self.0.extend_from_slice(bytes);
    }

    fn text(&mut self, text: &str) {
        self.bytes(text.as_bytes());
    }

    fn entity(&mut self, entity: EntityUuid) {
        self.0.extend_from_slice(entity.as_uuid().as_bytes());
    }

    fn option<T>(&mut self, value: Option<T>, write: impl FnOnce(&mut Self, T)) {
        self.0.push(u8::from(value.is_some()));
        if let Some(value) = value {
            write(self, value);
        }
    }

    fn revisions(&mut self, revisions: &BTreeMap<EntityUuid, String>) {
        self.count(revisions.len());
        for (&entity, rev) in revisions {
            self.entity(entity);
            self.text(rev);
        }
    }

    fn operation_target(&mut self, tag: u8, entity: EntityUuid) {
        self.0.push(tag);
        self.entity(entity);
    }

    fn operation(&mut self, op: &ProposalOpWire) {
        match op {
            ProposalOpWire::SetField {
                entity,
                component,
                field_path,
                value_ron,
            } => {
                self.operation_target(0, *entity);
                self.text(component);
                self.text(field_path);
                self.text(value_ron);
            }
            ProposalOpWire::SetTransform {
                entity,
                translation,
                rotation,
                scale,
            } => {
                self.operation_target(1, *entity);
                for value in translation
                    .to_array()
                    .into_iter()
                    .chain(rotation.to_array())
                    .chain(scale.to_array())
                {
                    let bits = if value == 0.0 { 0 } else { value.to_bits() };
                    self.0.extend_from_slice(&bits.to_le_bytes());
                }
            }
            ProposalOpWire::CreateEntity {
                entity,
                parent,
                name,
                components_ron,
            } => {
                self.operation_target(2, *entity);
                self.option(*parent, Self::entity);
                self.option(name.as_deref(), Self::text);
                self.count(components_ron.len());
                for (component, value) in components_ron {
                    self.text(component);
                    self.text(value);
                }
            }
            ProposalOpWire::DeleteEntity { entity } => self.operation_target(3, *entity),
            ProposalOpWire::PatchBitmask {
                entity,
                component,
                field_path,
                set_bits,
                clear_bits,
            } => {
                self.operation_target(4, *entity);
                self.text(component);
                self.text(field_path);
                self.bytes(set_bits);
                self.bytes(clear_bits);
            }
            ProposalOpWire::PatchSet {
                entity,
                component,
                field_path,
                add,
                remove,
            } => {
                self.operation_target(5, *entity);
                self.text(component);
                self.text(field_path);
                for items in [add, remove] {
                    self.count(items.len());
                    for item in items {
                        self.text(item);
                    }
                }
            }
        }
    }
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

/// A control request and its client-supplied correlation ID.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EditorControlEnvelope {
    pub request_id: u64,
    pub request: EditorControlRequest,
}

/// A control reply that echoes the request's correlation ID.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EditorControlReply {
    pub request_id: u64,
    pub response: EditorControlResponse,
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
    /// The proxy checks each supplied field against the same sample before returning data.
    ReadLiveSnapshot {
        expected_play_epoch: Option<u64>,
        expected_control_gen: Option<u64>,
        expected_fixed_tick: Option<u64>,
        expected_sample_phase: Option<PlaySamplePhaseWire>,
        max_bytes: u32,
    },
    /// Requests an exclusive short-lived authoring write lease for project-relative paths.
    AcquireAuthoringLease {
        client_id: String,
        paths: Vec<String>,
        ttl_ms: u64,
    },
    /// Releases a previously granted authoring write lease early.
    ReleaseAuthoringLease {
        lease_id: String,
    },
    /// Queries compact or field-level prefab provenance for an open document.
    QueryPrefabProvenance {
        query: QueryPrefabProvenanceWire,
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
    AuthoringLeaseGranted {
        lease_id: String,
        expires_in_ms: u64,
        paths: Vec<String>,
    },
    AuthoringLeaseDenied {
        conflicts: Vec<AuthoringConflictWire>,
    },
    AuthoringLeaseReleased {
        lease_id: String,
        released: bool,
    },
    PrefabProvenance {
        reply: PrefabProvenanceReplyWire,
    },
    Error {
        code: EditorIpcErrorCode,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entity(value: u128) -> EntityUuid {
        EntityUuid::try_from_uuid(uuid::Uuid::from_u128(value)).unwrap()
    }

    fn proposal() -> SubmitProposalWire {
        let target = entity(1);
        let other = entity(2);
        SubmitProposalWire {
            proposal_id: "prop-01".to_owned(),
            document_id: DocumentId::try_from_uuid(uuid::Uuid::from_u128(6)).unwrap(),
            base_scene_rev: "scene-rev".to_owned(),
            expected_entity_revs: BTreeMap::from([
                (target, "a".to_owned()),
                (other, "b".to_owned()),
            ]),
            spatial_read_revs: BTreeMap::from([
                (target, "a".to_owned()),
                (entity(3), "c".to_owned()),
            ]),
            ops: vec![
                ProposalOpWire::SetField {
                    entity: target,
                    component: "game.Door".to_owned(),
                    field_path: "open".to_owned(),
                    value_ron: "true".to_owned(),
                },
                ProposalOpWire::SetTransform {
                    entity: target,
                    translation: Vec3::new(0.0, 2.0, 3.0),
                    rotation: Quat::IDENTITY,
                    scale: Vec3::ONE,
                },
                ProposalOpWire::CreateEntity {
                    entity: other,
                    parent: Some(target),
                    name: Some("lamp".to_owned()),
                    components_ron: BTreeMap::from([
                        ("game.Light".to_owned(), "(on:true)".to_owned()),
                        ("game.Tags".to_owned(), "[]".to_owned()),
                    ]),
                },
                ProposalOpWire::DeleteEntity { entity: entity(3) },
                ProposalOpWire::PatchBitmask {
                    entity: target,
                    component: "nara.RenderLayers".to_owned(),
                    field_path: "bits".to_owned(),
                    set_bits: vec![2],
                    clear_bits: vec![0],
                },
                ProposalOpWire::PatchSet {
                    entity: target,
                    component: "game.Tags".to_owned(),
                    field_path: "labels".to_owned(),
                    add: vec!["lit".to_owned()],
                    remove: vec!["dark".to_owned()],
                },
            ],
            verify_badges: Some(VerifyBadgesWire {
                verified_scene_rev: Some("scene-rev".to_owned()),
                navmesh_reachable: Some(true),
                floating_count: Some(0),
                penetration_count: Some(0),
                draw_call_delta: Some(1),
            }),
            summary: Some("place lamp".to_owned()),
        }
    }

    fn round_trip<T>(value: &T) -> String
    where
        T: serde::Serialize + serde::de::DeserializeOwned + std::fmt::Debug + PartialEq,
    {
        let encoded = serde_json::to_string(value).unwrap();
        assert_eq!(&serde_json::from_str::<T>(&encoded).unwrap(), value);
        encoded
    }

    #[test]
    fn endpoint_transports_and_both_handshake_frames_round_trip() {
        for transport in [
            EditorIpcTransport::UnixSocket {
                path: "nara-test.sock".to_owned(),
            },
            EditorIpcTransport::LoopbackTcp { port: 4242 },
        ] {
            round_trip(&EditorIpcEndpointRecord {
                protocol_version: EDITOR_IPC_PROTOCOL_VERSION,
                workspace_hash: "00".repeat(32),
                owner_nonce: "owner-a".to_owned(),
                boot_epoch: 7,
                transport,
            });
        }
        let handshake = EditorIpcHandshake {
            protocol_version: EDITOR_IPC_PROTOCOL_VERSION,
            workspace_hash: "00".repeat(32),
            owner_nonce: "owner-a".to_owned(),
            boot_epoch: 7,
            half_token_hex: "ab".repeat(16),
        };
        round_trip(&handshake);
        round_trip(&EditorIpcHandshakeAck {
            protocol_version: handshake.protocol_version,
            workspace_hash: handshake.workspace_hash,
            owner_nonce: handshake.owner_nonce,
            boot_epoch: handshake.boot_epoch,
            half_token_hex: "cd".repeat(16),
        });
    }

    #[test]
    fn requests_and_proposal_operations_round_trip() {
        for request in [
            EditorControlRequest::Ping,
            EditorControlRequest::GetPlayStatus,
            EditorControlRequest::SubmitProposal {
                proposal: proposal(),
            },
            EditorControlRequest::GetProposalStatus {
                proposal_id: "prop-01".to_owned(),
            },
        ] {
            round_trip(&EditorControlEnvelope {
                request_id: 11,
                request,
            });
        }
    }

    #[test]
    fn transform_proposal_uses_the_v1_wire_tag_and_trs_fields() {
        let proposal = proposal();
        let target = entity(1);
        let mut value = serde_json::to_value(&proposal.ops[1]).unwrap();
        assert_eq!(
            value,
            json!({
                "op": "set_transform",
                "entity": target,
                "translation": [0.0, 2.0, 3.0],
                "rotation": [0.0, 0.0, 0.0, 1.0],
                "scale": [1.0, 1.0, 1.0],
            })
        );
        for retired_tag in ["set_transform2d", "set_transform3d"] {
            value["op"] = json!(retired_tag);
            assert!(serde_json::from_value::<ProposalOpWire>(value.clone()).is_err());
        }
    }

    #[test]
    fn live_snapshot_read_round_trips_all_fence_checks() {
        let request = EditorControlEnvelope {
            request_id: 5,
            request: EditorControlRequest::ReadLiveSnapshot {
                expected_play_epoch: Some(7),
                expected_control_gen: Some(3),
                expected_fixed_tick: Some(15),
                expected_sample_phase: Some(PlaySamplePhaseWire::PostFixed),
                max_bytes: MAX_LIVE_SNAPSHOT_BYTES,
            },
        };
        let encoded = round_trip(&request);
        assert!(encoded.contains(r#""expected_sample_phase":"post_fixed""#));
        let no_fence = r#"{"type":"read_live_snapshot","max_bytes":200}"#;
        assert_eq!(
            serde_json::from_str::<EditorControlRequest>(no_fence).unwrap(),
            EditorControlRequest::ReadLiveSnapshot {
                expected_play_epoch: None,
                expected_control_gen: None,
                expected_fixed_tick: None,
                expected_sample_phase: None,
                max_bytes: 200,
            },
        );
    }

    #[test]
    fn replies_and_their_typed_variants_round_trip() {
        let reply = |response| {
            round_trip(&EditorControlReply {
                request_id: 5,
                response,
            })
        };
        reply(EditorControlResponse::Pong {
            boot_epoch: 9,
            protocol_version: EDITOR_IPC_PROTOCOL_VERSION,
        });
        reply(EditorControlResponse::PlayStatus {
            active: false,
            fence: None,
        });
        for (sample_phase, tag) in [
            (PlaySamplePhaseWire::PreFixed, "pre_fixed"),
            (PlaySamplePhaseWire::PostFixed, "post_fixed"),
            (PlaySamplePhaseWire::Paused, "paused"),
            (PlaySamplePhaseWire::PostPresent, "post_present"),
        ] {
            assert_eq!(round_trip(&sample_phase), format!("\"{tag}\""));
            let fence = PlayEpochFence {
                session_epoch: 7,
                control_gen: 3,
                fixed_tick: 15,
                sample_phase,
            };
            reply(EditorControlResponse::PlayStatus {
                active: true,
                fence: Some(fence),
            });
            reply(EditorControlResponse::LiveSnapshot {
                fence,
                payload_json: "{}".to_owned(),
            });
        }
        for (state, tag) in [
            (ProposalStateWire::Pending, "pending"),
            (ProposalStateWire::DeferredByLease, "deferred_by_lease"),
            (ProposalStateWire::AutoMergeable, "auto_mergeable"),
            (ProposalStateWire::Conflict, "conflict"),
            (ProposalStateWire::Accepted, "accepted"),
            (ProposalStateWire::Rejected, "rejected"),
            (ProposalStateWire::Stale, "stale"),
        ] {
            assert_eq!(round_trip(&state), format!("\"{tag}\""));
            reply(EditorControlResponse::ProposalStatus {
                proposal_id: "prop-01".to_owned(),
                state,
                conflict_entities: vec![entity(1)],
                message: Some("latest status".to_owned()),
            });
        }
        for (code, tag) in [
            (EditorIpcErrorCode::ProtocolMismatch, "protocol_mismatch"),
            (EditorIpcErrorCode::AuthFailed, "auth_failed"),
            (EditorIpcErrorCode::InvalidFrame, "invalid_frame"),
            (EditorIpcErrorCode::PayloadTooLarge, "payload_too_large"),
            (EditorIpcErrorCode::InvalidRequest, "invalid_request"),
            (EditorIpcErrorCode::NotFound, "not_found"),
            (EditorIpcErrorCode::Conflict, "conflict"),
            (EditorIpcErrorCode::PlayInactive, "play_inactive"),
            (EditorIpcErrorCode::FenceMismatch, "fence_mismatch"),
            (EditorIpcErrorCode::UnknownOutcome, "unknown_outcome"),
            (EditorIpcErrorCode::Internal, "internal"),
        ] {
            let encoded = reply(EditorControlResponse::Error {
                code,
                message: "error".to_owned(),
            });
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&encoded).unwrap()["response"]["code"],
                tag
            );
        }
    }

    #[test]
    fn decisions_round_trip_as_local_review_data() {
        let proposal_id = "prop-01".to_owned();
        for decision in [
            ProposalDecisionWire::AcceptAll {
                proposal_id: proposal_id.clone(),
            },
            ProposalDecisionWire::AcceptSubset {
                proposal_id: proposal_id.clone(),
                accepted_entities: vec![entity(1)],
            },
            ProposalDecisionWire::PromoteToGizmo {
                proposal_id: proposal_id.clone(),
                entity: entity(1),
            },
            ProposalDecisionWire::Reject { proposal_id },
        ] {
            let encoded = round_trip(&decision);
            assert!(serde_json::from_str::<EditorControlRequest>(&encoded).is_err());
        }
    }

    #[test]
    fn digest_is_stable_across_round_trip_map_order_and_signed_zero() {
        let original = proposal();
        let digest = original.canonical_digest();
        assert_eq!(
            digest,
            "95964bed09cb93ef369462d95b7c7148a43e22489f4f5b1fd2e0dd22c17291fc"
        );
        let mut reordered: SubmitProposalWire =
            serde_json::from_str(&round_trip(&original)).unwrap();
        reordered.expected_entity_revs = original
            .expected_entity_revs
            .iter()
            .rev()
            .map(|(&id, rev)| (id, rev.clone()))
            .collect();
        reordered.spatial_read_revs = original
            .spatial_read_revs
            .iter()
            .rev()
            .map(|(&id, rev)| (id, rev.clone()))
            .collect();
        let ProposalOpWire::SetTransform { translation, .. } = &mut reordered.ops[1] else {
            panic!("expected a transform in the fixture");
        };
        translation.x = -0.0;
        reordered.proposal_id = "another-key".to_owned();
        assert_eq!(reordered.canonical_digest(), digest);
        reordered.ops.swap(0, 1);
        assert_ne!(reordered.canonical_digest(), digest);
    }

    #[test]
    fn digest_covers_proposal_payload_fields() {
        let original = proposal();
        let digest = original.canonical_digest();
        let value = serde_json::to_value(&original).unwrap();
        let other = entity(8);
        for (path, replacement) in [
            ("/document_id", json!(other)),
            ("/base_scene_rev", json!("new-scene")),
            (
                "/expected_entity_revs",
                json!({ (entity(1).to_string()): "a", (entity(2).to_string()): "new" }),
            ),
            (
                "/spatial_read_revs",
                json!({ (entity(1).to_string()): "a", (entity(3).to_string()): "new" }),
            ),
            ("/ops/0/entity", json!(other)),
            ("/ops/0/component", json!("game.Window")),
            ("/ops/0/field_path", json!("locked")),
            ("/ops/0/value_ron", json!("false")),
            ("/ops/1/entity", json!(other)),
            ("/ops/1/translation/0", json!(1.0)),
            ("/ops/1/rotation/3", json!(0.9)),
            ("/ops/1/scale/2", json!(2.0)),
            ("/ops/2/entity", json!(other)),
            ("/ops/2/parent", json!(null)),
            ("/ops/2/name", json!(null)),
            ("/ops/2/components_ron/game.Light", json!("(on:false)")),
            ("/ops/3/entity", json!(other)),
            ("/ops/4/entity", json!(other)),
            ("/ops/4/component", json!("game.Mask")),
            ("/ops/4/field_path", json!("other_bits")),
            ("/ops/4/set_bits/0", json!(3)),
            ("/ops/4/clear_bits/0", json!(1)),
            ("/ops/5/entity", json!(other)),
            ("/ops/5/component", json!("game.Flags")),
            ("/ops/5/field_path", json!("names")),
            ("/ops/5/add/0", json!("bright")),
            ("/ops/5/remove/0", json!("dim")),
            ("/summary", json!(null)),
            ("/verify_badges", json!(null)),
            ("/verify_badges/verified_scene_rev", json!("new-scene")),
            ("/verify_badges/navmesh_reachable", json!(false)),
            ("/verify_badges/floating_count", json!(1)),
            ("/verify_badges/penetration_count", json!(1)),
            ("/verify_badges/draw_call_delta", json!(-1)),
        ] {
            let mut changed = value.clone();
            *changed.pointer_mut(path).unwrap() = replacement;
            let changed: SubmitProposalWire = serde_json::from_value(changed).unwrap();
            assert_ne!(changed.canonical_digest(), digest, "{path}");
        }
    }

    #[test]
    fn proposal_size_bounds_use_utf8_bytes_and_one_revision_budget() {
        use EditorIpcErrorCode::{InvalidRequest, PayloadTooLarge};

        let mut proposal = proposal();
        proposal.proposal_id.clear();
        assert_eq!(proposal.validate_bounds(), Err(InvalidRequest));
        proposal.proposal_id = "é".repeat(MAX_PROPOSAL_ID_BYTES / 2);
        assert_eq!(proposal.validate_bounds(), Ok(()));
        proposal.proposal_id.push('a');
        assert_eq!(proposal.validate_bounds(), Err(PayloadTooLarge));
        proposal.proposal_id.pop();

        proposal.ops.resize(
            MAX_PROPOSAL_OPS,
            ProposalOpWire::DeleteEntity { entity: entity(1) },
        );
        assert_eq!(proposal.validate_bounds(), Ok(()));
        proposal
            .ops
            .push(ProposalOpWire::DeleteEntity { entity: entity(1) });
        assert_eq!(proposal.validate_bounds(), Err(PayloadTooLarge));
        proposal.ops.pop();

        proposal.expected_entity_revs = (1..=(MAX_PROPOSAL_ENTITY_REVS as u128 - 1))
            .map(|id| (entity(id), "rev".to_owned()))
            .collect();
        proposal.spatial_read_revs = BTreeMap::from([(entity(1), "rev".to_owned())]);
        assert_eq!(proposal.validate_bounds(), Ok(()));
        proposal
            .spatial_read_revs
            .insert(entity(2), "rev".to_owned());
        assert_eq!(proposal.validate_bounds(), Err(PayloadTooLarge));
    }

    #[test]
    fn all_transform_fields_must_be_finite() {
        let mut proposal = proposal();
        for (translation, rotation, scale) in [
            (Vec3::splat(f32::NAN), Quat::IDENTITY, Vec3::ONE),
            (
                Vec3::ZERO,
                Quat::from_xyzw(0.0, 0.0, f32::INFINITY, 1.0),
                Vec3::ONE,
            ),
            (Vec3::ZERO, Quat::IDENTITY, Vec3::splat(f32::NEG_INFINITY)),
        ] {
            proposal.ops[1] = ProposalOpWire::SetTransform {
                entity: entity(1),
                translation,
                rotation,
                scale,
            };
            assert_eq!(
                proposal.validate_bounds(),
                Err(EditorIpcErrorCode::InvalidRequest)
            );
        }
    }

    #[test]
    fn transform_requires_unit_rotation_and_allows_signed_or_zero_scale() {
        let mut proposal = proposal();
        for (rotation, expected) in [
            (
                Quat::from_xyzw(0.0, 0.0, 0.0, 0.0),
                Err(EditorIpcErrorCode::InvalidRequest),
            ),
            (
                Quat::from_xyzw(0.0, 0.0, 0.0, 2.0),
                Err(EditorIpcErrorCode::InvalidRequest),
            ),
            (-Quat::from_rotation_y(0.7), Ok(())),
        ] {
            proposal.ops[1] = ProposalOpWire::SetTransform {
                entity: entity(1),
                translation: Vec3::new(1.0, 2.0, 3.0),
                rotation,
                scale: Vec3::new(0.0, -2.0, 3.0),
            };
            assert_eq!(proposal.validate_bounds(), expected);
        }
    }

    #[test]
    fn blake3_matches_reference_at_block_and_tree_boundaries() {
        for (len, expected) in [
            (
                0,
                "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
            ),
            (
                64,
                "4eed7141ea4a5cd4b788606bd23f46e212af9cacebacdc7d1f4c6dc7f2511b98",
            ),
            (
                65,
                "de1e5fa0be70df6d2be8fffd0e99ceaa8eb6e8c93a63f2d8d1c30ecb6b263dee",
            ),
            (
                1024,
                "42214739f095a406f3fc83deb889744ac00df831c10daa55189b5d121c855af7",
            ),
            (
                1025,
                "d00278ae47eb27b34faecf67b4fe263f82d5412916c1ffd97c8cb7fb814b8444",
            ),
            (
                2048,
                "e776b6028c7cd22a4d0ba182a8bf62205d2ef576467e838ed6f2529b85fba24a",
            ),
            (
                3073,
                "7124b49501012f81cc7f11ca069ec9226cecb8a2c850cfe644e327d22d3e1cd3",
            ),
        ] {
            let input: Vec<_> = (0..len).map(|i| (i % 251) as u8).collect();
            assert_eq!(
                blake3::hash(&input).to_hex().as_str(),
                expected,
                "input length {len}"
            );
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn host_and_client_runtime_dir_helpers_agree_on_env_and_validation() {
        use std::path::Path;

        assert_eq!(EDITOR_IPC_DIR_ENV, nara_core::paths::EDITOR_IPC_DIR_ENV);
        assert_eq!(
            Some(default_host_runtime_dir()),
            nara_core::paths::editor_ipc_dir()
        );
        assert!(default_host_runtime_dir().is_absolute());
        assert_eq!(explicit_client_runtime_dir(Some(Path::new(""))), None);
        assert_eq!(
            explicit_client_runtime_dir(Some(Path::new("relative/ipc"))),
            Some(std::path::PathBuf::from("relative/ipc"))
        );
        let temp = std::env::temp_dir();
        assert_eq!(explicit_client_runtime_dir(Some(&temp)), Some(temp.clone()));
        assert_eq!(
            resolve_host_runtime_dir(
                Some(std::path::PathBuf::from("relative/ipc")),
                Some(temp.clone()),
            ),
            std::path::PathBuf::from("relative/ipc")
        );
        assert_eq!(resolve_host_runtime_dir(None, Some(temp.clone())), temp);
    }
}
