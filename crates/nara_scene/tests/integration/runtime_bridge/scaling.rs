use nara_asset::{
    NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource, load_asset_sync, set_runtime_asset_source,
    source::{MemoryAssetSource, asset_id_path},
};
use nara_core::{Quat, Vec3};
use nara_scene::{SceneLoadState, bridge::MAX_BULK_TRANSFORMS, spatial::Transform};

use super::*;

fn page(entities: Vec<LiveEntityAddress>, has_more: bool) -> RuntimeOpResult {
    RuntimeOpResult::Entities {
        next_cursor: entities.last().copied().filter(|_| has_more),
        entities,
        has_more,
    }
}

pub(super) fn exercise_cursor_pages(execute: ExecuteBatch) {
    let mut fixture = Fixture::new();
    fixture.grant_tuning();
    let Fixture {
        session,
        revision,
        first,
        second,
        first_entity,
        ..
    } = fixture;
    let scene_id = OTHER_SCENE.parse().unwrap();
    let mut files = MemoryAssetSource::default();
    files
        .insert(&asset_id_path(scene_id), fixture.asset.bytes())
        .unwrap();
    let source = RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [(scene_id, NpakEntryKind::Scene)],
    );
    let world = fixture.world();
    set_runtime_asset_source(world, source).unwrap();
    load_asset_sync::<SceneAsset>(world, scene_id).unwrap();
    let later = world.resource_mut::<SceneManager>().load_scene(scene_id);
    let later_first = LiveEntityAddress {
        instance: later,
        ..first
    };
    let later_second = LiveEntityAddress {
        instance: later,
        ..second
    };
    let first_page = execute(
        world,
        request(
            session,
            Some(revision),
            vec![
                list(None, vec![], None, 1),
                list(Some(later), vec![], None, 1),
            ],
        ),
    );
    assert_eq!(
        first_page.results,
        [
            page(vec![first], true),
            RuntimeOpResult::Error(RuntimeBridgeError::InstanceNotReady(later)),
        ]
    );
    let RuntimeOpResult::Entities { next_cursor, .. } = first_page.results[0] else {
        panic!("expected a cursor page");
    };
    assert!(world.despawn(first_entity));
    fixture.app.update_with_delta(Duration::ZERO).unwrap();

    let world = fixture.world();
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.state(later), Some(&SceneLoadState::Ready));
    let later_second_entity = manager.entities(later).unwrap()[&second.entity];
    world.entity_mut(later_second_entity).insert(Tuning {
        speed: 2,
        serial: 0,
        offset: Vec2::ZERO,
        accumulated: 0,
    });
    let second_page = execute(
        world,
        request(session, None, vec![list(None, vec![], next_cursor, 2)]),
    );
    assert_eq!(second_page.results, [page(vec![second, later_first], true)]);
    let RuntimeOpResult::Entities { next_cursor, .. } = second_page.results[0] else {
        panic!("expected a cursor page");
    };
    let tuning = component::<Tuning>();
    let beyond_all = LiveEntityAddress {
        instance: SceneInstanceId::from_raw(u64::MAX),
        ..first
    };
    let response = execute(
        world,
        request(
            session,
            None,
            vec![
                list(None, vec![], next_cursor, 2),
                list(Some(later), vec![tuning.clone(); 2], Some(first), 1),
                list(Some(first.instance), vec![], Some(later_first), 1),
                list(None, vec![], Some(beyond_all), 1),
                list(None, vec![tuning], None, 0),
            ],
        ),
    );
    assert_eq!(
        response.results,
        [
            page(vec![later_second], false),
            page(vec![later_second], false),
            page(vec![], false),
            page(vec![], false),
            page(vec![], true),
        ]
    );
}

#[test]
fn cursor_pages_are_stable_across_activations_and_despawns() {
    exercise_cursor_pages(execute_runtime_batch);
}

const PLANAR: [f32; 4] = [1.5, -2.0, 3.0, 4.0];
const SPATIAL: [f32; 20] = [
    1.0, -2.0, 3.0, 0.0, 0.0, 2.0, 0.0, 2.0, 3.0, -4.0, 4.0, 5.0, 6.0, 0.0, 0.0, 0.0, 1.0, 0.0,
    1.0, 5.0,
];

fn grant_transforms(fixture: &mut Fixture) {
    let fields = [
        "translation",
        "translation.x",
        "translation.y",
        "rotation",
        "scale",
    ]
    .map(path);
    fixture
        .app
        .register_runtime_access::<Transform>(RuntimeComponentPermissions {
            read: RuntimeComponentPermissions::read_fields(fields.clone()).read,
            write: RuntimeComponentPermissions::write_fields(fields).write,
            ..RuntimeComponentPermissions::default()
        })
        .unwrap();
}

#[derive(Default, Resource)]
struct TransformChanges(Vec<Entity>);

fn capture_transform_changes(
    transforms: Query<Entity, Changed<Transform>>,
    mut changes: ResMut<TransformChanges>,
) {
    changes.0 = transforms.iter().collect();
}

pub(super) fn exercise_transforms(execute: ExecuteBatch) {
    let mut fixture = Fixture::new();
    grant_transforms(&mut fixture);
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
    let initial = Transform::from_xyz(0.0, 0.0, 7.0)
        .with_rotation_z(0.125)
        .with_scale(Vec3::new(2.0, -1.0, 3.0));
    for entity in [first_entity, second_entity] {
        world.entity_mut(entity).insert(initial);
    }
    world.init_resource::<TransformChanges>();
    let mut schedule = Schedule::default();
    schedule.add_systems(capture_transform_changes);
    schedule.run(world);

    let targets = vec![second, first];
    let xy = execute(
        world,
        request(
            session,
            Some(revision),
            vec![
                RuntimeOp::WriteTransformsXy {
                    targets: targets.clone(),
                    values: PLANAR.to_vec(),
                },
                RuntimeOp::ReadTransformsXy {
                    targets: targets.clone(),
                },
            ],
        ),
    );
    assert_eq!(
        xy.results,
        [
            RuntimeOpResult::Written,
            RuntimeOpResult::TransformsXy {
                values: PLANAR.to_vec()
            }
        ]
    );
    assert_eq!(
        world.get::<Transform>(second_entity),
        Some(&initial.with_xy(1.5, -2.0))
    );
    assert_eq!(
        world.get::<Transform>(first_entity),
        Some(&initial.with_xy(3.0, 4.0))
    );

    let batch = request(
        session,
        Some(revision),
        vec![
            RuntimeOp::WriteTransforms {
                targets: targets.clone(),
                values: SPATIAL.to_vec(),
            },
            RuntimeOp::ReadTransforms { targets },
        ],
    );
    let mut normalized = SPATIAL.to_vec();
    normalized[5] = 1.0;
    let response = execute(world, batch.clone());
    assert_eq!(
        response.results,
        [
            RuntimeOpResult::Written,
            RuntimeOpResult::Transforms { values: normalized }
        ]
    );
    assert_eq!(
        world.get::<Transform>(second_entity),
        Some(&Transform {
            translation: Vec3::new(1.0, -2.0, 3.0),
            rotation: Quat::from_xyzw(0.0, 0.0, 1.0, 0.0),
            scale: Vec3::new(2.0, 3.0, -4.0),
        })
    );
    schedule.run(world);
    let changed = &world.resource::<TransformChanges>().0;
    assert_eq!(changed.len(), 2);
    assert!(changed.contains(&first_entity) && changed.contains(&second_entity));
    assert_eq!(execute(world, batch), response);
    schedule.run(world);
    assert!(world.resource::<TransformChanges>().0.is_empty());
}

#[test]
fn packed_transforms_preserve_target_order_depth_and_change_detection() {
    exercise_transforms(execute_runtime_batch);
}

fn denied(component: ComponentTypeId, operation: RuntimeAccessOperation) -> RuntimeOpResult {
    RuntimeOpResult::Error(RuntimeBridgeError::Access(
        RuntimeAccessError::Unauthorized {
            component,
            operation,
        },
    ))
}

pub(super) fn exercise_transform_permissions(execute: ExecuteBatch) {
    use RuntimeAccessOperation::{Read, Write};
    let mut fixture = Fixture::new();
    let Fixture {
        first,
        first_entity,
        session,
        ..
    } = fixture;
    let world = fixture.world();
    let initial = Transform::from_xyz(0.0, 0.0, 7.0)
        .with_rotation_z(0.5)
        .with_scale(Vec3::new(-2.0, 3.0, 4.0));
    world.entity_mut(first_entity).insert(initial);
    let batch = request(
        session,
        None,
        vec![
            RuntimeOp::ReadTransformsXy {
                targets: vec![first],
            },
            RuntimeOp::WriteTransformsXy {
                targets: vec![first],
                values: PLANAR[..2].to_vec(),
            },
            RuntimeOp::ReadTransforms {
                targets: vec![first],
            },
            RuntimeOp::WriteTransforms {
                targets: vec![first],
                values: SPATIAL[..10].to_vec(),
            },
        ],
    );
    for paths in [
        vec![path("translation.x")],
        vec![path("translation.x"), path("translation.y")],
    ] {
        let mut capabilities = RuntimeCapabilities::default();
        capabilities
            .register::<Transform>(RuntimeComponentPermissions {
                read: RuntimeComponentPermissions::read_fields(paths.clone()).read,
                write: RuntimeComponentPermissions::write_fields(paths.clone()).write,
                ..RuntimeComponentPermissions::default()
            })
            .unwrap();
        world.insert_resource(capabilities);
        let response = execute(world, batch.clone());
        let expected = if paths.len() == 1 {
            assert_eq!(world.get::<Transform>(first_entity), Some(&initial));
            [
                denied(component::<Transform>(), Read),
                denied(component::<Transform>(), Write),
            ]
        } else {
            assert_eq!(
                world.get::<Transform>(first_entity),
                Some(&initial.with_xy(1.5, -2.0))
            );
            [
                RuntimeOpResult::TransformsXy {
                    values: vec![0.0, 0.0],
                },
                RuntimeOpResult::Written,
            ]
        };
        assert_eq!(response.results[..2], expected);
        assert_eq!(
            response.results[2..],
            [
                denied(component::<Transform>(), Read),
                denied(component::<Transform>(), Write)
            ]
        );
    }
}

#[test]
fn packed_transforms_require_separate_read_and_write_grants() {
    exercise_transform_permissions(execute_runtime_batch);
}

#[derive(Component, Schema)]
#[schema(id = "nara.Transform", version = 1)]
struct UnrelatedTransform {
    dummy: u32,
}

pub(super) fn exercise_transform_type_identity(execute: ExecuteBatch) {
    let mut fixture = Fixture::new();
    let (session, target, entity) = (fixture.session, fixture.first, fixture.first_entity);
    let world = fixture.world();
    world.entity_mut(entity).insert(Transform::IDENTITY);
    world
        .register_runtime_access::<UnrelatedTransform>(RuntimeComponentPermissions::read_write())
        .unwrap();
    let response = execute(
        world,
        request(
            session,
            None,
            vec![
                RuntimeOp::ReadTransforms {
                    targets: vec![target],
                },
                RuntimeOp::WriteTransforms {
                    targets: vec![target],
                    values: SPATIAL[..10].to_vec(),
                },
            ],
        ),
    );
    assert_eq!(
        response.results,
        [
            denied(component::<Transform>(), RuntimeAccessOperation::Read),
            denied(component::<Transform>(), RuntimeAccessOperation::Write),
        ]
    );
    assert_eq!(world.get::<Transform>(entity), Some(&Transform::IDENTITY));
}

#[test]
fn packed_transforms_reject_a_grant_for_an_unrelated_type() {
    exercise_transform_type_identity(execute_runtime_batch);
}

#[test]
fn packed_transforms_roundtrip_small_quaternions() {
    exercise_quaternion_roundtrip(execute_runtime_batch);
}

pub(super) fn exercise_quaternion_roundtrip(execute: ExecuteBatch) {
    let mut fixture = Fixture::new();
    grant_transforms(&mut fixture);
    let (session, target, entity) = (fixture.session, fixture.first, fixture.first_entity);
    let world = fixture.world();
    world.entity_mut(entity).insert(Transform {
        rotation: Quat::from_xyzw(1e-8, 0.0, 0.0, 0.0),
        ..Transform::IDENTITY
    });
    let result = execute(
        world,
        request(
            session,
            None,
            vec![RuntimeOp::ReadTransforms {
                targets: vec![target],
            }],
        ),
    );
    let [RuntimeOpResult::Transforms { values }] = result.results.as_slice() else {
        panic!("unexpected transform result: {result:?}");
    };
    let expected = world.get::<Transform>(entity).unwrap().orientation();
    assert_eq!(expected.to_array(), [1.0, 0.0, 0.0, 0.0]);
    assert_eq!(&values[3..7], &expected.to_array());
    let mut small = values.clone();
    small[3] = 1e-8;
    for values in [values.clone(), small] {
        world.entity_mut(entity).insert(Transform::IDENTITY);
        let result = execute(
            world,
            request(
                session,
                None,
                vec![RuntimeOp::WriteTransforms {
                    targets: vec![target],
                    values,
                }],
            ),
        );
        assert_eq!(result.results, [RuntimeOpResult::Written]);
        assert_eq!(world.get::<Transform>(entity).unwrap().rotation, expected);
    }
}

fn assert_validation(result: &RuntimeOpResult, reason: &str) {
    assert!(
        matches!(result, RuntimeOpResult::Error(RuntimeBridgeError::Access(RuntimeAccessError::Validation { message, .. })) if message.contains(reason)),
        "{result:?}"
    );
}

pub(super) fn exercise_invalid_transform_writes(execute: ExecuteBatch) {
    let mut fixture = Fixture::new();
    grant_transforms(&mut fixture);
    let Fixture {
        session,
        first,
        second,
        first_entity,
        second_entity,
        ..
    } = fixture;
    let world = fixture.world();
    world.entity_mut(first_entity).insert(Transform::IDENTITY);
    let stale = LiveEntityAddress {
        instance: SceneInstanceId::from_raw(0),
        ..second
    };
    let response = execute(
        world,
        request(
            session,
            None,
            vec![
                RuntimeOp::WriteTransformsXy {
                    targets: vec![first, first],
                    values: PLANAR[..3].to_vec(),
                },
                RuntimeOp::WriteTransformsXy {
                    targets: vec![first, stale],
                    values: PLANAR.to_vec(),
                },
                RuntimeOp::WriteTransforms {
                    targets: vec![first, second],
                    values: SPATIAL.to_vec(),
                },
            ],
        ),
    );
    assert_validation(&response.results[0], "expected 4");
    assert_eq!(
        response.results[1],
        RuntimeOpResult::Error(RuntimeBridgeError::EntityNotLive(stale))
    );
    assert_eq!(
        response.results[2],
        RuntimeOpResult::Error(RuntimeBridgeError::Access(
            RuntimeAccessError::MissingComponent(component::<Transform>())
        ))
    );
    world.entity_mut(second_entity).insert(Transform::IDENTITY);
    let mut values = SPATIAL.to_vec();
    values[13..17].fill(0.0);
    let response = execute(
        world,
        request(
            session,
            None,
            vec![RuntimeOp::WriteTransforms {
                targets: vec![first, second],
                values,
            }],
        ),
    );
    assert_validation(&response.results[0], "nonzero length");
    for entity in [first_entity, second_entity] {
        assert_eq!(world.get::<Transform>(entity), Some(&Transform::IDENTITY));
    }
    assert_eq!(
        world.get::<Transform>(first_entity),
        Some(&Transform::IDENTITY)
    );
}

#[test]
fn invalid_transform_operations_do_not_mutate_any_target() {
    exercise_invalid_transform_writes(execute_runtime_batch);
}

pub(super) fn exercise_non_finite_transform_reads(execute: ExecuteBatch) {
    let mut fixture = Fixture::new();
    grant_transforms(&mut fixture);
    let Fixture {
        session,
        first,
        first_entity,
        ..
    } = fixture;
    let world = fixture.world();
    world.entity_mut(first_entity).insert(Transform {
        rotation: Quat::from_array([0.0, 0.0, f32::INFINITY, 0.0]),
        ..Transform::IDENTITY
    });
    let response = execute(
        world,
        request(
            session,
            None,
            vec![
                RuntimeOp::ReadTransformsXy {
                    targets: vec![first],
                },
                RuntimeOp::ReadTransforms {
                    targets: vec![first],
                },
            ],
        ),
    );
    assert_eq!(
        response.results[0],
        RuntimeOpResult::TransformsXy {
            values: vec![0.0, 0.0]
        }
    );
    assert_validation(&response.results[1], "finite");
    world
        .get_mut::<Transform>(first_entity)
        .unwrap()
        .translation
        .x = f32::NAN;
    let response = execute(
        world,
        request(
            session,
            None,
            vec![RuntimeOp::ReadTransformsXy {
                targets: vec![first],
            }],
        ),
    );
    assert_validation(&response.results[0], "finite");
}

pub(super) fn exercise_non_finite_transform_writes(execute: ExecuteBatch) {
    let mut fixture = Fixture::new();
    grant_transforms(&mut fixture);
    let Fixture {
        session,
        first,
        second,
        first_entity,
        second_entity,
        ..
    } = fixture;
    let world = fixture.world();
    for entity in [first_entity, second_entity] {
        world.entity_mut(entity).insert(Transform::IDENTITY);
    }
    let mut planar = PLANAR.to_vec();
    planar[3] = f32::NAN;
    let mut spatial = SPATIAL.to_vec();
    spatial[13] = f32::NEG_INFINITY;
    let response = execute(
        world,
        request(
            session,
            None,
            vec![
                RuntimeOp::WriteTransformsXy {
                    targets: vec![first, second],
                    values: planar,
                },
                RuntimeOp::WriteTransforms {
                    targets: vec![first, second],
                    values: spatial,
                },
            ],
        ),
    );
    for result in &response.results {
        assert_validation(result, "finite");
    }
    for entity in [first_entity, second_entity] {
        assert_eq!(world.get::<Transform>(entity), Some(&Transform::IDENTITY));
        assert_eq!(world.get::<Transform>(entity), Some(&Transform::IDENTITY));
    }
}

#[test]
fn packed_transforms_require_finite_values() {
    exercise_non_finite_transform_reads(execute_runtime_batch);
    exercise_non_finite_transform_writes(execute_runtime_batch);
}

pub(super) fn exercise_bulk_limit(execute: ExecuteBatch) {
    let mut fixture = Fixture::new();
    grant_transforms(&mut fixture);
    let target = fixture.first;
    let entity = fixture.first_entity;
    let world = fixture.world();
    world.entity_mut(entity).insert(Transform::IDENTITY);
    let session = RuntimeBridgeSession::open(
        world,
        RuntimeBridgeLimits {
            max_page_size: 0,
            max_bulk_transforms: 1,
            ..RuntimeBridgeLimits::default()
        },
    )
    .unwrap();
    let response = execute(
        world,
        request(
            session,
            None,
            vec![
                RuntimeOp::ReadTransformsXy {
                    targets: vec![target],
                },
                RuntimeOp::ReadTransformsXy {
                    targets: vec![target; 2],
                },
                RuntimeOp::WriteTransformsXy {
                    targets: vec![target; 2],
                    values: PLANAR.to_vec(),
                },
            ],
        ),
    );
    let too_many =
        RuntimeOpResult::Error(RuntimeBridgeError::TooManyTransformTargets { maximum: 1 });
    assert_eq!(
        response.results,
        [
            RuntimeOpResult::TransformsXy {
                values: vec![0.0, 0.0]
            },
            too_many.clone(),
            too_many
        ]
    );
    assert_eq!(world.get::<Transform>(entity), Some(&Transform::IDENTITY));
}

#[test]
fn packed_transform_limits_apply_per_session_and_have_a_hard_ceiling() {
    exercise_bulk_limit(execute_runtime_batch);
    let mut fixture = Fixture::new();
    let target = fixture.first;
    let world = fixture.world();
    let session = RuntimeBridgeSession::open(
        world,
        RuntimeBridgeLimits {
            max_bulk_transforms: u32::MAX,
            ..RuntimeBridgeLimits::default()
        },
    )
    .unwrap();
    let response = execute_runtime_batch(
        world,
        request(
            session,
            None,
            vec![RuntimeOp::ReadTransformsXy {
                targets: vec![target; MAX_BULK_TRANSFORMS as usize + 1],
            }],
        ),
    );
    assert_eq!(
        response.results,
        [RuntimeOpResult::Error(
            RuntimeBridgeError::TooManyTransformTargets {
                maximum: MAX_BULK_TRANSFORMS
            }
        )]
    );
}

#[cfg(feature = "serde")]
#[test]
fn json_pages_and_transforms_use_the_canonical_request_and_response_fields() {
    use nara_scene::bridge::{RuntimeBridgeCodecError, execute_runtime_batch_json};
    use serde_json::{Value, json};

    let mut fixture = Fixture::new();
    grant_transforms(&mut fixture);
    let Fixture {
        session,
        first,
        first_entity,
        ..
    } = fixture;
    let world = fixture.world();
    world.entity_mut(first_entity).insert(Transform::IDENTITY);
    let mut request = json!({
        "protocol_version": RUNTIME_BRIDGE_PROTOCOL_VERSION,
        "session": session,
        "operations": [
            {"list_entities": { "required_components": [], "limit": 1 }},
            {"write_transforms_xy": { "targets": [first], "values": PLANAR[..2] }},
            {"read_transforms_xy": { "targets": [first] }}
        ]
    });
    let run = |world: &mut World, request: &Value| {
        execute_runtime_batch_json(world, &serde_json::to_vec(request).unwrap())
    };
    let output: Value = serde_json::from_slice(&run(world, &request).unwrap()).unwrap();
    assert_eq!(
        output["results"][0]["entities"],
        json!({"entities": [first], "next_cursor": first, "has_more": true})
    );
    assert_eq!(output["results"][1], "written");
    assert_eq!(
        output["results"][2]["transforms_xy"]["values"],
        json!(PLANAR[..2])
    );

    request["operations"][0]["list_entities"]["offset"] = json!(1);
    assert!(matches!(
        run(world, &request),
        Err(RuntimeBridgeCodecError::Decode(_))
    ));
    request["operations"][0]["list_entities"]
        .as_object_mut()
        .unwrap()
        .remove("offset");
    request["operations"][1]["write_transforms_xy"]["values"][0] = Value::Null;
    assert!(matches!(
        run(world, &request),
        Err(RuntimeBridgeCodecError::Decode(_))
    ));
    assert_eq!(
        world.get::<Transform>(first_entity).unwrap().translation,
        Vec3::new(1.5, -2.0, 0.0)
    );
}

#[cfg(feature = "postcard")]
#[test]
fn postcard_uses_one_contiguous_little_endian_transform_array() {
    use nara_reflect::runtime_wire::encode_postcard;

    let fixture = Fixture::new();
    let target = fixture.first;
    assert_eq!(target.instance.raw(), 1);
    let mut expected = vec![11, 1, 1, 36];
    expected.extend(FIRST.as_bytes());
    expected.push(10);
    expected.extend(SPATIAL[..10].iter().flat_map(|value| value.to_le_bytes()));
    let operation = RuntimeOp::WriteTransforms {
        targets: vec![target],
        values: SPATIAL[..10].to_vec(),
    };
    assert_eq!(encode_postcard(&operation).unwrap(), expected);
}

#[cfg(feature = "postcard")]
#[test]
fn postcard_bridge_rejects_oversized_component_value_trees_during_decode() {
    use nara_reflect::{ComponentValue, runtime_wire::encode_postcard};
    use nara_scene::bridge::{RuntimeBridgeCodecError, execute_runtime_batch_postcard};

    let mut fixture = Fixture::new();
    let Fixture { session, first, .. } = fixture;
    // 20,000 Null elements fit in ~20 KiB of Postcard (< 1 MiB request cap) but exceed
    // ComponentValueDecodeBudget's 16,384-node shape limit during wire decoding.
    let oversized = ComponentValue::List(vec![ComponentValue::Null; 20_000]);
    let batch = request(
        session,
        None,
        vec![RuntimeOp::WriteField {
            target: first,
            component: ComponentTypeId::new("test.Sample"),
            path: path("items"),
            value: oversized,
        }],
    );
    let encoded = encode_postcard(&batch).unwrap();
    assert!(encoded.len() < nara_scene::bridge::MAX_RUNTIME_BRIDGE_REQUEST_BYTES);
    assert!(matches!(
        execute_runtime_batch_postcard(fixture.world(), &encoded),
        Err(RuntimeBridgeCodecError::Decode(_))
    ));
}

#[test]
fn in_process_runtime_batch_enforces_response_budget_on_heap_values() {
    use nara_reflect::{ActionDescriptor, ComponentValue, RegisterRuntimeAction, RuntimeActionId};
    use nara_scene::bridge::MAX_RUNTIME_BRIDGE_RESPONSE_BYTES;

    let mut fixture = Fixture::new();
    let action_id = RuntimeActionId::new("test.huge_payload").unwrap();
    let descriptor = ActionDescriptor {
        id: action_id.clone(),
        doc: "Returns a payload exceeding the bridge response budget.".into(),
        params: Vec::new(),
        side_effects: false,
    };
    fixture
        .app
        .register_runtime_action(descriptor, |_world, _args| {
            Ok(ComponentValue::Bytes(vec![
                0u8;
                MAX_RUNTIME_BRIDGE_RESPONSE_BYTES
                    + 1
            ]))
        })
        .unwrap();
    let session = fixture.session;
    let response = execute_runtime_batch(
        fixture.world(),
        request(
            session,
            None,
            vec![RuntimeOp::InvokeAction {
                action: action_id,
                args: Default::default(),
                operation_id: None,
            }],
        ),
    );
    assert_eq!(response.error, None);
    assert_eq!(
        response.results,
        [RuntimeOpResult::ActionReceipt {
            operation_id: None,
            result_bytes: (MAX_RUNTIME_BRIDGE_RESPONSE_BYTES + 1) as u64,
            result_truncated: true,
            value: None,
        }]
    );
}
