use super::*;

#[test]
fn invalid_parallax_inputs_preserve_the_authored_placement() {
    let entity = Entity::from_raw_u32(1).unwrap();
    let parent = Entity::from_raw_u32(2).unwrap();
    let mapping =
        ViewMapping2d::from_orthographic_half_extents(nara_core::Mat3::IDENTITY, Vec2::ONE)
            .unwrap();
    let node = |parent_pose: Transform, layer: ParallaxLayer2d| {
        ParallaxScratch::default()
            .anchor(entity, 2, [0.0; 2], |id| {
                Some(if id == entity {
                    Node {
                        parent: Some(parent),
                        global: Some(GlobalTransform::IDENTITY),
                        local: Some([1.0, 1.0, 0.0]),
                        layer: Some(layer),
                        exempt: false,
                    }
                } else {
                    Node {
                        parent: None,
                        global: Some(GlobalTransform::from_transform(parent_pose)),
                        local: Some(parent_pose.translation.to_array().map(f64::from)),
                        layer: None,
                        exempt: false,
                    }
                })
            })
            .and_then(|anchor| anchor.placement(mapping))
    };
    let layer = ParallaxLayer2d {
        offset: Vec2::new(3.0, 5.0),
        factor: Vec2::ONE,
    };
    let parent_affine = Transform::from_scale(nara_core::Vec3::new(2.0, -3.0, 1.0));
    assert_eq!(
        node(parent_affine, layer).unwrap().presented,
        Vec2::new(6.0, -15.0)
    );
    assert_eq!(
        node(Transform::from_scale(nara_core::Vec3::X), layer)
            .unwrap()
            .presented,
        Vec2::X * 3.0
    );
    assert!(node(Transform::from_translation(nara_core::Vec3::NAN), layer).is_none());
    assert!(
        node(
            parent_affine,
            ParallaxLayer2d {
                factor: Vec2::splat(f32::INFINITY),
                ..layer
            }
        )
        .is_none()
    );
}

#[test]
fn root_layer_uses_the_accumulated_origin_only_in_the_movable_domain() {
    let entity = Entity::from_raw_u32(1).unwrap();
    let place = |origin, camera_x, x, exempt| {
        let mapping = ViewMapping2d::from_orthographic_half_extents(
            nara_core::Mat3::from_translation(Vec2::new(camera_x, 0.0)),
            Vec2::ONE,
        )
        .unwrap();
        ParallaxScratch::default()
            .anchor(entity, 1, origin, |_| {
                Some(Node {
                    parent: None,
                    global: Some(GlobalTransform::from_transform(Transform::from_xy(x, 0.0))),
                    local: Some([f64::from(x), 0.0, 0.0]),
                    layer: Some(ParallaxLayer2d {
                        offset: Vec2::X * 1028.0,
                        factor: Vec2::X * 0.5,
                    }),
                    exempt,
                })
            })
            .unwrap()
            .placement(mapping)
            .unwrap()
            .presented
            .x
            - camera_x
    };
    assert_eq!(place([0.0; 2], 2050.0, 2049.0, false), 3.0);
    assert_eq!(place([2048.0, 0.0], 2.0, 1.0, false), 3.0);
    assert_eq!(place([2048.0, 0.0], 2050.0, 2049.0, true), 3.0);
}

#[test]
fn global_only_relay_preserves_root_compensation_and_custom_disabled_exemption() {
    use nara_ecs::{Component, bevy_ecs::system::RunSystemOnce};

    #[derive(Component)]
    struct HiddenRelay;

    let mapping =
        ViewMapping2d::from_orthographic_half_extents(nara_core::Mat3::IDENTITY, Vec2::ONE)
            .unwrap();
    let mut world = World::new();
    world.register_disabling_component::<HiddenRelay>();
    world.insert_resource(WorldOriginOffset3d {
        accumulated_offset: [2048.0, 0.0, 0.0],
        ..Default::default()
    });
    let movable = world.spawn(GlobalTransform::IDENTITY).id();
    let exempt = world.spawn((OriginExempt, HiddenRelay)).id();
    for (parent, offset) in [(movable, 2051.0), (exempt, 3.0)] {
        let pose = Transform::from_xy(3.0, 0.0);
        let entity = world
            .spawn((
                ChildOf(parent),
                ParallaxLayer2d {
                    offset: Vec2::X * offset,
                    factor: Vec2::ZERO,
                },
                pose,
                GlobalTransform::from(pose),
            ))
            .id();
        let queried = world
            .run_system_once(move |scene: ParallaxScene| {
                scene.placement(entity, mapping).unwrap().presented
            })
            .unwrap();
        let direct = world_placement(&world, entity, mapping).unwrap().presented;
        assert_eq!(direct, Vec2::X * 3.0);
        assert_eq!(queried, direct);
    }
}

#[test]
fn rank_deficient_parent_maps_a_finite_parallax_offset_forward() {
    let mut world = World::new();
    let rotation = nara_core::Quat::from_xyzw(0.5, 0.5, 0.5, 0.5);
    let pose = Transform::from_rotation(rotation);
    let parent = world.spawn((pose, GlobalTransform::from(pose))).id();
    let child = world
        .spawn((
            ChildOf(parent),
            ParallaxLayer2d {
                offset: Vec2::X * 4.0,
                factor: Vec2::ZERO,
            },
            Transform::from_rotation(rotation.inverse()),
            GlobalTransform::IDENTITY,
        ))
        .id();
    let mapping =
        ViewMapping2d::from_orthographic_half_extents(nara_core::Mat3::IDENTITY, Vec2::ONE)
            .unwrap();
    assert_eq!(
        world_placement(&world, child, mapping).unwrap().presented,
        Vec2::Y * 4.0
    );
}
