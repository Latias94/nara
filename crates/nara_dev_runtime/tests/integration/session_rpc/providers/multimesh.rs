use super::*;
use PatchOutcomeStatus as Status;
use nara_core::{Affine3A, Mat4, Vec4};
use nara_render_data::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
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
    assert_eq!(
        rows.data["items"][0]["multi_mesh"],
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
                    ..other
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
    let undo = PatchOp::FieldRevert {
        key: key(5),
        target_operation: key(1),
        fence: Default::default(),
    };
    assert_eq!(patch(&mut s, undo.clone()).status, Status::Reverted);
    assert_eq!(patch(&mut s, undo).status, Status::Recorded);
    s.mutate(|w| {
        assert_eq!(
            w.get::<MultiMesh3d>(eb).unwrap().instances.as_slice(),
            initial
        )
    });
}
