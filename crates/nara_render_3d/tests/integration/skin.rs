use nara_app::App;
use nara_asset::model::SkeletonAsset;
use nara_asset::model::SkeletonJoint;
use nara_core::Mat4;
use nara_core::{Affine3A, Vec3};
use nara_ecs::World;
use nara_scene::spatial::GlobalTransform;
use nara_scene::spatial::{ChildOf, SpatialPlugin, Transform};
use std::sync::Arc;

use nara_animation::MeshSkin3d;

#[test]
fn skin_palettes_use_completed_mesh_space_and_withdraw_when_a_joint_despawns() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let mesh = world
        .spawn(Transform::from_translation(Vec3::new(42.0, 0.0, 0.0)))
        .id();
    let root = world.spawn((Transform::default(), ChildOf(mesh))).id();
    let child = world
        .spawn((Transform::from_translation(3.0 * Vec3::Y), ChildOf(root)))
        .id();
    let skeleton = SkeletonAsset::new(vec![
        SkeletonJoint {
            name: "Tip".into(),
            parent: Some(1),
            local_transform: Affine3A::from_translation(Vec3::Y),
            inverse_bind: Affine3A::from_translation(-Vec3::Y),
        },
        SkeletonJoint {
            name: "Root".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        },
    ])
    .unwrap();
    let binding = MeshSkin3d::new(Arc::new(skeleton), vec![child, root]).unwrap();
    app.update().unwrap();
    let mut palette = Vec::new();
    let mesh_from_world = app
        .world()
        .get::<GlobalTransform>(mesh)
        .unwrap()
        .matrix()
        .inverse();
    binding.write_palette(app.world(), mesh_from_world, &mut palette);
    assert_eq!(
        palette,
        [Mat4::from_translation(2.0 * Vec3::Y), Mat4::IDENTITY]
    );

    app.world_mut().unwrap().entity_mut(root).despawn();
    binding.write_palette(app.world(), mesh_from_world, &mut palette);
    assert!(palette.is_empty());
}

#[test]
fn extraction_palette_and_socket_share_the_completed_ik_pose() {
    use nara_animation::{BoneSocket, BoneSocketTarget, PosePostProcessPlugin, TwoBoneIk3d};
    use nara_app::CoreStage;

    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let mesh = world.spawn(Transform::from_xyz(10.0, 1.0, -2.0)).id();
    let root = world.spawn((Transform::IDENTITY, ChildOf(mesh))).id();
    let mid = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(root)))
        .id();
    let tip = world
        .spawn((Transform::from_translation(Vec3::X), ChildOf(mid)))
        .id();
    let target = Vec3::new(10.8, 2.0, -1.7);
    world.spawn(TwoBoneIk3d::new(root, mid, tip, target));
    let socket = world
        .spawn(BoneSocket::new(BoneSocketTarget::Entity(tip.into())))
        .id();
    let skeleton = SkeletonAsset::new(vec![
        SkeletonJoint {
            name: "Root".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        },
        SkeletonJoint {
            name: "Mid".into(),
            parent: Some(0),
            local_transform: Affine3A::from_translation(Vec3::X),
            inverse_bind: Affine3A::from_translation(-Vec3::X),
        },
        SkeletonJoint {
            name: "Tip".into(),
            parent: Some(1),
            local_transform: Affine3A::from_translation(Vec3::X),
            inverse_bind: Affine3A::from_translation(-2.0 * Vec3::X),
        },
    ])
    .unwrap();
    world
        .entity_mut(mesh)
        .insert(MeshSkin3d::new(Arc::new(skeleton), vec![root, mid, tip]).unwrap());
    app.add_systems(CoreStage::Extract, move |world: &mut World| {
        let mesh_from_world = world
            .get::<GlobalTransform>(mesh)
            .unwrap()
            .matrix()
            .inverse();
        let binding = world.get::<MeshSkin3d>(mesh).unwrap();
        let mut palette = Vec::new();
        binding.write_palette(world, mesh_from_world, &mut palette);
        assert_eq!(palette.len(), 3);
        let skinned_tip = palette[2].transform_point3(2.0 * Vec3::X);
        let socket = world.get::<GlobalTransform>(socket).unwrap().translation();
        assert!(skinned_tip.distance(mesh_from_world.transform_point3(socket)) < 1e-4);
        assert!(socket.distance(target) < 1e-4);
    })
    .unwrap();
    app.update().unwrap();
}

#[cfg(not(target_family = "wasm"))]
#[path = "../common/mod.rs"]
mod common;

#[cfg(not(target_family = "wasm"))]
mod gpu_native {
    use super::*;
    use nara_animation::SkinPoseBuffer3d;
    use nara_asset::model::{
        Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, ShadingModel3d,
        VertexSkin,
    };
    use nara_core::Color;
    use nara_render_3d::{
        Camera, CameraProjection, Gpu3dPass, Mesh3d, SelectionMask3dPass, StandardMaterial,
    };
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameBuilder,
        RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket, RenderLayerMask,
        RenderTarget, RenderViewId, ViewLoadOp, ViewPipelineId, ViewportRect,
        gpu::{Renderer, post_process::HdrSettings},
        graph::PassId,
    };

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn animated_flat_fk_matches_ecs_color_and_selection_across_frames() {
        let gpu = nara_render_host::OffscreenRunner::request_gpu(
            if cfg!(target_os = "macos") {
                Some(wgpu::Backends::METAL)
            } else {
                None
            },
            None,
        )
        .unwrap();
        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let extent = Extent2d::new(64, 64).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let target =
            || RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let scene = target();
        let mask = target().with_post_process_mode(PostProcessMode::Disabled);
        let projection = CameraProjection::Orthographic {
            zoom: 1.0,
            height: 4.0,
            near: 0.1,
            far: 20.0,
        };
        let eye = Transform::from_xyz(0.0, 0.0, 3.0);
        let camera = world
            .spawn((
                Camera {
                    projection,
                    ..Camera::pbr_3d()
                },
                eye,
                HdrSettings::linear(),
            ))
            .id();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Image(scene.image()),
            order: 0,
            viewport,
            mapping: projection
                .view_mapping(eye.matrix(), viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let vertex = |weight| VertexSkin {
            joints: [1, 0, 0, 0],
            weights: [weight, 1.0 - weight, 0.0, 0.0],
        };
        let mesh = MeshAsset::new(
            vec![
                Vec3::new(-0.25, -0.5, 0.0),
                Vec3::new(0.25, -0.5, 0.0),
                Vec3::new(0.25, 0.5, 0.0),
                Vec3::new(-0.25, 0.5, 0.0),
            ],
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                skin: Some(vec![vertex(1.0), vertex(1.0), vertex(0.75), vertex(0.75)]),
                ..Default::default()
            },
        )
        .unwrap();
        let material = Material3dAsset::new(Material3dDescriptor {
            shading_model: ShadingModel3d::Unlit,
            base_color: Color::WHITE,
            ..Default::default()
        })
        .unwrap();
        let host = world
            .spawn((
                Mesh3d::from_mesh(Arc::new(mesh)),
                StandardMaterial::from_asset(Arc::new(material)),
                Transform::IDENTITY,
            ))
            .id();
        let shoulder = world.spawn((Transform::IDENTITY, ChildOf(host))).id();
        let hand = world.spawn((Transform::IDENTITY, ChildOf(shoulder))).id();
        let joint = |name: &str, parent| SkeletonJoint {
            name: name.into(),
            parent,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        };
        let skeleton =
            SkeletonAsset::new(vec![joint("shoulder", None), joint("hand", Some(0))]).unwrap();
        let skin = MeshSkin3d::new(Arc::new(skeleton), [shoulder, hand]).unwrap();
        world.entity_mut(host).insert(skin.clone());
        let separate_owner = world.spawn(Transform::IDENTITY).id();

        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
            .unwrap();
        renderer
            .passes_mut()
            .register_overlay(
                PassId("test.skin_mask"),
                SelectionMask3dPass::new(mask.image(), camera, |_, _| Some(true)),
            )
            .unwrap();
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let full = SkinPoseBuffer3d::from_skin(&skin).unwrap();
        let mut flat = full.clone();
        flat.clear_ecs_sync_joints();
        let selective = full.clone().with_ecs_sync_palette_joints([0]);
        let mut reference = Vec::new();
        let mut frame_index = 0;
        for (owner, mut buffer) in [
            (host, full),
            (host, flat.clone()),
            (host, selective),
            (separate_owner, flat),
        ] {
            // Remove residual ECS motion between runs. Unmirrored bones stay at rest.
            for joint in [shoulder, hand] {
                app.world_mut()
                    .unwrap()
                    .entity_mut(joint)
                    .insert(Transform::IDENTITY);
            }
            if owner != host {
                app.world_mut()
                    .unwrap()
                    .entity_mut(host)
                    .remove::<SkinPoseBuffer3d>()
                    .insert(skin.clone().with_pose_owner(owner));
                app.update().unwrap();
            }
            for (step, x) in [-1.0, 1.0].into_iter().enumerate() {
                let world = app.world_mut().unwrap();
                let ik = !buffer.ecs_sync_bones().is_empty();
                buffer.pose_mut().mutate_locals_all(|locals| {
                    locals[0].translation.x = if ik { 0.0 } else { 0.25 };
                    locals[1].translation.x = x - 0.25;
                });
                if owner == host {
                    buffer.sync_selected_ecs_transforms(&skin, world);
                    if ik {
                        world
                            .entity_mut(shoulder)
                            .insert(Transform::from_xyz(0.25, 0.0, 0.0));
                    }
                    world.entity_mut(host).insert(buffer.clone());
                    app.update().unwrap();
                } else {
                    // Only the owner changes. Even spatial propagation must leave the mesh alone.
                    world.increment_change_tick();
                    world.entity_mut(owner).insert(buffer.clone());
                }
                frame_index += 1;
                let mut frame = RenderFrameBuilder::new(source, frame_index, &views);
                frame.add_image(scene);
                frame.add_image(mask);
                let rendered = renderer
                    .render_frame(app.world(), &frame.build().unwrap(), &[])
                    .unwrap();
                let pixels = [scene, mask].map(|target| {
                    let (_, output) = rendered
                        .images
                        .iter()
                        .find(|(packet, _)| packet.image() == target.image())
                        .unwrap();
                    common::read_image(&gpu, output)
                });
                renderer.check_errors().unwrap();
                for image in &pixels {
                    assert!(
                        image[32 * 64 + [18, 46][step]][0] > 127,
                        "frame {frame_index} missed the posed hand"
                    );
                    assert_eq!(
                        image[32 * 64 + 32][0],
                        0,
                        "frame {frame_index} still covers bind pose"
                    );
                }
                if buffer.is_full_ecs_sync() {
                    reference.push(pixels);
                } else {
                    assert_eq!(
                        pixels, reference[step],
                        "frame {frame_index} differs from ECS"
                    );
                }
            }
        }
    }
}

#[test]
fn skin_winding_accounts_for_mixed_and_missing_influences() {
    use nara_asset::model::VertexSkin;
    use nara_render_data_3d::skinning::{SkinWinding, skin_joint_range};
    let reflected = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    let singular = Mat4::from_scale(Vec3::new(0.0, 1.0, 1.0));
    let vertex = |joint| VertexSkin {
        joints: [joint, u16::MAX, 0, 0],
        weights: [1.0, 0.0, 0.0, 0.0],
    };
    let classify = |palette: &[Mat4], skin: &[VertexSkin]| {
        SkinWinding::from_palette(palette, || skin_joint_range(skin))
    };
    let skin = [vertex(0), vertex(1)];
    assert_eq!(classify(&[], &skin), SkinWinding::Positive);
    assert_eq!(
        SkinWinding::from_palette(&[Mat4::IDENTITY, Mat4::IDENTITY], || {
            panic!("positive palettes do not need mesh skin metadata")
        }),
        SkinWinding::Positive
    );
    assert_eq!(
        classify(&[reflected], &[vertex(0)]),
        SkinWinding::UniformReflection(0)
    );
    assert_eq!(
        classify(&[Mat4::IDENTITY, reflected], &[vertex(1)]),
        SkinWinding::UniformReflection(1)
    );
    assert_eq!(
        classify(&[reflected, reflected], &skin),
        SkinWinding::UniformReflection(0)
    );
    for palette in [
        &[reflected, Mat4::IDENTITY][..],
        &[reflected, singular],
        &[reflected, Mat4::from_translation(Vec3::X) * reflected],
        &[reflected],
    ] {
        assert_eq!(classify(palette, &skin), SkinWinding::Uncertain);
    }
    assert_eq!(classify(&[reflected], &[vertex(1)]), SkinWinding::Positive);
}
