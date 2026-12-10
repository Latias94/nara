use nara_asset::{Assets, allocate_anonymous_handle};
use nara_render_3d::{DirectionalLight, NotShadowCaster};
use nara_scene::spatial::ChildOf;

use super::*;

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn multi_mesh_skin_preserves_instance_motion_and_shadows() {
    let mut fixture = Fixture::new();
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform3d::IDENTITY);
    let quad = geometry::quad(Vec2::splat(0.8)).unwrap();
    let skinned = MeshAsset::from_streams(
        quad.positions().to_vec(),
        quad.indices().clone(),
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0; 4],
                    weights: [1.0, 0.0, 0.0, 0.0],
                };
                quad.positions().len()
            ]),
            ..quad.attributes().clone()
        },
        quad.topology(),
        Vec::new(),
    )
    .unwrap();
    let world = fixture.world();
    let mesh = allocate_anonymous_handle().unwrap();
    world
        .get_resource_or_init::<Assets<MeshAsset>>()
        .insert(mesh, skinned);
    let host_pose = Transform3d::from_xyz(0.2, 0.0, -4.0)
        .with_rotation(Quat::from_rotation_z(0.25))
        .with_scale(Vec3::new(1.1, 0.85, 1.0));
    let placements = [Vec3::NEG_X, Vec3::X];
    let record = |translation| MultiMesh3dInstance {
        transform: Affine3A::from_translation(translation),
        ..Default::default()
    };
    let instances = MultiMesh3dInstances::new(placements.map(record).to_vec()).unwrap();
    let host = world
        .spawn((MultiMesh3d::new(mesh, instances), host_pose))
        .id();
    let joint = world.spawn((Transform3d::IDENTITY, ChildOf(host))).id();
    let skeleton = SkeletonAsset::new(vec![SkeletonJoint {
        name: "root".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        inverse_bind: Affine3A::IDENTITY,
    }])
    .unwrap();
    world
        .entity_mut(host)
        .insert(MeshSkin3d::new(Arc::new(skeleton), vec![joint]).unwrap());

    let mut harness = fixture.start();
    harness.frame();
    harness.readback().assert_all_zero();
    let offset = Vec3::new(0.18, 0.15, 0.0);
    let moved = [placements[0], placements[1] + 0.12 * Vec3::X];
    harness.change(|world| {
        world.get_mut::<Transform3d>(joint).unwrap().translation = offset;
        world
            .get_mut::<MultiMesh3d>(host)
            .unwrap()
            .instances
            .set_range(1, &[record(moved[1])])
            .unwrap();
    });
    harness.frame();
    let view = harness.observe(camera).view;
    let mapping = view.mapping_3d().unwrap();
    let pixels = harness.readback();
    let current = moved.map(|position| host_pose.affine().transform_point3(position + offset));
    for (position, placement) in current.into_iter().zip(placements) {
        let previous = host_pose.affine().transform_point3(placement);
        let screen = view.world_to_viewport_3d(position).unwrap();
        let (motion, depth) = pixels.at(screen.x as u32, screen.y as u32);
        let clip = mapping.world_to_clip_matrix() * position.extend(1.0);
        assert!(
            (depth - clip.z / clip.w).abs() < 1e-5,
            "instance depth at {screen:?}"
        );
        assert_velocity(
            motion,
            projected(mapping, position) - projected(mapping, previous),
            view.viewport,
        );
    }
    pixels.capture("multi-mesh-skin-motion", MsaaSamples::Off);

    harness
        .runner
        .renderer_mut()
        .passes_mut()
        .remove_post_process(PassId("test.motion_readback"))
        .unwrap();
    let angle = 0.49_f32;
    harness.change(|world| {
        let receiver = spawn_mesh(
            world,
            geometry::quad(Vec2::splat(6.0)).unwrap(),
            Vec3::NEG_Z * 6.0,
        );
        world.entity_mut(receiver).insert(NotShadowCaster);
        world.spawn((
            DirectionalLight {
                intensity: 2.0,
                shadows_enabled: true,
                ..Default::default()
            },
            Transform3d::from_rotation(Quat::from_rotation_x(angle)),
        ));
    });
    let frame = harness.frame();
    let shadowed = harness.runner.readback_primary(&frame).unwrap();
    if let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") {
        let path = std::path::PathBuf::from(directory).join("multi-mesh-skin-shadows.png");
        harness.runner.write_primary_png(&frame, path).unwrap();
    }
    harness.change(|world| world.get_mut::<MultiMesh3d>(host).unwrap().cast_shadows = false);
    let frame = harness.frame();
    let lit = harness.runner.readback_primary(&frame).unwrap();
    for center in current {
        let shadow = center + 2.0 * Vec3::new(0.0, angle.tan(), -1.0);
        let screen = view.world_to_viewport_3d(shadow).unwrap();
        let index = ((screen.y as u32 * EXTENT.width + screen.x as u32) * 4) as usize;
        assert!(
            lit[index].saturating_sub(shadowed[index]) > 20,
            "shadow at {screen:?}"
        );
    }
}
