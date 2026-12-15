use nara_app::App;
use nara_asset::AssetPlugin;
use nara_reflect::{
    ComponentRegistryPlugin, RegisterRuntimeAccess, RuntimeActionId, RuntimeComponentPermissions,
    Schema,
    runtime_wire::{decode_json, encode_json},
};

use crate::{SceneAsset, ScenePlugin, spatial::Transform2d, switch_scene_asset_sync};

use super::*;

struct Fixture {
    app: App,
    target: LiveEntityAddress,
    stamp: LiveSampleStamp,
}

impl Fixture {
    fn new(receipt_limits: LiveReceiptLimits) -> Self {
        let mut app = App::new();
        app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
            .unwrap();
        let entity: nara_core::EntityUuid = "b77b1875-a263-4fd1-b493-c73b4c69104a".parse().unwrap();
        let asset = "9f3ee4cf-9ec6-4b17-b32d-daa4b8d42a5b".parse().unwrap();
        let mut bytes = b"NSCN\x01\x00\x00\x00".to_vec();
        bytes.extend(1_u32.to_le_bytes());
        bytes.extend(0_u32.to_le_bytes());
        bytes.extend(&blake3::hash(b"nara.nscn.schema-set.v1\0").as_bytes()[..16]);
        bytes.extend(0_u32.to_le_bytes());
        bytes.extend(0_u32.to_le_bytes());
        bytes.extend(entity.as_uuid().into_bytes());
        bytes.extend((-1_i32).to_le_bytes());
        bytes.extend([0; 8]);
        let cooked = SceneAsset::from_cooked(bytes).unwrap();
        let world = app.world_mut().unwrap();
        let instance = switch_scene_asset_sync(world, asset, &cooked).unwrap();
        let target = LiveEntityAddress { instance, entity };
        let live = resolve(world, target).unwrap();
        world
            .entity_mut(live)
            .insert(Transform2d::from_xy(1.0, 20.0));
        RuntimeBridgeSession::open_live(world, 72, RuntimeBridgeLimits::default(), receipt_limits)
            .unwrap();
        app.register_runtime_access::<Transform2d>(RuntimeComponentPermissions::read_write())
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
                component: ComponentTypeId::new(Transform2d::COMPONENT_ID),
                path: "translation.x".parse().unwrap(),
                value: ComponentValue::f64(value).unwrap(),
            },
            expected_value: expected.map(|value| ComponentValue::f64(value).unwrap()),
        }
    }

    fn batch(&self, id: u64, fence: LiveFence, operations: Vec<FencedWrite>) -> ReliableWriteBatch {
        let payload = ReliableWritePayload {
            fence,
            expected_revision: None,
            operations,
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

    fn receipt(&mut self, batch: ReliableWriteBatch) -> ReliableWriteReceipt {
        match self.send(LiveBridgeRequest::ReliableWrite(batch)) {
            LiveBridgeResponse::Receipt(receipt) => receipt,
            reply => panic!("expected receipt, got {reply:?}"),
        }
    }

    fn position(&mut self) -> f32 {
        let world = self.app.world_mut().unwrap();
        world
            .get::<Transform2d>(resolve(world, self.target).unwrap())
            .unwrap()
            .translation
            .x
    }
}

#[test]
fn discovers_grants_actions_caps_and_the_current_stamp_on_json() {
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    fixture.app.register_runtime_access::<super::super::Transform3d>(
        RuntimeComponentPermissions::default(),
    ).unwrap();
    let bytes = encode_json(&LiveBridgeRequest::DescribeCapabilities).unwrap();
    let reply =
        execute_live_bridge_json(fixture.app.world_mut().unwrap(), fixture.stamp, &bytes).unwrap();
    let LiveBridgeResponse::Capabilities(capabilities) = decode_json(&reply).unwrap() else {
        panic!("expected capabilities");
    };
    assert_eq!(capabilities.protocol_version, LIVE_BRIDGE_PROTOCOL_VERSION);
    assert_eq!(capabilities.stamp, fixture.stamp);
    assert_eq!(
        capabilities.main_scene.unwrap().instance,
        fixture.target.instance
    );
    assert_eq!(
        capabilities.components[0].component.as_str(),
        Transform2d::COMPONENT_ID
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
    let mut bytes = b"NSCN\x01\x00\x00\x00".to_vec();
    bytes.extend([0; 8]);
    bytes.extend(&blake3::hash(b"nara.nscn.schema-set.v1\0").as_bytes()[..16]);
    bytes.extend([0; 16]);
    let cooked = SceneAsset::from_cooked(bytes).unwrap();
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
        world.get_mut::<Transform2d>(entity).unwrap().translation.x = actual;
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
    assert!(!same_value(&packed(0.0), &packed(-0.0)));
    assert!(!same_value(&packed(-0.0), &packed(0.0)));
}

#[cfg(feature = "postcard")]
#[test]
fn postcard_bulk_digest_can_expand_past_the_json_transport_budget() {
    use crate::runtime::bridge::MAX_BULK_TRANSFORMS;
    use nara_reflect::runtime_wire::{decode_postcard_prefix, encode_postcard};
    let mut fixture = Fixture::new(LiveReceiptLimits::default());
    let write = FencedWrite {
        operation: RuntimeOp::WriteTransforms2d {
            targets: vec![fixture.target; MAX_BULK_TRANSFORMS as usize],
            values: vec![1.234_567_8e-30; 5 * MAX_BULK_TRANSFORMS as usize],
        },
        expected_value: None,
    };
    let request = LiveBridgeRequest::ReliableWrite(fixture.batch(
        1,
        fixture.stamp.into(),
        vec![write.clone(); 3],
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
                committed_prefix: 3,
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
