//! Named runtime actions with declared argument types and explicit execution boundaries.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque, btree_map::Entry},
    fmt,
    str::FromStr,
    sync::Arc,
};

use nara_app::{App, PluginError};
use nara_ecs::{Resource, World};
use thiserror::Error;

use crate::{ComponentTypeId, ComponentValue, ComponentValueKind};

/// A portable action name such as `game.spawn_wave`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(any(feature = "serde", feature = "postcard"), serde(transparent))]
pub struct RuntimeActionId(ComponentTypeId);

impl RuntimeActionId {
    pub fn new(name: impl Into<String>) -> Result<Self, RuntimeActionIdError> {
        ComponentTypeId::try_new(name)
            .map(Self)
            .map_err(|_| RuntimeActionIdError)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for RuntimeActionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for RuntimeActionId {
    type Err = RuntimeActionIdError;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::new(name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "an action ID must have 1 to 128 ASCII letters, digits, dots, hyphens or underscores, starting with a letter or digit"
)]
pub struct RuntimeActionIdError;

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct ActionParamSchema {
    pub name: String,
    pub kind: ComponentValueKind,
    pub required: bool,
    pub doc: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct ActionDescriptor {
    pub id: RuntimeActionId,
    pub doc: String,
    pub params: Vec<ActionParamSchema>,
    /// Declares to callers that a validated call may change the live world.
    pub side_effects: bool,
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
pub enum RuntimeActionError {
    #[error("unknown action '{0}'")]
    UnknownAction(RuntimeActionId),
    #[error("action '{action}' requires argument '{name}'")]
    MissingArgument {
        action: RuntimeActionId,
        name: String,
    },
    #[error("action '{action}' has no argument '{name}'")]
    UnknownArgument {
        action: RuntimeActionId,
        name: String,
    },
    #[error("action '{action}' argument '{name}' expects {expected:?}, got {actual:?}")]
    ArgumentKind {
        action: RuntimeActionId,
        name: String,
        expected: ComponentValueKind,
        actual: ComponentValueKind,
    },
    #[error("action handler failed: {0}")]
    Handler(String),
    #[error("the runtime action queue is full")]
    QueueFull,
}

#[derive(Debug, Error)]
pub enum RuntimeActionRegistrationError {
    #[error("action '{0}' is already registered")]
    DuplicateAction(RuntimeActionId),
    #[error("action '{action}' has an invalid parameter name '{name}'")]
    InvalidParameter {
        action: RuntimeActionId,
        name: String,
    },
    #[error("action '{action}' declares parameter '{name}' more than once")]
    DuplicateParameter {
        action: RuntimeActionId,
        name: String,
    },
    #[error(transparent)]
    App(#[from] PluginError),
}

type ActionArgs = BTreeMap<String, ComponentValue>;
type Handler =
    dyn Fn(&mut World, ActionArgs) -> Result<ComponentValue, RuntimeActionError> + Send + Sync;

struct RegisteredAction {
    descriptor: ActionDescriptor,
    handler: Arc<Handler>,
}

/// Registration opts a handler in for runtime invocation and installs no systems.
#[derive(Default, Resource)]
pub struct RuntimeActionRegistry(BTreeMap<RuntimeActionId, RegisteredAction>);

impl RuntimeActionRegistry {
    pub fn register(
        &mut self,
        descriptor: ActionDescriptor,
        handler: impl Fn(&mut World, ActionArgs) -> Result<ComponentValue, RuntimeActionError>
        + Send
        + Sync
        + 'static,
    ) -> Result<&mut Self, RuntimeActionRegistrationError> {
        validate_descriptor(&descriptor)?;
        match self.0.entry(descriptor.id.clone()) {
            Entry::Occupied(entry) => Err(RuntimeActionRegistrationError::DuplicateAction(
                entry.key().clone(),
            )),
            Entry::Vacant(entry) => {
                entry.insert(RegisteredAction {
                    descriptor,
                    handler: Arc::new(handler),
                });
                Ok(self)
            }
        }
    }

    #[must_use]
    pub fn describe_actions(&self) -> Vec<ActionDescriptor> {
        self.0
            .values()
            .map(|entry| entry.descriptor.clone())
            .collect()
    }

    /// Validates and commits one action at an exclusive world boundary before returning its result.
    pub fn invoke_action(
        world: &mut World,
        id: &RuntimeActionId,
        args: ActionArgs,
    ) -> Result<ComponentValue, RuntimeActionError> {
        let entry = world
            .get_resource::<Self>()
            .and_then(|registry| registry.0.get(id))
            .ok_or_else(|| RuntimeActionError::UnknownAction(id.clone()))?;
        validate_arguments(&entry.descriptor, &args)?;
        let handler = Arc::clone(&entry.handler);
        let result = handler(world, args);
        world.flush();
        result
    }
}

pub trait RegisterRuntimeAction {
    fn register_runtime_action(
        &mut self,
        descriptor: ActionDescriptor,
        handler: impl Fn(&mut World, ActionArgs) -> Result<ComponentValue, RuntimeActionError>
        + Send
        + Sync
        + 'static,
    ) -> Result<&mut Self, RuntimeActionRegistrationError>;
}

impl RegisterRuntimeAction for App {
    fn register_runtime_action(
        &mut self,
        descriptor: ActionDescriptor,
        handler: impl Fn(&mut World, ActionArgs) -> Result<ComponentValue, RuntimeActionError>
        + Send
        + Sync
        + 'static,
    ) -> Result<&mut Self, RuntimeActionRegistrationError> {
        let world = self.world_mut()?;
        world.init_resource::<RuntimeActionRegistry>();
        world
            .resource_mut::<RuntimeActionRegistry>()
            .register(descriptor, handler)?;
        Ok(self)
    }
}

fn validate_descriptor(
    descriptor: &ActionDescriptor,
) -> Result<(), RuntimeActionRegistrationError> {
    let mut names = BTreeSet::new();
    for param in &descriptor.params {
        if ComponentTypeId::try_new(&param.name).is_err() {
            return Err(RuntimeActionRegistrationError::InvalidParameter {
                action: descriptor.id.clone(),
                name: param.name.clone(),
            });
        }
        if !names.insert(&param.name) {
            return Err(RuntimeActionRegistrationError::DuplicateParameter {
                action: descriptor.id.clone(),
                name: param.name.clone(),
            });
        }
    }
    Ok(())
}

fn validate_arguments(
    descriptor: &ActionDescriptor,
    args: &ActionArgs,
) -> Result<(), RuntimeActionError> {
    for param in &descriptor.params {
        match args.get(&param.name) {
            None if param.required => {
                return Err(RuntimeActionError::MissingArgument {
                    action: descriptor.id.clone(),
                    name: param.name.clone(),
                });
            }
            Some(value) if value.kind() != param.kind => {
                return Err(RuntimeActionError::ArgumentKind {
                    action: descriptor.id.clone(),
                    name: param.name.clone(),
                    expected: param.kind,
                    actual: value.kind(),
                });
            }
            Some(value) => value.validate().map_err(|error| {
                RuntimeActionError::Handler(format!(
                    "invalid argument '{}' for '{}': {error}",
                    param.name, descriptor.id
                ))
            })?,
            None => {}
        }
    }
    for name in args.keys() {
        if !descriptor.params.iter().any(|param| param.name == *name) {
            return Err(RuntimeActionError::UnknownArgument {
                action: descriptor.id.clone(),
                name: name.clone(),
            });
        }
    }
    Ok(())
}

/// FIFO calls awaiting a caller-selected schedule boundary.
#[derive(Default, Resource)]
pub struct RuntimeActionQueue(VecDeque<(RuntimeActionId, ActionArgs)>);

impl RuntimeActionQueue {
    pub const MAX_CALLS: usize = 256;

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Accepts a call for later validation and execution. The drain returns its acknowledgment.
    pub fn enqueue(
        &mut self,
        action: RuntimeActionId,
        args: ActionArgs,
    ) -> Result<(), RuntimeActionError> {
        if self.0.len() >= Self::MAX_CALLS {
            return Err(RuntimeActionError::QueueFull);
        }
        self.0.push_back((action, args));
        Ok(())
    }
}

/// Commits the queued calls in FIFO order. Calls enqueued by handlers wait for the next drain.
pub fn drain_runtime_action_queue(
    world: &mut World,
) -> Vec<Result<ComponentValue, RuntimeActionError>> {
    let Some(mut queue) = world.get_resource_mut::<RuntimeActionQueue>() else {
        return Vec::new();
    };
    std::mem::take(&mut queue.0)
        .into_iter()
        .map(|(action, args)| RuntimeActionRegistry::invoke_action(world, &action, args))
        .collect()
}
