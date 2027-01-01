use std::{
    any::{TypeId, type_name},
    collections::{HashMap, HashSet},
    fmt::{self, Display, Formatter},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

use nara_ecs::{Resource, World};
use thiserror::Error;

use crate::{App, RuntimeCloseParticipantId, ScheduleGraphError};

mod domain_error;
pub use domain_error::{PluginDomainError, PluginDomainErrorError};
#[cfg(test)]
mod tests;

mod group;
mod planner;
mod rollback;

pub(crate) use group::InstalledPlugin;
pub use group::{PluginDefinition, PluginDefinitionId, PluginGroup, PluginGroupBuilder, Plugins};
pub(crate) use planner::plan;
pub use planner::{PlannedPluginEntry, PluginPlan, PluginPlanReport, SkippedOptionalPlugin};
pub use rollback::{RollbackCompatibility, RollbackCompatibilityReport};

macro_rules! identifier {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(&'static str);

        impl $name {
            pub const fn new(id: &'static str) -> Self {
                Self(id)
            }

            pub const fn as_str(self) -> &'static str {
                self.0
            }
        }

        impl Display for $name {
            fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.0)
            }
        }
    };
}

identifier!(PluginId);
identifier!(PluginSchemaProviderId);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginCategory {
    Core,
    Asset,
    Runtime,
    Render,
    Input,
    Platform,
    Service,
    Tooling,
    Backend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginDeclaration {
    pub rollback_compatibility: RollbackCompatibility,
    pub id: PluginId,
    pub category: PluginCategory,
    pub requires_plugins: &'static [PluginId],
    /// Orders this plugin after each listed plugin that is active in the installation plan.
    pub after_plugins: &'static [PluginId],
    /// Activates this plugin only when all listed plugins are active and orders it after them.
    pub optional_requires_all: &'static [PluginId],
    pub conflicts: &'static [PluginId],
    pub provides_schema: &'static [PluginSchemaProviderId],
    pub requires_schema: &'static [PluginSchemaProviderId],
}

impl PluginDeclaration {
    pub const fn new(id: PluginId, category: PluginCategory) -> Self {
        Self {
            id,
            category,
            rollback_compatibility: RollbackCompatibility::Unknown,
            requires_plugins: &[],
            after_plugins: &[],
            optional_requires_all: &[],
            conflicts: &[],
            provides_schema: &[],
            requires_schema: &[],
        }
    }

    #[must_use]
    pub const fn with_rollback_compatibility(mut self, value: RollbackCompatibility) -> Self {
        self.rollback_compatibility = value;
        self
    }

    pub const fn requires_plugins(mut self, plugins: &'static [PluginId]) -> Self {
        self.requires_plugins = plugins;
        self
    }

    pub const fn after_plugins(mut self, plugins: &'static [PluginId]) -> Self {
        self.after_plugins = plugins;
        self
    }

    pub const fn optional_requires_all(mut self, plugins: &'static [PluginId]) -> Self {
        self.optional_requires_all = plugins;
        self
    }

    pub const fn conflicts(mut self, plugins: &'static [PluginId]) -> Self {
        self.conflicts = plugins;
        self
    }

    pub const fn provides_schema(mut self, providers: &'static [PluginSchemaProviderId]) -> Self {
        self.provides_schema = providers;
        self
    }

    pub const fn requires_schema(mut self, providers: &'static [PluginSchemaProviderId]) -> Self {
        self.requires_schema = providers;
        self
    }
}

pub trait Plugin: Send + Sync + 'static {
    fn declaration() -> &'static PluginDeclaration
    where
        Self: Sized;

    fn preflight(&self, _context: &PluginPreflightContext<'_>) -> Result<(), PluginError> {
        Ok(())
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError>;

    fn finish(&self, _app: &mut App) -> Result<(), PluginError> {
        Ok(())
    }

    fn shutdown(&self, _context: &mut PluginShutdownContext<'_>) -> Result<(), PluginError> {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginHook {
    Preflight,
    Build,
    Finish,
    Shutdown,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PluginError {
    #[error(transparent)]
    Plan(#[from] PluginPlanError),
    #[error("plugin plan belongs to another app or an earlier configuration")]
    StalePlan,
    #[error(transparent)]
    CheckpointRegistration(#[from] crate::CheckpointRegistrationError),
    #[error(transparent)]
    Domain(#[from] PluginDomainError),
    #[error(transparent)]
    ExecutionProfile(#[from] crate::ExecutionProfileError),
    #[error("App configuration is sealed")]
    AppSealed,
    #[error("App configuration is already in progress")]
    ConfigurationInProgress,
    #[error("the App is closing")]
    LifecycleShutdown,
    #[error(transparent)]
    ScheduleGraph(#[from] ScheduleGraphError),
    #[error("schedule {schedule:?} requires automatic deferred insertion")]
    ScheduleCompatibility { schedule: crate::CoreStage },
    #[error("message {message} is already registered on a different update cadence")]
    MessageCadenceConflict { message: &'static str },
    #[error("state {state} is already registered on a different update cadence")]
    StateCadenceConflict { state: &'static str },
    #[error("invalid state registration for {state}: {reason}")]
    InvalidStateRegistration {
        state: &'static str,
        reason: &'static str,
    },
    #[error("plugin {plugin} failed to initialize: {message}")]
    SetupFailed { plugin: PluginId, message: String },
    #[error("plugin {plugin} failed to register component {component}: {message}")]
    ComponentRegistrationFailed {
        plugin: PluginId,
        component: String,
        message: String,
    },
    #[error("plugin {plugin} panicked during {hook:?}")]
    HookPanicked { plugin: PluginId, hook: PluginHook },
    #[error("plugin {plugin} has a failed preflight after another plugin was built: {source}")]
    CommittedPreflightRejected {
        plugin: PluginId,
        source: Box<PluginError>,
    },
    #[error("the runtime already has close participant {id}")]
    DuplicateCloseParticipant { id: RuntimeCloseParticipantId },
}

impl PluginError {
    pub fn domain_error(&self) -> Option<&PluginDomainError> {
        match self {
            Self::Domain(error) => Some(error),
            Self::CommittedPreflightRejected { source, .. } => source.domain_error(),
            _ => None,
        }
    }

    pub fn component_registration(
        plugin: PluginId,
        component: impl Into<String>,
        error: impl Display,
    ) -> Self {
        Self::ComponentRegistrationFailed {
            plugin,
            component: component.into(),
            message: error.to_string(),
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error(transparent)]
pub struct PluginCommitError(#[from] PluginError);

impl PluginCommitError {
    pub const fn error(&self) -> &PluginError {
        &self.0
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AddPluginsError {
    #[error(transparent)]
    Plan(#[from] PluginPlanError),
    #[error(transparent)]
    Plugin(#[from] PluginCommitError),
}

impl From<AddPluginsError> for PluginError {
    fn from(error: AddPluginsError) -> Self {
        match error {
            AddPluginsError::Plan(error) => Self::Plan(error),
            AddPluginsError::Plugin(error) => error.0,
        }
    }
}

impl From<PluginError> for AddPluginsError {
    fn from(error: PluginError) -> Self {
        Self::Plugin(error.into())
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PluginPlanError {
    #[error("plugin {plugin} is included more than once with different installations")]
    Duplicate { plugin: PluginId },
    #[error("plugin {plugin} requires {required}")]
    MissingPlugin {
        plugin: PluginId,
        required: PluginId,
    },
    #[error("plugin {plugin} requires schema provider {required}")]
    MissingSchema {
        plugin: PluginId,
        required: PluginSchemaProviderId,
    },
    #[error("plugins {plugin} and {other} both provide schema {provider}")]
    DuplicateSchema {
        plugin: PluginId,
        other: PluginId,
        provider: PluginSchemaProviderId,
    },
    #[error("plugins {plugin} and {other} conflict")]
    Conflict { plugin: PluginId, other: PluginId },
    #[error("plugin {plugin} is blocked by a dependency cycle")]
    DependencyCycle { plugin: PluginId },
    #[error("plugin {plugin} already built and must run after {after}. Add them in the same batch")]
    OrderingAlreadyCommitted { plugin: PluginId, after: PluginId },
    #[error("a plugin declaration or group builder panicked")]
    DeclarationPanicked,
    #[error("plugin group {group} contains itself")]
    GroupCycle { group: &'static str },
    #[error("plugin group has no member of type {target}")]
    MissingGroupTarget { target: &'static str },
    #[error("plugin {plugin} factory panicked")]
    FactoryPanicked { plugin: PluginId },
}

/// Opts a resource into read-only access during plugin preflight. This is the
/// structural data an earlier build deliberately exposes to later plugins via
/// [PluginPreflightContext::get_structural_resource]. Runtime-only resources
/// should stay outside this contract.
pub trait PluginPreflightResource: Resource {}

pub struct PluginPreflightContext<'a> {
    pub(crate) entries: &'a [PluginPlanEntry],
    pub(crate) world: &'a World,
}

impl PluginPreflightContext<'_> {
    pub fn entries(&self) -> &[PluginPlanEntry] {
        self.entries
    }

    pub fn has_plugin(&self, plugin: PluginId) -> bool {
        self.entries.iter().any(|entry| entry.plugin_id() == plugin)
    }

    pub fn get_structural_resource<R: PluginPreflightResource>(&self) -> Option<&R> {
        self.world.get_resource()
    }
}

pub struct PluginShutdownContext<'a> {
    pub(crate) world: &'a mut World,
}

impl PluginShutdownContext<'_> {
    pub fn world(&self) -> &World {
        self.world
    }

    pub fn world_mut(&mut self) -> &mut World {
        self.world
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PluginPlanEntry(PluginDeclaration);

impl PluginPlanEntry {
    pub const fn plugin_id(&self) -> PluginId {
        self.0.id
    }

    pub const fn declaration(&self) -> &PluginDeclaration {
        &self.0
    }
}

pub(crate) fn run_hook(
    plugin: PluginId,
    hook: PluginHook,
    run: impl FnOnce() -> Result<(), PluginError>,
) -> Result<(), PluginError> {
    catch_unwind(AssertUnwindSafe(run)).map_err(|_| PluginError::HookPanicked { plugin, hook })?
}
