use super::*;
use serde_json::json;

fn entity(value: u128) -> EntityUuid {
    EntityUuid::try_from_uuid(uuid::Uuid::from_u128(value)).unwrap()
}

fn proposal() -> SubmitProposalWire {
    let target = entity(1);
    let other = entity(2);
    SubmitProposalWire {
        proposal_id: "prop-01".to_owned(),
        document_id: DocumentId::try_from_uuid(uuid::Uuid::from_u128(6)).unwrap(),
        base_scene_rev: "scene-rev".to_owned(),
        expected_entity_revs: BTreeMap::from([(target, "a".to_owned()), (other, "b".to_owned())]),
        spatial_read_revs: BTreeMap::from([(target, "a".to_owned()), (entity(3), "c".to_owned())]),
        ops: vec![
            ProposalOpWire::SetField {
                entity: target,
                component: "game.Door".to_owned(),
                field_path: "open".to_owned(),
                value_ron: "true".to_owned(),
            },
            ProposalOpWire::SetTransform {
                entity: target,
                translation: Vec3::new(0.0, 2.0, 3.0),
                rotation: Quat::IDENTITY,
                scale: Vec3::ONE,
            },
            ProposalOpWire::CreateEntity {
                entity: other,
                parent: Some(target),
                name: Some("lamp".to_owned()),
                components_ron: BTreeMap::from([
                    ("game.Light".to_owned(), "(on:true)".to_owned()),
                    ("game.Tags".to_owned(), "[]".to_owned()),
                ]),
            },
            ProposalOpWire::DeleteEntity { entity: entity(3) },
            ProposalOpWire::PatchBitmask {
                entity: target,
                component: "nara.RenderLayers".to_owned(),
                field_path: "bits".to_owned(),
                set_bits: vec![2],
                clear_bits: vec![0],
            },
            ProposalOpWire::PatchSet {
                entity: target,
                component: "game.Tags".to_owned(),
                field_path: "labels".to_owned(),
                add: vec!["lit".to_owned()],
                remove: vec!["dark".to_owned()],
            },
        ],
        verify_badges: Some(VerifyBadgesWire {
            verified_scene_rev: Some("scene-rev".to_owned()),
            navmesh_reachable: Some(true),
            floating_count: Some(0),
            penetration_count: Some(0),
            draw_call_delta: Some(1),
        }),
        summary: Some("place lamp".to_owned()),
    }
}

fn round_trip<T>(value: &T) -> String
where
    T: serde::Serialize + serde::de::DeserializeOwned + std::fmt::Debug + PartialEq,
{
    let encoded = serde_json::to_string(value).unwrap();
    assert_eq!(&serde_json::from_str::<T>(&encoded).unwrap(), value);
    encoded
}

#[test]
fn endpoint_transports_and_both_handshake_frames_round_trip() {
    for transport in [
        EditorIpcTransport::UnixSocket {
            path: "nara-test.sock".to_owned(),
        },
        EditorIpcTransport::LoopbackTcp { port: 4242 },
    ] {
        round_trip(&EditorIpcEndpointRecord {
            protocol_version: EDITOR_IPC_PROTOCOL_VERSION,
            workspace_hash: "00".repeat(32),
            owner_nonce: "owner-a".to_owned(),
            boot_epoch: 7,
            transport,
        });
    }
    let handshake = EditorIpcHandshake {
        protocol_version: EDITOR_IPC_PROTOCOL_VERSION,
        workspace_hash: "00".repeat(32),
        owner_nonce: "owner-a".to_owned(),
        boot_epoch: 7,
        half_token_hex: "ab".repeat(16),
    };
    round_trip(&handshake);
    round_trip(&EditorIpcHandshakeAck {
        protocol_version: handshake.protocol_version,
        workspace_hash: handshake.workspace_hash,
        owner_nonce: handshake.owner_nonce,
        boot_epoch: handshake.boot_epoch,
        half_token_hex: "cd".repeat(16),
    });
}

#[test]
fn requests_and_proposal_operations_round_trip() {
    for request in [
        EditorControlRequest::Ping,
        EditorControlRequest::GetPlayStatus,
        EditorControlRequest::SubmitProposal {
            proposal: proposal(),
        },
        EditorControlRequest::GetProposalStatus {
            proposal_id: "prop-01".to_owned(),
        },
    ] {
        round_trip(&EditorControlEnvelope {
            request_id: 11,
            request,
        });
    }
}

#[test]
fn transform_proposal_uses_the_v1_wire_tag_and_trs_fields() {
    let proposal = proposal();
    let target = entity(1);
    let mut value = serde_json::to_value(&proposal.ops[1]).unwrap();
    assert_eq!(
        value,
        json!({
            "op": "set_transform",
            "entity": target,
            "translation": [0.0, 2.0, 3.0],
            "rotation": [0.0, 0.0, 0.0, 1.0],
            "scale": [1.0, 1.0, 1.0],
        })
    );
    // The unified operation has no dimension-specific variants.
    let op = value["op"].as_str().unwrap().to_owned();
    for dimensions in 1..=4 {
        value["op"] = json!(format!("{op}{dimensions}d"));
        assert!(serde_json::from_value::<ProposalOpWire>(value.clone()).is_err());
    }
}

#[test]
fn live_snapshot_read_round_trips_all_fence_checks() {
    let request = EditorControlEnvelope {
        request_id: 5,
        request: EditorControlRequest::ReadLiveSnapshot {
            expected_play_epoch: Some(7),
            expected_control_gen: Some(3),
            expected_fixed_tick: Some(15),
            expected_sample_phase: Some(PlaySamplePhaseWire::PostFixed),
            max_bytes: MAX_LIVE_SNAPSHOT_BYTES,
        },
    };
    let encoded = round_trip(&request);
    assert!(encoded.contains(r#""expected_sample_phase":"post_fixed""#));
    let no_fence = r#"{"type":"read_live_snapshot","max_bytes":200}"#;
    assert_eq!(
        serde_json::from_str::<EditorControlRequest>(no_fence).unwrap(),
        EditorControlRequest::ReadLiveSnapshot {
            expected_play_epoch: None,
            expected_control_gen: None,
            expected_fixed_tick: None,
            expected_sample_phase: None,
            max_bytes: 200,
        },
    );
}

#[test]
fn replies_and_their_typed_variants_round_trip() {
    let reply = |response| {
        round_trip(&EditorControlReply {
            request_id: 5,
            response,
        })
    };
    reply(EditorControlResponse::Pong {
        boot_epoch: 9,
        protocol_version: EDITOR_IPC_PROTOCOL_VERSION,
    });
    reply(EditorControlResponse::PlayStatus {
        active: false,
        fence: None,
    });
    for (sample_phase, tag) in [
        (PlaySamplePhaseWire::PreFixed, "pre_fixed"),
        (PlaySamplePhaseWire::PostFixed, "post_fixed"),
        (PlaySamplePhaseWire::Paused, "paused"),
        (PlaySamplePhaseWire::PostPresent, "post_present"),
    ] {
        assert_eq!(round_trip(&sample_phase), format!("\"{tag}\""));
        let fence = PlayEpochFence {
            session_epoch: 7,
            control_gen: 3,
            fixed_tick: 15,
            sample_phase,
        };
        reply(EditorControlResponse::PlayStatus {
            active: true,
            fence: Some(fence),
        });
        reply(EditorControlResponse::LiveSnapshot {
            fence,
            payload_json: "{}".to_owned(),
        });
    }
    for (state, tag) in [
        (ProposalStateWire::Pending, "pending"),
        (ProposalStateWire::DeferredByLease, "deferred_by_lease"),
        (ProposalStateWire::AutoMergeable, "auto_mergeable"),
        (ProposalStateWire::Conflict, "conflict"),
        (ProposalStateWire::Accepted, "accepted"),
        (ProposalStateWire::Rejected, "rejected"),
        (ProposalStateWire::Stale, "stale"),
    ] {
        assert_eq!(round_trip(&state), format!("\"{tag}\""));
        reply(EditorControlResponse::ProposalStatus {
            proposal_id: "prop-01".to_owned(),
            state,
            conflict_entities: vec![entity(1)],
            message: Some("latest status".to_owned()),
        });
    }
    for (code, tag) in [
        (EditorIpcErrorCode::ProtocolMismatch, "protocol_mismatch"),
        (EditorIpcErrorCode::AuthFailed, "auth_failed"),
        (EditorIpcErrorCode::InvalidFrame, "invalid_frame"),
        (EditorIpcErrorCode::PayloadTooLarge, "payload_too_large"),
        (EditorIpcErrorCode::InvalidRequest, "invalid_request"),
        (EditorIpcErrorCode::NotFound, "not_found"),
        (EditorIpcErrorCode::Conflict, "conflict"),
        (EditorIpcErrorCode::PlayInactive, "play_inactive"),
        (EditorIpcErrorCode::FenceMismatch, "fence_mismatch"),
        (EditorIpcErrorCode::UnknownOutcome, "unknown_outcome"),
        (EditorIpcErrorCode::Internal, "internal"),
    ] {
        let encoded = reply(EditorControlResponse::Error {
            code,
            message: "error".to_owned(),
        });
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&encoded).unwrap()["response"]["code"],
            tag
        );
    }
}

#[test]
fn decisions_round_trip_as_local_review_data() {
    let proposal_id = "prop-01".to_owned();
    for decision in [
        ProposalDecisionWire::AcceptAll {
            proposal_id: proposal_id.clone(),
        },
        ProposalDecisionWire::AcceptSubset {
            proposal_id: proposal_id.clone(),
            accepted_entities: vec![entity(1)],
        },
        ProposalDecisionWire::PromoteToGizmo {
            proposal_id: proposal_id.clone(),
            entity: entity(1),
        },
        ProposalDecisionWire::Reject { proposal_id },
    ] {
        let encoded = round_trip(&decision);
        assert!(serde_json::from_str::<EditorControlRequest>(&encoded).is_err());
    }
}

#[test]
fn digest_is_stable_across_round_trip_map_order_and_signed_zero() {
    let original = proposal();
    let digest = original.canonical_digest();
    assert_eq!(
        digest,
        "95964bed09cb93ef369462d95b7c7148a43e22489f4f5b1fd2e0dd22c17291fc"
    );
    let mut reordered: SubmitProposalWire = serde_json::from_str(&round_trip(&original)).unwrap();
    reordered.expected_entity_revs = original
        .expected_entity_revs
        .iter()
        .rev()
        .map(|(&id, rev)| (id, rev.clone()))
        .collect();
    reordered.spatial_read_revs = original
        .spatial_read_revs
        .iter()
        .rev()
        .map(|(&id, rev)| (id, rev.clone()))
        .collect();
    let ProposalOpWire::SetTransform { translation, .. } = &mut reordered.ops[1] else {
        panic!("expected a transform in the fixture");
    };
    translation.x = -0.0;
    reordered.proposal_id = "another-key".to_owned();
    assert_eq!(reordered.canonical_digest(), digest);
    reordered.ops.swap(0, 1);
    assert_ne!(reordered.canonical_digest(), digest);
}

#[test]
fn digest_covers_proposal_payload_fields() {
    let original = proposal();
    let digest = original.canonical_digest();
    let value = serde_json::to_value(&original).unwrap();
    let other = entity(8);
    for (path, replacement) in [
        ("/document_id", json!(other)),
        ("/base_scene_rev", json!("new-scene")),
        (
            "/expected_entity_revs",
            json!({ (entity(1).to_string()): "a", (entity(2).to_string()): "new" }),
        ),
        (
            "/spatial_read_revs",
            json!({ (entity(1).to_string()): "a", (entity(3).to_string()): "new" }),
        ),
        ("/ops/0/entity", json!(other)),
        ("/ops/0/component", json!("game.Window")),
        ("/ops/0/field_path", json!("locked")),
        ("/ops/0/value_ron", json!("false")),
        ("/ops/1/entity", json!(other)),
        ("/ops/1/translation/0", json!(1.0)),
        ("/ops/1/rotation/3", json!(0.9)),
        ("/ops/1/scale/2", json!(2.0)),
        ("/ops/2/entity", json!(other)),
        ("/ops/2/parent", json!(null)),
        ("/ops/2/name", json!(null)),
        ("/ops/2/components_ron/game.Light", json!("(on:false)")),
        ("/ops/3/entity", json!(other)),
        ("/ops/4/entity", json!(other)),
        ("/ops/4/component", json!("game.Mask")),
        ("/ops/4/field_path", json!("other_bits")),
        ("/ops/4/set_bits/0", json!(3)),
        ("/ops/4/clear_bits/0", json!(1)),
        ("/ops/5/entity", json!(other)),
        ("/ops/5/component", json!("game.Flags")),
        ("/ops/5/field_path", json!("names")),
        ("/ops/5/add/0", json!("bright")),
        ("/ops/5/remove/0", json!("dim")),
        ("/summary", json!(null)),
        ("/verify_badges", json!(null)),
        ("/verify_badges/verified_scene_rev", json!("new-scene")),
        ("/verify_badges/navmesh_reachable", json!(false)),
        ("/verify_badges/floating_count", json!(1)),
        ("/verify_badges/penetration_count", json!(1)),
        ("/verify_badges/draw_call_delta", json!(-1)),
    ] {
        let mut changed = value.clone();
        *changed.pointer_mut(path).unwrap() = replacement;
        let changed: SubmitProposalWire = serde_json::from_value(changed).unwrap();
        assert_ne!(changed.canonical_digest(), digest, "{path}");
    }
}

#[test]
fn proposal_size_bounds_use_utf8_bytes_and_one_revision_budget() {
    use EditorIpcErrorCode::{InvalidRequest, PayloadTooLarge};

    let mut proposal = proposal();
    proposal.proposal_id.clear();
    assert_eq!(proposal.validate_bounds(), Err(InvalidRequest));
    proposal.proposal_id = "é".repeat(MAX_PROPOSAL_ID_BYTES / 2);
    assert_eq!(proposal.validate_bounds(), Ok(()));
    proposal.proposal_id.push('a');
    assert_eq!(proposal.validate_bounds(), Err(PayloadTooLarge));
    proposal.proposal_id.pop();

    proposal.ops.resize(
        MAX_PROPOSAL_OPS,
        ProposalOpWire::DeleteEntity { entity: entity(1) },
    );
    assert_eq!(proposal.validate_bounds(), Ok(()));
    proposal
        .ops
        .push(ProposalOpWire::DeleteEntity { entity: entity(1) });
    assert_eq!(proposal.validate_bounds(), Err(PayloadTooLarge));
    proposal.ops.pop();

    proposal.expected_entity_revs = (1..=(MAX_PROPOSAL_ENTITY_REVS as u128 - 1))
        .map(|id| (entity(id), "rev".to_owned()))
        .collect();
    proposal.spatial_read_revs = BTreeMap::from([(entity(1), "rev".to_owned())]);
    assert_eq!(proposal.validate_bounds(), Ok(()));
    proposal
        .spatial_read_revs
        .insert(entity(2), "rev".to_owned());
    assert_eq!(proposal.validate_bounds(), Err(PayloadTooLarge));
}

#[test]
fn all_transform_fields_must_be_finite() {
    let mut proposal = proposal();
    for (translation, rotation, scale) in [
        (Vec3::splat(f32::NAN), Quat::IDENTITY, Vec3::ONE),
        (
            Vec3::ZERO,
            Quat::from_xyzw(0.0, 0.0, f32::INFINITY, 1.0),
            Vec3::ONE,
        ),
        (Vec3::ZERO, Quat::IDENTITY, Vec3::splat(f32::NEG_INFINITY)),
    ] {
        proposal.ops[1] = ProposalOpWire::SetTransform {
            entity: entity(1),
            translation,
            rotation,
            scale,
        };
        assert_eq!(
            proposal.validate_bounds(),
            Err(EditorIpcErrorCode::InvalidRequest)
        );
    }
}

#[test]
fn transform_requires_unit_rotation_and_allows_signed_or_zero_scale() {
    let mut proposal = proposal();
    for (rotation, expected) in [
        (
            Quat::from_xyzw(0.0, 0.0, 0.0, 0.0),
            Err(EditorIpcErrorCode::InvalidRequest),
        ),
        (
            Quat::from_xyzw(0.0, 0.0, 0.0, 2.0),
            Err(EditorIpcErrorCode::InvalidRequest),
        ),
        (-Quat::from_rotation_y(0.7), Ok(())),
    ] {
        proposal.ops[1] = ProposalOpWire::SetTransform {
            entity: entity(1),
            translation: Vec3::new(1.0, 2.0, 3.0),
            rotation,
            scale: Vec3::new(0.0, -2.0, 3.0),
        };
        assert_eq!(proposal.validate_bounds(), expected);
    }
}

#[test]
fn blake3_matches_reference_at_block_and_tree_boundaries() {
    for (len, expected) in [
        (
            0,
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
        ),
        (
            64,
            "4eed7141ea4a5cd4b788606bd23f46e212af9cacebacdc7d1f4c6dc7f2511b98",
        ),
        (
            65,
            "de1e5fa0be70df6d2be8fffd0e99ceaa8eb6e8c93a63f2d8d1c30ecb6b263dee",
        ),
        (
            1024,
            "42214739f095a406f3fc83deb889744ac00df831c10daa55189b5d121c855af7",
        ),
        (
            1025,
            "d00278ae47eb27b34faecf67b4fe263f82d5412916c1ffd97c8cb7fb814b8444",
        ),
        (
            2048,
            "e776b6028c7cd22a4d0ba182a8bf62205d2ef576467e838ed6f2529b85fba24a",
        ),
        (
            3073,
            "7124b49501012f81cc7f11ca069ec9226cecb8a2c850cfe644e327d22d3e1cd3",
        ),
    ] {
        let input: Vec<_> = (0..len).map(|i| (i % 251) as u8).collect();
        assert_eq!(
            blake3::hash(&input).to_hex().as_str(),
            expected,
            "input length {len}"
        );
    }
}

#[cfg(any(unix, windows))]
#[test]
fn host_and_client_runtime_dir_helpers_agree_on_env_and_validation() {
    use std::path::Path;

    assert_eq!(EDITOR_IPC_DIR_ENV, nara_core::paths::EDITOR_IPC_DIR_ENV);
    assert_eq!(
        Some(default_host_runtime_dir()),
        nara_core::paths::editor_ipc_dir()
    );
    assert!(default_host_runtime_dir().is_absolute());
    assert_eq!(explicit_client_runtime_dir(Some(Path::new(""))), None);
    assert_eq!(
        explicit_client_runtime_dir(Some(Path::new("relative/ipc"))),
        Some(std::path::PathBuf::from("relative/ipc"))
    );
    let temp = std::env::temp_dir();
    assert_eq!(explicit_client_runtime_dir(Some(&temp)), Some(temp.clone()));
    assert_eq!(
        resolve_host_runtime_dir(
            Some(std::path::PathBuf::from("relative/ipc")),
            Some(temp.clone()),
        ),
        std::path::PathBuf::from("relative/ipc")
    );
    assert_eq!(resolve_host_runtime_dir(None, Some(temp.clone())), temp);
}
