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
        let mut payload = ProposalPayload(blake3::Hasher::new());
        payload.0.update(b"nara.editor-ipc.proposal.v1\0");
        payload.0.update(self.document_id.as_uuid().as_bytes());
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
                payload.0.update(&[u8::from(value)]);
            });
            payload.option(badges.floating_count, |payload, value| {
                payload.0.update(&value.to_le_bytes());
            });
            payload.option(badges.penetration_count, |payload, value| {
                payload.0.update(&value.to_le_bytes());
            });
            payload.option(badges.draw_call_delta, |payload, value| {
                payload.0.update(&value.to_le_bytes());
            });
        });
        payload.0.finalize().to_hex().to_string()
    }
}

// Counts and length prefixes are little-endian u64. IDs use canonical UUID bytes and the
// operation and option tags are u8. This byte layout is independent of the transport serializer.
struct ProposalPayload(blake3::Hasher);

impl ProposalPayload {
    fn count(&mut self, count: usize) {
        self.0.update(&(count as u64).to_le_bytes());
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.count(bytes.len());
        self.0.update(bytes);
    }

    fn text(&mut self, text: &str) {
        self.bytes(text.as_bytes());
    }

    fn entity(&mut self, entity: EntityUuid) {
        self.0.update(entity.as_uuid().as_bytes());
    }

    fn option<T>(&mut self, value: Option<T>, write: impl FnOnce(&mut Self, T)) {
        self.0.update(&[u8::from(value.is_some())]);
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
        self.0.update(&[tag]);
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
                    self.0.update(&bits.to_le_bytes());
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
mod tests;
