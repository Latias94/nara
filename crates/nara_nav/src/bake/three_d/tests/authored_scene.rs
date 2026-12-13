use std::{f32::consts::FRAC_PI_2, sync::Arc};

use nara_app::{App, FixedTime};
use nara_asset::{AssetMeta, AssetProductRef, ImportContext, ImportError};
use nara_core::{Quat, Vec3};
use nara_physics3d::{Collider3d, Physics3dPlugin, PhysicsPose3d, PhysicsWorld3d};
use nara_reflect::{ComponentSchemaVersion, ComponentTypeId, Schema};
use nara_scene::{
    authoring::{
        RawRon, SceneComponent, SceneComponentError, SceneDocument, SceneEntity, UnknownComponent,
    },
    components::{Collider3dSource, RigidBody3d, Sensor3d},
    spatial::{ChildOf, Transform3d},
};

use crate::{
    NavAreaId, NavAreaMask, NavMesh3dAsset, NavMesh3dQuery, NavQueryFilter, NavRaycastOutcome3d,
    bake::{NavBake3dGeometry, NavBake3dSettings, NavBakeError, bake_recipe_with_scene_overrides},
};

fn row(index: u8) -> SceneEntity {
    SceneEntity::new(
        format!("0193f300-657f-7000-8000-{index:012x}")
            .parse()
            .unwrap(),
        format!("Entity {index}"),
    )
}

fn cuboid(index: u8, center: Vec3, half_extents: Vec3) -> SceneEntity {
    let mut entity = row(index);
    entity.set(&Transform3d::from_translation(center)).unwrap();
    entity
        .set(&Collider3dSource {
            half_extents,
            ..Default::default()
        })
        .unwrap();
    entity
}

fn scene(entities: impl IntoIterator<Item = SceneEntity>) -> SceneDocument {
    let mut document = SceneDocument::new("0193f300-657f-7000-8001-000000000001".parse().unwrap());
    document.entities.extend(entities);
    document
}

#[test]
fn scene_geometry_matches_physics_under_scaled_and_reflected_ancestors() {
    let positive_scale = Vec3::new(2.0, 3.0, 0.5);
    let child_scale = Vec3::new(0.5, 1.0, 4.0);
    let parent_center = Vec3::new(10.0, 2.0, 3.0);
    for (parent_scale, local_scale, center) in [
        (positive_scale, child_scale, Vec3::new(11.0, 3.5, 1.0)),
        (positive_scale, Vec3::ZERO, Vec3::new(11.0, 3.5, 1.0)),
        (Vec3::ZERO, child_scale, parent_center),
        (
            Vec3::new(-2.0, 3.0, 0.5),
            child_scale,
            Vec3::new(11.0, 3.5, 5.0),
        ),
    ] {
        let parent_transform = Transform3d {
            translation: parent_center,
            rotation: Quat::from_rotation_y(FRAC_PI_2),
            scale: parent_scale,
        };
        let mut parent = row(3);
        parent.set(&parent_transform).unwrap();
        let mut group = row(2);
        group.parent = Some(parent.id);
        let local_center = Vec3::new(1.0, 0.5, 2.0);
        let mut child = cuboid(1, local_center, Vec3::new(0.5, 1.0, 0.75));
        let collider = child.typed::<Collider3dSource>().unwrap().unwrap();
        let child_transform = Transform3d {
            translation: local_center,
            rotation: Quat::from_rotation_x(FRAC_PI_2),
            scale: local_scale,
        };
        child.parent = Some(group.id);
        child.set(&child_transform).unwrap();

        let mut actual = NavBake3dGeometry::default();
        actual
            .extend_scene_document(&scene([child, group, parent]))
            .unwrap();

        let mut app = App::new();
        app.add_plugin(Physics3dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let parent = world.spawn(parent_transform).id();
        let group = world.spawn(ChildOf(parent)).id();
        world.spawn((child_transform, collider, ChildOf(group)));
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld3d>();
        let pose = physics.colliders().next().unwrap().pose;
        assert!(pose.translation.abs_diff_eq(center, 1e-5));

        let mut expected = NavBake3dGeometry::default();
        expected.extend_static_physics(physics).unwrap();
        assert_eq!(actual.vertices, expected.vertices);
        assert_eq!(actual.indices, expected.indices);
        assert_eq!(actual.vertices.len(), 8);
        assert_eq!(actual.indices.len(), 12);
        for triangle in &actual.indices {
            let [first, second, third] = triangle
                .to_array()
                .map(|index| Vec3::from(actual.vertices[index as usize]));
            let outward = (first + second + third) / 3.0 - center;
            let normal = (second - first).cross(third - first);
            assert!(normal.dot(outward) > 0.0, "inward face at {parent_scale:?}");
        }
    }
}

#[test]
fn only_default_and_explicit_static_solid_colliders_contribute() {
    let mut rows: Vec<_> = (1..=5)
        .map(|index| cuboid(index, Vec3::X * f32::from(index) * 3.0, Vec3::ONE))
        .collect();
    rows[2].set(&Sensor3d).unwrap();
    for (index, body) in [
        (1, RigidBody3d::Static),
        (3, RigidBody3d::Dynamic),
        (4, RigidBody3d::KinematicPosition),
    ] {
        rows[index].set(&body).unwrap();
    }

    let mut actual = NavBake3dGeometry::default();
    actual.extend_scene_document(&scene(rows)).unwrap();
    let mut expected = NavBake3dGeometry::default();
    for center in [Vec3::X * 3.0, Vec3::X * 6.0] {
        expected
            .extend_collider(
                &Collider3d::Cuboid {
                    half_extents: Vec3::ONE,
                },
                PhysicsPose3d::new(center, Quat::IDENTITY),
            )
            .unwrap();
    }
    assert_eq!(actual.vertices, expected.vertices);
    assert_eq!(actual.indices, expected.indices);
}

#[test]
fn a_later_invalid_collider_rolls_back_every_scene_append() {
    let mut geometry = super::obstacle();
    let before = geometry.clone();
    let valid = cuboid(1, Vec3::Y, Vec3::ONE);
    let mut invalid = row(2);
    invalid
        .set(&Collider3dSource {
            shape: "mesh_trimesh".into(),
            mesh: Some(AssetProductRef::primary(
                "0193f300-657f-7000-8000-000000000042".parse().unwrap(),
            )),
            ..Default::default()
        })
        .unwrap();
    let invalid_id = invalid.id;

    assert!(matches!(
        geometry.extend_scene_document(&scene([valid, invalid])),
        Err(NavBakeError::UnsupportedSceneCollider { entity, .. }) if entity == invalid_id
    ));
    assert_eq!(geometry.vertices, before.vertices);
    assert_eq!(geometry.indices, before.indices);
}

#[test]
fn malformed_trimesh_sources_are_component_errors_not_unsupported_shapes() {
    let mut source = Collider3dSource {
        shape: "trimesh".into(),
        vertices: vec![Vec3::ZERO, Vec3::X, Vec3::Z],
        ..Default::default()
    };
    source.indices.0.extend([0, 1, 2, 0]);
    let mut bad_indices = row(1);
    bad_indices.set(&source).unwrap();
    source.indices.0.pop();
    source.mesh = Some(AssetProductRef::primary(
        "0193f300-657f-7000-8000-000000000042".parse().unwrap(),
    ));
    let mut extraneous_mesh = row(2);
    extraneous_mesh.set(&source).unwrap();

    for invalid in [bad_indices, extraneous_mesh] {
        let invalid_id = invalid.id;
        assert!(matches!(
            NavBake3dGeometry::default().extend_scene_document(&scene([invalid])),
            Err(NavBakeError::SceneComponent { entity, source })
                if entity == invalid_id && matches!(source.as_ref(), SceneComponentError::Codec(_))
        ));
    }
}

#[test]
fn an_opaque_sensor_cannot_silently_exclude_a_collider() {
    let mut entity = cuboid(1, Vec3::ZERO, Vec3::ONE);
    let sensor = ComponentTypeId::new(Sensor3d::COMPONENT_ID);
    entity.components.insert(
        sensor.clone(),
        SceneComponent::Unknown(UnknownComponent {
            type_id: sensor.clone(),
            version: ComponentSchemaVersion::ONE,
            raw: RawRon::from_ron("(malformed: true)").unwrap(),
        }),
    );
    let id = entity.id;
    assert!(matches!(
        NavBake3dGeometry::default().extend_scene_document(&scene([entity])),
        Err(NavBakeError::SceneComponent { entity, source })
            if entity == id
                && matches!(source.as_ref(), SceneComponentError::Opaque { component } if component == &sensor)
    ));
}

#[test]
fn scene_bake_rejects_cycles_and_non_finite_world_transforms() {
    let mut parent = row(2);
    let mut child = cuboid(1, Vec3::ZERO, Vec3::ONE);
    child.parent = Some(parent.id);
    parent.parent = Some(child.id);
    let mut geometry = NavBake3dGeometry::default();
    assert!(matches!(
        geometry.extend_scene_document(&scene([child.clone(), parent.clone()])),
        Err(NavBakeError::Scene(_))
    ));

    parent.parent = None;
    for (entity, scale) in [(&mut parent, f32::MAX), (&mut child, 2.0)] {
        entity
            .set(&Transform3d {
                scale: Vec3::splat(scale),
                ..Default::default()
            })
            .unwrap();
    }
    let child_id = child.id;
    assert!(matches!(
        geometry.extend_scene_document(&scene([child, parent])),
        Err(NavBakeError::InvalidSceneTransform(entity)) if entity == child_id
    ));
    assert!(geometry.vertices.is_empty() && geometry.indices.is_empty());
}

#[test]
fn moving_an_authored_obstacle_changes_the_cooked_mesh_and_forces_a_detour() {
    let mut document = scene([
        cuboid(1, Vec3::new(0.0, -0.1, 0.0), Vec3::new(4.0, 0.1, 4.0)),
        cuboid(2, Vec3::new(0.0, 0.7, -2.5), Vec3::new(0.65, 0.7, 1.2)),
    ]);
    let bake = |document: &SceneDocument| {
        let mut geometry = NavBake3dGeometry::default();
        geometry.extend_scene_document(document).unwrap();
        geometry
            .bake(NavBake3dSettings {
                agent_radius: 0.25,
                agent_height: 0.8,
                ..Default::default()
            })
            .unwrap()
    };
    let baseline = bake(&document);
    document.entities[1]
        .set(&Transform3d::from_translation(Vec3::new(0.0, 0.7, 0.0)))
        .unwrap();
    let blocked = bake(&document);
    assert_ne!(baseline.encode_cooked(), blocked.encode_cooked());

    let (start, end) = (Vec3::NEG_X * 2.5, Vec3::X * 2.5);
    let route = |mesh| {
        NavMesh3dQuery::new(Arc::new(mesh))
            .unwrap()
            .find_path(start, end, 0.3)
            .unwrap()
    };
    let straight = route(baseline);
    assert_eq!(straight.points().len(), 2, "{straight:?}");
    let detour = route(blocked);
    assert!(detour.points().len() > 2, "{detour:?}");
    assert!(detour.points().first().unwrap().distance(start) <= 0.3);
    assert!(detour.points().last().unwrap().distance(end) <= 0.3);
    assert!(
        detour.points().iter().any(|point| point.z.abs() > 1.2),
        "{detour:?}"
    );
}

fn recipe_meta() -> AssetMeta {
    AssetMeta::from_ron(
        r#"AssetMeta(id: "0193f300-657f-7000-8000-000000000042", importer: "nara.nav-mesh-3d", settings: ())"#,
    )
    .unwrap()
}

#[test]
fn authored_regions_and_weighted_directed_links_survive_cook() {
    let meta = recipe_meta();
    let context = ImportContext::new(&meta, "test");
    let recipe = br#"(
        geometry: [
            Cuboid(center: (0.0, -0.15, 0.0), half_extents: (4.0, 0.15, 4.0)),
            Cuboid(center: (12.0, -0.15, 0.0), half_extents: (3.0, 0.15, 3.0)),
        ],
        area_costs: {4: 12.0, 63: 2.5},
        regions: [(min: (-5.0, -0.4, -5.0), max: (1.0, 0.5, 5.0), area: 63)],
        off_mesh_links: [
            (start: (0.0, 0.0, 0.0), end: (12.0, 0.0, 0.0), area: 4,
                bidirectional: true, cost_multiplier: 0.5, tag: 41),
            (start: (0.0, 0.0, 0.0), end: (12.0, 0.0, 0.0), area: 5, tag: 42),
        ],
    )"#;
    let bake = || {
        bake_recipe_with_scene_overrides(recipe, &context, &[])
            .unwrap()
            .encode_cooked()
    };
    let bytes = bake();
    assert_eq!(bake(), bytes);
    let mesh = NavMesh3dAsset::from_cooked(&bytes).unwrap();
    assert_eq!(mesh.area_cost(NavAreaId(63)), Some(2.5));
    assert!(mesh.triangle_areas().contains(&NavAreaId(63)));
    assert!(mesh.triangle_areas().contains(&NavAreaId(0)));
    assert_eq!(
        mesh.off_mesh_links()
            .map(|link| link.tag)
            .collect::<Vec<_>>(),
        [41, 42]
    );

    let query = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    let (start, goal) = (Vec3::ZERO, Vec3::X * 12.0);
    assert_eq!(
        query.raycast_outcome(start, Vec3::X * 2.5),
        NavRaycastOutcome3d::Clear
    );
    let chosen = |from, to, filter| {
        query
            .find_path_with_options(from, to, 0.4, filter, false)
            .unwrap()
            .path
            .links()[0]
            .tag
    };
    assert_eq!(chosen(start, goal, query.filter()), 42);
    assert_eq!(chosen(goal, start, query.filter()), 41);
    let mut filter = NavQueryFilter::default();
    filter.set_area_cost(NavAreaId(4), 0.25).unwrap();
    assert_eq!(chosen(start, goal, &filter), 41);
    filter.area_mask = NavAreaMask::from_area(NavAreaId(0));
    assert!(query.project_with_filter(start, 0.4, &filter).is_none());
    assert!(query.project_with_filter(goal, 0.4, &filter).is_some());
}

#[test]
fn recipe_rejects_duplicate_and_over_limit_scene_lists_before_reading() {
    let meta = recipe_meta();
    let context = ImportContext::new(&meta, "test");
    let duplicate = br#"(scenes: ["room.scene.ron", "room.scene.ron"])"#;
    let error = bake_recipe_with_scene_overrides(duplicate, &context, &[]).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("duplicate navigation recipe scene")
    );

    let paths = (0..257)
        .map(|index| format!("\"room-{index}.scene.ron\""))
        .collect::<Vec<_>>()
        .join(",");
    let recipe = format!("(scenes: [{paths}])");
    let error = bake_recipe_with_scene_overrides(recipe.as_bytes(), &context, &[]).unwrap_err();
    assert!(error.to_string().contains("exceeding the limit of 256"));
}

#[test]
fn recipe_validates_all_override_keys_and_paths_before_matching() {
    let meta = recipe_meta();
    let context = ImportContext::new(&meta, "test");
    let document = scene([]);
    let recipe = br#"(scenes: ["room.scene.ron"])"#;
    for (recipe, path) in [
        (recipe.as_slice(), "../unused.scene.ron"),
        (br#"(scenes: ["NUL.scene.ron"])"#, "NUL.scene.ron"),
    ] {
        assert!(matches!(
            bake_recipe_with_scene_overrides(recipe, &context, &[(path, &document)]),
            Err(ImportError::ResolveDependency { path: invalid, .. }) if invalid == path
        ));
    }
    let overrides = [("room.scene.ron", &document); 2];
    let error = bake_recipe_with_scene_overrides(recipe, &context, &overrides).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("duplicate navigation scene override")
    );
}
