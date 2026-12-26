use std::collections::BTreeSet;

use nara_asset::model::{
    ModelAsset, ModelLight, ModelLightKind, ModelLocalAxes, ModelNode, ModelPrimitive,
};
use nara_cook::schema::RigidBody2d;
use nara_core::Affine3A;
use nara_render_data::RenderLayers;
use nara_render_data_3d::AtmosphericSky3d;
use nara_scene::components::ModelScene3dSource;

#[cfg(windows)]
use std::process::Command;

use super::*;

#[test]
fn default_bake_rejects_linked_output_components() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink as link_dir;
    #[cfg(windows)]
    let link_dir = |target: &Path, link: &Path| {
        let output = Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()?;
        if output.status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(
                String::from_utf8_lossy(&output.stderr).into_owned(),
            ))
        }
    };

    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let outside = tempfile::tempdir().unwrap();
    fixture(root);
    cook(root);
    let output_root = root.join("assets").join("baked-lighting");
    let dry = json(run(
        root,
        BakeLightingOptions {
            dry_run: true,
            samples: 1,
            atlas_size: 64,
            ..Default::default()
        },
    ));
    let baked_id = dry["scenes"][0]["baked_asset_id"].as_str().unwrap();
    for link in [&output_root, &output_root.join(baked_id)] {
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        link_dir(outside.path(), link).unwrap();
        let result = run(
            root,
            BakeLightingOptions {
                samples: 1,
                atlas_size: 64,
                ..Default::default()
            },
        );
        assert!(!result.ok, "{:?}", result.diagnostics);
        let report: Value = serde_json::to_value(result).unwrap();
        assert!(
            report["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|diagnostic| diagnostic["code"] == "nara.bake_lighting.scene"),
            "{report}"
        );
        assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
        #[cfg(unix)]
        fs::remove_file(link).unwrap();
        #[cfg(windows)]
        fs::remove_dir(link).unwrap();
    }
}

#[test]
fn direct_and_ambient_are_opt_in_and_probe_matches_the_surface() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    edit_scene(&root.join("assets/box.scene.ron"), |scene| {
        scene
            .entities
            .retain(|row| [1, 6, 8, 9, 10, 11].map(entity).contains(&row.id));
        let sun = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(6))
            .unwrap();
        sun.set(
            &Transform::from_translation(Vec3::Y)
                .try_looking_at(Vec3::ZERO, Vec3::Z)
                .unwrap(),
        )
        .unwrap();
        sun.set(&DirectionalLight {
            color: Color::WHITE,
            intensity: 1.0,
            shadows_enabled: false,
        })
        .unwrap();
        let other = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(8))
            .unwrap();
        other.set(&RenderLayers::layer(1)).unwrap();
        let ambient = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(9))
            .unwrap();
        ambient
            .set(&AmbientLight {
                color: Color::rgb(0.2, 0.1, 0.05),
                intensity: 1.0,
            })
            .unwrap();
    });
    cook(root);
    for include in [false, true] {
        let report = json(run(
            root,
            BakeLightingOptions {
                samples: 8,
                bounces: 0,
                atlas_size: 64,
                mode: if include {
                    BakeLightingMode::Static
                } else {
                    BakeLightingMode::Indirect
                },
                ..Default::default()
            },
        ));
        let bytes = read_output(root, &report);
        let (atlas, probe) = decode(&bytes);
        let pixel = atlas_pixel(&atlas, 32, 32);
        let light = if include {
            Vec3::splat(1.0 / std::f32::consts::PI) + Vec3::new(0.2, 0.1, 0.05)
        } else {
            Vec3::ZERO
        };
        assert!(
            pixel.abs_diff_eq(light, 5e-4),
            "pixel {pixel:?}, expected {light:?}"
        );
        assert!(probe.sh.evaluate(Vec3::Y).abs_diff_eq(pixel, 0.022));
        let scene = CookedScene::parse(&bytes).unwrap();
        let registry = registry();
        let prepared = scene.prepare(&registry).unwrap();
        assert_eq!(
            prepared
                .row(entity(6))
                .unwrap()
                .get::<DirectionalLight>()
                .is_some(),
            !include
        );
        assert_eq!(
            prepared
                .row(entity(9))
                .unwrap()
                .get::<AmbientLight>()
                .is_some(),
            !include
        );
        assert!(
            prepared
                .row(entity(8))
                .unwrap()
                .get::<PointLight>()
                .is_some()
        );
    }
}

#[test]
fn direct_bake_rejects_a_light_with_an_uncovered_render_layer() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    let scene_path = root.join("assets/box.scene.ron");
    edit_scene(&scene_path, |scene| {
        let sun = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(6))
            .unwrap();
        sun.set(&RenderLayers::DEFAULT.union(RenderLayers::layer(3)))
            .unwrap();
        let unbaked_mesh = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(2))
            .unwrap();
        unbaked_mesh.set(&RenderLayers::layer(3)).unwrap();
    });
    cook(root);
    let original = fs::read(&scene_path).unwrap();
    let options = BakeLightingOptions {
        samples: 1,
        bounces: 0,
        atlas_size: 64,
        ..Default::default()
    };
    for dry_run in [true, false] {
        let report = run(
            root,
            BakeLightingOptions {
                mode: BakeLightingMode::Static,
                dry_run,
                ..options.clone()
            },
        );
        assert!(!report.ok, "{report:?}");
        let diagnostic = report
            .diagnostics
            .iter()
            .find(|entry| entry.code == "nara.bake_lighting.uncovered_light_layers")
            .unwrap();
        assert_eq!(diagnostic.entity_id, Some(entity(6)));
        assert!(diagnostic.message.contains("Sun"));
        assert!(diagnostic.message.contains("uncovered render layers: [3]"));
        assert!(!root.join("assets/baked-lighting").exists());
        assert_eq!(fs::read(&scene_path).unwrap(), original);
    }
    let report = json(run(root, options));
    let bytes = read_output(root, &report);
    let registry = registry();
    let artifact = CookedScene::parse(&bytes).unwrap();
    let cooked = artifact.prepare(&registry).unwrap();
    assert!(
        cooked
            .row(entity(6))
            .unwrap()
            .get::<DirectionalLight>()
            .is_some()
    );
}

#[test]
fn unsupported_environment_keeps_runtime_diffuse_ibl() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    edit_scene(&root.join("assets/box.scene.ron"), |scene| {
        let mut camera = SceneEntity::new(entity(21), "Camera with panorama");
        camera.set(&CameraSource::pbr_3d()).unwrap();
        camera.set(&AtmosphericSky3d::default()).unwrap();
        scene.entities.push(camera);
    });
    cook(root);
    let report = json(run(
        root,
        BakeLightingOptions {
            samples: 1,
            atlas_size: 64,
            ..Default::default()
        },
    ));
    let warnings = report["scenes"][0]["unbaked_environments"]
        .as_array()
        .unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0]["entity"], entity(21).to_string());
    assert!(
        warnings[0]["reason"]
            .as_str()
            .unwrap()
            .contains("atmospheric sky")
    );
    let bytes = read_output(root, &report);
    let scene = CookedScene::parse(&bytes).unwrap();
    let registry = registry();
    let prepared = scene.prepare(&registry).unwrap();
    let source = prepared
        .row(entity(1))
        .unwrap()
        .get::<Lightmap3dSource>()
        .copied()
        .unwrap();
    assert!(!source.replaces_diffuse_ibl);
    assert!(
        !prepared
            .row(entity(11))
            .unwrap()
            .get::<IrradianceProbe3d>()
            .unwrap()
            .enabled
    );
}

#[test]
fn repeated_model_draws_have_distinct_atlases_and_skipped_draws_have_no_binding() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    let primitive = ModelPrimitive {
        mesh: primary(1),
        material: Some(primary(11)),
    };
    let node = ModelNode {
        id: entity(30),
        name: "First placement".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        primitives: vec![
            primitive,
            ModelPrimitive {
                mesh: primary(2),
                material: Some(primary(12)),
            },
        ],
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    };
    let model = ModelAsset::new(vec![
        node.clone(),
        ModelNode {
            id: entity(31),
            name: "Second placement".into(),
            local_transform: Affine3A::from_translation(Vec3::X * 5.0),
            primitives: vec![primitive],
            ..node
        },
    ])
    .unwrap();
    write_product(root, "model", 23, &model.encode_cooked().unwrap());
    edit_scene(&root.join("assets/box.scene.ron"), |scene| {
        scene.entities.clear();
        let mut root = SceneEntity::new(entity(23), "Model instance");
        root.set(&ModelScene3dSource {
            model: primary(23),
            material: None,
            enable_cameras: false,
            enable_shadows: false,
            animation_root: None,
            collider: "none".into(),
        })
        .unwrap();
        root.set(&Lightmap3dSource {
            atlas: Some(entity(24)),
            ..Default::default()
        })
        .unwrap();
        let mut atlas = SceneEntity::new(entity(24), "Shared authored atlas");
        atlas.set(&LightmapAtlas3d::default()).unwrap();
        scene.entities.extend([root, atlas]);
    });
    cook(root);
    let report = json(run(
        root,
        BakeLightingOptions {
            atlas_size: 64,
            samples: 1,
            ..Default::default()
        },
    ));
    assert_eq!(report["scenes"][0]["atlas_pages"], 2);
    assert_eq!(report["atlas_texel_coverage"], 2 * 64 * 64);
    let bytes = read_output(root, &report);
    let scene = CookedScene::parse(&bytes).unwrap();
    let registry = registry();
    let prepared = scene.prepare(&registry).unwrap();
    assert!(
        prepared
            .row(entity(23))
            .unwrap()
            .get::<Lightmap3dSource>()
            .is_none()
    );
    assert!(
        prepared
            .row(entity(23))
            .unwrap()
            .get::<ModelScene3dSource>()
            .is_none()
    );
    let mut atlases = BTreeSet::new();
    for row in prepared.rows() {
        if let Some(mesh) = row.get::<Mesh3d>() {
            if mesh.0.product_ref() == Some(primitive.mesh) {
                let atlas = row.get::<Lightmap3dSource>().unwrap().atlas.unwrap();
                assert_ne!(atlas, entity(24));
                assert!(atlases.insert(atlas));
            } else {
                assert!(row.get::<Lightmap3dSource>().is_none());
            }
        }
    }
    assert_eq!(atlases.len(), 2);
}

#[test]
fn mixed_shadowmask_keeps_the_light_from_a_separate_light_only_model() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    let node = ModelNode {
        id: entity(30),
        name: "Root".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        primitives: vec![],
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    };
    let light = ModelAsset::new(vec![ModelNode {
        light: Some(ModelLight {
            name: Some("Baked sun".into()),
            intensity: 8.0,
            color: Vec3::ONE.into(),
            kind: ModelLightKind::Directional,
            local_axes: ModelLocalAxes {
                right: Vec3::X,
                up: Vec3::NEG_Z,
                forward: Vec3::NEG_Y,
            },
        }),
        ..node.clone()
    }])
    .unwrap();
    let receiver = ModelAsset::new(vec![ModelNode {
        primitives: vec![ModelPrimitive {
            mesh: primary(1),
            material: Some(primary(11)),
        }],
        ..node
    }])
    .unwrap();
    for (id, model) in [(23, light), (24, receiver)] {
        write_product(root, "model", id, &model.encode_cooked().unwrap());
    }
    edit_scene(&root.join("assets/box.scene.ron"), |scene| {
        scene.entities.clear();
        for id in [23, 24] {
            let mut row = SceneEntity::new(entity(id), "Model instance");
            row.set(&ModelScene3dSource {
                model: primary(id),
                material: None,
                enable_cameras: false,
                enable_shadows: true,
                animation_root: None,
                collider: "none".into(),
            })
            .unwrap();
            if id == 24 {
                row.set(&Lightmap3dSource::default()).unwrap();
            }
            scene.entities.push(row);
        }
    });
    cook(root);
    let report = json(run(
        root,
        BakeLightingOptions {
            mode: BakeLightingMode::MixedShadowmask,
            directional_lightmaps: true,
            samples: 1,
            atlas_size: 64,
            ..Default::default()
        },
    ));
    let bytes = read_output(root, &report);
    let scene = CookedScene::parse(&bytes).unwrap();
    let registry = registry();
    let prepared = scene.prepare(&registry).unwrap();
    let atlas = prepared
        .rows()
        .find_map(|row| row.get::<LightmapAtlas3d>())
        .unwrap();
    assert!(atlas.page_layout().directional);
    assert_eq!(atlas.page_layout().pages_per_set(), 5);
    assert_eq!(atlas.layer_count(), 5);
    let [light] = atlas.page_layout().shadowmask_lights.as_slice() else {
        panic!("expected one shadowmask light")
    };
    assert!(
        prepared
            .row(*light)
            .unwrap()
            .get::<DirectionalLight>()
            .unwrap()
            .shadows_enabled
    );
    assert!(
        prepared
            .row(entity(23))
            .unwrap()
            .get::<ModelScene3dSource>()
            .is_none()
    );
    assert_delivered(
        root,
        report["scenes"][0]["baked_asset_id"].as_str().unwrap(),
        &bytes,
    );
}

#[test]
fn static_without_lightmaps_keeps_direct_light_out_of_probe_and_grid() {
    check_static_volume_lighting(false);
}

#[test]
fn static_bakes_only_stripped_lights_into_probes_and_grids() {
    check_static_volume_lighting(true);
}

#[test]
fn dynamic_planar_parent_keeps_3d_children_out_of_the_static_bake() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    let path = root.join("assets/box.scene.ron");
    let mut children = Vec::new();
    edit_scene(&path, |scene| {
        children.extend(
            scene
                .entities
                .iter()
                .filter(|row| [entity(3), entity(8)].contains(&row.id))
                .cloned(),
        );
        scene
            .entities
            .retain(|row| [entity(1), entity(6)].contains(&row.id));
    });
    let options = || BakeLightingOptions {
        mode: BakeLightingMode::Static,
        samples: 1,
        bounces: 0,
        atlas_size: 64,
        ..Default::default()
    };
    cook(root);
    let report = json(run(root, options()));
    let (static_atlas, _) = decode_components(&read_output(root, &report));

    edit_scene(&path, |scene| {
        let mut parent = SceneEntity::new(entity(30), "Dynamic body");
        parent.set(&RigidBody2d::Dynamic).unwrap();
        parent
            .set(&nara_scene::components::ColliderSource::default())
            .unwrap();
        let mut relay = SceneEntity::new(entity(31), "Attachments");
        relay.parent = Some(parent.id);
        for child in &mut children {
            child.parent = Some(relay.id);
        }
        scene.entities.extend([parent, relay]);
        scene.entities.extend(children);
    });
    cook(root);
    let report = json(run(root, options()));
    let bytes = read_output(root, &report);
    let scene = CookedScene::parse(&bytes).unwrap();
    let mut registry = registry();
    registry.register::<RigidBody2d>().unwrap();
    let prepared = scene.prepare(&registry).unwrap();
    let receiver = prepared
        .row(entity(1))
        .unwrap()
        .get::<Lightmap3dSource>()
        .unwrap();
    let atlas = prepared
        .row(receiver.atlas.unwrap())
        .unwrap()
        .get::<LightmapAtlas3d>()
        .unwrap();
    assert_eq!(atlas.half_pixels(0), static_atlas.half_pixels(0));
    let mesh = prepared.row(entity(3)).unwrap();
    assert!(mesh.get::<Mesh3d>().is_some());
    assert!(mesh.get::<Lightmap3dSource>().is_none());
    assert!(
        prepared
            .row(entity(8))
            .unwrap()
            .get::<PointLight>()
            .is_some()
    );
    assert!(
        prepared
            .row(entity(6))
            .unwrap()
            .get::<DirectionalLight>()
            .is_none()
    );
    assert_delivered(
        root,
        report["scenes"][0]["baked_asset_id"].as_str().unwrap(),
        &bytes,
    );
}

fn check_static_volume_lighting(with_lightmap: bool) {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    let masks = [
        RenderLayers::DEFAULT,
        RenderLayers::layer(1),
        RenderLayers::from_layers(&[0, 1]),
    ];
    edit_scene(&root.join("assets/box.scene.ron"), |scene| {
        scene
            .entities
            .retain(|row| with_lightmap && row.id == entity(1));
        for (i, layers) in masks.into_iter().enumerate() {
            let mut volume = SceneEntity::new(entity(30 + i as u8), "Lighting volume");
            volume.set(&layers).unwrap();
            volume.set(&AmbientCubeGrid3d::default()).unwrap();
            volume.set(&IrradianceProbe3d::default()).unwrap();
            scene.entities.push(volume);
        }
        for (i, color) in [Color::rgb(1.0, 0.0, 0.0), Color::rgb(0.0, 1.0, 0.0)]
            .into_iter()
            .enumerate()
        {
            let mut light = SceneEntity::new(entity(40 + i as u8), "Light");
            light.set(&masks[i]).unwrap();
            light
                .set(&AmbientLight {
                    color,
                    intensity: 0.3,
                })
                .unwrap();
            light
                .set(&DirectionalLight {
                    color,
                    intensity: 4.0,
                    shadows_enabled: false,
                })
                .unwrap();
            scene.entities.push(light);
        }
    });
    cook(root);
    let report = json(run(
        root,
        BakeLightingOptions {
            mode: BakeLightingMode::Static,
            samples: 1,
            bounces: 0,
            atlas_size: 64,
            ..Default::default()
        },
    ));
    let bytes = read_output(root, &report);
    let scene = CookedScene::parse(&bytes).unwrap();
    let registry = registry();
    let prepared = scene.prepare(&registry).unwrap();
    for i in 0..3 {
        let volume = prepared.row(entity(30 + i)).unwrap();
        let probe = volume.get::<IrradianceProbe3d>().unwrap();
        let rgb = probe.sh.evaluate(Vec3::Z);
        let grid = volume.get::<AmbientCubeGrid3d>().unwrap();
        assert_eq!(rgb.y, 0.0, "live green light leaked into probe {i}");
        assert!(grid.irradiance.0.iter().all(|word| (word >> 9) & 511 == 0));
        let baked = with_lightmap && i != 1;
        assert_eq!(rgb.x > 0.1, baked);
        assert_eq!(grid.irradiance.0.iter().any(|word| word & 511 != 0), baked);
    }
    for (id, live) in [(40, !with_lightmap), (41, true)] {
        let light = prepared.row(entity(id)).unwrap();
        assert_eq!(light.get::<AmbientLight>().is_some(), live);
        assert_eq!(light.get::<DirectionalLight>().is_some(), live);
    }
}

#[test]
fn dry_run_rejects_an_atlas_set_that_exceeds_the_scene_byte_budget() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    edit_scene(&root.join("assets/box.scene.ron"), |scene| {
        let receiver = scene
            .entities
            .iter()
            .find(|row| row.id == entity(1))
            .unwrap()
            .clone();
        scene.entities = (31..39)
            .map(|i| SceneEntity {
                id: entity(i),
                ..receiver.clone()
            })
            .collect();
    });
    cook(root);
    let output = run(
        root,
        BakeLightingOptions {
            atlas_size: 2048,
            dry_run: true,
            ..Default::default()
        },
    );
    assert!(!output.ok, "{:?}", output.diagnostics);
    let report: Value = serde_json::to_value(output).unwrap();
    assert!(
        report["diagnostics"]
            .to_string()
            .contains("Cook entry byte budget"),
        "{report}"
    );
    assert!(!root.join("assets/baked-lighting").exists());
}

#[test]
fn batch_reports_scan_failures_and_does_not_publish_a_duplicate_baked_uuid() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    let first = json(run(
        root,
        BakeLightingOptions {
            dry_run: true,
            atlas_size: 64,
            ..Default::default()
        },
    ));
    let baked_id = first["scenes"][0]["baked_asset_id"].as_str().unwrap();
    for name in ["duplicate-a", "duplicate-b"] {
        fs::write(
            root.join(format!("assets/{name}.fixture")),
            b"conflicting UUID",
        )
        .unwrap();
        fs::write(
            root.join(format!("assets/{name}.fixture.meta")),
            format!(r#"AssetMeta(id: "{baked_id}", importer: "nara.raw", settings: ())"#),
        )
        .unwrap();
    }
    let failed = run(
        root,
        BakeLightingOptions {
            samples: 1,
            atlas_size: 64,
            ..Default::default()
        },
    );
    assert!(!failed.ok, "{:?}", failed.diagnostics);
    let report: Value = serde_json::to_value(failed).unwrap();
    let diagnostics = report["diagnostics"].to_string();
    assert!(
        diagnostics.contains("nara.assets.duplicate_asset_id"),
        "{diagnostics}"
    );
    assert!(!root.join("assets/baked-lighting").exists());
}

#[test]
fn parallel_tiles_match_serial_cooked_bytes() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    let options = BakeLightingOptions {
        samples: 8,
        atlas_size: 64,
        directional_lightmaps: true,
        mode: BakeLightingMode::MixedShadowmask,
        ..Default::default()
    };
    let bake = |threads| {
        let report =
            nara_bake_lighting::bake_project_lighting_with_threads(root, &options, threads, || {
                false
            });
        assert!(report.ok, "{:?}", report.diagnostics);
        let scene = &report.scenes[0];
        assert!(scene.probe_count > 0 && scene.atlas_texel_coverage > 0);
        (
            scene.content_hash.clone().unwrap(),
            fs::read(root.join(&scene.output)).unwrap(),
        )
    };
    let serial = bake(1);
    let parallel = bake(4);
    assert_eq!(serial.0, parallel.0);
    assert_eq!(serial.1, parallel.1);
}

#[test]
fn standalone_sky_lights_probes_outside_the_camera_mask() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    edit_scene(&root.join("assets/box.scene.ron"), |scene| {
        let mut sky = SceneEntity::new(entity(21), "Standalone sky");
        sky.set(&nara_render_data_3d::ProceduralSky::default())
            .unwrap();
        let mut camera = SceneEntity::new(entity(22), "Other layer");
        camera
            .set(&CameraSource {
                render_layers: Some(4),
                ..CameraSource::pbr_3d()
            })
            .unwrap();
        scene.entities.extend([sky, camera]);
    });
    cook(root);
    let report = json(run(
        root,
        BakeLightingOptions {
            samples: 16,
            atlas_size: 64,
            ..Default::default()
        },
    ));
    let bytes = read_output(root, &report);
    let (_, probe) = decode(&bytes);
    assert!(probe.enabled && probe.sh.evaluate(Vec3::Y).max_element() > 0.0);
    let scene = CookedScene::parse(&bytes).unwrap();
    let registry = registry();
    let prepared = scene.prepare(&registry).unwrap();
    assert!(
        prepared
            .row(entity(1))
            .unwrap()
            .get::<Lightmap3dSource>()
            .unwrap()
            .replaces_diffuse_ibl
    );
}
