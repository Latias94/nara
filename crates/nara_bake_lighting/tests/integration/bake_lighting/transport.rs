use nara_asset::{
    image::SamplerDescriptor,
    model::{AlphaMode, Indices, MeshTopology, SubMeshRange, TextureBinding3d, TextureUvSet},
};
use nara_core::Affine3A;
use nara_reflect::{ComponentTypeId, Schema};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{
    AreaLight3d, LightCookie3d, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances,
    NotShadowCaster, NotShadowReceiver,
};
use nara_scene::{components::RigidBody3d, spatial::Visibility};

use super::*;

#[test]
fn static_light_cookies_filter_lightmaps_and_probes() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    let scene_path = root.join("assets/box.scene.ron");
    write_product(root, "image", 21, &image([0, 0, 0, 255]));
    for kind in 6..=8 {
        for intensity in [0.0, 1.0] {
            edit_scene(&scene_path, |scene| {
                scene
                    .entities
                    .retain(|row| [1, 6, 7, 8, 11].map(entity).contains(&row.id));
                for row in scene
                    .entities
                    .iter_mut()
                    .filter(|row| [6, 7, 8].map(entity).contains(&row.id))
                {
                    row.set(&if row.id == entity(kind) {
                        Visibility::Visible
                    } else {
                        Visibility::Hidden
                    })
                    .unwrap();
                    row.set(
                        &Transform::from_translation(Vec3::Y * 2.0)
                            .try_looking_at(Vec3::ZERO, Vec3::Z)
                            .unwrap(),
                    )
                    .unwrap();
                    row.set(&LightCookie3d {
                        intensity,
                        ..LightCookie3d::from_asset(primary(21))
                    })
                    .unwrap();
                }
                let probe = scene
                    .entities
                    .iter_mut()
                    .find(|row| row.id == entity(11))
                    .unwrap();
                probe.parent = None;
                probe
                    .set(&Transform::from_translation(Vec3::Y * 0.5))
                    .unwrap();
            });
            cook(root);
            let output = bake_direct(root);
            let (atlas, probe) = decode(&output);
            let pixel = atlas_pixel(&atlas, 32, 32);
            if intensity == 0.0 {
                assert!(pixel.min_element() > 0.0, "light {kind}: {pixel:?}");
                assert!(probe.sh.coefficients()[0][0] > 0.0, "light {kind}");
            } else {
                assert!(
                    atlas
                        .half_pixels(0)
                        .iter()
                        .all(|pixel| pixel[..3] == [0; 3]),
                    "light {kind}: {pixel:?}"
                );
                assert_eq!(probe.sh.coefficients(), &[[0.0; 3]; 9], "light {kind}");
            }
        }
    }

    card(root, 8.0, 1.0, false, false);
    material(root, 13, Material3dDescriptor::default());
    edit_scene(&scene_path, |scene| {
        let mut card = SceneEntity::new(entity(3), "Bounce card");
        card.set(&Mesh3d::product(primary(3))).unwrap();
        card.set(&StandardMaterial::product(primary(13))).unwrap();
        scene.entities.push(card);
        let sun = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(6))
            .unwrap();
        sun.set(&Visibility::Visible).unwrap();
        sun.set(
            &Transform::from_translation(-Vec3::Y)
                .try_looking_at(Vec3::ZERO, Vec3::Z)
                .unwrap(),
        )
        .unwrap();
        sun.set(&DirectionalLight {
            intensity: std::f32::consts::PI,
            shadows_enabled: false,
            ..Default::default()
        })
        .unwrap();
        let point = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(8))
            .unwrap();
        point.set(&Visibility::Hidden).unwrap();
    });
    cook(root);
    assert_eq!(
        atlas_pixel(&baked_atlas(root, 1, false), 32, 32),
        Vec3::ZERO
    );
    edit_scene(&scene_path, |scene| {
        let sun = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(6))
            .unwrap();
        sun.set(&LightCookie3d {
            intensity: 0.0,
            ..LightCookie3d::from_asset(primary(21))
        })
        .unwrap();
    });
    cook(root);
    assert!(atlas_pixel(&baked_atlas(root, 1, false), 32, 32).min_element() > 0.5);
}

#[test]
fn multimesh_walls_cast_shadows_only_for_visible_instances() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    direct_fixture(root);
    card(root, 0.43, 0.0, false, false);
    for (visible_count, cast_shadows, blocked) in
        [(1, true, false), (2, false, false), (2, true, true)]
    {
        edit_scene(&root.join("assets/box.scene.ron"), |scene| {
            let wall = scene
                .entities
                .iter_mut()
                .find(|row| row.id == entity(3))
                .unwrap();
            wall.components
                .remove(&ComponentTypeId::new(Mesh3d::COMPONENT_ID));
            wall.set(&Transform::from_translation(Vec3::new(2.0, 1.0, 0.0)))
                .unwrap();
            let mut multi = MultiMesh3d::new(primary(3), Default::default());
            multi.material = Some(primary(13).into());
            multi.cast_shadows = cast_shadows;
            multi.visible_count = Some(visible_count);
            multi.instances = MultiMesh3dInstances::new(vec![
                MultiMesh3dInstance::default(),
                MultiMesh3dInstance {
                    transform: Affine3A::from_translation(-Vec3::X * 2.0),
                    ..Default::default()
                },
            ])
            .unwrap();
            wall.set(&multi).unwrap();
        });
        cook(root);
        let atlas = baked_atlas(root, 0, true);
        let center = atlas_pixel(&atlas, 32, 32);
        assert!(atlas_pixel(&atlas, 42, 32).min_element() > 0.3);
        if blocked {
            assert_eq!(center, Vec3::ZERO);
        } else {
            assert!(center.min_element() > 0.3);
        }
    }
}

#[test]
fn rectangular_lights_bake_direct_and_bounced_light_into_atlases_and_sh() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    card(root, 8.0, 1.0, false, false);
    material(root, 13, Material3dDescriptor::default());
    let path = root.join("assets/box.scene.ron");
    edit_scene(&path, |scene| {
        scene
            .entities
            .retain(|row| [1, 3, 6, 11].map(entity).contains(&row.id));
        let area = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(6))
            .unwrap();
        area.components
            .remove(&ComponentTypeId::new(DirectionalLight::COMPONENT_ID));
        area.set(
            &Transform::from_translation(Vec3::Y * 0.25)
                .try_looking_at(Vec3::Y, Vec3::Z)
                .unwrap(),
        )
        .unwrap();
        area.set(&AreaLight3d {
            intensity: 16.0,
            width: 2.0,
            height: 2.0,
            ..Default::default()
        })
        .unwrap();
        let probe = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(11))
            .unwrap();
        probe.parent = None;
        probe
            .set(&Transform::from_translation(Vec3::Y * 0.5))
            .unwrap();
    });
    cook(root);
    let output = |bounces, include_direct| {
        read_output(
            root,
            &json(run(
                root,
                BakeLightingOptions {
                    atlas_size: 64,
                    samples: 32,
                    bounces,
                    mode: if include_direct {
                        BakeLightingMode::Static
                    } else {
                        BakeLightingMode::Indirect
                    },
                    ..Default::default()
                },
            )),
        )
    };
    let (unlit, sh) = decode(&output(0, false));
    assert_eq!(atlas_pixel(&unlit, 32, 32), Vec3::ZERO);
    assert_eq!(sh.sh.coefficients(), &[[0.0; 3]; 9]);
    let indirect = output(1, false);
    let (atlas, probe) = decode(&indirect);
    assert!(atlas_pixel(&atlas, 32, 32).min_element() > 0.05);
    assert!(probe.sh.coefficients()[0][0] > 0.05);

    edit_scene(&path, |scene| {
        let area = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(6))
            .unwrap();
        let mut light = area.typed::<AreaLight3d>().unwrap().unwrap();
        light.two_sided = true;
        area.set(&light).unwrap();
    });
    cook(root);
    let direct = bake_direct(root);
    let (atlas, probe) = decode(&direct);
    assert!(atlas_pixel(&atlas, 32, 32).min_element() > 0.05);
    assert!(probe.sh.coefficients()[0][0] > 0.05);
    let registry = registry();
    let has_light = |bytes: &[u8]| {
        CookedScene::parse(bytes)
            .unwrap()
            .prepare(&registry)
            .unwrap()
            .row(entity(6))
            .unwrap()
            .get::<AreaLight3d>()
            .is_some()
    };
    assert!(has_light(&indirect));
    assert!(!has_light(&direct));
}

fn bake_direct(root: &Path) -> Vec<u8> {
    read_output(
        root,
        &json(run(
            root,
            BakeLightingOptions {
                atlas_size: 64,
                samples: 16,
                bounces: 0,
                mode: BakeLightingMode::Static,
                ..Default::default()
            },
        )),
    )
}

#[test]
fn alpha_cutout_shadows_sample_the_material_uvs() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    direct_fixture(root);
    let image = ImageAsset::new(
        ImageExtent::new(2, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255, 255, 255, 0, 255, 255, 255, 255],
    )
    .unwrap();
    write_product(root, "image", 21, &image.encode_cooked().unwrap());
    material(
        root,
        13,
        Material3dDescriptor {
            alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
            base_color_texture: Some(texture(21)),
            ..Default::default()
        },
    );
    cook(root);
    let atlas = baked_atlas(root, 0, true);
    let open = atlas_pixel(&atlas, 29, 32);
    let cut = atlas_pixel(&atlas, 34, 32);
    assert!(
        open.x > 0.3 && cut.x < 0.01,
        "clear {open:?}, opaque {cut:?}"
    );
}

#[test]
fn bounce_rays_sample_both_textures_and_ignore_a_single_sided_backface() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    direct_fixture(root);
    edit_scene(&root.join("assets/box.scene.ron"), |scene| {
        let sun = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(6))
            .unwrap();
        sun.set(
            &Transform::from_translation(-Vec3::Y)
                .try_looking_at(Vec3::ZERO, Vec3::Z)
                .unwrap(),
        )
        .unwrap();
        sun.set(&DirectionalLight {
            color: Color::WHITE,
            intensity: std::f32::consts::PI,
            shadows_enabled: false,
        })
        .unwrap();
    });
    write_product(root, "image", 21, &image([0, 255, 0, 255]));
    let red = ImageAsset::new(
        ImageExtent::new(4, 4),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        [255, 0, 0, 255].repeat(16),
    )
    .unwrap()
    .compress(ImageFormat::Bc7)
    .unwrap();
    write_product(root, "image", 22, &red.encode_cooked().unwrap());
    material(
        root,
        13,
        Material3dDescriptor {
            emissive: nara_core::LinearRgb::splat(2.0),
            emissive_texture: Some(texture(22)),
            base_color_texture: Some(texture(21)),
            ..Default::default()
        },
    );
    card(root, 8.0, 1.0, false, false);
    cook(root);
    let front = atlas_pixel(&baked_atlas(root, 0, false), 32, 32);
    let bounce = atlas_pixel(&baked_atlas(root, 1, false), 32, 32);
    assert!(
        front.x > 1.8 && front.y == 0.0 && front.z == 0.0,
        "emission {front:?}"
    );
    assert!(bounce.y > 0.9 && bounce.z == 0.0, "bounce {bounce:?}");
    card(root, 8.0, 1.0, true, false);
    cook(root);
    let back = atlas_pixel(&baked_atlas(root, 0, false), 32, 32);
    assert_eq!(back, Vec3::ZERO);
}

#[test]
fn shadows_respect_layers_visibility_static_eligibility_and_flags_far_from_origin() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    direct_fixture(root);
    card(root, 0.43, 0.025, false, true);
    let authored = root.join("assets/box.scene.ron");
    edit_scene(&authored, |scene| {
        let mut parent = SceneEntity::new(entity(20), "Far from origin");
        parent
            .set(&Transform::from_translation(Vec3::X * 1e6))
            .unwrap();
        scene.entities.push(parent);
        for row in &mut scene.entities {
            if [1, 3].map(entity).contains(&row.id) {
                row.parent = Some(entity(20));
            }
        }
    });
    let original = fs::read(&authored).unwrap();
    for case in 0..=6 {
        fs::write(&authored, &original).unwrap();
        edit_scene(&authored, |scene| {
            let row = |id| {
                scene
                    .entities
                    .iter()
                    .position(|row| row.id == entity(id))
                    .unwrap()
            };
            let (floor, card, sun) = (row(1), row(3), row(6));
            match case {
                1 => {
                    scene.entities[card].set(&RenderLayers::layer(1)).unwrap();
                }
                2 => {
                    let mut hidden = SceneEntity::new(entity(21), "Hidden caster parent");
                    hidden.parent = Some(entity(20));
                    hidden.set(&Visibility::Hidden).unwrap();
                    scene.entities[card].parent = Some(hidden.id);
                    scene.entities.push(hidden);
                }
                3 => {
                    scene.entities[card]
                        .set(&RigidBody3d::KinematicPosition)
                        .unwrap();
                }
                4 => {
                    scene.entities[card].set(&NotShadowCaster).unwrap();
                }
                5 => {
                    scene.entities[floor].set(&NotShadowReceiver).unwrap();
                }
                6 => {
                    scene.entities[sun]
                        .set(&DirectionalLight {
                            shadows_enabled: false,
                            intensity: 1.0,
                            ..Default::default()
                        })
                        .unwrap();
                }
                _ => {}
            }
        });
        cook(root);
        let atlas = baked_atlas(root, 0, true);
        let center = atlas_pixel(&atlas, 32, 32);
        if case == 0 {
            assert!(center.x < 0.01, "large-coordinate shadow {center:?}");
            let side = atlas_pixel(&atlas, 41, 32);
            assert!(
                side.x > 0.3,
                "an undrawn index range cast a shadow: {side:?}"
            );
        } else {
            assert!(center.x > 0.3, "case {case} left a shadow: {center:?}");
        }
    }
    edit_scene(&authored, |scene| {
        let floor = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(1))
            .unwrap();
        floor
            .components
            .retain(|id, _| id.as_str() != "nara.Lightmap3dSource");
    });
    cook(root);
    let dry = json(run(
        root,
        BakeLightingOptions {
            dry_run: true,
            atlas_size: 64,
            ..Default::default()
        },
    ));
    assert_eq!(
        dry["atlas_texel_coverage"], 0,
        "uncertified UV1 became a receiver"
    );
}

fn direct_fixture(root: &Path) {
    edit_scene(&root.join("assets/box.scene.ron"), |scene| {
        scene
            .entities
            .retain(|row| [1, 3, 6].map(entity).contains(&row.id));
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
            shadows_enabled: true,
        })
        .unwrap();
    });
}

fn material(root: &Path, id: u8, material: Material3dDescriptor) {
    let material = Material3dAsset::new(material).unwrap();
    write_product(root, "material", id, &material.encode_cooked().unwrap());
}

fn texture(id: u8) -> TextureBinding3d {
    TextureBinding3d {
        texture: primary(id).into(),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        uv_set: TextureUvSet::Uv0,
        uv_transform: Default::default(),
    }
}

fn card(root: &Path, extent: f32, y: f32, up: bool, undrawn: bool) {
    let mut positions = horizontal(extent, y, up).to_vec();
    let mut uv = vec![Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y];
    let mut indices = vec![0, 1, 2, 0, 2, 3];
    let mut ranges = Vec::new();
    if undrawn {
        positions.extend(horizontal(1.9, y + 0.1, up));
        uv.extend([Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y]);
        indices.extend([4, 5, 6, 4, 6, 7]);
        ranges.push(SubMeshRange {
            first_index: 0,
            index_count: 6,
        });
    }
    let mesh = MeshAsset::from_streams(
        positions,
        Indices::U16(indices),
        MeshAttributes {
            tex_coords_0: Some(uv),
            ..Default::default()
        },
        MeshTopology::TriangleList,
        ranges,
    )
    .unwrap();
    write_product(root, "mesh", 3, &mesh.encode_cooked().unwrap());
}

fn baked_atlas(root: &Path, bounces: u32, include_direct: bool) -> LightmapAtlas3d {
    let report = json(run(
        root,
        BakeLightingOptions {
            samples: 32,
            bounces,
            atlas_size: 64,
            mode: if include_direct {
                BakeLightingMode::Static
            } else {
                BakeLightingMode::Indirect
            },
            ..Default::default()
        },
    ));
    decode_components(&read_output(root, &report)).0
}

#[test]
fn mtoon_surfaces_receive_lightmaps_and_bounce_with_unit_diffuse_scale() {
    use nara_asset::model::{MToonDescriptor, ShadingModel3d};

    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture(root);
    card(root, 8.0, 1.0, false, false);
    let scene_path = root.join("assets/box.scene.ron");
    edit_scene(&scene_path, |scene| {
        scene
            .entities
            .retain(|row| [1, 6].map(entity).contains(&row.id));
        let mut bounce = SceneEntity::new(entity(3), "Bounce card");
        bounce.set(&Mesh3d::product(primary(3))).unwrap();
        bounce.set(&StandardMaterial::product(primary(13))).unwrap();
        scene.entities.push(bounce);
        let sun = scene
            .entities
            .iter_mut()
            .find(|row| row.id == entity(6))
            .unwrap();
        sun.set(&Visibility::Visible).unwrap();
        sun.set(
            &Transform::from_translation(-Vec3::Y)
                .try_looking_at(Vec3::ZERO, Vec3::Z)
                .unwrap(),
        )
        .unwrap();
        sun.set(&DirectionalLight {
            intensity: std::f32::consts::PI,
            shadows_enabled: false,
            ..Default::default()
        })
        .unwrap();
    });

    // Baseline: dielectric PBR floor (11) and bounce card (13) have diffuse scale = 1.0.
    material(root, 11, Material3dDescriptor::default());
    material(root, 13, Material3dDescriptor::default());
    cook(root);
    let pbr_bounce = atlas_pixel(&baked_atlas(root, 1, false), 32, 32);
    assert!(pbr_bounce.min_element() > 0.5, "{pbr_bounce:?}");

    // MToon floor + bounce card with high metallic/transmission must still accept lightmaps
    // and bounce with diffuse scale = 1.0 (matching dielectric PBR).
    let mtoon = Material3dDescriptor {
        shading_model: ShadingModel3d::MToon,
        metallic: 0.95,
        transmission_factor: 0.8,
        mtoon: Some(Box::new(MToonDescriptor::default())),
        ..Default::default()
    };
    material(root, 11, mtoon.clone());
    material(root, 13, mtoon);
    cook(root);
    let mtoon_bounce = atlas_pixel(&baked_atlas(root, 1, false), 32, 32);
    assert!(
        (mtoon_bounce - pbr_bounce).abs().max_element() < 1e-3,
        "MToon bounce {mtoon_bounce:?} diverged from unit-diffuse PBR {pbr_bounce:?}"
    );
}
