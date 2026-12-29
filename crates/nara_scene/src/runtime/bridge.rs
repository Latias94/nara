//! Value-only batches for an opt-in live world session. The host chooses the schedule boundary.

use std::{
    collections::{BTreeMap, BTreeSet},
    mem::size_of_val,
    sync::atomic::{AtomicU64, Ordering},
};

use nara_ecs::{Entity, Resource, World, bevy_ecs::world::WorldId};
#[cfg(any(feature = "serde", feature = "postcard"))]
use nara_reflect::ComponentValueDecodeBudget;
use nara_reflect::{
    ActionDescriptor, ActionParamSchema, ComponentFieldPath, ComponentFieldPathSegment,
    ComponentTypeId, ComponentValue, FieldScope, RuntimeAccessError, RuntimeActionError,
    RuntimeActionId, RuntimeActionRegistry, RuntimeCapabilities, RuntimeComponentCapability,
};
use thiserror::Error;

use super::{LiveEntityAddress, SceneInstanceId, SceneManager};

mod actions;
#[cfg(feature = "serde")]
pub mod live;
#[cfg(any(feature = "serde", feature = "postcard"))]
mod request_decode;
pub mod script_host;
mod transforms;

pub const RUNTIME_BRIDGE_PROTOCOL_VERSION: u32 = 1;
pub const MAX_BULK_TRANSFORMS: u32 = 4_096;
const MAX_REQUIRED_COMPONENTS: u32 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RuntimeBridgeLimits {
    pub max_batch_ops: u32,
    pub max_page_size: u32,
    pub max_bulk_transforms: u32,
    /// Local scheduling policy. It is never negotiated by a remote client.
    #[cfg_attr(feature = "serde", serde(skip))]
    pub script: script_host::ScriptStepLimits,
}

impl Default for RuntimeBridgeLimits {
    fn default() -> Self {
        Self {
            max_batch_ops: 256,
            max_page_size: 256,
            max_bulk_transforms: MAX_BULK_TRANSFORMS,
            script: Default::default(),
        }
    }
}

impl RuntimeBridgeLimits {
    fn bulk_transform_cap(self) -> u32 {
        self.max_bulk_transforms.min(MAX_BULK_TRANSFORMS)
    }
}

/// A live protocol endpoint for one world. Opening a session installs only this resource.
#[derive(Debug, Resource)]
pub struct RuntimeBridgeSession {
    world: WorldId,
    session_id: u64,
    limits: RuntimeBridgeLimits,
    actions: std::sync::Arc<std::sync::Mutex<actions::ActionCache>>,
}

impl RuntimeBridgeSession {
    /// Opens a new session and invalidates any earlier session on this world.
    pub fn open(world: &mut World, limits: RuntimeBridgeLimits) -> Result<u64, RuntimeBridgeError> {
        static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
        let session_id = NEXT_SESSION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .map_err(|_| RuntimeBridgeError::SessionIdsExhausted)?;
        world.insert_resource(Self {
            world: world.id(),
            session_id,
            limits,
            actions: Default::default(),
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
    /// An address-ordered page starting strictly after the supplied address.
    ListEntities {
        instance: Option<SceneInstanceId>,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_required_components")
        )]
        required_components: Vec<ComponentTypeId>,
        after: Option<LiveEntityAddress>,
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
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_component_value")
        )]
        value: ComponentValue,
    },
    InsertComponent {
        target: LiveEntityAddress,
        component: ComponentTypeId,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_component_value")
        )]
        value: ComponentValue,
    },
    RemoveComponent {
        target: LiveEntityAddress,
        component: ComponentTypeId,
    },
    /// A supplied ID deduplicates the last 256 committed IDs in this session. Up to 8 MiB of
    /// results are retained, with older values reduced to truncated receipts. Reuse the same
    /// action and arguments only. Never retry after eviction or session replacement without
    /// reconciling world state. Revision and capability checks still apply on replay.
    InvokeAction {
        action: RuntimeActionId,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_action_args")
        )]
        args: BTreeMap<String, ComponentValue>,
        #[cfg_attr(any(feature = "serde", feature = "postcard"), serde(default))]
        operation_id: Option<u64>,
    },
    ReadTransformsXy {
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_transform_targets")
        )]
        targets: Vec<LiveEntityAddress>,
    },
    WriteTransformsXy {
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_transform_targets")
        )]
        targets: Vec<LiveEntityAddress>,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_transform_values::<2, _>")
        )]
        values: Vec<f32>,
    },
    ReadTransforms {
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_transform_targets")
        )]
        targets: Vec<LiveEntityAddress>,
    },
    WriteTransforms {
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_transform_targets")
        )]
        targets: Vec<LiveEntityAddress>,
        #[cfg_attr(
            any(feature = "serde", feature = "postcard"),
            serde(deserialize_with = "wire::deserialize_transform_values::<10, _>")
        )]
        values: Vec<f32>,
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
    /// A rejected envelope has no results. If a later operation exhausts the response budget,
    /// earlier confirmations remain in order. Only the unreported suffix was stopped.
    pub error: Option<RuntimeBridgeError>,
    pub results: Vec<RuntimeOpResult>,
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
        entities: Vec<LiveEntityAddress>,
        next_cursor: Option<LiveEntityAddress>,
        has_more: bool,
    },
    Value(ComponentValue),
    Written,
    Inserted,
    Removed(bool),
    Error(RuntimeBridgeError),
    TransformsXy {
        values: Vec<f32>,
    },
    Transforms {
        values: Vec<f32>,
    },
    /// The action committed. Never repeat its side effects to recover a truncated value.
    /// Successful unkeyed actions with a complete value return `Value` directly.
    ActionReceipt {
        operation_id: Option<u64>,
        /// Logical heap charge of the result, excluding the fixed receipt itself.
        result_bytes: u64,
        /// The value exceeded the response limit or has left the session's value cache.
        result_truncated: bool,
        value: Option<ComponentValue>,
    },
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
    #[error("packed transform operation exceeds the limit of {maximum} targets")]
    TooManyTransformTargets { maximum: u32 },
    #[error("runtime bridge batch exceeds its response budget")]
    ResponseBudgetExceeded,
    #[error("operation ID {operation_id} already committed with different action or arguments")]
    OperationConflict { operation_id: u64 },
    #[error("operation ID {operation_id} is already executing")]
    OperationInProgress { operation_id: u64 },
    #[error("action arguments cannot be encoded for idempotency")]
    InvalidActionArguments,
}

/// Commits an ordered batch at an exclusive world boundary. Individual results acknowledge only
/// their own operation. A revision check applies before every operation, including after actions.
/// Use `None` to address the current revision and check each live target as it is used.
pub fn execute_runtime_batch(
    world: &mut World,
    request: RuntimeBatchRequest,
) -> RuntimeBatchResponse {
    execute_metered(
        world,
        request,
        &mut ResponseBudget(MAX_RUNTIME_BRIDGE_RESPONSE_BYTES),
        None,
        (),
        |_, _| true,
    )
}

fn execute_metered<S: Copy>(
    world: &mut World,
    request: RuntimeBatchRequest,
    budget: &mut ResponseBudget,
    grants: Option<&script_host::ScriptGrantRequirements>,
    mut state: S,
    mut measure: impl FnMut(&mut S, Option<&RuntimeOpResult>) -> bool,
) -> RuntimeBatchResponse {
    let mut error = check_request(world, &request).err();
    let mut results = Vec::new();
    if error.is_none() {
        for operation in request.operations {
            let premeasured = matches!(
                &operation,
                RuntimeOp::InvokeAction { .. }
                    | RuntimeOp::WriteField { .. }
                    | RuntimeOp::InsertComponent { .. }
                    | RuntimeOp::RemoveComponent { .. }
                    | RuntimeOp::WriteTransforms { .. }
                    | RuntimeOp::WriteTransformsXy { .. }
            );
            // The inline result slot includes the fixed confirmation even with zero heap budget.
            // Confirmations are reserved before mutation. Commit the encoded charge only
            // for a successful operation, so an error replaces its reservation in full.
            let mut trial = state;
            let measured = budget.reserve::<RuntimeOpResult>(1).and_then(|()| {
                let limits = check_stamp(world, request.session, request.expected_revision)?;
                execute_operation(world, limits, operation, budget, grants, &mut |item| {
                    measure(&mut trial, item)
                })
            });
            let result = match measured {
                Err(RuntimeBridgeError::ResponseBudgetExceeded) => {
                    error = Some(RuntimeBridgeError::ResponseBudgetExceeded);
                    break;
                }
                Err(other) => {
                    if budget.reserve_error(&other).is_err() {
                        error = Some(RuntimeBridgeError::ResponseBudgetExceeded);
                        break;
                    }
                    RuntimeOpResult::Error(other)
                }
                Ok(result) if premeasured => {
                    state = trial;
                    results.push(result);
                    continue;
                }
                Ok(result) => result,
            };
            if !measure(&mut state, Some(&result)) {
                error = Some(RuntimeBridgeError::ResponseBudgetExceeded);
                break;
            }
            results.push(result);
        }
    }
    RuntimeBatchResponse {
        protocol_version: RUNTIME_BRIDGE_PROTOCOL_VERSION,
        session: RuntimeBridgeSession::current(world).map_or(0, RuntimeBridgeSession::session_id),
        revision: revision(world),
        error,
        results,
    }
}

#[derive(Clone, Copy)]
struct ResponseBudget(usize);

impl ResponseBudget {
    fn reserve<T>(&mut self, count: usize) -> Result<(), RuntimeBridgeError> {
        self.reserve_bytes(count.saturating_mul(std::mem::size_of::<T>()))
    }

    fn reserve_bytes(&mut self, bytes: usize) -> Result<(), RuntimeBridgeError> {
        self.0 = self
            .0
            .checked_sub(bytes)
            .ok_or(RuntimeBridgeError::ResponseBudgetExceeded)?;
        Ok(())
    }

    // Count logical payload bytes, including inline list and map storage. The returned clone
    // owns compact strings, keys and vectors so uncharged allocator slack cannot escape.
    fn reserve_value(
        &mut self,
        value: &ComponentValue,
    ) -> Result<ComponentValue, RuntimeBridgeError> {
        self.reserve_bytes(Self::value_bytes(value))?;
        Ok(value.clone())
    }

    fn value_bytes(root: &ComponentValue) -> usize {
        fn visit(value: &ComponentValue, depth: usize) -> usize {
            // Stay within the depth supported by the wire codecs, including the envelope.
            if depth > 48 {
                return usize::MAX;
            }
            match value {
                ComponentValue::Null
                | ComponentValue::Bool(_)
                | ComponentValue::I64(_)
                | ComponentValue::U64(_)
                | ComponentValue::F64(_)
                | ComponentValue::AssetReference(_)
                | ComponentValue::EntityReference(_) => 0,
                ComponentValue::String(text) => text.len(),
                ComponentValue::List(items) => items
                    .iter()
                    .fold(size_of_val(items.as_slice()), |total, child| {
                        total.saturating_add(visit(child, depth + 1))
                    }),
                ComponentValue::Map(entries) => entries.iter().fold(
                    entries
                        .len()
                        .saturating_mul(size_of::<(String, ComponentValue)>()),
                    |total, (key, child)| {
                        total
                            .saturating_add(key.len())
                            .saturating_add(visit(child, depth + 1))
                    },
                ),
                ComponentValue::PackedU16(items) => size_of_val(items.as_slice()),
                ComponentValue::PackedU32(items) => size_of_val(items.as_slice()),
                ComponentValue::PackedI32(items) => size_of_val(items.as_slice()),
                ComponentValue::PackedF32(items) => size_of_val(items.as_slice()),
                ComponentValue::Bytes(bytes) => bytes.len(),
            }
        }
        visit(root, 0)
    }

    fn reserve_error(&mut self, error: &RuntimeBridgeError) -> Result<(), RuntimeBridgeError> {
        match error {
            RuntimeBridgeError::Action(action) => match action {
                RuntimeActionError::Handler(message) => self.reserve_bytes(message.capacity()),
                RuntimeActionError::UnknownAction(id) => self.reserve_bytes(id.as_str().len()),
                RuntimeActionError::MissingArgument { action, name }
                | RuntimeActionError::UnknownArgument { action, name }
                | RuntimeActionError::ArgumentKind { action, name, .. } => {
                    self.reserve_bytes(action.as_str().len())?;
                    self.reserve_bytes(name.capacity())
                }
                RuntimeActionError::QueueFull => Ok(()),
            },
            RuntimeBridgeError::Access(access) => self.reserve_bytes(access.to_string().len()),
            _ => Ok(()),
        }
    }

    fn reserve_field_scope(&mut self, scope: &FieldScope) -> Result<(), RuntimeBridgeError> {
        if let FieldScope::AllowList(paths) = scope {
            self.reserve::<ComponentFieldPath>(paths.len())?;
            for path in paths {
                self.reserve::<ComponentFieldPathSegment>(path.segments().len())?;
                for segment in path.segments() {
                    if let ComponentFieldPathSegment::Field(name)
                    | ComponentFieldPathSegment::Variant(name) = segment
                    {
                        self.reserve_bytes(name.capacity())?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn reserve_capabilities(
        &mut self,
        components: &[RuntimeComponentCapability],
        actions: &[ActionDescriptor],
    ) -> Result<(), RuntimeBridgeError> {
        self.reserve::<RuntimeComponentCapability>(components.len())?;
        for capability in components {
            self.reserve_bytes(capability.component.as_str().len())?;
            self.reserve_field_scope(&capability.permissions.read)?;
            self.reserve_field_scope(&capability.permissions.write)?;
        }
        self.reserve::<ActionDescriptor>(actions.len())?;
        for action in actions {
            self.reserve_bytes(action.id.as_str().len())?;
            self.reserve_bytes(action.doc.capacity())?;
            self.reserve::<ActionParamSchema>(action.params.capacity())?;
            for param in &action.params {
                self.reserve_bytes(param.name.capacity())?;
                self.reserve_bytes(param.doc.capacity())?;
            }
        }
        Ok(())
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
    budget: &mut ResponseBudget,
    grants: Option<&script_host::ScriptGrantRequirements>,
    measure: &mut impl FnMut(Option<&RuntimeOpResult>) -> bool,
) -> Result<RuntimeOpResult, RuntimeBridgeError> {
    let capabilities = world
        .get_resource::<RuntimeCapabilities>()
        .cloned()
        .unwrap_or_default();
    let result = match operation {
        RuntimeOp::DescribeCapabilities => {
            let components = capabilities.describe_components();
            let actions = world
                .get_resource::<RuntimeActionRegistry>()
                .map_or_else(Vec::new, RuntimeActionRegistry::describe_actions);
            budget.reserve_capabilities(&components, &actions)?;
            RuntimeOpResult::Capabilities {
                components,
                actions,
            }
        }
        RuntimeOp::ListEntities {
            instance,
            required_components,
            after,
            limit,
        } => list_entities(
            world,
            &capabilities,
            limits,
            instance,
            EntityPage {
                required: &required_components,
                after,
                limit,
            },
            budget,
        )?,
        RuntimeOp::ReadComponent { target, component } => {
            let entity = resolve(world, target)?;
            let value = match grants
                .and_then(|g| g.components.get(&component))
                .map(|p| &p.read)
            {
                Some(FieldScope::AllowList(paths)) => ComponentValue::Map(
                    paths
                        .iter()
                        .map(|path| {
                            Ok((
                                path.to_string(),
                                capabilities.read_field(world, entity, &component, path)?,
                            ))
                        })
                        .collect::<Result<_, RuntimeAccessError>>()?,
                ),
                _ => capabilities.read_component(world, entity, &component)?,
            };
            RuntimeOpResult::Value(budget.reserve_value(&value)?)
        }
        RuntimeOp::ReadField {
            target,
            component,
            path,
        } => {
            let value =
                capabilities.read_field(world, resolve(world, target)?, &component, &path)?;
            RuntimeOpResult::Value(budget.reserve_value(&value)?)
        }
        RuntimeOp::WriteField {
            target,
            component,
            path,
            value,
        } => {
            measure_written(measure)?;
            capabilities.write_field(world, resolve(world, target)?, &component, &path, value)?;
            #[cfg(feature = "serde")]
            live::record_field_write(world, target, component, path);
            RuntimeOpResult::Written
        }
        RuntimeOp::InsertComponent {
            target,
            component,
            value,
        } => {
            measure_confirmation(measure, RuntimeOpResult::Inserted)?;
            capabilities.insert_component(world, resolve(world, target)?, &component, value)?;
            #[cfg(feature = "serde")]
            live::record_field_write(world, target, component, ComponentFieldPath::empty());
            RuntimeOpResult::Inserted
        }
        RuntimeOp::RemoveComponent { target, component } => {
            let entity = resolve(world, target)?;
            // false is the longer JSON spelling. Both booleans use one Postcard byte.
            measure_confirmation(measure, RuntimeOpResult::Removed(false))?;
            let removed = capabilities.remove_component(world, entity, &component)?;
            #[cfg(feature = "serde")]
            if removed {
                live::record_field_write(world, target, component, ComponentFieldPath::empty());
            }
            RuntimeOpResult::Removed(removed)
        }
        RuntimeOp::InvokeAction {
            action,
            args,
            operation_id,
        } => actions::invoke(world, action, args, operation_id, budget, measure)?,
        RuntimeOp::ReadTransformsXy { targets } => RuntimeOpResult::TransformsXy {
            values: transforms::read(
                transforms::PackedTransform::Xy,
                world,
                &capabilities,
                limits,
                &targets,
                budget,
            )?,
        },
        RuntimeOp::WriteTransformsXy { targets, values } => {
            transforms::write(
                transforms::PackedTransform::Xy,
                world,
                &capabilities,
                limits,
                &targets,
                &values,
                || measure_written(measure),
            )?;
            RuntimeOpResult::Written
        }
        RuntimeOp::ReadTransforms { targets } => RuntimeOpResult::Transforms {
            values: transforms::read(
                transforms::PackedTransform::Trs,
                world,
                &capabilities,
                limits,
                &targets,
                budget,
            )?,
        },
        RuntimeOp::WriteTransforms { targets, values } => {
            transforms::write(
                transforms::PackedTransform::Trs,
                world,
                &capabilities,
                limits,
                &targets,
                &values,
                || measure_written(measure),
            )?;
            RuntimeOpResult::Written
        }
    };
    Ok(result)
}

fn measure_written(
    measure: &mut impl FnMut(Option<&RuntimeOpResult>) -> bool,
) -> Result<(), RuntimeBridgeError> {
    measure_confirmation(measure, RuntimeOpResult::Written)
}

fn measure_confirmation(
    measure: &mut impl FnMut(Option<&RuntimeOpResult>) -> bool,
    confirmation: RuntimeOpResult,
) -> Result<(), RuntimeBridgeError> {
    measure(Some(&confirmation))
        .then_some(())
        .ok_or(RuntimeBridgeError::ResponseBudgetExceeded)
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

struct EntityPage<'a> {
    required: &'a [ComponentTypeId],
    after: Option<LiveEntityAddress>,
    limit: usize,
}

fn list_entities(
    world: &World,
    capabilities: &RuntimeCapabilities,
    limits: RuntimeBridgeLimits,
    instance: Option<SceneInstanceId>,
    page: EntityPage<'_>,
    budget: &mut ResponseBudget,
) -> Result<RuntimeOpResult, RuntimeBridgeError> {
    let EntityPage {
        required,
        after,
        limit,
    } = page;
    if limit > limits.max_page_size as usize {
        return Err(RuntimeBridgeError::PageTooLarge {
            maximum: limits.max_page_size,
        });
    }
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
        .live_entities_after(world, instance, after)
        .filter_map(|(address, entity)| {
            required
                .iter()
                .all(|component| capabilities.contains(world, entity, component) == Ok(true))
                .then_some(address)
        });
    let mut entities = Vec::new();
    for address in matches.by_ref().take(limit) {
        budget.reserve::<LiveEntityAddress>(1)?;
        entities.push(address);
    }
    let has_more = matches.next().is_some();
    Ok(RuntimeOpResult::Entities {
        next_cursor: entities.last().copied().filter(|_| has_more),
        entities,
        has_more,
    })
}

/// Maximum encoded request length for either byte entry point.
#[cfg(any(feature = "serde", feature = "postcard"))]
pub const MAX_RUNTIME_BRIDGE_REQUEST_BYTES: usize = 1024 * 1024;

/// Maximum encoded response length for either byte entry point.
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
    execute_json_metered(
        world,
        request_json,
        &mut ResponseBudget(MAX_RUNTIME_BRIDGE_RESPONSE_BYTES),
        None,
        MAX_RUNTIME_BRIDGE_RESPONSE_BYTES,
    )
}

#[cfg(feature = "serde")]
fn execute_json_metered(
    world: &mut World,
    request_json: &[u8],
    memory: &mut ResponseBudget,
    grants: Option<&script_host::ScriptGrantRequirements>,
    maximum: usize,
) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
    use nara_reflect::runtime_wire::{decode_json_seed, encode_json_to_writer};

    check_request_size(request_json)?;
    let request = decode_json_seed(request_json, request_decode::RequestSeed::new(world))
        .map_err(|error| RuntimeBridgeCodecError::Decode(error.to_string()))?;
    let budget = wire::EncodedBudget::new(maximum);
    if budget.exhausted {
        return Err(RuntimeBridgeCodecError::ResponseTooLarge);
    }
    let mut encode_error = None;
    let response = execute_metered(world, request, memory, grants, budget, |budget, result| {
        budget.measure(result, &mut encode_error, |trial, result| {
            encode_json_to_writer(trial, result)
        })
    });
    if let Some(error) = encode_error
        && response.results.is_empty()
    {
        return Err(RuntimeBridgeCodecError::Encode(error));
    }
    if response.results.is_empty()
        && response.error == Some(RuntimeBridgeError::ResponseBudgetExceeded)
    {
        return Err(RuntimeBridgeCodecError::ResponseTooLarge);
    }
    let mut output = wire::FrameWriter::new(maximum);
    let result = encode_json_to_writer(&mut output, &response);
    output.finish(result)
}

#[cfg(feature = "postcard")]
/// Executes a Postcard batch and encodes a bounded response. Encoding errors can follow committed operations.
pub fn execute_runtime_batch_postcard(
    world: &mut World,
    request_bytes: &[u8],
) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
    execute_postcard_metered(
        world,
        request_bytes,
        &mut ResponseBudget(MAX_RUNTIME_BRIDGE_RESPONSE_BYTES),
        None,
        MAX_RUNTIME_BRIDGE_RESPONSE_BYTES,
    )
}

#[cfg(feature = "postcard")]
fn execute_postcard_metered(
    world: &mut World,
    request_bytes: &[u8],
    memory: &mut ResponseBudget,
    grants: Option<&script_host::ScriptGrantRequirements>,
    maximum: usize,
) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
    use nara_reflect::runtime_wire::{decode_postcard_seed, encode_postcard_to_writer};

    check_request_size(request_bytes)?;
    let (request, tail) =
        decode_postcard_seed(request_bytes, request_decode::RequestSeed::new(world))
            .map_err(|error| RuntimeBridgeCodecError::Decode(error.to_string()))?;
    if !tail.is_empty() {
        return Err(RuntimeBridgeCodecError::Decode(
            "trailing bytes after the batch".into(),
        ));
    }
    let budget = wire::EncodedBudget::new(maximum);
    if budget.exhausted {
        return Err(RuntimeBridgeCodecError::ResponseTooLarge);
    }
    let mut encode_error = None;
    let response = execute_metered(world, request, memory, grants, budget, |budget, result| {
        budget.measure(result, &mut encode_error, |trial, result| {
            encode_postcard_to_writer(result, trial).map(|_| ())
        })
    });
    if let Some(error) = encode_error
        && response.results.is_empty()
    {
        return Err(RuntimeBridgeCodecError::Encode(error));
    }
    if response.results.is_empty()
        && response.error == Some(RuntimeBridgeError::ResponseBudgetExceeded)
    {
        return Err(RuntimeBridgeCodecError::ResponseTooLarge);
    }
    let mut output = wire::FrameWriter::new(maximum);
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
        BTreeMap, ComponentTypeId, ComponentValue, ComponentValueDecodeBudget, LiveEntityAddress,
        MAX_BULK_TRANSFORMS, MAX_REQUIRED_COMPONENTS, RuntimeBridgeCodecError, RuntimeOp,
    };

    pub(super) const MAX_WIRE_OPERATIONS: usize = 4_096;
    const MAX_ACTION_ARGS: usize = 256;

    pub(super) fn deserialize_component_value<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ComponentValue, D::Error> {
        ComponentValueDecodeBudget::default().deserialize_tagged(deserializer, 0)
    }

    pub(super) struct BoundedComponentValue<'a>(pub(super) &'a mut ComponentValueDecodeBudget);

    impl<'de> DeserializeSeed<'de> for BoundedComponentValue<'_> {
        type Value = ComponentValue;

        fn deserialize<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            self.0.deserialize_tagged(deserializer, 0)
        }
    }

    #[cfg(feature = "serde")]
    #[derive(Clone, Copy)]
    pub(super) struct BoundedOptionComponentValue;

    #[cfg(feature = "serde")]
    impl<'de> DeserializeSeed<'de> for BoundedOptionComponentValue {
        type Value = Option<ComponentValue>;

        fn deserialize<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_option(OptionComponentValueVisitor)
        }
    }

    #[cfg(feature = "serde")]
    struct OptionComponentValueVisitor;

    #[cfg(feature = "serde")]
    impl<'de> Visitor<'de> for OptionComponentValueVisitor {
        type Value = Option<ComponentValue>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an optional component value")
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserialize_component_value(deserializer).map(Some)
        }
    }

    #[cfg(feature = "serde")]
    pub(super) fn deserialize_option_component_value<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<ComponentValue>, D::Error> {
        BoundedOptionComponentValue.deserialize(deserializer)
    }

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

    pub(super) fn deserialize_transform_targets<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<LiveEntityAddress>, D::Error> {
        deserializer.deserialize_seq(BoundedSequence {
            maximum: MAX_BULK_TRANSFORMS as usize,
            name: "packed transform targets",
            item: PhantomData,
        })
    }

    pub(super) fn deserialize_transform_values<'de, const STRIDE: usize, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<f32>, D::Error> {
        deserializer.deserialize_seq(BoundedSequence {
            maximum: MAX_BULK_TRANSFORMS as usize * STRIDE,
            name: "packed transform values",
            item: PhantomData,
        })
    }

    pub(super) struct BoundedSequence<T> {
        maximum: usize,
        name: &'static str,
        item: PhantomData<T>,
    }

    impl<T> BoundedSequence<T> {
        pub(super) const fn new(maximum: usize, name: &'static str) -> Self {
            Self {
                maximum,
                name,
                item: PhantomData,
            }
        }

        pub(super) fn deserialize_using<'de, D, S>(
            self,
            input: D,
            item: S,
        ) -> Result<Vec<T>, D::Error>
        where
            D: Deserializer<'de>,
            S: DeserializeSeed<'de, Value = T> + Copy,
        {
            input.deserialize_seq(SeededSequence { bounds: self, item })
        }

        fn read<'de, A: SeqAccess<'de>>(
            &self,
            mut sequence: A,
            mut next: impl FnMut(&mut A) -> Result<Option<T>, A::Error>,
        ) -> Result<Vec<T>, A::Error> {
            let hint = sequence.size_hint().unwrap_or_default();
            let expected = SequenceLimit(self.maximum, self.name);
            if hint > self.maximum {
                return Err(de::Error::invalid_length(hint, &expected));
            }
            let mut items = Vec::with_capacity(hint);
            while items.len() < self.maximum {
                let Some(item) = next(&mut sequence)? else {
                    return Ok(items);
                };
                if items.len() == items.capacity() {
                    items.reserve_exact((items.len().max(4)).min(self.maximum - items.len()));
                }
                items.push(item);
            }
            sequence.next_element_seed(RejectExtra {
                length: self.maximum + 1,
                expected: &expected,
            })?;
            Ok(items)
        }
    }

    struct SequenceLimit(usize, &'static str);

    impl de::Expected for SequenceLimit {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "at most {} {}", self.0, self.1)
        }
    }

    impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for BoundedSequence<T> {
        type Value = Vec<T>;

        fn deserialize<D: Deserializer<'de>>(self, input: D) -> Result<Self::Value, D::Error> {
            input.deserialize_seq(self)
        }
    }

    impl<'de, T: Deserialize<'de>> Visitor<'de> for BoundedSequence<T> {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "at most {} {}", self.maximum, self.name)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, sequence: A) -> Result<Vec<T>, A::Error> {
            self.read(sequence, |sequence| sequence.next_element())
        }
    }

    struct SeededSequence<T, S> {
        bounds: BoundedSequence<T>,
        item: S,
    }

    impl<'de, T, S: DeserializeSeed<'de, Value = T> + Copy> Visitor<'de> for SeededSequence<T, S> {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            de::Expected::fmt(
                &SequenceLimit(self.bounds.maximum, self.bounds.name),
                formatter,
            )
        }

        fn visit_seq<A: SeqAccess<'de>>(self, sequence: A) -> Result<Self::Value, A::Error> {
            self.bounds
                .read(sequence, |sequence| sequence.next_element_seed(self.item))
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
            let mut budget = ComponentValueDecodeBudget::default();
            let mut args = BTreeMap::new();
            while let Some(key) = map.next_key_seed(budget.key_seed())? {
                if args.len() == MAX_ACTION_ARGS {
                    return Err(de::Error::invalid_length(MAX_ACTION_ARGS + 1, &self));
                }
                let Entry::Vacant(entry) = args.entry(key) else {
                    return Err(de::Error::custom("duplicate action argument key"));
                };
                entry.insert(map.next_value_seed(BoundedComponentValue(&mut budget))?);
            }
            Ok(args)
        }
    }

    #[derive(Clone, Copy)]
    pub(super) struct EncodedBudget {
        maximum: usize,
        bytes: usize,
        pub(super) exhausted: bool,
    }

    impl EncodedBudget {
        const ENVELOPE_OVERHEAD: usize = 512;
        const ITEM_OVERHEAD: usize = 1;

        pub(super) const fn new(maximum: usize) -> Self {
            Self {
                maximum,
                bytes: Self::ENVELOPE_OVERHEAD,
                exhausted: maximum < Self::ENVELOPE_OVERHEAD,
            }
        }

        pub(super) fn measure<E: fmt::Display>(
            &mut self,
            result: Option<&super::RuntimeOpResult>,
            error: &mut Option<String>,
            encode: impl FnOnce(&mut Self, &super::RuntimeOpResult) -> Result<(), E>,
        ) -> bool {
            // Nothing else writes between preflight and confirmation. The largest truncated
            // receipt has two u64 fields, a boolean and a null value, including JSON tags.
            const RECEIPT_BYTES: usize = 192;
            let Some(result) = result else {
                return self.maximum - self.bytes >= RECEIPT_BYTES + Self::ITEM_OVERHEAD;
            };
            let mut trial = *self;
            trial.reserve_separator();
            if trial.exhausted {
                return false;
            }
            if let Err(source) = encode(&mut trial, result) {
                *error = (!trial.exhausted).then(|| source.to_string());
                return false;
            }
            *error = None;
            *self = trial;
            true
        }

        fn reserve_separator(&mut self) {
            if self.bytes.saturating_add(Self::ITEM_OVERHEAD) > self.maximum {
                self.exhausted = true;
            } else {
                self.bytes += Self::ITEM_OVERHEAD;
            }
        }
    }

    impl io::Write for EncodedBudget {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > self.maximum - self.bytes {
                self.exhausted = true;
                return Err(io::Error::other("frame byte limit exceeded"));
            }
            self.bytes += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub(super) struct FrameWriter {
        maximum: usize,
        bytes: Vec<u8>,
        too_large: bool,
    }

    impl FrameWriter {
        pub(super) fn new(maximum: usize) -> Self {
            Self {
                maximum,
                bytes: Vec::new(),
                too_large: false,
            }
        }

        pub(super) fn as_bytes(&self) -> &[u8] {
            &self.bytes
        }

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

    impl io::Write for FrameWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > self.maximum - self.bytes.len() {
                self.too_large = true;
                return Err(io::Error::other("frame byte limit exceeded"));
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
