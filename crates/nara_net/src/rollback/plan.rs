use std::{any::TypeId, collections::HashSet, fmt};

use nara_app::{App, FixedCheckpointRequirement, PluginId};
use nara_ecs::{Resource, World};

use crate::NetError;

/// Controls admission of declared plugin contracts before startup.
/// Resource requirements are validated separately after runner registration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RollbackAdmissionPolicy {
    #[default]
    Permissive,
    RejectIncompatible,
    /// Reject both unknown and explicitly incompatible plugins.
    Strict,
}

impl RollbackAdmissionPolicy {
    pub(super) fn check(self, app: &App) -> Result<(), NetError> {
        if self == Self::Permissive {
            return Ok(());
        }
        let audit = RollbackPlan::audit_app(app);
        if audit.has_incompatible() || (self == Self::Strict && !audit.unknown_plugins.is_empty()) {
            return Err(NetError::RollbackAdmissionRejected {
                policy: self,
                audit: Box::new(audit),
            });
        }
        Ok(())
    }
}

/// Proposed resource coverage. Registrations here describe a plan for inspection.
/// Use the runner's registration methods to install actual callbacks.
#[derive(Default, Clone, Debug)]
pub struct RollbackPlan {
    pub(super) captures: HashSet<TypeId>,
    pub(super) digests: HashSet<TypeId>,
}

impl RollbackPlan {
    pub fn register_capture<R: Resource>(&mut self) -> &mut Self {
        self.captures.insert(TypeId::of::<R>());
        self
    }

    pub fn register_digest<R: Resource>(&mut self) -> &mut Self {
        self.digests.insert(TypeId::of::<R>());
        self
    }

    /// Inspect declarations and live requirements before any runner hooks are assumed.
    pub fn audit_app(app: &App) -> RollbackPlanAudit {
        Self::default().audit(app)
    }

    /// Compare live resource requirements with the planned capture and digest coverage.
    /// Plugin declarations alone cannot identify the game state owned by arbitrary systems.
    pub fn audit(&self, app: &App) -> RollbackPlanAudit {
        let plugins = app.rollback_compatibility_report();
        let mut audit = RollbackPlanAudit {
            app_admitted: app.rollback_admission().admitted,
            unknown_plugins: plugins.unknown_plugins().collect(),
            incompatible_plugins: plugins.incompatible_plugins().collect(),
            checkpointable_plugins: plugins.checkpointable_plugins().collect(),
            covered_checkpointable_plugins: plugins.covered_checkpointable_plugins().collect(),
            uncovered_checkpointable_plugins: plugins.uncovered_checkpointable_plugins().collect(),
            confirmed_tick_only_plugins: plugins.confirmed_tick_only_plugins().collect(),
            ..Default::default()
        };
        for (resource, name) in requirements(app.world()) {
            if !resource.is_some_and(|id| self.captures.contains(&id)) {
                audit.missing_capture.push(name);
            }
            if !resource.is_some_and(|id| self.digests.contains(&id)) {
                audit.missing_digest.push(name);
            }
        }
        audit.missing_capture.sort_unstable();
        audit.missing_digest.sort_unstable();
        audit
    }
}

pub(super) fn requirements(
    world: &World,
) -> impl Iterator<Item = (Option<TypeId>, &'static str)> + '_ {
    world.resource_entities().iter().filter_map(|(id, entity)| {
        let requirement = world.get::<FixedCheckpointRequirement>(entity)?;
        if !world.contains_resource_by_id(id) {
            return None;
        }
        Some((world.components().get_info(id)?.type_id(), requirement.0))
    })
}

/// Snapshot of declared plugin contracts and uncovered live resource requirements.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RollbackPlanAudit {
    /// Actual bare fixed-timeline admission at inspection time, including taint and registration.
    pub app_admitted: bool,
    pub unknown_plugins: Vec<PluginId>,
    pub incompatible_plugins: Vec<(PluginId, &'static str)>,
    pub checkpointable_plugins: Vec<PluginId>,
    /// Fixed timeline coverage, independent of the runner's own resource hooks.
    pub covered_checkpointable_plugins: Vec<PluginId>,
    pub uncovered_checkpointable_plugins: Vec<PluginId>,
    pub confirmed_tick_only_plugins: Vec<PluginId>,
    pub missing_capture: Vec<&'static str>,
    pub missing_digest: Vec<&'static str>,
}

impl RollbackPlanAudit {
    pub fn has_incompatible(&self) -> bool {
        !self.incompatible_plugins.is_empty()
    }

    /// Whether the bare App admitted rollback when inspected. Runner-owned hooks and
    /// portable coverage are assessed separately by RollbackWorldRunner::coverage_audit.
    pub fn has_app_coverage(&self) -> bool {
        self.app_admitted
    }

    /// Static plan only. Use RollbackWorldRunner::coverage_audit for live admission.
    pub fn is_ready(&self) -> bool {
        !self.has_incompatible()
            && self.unknown_plugins.is_empty()
            && self.missing_capture.is_empty()
            && self.missing_digest.is_empty()
    }
}

impl fmt::Display for RollbackPlanAudit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Static plan ready = {}, bare App admitted = {}. Check coverage_audit().is_same_world_ready() for runner admission.",
            self.is_ready(),
            self.has_app_coverage()
        )?;
        for (id, reason) in &self.incompatible_plugins {
            writeln!(f, "{id} incompatible ({reason})")?;
        }
        for (contract, plugins) in [
            ("unknown", &self.unknown_plugins),
            (
                "checkpointable (fixed hook)",
                &self.covered_checkpointable_plugins,
            ),
            (
                "checkpointable (requires driver)",
                &self.uncovered_checkpointable_plugins,
            ),
            ("confirmed tick only", &self.confirmed_tick_only_plugins),
        ] {
            for id in plugins {
                writeln!(f, "{id} {contract}")?;
            }
        }
        for name in &self.missing_capture {
            writeln!(f, "missing capture for {name}")?;
        }
        for name in &self.missing_digest {
            writeln!(f, "missing digest for {name}")?;
        }
        Ok(())
    }
}
