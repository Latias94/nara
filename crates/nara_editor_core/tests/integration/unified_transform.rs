use nara_core::{Affine3A, EntityUuid, Quat, Vec2, Vec3};
use nara_editor_core::{
    EditorCommand, EditorDocument, EditorError, EditorRegistry, EditorSession, EntityPreset,
    HierarchyModel,
};
use nara_reflect::{ComponentTypeId, Schema};
use nara_scene::{
    authoring::{SceneComponent, SceneDocument, SceneEntity, builtin_component_schemas},
    spatial::{OriginExempt, RenderOrder2d, Transform},
};

fn id(serial: u64) -> EntityUuid {
    format!("fc46193e-2e80-4a44-934a-{serial:012x}")
        .parse()
        .unwrap()
}

fn registry() -> EditorRegistry {
    EditorRegistry::new(builtin_component_schemas().unwrap(), Default::default()).unwrap()
}

fn session(rows: impl IntoIterator<Item = SceneEntity>) -> EditorSession {
    let mut scene = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    scene.entities.extend(rows);
    EditorSession::new(EditorDocument::new(scene).unwrap(), registry())
}

fn row(serial: u64, parent: Option<u64>, transform: Option<Transform>) -> SceneEntity {
    let mut row = SceneEntity::new(id(serial), format!("Actor {serial}"));
    row.parent = parent.map(id);
    if let Some(transform) = transform {
        row.set(&transform).unwrap();
    }
    row
}

fn set_component<T: Schema>(serial: u64, value: &T) -> EditorCommand {
    EditorCommand::SetComponent {
        entities: vec![id(serial)],
        component: ComponentTypeId::new(T::COMPONENT_ID),
        value: SceneComponent::known(
            T::type_schema().unwrap().version(),
            value.encode_component().unwrap(),
        ),
    }
}

fn assert_affine(actual: Affine3A, expected: Affine3A) {
    assert!(
        actual
            .to_cols_array()
            .into_iter()
            .zip(expected.to_cols_array())
            .all(|(actual, expected)| (actual - expected).abs() < 2e-4),
        "{actual:?} vs {expected:?}"
    );
}

#[test]
fn all_presets_use_one_transform_schema_and_independent_painter_order() {
    let center = Vec2::new(12.0, -4.0);
    let focus = Vec3::new(-3.0, 8.0, 17.0);
    for preset in [
        EntityPreset::Empty2d,
        EntityPreset::Sprite,
        EntityPreset::PointLight2d,
        EntityPreset::FlatCamera,
        EntityPreset::Empty3d,
        EntityPreset::Cube,
        EntityPreset::Sphere,
        EntityPreset::DirectionalLight,
        EntityPreset::PointLight,
        EntityPreset::PbrCamera,
    ] {
        let mut session = session([]);
        let command =
            EditorCommand::create_preset(id(1), "New entity", preset, center, focus).unwrap();
        assert!(session.apply(command).unwrap());
        let snapshot = session.authoring_snapshot();
        assert_eq!(snapshot.snapshot_version, 2);
        let entity = snapshot.entity(id(1)).unwrap();
        let expected = Transform::from_translation(if preset.is_spatial() {
            focus
        } else {
            center.extend(0.0)
        });
        assert_eq!(entity.local_transform, Some(expected));
        assert_eq!(entity.world_affine, Some(expected.affine()));
        assert_eq!(entity.local_render_order_2d, None);
        assert_eq!(entity.world_render_order_2d, None);
        assert!(session.undo().unwrap());
        assert!(session.document().scene().entities.is_empty());
        assert!(session.redo().unwrap());
        assert_eq!(session.authoring_snapshot(), snapshot);
        if matches!(preset, EntityPreset::FlatCamera | EntityPreset::PbrCamera) {
            use nara_scene::components::CameraSource;
            let folder = tempfile::tempdir().unwrap();
            let path = folder.path().join("camera.scene.ron");
            session.save_as(&path).unwrap();
            let reopened = EditorDocument::open(&path).unwrap();
            let expected = if preset.is_spatial() {
                CameraSource::pbr_3d()
            } else {
                CameraSource::flat_2d()
            };
            assert_eq!(
                reopened.scene().entities[0]
                    .typed::<CameraSource>()
                    .unwrap(),
                Some(expected)
            );
        }
    }
}

#[test]
fn reparenting_a_relay_preserves_mixed_world_affines_order_history_and_saved_source() {
    let original = Transform {
        translation: Vec3::new(3.0, 4.0, 9.0),
        rotation: Quat::from_rotation_y(0.4),
        scale: Vec3::splat(2.0),
    };
    let child_transform = Transform {
        translation: Vec3::new(2.0, -1.0, 5.0),
        rotation: Quat::from_rotation_z(0.3),
        scale: Vec3::new(-1.0, 3.0, 2.0),
    };
    let destination = Transform {
        translation: Vec3::new(-8.0, 6.0, 13.0),
        rotation: Quat::from_rotation_x(0.2),
        scale: Vec3::new(-1.5, 1.5, 1.5),
    };
    let mut parent = row(1, None, Some(original));
    parent
        .set(&RenderOrder2d {
            sub_order: 1.25,
            ..Default::default()
        })
        .unwrap();
    let mut relay = row(2, Some(1), None);
    relay
        .set(&RenderOrder2d {
            sub_order: 0.5,
            ..Default::default()
        })
        .unwrap();
    let order = RenderOrder2d {
        layer: 4,
        sub_order: 0.25,
        y_sort_offset: Some(2.5),
        sort_group: Some(9),
    };
    let mut child = row(3, Some(2), Some(child_transform));
    child.set(&order).unwrap();
    let grandchild = row(4, Some(3), Some(Transform::from_rotation_z(0.6)));
    let mut target = row(5, None, Some(destination));
    target
        .set(&RenderOrder2d {
            sub_order: 5.0,
            ..Default::default()
        })
        .unwrap();
    let mut session = session([parent, relay, child, grandchild, target]);
    let before = session.authoring_snapshot();
    assert!(
        Transform::try_from_affine(before.entity(id(4)).unwrap().world_affine.unwrap()).is_none()
    );
    assert!(
        session
            .apply(EditorCommand::Reparent {
                entities: vec![id(2)],
                parent: Some(id(5)),
            })
            .unwrap()
    );
    let after = session.authoring_snapshot();
    let relay = after.entity(id(2)).unwrap();
    assert_eq!(relay.local_transform, None);
    assert_eq!(relay.local_render_order_2d.unwrap().sub_order, -3.25);
    for entity in [id(3), id(4)] {
        assert_affine(
            after.entity(entity).unwrap().world_affine.unwrap(),
            before.entity(entity).unwrap().world_affine.unwrap(),
        );
    }
    let child = after.entity(id(3)).unwrap();
    assert_eq!(child.local_render_order_2d, Some(order));
    assert_eq!(child.world_render_order_2d.unwrap().sub_order, 2.0);
    let tree = HierarchyModel::default().rows(session.preview_scene());
    assert_eq!(
        tree.iter()
            .find(|entry| entry.entity == id(4))
            .unwrap()
            .depth,
        3
    );
    assert!(session.undo().unwrap());
    assert_eq!(session.authoring_snapshot(), before);
    assert!(!session.can_undo());
    assert!(session.redo().unwrap());
    assert_eq!(session.authoring_snapshot(), after);
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("mixed.scene.ron");
    session.save_as(&path).unwrap();
    let reopened = EditorSession::new(EditorDocument::open(&path).unwrap(), registry());
    assert_eq!(reopened.authoring_snapshot(), after);
}

#[test]
fn failed_reparents_roll_back_the_entire_batch_and_publish_no_history() {
    let mut child = row(1, None, Some(Transform::from_rotation_z(0.4)));
    child
        .set(&RenderOrder2d {
            sub_order: 0.75,
            ..Default::default()
        })
        .unwrap();
    let singular = row(
        2,
        None,
        Some(Transform::from_scale(Vec3::new(0.0, 1.0, 1.0))),
    );
    let shear = row(
        3,
        None,
        Some(Transform::from_scale(Vec3::new(2.0, 3.0, 4.0))),
    );
    let mut exempt = row(4, None, None);
    exempt.set(&OriginExempt).unwrap();
    let mut imprecise = row(5, None, None);
    imprecise
        .set(&RenderOrder2d {
            sub_order: 1e30,
            ..Default::default()
        })
        .unwrap();
    let descendant = row(6, Some(1), Some(Transform::from_xyz(0.0, 0.0, 2.0)));
    let mut session = session([child, singular, shear, exempt, imprecise, descendant]);
    let before = session.document().scene().clone();
    let snapshot = session.authoring_snapshot();
    let revision = session.revision();
    for target in [2, 3, 4, 5, 6] {
        let error = session
            .apply(EditorCommand::Batch(vec![
                EditorCommand::Rename {
                    entity: id(1),
                    name: "Uncommitted".into(),
                },
                EditorCommand::Reparent {
                    entities: vec![id(1)],
                    parent: Some(id(target)),
                },
            ]))
            .unwrap_err();
        match target {
            2 => assert!(matches!(error, EditorError::SingularParent(entity) if entity == id(2))),
            3 => assert!(
                matches!(error, EditorError::UnrepresentableTransform(entity) if entity == id(1))
            ),
            4 => assert!(matches!(error, EditorError::OriginDomainConflict(_))),
            5 => assert!(
                matches!(error, EditorError::UnrepresentableRenderOrder(entity) if entity == id(1))
            ),
            6 => assert!(matches!(error, EditorError::Scene(_))),
            _ => unreachable!(),
        }
        assert_eq!(session.document().scene(), &before);
        assert_eq!(session.authoring_snapshot(), snapshot);
        assert_eq!(session.revision(), revision);
        assert!(!session.can_undo());
    }
}

#[test]
fn v2_snapshots_keep_shear_and_invalidate_ancestor_pose_order_and_relation_reads() {
    let parent = Transform {
        translation: Vec3::new(3.0, -4.0, 8.0),
        rotation: Quat::from_rotation_y(0.4),
        scale: Vec3::new(-2.0, 3.0, 1.0),
    };
    let local = Transform {
        translation: Vec3::new(2.0, 1.0, 7.0),
        rotation: Quat::from_rotation_z(0.6),
        scale: Vec3::new(1.0, 2.0, -4.0),
    };
    let mut root = row(1, None, Some(parent));
    root.set(&RenderOrder2d {
        sub_order: 1.25,
        ..Default::default()
    })
    .unwrap();
    let relay = row(2, Some(1), None);
    let mut child = row(3, Some(2), Some(local));
    child
        .set(&RenderOrder2d {
            sub_order: 0.75,
            ..Default::default()
        })
        .unwrap();
    let alternate_relay = row(4, Some(1), None);
    let mut session = session([root, relay, child, alternate_relay]);
    let original = session.authoring_snapshot();
    assert_eq!(original.snapshot_version, 2);
    let expected = parent.affine() * local.affine();
    assert!(Transform::try_from_affine(expected).is_none());
    assert_affine(
        original.entity(id(3)).unwrap().world_affine.unwrap(),
        expected,
    );
    assert_eq!(
        original
            .entity(id(3))
            .unwrap()
            .world_render_order_2d
            .unwrap()
            .sub_order,
        2.0
    );
    let original_reads = original.spatial_read_revs([id(3)]);
    assert_eq!(
        original_reads.keys().copied().collect::<Vec<_>>(),
        [id(1), id(2), id(3)]
    );
    let translated = Transform {
        translation: parent.translation + Vec3::Z * 3.0,
        ..parent
    };
    assert!(session.apply(set_component(1, &translated)).unwrap());
    let moved = session.authoring_snapshot();
    assert_ne!(original.entity_rev(id(3)), moved.entity_rev(id(3)));
    let moved_child = moved.entity(id(3)).unwrap();
    assert_eq!(moved_child.local_transform, Some(local));
    assert_eq!(
        moved_child.world_render_order_2d,
        original.entity(id(3)).unwrap().world_render_order_2d
    );
    let encoded = ron::ser::to_string(&moved).unwrap();
    let decoded: nara_scene::authoring::AuthoringSpatialSnapshot = ron::from_str(&encoded).unwrap();
    assert_eq!(decoded, moved);
    assert_eq!(session.history_window(1).0, ["Move \"Actor 1\""]);
    assert!(session.undo().unwrap());
    assert_eq!(session.authoring_snapshot(), original);
    assert!(session.redo().unwrap());
    assert_eq!(session.authoring_snapshot(), moved);
    let order = RenderOrder2d {
        sub_order: 4.25,
        ..Default::default()
    };
    assert!(session.apply(set_component(1, &order)).unwrap());
    let ordered = session.authoring_snapshot();
    assert_ne!(ordered.entity_rev(id(3)), moved.entity_rev(id(3)));
    let ordered_child = ordered.entity(id(3)).unwrap();
    assert_eq!(ordered_child.world_affine, moved_child.world_affine);
    assert_eq!(ordered_child.world_render_order_2d.unwrap().sub_order, 5.0);
    assert!(
        session
            .apply(EditorCommand::Reparent {
                entities: vec![id(2)],
                parent: Some(id(4)),
            })
            .unwrap()
    );
    let reparented = session.authoring_snapshot();
    assert_ne!(reparented.entity_rev(id(3)), ordered.entity_rev(id(3)));
    let reparented_reads = reparented.spatial_read_revs([id(3)]);
    assert_eq!(
        reparented_reads.keys().copied().collect::<Vec<_>>(),
        [id(1), id(2), id(3), id(4)]
    );
    assert_affine(
        reparented.entity(id(3)).unwrap().world_affine.unwrap(),
        ordered_child.world_affine.unwrap(),
    );
}

#[test]
fn required_and_explicit_poses_cannot_shift_an_exempt_descendant() {
    use nara_scene::components::{CameraSource, SpriteSource};
    let mut camera = row(1, None, None);
    camera.set(&CameraSource::pbr_3d()).unwrap();
    let relay = row(2, None, None);
    let mut exempt = row(3, Some(2), None);
    exempt.set(&OriginExempt).unwrap();
    let mut session = session([camera, relay, exempt]);
    let rev = session.revision();
    for command in [
        EditorCommand::Reparent {
            entities: vec![id(3)],
            parent: Some(id(1)),
        },
        set_component(2, &Transform::IDENTITY),
        set_component(2, &CameraSource::pbr_3d()),
        set_component(2, &SpriteSource::default()),
        EditorCommand::Batch(vec![
            set_component(2, &Transform::IDENTITY),
            EditorCommand::SetField {
                entities: vec![id(2)],
                component: ComponentTypeId::new(Transform::COMPONENT_ID),
                path: "translation.x".parse().unwrap(),
                value: nara_reflect::ComponentValue::f64(5.).unwrap(),
            },
        ]),
    ] {
        assert!(
            matches!(session.apply(command),Err(EditorError::OriginDomainConflict(e)) if e==id(3))
        );
        assert_eq!(session.revision(), rev);
        assert!(!session.can_undo());
    }
}

#[test]
fn deep_reverse_order_chain_reparents_without_recursive_ancestor_walks() {
    let rows = (1..=2000).map(|i| {
        row(
            i,
            (i < 2000).then_some(i + 1),
            Some(Transform::from_xy(1., 0.)),
        )
    });
    let mut session = session(rows.chain([row(2001, None, Some(Transform::from_xy(5., 0.)))]));
    assert!(
        session
            .apply(EditorCommand::Reparent {
                entities: vec![id(2000)],
                parent: Some(id(2001))
            })
            .unwrap()
    );
    assert_eq!(
        session.document().scene().entities[1999]
            .typed::<Transform>()
            .unwrap()
            .unwrap()
            .translation
            .x,
        -4.
    );
}

#[test]
fn candidate_prefab_consumer_is_checked_before_publication() {
    use nara_scene::authoring::PrefabInstance;
    let mut source = SceneDocument::new("984b4fef-996d-4cfc-b84a-3cd00a0a8209".parse().unwrap());
    let asset = nara_core::AssetId::try_from_uuid(source.id.as_uuid()).unwrap();
    let mut root = row(1, None, None);
    root.set(&OriginExempt).unwrap();
    source.entities.push(root);
    let mut mount = row(2, Some(3), None);
    mount.prefab = Some(PrefabInstance::new(asset));
    let mut session = session([mount, row(3, None, None)]);
    session.set_prefabs([(asset, source)].into()).unwrap();
    let rev = session.revision();
    assert!(matches!(
        session.apply(set_component(3, &Transform::IDENTITY)),
        Err(EditorError::OriginDomainConflict(_))
    ));
    assert_eq!(session.revision(), rev);
    assert!(!session.can_undo());
}

#[test]
fn implicit_pose_in_open_prefab_blocks_invalid_consumer_without_advancing_either_history() {
    use nara_editor_core::DocumentWorkspace;
    use nara_scene::{authoring::PrefabInstance, components::CameraSource};
    let mut source = SceneDocument::new("984b4fef-996d-4cfc-b84a-3cd00a0a8209".parse().unwrap());
    let asset = nara_core::AssetId::try_from_uuid(source.id.as_uuid()).unwrap();
    source.entities.push(row(1, None, None));
    let mut mount = row(2, None, None);
    mount.prefab = Some(PrefabInstance::new(asset));
    let mut child = row(3, Some(2), None);
    child.set(&OriginExempt).unwrap();
    let mut tabs = DocumentWorkspace::new();
    let prefab = tabs
        .open_prefab(
            asset,
            EditorSession::new(EditorDocument::new(source).unwrap(), registry()),
        )
        .unwrap();
    let consumer = tabs.open_scene(session([mount, child])).unwrap();
    let revisions = |tabs: &DocumentWorkspace| {
        [prefab, consumer].map(|id| tabs.session(id).unwrap().revision())
    };
    let before = revisions(&tabs);
    assert!(
        matches!(tabs.apply(prefab,set_component(1,&CameraSource::pbr_3d())),Err(EditorError::PrefabApplyDocument{document,..}) if document==consumer)
    );
    assert_eq!(revisions(&tabs), before);
    for id in [prefab, consumer] {
        assert!(!tabs.session(id).unwrap().can_undo());
    }
}
