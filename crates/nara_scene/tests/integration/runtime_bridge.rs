use std::{collections::BTreeMap, time::Duration};

use nara_app::App;
use nara_asset::AssetPlugin;
use nara_core::{AssetId, EntityUuid, Vec2};
use nara_ecs::{Changed, Component, Entity, Query, ResMut, Resource, Schedule, World};
use nara_reflect::{
    ActionDescriptor, ActionParamSchema, ComponentFieldPath, ComponentRegistryPlugin,
    ComponentTypeId, ComponentValue, ComponentValueKind, RegisterRuntimeAccess,
    RegisterRuntimeAction, RegisterSchema, RuntimeAccessError, RuntimeAccessOperation,
    RuntimeAccessRegistrationError, RuntimeActionError, RuntimeActionId, RuntimeActionQueue,
    RuntimeActionRegistry, RuntimeCapabilities, RuntimeComponentPermissions, Schema,
    drain_runtime_action_queue,
};
use nara_scene::{
    LiveEntityAddress, SceneAsset, SceneInstanceId, SceneManager, SceneMember, ScenePlugin,
    bridge::{
        RUNTIME_BRIDGE_PROTOCOL_VERSION, RuntimeBatchRequest, RuntimeBatchResponse,
        RuntimeBridgeError, RuntimeBridgeLimits, RuntimeBridgeSession, RuntimeOp, RuntimeOpResult,
        execute_runtime_batch,
    },
    switch_scene_asset_sync,
};

#[path = "runtime_bridge/scaling.rs"]
mod scaling;
mod script_host;

const SCENE: &str = "4f99b200-2a5e-4872-8d3d-000000000100";
const OTHER_SCENE: &str = "4f99b200-2a5e-4872-8d3d-000000000200";
const FIRST: &str = "4f99b200-2a5e-4872-8d3d-000000000001";
const SECOND: &str = "4f99b200-2a5e-4872-8d3d-000000000002";

#[derive(Component, Schema)]
#[schema(id = "game.AuthorOnly", version = 1)]
struct AuthorOnly {
    secret: u32,
}

#[derive(Component, Schema)]
#[schema(id = "game.Tuning", version = 2)]
struct Tuning {
    #[schema(range = 0..=10, default = 3)]
    speed: u32,
    #[schema(read_only, default = 12)]
    serial: u32,
    #[schema(default)]
    offset: Vec2,
    #[schema(skip)]
    accumulated: u32,
}

#[derive(Component, Schema)]
#[schema(id = "game.ScriptParameters", version = 1)]
struct ScriptParameters {
    params: BTreeMap<String, ComponentValue>,
}

#[derive(Resource, Default)]
struct ActionCalls(Vec<u64>);

#[derive(Resource, Default)]
struct TuningChanges(Vec<Entity>);

struct Fixture {
    app: App,
    asset: SceneAsset,
    session: u64,
    revision: u64,
    first: LiveEntityAddress,
    second: LiveEntityAddress,
    first_entity: Entity,
    second_entity: Entity,
}

impl Fixture {
    fn new() -> Self {
        let mut app = App::new();
        app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
            .unwrap();
        app.register_schema::<AuthorOnly>().unwrap();
        let first = FIRST.parse::<EntityUuid>().unwrap();
        let second = SECOND.parse::<EntityUuid>().unwrap();
        let asset = empty_columns_scene([first, second]);
        let scene = SCENE.parse().unwrap();
        let world = app.world_mut().unwrap();
        let instance = switch_scene_asset_sync(world, scene, &asset).unwrap();
        let manager = world.resource::<SceneManager>();
        let revision = manager.revision();
        assert_eq!(revision, 1);
        assert_eq!(
            manager.ready_instances().collect::<Vec<_>>(),
            [(instance, scene)]
        );
        let first_entity = manager.entities(instance).unwrap()[&first];
        let second_entity = manager.entities(instance).unwrap()[&second];
        world.entity_mut(first_entity).insert((
            AuthorOnly { secret: 78 },
            Tuning {
                speed: 1,
                serial: 7,
                offset: Vec2::new(2.0, 9.0),
                accumulated: 42,
            },
        ));
        let session = RuntimeBridgeSession::open(world, RuntimeBridgeLimits::default()).unwrap();
        assert_ne!(session, 0);
        assert!(!world.contains_resource::<RuntimeCapabilities>());
        Self {
            app,
            asset,
            session,
            revision,
            first: LiveEntityAddress {
                instance,
                entity: first,
            },
            second: LiveEntityAddress {
                instance,
                entity: second,
            },
            first_entity,
            second_entity,
        }
    }

    fn world(&mut self) -> &mut World {
        self.app.world_mut().unwrap()
    }

    fn grant_tuning(&mut self) -> RuntimeComponentPermissions {
        let permissions = RuntimeComponentPermissions {
            read: RuntimeComponentPermissions::read_fields([path("speed"), path("offset.x")]).read,
            ..RuntimeComponentPermissions::full()
        };
        self.app
            .register_runtime_access::<Tuning>(permissions.clone())
            .unwrap();
        permissions
    }
}

fn empty_columns_scene<Entities>(entities: Entities) -> SceneAsset
where
    Entities: IntoIterator<Item = EntityUuid>,
    Entities::IntoIter: ExactSizeIterator,
{
    let entities = entities.into_iter();
    let mut bytes = b"NSCN\x01\x00\x00\x00".to_vec();
    bytes.extend(u32::try_from(entities.len()).unwrap().to_le_bytes());
    bytes.extend(0_u32.to_le_bytes());
    bytes.extend(&blake3::hash(b"nara.nscn.schema-set.v1\0").as_bytes()[..16]);
    bytes.extend(0_u32.to_le_bytes());
    bytes.extend(0_u32.to_le_bytes());
    for entity in entities {
        bytes.extend(entity.as_uuid().into_bytes());
        bytes.extend((-1_i32).to_le_bytes());
    }
    bytes.extend([0; 8]);
    SceneAsset::from_cooked(bytes).unwrap()
}

fn request(
    session: u64,
    expected_revision: Option<u64>,
    operations: Vec<RuntimeOp>,
) -> RuntimeBatchRequest {
    RuntimeBatchRequest {
        protocol_version: RUNTIME_BRIDGE_PROTOCOL_VERSION,
        session,
        expected_revision,
        operations,
    }
}

fn component<T: Schema>() -> ComponentTypeId {
    ComponentTypeId::try_new(T::COMPONENT_ID).unwrap()
}

fn path(name: &str) -> ComponentFieldPath {
    name.parse().unwrap()
}

fn write(
    target: LiveEntityAddress,
    component: ComponentTypeId,
    field: &str,
    value: u64,
) -> RuntimeOp {
    RuntimeOp::WriteField {
        target,
        component,
        path: path(field),
        value: ComponentValue::U64(value),
    }
}

fn list(
    instance: Option<SceneInstanceId>,
    required_components: Vec<ComponentTypeId>,
    after: Option<LiveEntityAddress>,
    limit: usize,
) -> RuntimeOp {
    RuntimeOp::ListEntities {
        instance,
        required_components,
        after,
        limit,
    }
}

fn action_descriptor(id: &str, params: Vec<ActionParamSchema>) -> ActionDescriptor {
    ActionDescriptor {
        id: RuntimeActionId::new(id).unwrap(),
        doc: "Fixture action".into(),
        params,
        side_effects: true,
    }
}

fn register_record_action(app: &mut App) -> ActionDescriptor {
    app.world_mut().unwrap().init_resource::<ActionCalls>();
    let descriptor = action_descriptor(
        "game.record",
        vec![ActionParamSchema {
            name: "count".into(),
            kind: ComponentValueKind::U64,
            required: true,
            doc: "Value to record".into(),
        }],
    );
    app.register_runtime_action(descriptor.clone(), |world, args| {
        let count = args["count"].as_u64().unwrap();
        world
            .commands()
            .queue(move |world: &mut World| world.resource_mut::<ActionCalls>().0.push(count));
        Ok(ComponentValue::List(vec![
            ComponentValue::Null,
            ComponentValue::U64(count),
        ]))
    })
    .unwrap();
    descriptor
}

fn invoke(action: &RuntimeActionId, args: BTreeMap<String, ComponentValue>) -> RuntimeOp {
    RuntimeOp::InvokeAction {
        action: action.clone(),
        args,
        operation_id: None,
    }
}

#[derive(Resource)]
struct Coins(u64);

fn purchase(fixture: &mut Fixture, payload: String) -> RuntimeBatchRequest {
    fixture.world().insert_resource(Coins(500));
    let action = action_descriptor("game.buy_item", vec![]);
    fixture
        .app
        .register_runtime_action(action.clone(), move |world, _| {
            world.commands().queue(|world: &mut World| {
                world.resource_mut::<Coins>().0 -= 100;
            });
            Ok(ComponentValue::String(payload.clone()))
        })
        .unwrap();
    request(
        fixture.session,
        None,
        vec![RuntimeOp::InvokeAction {
            action: action.id,
            args: BTreeMap::new(),
            operation_id: Some(42),
        }],
    )
}

fn truncated(bytes: usize) -> RuntimeOpResult {
    RuntimeOpResult::ActionReceipt {
        operation_id: Some(42),
        result_bytes: bytes as u64,
        result_truncated: true,
        value: None,
    }
}

#[test]
fn committed_purchase_survives_truncation_replay_and_conflicts() {
    let mut fixture = Fixture::new();
    let bytes = 5 * 1024 * 1024;
    let batch = purchase(&mut fixture, "x".repeat(bytes));
    for _ in 0..2 {
        let response = execute_runtime_batch(fixture.world(), batch.clone());
        assert_eq!(response.error, None);
        assert_eq!(response.results, [truncated(bytes)]);
        assert_eq!(fixture.world().resource::<Coins>().0, 400);
    }
    for (name, args) in [
        ("game.buy_item", count_arg(2)),
        ("game.refund", BTreeMap::new()),
    ] {
        let operation = RuntimeOp::InvokeAction {
            action: RuntimeActionId::new(name).unwrap(),
            args,
            operation_id: Some(42),
        };
        let conflict = request(fixture.session, None, vec![operation]);
        let response = execute_runtime_batch(fixture.world(), conflict);
        assert_eq!(
            response.results,
            [RuntimeOpResult::Error(
                RuntimeBridgeError::OperationConflict { operation_id: 42 }
            )]
        );
    }
    assert_eq!(fixture.world().resource::<Coins>().0, 400);
}

#[test]
fn failed_actions_leave_the_id_available_and_receipts_expire_in_fifo_order() {
    let mut fixture = Fixture::new();
    let record = register_record_action(&mut fixture.app);
    let session = fixture.session;
    let world = fixture.world();
    let invoke = |world: &mut World, operation_id, args| {
        let op = RuntimeOp::InvokeAction {
            action: record.id.clone(),
            args,
            operation_id: Some(operation_id),
        };
        execute_runtime_batch(world, request(session, None, vec![op]))
    };
    let failed = invoke(world, 1, BTreeMap::new());
    assert!(matches!(
        failed.results.as_slice(),
        [RuntimeOpResult::Error(RuntimeBridgeError::Action(_))]
    ));
    for id in 1..=256 {
        let response = invoke(world, id, count_arg(id));
        assert!(matches!(
            response.results.as_slice(),
            [RuntimeOpResult::ActionReceipt {
                result_truncated: false,
                ..
            }]
        ));
    }
    invoke(world, 1, count_arg(1));
    assert_eq!(world.resource::<ActionCalls>().0.len(), 256);
    invoke(world, 257, count_arg(257));
    invoke(world, 1, count_arg(1));
    assert_eq!(&world.resource::<ActionCalls>().0[256..], &[257, 1]);
}

#[test]
fn committed_results_are_session_scoped_and_ignore_spare_capacity() {
    let mut fixture = Fixture::new();
    let record = register_record_action(&mut fixture.app);
    let op = RuntimeOp::InvokeAction {
        action: record.id,
        args: count_arg(7),
        operation_id: Some(1),
    };
    let session = fixture.session;
    let world = fixture.world();
    let batch = request(session, None, vec![op.clone(), op.clone()]);
    let response = execute_runtime_batch(world, batch);
    assert_eq!(response.results[0], response.results[1]);
    assert!(matches!(
        &response.results[0],
        RuntimeOpResult::ActionReceipt {
            result_truncated: false,
            value: Some(ComponentValue::List(_)),
            ..
        }
    ));
    assert_eq!(world.resource::<ActionCalls>().0, [7]);
    let next = RuntimeBridgeSession::open(world, Default::default()).unwrap();
    execute_runtime_batch(world, request(next, None, vec![op]));
    assert_eq!(world.resource::<ActionCalls>().0, [7, 7]);

    let action = action_descriptor("game.slack", vec![]);
    fixture
        .app
        .register_runtime_action(action.clone(), |_, _| {
            let mut result = String::with_capacity(5 * 1024 * 1024);
            result.push_str("ok");
            Ok(ComponentValue::String(result))
        })
        .unwrap();
    let batch = request(next, None, vec![invoke(&action.id, BTreeMap::new())]);
    let response = execute_runtime_batch(fixture.world(), batch);
    assert_eq!(response.results, [RuntimeOpResult::Value("ok".into())]);
}

fn count_arg(count: u64) -> BTreeMap<String, ComponentValue> {
    BTreeMap::from([("count".into(), ComponentValue::U64(count))])
}

fn capture_changes(changed: Query<Entity, Changed<Tuning>>, mut changes: ResMut<TuningChanges>) {
    changes.0 = changed.iter().collect();
}

type ExecuteBatch = fn(&mut World, RuntimeBatchRequest) -> RuntimeBatchResponse;

fn exercise_foreign_host(execute: ExecuteBatch) {
    let mut fixture = Fixture::new();
    let permissions = fixture.grant_tuning();
    let record = register_record_action(&mut fixture.app);
    let earlier = action_descriptor("game.alpha", vec![]);
    fixture
        .app
        .register_runtime_action(earlier.clone(), |_, _| Ok(ComponentValue::Null))
        .unwrap();
    let Fixture {
        session,
        revision,
        first,
        second,
        first_entity,
        second_entity,
        ..
    } = fixture;
    let world = fixture.world();
    world.init_resource::<TuningChanges>();
    let mut schedule = Schedule::default();
    schedule.add_systems(capture_changes);
    schedule.run(world);

    let tune = component::<Tuning>();
    let hidden = component::<AuthorOnly>();
    let read = |target| RuntimeOp::ReadComponent {
        target,
        component: tune.clone(),
    };
    let field = |target, name| RuntimeOp::ReadField {
        target,
        component: tune.clone(),
        path: path(name),
    };
    let insert = |target, value| RuntimeOp::InsertComponent {
        target,
        component: tune.clone(),
        value,
    };
    let remove = |target| RuntimeOp::RemoveComponent {
        target,
        component: tune.clone(),
    };
    let absent = ComponentValue::map(Vec::<(String, ComponentValue)>::new());
    let batch = execute(
        world,
        request(
            session,
            Some(revision),
            vec![
                RuntimeOp::DescribeCapabilities,
                list(None, vec![], None, 1),
                list(Some(first.instance), vec![], Some(first), 1),
                list(None, vec![tune.clone(); 64], None, 2),
                list(None, vec![hidden.clone()], None, 2),
                RuntimeOp::ReadComponent {
                    target: first,
                    component: hidden.clone(),
                },
                write(first, hidden.clone(), "secret", 99),
                RuntimeOp::InsertComponent {
                    target: second,
                    component: hidden.clone(),
                    value: ComponentValue::map([("secret", ComponentValue::U64(99))]),
                },
                RuntimeOp::RemoveComponent {
                    target: first,
                    component: hidden.clone(),
                },
                read(first),
                field(first, "offset.x"),
                field(first, "offset"),
                field(first, "serial"),
                write(first, tune.clone(), "speed", 5),
                invoke(&record.id, BTreeMap::new()),
                invoke(
                    &record.id,
                    BTreeMap::from([("count".into(), ComponentValue::I64(6))]),
                ),
                invoke(
                    &record.id,
                    BTreeMap::from([
                        ("count".into(), ComponentValue::U64(6)),
                        ("extra".into(), ComponentValue::Null),
                    ]),
                ),
                invoke(&record.id, count_arg(u64::MAX)),
            ],
        ),
    );
    assert_eq!(batch.error, None);
    assert_eq!(
        (batch.protocol_version, batch.session, batch.revision),
        (1, session, revision)
    );
    let [
        RuntimeOpResult::Capabilities {
            components,
            actions,
        },
        first_page,
        second_page,
        filtered,
        denied_filter,
        denied_read,
        denied_write,
        denied_insert,
        denied_remove,
        filtered_value,
        nested_value,
        denied_parent,
        denied_field,
        wrote,
        missing_arg,
        wrong_kind,
        extra_arg,
        called,
    ] = batch.results.as_slice()
    else {
        panic!("unexpected results: {:?}", batch.results);
    };
    assert_eq!(components.len(), 1);
    assert_eq!(components[0].component, tune);
    assert_eq!(components[0].schema_version.get(), 2);
    assert_eq!(components[0].permissions, permissions);
    assert_eq!(actions, &[earlier, record.clone()]);
    assert_eq!(
        first_page,
        &RuntimeOpResult::Entities {
            entities: vec![first],
            next_cursor: Some(first),
            has_more: true,
        }
    );
    assert_eq!(
        second_page,
        &RuntimeOpResult::Entities {
            entities: vec![second],
            next_cursor: None,
            has_more: false,
        }
    );
    assert_eq!(
        filtered,
        &RuntimeOpResult::Entities {
            entities: vec![first],
            next_cursor: None,
            has_more: false,
        }
    );
    for (result, operation) in [
        (denied_filter, RuntimeAccessOperation::Read),
        (denied_read, RuntimeAccessOperation::Read),
        (denied_write, RuntimeAccessOperation::Write),
        (denied_insert, RuntimeAccessOperation::Insert),
        (denied_remove, RuntimeAccessOperation::Remove),
    ] {
        assert_eq!(
            result,
            &RuntimeOpResult::Error(
                RuntimeAccessError::Unauthorized {
                    component: hidden.clone(),
                    operation
                }
                .into()
            )
        );
    }
    assert_eq!(world.get::<AuthorOnly>(first_entity).unwrap().secret, 78);
    assert!(world.get::<AuthorOnly>(second_entity).is_none());
    assert_eq!(
        filtered_value,
        &RuntimeOpResult::Value(ComponentValue::map([
            ("speed", ComponentValue::U64(1)),
            ("offset.x", ComponentValue::f64(2.0).unwrap()),
        ]))
    );
    assert_eq!(
        nested_value,
        &RuntimeOpResult::Value(ComponentValue::f64(2.0).unwrap())
    );
    for result in [denied_parent, denied_field] {
        assert_eq!(
            result,
            &RuntimeOpResult::Error(
                RuntimeAccessError::Unauthorized {
                    component: tune.clone(),
                    operation: RuntimeAccessOperation::Read
                }
                .into()
            )
        );
    }
    assert_eq!(wrote, &RuntimeOpResult::Written);
    assert!(matches!(
        missing_arg,
        RuntimeOpResult::Error(RuntimeBridgeError::Action(
            RuntimeActionError::MissingArgument { .. }
        ))
    ));
    assert!(matches!(
        wrong_kind,
        RuntimeOpResult::Error(RuntimeBridgeError::Action(
            RuntimeActionError::ArgumentKind { .. }
        ))
    ));
    assert!(matches!(
        extra_arg,
        RuntimeOpResult::Error(RuntimeBridgeError::Action(
            RuntimeActionError::UnknownArgument { .. }
        ))
    ));
    assert_eq!(
        called,
        &RuntimeOpResult::Value(ComponentValue::List(vec![
            ComponentValue::Null,
            ComponentValue::U64(u64::MAX)
        ]))
    );
    assert_eq!(world.resource::<ActionCalls>().0, [u64::MAX]);
    schedule.run(world);
    assert_eq!(world.resource::<TuningChanges>().0, [first_entity]);
    assert_eq!(world.get::<Tuning>(first_entity).unwrap().accumulated, 42);

    let bad = execute(
        world,
        request(
            session,
            Some(revision),
            vec![
                write(first, tune.clone(), "serial", 9),
                write(first, tune.clone(), "speed", 11),
                write(first, tune.clone(), "speed", 5),
                insert(first, absent.clone()),
                insert(
                    second,
                    ComponentValue::map([("speed", ComponentValue::U64(100))]),
                ),
                read(second),
            ],
        ),
    );
    assert!(matches!(
        bad.results.as_slice(),
        [
            RuntimeOpResult::Error(RuntimeBridgeError::Access(
                RuntimeAccessError::ReadOnlyField { .. }
            )),
            RuntimeOpResult::Error(RuntimeBridgeError::Access(
                RuntimeAccessError::Validation { .. }
            )),
            RuntimeOpResult::Written,
            RuntimeOpResult::Error(RuntimeBridgeError::Access(
                RuntimeAccessError::ComponentAlreadyPresent(_)
            )),
            RuntimeOpResult::Error(RuntimeBridgeError::Access(
                RuntimeAccessError::Validation { .. }
            )),
            RuntimeOpResult::Error(RuntimeBridgeError::Access(
                RuntimeAccessError::MissingComponent(_)
            )),
        ]
    ));
    schedule.run(world);
    assert!(world.resource::<TuningChanges>().0.is_empty());
    let tuning = world.get::<Tuning>(first_entity).unwrap();
    assert_eq!(
        (tuning.speed, tuning.serial, tuning.accumulated),
        (5, 7, 42)
    );

    let edited = execute(
        world,
        request(
            session,
            Some(revision),
            vec![
                insert(second, absent),
                field(second, "speed"),
                remove(second),
                remove(second),
                read(second),
                insert(
                    second,
                    ComponentValue::map([("serial", ComponentValue::U64(20))]),
                ),
                write(second, tune.clone(), "serial", 9),
            ],
        ),
    );
    assert_eq!(
        edited.results,
        [
            RuntimeOpResult::Inserted,
            RuntimeOpResult::Value(ComponentValue::U64(3)),
            RuntimeOpResult::Removed(true),
            RuntimeOpResult::Removed(false),
            RuntimeOpResult::Error(RuntimeAccessError::MissingComponent(tune.clone()).into()),
            RuntimeOpResult::Inserted,
            RuntimeOpResult::Error(
                RuntimeAccessError::ReadOnlyField {
                    component: tune,
                    path: path("serial"),
                }
                .into()
            ),
        ]
    );
    assert_eq!(world.get::<Tuning>(second_entity).unwrap().serial, 20);

    let over_session_limit = execute(
        world,
        request(
            session,
            Some(revision),
            vec![RuntimeOp::DescribeCapabilities; 4_096],
        ),
    );
    assert_eq!(
        over_session_limit.error,
        Some(RuntimeBridgeError::TooManyOperations { maximum: 256 })
    );
    assert!(over_session_limit.results.is_empty());
}

#[test]
fn pure_data_batch_enforces_permissions_and_validates_actions() {
    exercise_foreign_host(execute_runtime_batch);
}

fn exercise_dynamic_map(execute: ExecuteBatch) {
    use ComponentValue as Value;

    let mut fixture = Fixture::new();
    let allowed = [
        "params",
        "params.speed",
        "params.target",
        "params.nested[0].asset",
    ];
    fixture
        .app
        .register_runtime_access::<ScriptParameters>(RuntimeComponentPermissions {
            read: RuntimeComponentPermissions::read_fields(allowed.map(path)).read,
            ..RuntimeComponentPermissions::write_fields(allowed.map(path))
        })
        .unwrap();

    let first = fixture.first;
    let second = fixture.second;
    let first_entity = fixture.first_entity;
    let session = fixture.session;
    let revision = fixture.revision;
    let world = fixture.world();
    let original = Value::f64(1.25).unwrap();
    let speed = Value::f64(2.5).unwrap();
    let asset = "00000000-0000-0000-0000-000000000501".parse().unwrap();
    let updated_asset = "00000000-0000-0000-0000-000000000502".parse().unwrap();
    let nested = |asset| Value::List(vec![Value::map([("asset", Value::AssetReference(asset))])]);
    world.entity_mut(first_entity).insert(ScriptParameters {
        params: BTreeMap::from([
            ("speed".into(), original.clone()),
            ("target".into(), Value::EntityReference(first.entity)),
            ("nested".into(), nested(asset)),
            ("private".into(), Value::Bool(true)),
        ]),
    });

    let script = component::<ScriptParameters>();
    let read = |name| RuntimeOp::ReadField {
        target: first,
        component: script.clone(),
        path: path(name),
    };
    let write = |name, value| RuntimeOp::WriteField {
        target: first,
        component: script.clone(),
        path: path(name),
        value,
    };
    let target = Value::EntityReference(second.entity);
    let replacement = Value::map([
        ("speed", Value::f64(8.0).unwrap()),
        ("target", target.clone()),
        ("nested", nested(updated_asset)),
    ]);
    let response = execute(
        world,
        request(
            session,
            Some(revision),
            vec![
                read("params.speed"),
                write("params.speed", speed.clone()),
                write("params.target", target.clone()),
                write(
                    "params.nested[0].asset",
                    Value::AssetReference(updated_asset),
                ),
                read("params"),
                read("params.private"),
                write("params", replacement.clone()),
                read("params"),
                write("params", Value::Bool(false)),
            ],
        ),
    );
    let (invalid, results) = response.results.split_last().unwrap();
    assert_eq!(
        results,
        [
            RuntimeOpResult::Value(original),
            RuntimeOpResult::Written,
            RuntimeOpResult::Written,
            RuntimeOpResult::Written,
            RuntimeOpResult::Value(Value::map([
                ("speed", speed),
                ("target", target),
                ("nested", nested(updated_asset)),
                ("private", Value::Bool(true)),
            ])),
            RuntimeOpResult::Error(RuntimeBridgeError::Access(
                RuntimeAccessError::Unauthorized {
                    component: script,
                    operation: RuntimeAccessOperation::Read,
                }
            )),
            RuntimeOpResult::Written,
            RuntimeOpResult::Value(replacement.clone()),
        ]
    );
    assert!(matches!(
        invalid,
        RuntimeOpResult::Error(RuntimeBridgeError::Access(
            RuntimeAccessError::Validation { .. }
        ))
    ));
    assert_eq!(
        world
            .get::<ScriptParameters>(first_entity)
            .unwrap()
            .get_field(&path("params"))
            .unwrap(),
        replacement
    );
}

#[test]
fn pure_data_batch_reads_and_writes_dynamic_map_entries() {
    exercise_dynamic_map(execute_runtime_batch);
}

fn exercise_isolated_dynamic_read(execute: ExecuteBatch) {
    let mut fixture = Fixture::new();
    fixture
        .app
        .register_runtime_access::<ScriptParameters>(RuntimeComponentPermissions::read_fields([
            path("params.speed"),
        ]))
        .unwrap();
    let first = fixture.first;
    let owner = fixture.first_entity;
    let session = fixture.session;
    let revision = fixture.revision;
    let world = fixture.world();
    let speed = ComponentValue::f64(1.25).unwrap();
    world.entity_mut(owner).insert(ScriptParameters {
        params: BTreeMap::from([
            ("speed".into(), speed.clone()),
            (
                "private_samples".into(),
                ComponentValue::PackedF32(vec![f32::NAN]),
            ),
        ]),
    });
    let component = component::<ScriptParameters>();
    let response = execute(
        world,
        request(
            session,
            Some(revision),
            vec![
                RuntimeOp::ReadField {
                    target: first,
                    component: component.clone(),
                    path: path("params.speed"),
                },
                RuntimeOp::ReadComponent {
                    target: first,
                    component: component.clone(),
                },
                RuntimeOp::ReadField {
                    target: first,
                    component: component.clone(),
                    path: path("params.private_samples"),
                },
            ],
        ),
    );
    assert_eq!(
        response.results,
        [
            RuntimeOpResult::Value(speed.clone()),
            RuntimeOpResult::Value(ComponentValue::map([("params.speed", speed)])),
            RuntimeOpResult::Error(RuntimeBridgeError::Access(
                RuntimeAccessError::Unauthorized {
                    component,
                    operation: RuntimeAccessOperation::Read,
                }
            )),
        ]
    );
}

#[test]
fn authorized_dynamic_reads_ignore_invalid_private_siblings() {
    exercise_isolated_dynamic_read(execute_runtime_batch);
}

#[cfg(feature = "serde")]
#[test]
fn foreign_host_json_round_trip() {
    use nara_reflect::runtime_wire::{decode_json, encode_json};
    use nara_scene::bridge::execute_runtime_batch_json;

    let execute = |world: &mut World, request| {
        let bytes = encode_json(&request).unwrap();
        let response = execute_runtime_batch_json(world, &bytes).unwrap();
        decode_json(&response).unwrap()
    };
    exercise_foreign_host(execute);
    exercise_dynamic_map(execute);
    exercise_isolated_dynamic_read(execute);
    scaling::exercise_cursor_pages(execute);
    scaling::exercise_transforms(execute);
    scaling::exercise_transform_permissions(execute);
    scaling::exercise_invalid_transform_writes(execute);
    scaling::exercise_non_finite_transform_reads(execute);
    scaling::exercise_transform_type_identity(execute);
    scaling::exercise_quaternion_roundtrip(execute);
}

#[cfg(feature = "postcard")]
#[test]
fn foreign_host_postcard_round_trip() {
    use nara_reflect::runtime_wire::{decode_postcard_prefix, encode_postcard};
    use nara_scene::bridge::{RuntimeBridgeCodecError, execute_runtime_batch_postcard};

    let execute = |world: &mut World, request| {
        let mut bytes = encode_postcard(&request).unwrap();
        bytes.push(0);
        assert!(matches!(
            execute_runtime_batch_postcard(world, &bytes),
            Err(RuntimeBridgeCodecError::Decode(_))
        ));
        bytes.pop();
        let response = execute_runtime_batch_postcard(world, &bytes).unwrap();
        let (response, tail) = decode_postcard_prefix(&response).unwrap();
        assert!(tail.is_empty());
        response
    };
    exercise_foreign_host(execute);
    exercise_dynamic_map(execute);
    exercise_isolated_dynamic_read(execute);
    scaling::exercise_cursor_pages(execute);
    scaling::exercise_transforms(execute);
    scaling::exercise_transform_permissions(execute);
    scaling::exercise_invalid_transform_writes(execute);
    scaling::exercise_non_finite_transform_reads(execute);
    scaling::exercise_non_finite_transform_writes(execute);
    scaling::exercise_transform_type_identity(execute);
    scaling::exercise_quaternion_roundtrip(execute);
}

#[test]
fn schema_only_registration_never_installs_live_access_and_bad_grants_fail() {
    let mut fixture = Fixture::new();
    for invalid in [
        path("accumulated"),
        path("offset.unknown"),
        ComponentFieldPath::empty(),
    ] {
        assert!(matches!(
            fixture.app.register_runtime_access::<Tuning>(
                RuntimeComponentPermissions::read_fields([invalid])
            ),
            Err(RuntimeAccessRegistrationError::Access(
                RuntimeAccessError::UnknownField { .. }
            ))
        ));
    }
    assert!(matches!(
        fixture
            .app
            .register_runtime_access::<Tuning>(RuntimeComponentPermissions::write_fields([path(
                "serial"
            )])),
        Err(RuntimeAccessRegistrationError::Access(
            RuntimeAccessError::ReadOnlyField { .. }
        ))
    ));
    let Fixture {
        session,
        first,
        first_entity,
        ..
    } = fixture;
    let world = fixture.world();
    assert!(!world.contains_resource::<RuntimeCapabilities>());
    let response = execute_runtime_batch(
        world,
        request(
            session,
            None,
            vec![RuntimeOp::ReadComponent {
                target: first,
                component: component::<AuthorOnly>(),
            }],
        ),
    );
    assert!(matches!(
        response.results.as_slice(),
        [RuntimeOpResult::Error(RuntimeBridgeError::Access(
            RuntimeAccessError::Unauthorized { .. }
        ))]
    ));

    world
        .register_runtime_access::<Tuning>(RuntimeComponentPermissions::write_fields([path(
            "offset.x",
        )]))
        .unwrap();
    let capabilities = world.resource::<RuntimeCapabilities>().clone();
    assert!(
        capabilities
            .list_entity_components(world, first_entity)
            .is_empty()
    );
    assert!(matches!(
        capabilities.contains(world, first_entity, &component::<Tuning>()),
        Err(RuntimeAccessError::Unauthorized { .. })
    ));
    assert!(matches!(
        capabilities.write_field(
            world,
            first_entity,
            &component::<Tuning>(),
            &path("offset.y"),
            ComponentValue::f64(1.0).unwrap()
        ),
        Err(RuntimeAccessError::Unauthorized { .. })
    ));
    capabilities
        .write_field(
            world,
            first_entity,
            &component::<Tuning>(),
            &path("offset.x"),
            ComponentValue::f64(4.0).unwrap(),
        )
        .unwrap();
    assert_eq!(
        world.get::<Tuning>(first_entity).unwrap().offset,
        Vec2::new(4.0, 9.0)
    );
}

#[test]
fn bad_envelopes_reject_all_mutations_and_pages_are_bounded() {
    let mut fixture = Fixture::new();
    fixture.grant_tuning();
    let Fixture {
        revision,
        session,
        first,
        first_entity,
        ..
    } = fixture;
    let world = fixture.world();
    let smallest = RuntimeBridgeLimits {
        max_batch_ops: 1,
        max_page_size: 1,
        ..RuntimeBridgeLimits::default()
    };
    let current = RuntimeBridgeSession::open(world, smallest).unwrap();
    let other_session = RuntimeBridgeSession::open(&mut World::new(), smallest).unwrap();
    assert_ne!(other_session, current);
    let mutate = write(first, component::<Tuning>(), "speed", 6);
    let bad_version = RuntimeBatchRequest {
        protocol_version: 99,
        ..request(current, None, vec![mutate.clone()])
    };
    let stale_session = request(session, Some(revision), vec![mutate.clone()]);
    let stale_revision = request(current, Some(revision - 1), vec![mutate.clone()]);
    let too_many = request(current, Some(revision), vec![mutate.clone(), mutate]);
    for (request, expected) in [
        (
            bad_version,
            RuntimeBridgeError::UnsupportedProtocol {
                expected: 1,
                received: 99,
            },
        ),
        (
            stale_session,
            RuntimeBridgeError::StaleSession {
                received: session,
                current,
            },
        ),
        (
            stale_revision,
            RuntimeBridgeError::StaleRevision {
                expected: revision - 1,
                current: revision,
            },
        ),
        (
            too_many,
            RuntimeBridgeError::TooManyOperations { maximum: 1 },
        ),
    ] {
        let response = execute_runtime_batch(world, request);
        assert_eq!(response.error, Some(expected));
        assert!(response.results.is_empty());
        assert_eq!(world.get::<Tuning>(first_entity).unwrap().speed, 1);
    }
    let response = execute_runtime_batch(
        world,
        request(current, None, vec![list(None, vec![], None, 2)]),
    );
    assert_eq!(
        response.results,
        [RuntimeOpResult::Error(RuntimeBridgeError::PageTooLarge {
            maximum: 1
        })]
    );
    let response = execute_runtime_batch(
        world,
        request(
            current,
            None,
            vec![list(None, vec![component::<Tuning>(); 65], None, 1)],
        ),
    );
    assert_eq!(
        response.results,
        [RuntimeOpResult::Error(
            RuntimeBridgeError::TooManyRequiredComponents { maximum: 64 }
        )]
    );
}

#[test]
fn stale_entity_addresses_are_rejected_after_despawn_and_unload() {
    let mut fixture = Fixture::new();
    fixture.grant_tuning();
    let Fixture {
        session,
        revision,
        first,
        second,
        first_entity,
        second_entity,
        ..
    } = fixture;
    let world = fixture.world();
    assert_eq!(
        SceneInstanceId::from_raw(first.instance.raw()),
        first.instance
    );
    assert_eq!(
        world
            .resource::<SceneManager>()
            .address_of(world, first_entity),
        Some(first)
    );
    world
        .entity_mut(second_entity)
        .insert(SceneMember(SceneInstanceId::from_raw(99)));
    assert_eq!(
        world
            .resource::<SceneManager>()
            .resolve_live_entity(world, second),
        None
    );
    assert_eq!(
        world
            .resource::<SceneManager>()
            .address_of(world, second_entity),
        None
    );
    world
        .entity_mut(second_entity)
        .insert(SceneMember(first.instance));
    assert!(world.despawn(first_entity));
    let replacement = world.spawn(SceneMember(first.instance)).id();
    assert_eq!(
        world
            .resource::<SceneManager>()
            .address_of(world, replacement),
        None
    );
    let response = execute_runtime_batch(
        world,
        request(
            session,
            Some(revision),
            vec![
                list(None, vec![], None, 2),
                write(first, component::<Tuning>(), "speed", 5),
            ],
        ),
    );
    assert_eq!(
        response.results,
        [
            RuntimeOpResult::Entities {
                entities: vec![second],
                next_cursor: None,
                has_more: false,
            },
            RuntimeOpResult::Error(RuntimeBridgeError::EntityNotLive(first)),
        ]
    );
    world
        .resource_mut::<SceneManager>()
        .despawn_scene(second.instance);
    fixture.app.update_with_delta(Duration::ZERO).unwrap();
    let world = fixture.world();
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.revision(), revision + 1);
    assert_eq!(manager.ready_instances().next(), None);
    assert_eq!(manager.address_of(world, second_entity), None);
    let response = execute_runtime_batch(
        world,
        request(
            session,
            None,
            vec![
                list(Some(second.instance), vec![], None, 1),
                RuntimeOp::ReadComponent {
                    target: second,
                    component: component::<Tuning>(),
                },
            ],
        ),
    );
    assert_eq!(
        response.results,
        [
            RuntimeOpResult::Error(RuntimeBridgeError::InstanceNotReady(second.instance)),
            RuntimeOpResult::Error(RuntimeBridgeError::EntityNotLive(second)),
        ]
    );
}

#[test]
fn a_scene_switch_rechecks_the_revision_before_the_next_operation() {
    let mut fixture = Fixture::new();
    fixture.grant_tuning();
    let record = register_record_action(&mut fixture.app);
    let switch = action_descriptor("game.switch", vec![]);
    let asset = fixture.asset.clone();
    let next_scene = OTHER_SCENE.parse::<AssetId>().unwrap();
    fixture
        .app
        .register_runtime_action(switch.clone(), move |world, _| {
            let instance = switch_scene_asset_sync(world, next_scene, &asset)
                .map_err(|error| RuntimeActionError::Handler(error.to_string()))?;
            Ok(ComponentValue::U64(instance.raw()))
        })
        .unwrap();
    let Fixture {
        session,
        revision,
        first,
        ..
    } = fixture;
    let world = fixture.world();
    let response = execute_runtime_batch(
        world,
        request(
            session,
            Some(revision),
            vec![
                invoke(&switch.id, BTreeMap::new()),
                invoke(&record.id, count_arg(1)),
            ],
        ),
    );
    assert!(response.error.is_none());
    assert_eq!(response.revision, revision + 2);
    let manager = world.resource::<SceneManager>();
    let next = manager.main_instance().unwrap();
    assert_eq!(
        response.results,
        [
            RuntimeOpResult::Value(ComponentValue::U64(next.raw())),
            RuntimeOpResult::Error(RuntimeBridgeError::StaleRevision {
                expected: revision,
                current: revision + 2
            }),
        ]
    );
    assert!(world.resource::<ActionCalls>().0.is_empty());
    assert_eq!(manager.resolve_live_entity(world, first), None);
    let address = LiveEntityAddress {
        instance: next,
        ..first
    };
    let entity = manager.resolve_live_entity(world, address).unwrap();
    assert_eq!(manager.address_of(world, entity), Some(address));
}

#[test]
fn deferred_action_queue_is_bounded_and_acknowledges_committed_calls() {
    let mut fixture = Fixture::new();
    let record = register_record_action(&mut fixture.app);
    assert!(RuntimeActionId::new("").is_err());
    assert!(RuntimeActionId::new("physics / apply").is_err());
    let world = fixture.world();
    assert!(!world.contains_resource::<RuntimeActionQueue>());
    world.init_resource::<RuntimeActionQueue>();
    let mut queue = world.resource_mut::<RuntimeActionQueue>();
    queue.enqueue(record.id.clone(), BTreeMap::new()).unwrap();
    for count in 1..RuntimeActionQueue::MAX_CALLS as u64 {
        queue.enqueue(record.id.clone(), count_arg(count)).unwrap();
    }
    assert_eq!(
        queue.enqueue(record.id, count_arg(99)),
        Err(RuntimeActionError::QueueFull)
    );
    assert!(world.resource::<ActionCalls>().0.is_empty());
    let results = drain_runtime_action_queue(world);
    assert!(matches!(
        results.first(),
        Some(Err(RuntimeActionError::MissingArgument { .. }))
    ));
    assert_eq!(results.len(), RuntimeActionQueue::MAX_CALLS);
    assert!(results[1..].iter().all(Result::is_ok));
    assert_eq!(
        world.resource::<ActionCalls>().0,
        (1..RuntimeActionQueue::MAX_CALLS as u64).collect::<Vec<_>>()
    );
    assert!(drain_runtime_action_queue(world).is_empty());
}

#[test]
fn an_action_can_register_and_invoke_another_action() {
    let mut fixture = Fixture::new();
    fixture.world().init_resource::<ActionCalls>();
    let outer = action_descriptor("game.outer", vec![]);
    let nested = action_descriptor("game.nested", vec![]);
    let registered = nested.clone();
    fixture
        .app
        .register_runtime_action(outer.clone(), move |world, _| {
            world
                .resource_mut::<RuntimeActionRegistry>()
                .register(registered.clone(), |world, _| {
                    world.resource_mut::<ActionCalls>().0.push(17);
                    Ok(ComponentValue::U64(17))
                })
                .map_err(|error| RuntimeActionError::Handler(error.to_string()))?;
            RuntimeActionRegistry::invoke_action(world, &registered.id, BTreeMap::new())
        })
        .unwrap();

    let session = fixture.session;
    let world = fixture.world();
    let response = execute_runtime_batch(
        world,
        request(session, None, vec![invoke(&outer.id, BTreeMap::new())]),
    );
    assert_eq!(response.error, None);
    assert_eq!(
        response.results,
        [RuntimeOpResult::Value(ComponentValue::U64(17))]
    );
    assert_eq!(world.resource::<ActionCalls>().0, [17]);
    assert_eq!(
        world.resource::<RuntimeActionRegistry>().describe_actions(),
        [nested, outer]
    );
}

#[cfg(any(feature = "serde", feature = "postcard"))]
mod byte_bridge_validation {
    use super::*;
    use nara_scene::bridge::{
        MAX_RUNTIME_BRIDGE_REQUEST_BYTES, MAX_RUNTIME_BRIDGE_RESPONSE_BYTES,
        RuntimeBridgeCodecError,
    };

    type EncodeRequest = fn(&RuntimeBatchRequest) -> Vec<u8>;
    type ExecuteBytes = fn(&mut World, &[u8]) -> Result<Vec<u8>, RuntimeBridgeCodecError>;

    type DecodeResponse = fn(&[u8]) -> RuntimeBatchResponse;
    type Codec = (EncodeRequest, ExecuteBytes, DecodeResponse);

    const CODECS: &[Codec] = &[
        #[cfg(feature = "serde")]
        (
            |request| nara_reflect::runtime_wire::encode_json(request).unwrap(),
            nara_scene::bridge::execute_runtime_batch_json,
            |bytes| serde_json::from_slice(bytes).unwrap(),
        ),
        #[cfg(feature = "postcard")]
        (
            |request| nara_reflect::runtime_wire::encode_postcard(request).unwrap(),
            nara_scene::bridge::execute_runtime_batch_postcard,
            |bytes| {
                let (response, tail) =
                    nara_reflect::runtime_wire::decode_postcard_prefix(bytes).unwrap();
                assert!(tail.is_empty());
                response
            },
        ),
    ];

    #[cfg(feature = "serde")]
    #[test]
    fn json_confirms_commits_even_when_escaping_exceeds_the_wire_budget() {
        use nara_scene::bridge::execute_runtime_batch_json;
        for payload in ["x".repeat(5 * 1024 * 1024), "\0".repeat(1024 * 1024)] {
            let mut fixture = Fixture::new();
            let len = payload.len();
            let batch = purchase(&mut fixture, payload);
            let input = serde_json::to_vec(&batch).unwrap();
            for _ in 0..2 {
                let bytes = execute_runtime_batch_json(fixture.world(), &input).unwrap();
                let response: RuntimeBatchResponse = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(response.error, None);
                assert_eq!(response.results, [truncated(len)]);
            }
            assert_eq!(fixture.world().resource::<Coins>().0, 400);
            let mut json = serde_json::to_value(&batch).unwrap();
            json["operations"][0]["invoke_action"]
                .as_object_mut()
                .unwrap()
                .remove("operation_id");
            let bytes =
                execute_runtime_batch_json(fixture.world(), &serde_json::to_vec(&json).unwrap())
                    .unwrap();
            let response: RuntimeBatchResponse = serde_json::from_slice(&bytes).unwrap();
            assert!(matches!(
                response.results.as_slice(),
                [RuntimeOpResult::ActionReceipt {
                    operation_id: None,
                    result_truncated: true,
                    ..
                }]
            ));
        }
    }

    #[cfg(feature = "postcard")]
    #[test]
    fn postcard_replays_committed_receipts_across_transports() {
        use nara_reflect::runtime_wire::{decode_postcard_prefix, encode_postcard};
        use nara_scene::bridge::execute_runtime_batch_postcard;
        for size in [8, 5 * 1024 * 1024] {
            let mut fixture = Fixture::new();
            let batch = purchase(&mut fixture, "x".repeat(size));
            let input = encode_postcard(&batch).unwrap();
            let bytes = execute_runtime_batch_postcard(fixture.world(), &input).unwrap();
            let (response, tail): (RuntimeBatchResponse, _) =
                decode_postcard_prefix(&bytes).unwrap();
            assert!(tail.is_empty());
            assert_eq!(response.error, None);
            let expected = if size == 8 {
                RuntimeOpResult::ActionReceipt {
                    operation_id: Some(42),
                    result_bytes: 8,
                    result_truncated: false,
                    value: Some("xxxxxxxx".into()),
                }
            } else {
                truncated(size)
            };
            assert_eq!(response.results, [expected]);
            assert_eq!(execute_runtime_batch(fixture.world(), batch), response);
            assert_eq!(fixture.world().resource::<Coins>().0, 400);
        }
    }

    #[test]
    fn oversized_requests_are_rejected_before_decode() {
        let mut fixture = Fixture::new();
        let bytes = vec![0; MAX_RUNTIME_BRIDGE_REQUEST_BYTES + 1];
        for &(_, execute, _) in CODECS {
            assert!(matches!(
                execute(fixture.world(), &bytes),
                Err(RuntimeBridgeCodecError::RequestTooLarge)
            ));
        }
    }

    #[test]
    fn wire_operation_ceiling_rejects_a_small_batch_with_too_many_entries() {
        let mut fixture = Fixture::new();
        let request = request(
            fixture.session,
            None,
            vec![RuntimeOp::DescribeCapabilities; 5_000],
        );
        for &(encode, execute, _) in CODECS {
            let bytes = encode(&request);
            assert!(bytes.len() < MAX_RUNTIME_BRIDGE_REQUEST_BYTES);
            assert!(matches!(
                execute(fixture.world(), &bytes),
                Err(RuntimeBridgeCodecError::Decode(_))
            ));
        }
    }

    #[test]
    fn entity_filter_and_action_argument_counts_are_bounded_on_the_wire() {
        let mut fixture = Fixture::new();
        let record = register_record_action(&mut fixture.app);
        let oversized_filter = list(None, vec![component::<Tuning>(); 65], None, 1);
        let oversized_args = (0..257)
            .map(|index| (format!("arg{index}"), ComponentValue::Null))
            .collect();
        for operation in [oversized_filter, invoke(&record.id, oversized_args)] {
            let request = request(fixture.session, None, vec![operation]);
            for &(encode, execute, _) in CODECS {
                assert!(matches!(
                    execute(fixture.world(), &encode(&request)),
                    Err(RuntimeBridgeCodecError::Decode(_))
                ));
            }
        }
    }

    #[test]
    fn packed_transform_targets_and_values_are_bounded_on_the_wire() {
        use nara_scene::bridge::MAX_BULK_TRANSFORMS;

        let mut fixture = Fixture::new();
        let target = fixture.first;
        let maximum = MAX_BULK_TRANSFORMS as usize;
        for operation in [
            RuntimeOp::ReadTransforms2d {
                targets: vec![target; maximum + 1],
            },
            RuntimeOp::WriteTransforms3d {
                targets: vec![target],
                values: vec![1.0; maximum * 10 + 1],
            },
        ] {
            let request = request(fixture.session, None, vec![operation]);
            for &(encode, execute, _) in CODECS {
                let bytes = encode(&request);
                assert!(bytes.len() < MAX_RUNTIME_BRIDGE_REQUEST_BYTES);
                assert!(matches!(
                    execute(fixture.world(), &bytes),
                    Err(RuntimeBridgeCodecError::Decode(_))
                ));
            }
        }
    }

    #[test]
    fn duplicate_action_argument_keys_are_rejected_before_execution() {
        let mut fixture = Fixture::new();
        let record = register_record_action(&mut fixture.app);
        let mut args = count_arg(1);
        args.insert("extra".into(), ComponentValue::U64(2));
        let request = request(fixture.session, None, vec![invoke(&record.id, args)]);
        for &(encode, execute, _) in CODECS {
            let mut bytes = encode(&request);
            // Both codecs write argument keys as UTF-8, so rewrite the second key in place.
            let offset = bytes
                .windows(5)
                .position(|window| window == b"extra")
                .unwrap();
            bytes[offset..offset + 5].copy_from_slice(b"count");
            assert!(matches!(
                execute(fixture.world(), &bytes),
                Err(RuntimeBridgeCodecError::Decode(_))
            ));
        }
        assert!(fixture.world().resource::<ActionCalls>().0.is_empty());
    }

    #[test]
    fn session_bulk_limits_reject_the_batch_before_earlier_operations_execute() {
        let mut fixture = Fixture::new();
        let target = fixture.first;
        let record = register_record_action(&mut fixture.app);
        let world = fixture.world();
        let session = RuntimeBridgeSession::open(
            world,
            RuntimeBridgeLimits {
                max_bulk_transforms: 1,
                ..RuntimeBridgeLimits::default()
            },
        )
        .unwrap();
        for operation in [
            RuntimeOp::ReadTransforms2d {
                targets: vec![target; 2],
            },
            RuntimeOp::WriteTransforms3d {
                targets: vec![target],
                values: vec![1.0; 11],
            },
        ] {
            let request = request(
                session,
                None,
                vec![invoke(&record.id, count_arg(1)), operation],
            );
            for &(encode, execute, _) in CODECS {
                assert!(matches!(
                    execute(world, &encode(&request)),
                    Err(RuntimeBridgeCodecError::Decode(_))
                ));
            }
        }
        assert!(world.resource::<ActionCalls>().0.is_empty());
    }

    #[test]
    fn cumulative_page_budget_stops_later_operations() {
        const PAGE_SIZE: u32 = 1_024;
        let mut fixture = Fixture::new();
        let record = register_record_action(&mut fixture.app);
        let asset = empty_columns_scene((0..PAGE_SIZE).map(|index| {
            format!("4f99b200-2a5e-4872-8d3d-{index:012x}")
                .parse()
                .unwrap()
        }));
        let world = fixture.world();
        let instance =
            switch_scene_asset_sync(world, OTHER_SCENE.parse().unwrap(), &asset).unwrap();
        let session = RuntimeBridgeSession::open(
            world,
            RuntimeBridgeLimits {
                max_page_size: PAGE_SIZE,
                ..RuntimeBridgeLimits::default()
            },
        )
        .unwrap();
        let page = list(Some(instance), vec![], None, PAGE_SIZE as usize);
        let mut operations = vec![invoke(&record.id, count_arg(1))];
        operations.extend(std::iter::repeat_n(page, 250));
        operations.push(invoke(&record.id, count_arg(2)));
        let batch = request(session, None, operations);
        for &(encode, execute, decode) in CODECS {
            let bytes = execute(world, &encode(&batch)).unwrap();
            assert!(bytes.len() <= MAX_RUNTIME_BRIDGE_RESPONSE_BYTES);
            let response = decode(&bytes);
            assert_eq!(
                response.error,
                Some(RuntimeBridgeError::ResponseBudgetExceeded)
            );
            assert!(matches!(
                response.results.first(),
                Some(RuntimeOpResult::Value(_))
            ));
        }
        let native = execute_runtime_batch(world, batch);
        assert_eq!(
            native.error,
            Some(RuntimeBridgeError::ResponseBudgetExceeded)
        );
        assert_eq!(world.resource::<ActionCalls>().0, vec![1; CODECS.len() + 1]);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn json_live_address_rejects_unknown_fields() {
        use nara_scene::bridge::execute_runtime_batch_json;

        let mut fixture = Fixture::new();
        let read = RuntimeOp::ReadComponent {
            target: fixture.first,
            component: component::<Tuning>(),
        };
        let request = request(fixture.session, None, vec![read]);
        let mut json = serde_json::to_value(&request).unwrap();
        json["operations"][0]["read_component"]["target"]["unexpected"] = true.into();
        let bytes = serde_json::to_vec(&json).unwrap();
        assert!(matches!(
            execute_runtime_batch_json(fixture.world(), &bytes),
            Err(RuntimeBridgeCodecError::Decode(error)) if error.contains("unknown field `unexpected`")
        ));
    }

    #[test]
    fn cumulative_action_results_keep_the_second_commit_receipt() {
        let mut fixture = Fixture::new();
        fixture.world().init_resource::<ActionCalls>();
        let action = action_descriptor("game.large_response", vec![]);
        fixture
            .app
            .register_runtime_action(action.clone(), |world, _| {
                world.resource_mut::<ActionCalls>().0.push(1);
                Ok(ComponentValue::String(
                    "x".repeat(MAX_RUNTIME_BRIDGE_RESPONSE_BYTES / 2),
                ))
            })
            .unwrap();
        let request = request(
            fixture.session,
            None,
            vec![invoke(&action.id, BTreeMap::new()); 2],
        );
        for &(encode, execute, decode) in CODECS {
            let bytes = execute(fixture.world(), &encode(&request)).unwrap();
            assert!(bytes.len() <= MAX_RUNTIME_BRIDGE_RESPONSE_BYTES);
            let response = decode(&bytes);
            assert_eq!(response.error, None);
            assert!(matches!(
                response.results.as_slice(),
                [
                    RuntimeOpResult::Value(ComponentValue::String(_)),
                    RuntimeOpResult::ActionReceipt {
                        operation_id: None,
                        result_truncated: true,
                        value: None,
                        ..
                    }
                ]
            ));
        }
        assert_eq!(
            fixture.world().resource::<ActionCalls>().0.len(),
            CODECS.len() * 2
        );
    }
}
