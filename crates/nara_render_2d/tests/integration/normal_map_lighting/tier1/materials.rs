use std::f32::consts::{FRAC_PI_2, FRAC_PI_4};

use nara_asset::add_asset;
use nara_core::{Color, Vec2, Vec3};
use nara_render_2d::{
    Bone2d, MeshSkin2d, Skeleton2d, SkinWeight2d,
    lighting::{PointLight2d, Unlit2d},
    material::{AlphaMode, SamplerDescriptor},
    mesh2d::{Mesh2d, Mesh2dAsset, Mesh2dPlugin, Mesh2dVertex},
    sprite::Sprite,
    tilemap::{TileAtlasLayout, TileCell, TileCoord, TileIndex, TileRotation, TileSet, Tilemap},
};
use nara_render_data::{
    DirectionalLight2d, Emissive2d, LightMaskChannel2d, LightReceiver2d, LightSurface2d,
    LocalLightOptics2d,
};
use nara_scene::spatial::{ChildOf, Transform};

use super::{HdrFrame, PIXEL_CENTER, Probe, TOLERANCE, assert_pixel, finish, rectangle, scene};
use crate::normal_map_lighting::{image_asset, normal_pixel};

pub(super) fn quad(skinned: bool) -> Mesh2dAsset {
    let vertices = [
        ([-0.6, -0.6], [0.0, 1.0]),
        ([0.6, -0.6], [1.0, 1.0]),
        ([0.6, 0.6], [1.0, 0.0]),
        ([-0.6, 0.6], [0.0, 0.0]),
    ]
    .map(|(position, uv)| Mesh2dVertex {
        position: Vec2::from_array(position),
        uv: Vec2::from_array(uv),
        color: [1.0; 4],
    })
    .to_vec();
    let indices = vec![0, 1, 2, 0, 2, 3];
    if skinned {
        Mesh2dAsset::new_skinned(vertices, indices, vec![SkinWeight2d::rigid(0); 4]).unwrap()
    } else {
        Mesh2dAsset::new(vertices, indices).unwrap()
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn tile_surface_maps_clamp_linear_filtering_to_the_selected_atlas_tile() {
    let (mut app, image, _) = scene(Color::BLACK);
    let world = app.world_mut().unwrap();
    let albedo = image_asset(world, 2, 1, [[0, 0, 0, 255]; 2]);
    let specular = image_asset(world, 2, 1, [[255, 0, 0, 255], [0, 255, 0, 32]]);
    let mask = image_asset(world, 2, 1, [[255; 4], [0, 255, 255, 255]]);
    let normal = image_asset(world, 2, 1, [normal_pixel(Vec3::Z); 2]);
    let tileset = add_asset(
        world,
        TileSet::from_image(albedo, TileAtlasLayout::grid(Vec2::ONE, 2, 1))
            .with_sampler(SamplerDescriptor::LINEAR_CLAMP),
    )
    .unwrap();
    let mut tilemap = Tilemap::new(Vec2::splat(2.0)).with_tileset(tileset);
    tilemap.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
    let map = world
        .spawn((
            tilemap,
            Transform::from_xy(-1.0, -1.0),
            LightSurface2d {
                specular: Color::WHITE,
                roughness: 1.0,
                specular_roughness_map: Some(specular.into()),
                mask_map: Some(mask.into()),
                ..Default::default()
            },
            Emissive2d {
                color: Color::rgb(0.0, 0.0, 1.0),
                intensity: 0.3,
                mask_channel: LightMaskChannel2d::R,
                ..Default::default()
            },
        ))
        .id();
    world.spawn(DirectionalLight2d {
        elevation: FRAC_PI_2,
        intensity: 0.6,
        casts_shadows: false,
        ..Default::default()
    });
    let mut probe = Probe::new(app, image);
    for normal_map in [None, Some(normal.into())] {
        probe.edit(|world| world.get_mut::<LightSurface2d>(map).unwrap().normal_map = normal_map);
        let frame = HdrFrame::read(&mut probe);
        for position in [PIXEL_CENTER, Vec2::new(0.975, PIXEL_CENTER.y)] {
            assert_pixel(
                frame.at(position),
                [0.6 * 3.0 / std::f32::consts::TAU, 0.0, 0.3, 1.0],
                TOLERANCE,
                "roughness, specular color and emission retain the selected tile's texels",
            );
        }
    }
    finish(probe);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn sprite_tile_static_and_skinned_surface_normals_follow_their_tangent_frames() {
    let (mut app, image, _) = scene(Color::BLACK);
    app.add_plugins(Mesh2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let toward = image_asset(world, 1, 1, [normal_pixel(Vec3::new(0.8, 0.0, 0.6))]);
    let away = image_asset(world, 1, 1, [normal_pixel(Vec3::new(-0.8, 0.0, 0.6))]);
    let surface = LightSurface2d {
        normal_map: Some(toward.into()),
        ..Default::default()
    };
    let positions = [-2.4, -0.8, 0.8, 2.4].map(|offset| PIXEL_CENTER + Vec2::X * offset);
    let sprite = rectangle(world, positions[0], Vec2::splat(1.2), Color::WHITE);
    world.entity_mut(sprite).insert(surface.clone());
    let tile_color = image_asset(world, 2, 1, [[255; 4], [64, 64, 64, 255]]);
    let tile_normal = image_asset(
        world,
        2,
        1,
        [
            normal_pixel(Vec3::new(0.8, 0.0, 0.6)),
            normal_pixel(Vec3::new(-0.8, 0.0, 0.6)),
        ],
    );
    let tileset = add_asset(
        world,
        TileSet::from_image(tile_color, TileAtlasLayout::grid(Vec2::ONE, 2, 1)),
    )
    .unwrap();
    let mut tilemap = Tilemap::new(Vec2::splat(1.2)).with_tileset(tileset);
    tilemap.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
    let tile = world
        .spawn((
            tilemap,
            LightSurface2d {
                normal_map: Some(tile_normal.into()),
                ..Default::default()
            },
            Transform::from_translation((positions[1] - Vec2::splat(0.6)).extend(0.0)),
        ))
        .id();
    let static_geometry = add_asset(world, quad(false)).unwrap();
    let static_mesh = world
        .spawn((
            Mesh2d::new(static_geometry),
            surface.clone(),
            Transform::from_translation((positions[2]).extend(0.0)),
        ))
        .id();
    let skinned_geometry = add_asset(world, quad(true)).unwrap();
    let skin = world
        .spawn((
            Mesh2d::new(skinned_geometry),
            MeshSkin2d {
                normal_map: Some(toward.into()),
                ..Default::default()
            },
            Transform::from_translation((positions[3]).extend(0.0)),
        ))
        .id();
    let bone = world.spawn((Bone2d::default(), ChildOf(skin))).id();
    world.entity_mut(skin).insert(Skeleton2d {
        joints: vec![bone.into()],
    });
    let sun = world
        .spawn(DirectionalLight2d {
            direction: Vec2::NEG_X,
            elevation: FRAC_PI_4,
            intensity: 0.6,
            casts_shadows: false,
            ..Default::default()
        })
        .id();
    let mut probe = Probe::new(app, image);
    let expected = 0.6 * 1.4 / 2.0_f32.sqrt();
    let frame = HdrFrame::read(&mut probe);
    for position in positions {
        assert_pixel(
            frame.at(position),
            [expected, expected, expected, 1.0],
            0.009,
            "matching normal response across draw variants",
        );
    }
    probe.edit(|world| {
        world.get_mut::<Sprite>(sprite).unwrap().flip_x = true;
        world.get_mut::<Tilemap>(tile).unwrap().set_cell(
            TileCoord::new(0, 0),
            TileCell::new(TileIndex::new(0)).with_flip(true, false),
        );
        world.get_mut::<Transform>(static_mesh).unwrap().scale.x = -1.0;
        world.get_mut::<Transform>(bone).unwrap().rotation =
            nara_core::Quat::from_rotation_z(std::f32::consts::PI);
    });
    let frame = HdrFrame::read(&mut probe);
    for position in positions {
        assert_pixel(
            frame.at(position),
            [0.0, 0.0, 0.0, 1.0],
            0.009,
            "reflected or deformed tangent normal points away",
        );
    }
    probe.edit(|world| {
        world.get_mut::<Sprite>(sprite).unwrap().flip_x = false;
        world.get_mut::<LightSurface2d>(sprite).unwrap().normal_map = Some(away.into());
        world.get_mut::<Tilemap>(tile).unwrap().set_cell(
            TileCoord::new(0, 0),
            TileCell::new(TileIndex::new(0)).with_rotation(TileRotation::Ccw90),
        );
        world.get_mut::<Transform>(static_mesh).unwrap().scale = nara_core::Vec3::ONE;
        world.get_mut::<Transform>(static_mesh).unwrap().rotation =
            nara_core::Quat::from_rotation_z(FRAC_PI_2);
        world.get_mut::<Transform>(bone).unwrap().rotation =
            nara_core::Quat::from_rotation_z(FRAC_PI_2);
    });
    let frame = HdrFrame::read(&mut probe);
    let rotated = 0.6 * 0.6 / 2.0_f32.sqrt();
    assert_pixel(
        frame.at(positions[0]),
        [0.0, 0.0, 0.0, 1.0],
        0.009,
        "surface normal override updates live",
    );
    for position in &positions[1..] {
        assert_pixel(
            frame.at(*position),
            [rotated, rotated, rotated, 1.0],
            0.009,
            "tile and mesh rotations preserve tangent handedness",
        );
    }
    probe.edit(|world| {
        world.get_mut::<DirectionalLight2d>(sun).unwrap().direction = Vec2::NEG_Y;
        world.entity_mut(skin).insert(surface);
    });
    let frame = HdrFrame::read(&mut probe);
    for position in &positions[1..] {
        assert_pixel(
            frame.at(*position),
            [expected, expected, expected, 1.0],
            0.009,
            "counterclockwise rotations aim the tangent toward the new key light",
        );
    }
    finish(probe);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn mesh_uv_tangents_survive_reflection_and_strong_camera_shear() {
    use glam::{DAffine3, DMat3, DVec3};
    use nara_scene::spatial::SpatialAffineOverride;

    let (mut app, image, camera) = scene(Color::BLACK);
    app.add_plugins(Mesh2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let normal = image_asset(world, 1, 1, [normal_pixel(Vec3::new(0.8, 0.0, 0.6))]);
    let vertices = [
        Vec2::new(-8.0, -8.0),
        Vec2::new(8.0, -8.0),
        Vec2::new(8.0, 8.0),
        Vec2::new(-8.0, 8.0),
    ]
    .map(|position| Mesh2dVertex {
        position,
        uv: Vec2::new(position.y, position.x) / 16.0 + Vec2::splat(0.5),
        color: [1.0; 4],
    });
    let indices = vec![0, 1, 2, 0, 2, 3];
    let mesh = add_asset(
        world,
        Mesh2dAsset::new(vertices.to_vec(), indices.clone()).unwrap(),
    )
    .unwrap();
    let skin = add_asset(
        world,
        Mesh2dAsset::new_skinned(vertices.to_vec(), indices, vec![SkinWeight2d::rigid(0); 4])
            .unwrap(),
    )
    .unwrap();
    let drawn = world
        .spawn((
            Mesh2d::new(mesh),
            LightSurface2d {
                normal_map: Some(normal.into()),
                ..Default::default()
            },
            Transform::from_scale(Vec3::new(-1.0, 1.0, 1.0)),
        ))
        .id();
    let joint = world.spawn(Bone2d::default()).id();
    world.spawn(DirectionalLight2d {
        direction: Vec2::NEG_Y,
        elevation: 0.0,
        intensity: 1.0,
        casts_shadows: false,
        ..Default::default()
    });
    let mut probe = Probe::new(app, image);
    let expected = [0.8, 0.8, 0.8, 1.0];
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        expected,
        0.012,
        "reflected stock mesh uses +Y for +U",
    );
    probe.edit(|world| {
        world.entity_mut(drawn).insert((
            Mesh2d::new(skin),
            Transform::IDENTITY,
            MeshSkin2d::default(),
            Skeleton2d {
                joints: vec![joint.into()],
            },
        ));
    });
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        expected,
        0.012,
        "identity skin has the same UV basis",
    );
    probe.edit(|world| {
        world
            .entity_mut(camera)
            .insert(SpatialAffineOverride(DAffine3 {
                matrix3: DMat3::from_cols(
                    DVec3::new(1.0, 1.0, 0.0),
                    DVec3::Y * 2_f64.powi(-18),
                    DVec3::Z,
                ),
                translation: DVec3::ZERO,
            }));
    });
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        expected,
        0.025,
        "camera shear preserves the world-space tangent",
    );
    finish(probe);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn cookie_reflection_and_shear_keep_both_mapping_rows_in_tiled_and_raster_lighting() {
    use glam::{DAffine3, DMat3, DVec3};
    use nara_render_core::gpu::GpuFeatureTier;
    use nara_scene::spatial::SpatialAffineOverride;

    for tier in [None, Some(GpuFeatureTier::DownlevelNoCompute)] {
        let (mut app, image, _) = scene(Color::BLACK);
        let world = app.world_mut().unwrap();
        rectangle(world, PIXEL_CENTER, Vec2::splat(4.0), Color::WHITE);
        let cookie = image_asset(
            world,
            2,
            2,
            [
                [255, 0, 0, 255],
                [0, 255, 0, 255],
                [0, 0, 255, 255],
                [255; 4],
            ],
        );
        let light = world
            .spawn((
                PointLight2d::default().with_radius(2.0),
                LocalLightOptics2d {
                    cookie: Some(cookie.into()),
                    ..Default::default()
                },
                Transform::from_xy(PIXEL_CENTER.x, PIXEL_CENTER.y),
            ))
            .id();
        let mut probe = Probe::with_tier(app, image, tier);
        let sample = PIXEL_CENTER + Vec2::new(0.4, 0.8);
        assert!(HdrFrame::read(&mut probe).at(sample)[2] < 0.04);
        probe.edit(|world| {
            world
                .entity_mut(light)
                .insert(SpatialAffineOverride(DAffine3 {
                    matrix3: DMat3::from_cols(DVec3::X, DVec3::new(0.6, -0.8, 0.0), DVec3::Z),
                    translation: DVec3::new(
                        f64::from(PIXEL_CENTER.x),
                        f64::from(PIXEL_CENTER.y),
                        0.0,
                    ),
                }));
        });
        let reflected = HdrFrame::read(&mut probe).at(sample);
        probe.edit(|world| {
            world.entity_mut(light).remove::<LocalLightOptics2d>();
        });
        let unmasked = HdrFrame::read(&mut probe).at(sample);
        assert!(unmasked[0] > 0.15);
        assert_pixel(
            reflected,
            unmasked,
            TOLERANCE,
            "the reflected sheared basis selects the white texel at the same world radius",
        );
        finish(probe);
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn authored_height_and_blinn_specular_use_half_vector_roughness_and_linear_surface_map() {
    let (mut app, image, _) = scene(Color::BLACK);
    let world = app.world_mut().unwrap();
    let specular_map = image_asset(world, 1, 1, [[128, 255, 64, 128]]);
    let receiver = rectangle(world, PIXEL_CENTER, Vec2::splat(3.0), Color::BLACK);
    world.entity_mut(receiver).insert((
        LightReceiver2d::default(),
        LightSurface2d {
            specular: Color::rgb(0.08, 0.08, 0.08),
            roughness: 0.2,
            ..Default::default()
        },
    ));
    world.spawn((
        PointLight2d {
            radius: 8.0,
            intensity: 0.7,
            color: Color::WHITE,
        },
        LocalLightOptics2d {
            height: Some(1.0),
            ..Default::default()
        },
        Transform::from_translation(PIXEL_CENTER.extend(0.0)),
    ));
    let mut probe = Probe::new(app, image);
    let off_axis = PIXEL_CENTER + Vec2::X * 0.8;
    for roughness in [0.2, 0.4, 0.8, 1.0] {
        probe
            .edit(|world| world.get_mut::<LightSurface2d>(receiver).unwrap().roughness = roughness);
        let frame = HdrFrame::read(&mut probe);
        let peak = frame.at(PIXEL_CENTER)[0];
        assert!(
            peak > 0.01,
            "black albedo must not erase a specular lobe: {peak}"
        );
        let normal_dot_light = 1.0 / 1.64_f32.sqrt();
        let normal_dot_half = ((1.0 + normal_dot_light) * 0.5).sqrt();
        let exponent = (2.0 / (roughness * roughness) - 2.0).max(1.0);
        let expected_ratio = 0.9_f32.powi(2) * normal_dot_light * normal_dot_half.powf(exponent);
        let actual_ratio = frame.at(off_axis)[0] / peak;
        assert!(
            (actual_ratio - expected_ratio).abs() < 0.025,
            "roughness={roughness}, ratio={actual_ratio}, expected={expected_ratio}"
        );
    }
    probe.edit(|world| world.get_mut::<LightReceiver2d>(receiver).unwrap().height = 0.8);
    let raised = HdrFrame::read(&mut probe).at(off_axis)[0];
    probe.edit(|world| world.get_mut::<LightReceiver2d>(receiver).unwrap().height = 0.0);
    let floor = HdrFrame::read(&mut probe).at(off_axis)[0];
    assert!(
        raised < floor * 0.5,
        "authored physical height changes light vector: {raised} vs {floor}"
    );

    let effective_roughness = 0.5 * 128.0 / 255.0;
    probe.edit(|world| {
        world.get_mut::<LightSurface2d>(receiver).unwrap().roughness = effective_roughness
    });
    let reference = HdrFrame::read(&mut probe).at(PIXEL_CENTER)[0];
    probe.edit(|world| {
        let mut surface = world.get_mut::<LightSurface2d>(receiver).unwrap();
        surface.roughness = 0.5;
        surface.specular_roughness_map = Some(specular_map.into());
    });
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        [
            reference * 128.0 / 255.0,
            reference,
            reference * 64.0 / 255.0,
            1.0,
        ],
        0.008,
        "linear surface RGB and roughness alpha",
    );
    finish(probe);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn emissive_coverage_is_applied_once_for_straight_premultiplied_cutout_and_additive() {
    let (mut app, image, _) = scene(Color::BLACK);
    let world = app.world_mut().unwrap();
    let receiver = rectangle(
        world,
        PIXEL_CENTER,
        Vec2::splat(2.0),
        Color::rgb(0.1, 0.2, 0.3),
    );
    let mask = image_asset(world, 1, 1, [[128, 255, 255, 255]]);
    let sampled_alpha = image_asset(world, 1, 1, [[255, 255, 255, 128]]);
    world.entity_mut(receiver).insert((
        Emissive2d {
            color: Color::rgb(0.8, 0.4, 0.2),
            intensity: 1.0,
            gi_strength: 20.0,
            ..Default::default()
        },
        LightSurface2d {
            mask_map: Some(mask.into()),
            ..Default::default()
        },
    ));
    let mut probe = Probe::new(app, image);
    let clear = [0.009, 0.013, 0.021];
    for (tint_alpha, textured) in [(1.0, false), (0.5, false), (0.5, true), (1.0, true)] {
        let alpha = tint_alpha * if textured { 128.0 / 255.0 } else { 1.0 };
        for blend in [
            nara_asset::BlendMode::Straight,
            nara_asset::BlendMode::Premultiplied,
            nara_asset::BlendMode::Additive,
        ] {
            probe.edit(|world| {
                let mut sprite = world.get_mut::<Sprite>(receiver).unwrap();
                sprite.material.alpha_mode = AlphaMode::Blend(blend);
                sprite.material.tint.a = tint_alpha;
                sprite.material.texture = textured.then(|| sampled_alpha.into());
            });
            let expected = std::array::from_fn(|channel| {
                if channel == 3 {
                    1.0
                } else {
                    let background = if blend == nara_asset::BlendMode::Additive {
                        clear[channel]
                    } else {
                        clear[channel] * (1.0 - alpha)
                    };
                    [0.8, 0.4, 0.2][channel] * alpha + background
                }
            });
            assert_pixel(
                HdrFrame::read(&mut probe).at(PIXEL_CENTER),
                expected,
                TOLERANCE,
                "emissive draw coverage once",
            );
        }
    }
    for (alpha, expected) in [
        (0.49, [clear[0], clear[1], clear[2], 1.0]),
        (0.51, [0.8, 0.4, 0.2, 1.0]),
    ] {
        probe.edit(|world| {
            let mut sprite = world.get_mut::<Sprite>(receiver).unwrap();
            sprite.material.alpha_mode = AlphaMode::Mask { cutoff: 0.5 };
            sprite.material.tint.a = alpha;
            sprite.material.texture = None;
        });
        assert_pixel(
            HdrFrame::read(&mut probe).at(PIXEL_CENTER),
            expected,
            TOLERANCE,
            "cutout emission coverage",
        );
    }
    probe.edit(|world| {
        let mut sprite = world.get_mut::<Sprite>(receiver).unwrap();
        sprite.material.alpha_mode = AlphaMode::Opaque;
        sprite.material.tint.a = 1.0;
        world.entity_mut(receiver).insert(Unlit2d);
        world.get_mut::<Emissive2d>(receiver).unwrap().mask_channel = LightMaskChannel2d::R;
    });
    let factor = 128.0 / 255.0;
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        [
            0.1 + 0.8 * factor,
            0.2 + 0.4 * factor,
            0.3 + 0.2 * factor,
            1.0,
        ],
        TOLERANCE,
        "Unlit and emission are orthogonal",
    );
    finish(probe);
}
