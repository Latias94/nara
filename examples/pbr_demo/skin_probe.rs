use std::{error::Error, sync::Arc, time::Duration};

use nara::{
    asset::{
        AssetProductRef,
        model::{
            Material3dAsset, Material3dDescriptor, MaterialTexture, MeshAsset, MeshAttributes,
            SkeletonAsset, SkeletonJoint, TextureUvSet, VertexSkin,
        },
    },
    core::{Affine3A, Vec4},
    prelude::*,
    render_core::ViewportRect,
    render_wgpu::{Renderer, post_process::HdrSettings},
};

use super::{read_image, render_images};

const VIEW_SIDE: u32 = 64;
const CENTERS: [f32; 2] = [-0.5, 0.5];
const HANDEDNESS: [f32; 2] = [1.0, -1.0];
const NORMAL_TEXEL: [u8; 4] = [191, 191, 218, 255];

pub(super) fn verify(renderer: &mut Renderer) -> Result<(), Box<dyn Error>> {
    let extent = Extent2d::new(2 * VIEW_SIDE, VIEW_SIDE).unwrap();
    let target = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    let mut app = App::new();
    app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;
    let world = app.world_mut()?;
    world.insert_resource(HdrSettings::default());
    world.resource_mut::<RenderImageTargets>().insert(target);
    for (index, z, rotation) in [
        (0, 2.0, Quat::IDENTITY),
        (1, -2.0, Quat::from_rotation_y(std::f32::consts::PI)),
    ] {
        world.spawn((
            Camera3d {
                target: RenderTarget::Image(target.image()),
                viewport: ViewportRect::new(index * VIEW_SIDE, 0, VIEW_SIDE, VIEW_SIDE),
                clear_color: (index == 0).then_some(Color::TRANSPARENT),
                order: index as i32,
                projection: Projection3d::Orthographic {
                    viewport_height: 2.0,
                    near: 0.1,
                    far: 10.0,
                },
                ..Default::default()
            },
            Transform3d {
                rotation,
                ..Transform3d::from_translation(z * Vec3::Z)
            },
        ));
    }

    let normal_map = AssetProductRef::primary("b820a068-da62-41b0-89bd-7e8916baa857".parse()?);
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<ImageAsset>(normal_map)?;
    world.resource_mut::<Assets<ImageAsset>>().insert(
        handle,
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            NORMAL_TEXEL.to_vec(),
        )?,
    );
    let material = |double_sided| {
        Material3dAsset::new(Material3dDescriptor {
            double_sided,
            normal_texture: Some(MaterialTexture {
                image: normal_map,
                sampler: Default::default(),
                uv_set: TextureUvSet::Uv0,
                uv_transform: Default::default(),
            }),
            ..Default::default()
        })
        .map(|asset| StandardMaterial(Arc::new(asset)))
    };
    let materials = [material(false)?, material(true)?];

    // Each root joint controls one quad in the rigid-weight fixture.
    let corners = [(-0.3, -0.6), (0.3, -0.6), (0.3, 0.6), (-0.3, 0.6)];
    let mesh = Arc::new(MeshAsset::new(
        CENTERS
            .into_iter()
            .flat_map(|center| corners.map(|(x, y)| Vec3::new(center + x, y, 0.0)))
            .collect(),
        vec![0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7],
        MeshAttributes {
            normals: Some(vec![Vec3::Z; 8]),
            tangents: Some(
                HANDEDNESS
                    .into_iter()
                    .flat_map(|handedness| [Vec4::new(1.0, 0.0, 0.0, handedness); 4])
                    .collect(),
            ),
            skin: Some(
                (0..2)
                    .flat_map(|joint| {
                        [VertexSkin {
                            joints: [joint; 4],
                            weights: [1.0, 0.0, 0.0, 0.0],
                        }; 4]
                    })
                    .collect(),
            ),
            ..Default::default()
        },
    )?);
    let mut blended_attributes = mesh.attributes().clone();
    blended_attributes.skin = Some(vec![
        VertexSkin {
            joints: [0, 1, 0, 0],
            weights: [0.5, 0.5, 0.0, 0.0],
        };
        mesh.positions().len()
    ]);
    let blended_mesh = Arc::new(MeshAsset::from_streams(
        mesh.positions().to_vec(),
        mesh.indices().clone(),
        blended_attributes,
        mesh.topology(),
        Vec::new(),
    )?);
    let skeleton = Arc::new(SkeletonAsset::new(
        CENTERS
            .into_iter()
            .map(|center| SkeletonJoint {
                name: String::new(),
                parent: None,
                local_transform: Affine3A::from_translation(center * Vec3::X),
                inverse_bind: Affine3A::from_translation(-center * Vec3::X),
            })
            .collect(),
    )?);
    mesh.validate_skin(&skeleton)?;
    blended_mesh.validate_skin(&skeleton)?;
    let visualize = Material3d::from_wgsl(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.world_normal * 0.5 + vec3f(0.5); }",
    )?;
    let sample = world
        .spawn((Mesh3d(mesh), materials[0].clone(), visualize))
        .id();
    let joints = CENTERS.map(|center| {
        world
            .spawn((
                Transform3d::from_translation(center * Vec3::X),
                ChildOf(sample),
            ))
            .id()
    });
    world
        .entity_mut(sample)
        .insert(MeshSkin3d::new(skeleton, joints.to_vec())?);

    let mut runtime = RuntimeInstance::start(app)?;
    let mut frame = 0;
    for (material, double_sided) in materials.iter().zip([false, true]) {
        runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.entity_mut(sample).insert(material.clone());
            })
        })?;
        for world_sign in [1.0, -1.0] {
            for skin_signs in [[1.0, 1.0], [-1.0, -1.0], [1.0, -1.0]] {
                let mixed = skin_signs[0] != skin_signs[1];
                runtime.with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        set_pose(
                            world,
                            sample,
                            joints,
                            world_sign,
                            skin_signs.map(|sign| Vec3::new(sign, 1.0, 1.0)),
                            !mixed,
                        );
                    })
                })?;
                runtime.drive(Duration::from_millis(17))?;
                frame += 1;
                let output = render_images(renderer, &runtime, frame)?;
                let pixels = read_image(renderer.context(), &output, extent)?;
                for (view, face_sign) in [1.0, -1.0].into_iter().enumerate() {
                    for (part, skin_sign) in skin_signs.into_iter().enumerate() {
                        let posed_x = CENTERS[part] * if mixed { 1.0 } else { skin_sign };
                        let clip_x = posed_x * world_sign * face_sign;
                        let expected = if face_sign > 0.0 || double_sided || mixed {
                            normal_pixel(world_sign * skin_sign, HANDEDNESS[part], face_sign)
                        } else {
                            [0; 4]
                        };
                        if let Some(actual) = mismatch(&pixels, extent, view, clip_x, expected) {
                            return Err(format!(
                                "Skin normal mismatch (world {world_sign}, palette {skin_signs:?}, double_sided {double_sided}, face {face_sign}, part {part}): {actual:?} vs {expected:?}"
                            ).into());
                        }
                    }
                }
            }
        }
    }

    // Both joints reflect, but their equal-weight blend is a half turn with positive winding.
    runtime.with_driver_scope(|scope| {
        scope.with_world_mut(|world| {
            world
                .entity_mut(sample)
                .insert((Mesh3d(blended_mesh), materials[0].clone()));
        })
    })?;
    for world_sign in [1.0, -1.0] {
        runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                set_pose(
                    world,
                    sample,
                    joints,
                    world_sign,
                    [Vec3::new(-2.0, 1.0, 1.0), Vec3::new(1.0, -2.0, 1.0)],
                    true,
                );
            })
        })?;
        runtime.drive(Duration::from_millis(17))?;
        frame += 1;
        let output = render_images(renderer, &runtime, frame)?;
        let pixels = read_image(renderer.context(), &output, extent)?;
        for (view, face_sign) in [1.0, -1.0].into_iter().enumerate() {
            for (center, handedness) in CENTERS.into_iter().zip(HANDEDNESS) {
                let clip_x = -0.5 * center * world_sign * face_sign;
                let expected = normal_pixel(-world_sign, -handedness, face_sign);
                if let Some(actual) = mismatch(&pixels, extent, view, clip_x, expected) {
                    return Err(format!(
                        "Blended reflection normal mismatch (world {world_sign}, face {face_sign}, center {center}): {actual:?} vs {expected:?}"
                    ).into());
                }
            }
        }
    }
    renderer.check_errors()?;
    runtime.finish()?;
    println!("Mirrored skin: {frame} poses verified from both sides with signed tangents");
    Ok(())
}

fn set_pose(
    world: &mut World,
    sample: Entity,
    joints: [Entity; 2],
    world_sign: f32,
    scales: [Vec3; 2],
    about_origin: bool,
) {
    world.get_mut::<Transform3d>(sample).unwrap().scale.x = world_sign;
    for ((joint, scale), center) in joints.into_iter().zip(scales).zip(CENTERS) {
        let mut transform = world.get_mut::<Transform3d>(joint).unwrap();
        transform.scale = scale;
        transform.translation.x = if about_origin {
            center * scale.x
        } else {
            center
        };
    }
}

fn mismatch(
    pixels: &[[u8; 4]],
    extent: Extent2d,
    view: usize,
    clip_x: f32,
    expected: [u8; 4],
) -> Option<[u8; 4]> {
    let x = view * VIEW_SIDE as usize + ((clip_x * 0.5 + 0.5) * VIEW_SIDE as f32) as usize;
    let at = (extent.height / 2 * extent.width) as usize + x;
    let actual = pixels[at];
    (actual[3] != expected[3]
        || actual[..3]
            .iter()
            .zip(&expected[..3])
            .any(|(&a, &b)| a.abs_diff(b) > 3))
    .then_some(actual)
}

fn normal_pixel(tangent_sign: f32, handedness: f32, face_sign: f32) -> [u8; 4] {
    let [red, green, blue, _] = NORMAL_TEXEL.map(f32::from);
    let tangent_normal = Vec3::new(red, green, blue);
    let signed = (tangent_normal * (2.0 / 255.0) - Vec3::ONE).normalize()
        * Vec3::new(tangent_sign, handedness, face_sign);
    let [r, g, b] = (signed * 0.5 + Vec3::splat(0.5)).to_array().map(|linear| {
        let srgb = 1.055 * linear.powf(1.0 / 2.4) - 0.055;
        (srgb * 255.0).round() as u8
    });
    [r, g, b, 255]
}
