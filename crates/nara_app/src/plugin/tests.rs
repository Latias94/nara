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

#[test]
fn planning_defers_factories_and_reports_order_and_reuse() {
    let trace = Trace::default();
    let mut app = App::new();
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = || {
        let trace = trace.clone();
        let calls = calls.clone();
        PluginDefinition::infallible(PluginDefinitionId::new("test.source", 1), [], move || {
            calls.fetch_add(1, Ordering::Relaxed);
            trace.plugin::<0>()
        })
    };
    let plan = app
        .plan_plugins((trace.plugin::<1>(), factory(), factory()))
        .unwrap();
    assert!(trace.0.lock().unwrap().is_empty());
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(plan.report().reused_definitions, [SOURCE]);
    assert_eq!(
        plan.report()
            .ordered_plugins
            .iter()
            .map(|p| (p.id, p.already_installed))
            .collect::<Vec<_>>(),
        [(SOURCE, false), (ORDERED, false)]
    );
    app.install_plan(plan).unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    let reuse = app.plan_plugins(factory()).unwrap();
    assert!(
        reuse
            .report()
            .ordered_plugins
            .iter()
            .all(|p| p.already_installed)
    );
    assert_eq!(reuse.report().reused_definitions, [SOURCE]);
    app.install_plan(reuse).unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    trace.assert_lifecycle(app, &[SOURCE, ORDERED]);
}

#[test]
fn plan_includes_transitively_skipped_bridges_and_rejects_stale_batches() {
    let trace = Trace::default();
    let mut app = App::new();
    let plan = app
        .plan_plugins((
            trace.plugin::<3>(),
            trace.plugin::<2>(),
            trace.plugin::<1>(),
        ))
        .unwrap();
    assert_eq!(
        plan.report().skipped_optional,
        [
            SkippedOptionalPlugin {
                plugin_id: FOLLOWER,
                missing_prerequisites: vec![OPTIONAL]
            },
            SkippedOptionalPlugin {
                plugin_id: OPTIONAL,
                missing_prerequisites: vec![SOURCE]
            },
        ]
    );
    assert!(plan.report().to_string().contains("test.optional"));
    assert!(matches!(
        App::new().install_plan(plan),
        Err(PluginError::StalePlan)
    ));
    let plan = app.plan_plugins(trace.plugin::<1>()).unwrap();
    app.init_schedule(crate::CoreStage::Update).unwrap();
    assert!(matches!(
        app.install_plan(plan),
        Err(PluginError::StalePlan)
    ));
    let plan = app.plan_plugins(trace.plugin::<1>()).unwrap();
    app.add_plugin(trace.plugin::<0>()).unwrap();
    assert!(matches!(
        app.install_plan(plan),
        Err(PluginError::StalePlan)
    ));
    trace.assert_lifecycle(app, &[SOURCE]);
}

#[test]
fn installation_preserves_preflight_visibility_and_reverse_shutdown_on_failure() {
    #[derive(Resource)]
    struct Built;
    impl PluginPreflightResource for Built {}
    struct First(Trace);
    impl Plugin for First {
        fn declaration() -> &'static PluginDeclaration {
            &DECLARATIONS[0]
        }
        fn build(&self, app: &mut App) -> Result<(), PluginError> {
            app.insert_resource(Built)?;
            self.0.plugin::<0>().build(app)
        }
        fn shutdown(&self, context: &mut PluginShutdownContext<'_>) -> Result<(), PluginError> {
            self.0.plugin::<0>().shutdown(context)
        }
    }
    struct Fails(Trace);
    impl Plugin for Fails {
        fn declaration() -> &'static PluginDeclaration {
            &DECLARATIONS[1]
        }
        fn preflight(&self, context: &PluginPreflightContext<'_>) -> Result<(), PluginError> {
            assert!(context.get_structural_resource::<Built>().is_some());
            self.0.plugin::<1>().preflight(context)
        }
        fn build(&self, app: &mut App) -> Result<(), PluginError> {
            self.0.plugin::<1>().build(app)?;
            Err(PluginError::SetupFailed {
                plugin: ORDERED,
                message: "expected failure".into(),
            })
        }
        fn shutdown(&self, context: &mut PluginShutdownContext<'_>) -> Result<(), PluginError> {
            self.0.plugin::<1>().shutdown(context)
        }
    }
    for explicit in [false, true] {
        let trace = Trace::default();
        let mut app = App::new();
        let plugins = (Fails(trace.clone()), First(trace.clone()));
        let result = if explicit {
            let plan = app.plan_plugins(plugins).unwrap();
            app.install_plan(plan)
        } else {
            app.add_plugins(plugins).map_err(PluginError::from)
        };
        assert!(matches!(
            result,
            Err(PluginError::SetupFailed {
                plugin: ORDERED,
                ..
            })
        ));
        assert_eq!(
            *trace.0.lock().unwrap(),
            [
                (SOURCE, PluginHook::Build),
                (ORDERED, PluginHook::Preflight),
                (ORDERED, PluginHook::Build),
                (ORDERED, PluginHook::Shutdown),
                (SOURCE, PluginHook::Shutdown),
            ]
        );
    }
}

#[test]
fn first_preflight_panic_has_no_committed_predecessor() {
    struct Panics;
    impl Plugin for Panics {
        fn declaration() -> &'static PluginDeclaration {
            &DECLARATIONS[0]
        }
        fn preflight(&self, _: &PluginPreflightContext<'_>) -> Result<(), PluginError> {
            panic!("preflight")
        }
        fn build(&self, _: &mut App) -> Result<(), PluginError> {
            unreachable!()
        }
    }
    let mut app = App::new();
    let plan = app.plan_plugins(Panics).unwrap();
    assert!(matches!(
        app.install_plan(plan),
        Err(PluginError::HookPanicked {
            plugin: SOURCE,
            hook: PluginHook::Preflight
        })
    ));
    assert!(!app.has_plugin(SOURCE));
    app.add_plugin(Trace::default().plugin::<0>()).unwrap();
}
