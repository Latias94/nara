use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginDefinitionId(&'static str, u32);

impl PluginDefinitionId {
    pub const fn new(id: &'static str, version: u32) -> Self {
        Self(id, version)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct DefinitionKey {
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
    ([$(($plugin:ident, $marker:ident, $index:tt)),+] $next:tt $($rest:tt)*) => {
        tuple_plugins!([$(($plugin, $marker, $index)),+]);
        tuple_plugins!([$(($plugin, $marker, $index)),+, $next] $($rest)*);
    };
    ([$(($plugin:ident, $marker:ident, $index:tt)),+]) => {
        impl<$($plugin, $marker),+> Plugins<($($marker,)+)> for ($($plugin,)+)
        where $($plugin: Plugins<$marker>,)+
        {
            fn collect(self, mut plugins: PluginGroupBuilder) -> PluginGroupBuilder {
                $(plugins = self.$index.collect(plugins);)+
                plugins
            }
        }
    };
}

tuple_plugins!([(P1, M1, 0)](P2, M2, 1)(P3, M3, 2)(P4, M4, 3)(P5, M5, 4)(
    P6, M6, 5
)(P7, M7, 6)(P8, M8, 7)(P9, M9, 8)(P10, M10, 9)(P11, M11, 10));

pub(crate) struct InstalledPlugin {
    pub(crate) entry: PluginPlanEntry,
    pub(crate) plugin: Arc<dyn Plugin>,
    pub(super) key: Option<DefinitionKey>,
}

pub(super) struct PendingPlugin {
    pub(super) entry: PluginPlanEntry,
    source: PluginProvider,
}

impl PendingPlugin {
    pub(super) fn key(&self) -> Option<&DefinitionKey> {
        match &self.source {
            PluginProvider::Definition(definition) => Some(&definition.key),
            PluginProvider::Value(_) => None,
        }
    }

    pub(super) fn prepare(self) -> Result<InstalledPlugin, AddPluginsError> {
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

pub(super) fn declarations<M>(
    inputs: impl Plugins<M>,
) -> Result<Vec<PendingPlugin>, PluginPlanError> {
    let members = expand(inputs.collect(PluginGroupBuilder::new()), &mut Vec::new())?;
    Ok(members
        .into_iter()
        .filter_map(PluginMember::declare)
        .collect())
}
