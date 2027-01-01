use nara_scene::{
    FloatingOrigin3d,
    spatial::{
        ChildOf, DAffine3, GlobalTransform, OriginExempt, OriginRebaseRefreshAttachments,
        SpatialAffineOverride, propagate_dirty_entities,
    },
};

use super::*;

const REBASE: f32 = 4096.0;

#[test]
fn authored_mesh_ray_uses_the_actual_cross_domain_attachment_displacement() {
    #[derive(Resource)]
    struct Attachment {
        parent: Entity,
        target: Entity,
        entity: Entity,
    }

    let world_x = REBASE + 3.0;
    let mut app = App::new();
    app.add_systems(
        WorldOriginRebase,
        (|world: &mut nara_ecs::World| -> nara_ecs::SystemResult {
            let attachment = world.resource::<Attachment>();
            let parent = world
                .get::<GlobalTransform>(attachment.parent)
                .unwrap()
                .translation();
            let target = world
                .get::<GlobalTransform>(attachment.target)
                .unwrap()
                .translation();
            let entity = attachment.entity;
            world
                .entity_mut(entity)
                .insert(SpatialAffineOverride(DAffine3::from_translation(
                    (target - parent).as_dvec3(),
                )));
            propagate_dirty_entities(world, &[entity])
        })
        .in_set(OriginRebaseRefreshAttachments),
    )
    .unwrap();
    let mut fixture = Fixture::with_app(app, Mat4::from_translation(Vec3::NEG_X * world_x));
    let world = fixture.app.world_mut().unwrap();
    let attached = fixture.mesh;
    let parent = world.spawn(Transform::from_xyz(REBASE, 0.0, 0.0)).id();
    let target = world
        .spawn((Transform::from_xyz(world_x, 0.0, 0.5), OriginExempt))
        .id();
    world
        .entity_mut(attached)
        .insert((ChildOf(parent), Transform::from_xyz(3.0, 0.0, 0.5)));
    world.insert_resource(Attachment {
        parent,
        target,
        entity: attached,
    });
    fixture.app.step_fixed(Duration::from_millis(20)).unwrap();
    fixture.send(true, [pointer_move(CENTER)]);
    let before = fixture.hits().get(0).unwrap().1.unwrap();
    assert_eq!(
        (before.entity, before.point),
        (attached, Vec3::new(world_x, 0.0, 0.75))
    );
    fixture
        .app
        .world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xyz(REBASE, 0.0, 0.0)));
    fixture.app.step_fixed(Duration::from_millis(20)).unwrap();
    assert_eq!(
        fixture
            .app
            .world()
            .get::<GlobalTransform>(parent)
            .unwrap()
            .translation(),
        Vec3::ZERO
    );
    assert_eq!(
        fixture
            .app
            .world()
            .get::<GlobalTransform>(attached)
            .unwrap()
            .translation(),
        Vec3::new(world_x, 0.0, 0.5)
    );

    fixture.send(true, [pointer_move(CENTER)]);
    assert_eq!(fixture.hits().get(0).unwrap().1, Some(before));
}

#[cfg(feature = "physics-3d")]
#[test]
fn equal_distance_colliders_across_origin_domains_keep_physics_identity_order() {
    use nara_physics3d::Collider3d;
    use nara_scene::EntityIdentity;

    let mut fixture = Fixture::with_projection(Mat4::from_translation(Vec3::NEG_X * REBASE));
    let world = fixture.app.world_mut().unwrap();
    world.despawn(fixture.mesh);
    let shape = Collider3d::Cuboid {
        half_extents: Vec3::splat(0.125),
    };
    let pose = Transform::from_xyz(REBASE, 0.0, 0.5);
    let exempt = world.spawn((shape.clone(), pose, OriginExempt)).id();
    let movable = world.spawn((shape, pose)).id();
    let loser = exempt.min(movable);
    let winner = exempt.max(movable);
    world.entity_mut(loser).insert(EntityIdentity(
        "00000000-0000-0000-0000-000000000002".parse().unwrap(),
    ));
    world.entity_mut(winner).insert(EntityIdentity(
        "00000000-0000-0000-0000-000000000001".parse().unwrap(),
    ));
    fixture.app.step_fixed(Duration::from_millis(20)).unwrap();
    let physics = fixture.app.world().resource::<PhysicsWorld3d>();
    let hit = physics
        .cast_ray(
            Vec3::new(REBASE, 0.0, 1.0),
            Vec3::NEG_Z,
            1.0,
            PhysicsQueryFilter3d::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(hit.entity, winner);
    fixture.send(true, [pointer_move(CENTER)]);
    let before = fixture.hits().get(0).unwrap().1.unwrap();
    assert_eq!((before.entity, before.distance), (winner, hit.distance));

    fixture
        .app
        .world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xyz(REBASE, 0.0, 0.0)));
    fixture.app.step_fixed(Duration::from_millis(20)).unwrap();
    assert_eq!(
        fixture
            .app
            .world()
            .get::<GlobalTransform>(movable)
            .unwrap()
            .translation()
            .x,
        0.0
    );
    assert_eq!(
        fixture
            .app
            .world()
            .get::<GlobalTransform>(exempt)
            .unwrap()
            .translation()
            .x,
        REBASE
    );

    fixture.send(true, [pointer_move(CENTER)]);
    let after = fixture.hits().get(0).unwrap().1.unwrap();
    assert_eq!((after.entity, after.distance), (winner, before.distance));
    assert_eq!(after.point.x, if winner == exempt { REBASE } else { 0.0 });
}

#[cfg(feature = "physics-3d")]
#[test]
fn cross_domain_tied_support_survives_rebase_and_spawn_order() {
    use nara_ecs::bevy_ecs::system::RunSystemOnce;
    use nara_physics3d::Collider3d;
    use nara_scene::EntityIdentity;
    for reverse in [false, true] {
        let mut fixture = Fixture::new();
        let world = fixture.app.world_mut().unwrap();
        world.despawn(fixture.mesh);
        let [a, b] = std::array::from_fn(|_| world.spawn_empty().id());
        let (floor, sphere) = if reverse { (b, a) } else { (a, b) };
        world.entity_mut(floor).insert((
            Collider3d::Cuboid {
                half_extents: Vec3::ONE,
            },
            Transform::from_xyz(REBASE, -1., 0.),
            EntityIdentity("00000000-0000-0000-0000-000000000002".parse().unwrap()),
        ));
        world.entity_mut(sphere).insert((
            Collider3d::Sphere { radius: 5. },
            Transform::from_xyz(REBASE + 3., -4., 0.),
            OriginExempt,
            EntityIdentity("00000000-0000-0000-0000-000000000001".parse().unwrap()),
        ));
        for rebased in [false, true] {
            if rebased {
                fixture
                    .app
                    .world_mut()
                    .unwrap()
                    .spawn((FloatingOrigin3d, Transform::from_xyz(REBASE, 0., 0.)));
            }
            fixture.app.step_fixed(Duration::from_millis(20)).unwrap();
            for zero in [0.0, -0.0] {
                let ray = PresentedRay3d {
                    view_layers: nara_core::RenderLayerMask::DEFAULT,
                    window: WindowId::PRIMARY,
                    frame_index: fixture.presentation.frame_index,
                    presentation: fixture.presentation,
                    target: RenderTarget::Window(WindowId::PRIMARY),
                    camera: fixture.camera,
                    view: fixture.view,
                    ray: Ray3d::new(Vec3::new(REBASE, 1., zero), Vec3::new(zero, -1., zero))
                        .unwrap(),
                    raster_position: CENTER,
                    far_distance: Some(2.),
                };
                let mut cast = |exclude| {
                    let mut options = RayPick3d::default();
                    options.physics.as_mut().unwrap().exclude = exclude;
                    fixture
                        .app
                        .world_mut()
                        .unwrap()
                        .run_system_once(move |query: RayPickQuery3d| {
                            query
                                .cast_presented(ray, options, RenderLayers::DEFAULT)
                                .unwrap()
                        })
                        .unwrap()
                };
                let tilted = cast(Some(floor));
                let flat = cast(Some(sphere));
                assert_eq!((tilted.entity, flat.entity), (sphere, floor));
                assert_eq!(tilted.distance, flat.distance);
                assert!(tilted.normal.y < flat.normal.y);
                assert_eq!(cast(None), flat);
                assert_eq!(flat.point.x, if rebased { 0. } else { REBASE });
            }
        }
    }
}

#[cfg(feature = "physics-3d")]
#[test]
fn signed_zero_collider_distances_use_committed_order_after_identity_changes() {
    use nara_physics3d::Collider3d;
    use nara_scene::EntityIdentity;
    let mut fixture = Fixture::new();
    let world = fixture.app.world_mut().unwrap();
    let [a, b] = std::array::from_fn(|_| {
        world
            .spawn((Collider3d::Sphere { radius: 1. }, Transform::IDENTITY))
            .id()
    });
    let (winner, other) = (a.max(b), a.min(b));
    let first = EntityIdentity("00000000-0000-0000-0000-000000000001".parse().unwrap());
    let second = EntityIdentity("00000000-0000-0000-0000-000000000002".parse().unwrap());
    world.entity_mut(winner).insert(first);
    world.entity_mut(other).insert(second);
    fixture.app.step_fixed(Duration::from_millis(20)).unwrap();
    let world = fixture.app.world_mut().unwrap();
    world.entity_mut(winner).remove::<EntityIdentity>();
    let physics = world.resource::<PhysicsWorld3d>();
    for distance in [0., -0.] {
        let hit = RayHit3d {
            entity: winner,
            distance,
            point: Vec3::ZERO,
            normal: Vec3::Y,
        };
        let tied = RayHit3d {
            entity: other,
            distance: -distance,
            ..hit
        };
        for hits in [[hit, tied], [tied, hit]] {
            assert_eq!(merge_collider_hits(physics, hits).unwrap().entity, winner);
        }
    }
}

#[test]
fn submitted_tilted_instances_keep_exact_points_after_large_rebases() {
    use nara_asset::model::{AlphaMode, MeshAsset, MeshAttributes};
    use nara_core::{Affine3A, Quat};
    use nara_ecs::bevy_ecs::system::RunSystemOnce;
    use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
    use nara_render_frame::{PresentedMeshPick3d, TargetMeshes};
    use std::sync::Arc;
    for base in [67108864., -67108864., 16777216., -16777216.] {
        for exempt in [false, true] {
            let mut fixture = Fixture::new();
            let world = fixture.app.world_mut().unwrap();
            let entity = fixture.mesh;
            let geometry = |count| {
                Arc::new(
                    MeshAsset::new(
                        vec![
                            Vec3::new(-1., -1., -1.),
                            Vec3::new(1., -1., 1.),
                            Vec3::new(0., 1., 0.),
                        ],
                        [0, 1, 2].repeat(count),
                        MeshAttributes::default(),
                    )
                    .unwrap(),
                )
            };
            let transform = Affine3A::from_scale_rotation_translation(
                Vec3::new(2., 4., 0.5),
                Quat::IDENTITY,
                Vec3::Z * base,
            );
            let multi = MultiMesh3d::new(
                geometry(1),
                MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
                    transform,
                    ..Default::default()
                }])
                .unwrap(),
            );
            let revision = multi.instances.revision();
            world
                .entity_mut(entity)
                .remove::<Mesh3d>()
                .insert((multi, Transform::IDENTITY));
            if exempt {
                world.entity_mut(entity).insert(OriginExempt);
            }
            let presentation = RenderPresentationStamp {
                submission_id: Some(1.try_into().unwrap()),
                ..fixture.presentation
            };
            let target = RenderTarget::Window(WindowId::PRIMARY);
            let _live = Fixture::bind_mesh_submission(world, &fixture.packet, presentation);
            let draws = [1, 64]
                .into_iter()
                .enumerate()
                .map(|(i, count)| {
                    PresentedMeshDraw::new(
                        entity,
                        geometry(count),
                        transform,
                        RenderLayers::layer(i as u8),
                        AlphaMode::Opaque,
                        true,
                        0.,
                    )
                    .with_pickable(Some(PresentedMeshPick3d::Triangles))
                    .with_instance(0, revision)
                })
                .collect();
            world.resource::<PresentedMeshes3d>().publish(
                target,
                TargetMeshes::new(
                    presentation,
                    [0.; 3],
                    HashMap::from([(fixture.view, draws)]),
                    || true,
                ),
            );
            let anchor = world.spawn(FloatingOrigin3d).id();
            for _ in 0..2 {
                fixture
                    .app
                    .world_mut()
                    .unwrap()
                    .entity_mut(anchor)
                    .insert(Transform::from_xyz(0., 0., base / 2.));
                fixture.app.step_fixed(Duration::from_millis(20)).unwrap();
            }
            let direction = Vec3::Z * base.signum();
            let origin = direction * if base.abs() == 16777216. { 0.25 } else { 1. };
            let ray = PresentedRay3d {
                view_layers: RenderLayers::ALL.mask(),
                window: WindowId::PRIMARY,
                frame_index: presentation.frame_index,
                presentation,
                target,
                camera: fixture.camera,
                view: fixture.view,
                ray: Ray3d::new(origin, direction).unwrap(),
                raster_position: CENTER,
                far_distance: None,
            };
            let [linear, bvh] = fixture
                .app
                .world_mut()
                .unwrap()
                .run_system_once(move |query: RayPickQuery3d| {
                    [0, 1].map(|i| {
                        query
                            .cast_presented(
                                ray,
                                RayPick3d {
                                    max_distance: base.abs(),
                                    ..Default::default()
                                },
                                RenderLayers::layer(i),
                            )
                            .unwrap()
                    })
                })
                .unwrap();
            assert_eq!(linear, bvh);
            assert_eq!(linear.instance_index, Some(0));
            assert_eq!(linear.instance_revision, Some(revision));
            assert_eq!(
                linear.point,
                if exempt { Vec3::Z * base } else { Vec3::ZERO }
            );
        }
    }
}

#[test]
fn default_query_follows_disabled_ancestors_and_composes_with_writers() {
    use nara_ecs::{Local, Messages, World, bevy_ecs::system::SystemState};
    #[derive(nara_ecs::Component)]
    struct Hidden;
    #[derive(Resource, Default)]
    struct Answer(bool);
    #[derive(nara_ecs::Message)]
    struct Signal;
    let mut world = World::new();
    world.register_disabling_component::<Hidden>();
    world.init_resource::<Answer>();
    world.init_resource::<Messages<Signal>>();
    let root = world.spawn((Hidden, OriginExempt)).id();
    let relay = world.spawn((Hidden, ChildOf(root))).id();
    let child = world.spawn(ChildOf(relay)).id();
    let entities_before = world.entities().len();
    let mut state = SystemState::<(
        RayPickQuery3d,
        ResMut<Answer>,
        MessageWriter<Signal>,
        Local<u32>,
        Query<Entity>,
    )>::new(&mut world);
    assert_eq!(world.entities().len(), entities_before);
    let mut check = |world: &mut World, expected| {
        let (query, mut result, mut writer, mut runs, enabled) = state.get_mut(world).unwrap();
        result.0 = query.meshes.origins.is_exempt(child);
        writer.write(Signal);
        *runs += 1;
        assert_eq!(result.0, expected);
        assert!(!enabled.contains(relay));
        assert!(!query.meshes.enabled.contains(relay));
    };
    check(&mut world, true);
    world.entity_mut(relay).remove::<ChildOf>();
    check(&mut world, false);
    world.entity_mut(relay).insert(ChildOf(root));
    check(&mut world, true);
    world.entity_mut(root).remove::<OriginExempt>();
    check(&mut world, false);
    world.entity_mut(relay).insert(OriginExempt);
    check(&mut world, true);
    assert_eq!(world.resource::<Messages<Signal>>().len(), 5);

    // InclusiveQuery spawns zero observer entities, supports later custom disabling
    // components cleanly, and never panics on world.clear_resources().
    #[derive(nara_ecs::Component)]
    struct HiddenB;
    world.register_disabling_component::<HiddenB>();
    let root_b = world.spawn((HiddenB, OriginExempt)).id();
    let relay_b = world.spawn((HiddenB, ChildOf(root_b))).id();
    let child_b = world.spawn(ChildOf(relay_b)).id();
    world.clear_resources();
    let entities_before_b = world.entities().len();
    let mut state_b = SystemState::<RayPickQuery3d>::new(&mut world);
    assert_eq!(world.entities().len(), entities_before_b);
    assert!(
        state_b
            .get(&world)
            .unwrap()
            .meshes
            .origins
            .is_exempt(child_b)
    );
    world.entity_mut(relay_b).remove::<ChildOf>();
    assert!(
        !state_b
            .get(&world)
            .unwrap()
            .meshes
            .origins
            .is_exempt(child_b)
    );
}
