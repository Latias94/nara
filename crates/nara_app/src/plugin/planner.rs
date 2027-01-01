use super::group::PendingPlugin;
use super::*;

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

    pub(crate) fn prepare(self, app: &App) -> Result<Vec<InstalledPlugin>, AddPluginsError> {
        if self.app_id != app.app_id || self.config_generation != app.config_generation {
            return Err(PluginError::StalePlan.into());
        }
        app.check_configuration()?;
        if app.active_plugin_hook.is_some() {
            return Err(PluginError::ConfigurationInProgress.into());
        }
        self.pending
            .into_iter()
            .map(PendingPlugin::prepare)
            .collect()
    }
}

pub(crate) fn plan<M>(app: &App, inputs: impl Plugins<M>) -> Result<PluginPlan, AddPluginsError> {
    app.check_configuration()?;
    if app.active_plugin_hook.is_some() {
        return Err(PluginError::ConfigurationInProgress.into());
    }
    let installed = &app.plugins;
    let mut report = PluginPlanReport::default();
    let mut pending = catch_unwind(AssertUnwindSafe(|| group::declarations(inputs)))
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
