use nara_asset::{AssetProductRef, NpakEntryKind};
use nara_core::{EntityUuid, Vec3};
use nara_ecs::World;
use nara_reflect::ComponentSchemaCatalog;
use nara_scene::{
    EntityIdentity,
    authoring::SceneDocument,
    components::{
        AmbientLight, AudioListener3d, CameraSource, Collider3dSource, Decal3dSource,
        DirectionalLight, EnvironmentMapSource, Fog3dSource, Mesh3d, ModelScene3dSource,
        PointLight, ReflectionProbe3dSource, RigidBody3d, Sensor3d, SkyboxSource, SpatialAudio3d,
        SpotLight, StandardMaterial, Transform,
    },
    cook::{CookSceneError, cook_scene},
    cooked::{CookedRegistry, CookedScene},
};

const PREFAB: &str = r#"Prefab(
    version: 1,
    id: "0193f990-1111-7000-8000-000000000001",
    assets: {"robot": (id: "0193f990-1111-7000-8000-000000000002", hint: "robot.glb")},
    entities: [(
        id: "0193f990-1111-7000-8000-000000000003",
        name: "Robot",
        components: {
            "nara.Transform": (),
            "nara.ModelScene3dSource": (model: "@robot", collider: "bounds"),
            "nara.PointLight": (range: 9.0),
        },
    )],
)"#;

const SCENE: &str = r#"Scene(
    version: 1,
    id: "0193f990-1111-7000-8000-000000000004",
    assets: {
        "prefab": (id: "0193f990-1111-7000-8000-000000000001", hint: "robot.prefab.ron"),
        "robot": (id: "0193f990-1111-7000-8000-000000000002", hint: "robot.glb"),
        "sky": (id: "0193f990-1111-7000-8000-000000000005", hint: "sky.png"),
    },
    entities: [
        (
            id: "0193f990-1111-7000-8000-000000000010", name: "Mounted Robot", prefab: "@prefab",
            overrides: {"nara.Transform.translation": (2.0, 3.0, 4.0), "nara.ModelScene3dSource.enable_shadows": true},
        ),
        (
            id: "0193f990-1111-7000-8000-000000000011", name: "Camera",
            components: {
                "nara.Camera": (pipeline: {"Pbr3d": ()}, msaa_4x: true, orthographic_height: 12.0, near: 0.0, far: 60.0),
                "nara.SkyboxSource": (gradient: true),
                "nara.EnvironmentMapSource": (image: "@sky"),
                "nara.ReflectionProbe3dSource": (image: "@sky"),
                "nara.Fog3dSource": (mode: "linear", start: 5.0, end: 25.0),
                "nara.AudioListener3d": (),
            },
        ),
        (
            id: "0193f990-1111-7000-8000-000000000012", name: "Geometry",
            components: {
                "nara.Mesh3d": "product:@robot/0193f990-1111-7000-8000-000000000020",
                "nara.StandardMaterial": "product:@robot/0193f990-1111-7000-8000-000000000021",
                "nara.RigidBody3d": (mode: {"KinematicPosition": ()}),
                "nara.Collider3dSource": (half_extents: (0.5, 1.0, 2.0)),
                "nara.Sensor3d": (),
                "nara.SpatialAudio3d": (max_distance: 25.0),
            },
        ),
        (
            id: "0193f990-1111-7000-8000-000000000013", name: "Lighting",
            components: {
                "nara.AmbientLight": (intensity: 0.3), "nara.DirectionalLight": (shadows_enabled: true),
                "nara.SpotLight": (intensity: 3.0, range: 15.0),
                "nara.Decal3dSource": (half_extents: (0.6, 0.4, 0.2), ellipse: false, feather: 0.125, order: -3),
                "nara.ReflectionProbe3dSource": (image: "@sky", half_extents: (2.0, 2.0, 3.0), priority: -4),
            },
        ),
    ],
)"#;

fn entity(suffix: u8) -> EntityUuid {
    format!("0193f990-1111-7000-8000-0000000000{suffix:02}")
        .parse()
        .unwrap()
}

#[test]
fn authored_3d_scene_prefab_and_exact_products_round_trip_through_nscn() {
    let prefab = SceneDocument::parse(PREFAB).unwrap();
    assert_eq!(
        SceneDocument::parse(&prefab.to_ron().unwrap()).unwrap(),
        prefab
    );
    let scene = SceneDocument::parse(SCENE).unwrap();
    assert_eq!(
        SceneDocument::parse(&scene.to_ron().unwrap()).unwrap(),
        scene
    );
    let geometry = &scene.entities[2];
    let mesh = geometry
        .typed::<Mesh3d>()
        .unwrap()
        .unwrap()
        .0
        .product_ref()
        .unwrap();
    let material = geometry
        .typed::<StandardMaterial>()
        .unwrap()
        .unwrap()
        .0
        .product_ref()
        .unwrap();
    assert!(!mesh.is_primary() && !material.is_primary());
    assert_eq!(
        geometry.asset_links_3d().unwrap().collect::<Vec<_>>(),
        [
            (mesh, NpakEntryKind::Mesh),
            (material, NpakEntryKind::Material3d)
        ]
    );

    let output = cook_scene(&scene, &ComponentSchemaCatalog::default(), |id| {
        assert_eq!(id.as_uuid(), prefab.id.as_uuid());
        Ok::<_, &str>(prefab.clone())
    })
    .unwrap();
    let source = AssetProductRef::primary(mesh.source_id());
    let sky = scene.entities[1]
        .typed::<EnvironmentMapSource>()
        .unwrap()
        .unwrap()
        .image;
    assert_eq!(output.asset_dependencies, [source, mesh, material, sky]);
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let mut world = World::new();
    let entities = CookedScene::parse(&output.bytes)
        .unwrap()
        .instantiate(&mut world, &registry)
        .unwrap();
    let robot = world.entity(entities[&entity(10)]);
    assert_eq!(
        robot.get::<EntityIdentity>(),
        Some(&EntityIdentity(entity(10)))
    );
    assert_eq!(
        robot.get::<Transform>().unwrap().translation,
        Vec3::new(2.0, 3.0, 4.0)
    );
    assert!(robot.get::<ModelScene3dSource>().unwrap().enable_shadows);
    assert_eq!(robot.get::<PointLight>().unwrap().range, 9.0);
    let camera = world.entity(entities[&entity(11)]);
    assert!(camera.get::<CameraSource>().unwrap().msaa_4x);
    assert_eq!(
        camera.get::<CameraSource>().unwrap().orthographic_height,
        Some(12.0)
    );
    assert!(camera.get::<SkyboxSource>().unwrap().gradient);
    assert_eq!(camera.get::<ReflectionProbe3dSource>().unwrap().priority, 0);
    assert_eq!(camera.get::<Fog3dSource>().unwrap().end, 25.0);
    assert!(camera.contains::<AudioListener3d>());
    let geometry = world.entity(entities[&entity(12)]);
    assert_eq!(
        geometry.get::<Mesh3d>().unwrap().0.product_ref().unwrap(),
        mesh
    );
    assert_eq!(
        geometry
            .get::<StandardMaterial>()
            .unwrap()
            .0
            .product_ref()
            .unwrap(),
        material
    );
    assert_eq!(
        geometry.get::<RigidBody3d>(),
        Some(&RigidBody3d::KinematicPosition)
    );
    assert_eq!(
        geometry.get::<Collider3dSource>().unwrap().half_extents,
        Vec3::new(0.5, 1.0, 2.0)
    );
    assert!(geometry.contains::<Sensor3d>());
    assert_eq!(geometry.get::<SpatialAudio3d>().unwrap().max_distance, 25.0);
    let lights = world.entity(entities[&entity(13)]);
    assert_eq!(
        lights.get::<Decal3dSource>(),
        Some(&Decal3dSource {
            half_extents: Vec3::new(0.6, 0.4, 0.2),
            ellipse: false,
            feather: 0.125,
            order: -3,
            ..Default::default()
        })
    );
    assert!(lights.get::<DirectionalLight>().unwrap().shadows_enabled);
    assert_eq!(lights.get::<AmbientLight>().unwrap().intensity, 0.3);
    assert_eq!(lights.get::<SpotLight>().unwrap().range, 15.0);
    let probe = lights.get::<ReflectionProbe3dSource>().unwrap();
    assert_eq!(probe.image, sky);
    assert_eq!(probe.priority, -4);
}

#[test]
fn rigid_body_schema_v1_rejects_an_unknown_mode() {
    let invalid = SCENE.replace("KinematicPosition", "UnknownMode");
    let error = SceneDocument::parse(&invalid).unwrap_err();
    assert!(error.to_string().contains("UnknownMode"), "{error}");
}

#[test]
fn cook_rejects_invalid_3d_lenses_and_missing_collider_meshes() {
    let prefab = SceneDocument::parse(PREFAB).unwrap();
    for (contents, expected) in [
        (
            SCENE.replace("near: 0.0, far: 60.0", "near: 61.0, far: 60.0"),
            "nara.Camera",
        ),
        (
            SCENE.replace("half_extents: (0.5, 1.0, 2.0)", "shape: \"mesh_bounds\""),
            "nara.Collider3dSource",
        ),
    ] {
        let scene = if matches!(expected, "nara.Camera" | "nara.Collider3dSource") {
            use nara_reflect::{ComponentTypeId, SchemaValue};
            assert!(SceneDocument::parse(&contents).is_err());
            let mut scene = SceneDocument::parse(SCENE).unwrap();
            let (path, invalid_value) = if expected == "nara.Camera" {
                ("near", 61f32.encode().unwrap())
            } else {
                ("shape", "mesh_bounds".to_string().encode().unwrap())
            };
            scene
                .entities
                .iter_mut()
                .find_map(|row| row.components.get_mut(&ComponentTypeId::new(expected)))
                .unwrap()
                .value_mut()
                .unwrap()
                .set_path(&path.parse().unwrap(), invalid_value)
                .unwrap();
            scene
        } else {
            SceneDocument::parse(&contents).unwrap()
        };
        let err = cook_scene(&scene, &ComponentSchemaCatalog::default(), |_| {
            Ok::<_, &str>(prefab.clone())
        })
        .expect_err("invalid scene cooked");
        use nara_scene::authoring::{SceneDocumentError, prefab::PrefabError};
        match err {
            CookSceneError::Prefab(PrefabError::InvalidDocument(doc))
                if matches!(expected, "nara.Camera" | "nara.Collider3dSource") =>
            {
                assert!(
                    matches!(doc.source,SceneDocumentError::InvalidComponentValue{component,..} if component.as_str()==expected)
                );
            }
            CookSceneError::Component { component, .. } => assert_eq!(component.as_str(), expected),
            other => panic!("{other:?}"),
        }
    }
}
