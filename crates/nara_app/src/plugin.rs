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

/// A plugin's promise about replaying speculative fixed ticks. The host remains
/// responsible for installing checkpoints and deferring confirmed effects.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RollbackCompatibility {
    #[default]
    Unknown,
    /// Replaying identical inputs needs no plugin-specific restore work.
    Deterministic,
    /// Replay requires the plugin's fixed state to be captured and restored.
    Checkpointable,
    /// Observes the simulation without affecting its outcome.
    PresentationOnly,
    /// Irreversible effects run only after the tick is confirmed.
    ConfirmedTickOnly,
    Incompatible {
        reason: &'static str,
    },
}

/// Installed contracts and explicit fixed hook coverage, in installation order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RollbackCompatibilityReport {
    entries: Vec<(PluginId, RollbackCompatibility)>,
    fixed_coverage: HashSet<PluginId>,
}

impl App {
    #[must_use]
    pub fn rollback_compatibility_report(&self) -> RollbackCompatibilityReport {
        RollbackCompatibilityReport {
            fixed_coverage: self.covered_checkpointable_plugins.clone(),
            entries: self
                .installed_plugins()
                .map(|p| (p.id, p.rollback_compatibility))
                .collect(),
        }
    }
}

impl RollbackCompatibilityReport {
    /// True if every installed plugin declares a compatible contract.
    #[must_use]
    pub fn is_rollback_ready(&self) -> bool {
        self.unknown_plugins().next().is_none() && self.incompatible_plugins().next().is_none()
    }

    pub fn incompatible_plugins(&self) -> impl Iterator<Item = (PluginId, &'static str)> + '_ {
        self.entries
            .iter()
            .filter_map(|&(id, contract)| match contract {
                RollbackCompatibility::Incompatible { reason } => Some((id, reason)),
                _ => None,
            })
    }

    fn matching(&self, contract: RollbackCompatibility) -> impl Iterator<Item = PluginId> + '_ {
        self.entries
            .iter()
            .filter_map(move |&(id, value)| (value == contract).then_some(id))
    }

    pub fn unknown_plugins(&self) -> impl Iterator<Item = PluginId> + '_ {
        self.matching(RollbackCompatibility::Unknown)
    }

    pub fn deterministic_plugins(&self) -> impl Iterator<Item = PluginId> + '_ {
        self.matching(RollbackCompatibility::Deterministic)
    }

    pub fn checkpointable_plugins(&self) -> impl Iterator<Item = PluginId> + '_ {
        self.matching(RollbackCompatibility::Checkpointable)
    }

    /// Checkpointable plugins explicitly bound to fixed timeline hooks.
    pub fn covered_checkpointable_plugins(&self) -> impl Iterator<Item = PluginId> + '_ {
        self.checkpointable_plugins()
            .filter(|id| self.fixed_coverage.contains(id))
    }

    /// Checkpointable plugins that still need an external driver for rollback.
    pub fn uncovered_checkpointable_plugins(&self) -> impl Iterator<Item = PluginId> + '_ {
        self.checkpointable_plugins()
            .filter(|id| !self.fixed_coverage.contains(id))
    }

    pub fn presentation_only_plugins(&self) -> impl Iterator<Item = PluginId> + '_ {
        self.matching(RollbackCompatibility::PresentationOnly)
    }

    pub fn confirmed_tick_only_plugins(&self) -> impl Iterator<Item = PluginId> + '_ {
        self.matching(RollbackCompatibility::ConfirmedTickOnly)
    }
}

impl Display for RollbackCompatibilityReport {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let status = if self.is_rollback_ready() {
            "ready"
        } else {
            "blocked"
        };
        write!(f, "Rollback {status} ({} plugins)", self.entries.len())?;
        for &(id, contract) in &self.entries {
            match contract {
                RollbackCompatibility::Incompatible { reason } => {
                    write!(f, "\n{id} - incompatible ({reason})")?
                }
                other => write!(f, "\n{id} - {other:?}")?,
            }
        }
        Ok(())
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginDefinitionId(&'static str, u32);

impl PluginDefinitionId {
    pub const fn new(id: &'static str, version: u32) -> Self {
        Self(id, version)
    }
}

#[derive(Clone, PartialEq, Eq)]
struct DefinitionKey {
    plugin_type: TypeId,
    factory_type: TypeId,
    id: Option<PluginDefinitionId>,
    configuration: Arc<[u8]>,
}

type Factory = dyn Fn() -> Result<Arc<dyn Plugin>, PluginDomainError> + Send + Sync;

#[derive(Clone)]
pub struct PluginDefinition {
    declaration: fn() -> &'static PluginDeclaration,
    key: DefinitionKey,
    factory: Arc<Factory>,
    optional_dependencies: Option<OptionalDependencies>,
}

#[derive(Clone, Copy)]
struct OptionalDependencies {
    requires_all: &'static [PluginId],
    after: &'static [PluginId],
}

impl PluginDefinition {
    pub fn for_default<P: Plugin + Default>() -> Self {
        Self::factory::<P, _>(None, &[], || Ok(P::default()))
    }

    /// Sets the optional activation and ordering of this installation in a plugin group.
    /// The plugin's type, required dependencies, and lifecycle hooks still apply.
    #[must_use]
    pub fn with_optional_dependencies(
        mut self,
        requires_all: &'static [PluginId],
        after: &'static [PluginId],
    ) -> Self {
        self.optional_dependencies = Some(OptionalDependencies {
            requires_all,
            after,
        });
        self
    }

    pub fn infallible<P, F>(
        id: PluginDefinitionId,
        configuration: impl AsRef<[u8]>,
        factory: F,
    ) -> Self
    where
        P: Plugin,
        F: Fn() -> P + Send + Sync + 'static,
    {
        Self::fallible(id, configuration, move || Ok(factory()))
    }

    pub fn fallible<P, F>(
        id: PluginDefinitionId,
        configuration: impl AsRef<[u8]>,
        factory: F,
    ) -> Self
    where
        P: Plugin,
        F: Fn() -> Result<P, PluginDomainError> + Send + Sync + 'static,
    {
        Self::factory(Some(id), configuration.as_ref(), factory)
    }

    fn factory<P, F>(id: Option<PluginDefinitionId>, configuration: &[u8], factory: F) -> Self
    where
        P: Plugin,
        F: Fn() -> Result<P, PluginDomainError> + Send + Sync + 'static,
    {
        Self {
            declaration: P::declaration,
            key: DefinitionKey {
                plugin_type: TypeId::of::<P>(),
                factory_type: TypeId::of::<F>(),
                id,
                configuration: configuration.into(),
            },
            factory: Arc::new(move || Ok(Arc::new(factory()?))),
            optional_dependencies: None,
        }
    }
}

enum PluginProvider {
    Value(Arc<dyn Plugin>),
    Definition(PluginDefinition),
}

struct PluginMember {
    plugin_type: TypeId,
    declaration: fn() -> &'static PluginDeclaration,
    disabled_ids: Vec<PluginId>,
    source: PluginProvider,
}

impl PluginMember {
    fn from_value<P: Plugin>(plugin: P) -> Self {
        Self {
            plugin_type: TypeId::of::<P>(),
            declaration: P::declaration,
            disabled_ids: Vec::new(),
            source: PluginProvider::Value(Arc::new(plugin)),
        }
    }

    fn from_definition(definition: PluginDefinition) -> Self {
        Self {
            plugin_type: definition.key.plugin_type,
            declaration: definition.declaration,
            disabled_ids: Vec::new(),
            source: PluginProvider::Definition(definition),
        }
    }

    fn declare(self) -> Option<PendingPlugin> {
        let mut declaration = *(self.declaration)();
        if let PluginProvider::Definition(definition) = &self.source
            && let Some(dependencies) = definition.optional_dependencies
        {
            declaration = declaration
                .optional_requires_all(dependencies.requires_all)
                .after_plugins(dependencies.after);
        }
        let entry = PluginPlanEntry(declaration);
        if self.disabled_ids.contains(&entry.plugin_id()) {
            return None;
        }
        Some(PendingPlugin {
            entry,
            source: self.source,
        })
    }
}

enum PluginInput {
    Member(PluginMember),
    Group(
        TypeId,
        &'static str,
        Box<dyn FnOnce() -> PluginGroupBuilder>,
    ),
    Builder(PluginGroupBuilder),
    DisableId(PluginId),
    Edit {
        target: TypeId,
        target_name: &'static str,
        edit: GroupEdit,
    },
}

enum GroupEdit {
    Set(PluginMember),
    Disable,
    Insert { member: PluginMember, after: bool },
}

impl GroupEdit {
    fn apply(
        self,
        members: &mut Vec<PluginMember>,
        target: TypeId,
        target_name: &'static str,
    ) -> Result<(), PluginPlanError> {
        let matches_target = |member: &PluginMember| member.plugin_type == target;
        let missing_target = PluginPlanError::MissingGroupTarget {
            target: target_name,
        };
        match self {
            Self::Set(member) => {
                let mut replacement = Some(member);
                members.retain_mut(|current| {
                    if matches_target(current) {
                        let Some(member) = replacement.take() else {
                            return false;
                        };
                        *current = member;
                    }
                    true
                });
                if replacement.is_some() {
                    return Err(missing_target);
                }
            }
            Self::Disable => members.retain(|member| !matches_target(member)),
            Self::Insert { member, after } => {
                let index = members
                    .iter()
                    .position(matches_target)
                    .ok_or(missing_target)?;
                members.insert(index + usize::from(after), member);
            }
        }
        Ok(())
    }
}

pub trait PluginGroup: Sized + 'static {
    fn build(self) -> PluginGroupBuilder;
}

/// Collects plugins and nested groups for [`App::add_plugins`].
///
/// Edits apply in builder order to earlier members, including members of nested groups.
/// The dependency planner uses member order to choose among plugins with satisfied dependencies.
#[derive(Default)]
pub struct PluginGroupBuilder(Vec<PluginInput>);

impl PluginGroupBuilder {
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    #[expect(
        clippy::should_implement_trait,
        reason = "plugin group builder operation"
    )]
    pub fn add<P: Plugin>(mut self, plugin: P) -> Self {
        self.0
            .push(PluginInput::Member(PluginMember::from_value(plugin)));
        self
    }

    pub fn add_default<P: Plugin + Default>(self) -> Self {
        self.add_definition(PluginDefinition::for_default::<P>())
    }

    pub fn add_definition(mut self, definition: PluginDefinition) -> Self {
        self.0
            .push(PluginInput::Member(PluginMember::from_definition(
                definition,
            )));
        self
    }

    pub fn add_group<G: PluginGroup>(mut self, group: G) -> Self {
        self.0.push(PluginInput::Group(
            TypeId::of::<G>(),
            type_name::<G>(),
            Box::new(move || group.build()),
        ));
        self
    }

    /// Replaces every member of the same plugin type with this value at the first matching position.
    ///
    /// A missing target yields [`PluginPlanError::MissingGroupTarget`] when adding the group.
    pub fn set<P: Plugin>(self, plugin: P) -> Self {
        self.edit::<P>(GroupEdit::Set(PluginMember::from_value(plugin)))
    }

    /// Removes every member of type `P`. A missing member is accepted.
    pub fn disable<P: Plugin>(self) -> Self {
        self.edit::<P>(GroupEdit::Disable)
    }

    /// Excludes earlier members with this declared ID, including those in nested groups.
    ///
    /// IDs are checked after type-based edits. Later additions and replacements can supply
    /// the same ID. Missing IDs are accepted.
    pub fn disable_id(mut self, id: PluginId) -> Self {
        self.0.push(PluginInput::DisableId(id));
        self
    }

    /// Inserts `plugin` before the first member of type `Target`.
    ///
    /// A missing target yields [`PluginPlanError::MissingGroupTarget`] when adding the group.
    pub fn add_before<Target: Plugin>(self, plugin: impl Plugin) -> Self {
        self.edit::<Target>(GroupEdit::Insert {
            member: PluginMember::from_value(plugin),
            after: false,
        })
    }

    /// Inserts `plugin` after the first member of type `Target`.
    ///
    /// A missing target yields [`PluginPlanError::MissingGroupTarget`] when adding the group.
    pub fn add_after<Target: Plugin>(self, plugin: impl Plugin) -> Self {
        self.edit::<Target>(GroupEdit::Insert {
            member: PluginMember::from_value(plugin),
            after: true,
        })
    }

    fn edit<Target: Plugin>(mut self, edit: GroupEdit) -> Self {
        self.0.push(PluginInput::Edit {
            target: TypeId::of::<Target>(),
            target_name: type_name::<Target>(),
            edit,
        });
        self
    }
}

pub trait Plugins<M> {
    #[doc(hidden)]
    fn collect(self, plugins: PluginGroupBuilder) -> PluginGroupBuilder;
}

#[doc(hidden)]
pub struct PluginMarker;
#[doc(hidden)]
pub struct GroupMarker;

impl<P: Plugin> Plugins<PluginMarker> for P {
    fn collect(self, plugins: PluginGroupBuilder) -> PluginGroupBuilder {
        plugins.add(self)
    }
}

impl<G: PluginGroup> Plugins<GroupMarker> for G {
    fn collect(self, plugins: PluginGroupBuilder) -> PluginGroupBuilder {
        plugins.add_group(self)
    }
}

impl Plugins<PluginDefinition> for PluginDefinition {
    fn collect(self, plugins: PluginGroupBuilder) -> PluginGroupBuilder {
        plugins.add_definition(self)
    }
}

impl Plugins<PluginGroupBuilder> for PluginGroupBuilder {
    fn collect(self, mut plugins: PluginGroupBuilder) -> PluginGroupBuilder {
        // Preserve this builder's edit scope when collecting it alongside other inputs.
        plugins.0.push(PluginInput::Builder(self));
        plugins
    }
}

impl Plugins<()> for () {
    fn collect(self, plugins: PluginGroupBuilder) -> PluginGroupBuilder {
        plugins
    }
}

macro_rules! tuple_plugins {
    ([$(($plugin:ident, $marker:ident)),+] $next:tt $($rest:tt)*) => {
        tuple_plugins!([$(($plugin, $marker)),+]);
        tuple_plugins!([$(($plugin, $marker)),+, $next] $($rest)*);
    };
    ([$(($plugin:ident, $marker:ident)),+]) => {
        impl<$($plugin, $marker),+> Plugins<($($marker,)+)> for ($($plugin,)+)
        where $($plugin: Plugins<$marker>,)+
        {
            #[allow(non_snake_case)]
            fn collect(self, mut plugins: PluginGroupBuilder) -> PluginGroupBuilder {
                let ($($plugin,)+) = self;
                $(plugins = $plugin.collect(plugins);)+
                plugins
            }
        }
    };
}

tuple_plugins!([(P1, M1)](P2, M2)(P3, M3)(P4, M4)(P5, M5)(P6, M6)(P7, M7)(
    P8, M8
)(P9, M9)(P10, M10)(P11, M11));

pub(crate) struct InstalledPlugin {
    pub(crate) entry: PluginPlanEntry,
    pub(crate) plugin: Arc<dyn Plugin>,
    key: Option<DefinitionKey>,
}

/// One active declaration, in lifecycle order. Installed entries precede new builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedPluginEntry {
    pub id: PluginId,
    pub category: PluginCategory,
    pub rollback_compatibility: RollbackCompatibility,
    pub already_installed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedOptionalPlugin {
    pub plugin_id: PluginId,
    pub missing_prerequisites: Vec<PluginId>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginPlanReport {
    pub ordered_plugins: Vec<PlannedPluginEntry>,
    pub skipped_optional: Vec<SkippedOptionalPlugin>,
    /// Identical definitions coalesced against installed or earlier batch entries.
    pub reused_definitions: Vec<PluginId>,
}

impl Display for PluginPlanReport {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        for entry in &self.ordered_plugins {
            let action = if entry.already_installed {
                "installed"
            } else {
                "build"
            };
            writeln!(
                f,
                "{action} {} ({:?}, {:?})",
                entry.id, entry.category, entry.rollback_compatibility
            )?;
        }
        for skipped in &self.skipped_optional {
            writeln!(
                f,
                "skip {} missing {:?}",
                skipped.plugin_id, skipped.missing_prerequisites
            )?;
        }
        for id in &self.reused_definitions {
            writeln!(f, "reuse {id}")?;
        }
        Ok(())
    }
}

/// Single-use batch bound to the app configuration that resolved its dependencies.
#[must_use]
pub struct PluginPlan {
    app_id: nara_ecs::bevy_ecs::world::WorldId,
    config_generation: u64,
    report: PluginPlanReport,
    pending: Vec<PendingPlugin>,
}

impl std::fmt::Debug for PluginPlan {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.report, f)
    }
}

impl PluginPlan {
    pub fn report(&self) -> &PluginPlanReport {
        &self.report
    }

    pub(super) fn prepare(self, app: &App) -> Result<Vec<InstalledPlugin>, AddPluginsError> {
        if self.app_id != app.app_id || self.config_generation != app.config_generation {
            return Err(PluginError::StalePlan.into());
        }
        app.check_configuration()?;
        if app.in_hook {
            return Err(PluginError::ConfigurationInProgress.into());
        }
        self.pending
            .into_iter()
            .map(PendingPlugin::prepare)
            .collect()
    }
}

struct PendingPlugin {
    entry: PluginPlanEntry,
    source: PluginProvider,
}

impl PendingPlugin {
    fn key(&self) -> Option<&DefinitionKey> {
        match &self.source {
            PluginProvider::Definition(definition) => Some(&definition.key),
            PluginProvider::Value(_) => None,
        }
    }

    fn prepare(self) -> Result<InstalledPlugin, AddPluginsError> {
        let (plugin, key) = match self.source {
            PluginProvider::Value(plugin) => (plugin, None),
            PluginProvider::Definition(definition) => {
                let plugin = catch_unwind(AssertUnwindSafe(|| (definition.factory)()))
                    .map_err(|_| PluginPlanError::FactoryPanicked {
                        plugin: self.entry.plugin_id(),
                    })?
                    .map_err(PluginError::from)?;
                (plugin, Some(definition.key))
            }
        };
        Ok(InstalledPlugin {
            entry: self.entry,
            plugin,
            key,
        })
    }
}

fn expand(
    inputs: PluginGroupBuilder,
    groups: &mut Vec<TypeId>,
) -> Result<Vec<PluginMember>, PluginPlanError> {
    let mut members = Vec::new();
    for input in inputs.0 {
        match input {
            PluginInput::Member(member) => members.push(member),
            PluginInput::Group(group, name, build) => {
                if groups.contains(&group) {
                    return Err(PluginPlanError::GroupCycle { group: name });
                }
                groups.push(group);
                let expanded = expand(build(), groups);
                groups.pop();
                members.extend(expanded?);
            }
            PluginInput::Builder(builder) => members.extend(expand(builder, groups)?),
            PluginInput::DisableId(id) => {
                for member in &mut members {
                    member.disabled_ids.push(id);
                }
            }
            PluginInput::Edit {
                target,
                target_name,
                edit,
            } => edit.apply(&mut members, target, target_name)?,
        }
    }
    Ok(members)
}

pub(super) fn plan<M>(app: &App, inputs: impl Plugins<M>) -> Result<PluginPlan, AddPluginsError> {
    app.check_configuration()?;
    if app.in_hook {
        return Err(PluginError::ConfigurationInProgress.into());
    }
    let installed = &app.plugins;
    let mut report = PluginPlanReport::default();
    let mut pending = catch_unwind(AssertUnwindSafe(|| {
        let members = expand(inputs.collect(PluginGroupBuilder::new()), &mut Vec::new())?;
        let pending: Vec<_> = members
            .into_iter()
            .filter_map(PluginMember::declare)
            .collect();
        Ok::<_, PluginPlanError>(pending)
    }))
    .map_err(|_| PluginPlanError::DeclarationPanicked)??;

    report.skipped_optional = retain_active_plugins(&mut pending, installed);

    let mut keys: HashMap<_, _> = installed
        .iter()
        .map(|plugin| {
            (
                plugin.entry.plugin_id(),
                (plugin.entry.0, plugin.key.clone()),
            )
        })
        .collect();
    let mut unique = Vec::new();
    for candidate in pending {
        let plugin = candidate.entry.plugin_id();
        if let Some((declaration, existing)) = keys.get(&plugin) {
            if candidate.key().is_some()
                && existing.as_ref() == candidate.key()
                && *declaration == candidate.entry.0
            {
                if !report.reused_definitions.contains(&plugin) {
                    report.reused_definitions.push(plugin);
                }
                continue;
            }
            return Err(PluginPlanError::Duplicate { plugin }.into());
        }
        keys.insert(plugin, (candidate.entry.0, candidate.key().cloned()));
        unique.push(candidate);
    }

    for plugin in installed {
        let declaration = plugin.entry.declaration();
        for &after in declaration.after_plugins {
            if unique
                .iter()
                .any(|candidate| candidate.entry.plugin_id() == after)
            {
                return Err(PluginPlanError::OrderingAlreadyCommitted {
                    plugin: declaration.id,
                    after,
                }
                .into());
            }
        }
    }

    let declarations = installed
        .iter()
        .map(|plugin| plugin.entry.0)
        .chain(unique.iter().map(|plugin| plugin.entry.0));
    let mut providers = HashMap::new();
    for declaration in declarations {
        let plugin = declaration.id;
        for &provider in declaration.provides_schema {
            if let Some(other) = providers.insert(provider, plugin) {
                return Err(PluginPlanError::DuplicateSchema {
                    plugin,
                    other,
                    provider,
                }
                .into());
            }
        }
        for &other in declaration.conflicts {
            if keys.contains_key(&other) {
                return Err(PluginPlanError::Conflict { plugin, other }.into());
            }
        }
    }
    let mut deps = HashMap::new();
    for candidate in &unique {
        let declaration = candidate.entry.0;
        let plugin = declaration.id;
        let mut required_plugins = declaration.requires_plugins.to_vec();
        for &required in &required_plugins {
            if !keys.contains_key(&required) {
                return Err(PluginPlanError::MissingPlugin { plugin, required }.into());
            }
        }
        required_plugins.extend_from_slice(declaration.optional_requires_all);
        required_plugins.extend(
            declaration
                .after_plugins
                .iter()
                .copied()
                .filter(|plugin| keys.contains_key(plugin)),
        );
        for &required in declaration.requires_schema {
            let provider = *providers
                .get(&required)
                .ok_or(PluginPlanError::MissingSchema { plugin, required })?;
            if provider != plugin {
                required_plugins.push(provider);
            }
        }
        deps.insert(plugin, required_plugins);
    }

    let mut ordered = Vec::with_capacity(unique.len());
    while !unique.is_empty() {
        let Some(index) = unique.iter().position(|candidate| {
            deps[&candidate.entry.plugin_id()]
                .iter()
                .all(|plugin| !deps.contains_key(plugin))
        }) else {
            return Err(PluginPlanError::DependencyCycle {
                plugin: unique[0].entry.plugin_id(),
            }
            .into());
        };
        let candidate = unique.remove(index);
        deps.remove(&candidate.entry.plugin_id());
        ordered.push(candidate);
    }
    report.ordered_plugins = installed
        .iter()
        .map(|p| (p.entry.0, true))
        .chain(ordered.iter().map(|p| (p.entry.0, false)))
        .map(|(declaration, already_installed)| PlannedPluginEntry {
            id: declaration.id,
            category: declaration.category,
            rollback_compatibility: declaration.rollback_compatibility,
            already_installed,
        })
        .collect();
    Ok(PluginPlan {
        app_id: app.app_id,
        config_generation: app.config_generation,
        report,
        pending: ordered,
    })
}

fn retain_active_plugins(
    pending: &mut Vec<PendingPlugin>,
    installed: &[InstalledPlugin],
) -> Vec<SkippedOptionalPlugin> {
    // Compute the fixed point first so skipped bridges list every missing prerequisite,
    // including those removed on later passes. Present cycles still reach the planner.
    let installed_ids = || installed.iter().map(|p| p.entry.plugin_id());
    let mut active: HashSet<_> = installed_ids()
        .chain(pending.iter().map(|p| p.entry.plugin_id()))
        .collect();
    loop {
        let next: HashSet<_> = installed_ids()
            .chain(
                pending
                    .iter()
                    .filter(|p| {
                        p.entry
                            .0
                            .optional_requires_all
                            .iter()
                            .all(|id| active.contains(id))
                    })
                    .map(|p| p.entry.plugin_id()),
            )
            .collect();
        if next == active {
            break;
        }
        active = next;
    }
    let mut skipped = Vec::new();
    pending.retain(|p| {
        let missing_prerequisites: Vec<_> = p
            .entry
            .0
            .optional_requires_all
            .iter()
            .copied()
            .filter(|id| !active.contains(id))
            .collect();
        if missing_prerequisites.is_empty() {
            return true;
        }
        skipped.push(SkippedOptionalPlugin {
            plugin_id: p.entry.plugin_id(),
            missing_prerequisites,
        });
        false
    });
    skipped
}

pub(crate) fn run_hook(
    plugin: PluginId,
    hook: PluginHook,
    run: impl FnOnce() -> Result<(), PluginError>,
) -> Result<(), PluginError> {
    catch_unwind(AssertUnwindSafe(run)).map_err(|_| PluginError::HookPanicked { plugin, hook })?
}

#[cfg(test)]
mod rollback_tests {
    use super::*;
    use RollbackCompatibility::*;

    macro_rules! plugin {
        ($name:ident $(, $contract:expr)?) => {
            struct $name;
            impl Plugin for $name {
                fn declaration() -> &'static PluginDeclaration {
                    const DECL: PluginDeclaration = PluginDeclaration::new(PluginId::new(stringify!($name)), PluginCategory::Runtime)
                        $(.with_rollback_compatibility($contract))?;
                    &DECL
                }
                fn build(&self, _: &mut App) -> Result<(), PluginError> { Ok(()) }
            }
        };
    }
    plugin!(Unclassified);
    plugin!(Simulation, Deterministic);
    plugin!(History, Checkpointable);
    plugin!(View, PresentationOnly);
    plugin!(Effects, ConfirmedTickOnly);
    plugin!(
        External,
        Incompatible {
            reason: "reads wall clock"
        }
    );

    #[test]
    fn installed_contracts_are_disjoint_and_reports_are_snapshots() {
        let mut app = App::new();
        assert!(app.rollback_compatibility_report().is_rollback_ready());
        app.add_plugins((Simulation, History, View, Effects))
            .unwrap();
        let ready = app.rollback_compatibility_report();
        assert!(
            ready
                .deterministic_plugins()
                .eq([Simulation::declaration().id])
        );
        assert!(
            ready
                .checkpointable_plugins()
                .eq([History::declaration().id])
        );
        assert!(
            ready
                .presentation_only_plugins()
                .eq([View::declaration().id])
        );
        assert!(
            ready
                .confirmed_tick_only_plugins()
                .eq([Effects::declaration().id])
        );
        assert_eq!(Unclassified::declaration().rollback_compatibility, Unknown);
        app.add_plugin(Unclassified).unwrap();
        let unknown = app.rollback_compatibility_report();
        assert!(!unknown.is_rollback_ready());
        assert!(
            unknown
                .unknown_plugins()
                .eq([Unclassified::declaration().id])
        );
        assert!(ready.is_rollback_ready());
        assert!(ready.to_string().contains("Rollback ready (4 plugins)"));
    }

    #[test]
    fn incompatibility_exposes_the_reason() {
        let mut app = App::new();
        app.add_plugin(External).unwrap();
        let report = app.rollback_compatibility_report();
        assert!(!report.is_rollback_ready());
        assert!(
            report
                .incompatible_plugins()
                .eq([(External::declaration().id, "reads wall clock")])
        );
        assert!(
            report
                .to_string()
                .contains("External - incompatible (reads wall clock)")
        );
    }

    #[cfg(feature = "diagnostics")]
    #[test]
    fn tracing_observer_is_presentation_only() {
        use crate::diagnostics::DiagnosticsPlugin;
        let mut app = App::new();
        app.add_plugin(DiagnosticsPlugin).unwrap();
        assert!(
            app.rollback_compatibility_report()
                .presentation_only_plugins()
                .eq([DiagnosticsPlugin::declaration().id])
        );
    }
}
