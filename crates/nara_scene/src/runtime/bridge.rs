//! Value-only batches for an opt-in live world session. The host chooses the schedule boundary.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicU64, Ordering},
};

use bevy_ecs::{
    prelude::{Entity, Resource, World},
    world::WorldId,
};
use nara_reflect::{
    ActionDescriptor, ActionId, ComponentFieldPath, ComponentTypeId, ComponentValue,
    RuntimeAccessError, RuntimeActionError, RuntimeActionRegistry, RuntimeCapabilities,
    RuntimeComponentCapability,
};
use thiserror::Error;

use super::{LiveEntityAddress, SceneInstanceId, SceneManager};

pub const RUNTIME_BRIDGE_PROTOCOL_VERSION: u32 = 1;
const MAX_REQUIRED_COMPONENTS: u32 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeBridgeLimits {
    pub max_batch_ops: u32,
    pub max_page_size: u32,
}

impl Default for RuntimeBridgeLimits {
    fn default() -> Self {
        Self {
            max_batch_ops: 256,
            max_page_size: 256,
        }
    }
}

/// A live protocol endpoint for one world. Opening a session installs only this resource.
#[derive(Debug, Resource)]
pub struct RuntimeBridgeSession {
    world: WorldId,
    session_id: u64,
    limits: RuntimeBridgeLimits,
}

impl RuntimeBridgeSession {
    /// Opens a new session and invalidates any earlier session on this world.
    pub fn open(world: &mut World, limits: RuntimeBridgeLimits) -> Result<u64, RuntimeBridgeError> {
        static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
        let session_id = NEXT_SESSION
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .map_err(|_| RuntimeBridgeError::SessionIdsExhausted)?;
        world.insert_resource(Self {
            world: world.id(),
            session_id,
            limits,
        });
        Ok(session_id)
    }

    #[must_use]
    pub const fn session_id(&self) -> u64 {
        self.session_id
    }

    #[must_use]
    pub const fn limits(&self) -> RuntimeBridgeLimits {
        self.limits
    }

    fn current(world: &World) -> Option<&Self> {
        world
            .get_resource::<Self>()
            .filter(|session| session.world == world.id())
    }
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    serde(deny_unknown_fields)
)]
pub struct RuntimeBatchRequest {
    pub protocol_version: u32,
    pub session: u64,
    pub expected_revision: Option<u64>,
    #[cfg_attr(
        any(feature = "serde", feature = "postcard"),
        serde(deserialize_with = "wire::deserialize_operations")
    )]
    pub operations: Vec<RuntimeOp>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    serde(rename_all = "snake_case", deny_unknown_fields)
)]
pub enum RuntimeOp {
    DescribeCapabilities,
    ListEntities {
        instance: Option<SceneInstanceId>,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_required_components")
        )]
        required_components: Vec<ComponentTypeId>,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(with = "page_index")
        )]
        offset: usize,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(with = "page_index")
        )]
        limit: usize,
    },
    ReadComponent {
        target: LiveEntityAddress,
        component: ComponentTypeId,
    },
    ReadField {
        target: LiveEntityAddress,
        component: ComponentTypeId,
        path: ComponentFieldPath,
    },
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
    InvokeAction {
        action: ActionId,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_action_args")
        )]
        args: BTreeMap<String, ComponentValue>,
    },
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct RuntimeBatchResponse {
    pub protocol_version: u32,
    pub session: u64,
    pub revision: u64,
    /// A rejected envelope has an error and no operation results.
    pub error: Option<RuntimeBridgeError>,
    pub results: Vec<RuntimeOpResult>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct RuntimeListedEntity {
    pub address: LiveEntityAddress,
    pub components: Vec<ComponentTypeId>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    serde(rename_all = "snake_case")
)]
pub enum RuntimeOpResult {
    Capabilities {
        components: Vec<RuntimeComponentCapability>,
        actions: Vec<ActionDescriptor>,
    },
    Entities {
        entities: Vec<RuntimeListedEntity>,
        next_offset: Option<u32>,
    },
    Value(ComponentValue),
    Written,
    Inserted,
    Removed(bool),
    Error(RuntimeBridgeError),
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    serde(rename_all = "snake_case")
)]
pub enum RuntimeBridgeError {
    #[error("unsupported bridge protocol version {received}, expected {expected}")]
    UnsupportedProtocol { expected: u32, received: u32 },
    #[error("the runtime bridge session is closed")]
    SessionClosed,
    #[error("runtime bridge session IDs are exhausted")]
    SessionIdsExhausted,
    #[error("runtime bridge session {received} is stale, current session is {current}")]
    StaleSession { received: u64, current: u64 },
    #[error("scene revision {expected} is stale, current revision is {current}")]
    StaleRevision { expected: u64, current: u64 },
    #[error("runtime batch exceeds the limit of {maximum} operations")]
    TooManyOperations { maximum: u32 },
    #[error("entity page exceeds the limit of {maximum} entries")]
    PageTooLarge { maximum: u32 },
    #[error("entity page offset exceeds the 32-bit range")]
    PageOffsetOutOfRange,
    #[error("there is no scene manager in this world")]
    MissingSceneManager,
    #[error("scene instance {0:?} is not ready")]
    InstanceNotReady(SceneInstanceId),
    #[error("entity address {0:?} is not live")]
    EntityNotLive(LiveEntityAddress),
    #[error(transparent)]
    Access(#[from] RuntimeAccessError),
    #[error(transparent)]
    Action(#[from] RuntimeActionError),
    #[error("entity filter exceeds the limit of {maximum} component IDs")]
    TooManyRequiredComponents { maximum: u32 },
}

/// Commits an ordered batch at an exclusive world boundary. Individual results acknowledge only
/// their own operation. A revision check applies before every operation, including after actions.
/// Use `None` to address the current revision and check each live target as it is used.
pub fn execute_runtime_batch(
    world: &mut World,
    request: RuntimeBatchRequest,
) -> RuntimeBatchResponse {
    let result = check_request(world, &request);
    let (error, results) = match result {
        Ok(()) => {
            let results = request
                .operations
                .into_iter()
                .map(|operation| {
                    check_stamp(world, request.session, request.expected_revision)
                        .and_then(|limits| execute_operation(world, limits, operation))
                        .unwrap_or_else(RuntimeOpResult::Error)
                })
                .collect();
            (None, results)
        }
        Err(error) => (Some(error), Vec::new()),
    };
    RuntimeBatchResponse {
        protocol_version: RUNTIME_BRIDGE_PROTOCOL_VERSION,
        session: RuntimeBridgeSession::current(world).map_or(0, RuntimeBridgeSession::session_id),
        revision: revision(world),
        error,
        results,
    }
}

fn revision(world: &World) -> u64 {
    world
        .get_resource::<SceneManager>()
        .map_or(0, SceneManager::revision)
}

fn check_request(world: &World, request: &RuntimeBatchRequest) -> Result<(), RuntimeBridgeError> {
    if request.protocol_version != RUNTIME_BRIDGE_PROTOCOL_VERSION {
        return Err(RuntimeBridgeError::UnsupportedProtocol {
            expected: RUNTIME_BRIDGE_PROTOCOL_VERSION,
            received: request.protocol_version,
        });
    }
    let limits = check_stamp(world, request.session, request.expected_revision)?;
    if request.operations.len() > limits.max_batch_ops as usize {
        return Err(RuntimeBridgeError::TooManyOperations {
            maximum: limits.max_batch_ops,
        });
    }
    Ok(())
}

fn check_stamp(
    world: &World,
    session_id: u64,
    expected_revision: Option<u64>,
) -> Result<RuntimeBridgeLimits, RuntimeBridgeError> {
    let session = RuntimeBridgeSession::current(world).ok_or(RuntimeBridgeError::SessionClosed)?;
    if session_id != session.session_id {
        return Err(RuntimeBridgeError::StaleSession {
            received: session_id,
            current: session.session_id,
        });
    }
    if let Some(expected) = expected_revision {
        let current = revision(world);
        if expected != current {
            return Err(RuntimeBridgeError::StaleRevision { expected, current });
        }
    }
    Ok(session.limits)
}

fn execute_operation(
    world: &mut World,
    limits: RuntimeBridgeLimits,
    operation: RuntimeOp,
) -> Result<RuntimeOpResult, RuntimeBridgeError> {
    let capabilities = world
        .get_resource::<RuntimeCapabilities>()
        .cloned()
        .unwrap_or_default();
    let result = match operation {
        RuntimeOp::DescribeCapabilities => RuntimeOpResult::Capabilities {
            components: capabilities.describe_components(),
            actions: world
                .get_resource::<RuntimeActionRegistry>()
                .map_or_else(Vec::new, RuntimeActionRegistry::describe_actions),
        },
        RuntimeOp::ListEntities {
            instance,
            required_components,
            offset,
            limit,
        } => list_entities(
            world,
            &capabilities,
            limits,
            instance,
            &required_components,
            offset,
            limit,
        )?,
        RuntimeOp::ReadComponent { target, component } => RuntimeOpResult::Value(
            capabilities.read_component(world, resolve(world, target)?, &component)?,
        ),
        RuntimeOp::ReadField {
            target,
            component,
            path,
        } => RuntimeOpResult::Value(capabilities.read_field(
            world,
            resolve(world, target)?,
            &component,
            &path,
        )?),
        RuntimeOp::WriteField {
            target,
            component,
            path,
            value,
        } => {
            capabilities.write_field(world, resolve(world, target)?, &component, &path, value)?;
            RuntimeOpResult::Written
        }
        RuntimeOp::InsertComponent {
            target,
            component,
            value,
        } => {
            capabilities.insert_component(world, resolve(world, target)?, &component, value)?;
            RuntimeOpResult::Inserted
        }
        RuntimeOp::RemoveComponent { target, component } => RuntimeOpResult::Removed(
            capabilities.remove_component(world, resolve(world, target)?, &component)?,
        ),
        RuntimeOp::InvokeAction { action, args } => {
            RuntimeOpResult::Value(RuntimeActionRegistry::invoke_action(world, &action, args)?)
        }
    };
    Ok(result)
}

fn scene_manager(world: &World) -> Result<&SceneManager, RuntimeBridgeError> {
    world
        .get_resource::<SceneManager>()
        .ok_or(RuntimeBridgeError::MissingSceneManager)
}

fn resolve(world: &World, target: LiveEntityAddress) -> Result<Entity, RuntimeBridgeError> {
    scene_manager(world)?
        .resolve_live_entity(world, target)
        .ok_or(RuntimeBridgeError::EntityNotLive(target))
}

fn list_entities(
    world: &World,
    capabilities: &RuntimeCapabilities,
    limits: RuntimeBridgeLimits,
    instance: Option<SceneInstanceId>,
    required: &[ComponentTypeId],
    offset: usize,
    limit: usize,
) -> Result<RuntimeOpResult, RuntimeBridgeError> {
    if limit > limits.max_page_size as usize {
        return Err(RuntimeBridgeError::PageTooLarge {
            maximum: limits.max_page_size,
        });
    }
    let page_start = u32::try_from(offset).map_err(|_| RuntimeBridgeError::PageOffsetOutOfRange)?;
    if required.len() > MAX_REQUIRED_COMPONENTS as usize {
        return Err(RuntimeBridgeError::TooManyRequiredComponents {
            maximum: MAX_REQUIRED_COMPONENTS,
        });
    }
    let required: BTreeSet<_> = required.iter().collect();
    for &component in &required {
        capabilities.check_read_permission(world, component)?;
    }
    let manager = scene_manager(world)?;
    if let Some(instance) = instance
        && manager.entities(instance).is_none()
    {
        return Err(RuntimeBridgeError::InstanceNotReady(instance));
    }
    let mut matches = manager
        .ready_instances()
        .filter(|(ready, _)| instance.is_none_or(|wanted| wanted == *ready))
        .flat_map(|(instance, _)| {
            manager
                .entities(instance)
                .into_iter()
                .flat_map(BTreeMap::keys)
                .map(move |&entity| LiveEntityAddress { instance, entity })
        })
        .filter_map(|address| {
            let entity = manager.resolve_live_entity(world, address)?;
            required
                .iter()
                .all(|component| capabilities.contains(world, entity, component) == Ok(true))
                .then_some((address, entity))
        })
        .skip(offset);
    let entities: Vec<_> = matches
        .by_ref()
        .take(limit)
        .map(|(address, entity)| RuntimeListedEntity {
            address,
            components: capabilities.list_entity_components(world, entity),
        })
        .collect();
    let next_offset = if limit > 0 && matches.next().is_some() {
        page_start.checked_add(entities.len() as u32)
    } else {
        None
    };
    Ok(RuntimeOpResult::Entities {
        entities,
        next_offset,
    })
}

/// Maximum encoded request length for either byte entry point.
#[cfg(any(feature = "serde", feature = "postcard"))]
pub const MAX_RUNTIME_BRIDGE_REQUEST_BYTES: usize = 1024 * 1024;

/// Maximum encoded response length for either byte entry point.
#[cfg(any(feature = "serde", feature = "postcard"))]
pub const MAX_RUNTIME_BRIDGE_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

#[cfg(any(feature = "serde", feature = "postcard"))]
#[derive(Debug, Error)]
pub enum RuntimeBridgeCodecError {
    #[error("runtime bridge request exceeds {MAX_RUNTIME_BRIDGE_REQUEST_BYTES} bytes")]
    RequestTooLarge,
    #[error("could not decode runtime bridge request: {0}")]
    Decode(String),
    #[error("could not encode runtime bridge response after execution: {0}")]
    Encode(String),
    #[error(
        "runtime bridge response after execution exceeds {MAX_RUNTIME_BRIDGE_RESPONSE_BYTES} bytes"
    )]
    ResponseTooLarge,
}

#[cfg(any(feature = "serde", feature = "postcard"))]
fn check_request_size(bytes: &[u8]) -> Result<(), RuntimeBridgeCodecError> {
    if bytes.len() > MAX_RUNTIME_BRIDGE_REQUEST_BYTES {
        return Err(RuntimeBridgeCodecError::RequestTooLarge);
    }
    Ok(())
}

#[cfg(feature = "serde")]
/// Executes a JSON batch and encodes a bounded response. Encoding errors can follow committed operations.
pub fn execute_runtime_batch_json(
    world: &mut World,
    request_json: &[u8],
) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
    use nara_reflect::runtime_wire::{decode_json, encode_json_to_writer};

    check_request_size(request_json)?;
    let request = decode_json(request_json)
        .map_err(|error| RuntimeBridgeCodecError::Decode(error.to_string()))?;
    let response = execute_runtime_batch(world, request);
    let mut output = wire::ResponseWriter::default();
    let result = encode_json_to_writer(&mut output, &response);
    output.finish(result)
}

#[cfg(feature = "postcard")]
/// Executes a Postcard batch and encodes a bounded response. Encoding errors can follow committed operations.
pub fn execute_runtime_batch_postcard(
    world: &mut World,
    request_bytes: &[u8],
) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
    use nara_reflect::runtime_wire::{decode_postcard_prefix, encode_postcard_to_writer};

    check_request_size(request_bytes)?;
    let (request, tail) = decode_postcard_prefix(request_bytes)
        .map_err(|error| RuntimeBridgeCodecError::Decode(error.to_string()))?;
    if !tail.is_empty() {
        return Err(RuntimeBridgeCodecError::Decode(
            "trailing bytes after the batch".into(),
        ));
    }
    let response = execute_runtime_batch(world, request);
    let mut output = wire::ResponseWriter::default();
    let result = encode_postcard_to_writer(&response, &mut output).map(|_| ());
    output.finish(result)
}

#[cfg(any(feature = "serde", feature = "postcard"))]
mod wire {
    use std::{collections::btree_map::Entry, fmt, io, marker::PhantomData};

    use serde::{
        Deserialize, Deserializer,
        de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
    };

    use super::{
        BTreeMap, ComponentTypeId, ComponentValue, MAX_REQUIRED_COMPONENTS,
        MAX_RUNTIME_BRIDGE_RESPONSE_BYTES, RuntimeBridgeCodecError, RuntimeOp,
    };

    const MAX_WIRE_OPERATIONS: usize = 4_096;
    const MAX_ACTION_ARGS: usize = 256;

    pub(super) fn deserialize_operations<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<RuntimeOp>, D::Error> {
        deserializer.deserialize_seq(BoundedSequence {
            maximum: MAX_WIRE_OPERATIONS,
            name: "batch operations",
            item: PhantomData,
        })
    }

    pub(super) fn deserialize_required_components<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<ComponentTypeId>, D::Error> {
        deserializer.deserialize_seq(BoundedSequence {
            maximum: MAX_REQUIRED_COMPONENTS as usize,
            name: "required component IDs",
            item: PhantomData,
        })
    }

    struct BoundedSequence<T> {
        maximum: usize,
        name: &'static str,
        item: PhantomData<T>,
    }

    impl<'de, T: Deserialize<'de>> Visitor<'de> for BoundedSequence<T> {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "at most {} {}", self.maximum, self.name)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Vec<T>, A::Error> {
            let hint = sequence.size_hint().unwrap_or_default();
            if hint > self.maximum {
                return Err(de::Error::invalid_length(hint, &self));
            }
            let mut items = Vec::with_capacity(hint);
            while items.len() < self.maximum {
                let Some(item) = sequence.next_element()? else {
                    return Ok(items);
                };
                items.push(item);
            }
            sequence.next_element_seed(RejectExtra {
                length: self.maximum + 1,
                expected: &self,
            })?;
            Ok(items)
        }
    }

    // Reject the first excess entry before decoding its contents when a length hint is missing.
    struct RejectExtra<'a> {
        length: usize,
        expected: &'a dyn de::Expected,
    }

    impl<'de> DeserializeSeed<'de> for RejectExtra<'_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, _: D) -> Result<(), D::Error> {
            Err(de::Error::invalid_length(self.length, self.expected))
        }
    }

    pub(super) fn deserialize_action_args<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<String, ComponentValue>, D::Error> {
        deserializer.deserialize_map(ActionArgsVisitor)
    }

    struct ActionArgsVisitor;

    impl<'de> Visitor<'de> for ActionArgsVisitor {
        type Value = BTreeMap<String, ComponentValue>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "at most {MAX_ACTION_ARGS} action arguments")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            if let Some(length) = map.size_hint()
                && length > MAX_ACTION_ARGS
            {
                return Err(de::Error::invalid_length(length, &self));
            }
            let mut args = BTreeMap::new();
            while let Some(key) = map.next_key()? {
                if args.len() == MAX_ACTION_ARGS {
                    return Err(de::Error::invalid_length(MAX_ACTION_ARGS + 1, &self));
                }
                let Entry::Vacant(entry) = args.entry(key) else {
                    return Err(de::Error::custom("duplicate action argument key"));
                };
                entry.insert(map.next_value()?);
            }
            Ok(args)
        }
    }

    #[derive(Default)]
    pub(super) struct ResponseWriter {
        bytes: Vec<u8>,
        too_large: bool,
    }

    impl ResponseWriter {
        pub(super) fn finish(
            self,
            result: Result<(), impl fmt::Display>,
        ) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
            if self.too_large {
                return Err(RuntimeBridgeCodecError::ResponseTooLarge);
            }
            result.map_err(|error| RuntimeBridgeCodecError::Encode(error.to_string()))?;
            Ok(self.bytes)
        }
    }

    impl io::Write for ResponseWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > MAX_RUNTIME_BRIDGE_RESPONSE_BYTES - self.bytes.len() {
                self.too_large = true;
                return Err(io::Error::other("response byte limit exceeded"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}

#[cfg(any(feature = "serde", feature = "postcard"))]
mod page_index {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        index: &usize,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let index = u32::try_from(*index).map_err(serde::ser::Error::custom)?;
        serializer.serialize_u32(index)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<usize, D::Error> {
        let index = u32::deserialize(deserializer)?;
        usize::try_from(index).map_err(serde::de::Error::custom)
    }
}
