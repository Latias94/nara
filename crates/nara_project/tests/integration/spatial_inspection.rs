use std::{fs, path::Path};

use nara_core::{Vec2, Vec3, vfs::VfsPath};
use nara_physics2d::{RigidBody2d, Sensor2d};
#[cfg(feature = "delivery")]
use nara_project::workflow::inspect::{SpatialNavRaycast, SpatialReachability};
use nara_project::workflow::{
    SCHEMA_CACHE_PATH, builtin_subsystem_schemas,
    inspect::{
        SpatialCoordinateSystem, SpatialQueryResult, SpatialQuerySpec, SpatialUnknownReason,
        inspect_schema_example, inspect_spatial_digest, inspect_spatial_query,
        load_spatial_query_spec, verify_static_spatial,
    },
};
use nara_reflect::{
    ComponentFieldId, ComponentFieldPath, ComponentFieldPathSegment, ComponentFieldSchema,
    ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId,
    ComponentValueKind, PackedU16,
};
use nara_scene::{
    authoring::{
        AuthoringSpatialSnapshot, PrefabInstance, SceneAssetRecord, SceneDocument, SceneEntity,
        builtin_component_schemas, prefab::expand_prefabs_for_editor,
    },
    components::{
        CameraSource, Collider3dSource, ColliderSource, RigidBody3d, SpriteSource, TilemapSource,
    },
    spatial::{OriginExempt, RenderOrder2d, Transform},
};
use serde_json::json;

const SCENE: &str = "f2ccaa32-2020-7000-8000-000000000001";
const DOCUMENT: &str = "f2ccaa32-2020-7000-8000-000000000002";
const PREFAB: &str = "f2ccaa32-2020-7000-8000-000000000003";
const AUX: &str = "f2ccaa32-2020-7000-8000-000000000004";
const SCENE_FILE: &str = "room.scene.ron";
#[cfg(feature = "baozi-importer")]
const FLOOR_OBJ: &str = "v 0 0 0\nv 0 0 2\nv 2 0 0\nf 1 2 3\n";

fn project(root: &Path) {
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname = 'Spatial fixture'\nversion = '1.0.0'\n",
    )
    .unwrap();
}

fn asset(root: &Path, name: &str, id: &str, importer: &str, contents: &str) {
    let files = root.join("assets");
    fs::write(files.join(name), contents).unwrap();
    fs::write(
        files.join(format!("{name}.meta")),
        format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#,),
    )
    .unwrap();
}

fn schemas() -> ComponentSchemaCatalog {
    let mut schemas = builtin_component_schemas().unwrap();
    schemas.extend(builtin_subsystem_schemas().unwrap());
    ComponentSchemaCatalog::from_components(schemas).unwrap()
}

fn entity(number: u32, name: &str) -> SceneEntity {
    SceneEntity::new(
        format!("f2ccaa32-2020-7000-8000-{number:012x}")
            .parse()
            .unwrap(),
        name,
    )
}

fn query(root: &Path, spec: serde_json::Value) -> SpatialQueryResult {
    let spec = serde_json::from_value(spec).unwrap();
    let report = inspect_spatial_query(root, None, &spec).unwrap();
    assert!(report.ok, "{:?}", report.diagnostics);
    report.result
}

#[test]
fn camera_only_digest_uses_the_pipeline_even_for_orthographic_pbr() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    let id = entity(1, "Camera").id;
    for (pipeline, expected) in [
        ("Flat2d", SpatialCoordinateSystem::RightHandedXy),
        ("Pbr3d", SpatialCoordinateSystem::RightHandedYUp),
    ] {
        let scene = format!(
            r#"Scene(version: 1, id: "{DOCUMENT}", entities: [(id: "{id}", name: "Camera", components: {{"nara.Camera": (pipeline: {{"{pipeline}": ()}}, orthographic_height: 10.0)}})])"#
        );
        asset(root, SCENE_FILE, SCENE, "nara.scene", &scene);
        let digest = inspect_spatial_digest(root, Some(SCENE_FILE)).unwrap();
        assert!(digest.ok, "{:?}", digest.diagnostics);
        assert_eq!(digest.coord_system, expected);
    }
}

#[test]
fn mesh_only_planar_scenes_use_xy_coordinates() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    asset(
        root,
        "triangle.mesh2d.ron",
        AUX,
        "nara.mesh2d",
        r#"Mesh2d(version: 1,
        vertices: [
            (position: (0.0, 0.0), uv: (0.0, 0.0), color: (1.0, 1.0, 1.0, 1.0)),
            (position: (1.0, 0.0), uv: (1.0, 0.0), color: (1.0, 1.0, 1.0, 1.0)),
            (position: (0.0, 1.0), uv: (0.0, 1.0), color: (1.0, 1.0, 1.0, 1.0)),
        ], indices: [0, 1, 2])"#,
    );
    let mesh = format!(r#""nara.Mesh2dSource": (mesh: "{AUX}")"#);
    let id = entity(10, "Planar mesh").id;
    for draw in [&mesh, r#""nara.MultiMesh2d": ()"#] {
        let scene = format!(
            r#"Scene(version: 1, id: "{DOCUMENT}", entities: [
            (id: "{id}", name: "Planar mesh", components: {{"nara.Transform": (), {draw}}}),
        ])"#
        );
        asset(root, SCENE_FILE, SCENE, "nara.scene", &scene);
        let digest = inspect_spatial_digest(root, Some(SCENE_FILE)).unwrap();
        assert!(digest.ok, "{:?}", digest.diagnostics);
        assert_eq!(
            digest.coord_system,
            SpatialCoordinateSystem::RightHandedXy,
            "{draw}"
        );
        let lens = entity(11, "Lens").id;
        let mixed=scene.replace("])" , &format!(r#"(id:"{lens}",name:"Lens",components:{{"nara.Camera":(pipeline:{{"Pbr3d":()}},orthographic_height:10.)}})])"#));
        asset(root, SCENE_FILE, SCENE, "nara.scene", &mixed);
        let digest = inspect_spatial_digest(root, Some(SCENE_FILE)).unwrap();
        assert!(digest.ok, "{:?}", digest.diagnostics);
        assert_eq!(digest.entities.len(), 2);
        assert_eq!(digest.coord_system, SpatialCoordinateSystem::RightHandedYUp);
    }
}

#[test]
fn digest_and_query_share_document_revisions_and_prefab_reads() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root);
    let schemas = schemas();
    let mut parent = entity(10, "Parent");
    parent
        .set(&Transform::from_translation(Vec3::X * 5.0))
        .unwrap();
    let mut mount = entity(11, "Mount");
    mount.parent = Some(parent.id);
    mount.prefab = Some(PrefabInstance::new(PREFAB.parse().unwrap()));
    let mut distant = entity(12, "Distant collider");
    distant
        .set(&Transform::from_translation(Vec3::X * 50.0))
        .unwrap();
    distant.set(&Collider3dSource::default()).unwrap();
    let mut source = SceneDocument::new(DOCUMENT.parse().unwrap());
    source.assets.insert(
        "mount".into(),
        SceneAssetRecord {
            id: PREFAB.parse().unwrap(),
            hint: VfsPath::new("mount.prefab.ron").unwrap(),
        },
    );
    source.entities = vec![distant.clone(), mount.clone(), parent.clone()];
    let source_text = source.to_ron_with(schemas.components()).unwrap();
    asset(root, SCENE_FILE, SCENE, "nara.scene", &source_text);
    let mut prefab_root = entity(20, "Prefab root");
    prefab_root
        .set(&Transform::from_translation(Vec3::X))
        .unwrap();
    let mut local_child = entity(21, "Prefab collider");
    local_child.parent = Some(prefab_root.id);
    local_child
        .set(&Transform::from_translation(Vec3::X * 2.0))
        .unwrap();
    local_child.set(&Collider3dSource::default()).unwrap();
    let mut prefab = SceneDocument::new(PREFAB.parse().unwrap());
    prefab.entities = vec![local_child.clone(), prefab_root];
    let prefab_text = prefab
        .to_ron_for_path(Path::new("mount.prefab.ron"), schemas.components())
        .unwrap();
    asset(
        root,
        "mount.prefab.ron",
        PREFAB,
        "nara.prefab",
        &prefab_text,
    );
    fs::write(root.join("assets/unrelated.bin"), b"no sidecar").unwrap();

    let source = SceneDocument::parse_with(&source_text, schemas.components()).unwrap();
    let prefab = SceneDocument::parse_with(&prefab_text, schemas.components()).unwrap();
    let expansion =
        expand_prefabs_for_editor(&source, &schemas, |_| Ok::<_, String>(prefab.clone())).unwrap();
    let canonical = AuthoringSpatialSnapshot::from_expanded_with_source(
        source.id, &expansion, &source, &schemas,
    );
    let child_id = expansion
        .resolve_target(mount.id, &[local_child.id])
        .unwrap()
        .id;
    let report = inspect_spatial_digest(root, None).unwrap();
    assert!(report.ok, "{:?}", report.diagnostics);
    assert_eq!(report.document_id, source.id);
    assert_eq!(report.scene_rev, canonical.base_scene_rev);
    assert_eq!(
        report.spatial_read_revs,
        canonical.spatial_read_revs(canonical.entities.iter().map(|entity| entity.entity))
    );
    assert_eq!(report.entities.len(), canonical.entities.len());
    for (row, expected) in report.entities.iter().zip(&canonical.entities) {
        assert_eq!(&row.spatial, expected);
    }
    let digest = serde_json::to_value(&report).unwrap();
    assert_eq!(digest["snapshot_version"], 1);
    assert_eq!(digest["coord_system"], "right_handed_y_up");
    assert_eq!(digest["unit_scale_meters"], 1.0);
    let collider = report
        .entities
        .iter()
        .find(|row| row.spatial.entity == child_id)
        .unwrap();
    assert_eq!(
        collider.prefab_child_path.as_deref(),
        Some(&[local_child.id][..])
    );
    assert_eq!(collider.spatial.prefab_asset.unwrap().to_string(), PREFAB);
    assert_eq!(
        Vec3::from(collider.spatial.world_affine.unwrap().translation),
        Vec3::X * 8.0
    );
    assert_eq!(
        collider.bounds_hint_3d.as_ref().unwrap().min,
        [7.5, -0.5, -0.5]
    );
    assert_eq!(
        digest,
        serde_json::to_value(inspect_spatial_digest(root, Some(SCENE)).unwrap()).unwrap()
    );

    let spec = SpatialQuerySpec::Raycast3d {
        origin: [8.0, 4.0, 0.0],
        direction: [0.0, -4.0, 0.0],
        max_distance: 10.0,
        exclude_entity: None,
    };
    let query = inspect_spatial_query(root, Some(SCENE_FILE), &spec).unwrap();
    assert!(query.ok, "{:?}", query.diagnostics);
    assert_eq!(query.scene_rev, report.scene_rev);
    assert_eq!(
        query.spatial_read_revs,
        canonical.spatial_read_revs([child_id, distant.id])
    );
    let SpatialQueryResult::Raycast3d { hit: Some(hit) } = query.result else {
        panic!("expected a collider hit");
    };
    assert_eq!(hit.entity, child_id);
    assert!((hit.distance - 3.5).abs() < 0.0001);
    assert_eq!(hit.normal, [0.0, 1.0, 0.0]);
    assert_eq!(
        fs::read_to_string(root.join("assets").join(SCENE_FILE)).unwrap(),
        source_text
    );
    assert_eq!(
        fs::read_to_string(root.join("assets/mount.prefab.ron")).unwrap(),
        prefab_text
    );
    assert!(!root.join("assets/unrelated.bin.meta").exists());
    assert!(!root.join(".nara").exists());

    fs::remove_file(root.join("assets/mount.prefab.ron")).unwrap();
    let digest = inspect_spatial_digest(root, Some(SCENE)).unwrap();
    assert!(!digest.ok);
    assert!(!digest.unresolved_prefabs.is_empty());
    let query = inspect_spatial_query(root, Some(SCENE), &spec).unwrap();
    assert!(!query.ok);
    assert!(matches!(
        query.result,
        SpatialQueryResult::Unknown {
            reason: SpatialUnknownReason::IncompleteStaticGeometry
        }
    ));
    let verification = verify_static_spatial(root, Some(SCENE)).unwrap();
    assert_eq!(verification.verified_scene_rev, None);
    assert_eq!(verification.floating_count, None);
    assert_eq!(verification.penetration_count, None);
}

#[test]
fn planar_inspection_uses_hydrated_local_collider_dimensions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root);
    let mut scene = SceneDocument::new(DOCUMENT.parse().unwrap());
    for (id, x, radius) in [(1, 0.0, None), (2, 10.0, Some(1.0))] {
        let mut row = entity(id, "Scaled shape");
        let transform = Transform::from_xy(x, 0.0).with_scale(Vec3::new(2.0, 3.0, 1.0));
        row.set(&transform).unwrap();
        row.set(&ColliderSource {
            half_extents: Vec2::ONE,
            radius,
        })
        .unwrap();
        scene.entities.push(row);
    }
    asset(
        root,
        SCENE_FILE,
        SCENE,
        "nara.scene",
        &scene.to_ron_with(schemas().components()).unwrap(),
    );
    let digest = serde_json::to_value(inspect_spatial_digest(root, None).unwrap()).unwrap();
    assert_eq!(digest["coord_system"], "right_handed_xy");
    for (x, distance) in [(0.0, 3.0), (10.0, 2.0)] {
        let result = query(
            root,
            json!({ "kind": "raycast_2d", "origin": [x - 5.0, 0.0], "direction": [1.0, 0.0], "max_distance": 6.0 }),
        );
        let SpatialQueryResult::Raycast2d { hit: Some(hit) } = result else {
            panic!("expected a scaled shape hit")
        };
        assert!((hit.distance - distance).abs() < 1e-5, "{hit:?}");
    }
}

#[test]
fn planar_inspection_projects_the_composed_spatial_frame_through_a_relay() {
    use std::f32::consts::FRAC_PI_2;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root);
    let mut parent = entity(40, "Spatial parent");
    parent
        .set(
            &Transform::from_rotation_y(FRAC_PI_2)
                .with_scale(Vec3::new(2.0, 3.0, 4.0))
                .with_translation(Vec3::X * 10.0),
        )
        .unwrap();
    parent.set(&CameraSource::pbr_3d()).unwrap();
    parent.set(&OriginExempt).unwrap();
    parent
        .set(&RenderOrder2d {
            sub_order: 1.25,
            ..Default::default()
        })
        .unwrap();
    let mut relay = entity(41, "Relay");
    relay.parent = Some(parent.id);
    let mut sprite = entity(42, "Sprite and collider");
    sprite.parent = Some(relay.id);
    sprite
        .set(
            &Transform::from_xyz(0.0, 0.0, 2.0)
                .with_rotation(nara_core::Quat::from_rotation_y(-FRAC_PI_2))
                .with_scale(Vec3::new(-1.0, 1.0, 1.0)),
        )
        .unwrap();
    sprite
        .set(&SpriteSource {
            size: Vec2::splat(2.0),
            ..Default::default()
        })
        .unwrap();
    sprite
        .set(&ColliderSource {
            radius: Some(0.5),
            ..Default::default()
        })
        .unwrap();
    sprite
        .set(&RenderOrder2d {
            sub_order: 0.75,
            ..Default::default()
        })
        .unwrap();
    let id = sprite.id;
    let mut scene = SceneDocument::new(DOCUMENT.parse().unwrap());
    scene.entities = vec![sprite, relay, parent];
    asset(
        root,
        SCENE_FILE,
        SCENE,
        "nara.scene",
        &scene.to_ron_with(schemas().components()).unwrap(),
    );

    let report = inspect_spatial_digest(root, None).unwrap();
    assert!(report.ok, "{:?}", report.diagnostics);
    let row = report
        .entities
        .iter()
        .find(|row| row.spatial.entity == id)
        .unwrap();
    assert_eq!(row.spatial.world_render_order_2d.unwrap().sub_order, 2.0);
    assert!(row.spatial.world_affine.unwrap().matrix3.x_axis.x < 0.0);
    let bounds = row.bounds_hint_2d.as_ref().unwrap();
    assert!(Vec2::from_array(bounds.min).abs_diff_eq(Vec2::new(14.0, -3.0), 1e-5));
    assert!(Vec2::from_array(bounds.max).abs_diff_eq(Vec2::new(22.0, 3.0), 1e-5));
    let result = query(
        root,
        json!({
            "kind": "raycast_2d", "origin": [15.0, 0.0], "direction": [1.0, 0.0], "max_distance": 5.0,
        }),
    );
    let SpatialQueryResult::Raycast2d { hit: Some(hit) } = result else {
        panic!("expected a collider hit in the projected world frame");
    };
    assert_eq!(hit.entity, id);
    assert!((hit.distance - 2.5).abs() < 1e-5);
}

#[test]
fn placement_distinguishes_real_contacts_from_unavailable_geometry() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root);
    let tileset = "floor.tileset.ron";
    asset(
        root,
        tileset,
        AUX,
        "nara.tileset",
        &format!(
            r#"TileSet(image: "{PREFAB}", layout: (tile_size: (1.0, 1.0), columns: 1, rows: 1), tiles: [(solid: true)])"#,
        ),
    );
    let mut map = entity(30, "Floor tiles");
    map.set(&TilemapSource {
        projection: Default::default(),
        tileset: nara_asset::AssetProductRef::primary(AUX.parse().unwrap()),
        tile_size: Vec2::ONE,
        width: 3,
        height: 1,
        origin_x: 0,
        origin_y: -1,
        layer: 0,
        cells: PackedU16(vec![1, 0, 1]),
    })
    .unwrap();
    let mut second_floor = entity(31, "Solid floor");
    second_floor.set(&Transform::from_xy(0.5, -0.25)).unwrap();
    second_floor
        .set(&ColliderSource {
            half_extents: Vec2::new(0.5, 0.25),
            radius: None,
        })
        .unwrap();
    let mut sensor = entity(32, "Sensor floor");
    sensor.set(&Transform::from_xy(1.5, 1.5)).unwrap();
    sensor
        .set(&ColliderSource {
            half_extents: Vec2::new(0.25, 0.25),
            radius: None,
        })
        .unwrap();
    sensor.set(&Sensor2d).unwrap();
    let circle = ColliderSource {
        radius: Some(0.25),
        ..Default::default()
    };
    let mut intersecting = entity(33, "Intersecting body");
    intersecting.set(&Transform::from_xy(0.5, 0.24)).unwrap();
    intersecting.set(&RigidBody2d::Dynamic).unwrap();
    intersecting.set(&circle).unwrap();
    let mut floating = entity(34, "Floating body");
    floating.set(&Transform::from_xy(1.5, 2.0)).unwrap();
    floating.set(&RigidBody2d::Dynamic).unwrap();
    floating.set(&circle).unwrap();
    let mut source = SceneDocument::new(DOCUMENT.parse().unwrap());
    source.entities = vec![
        floating.clone(),
        map.clone(),
        second_floor.clone(),
        sensor,
        intersecting.clone(),
    ];
    asset(
        root,
        SCENE_FILE,
        SCENE,
        "nara.scene",
        &source.to_ron_with(schemas().components()).unwrap(),
    );

    let result = query(
        root,
        json!({ "kind": "overlap_2d", "entity": intersecting.id }),
    );
    let SpatialQueryResult::Overlap2d { contacts } = result else {
        panic!("expected known overlap");
    };
    assert_eq!(
        contacts.iter().map(|hit| hit.entity).collect::<Vec<_>>(),
        [map.id, second_floor.id]
    );
    for hit in contacts {
        assert!((hit.penetration_depth - 0.01).abs() < 0.0001);
        assert!((hit.surface_clearance + 0.01).abs() < 0.0001);
        assert!(hit.normal[1] > 0.999);
    }
    let clear = query(
        root,
        json!({ "kind": "raycast_2d", "origin": [1.5, 4.0], "direction": [0.0, -1.0], "max_distance": 10.0 }),
    );
    assert!(matches!(clear, SpatialQueryResult::Raycast2d { hit: None }));
    let report = verify_static_spatial(root, None).unwrap();
    assert!(!report.ok);
    assert_eq!(report.floating_count, Some(1));
    assert_eq!(report.penetration_count, Some(1));
    assert!(report.diagnostics.iter().any(|item| item.code == "nara.spatial.floating" && item.entity_id == Some(floating.id)));
    let digest = inspect_spatial_digest(root, None).unwrap();
    assert_eq!(
        serde_json::to_value(digest.coord_system).unwrap(),
        "right_handed_xy"
    );
    assert_eq!(
        report.verified_scene_rev.as_deref(),
        Some(digest.scene_rev.as_str())
    );

    fs::remove_file(root.join("assets").join(tileset)).unwrap();
    let result = query(
        root,
        json!({ "kind": "overlap_2d", "entity": intersecting.id }),
    );
    assert!(matches!(
        result,
        SpatialQueryResult::Unknown {
            reason: SpatialUnknownReason::IncompleteStaticGeometry
        }
    ));
    let report = verify_static_spatial(root, None).unwrap();
    assert_eq!(report.floating_count, None);
    assert_eq!(report.penetration_count, None);
    assert!(
        report
            .diagnostics
            .iter()
            .any(|item| item.code == "nara.spatial.placement_unknown")
    );
}

#[test]
fn solid_queries_report_surface_clearance_and_penetration_in_meters() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root);
    let mut floor = entity(40, "Floor");
    floor
        .set(&Collider3dSource {
            half_extents: Vec3::new(3.0, 0.5, 3.0),
            ..Default::default()
        })
        .unwrap();
    let body = |id, translation| {
        let mut row = entity(id, "Sphere");
        row.set(&Transform::from_translation(translation)).unwrap();
        row.set(&Collider3dSource {
            shape: "sphere".into(),
            ..Default::default()
        })
        .unwrap();
        row.set(&RigidBody3d::Dynamic).unwrap();
        row
    };
    let supported = body(41, Vec3::new(-1.0, 1.02, 0.0));
    let intersecting = body(42, Vec3::new(1.0, 0.9, 0.0));
    let mut source = SceneDocument::new(DOCUMENT.parse().unwrap());
    let floor_id = floor.id;
    let supported_id = supported.id;
    let intersecting_id = intersecting.id;
    source.entities = vec![supported, intersecting, floor];
    asset(
        root,
        SCENE_FILE,
        SCENE,
        "nara.scene",
        &source.to_ron_with(schemas().components()).unwrap(),
    );

    for (id, expected) in [(supported_id, 0.02), (intersecting_id, -0.1)] {
        let result = query(
            root,
            json!({ "kind": "clearance_3d", "entity": id, "max_distance": 0.05 }),
        );
        let SpatialQueryResult::Clearance3d {
            contact: Some(contact),
        } = result
        else {
            panic!("expected the floor contact");
        };
        assert_eq!(contact.entity, floor_id);
        assert!((contact.surface_clearance - expected).abs() < 0.0001);
        assert!((contact.penetration_depth - (-expected).max(0.0)).abs() < 0.0001);
        assert!(contact.normal[1] > 0.999);
    }
    let verification = verify_static_spatial(root, None).unwrap();
    assert_eq!(verification.floating_count, Some(0));
    assert_eq!(verification.penetration_count, Some(1));
}

#[test]
fn schema_examples_are_canonical_for_builtin_and_cached_components() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root);
    let cached = ComponentSchema::new(
        ComponentTypeId::new("fixture.Route"),
        "Route",
        ComponentSchemaVersion::ONE,
    )
    .with_fields([ComponentFieldSchema::required(
        ComponentFieldId::new("mode"),
        "Mode",
        ComponentFieldPath::from_fields(["mode"]),
        ComponentValueKind::String,
    )
    .with_choices(["walk", "fly"])]);
    let tuple = ComponentSchema::new(
        ComponentTypeId::new("fixture.Pair"),
        "Pair",
        ComponentSchemaVersion::ONE,
    )
    .with_fields([
        ComponentFieldSchema::optional(
            ComponentFieldId::new("first"),
            "First",
            ComponentFieldPath::new([ComponentFieldPathSegment::index(0)]),
            ComponentValueKind::Bool,
        ),
        ComponentFieldSchema::required(
            ComponentFieldId::new("second"),
            "Second",
            ComponentFieldPath::new([ComponentFieldPathSegment::index(1)]),
            ComponentValueKind::U64,
        ),
    ]);
    let cache = root.join(SCHEMA_CACHE_PATH);
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    fs::write(
        &cache,
        ComponentSchemaCatalog::from_components([cached.clone(), tuple.clone()])
            .unwrap()
            .to_json_string()
            .unwrap(),
    )
    .unwrap();

    for schema in schemas().components().iter().chain([&cached, &tuple]) {
        let stable_id = schema.id().as_str();
        let report = inspect_schema_example(root, stable_id).unwrap();
        assert!(report.ok, "{stable_id}: {:?}", report.diagnostics);
        let ron = report.example_ron.unwrap();
        let schema = std::slice::from_ref(schema);
        let parsed = SceneDocument::parse_with(&ron, schema).unwrap();
        assert_eq!(parsed.to_ron_with(schema).unwrap(), ron);
        assert_eq!(
            inspect_schema_example(root, stable_id)
                .unwrap()
                .example_ron
                .as_deref(),
            Some(ron.as_str())
        );
    }

    let edited = cached.with_group("Updated project schema");
    fs::write(
        cache,
        ComponentSchemaCatalog::from_components([edited.clone(), tuple])
            .unwrap()
            .to_json_string()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        inspect_schema_example(root, edited.id().as_str())
            .unwrap()
            .schema,
        edited
    );
}

#[test]
fn query_loader_accepts_explicit_files_and_bounds_input() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let outside = dir.path().join("standalone.json");
    let payload = r#"{"kind":"raycast_2d","origin":[0,1],"direction":[0,-1],"max_distance":10}"#;
    fs::write(&outside, payload).unwrap();
    fs::write(project.join("query.json"), payload).unwrap();
    for input in [payload, "./query.json", outside.to_str().unwrap()] {
        assert!(matches!(
            load_spatial_query_spec(&project, input).unwrap(),
            SpatialQuerySpec::Raycast2d { .. }
        ));
    }
    assert!(load_spatial_query_spec(&project, "../standalone.json").is_err());
    assert!(load_spatial_query_spec(&project, project.to_str().unwrap()).is_err());
    fs::write(&outside, vec![b' '; 64 * 1024 + 1]).unwrap();
    let large = load_spatial_query_spec(&project, outside.to_str().unwrap()).unwrap_err();
    assert_eq!(large.diagnostics()[0].code, "nara.spatial.query_too_large");
    let invalid =
        load_spatial_query_spec(&project, &payload.replace("[0,-1]", "[0,0]")).unwrap_err();
    assert_eq!(invalid.diagnostics()[0].code, "nara.spatial.invalid_query");
}

#[cfg(feature = "delivery")]
#[test]
fn navigation_reports_partial_routes_and_three_raycast_outcomes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root);
    asset(
        root,
        SCENE_FILE,
        SCENE,
        "nara.scene",
        &SceneDocument::new(DOCUMENT.parse().unwrap())
            .to_ron()
            .unwrap(),
    );
    let find = |start: [f32; 3], goal: [f32; 3]| {
        query(
            root,
            json!({ "kind": "nav_reachability", "start": start, "goal": goal }),
        )
    };
    assert!(matches!(
        find([0.0; 3], [1.0, 0.0, 0.0]),
        SpatialQueryResult::Unknown {
            reason: SpatialUnknownReason::NavmeshUnavailable
        }
    ));
    let connected =
        "(geometry: [Cuboid(center: (0.0, -0.15, 0.0), half_extents: (4.0, 0.15, 4.0))])";
    asset(root, "floor.nav3d.ron", AUX, "nara.nav-mesh-3d", connected);
    for (start, goal, expected) in [
        ([0.0; 3], [1.0, 0.0, 0.0], SpatialReachability::Reachable),
        ([0.0; 3], [40.0, 0.0, 0.0], SpatialReachability::Partial),
        ([40.0, 0.0, 0.0], [0.0; 3], SpatialReachability::Unreachable),
    ] {
        let SpatialQueryResult::NavReachability { reachability, .. } = find(start, goal) else {
            panic!("expected a navigation outcome");
        };
        assert_eq!(reachability, expected);
    }
    let ray = |start: [f32; 3], end: [f32; 3]| {
        query(
            root,
            json!({ "kind": "nav_raycast", "start": start, "end": end }),
        )
    };
    assert!(matches!(
        ray([0.0; 3], [1.0, 0.0, 0.0]),
        SpatialQueryResult::NavRaycast {
            outcome: SpatialNavRaycast::Clear,
            ..
        }
    ));
    assert!(matches!(
        ray([0.0; 3], [40.0, 0.0, 0.0]),
        SpatialQueryResult::NavRaycast {
            outcome: SpatialNavRaycast::Hit { .. },
            ..
        }
    ));
    assert!(matches!(
        ray([40.0, 0.0, 0.0], [0.0; 3]),
        SpatialQueryResult::NavRaycast {
            outcome: SpatialNavRaycast::NoSurface,
            ..
        }
    ));
    let spec = serde_json::from_value(json!({
        "kind": "nav_reachability", "start": [0.0, 0.0, 0.0], "goal": [1.0, 0.0, 0.0]
    }))
    .unwrap();
    let before = inspect_spatial_query(root, None, &spec).unwrap();
    let verified = verify_static_spatial(root, None).unwrap();
    let id = AUX.parse().unwrap();
    assert_eq!(verified.navmesh_reachable, Some(true));
    assert_eq!(
        verified.external_asset_digests,
        before.external_asset_digests
    );
    assert_eq!(
        before.external_asset_digests[&id],
        blake3::hash(connected.as_bytes()).to_hex().as_str()
    );

    let islands = "(geometry: [Cuboid(center: (0.0, -0.15, 0.0), half_extents: (4.0, 0.15, 4.0)), Cuboid(center: (14.0, -0.15, 0.0), half_extents: (2.0, 0.15, 2.0))])";
    fs::write(root.join("assets/floor.nav3d.ron"), islands).unwrap();
    let report = verify_static_spatial(root, None).unwrap();
    assert!(!report.ok);
    assert_eq!(report.navmesh_reachable, Some(false));
    assert!(
        report
            .diagnostics
            .iter()
            .any(|item| item.code == "nara.spatial.navmesh_unreachable")
    );
    let after = inspect_spatial_query(root, None, &spec).unwrap();
    assert_eq!(before.scene_rev, after.scene_rev);
    assert_eq!(before.spatial_read_revs, after.spatial_read_revs);
    assert_eq!(verified.verified_scene_rev, report.verified_scene_rev);
    assert_eq!(report.external_asset_digests, after.external_asset_digests);
    assert_eq!(
        after.external_asset_digests[&id],
        blake3::hash(islands.as_bytes()).to_hex().as_str()
    );
}

#[cfg(feature = "baozi-importer")]
#[test]
fn digest_unions_world_bounds_of_visible_multimesh_instances() {
    use nara_asset::AssetProductRef;
    use nara_core::{Aabb3d, Affine3A, Quat};
    use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root);
    asset(root, "floor.obj", AUX, "nara.baozi", FLOOR_OBJ);

    let mut parent = entity(60, "Parent");
    parent.set(&Transform::from_xyz(10.0, 20.0, 30.0)).unwrap();
    let mut host = entity(61, "Mesh instances");
    host.parent = Some(parent.id);
    host.set(&Transform::from_xyz(1.0, 2.0, 3.0).with_scale(Vec3::new(2.0, 3.0, 4.0)))
        .unwrap();
    let host_id = host.id;

    let mut multi = MultiMesh3d::new(
        AssetProductRef::named(AUX.parse().unwrap(), "mesh:obj:0:0").unwrap(),
        Default::default(),
    );
    multi.instances = MultiMesh3dInstances::new(vec![
        MultiMesh3dInstance {
            transform: Affine3A::from_scale_rotation_translation(
                Vec3::new(2.0, 1.0, 0.5),
                Quat::IDENTITY,
                Vec3::new(1.0, 2.0, 3.0),
            ),
            ..Default::default()
        },
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(-3.0, -2.0, -1.0)),
            bounds: Aabb3d::new(Vec3::new(-1.0, -1.0, -2.0), Vec3::new(4.0, 1.0, 6.0)),
            ..Default::default()
        },
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::splat(100.0)),
            ..Default::default()
        },
    ])
    .unwrap();

    let schemas = schemas();
    let mut scene = SceneDocument::new(DOCUMENT.parse().unwrap());
    scene.entities = vec![host, parent];
    let all_instances = Some(([3.0, 13.0, 21.0], [215.0, 322.0, 441.0]));
    for (visible_count, expected) in [
        (Some(0), None),
        (Some(1), Some(([13.0, 28.0, 45.0], [21.0, 28.0, 49.0]))),
        (Some(2), Some(([3.0, 13.0, 21.0], [21.0, 28.0, 53.0]))),
        (None, all_instances),
        (Some(u32::MAX), all_instances),
    ] {
        multi.visible_count = visible_count;
        scene.entities[0].set(&multi).unwrap();
        asset(
            root,
            SCENE_FILE,
            SCENE,
            "nara.scene",
            &scene.to_ron_with(schemas.components()).unwrap(),
        );
        let report = inspect_spatial_digest(root, None).unwrap();
        assert!(report.ok, "{:?}", report.diagnostics);
        let host = report
            .entities
            .iter()
            .find(|row| row.spatial.entity == host_id)
            .unwrap();
        assert_eq!(
            host.bounds_hint_3d
                .as_ref()
                .map(|bounds| (bounds.min, bounds.max)),
            expected,
            "visible_count={visible_count:?}"
        );
    }
}

#[cfg(feature = "baozi-importer")]
#[test]
fn mesh_edits_change_asset_digests_without_changing_scene_revisions() {
    use nara_asset::AssetProductRef;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root);
    let id = AUX.parse().unwrap();
    let mut collider = entity(50, "Collision mesh");
    collider
        .set(&Collider3dSource {
            shape: "mesh_trimesh".into(),
            mesh: AssetProductRef::named(id, "mesh:obj:0:0"),
            ..Default::default()
        })
        .unwrap();
    let mut scene = SceneDocument::new(DOCUMENT.parse().unwrap());
    scene.entities.push(collider);
    asset(
        root,
        SCENE_FILE,
        SCENE,
        "nara.scene",
        &scene.to_ron().unwrap(),
    );
    asset(root, "floor.obj", AUX, "nara.baozi", FLOOR_OBJ);
    let spec = SpatialQuerySpec::Raycast3d {
        origin: [0.5, 4.0, 0.5],
        direction: [0.0, -1.0, 0.0],
        max_distance: 10.0,
        exclude_entity: None,
    };
    let inspect = |distance, source: &str| {
        let query = inspect_spatial_query(root, None, &spec).unwrap();
        assert!(query.ok, "{:?}", query.diagnostics);
        let SpatialQueryResult::Raycast3d { hit: Some(hit) } = &query.result else {
            panic!("expected a mesh hit: {:?}", query.result);
        };
        assert_eq!(hit.distance, distance);
        assert_eq!(
            query.external_asset_digests[&id],
            blake3::hash(source.as_bytes()).to_hex().as_str()
        );
        let verify = verify_static_spatial(root, None).unwrap();
        assert!(verify.ok, "{:?}", verify.diagnostics);
        assert_eq!(query.external_asset_digests, verify.external_asset_digests);
        assert_eq!(
            verify.verified_scene_rev.as_deref(),
            Some(query.scene_rev.as_str())
        );
        query
    };
    let before = inspect(4.0, FLOOR_OBJ);
    let edited = "v 0 1 0\nv 0 1 2\nv 2 1 0\nf 1 2 3\n";
    fs::write(root.join("assets/floor.obj"), edited).unwrap();
    let after = inspect(3.0, edited);
    assert_eq!(before.scene_rev, after.scene_rev);
    assert_eq!(before.spatial_read_revs, after.spatial_read_revs);
    assert_ne!(before.external_asset_digests, after.external_asset_digests);
}

#[cfg(feature = "baozi-importer")]
#[test]
fn model_scene_wall_participates_in_spatial_nav_bake_and_tracks_model_edits() {
    use nara_asset::AssetProductRef;
    use nara_scene::components::ModelScene3dSource;

    const NAV_ID: &str = "f2ccaa32-2020-7000-8000-000000000009";
    const WALL_OBJ: &str = concat!(
        "v -0.4 0.0 -1.6\n",
        "v  0.4 0.0 -1.6\n",
        "v  0.4 1.8 -1.6\n",
        "v -0.4 1.8 -1.6\n",
        "v -0.4 0.0  1.6\n",
        "v  0.4 0.0  1.6\n",
        "v  0.4 1.8  1.6\n",
        "v -0.4 1.8  1.6\n",
        "f 1 4 3\nf 1 3 2\n",
        "f 5 6 7\nf 5 7 8\n",
        "f 1 2 6\nf 1 6 5\n",
        "f 4 8 7\nf 4 7 3\n",
        "f 1 5 8\nf 1 8 4\n",
        "f 2 3 7\nf 2 7 6\n",
    );

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root);
    let model_id = AUX.parse().unwrap();
    asset(root, "wall.obj", AUX, "nara.baozi", WALL_OBJ);

    let mut deck = entity(70, "Deck");
    deck.set(&Transform::from_xyz(0.0, -0.2, 0.0)).unwrap();
    deck.set(&Collider3dSource {
        shape: "cuboid".into(),
        half_extents: Vec3::new(6.0, 0.2, 5.0),
        ..Default::default()
    })
    .unwrap();
    let mut barrier = entity(71, "Barrier");
    barrier.set(&Transform::IDENTITY).unwrap();
    barrier
        .set(&ModelScene3dSource {
            model: AssetProductRef::primary(model_id),
            material: None,
            enable_cameras: false,
            enable_shadows: true,
            animation_root: None,
            collider: "trimesh".into(),
        })
        .unwrap();
    let mut scene = SceneDocument::new(DOCUMENT.parse().unwrap());
    scene.assets.insert(
        "wall".into(),
        SceneAssetRecord {
            id: model_id,
            hint: VfsPath::new("wall.obj").unwrap(),
        },
    );
    scene.entities = vec![deck, barrier];
    asset(
        root,
        SCENE_FILE,
        SCENE,
        "nara.scene",
        &scene.to_ron().unwrap(),
    );
    asset(
        root,
        "room.nav3d.ron",
        NAV_ID,
        "nara.nav-mesh-3d",
        r#"(settings: (agent_radius: 0.24, agent_height: 0.72, max_step_height: 0.16), scenes: ["room.scene.ron"], geometry: [])"#,
    );

    let ray_spec: SpatialQuerySpec = serde_json::from_value(json!({
        "kind": "nav_raycast",
        "start": [-4.0, 0.0, 0.09],
        "end": [4.0, 0.0, 0.09],
        "navmesh": "room.nav3d.ron"
    }))
    .unwrap();
    let ray_report = inspect_spatial_query(root, Some(SCENE_FILE), &ray_spec).unwrap();
    assert!(ray_report.ok, "{:?}", ray_report.diagnostics);
    assert!(matches!(
        ray_report.result,
        SpatialQueryResult::NavRaycast {
            outcome: SpatialNavRaycast::Hit { .. },
            ..
        }
    ));
    assert_eq!(
        ray_report.external_asset_digests[&model_id],
        blake3::hash(WALL_OBJ.as_bytes()).to_hex().as_str()
    );

    let path_spec: SpatialQuerySpec = serde_json::from_value(json!({
        "kind": "nav_path",
        "start": [-4.0, 0.0, 0.09],
        "goal": [4.0, 0.0, 0.09],
        "max_snap_distance": 0.45,
        "navmesh": "room.nav3d.ron"
    }))
    .unwrap();
    let path_report = inspect_spatial_query(root, Some(SCENE_FILE), &path_spec).unwrap();
    assert!(path_report.ok, "{:?}", path_report.diagnostics);
    let SpatialQueryResult::NavPath {
        reachability,
        points,
        ..
    } = path_report.result
    else {
        panic!("expected NavPath result");
    };
    assert_eq!(reachability, SpatialReachability::Reachable);
    assert!(points.len() > 2, "expected detour around wall: {points:?}");
    assert!(
        points.iter().any(|point| point[2].abs() > 1.5),
        "detour did not route around wall: {points:?}"
    );

    // Moving the OBJ wall out of the corridor updates both the baked navmesh and external digest.
    let shifted_obj = WALL_OBJ
        .replace("0.0 -1.6", "0.0 2.6")
        .replace("1.8 -1.6", "1.8 2.6")
        .replace("0.0  1.6", "0.0  3.6")
        .replace("1.8  1.6", "1.8  3.6");
    fs::write(root.join("assets/wall.obj"), &shifted_obj).unwrap();
    let shifted_ray = inspect_spatial_query(root, Some(SCENE_FILE), &ray_spec).unwrap();
    assert!(shifted_ray.ok, "{:?}", shifted_ray.diagnostics);
    assert!(matches!(
        shifted_ray.result,
        SpatialQueryResult::NavRaycast {
            outcome: SpatialNavRaycast::Clear,
            ..
        }
    ));
    assert_eq!(
        shifted_ray.external_asset_digests[&model_id],
        blake3::hash(shifted_obj.as_bytes()).to_hex().as_str()
    );

    // Deleting the referenced model fails with a diagnostic instead of silently skipping the wall.
    fs::remove_file(root.join("assets/wall.obj")).unwrap();
    let missing_report = inspect_spatial_query(root, Some(SCENE_FILE), &ray_spec).unwrap();
    assert!(!missing_report.ok);
    assert!(matches!(
        missing_report.result,
        SpatialQueryResult::Unknown {
            reason: SpatialUnknownReason::NavmeshUnavailable
        }
    ));
}

fn solid(id: u32, center: [f32; 3], half: [f32; 3]) -> SceneEntity {
    let mut row = entity(id, "Solid");
    let [x, y, z] = center;
    row.set(&Transform::from_xyz(x, y, z)).unwrap();
    row.set(&Collider3dSource {
        shape: "cuboid".into(),
        half_extents: Vec3::from_array(half),
        ..Default::default()
    })
    .unwrap();
    row
}
fn spatial_fixture(rows: Vec<SceneEntity>, spec: serde_json::Value) -> SpatialQueryResult {
    let dir = tempfile::tempdir().unwrap();
    project(dir.path());
    let mut document = SceneDocument::new(DOCUMENT.parse().unwrap());
    document.entities = rows;
    asset(
        dir.path(),
        SCENE_FILE,
        SCENE,
        "nara.scene",
        &document.to_ron_with(schemas().components()).unwrap(),
    );
    query(dir.path(), spec)
}
#[test]
fn route_ground_gaps_steps_ceilings_and_body_contacts() {
    let floor = solid(100, [0., -0.25, 0.], [4., 0.25, 2.]);
    let walk = |rows| {
        let SpatialQueryResult::RouteClearance(report) = spatial_fixture(
            rows,
            json!({"kind":"route_clearance","waypoints":[[-2.,0.,0.],[0.,0.,0.],[2.,0.,0.]],"max_drop":0.5}),
        ) else {
            panic!("route report")
        };
        report
    };
    let clear = walk(vec![floor.clone()]);
    assert!(clear.pass, "{clear:?}");
    assert_eq!(clear.sample_count, 9);
    let gap = walk(vec![
        solid(101, [-2., -0.25, 0.], [1., 0.25, 2.]),
        solid(102, [2., -0.25, 0.], [1., 0.25, 2.]),
    ]);
    assert!(!gap.pass && !gap.gaps.is_empty());
    // Keep the rise above the step limit and below the shared down-ray origin.
    let step = solid(103, [0., 0.275, 0.], [0.8, 0.275, 1.]);
    let stairs = walk(vec![floor.clone(), step.clone()]);
    assert_eq!(stairs.step_violations.len(), 2, "{stairs:?}");
    assert_eq!(
        stairs.step_violations[0].blocker_entity,
        Some(step.id.to_string())
    );
    assert!((stairs.worst_step_delta - 0.55).abs() < 1e-4);
    let roof = solid(104, [0., 1.6, 0.], [1., 0.1, 1.]);
    let wall = solid(105, [0., 0.8, 0.35], [1., 0.8, 0.1]);
    let tight = walk(vec![floor, roof.clone(), wall.clone()]);
    assert!(!tight.pass);
    assert!((tight.min_headroom.unwrap() - 1.5).abs() < 1e-4);
    assert_eq!(
        tight.headroom_intrusions[0].blocker_entity,
        Some(roof.id.to_string())
    );
    assert_eq!(
        tight.body_collisions[0].blocker_entity,
        Some(wall.id.to_string())
    );
}
#[test]
fn camera_sightline_projects_body_and_identifies_occluder_and_landmark() {
    let mut camera = entity(110, "Main");
    camera.set(&Transform::from_xyz(0., 1., 5.)).unwrap();
    camera
        .set(&CameraSource {
            fov_y: std::f32::consts::FRAC_PI_2,
            ..CameraSource::pbr_3d()
        })
        .unwrap();
    let hero = solid(111, [0., 0., 0.], [0.2, 1.9, 0.2]);
    let mut landmark = entity(112, "Beacon");
    landmark.set(&Transform::from_xyz(3., 1., 0.)).unwrap();
    let mut rows = vec![camera, hero.clone(), landmark.clone()];
    let view = |rows| {
        let SpatialQueryResult::CameraSightline(report) = spatial_fixture(
            rows,
            json!({"kind":"camera_sightline","camera_name":"Main","target_entity":hero.id,"target_height":2.,"reference_height_px":1080.,"landmark_entities":[landmark.id]}),
        ) else {
            panic!("sightline report")
        };
        report
    };
    let clear = view(rows.clone());
    assert!(
        clear.all_clear && clear.body_points.len() == 3 && clear.landmarks[0].clear,
        "{clear:?}"
    );
    assert_eq!(
        clear
            .body_points
            .iter()
            .map(|p| p.world_pos[1])
            .collect::<Vec<_>>(),
        [0.3, 1., 1.8]
    );
    for (value, expected) in clear
        .screen_rect
        .unwrap()
        .into_iter()
        .zip([960., 432., 0., 216.])
    {
        assert!((value - expected).abs() < 0.001);
    }
    assert!((clear.hero_px_actual - 216.).abs() < 1e-4);
    assert!((clear.hero_px_720p - 144.).abs() < 1e-4);
    let wall = solid(113, [0., 1.4, 2.5], [0.7, 0.6, 0.1]);
    rows.push(wall.clone());
    let blocked = view(rows);
    assert!(blocked.any_clear && !blocked.all_clear && blocked.landmarks[0].clear);
    assert!(blocked.body_points[0].clear);
    for sample in &blocked.body_points[1..] {
        assert_eq!(sample.blocker_entity, Some(wall.id.to_string()));
    }
    assert!((blocked.body_points[1].blocker_distance.unwrap() - 2.4).abs() < 1e-4);
}

#[test]
fn route_exclusions_and_spatial_parameter_validation_are_enforced() {
    let floor = solid(120, [0., -0.25, 0.], [3., 0.25, 1.]);
    let obstacle = solid(121, [0., 1., 0.3], [1., 1., 0.1]);
    let spec = json!({"kind":"route_clearance","waypoints":[[-1.,0.,0.],[1.,0.,0.]],"exclude_entities":[obstacle.id]});
    let SpatialQueryResult::RouteClearance(report) = spatial_fixture(vec![floor, obstacle], spec)
    else {
        panic!("route report")
    };
    assert!(report.pass);
    let dir = tempfile::tempdir().unwrap();
    assert!(
        load_spatial_query_spec(
            dir.path(),
            r#"{"kind":"route_clearance","waypoints":[[0,0,0],[1,0,0]],"sample_step":0}"#
        )
        .is_err()
    );
    assert!(
        load_spatial_query_spec(
            dir.path(),
            r#"{"kind":"camera_sightline","target_entity":""}"#
        )
        .is_err()
    );
}

#[test]
fn camera_order_skips_disabled_and_limits_default_ortho_far_plane() {
    let camera = |id, name: &str, enabled, order| {
        let mut row = entity(id, name);
        row.set(&Transform::from_xyz(0., 1., 0.)).unwrap();
        row.set(&CameraSource {
            enabled,
            order,
            orthographic_height: Some(10.),
            far: None,
            ..CameraSource::pbr_3d()
        })
        .unwrap();
        row
    };
    for (distance, visible) in [(1000., true), (1001., false)] {
        let mut hero = entity(200, "Hero");
        hero.set(&Transform::from_xyz(0., 0., -distance)).unwrap();
        let rows = vec![
            camera(201, "Disabled", false, -5),
            camera(202, "Later", true, 2),
            camera(203, "First", true, -1),
            hero,
        ];
        let SpatialQueryResult::CameraSightline(report) = spatial_fixture(
            rows,
            json!({"kind":"camera_sightline","target_entity":"Hero"}),
        ) else {
            panic!("sightline report")
        };
        assert_eq!(report.camera_name, "First");
        assert_eq!(report.target_in_frustum, visible);
        assert_eq!(report.any_clear, visible);
        assert_eq!(report.all_clear, visible);
    }
}
