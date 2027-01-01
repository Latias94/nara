use super::*;
use nara_ecs::bevy_ecs::{
    schedule::{LogLevel, ScheduleBuildError, ScheduleBuildWarning, ScheduleConfigs, SystemKey},
    utils::prelude::DebugName,
};

/// How a schedule build handles unordered systems with conflicting access.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScheduleAmbiguityPolicy {
    #[default]
    Ignore,
    Warn,
    Error,
}

impl From<ScheduleAmbiguityPolicy> for LogLevel {
    fn from(policy: ScheduleAmbiguityPolicy) -> Self {
        match policy {
            ScheduleAmbiguityPolicy::Ignore => Self::Ignore,
            ScheduleAmbiguityPolicy::Warn => Self::Warn,
            ScheduleAmbiguityPolicy::Error => Self::Error,
        }
    }
}

/// An unordered pair. An empty conflict list denotes whole-world access.
/// When Bevy debug names are disabled, plain function systems use their registration
/// names. Opaque configurations and unresolved component types fall back to ECS keys.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ScheduleAmbiguity {
    pub schedule: String,
    pub system_a: String,
    pub system_b: String,
    pub conflicts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ScheduleInspectionError {
    #[error("missing schedule {schedule}")]
    MissingSchedule { schedule: String },
    #[error("failed to build {schedule}: {message}")]
    BuildFailed { schedule: String, message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleHealth {
    Clean,
    Ambiguous,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleSystemInfo {
    pub key: SystemKey,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleReport {
    pub schedule: String,
    pub health: ScheduleHealth,
    pub systems: Vec<ScheduleSystemInfo>,
    pub ambiguities: Vec<ScheduleAmbiguity>,
}

#[derive(Default)]
pub(super) struct AmbiguitySettings {
    default: ScheduleAmbiguityPolicy,
    registrations: HashMap<(InternedScheduleLabel, SystemKey), Registration>,
    resources: HashMap<TypeId, &'static str>,
}

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RecheckAmbiguities;

pub(super) fn set_settings(schedule: &mut Schedule, settings: ScheduleBuildSettings) {
    // Bevy does not dirty a built graph when only its build settings change.
    if !schedule.is_changed()
        && !schedule.graph().conflicting_systems().is_empty()
        && schedule.get_build_settings().ambiguity_detection != settings.ambiguity_detection
    {
        schedule.configure_sets(RecheckAmbiguities);
    }
    schedule.set_build_settings(settings);
}

fn apply_policy(schedule: &mut Schedule, policy: ScheduleAmbiguityPolicy) {
    let mut settings = schedule.get_build_settings();
    settings.ambiguity_detection = policy.into();
    set_settings(schedule, settings);
}

impl App {
    pub(super) fn add_registered_systems(
        &mut self,
        label: InternedScheduleLabel,
        configs: ScheduleConfigs<ScheduleSystem>,
        names: Registration,
    ) {
        let schedule = self.schedule_entry(label);
        let before = schedule.graph().dependency().graph().node_count();
        schedule.add_systems(configs);
        if !bevy_names_available() && names.marker != "()" {
            // Bevy appends systems and their sets to the ordered dependency graph.
            // Inspect only the new nodes, even when a removed system's slot was reused.
            let graph = schedule.graph().dependency().graph();
            let mut keys: Vec<_> = graph
                .nodes()
                .rev()
                .take(graph.node_count() - before)
                .filter_map(|node| SystemKey::try_from(node).ok())
                .collect();
            keys.reverse();
            self.ambiguity.record(label, keys, names);
        }
    }

    pub(super) fn schedule_entry(&mut self, label: InternedScheduleLabel) -> &mut Schedule {
        let default = self.ambiguity.default;
        let schedules = self.schedules_mut();
        let apply_default =
            default != ScheduleAmbiguityPolicy::Ignore && !schedules.contains(label);
        let schedule = schedules.entry(label);
        if apply_default {
            apply_policy(schedule, default);
        }
        schedule
    }

    /// Changes only ambiguity detection, preserving all other build settings.
    pub fn set_schedule_ambiguity_policy(
        &mut self,
        schedule: impl ScheduleLabel,
        policy: ScheduleAmbiguityPolicy,
    ) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        apply_policy(self.schedule_entry(schedule.intern()), policy);
        Ok(self)
    }

    /// Applies to existing schedules and schedules subsequently created through this App.
    pub fn set_all_schedules_ambiguity_policy(
        &mut self,
        policy: ScheduleAmbiguityPolicy,
    ) -> Result<&mut Self, PluginError> {
        self.begin_configuration_edit()?;
        self.ambiguity.default = policy;
        for (_, schedule) in self.schedules_mut().iter_mut() {
            apply_policy(schedule, policy);
        }
        Ok(self)
    }

    /// Builds a schedule without running it. An elevated ambiguity still has a
    /// usable conflict graph, even when the execution policy rejects that graph.
    pub fn inspect_schedule(
        &mut self,
        schedule: impl ScheduleLabel,
    ) -> Result<ScheduleReport, ScheduleInspectionError> {
        let label = schedule.intern();
        let missing = || ScheduleInspectionError::MissingSchedule {
            schedule: format!("{label:?}"),
        };
        let schedule = self.get_schedule(label).ok_or_else(missing)?;
        if !execution::ScheduleExecution::is_prepared(schedule) {
            self.prepare_schedule(label);
        }
        self.world
            .try_schedule_scope(label, |world, schedule| {
                initialize_disabled_queries(world, schedule);
                match schedule.initialize(world) {
                    Ok(_)
                    | Err(ScheduleBuildError::Elevated(ScheduleBuildWarning::Ambiguity(_))) => {
                        let systems = self.ambiguity.systems(schedule);
                        let ambiguities = self.ambiguity.reports(world, schedule, &systems);
                        Ok(ScheduleReport {
                            schedule: format!("{label:?}"),
                            health: if ambiguities.is_empty() {
                                ScheduleHealth::Clean
                            } else {
                                ScheduleHealth::Ambiguous
                            },
                            systems,
                            ambiguities,
                        })
                    }
                    Err(error) => Err(ScheduleInspectionError::BuildFailed {
                        schedule: format!("{label:?}"),
                        message: self.ambiguity.build_error(&error, world, schedule),
                    }),
                }
            })
            .map_err(|_| missing())?
    }

    /// Returns one result per installed schedule, ordered by label, retaining build failures.
    pub fn inspect_all_schedules(
        &mut self,
    ) -> Vec<Result<ScheduleReport, ScheduleInspectionError>> {
        let mut labels: Vec<_> = self
            .schedules_mut()
            .iter()
            .map(|(_, s)| s.label())
            .collect();
        labels.sort_by_cached_key(|label| format!("{label:?}"));
        labels
            .into_iter()
            .map(|label| self.inspect_schedule(label))
            .collect()
    }

    /// Missing schedules and failed builds contribute no conflicts.
    pub fn check_schedule_ambiguities_in(
        &mut self,
        schedule: impl ScheduleLabel,
    ) -> Vec<ScheduleAmbiguity> {
        self.inspect_schedule(schedule)
            .map(|r| r.ambiguities)
            .unwrap_or_default()
    }

    /// Returns all current conflicts, sorted by schedule, system pair and component names.
    pub fn check_schedule_ambiguities(&mut self) -> Vec<ScheduleAmbiguity> {
        let mut reports: Vec<_> = self
            .inspect_all_schedules()
            .into_iter()
            .flatten()
            .flat_map(|r| r.ambiguities)
            .collect();
        reports.sort_unstable();
        reports
    }
}

// With the debug feature off Bevy substitutes a placeholder even for a supplied name.
fn bevy_names_available() -> bool {
    &*DebugName::borrowed("nara") == "nara"
}

// The workspace omits Bevy debug names. Keep function item and parameter types before
// IntoScheduleConfigs erases them. This metadata never participates in conflict detection.
#[derive(Clone, Copy)]
pub(super) struct Registration {
    system: &'static str,
    marker: &'static str,
}

impl Registration {
    pub(super) fn new<M>(systems: &impl IntoScheduleConfigs<ScheduleSystem, M>) -> Self {
        Self {
            system: std::any::type_name_of_val(systems),
            marker: type_name::<M>(),
        }
    }

    fn single_param(self) -> Option<&'static str> {
        let (_, signature) = self.marker.split_once("fn(")?;
        let (param, _) = signature.split_once(')')?;
        let (kind, arg) = param.strip_suffix('>')?.split_once('<')?;
        let arg = arg.trim_start_matches("'_, ");
        if arg.contains(',') {
            return None;
        }
        match kind.rsplit("::").next()? {
            "Res" | "ResMut" => Some(arg),
            "Query" => arg.strip_prefix("&mut ").or_else(|| arg.strip_prefix('&')),
            _ => None,
        }
    }
}

// Rust type names can contain nested tuples and generic parameters.
fn tuple_items(name: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0usize;
    name.strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or("")
        .split(move |c| match c {
            '(' | '<' | '[' => {
                depth += 1;
                false
            }
            ')' | '>' | ']' => {
                depth = depth.saturating_sub(1);
                false
            }
            ',' => depth == 0,
            _ => false,
        })
        .map(str::trim)
        .filter(|item| !item.is_empty())
}

impl AmbiguitySettings {
    pub(super) fn register_resource<R: Resource>(&mut self) {
        if !bevy_names_available() {
            self.resources.insert(TypeId::of::<R>(), type_name::<R>());
        }
    }

    fn record(&mut self, label: InternedScheduleLabel, keys: Vec<SystemKey>, names: Registration) {
        if names.system.starts_with('(') {
            let items = tuple_items(names.system).zip(tuple_items(names.marker).skip(1));
            let items: Vec<_> = items.collect();
            if items.len() == keys.len() {
                for (key, (system, marker)) in keys.into_iter().zip(items) {
                    self.registrations
                        .insert((label, key), Registration { system, marker });
                }
            }
        } else if let [key] = keys.as_slice() {
            self.registrations.insert((label, *key), names);
        }
    }

    pub(super) fn build_error(
        &self,
        error: &ScheduleBuildError,
        world: &World,
        schedule: &Schedule,
    ) -> String {
        if matches!(
            error,
            ScheduleBuildError::Elevated(ScheduleBuildWarning::Ambiguity(_))
        ) {
            use std::fmt::Write;
            let mut message = String::from(
                "Systems with conflicting access have no defined order. Add before, after or chain to order them.",
            );
            for report in self.reports(world, schedule, &self.systems(schedule)) {
                let access = if report.conflicts.is_empty() {
                    "World".into()
                } else {
                    report.conflicts.join(", ")
                };
                let _ = write!(
                    message,
                    "\n{} and {} conflict on {access}",
                    report.system_a, report.system_b
                );
            }
            return message;
        }
        error.to_string(schedule.graph(), world)
    }

    fn systems(&self, schedule: &Schedule) -> Vec<ScheduleSystemInfo> {
        // Successful builds move systems into the executor. Elevated warnings
        // leave them in the graph.
        let label = schedule.label();
        schedule
            .systems()
            .into_iter()
            .flatten()
            .chain(
                schedule
                    .graph()
                    .systems
                    .iter()
                    .map(|(key, system, _)| (key, system)),
            )
            .map(|(key, system)| ScheduleSystemInfo {
                key,
                name: if bevy_names_available() {
                    system.name().to_string()
                } else {
                    self.registrations
                        .get(&(label, key))
                        .map(|r| r.system.to_owned())
                        .unwrap_or_else(|| format!("{key:?}"))
                },
            })
            .collect()
    }

    fn reports(
        &self,
        world: &World,
        schedule: &Schedule,
        systems: &[ScheduleSystemInfo],
    ) -> Vec<ScheduleAmbiguity> {
        let graph = schedule.graph();
        if graph.conflicting_systems().is_empty() {
            return Vec::new();
        }
        let label = schedule.label();
        let registration = |key| self.registrations.get(&(label, key));
        let names: HashMap<_, _> = systems
            .iter()
            .map(|system| (system.key, &system.name))
            .collect();
        let name = |key| {
            names
                .get(&key)
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("{key:?}"))
        };
        let mut reports = Vec::new();
        for &(a, b, ref ids) in graph.conflicting_systems().iter() {
            let mut conflicts: Vec<_> = ids
                .iter()
                .map(|&id| {
                    world
                        .components()
                        .get_name(id)
                        .filter(|_| bevy_names_available())
                        .map(|n| n.to_string())
                        .or_else(|| {
                            world
                                .components()
                                .get_info(id)?
                                .type_id()
                                .and_then(|ty| self.resources.get(&ty).map(|s| s.to_string()))
                        })
                        .or_else(|| {
                            if ids.len() != 1 {
                                return None;
                            }
                            [a, b].into_iter().find_map(|key| {
                                registration(key)?.single_param().map(str::to_string)
                            })
                        })
                        .unwrap_or_else(|| format!("{id:?}"))
                })
                .collect();
            conflicts.sort_unstable();
            let mut pair = [name(a), name(b)];
            pair.sort_unstable();
            let [system_a, system_b] = pair;
            reports.push(ScheduleAmbiguity {
                schedule: format!("{label:?}"),
                system_a,
                system_b,
                conflicts,
            });
        }
        reports.sort_unstable();
        reports
    }
}

#[cfg(test)]
#[path = "../tests/unit/ambiguity.rs"]
mod tests;
