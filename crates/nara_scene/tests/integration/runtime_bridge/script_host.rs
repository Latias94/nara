use super::*;
use nara_scene::{bridge::script_host::*, spatial::Transform3d};

struct Gameplay {
    targets: Vec<LiveEntityAddress>,
    grants: ScriptGrantRequirements,
    calls: u64,
    fail_init: bool,
    probe: Option<RuntimeOp>,
}
impl GuestScriptModule for Gameplay {
    fn id(&self) -> &str {
        if self.fail_init { "broken" } else { "gameplay" }
    }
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
            RuntimeOp::ReadTransforms3d {
                targets: self.targets.clone(),
            },
        ])?;
        let [
            RuntimeOpResult::Value(ComponentValue::U64(speed)),
            RuntimeOpResult::Value(ComponentValue::Map(fields)),
            RuntimeOpResult::Transforms3d { values },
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
            RuntimeOp::WriteTransforms3d {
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

fn setup() -> (Fixture, Gameplay) {
    let mut f = Fixture::new();
    f.grant_tuning();
    setup_gameplay(f)
}

fn setup_gameplay(mut f: Fixture) -> (Fixture, Gameplay) {
    let action = register_record_action(&mut f.app).id;
    f.app
        .register_runtime_access::<Transform3d>(RuntimeComponentPermissions::read_write())
        .unwrap();
    for entity in [f.first_entity, f.second_entity] {
        f.world().entity_mut(entity).insert(Transform3d::default());
    }
    let speed = RuntimeComponentPermissions::read_fields([path("speed")])
        .with_write(RuntimeComponentPermissions::write_fields([path("speed")]).write);
    let module = Gameplay {
        targets: vec![f.first, f.second],
        grants: ScriptGrantRequirements {
            components: BTreeMap::from([
                (component::<Tuning>(), speed),
                (
                    component::<Transform3d>(),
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
    host.stage_candidate(f.world(), module).unwrap();
    host.step(f.world(), &ctx).unwrap();
    bad.grants.components.insert(
        component::<AuthorOnly>(),
        RuntimeComponentPermissions::read_only(),
    );
    assert!(matches!(
        host.stage_candidate(f.world(), bad),
        Err(ScriptHostError::UnauthorizedCapability(_))
    ));
    host.step(f.world(), &ctx).unwrap();
    let (_, mut bad) = setup();
    bad.fail_init = true;
    assert!(matches!(
        host.stage_candidate(f.world(), bad),
        Err(ScriptHostError::Guest(GuestScriptError::Guest(_)))
    ));
    let diagnostic = host.reload_diagnostic().unwrap();
    assert_eq!(diagnostic.retained.as_deref(), Some("gameplay"));
    assert_eq!(diagnostic.candidate, "broken");
    host.step(f.world(), &ctx).unwrap();
    for entity in [f.first_entity, f.second_entity] {
        assert_eq!(
            f.world().get::<Transform3d>(entity).unwrap().translation.x,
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
            RuntimeOp::ReadTransforms3d {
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
    assert_eq!(results[1], RuntimeOpResult::Value(ComponentValue::U64(4)));
    RuntimeBridgeSession::open(f.world(), Default::default()).unwrap();
    assert!(matches!(
        host.step(f.world(), &ctx),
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
    for transport in [
        ScriptTransport::Value,
        #[cfg(feature = "serde")]
        ScriptTransport::Json,
        #[cfg(feature = "postcard")]
        ScriptTransport::Postcard,
    ] {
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
        host.stage_candidate(f.world(), module).unwrap();
        host.step(f.world(), &Default::default()).unwrap();
        assert_eq!(f.world().resource::<ActionCalls>().0, [u64::MAX - 1]);
    }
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
            .get_mut(&component::<Transform3d>())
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
        assert!(matches!(
            host.stage_candidate(f.world(), candidate),
            Err(ScriptHostError::UnauthorizedCapability(_))
        ));
    }
    assert_eq!(
        host.step(f.world(), &Default::default()),
        Err(ScriptHostError::Inactive)
    );
}

#[test]
fn declared_fields_and_bulk_grants_are_upper_bounds() {
    for bulk in [false, true] {
        let (mut f, mut module) = setup();
        module
            .grants
            .components
            .get_mut(&component::<Transform3d>())
            .unwrap()
            .write = nara_reflect::FieldScope::None;
        module.probe = Some(if bulk {
            RuntimeOp::WriteTransforms3d {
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
        host.stage_candidate(f.world(), module).unwrap();
        assert_eq!(
            host.step(f.world(), &Default::default()),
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
        host.stage_candidate(f.world(), module).unwrap();
        for _ in 0..2 {
            assert_eq!(
                host.step(f.world(), &Default::default()),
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
        host.stage_candidate(f.world(), module).unwrap();
        assert!(matches!(
            host.step(f.world(), &Default::default()),
            Err(ScriptHostError::Guest(GuestScriptError::Codec(_)))
        ));
        let (_, mut valid) = setup();
        valid.probe = Some(invoke(&action, count_arg(7)));
        host.stage_candidate(f.world(), valid).unwrap();
        host.step(f.world(), &Default::default()).unwrap();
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
            host.stage_candidate(f.world(), valid).unwrap();
            assert_eq!(
                host.step(f.world(), &Default::default()),
                Err(ScriptHostError::Guest(GuestScriptError::BudgetExceeded(
                    "max_response_bytes"
                )))
            );
            assert_eq!(f.world().resource::<ActionCalls>().0, [7; 4]);
        }
    }
}
