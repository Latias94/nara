use nara_app::{App, FixedTime};
use nara_core::{Quat, Vec3};
use nara_physics3d::{
    CharacterConfig3d, CharacterController3d, Collider3d, CollisionGroups3d, Physics3dPlugin,
    PhysicsError3d, PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d, RigidBody3d, Sensor3d,
};
use nara_scene::spatial::Transform;

fn physics_app() -> App {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    app
}

#[test]
fn aabb_uses_closed_collider_bounds_and_orders_filtered_hits_by_identity() {
    use nara_scene::EntityIdentity;
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let [high, low] = [
        "0193f990-1111-7000-8000-000000000002",
        "0193f990-1111-7000-8000-000000000001",
    ]
    .map(|id| EntityIdentity(id.parse().unwrap()));
    let ball = Collider3d::sphere(1.0);
    let a = world
        .spawn((ball.clone(), high, CollisionGroups3d::new(1, 4)))
        .id();
    let b = world
        .spawn((ball.clone(), low, CollisionGroups3d::new(2, 8)))
        .id();
    let sensor = world.spawn((ball.clone(), Sensor3d)).id();
    world.spawn((ball, Transform::from_translation(Vec3::X * 6.0)));
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    let filter = PhysicsQueryFilter3d::default();
    // The corner lies on both bounding boxes and outside both round shapes.
    let corner = Vec3::ONE;
    assert!(
        physics
            .colliders_at_point(corner, filter)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        physics.overlap_aabb(corner, corner, filter).unwrap(),
        [b, a]
    );
    let sensors = PhysicsQueryFilter3d {
        include_sensors: true,
        ..filter
    };
    let mut hits = vec![sensor];
    physics
        .overlap_aabb_into(-corner, corner, sensors, &mut hits)
        .unwrap();
    assert_eq!(hits, [b, a, sensor]);
    let excluded = PhysicsQueryFilter3d {
        exclude: Some(a),
        exclude_entities: [None, Some(b), None, None],
        ..sensors
    };
    assert_eq!(
        physics.overlap_aabb(-corner, corner, excluded).unwrap(),
        [sensor]
    );
    for (groups, expected) in [
        (CollisionGroups3d::new(4, 3), vec![a]),
        (CollisionGroups3d::new(12, 2), vec![b]),
        (CollisionGroups3d::new(4, 2), vec![]),
    ] {
        let grouped = PhysicsQueryFilter3d {
            groups: Some(groups),
            ..filter
        };
        assert_eq!(
            physics.overlap_aabb(-corner, corner, grouped).unwrap(),
            expected
        );
    }
    physics
        .overlap_aabb_into(Vec3::splat(1.0001), Vec3::splat(2.0), sensors, &mut hits)
        .unwrap();
    assert!(hits.is_empty());
    for (min, max) in [
        (Vec3::Z, Vec3::ZERO),
        (Vec3::splat(f32::NAN), corner),
        (-corner, Vec3::splat(f32::INFINITY)),
        (Vec3::splat(f32::NEG_INFINITY), corner),
    ] {
        assert_eq!(
            physics.overlap_aabb(min, max, filter),
            Err(PhysicsError3d::InvalidQueryBounds)
        );
    }
}

#[test]
fn sweeps_reject_finite_displacements_with_overflowing_squared_length() {
    let app = physics_app();
    let physics = app.world().resource::<PhysicsWorld3d>();
    assert_eq!(
        physics.cast_shape(
            &Collider3d::sphere(1.0),
            PhysicsPose3d::IDENTITY,
            Vec3::X * 1e20,
            PhysicsQueryFilter3d::default()
        ),
        Err(PhysicsError3d::InvalidDisplacement)
    );
}

#[test]
fn equal_distance_ray_hits_use_entity_order() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let shape = Collider3d::Sphere { radius: 1.0 };
    let pose = Transform::from_translation(Vec3::X * 3.0);
    let first = world.spawn((shape.clone(), pose)).id();
    let second = world.spawn((shape, pose)).id();
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let hit = app
        .world()
        .resource::<PhysicsWorld3d>()
        .cast_ray(Vec3::ZERO, Vec3::X, 2.0, PhysicsQueryFilter3d::default())
        .unwrap()
        .unwrap();
    assert_eq!(hit.distance, 2.0);
    assert_eq!(hit.entity, first.min(second));
}
#[test]
fn ray_and_shape_sweeps_return_hits_from_the_committed_world() {
    let mut app = physics_app();
    let ball = Collider3d::Sphere { radius: 0.5 };
    let world = app.world_mut().unwrap();
    let wall = world
        .spawn((
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.5, 3.0, 3.0),
            },
            Transform::from_translation(Vec3::X * 4.5),
            CollisionGroups3d::new(0b010, 0b100),
        ))
        .id();
    let sensor = world
        .spawn((
            ball.clone(),
            Sensor3d,
            Transform::from_translation(Vec3::X * 2.0),
        ))
        .id();
    let default = PhysicsQueryFilter3d::default();
    assert!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .cast_ray(Vec3::ZERO, Vec3::X, 10.0, default)
            .unwrap()
            .is_none()
    );

    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    let hit = physics
        .cast_ray(Vec3::ZERO, Vec3::X * 7.0, 4.0, default)
        .unwrap()
        .unwrap();
    assert_eq!(hit.entity, wall);
    assert_eq!(hit.distance, 4.0);
    assert_eq!(hit.point, Vec3::X * 4.0);
    assert_eq!(hit.normal, Vec3::NEG_X);

    let hit = physics
        .cast_shape(&ball, PhysicsPose3d::IDENTITY, Vec3::X * 10.0, default)
        .unwrap()
        .unwrap();
    assert_eq!(hit.entity, wall);
    assert!((hit.fraction - 0.35).abs() < 0.002, "{hit:?}");
    assert!(
        (hit.point.x - 4.0).abs() < 0.02 && hit.normal.x < -0.99,
        "{hit:?}"
    );

    let sensors = PhysicsQueryFilter3d {
        include_sensors: true,
        ..default
    };
    assert_eq!(
        physics
            .cast_ray(Vec3::ZERO, Vec3::X, 10.0, sensors)
            .unwrap()
            .unwrap()
            .entity,
        sensor
    );
    assert_eq!(
        physics
            .overlap_shape(
                &ball,
                PhysicsPose3d::new(Vec3::X * 2.0, Quat::IDENTITY),
                sensors
            )
            .unwrap(),
        [sensor]
    );

    let except_wall = PhysicsQueryFilter3d {
        exclude: Some(wall),
        ..default
    };
    let sweep = |filter, skip| {
        physics
            .cast_shape_with_predicate(
                &ball,
                PhysicsPose3d::IDENTITY,
                Vec3::X * 10.0,
                filter,
                |entity| entity != skip,
            )
            .unwrap()
            .map(|hit| hit.entity)
    };
    assert_eq!(sweep(sensors, sensor), Some(wall));
    assert_eq!(sweep(sensors, wall), Some(sensor));
    assert_eq!(sweep(except_wall, sensor), None);
    assert!(
        physics
            .cast_ray(Vec3::ZERO, Vec3::X, 10.0, except_wall)
            .unwrap()
            .is_none()
    );

    let mut groups = PhysicsQueryFilter3d {
        groups: Some(CollisionGroups3d::new(0b100, 0b010)),
        ..default
    };
    assert_eq!(
        physics
            .cast_ray(Vec3::ZERO, Vec3::X, 10.0, groups)
            .unwrap()
            .unwrap()
            .entity,
        wall
    );
    groups.groups.as_mut().unwrap().memberships.0 = 0b001;
    assert!(
        physics
            .cast_ray(Vec3::ZERO, Vec3::X, 10.0, groups)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        physics.cast_ray(Vec3::ZERO, Vec3::ZERO, 10.0, default),
        Err(PhysicsError3d::InvalidRay)
    );
    assert_eq!(
        physics.cast_shape(
            &ball,
            PhysicsPose3d::IDENTITY,
            Vec3::splat(f32::NAN),
            default
        ),
        Err(PhysicsError3d::InvalidDisplacement)
    );
}

#[test]
fn every_collider_shape_is_queryable_and_bad_mesh_indices_are_reported() {
    let mut app = physics_app();
    let cube_points = [-0.5, 0.5]
        .into_iter()
        .flat_map(|x| {
            [-0.5, 0.5]
                .into_iter()
                .flat_map(move |y| [-0.5, 0.5].into_iter().map(move |z| Vec3::new(x, y, z)))
        })
        .collect::<Vec<_>>();
    let vertices = [
        Vec3::new(-1.0, 0.0, -1.0),
        Vec3::Z,
        Vec3::new(1.0, 0.0, -1.0),
    ];
    let shapes = [
        Collider3d::Cuboid {
            half_extents: Vec3::splat(0.5),
        },
        Collider3d::Sphere { radius: 0.5 },
        Collider3d::CapsuleY {
            half_height: 0.5,
            radius: 0.25,
        },
        Collider3d::CylinderY {
            half_height: 0.5,
            radius: 0.25,
        },
        Collider3d::ConvexHull {
            points: cube_points.into(),
        },
        Collider3d::TriMesh {
            vertices: vertices.into(),
            indices: [[0, 1, 2]].into(),
        },
        Collider3d::Heightfield {
            holes: None,
            rows: 2,
            columns: 3,
            heights: [0.0, 1.0, 2.0, 0.0, 1.0, 2.0].into(),
            scale: Vec3::new(4.0, 1.0, 4.0),
        },
    ];
    let world = app.world_mut().unwrap();
    let entities = shapes
        .into_iter()
        .enumerate()
        .map(|(slot, shape)| {
            world
                .spawn((
                    shape,
                    Transform::from_translation(Vec3::X * slot as f32 * 8.0),
                ))
                .id()
        })
        .collect::<Vec<_>>();

    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    let filter = PhysicsQueryFilter3d::default();
    assert_eq!(physics.colliders().count(), entities.len());
    for (slot, (&entity, expected_height)) in entities
        .iter()
        .zip([0.5, 0.5, 0.75, 0.5, 0.5, 0.0, 1.5])
        .enumerate()
    {
        let x_offset = if slot == 6 { 1.0 } else { 0.0 };
        let origin = Vec3::new(slot as f32 * 8.0 + x_offset, 4.0, 0.0);
        let hit = physics
            .cast_ray(origin, Vec3::NEG_Y, 5.0, filter)
            .unwrap()
            .unwrap();
        assert_eq!(hit.entity, entity);
        assert!((hit.point.y - expected_height).abs() < 0.01, "{hit:?}");
    }

    let mesh = entities[5];
    app.world_mut()
        .unwrap()
        .entity_mut(mesh)
        .insert(Collider3d::TriMesh {
            vertices: vertices.into(),
            indices: [[0, 1, 3]].into(),
        });
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    assert_eq!(
        physics.body_error(mesh),
        Some(PhysicsError3d::InvalidCollider)
    );
    assert!(physics.body_pose(mesh).is_none());
    assert!(
        physics
            .cast_ray(Vec3::new(40.0, 4.0, 0.0), Vec3::NEG_Y, 5.0, filter)
            .unwrap()
            .is_none()
    );
}

#[test]
fn character_sweep_lands_and_slides_along_a_wall() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    world.spawn((
        Collider3d::Cuboid {
            half_extents: Vec3::new(10.0, 0.5, 10.0),
        },
        Transform::from_translation(Vec3::NEG_Y * 0.5),
    ));
    world.spawn((
        Collider3d::Cuboid {
            half_extents: Vec3::new(0.5, 1.5, 8.0),
        },
        Transform::from_translation(Vec3::new(2.5, 1.5, 0.0)),
    ));
    let shape = Collider3d::CapsuleY {
        half_height: 0.5,
        radius: 0.35,
    };
    let start = Vec3::Y * 1.2;
    let actor = world
        .spawn((
            shape.clone(),
            RigidBody3d::KinematicPosition,
            Transform::from_translation(start),
        ))
        .id();

    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    let controller = CharacterController3d::new(&shape, CharacterConfig3d::default()).unwrap();
    let movement = physics
        .move_character(
            &controller,
            PhysicsPose3d::new(start, Quat::IDENTITY),
            Vec3::new(4.0, -1.0, 2.0),
            FixedTime::DEFAULT_TIMESTEP,
            PhysicsQueryFilter3d {
                exclude: Some(actor),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        movement.grounded && movement.collision_count >= 2,
        "{movement:?}"
    );
    assert!(
        (1.5..1.67).contains(&movement.translation.x),
        "{movement:?}"
    );
    assert!(
        (0.83..0.89).contains(&(start.y + movement.translation.y)),
        "{movement:?}"
    );
    assert!(movement.translation.z > 1.8, "{movement:?}");
    assert_eq!(physics.body_pose(actor).unwrap().translation, start);
}
