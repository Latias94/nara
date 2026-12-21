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
