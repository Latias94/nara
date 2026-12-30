use super::*;
use crate::play::{FencedWrite, LiveFence, LiveSceneInstanceId, LiveWriteOp};
use nara_scene::bridge::RUNTIME_BRIDGE_PROTOCOL_VERSION;
use serde::Deserialize;

#[derive(Deserialize)]
struct BridgeRequest {
    reliable_write: BridgeBatch,
}

#[derive(Deserialize)]
struct BridgeBatch {
    key: OperationKey,
    payload: BridgePayload,
}

#[derive(Deserialize)]
struct BridgePayload {
    #[serde(rename = "fence")]
    _fence: serde::de::IgnoredAny,
    expected_revision: Option<u64>,
    operations: Vec<BridgeWrite>,
}

#[derive(Deserialize)]
struct BridgeWrite {
    operation: PackedOperation,
}

#[derive(Deserialize)]
struct BridgeEntityAddress {
    #[serde(rename = "instance")]
    _instance: LiveSceneInstanceId,
    entity: nara_core::EntityUuid,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum PackedOperation {
    WriteTransforms {
        targets: Vec<BridgeEntityAddress>,
        values: Vec<f32>,
    },
    WriteTransformsXy {
        targets: Vec<BridgeEntityAddress>,
        values: Vec<f32>,
    },
}

fn target(index: u16) -> LiveEntityAddress {
    LiveEntityAddress {
        instance: LiveSceneInstanceId(2),
        entity: format!("90b87da8-b82a-4a5f-90d0-ab6ea378{index:04x}")
            .parse()
            .unwrap(),
    }
}

fn payload(operations: Vec<LiveWriteOp>) -> ReliableWritePayload {
    ReliableWritePayload {
        fence: LiveFence::default(),
        expected_revision: None,
        operations: operations
            .into_iter()
            .map(|operation| FencedWrite {
                operation,
                expected_value: None,
                expected_field_version: None,
            })
            .collect(),
    }
}

#[test]
fn packed_writes_interoperate_with_live_v1_and_batch_v1_row_order() {
    assert_eq!(RUNTIME_BRIDGE_PROTOCOL_VERSION, 1);
    assert_eq!(PLAY_BRIDGE_PROTOCOL_VERSION, 1);
    let targets = vec![target(2), target(1)];
    let trs = vec![
        1.0, 2.0, 3.0, 0.0, 0.0, 0.0, 1.0, -2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 0.0, 1.0, 0.0, 0.0, 8.0,
        9.0, 10.0,
    ];
    let xy = vec![11.0, 12.0, 13.0, 14.0];
    let batch = ReliableWriteBatch::new(
        37,
        2,
        1,
        payload(vec![
            LiveWriteOp::WriteTransforms {
                targets: targets.clone(),
                values: trs.clone(),
            },
            LiveWriteOp::WriteTransformsXy {
                targets: targets.clone(),
                values: xy.clone(),
            },
        ]),
    )
    .unwrap();
    assert_eq!(batch.operation_count(), 2);
    let decoded: BridgeRequest = nara_reflect::runtime_wire::decode_json(&batch.encoded).unwrap();
    assert_eq!(
        decoded.reliable_write.key.session_epoch,
        batch.key().session_epoch
    );
    assert_eq!(decoded.reliable_write.payload.operations.len(), 2);
    assert_eq!(
        decoded.reliable_write.key.request_digest,
        batch.key().request_digest
    );
    assert!(decoded.reliable_write.payload.expected_revision.is_none());
    for (operation, expected_values) in decoded
        .reliable_write
        .payload
        .operations
        .iter()
        .zip([trs, xy])
    {
        let (actual_targets, actual_values) = match &operation.operation {
            PackedOperation::WriteTransforms { targets, values }
            | PackedOperation::WriteTransformsXy { targets, values } => (targets, values),
        };
        assert_eq!(
            actual_targets
                .iter()
                .map(|target| target.entity)
                .collect::<Vec<_>>(),
            targets
                .iter()
                .map(|target| target.entity)
                .collect::<Vec<_>>()
        );
        assert_eq!(actual_values, &expected_values);
    }
    assert!(matches!(
        decoded.reliable_write.payload.operations[0].operation,
        PackedOperation::WriteTransforms { .. }
    ));
    assert!(matches!(
        decoded.reliable_write.payload.operations[1].operation,
        PackedOperation::WriteTransformsXy { .. }
    ));
}

#[test]
fn reliable_packed_requests_enforce_the_encoded_byte_budget() {
    let full = LiveWriteOp::WriteTransforms {
        targets: vec![target(1); 4096],
        values: vec![-f32::MAX; 4096 * 10],
    };
    let batch = ReliableWriteBatch::new(37, 2, 1, payload(vec![full.clone()])).unwrap();
    assert!(batch.encoded.len() <= MAX_REQUEST_BYTES);
    assert!(matches!(
        ReliableWriteBatch::new(37, 2, 2, payload(vec![full.clone(), full])),
        Err(LiveRequestError::InvalidRequest)
    ));
    let xy = LiveWriteOp::WriteTransformsXy {
        targets: vec![target(1); 4096],
        values: vec![-f32::MAX; 4096 * 2],
    };
    let batch = ReliableWriteBatch::new(37, 2, 3, payload(vec![xy])).unwrap();
    assert!(batch.encoded.len() <= MAX_REQUEST_BYTES);
    assert!(matches!(
        ReliableWriteBatch::new(37, 2, 4, payload(Vec::new())),
        Err(LiveRequestError::InvalidRequest)
    ));
}
