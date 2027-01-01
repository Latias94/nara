use nara_app::App;
use nara_asset::AssetPlugin;
use nara_reflect::{
    ComponentRegistryPlugin, RegisterRuntimeAccess, RuntimeActionId, RuntimeComponentPermissions,
    Schema,
    runtime_wire::{decode_json, encode_json},
};

use crate::{SceneAsset, ScenePlugin, spatial::Transform, switch_scene_asset_sync};

use super::*;

struct Fixture {
    app: App,
    target: LiveEntityAddress,
    stamp: LiveSampleStamp,
}

fn single_entity_scene(entity: nara_core::EntityUuid) -> SceneAsset {
    let mut bytes = b"NSCN\x01\x00\x00\x00".to_vec();
    bytes.extend(1_u32.to_le_bytes());
    bytes.extend(0_u32.to_le_bytes());
    bytes.extend(&blake3::hash(b"nara.nscn.schema-set.v1\0").as_bytes()[..16]);
    bytes.extend(0_u32.to_le_bytes());
    bytes.extend(0_u32.to_le_bytes());
    bytes.extend(entity.as_uuid().into_bytes());
    bytes.extend((-1_i32).to_le_bytes());
    bytes.extend([0; 8]);
    SceneAsset::from_cooked(bytes).unwrap()
}

impl Fixture {
    fn new(receipt_limits: LiveReceiptLimits) -> Self {
        let mut app = App::new();
        app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
            .unwrap();
        let entity: nara_core::EntityUuid = "b77b1875-a263-4fd1-b493-c73b4c69104a".parse().unwrap();
        let asset = "9f3ee4cf-9ec6-4b17-b32d-daa4b8d42a5b".parse().unwrap();
        let cooked = single_entity_scene(entity);
        let world = app.world_mut().unwrap();
        let instance = switch_scene_asset_sync(world, asset, &cooked).unwrap();
        let target = LiveEntityAddress { instance, entity };
        let live = resolve(world, target).unwrap();
        world.entity_mut(live).insert(Transform::from_xy(1.0, 20.0));
        RuntimeBridgeSession::open_live(world, 72, RuntimeBridgeLimits::default(), receipt_limits)
            .unwrap();
        app.register_runtime_access::<Transform>(RuntimeComponentPermissions::read_write())
            .unwrap();
        let action = ActionDescriptor {
            id: RuntimeActionId::new("game.reset").unwrap(),
            doc: String::new(),
            params: Vec::new(),
            side_effects: false,
        };
        app.world_mut()
            .unwrap()
            .get_resource_or_insert_with(RuntimeActionRegistry::default)
            .register(action, |_, _| Ok(ComponentValue::Null))
            .unwrap();
        Self {
            app,
            target,
            stamp: LiveSampleStamp {
                session_epoch: 72,
                control_gen: 3,
                fixed_tick: 7,
                sample_phase: SamplePhase::Paused,
            },
        }
    }

    fn send(&mut self, request: LiveBridgeRequest) -> LiveBridgeResponse {
        execute_live_bridge(self.app.world_mut().unwrap(), self.stamp, request)
    }

    fn write(&self, value: f64, expected: Option<f64>) -> FencedWrite {
        FencedWrite {
            operation: RuntimeOp::WriteField {
                target: self.target,
                component: ComponentTypeId::new(Transform::COMPONENT_ID),
                path: "translation.x".parse().unwrap(),
                value: ComponentValue::f64(value).unwrap(),
            },
            expected_value: expected.map(|value| ComponentValue::f64(value).unwrap()),
            expected_field_version: None,
        }
    }

    fn field(&mut self, path: &str) -> (ComponentValue, u64) {
        let response = self.send(LiveBridgeRequest::ReadField {
            session_epoch: self.stamp.session_epoch,
            target: self.target,
            component: ComponentTypeId::new(Transform::COMPONENT_ID),
            path: path.parse().unwrap(),
        });
        let LiveBridgeResponse::Field {
            value,
            field_version,
            ..
        } = response
        else {
            panic!("expected field, got {response:?}");
        };
        (value, field_version)
    }

    fn write_y(&self, value: f64) -> FencedWrite {
        let mut write = self.write(value, Some(20.0));
        let RuntimeOp::WriteField { path, .. } = &mut write.operation else {
            unreachable!()
        };
        *path = "translation.y".parse().unwrap();
        write
    }

    fn batch(&self, id: u64, fence: LiveFence, operations: Vec<FencedWrite>) -> ReliableWriteBatch {
        let payload = ReliableWritePayload {
            fence,
            expected_revision: None,
            operations,
            atomicity: LiveWriteAtomicity::Batch,
        };
        ReliableWriteBatch {
            key: OperationKey {
                session_epoch: self.stamp.session_epoch,
                caller_id: 9,
                op_id: id,
                request_digest: payload.digest().unwrap(),
            },
            payload,
        }
    }

    fn atomic(&self, id: u64, operations: Vec<FencedWrite>) -> ReliableWriteBatch {
        let mut batch = self.batch(id, self.stamp.into(), operations);
        batch.payload.atomicity = LiveWriteAtomicity::AllOrNothing;
        batch.key.request_digest = batch.payload.digest().unwrap();
        batch
    }

    fn receipt(&mut self, batch: ReliableWriteBatch) -> ReliableWriteReceipt {
        match self.send(LiveBridgeRequest::ReliableWrite(batch)) {
            LiveBridgeResponse::Receipt(receipt) => receipt,
            reply => panic!("expected receipt, got {reply:?}"),
        }
    }

    fn position(&mut self) -> f32 {
        let world = self.app.world_mut().unwrap();
        world
            .get::<Transform>(resolve(world, self.target).unwrap())
            .unwrap()
            .translation
            .x
    }
}

#[test]
fn translation_origin_follows_live_ancestry_and_preserves_runtime_guards() {
    use crate::spatial::{ChildOf, OriginExempt, WorldOriginOffset3d};
    let mut fixture = Fixture::new(Default::default());
    let target = fixture.target;
    let stamp = fixture.stamp;
    let read = |world: &mut World, path: &str| {
        let request = LiveBridgeRequest::ReadField {
            session_epoch: stamp.session_epoch,
            target,
            component: ComponentTypeId::new(Transform::COMPONENT_ID),
            path: path.parse().unwrap(),
        };
        let bytes =
            execute_live_bridge_json(world, stamp, &encode_json(&request).unwrap()).unwrap();
        let LiveBridgeResponse::Field {
            stamp: observed,
            value,
            field_version,
            translation_origin,
            spatial_parent,
        } = decode_json(&bytes).unwrap()
        else {
            panic!("expected field")
        };
        assert_eq!(observed, stamp);
        (value, field_version, translation_origin, spatial_parent)
    };
    let world = fixture.app.world_mut().unwrap();
    let entity = resolve(world, target).unwrap();
    assert_eq!(read(world, "translation.x").2, None);
    let offset = [2048., 256., -128.];
    world.insert_resource(WorldOriginOffset3d {
        accumulated_offset: offset,
        ..Default::default()
    });
    let relay = world.spawn_empty().id();
    world.entity_mut(entity).insert(ChildOf(relay));
    for path in [
        "translation",
        "translation.x",
        "translation.y",
        "translation.z",
    ] {
        assert_eq!(read(world, path).2, Some(offset));
    }
    assert_eq!(read(world, "scale.x").2, None);
    world.entity_mut(relay).insert(OriginExempt);
    assert_eq!(read(world, "translation").2, None);
    world
        .entity_mut(relay)
        .remove::<OriginExempt>()
        .insert(Transform::IDENTITY);
    assert_eq!(read(world, "translation.x").2, None);
    assert_eq!(
        read(world, "translation").3,
        Some(SpatialParent::Unresolved)
    );
    world.entity_mut(relay).remove::<Transform>();
    let (value, version, origin, parent) = read(world, "translation.x");
    assert_eq!(parent, Some(SpatialParent::Root));
    assert_eq!(origin, Some(offset));
    assert_eq!(value.as_f64(), Some(1.));
    let mut write = fixture.write(2., value.as_f64());
    write.expected_field_version = Some(version);
    let batch = fixture.batch(1, stamp.into(), vec![write]);
    assert_eq!(fixture.receipt(batch).committed_prefix, 1);
    assert_eq!(
        read(fixture.app.world_mut().unwrap(), "translation.x"),
        (
            ComponentValue::f64(2.).unwrap(),
            version + 1,
            Some(offset),
            Some(SpatialParent::Root)
        )
    );
}

#[cfg(feature = "postcard")]
#[test]
fn translation_v1_appends_parent_after_origin_and_field_version() {
    use nara_reflect::runtime_wire::{decode_postcard_prefix, encode_postcard};
    let mut fixture = Fixture::new(Default::default());
    let request = LiveBridgeRequest::ReadField {
        session_epoch: fixture.stamp.session_epoch,
        target: fixture.target,
        component: ComponentTypeId::new(Transform::COMPONENT_ID),
        path: "translation.x".parse().unwrap(),
    };
    let world = fixture.app.world_mut().unwrap();
    let stamp = fixture.stamp;
    let value = ComponentValue::f64(1.).unwrap();
    let without_origin = encode_postcard(&(1u8, stamp, &value, 0u64)).unwrap();
    assert!(decode_postcard_prefix::<LiveBridgeResponse>(&without_origin).is_err());
    for translation_origin in [None, Some([2048., 32., -1.])] {
        if let Some(offset) = translation_origin {
            world.insert_resource(crate::WorldOriginOffset3d {
                accumulated_offset: offset,
                ..Default::default()
            });
        }
        let response =
            execute_live_bridge_postcard(world, stamp, &encode_postcard(&request).unwrap())
                .unwrap();
        let mut expected = without_origin.clone();
        expected.extend(encode_postcard(&translation_origin).unwrap());
        assert!(decode_postcard_prefix::<LiveBridgeResponse>(&expected).is_err());
        let spatial_parent = Some(SpatialParent::Root);
        expected.extend(encode_postcard(&spatial_parent).unwrap());
        assert_eq!(response, expected);
        let field = LiveBridgeResponse::Field {
            stamp,
            value: value.clone(),
            field_version: 0,
            translation_origin,
            spatial_parent,
        };
        assert_eq!(
            decode_postcard_prefix::<LiveBridgeResponse>(&response).unwrap(),
            (field.clone(), &[][..])
        );
        let mut json = serde_json::to_value(&field).unwrap();
        assert!(
            json["field"]
                .as_object_mut()
                .unwrap()
                .remove("translation_origin")
                .is_some()
        );
        assert!(matches!(
            serde_json::from_value::<LiveBridgeResponse>(json).unwrap(),
            LiveBridgeResponse::Field {
                translation_origin: None,
                ..
            }
        ));
    }
}

#[test]
fn discovers_grants_actions_caps_and_the_current_stamp_on_json() {
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    fixture
        .app
        .register_runtime_access::<crate::spatial::RenderOrder2d>(
            RuntimeComponentPermissions::default(),
        )
        .unwrap();
    let bytes = encode_json(&LiveBridgeRequest::DescribeCapabilities).unwrap();
    let reply =
        execute_live_bridge_json(fixture.app.world_mut().unwrap(), fixture.stamp, &bytes).unwrap();
    let LiveBridgeResponse::Capabilities(capabilities) = decode_json(&reply).unwrap() else {
        panic!("expected capabilities");
    };
    assert_eq!(LIVE_BRIDGE_PROTOCOL_VERSION, 1);
    assert_eq!(capabilities.protocol_version, LIVE_BRIDGE_PROTOCOL_VERSION);
    assert!(capabilities.supports_field_versions);
    assert!(capabilities.supports_atomic_multi_field_write);
    assert_eq!(capabilities.stamp, fixture.stamp);
    assert_eq!(
        capabilities.main_scene.unwrap().instance,
        fixture.target.instance
    );
    assert_eq!(
        capabilities.components[0].component.as_str(),
        Transform::COMPONENT_ID
    );
    assert_eq!(capabilities.components.len(), 1);
    assert_eq!(
        capabilities.components[0].permissions,
        RuntimeComponentPermissions::read_write()
    );
    assert_eq!(capabilities.registered_actions.len(), 1);
    assert!(capabilities.callable_actions.is_empty());
    assert_eq!(capabilities.limits, RuntimeBridgeLimits::default());
    assert_eq!(
        capabilities.supported_fence_checks,
        [
            FenceCheck::SessionEpoch,
            FenceCheck::ControlGen,
            FenceCheck::FixedTick,
            FenceCheck::SamplePhase,
            FenceCheck::ExpectedValue,
        ]
    );
    assert_eq!(capabilities.idempotency_window_capacity, 256);
}

#[test]
fn every_stale_fence_and_expected_value_rejects_without_mutation() {
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let fence = LiveFence::from(fixture.stamp);
    for (index, (guard, error)) in [
        (
            LiveFence {
                session_epoch: Some(30),
                ..fence
            },
            LiveWriteError::FenceMismatch(FenceCheck::SessionEpoch),
        ),
        (
            LiveFence {
                control_gen: Some(2),
                ..fence
            },
            LiveWriteError::FenceMismatch(FenceCheck::ControlGen),
        ),
        (
            LiveFence {
                fixed_tick: Some(6),
                ..fence
            },
            LiveWriteError::FenceMismatch(FenceCheck::FixedTick),
        ),
        (
            LiveFence {
                sample_phase: Some(SamplePhase::PostFixed),
                ..fence
            },
            LiveWriteError::FenceMismatch(FenceCheck::SamplePhase),
        ),
        (fence, LiveWriteError::ExpectedValueMismatch),
    ]
    .into_iter()
    .enumerate()
    {
        let batch = fixture.batch(index as u64 + 1, guard, vec![fixture.write(2.0, Some(9.0))]);
        let receipt = fixture.receipt(batch);
        assert_eq!(receipt.committed_prefix, 0);
        assert_eq!(receipt.failed_op, Some(FailedWrite { index: 0, error }));
        assert_eq!(fixture.position(), 1.0);
    }
}

#[test]
fn field_version_catches_reverted_values_without_a_topology_change() {
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let topology = revision(fixture.app.world_mut().unwrap());
    let (initial, version) = fixture.field("translation.x");
    assert_eq!(version, 0);
    let mut stale = fixture.write(99.0, Some(1.0));
    stale.expected_field_version = Some(version);
    let mut batch = fixture.batch(1, fixture.stamp.into(), vec![stale]);
    batch.key.caller_id = 10;
    batch.payload.expected_revision = Some(topology);
    batch.key.request_digest = batch.payload.digest().unwrap();
    let first = fixture.batch(
        1,
        fixture.stamp.into(),
        vec![fixture.write(4.0, None), fixture.write(1.0, None)],
    );
    assert_eq!(fixture.receipt(first.clone()).committed_prefix, 2);
    assert_eq!(fixture.receipt(first).committed_prefix, 2);
    assert_eq!(fixture.field("translation.x"), (initial.clone(), 2));
    assert_eq!(fixture.field("translation.y").1, 0);
    assert_eq!(revision(fixture.app.world_mut().unwrap()), topology);
    let receipt = fixture.receipt(batch);
    assert_eq!(receipt.committed_prefix, 0);
    assert_eq!(
        receipt.failed_op,
        Some(FailedWrite {
            index: 0,
            error: LiveWriteError::StaleFieldVersion
        })
    );
    assert_eq!(fixture.field("translation.x"), (initial, 2));
}

#[test]
fn atomic_second_field_rejection_preserves_the_first_value_version_and_change_tick() {
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let x = fixture.field("translation.x");
    let y = fixture.field("translation.y");
    let target = fixture.target;
    let change_tick = |world: &World| {
        world
            .entity(resolve(world, target).unwrap())
            .get_change_ticks::<Transform>()
            .unwrap()
            .changed
    };
    let original_tick = change_tick(fixture.app.world_mut().unwrap());
    for (index, error) in [
        LiveWriteError::StaleFieldVersion,
        LiveWriteError::ExpectedValueMismatch,
        LiveWriteError::Validation,
    ]
    .into_iter()
    .enumerate()
    {
        let mut second = fixture.write_y(5.0);
        match error {
            LiveWriteError::StaleFieldVersion => second.expected_field_version = Some(1),
            LiveWriteError::ExpectedValueMismatch => {
                second.expected_value = Some(ComponentValue::Null)
            }
            _ => {
                let RuntimeOp::WriteField { value, .. } = &mut second.operation else {
                    unreachable!()
                };
                *value = ComponentValue::Bool(true);
            }
        }
        let batch = fixture.atomic(
            index as u64 + 1,
            vec![fixture.write(4.0, Some(1.0)), second],
        );
        let bytes = encode_json(&LiveBridgeRequest::ReliableWrite(batch.clone())).unwrap();
        let (reply, changed) = execute_live_bridge_json_observed(
            fixture.app.world_mut().unwrap(),
            fixture.stamp,
            &bytes,
        )
        .unwrap();
        assert!(!changed);
        let LiveBridgeResponse::Receipt(receipt) = decode_json(&reply).unwrap() else {
            panic!("missing rejection")
        };
        assert_eq!(receipt.failed_op, Some(FailedWrite { index: 1, error }));
        assert_eq!(receipt.committed_prefix, 0);
        assert_eq!(fixture.receipt(batch), receipt);
        assert_eq!(fixture.field("translation.x"), x);
        assert_eq!(fixture.field("translation.y"), y);
        assert_eq!(change_tick(fixture.app.world_mut().unwrap()), original_tick);
    }
}

#[test]
fn atomic_nested_fields_commit_together_and_replay_once() {
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let mut first = fixture.write(4.0, Some(1.0));
    first.expected_field_version = Some(0);
    let batch = fixture.atomic(1, vec![first, fixture.write_y(5.0)]);
    let mut downgraded = batch.clone();
    downgraded.payload.atomicity = LiveWriteAtomicity::Batch;
    assert_eq!(
        fixture.send(LiveBridgeRequest::ReliableWrite(downgraded)),
        LiveBridgeResponse::Error(LiveBridgeError::DigestMismatch)
    );
    let receipt = fixture.receipt(batch.clone());
    assert_eq!(receipt.committed_prefix, 2);
    assert_eq!(receipt.failed_op, None);
    assert_eq!(fixture.receipt(batch), receipt);
    assert_eq!(
        fixture.field("translation.x"),
        (ComponentValue::f64(4.0).unwrap(), 1)
    );
    assert_eq!(
        fixture.field("translation.y"),
        (ComponentValue::f64(5.0).unwrap(), 1)
    );
}

#[test]
fn atomic_preflight_requires_each_write_grant_and_live_component() {
    use crate::spatial::RenderOrder2d;

    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Transform>(
        RuntimeComponentPermissions::write_fields(["translation.x".parse().unwrap()])
            .with_read(nara_reflect::FieldScope::All),
    )
    .unwrap();
    caps.register::<RenderOrder2d>(RuntimeComponentPermissions::read_write())
        .unwrap();
    fixture.app.world_mut().unwrap().insert_resource(caps);
    let denied = fixture.write_y(3.0);
    let mut absent = fixture.write(4.0, None);
    let RuntimeOp::WriteField {
        component, path, ..
    } = &mut absent.operation
    else {
        unreachable!()
    };
    *component = ComponentTypeId::new(RenderOrder2d::COMPONENT_ID);
    *path = "sub_order".parse().unwrap();
    for (id, second, error) in [
        (1, denied, LiveWriteError::Unauthorized),
        (2, absent, LiveWriteError::MissingComponent),
    ] {
        let batch = fixture.atomic(id, vec![fixture.write(2.0, None), second]);
        let receipt = fixture.receipt(batch);
        assert_eq!(receipt.failed_op, Some(FailedWrite { index: 1, error }));
        assert_eq!(receipt.committed_prefix, 0);
        assert_eq!(
            fixture.field("translation.x"),
            (ComponentValue::f64(1.0).unwrap(), 0)
        );
    }
}

#[test]
fn detailed_json_distinguishes_equal_value_commit_from_replayed_receipt() {
    let mut f = Fixture::new(Default::default());
    let batch = f.atomic(1, vec![f.write(1.0, Some(1.0))]);
    let request = encode_json(&LiveBridgeRequest::ReliableWrite(batch)).unwrap();
    let fresh =
        execute_live_bridge_json_detailed(f.app.world_mut().unwrap(), f.stamp, &request).unwrap();
    assert!(!fresh.mutated && !fresh.replayed_receipt);
    assert!(matches!(
        decode_json::<LiveBridgeResponse>(&fresh.bytes).unwrap(),
        LiveBridgeResponse::Receipt(ReliableWriteReceipt {
            committed_prefix: 1,
            ..
        })
    ));
    assert_eq!(f.field("translation.x").1, 1);
    let replay =
        execute_live_bridge_json_detailed(f.app.world_mut().unwrap(), f.stamp, &request).unwrap();
    assert!(!replay.mutated && replay.replayed_receipt);
    assert_eq!(fresh.bytes, replay.bytes);
    assert_eq!(f.field("translation.x").1, 1);
}

#[test]
fn read_only_field_version_includes_parent_writes() {
    let mut f = Fixture::new(Default::default());
    let component = ComponentTypeId::new(Transform::COMPONENT_ID);
    let child = "translation.x".parse().unwrap();
    let parent = FencedWrite {
        operation: RuntimeOp::WriteField {
            target: f.target,
            component: component.clone(),
            path: "translation".parse().unwrap(),
            value: f.field("translation").0,
        },
        expected_value: None,
        expected_field_version: Some(0),
    };
    assert_eq!(
        live_field_version(f.app.world(), f.target, &component, &child),
        0
    );
    assert_eq!(f.receipt(f.atomic(1, vec![parent])).committed_prefix, 1);
    assert_eq!(
        live_field_version(f.app.world(), f.target, &component, &child),
        1
    );
    assert_eq!(f.field("translation.x").1, 1);
}

#[test]
fn packed_writes_invalidate_nested_guards_and_no_op_writes_advance_versions() {
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let packed = FencedWrite {
        operation: RuntimeOp::WriteTransformsXy {
            targets: vec![fixture.target],
            values: vec![2.0, 20.0],
        },
        expected_value: None,
        expected_field_version: None,
    };
    let mut stale = fixture.write(6.0, None);
    stale.expected_field_version = Some(0);
    let batch = fixture.batch(1, fixture.stamp.into(), vec![packed, stale]);
    let receipt = fixture.receipt(batch);
    assert_eq!(receipt.committed_prefix, 1);
    assert_eq!(
        receipt.failed_op,
        Some(FailedWrite {
            index: 1,
            error: LiveWriteError::StaleFieldVersion
        })
    );
    let mut same = fixture.write(2.0, Some(2.0));
    same.expected_field_version = Some(1);
    let no_op = fixture.atomic(2, vec![same]);
    let (response, changed) = execute_live_bridge_observed(
        fixture.app.world_mut().unwrap(),
        fixture.stamp,
        LiveBridgeRequest::ReliableWrite(no_op),
    );
    assert!(matches!(
        response,
        LiveBridgeResponse::Receipt(ReliableWriteReceipt {
            committed_prefix: 1,
            ..
        })
    ));
    assert!(!changed);
    assert_eq!(fixture.field("translation.x").1, 2);
    assert_eq!(fixture.field("translation.y").1, 1);
    assert_eq!(fixture.field("translation.z").1, 0);
    assert_eq!(fixture.field("rotation").1, 0);
    assert_eq!(fixture.field("scale").1, 0);
    assert_eq!(fixture.field("translation").1, 3);
}

#[cfg(feature = "postcard")]
#[test]
fn packed_writes_preflight_encoded_confirmations_without_mutating_versions() {
    use crate::bridge::{
        MAX_RUNTIME_BRIDGE_RESPONSE_BYTES, RUNTIME_BRIDGE_PROTOCOL_VERSION, ResponseBudget,
        RuntimeBatchRequest, RuntimeBridgeCodecError,
    };

    for postcard in [false, true] {
        for xy in [false, true] {
            let mut fixture = Fixture::new(LiveReceiptLimits::default());
            let target = fixture.target;
            let operation = if xy {
                RuntimeOp::WriteTransformsXy {
                    targets: vec![target],
                    values: vec![4.0, 5.0],
                }
            } else {
                RuntimeOp::WriteTransforms {
                    targets: vec![target],
                    values: vec![4.0, 5.0, 6.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.0, 4.0],
                }
            };
            let world = fixture.app.world_mut().unwrap();
            let session =
                RuntimeBridgeSession::open(world, RuntimeBridgeLimits::default()).unwrap();
            let request = RuntimeBatchRequest {
                protocol_version: RUNTIME_BRIDGE_PROTOCOL_VERSION,
                session,
                expected_revision: None,
                operations: vec![operation],
            };
            let before = *world
                .get::<Transform>(resolve(world, target).unwrap())
                .unwrap();
            let written = RuntimeOpResult::Written;
            let (input, confirmation_size) = if postcard {
                (
                    nara_reflect::runtime_wire::encode_postcard(&request).unwrap(),
                    nara_reflect::runtime_wire::encode_postcard(&written)
                        .unwrap()
                        .len(),
                )
            } else {
                (
                    encode_json(&request).unwrap(),
                    encode_json(&written).unwrap().len(),
                )
            };
            let execute = |world: &mut World, maximum| {
                let mut memory = ResponseBudget(MAX_RUNTIME_BRIDGE_RESPONSE_BYTES);
                if postcard {
                    super::super::execute_postcard_metered(
                        world,
                        &input,
                        &mut memory,
                        None,
                        maximum,
                    )
                } else {
                    super::super::execute_json_metered(world, &input, &mut memory, None, maximum)
                }
            };
            for maximum in [512, 512 + confirmation_size] {
                assert!(matches!(
                    execute(world, maximum),
                    Err(RuntimeBridgeCodecError::ResponseTooLarge)
                ));
                assert_eq!(
                    world.get::<Transform>(resolve(world, target).unwrap()),
                    Some(&before)
                );
            }
            for field in [
                "translation",
                "translation.x",
                "translation.y",
                "translation.z",
                "rotation",
                "scale",
            ] {
                assert_eq!(fixture.field(field).1, 0, "{field}");
            }
            let bytes = execute(
                fixture.app.world_mut().unwrap(),
                512 + confirmation_size + 1,
            )
            .unwrap();
            let response: super::super::RuntimeBatchResponse = if postcard {
                nara_reflect::runtime_wire::decode_postcard_prefix(&bytes)
                    .unwrap()
                    .0
            } else {
                decode_json(&bytes).unwrap()
            };
            assert_eq!(response.results, [RuntimeOpResult::Written]);
            assert_eq!(fixture.position(), 4.0);
            assert_eq!(fixture.field("translation.x").1, 1);
            assert_eq!(fixture.field("translation.y").1, 1);
            assert_eq!(fixture.field("translation.z").1, u64::from(!xy));
            assert_eq!(fixture.field("rotation").1, u64::from(!xy));
            assert_eq!(fixture.field("scale").1, u64::from(!xy));
        }
    }
}

#[test]
fn ordinary_batch_commits_independently_and_advances_live_versions() {
    use crate::bridge::{
        RUNTIME_BRIDGE_PROTOCOL_VERSION, RuntimeBatchRequest, execute_runtime_batch,
    };

    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let mut missing = fixture.write(9.0, None).operation;
    let RuntimeOp::WriteField { path, .. } = &mut missing else {
        unreachable!()
    };
    *path = "missing".parse().unwrap();
    let operations = vec![
        fixture.write(3.0, None).operation,
        missing,
        fixture.write_y(5.0).operation,
    ];
    let world = fixture.app.world_mut().unwrap();
    let session = RuntimeBridgeSession::open(world, RuntimeBridgeLimits::default()).unwrap();
    let result = execute_runtime_batch(
        world,
        RuntimeBatchRequest {
            protocol_version: RUNTIME_BRIDGE_PROTOCOL_VERSION,
            session,
            expected_revision: None,
            operations,
        },
    );
    assert!(matches!(
        result.results.as_slice(),
        [
            RuntimeOpResult::Written,
            RuntimeOpResult::Error(_),
            RuntimeOpResult::Written
        ]
    ));
    assert_eq!(
        fixture.field("translation.x"),
        (ComponentValue::f64(3.0).unwrap(), 1)
    );
    assert_eq!(
        fixture.field("translation.y"),
        (ComponentValue::f64(5.0).unwrap(), 1)
    );
}

#[test]
fn exhausted_receipt_budget_cannot_commit_a_prefix() {
    let mut fixture = Fixture::new(LiveReceiptLimits {
        byte_budget: size_of::<ReliableWriteReceipt>() - 1,
        window_capacity: 8,
    });
    let batch = fixture.batch(
        1,
        fixture.stamp.into(),
        vec![fixture.write(2.0, Some(1.0)), fixture.write(3.0, Some(2.0))],
    );
    assert_eq!(
        fixture.send(LiveBridgeRequest::ReliableWrite(batch)),
        LiveBridgeResponse::Error(LiveBridgeError::ReceiptBudgetExhausted),
    );
    assert_eq!(fixture.position(), 1.0);
}

#[test]
fn sequential_prefix_lookup_replay_eviction_and_restart() {
    let mut fixture = Fixture::new(LiveReceiptLimits {
        window_capacity: 1,
        ..Default::default()
    });
    let first = fixture.batch(
        1,
        fixture.stamp.into(),
        vec![
            fixture.write(2.0, Some(1.0)),
            fixture.write(3.0, Some(1.0)),
            fixture.write(4.0, None),
        ],
    );
    let original = fixture.receipt(first.clone());
    assert_eq!(original.committed_prefix, 1);
    assert_eq!(
        original.failed_op,
        Some(FailedWrite {
            index: 1,
            error: LiveWriteError::ExpectedValueMismatch
        })
    );
    assert_eq!(original.unattempted_suffix, 1);
    assert_eq!(fixture.position(), 2.0);
    fixture.stamp.control_gen += 1;
    RuntimeBridgeSession::open_live(
        fixture.app.world_mut().unwrap(),
        fixture.stamp.session_epoch,
        RuntimeBridgeLimits::default(),
        LiveReceiptLimits::default(),
    )
    .unwrap();
    assert_eq!(fixture.receipt(first.clone()), original);
    assert_eq!(
        fixture.send(LiveBridgeRequest::LookupOperationStatus(first.key)),
        LiveBridgeResponse::OperationStatus(OperationStatus::Recorded { receipt: original })
    );
    let different = fixture.batch(1, fixture.stamp.into(), vec![fixture.write(3.0, None)]);
    assert_eq!(
        fixture.send(LiveBridgeRequest::LookupOperationStatus(different.key)),
        LiveBridgeResponse::OperationStatus(OperationStatus::DigestMismatch)
    );
    assert_eq!(
        fixture.send(LiveBridgeRequest::ReliableWrite(different)),
        LiveBridgeResponse::Error(LiveBridgeError::DigestMismatch)
    );

    let second = fixture.batch(2, fixture.stamp.into(), vec![fixture.write(5.0, Some(2.0))]);
    assert_eq!(fixture.receipt(second).committed_prefix, 1);
    RuntimeBridgeSession::open_live(
        fixture.app.world_mut().unwrap(),
        fixture.stamp.session_epoch,
        RuntimeBridgeLimits::default(),
        LiveReceiptLimits::default(),
    )
    .unwrap();
    assert_eq!(
        fixture.send(LiveBridgeRequest::LookupOperationStatus(first.key)),
        LiveBridgeResponse::OperationStatus(OperationStatus::NotFoundOrExpired)
    );
    assert_eq!(
        fixture.send(LiveBridgeRequest::ReliableWrite(first.clone())),
        LiveBridgeResponse::Error(LiveBridgeError::NotFoundOrExpired)
    );
    assert_eq!(fixture.position(), 5.0);

    fixture.stamp.session_epoch += 1;
    RuntimeBridgeSession::open_live(
        fixture.app.world_mut().unwrap(),
        fixture.stamp.session_epoch,
        RuntimeBridgeLimits::default(),
        LiveReceiptLimits::default(),
    )
    .unwrap();
    assert_eq!(
        fixture.send(LiveBridgeRequest::LookupOperationStatus(first.key)),
        LiveBridgeResponse::OperationStatus(OperationStatus::SessionMismatch)
    );
    assert_eq!(
        fixture.send(LiveBridgeRequest::ReliableWrite(first)),
        LiveBridgeResponse::Error(LiveBridgeError::SessionMismatch)
    );
}

#[test]
fn reopening_live_does_not_replace_the_batch_session_or_limits() {
    use crate::runtime::bridge::{
        RUNTIME_BRIDGE_PROTOCOL_VERSION, RuntimeBatchRequest, RuntimeBatchResponse,
        execute_runtime_batch, execute_runtime_batch_json,
    };
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let world = fixture.app.world_mut().unwrap();
    let limits = RuntimeBridgeLimits {
        max_batch_ops: 1,
        max_bulk_transforms: 2,
        max_page_size: 3,
        ..Default::default()
    };
    let session = RuntimeBridgeSession::open(world, limits).unwrap();
    RuntimeBridgeSession::open_live(
        world,
        94,
        RuntimeBridgeLimits::default(),
        LiveReceiptLimits::default(),
    )
    .unwrap();
    assert_eq!(
        RuntimeBridgeSession::current(world).unwrap().limits(),
        limits
    );
    let request = RuntimeBatchRequest {
        protocol_version: RUNTIME_BRIDGE_PROTOCOL_VERSION,
        session,
        expected_revision: None,
        operations: vec![RuntimeOp::DescribeCapabilities],
    };
    let typed = execute_runtime_batch(world, request.clone());
    assert!(typed.error.is_none());
    let json = execute_runtime_batch_json(world, &encode_json(&request).unwrap()).unwrap();
    assert_eq!(decode_json::<RuntimeBatchResponse>(&json).unwrap(), typed);
    #[cfg(feature = "postcard")]
    {
        use crate::runtime::bridge::execute_runtime_batch_postcard;
        use nara_reflect::runtime_wire::{decode_postcard_prefix, encode_postcard};
        let reply =
            execute_runtime_batch_postcard(world, &encode_postcard(&request).unwrap()).unwrap();
        assert_eq!(
            decode_postcard_prefix::<RuntimeBatchResponse>(&reply).unwrap(),
            (typed, &[][..])
        );
    }
}

fn empty_scene() -> SceneAsset {
    let mut bytes = b"NSCN\x01\x00\x00\x00".to_vec();
    bytes.extend([0; 8]);
    bytes.extend(&blake3::hash(b"nara.nscn.schema-set.v1\0").as_bytes()[..16]);
    bytes.extend([0; 16]);
    SceneAsset::from_cooked(bytes).unwrap()
}

#[test]
fn ready_can_precede_activation_and_the_startup_instance_never_rebinds() {
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let document = "9b772273-c3fb-4a4e-87f0-85f1d204f77b".parse().unwrap();
    let asset = "f87e86d8-a425-431f-a7a7-78c834efd253".parse().unwrap();
    fixture.stamp.session_epoch += 1;
    let world = fixture.app.world_mut().unwrap();
    world.insert_resource(LiveStartupScene { document, asset });
    RuntimeBridgeSession::open_live(
        world,
        fixture.stamp.session_epoch,
        RuntimeBridgeLimits::default(),
        LiveReceiptLimits::default(),
    )
    .unwrap();
    let LiveBridgeResponse::Capabilities(before) =
        fixture.send(LiveBridgeRequest::DescribeCapabilities)
    else {
        panic!("missing capabilities")
    };
    assert_eq!(before.startup_document, Some(document));
    assert_eq!(before.main_scene, None);
    let cooked = empty_scene();
    let world = fixture.app.world_mut().unwrap();
    let first = switch_scene_asset_sync(world, asset, &cooked).unwrap();
    let other = "0aebdde3-4f46-459e-be27-08f888b94f8e".parse().unwrap();
    switch_scene_asset_sync(world, other, &cooked).unwrap();
    switch_scene_asset_sync(world, asset, &cooked).unwrap();
    let LiveBridgeResponse::Capabilities(after) =
        fixture.send(LiveBridgeRequest::DescribeCapabilities)
    else {
        panic!("missing capabilities")
    };
    assert_eq!(
        after.main_scene,
        Some(LiveScene {
            instance: first,
            asset
        })
    );
}

#[test]
fn signed_zero_guards_are_bit_exact_in_both_directions() {
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    for (index, actual) in [-0.0_f32, 0.0].into_iter().enumerate() {
        let world = fixture.app.world_mut().unwrap();
        let entity = resolve(world, fixture.target).unwrap();
        world.get_mut::<Transform>(entity).unwrap().translation.x = actual;
        let batch = fixture.batch(
            index as u64 + 1,
            fixture.stamp.into(),
            vec![fixture.write(3.0, Some(f64::from(-actual)))],
        );
        assert_eq!(
            fixture.receipt(batch).failed_op.unwrap().error,
            LiveWriteError::ExpectedValueMismatch
        );
        assert_eq!(fixture.position().to_bits(), actual.to_bits());
    }
    let packed = |value| ComponentValue::List(vec![ComponentValue::PackedF32(vec![value])]);
    assert!(!same_representation(&packed(0.0), &packed(-0.0)));
    assert!(!same_representation(&packed(-0.0), &packed(0.0)));
}

#[cfg(feature = "postcard")]
#[test]
fn postcard_bulk_digest_can_expand_past_the_json_transport_budget() {
    use crate::runtime::bridge::MAX_BULK_TRANSFORMS;
    use nara_reflect::runtime_wire::{decode_postcard_prefix, encode_postcard};
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let write = FencedWrite {
        operation: RuntimeOp::WriteTransforms {
            targets: vec![fixture.target; MAX_BULK_TRANSFORMS as usize],
            values: vec![1.234_567_8e-30; 10 * MAX_BULK_TRANSFORMS as usize],
        },
        expected_value: None,
        expected_field_version: None,
    };
    let request = LiveBridgeRequest::ReliableWrite(fixture.batch(
        1,
        fixture.stamp.into(),
        vec![write.clone(); 2],
    ));
    let bytes = encode_postcard(&request).unwrap();
    assert!(bytes.len() < MAX_RUNTIME_BRIDGE_REQUEST_BYTES);
    assert!(encode_json(&request).unwrap().len() > MAX_RUNTIME_BRIDGE_REQUEST_BYTES);
    let reply =
        execute_live_bridge_postcard(fixture.app.world_mut().unwrap(), fixture.stamp, &bytes)
            .unwrap();
    assert!(matches!(
        decode_postcard_prefix::<LiveBridgeResponse>(&reply).unwrap(),
        (
            LiveBridgeResponse::Receipt(ReliableWriteReceipt {
                committed_prefix: 2,
                ..
            }),
            []
        )
    ));

    fixture.stamp.session_epoch += 1;
    RuntimeBridgeSession::open_live(
        fixture.app.world_mut().unwrap(),
        fixture.stamp.session_epoch,
        RuntimeBridgeLimits {
            max_bulk_transforms: 1,
            ..Default::default()
        },
        LiveReceiptLimits::default(),
    )
    .unwrap();
    let request =
        LiveBridgeRequest::ReliableWrite(fixture.batch(1, fixture.stamp.into(), vec![write]));
    let world = fixture.app.world_mut().unwrap();
    let json =
        execute_live_bridge_json(world, fixture.stamp, &encode_json(&request).unwrap()).unwrap();
    let postcard =
        execute_live_bridge_postcard(world, fixture.stamp, &encode_postcard(&request).unwrap())
            .unwrap();
    let expected = LiveBridgeResponse::Error(LiveBridgeError::InvalidRequest);
    assert_eq!(decode_json::<LiveBridgeResponse>(&json).unwrap(), expected);
    assert_eq!(
        decode_postcard_prefix::<LiveBridgeResponse>(&postcard)
            .unwrap()
            .0,
        expected
    );
}

#[cfg(feature = "postcard")]
#[test]
fn atomic_version_guards_round_trip_on_postcard() {
    use nara_reflect::runtime_wire::{decode_postcard_prefix, encode_postcard};

    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let mut second = fixture.write_y(3.0);
    second.expected_field_version = Some(1);
    let batch = fixture.atomic(1, vec![fixture.write(2.0, None), second]);
    let request = LiveBridgeRequest::ReliableWrite(batch.clone());
    let bytes = encode_postcard(&request).unwrap();
    let response =
        execute_live_bridge_postcard(fixture.app.world_mut().unwrap(), fixture.stamp, &bytes)
            .unwrap();
    let (response, []) = decode_postcard_prefix::<LiveBridgeResponse>(&response).unwrap() else {
        panic!("trailing bytes in atomic receipt");
    };
    let receipt = fixture.receipt(batch);
    assert_eq!(response, LiveBridgeResponse::Receipt(receipt));
    assert_eq!(
        receipt.failed_op,
        Some(FailedWrite {
            index: 1,
            error: LiveWriteError::StaleFieldVersion
        })
    );
    assert_eq!(fixture.field("translation.x").1, 0);
}

#[cfg(feature = "postcard")]
#[test]
fn json_and_postcard_share_the_same_reliable_digest_and_receipt() {
    use nara_reflect::runtime_wire::{decode_postcard_prefix, encode_postcard};

    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let batch = fixture.batch(1, fixture.stamp.into(), vec![fixture.write(6.0, Some(1.0))]);
    let write = LiveBridgeRequest::ReliableWrite(batch);
    let binary = encode_postcard(&write).unwrap();
    let response =
        execute_live_bridge_postcard(fixture.app.world_mut().unwrap(), fixture.stamp, &binary)
            .unwrap();
    let (binary_reply, []) = decode_postcard_prefix::<LiveBridgeResponse>(&response).unwrap()
    else {
        panic!("trailing bytes in reply");
    };
    let LiveBridgeResponse::Receipt(receipt) = binary_reply else {
        panic!("{binary_reply:?}")
    };
    assert_eq!(receipt.committed_prefix, 1);
    let response = execute_live_bridge_json(
        fixture.app.world_mut().unwrap(),
        fixture.stamp,
        &encode_json(&write).unwrap(),
    )
    .unwrap();
    assert_eq!(
        decode_json::<LiveBridgeResponse>(&response).unwrap(),
        binary_reply
    );
    assert_eq!(fixture.position(), 6.0);
}

#[test]
fn removing_and_reinserting_a_component_invalidates_child_guards() {
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Transform>(RuntimeComponentPermissions::full())
        .unwrap();
    fixture.app.world_mut().unwrap().insert_resource(caps);
    let (_, version) = fixture.field("translation.x");
    let target = fixture.target;
    let component = ComponentTypeId::new(Transform::COMPONENT_ID);
    let write = |operation| FencedWrite {
        operation,
        expected_value: None,
        expected_field_version: None,
    };
    let remove = write(RuntimeOp::RemoveComponent {
        target,
        component: component.clone(),
    });
    let insert = write(RuntimeOp::InsertComponent {
        target,
        component,
        value: Transform::from_xy(1.0, 20.0).encode_component().unwrap(),
    });
    let batch = fixture.batch(1, fixture.stamp.into(), vec![remove, insert]);
    assert_eq!(fixture.receipt(batch).committed_prefix, 2);
    assert_eq!(fixture.field("translation.x").1, version + 2);
    let mut stale = fixture.write(4.0, None);
    stale.expected_field_version = Some(version);
    let batch = fixture.atomic(2, vec![stale]);
    assert_eq!(
        fixture.receipt(batch).failed_op.unwrap().error,
        LiveWriteError::StaleFieldVersion
    );
}

#[test]
fn atomic_transparent_root_write_validates_and_advances_its_version() {
    use crate::RegisterSceneComponent;

    #[derive(nara_ecs::Component, Schema)]
    #[schema(crate = "nara_reflect", id = "probe.Health", version = 1, transparent)]
    struct Health(u32);

    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    fixture.app.register_scene_component::<Health>().unwrap();
    fixture
        .app
        .register_runtime_access::<Health>(RuntimeComponentPermissions::read_write())
        .unwrap();
    let world = fixture.app.world_mut().unwrap();
    let target = fixture.target;
    let entity = resolve(world, target).unwrap();
    world.entity_mut(entity).insert(Health(5));
    let write = |value| FencedWrite {
        operation: RuntimeOp::WriteField {
            target,
            component: ComponentTypeId::new(Health::COMPONENT_ID),
            path: ComponentFieldPath::empty(),
            value: ComponentValue::U64(value),
        },
        expected_value: None,
        expected_field_version: Some(0),
    };
    let first = fixture.atomic(1, vec![write(8)]);
    assert_eq!(fixture.receipt(first).committed_prefix, 1);
    let stale = fixture.batch(2, fixture.stamp.into(), vec![write(9)]);
    assert_eq!(
        fixture.receipt(stale).failed_op.unwrap().error,
        LiveWriteError::StaleFieldVersion
    );
    assert_eq!(fixture.app.world().get::<Health>(entity).unwrap().0, 8);
}

#[test]
fn retiring_an_instance_discards_only_its_field_versions() {
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let first = fixture.batch(1, fixture.stamp.into(), vec![fixture.write(2.0, None)]);
    assert_eq!(fixture.receipt(first).committed_prefix, 1);
    let world = fixture.app.world_mut().unwrap();
    let other = "0aebdde3-4f46-459e-be27-08f888b94f8e".parse().unwrap();
    let cooked = single_entity_scene(fixture.target.entity);
    let additive = crate::instantiate_scene_asset_sync(world, other, &cooked, Default::default())
        .unwrap()
        .instance;
    fixture.target.instance = additive;
    let entity = resolve(world, fixture.target).unwrap();
    world.entity_mut(entity).insert(Transform::IDENTITY);
    let second = fixture.atomic(2, vec![fixture.write(3.0, None)]);
    assert_eq!(fixture.receipt(second).committed_prefix, 1);
    let world = fixture.app.world_mut().unwrap();
    assert_eq!(world.resource::<FieldVersions>().by_target.len(), 2);
    switch_scene_asset_sync(world, other, &empty_scene()).unwrap();
    assert_eq!(world.resource::<FieldVersions>().by_target.len(), 1);
    assert_eq!(fixture.field("translation.x").1, 1);
}

#[test]
fn atomic_enum_root_replacement_invalidates_an_existing_variant_field() {
    use crate::RegisterSceneComponent;

    #[derive(nara_ecs::Component, Schema)]
    #[schema(crate = "nara_reflect", id = "probe.State", version = 1)]
    enum State {
        #[schema(discriminant = 1)]
        Active { hp: u32 },
        #[schema(discriminant = 2)]
        Sleeping,
    }

    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    fixture.app.register_scene_component::<State>().unwrap();
    fixture
        .app
        .register_runtime_access::<State>(RuntimeComponentPermissions::read_write())
        .unwrap();
    let world = fixture.app.world_mut().unwrap();
    let target = fixture.target;
    let entity = resolve(world, target).unwrap();
    world.entity_mut(entity).insert(State::Active { hp: 1 });
    let write = |path, value| FencedWrite {
        operation: RuntimeOp::WriteField {
            target,
            component: ComponentTypeId::new(State::COMPONENT_ID),
            path,
            value,
        },
        expected_value: None,
        expected_field_version: Some(0),
    };
    let updated = State::Active { hp: 2 }.encode_component().unwrap();
    let root = write(ComponentFieldPath::empty(), updated);
    let batch = fixture.atomic(1, vec![root]);
    assert_eq!(fixture.receipt(batch).committed_prefix, 1);
    let child = write("#Active.hp".parse().unwrap(), ComponentValue::U64(3));
    let batch = fixture.atomic(2, vec![child]);
    assert_eq!(
        fixture.receipt(batch).failed_op.unwrap().error,
        LiveWriteError::StaleFieldVersion
    );
    assert!(matches!(
        fixture.app.world().get::<State>(entity),
        Some(State::Active { hp: 2 })
    ));
}

#[test]
fn same_tick_revert_is_atomic_and_shares_the_reliable_caller_window() {
    let mut f = Fixture::new(Default::default());
    let write = f.atomic(1, vec![f.write(8.0, None), f.write_y(4.0)]);
    let receipt = f.receipt(write.clone());
    let target = write.key;
    let key = OperationKey {
        op_id: 2,
        request_digest: [8; 32],
        ..target
    };
    let stamp = f.stamp;
    let world = f.app.world_mut().unwrap();
    assert_eq!(
        revert_live_bridge_operation(world, stamp, false, key, target, stamp.into()),
        Err(FieldRevertError::NotPaused)
    );
    let later = LiveSampleStamp {
        fixed_tick: 8,
        ..stamp
    };
    assert_eq!(
        revert_live_bridge_operation(world, later, true, key, target, stamp.into()),
        Err(FieldRevertError::FenceMismatch(FenceCheck::FixedTick))
    );
    assert_eq!(
        revert_live_bridge_operation(world, later, true, key, target, later.into()),
        Err(FieldRevertError::TickAdvanced {
            expected: 7,
            actual: 8
        })
    );
    assert_eq!(
        revert_live_bridge_operation(
            world,
            stamp,
            true,
            OperationKey {
                session_epoch: 0,
                ..key
            },
            target,
            stamp.into()
        ),
        Err(FieldRevertError::SessionMismatch)
    );
    let result =
        revert_live_bridge_operation(world, stamp, true, key, target, stamp.into()).unwrap();
    assert_eq!(result.stamp, stamp);
    assert_eq!(result.reverted_fields, 2);
    assert_eq!(result.field_versions.len(), 2);
    assert!(result.field_versions.iter().all(|entry| entry.3 == 2));
    assert_eq!(
        revert_live_bridge_operation(world, stamp, true, key, target, stamp.into()),
        Err(FieldRevertError::AlreadyReverted)
    );
    assert!(
        matches!(f.send(LiveBridgeRequest::LookupOperationStatus(key)), LiveBridgeResponse::OperationStatus(OperationStatus::Recorded { receipt }) if receipt.key == key)
    );
    assert_eq!(f.receipt(write), receipt);
    let collision = f.atomic(2, vec![f.write(5.0, None)]);
    assert_eq!(
        f.send(LiveBridgeRequest::ReliableWrite(collision)),
        LiveBridgeResponse::Error(LiveBridgeError::DigestMismatch)
    );
    assert_eq!(
        f.field("translation.x"),
        (ComponentValue::f64(1.0).unwrap(), 2)
    );
    assert_eq!(
        f.field("translation.y"),
        (ComponentValue::f64(20.0).unwrap(), 2)
    );
}

#[test]
fn revert_checks_all_fields_before_mutating_any_and_detects_aba() {
    let mut f = Fixture::new(Default::default());
    let write = f.batch(
        1,
        Default::default(),
        vec![f.write(3.0, None), f.write_y(2.0)],
    );
    let target = f.receipt(write).key;
    let key = OperationKey { op_id: 4, ..target };
    let world = f.app.world_mut().unwrap();
    let entity = resolve(world, f.target).unwrap();
    world.get_mut::<Transform>(entity).unwrap().translation.x = 0.0;
    assert_eq!(
        revert_live_bridge_operation(world, f.stamp, true, key, target, Default::default()),
        Err(FieldRevertError::ValueDrifted)
    );
    assert_eq!(
        f.field("translation.y"),
        (ComponentValue::f64(2.0).unwrap(), 1)
    );
    f.receipt(f.atomic(2, vec![f.write(3.0, None)]));
    assert_eq!(
        revert_live_bridge_operation(
            f.app.world_mut().unwrap(),
            f.stamp,
            true,
            key,
            target,
            Default::default()
        ),
        Err(FieldRevertError::VersionDrifted)
    );
    assert_eq!(
        f.field("translation.y"),
        (ComponentValue::f64(2.0).unwrap(), 1)
    );
}

#[test]
fn revert_restores_only_the_committed_prefix_including_repeated_writes() {
    let mut f = Fixture::new(Default::default());
    let batch = f.batch(
        1,
        Default::default(),
        vec![
            f.write(7.0, None),
            f.write(9.0, None),
            f.write(10.0, Some(0.0)),
        ],
    );
    let receipt = f.receipt(batch);
    assert_eq!(receipt.committed_prefix, 2);
    let key = OperationKey {
        caller_id: 10,
        ..receipt.key
    };
    let result = revert_live_bridge_operation(
        f.app.world_mut().unwrap(),
        f.stamp,
        true,
        key,
        receipt.key,
        Default::default(),
    )
    .unwrap();
    assert_eq!(result.reverted_fields, 1);
    assert_eq!(
        f.field("translation.x"),
        (ComponentValue::f64(1.0).unwrap(), 3)
    );
}

#[test]
fn journal_eviction_does_not_reset_caller_watermarks_or_allow_missing_components() {
    let mut f = Fixture::new(LiveReceiptLimits {
        window_capacity: 1,
        ..Default::default()
    });
    let first = f.atomic(1, vec![f.write_y(2.0)]);
    let original = f.receipt(first.clone()).key;
    for id in 2..=256 {
        assert_eq!(
            f.receipt(f.atomic(id, vec![f.write(id as f64, None)]))
                .committed_prefix,
            1
        );
    }
    let revert = OperationKey {
        caller_id: 10,
        ..original
    };
    // At capacity, the oldest inverse still works even after its receipt expired.
    revert_live_bridge_operation(
        f.app.world_mut().unwrap(),
        f.stamp,
        true,
        revert,
        original,
        Default::default(),
    )
    .unwrap();
    assert_eq!(
        f.field("translation.y").0,
        ComponentValue::f64(20.0).unwrap()
    );
    let target = f.receipt(f.atomic(257, vec![f.write(257.0, None)])).key;
    let key = OperationKey {
        op_id: 258,
        ..target
    };
    let world = f.app.world_mut().unwrap();
    assert_eq!(
        revert_live_bridge_operation(world, f.stamp, true, key, first.key, Default::default()),
        Err(FieldRevertError::Expired)
    );
    let unknown = OperationKey {
        op_id: 999,
        ..target
    };
    assert_eq!(
        revert_live_bridge_operation(world, f.stamp, true, key, unknown, Default::default()),
        Err(FieldRevertError::OperationNotFound)
    );
    let entity = resolve(world, f.target).unwrap();
    world.entity_mut(entity).remove::<Transform>();
    assert_eq!(
        revert_live_bridge_operation(world, f.stamp, true, key, target, Default::default()),
        Err(FieldRevertError::MissingComponent)
    );
    assert_eq!(
        f.send(LiveBridgeRequest::ReliableWrite(first)),
        LiveBridgeResponse::Error(LiveBridgeError::NotFoundOrExpired)
    );
}

#[test]
fn revert_keeps_write_only_values_private_and_rechecks_current_grants() {
    let mut f = Fixture::new(Default::default());
    let mut caps = RuntimeCapabilities::default();
    caps.register::<Transform>(RuntimeComponentPermissions::write_fields(["translation.x"
        .parse()
        .unwrap()]))
        .unwrap();
    f.app.world_mut().unwrap().insert_resource(caps.clone());
    let target = f.receipt(f.atomic(1, vec![f.write(6.0, None)])).key;
    let key = OperationKey { op_id: 2, ..target };
    let world = f.app.world_mut().unwrap();
    world.insert_resource(RuntimeCapabilities::default());
    assert_eq!(
        revert_live_bridge_operation(world, f.stamp, true, key, target, Default::default()),
        Err(FieldRevertError::WriteFailed(LiveWriteError::Unauthorized))
    );
    world.insert_resource(caps);
    revert_live_bridge_operation(world, f.stamp, true, key, target, Default::default()).unwrap();
    assert_eq!(f.position(), 1.0);
    assert_eq!(
        f.send(LiveBridgeRequest::ReadField {
            session_epoch: f.stamp.session_epoch,
            target: f.target,
            component: ComponentTypeId::new(Transform::COMPONENT_ID),
            path: "translation.x".parse().unwrap()
        }),
        LiveBridgeResponse::Error(LiveBridgeError::ReadFailed(LiveWriteError::Unauthorized))
    );
}

#[test]
fn mixed_batch_with_non_field_op_marks_journal_incomplete_and_refuses_partial_revert() {
    use crate::RegisterSceneComponent;

    #[derive(nara_ecs::Component, Schema)]
    #[schema(crate = "nara_reflect", id = "probe.TagMarker", version = 1)]
    struct TagMarker {
        rank: u32,
    }

    let mut f = Fixture::new(Default::default());
    f.app.register_scene_component::<TagMarker>().unwrap();
    f.app
        .register_runtime_access::<TagMarker>(RuntimeComponentPermissions::full())
        .unwrap();
    let encoded = TagMarker { rank: 7 }.encode_component().unwrap();
    let batch = f.batch(
        1,
        Default::default(),
        vec![
            f.write(9.0, None),
            FencedWrite {
                operation: RuntimeOp::InsertComponent {
                    target: f.target,
                    component: ComponentTypeId::new(TagMarker::COMPONENT_ID),
                    value: encoded,
                },
                expected_value: None,
                expected_field_version: None,
            },
        ],
    );
    let receipt = f.receipt(batch);
    assert_eq!(receipt.committed_prefix, 2);
    assert!(receipt.failed_op.is_none());

    let world = f.app.world_mut().unwrap();
    let entity = resolve(world, f.target).unwrap();
    assert_eq!(world.get::<TagMarker>(entity).unwrap().rank, 7);

    let revert_key = OperationKey {
        op_id: 2,
        ..receipt.key
    };
    // Because the batch committed a non-field InsertComponent alongside WriteField,
    // no partial revert record may be offered (receipt exists, journal entry absent -> Expired).
    assert_eq!(
        revert_live_bridge_operation(
            world,
            f.stamp,
            true,
            revert_key,
            receipt.key,
            Default::default(),
        ),
        Err(FieldRevertError::Expired)
    );
    assert_eq!(f.position(), 9.0);
}

#[test]
fn runtime_only_write_only_atomic_journal_deduplicates_fields_and_bounds_bytes() {
    #[derive(nara_ecs::Component, Schema)]
    #[schema(crate = "nara_reflect", id = "probe.RuntimeOnly", version = 1)]
    struct RuntimeOnly {
        count: u32,
    }
    let mut f = Fixture::new(Default::default());
    let path: ComponentFieldPath = "count".parse().unwrap();
    f.app
        .register_runtime_access::<RuntimeOnly>(RuntimeComponentPermissions::write_fields([
            path.clone()
        ]))
        .unwrap();
    let world = f.app.world_mut().unwrap();
    let target = f.target;
    let live = resolve(world, target).unwrap();
    world.entity_mut(live).insert(RuntimeOnly { count: 0 });
    let write = |v| FencedWrite {
        operation: RuntimeOp::WriteField {
            target,
            component: ComponentTypeId::new(RuntimeOnly::COMPONENT_ID),
            path: path.clone(),
            value: ComponentValue::U64(v),
        },
        expected_value: None,
        expected_field_version: None,
    };
    let mut last = None;
    for i in 1..=10 {
        let receipt = f.receipt(f.atomic(i, vec![write(2 * i - 1), write(2 * i)]));
        assert_eq!(receipt.committed_prefix, 2);
        last = Some(receipt.key);
    }
    let world = f.app.world_mut().unwrap();
    let session = world.resource::<LiveSession>();
    assert_eq!(session.journal.len(), 10);
    assert!(session.journal_bytes <= JOURNAL_BYTES);
    assert_eq!(
        session.journal_bytes,
        session.journal.iter().map(|r| r.bytes).sum::<usize>()
    );
    let key = last.unwrap();
    let result = revert_live_bridge_operation(
        world,
        f.stamp,
        true,
        OperationKey { op_id: 11, ..key },
        key,
        Default::default(),
    )
    .unwrap();
    assert_eq!(result.reverted_fields, 1);
    assert_eq!(world.get::<RuntimeOnly>(live).unwrap().count, 18);
}

#[test]
fn confirmation_refusal_precedes_field_and_structural_writes() {
    let mut f = Fixture::new(Default::default());
    let target = f.target;
    let component = ComponentTypeId::new(Transform::COMPONENT_ID);
    let operations = [
        f.write(9.0, None).operation,
        RuntimeOp::RemoveComponent {
            target,
            component: component.clone(),
        },
        RuntimeOp::InsertComponent {
            target,
            component,
            value: ComponentValue::Null,
        },
    ];
    for operation in operations {
        let result = execute_operation(
            f.app.world_mut().unwrap(),
            Default::default(),
            operation,
            &mut ResponseBudget(1024),
            None,
            &mut |_| false,
        );
        assert!(matches!(
            result,
            Err(RuntimeBridgeError::ResponseBudgetExceeded)
        ));
        assert_eq!(f.position(), 1.0);
    }
}

#[test]
fn failed_writes_replace_confirmation_reservation_with_exact_error() {
    use crate::bridge::{RUNTIME_BRIDGE_PROTOCOL_VERSION, RuntimeBatchRequest};
    let mut f = Fixture::new(Default::default());
    let target = f.target;
    let component = ComponentTypeId::new("probe.NotGranted");
    let world = f.app.world_mut().unwrap();
    let session = RuntimeBridgeSession::open(world, Default::default()).unwrap();
    let request = RuntimeBatchRequest {
        session,
        protocol_version: RUNTIME_BRIDGE_PROTOCOL_VERSION,
        expected_revision: None,
        operations: vec![
            RuntimeOp::WriteField {
                target,
                component: component.clone(),
                path: "x".parse().unwrap(),
                value: ComponentValue::Null,
            },
            RuntimeOp::InsertComponent {
                target,
                component: component.clone(),
                value: ComponentValue::Null,
            },
            RuntimeOp::RemoveComponent { target, component },
        ],
    };
    let input = encode_json(&request).unwrap();
    let expected = super::super::execute_runtime_batch(world, request);
    assert_eq!(expected.results.len(), 3);
    let mut maximum = 512;
    for result in &expected.results {
        assert!(matches!(result, RuntimeOpResult::Error(_)));
        maximum += 1 + encode_json(result).unwrap().len();
    }
    let bytes =
        super::super::execute_json_metered(world, &input, &mut ResponseBudget(8192), None, maximum)
            .unwrap();
    assert_eq!(
        decode_json::<super::super::RuntimeBatchResponse>(&bytes).unwrap(),
        expected
    );
}

#[test]
fn write_only_revert_uses_native_final_values_for_atomic_and_sequential_prefixes() {
    for atomic in [false, true] {
        for overlap in [false, true] {
            let mut f = Fixture::new(Default::default());
            let mut caps = RuntimeCapabilities::default();
            caps.register::<Transform>(RuntimeComponentPermissions::write_fields([
                "translation".parse().unwrap(),
                "translation.x".parse().unwrap(),
            ]))
            .unwrap();
            f.app.world_mut().unwrap().insert_resource(caps);
            let mut ops = vec![f.write(0.1, None)];
            if overlap {
                let mut parent = f.write(0., None);
                if let RuntimeOp::WriteField { path, value, .. } = &mut parent.operation {
                    *path = "translation".parse().unwrap();
                    *value = Transform::from_xyz(2., 3., 4.)
                        .encode_component()
                        .unwrap()
                        .read_path(path)
                        .unwrap();
                }
                ops.extend([parent, f.write(5., None)]);
            }
            let prefix = ops.len() as u32;
            let batch = if atomic {
                f.atomic(1, ops)
            } else {
                ops.push(f.write(7., Some(6.)));
                f.batch(1, Default::default(), ops)
            };
            let receipt = f.receipt(batch);
            assert_eq!(receipt.committed_prefix, prefix);
            assert_eq!(receipt.failed_op.is_some(), !atomic);
            let key = receipt.key;
            let world = f.app.world_mut().unwrap();
            let entity = resolve(world, f.target).unwrap();
            assert_eq!(
                world.get::<Transform>(entity).unwrap().translation.x,
                if overlap { 5. } else { 0.1 }
            );
            let inverse = OperationKey { op_id: 2, ..key };
            if overlap {
                world.get_mut::<Transform>(entity).unwrap().translation.y = 10.;
                assert_eq!(
                    revert_live_bridge_operation(
                        world,
                        f.stamp,
                        true,
                        inverse,
                        key,
                        Default::default()
                    ),
                    Err(FieldRevertError::ValueDrifted)
                );
                world.get_mut::<Transform>(entity).unwrap().translation.y = 3.;
            }
            revert_live_bridge_operation(world, f.stamp, true, inverse, key, Default::default())
                .unwrap();
            assert_eq!(
                *world.get::<Transform>(entity).unwrap(),
                Transform::from_xy(1., 20.)
            );
        }
    }
}

#[test]
fn write_only_journal_charges_real_inverse_storage_and_reports_unavailable() {
    #[derive(nara_ecs::Component, Schema)]
    #[schema(crate = "nara_reflect", id = "probe.Strings", version = 1)]
    struct Strings {
        values: Vec<String>,
    }
    for (count, size) in [(8, 1), (7, 16 * 1024 * 1024)] {
        let mut f = Fixture::new(Default::default());
        let paths: Vec<ComponentFieldPath> = (0..count)
            .map(|i| format!("values[{i}]").parse().unwrap())
            .collect();
        f.app
            .register_runtime_access::<Strings>(RuntimeComponentPermissions::write_fields(
                paths.clone(),
            ))
            .unwrap();
        let world = f.app.world_mut().unwrap();
        let e = resolve(world, f.target).unwrap();
        world.entity_mut(e).insert(Strings {
            values: vec!["z".repeat(size); count],
        });
        let ops = paths
            .into_iter()
            .map(|path| FencedWrite {
                operation: RuntimeOp::WriteField {
                    target: f.target,
                    component: ComponentTypeId::new(Strings::COMPONENT_ID),
                    path,
                    value: ComponentValue::String("n".into()),
                },
                expected_value: None,
                expected_field_version: None,
            })
            .collect();
        let receipt = f.receipt(f.atomic(1, ops));
        assert_eq!(receipt.committed_prefix, count as u32, "{receipt:?}");
        let key = receipt.key;
        let world = f.app.world_mut().unwrap();
        assert!(world.resource::<LiveSession>().journal_bytes <= JOURNAL_BYTES);
        let result = revert_live_bridge_operation(
            world,
            f.stamp,
            true,
            OperationKey { op_id: 2, ..key },
            key,
            Default::default(),
        );
        if size == 1 {
            assert_eq!(result.unwrap().reverted_fields, 8);
        } else {
            assert_eq!(result, Err(FieldRevertError::UndoUnavailable));
        }
        assert!(
            world
                .get::<Strings>(e)
                .unwrap()
                .values
                .iter()
                .all(|v| v == if size == 1 { "z" } else { "n" })
        );
    }
}

#[test]
fn direct_despawn_discards_the_live_address_version_history() {
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let first = fixture.batch(1, fixture.stamp.into(), vec![fixture.write(2.0, None)]);
    assert_eq!(fixture.receipt(first).committed_prefix, 1);
    let world = fixture.app.world_mut().unwrap();
    let entity = resolve(world, fixture.target).unwrap();
    assert_eq!(world.resource::<FieldVersions>().by_target.len(), 1);
    world.despawn(entity);
    assert!(world.resource::<FieldVersions>().by_target.is_empty());
}

#[test]
fn field_version_exhaustion_never_reopens_a_zero_version_fence() {
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let world = fixture.app.world_mut().unwrap();
    world.resource_mut::<FieldVersions>().count = JOURNAL_CAPACITY * wire::MAX_WIRE_OPERATIONS;
    let key = FieldVersionKey {
        target: fixture.target,
        component: ComponentTypeId::new(Transform::COMPONENT_ID),
        path: "translation.x".parse().unwrap(),
    };
    record_field_write(world, key.target, key.component.clone(), key.path.clone());
    assert_eq!(key.version(world), u64::MAX);
    for expected in [0, 1, u64::MAX] {
        assert!(matches!(
            key.check(world, Some(expected), None),
            Err(LiveWriteError::StaleFieldVersion)
        ));
    }
    assert!(world.resource::<FieldVersions>().by_target.is_empty());
}

#[test]
fn zero_receipt_windows_still_bound_caller_watermarks() {
    for limits in [
        LiveReceiptLimits {
            window_capacity: 0,
            ..Default::default()
        },
        LiveReceiptLimits {
            byte_budget: 1,
            ..Default::default()
        },
    ] {
        let mut fixture = Fixture::new(limits);
        let mut live = fixture
            .app
            .world_mut()
            .unwrap()
            .resource_mut::<LiveSession>();
        for op_id in 1..=10 {
            live.record_receipt(
                0,
                ReliableWriteReceipt {
                    key: OperationKey {
                        session_epoch: 72,
                        caller_id: 2,
                        op_id,
                        request_digest: [0; 32],
                    },
                    stamp: fixture.stamp,
                    committed_prefix: 0,
                    failed_op: None,
                    unattempted_suffix: 0,
                },
            );
        }
        assert!(live.receipts.is_empty());
        assert_eq!(live.callers, [(2, 10)]);
    }
}
