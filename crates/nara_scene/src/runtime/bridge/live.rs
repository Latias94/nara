//! Stamped inspection and reliable writes for live bridge sessions.

use std::{collections::VecDeque, io};

use nara_core::{AssetId, DocumentId};
use nara_ecs::{Messages, Resource, bevy_ecs::message::MessageCursor};
use nara_reflect::{
    RuntimeAccessError::*,
    runtime_wire::{decode_json_seed, encode_json_to_writer},
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FencedWrite {
    pub operation: RuntimeOp,
    /// Requires read access to the field and applies only to `WriteField`.
    #[serde(default, deserialize_with = "wire::deserialize_option_component_value")]
    pub expected_value: Option<ComponentValue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReliableWritePayload {
    pub fence: LiveFence,
    pub expected_revision: Option<u64>,
    #[serde(deserialize_with = "deserialize_writes")]
    pub operations: Vec<FencedWrite>,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveBridgeResponse {
    Capabilities(LiveCapabilities),
    Field {
        stamp: LiveSampleStamp,
        #[serde(deserialize_with = "wire::deserialize_component_value")]
        value: ComponentValue,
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
    #[error("a value precondition requires a field write")]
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
            window_capacity: 256,
            byte_budget: 64 * 1024,
        }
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
        world.insert_resource(LiveSession {
            epoch,
            world: world.id(),
            limits,
            startup,
            main_scene,
            activation_cursor,
            capacity,
            receipts: VecDeque::new(),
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
        self.callers.push((key.caller_id, 0));
        Ok(self.callers.len() - 1)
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
    observe_live_startup(world);
    match dispatch(world, stamp, request) {
        Ok(result) => result,
        Err(error) => (LiveBridgeResponse::Error(error), false),
    }
}

fn dispatch(
    world: &mut World,
    stamp: LiveSampleStamp,
    request: LiveBridgeRequest,
) -> Result<(LiveBridgeResponse, bool), LiveBridgeError> {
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
            let value = read_field(world, target, &component, &path)
                .map_err(|error| LiveBridgeError::ReadFailed(error.into()))?;
            let value = budget
                .reserve_value(&value)
                .map_err(|_| LiveBridgeError::ResponseUnavailable)?;
            LiveBridgeResponse::Field { stamp, value }
        }
        LiveBridgeRequest::LookupOperationStatus(key) => {
            LiveBridgeResponse::OperationStatus(live.lookup(key))
        }
        LiveBridgeRequest::ReliableWrite(batch) => {
            return world.resource_scope(|world, mut live: nara_ecs::Mut<LiveSession>| {
                let (receipt, mutated) = write_batch(world, &mut live, limits, stamp, batch)?;
                Ok((LiveBridgeResponse::Receipt(receipt), mutated))
            });
        }
    };
    Ok((response, false))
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

fn read_field(
    world: &World,
    target: LiveEntityAddress,
    component: &ComponentTypeId,
    path: &ComponentFieldPath,
) -> Result<ComponentValue, RuntimeBridgeError> {
    let entity = resolve(world, target)?;
    let capabilities = world
        .get_resource::<RuntimeCapabilities>()
        .cloned()
        .unwrap_or_default();
    Ok(capabilities.read_field(world, entity, component, path)?)
}

fn write_batch(
    world: &mut World,
    live: &mut LiveSession,
    limits: RuntimeBridgeLimits,
    stamp: LiveSampleStamp,
    batch: ReliableWriteBatch,
) -> Result<(ReliableWriteReceipt, bool), LiveBridgeError> {
    let ReliableWriteBatch { key, payload } = batch;
    if key.session_epoch != live.epoch {
        return Err(LiveBridgeError::SessionMismatch);
    }
    if payload.digest()? != key.request_digest {
        return Err(LiveBridgeError::DigestMismatch);
    }
    match live.lookup(key) {
        OperationStatus::Recorded { receipt } => return Ok((receipt, false)),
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
    let fence_result = payload.fence.check(stamp);
    let mut mutated = false;
    for (index, write) in payload.operations.into_iter().enumerate() {
        let result = fence_result.and_then(|()| {
            if payload
                .expected_revision
                .is_some_and(|expected| expected != revision(world))
            {
                return Err(LiveWriteError::StaleRevision);
            }
            apply_write(world, limits, write)
        });
        match result {
            Ok(changed) => mutated |= changed,
            Err(error) => {
                receipt.failed_op = Some(FailedWrite {
                    index: index as u32,
                    error,
                });
                receipt.unattempted_suffix = (count - index - 1) as u32;
                break;
            }
        }
        receipt.committed_prefix += 1;
    }
    if live.receipts.len() == live.capacity {
        live.receipts.pop_front();
    }
    live.receipts.push_back(receipt);
    live.callers[caller].1 = key.op_id;
    Ok((receipt, mutated))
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
            if let Some(expected) = write.expected_value
                && !same_value(&read_field(world, *target, component, path)?, &expected)
            {
                return Err(LiveWriteError::ExpectedValueMismatch);
            }
            written_entity = Some(resolve(world, *target)?);
        }
        RuntimeOp::InsertComponent { .. }
        | RuntimeOp::RemoveComponent { .. }
        | RuntimeOp::WriteTransforms2d { .. }
        | RuntimeOp::WriteTransforms3d { .. } => {
            if write.expected_value.is_some() {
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
        RuntimeOp::WriteTransforms2d { targets, values } => {
            return Ok(super::transforms::write::<super::Transform2d>(
                world,
                &capabilities,
                limits,
                &targets,
                &values,
            )?);
        }
        RuntimeOp::WriteTransforms3d { targets, values } => {
            return Ok(super::transforms::write::<super::Transform3d>(
                world,
                &capabilities,
                limits,
                &targets,
                &values,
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

fn same_value(left: &ComponentValue, right: &ComponentValue) -> bool {
    match (left, right) {
        (ComponentValue::F64(left), ComponentValue::F64(right)) => {
            left.get().to_bits() == right.get().to_bits()
        }
        (ComponentValue::PackedF32(left), ComponentValue::PackedF32(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| left.to_bits() == right.to_bits())
        }
        (ComponentValue::List(left), ComponentValue::List(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| same_value(left, right))
        }
        (ComponentValue::Map(left), ComponentValue::Map(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|((left_key, left), (right_key, right))| {
                        left_key == right_key && same_value(left, right)
                    })
        }
        _ => left == right,
    }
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
    let (response, mutated) = match check_request_size(bytes)
        .ok()
        .and_then(|()| decode_json_seed(bytes, LiveSession::decode_seed(world)).ok())
    {
        Some(request) => execute_live_bridge_observed(world, stamp, request),
        None => (
            LiveBridgeResponse::Error(LiveBridgeError::InvalidRequest),
            false,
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
        .map(|bytes| (bytes, mutated))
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

mod decode;

#[cfg(test)]
#[path = "../../../tests/unit/runtime/bridge/live/tests.rs"]
mod tests;
