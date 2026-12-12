use nara_asset::{Assets, allocate_anonymous_handle};
use nara_render_3d::{DirectionalLight, NotShadowCaster, WorldWind3d, WorldWindState3d};
use nara_scene::{FloatingOrigin3d, FloatingOriginSettings3d, spatial::ChildOf};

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

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn multi_mesh_preserves_sub_ulp_coverage_and_zero_motion_across_rebase() {
    let mut fixture = Fixture::new();
    let base = Vec3::X * 2_097_152.0;
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform3d::from_translation(base));
    let world = fixture.world();
    world.resource_mut::<FloatingOriginSettings3d>().enabled = false;
    world.entity_mut(camera).insert(FloatingOrigin3d);
    let handle = allocate_anonymous_handle().unwrap();
    world.get_resource_or_init::<Assets<MeshAsset>>().insert(
        handle,
        (*geometry::quad(Vec2::splat(0.36)).unwrap()).clone(),
    );
    world.spawn((
        MultiMesh3d::new(
            handle,
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(0.375, 0.0, -4.0)),
                ..Default::default()
            }])
            .unwrap(),
        ),
        Transform3d::from_translation(base),
    ));
    let mut harness = fixture.start();
    harness.frame();
    let before = harness.readback();
    assert!(before.at(69, 48).1 > 0.0, "sub-ulp left edge before rebase");

    harness.change(|world| world.resource_mut::<FloatingOriginSettings3d>().enabled = true);
    harness.frame();
    let temporal = harness.observe(camera).metadata.temporal;
    assert!(!temporal.reset_geometry);
    assert_eq!(temporal.world_origin_offset, base.as_dvec3().to_array());
    let after = harness.readback();
    for (old, new) in before.depth.iter().zip(&after.depth) {
        assert_eq!(*old > 0.0, *new > 0.0);
    }
    let max_motion = after
        .velocity
        .iter()
        .map(|velocity| velocity.abs().max_element())
        .fold(0.0, f32::max);
    assert!(max_motion < 1e-6, "maximum UV motion {max_motion}");
    after.capture("multi-mesh-sub-ulp-rebase", MsaaSamples::Off);
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn displacement_replays_the_world_basis_seen_by_the_submitted_material() {
    const SHADER: &str = r"
fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    let offset = select(0.0, 0.75, input.world_position.x > 4096.0);
    return VertexDisplacement(vec3f(offset, 0.0, 0.0), input.world_normal, input.world_tangent);
}
";
    let mut fixture = Fixture::new();
    let base = Vec3::X * 8192.0;
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform3d::from_translation(base));
    let world = fixture.world();
    world.resource_mut::<FloatingOriginSettings3d>().enabled = false;
    world.entity_mut(camera).insert(FloatingOrigin3d);
    let material = Material3d::from_wgsl_with_options(
        SHADER,
        Material3dOptions {
            vertex_bounds_padding: 0.75,
            ..Default::default()
        },
    )
    .unwrap();
    let position = Vec3::NEG_Z * 4.0;
    world.spawn((
        Mesh3d(geometry::quad(Vec2::splat(0.5)).unwrap()),
        Transform3d::from_translation(base + position),
        material,
    ));
    let mut harness = fixture.start();
    harness.frame();
    let before = harness.readback();
    assert!(before.at(82, 48).1 > 0.0);
    assert_eq!(before.at(64, 48).1, 0.0);

    harness.change(|world| world.resource_mut::<FloatingOriginSettings3d>().enabled = true);
    harness.frame();
    let current = harness.observe(camera);
    assert!(!current.metadata.temporal.reset_geometry);
    assert_eq!(current.metadata.temporal.prev_origin, Vec3::ZERO);
    let after = harness.readback();
    assert_eq!(after.at(82, 48).1, 0.0);
    let (velocity, depth) = after.at(64, 48);
    assert!(depth > 0.0);
    let mapping = current.view.mapping_3d().unwrap();
    let expected = projected(mapping, position) - projected(mapping, position + 0.75 * Vec3::X);
    assert_velocity(velocity, expected, current.view.viewport);
    after.capture("displacement-previous-world-basis", MsaaSamples::Off);
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn displacement_replays_the_submitted_wind_phase_after_a_rounding_rebase() {
    const SHADER: &str = r"
fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    let phase = input.wind_uv.x - input.local_position.x;
    let offset = select(0.0, 0.75, phase > 0.0625);
    return VertexDisplacement(vec3f(offset, 0.0, 0.0), input.world_normal, input.world_tangent);
}
";
    let mut fixture = Fixture::new();
    let eye = Vec3::X * 0.125;
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform3d::from_translation(eye));
    let origin_delta = Vec3::NEG_X * 2_097_152.0;
    let world = fixture.world();
    world.resource_mut::<FloatingOriginSettings3d>().enabled = false;
    world.spawn((
        FloatingOrigin3d,
        Transform3d::from_translation(origin_delta),
    ));
    world.insert_resource(WorldWindState3d(WorldWind3d {
        speed: 0.0,
        noise_scale: 1.0,
        ..Default::default()
    }));
    let material = Material3d::from_wgsl_with_options(
        SHADER,
        Material3dOptions {
            vertex_bounds_padding: 0.75,
            ..Default::default()
        },
    )
    .unwrap();
    let position = eye + Vec3::NEG_Z * 4.0;
    world.spawn((
        Mesh3d(geometry::quad(Vec2::splat(0.5)).unwrap()),
        Transform3d::from_translation(position),
        material,
    ));
    let mut harness = fixture.start();
    harness.frame();
    let before = harness.readback();
    assert!(before.at(82, 48).1 > 0.0);
    assert_eq!(before.at(64, 48).1, 0.0);

    harness.change(|world| world.resource_mut::<FloatingOriginSettings3d>().enabled = true);
    harness.frame();
    let current = harness.observe(camera);
    let temporal = current.metadata.temporal;
    assert!(!temporal.reset_geometry);
    assert_eq!(
        temporal.world_origin_offset,
        origin_delta.as_dvec3().to_array()
    );
    assert_eq!(temporal.world_position_f64(temporal.prev_origin).x, 0.0);
    let after = harness.readback();
    let (velocity, depth) = after.at(64, 48);
    assert!(depth > 0.0);
    assert_eq!(after.at(82, 48).1, 0.0);
    assert_velocity(
        velocity,
        Vec2::new(-18.0 / EXTENT.width as f32, 0.0),
        current.view.viewport,
    );
    after.capture("displacement-previous-wind-phase", MsaaSamples::Off);
}
