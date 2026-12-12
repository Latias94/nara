#![cfg(feature = "authoring")]

use std::collections::BTreeMap;

use nara_core::{AssetId, DocumentId, EntityUuid, Vec3};
use nara_core::{Quat, Vec2, vfs::VfsPath};
use nara_reflect::{
    ComponentFieldId, ComponentFieldPath, ComponentFieldSchema, ComponentSchema,
    ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId, ComponentValue,
    ComponentValueKind, ComponentValueShape, Schema,
};
use nara_scene::authoring::{
    PrefabInstance, RawRon, SceneAssetRecord, UnknownComponent, builtin_component_schemas,
    prefab::expand_prefabs_for_editor,
};
use nara_scene::{
    authoring::{
        SceneComponent, SceneDocument, SceneEntity, prefab::ExpandedScene, spatial_snapshot::*,
    },
    spatial::{Transform2d, Transform3d},
};
use uuid::Uuid;

fn entity(value: u128) -> EntityUuid {
    EntityUuid::try_from_uuid(Uuid::from_u128(value)).unwrap()
}

fn asset(value: u128) -> AssetId {
    AssetId::try_from_uuid(Uuid::from_u128(value)).unwrap()
}

fn document(value: u128, rows: impl IntoIterator<Item = SceneEntity>) -> SceneDocument {
    let mut scene = SceneDocument::new(DocumentId::try_from_uuid(Uuid::from_u128(value)).unwrap());
    scene.entities.extend(rows);
    scene
}

fn row_3d(id: u128, parent: Option<u128>, translation: Vec3) -> SceneEntity {
    let mut row = SceneEntity::new(entity(id), "");
    row.parent = parent.map(entity);
    row.set(&Transform3d::from_translation(translation))
        .unwrap();
    row
}

fn raw(value: &str) -> RawRon {
    RawRon::from_ron(value).unwrap()
}

fn schemas() -> ComponentSchemaCatalog {
    ComponentSchemaCatalog::from_components(builtin_component_schemas().unwrap()).unwrap()
}

const MOUNT: u128 = 7;
const OUTER_ASSET: u128 = 201;
const INNER_ASSET: u128 = 202;
const NESTED_MOUNT: u128 = 21;
const INNER_CHILD: u128 = 31;

fn child_override(component_path: &str) -> String {
    format!(
        "child:{}/{}/{component_path}",
        entity(NESTED_MOUNT),
        entity(INNER_CHILD)
    )
}

fn nested_prefabs() -> (SceneDocument, BTreeMap<AssetId, SceneDocument>) {
    let mut mounted = SceneEntity::new(entity(MOUNT), "lamp");
    mounted.parent = Some(entity(8));
    let mut instance = PrefabInstance::new(asset(OUTER_ASSET));
    instance.overrides.insert(
        child_override("nara.Transform3d::translation"),
        raw("(4.0, 0.0, 0.0)"),
    );
    instance
        .overrides
        .insert(child_override("game.Opaque::value"), raw("2"));
    mounted.prefab = Some(instance);
    let mut scene = document(101, [row_3d(8, None, Vec3::X), mounted]);
    scene.assets.insert(
        "outer".into(),
        SceneAssetRecord {
            id: asset(OUTER_ASSET),
            hint: VfsPath::new("outer.prefab.ron").unwrap(),
        },
    );

    let mut nested = SceneEntity::new(entity(NESTED_MOUNT), "");
    nested.parent = Some(entity(20));
    nested.prefab = Some(PrefabInstance::new(asset(INNER_ASSET)));
    let mut outer = document(102, [nested, row_3d(20, None, Vec3::X * 10.0)]);
    outer.assets.insert(
        "inner".into(),
        SceneAssetRecord {
            id: asset(INNER_ASSET),
            hint: VfsPath::new("inner.prefab.ron").unwrap(),
        },
    );

    let mut child = row_3d(INNER_CHILD, Some(30), Vec3::X * 3.0);
    child.name = "nested fixture".to_owned();
    let component = ComponentTypeId::new("game.Opaque");
    child.components.insert(
        component.clone(),
        SceneComponent::Unknown(UnknownComponent {
            type_id: component,
            version: ComponentSchemaVersion::ONE,
            raw: raw("(value: 1)"),
        }),
    );
    let inner = document(103, [child, row_3d(30, None, Vec3::X * 2.0)]);
    (
        scene,
        BTreeMap::from([(asset(OUTER_ASSET), outer), (asset(INNER_ASSET), inner)]),
    )
}

fn expand(
    scene: &SceneDocument,
    prefabs: &BTreeMap<AssetId, SceneDocument>,
    schemas: &ComponentSchemaCatalog,
) -> ExpandedScene {
    expand_prefabs_for_editor(scene, schemas, |asset| {
        prefabs.get(&asset).cloned().ok_or("unknown fixture asset")
    })
    .unwrap()
}

fn nested_child(expanded: &ExpandedScene) -> EntityUuid {
    expanded
        .resolve_target(entity(MOUNT), &[entity(NESTED_MOUNT), entity(INNER_CHILD)])
        .unwrap()
        .id
}

#[test]
fn moving_a_parent_invalidates_the_child_and_its_spatial_reads() {
    let parent = entity(2);
    let child = entity(3);
    let schemas = schemas();
    let mut document = document(
        1,
        [
            row_3d(3, Some(2), Vec3::new(2.0, 3.0, 4.0)),
            row_3d(2, None, Vec3::X * 10.0),
        ],
    );

    let before =
        AuthoringSpatialSnapshot::from_document_without_prefabs(document.id, &document, &schemas);
    document.entities[1]
        .set(&Transform3d::from_xyz(20.0, 0.0, 0.0))
        .unwrap();
    let after =
        AuthoringSpatialSnapshot::from_document_without_prefabs(document.id, &document, &schemas);

    assert_eq!(
        after.entity(child).unwrap().world_transform_3d,
        Some(Transform3d::from_xyz(22.0, 3.0, 4.0))
    );
    assert_ne!(before.entity_rev(child), after.entity_rev(child));
    assert_ne!(before.base_scene_rev, after.base_scene_rev);
    assert_eq!(
        after.spatial_read_revs([child]),
        after.expected_entity_revs([parent, child])
    );
    assert_ne!(
        before.spatial_read_revs([child])[&parent],
        after.spatial_read_revs([child])[&parent]
    );
}

#[cfg(any(unix, windows))]
#[test]
fn nested_disk_and_memory_snapshots_match_after_reordering_entities() {
    let (scene, prefabs) = nested_prefabs();
    let schemas = schemas();
    let dir = tempfile::tempdir().unwrap();
    let read_back = |doc: &SceneDocument, name: &str| {
        let path = dir.path().join(name);
        doc.write_with(&path, schemas.components()).unwrap();
        SceneDocument::read_with(path, schemas.components()).unwrap()
    };
    let disk_scene = read_back(&scene, "stage.scene.ron");
    let disk_prefabs = BTreeMap::from([
        (
            asset(OUTER_ASSET),
            read_back(&prefabs[&asset(OUTER_ASSET)], "outer.prefab.ron"),
        ),
        (
            asset(INNER_ASSET),
            read_back(&prefabs[&asset(INNER_ASSET)], "inner.prefab.ron"),
        ),
    ]);
    let disk = expand(&disk_scene, &disk_prefabs, &schemas);
    let mut memory = expand(&scene, &prefabs, &schemas);
    let child = nested_child(&memory);
    memory.document.entities.reverse();
    let first = AuthoringSpatialSnapshot::from_expanded(scene.id, &disk, &schemas);
    let second = AuthoringSpatialSnapshot::from_expanded(scene.id, &memory, &schemas);
    assert_eq!(first, second);
    assert_eq!(second.snapshot_version, AUTHORING_SPATIAL_SNAPSHOT_VERSION);
    assert_eq!(second.document_id, scene.id);
    assert!(
        second
            .entities
            .windows(2)
            .all(|rows| rows[0].entity.as_uuid().as_bytes() < rows[1].entity.as_uuid().as_bytes())
    );
    let entry = second.entity(child).unwrap();
    assert_eq!(entry.name.as_deref(), Some("nested fixture"));
    assert_eq!(entry.prefab_root, Some(entity(MOUNT)));
    assert_eq!(entry.prefab_asset, Some(asset(OUTER_ASSET)));
    assert_eq!(entry.component_types, ["game.Opaque", "nara.Transform3d"]);
    assert_eq!(entry.local_transform_3d.unwrap().translation, Vec3::X * 4.0);
    assert_eq!(
        entry.world_transform_3d.unwrap().translation,
        Vec3::X * 17.0
    );
    assert_eq!(
        second.spatial_read_revs([child, child, entity(999)]),
        second.expected_entity_revs([child, entry.parent.unwrap(), entity(MOUNT), entity(8)]),
    );
    assert_eq!(second.unresolved_prefabs.len(), 1);
    assert_eq!(
        serde_json::from_str::<AuthoringSpatialSnapshot>(&serde_json::to_string(&second).unwrap())
            .unwrap(),
        second
    );
}

#[test]
fn set_order_and_elided_defaults_produce_canonical_component_revisions() {
    let id = ComponentTypeId::new("game.Flags");
    let labels = ComponentFieldPath::from_fields(["labels"]);
    let schema = ComponentSchema::new(id.clone(), "Flags", ComponentSchemaVersion::ONE)
        .with_fields([
            ComponentFieldSchema::required(
                ComponentFieldId::new("labels"),
                "Labels",
                labels.clone(),
                ComponentValueShape::set(ComponentValueKind::String.into()),
            ),
            ComponentFieldSchema::optional_with_default(
                ComponentFieldId::new("active"),
                "Active",
                ComponentFieldPath::from_fields(["active"]),
                ComponentValueKind::Bool,
                ComponentValue::Bool(true),
            ),
        ]);
    let schemas = ComponentSchemaCatalog::from_components([schema]).unwrap();
    let mut row = SceneEntity::new(entity(2), "flags");
    row.components.insert(
        id.clone(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([(
                "labels",
                ComponentValue::List(vec![
                    ComponentValue::String("zeta".into()),
                    ComponentValue::String("alpha".into()),
                ]),
            )]),
        ),
    );
    let mut scene = document(1, [row]);
    let reopened = SceneDocument::parse_with(
        &scene.to_ron_with(schemas.components()).unwrap(),
        schemas.components(),
    )
    .unwrap();
    let snapshot = |scene: &SceneDocument| {
        AuthoringSpatialSnapshot::from_document_without_prefabs(scene.id, scene, &schemas)
    };
    let original = snapshot(&scene);
    assert_eq!(original, snapshot(&reopened));
    scene.entities[0]
        .components
        .get_mut(&id)
        .unwrap()
        .value_mut()
        .unwrap()
        .set_path(
            &labels,
            ComponentValue::List(vec![ComponentValue::String("zeta".into())]),
        )
        .unwrap();
    assert_ne!(
        original.entity_rev(entity(2)),
        snapshot(&scene).entity_rev(entity(2))
    );
}

#[test]
fn prefab_edits_and_deferred_status_change_revisions() {
    let (mut scene, prefabs) = nested_prefabs();
    let schemas = schemas();
    let expanded = expand(&scene, &prefabs, &schemas);
    let child = nested_child(&expanded);
    let original = AuthoringSpatialSnapshot::from_expanded(scene.id, &expanded, &schemas);

    let edits = &mut scene.entities[1].prefab.as_mut().unwrap().overrides;
    edits.insert(
        child_override("nara.Transform3d::translation"),
        raw("(9.0, 0.0, 0.0)"),
    );
    let expanded = expand(&scene, &prefabs, &schemas);
    let moved = AuthoringSpatialSnapshot::from_expanded(scene.id, &expanded, &schemas);
    assert_eq!(
        moved
            .entity(child)
            .unwrap()
            .world_transform_3d
            .unwrap()
            .translation,
        Vec3::X * 22.0
    );
    assert_ne!(original.entity_rev(child), moved.entity_rev(child));
    assert_ne!(original.base_scene_rev, moved.base_scene_rev);

    let edits = &mut scene.entities[1].prefab.as_mut().unwrap().overrides;
    edits.remove(&child_override("game.Opaque::value"));
    let expanded = expand(&scene, &prefabs, &schemas);
    let cleared = AuthoringSpatialSnapshot::from_expanded(scene.id, &expanded, &schemas);
    assert_eq!(
        cleared.entity(child).unwrap().world_transform_3d,
        moved.entity(child).unwrap().world_transform_3d
    );
    assert!(cleared.unresolved_prefabs.is_empty());
    assert!(cleared.entity(child).unwrap().unresolved.is_empty());
    assert_ne!(cleared.entity_rev(child), moved.entity_rev(child));
    assert_ne!(
        cleared.entity_rev(entity(MOUNT)),
        moved.entity_rev(entity(MOUNT))
    );
    assert_ne!(cleared.base_scene_rev, moved.base_scene_rev);
}

#[test]
fn original_source_tracks_changes_to_deferred_override_values() {
    let (mut scene, prefabs) = nested_prefabs();
    let schemas = schemas();
    let expanded = expand(&scene, &prefabs, &schemas);
    let child = nested_child(&expanded);
    let original =
        AuthoringSpatialSnapshot::from_expanded_with_source(scene.id, &expanded, &scene, &schemas);
    scene.entities[1]
        .prefab
        .as_mut()
        .unwrap()
        .overrides
        .insert(child_override("game.Opaque::value"), raw("3"));
    let edited = expand(&scene, &prefabs, &schemas);
    assert_eq!(expanded, edited);
    let edited =
        AuthoringSpatialSnapshot::from_expanded_with_source(scene.id, &edited, &scene, &schemas);
    assert_eq!(original.unresolved_prefabs, edited.unresolved_prefabs);
    assert_ne!(original.entity_rev(child), edited.entity_rev(child));
    assert_ne!(original.base_scene_rev, edited.base_scene_rev);
}

#[test]
fn swapping_a_nested_asset_with_identical_rows_changes_provenance_revisions() {
    let (scene, mut prefabs) = nested_prefabs();
    let schemas = schemas();
    let expanded = expand(&scene, &prefabs, &schemas);
    let child = nested_child(&expanded);
    let original = AuthoringSpatialSnapshot::from_expanded(scene.id, &expanded, &schemas);
    let replacement = asset(203);
    let inner = prefabs.remove(&asset(INNER_ASSET)).unwrap();
    prefabs.insert(replacement, inner);
    let outer = prefabs.get_mut(&asset(OUTER_ASSET)).unwrap();
    outer.entities[0].prefab.as_mut().unwrap().asset = replacement;
    outer.assets.get_mut("inner").unwrap().id = replacement;
    let edited = expand(&scene, &prefabs, &schemas);
    assert_eq!(expanded.document, edited.document);
    assert_eq!(expanded.provenance, edited.provenance);
    let edited = AuthoringSpatialSnapshot::from_expanded(scene.id, &edited, &schemas);
    assert_eq!(
        edited.entity(child).unwrap().prefab_asset,
        Some(asset(OUTER_ASSET))
    );
    assert_ne!(original.entity_rev(child), edited.entity_rev(child));
    assert_ne!(original.base_scene_rev, edited.base_scene_rev);
}

#[test]
fn unexpanded_links_are_reported_and_source_can_supply_unaliased_asset_ids() {
    let (mut scene, prefabs) = nested_prefabs();
    scene.assets.clear();
    let schemas = schemas();
    let expanded = expand(&scene, &prefabs, &schemas);
    let child = nested_child(&expanded);
    let available =
        AuthoringSpatialSnapshot::from_expanded_with_source(scene.id, &expanded, &scene, &schemas);
    assert_eq!(
        available.entity(child).unwrap().prefab_asset,
        Some(asset(OUTER_ASSET))
    );

    let before =
        AuthoringSpatialSnapshot::from_document_without_prefabs(scene.id, &scene, &schemas);
    assert_eq!(
        before.unresolved_prefabs,
        [SpatialUnresolvedPrefab::UnexpandedInstance {
            instance: entity(MOUNT),
            asset: asset(OUTER_ASSET),
        }]
    );
    scene.entities[1].prefab.as_mut().unwrap().asset = asset(999);
    let after = AuthoringSpatialSnapshot::from_document_without_prefabs(scene.id, &scene, &schemas);
    assert_ne!(
        before.entity_rev(entity(MOUNT)),
        after.entity_rev(entity(MOUNT))
    );
    assert_ne!(before.base_scene_rev, after.base_scene_rev);
    assert!(after.entity(child).is_none());
}

#[test]
fn malformed_parent_chains_are_deterministic() {
    let schemas = schemas();
    let mut document = document(
        1,
        [
            row_3d(2, Some(3), Vec3::X),
            row_3d(3, Some(2), Vec3::Y),
            row_3d(4, Some(9), Vec3::Z),
            row_3d(5, Some(2), Vec3::ONE),
        ],
    );
    let first =
        AuthoringSpatialSnapshot::from_document_without_prefabs(document.id, &document, &schemas);
    document.entities.reverse();
    let second =
        AuthoringSpatialSnapshot::from_document_without_prefabs(document.id, &document, &schemas);
    assert_eq!(first, second);
    for id in [2, 3, 5] {
        let row = second.entity(entity(id)).unwrap();
        assert!(row.unresolved[0].starts_with("parent cycle at "));
        assert!(row.world_transform_3d.is_none());
        assert!(row.local_transform_3d.is_some());
    }
    let row = second.entity(entity(4)).unwrap();
    assert_eq!(row.unresolved, [format!("missing parent {}", entity(9))]);
    assert!(row.world_transform_3d.is_none());
    assert_eq!(
        second.spatial_read_revs([entity(5)]),
        second.expected_entity_revs([entity(2), entity(3), entity(5)])
    );
}

#[test]
fn planar_pose_composes_rotation_scale_and_depth_through_transformless_parent() {
    use std::f32::consts::FRAC_PI_2;

    let mut root = SceneEntity::new(entity(7), "root");
    root.set(
        &Transform2d::from_xy(10.0, 20.0)
            .with_rotation(FRAC_PI_2)
            .with_scale(Vec2::splat(2.0))
            .with_z(4.0),
    )
    .unwrap();
    let mut group = SceneEntity::new(entity(6), "group");
    group.parent = Some(root.id);
    let mut child = SceneEntity::new(entity(5), "child");
    child.parent = Some(group.id);
    child
        .set(
            &Transform2d::from_xy(3.0, -4.0)
                .with_rotation(-FRAC_PI_2)
                .with_scale(Vec2::new(0.5, 1.5))
                .with_z(-1.5),
        )
        .unwrap();
    let document = document(1, [child, group, root]);
    let snapshot =
        AuthoringSpatialSnapshot::from_document_without_prefabs(document.id, &document, &schemas());
    let row = snapshot.entity(entity(5)).unwrap();
    let world = row.world_transform_2d.unwrap();
    assert!(world.translation.abs_diff_eq(Vec2::new(18.0, 26.0), 1e-5));
    assert!(world.rotation.abs() < 1e-5);
    assert!(world.scale.abs_diff_eq(Vec2::new(1.0, 3.0), 1e-5));
    assert_eq!(world.z, 2.5);
    assert_eq!(row.read_dependencies, [entity(6), entity(7)]);
    assert!(
        snapshot
            .entity(entity(6))
            .unwrap()
            .world_transform_2d
            .is_none()
    );
}

#[test]
fn non_finite_or_sheared_world_poses_have_diagnostics() {
    let mut root = row_3d(2, None, Vec3::ZERO);
    root.set(&Transform3d::from_scale(Vec3::new(2.0, 1.0, 1.0)))
        .unwrap();
    let mut child = row_3d(3, Some(2), Vec3::ZERO);
    child
        .set(&Transform3d::from_rotation(Quat::from_rotation_z(0.5)))
        .unwrap();
    let mut invalid = row_3d(4, None, Vec3::ZERO);
    invalid
        .components
        .get_mut(&ComponentTypeId::new(Transform3d::COMPONENT_ID))
        .unwrap()
        .value_mut()
        .unwrap()
        .set_path(
            &ComponentFieldPath::from_fields(["translation", "x"]),
            ComponentValue::f64(f64::MAX).unwrap(),
        )
        .unwrap();
    let document = document(
        1,
        [
            root,
            child,
            invalid,
            row_3d(5, Some(4), Vec3::X),
            row_3d(6, None, Vec3::X * f32::MAX),
            row_3d(7, Some(6), Vec3::X * f32::MAX),
        ],
    );
    let snapshot =
        AuthoringSpatialSnapshot::from_document_without_prefabs(document.id, &document, &schemas());
    let sheared = snapshot.entity(entity(3)).unwrap();
    assert!(sheared.local_transform_3d.is_some());
    assert!(sheared.world_transform_3d.is_none());
    assert!(sheared.unresolved[0].contains("cannot be represented"));
    let invalid = snapshot.entity(entity(4)).unwrap();
    assert!(invalid.local_transform_3d.is_none());
    assert!(invalid.world_transform_3d.is_none());
    assert!(invalid.unresolved[0].contains("translation"));
    let descendant = snapshot.entity(entity(5)).unwrap();
    assert!(descendant.world_transform_3d.is_none());
    assert!(descendant.unresolved[0].starts_with("ancestor "));
    let overflow = snapshot.entity(entity(7)).unwrap();
    assert!(overflow.local_transform_3d.is_some());
    assert!(overflow.world_transform_3d.is_none());
    assert_eq!(overflow.unresolved, ["non-finite world Transform3d"]);
}
