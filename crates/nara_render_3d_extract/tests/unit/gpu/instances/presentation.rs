use super::*;

#[test]
fn directed_static_cache_updates_without_canonical_changes_and_survives_degenerate_scale() {
    let mut world = World::new();
    let child = world
        .spawn((
            Mesh3d::from_mesh(triangle(MeshAttributes::default())),
            Transform::from_xyz(100.0, 0.0, 0.0),
        ))
        .id();
    propagate(&mut world);
    let mut table = InstanceTable::default();
    refresh(&mut table, &world);
    world.init_resource::<CameraPresentationPoses3d>();
    for position in [20.0, 21.0, 21.0] {
        world.increment_change_tick();
        world
            .resource_mut::<CameraPresentationPoses3d>()
            .insert_pose(child, Affine3A::from_translation(Vec3::X * position));
        refresh(&mut table, &world);
        let slot = table.authored_slot(child).unwrap();
        assert_eq!(table.draws[slot].transform.translation.x, position);
        assert_eq!(
            world.get::<GlobalTransform>(child).unwrap().translation().x,
            100.0
        );
    }
    world
        .resource_mut::<CameraPresentationPoses3d>()
        .clear_poses();
    refresh(&mut table, &world);
    assert_eq!(
        table.draws[table.authored_slot(child).unwrap()]
            .transform
            .translation
            .x,
        100.0
    );
    world
        .resource_mut::<CameraPresentationPoses3d>()
        .insert_pose(child, Affine3A::from_scale(Vec3::ZERO));
    refresh(&mut table, &world);
    assert!(table.order.is_empty());
    world
        .resource_mut::<CameraPresentationPoses3d>()
        .clear_poses();
    refresh(&mut table, &world);
    assert_eq!(
        table.draws[table.authored_slot(child).unwrap()]
            .transform
            .translation
            .x,
        100.0
    );
}

#[test]
fn directed_skin_palette_keeps_host_local_pose_and_rejects_missing_or_nonfinite_joints() {
    use nara_render_data::skinning::write_presentation_palette;
    let mut world = World::new();
    let joint = world
        .spawn(GlobalTransform::from_transform(Transform::from_xyz(
            101.0, 0.0, 0.0,
        )))
        .id();
    let skeleton = Arc::new(
        SkeletonAsset::new(vec![SkeletonJoint {
            name: "Joint".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        }])
        .unwrap(),
    );
    let skin = MeshSkin3d::new(skeleton, vec![joint]).unwrap();
    let mut poses = CameraPresentationPoses3d::default();
    poses.insert_pose(joint, Affine3A::from_translation(Vec3::X * 21.0));
    world.insert_resource(poses);
    let mut palette = Vec::new();
    write_presentation_palette(
        &skin,
        &world,
        Mat4::from_translation(Vec3::X * -20.0),
        &mut palette,
    );
    assert_eq!(palette, [Mat4::from_translation(Vec3::X)]);
    world.remove_resource::<CameraPresentationPoses3d>();
    write_presentation_palette(
        &skin,
        &world,
        Mat4::from_translation(Vec3::X * -100.0),
        &mut palette,
    );
    assert_eq!(palette, [Mat4::from_translation(Vec3::X)]);
    write_presentation_palette(&skin, &world, Mat4::NAN, &mut palette);
    assert!(palette.is_empty());
    world.despawn(joint);
    world.init_resource::<CameraPresentationPoses3d>();
    write_presentation_palette(&skin, &world, Mat4::IDENTITY, &mut palette);
    assert!(palette.is_empty());
}
