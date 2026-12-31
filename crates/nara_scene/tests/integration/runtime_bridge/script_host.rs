use super::*;
use nara_scene::{bridge::script_host::*, spatial::Transform};

struct Gameplay {
    targets: Vec<LiveEntityAddress>,
    grants: ScriptGrantRequirements,
    calls: u64,
    fail_init: bool,
    probe: Option<RuntimeOp>,
}
impl GuestScriptModule for Gameplay {
    fn declared_grants(&self) -> ScriptGrantRequirements {
        self.grants.clone()
    }
    fn initialize(&mut self) -> Result<(), GuestScriptError> {
        if self.fail_init {
            Err(GuestScriptError::Guest("compile failed".into()))
        } else {
            Ok(())
        }
    }
    fn step(
        &mut self,
        _: &GuestStepContext,
        bridge: &mut ScriptBridgeClient<'_>,
    ) -> Result<(), GuestScriptError> {
        if let Some(op) = &self.probe {
            // Ignoring a denied submission cannot reopen the client or hide it from the host.
            for _ in 0..4 {
                let _ = bridge.batch(vec![op.clone()]);
            }
            return Ok(());
        }
        let first = self.targets[0];
        let read = bridge.batch(vec![
            RuntimeOp::ReadField {
                target: first,
                component: component::<Tuning>(),
                path: path("speed"),
            },
            RuntimeOp::ReadComponent {
                target: first,
                component: component::<Tuning>(),
            },
            RuntimeOp::ReadTransforms {
                targets: self.targets.clone(),
            },
        ])?;
        let [
            RuntimeOpResult::Value(ComponentValue::U64(speed)),
            RuntimeOpResult::Value(ComponentValue::Map(fields)),
            RuntimeOpResult::Transforms { values },
        ] = read.results.as_slice()
        else {
            panic!("{read:?}")
        };
        assert_eq!(
            fields,
            &BTreeMap::from([("speed".into(), ComponentValue::U64(*speed))])
        );
        let mut values = values.clone();
        let (rows, tail) = values.as_chunks_mut::<10>();
        assert!(tail.is_empty());
        assert_eq!(rows.len(), self.targets.len());
        for row in rows {
            row[0] += *speed as f32;
        }
        self.calls += 1;
        let count = u64::MAX - self.calls;
        let response = bridge.batch(vec![
            write(first, component::<Tuning>(), "speed", speed + 1),
            RuntimeOp::WriteTransforms {
                targets: self.targets.clone(),
                values,
            },
            invoke(
                &RuntimeActionId::new("game.record").unwrap(),
                count_arg(count),
            ),
        ])?;
        assert_eq!(
            response.results,
            [
                RuntimeOpResult::Written,
                RuntimeOpResult::Written,
                RuntimeOpResult::Value(ComponentValue::List(vec![
                    ComponentValue::Null,
                    ComponentValue::U64(count)
                ]))
            ]
        );
        Ok(())
    }
}

#[test]
fn priority_ties_grants_and_limits_are_isolated() {
    let (mut f, _) = setup();
    let mut host = GuestScriptHost::new(f.world(), ScriptTransport::Value).unwrap();
    let action = RuntimeActionId::new("game.record").unwrap();
    assert!(ScriptModuleId::new("  ").is_err());
    for (name, priority, count, batches) in [
        ("b", 0, 2, 4),
        ("a", 0, 1, 4),
        ("denied", 8, 4, 4),
        ("limited", 7, 3, 1),
    ] {
        let (_, mut module) = setup();
        if name == "denied" {
            module.grants.actions.clear();
        }
        module.probe = Some(invoke(&action, count_arg(count)));
        let limits = ScriptStepLimits {
            max_batches: batches,
            ..Default::default()
        };
        host.register_module(script_id(name), Box::new(module), limits, priority)
            .unwrap();
    }
    assert_eq!(host.module_count(), 4);
    assert!(host.has_module(&script_id("limited")));
    assert_eq!(host.module_ids()[0].as_str(), "a");
    let report = host.step_fixed(f.world(), &Default::default()).unwrap();
    assert_eq!(
        report.faults,
        [
            ScriptModuleFault {
                id: script_id("denied"),
                error: GuestScriptError::UndeclaredOperation(0).into(),
            },
            ScriptModuleFault {
                id: script_id("limited"),
                error: GuestScriptError::BudgetExceeded("max_batches").into(),
            },
        ]
    );
    assert_eq!(
        f.world().resource::<ActionCalls>().0,
        [3, 1, 1, 1, 1, 2, 2, 2, 2]
    );
}

#[derive(Clone, Default)]
struct Observer {
    log: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    name: &'static str,
    state: u8,
    fail_bind: bool,
    fail_snapshot: bool,
    fail_restore: bool,
    intercept: Option<Result<ScriptActionIntercept, GuestScriptError>>,
}

impl GuestScriptModule for Observer {
    fn initialize(&mut self) -> Result<(), GuestScriptError> {
        if self.fail_bind {
            return Err(GuestScriptError::Guest("bind".into()));
        }
        Ok(())
    }

    fn declared_grants(&self) -> ScriptGrantRequirements {
        let mut grants = ScriptGrantRequirements::default();
        if self.intercept.is_some() {
            grants
                .actions
                .insert(RuntimeActionId::new("game.record").unwrap());
        }
        grants
    }

    fn step(
        &mut self,
        _: &GuestStepContext,
        _: &mut ScriptBridgeClient<'_>,
    ) -> Result<(), GuestScriptError> {
        self.state += 1;
        self.log
            .borrow_mut()
            .push(format!("{} {}", self.name, self.state));
        Ok(())
    }

    fn snapshot_state(&self) -> Result<Vec<u8>, GuestScriptError> {
        if self.fail_snapshot {
            return Err(GuestScriptError::Guest("snapshot".into()));
        }
        Ok(vec![self.state])
    }

    fn restore_state(&mut self, state: &[u8]) -> Result<(), GuestScriptError> {
        self.state = state[0];
        if self.fail_restore {
            return Err(GuestScriptError::Guest("restore".into()));
        }
        Ok(())
    }

    fn on_spawn(
        &mut self,
        entity: Entity,
        _: &mut ScriptBridgeClient<'_>,
    ) -> Result<(), GuestScriptError> {
        self.log.borrow_mut().push(format!("spawn {entity:?}"));
        Ok(())
    }

    fn on_despawn(
        &mut self,
        entity: Entity,
        _: &mut ScriptBridgeClient<'_>,
    ) -> Result<(), GuestScriptError> {
        self.log.borrow_mut().push(format!("despawn {entity:?}"));
        Ok(())
    }

    fn on_event(
        &mut self,
        event: &ScriptLifecycleEvent,
        _: &mut ScriptBridgeClient<'_>,
    ) -> Result<(), GuestScriptError> {
        if let ScriptLifecycleEvent::UiAction { name } = event {
            self.log.borrow_mut().push(name.clone());
        }
        Ok(())
    }

    fn on_update(
        &mut self,
        delta: Duration,
        _: &mut ScriptBridgeClient<'_>,
    ) -> Result<(), GuestScriptError> {
        self.log
            .borrow_mut()
            .push(format!("{}ms", delta.as_millis()));
        Ok(())
    }

    fn on_shutdown(&mut self) {
        self.log.borrow_mut().push(format!("stop {}", self.name));
    }

    fn intercept_action(
        &mut self,
        _: &RuntimeActionId,
        args: &BTreeMap<String, ComponentValue>,
        _: &mut ScriptBridgeClient<'_>,
    ) -> Result<ScriptActionIntercept, GuestScriptError> {
        assert_eq!(args, &count_arg(42));
        self.log.borrow_mut().push(self.name.into());
        self.intercept.clone().unwrap()
    }
}

#[test]
fn lifecycle_and_transactional_reload() {
    let mut f = Fixture::new();
    let entity = f.first_entity;
    let world = f.world();
    let mut host = GuestScriptHost::new(world, ScriptTransport::Value).unwrap();
    let id = script_id("observer");
    let mut module = Observer {
        name: "first",
        ..Default::default()
    };
    let log = module.log.clone();
    host.register_module(id.clone(), Box::new(module.clone()), Default::default(), 0)
        .unwrap();
    for event in [
        ScriptLifecycleEvent::EntitySpawned { entity },
        ScriptLifecycleEvent::UiAction { name: "go".into() },
        ScriptLifecycleEvent::EntityDespawned { entity },
    ] {
        assert!(
            host.dispatch_event(world, &event)
                .unwrap()
                .faults
                .is_empty()
        );
    }
    let update = host.step_update(world, Duration::from_millis(20)).unwrap();
    assert!(update.faults.is_empty());
    assert_eq!(
        *log.borrow(),
        [
            format!("spawn {entity:?}"),
            "go".into(),
            format!("despawn {entity:?}"),
            "20ms".into(),
        ]
    );
    log.borrow_mut().clear();
    fixed(&mut host, world, &Default::default()).unwrap();
    module.name = "bad";
    module.fail_restore = true;
    let result = host.reload_module(&id, Box::new(module.clone()), Default::default(), 0, world);
    assert_eq!(
        result,
        Err(GuestScriptError::Guest("restore".into()).into())
    );
    fixed(&mut host, world, &Default::default()).unwrap();
    module.name = "second";
    module.fail_restore = false;
    host.reload_module(&id, Box::new(module), Default::default(), 0, world)
        .unwrap();
    fixed(&mut host, world, &Default::default()).unwrap();
    assert!(host.unregister_module(&id, world).unwrap());
    assert!(!host.unregister_module(&id, world).unwrap());
    assert_eq!(
        *log.borrow(),
        [
            "first 1",
            "stop bad",
            "first 2",
            "stop first",
            "second 3",
            "stop second"
        ]
    );
}

#[test]
fn failed_snapshot_keeps_the_original_module_and_state() {
    let mut f = Fixture::new();
    let world = f.world();
    let mut host = GuestScriptHost::new(world, ScriptTransport::Value).unwrap();
    let id = script_id("counter");
    let original = Observer {
        name: "counter",
        fail_snapshot: true,
        ..Default::default()
    };
    let log = original.log.clone();
    host.register_module(id.clone(), Box::new(original), Default::default(), 0)
        .unwrap();
    fixed(&mut host, world, &Default::default()).unwrap();
    let replacement = Box::<Observer>::default();
    assert_eq!(
        host.reload_module(&id, replacement, Default::default(), 1, world),
        Err(ScriptHostError::Guest(GuestScriptError::Guest(
            "snapshot".into()
        )))
    );
    fixed(&mut host, world, &Default::default()).unwrap();
    assert_eq!(*log.borrow(), ["counter 1", "counter 2"]);
    assert_eq!(host.generation(&id), Some(0));
    assert_eq!(host.metrics().failed_reloads, 1);
    assert_eq!(host.metrics().total_reloads, 0);
}

#[test]
fn runner_drains_reloads_before_fixed_and_display_steps_and_preserves_live_state() {
    let mut f = Fixture::new();
    let delta = Duration::from_millis(20);
    f.app
        .insert_resource(nara_app::FixedTime::new(delta).unwrap())
        .unwrap();
    let id = script_id("counter");
    let mut host = GuestScriptHost::new(f.world(), ScriptTransport::Value).unwrap();
    let template = Observer::default();
    let module = |name| {
        Box::new(Observer {
            name,
            ..template.clone()
        })
    };
    host.register_module(id.clone(), module("old"), Default::default(), 0)
        .unwrap();
    ScriptHostRunner::install(&mut f.app, host).unwrap();
    f.app.update_with_delta(delta * 2).unwrap();
    let queue = |f: &mut Fixture, module| {
        f.world().non_send_mut::<ScriptHostRunner>().queue_reload(
            id.clone(),
            module,
            Default::default(),
            0,
        );
    };
    let mut bad = module("bad-bind");
    bad.fail_bind = true;
    queue(&mut f, bad);
    let mut bad = module("bad-restore");
    bad.fail_restore = true;
    queue(&mut f, bad);
    f.app.update_with_delta(delta).unwrap();
    {
        let mut runner = f.world().non_send_mut::<ScriptHostRunner>();
        assert_eq!(runner.host().generation(&id), Some(0));
        assert_eq!(
            runner.drain_reload_results().collect::<Vec<_>>(),
            ["bind", "restore"].map(|reason| Err(ScriptModuleFault {
                id: id.clone(),
                error: GuestScriptError::Guest(reason.into()).into(),
            }))
        );
    }
    queue(&mut f, module("new"));
    f.app.update_with_delta(delta).unwrap();
    queue(&mut f, module("display"));
    f.app.update_with_delta(Duration::ZERO).unwrap();
    f.app.update_with_delta(delta).unwrap();
    let mut runner = f.world().non_send_mut::<ScriptHostRunner>();
    assert_eq!(
        runner.drain_reload_results().collect::<Vec<_>>(),
        [1, 2].map(|generation| Ok(ScriptReloadOutcome {
            module_id: id.clone(),
            snapshot_bytes: 1,
            generation,
        }))
    );
    assert_eq!(runner.host().generation(&id), Some(2));
    assert_eq!(
        runner.host().metrics(),
        ScriptHostMetrics {
            modules_loaded: 1,
            total_reloads: 2,
            failed_reloads: 2,
            fixed_steps: 5,
            update_steps: 5,
            total_applied_mutations: 0,
        }
    );
    assert_eq!(runner.last_fixed, Some(Ok(ScriptBatchReport::default())));
    assert_eq!(runner.last_update, Some(Ok(ScriptBatchReport::default())));
    assert_eq!(
        *template.log.borrow(),
        [
            "old 1",
            "old 2",
            "40ms",
            "stop bad-bind",
            "stop bad-restore",
            "old 3",
            "20ms",
            "stop old",
            "new 4",
            "20ms",
            "stop new",
            "0ms",
            "display 5",
            "20ms"
        ]
    );
}

#[test]
fn action_chain_short_circuits_and_falls_back_once_on_fault() {
    use ScriptActionIntercept::{Continue, Override, Reject};
    let (mut f, _) = setup();
    let action = RuntimeActionId::new("game.record").unwrap();
    let world = f.world();
    let mut host = GuestScriptHost::new(world, ScriptTransport::Value).unwrap();
    let observer = Observer::default();
    for (name, priority, decision) in [
        ("reject", 0, Ok(Reject("blocked".into()))),
        ("override", 1, Ok(Override(ComponentValue::Bool(true)))),
        ("before", 1, Ok(Continue)),
        ("fault", -1, Err(GuestScriptError::Guest("fault".into()))),
    ] {
        let module = Observer {
            name,
            intercept: Some(decision),
            ..observer.clone()
        };
        host.register_module(
            script_id(name),
            Box::new(module),
            Default::default(),
            priority,
        )
        .unwrap();
    }
    let invoke = |host: &mut GuestScriptHost, world: &mut World| {
        observer.log.borrow_mut().clear();
        host.invoke_action_with_intercepts(world, &action, count_arg(42))
            .unwrap()
    };
    assert_eq!(
        invoke(&mut host, world).result,
        Ok(ComponentValue::Bool(true))
    );
    assert_eq!(*observer.log.borrow(), ["before", "override"]);
    host.unregister_module(&script_id("override"), world)
        .unwrap();
    assert_eq!(
        invoke(&mut host, world).result,
        Err(RuntimeActionError::Handler("blocked".into()))
    );
    assert_eq!(*observer.log.borrow(), ["before", "reject"]);
    assert!(world.resource::<ActionCalls>().0.is_empty());
    host.unregister_module(&script_id("reject"), world).unwrap();
    let report = invoke(&mut host, world);
    assert!(report.result.is_ok());
    assert_eq!(report.faults[0].id, script_id("fault"));
    assert_eq!(*observer.log.borrow(), ["before", "fault"]);
    assert_eq!(world.resource::<ActionCalls>().0, [42]);
}

fn setup() -> (Fixture, Gameplay) {
    let mut f = Fixture::new();
    f.grant_tuning();
    setup_gameplay(f)
}

fn setup_gameplay(mut f: Fixture) -> (Fixture, Gameplay) {
    let action = register_record_action(&mut f.app).id;
    f.app
        .register_runtime_access::<Transform>(RuntimeComponentPermissions::read_write())
        .unwrap();
    for entity in [f.first_entity, f.second_entity] {
        f.world().entity_mut(entity).insert(Transform::default());
    }
    let speed = RuntimeComponentPermissions::read_fields([path("speed")])
        .with_write(RuntimeComponentPermissions::write_fields([path("speed")]).write);
    let module = Gameplay {
        targets: vec![f.first, f.second],
        grants: ScriptGrantRequirements {
            components: BTreeMap::from([
                (component::<Tuning>(), speed),
                (
                    component::<Transform>(),
                    RuntimeComponentPermissions::read_write(),
                ),
            ]),
            actions: [action].into(),
        },
        calls: 0,
        fail_init: false,
        probe: None,
    };
    (f, module)
}

fn script_id(name: &str) -> ScriptModuleId {
    ScriptModuleId::new(name).unwrap()
}

fn register(host: &mut GuestScriptHost, module: Gameplay) {
    host.register_module(
        script_id("gameplay"),
        Box::new(module),
        Default::default(),
        0,
    )
    .unwrap();
}

fn reload(
    host: &mut GuestScriptHost,
    world: &World,
    module: Gameplay,
) -> Result<(), ScriptHostError> {
    host.reload_module(
        &script_id("gameplay"),
        Box::new(module),
        Default::default(),
        0,
        world,
    )
}

fn fixed(
    host: &mut GuestScriptHost,
    world: &mut World,
    ctx: &GuestStepContext,
) -> Result<(), ScriptHostError> {
    let report = host.step_fixed(world, ctx)?;
    report
        .faults
        .into_iter()
        .next()
        .map_or(Ok(()), |f| Err(f.error))
}

fn exercise(transport: ScriptTransport) -> Vec<RuntimeOpResult> {
    let (mut f, module) = setup();
    let mut host = GuestScriptHost::new(f.world(), transport).unwrap();
    let ctx = GuestStepContext {
        tick: 1,
        expected_revision: Some(f.revision),
    };
    let mut bad = Gameplay {
        targets: module.targets.clone(),
        grants: module.grants.clone(),
        calls: 0,
        fail_init: true,
        probe: None,
    };
    register(&mut host, module);
    fixed(&mut host, f.world(), &ctx).unwrap();
    bad.grants.components.insert(
        component::<AuthorOnly>(),
        RuntimeComponentPermissions::read_only(),
    );
    assert!(matches!(
        reload(&mut host, f.world(), bad),
        Err(ScriptHostError::UnauthorizedCapability(_))
    ));
    fixed(&mut host, f.world(), &ctx).unwrap();
    let (_, mut bad) = setup();
    bad.fail_init = true;
    assert!(matches!(
        reload(&mut host, f.world(), bad),
        Err(ScriptHostError::Guest(GuestScriptError::Guest(_)))
    ));
    fixed(&mut host, f.world(), &ctx).unwrap();
    for entity in [f.first_entity, f.second_entity] {
        assert_eq!(
            f.world().get::<Transform>(entity).unwrap().translation.x,
            6.0
        );
    }
    assert_eq!(
        f.world().resource::<ActionCalls>().0,
        [u64::MAX - 1, u64::MAX - 2, u64::MAX - 3]
    );
    let req = request(
        f.session,
        None,
        vec![
            RuntimeOp::ReadTransforms {
                targets: vec![f.first, f.second],
            },
            RuntimeOp::ReadField {
                target: f.first,
                component: component::<Tuning>(),
                path: path("speed"),
            },
        ],
    );
    let results = execute_runtime_batch(f.world(), req).results;
    assert_eq!(host.metrics().total_applied_mutations, 6);
    assert_eq!(host.metrics().failed_reloads, 2);
    assert_eq!(results[1], RuntimeOpResult::Value(ComponentValue::U64(4)));
    RuntimeBridgeSession::open(f.world(), Default::default()).unwrap();
    assert!(matches!(
        fixed(&mut host, f.world(), &ctx),
        Err(ScriptHostError::Bridge(
            RuntimeBridgeError::StaleSession { .. }
        ))
    ));
    results
}

#[test]
fn gameplay_reload_and_codec_equivalence() {
    let expected = exercise(ScriptTransport::Value);
    assert_eq!(expected.len(), 2);
    #[cfg(feature = "serde")]
    assert_eq!(
        serde_json::to_vec(&exercise(ScriptTransport::Json)).unwrap(),
        serde_json::to_vec(&expected).unwrap()
    );
    #[cfg(feature = "postcard")]
    {
        use nara_reflect::runtime_wire::encode_postcard;
        assert_eq!(
            encode_postcard(&exercise(ScriptTransport::Postcard)).unwrap(),
            encode_postcard(&expected).unwrap()
        );
    }
}

#[test]
fn read_component_with_full_world_access_returns_only_guest_fields() {
    fn check(transport: ScriptTransport) {
        let mut f = Fixture::new();
        f.app
            .register_runtime_access::<Tuning>(RuntimeComponentPermissions::full())
            .unwrap();
        let (mut f, module) = setup_gameplay(f);
        let req = request(
            f.session,
            None,
            vec![RuntimeOp::ReadComponent {
                target: f.first,
                component: component::<Tuning>(),
            }],
        );
        let response = execute_runtime_batch(f.world(), req);
        let [RuntimeOpResult::Value(ComponentValue::Map(fields))] = response.results.as_slice()
        else {
            panic!("{response:?}");
        };
        assert_eq!(fields["serial"], ComponentValue::U64(7));
        assert!(fields.contains_key("offset"));

        // Gameplay::step asserts exact map equality with the single granted speed field.
        let mut host = GuestScriptHost::new(f.world(), transport).unwrap();
        register(&mut host, module);
        fixed(&mut host, f.world(), &Default::default()).unwrap();
        assert_eq!(f.world().resource::<ActionCalls>().0, [u64::MAX - 1]);
    }

    check(ScriptTransport::Value);
    #[cfg(feature = "serde")]
    check(ScriptTransport::Json);
    #[cfg(feature = "postcard")]
    check(ScriptTransport::Postcard);
}

#[test]
fn rejects_ungranted_actions_and_mutations_before_initialization() {
    let (mut f, _) = setup();
    let mut host = GuestScriptHost::new(f.world(), ScriptTransport::Value).unwrap();
    for change in 0..5 {
        let (_, mut candidate) = setup();
        let grant = candidate
            .grants
            .components
            .get_mut(&component::<Transform>())
            .unwrap();
        match change {
            0 => grant.insert = true,
            1 => grant.remove = true,
            2 => {
                candidate
                    .grants
                    .actions
                    .insert(RuntimeActionId::new("game.missing").unwrap());
            }
            3 => {
                candidate
                    .grants
                    .components
                    .get_mut(&component::<Tuning>())
                    .unwrap()
                    .read = nara_reflect::FieldScope::All
            }
            _ => {
                candidate
                    .grants
                    .components
                    .get_mut(&component::<Tuning>())
                    .unwrap()
                    .read = RuntimeComponentPermissions::read_fields([path("serial")]).read
            }
        }
        candidate.fail_init = true;
        register(&mut host, candidate);
        assert!(matches!(
            fixed(&mut host, f.world(), &Default::default()),
            Err(ScriptHostError::UnauthorizedCapability(_))
        ));
        assert!(
            host.unregister_module(&script_id("gameplay"), f.world())
                .unwrap()
        );
    }
    assert_eq!(host.module_count(), 0);
}

#[test]
fn declared_fields_and_bulk_grants_are_upper_bounds() {
    for bulk in [false, true] {
        let (mut f, mut module) = setup();
        module
            .grants
            .components
            .get_mut(&component::<Transform>())
            .unwrap()
            .write = nara_reflect::FieldScope::None;
        module.probe = Some(if bulk {
            RuntimeOp::WriteTransforms {
                targets: module.targets.clone(),
                values: vec![0.; 20],
            }
        } else {
            RuntimeOp::ReadField {
                target: f.first,
                component: component::<Tuning>(),
                path: path("offset.x"),
            }
        });
        let mut host = GuestScriptHost::new(f.world(), ScriptTransport::Value).unwrap();
        register(&mut host, module);
        assert_eq!(
            fixed(&mut host, f.world(), &Default::default()),
            Err(ScriptHostError::Guest(
                GuestScriptError::UndeclaredOperation(0)
            ))
        );
    }
}

#[test]
fn budgets_are_cumulative_and_reset_only_at_the_next_step() {
    for (key, limits) in [
        (
            "max_batches",
            ScriptStepLimits {
                max_batches: 1,
                ..Default::default()
            },
        ),
        (
            "max_ops_per_step",
            ScriptStepLimits {
                max_ops_per_step: 1,
                ..Default::default()
            },
        ),
        (
            "max_response_bytes",
            ScriptStepLimits {
                max_response_bytes: size_of::<RuntimeBatchResponse>()
                    + size_of::<RuntimeOpResult>()
                    + 2 * size_of::<ComponentValue>(),
                ..Default::default()
            },
        ),
    ] {
        let (mut f, mut module) = setup();
        RuntimeBridgeSession::open(
            f.world(),
            RuntimeBridgeLimits {
                script: limits,
                ..Default::default()
            },
        )
        .unwrap();
        module.probe = Some(invoke(
            &RuntimeActionId::new("game.record").unwrap(),
            count_arg(42),
        ));
        let mut host = GuestScriptHost::new(f.world(), ScriptTransport::Value).unwrap();
        register(&mut host, module);
        for _ in 0..2 {
            assert_eq!(
                fixed(&mut host, f.world(), &Default::default()),
                Err(ScriptHostError::Guest(GuestScriptError::BudgetExceeded(
                    key
                )))
            );
        }
        assert_eq!(f.world().resource::<ActionCalls>().0, [42, 42]);
    }
}

#[cfg(any(feature = "serde", feature = "postcard"))]
#[test]
fn wire_budgets_stop_before_mutation_and_keep_the_host_usable() {
    use nara_scene::bridge::MAX_RUNTIME_BRIDGE_REQUEST_BYTES;
    for transport in [
        #[cfg(feature = "serde")]
        ScriptTransport::Json,
        #[cfg(feature = "postcard")]
        ScriptTransport::Postcard,
    ] {
        let (mut f, mut module) = setup();
        let action = RuntimeActionId::new("game.record").unwrap();
        let mut host = GuestScriptHost::new(f.world(), transport).unwrap();
        module.probe = Some(invoke(
            &action,
            BTreeMap::from([(
                "count".into(),
                ComponentValue::String("x".repeat(MAX_RUNTIME_BRIDGE_REQUEST_BYTES)),
            )]),
        ));
        register(&mut host, module);
        assert!(matches!(
            fixed(&mut host, f.world(), &Default::default()),
            Err(ScriptHostError::Guest(GuestScriptError::Codec(_)))
        ));
        let (_, mut valid) = setup();
        valid.probe = Some(invoke(&action, count_arg(7)));
        reload(&mut host, f.world(), valid).unwrap();
        fixed(&mut host, f.world(), &Default::default()).unwrap();
        assert_eq!(f.world().resource::<ActionCalls>().0, [7; 4]);
        // Exercise both an undersized envelope and a frame with space for the envelope
        // but too little remaining for a guaranteed commit receipt.
        for max_response_bytes in [1, 600] {
            RuntimeBridgeSession::open(
                f.world(),
                RuntimeBridgeLimits {
                    script: ScriptStepLimits {
                        max_response_bytes,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .unwrap();
            let mut host = GuestScriptHost::new(f.world(), transport).unwrap();
            let (_, mut valid) = setup();
            valid.probe = Some(invoke(&action, count_arg(8)));
            register(&mut host, valid);
            assert_eq!(
                fixed(&mut host, f.world(), &Default::default()),
                Err(ScriptHostError::Guest(GuestScriptError::BudgetExceeded(
                    "max_response_bytes"
                )))
            );
            assert_eq!(f.world().resource::<ActionCalls>().0, [7; 4]);
        }
    }
}

#[cfg(panic = "unwind")]
#[test]
fn guest_panics_preserve_runner_queue_and_shutdown_once() {
    use std::cell::Cell;
    use std::rc::Rc;
    struct Fault(bool, Rc<Cell<u32>>);
    impl GuestScriptModule for Fault {
        fn declared_grants(&self) -> ScriptGrantRequirements {
            Default::default()
        }
        fn initialize(&mut self) -> Result<(), GuestScriptError> {
            assert!(!self.0, "candidate");
            Ok(())
        }
        fn step(
            &mut self,
            _: &GuestStepContext,
            _: &mut ScriptBridgeClient<'_>,
        ) -> Result<(), GuestScriptError> {
            Ok(())
        }
        fn on_update(
            &mut self,
            _: Duration,
            _: &mut ScriptBridgeClient<'_>,
        ) -> Result<(), GuestScriptError> {
            panic!("update")
        }
        fn on_shutdown(&mut self) {
            self.1.set(self.1.get() + 1);
            panic!("shutdown")
        }
    }
    let mut f = Fixture::new();
    let id = script_id("fault");
    let calls = Rc::new(Cell::new(0));
    let module = |fail| Box::new(Fault(fail, calls.clone()));
    let mut host = GuestScriptHost::new(f.world(), ScriptTransport::Value).unwrap();
    host.register_module(id.clone(), module(false), Default::default(), 0)
        .unwrap();
    ScriptHostRunner::install(&mut f.app, host).unwrap();
    for fail in [true, false] {
        f.world().non_send_mut::<ScriptHostRunner>().queue_reload(
            id.clone(),
            module(fail),
            Default::default(),
            0,
        );
    }
    f.app.update_with_delta(Duration::ZERO).unwrap();
    let mut runner = f.world().non_send_mut::<ScriptHostRunner>();
    assert_eq!(
        runner
            .drain_reload_results()
            .map(|r| r.is_ok())
            .collect::<Vec<_>>(),
        [false, true]
    );
    assert_eq!(
        runner
            .last_update
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .faults
            .len(),
        1
    );
    assert_eq!(calls.get(), 2);
    drop(f);
    assert_eq!(calls.get(), 3);
}
