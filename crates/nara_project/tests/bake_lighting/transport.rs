use nara_asset::{
    image::SamplerDescriptor,
    model::{
        Indices, MaterialAlphaMode, MaterialTexture, MeshTopology, SubMeshRange, TextureUvSet,
    },
};
use nara_render_data::{NotShadowCaster, NotShadowReceiver, RenderLayers};
use nara_scene::{components::RigidBody3dSource, spatial::Visibility};

use super::*;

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
            alpha_mode: MaterialAlphaMode::Mask { cutoff: 0.5 },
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
        sun.set(&Transform3d::looking_at(-Vec3::Y, Vec3::ZERO, Vec3::Z).unwrap())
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
            emissive: Vec3::splat(2.0),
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
            .set(&Transform3d::from_translation(Vec3::X * 1e6))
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
                        .set(&RigidBody3dSource {
                            mode: "kinematic".into(),
                        })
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
    let dry = json(run(root, &["--dry-run", "--atlas-size", "64"]));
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
        sun.set(&Transform3d::looking_at(Vec3::Y, Vec3::ZERO, Vec3::Z).unwrap())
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

fn texture(id: u8) -> MaterialTexture {
    MaterialTexture {
        image: primary(id),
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
    let bounces = bounces.to_string();
    let mut args = vec![
        "--samples",
        "32",
        "--bounces",
        &bounces,
        "--atlas-size",
        "64",
    ];
    if include_direct {
        args.push("--include-direct");
    }
    decode_components(&read_output(root, &json(run(root, &args)))).0
}
