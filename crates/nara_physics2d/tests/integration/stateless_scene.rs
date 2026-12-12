use std::time::Duration;

use nara_core::Vec2;
use nara_physics2d::{
    Collider2d, PhysicsPose2d,
    stateless::{
        CollisionError, StatelessTopDownCharacter, StaticCollisionScene, StaticQueryFilter,
        rapier::{
            math::{IVector, Pose, Vector},
            prelude::{
                Collider, ColliderBuilder, ColliderSet, QueryFilter, Ray, RigidBodyBuilder,
                RigidBodySet, SharedShape,
            },
        },
        shape_collider,
    },
};

#[test]
fn empty_scene_is_immediately_queryable_and_preserves_desired_displacement() {
    let scene = StaticCollisionScene::new([]).unwrap();
    assert_eq!(scene.collider_count(), 0);
    let queries = scene.queries(QueryFilter::default());
    let ray = Ray::new(Vector::ZERO, Vector::X);
    assert!(queries.cast_ray(&ray, 100.0, true).is_none());
    let character = StatelessTopDownCharacter::new(SharedShape::ball(0.25), 0.01).unwrap();
    let desired = Vec2::new(1.5, -0.25);
    for delta in [
        Duration::ZERO,
        Duration::from_millis(16),
        Duration::from_secs(2),
    ] {
        let movement = character
            .move_shape(&scene, Pose::IDENTITY, desired, delta)
            .unwrap();
        assert_eq!(movement.translation, desired);
        assert_eq!(movement.collision_count, 0);
    }
    assert!(!character.overlaps(&scene, Pose::IDENTITY).unwrap());
}

#[test]
fn construction_refreshes_native_ray_queries_and_preserves_native_filters() {
    let scene = StaticCollisionScene::new([
        ColliderBuilder::ball(0.25)
            .translation(Vector::new(1.0, 0.0))
            .sensor(true)
            .user_data(7)
            .build(),
        ColliderBuilder::cuboid(0.5, 1.0)
            .translation(Vector::new(3.0, 0.0))
            .user_data(42)
            .build(),
        ColliderBuilder::ball(0.25)
            .translation(Vector::new(0.5, 0.0))
            .enabled(false)
            .build(),
    ])
    .unwrap();
    assert_eq!(scene.collider_count(), 3);
    let ray = Ray::new(Vector::ZERO, Vector::X);
    let queries = scene.queries(QueryFilter::default());
    let (sensor, distance) = queries.cast_ray(&ray, 10.0, true).unwrap();
    assert_eq!(queries.colliders[sensor].user_data, 7);
    assert!((distance - 0.75).abs() < 1e-5);
    assert!(queries.bodies.is_empty());

    let solid_queries = scene.queries(QueryFilter::default().exclude_sensors());
    let (solid, hit) = solid_queries
        .cast_ray_and_get_normal(&ray, 10.0, true)
        .unwrap();
    assert_eq!(solid_queries.colliders[solid].user_data, 42);
    assert!((hit.time_of_impact - 2.5).abs() < 1e-5);
    assert_eq!(hit.normal, -Vector::X);

    let predicate = |_, collider: &Collider| collider.user_data == 42;
    let filtered = scene.queries(QueryFilter::default().predicate(&predicate));
    assert_eq!(filtered.cast_ray(&ray, 10.0, true).unwrap().0, solid);
}

#[test]
fn attached_and_invalid_native_colliders_are_rejected() {
    let mut bodies = RigidBodySet::new();
    let mut colliders = ColliderSet::new();
    let body = bodies.insert(RigidBodyBuilder::fixed());
    let handle = colliders.insert_with_parent(ColliderBuilder::ball(1.0), body, &mut bodies);
    assert!(matches!(
        StaticCollisionScene::new([colliders[handle].clone()]),
        Err(CollisionError::AttachedCollider)
    ));
    assert!(
        StaticCollisionScene::new([ColliderBuilder::ball(1.0)
            .translation(Vector::new(f32::NAN, 0.0))
            .build()])
        .is_err()
    );
    assert!(StaticCollisionScene::new([ColliderBuilder::ball(f32::INFINITY).build()]).is_err());
}

#[test]
fn borrowed_native_scene_survives_movement_reuse_and_independent_scene_replacement() {
    let scene = StaticCollisionScene::new([ColliderBuilder::cuboid(0.05, 10.0)
        .translation(Vector::new(2.0, 0.0))
        .user_data(123)
        .build()])
    .unwrap();
    let character = StatelessTopDownCharacter::new(SharedShape::ball(0.25), 0.01).unwrap();
    let queries = scene.queries(QueryFilter::default());
    let ray = Ray::new(Vector::ZERO, Vector::X);
    let before = queries.cast_ray(&ray, 10.0, true).unwrap();
    let pose_before = *queries.colliders[before.0].position();
    for desired in [Vec2::new(4.0, 1.0), Vec2::new(-3.0, -1.0), Vec2::ZERO] {
        character
            .move_shape(&scene, Pose::IDENTITY, desired, Duration::from_millis(16))
            .unwrap();
    }
    let successor = StaticCollisionScene::new([]).unwrap();
    assert_eq!(successor.collider_count(), 0);
    assert_eq!(queries.cast_ray(&ray, 10.0, true), Some(before));
    assert_eq!(*queries.colliders[before.0].position(), pose_before);
    assert_eq!(queries.colliders[before.0].user_data, 123);
    let after = scene.queries(QueryFilter::default());
    assert!(std::ptr::eq(queries.bvh, after.bvh));
    assert!(std::ptr::eq(queries.colliders, after.colliders));
    assert!(std::ptr::eq(queries.bodies, after.bodies));
    assert_eq!(scene.collider_count(), 1);
}

#[test]
fn tagged_rays_use_distance_then_id_and_respect_exclusions_and_sensors() {
    let id = 1 << 115;
    let solid = ColliderBuilder::cuboid(1.0, 1.0)
        .translation(Vector::X * 4.0)
        .build();
    let entries = [
        (id, solid.clone()),
        (2, solid),
        (
            3,
            ColliderBuilder::ball(0.25)
                .translation(Vector::X * 2.0)
                .sensor(true)
                .build(),
        ),
        (
            4,
            ColliderBuilder::ball(0.25)
                .translation(Vector::X)
                .enabled(false)
                .build(),
        ),
    ];
    let scene = StaticCollisionScene::with_ids(entries.clone()).unwrap();
    let reversed = StaticCollisionScene::with_ids(entries.into_iter().rev()).unwrap();
    let rays = |scene: &StaticCollisionScene, filter| {
        scene
            .cast_ray_all(Vec2::ZERO, Vec2::X * 10.0, 3.0, filter)
            .unwrap()
    };
    let hits = rays(&scene, StaticQueryFilter::default());
    assert_eq!(hits, rays(&reversed, StaticQueryFilter::default()));
    assert_eq!(hits.iter().map(|hit| hit.id).collect::<Vec<_>>(), [2, id]);
    assert_eq!(hits[0].distance, 3.0);
    assert_eq!(hits[0].normal, -Vec2::X);
    let filtered = rays(
        &scene,
        StaticQueryFilter {
            exclude: &[2],
            include_sensors: true,
        },
    );
    assert_eq!(
        filtered.iter().map(|hit| hit.id).collect::<Vec<_>>(),
        [3, id]
    );
}

#[test]
fn inside_surface_ray_returns_the_exit_with_an_outward_normal() {
    let scene = StaticCollisionScene::with_ids([(1, ColliderBuilder::ball(1.0).build())]).unwrap();
    let filter = StaticQueryFilter::default();
    assert!(
        scene
            .cast_ray(Vec2::ZERO, Vec2::Y, 0.5, filter)
            .unwrap()
            .is_none()
    );
    let hit = scene
        .cast_ray(Vec2::ZERO, Vec2::Y, 1.0, filter)
        .unwrap()
        .unwrap();
    assert_eq!(hit.point, Vec2::Y);
    assert_eq!(hit.normal, Vec2::Y);
}

#[test]
fn polyline_contacts_have_signed_world_space_witnesses_and_stable_ids() {
    let line = shape_collider(
        &Collider2d::polyline([
            Vec2::new(-3.0, 0.0),
            Vec2::new(3.0, 0.0),
            Vec2::new(3.0, 3.0),
        ]),
        PhysicsPose2d::new(Vec2::new(0.0, 2.0), 0.0),
    )
    .unwrap();
    let scene = StaticCollisionScene::with_ids([(9, line.clone()), (1, line)]).unwrap();
    let ball = SharedShape::ball(0.5);
    for (y, bound, clearance) in [(2.75, 0.25, 0.25), (2.5, 0.0, 0.0), (2.25, 0.0, -0.25)] {
        let contacts = scene
            .shape_contacts(
                ball.as_ref(),
                Pose::from_translation(Vector::new(0.0, y)),
                bound,
                StaticQueryFilter::default(),
            )
            .unwrap();
        assert!(contacts.unsupported_ids.is_empty());
        assert_eq!(
            contacts
                .contacts
                .iter()
                .map(|contact| contact.id)
                .collect::<Vec<_>>(),
            [1, 9]
        );
        let contact = contacts.contacts[0];
        assert_eq!(contact.point, Vec2::new(0.0, 2.0));
        assert_eq!(contact.query_point, Vec2::new(0.0, y - 0.5));
        assert_eq!(contact.normal, Vec2::Y);
        assert_eq!(contact.surface_clearance, clearance);
        assert_eq!(contact.penetration_depth, (-clearance).max(0.0));
    }
}

#[test]
fn touching_circles_are_included_and_exclusion_removes_the_contact() {
    let scene = StaticCollisionScene::with_ids([(17, ColliderBuilder::ball(1.0).build())]).unwrap();
    let ball = SharedShape::ball(1.0);
    let pose = Pose::from_translation(Vector::X * 2.0);
    let contacts = scene
        .shape_contacts(ball.as_ref(), pose, 0.0, StaticQueryFilter::default())
        .unwrap();
    assert!(contacts.unsupported_ids.is_empty());
    assert_eq!(contacts.contacts[0].surface_clearance, 0.0);
    let excluded = scene
        .shape_contacts(
            ball.as_ref(),
            pose,
            0.0,
            StaticQueryFilter {
                exclude: &[17],
                ..Default::default()
            },
        )
        .unwrap();
    assert!(excluded.contacts.is_empty());
    assert!(excluded.unsupported_ids.is_empty());
}

#[test]
fn unknown_contacts_and_invalid_requests_are_distinguished() {
    let voxel = ColliderBuilder::new(SharedShape::voxels(Vector::ONE, &[IVector::ZERO])).build();
    let scene = StaticCollisionScene::with_ids([(42, voxel.clone())]).unwrap();
    assert!(matches!(
        StaticCollisionScene::with_ids([(42, voxel.clone()), (42, voxel)]),
        Err(CollisionError::DuplicateId(42))
    ));
    let ball = SharedShape::ball(1.0);
    let filter = StaticQueryFilter::default();
    let contacts = scene
        .shape_contacts(ball.as_ref(), Pose::IDENTITY, 0.0, filter)
        .unwrap();
    assert!(contacts.contacts.is_empty());
    assert_eq!(contacts.unsupported_ids, [42]);
    assert!(matches!(
        scene.shape_contacts(ball.as_ref(), Pose::IDENTITY, f32::NAN, filter),
        Err(CollisionError::InvalidClearance)
    ));
    assert!(scene.cast_ray(Vec2::ZERO, Vec2::ZERO, 1.0, filter).is_err());
}
