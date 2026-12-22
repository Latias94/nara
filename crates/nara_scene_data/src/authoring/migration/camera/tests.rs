use super::*;
use crate::authoring::{SceneEntity, prefab::PrefabVariant};
use nara_core::DocumentId;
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

fn mount(id: u128, parent: Option<u128>, target: AssetId) -> SceneEntity {
    let mut row = SceneEntity::new(entity(id), "Instance");
    row.parent = parent.map(entity);
    row.prefab = Some(PrefabInstance::new(target));
    row
}

#[test]
fn folds_variant_mount_projection_removal_and_rejects_dual_atomically() {
    let mut row = SceneEntity::new(entity(1), "camera");
    row.set(&Spatial::default()).unwrap();
    row.set(&Projection {
        far: Some(80.),
        ..Default::default()
    })
    .unwrap();
    let mut variant = PrefabVariant::new(asset(1));
    variant.overrides.insert(
        format!("{}.near", Projection::COMPONENT_ID),
        RawRon::from_ron("0.4").unwrap(),
    );
    let mut layer = document(2, vec![]);
    layer.variant = Some(variant);
    let mut placed = mount(3, None, asset(2));
    placed
        .prefab
        .as_mut()
        .unwrap()
        .removed_components
        .insert(ComponentTypeId::new(Projection::COMPONENT_ID));
    let mut src = MigrationDocumentSet {
        documents: vec![document(3, vec![placed])],
        prefabs: [(asset(1), document(1, vec![row])), (asset(2), layer)].into(),
        ..Default::default()
    };
    let mut removed = src.clone();
    let mount = removed.documents[0].entities[0].prefab.as_mut().unwrap();
    mount.removed_components.clear();
    mount
        .removed_components
        .insert(ComponentTypeId::new(Spatial::COMPONENT_ID));
    let mut conflict = removed.clone();
    conflict.documents[0].entities[0]
        .set(&Projection::default())
        .unwrap();
    let original = conflict.clone();
    assert!(migrate_camera_sources(&mut conflict, &Default::default()).is_err());
    assert_eq!(original, conflict);
    migrate_camera_sources(&mut removed, &Default::default()).unwrap();
    let result = removed.documents[0].entities[0].prefab.as_ref().unwrap();
    assert_eq!(result.removed_components.len(), 1);
    assert!(
        result
            .removed_components
            .contains(&ComponentTypeId::new(CameraSource::COMPONENT_ID))
    );
    let mut bad = src.clone();
    bad.documents[0].entities[0]
        .set(&Planar::default())
        .unwrap();
    let before = bad.clone();
    assert!(migrate_camera_sources(&mut bad, &Default::default()).is_err());
    assert_eq!(before, bad);
    migrate_camera_sources(&mut src, &Default::default()).unwrap();
    let saved = src.clone();
    migrate_camera_sources(&mut src, &Default::default()).unwrap();
    assert_eq!(saved, src);
    assert_eq!(
        src.prefabs[&asset(1)].entities[0]
            .typed::<CameraSource>()
            .unwrap()
            .unwrap()
            .far,
        Some(80.)
    );
    assert_eq!(
        src.documents[0].entities[0]
            .prefab
            .as_ref()
            .unwrap()
            .overrides
            .len(),
        2
    );
}
#[test]
fn folds_brain_and_shake() {
    let mut row = SceneEntity::new(entity(1), "brain");
    row.set(&FlatBrain::default()).unwrap();
    row.set(&FlatShake::default()).unwrap();
    fold(&mut row.components).unwrap();
    assert_eq!(
        row.typed::<CameraSource>().unwrap(),
        Some(CameraSource::flat_2d())
    );
    assert!(
        row.components
            .contains_key(&ComponentTypeId::new("nara.CameraShake"))
    );
}

#[test]
fn requires_matching_expanded_targets_and_v1_paths() {
    let mut flat = SceneEntity::new(entity(1), "flat");
    flat.set(&Planar::default()).unwrap();
    let mut spatial = SceneEntity::new(entity(2), "spatial");
    spatial.set(&Spatial::default()).unwrap();
    let mut src = MigrationDocumentSet {
        documents: vec![document(3, vec![flat.clone(), spatial.clone()])],
        animation_tracks: vec![AnimationTrackTarget {
            track_id: "shared".into(),
            component: ComponentTypeId::new(Planar::COMPONENT_ID),
            field_path: "active".parse().unwrap(),
        }],
        ..Default::default()
    };
    let original = src.clone();
    assert!(migrate_camera_sources(&mut src, &Default::default()).is_err());
    assert!(
        migrate_camera_sources_with_bindings(&mut src, &Default::default(), |_| vec![
            &flat, &spatial
        ])
        .is_err()
    );
    assert_eq!(original, src);
    src.path_versions
        .insert(ComponentTypeId::new(Planar::COMPONENT_ID), 2);
    let before = src.clone();
    assert!(
        migrate_camera_sources_with_bindings(&mut src, &Default::default(), |_| vec![&flat])
            .is_err()
    );
    assert_eq!(before, src);
    src.path_versions.clear();
    migrate_camera_sources_with_bindings(&mut src, &Default::default(), |_| vec![&flat]).unwrap();
    assert_eq!(src.animation_tracks[0].field_path.to_string(), "enabled");
    assert!(camera_track_destination("nara.Transform2d", "rotation", Vec::new).is_err());
}
#[test]
fn split_projection_variant_reports_entire_chain_before_rewrite() {
    let mut owner = SceneEntity::new(entity(11), "camera");
    owner.set(&Spatial::default()).unwrap();
    let mut middle = mount(22, None, asset(1));
    middle.set(&Projection::default()).unwrap();
    let mut variant = PrefabVariant::new(asset(2));
    variant.overrides.insert(
        format!("{}.near", Projection::COMPONENT_ID),
        RawRon::from_ron("0.4").unwrap(),
    );
    let mut layer = document(3, vec![]);
    layer.variant = Some(variant);
    let mut src = MigrationDocumentSet {
        prefabs: [
            (asset(1), document(1, vec![owner])),
            (asset(2), document(2, vec![middle])),
            (asset(3), layer),
        ]
        .into(),
        ..Default::default()
    };
    let before = src.clone();
    let error = migrate_camera_sources(&mut src, &Default::default()).unwrap_err();
    for id in 1..=3 {
        assert!(error.location.contains(&asset(id).to_string()));
    }
    assert!(error.reason.contains("near") && error.reason.contains("split"));
    assert_eq!(src, before);
}
#[test]
fn spatial_pass_preserves_opaque_cameras_through_serialization() {
    use crate::spatial::{RenderOrder2d, Transform};
    let schemas = ComponentSchemaCatalog::from_components([
        Transform::type_schema().unwrap(),
        RenderOrder2d::type_schema().unwrap(),
        CameraSource::type_schema().unwrap(),
    ])
    .unwrap();
    let mut row = SceneEntity::new(entity(1), "camera");
    row.set(&Planar::default()).unwrap();
    let text = document(1, vec![row])
        .to_ron_with(with_legacy(&schemas).unwrap().components())
        .unwrap();
    let raw = SceneDocument::parse_with(&text, schemas.components()).unwrap();
    let mut src = MigrationDocumentSet {
        documents: vec![raw],
        ..Default::default()
    };
    let before = src.clone();
    migrate_spatial_sources(&mut src, &schemas, &Default::default()).unwrap();
    assert_eq!(src, before);
    let id = ComponentTypeId::new("nara.Transform2d");
    src.documents[0].entities[0].components.insert(
        id.clone(),
        SceneComponent::Unknown(crate::authoring::UnknownComponent {
            type_id: id,
            version: nara_reflect::ComponentSchemaVersion::ONE,
            raw: RawRon::from_ron("(rotation:0.25)").unwrap(),
        }),
    );
    migrate_spatial_sources(&mut src, &schemas, &Default::default()).unwrap();
    let text = src.documents[0].to_ron_with(schemas.components()).unwrap();
    src.documents[0] = SceneDocument::parse_with(&text, schemas.components()).unwrap();
    migrate_camera_sources(&mut src, &schemas).unwrap();
    let row = &src.documents[0].entities[0];
    assert!(row.typed::<Transform>().unwrap().is_some());
    assert!(row.typed::<CameraSource>().unwrap().is_some());
}
