//! Stamped inspection and reliable writes for live bridge sessions.

use std::{
    collections::{BTreeMap, VecDeque},
    io,
    mem::size_of_val,
};

use nara_core::{AssetId, DocumentId};
use nara_ecs::{Messages, Resource, bevy_ecs::message::MessageCursor};
use nara_reflect::{
    RuntimeAccessError::*,
    runtime_wire::{decode_json_seed, encode_json_to_writer},
    same_representation,
};
use serde::{Deserialize, Serialize, ser::SerializeStruct};
use thiserror::Error;

use nara_reflect::{RuntimeTransactionError, RuntimeUndo};

use crate::SceneEvent;

use super::{
    ActionDescriptor, ComponentFieldPath, ComponentTypeId, ComponentValue, LiveEntityAddress,
    MAX_RUNTIME_BRIDGE_REQUEST_BYTES, MAX_RUNTIME_BRIDGE_RESPONSE_BYTES, ResponseBudget,
    RuntimeActionRegistry, RuntimeBridgeCodecError, RuntimeBridgeError, RuntimeBridgeLimits,
    RuntimeBridgeSession, RuntimeCapabilities, RuntimeComponentCapability, RuntimeOp,
    RuntimeOpResult, SceneInstanceId, SceneManager, World, check_request_size, execute_operation,
    resolve, revision, wire,
};

pub const LIVE_BRIDGE_PROTOCOL_VERSION: u32 = 1;
const MAX_CALLERS: usize = 64;
// Postcard stores numbers in binary and strings without JSON escaping.
const MAX_CANONICAL_BYTES: usize = 16 * MAX_RUNTIME_BRIDGE_REQUEST_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SamplePhase {
    PreFixed,
    PostFixed,
    Paused,
    PostPresent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSampleStamp {
    pub session_epoch: u64,
    pub control_gen: u64,
    pub fixed_tick: u64,
    pub sample_phase: SamplePhase,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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

impl LiveFence {
    fn check(self, stamp: LiveSampleStamp) -> Result<(), LiveWriteError> {
        for (matches, check) in [
            (
                self.session_epoch
                    .is_none_or(|value| value == stamp.session_epoch),
                FenceCheck::SessionEpoch,
            ),
            (
                self.control_gen
                    .is_none_or(|value| value == stamp.control_gen),
                FenceCheck::ControlGen,
            ),
            (
                self.fixed_tick
                    .is_none_or(|value| value == stamp.fixed_tick),
                FenceCheck::FixedTick,
            ),
            (
                self.sample_phase
                    .is_none_or(|value| value == stamp.sample_phase),
                FenceCheck::SamplePhase,
            ),
        ] {
            if !matches {
                return Err(LiveWriteError::FenceMismatch(check));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FenceCheck {
    SessionEpoch,
    ControlGen,
    FixedTick,
    SamplePhase,
    ExpectedValue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveScene {
    pub instance: SceneInstanceId,
    pub asset: AssetId,
}

#[derive(Debug, Clone, Copy, Resource)]
pub struct LiveStartupScene {
    pub document: DocumentId,
    pub asset: AssetId,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveCapabilities {
    pub protocol_version: u32,
    pub stamp: LiveSampleStamp,
    pub scene_revision: u64,
    /// The first activated startup instance, retained even if the game switches scenes.
    pub main_scene: Option<LiveScene>,
    pub startup_document: Option<DocumentId>,
    pub components: Vec<RuntimeComponentCapability>,
    pub registered_actions: Vec<ActionDescriptor>,
    pub callable_actions: Vec<ActionDescriptor>,
    pub limits: RuntimeBridgeLimits,
    pub supported_fence_checks: Vec<FenceCheck>,
    pub idempotency_window_capacity: u32,
    pub max_reliable_callers: u32,
    #[serde(default)]
    pub supports_field_versions: bool,
    #[serde(default)]
    pub supports_atomic_multi_field_write: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationKey {
    pub session_epoch: u64,
    pub caller_id: u64,
    /// A positive, strictly increasing ID per caller. Watermarks survive receipt eviction.
    pub op_id: u64,
    pub request_digest: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FencedWrite {
    pub operation: RuntimeOp,
    /// Requires read access to the field and applies only to `WriteField`.
    #[serde(default, deserialize_with = "wire::deserialize_option_component_value")]
    pub expected_value: Option<ComponentValue>,
    /// Session-local version returned by a live field read. Initially zero.
    #[serde(default)]
    pub expected_field_version: Option<u64>,
}

// Preserve the original JSON digest for callers omitting the optional guards.
// Postcard requires every positional field, even when its value is None.
impl Serialize for FencedWrite {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let extended = !serializer.is_human_readable() || self.expected_field_version.is_some();
        let mut record = serializer.serialize_struct("FencedWrite", 2 + usize::from(extended))?;
        record.serialize_field("operation", &self.operation)?;
        record.serialize_field("expected_value", &self.expected_value)?;
        if extended {
            record.serialize_field("expected_field_version", &self.expected_field_version)?;
        }
        record.end()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveWriteAtomicity {
    /// Commit the successful prefix, stopping at the first failure.
    #[default]
    Batch,
    /// Check all field guards against the initial sample and publish the complete edit together.
    AllOrNothing,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReliableWritePayload {
    pub fence: LiveFence,
    pub expected_revision: Option<u64>,
    #[serde(deserialize_with = "deserialize_writes")]
    pub operations: Vec<FencedWrite>,
    #[serde(default)]
    pub atomicity: LiveWriteAtomicity,
}

impl Serialize for ReliableWritePayload {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let extended =
            !serializer.is_human_readable() || self.atomicity != LiveWriteAtomicity::Batch;
        let mut record =
            serializer.serialize_struct("ReliableWritePayload", 3 + usize::from(extended))?;
        record.serialize_field("fence", &self.fence)?;
        record.serialize_field("expected_revision", &self.expected_revision)?;
        record.serialize_field("operations", &self.operations)?;
        if extended {
            record.serialize_field("atomicity", &self.atomicity)?;
        }
        record.end()
    }
}

fn deserialize_writes<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<FencedWrite>, D::Error> {
    use serde::de::DeserializeSeed;
    wire::BoundedSequence::new(wire::MAX_WIRE_OPERATIONS, "reliable operations")
        .deserialize(deserializer)
}

impl ReliableWritePayload {
    /// BLAKE3 over the compact typed JSON payload, independent of the transport codec.
    pub fn digest(&self) -> Result<[u8; 32], LiveBridgeError> {
        if self.operations.len() > wire::MAX_WIRE_OPERATIONS {
            return Err(LiveBridgeError::InvalidBatchLength);
        }
        let mut writer = DigestWriter(blake3::Hasher::new(), MAX_CANONICAL_BYTES);
        encode_json_to_writer(&mut writer, self).map_err(|_| LiveBridgeError::InvalidPayload)?;
        Ok(*writer.0.finalize().as_bytes())
    }
}

struct DigestWriter(blake3::Hasher, usize);

impl io::Write for DigestWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.1 = self
            .1
            .checked_sub(bytes.len())
            .ok_or(io::ErrorKind::InvalidData)?;
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReliableWriteBatch {
    pub key: OperationKey,
    pub payload: ReliableWritePayload,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum LiveBridgeRequest {
    DescribeCapabilities,
    ReadField {
        session_epoch: u64,
        target: LiveEntityAddress,
        component: ComponentTypeId,
        path: ComponentFieldPath,
    },
    ReliableWrite(ReliableWriteBatch),
    LookupOperationStatus(OperationKey),
}

/// Nearest Transform ancestor in the sampled entity's scene instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpatialParent {
    Root,
    Entity(nara_core::EntityUuid),
    /// A missing, cyclic, foreign or runtime-only parent has no authoring address.
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveBridgeResponse {
    Capabilities(LiveCapabilities),
    Field {
        stamp: LiveSampleStamp,
        #[serde(deserialize_with = "wire::deserialize_component_value")]
        value: ComponentValue,
        #[serde(default)]
        field_version: u64,
        /// Add to a movable root's runtime translation for authoring comparisons only.
        #[serde(default)]
        translation_origin: Option<[f64; 3]>,
        /// Present only for translation and its coordinate members.
        spatial_parent: Option<SpatialParent>,
    },
    Receipt(ReliableWriteReceipt),
    OperationStatus(OperationStatus),
    Error(LiveBridgeError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    Recorded { receipt: ReliableWriteReceipt },
    DigestMismatch,
    SessionMismatch,
    NotFoundOrExpired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReliableWriteReceipt {
    pub key: OperationKey,
    pub stamp: LiveSampleStamp,
    /// Number of operations committed from index zero.
    pub committed_prefix: u32,
    pub failed_op: Option<FailedWrite>,
    /// Number of operations after the failed operation that were not attempted.
    pub unattempted_suffix: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedWrite {
    pub index: u32,
    pub error: LiveWriteError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveBridgeError {
    #[error("the live bridge session is not open")]
    SessionClosed,
    #[error("the request belongs to another live session")]
    SessionMismatch,
    #[error("the digest does not match the payload or the recorded operation")]
    DigestMismatch,
    #[error("the operation is outside the replay window and cannot be executed again")]
    NotFoundOrExpired,
    #[error("the receipt or caller budget is exhausted")]
    ReceiptBudgetExhausted,
    #[error("the payload is invalid or exceeds the request limit")]
    InvalidPayload,
    #[error("the batch is empty or exceeds the operation cap")]
    InvalidBatchLength,
    #[error("the live read was rejected: {0}")]
    ReadFailed(LiveWriteError),
    #[error("the bridge request could not be decoded")]
    InvalidRequest,
    #[error("the bridge response could not be encoded within the response limit")]
    ResponseUnavailable,
    #[error("the runtime did not install a live bridge endpoint")]
    BridgeUnavailable,
    #[error("the live bridge endpoint failed to handle the request")]
    EndpointError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveWriteError {
    #[error("the {0:?} fence does not match the current sample")]
    FenceMismatch(FenceCheck),
    #[error("the field differs from its expected value")]
    ExpectedValueMismatch,
    #[error("this operation cannot be used as a reliable write")]
    UnsupportedOperation,
    #[error("a field precondition requires a field write")]
    InvalidPrecondition,
    #[error("the scene revision changed")]
    StaleRevision,
    #[error("the scene manager is missing")]
    MissingSceneManager,
    #[error("the entity is not live")]
    EntityNotLive,
    #[error("component access was not granted")]
    Unauthorized,
    #[error("the component is not registered")]
    UnknownComponent,
    #[error("the target does not have the component")]
    MissingComponent,
    #[error("the target already has the component")]
    ComponentAlreadyPresent,
    #[error("the field is not declared in the component schema")]
    UnknownField,
    #[error("the field is read-only")]
    ReadOnlyField,
    #[error("the component codec rejected the value")]
    Codec,
    #[error("the value failed schema validation")]
    Validation,
    #[error("too many packed transform targets")]
    TooManyTransformTargets,
    #[error("the operation was rejected by the runtime bridge")]
    RuntimeRejected,
    #[error("the field version changed")]
    StaleFieldVersion,
    #[error("atomic writes require a registered native scene component")]
    MissingAtomicCodec,
}

impl From<RuntimeBridgeError> for LiveWriteError {
    fn from(error: RuntimeBridgeError) -> Self {
        match error {
            RuntimeBridgeError::StaleRevision { .. } => Self::StaleRevision,
            RuntimeBridgeError::MissingSceneManager => Self::MissingSceneManager,
            RuntimeBridgeError::EntityNotLive(_) => Self::EntityNotLive,
            RuntimeBridgeError::TooManyTransformTargets { .. } => Self::TooManyTransformTargets,
            RuntimeBridgeError::Access(error) => match error {
                Unauthorized { .. } => Self::Unauthorized,
                UnknownComponent(_) => Self::UnknownComponent,
                MissingEntity => Self::EntityNotLive,
                MissingComponent(_) => Self::MissingComponent,
                ComponentAlreadyPresent(_) => Self::ComponentAlreadyPresent,
                UnknownField { .. } => Self::UnknownField,
                ReadOnlyField { .. } => Self::ReadOnlyField,
                Codec { .. } => Self::Codec,
                Validation { .. } => Self::Validation,
            },
            _ => Self::RuntimeRejected,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LiveReceiptLimits {
    pub window_capacity: u32,
    pub byte_budget: usize,
}

impl Default for LiveReceiptLimits {
    fn default() -> Self {
        Self {
            window_capacity: JOURNAL_CAPACITY as u32,
            byte_budget: 64 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct FieldVersionKey {
    target: LiveEntityAddress,
    component: ComponentTypeId,
    path: ComponentFieldPath,
}

// The live receipt resource is scoped out during reliable writes. Keep the counters
// available to both that path and ordinary runtime batches in the same world.
#[derive(Default, Resource)]
struct FieldVersions(BTreeMap<FieldVersionKey, u64>);

pub(crate) fn retire_instance(world: &mut World, instance: SceneInstanceId) {
    if let Some(mut versions) = world.get_resource_mut::<FieldVersions>() {
        versions.0.retain(|key, _| key.target.instance != instance);
    }
}

/// Returns the session's version for this field, including enclosing and nested writes.
/// Fields without a live version history start at zero.
pub fn live_field_version(
    world: &World,
    target: LiveEntityAddress,
    component: &ComponentTypeId,
    path: &ComponentFieldPath,
) -> u64 {
    FieldVersionKey {
        target,
        component: component.clone(),
        path: path.clone(),
    }
    .version(world)
}

impl FieldVersionKey {
    fn version(&self, world: &World) -> u64 {
        let Some(FieldVersions(versions)) = world.get_resource::<FieldVersions>() else {
            return 0;
        };
        // A parent write replaces its children, and a nested edit changes the
        // enclosing value. Sibling fields keep independent versions.
        let segments = self.path.segments();
        let mut version = versions
            .range(self.clone()..)
            .take_while(|(key, _)| {
                key.target == self.target
                    && key.component == self.component
                    && key.path.segments().starts_with(segments)
            })
            .fold(0_u64, |sum, (_, count)| sum.saturating_add(*count));
        for depth in 0..segments.len() {
            let parent = Self {
                target: self.target,
                component: self.component.clone(),
                path: ComponentFieldPath::new(segments[..depth].iter().cloned()),
            };
            if let Some(count) = versions.get(&parent) {
                version = version.saturating_add(*count);
            }
        }
        version
    }

    fn check(
        &self,
        world: &World,
        expected_version: Option<u64>,
        expected_value: Option<&ComponentValue>,
    ) -> Result<(), LiveWriteError> {
        if expected_version.is_some_and(|expected| expected != self.version(world)) {
            return Err(LiveWriteError::StaleFieldVersion);
        }
        if let Some(expected) = expected_value
            && !same_representation(
                &read_field(
                    world,
                    resolve(world, self.target)?,
                    &self.component,
                    &self.path,
                )?,
                expected,
            )
        {
            return Err(LiveWriteError::ExpectedValueMismatch);
        }
        Ok(())
    }
}

pub(super) fn record_field_write(
    world: &mut World,
    target: LiveEntityAddress,
    component: ComponentTypeId,
    path: ComponentFieldPath,
) {
    if let Some(mut versions) = world.get_resource_mut::<FieldVersions>() {
        let version = versions
            .0
            .entry(FieldVersionKey {
                target,
                component,
                path,
            })
            .or_default();
        *version = version.saturating_add(1);
    }
}

pub(super) fn record_transform_writes(
    world: &mut World,
    targets: &[LiveEntityAddress],
    component: &ComponentTypeId,
    paths: &[ComponentFieldPath],
) {
    if !world.contains_resource::<FieldVersions>() {
        return;
    }
    for &target in targets {
        for path in paths {
            record_field_write(world, target, component.clone(), path.clone());
        }
    }
}

const JOURNAL_CAPACITY: usize = 256;
const JOURNAL_BYTES: usize = 64 * 1024 * 1024;
// RuntimeUndo deliberately hides previous values. Reserve a full schema value
// (4 MiB payload plus node storage) for each setter when the token is retained.
const OPAQUE_WRITE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
struct RevertField {
    key: FieldVersionKey,
    pre_value: ComponentValue,
    post_value: ComponentValue,
    post_field_version: u64,
}

#[derive(Debug)]
struct RevertRecord {
    operation: OperationKey,
    write_tick: u64,
    fields: Vec<RevertField>,
    reverted: bool,
    bytes: usize,
    undo: Option<RuntimeUndo>,
}

#[derive(Default)]
struct JournalEntry {
    fields: Vec<RevertField>,
    incomplete: bool,
    undo: Option<RuntimeUndo>,
    opaque_bytes: usize,
}

impl JournalEntry {
    fn bytes(&self) -> usize {
        let base = size_of::<RevertRecord>()
            .saturating_add(self.opaque_bytes)
            .saturating_add(
                self.fields
                    .capacity()
                    .saturating_mul(size_of::<RevertField>()),
            );
        self.fields.iter().fold(base, |bytes, field| {
            bytes
                .saturating_add(field.key.component.as_str().len())
                .saturating_add(size_of_val(field.key.path.segments()))
                .saturating_add(field.key.path.to_string().len())
                .saturating_add(ResponseBudget::value_bytes(&field.pre_value))
                .saturating_add(ResponseBudget::value_bytes(&field.post_value))
        })
    }

    fn committed(
        &mut self,
        world: &World,
        key: FieldVersionKey,
        pre: Result<ComponentValue, LiveWriteError>,
    ) {
        // Never offer a partial inverse when a field cannot be sampled.
        let (Ok(pre_value), Ok(post_value)) = (pre, key.read(world)) else {
            self.incomplete = true;
            return;
        };
        let post_field_version = key.version(world);
        let mut repeated = None;
        for (index, field) in self.fields.iter_mut().enumerate() {
            if field.key == key {
                repeated = Some(index);
                continue;
            }
            // Parent and nested field writes invalidate each other's guards.
            if field.key.component == key.component
                && field.key.target == key.target
                && (field.key.path.segments().starts_with(key.path.segments())
                    || key.path.segments().starts_with(field.key.path.segments()))
            {
                if let Ok(value) = field.key.read(world) {
                    field.post_value = value;
                    field.post_field_version = field.key.version(world);
                } else {
                    self.incomplete = true;
                }
            }
        }
        if let Some(index) = repeated {
            self.fields[index].post_value = post_value;
            self.fields[index].post_field_version = post_field_version;
            return;
        }
        self.fields.push(RevertField {
            key,
            pre_value,
            post_value,
            post_field_version,
        });
    }
}

impl FieldVersionKey {
    fn read(&self, world: &World) -> Result<ComponentValue, LiveWriteError> {
        let entity = resolve(world, self.target)?;
        Ok(read_field(world, entity, &self.component, &self.path)?)
    }

    fn before_write(
        world: &World,
        op: &RuntimeOp,
    ) -> Option<(Self, Result<ComponentValue, LiveWriteError>)> {
        let RuntimeOp::WriteField {
            target,
            component,
            path,
            ..
        } = op
        else {
            return None;
        };
        let key = Self {
            target: *target,
            component: component.clone(),
            path: path.clone(),
        };
        let value = key.read(world);
        Some((key, value))
    }
}

#[derive(Debug, Resource)]
struct LiveSession {
    epoch: u64,
    world: nara_ecs::bevy_ecs::world::WorldId,
    limits: RuntimeBridgeLimits,
    startup: Option<LiveStartupScene>,
    main_scene: Option<LiveScene>,
    activation_cursor: MessageCursor<SceneEvent>,
    capacity: usize,
    receipts: VecDeque<ReliableWriteReceipt>,
    journal: VecDeque<RevertRecord>,
    journal_bytes: usize,
    callers: Vec<(u64, u64)>,
}

impl RuntimeBridgeSession {
    /// Opens a reliable session with a host-issued epoch, independent of the batch session ID.
    pub fn open_live(
        world: &mut World,
        epoch: u64,
        limits: RuntimeBridgeLimits,
        receipt_limits: LiveReceiptLimits,
    ) -> Result<(), RuntimeBridgeError> {
        if LiveSession::current(world).is_some_and(|session| session.epoch == epoch) {
            return Ok(());
        }
        let capacity = (receipt_limits.window_capacity as usize)
            .min(receipt_limits.byte_budget / size_of::<ReliableWriteReceipt>())
            .min(wire::MAX_WIRE_OPERATIONS);
        let startup = world.get_resource::<LiveStartupScene>().copied();
        let main_scene = activated_startup(world, startup);
        let activation_cursor = world
            .get_resource::<Messages<SceneEvent>>()
            .map_or_else(MessageCursor::default, Messages::get_cursor_current);
        world.insert_resource(FieldVersions::default());
        world.insert_resource(LiveSession {
            epoch,
            world: world.id(),
            limits,
            startup,
            main_scene,
            activation_cursor,
            capacity,
            receipts: VecDeque::new(),
            journal: VecDeque::new(),
            journal_bytes: 0,
            callers: Vec::new(),
        });
        Ok(())
    }
}

fn activated_startup(world: &World, startup: Option<LiveStartupScene>) -> Option<LiveScene> {
    let manager = world.get_resource::<SceneManager>()?;
    manager.ready_instances().find_map(|(instance, asset)| {
        startup
            .map_or_else(
                || manager.main_instance() == Some(instance),
                |entry| entry.asset == asset,
            )
            .then_some(LiveScene { instance, asset })
    })
}

/// Observe activation at the host boundary even when no bridge requests are waiting.
pub fn observe_live_startup(world: &mut World) {
    if !LiveSession::current(world).is_some_and(|live| live.main_scene.is_none()) {
        return;
    }
    world.resource_scope(|world, mut live: nara_ecs::Mut<LiveSession>| {
        let activated = live.startup.and_then(|startup| {
            let messages = world.get_resource::<Messages<SceneEvent>>()?;
            live.activation_cursor
                .read(messages)
                .find_map(|event| match event {
                    SceneEvent::Ready { instance, scene_id } if *scene_id == startup.asset => {
                        Some(LiveScene {
                            instance: *instance,
                            asset: *scene_id,
                        })
                    }
                    _ => None,
                })
        });
        if let Some(scene) = activated.or_else(|| activated_startup(world, live.startup)) {
            live.main_scene = Some(scene);
        }
    });
}

impl LiveSession {
    fn current(world: &World) -> Option<&Self> {
        world
            .get_resource::<Self>()
            .filter(|live| live.world == world.id())
    }

    fn decode_seed(world: &World) -> decode::LiveRequestSeed {
        decode::LiveRequestSeed(
            Self::current(world).map_or_else(RuntimeBridgeLimits::default, |live| live.limits),
        )
    }

    fn lookup(&self, key: OperationKey) -> OperationStatus {
        if key.session_epoch != self.epoch {
            return OperationStatus::SessionMismatch;
        }
        match self.receipts.iter().find(|receipt| {
            receipt.key.caller_id == key.caller_id && receipt.key.op_id == key.op_id
        }) {
            Some(receipt) if receipt.key.request_digest == key.request_digest => {
                OperationStatus::Recorded { receipt: *receipt }
            }
            Some(_) => OperationStatus::DigestMismatch,
            None => OperationStatus::NotFoundOrExpired,
        }
    }

    fn reserve(&mut self, key: OperationKey) -> Result<usize, LiveBridgeError> {
        if key.op_id == 0 {
            return Err(LiveBridgeError::NotFoundOrExpired);
        }
        let caller = self
            .callers
            .iter()
            .position(|entry| entry.0 == key.caller_id);
        if caller.is_some_and(|index| self.callers[index].1 >= key.op_id) {
            return Err(LiveBridgeError::NotFoundOrExpired);
        }
        if self.capacity == 0
            || (self.receipts.len() < self.capacity && self.receipts.try_reserve_exact(1).is_err())
        {
            return Err(LiveBridgeError::ReceiptBudgetExhausted);
        }
        if let Some(index) = caller {
            return Ok(index);
        }
        if self.callers.len() == MAX_CALLERS || self.callers.try_reserve_exact(1).is_err() {
            return Err(LiveBridgeError::ReceiptBudgetExhausted);
        }
        // Publish the new caller only once its receipt commits.
        Ok(self.callers.len())
    }
}

pub fn execute_live_bridge(
    world: &mut World,
    stamp: LiveSampleStamp,
    request: LiveBridgeRequest,
) -> LiveBridgeResponse {
    execute_live_bridge_observed(world, stamp, request).0
}

fn execute_live_bridge_observed(
    world: &mut World,
    stamp: LiveSampleStamp,
    request: LiveBridgeRequest,
) -> (LiveBridgeResponse, bool) {
    let (response, effect) = execute_detailed(world, stamp, request);
    (response, effect == WriteEffect::Mutated)
}

#[derive(PartialEq, Eq)]
enum WriteEffect {
    Unchanged,
    Mutated,
    Replayed,
}

fn execute_detailed(
    world: &mut World,
    stamp: LiveSampleStamp,
    request: LiveBridgeRequest,
) -> (LiveBridgeResponse, WriteEffect) {
    observe_live_startup(world);
    match dispatch(world, stamp, request) {
        Ok(result) => result,
        Err(error) => (LiveBridgeResponse::Error(error), WriteEffect::Unchanged),
    }
}

fn dispatch(
    world: &mut World,
    stamp: LiveSampleStamp,
    request: LiveBridgeRequest,
) -> Result<(LiveBridgeResponse, WriteEffect), LiveBridgeError> {
    let live = LiveSession::current(world).ok_or(LiveBridgeError::SessionClosed)?;
    if live.epoch != stamp.session_epoch {
        return Err(LiveBridgeError::SessionMismatch);
    }
    let limits = live.limits;
    let mut budget = ResponseBudget(MAX_RUNTIME_BRIDGE_RESPONSE_BYTES);
    let response = match request {
        LiveBridgeRequest::DescribeCapabilities => {
            let components: Vec<_> = world
                .get_resource::<RuntimeCapabilities>()
                .map_or_else(Vec::new, RuntimeCapabilities::describe_components)
                .into_iter()
                .filter(has_permissions)
                .collect();
            let registered_actions = world
                .get_resource::<RuntimeActionRegistry>()
                .map_or_else(Vec::new, RuntimeActionRegistry::describe_actions);
            budget
                .reserve_capabilities(&components, &registered_actions)
                .map_err(|_| LiveBridgeError::ResponseUnavailable)?;
            LiveBridgeResponse::Capabilities(LiveCapabilities {
                protocol_version: LIVE_BRIDGE_PROTOCOL_VERSION,
                stamp,
                scene_revision: revision(world),
                main_scene: live.main_scene,
                startup_document: live.startup.map(|startup| startup.document),
                components,
                registered_actions,
                callable_actions: Vec::new(),
                limits: RuntimeBridgeLimits {
                    max_bulk_transforms: limits.bulk_transform_cap(),
                    max_batch_ops: limits.max_batch_ops.min(wire::MAX_WIRE_OPERATIONS as u32),
                    ..limits
                },
                supported_fence_checks: vec![
                    FenceCheck::SessionEpoch,
                    FenceCheck::ControlGen,
                    FenceCheck::FixedTick,
                    FenceCheck::SamplePhase,
                    FenceCheck::ExpectedValue,
                ],
                idempotency_window_capacity: live.capacity as u32,
                max_reliable_callers: MAX_CALLERS as u32,
                supports_field_versions: true,
                supports_atomic_multi_field_write: true,
            })
        }
        LiveBridgeRequest::ReadField {
            session_epoch,
            target,
            component,
            path,
        } => {
            if session_epoch != live.epoch {
                return Err(LiveBridgeError::SessionMismatch);
            }
            let read_error = |error: RuntimeBridgeError| LiveBridgeError::ReadFailed(error.into());
            let entity = resolve(world, target).map_err(read_error)?;
            let value = read_field(world, entity, &component, &path).map_err(read_error)?;
            let spatial_parent =
                translation_parent(world, target.instance, entity, &component, &path);
            let translation_origin = if spatial_parent == Some(SpatialParent::Root)
                && crate::SpatialRoots::contains_in(world, entity)
            {
                world
                    .get_resource::<crate::WorldOriginOffset3d>()
                    .map(|origin| origin.accumulated_offset)
            } else {
                None
            };
            let value = budget
                .reserve::<Option<[f64; 3]>>(1)
                .and_then(|()| budget.reserve::<Option<SpatialParent>>(1))
                .and_then(|()| budget.reserve_value(&value))
                .map_err(|_| LiveBridgeError::ResponseUnavailable)?;
            let field_version = FieldVersionKey {
                target,
                component,
                path,
            }
            .version(world);
            LiveBridgeResponse::Field {
                stamp,
                value,
                field_version,
                translation_origin,
                spatial_parent,
            }
        }
        LiveBridgeRequest::LookupOperationStatus(key) => {
            LiveBridgeResponse::OperationStatus(live.lookup(key))
        }
        LiveBridgeRequest::ReliableWrite(batch) => {
            return world.resource_scope(|world, mut live: nara_ecs::Mut<LiveSession>| {
                let (receipt, effect) = write_batch(world, &mut live, limits, stamp, batch)?;
                Ok((LiveBridgeResponse::Receipt(receipt), effect))
            });
        }
    };
    Ok((response, WriteEffect::Unchanged))
}

fn has_permissions(component: &RuntimeComponentCapability) -> bool {
    use nara_reflect::FieldScope;
    let nonempty = |scope: &FieldScope| match scope {
        FieldScope::None => false,
        FieldScope::All => true,
        FieldScope::AllowList(paths) => !paths.is_empty(),
    };
    let permissions = &component.permissions;
    nonempty(&permissions.read)
        || nonempty(&permissions.write)
        || permissions.insert
        || permissions.remove
}

fn translation_parent(
    world: &World,
    instance: SceneInstanceId,
    entity: nara_ecs::Entity,
    component: &ComponentTypeId,
    path: &ComponentFieldPath,
) -> Option<SpatialParent> {
    use crate::spatial::{ChildOf, Transform};
    use nara_reflect::{ComponentFieldPathSegment::Field, Schema};

    if component.as_str() != Transform::COMPONENT_ID {
        return None;
    }
    match path.segments() {
        [Field(name)] if name == "translation" => {}
        [Field(name), Field(axis)]
            if name == "translation" && matches!(axis.as_str(), "x" | "y" | "z") => {}
        _ => return None,
    }
    let mut cursor = entity;
    let mut visited = nara_ecs::EntityHashSet::default();
    loop {
        let Ok(node) = world.get_entity(cursor) else {
            return Some(SpatialParent::Unresolved);
        };
        let Some(parent) = node.get::<ChildOf>() else {
            return Some(SpatialParent::Root);
        };
        cursor = parent.parent();
        if cursor == entity || !visited.insert(cursor) {
            return Some(SpatialParent::Unresolved);
        }
        if world.get::<Transform>(cursor).is_some() {
            return Some(
                world
                    .resource::<SceneManager>()
                    .address_of(world, cursor)
                    .filter(|address| address.instance == instance)
                    .map_or(SpatialParent::Unresolved, |address| {
                        SpatialParent::Entity(address.entity)
                    }),
            );
        }
    }
}

fn read_field(
    world: &World,
    entity: nara_ecs::Entity,
    component: &ComponentTypeId,
    path: &ComponentFieldPath,
) -> Result<ComponentValue, RuntimeBridgeError> {
    let capabilities = world
        .get_resource::<RuntimeCapabilities>()
        .cloned()
        .unwrap_or_default();
    Ok(capabilities.read_field(world, entity, component, path)?)
}

fn transaction_failure(failure: RuntimeTransactionError) -> FailedWrite {
    FailedWrite {
        index: failure.index as u32,
        error: RuntimeBridgeError::Access(failure.error).into(),
    }
}

fn commit_fields(
    world: &mut World,
    operations: Vec<FencedWrite>,
    journal: Option<&mut JournalEntry>,
) -> Result<bool, FailedWrite> {
    let caps = world
        .get_resource::<RuntimeCapabilities>()
        .cloned()
        .unwrap_or_default();
    let mut writes = Vec::with_capacity(operations.len());
    let mut before = BTreeMap::new();
    let mut captured_bytes = 0usize;
    for (index, write) in operations.into_iter().enumerate() {
        let failure = |error| FailedWrite {
            index: index as u32,
            error,
        };
        let RuntimeOp::WriteField {
            target,
            component,
            path,
            value,
        } = write.operation
        else {
            return Err(failure(LiveWriteError::UnsupportedOperation));
        };
        let entity = resolve(world, target).map_err(|e| failure(e.into()))?;
        let key = FieldVersionKey {
            target,
            component,
            path,
        };
        key.check(
            world,
            write.expected_field_version,
            write.expected_value.as_ref(),
        )
        .map_err(failure)?;
        if journal.is_some() && captured_bytes <= JOURNAL_BYTES {
            before.entry(key.clone()).or_insert_with(|| {
                let previous = key.read(world).ok();
                if let Some(value) = &previous {
                    captured_bytes =
                        captured_bytes.saturating_add(ResponseBudget::value_bytes(value));
                }
                previous
            });
        }
        writes.push((entity, key, value));
    }
    let opaque = before.values().any(Option::is_none);
    let mut tx = caps.begin_transaction(world);
    let mut changed = 0usize;
    for (entity, key, value) in &writes {
        changed += usize::from(
            tx.write_field(*entity, &key.component, &key.path, value.clone())
                .map_err(transaction_failure)?,
        );
    }
    let undo = tx.commit().map_err(transaction_failure)?;
    let mut last = BTreeMap::new();
    for (_, key, value) in writes {
        record_field_write(world, key.target, key.component.clone(), key.path.clone());
        if journal.is_some() {
            last.insert(key, value);
        }
    }
    if let Some(entry) = journal {
        if captured_bytes > JOURNAL_BYTES {
            entry.incomplete = true;
            return Ok(changed != 0);
        }
        if opaque {
            entry.undo = Some(undo);
            entry.opaque_bytes = changed.saturating_mul(OPAQUE_WRITE_BYTES);
        }
        for (key, value) in last {
            let pre = before.remove(&key).flatten();
            let post_value = if pre.is_some() {
                let Ok(post) = key.read(world) else {
                    entry.incomplete = true;
                    break;
                };
                post
            } else {
                value
            };
            captured_bytes =
                captured_bytes.saturating_add(ResponseBudget::value_bytes(&post_value));
            if captured_bytes > JOURNAL_BYTES {
                entry.incomplete = true;
                break;
            }
            entry.fields.push(RevertField {
                post_field_version: key.version(world),
                key,
                pre_value: pre.unwrap_or(ComponentValue::Null),
                post_value,
            });
        }
    }
    Ok(changed != 0)
}

fn write_batch(
    world: &mut World,
    live: &mut LiveSession,
    limits: RuntimeBridgeLimits,
    stamp: LiveSampleStamp,
    batch: ReliableWriteBatch,
) -> Result<(ReliableWriteReceipt, WriteEffect), LiveBridgeError> {
    let ReliableWriteBatch { key, payload } = batch;
    if key.session_epoch != live.epoch {
        return Err(LiveBridgeError::SessionMismatch);
    }
    if payload.digest()? != key.request_digest {
        return Err(LiveBridgeError::DigestMismatch);
    }
    match live.lookup(key) {
        OperationStatus::Recorded { receipt } => return Ok((receipt, WriteEffect::Replayed)),
        OperationStatus::DigestMismatch => return Err(LiveBridgeError::DigestMismatch),
        _ => {}
    }
    let count = payload.operations.len();
    if count == 0 || count > (limits.max_batch_ops as usize).min(wire::MAX_WIRE_OPERATIONS) {
        return Err(LiveBridgeError::InvalidBatchLength);
    }
    let caller = live.reserve(key)?;
    let mut receipt = ReliableWriteReceipt {
        key,
        stamp,
        committed_prefix: 0,
        failed_op: None,
        unattempted_suffix: 0,
    };
    let check = |world: &World| {
        payload.fence.check(stamp)?;
        if payload
            .expected_revision
            .is_some_and(|expected| expected != revision(world))
        {
            return Err(LiveWriteError::StaleRevision);
        }
        Ok(())
    };
    let mut mutated = false;
    let mut entry = JournalEntry::default();
    // A single field has identical prefix and atomic semantics. Keep the opaque
    // inverse available even when this caller has no read grant.
    let single_field = count == 1
        && matches!(
            payload.operations[0].operation,
            RuntimeOp::WriteField { .. }
        );
    match payload.atomicity {
        LiveWriteAtomicity::Batch if !single_field => {
            for (index, write) in payload.operations.into_iter().enumerate() {
                let field = FieldVersionKey::before_write(world, &write.operation);
                match check(world).and_then(|()| apply_write(world, limits, write)) {
                    Ok(changed) => {
                        mutated |= changed;
                        if let Some((key, pre)) = field {
                            entry.committed(world, key, pre);
                        } else {
                            entry.incomplete = true;
                        }
                    }
                    Err(error) => {
                        receipt.failed_op = Some(FailedWrite {
                            index: index as u32,
                            error,
                        });
                        break;
                    }
                }
                receipt.committed_prefix += 1;
            }
        }
        LiveWriteAtomicity::AllOrNothing | LiveWriteAtomicity::Batch => {
            match check(world)
                .map_err(|error| FailedWrite { index: 0, error })
                .and_then(|()| commit_fields(world, payload.operations, Some(&mut entry)))
            {
                Ok(changed) => {
                    mutated = changed;
                    receipt.committed_prefix = count as u32;
                }
                Err(failure) => receipt.failed_op = Some(failure),
            }
        }
    }
    if let Some(failure) = receipt.failed_op {
        receipt.unattempted_suffix = count as u32 - failure.index - 1;
    }
    let bytes = entry.bytes();
    if !entry.incomplete && !entry.fields.is_empty() && bytes <= JOURNAL_BYTES {
        while live.journal.len() == JOURNAL_CAPACITY || live.journal_bytes + bytes > JOURNAL_BYTES {
            live.journal_bytes -= live.journal.pop_front().expect("journal occupancy").bytes;
        }
        live.journal_bytes += bytes;
        live.journal.push_back(RevertRecord {
            operation: key,
            write_tick: stamp.fixed_tick,
            fields: entry.fields,
            reverted: false,
            bytes,
            undo: entry.undo,
        });
    }
    live.record_receipt(caller, receipt);
    Ok((
        receipt,
        if mutated {
            WriteEffect::Mutated
        } else {
            WriteEffect::Unchanged
        },
    ))
}

impl LiveSession {
    fn record_receipt(&mut self, caller: usize, receipt: ReliableWriteReceipt) {
        if self.receipts.len() == self.capacity {
            self.receipts.pop_front();
        }
        self.receipts.push_back(receipt);
        if caller == self.callers.len() {
            self.callers
                .push((receipt.key.caller_id, receipt.key.op_id));
        } else {
            self.callers[caller].1 = receipt.key.op_id;
        }
    }
}

fn apply_write(
    world: &mut World,
    limits: RuntimeBridgeLimits,
    write: FencedWrite,
) -> Result<bool, LiveWriteError> {
    let mut written_entity = None;
    match &write.operation {
        RuntimeOp::WriteField {
            target,
            component,
            path,
            ..
        } => {
            written_entity = Some(resolve(world, *target)?);
            FieldVersionKey {
                target: *target,
                component: component.clone(),
                path: path.clone(),
            }
            .check(
                world,
                write.expected_field_version,
                write.expected_value.as_ref(),
            )?;
        }
        RuntimeOp::InsertComponent { .. }
        | RuntimeOp::RemoveComponent { .. }
        | RuntimeOp::WriteTransformsXy { .. }
        | RuntimeOp::WriteTransforms { .. } => {
            if write.expected_value.is_some() || write.expected_field_version.is_some() {
                return Err(LiveWriteError::InvalidPrecondition);
            }
        }
        _ => return Err(LiveWriteError::UnsupportedOperation),
    }
    let capabilities = world
        .get_resource::<RuntimeCapabilities>()
        .cloned()
        .unwrap_or_default();
    match write.operation {
        RuntimeOp::WriteTransformsXy { targets, values } => {
            return Ok(super::transforms::write(
                super::transforms::PackedTransform::Xy,
                world,
                &capabilities,
                limits,
                &targets,
                &values,
                || Ok(()),
            )?);
        }
        RuntimeOp::WriteTransforms { targets, values } => {
            return Ok(super::transforms::write(
                super::transforms::PackedTransform::Trs,
                world,
                &capabilities,
                limits,
                &targets,
                &values,
                || Ok(()),
            )?);
        }
        _ => {}
    }
    let tick = written_entity.map(|_| {
        world.increment_change_tick();
        world.change_tick()
    });
    let mut budget = ResponseBudget(MAX_RUNTIME_BRIDGE_RESPONSE_BYTES);
    let result = execute_operation(
        world,
        limits,
        write.operation,
        &mut budget,
        None,
        &mut |_| true,
    )?;
    Ok(match result {
        RuntimeOpResult::Removed(removed) => removed,
        RuntimeOpResult::Written => written_entity.zip(tick).is_some_and(|(entity, tick)| {
            world.get_entity(entity).is_ok_and(|entity| {
                entity.archetype().components().iter().any(|&component| {
                    entity
                        .get_change_ticks_by_id(component)
                        .is_some_and(|ticks| ticks.changed == tick)
                })
            })
        }),
        _ => true,
    })
}

pub fn execute_live_bridge_json(
    world: &mut World,
    stamp: LiveSampleStamp,
    bytes: &[u8],
) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
    execute_live_bridge_json_observed(world, stamp, bytes).map(|(bytes, _)| bytes)
}

pub fn execute_live_bridge_json_observed(
    world: &mut World,
    stamp: LiveSampleStamp,
    bytes: &[u8],
) -> Result<(Vec<u8>, bool), RuntimeBridgeCodecError> {
    execute_live_bridge_json_detailed(world, stamp, bytes)
        .map(|result| (result.bytes, result.mutated))
}

/// Local execution metadata. The encoded bridge response stays identical on replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveBridgeJsonOutcome {
    pub bytes: Vec<u8>,
    /// An equal-value commit may advance field versions without changing a value.
    pub mutated: bool,
    /// True only when a reliable write returned a previously recorded receipt.
    pub replayed_receipt: bool,
}

pub fn execute_live_bridge_json_detailed(
    world: &mut World,
    stamp: LiveSampleStamp,
    bytes: &[u8],
) -> Result<LiveBridgeJsonOutcome, RuntimeBridgeCodecError> {
    let (response, effect) = match check_request_size(bytes)
        .ok()
        .and_then(|()| decode_json_seed(bytes, LiveSession::decode_seed(world)).ok())
    {
        Some(request) => execute_detailed(world, stamp, request),
        None => (
            LiveBridgeResponse::Error(LiveBridgeError::InvalidRequest),
            WriteEffect::Unchanged,
        ),
    };
    let encode = |response: &LiveBridgeResponse| {
        let mut writer = wire::FrameWriter::new(MAX_RUNTIME_BRIDGE_RESPONSE_BYTES);
        let result = encode_json_to_writer(&mut writer, response);
        writer.finish(result)
    };
    encode(&response)
        .or_else(|_| {
            encode(&LiveBridgeResponse::Error(
                LiveBridgeError::ResponseUnavailable,
            ))
        })
        .map(|bytes| LiveBridgeJsonOutcome {
            bytes,
            mutated: effect == WriteEffect::Mutated,
            replayed_receipt: effect == WriteEffect::Replayed,
        })
}

#[cfg(feature = "postcard")]
pub fn execute_live_bridge_postcard(
    world: &mut World,
    stamp: LiveSampleStamp,
    bytes: &[u8],
) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
    execute_live_bridge_postcard_observed(world, stamp, bytes).map(|(bytes, _)| bytes)
}

#[cfg(feature = "postcard")]
pub fn execute_live_bridge_postcard_observed(
    world: &mut World,
    stamp: LiveSampleStamp,
    bytes: &[u8],
) -> Result<(Vec<u8>, bool), RuntimeBridgeCodecError> {
    use nara_reflect::runtime_wire::{decode_postcard_seed, encode_postcard_to_writer};
    let (response, mutated) = match check_request_size(bytes)
        .ok()
        .and_then(|()| decode_postcard_seed(bytes, LiveSession::decode_seed(world)).ok())
    {
        Some((request, [])) => execute_live_bridge_observed(world, stamp, request),
        _ => (
            LiveBridgeResponse::Error(LiveBridgeError::InvalidRequest),
            false,
        ),
    };
    let encode = |response: &LiveBridgeResponse| {
        let mut writer = wire::FrameWriter::new(MAX_RUNTIME_BRIDGE_RESPONSE_BYTES);
        let result = encode_postcard_to_writer(response, &mut writer).map(|_| ());
        writer.finish(result)
    };
    encode(&response)
        .or_else(|_| {
            encode(&LiveBridgeResponse::Error(
                LiveBridgeError::ResponseUnavailable,
            ))
        })
        .map(|bytes| (bytes, mutated))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldRevertResult {
    pub stamp: LiveSampleStamp,
    pub reverted_fields: u32,
    pub field_versions: Vec<(LiveEntityAddress, ComponentTypeId, ComponentFieldPath, u64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum FieldRevertError {
    #[error("field_revert requires a paused session")]
    NotPaused,
    #[error("the revert request belongs to another live session")]
    SessionMismatch,
    #[error("the fixed tick advanced from {expected} to {actual}; use a disposable session")]
    TickAdvanced { expected: u64, actual: u64 },
    #[error("the {0:?} fence does not match the current sample")]
    FenceMismatch(FenceCheck),
    #[error("the target write operation was not found in the revert journal")]
    OperationNotFound,
    /// The operation is recorded or past the caller watermark, but has no available inverse.
    #[error("the operation has no available inverse or expired from the 256-entry revert journal")]
    Expired,
    #[error("the target write operation was already reverted")]
    AlreadyReverted,
    #[error("a field value changed since the target write")]
    ValueDrifted,
    #[error("a field version changed since the target write")]
    VersionDrifted,
    #[error("the target entity is no longer live")]
    EntityNotLive,
    #[error("the target component is no longer present")]
    MissingComponent,
    #[error("reverting the field write failed: {0}")]
    WriteFailed(#[from] LiveWriteError),
}

/// Safely reverts a recorded live field write only while paused at the exact same fixed tick
/// and with matching field values and versions.
pub fn revert_live_bridge_operation(
    world: &mut World,
    stamp: LiveSampleStamp,
    paused: bool,
    key: OperationKey,
    target_operation: OperationKey,
    fence: LiveFence,
) -> Result<FieldRevertResult, FieldRevertError> {
    if !paused {
        return Err(FieldRevertError::NotPaused);
    }
    use FieldRevertError::*;
    if key.session_epoch != stamp.session_epoch
        || target_operation.session_epoch != stamp.session_epoch
        || LiveSession::current(world).is_none_or(|session| session.epoch != stamp.session_epoch)
    {
        return Err(SessionMismatch);
    }
    fence.check(stamp).map_err(|error| match error {
        LiveWriteError::FenceMismatch(check) => FenceMismatch(check),
        error => WriteFailed(error),
    })?;
    world.resource_scope(|world, mut live: nara_ecs::Mut<LiveSession>| {
        let index = live
            .journal
            .iter()
            .position(|entry| entry.operation == target_operation)
            .ok_or_else(|| match live.lookup(target_operation) {
                OperationStatus::Recorded { .. } => Expired,
                OperationStatus::NotFoundOrExpired
                    if target_operation.op_id != 0
                        && live.callers.iter().any(|&(caller, last)| {
                            caller == target_operation.caller_id && last >= target_operation.op_id
                        }) =>
                {
                    Expired
                }
                _ => OperationNotFound,
            })?;
        let record = &live.journal[index];
        if record.reverted {
            return Err(AlreadyReverted);
        }
        if record.write_tick != stamp.fixed_tick {
            return Err(TickAdvanced {
                expected: record.write_tick,
                actual: stamp.fixed_tick,
            });
        }
        let caps = world
            .get_resource::<RuntimeCapabilities>()
            .cloned()
            .unwrap_or_default();
        let mut inverse = Vec::with_capacity(record.fields.len());
        for field in record.fields.iter().rev() {
            let address = &field.key;
            if record.undo.is_some() {
                let entity = resolve(world, address.target).map_err(|_| EntityNotLive)?;
                if address.version(world) != field.post_field_version {
                    return Err(VersionDrifted);
                }
                // A discarded transaction checks drift without granting read access.
                if caps
                    .begin_transaction(world)
                    .write_field(
                        entity,
                        &address.component,
                        &address.path,
                        field.post_value.clone(),
                    )
                    .map_err(|failure| match failure.error {
                        UnknownComponent(_) => WriteFailed(LiveWriteError::Unauthorized),
                        nara_reflect::RuntimeAccessError::MissingComponent(_) => {
                            FieldRevertError::MissingComponent
                        }
                        _ => WriteFailed(transaction_failure(failure).error),
                    })?
                {
                    return Err(ValueDrifted);
                }
                continue;
            }
            let current = address.read(world).map_err(|error| match error {
                LiveWriteError::EntityNotLive => EntityNotLive,
                LiveWriteError::MissingComponent => MissingComponent,
                error => WriteFailed(error),
            })?;
            if address.version(world) != field.post_field_version {
                return Err(VersionDrifted);
            }
            if !same_representation(&current, &field.post_value) {
                return Err(ValueDrifted);
            }
            inverse.push(FencedWrite {
                operation: RuntimeOp::WriteField {
                    target: address.target,
                    component: address.component.clone(),
                    path: address.path.clone(),
                    value: field.pre_value.clone(),
                },
                expected_value: None,
                expected_field_version: None,
            });
        }
        let caller = live
            .reserve(key)
            .map_err(|_| WriteFailed(LiveWriteError::RuntimeRejected))?;
        if let Some(undo) = &live.journal[index].undo {
            undo.replay(&caps, world)
                .map_err(|e| WriteFailed(transaction_failure(e).error))?;
            for field in &live.journal[index].fields {
                let key = &field.key;
                record_field_write(world, key.target, key.component.clone(), key.path.clone());
            }
        } else {
            commit_fields(world, inverse, None).map_err(|failure| WriteFailed(failure.error))?;
        }
        let record = &mut live.journal[index];
        record.reverted = true;
        let reverted_fields = record.fields.len() as u32;
        let field_versions = record
            .fields
            .iter()
            .map(|field| {
                let key = &field.key;
                (
                    key.target,
                    key.component.clone(),
                    key.path.clone(),
                    key.version(world),
                )
            })
            .collect();
        live.record_receipt(
            caller,
            ReliableWriteReceipt {
                key,
                stamp,
                committed_prefix: reverted_fields,
                failed_op: None,
                unattempted_suffix: 0,
            },
        );
        Ok(FieldRevertResult {
            stamp,
            reverted_fields,
            field_versions,
        })
    })
}

mod decode;

#[cfg(test)]
#[path = "../../../tests/unit/runtime/bridge/live/tests.rs"]
mod tests;
