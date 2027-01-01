use super::*;
use nara_scene::spatial::Visibility;

fn scene() -> SceneDocument {
    let mut scene = SceneDocument::new("4a66a71f-f13a-4d5b-8c0c-b561f7838399".parse().unwrap());
    scene.entities.push(SceneEntity::new(
        "90b87da8-b82a-4a5f-90d0-ab6ea3781234".parse().unwrap(),
        "Test",
    ));
    scene
}

#[test]
fn enabled_model_import_requires_a_resolved_camera_node() {
    let mut scene = scene();
    scene.entities[0]
        .set(&ModelScene3dSource {
            model: nara_asset::AssetProductRef::primary(
                "ac46193e-2e80-4a44-934a-000000000011".parse().unwrap(),
            ),
            enable_cameras: true,
            enable_shadows: false,
            material: None,
            animation_root: None,
            collider: "none".into(),
        })
        .unwrap();
    let missing = SceneIssue::MissingCamera3d;
    assert!(
        SceneReadinessReport::inspect(&scene, true)
            .issues
            .contains(&missing)
    );
    assert!(
        !SceneReadinessReport::inspect_with_model_camera(&scene, true, Some(scene.entities[0].id))
            .issues
            .contains(&missing)
    );
}

#[test]
fn only_visible_lights_with_valid_nonzero_radiance_count() {
    let mut scene = scene();
    let lit = |s: &SceneDocument| {
        !SceneReadinessReport::inspect(s, true)
            .issues
            .contains(&SceneIssue::MissingLighting)
    };
    scene.entities[0]
        .set(&DirectionalLight {
            color: Color::BLACK,
            ..Default::default()
        })
        .unwrap();
    scene.entities[0]
        .set(&AmbientLight {
            intensity: 0.,
            ..Default::default()
        })
        .unwrap();
    assert!(!lit(&scene));
    scene.entities[0].set(&PointLight::default()).unwrap();
    assert!(lit(&scene));
    scene.entities[0]
        .set(&PointLight {
            intensity: 0.,
            ..Default::default()
        })
        .unwrap();
    // Typed setters reject inverted cones. Exercise an invalid authored record directly.
    let schema = SpotLight::type_schema().unwrap();
    let mut value = SpotLight {
        outer_angle: 1.,
        ..Default::default()
    }
    .encode_component()
    .unwrap();
    value
        .replace_path(
            &"inner_angle".parse().unwrap(),
            nara_reflect::ComponentValue::f64(1.5).unwrap(),
        )
        .unwrap();
    scene.entities[0].components.insert(
        schema.id().clone(),
        nara_scene::authoring::SceneComponent::known(schema.version(), value),
    );
    assert!(scene.entities[0].typed::<SpotLight>().is_err());
    assert!(!lit(&scene));
    scene.entities[0].set(&SpotLight::default()).unwrap();
    assert!(lit(&scene));
    scene.entities[0].set(&Visibility::Hidden).unwrap();
    assert!(!lit(&scene));
    let mut ambient = self::scene();
    ambient.entities[0].set(&AmbientLight::default()).unwrap();
    assert!(lit(&ambient));
}

#[test]
fn static_ground_ignores_render_visibility_but_excludes_sensors_and_moving_bodies() {
    let mut scene = scene();
    let ground = |s: &SceneDocument| {
        !SceneReadinessReport::inspect(s, true)
            .issues
            .contains(&SceneIssue::MissingGround)
    };
    scene.entities[0]
        .set(&Collider3dSource {
            half_extents: Vec3::new(3., 0.1, 3.),
            ..Default::default()
        })
        .unwrap();
    scene.entities[0].set(&Visibility::Hidden).unwrap();
    assert!(ground(&scene));
    for body in [
        RigidBody3d::Dynamic,
        RigidBody3d::KinematicPosition,
        RigidBody3d::KinematicVelocity,
    ] {
        scene.entities[0].set(&body).unwrap();
        assert!(!ground(&scene));
    }
    scene.entities[0].set(&RigidBody3d::Static).unwrap();
    assert!(ground(&scene));
    scene.entities[0].set(&Sensor3d).unwrap();
    assert!(!ground(&scene));
}

#[test]
fn blank_tilemap_needs_painted_cells_or_terrain_intent() {
    let mut scene = scene();
    let painted = |s: &SceneDocument| {
        !SceneReadinessReport::inspect(s, false)
            .issues
            .contains(&SceneIssue::MissingSprite)
    };
    let mut map = TilemapSource {
        projection: Default::default(),
        tileset: nara_asset::AssetProductRef::primary(
            "ac46193e-2e80-4a44-934a-000000000011".parse().unwrap(),
        ),
        tile_size: Vec2::ONE,
        width: 2,
        height: 1,
        origin_x: 0,
        origin_y: 0,
        layer: 0,
        cells: nara_reflect::PackedU16(vec![0, 0]),
    };
    scene.entities[0].set(&map).unwrap();
    assert!(!painted(&scene));
    map.cells.0[1] = 1;
    scene.entities[0].set(&map).unwrap();
    assert!(painted(&scene));
    map.cells.0[1] = 0;
    scene.entities[0].set(&map).unwrap();
    scene.entities[0]
        .set(&TilemapTerrainIntent {
            seed: 1,
            cells: nara_reflect::PackedU16(vec![1, 0]),
        })
        .unwrap();
    assert!(painted(&scene));
}

#[test]
fn fixes_converge_and_hidden_or_inactive_cameras_do_not_count() {
    for spatial in [false, true] {
        let mut scene = SceneDocument::new("4a66a71f-f13a-4d5b-8c0c-b561f7838399".parse().unwrap());
        let issues = SceneReadinessReport::inspect(&scene, spatial).issues;
        assert_eq!(issues.len(), if spatial { 3 } else { 2 });
        for (i, issue) in issues.iter().enumerate() {
            let id = format!("90b87da8-b82a-4a5f-90d0-ab6ea378{i:04x}")
                .parse()
                .unwrap();
            let EditorCommand::Create(row) = issue.quick_fix(id).unwrap() else {
                panic!()
            };
            scene.entities.push(row);
            assert_eq!(
                SceneReadinessReport::inspect(&scene, spatial).issues,
                issues[i + 1..]
            );
        }
        let opposite = if spatial {
            SceneIssue::MissingCamera2d
        } else {
            SceneIssue::MissingCamera3d
        };
        assert!(
            SceneReadinessReport::inspect(&scene, !spatial)
                .issues
                .contains(&opposite)
        );
        if spatial {
            scene.entities[0].set(&Visibility::Hidden).unwrap();
        } else {
            scene.entities[0]
                .set(&CameraSource {
                    enabled: false,
                    ..Default::default()
                })
                .unwrap();
        }
        assert_eq!(
            SceneReadinessReport::inspect(&scene, spatial).issues,
            [issues[0]]
        );
    }
}
