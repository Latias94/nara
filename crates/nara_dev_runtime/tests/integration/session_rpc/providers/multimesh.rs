use super::*;
use PatchOutcomeStatus as Status;
use nara_core::{Affine3A, Mat4, Vec4};
use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
use nara_scene::{
    LiveEntityAddress, SceneAsset, SceneManager, ScenePlugin, instantiate_scene_asset_sync,
};

fn patch(s: &mut Session, op: PatchOp) -> PatchResponse {
    let Response::Patch(r) = s.rpc(Request::Patch(PatchRequest {
        lease_id: s.lease,
        op,
    })) else {
        panic!()
    };
    r
}

#[test]
fn additive_instances_pick_patch_replay_and_revert() {
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        nara_asset::AssetPlugin,
        ScenePlugin,
    ))
    .unwrap();
    app.register_runtime_access::<Transform>(RuntimeComponentPermissions::read_write())
        .unwrap();
    let (entity, bytes) = scene_bytes();
    let scene = SceneAsset::from_cooked(bytes).unwrap();
    let w = app.world_mut().unwrap();
    w.spawn((Camera::pbr_3d(), Transform::from_translation(Vec3::Z * 5.)));
    let mesh = nara_asset::model::MeshAsset::new(
        vec![Vec3::new(-1., -1., 0.), Vec3::new(1., -1., 0.), Vec3::Y],
        vec![0, 1, 2],
        Default::default(),
    )
    .unwrap();
    let initial = (0..4)
        .map(|i| MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::X * ((i - 3) * 3) as f32),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let records = MultiMesh3dInstances::new(initial.clone()).unwrap();
    let [(a, ea), (b, eb)] = [20., 0.].map(|x| {
        let instance = instantiate_scene_asset_sync(
            w,
            "9f3ee4cf-9ec6-4b17-b32d-daa4b8d42a5b".parse().unwrap(),
            &scene,
            Default::default(),
        )
        .unwrap()
        .instance;
        let e = w
            .resource::<SceneManager>()
            .resolve_live_entity(w, LiveEntityAddress { instance, entity })
            .unwrap();
        w.entity_mut(e).insert((
            MultiMesh3d::from_mesh(mesh.clone(), records.clone()),
            Transform::from_translation(Vec3::X * x),
            nara_picking::Pickable3d::Triangles,
        ));
        (instance, e)
    });
    assert_ne!(a, b);
    // Foreground clone has matching metadata but is neither managed nor pickable.
    let foreground = w
        .spawn((
            nara_scene::SceneMember(b),
            nara_scene::EntityIdentity(entity),
            MultiMesh3d::from_mesh(mesh, records.clone()),
            Transform::from_translation(Vec3::Z),
        ))
        .id();
    nara_scene::spatial::register_spatial(w);
    w.run_system_cached(nara_scene::spatial::propagate_spatial)
        .unwrap();
    let ray = nara_core::Ray3d::new(Vec3::Z * 5., Vec3::NEG_Z).unwrap();
    let pointer = nara_ecs::bevy_ecs::system::SystemState::<nara_picking::RayPickQuery3d>::new(w)
        .get(w)
        .unwrap()
        .cast(ray, Default::default())
        .unwrap();
    assert_eq!(pointer.entity, eb);
    let blocker = nara_picking::picking3d::cast_multi_mesh_occluder_3d(
        w,
        foreground,
        Affine3A::from_translation(Vec3::Z),
        ray,
        pointer.distance,
    )
    .unwrap();
    assert!(blocker.distance < pointer.distance);
    let mut s = Session::start(app);
    let picked = s.observe(
        ObserveView::Pick,
        ObserveFilter {
            pick_screen_pos: Some([640., 360.]),
            ..Default::default()
        },
    );
    let stamp = picked.stamp;
    let target: MultiMeshInstanceAddress =
        serde_json::from_value(picked.data["hits"][0]["instance_address"].clone()).unwrap();
    assert_eq!(Some(target.instance_index as usize), pointer.instance_index);
    assert_eq!(Some(target.instance_revision), pointer.instance_revision);
    assert_eq!(
        target,
        MultiMeshInstanceAddress {
            session_epoch: stamp.session_epoch,
            scene_instance: b.raw(),
            entity_uuid: entity.to_string(),
            instance_index: 3,
            instance_revision: records.revision()
        }
    );
    let rows = s.observe(
        ObserveView::Entities,
        ObserveFilter {
            scene_instance: Some(b.raw()),
            ..Default::default()
        },
    );
    let items = rows.data["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let managed = items
        .iter()
        .find(|v| v["identity_verified"] == true)
        .unwrap();
    let clone = items
        .iter()
        .find(|v| v["identity_verified"] == false)
        .unwrap();
    assert_ne!(managed["entity"], clone["entity"]);
    assert!(clone["multi_mesh"]["scene_instance"].is_null());
    assert!(clone["multi_mesh"]["entity_uuid"].is_null());
    assert_eq!(
        managed["multi_mesh"],
        json!({"entity_uuid":entity.to_string(),"scene_instance":b.raw(),"instance_count":4,"instance_revision":records.revision()})
    );
    let key = |op_id| PatchOperationKey {
        session_epoch: stamp.session_epoch,
        caller_id: 7,
        op_id,
        request_digest: None,
    };
    let changed = MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::Y),
        color: Vec4::X,
        custom: Vec4::Y,
        ..Default::default()
    };
    let write = |id, target| PatchOp::MultiMeshWrite {
        key: key(id),
        fence: Default::default(),
        target,
        transform: Some(Mat4::from(changed.transform).to_cols_array()),
        color: Some(changed.color.to_array()),
        custom: Some(changed.custom.to_array()),
    };
    assert_eq!(
        patch(&mut s, write(0, target.clone())).status,
        Status::NotFoundOrExpired
    );
    let mut wrong_digest = write(1, target.clone());
    if let PatchOp::MultiMeshWrite { key, .. } = &mut wrong_digest {
        key.request_digest = Some([0; 32]);
    }
    assert_eq!(patch(&mut s, wrong_digest).status, Status::DigestMismatch);
    let mut wrong_tick = write(1, target.clone());
    if let PatchOp::MultiMeshWrite { fence, .. } = &mut wrong_tick {
        fence.fixed_tick = Some(stamp.fixed_tick + 1);
    }
    assert_eq!(patch(&mut s, wrong_tick).status, Status::Rejected);
    let mut invalid = write(1, target.clone());
    if let PatchOp::MultiMeshWrite { transform, .. } = &mut invalid {
        *transform = Some([0.; 16]);
    }
    assert_eq!(patch(&mut s, invalid).status, Status::Rejected);
    let mut op = write(1, target.clone());
    let digest = op.digest().unwrap();
    if let PatchOp::MultiMeshWrite { key, .. } = &mut op {
        key.request_digest = Some(digest);
    }
    let r = patch(&mut s, op.clone());
    assert_eq!(r.status, Status::Applied, "{r:?}");
    assert_eq!(r.committed_prefix, 1);
    assert_eq!(r.field_versions[0].path, "instances[3]");
    assert_eq!(r.field_versions[0].scene_instance, Some(b.raw()));
    let revision = r.field_versions[0].field_version;
    assert_ne!(revision, records.revision());
    assert_eq!(patch(&mut s, op).status, Status::Recorded);
    assert_eq!(
        patch(&mut s, PatchOp::LookupOp { key: key(1) }).field_versions,
        r.field_versions
    );
    let other = MultiMeshInstanceAddress {
        scene_instance: a.raw(),
        ..target.clone()
    };
    assert_eq!(
        patch(&mut s, write(1, other.clone())).status,
        Status::DigestMismatch
    );
    let stale = patch(&mut s, write(2, target.clone()));
    assert_eq!(stale.status, Status::StaleRevision);
    assert_eq!(stale.committed_prefix, 0);
    assert!(stale.error.unwrap().contains(&format!(
        "expected {}, actual {revision}",
        records.revision()
    )));
    assert_eq!(
        patch(
            &mut s,
            write(
                3,
                MultiMeshInstanceAddress {
                    session_epoch: stamp.session_epoch + 1,
                    ..target
                }
            )
        )
        .status,
        Status::SessionMismatch
    );
    assert_eq!(
        patch(
            &mut s,
            write(
                4,
                MultiMeshInstanceAddress {
                    instance_index: 4,
                    ..other.clone()
                }
            )
        )
        .status,
        Status::Rejected
    );
    s.mutate(|w| {
        assert_eq!(
            w.get::<MultiMesh3d>(ea).unwrap().instances.as_slice(),
            initial
        );
        let mut expected = initial.clone();
        expected[3] = changed;
        assert_eq!(
            w.get::<MultiMesh3d>(eb).unwrap().instances.as_slice(),
            expected
        );
    });
    let revert = |id, original| PatchOp::FieldRevert {
        key: key(id),
        target_operation: key(original),
        fence: Default::default(),
    };
    let undo = revert(5, 1);
    let reverted = patch(&mut s, undo.clone());
    assert_eq!(reverted.status, Status::Reverted);
    assert_eq!(reverted.field_versions[0].scene_instance, Some(b.raw()));
    let replay = patch(&mut s, undo);
    assert_eq!(replay.status, Status::Reverted);
    assert_eq!(replay.stamp.control_gen, reverted.stamp.control_gen);
    s.mutate(|w| {
        assert_eq!(
            w.get::<MultiMesh3d>(eb).unwrap().instances.as_slice(),
            initial
        )
    });
    assert_eq!(patch(&mut s, revert(6, 1)).status, Status::AlreadyReverted);
    let applied = patch(&mut s, write(7, other.clone()));
    assert_eq!(applied.field_versions[0].scene_instance, Some(a.raw()));
    let second = MultiMeshInstanceAddress {
        instance_revision: applied.field_versions[0].field_version,
        ..other
    };
    let no_op = patch(&mut s, write(8, second.clone()));
    assert_eq!(no_op.field_versions, applied.field_versions);
    assert_eq!(
        patch(&mut s, revert(6, 8)).status,
        Status::NotFoundOrExpired
    );
    for _ in 0..2 {
        let result = patch(&mut s, revert(9, 8));
        assert_eq!(result.status, Status::Reverted);
        assert_eq!(result.field_versions, no_op.field_versions);
    }
    assert_eq!(patch(&mut s, revert(10, 8)).status, Status::AlreadyReverted);
    assert_eq!(
        patch(&mut s, PatchOp::LookupOp { key: key(8) }).field_versions,
        no_op.field_versions
    );
    let field = |id| PatchOp::FieldWrite {
        key: key(id),
        fence: Default::default(),
        expected_revision: None,
        atomicity: PatchAtomicity::AllOrNothing,
        edits: vec![PatchFieldEdit {
            scene_instance: Some(a.raw()),
            entity: entity.to_string(),
            component: Transform::COMPONENT_ID.into(),
            path: "translation.x".into(),
            value: json!(5.0),
            expected_value: None,
            expected_field_version: None,
        }],
    };
    assert_eq!(patch(&mut s, field(6)).status, Status::NotFoundOrExpired);
    assert_eq!(patch(&mut s, field(12)).status, Status::Applied);
    assert_eq!(
        patch(&mut s, write(11, second.clone())).status,
        Status::NotFoundOrExpired
    );
    assert_eq!(
        patch(&mut s, write(8, second.clone())).status,
        Status::Recorded
    );
    for id in 13..=270 {
        assert_eq!(
            patch(&mut s, write(id, second.clone())).status,
            Status::Applied
        );
    }
    let mut reuse = write(1, second);
    if let PatchOp::MultiMeshWrite { color, .. } = &mut reuse {
        *color = Some(Vec4::Z.to_array());
    }
    assert_eq!(patch(&mut s, reuse).status, Status::NotFoundOrExpired);
    assert_eq!(
        patch(&mut s, PatchOp::LookupOp { key: key(1) }).status,
        Status::NotFoundOrExpired
    );
    assert_eq!(patch(&mut s, revert(271, 1)).status, Status::Expired);
    s.mutate(|w| {
        assert_eq!(
            w.get::<MultiMesh3d>(ea).unwrap().instances.as_slice()[3],
            changed
        )
    });
}
