use super::*;
use crate::authoring::{
    AnimationTrackTarget, SceneEntity,
    prefab::{PrefabVariant, expand_prefabs},
};
use uuid::Uuid;

fn entity(id: u128) -> EntityUuid {
    EntityUuid::try_from_uuid(Uuid::from_u128(id)).unwrap()
}

fn asset(id: u128) -> AssetId {
    AssetId::try_from_uuid(Uuid::from_u128(id)).unwrap()
}

fn document(id: u128, rows: Vec<SceneEntity>) -> SceneDocument {
    let mut document = SceneDocument::new(DocumentId::try_from_uuid(Uuid::from_u128(id)).unwrap());
    document.entities = rows;
    document
}

fn planar(id: u128, parent: Option<u128>, value: PlanarSource) -> SceneEntity {
    let mut row = SceneEntity::new(entity(id), "Planar");
    row.parent = parent.map(entity);
    row.set(&value).unwrap();
    row
}

fn mount(id: u128, parent: Option<u128>, target: AssetId) -> SceneEntity {
    let mut row = SceneEntity::new(entity(id), "Instance");
    row.parent = parent.map(entity);
    row.prefab = Some(PrefabInstance::new(target));
    row
}

#[test]
fn migrates_opaque_source_variants_nested_overrides_and_only_bound_depth_tracks() {
    let planar_id = ComponentTypeId::new(PlanarSource::COMPONENT_ID);
    let legacy =
        ComponentSchemaCatalog::from_components([PlanarSource::type_schema().unwrap()]).unwrap();
    let unified = ComponentSchemaCatalog::from_components([
        Transform::type_schema().unwrap(),
        RenderOrder2d::type_schema().unwrap(),
    ])
    .unwrap();
    let pose = PlanarSource {
        translation: Vec2::new(2.0, 3.0),
        rotation: 0.25,
        scale: Vec2::new(-2.0, 4.0),
        z: 0.0,
    };
    let base = document(
        1,
        vec![
            planar(10, None, pose),
            planar(11, Some(10), PlanarSource::default()),
        ],
    );
    let base = SceneDocument::parse_with(
        &base.to_ron_with(legacy.components()).unwrap(),
        unified.components(),
    )
    .unwrap();
    assert!(matches!(
        base.entities[0].components[&planar_id],
        SceneComponent::Unknown(_)
    ));
    let mut layer = PrefabVariant::new(asset(1));
    layer.overrides.insert(
        format!("{}.z", planar_id),
        RawRon::from_ron("1.25").unwrap(),
    );
    let mut variant = document(2, vec![]);
    variant.variant = Some(layer);
    let mid = document(
        3,
        vec![
            SceneEntity::new(entity(30), "Group"),
            mount(31, Some(30), asset(2)),
        ],
    );
    let mut placed = mount(40, None, asset(3));
    placed.prefab.as_mut().unwrap().overrides.insert(
        format!("child:{}/{}/{}.z", entity(31), entity(11), planar_id),
        RawRon::from_ron("0.75").unwrap(),
    );
    let mut sources = MigrationDocumentSet {
        documents: vec![document(
            4,
            vec![
                placed,
                planar(41, None, PlanarSource::default()),
                planar(42, None, PlanarSource::default()),
            ],
        )],
        prefabs: [(asset(1), base), (asset(2), variant), (asset(3), mid)].into(),
        animation_tracks: [
            ("draw", "z"),
            ("move", "translation"),
            ("angle", "rotation"),
        ]
        .into_iter()
        .map(|(id, field)| AnimationTrackTarget {
            track_id: id.into(),
            component: planar_id.clone(),
            field_path: field.parse().unwrap(),
        })
        .collect(),
        ..Default::default()
    };
    let depth_targets = BTreeSet::from([entity(41)]);
    migrate_spatial_sources(&mut sources, &unified, &depth_targets).unwrap();
    let migrated = sources.clone();
    migrate_spatial_sources(&mut sources, &unified, &depth_targets).unwrap();
    assert_eq!(sources, migrated);
    assert_eq!(
        sources
            .animation_tracks
            .iter()
            .map(|track| (track.component.as_str(), track.field_path.to_string()))
            .collect::<Vec<_>>(),
        [
            (RenderOrder2d::COMPONENT_ID, "sub_order".to_owned()),
            (Transform::COMPONENT_ID, "translation.x".to_owned()),
            (Transform::COMPONENT_ID, "translation.y".to_owned()),
            (Transform::COMPONENT_ID, "rotation_z".to_owned()),
        ]
    );
    let expanded = expand_prefabs(&sources.documents[0], &unified, |id| {
        Ok::<_, String>(sources.prefabs[&id].clone())
    })
    .unwrap();
    let root = expanded.resolve_target(entity(40), &[entity(31)]).unwrap();
    let child = expanded
        .resolve_target(entity(40), &[entity(31), entity(11)])
        .unwrap();
    assert_eq!(root.typed::<Transform>().unwrap(), Some(pose.transform()));
    assert_eq!(
        root.typed::<RenderOrder2d>().unwrap().unwrap().sub_order,
        1.25
    );
    assert_eq!(
        child.typed::<RenderOrder2d>().unwrap().unwrap().sub_order,
        0.75
    );
    assert_eq!(
        sources.documents[0].entities[1]
            .typed::<RenderOrder2d>()
            .unwrap(),
        Some(RenderOrder2d::default())
    );
    assert!(
        sources.documents[0].entities[2]
            .typed::<RenderOrder2d>()
            .unwrap()
            .is_none()
    );
}

#[test]
fn handles_sparse_mount_add_remove_and_equivalent_dual_components() {
    let planar_id = ComponentTypeId::new(PlanarSource::COMPONENT_ID);
    let volume_id = ComponentTypeId::new(VolumetricSource::COMPONENT_ID);
    let schemas = ComponentSchemaCatalog::from_components([
        Transform::type_schema().unwrap(),
        RenderOrder2d::type_schema().unwrap(),
    ])
    .unwrap();
    let base = document(
        1,
        vec![planar(
            10,
            None,
            PlanarSource {
                z: 2.0,
                ..Default::default()
            },
        )],
    );
    let mut dual = mount(20, None, asset(1));
    write(
        &mut dual.prefab.as_mut().unwrap().added_components,
        &VolumetricSource::default(),
    )
    .unwrap();
    let mut removed = mount(21, None, asset(1));
    removed
        .prefab
        .as_mut()
        .unwrap()
        .removed_components
        .insert(planar_id.clone());
    let mut replace = mount(22, None, asset(1));
    let edits = replace.prefab.as_mut().unwrap();
    edits.removed_components.insert(planar_id);
    write(
        &mut edits.added_components,
        &VolumetricSource {
            translation: Vec3::Z,
            ..Default::default()
        },
    )
    .unwrap();
    edits.overrides.insert(
        format!("{volume_id}.translation.y"),
        RawRon::from_ron("3.0").unwrap(),
    );
    let mut sources = MigrationDocumentSet {
        documents: vec![document(2, vec![dual, removed, replace])],
        prefabs: [(asset(1), base)].into(),
        ..Default::default()
    };
    migrate_spatial_sources(&mut sources, &schemas, &BTreeSet::new()).unwrap();
    let expanded = expand_prefabs(&sources.documents[0], &schemas, |id| {
        Ok::<_, String>(sources.prefabs[&id].clone())
    })
    .unwrap();
    let rows = expanded.document.entities;
    assert_eq!(
        rows[0].typed::<RenderOrder2d>().unwrap().unwrap().sub_order,
        2.0
    );
    assert!(rows[1].typed::<Transform>().unwrap().is_none());
    assert!(rows[1].typed::<RenderOrder2d>().unwrap().is_none());
    assert_eq!(
        rows[2].typed::<Transform>().unwrap().unwrap().translation,
        Vec3::new(0.0, 3.0, 1.0)
    );
    assert!(rows[2].typed::<RenderOrder2d>().unwrap().is_none());
}

#[test]
fn conflicting_dual_components_and_cross_dimension_inheritance_are_atomic() {
    let schemas = ComponentSchemaCatalog::default();
    let mut cross = SceneEntity::new(entity(1), "Spatial");
    let translated = VolumetricSource {
        translation: Vec3::Z,
        ..Default::default()
    };
    cross.set(&translated).unwrap();
    let child = planar(2, Some(1), PlanarSource::default());
    let mut sources = MigrationDocumentSet {
        documents: vec![document(1, vec![cross, child])],
        ..Default::default()
    };
    let before = sources.clone();
    assert!(
        matches!(migrate_spatial_sources(&mut sources, &schemas, &BTreeSet::new()),
        Err(Error::WorldPoseChanged { entity: id, field: "planar affine", .. }) if id == entity(2))
    );
    assert_eq!(sources, before);
    sources.documents[0].entities[1].set(&translated).unwrap();
    let before = sources.clone();
    assert!(
        matches!(migrate_spatial_sources(&mut sources, &schemas, &BTreeSet::new()),
        Err(Error::Invalid { location, message }) if location.contains(&entity(2).to_string()) && message.contains("conflicting"))
    );
    assert_eq!(sources, before);
}

#[test]
fn required_camera_poses_reject_cross_dimension_changes_atomically() {
    use crate::components::{Camera2dSource, Camera3dSource};
    let schemas = ComponentSchemaCatalog::from_components(
        crate::authoring::builtin_component_schemas().unwrap(),
    )
    .unwrap();
    for planar_child in [false, true] {
        let mut parent = SceneEntity::new(entity(1), "Parent");
        let mut child = SceneEntity::new(entity(2), "Camera with required pose");
        child.parent = Some(parent.id);
        if planar_child {
            parent
                .set(&VolumetricSource {
                    translation: 100.0 * Vec3::X,
                    ..Default::default()
                })
                .unwrap();
            child.set(&Camera2dSource::default()).unwrap();
        } else {
            parent
                .set(&PlanarSource {
                    translation: 100.0 * Vec2::X,
                    ..Default::default()
                })
                .unwrap();
            child.set(&Camera3dSource::default()).unwrap();
        }
        let mut sources = MigrationDocumentSet {
            documents: vec![document(1, vec![parent, child])],
            ..Default::default()
        };
        let before = sources.clone();
        assert!(
            matches!(migrate_spatial_sources(&mut sources, &schemas, &BTreeSet::new()), Err(Error::WorldPoseChanged { entity: id, .. }) if id == entity(2))
        );
        assert_eq!(sources, before);
    }
}

#[test]
fn required_spline_poses_follow_the_source_schema_and_remain_implicit() {
    use crate::spline::{Spline2d, Spline3d};

    let schemas = ComponentSchemaCatalog::from_components(
        crate::authoring::builtin_component_schemas().unwrap(),
    )
    .unwrap();
    let root = planar(
        1,
        None,
        PlanarSource {
            translation: Vec2::X * 3.0,
            ..Default::default()
        },
    );
    let mut child = SceneEntity::new(entity(2), "Required pose");
    child.parent = Some(root.id);
    child.set(&Spline3d::default()).unwrap();
    let mut sources = MigrationDocumentSet {
        documents: vec![document(1, vec![root, child])],
        ..Default::default()
    };
    let before = sources.clone();
    assert!(
        matches!(migrate_spatial_sources(&mut sources, &schemas, &BTreeSet::new()),
        Err(Error::WorldPoseChanged { entity: id, .. }) if id == entity(2))
    );
    assert_eq!(sources, before);

    let spline = &mut sources.documents[0].entities[1];
    spline.components.clear();
    spline.set(&Spline2d::default()).unwrap();
    migrate_spatial_sources(&mut sources, &schemas, &BTreeSet::new()).unwrap();
    let targets = [entity(2)].into();
    migrate_spatial_sources(&mut sources, &schemas, &targets).unwrap();
    let spline = &sources.documents[0].entities[1];
    assert_eq!(spline.typed::<Transform>().unwrap(), None);
    assert_eq!(
        spline.typed::<RenderOrder2d>().unwrap(),
        Some(RenderOrder2d::default())
    );
    let migrated = sources.clone();
    migrate_spatial_sources(&mut sources, &schemas, &targets).unwrap();
    assert_eq!(sources, migrated);
}

#[test]
fn implicit_depth_targets_and_delegated_root_overrides_receive_sparse_order() {
    use crate::components::Camera2dSource;
    let schemas = ComponentSchemaCatalog::from_components(
        crate::authoring::builtin_component_schemas().unwrap(),
    )
    .unwrap();
    let mut root = SceneEntity::new(entity(10), "Camera");
    root.set(&Camera2dSource::default()).unwrap();
    let mut child = SceneEntity::new(entity(11), "Child camera");
    child.parent = Some(root.id);
    child.set(&Camera2dSource::default()).unwrap();
    child.set(&PlanarSource::default()).unwrap();
    let delegated = document(2, vec![mount(20, None, asset(1))]);
    let mut placed = mount(30, None, asset(2));
    placed.prefab.as_mut().unwrap().overrides.insert(
        format!("child:{}/{}.z", entity(11), PlanarSource::COMPONENT_ID),
        RawRon::from_ron("0.0").unwrap(),
    );
    let mut plain = SceneEntity::new(entity(31), "Depth only");
    plain.set(&Camera2dSource::default()).unwrap();
    let mut sources = MigrationDocumentSet {
        documents: vec![document(3, vec![placed, plain])],
        prefabs: [
            (asset(1), document(1, vec![root, child])),
            (asset(2), delegated),
        ]
        .into(),
        ..Default::default()
    };
    let targets = [entity(30), entity(31)].into();
    migrate_spatial_sources(&mut sources, &schemas, &targets).unwrap();
    let expanded = expand_prefabs(&sources.documents[0], &schemas, |id| {
        Ok::<_, String>(sources.prefabs[&id].clone())
    })
    .unwrap();
    for row in [
        expanded.resolve_target(entity(30), &[]).unwrap(),
        expanded.resolve_target(entity(30), &[entity(11)]).unwrap(),
        expanded
            .document
            .entities
            .iter()
            .find(|row| row.id == entity(31))
            .unwrap(),
    ] {
        assert_eq!(
            row.typed::<RenderOrder2d>().unwrap(),
            Some(RenderOrder2d::default())
        );
    }
    let before = sources.clone();
    migrate_spatial_sources(&mut sources, &schemas, &targets).unwrap();
    assert_eq!(sources, before);
}

#[test]
fn mount_component_location_remains_addressable_from_variants() {
    let schemas = ComponentSchemaCatalog::default();
    let leaf = document(1, vec![SceneEntity::new(entity(10), "Empty")]);
    let mut placed = mount(21, Some(20), asset(1));
    placed.set(&PlanarSource::default()).unwrap();
    let base = document(2, vec![SceneEntity::new(entity(20), "Root"), placed]);
    let mut variant = document(3, vec![]);
    let mut edits = PrefabVariant::new(asset(2));
    edits.overrides.insert(
        format!(
            "child:{}/{}.translation.x",
            entity(21),
            PlanarSource::COMPONENT_ID
        ),
        RawRon::from_ron("3.0").unwrap(),
    );
    variant.variant = Some(edits);
    let mut sources = MigrationDocumentSet {
        prefabs: [(asset(1), leaf), (asset(2), base), (asset(3), variant)].into(),
        ..Default::default()
    };
    migrate_spatial_sources(&mut sources, &schemas, &BTreeSet::new()).unwrap();
    let row = &sources.prefabs[&asset(2)].entities[1];
    assert!(
        row.components
            .contains_key(&ComponentTypeId::new(Transform::COMPONENT_ID))
    );
    assert!(
        !row.prefab
            .as_ref()
            .unwrap()
            .added_components
            .contains_key(&ComponentTypeId::new(Transform::COMPONENT_ID))
    );
}

#[test]
fn root_overrides_precede_dual_pose_validation_and_equal_replacements_keep_ownership() {
    let schemas = ComponentSchemaCatalog::from_components([
        Transform::type_schema().unwrap(),
        RenderOrder2d::type_schema().unwrap(),
    ])
    .unwrap();
    let base = document(1, vec![planar(10, None, PlanarSource::default())]);
    let mut dual = mount(20, None, asset(1));
    write(
        &mut dual.prefab.as_mut().unwrap().added_components,
        &VolumetricSource {
            translation: Vec3::X,
            ..Default::default()
        },
    )
    .unwrap();
    dual.prefab.as_mut().unwrap().overrides.insert(
        format!("{}.translation.x", VolumetricSource::COMPONENT_ID),
        RawRon::from_ron("0.0").unwrap(),
    );
    let mut replacement = mount(21, None, asset(1));
    replacement
        .prefab
        .as_mut()
        .unwrap()
        .removed_components
        .insert(ComponentTypeId::new(PlanarSource::COMPONENT_ID));
    write(
        &mut replacement.prefab.as_mut().unwrap().added_components,
        &VolumetricSource::default(),
    )
    .unwrap();
    let mut sources = MigrationDocumentSet {
        documents: vec![document(2, vec![dual, replacement])],
        prefabs: [(asset(1), base)].into(),
        ..Default::default()
    };
    migrate_spatial_sources(&mut sources, &schemas, &BTreeSet::new()).unwrap();
    sources.prefabs.get_mut(&asset(1)).unwrap().entities[0]
        .set(&Transform::from_xyz(5.0, 6.0, 7.0))
        .unwrap();
    let expanded = expand_prefabs(&sources.documents[0], &schemas, |id| {
        Ok::<_, String>(sources.prefabs[&id].clone())
    })
    .unwrap();
    assert_eq!(
        expanded
            .resolve_target(entity(21), &[])
            .unwrap()
            .typed::<Transform>()
            .unwrap(),
        Some(Transform::IDENTITY)
    );
}

#[test]
fn migration_caps_world_unit_error_and_uses_legacy_planar_sin_cos() {
    for baseline_trig in [false, true] {
        let mut parent = SceneEntity::new(entity(1), "Parent");
        let child = if baseline_trig {
            parent
                .set(&PlanarSource {
                    rotation: std::f32::consts::FRAC_PI_2,
                    ..Default::default()
                })
                .unwrap();
            planar(
                2,
                Some(1),
                PlanarSource {
                    translation: Vec2::X * 1e8,
                    ..Default::default()
                },
            )
        } else {
            parent
                .set(&VolumetricSource {
                    translation: 64.0 * Vec3::X,
                    ..Default::default()
                })
                .unwrap();
            planar(
                2,
                Some(1),
                PlanarSource {
                    translation: Vec2::X * 1e7,
                    ..Default::default()
                },
            )
        };
        let mut sources = MigrationDocumentSet {
            documents: vec![document(1, vec![parent, child])],
            ..Default::default()
        };
        let before = sources.clone();
        assert!(
            matches!(migrate_spatial_sources(&mut sources, &ComponentSchemaCatalog::default(), &BTreeSet::new()), Err(Error::WorldPoseChanged { entity: id, .. }) if id == entity(2))
        );
        assert_eq!(sources, before);
    }
}
