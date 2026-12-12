use std::sync::Mutex;

use super::*;
use crate::RuntimeInstance;

const SOURCE: PluginId = PluginId::new("test.source");
const ORDERED: PluginId = PluginId::new("test.ordered");
const OPTIONAL: PluginId = PluginId::new("test.optional");
const FOLLOWER: PluginId = PluginId::new("test.follower");
const CYCLE_A: PluginId = PluginId::new("test.cycle-a");
const CYCLE_B: PluginId = PluginId::new("test.cycle-b");
const CYCLE_C: PluginId = PluginId::new("test.cycle-c");

static DECLARATIONS: [PluginDeclaration; 7] = [
    PluginDeclaration::new(SOURCE, PluginCategory::Core),
    PluginDeclaration::new(ORDERED, PluginCategory::Core).after_plugins(&[SOURCE]),
    PluginDeclaration::new(OPTIONAL, PluginCategory::Core)
        .optional_requires_all(&[SOURCE, ORDERED]),
    PluginDeclaration::new(FOLLOWER, PluginCategory::Core).optional_requires_all(&[OPTIONAL]),
    PluginDeclaration::new(CYCLE_A, PluginCategory::Core).requires_plugins(&[CYCLE_B]),
    PluginDeclaration::new(CYCLE_B, PluginCategory::Core).after_plugins(&[CYCLE_C]),
    PluginDeclaration::new(CYCLE_C, PluginCategory::Core).optional_requires_all(&[CYCLE_A]),
];

#[derive(Clone, Default)]
struct Trace(Arc<Mutex<Vec<(PluginId, PluginHook)>>>);

impl Trace {
    fn plugin<const N: usize>(&self) -> Traced<N> {
        Traced(self.clone())
    }

    fn assert_lifecycle(&self, app: App, ordered: &[PluginId]) {
        RuntimeInstance::start(app).unwrap().finish().unwrap();
        let expected: Vec<_> = ordered
            .iter()
            .flat_map(|&id| [(id, PluginHook::Preflight), (id, PluginHook::Build)])
            .chain(ordered.iter().map(|&id| (id, PluginHook::Finish)))
            .chain(ordered.iter().rev().map(|&id| (id, PluginHook::Shutdown)))
            .collect();
        assert_eq!(*self.0.lock().unwrap(), expected);
    }
}

struct Traced<const N: usize>(Trace);

impl<const N: usize> Traced<N> {
    fn record(&self, hook: PluginHook) {
        self.0
            .0
            .lock()
            .unwrap()
            .push((Self::declaration().id, hook));
    }
}

impl<const N: usize> Plugin for Traced<N> {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATIONS[N]
    }

    fn preflight(&self, _: &PluginPreflightContext<'_>) -> Result<(), PluginError> {
        self.record(PluginHook::Preflight);
        Ok(())
    }

    fn build(&self, _: &mut App) -> Result<(), PluginError> {
        self.record(PluginHook::Build);
        Ok(())
    }

    fn finish(&self, _: &mut App) -> Result<(), PluginError> {
        self.record(PluginHook::Finish);
        Ok(())
    }

    fn shutdown(&self, _: &mut PluginShutdownContext<'_>) -> Result<(), PluginError> {
        self.record(PluginHook::Shutdown);
        Ok(())
    }
}

#[test]
fn soft_ordering_applies_to_the_entire_lifecycle_in_either_registration_order() {
    for reverse in [false, true] {
        let trace = Trace::default();
        let mut app = App::new();
        if reverse {
            app.add_plugins((trace.plugin::<1>(), trace.plugin::<0>()))
                .unwrap();
        } else {
            app.add_plugins((trace.plugin::<0>(), trace.plugin::<1>()))
                .unwrap();
        }
        trace.assert_lifecycle(app, &[SOURCE, ORDERED]);
    }
}

#[test]
fn soft_ordering_accepts_absent_plugins_and_rejects_late_predecessors() {
    let trace = Trace::default();
    let mut app = App::new();
    app.add_plugin(trace.plugin::<1>()).unwrap();
    assert!(matches!(
        app.add_plugin(trace.plugin::<0>()),
        Err(AddPluginsError::Plan(
            PluginPlanError::OrderingAlreadyCommitted {
                plugin: ORDERED,
                after: SOURCE,
            }
        ))
    ));
    trace.assert_lifecycle(app, &[ORDERED]);
}

#[test]
fn missing_or_disabled_prerequisites_skip_optional_factories_and_dependents() {
    for disable_source in [false, true] {
        let trace = Trace::default();
        let optional = PluginDefinition::infallible::<Traced<2>, _>(
            PluginDefinitionId::new("test.optional", 1),
            [],
            || panic!("inactive plugin factory ran"),
        );
        let plugins = PluginGroupBuilder::new()
            .add(trace.plugin::<3>())
            .add_definition(optional)
            .add(trace.plugin::<1>());
        let plugins = if disable_source {
            plugins.add(trace.plugin::<0>()).disable_id(SOURCE)
        } else {
            plugins
        };
        let mut app = App::new();
        app.add_plugins(plugins).unwrap();
        assert!(!app.has_plugin(OPTIONAL));
        assert!(!app.has_plugin(FOLLOWER));
        trace.assert_lifecycle(app, &[ORDERED]);
    }
}

#[test]
fn optional_plugins_order_after_installed_and_pending_prerequisites() {
    let trace = Trace::default();
    let mut app = App::new();
    app.add_plugin(trace.plugin::<0>()).unwrap();
    app.add_plugins((
        trace.plugin::<3>(),
        trace.plugin::<2>(),
        trace.plugin::<1>(),
    ))
    .unwrap();
    trace.assert_lifecycle(app, &[SOURCE, ORDERED, OPTIONAL, FOLLOWER]);
}

#[test]
fn explicitly_disabling_an_optional_plugin_skips_its_lifecycle() {
    let trace = Trace::default();
    let mut app = App::new();
    app.add_plugins(
        PluginGroupBuilder::new()
            .add(trace.plugin::<2>())
            .add(trace.plugin::<1>())
            .add(trace.plugin::<0>())
            .disable::<Traced<2>>(),
    )
    .unwrap();
    assert!(!app.has_plugin(OPTIONAL));
    trace.assert_lifecycle(app, &[SOURCE, ORDERED]);
}

#[test]
fn required_soft_and_optional_edges_can_form_a_cycle() {
    let trace = Trace::default();
    let mut app = App::new();
    assert!(matches!(
        app.add_plugins((
            trace.plugin::<4>(),
            trace.plugin::<5>(),
            trace.plugin::<6>()
        )),
        Err(AddPluginsError::Plan(PluginPlanError::DependencyCycle {
            plugin: CYCLE_A
        }))
    ));
    trace.assert_lifecycle(app, &[]);
}
