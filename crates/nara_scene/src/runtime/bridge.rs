//! Value-only batches for an opt-in live world session. The host chooses the schedule boundary.

use std::{
    collections::{BTreeMap, BTreeSet},
    mem::size_of_val,
};

use nara_ecs::{Entity, Resource, World, bevy_ecs::world::WorldId};
#[cfg(any(feature = "serde", feature = "postcard"))]
use nara_reflect::ComponentValueDecodeBudget;
use nara_reflect::{
    ActionDescriptor, ComponentFieldPath, ComponentTypeId, ComponentValue, FieldScope,
    RuntimeAccessError, RuntimeActionError, RuntimeActionId, RuntimeActionRegistry,
    RuntimeCapabilities, RuntimeComponentCapability,
};
use thiserror::Error;

use super::{LiveEntityAddress, SceneInstanceId, SceneManager};

mod actions;
mod budget;
mod codec;
mod types;
use budget::ResponseBudget;
pub use codec::MAX_RUNTIME_BRIDGE_RESPONSE_BYTES;
#[cfg(feature = "postcard")]
use codec::execute_postcard_metered;
#[cfg(feature = "serde")]
pub use codec::execute_runtime_batch_json;
#[cfg(feature = "postcard")]
pub use codec::execute_runtime_batch_postcard;
#[cfg(any(feature = "serde", feature = "postcard"))]
pub use codec::{MAX_RUNTIME_BRIDGE_REQUEST_BYTES, RuntimeBridgeCodecError};
#[cfg(feature = "serde")]
use codec::{check_request_size, execute_json_metered};
pub use types::{
    RuntimeBatchRequest, RuntimeBatchResponse, RuntimeBridgeError, RuntimeOp, RuntimeOpResult,
};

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

#[derive(Default, Resource)]
struct SessionSequence(u32);

/// A live protocol endpoint for one world.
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
        use nara_ecs::bevy_ecs::storage::SparseSetIndex;
        let namespace = u32::try_from(world.id().sparse_set_index())
            .map_err(|_| RuntimeBridgeError::SessionIdsExhausted)?;
        let mut sequence = world.get_resource_or_init::<SessionSequence>();
        sequence.0 = sequence
            .0
            .checked_add(1)
            .ok_or(RuntimeBridgeError::SessionIdsExhausted)?;
        let session_id = (u64::from(namespace) << 32) | u64::from(sequence.0);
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

#[cfg(any(feature = "serde", feature = "postcard"))]
mod wire;
