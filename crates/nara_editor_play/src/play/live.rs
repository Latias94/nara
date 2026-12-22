use std::{
    collections::{BTreeMap, VecDeque},
    process::ExitStatus,
    time::Instant,
};

use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_reflect::{
    ActionDescriptor, ComponentFieldPath, ComponentSchemaCatalog, ComponentTypeId, ComponentValue,
    RuntimeComponentCapability,
};
#[cfg(feature = "authoring")]
use nara_scene::authoring::SceneEntity;
use nara_scene::authoring::{
    SceneDocument, SceneDocumentError,
    prefab::{PrefabError, PrefabOverrideError},
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::PlayError;
#[cfg(feature = "authoring")]
use nara_editor_core::EditorError;

mod baseline;
#[cfg(feature = "authoring")]
mod capture;
mod protocol;
mod review;
mod writes;

pub(super) use baseline::{attach_prefab_origins, prefab_origins};
pub use nara_scene::bridge::live::SpatialParent;
pub use protocol::PLAY_BRIDGE_PROTOCOL_VERSION;
use protocol::ReplyKind;
pub use writes::LiveWriteState;
pub(super) use writes::PendingWrites;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SamplePhase {
    PreFixed,
    PostFixed,
    Paused,
    PostPresent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LiveSampleStamp {
    pub session_epoch: u64,
    pub control_gen: u64,
    pub fixed_tick: u64,
    pub sample_phase: SamplePhase,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LiveFence {
    pub session_epoch: Option<u64>,
    pub control_gen: Option<u64>,
    pub fixed_tick: Option<u64>,
    pub sample_phase: Option<SamplePhase>,
}

impl From<LiveSampleStamp> for LiveFence {
    fn from(stamp: LiveSampleStamp) -> Self {
        Self {
            session_epoch: Some(stamp.session_epoch),
            control_gen: Some(stamp.control_gen),
            fixed_tick: Some(stamp.fixed_tick),
            sample_phase: Some(stamp.sample_phase),
        }
    }
}

/// A world-scoped SceneInstanceId on the wire. The supervisor never constructs an ECS instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LiveSceneInstanceId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct LiveEntityAddress {
    pub instance: LiveSceneInstanceId,
    pub entity: EntityUuid,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LiveFieldAddress {
    pub target: LiveEntityAddress,
    pub component: ComponentTypeId,
    pub path: ComponentFieldPath,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveFieldSample {
    pub stamp: LiveSampleStamp,
    pub field: LiveFieldAddress,
    /// Value in authoring coordinates, for Inspector display and Keep.
    pub value: ComponentValue,
    /// Only a direct read can supply a version for this exact path.
    pub field_version: Option<u64>,
    pub translation: Option<Box<TranslationSample>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TranslationSample {
    pub raw_value: ComponentValue,
    pub origin: Option<[f64; 3]>,
    pub spatial_parent: SpatialParent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayProvenance {
    pub session_epoch: u64,
    pub target: LiveEntityAddress,
}

/// The exact authored values used to launch Snapshot Play, including expanded prefab values.
/// Binding an instance does not replace or refresh any of those values.
#[derive(Debug, Clone)]
pub struct PlayBaselineSnapshot {
    scene: SceneDocument,
    entities: BTreeMap<EntityUuid, usize>,
    instance: Option<(u64, LiveSceneInstanceId)>,
    mounted_asset: Option<AssetId>,
    schemas: Option<ComponentSchemaCatalog>,
    #[cfg(feature = "authoring")]
    prefab_origins: BTreeMap<EntityUuid, PrefabOrigin>,
}

#[cfg(feature = "authoring")]
struct CompactScene<'a> {
    probe: SceneDocument,
    schemas: &'a ComponentSchemaCatalog,
    rows: BTreeMap<EntityUuid, &'a SceneEntity>,
    values: BTreeMap<EntityUuid, BTreeMap<ComponentTypeId, ComponentValue>>,
}

#[cfg(feature = "authoring")]
struct CaptureComparison<'a> {
    baseline: &'a PlayBaselineSnapshot,
    source: BTreeMap<EntityUuid, &'a SceneEntity>,
    origins: BTreeMap<EntityUuid, PrefabOrigin>,
    snapshot_values: CompactScene<'a>,
    current_values: CompactScene<'a>,
    unresolved_prefabs: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct PrefabOrigin {
    mount: EntityUuid,
    chain: Vec<(AssetId, EntityUuid)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveFieldDiff3Way {
    Unchanged,
    LiveOnlyChanged,
    AuthoringOnlyChanged,
    ConvergedSameValue,
    ConflictBothChanged,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CaptureResolution {
    #[default]
    PreserveAuthoring,
    OverwriteWithLive,
}

#[derive(Debug, Clone, PartialEq, Error)]
#[error("the authoring field differs from the Play baseline and the sampled live value")]
pub struct CaptureConflict {
    pub baseline: ComponentValue,
    pub live: ComponentValue,
    pub authoring: ComponentValue,
    pub stamp: LiveSampleStamp,
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("this sample does not belong to the Play baseline")]
    ProvenanceMismatch,
    #[error("the current document is not the document used for Play")]
    DocumentMismatch,
    #[error("the Play snapshot does not have an editable baseline for this field")]
    MissingBaselineField,
    #[error("the current authoring scene does not have the sampled field")]
    MissingAuthoringField,
    #[error("the sampled field uses a different or unavailable Schema")]
    StaleSchema,
    #[error("the sampled prefab mount has not been resolved")]
    UnresolvedPrefab,
    #[error(transparent)]
    FieldValue(#[from] PrefabOverrideError),
    #[error("the live value cannot be represented by the authoring scene: {0}")]
    Unsavable(#[from] SceneDocumentError),
    #[error("the prepared edit does not round-trip to the sampled live value")]
    RoundTripMismatch,
    #[error("live samples require an active Snapshot Play session")]
    LiveSamplesUnavailable,
    #[error(transparent)]
    Schema(#[from] nara_reflect::ComponentCodecError),
    #[error(transparent)]
    Prefab(#[from] PrefabError),
    #[error(transparent)]
    Conflict(Box<CaptureConflict>),
    #[cfg(feature = "authoring")]
    #[error(transparent)]
    Editor(#[from] EditorError),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum BatchCapturePolicy {
    #[default]
    FailOnAnyConflict,
    SkipConflicts,
    OverwriteConflicts,
    /// A conflict without a decision blocks the entire batch.
    PerField(BTreeMap<LiveFieldAddress, CaptureResolution>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct BatchCaptureConflict {
    pub field: LiveFieldAddress,
    pub values: CaptureConflict,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct BatchCaptureReport {
    pub captured_count: usize,
    pub skipped_conflicts: Vec<BatchCaptureConflict>,
    pub converged: Vec<LiveFieldAddress>,
    /// Samples that no longer correspond to an authoring field during post-Play review.
    pub detached: Vec<DetachedLiveField>,
}

#[derive(Debug, Error)]
#[error("live batch paths overlap: {ancestor:?}, {descendant:?}")]
pub struct OverlappingLiveFields {
    pub ancestor: LiveFieldAddress,
    pub descendant: LiveFieldAddress,
}

#[derive(Debug, Error)]
pub enum BatchCaptureError {
    #[error("duplicate live field at batch index {index}: {field:?}")]
    DuplicateField {
        index: usize,
        field: LiveFieldAddress,
    },
    #[error("invalid live field at batch index {index}: {source}")]
    InvalidSample {
        index: usize,
        field: LiveFieldAddress,
        #[source]
        source: Box<CaptureError>,
    },
    #[error("the batch has unresolved live field conflicts")]
    Conflicts(Vec<BatchCaptureConflict>),
    #[error(transparent)]
    OverlappingFields(Box<OverlappingLiveFields>),
    #[error("no retained sample for selection index {index}: {field:?}")]
    MissingSample {
        index: usize,
        field: LiveFieldAddress,
    },
    #[error(transparent)]
    Capture(#[from] CaptureError),
    #[cfg(feature = "authoring")]
    #[error(transparent)]
    Editor(#[from] EditorError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachedLiveReason {
    StaleSchema,
    UnresolvedPrefab,
    ProvenanceMismatch,
    MissingBaselineField,
    MissingAuthoringField,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedLiveField {
    pub field: LiveFieldAddress,
    pub reason: DetachedLiveReason,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PendingLiveChange {
    Changed {
        sample: LiveFieldSample,
        diff: LiveFieldDiff3Way,
        baseline: ComponentValue,
        authoring: ComponentValue,
    },
    Detached(DetachedLiveField),
}

/// The latest observed sample for each of at most this many distinct fields.
pub const LIVE_SAMPLE_CACHE_CAPACITY: usize = 4096;

/// Maximum approximate heap bytes retained across all cached live samples.
pub const LIVE_SAMPLE_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Default)]
pub(super) struct LiveSampleCache {
    samples: VecDeque<(LiveFieldSample, usize)>,
    total_bytes: usize,
    invalidations: VecDeque<(writes::WriteScope, LiveSampleStamp)>,
}

/// Retains the launch baseline and last observed runtime values after Snapshot Play ends.
#[derive(Debug)]
pub struct PostPlayReview {
    pub baseline: PlayBaselineSnapshot,
    pub exit_status: Option<ExitStatus>,
    pub ended_unexpectedly: bool,
    samples: LiveSampleCache,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveScene {
    pub instance: LiveSceneInstanceId,
    pub asset: AssetId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct LiveBridgeLimits {
    pub max_batch_ops: u32,
    pub max_page_size: u32,
    pub max_bulk_transforms: u32,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct LiveCapabilities {
    pub protocol_version: u32,
    pub stamp: LiveSampleStamp,
    pub scene_revision: u64,
    pub main_scene: Option<LiveScene>,
    pub components: Vec<RuntimeComponentCapability>,
    pub startup_document: Option<DocumentId>,
    pub registered_actions: Vec<ActionDescriptor>,
    pub callable_actions: Vec<ActionDescriptor>,
    pub limits: LiveBridgeLimits,
    pub supported_fence_checks: Vec<FenceCheck>,
    pub idempotency_window_capacity: u32,
    pub max_reliable_callers: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OperationKey {
    pub session_epoch: u64,
    pub caller_id: u64,
    pub op_id: u64,
    pub request_digest: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FenceCheck {
    SessionEpoch,
    ControlGen,
    FixedTick,
    SamplePhase,
    ExpectedValue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveWriteError {
    FenceMismatch(FenceCheck),
    ExpectedValueMismatch,
    UnsupportedOperation,
    InvalidPrecondition,
    StaleRevision,
    MissingSceneManager,
    EntityNotLive,
    Unauthorized,
    UnknownComponent,
    MissingComponent,
    ComponentAlreadyPresent,
    UnknownField,
    ReadOnlyField,
    Codec,
    Validation,
    TooManyTransformTargets,
    RuntimeRejected,
    StaleFieldVersion,
    MissingAtomicCodec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveBridgeRejection {
    SessionClosed,
    SessionMismatch,
    DigestMismatch,
    NotFoundOrExpired,
    ReceiptBudgetExhausted,
    InvalidPayload,
    InvalidBatchLength,
    ReadFailed(LiveWriteError),
    InvalidRequest,
    ResponseUnavailable,
    BridgeUnavailable,
    EndpointError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct FailedWrite {
    pub index: u32,
    pub error: LiveWriteError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct ReliableWriteReceipt {
    pub key: OperationKey,
    pub stamp: LiveSampleStamp,
    pub committed_prefix: u32,
    pub failed_op: Option<FailedWrite>,
    pub unattempted_suffix: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    Recorded { receipt: ReliableWriteReceipt },
    DigestMismatch,
    SessionMismatch,
    NotFoundOrExpired,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveWriteOp {
    WriteField {
        target: LiveEntityAddress,
        component: ComponentTypeId,
        path: ComponentFieldPath,
        value: ComponentValue,
    },
    InsertComponent {
        target: LiveEntityAddress,
        component: ComponentTypeId,
        value: ComponentValue,
    },
    RemoveComponent {
        target: LiveEntityAddress,
        component: ComponentTypeId,
    },
    /// Packed `[tx, ty]` rows preserve geometric Z, orientation, and scale.
    WriteTransformsXy {
        targets: Vec<LiveEntityAddress>,
        values: Vec<f32>,
    },
    /// Packed `[tx, ty, tz, qx, qy, qz, qw, sx, sy, sz]` rows replace the full pose.
    WriteTransforms {
        targets: Vec<LiveEntityAddress>,
        values: Vec<f32>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct FencedWrite {
    pub operation: LiveWriteOp,
    pub expected_value: Option<ComponentValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_field_version: Option<u64>,
}

impl LiveFieldSample {
    pub fn runtime_value(&self) -> &ComponentValue {
        self.translation
            .as_ref()
            .map_or(&self.value, |sample| &sample.raw_value)
    }

    /// Both the replacement and the comparison guard are in runtime coordinates.
    pub fn fenced_write(&self, runtime_value: ComponentValue) -> FencedWrite {
        FencedWrite {
            operation: LiveWriteOp::WriteField {
                target: self.field.target,
                component: self.field.component.clone(),
                path: self.field.path.clone(),
                value: runtime_value,
            },
            expected_value: Some(self.runtime_value().clone()),
            expected_field_version: self.field_version,
        }
    }

    /// Derive an Inspector leaf without attributing the enclosing record's version to it.
    pub fn leaf(&self, path: ComponentFieldPath) -> Option<Self> {
        let tail = ComponentFieldPath::new(
            path.segments()
                .strip_prefix(self.field.path.segments())?
                .iter()
                .cloned(),
        );
        let translation = match self.translation.as_deref() {
            Some(sample) => Some(Box::new(TranslationSample {
                raw_value: sample.raw_value.get_path(&tail).ok()?.clone(),
                ..*sample
            })),
            None => None,
        };
        Some(Self {
            stamp: self.stamp,
            field: LiveFieldAddress {
                path,
                ..self.field.clone()
            },
            value: self.value.get_path(&tail).ok()?.clone(),
            field_version: None,
            translation,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReliableWritePayload {
    pub fence: LiveFence,
    pub expected_revision: Option<u64>,
    pub operations: Vec<FencedWrite>,
}

#[derive(Debug, Clone)]
pub struct ReliableWriteBatch {
    key: OperationKey,
    encoded: Vec<u8>,
    op_count: u32,
    effects: std::sync::Arc<[writes::WriteEffect]>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LiveReply {
    Capabilities(LiveCapabilities),
    Field(LiveFieldSample),
    Receipt(ReliableWriteReceipt),
    OperationStatus(OperationStatus),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveRequestTicket {
    session: u64,
    sequence: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownOutcomeReason {
    Timeout,
    InvalidReply,
    Disconnected,
    SessionExited,
}

#[derive(Debug, Error)]
pub enum LiveRequestError {
    #[error("Live Bridge needs a ready Snapshot Play session")]
    Unavailable,
    #[error("discover the Snapshot Play baseline before reading or writing live fields")]
    BaselineUnbound,
    #[error("the requested live epoch does not match the bound Snapshot Play baseline")]
    BaselineEpochMismatch,
    #[error(
        "too many unresolved reliable writes; look up their receipts before sending another batch"
    )]
    UnresolvedWriteLimit,
    #[error("a Live Bridge request is already pending or has not been collected")]
    Busy,
    #[error("invalid Live Bridge request")]
    InvalidRequest,
    #[error("the game did not acknowledge the Live Bridge request")]
    TimedOut,
    #[error("the game disconnected before answering the Live Bridge request")]
    Disconnected,
    #[error("the Play session exited before answering the Live Bridge request")]
    SessionExited,
    #[error("the Live Bridge response does not match the request")]
    InvalidResponse,
    #[error("the game rejected the Live Bridge request: {0:?}")]
    Rejected(LiveBridgeRejection),
    #[error("the outcome of reliable write {key:?} is unknown ({reason:?})")]
    UnknownOutcome {
        key: OperationKey,
        request_op_count: u32,
        reason: UnknownOutcomeReason,
    },
    #[error(transparent)]
    Play(#[from] PlayError),
}

pub(super) struct PendingLiveReply {
    ticket: LiveRequestTicket,
    deadline: Instant,
    kind: ReplyKind,
    result: Option<Result<LiveReply, LiveRequestError>>,
}

#[cfg(all(test, feature = "authoring"))]
#[path = "../../tests/unit/play/live/mod.rs"]
mod tests;
