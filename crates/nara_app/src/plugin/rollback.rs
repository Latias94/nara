use super::*;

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
