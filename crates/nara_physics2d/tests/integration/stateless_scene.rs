use std::time::Duration;

use nara_core::Vec2;
use nara_physics2d::{
    Collider2d, PhysicsPose2d,
    stateless::{
        CollisionError, StatelessTopDownCharacter, StaticCollisionScene, StaticQueryFilter,
        StaticShape2d, shape_collider,
    },
};

#[test]
fn empty_scene_is_immediately_queryable_and_preserves_desired_displacement() {
    let scene = StaticCollisionScene::new([]).unwrap();
    assert_eq!(scene.collider_count(), 0);
    assert!(
        scene
            .cast_ray_solid(Vec2::ZERO, Vec2::X, 100.0, StaticQueryFilter::default())
            .unwrap()
            .is_none()
    );
    let character = StatelessTopDownCharacter::new(&Collider2d::circle(0.25), 0.01).unwrap();
    let desired = Vec2::new(1.5, -0.25);
    for delta in [
        Duration::ZERO,
        Duration::from_millis(16),
        Duration::from_secs(2),
    ] {
        let movement = character
            .move_shape(&scene, PhysicsPose2d::IDENTITY, desired, delta)
            .unwrap();
        assert_eq!(movement.translation, desired);
        assert_eq!(movement.collision_count, 0);
    }
    assert!(!character.overlaps(&scene, PhysicsPose2d::IDENTITY).unwrap());
}

#[test]
fn construction_refreshes_ray_queries_and_preserves_filters() {
    let scene = StaticCollisionScene::with_ids([
        (
            7,
            shape_collider(
                &Collider2d::circle(0.25),
                PhysicsPose2d::new(Vec2::new(1.0, 0.0), 0.0),
            )
            .unwrap()
            .with_sensor(true)
            .with_user_data(7),
        ),
        (
            42,
            shape_collider(
                &Collider2d::Box {
                    half_extents: Vec2::new(0.5, 1.0),
                },
                PhysicsPose2d::new(Vec2::new(3.0, 0.0), 0.0),
            )
            .unwrap()
            .with_user_data(42),
        ),
        (
            99,
            shape_collider(
                &Collider2d::circle(0.25),
                PhysicsPose2d::new(Vec2::new(0.5, 0.0), 0.0),
            )
            .unwrap()
            .with_enabled(false),
        ),
    ])
    .unwrap();
    assert_eq!(scene.collider_count(), 3);

    let sensor = scene
        .cast_ray_solid(
            Vec2::ZERO,
            Vec2::X,
            10.0,
            StaticQueryFilter {
                include_sensors: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(sensor.id, 7);
    assert!((sensor.distance - 0.75).abs() < 1e-4);

    let solid = scene
        .cast_ray_solid(Vec2::ZERO, Vec2::X, 10.0, StaticQueryFilter::default())
        .unwrap()
        .unwrap();
    assert_eq!(solid.id, 42);
    assert!((solid.distance - 2.5).abs() < 1e-4);
    assert_eq!(solid.normal, -Vec2::X);

    let filtered = scene
        .cast_ray_with_predicate(
            Vec2::ZERO,
            Vec2::X,
            10.0,
            StaticQueryFilter {
                include_sensors: true,
                ..Default::default()
            },
            |id| id == 42,
        )
        .unwrap()
        .unwrap();
    assert_eq!(filtered.id, 42);
}

#[test]
fn invalid_colliders_are_rejected() {
    assert!(
        shape_collider(
            &Collider2d::circle(1.0),
            PhysicsPose2d::new(Vec2::new(f32::NAN, 0.0), 0.0),
        )
        .is_err()
    );
    assert!(shape_collider(&Collider2d::circle(f32::INFINITY), PhysicsPose2d::IDENTITY).is_err());
}

#[test]
fn borrowed_scene_survives_movement_reuse_and_independent_scene_replacement() {
    let wall = shape_collider(
        &Collider2d::Box {
            half_extents: Vec2::new(0.05, 10.0),
        },
        PhysicsPose2d::new(Vec2::new(2.0, 0.0), 0.0),
    )
    .unwrap()
    .with_user_data(123);
    assert_eq!(wall.user_data(), 123);
    let scene = StaticCollisionScene::new([wall]).unwrap();
    let character = StatelessTopDownCharacter::new(&Collider2d::circle(0.25), 0.01).unwrap();
    let before = scene
        .cast_ray_solid(Vec2::ZERO, Vec2::X, 10.0, StaticQueryFilter::default())
        .unwrap()
        .unwrap();
    for desired in [Vec2::new(4.0, 1.0), Vec2::new(-3.0, -1.0), Vec2::ZERO] {
        character
            .move_shape(
                &scene,
                PhysicsPose2d::IDENTITY,
                desired,
                Duration::from_millis(16),
            )
            .unwrap();
    }
    let successor = StaticCollisionScene::new([]).unwrap();
    assert_eq!(successor.collider_count(), 0);
    assert_eq!(
        scene
            .cast_ray_solid(Vec2::ZERO, Vec2::X, 10.0, StaticQueryFilter::default())
            .unwrap(),
        Some(before)
    );
    assert_eq!(scene.collider_count(), 1);
}

#[test]
fn tagged_rays_use_distance_then_id_and_respect_exclusions_and_sensors() {
    let id = 1 << 115;
    let solid = shape_collider(
        &Collider2d::Box {
            half_extents: Vec2::new(1.0, 1.0),
        },
        PhysicsPose2d::new(Vec2::X * 4.0, 0.0),
    )
    .unwrap();
    let entries = [
        (id, solid.clone()),
        (2, solid),
        (
            3,
            shape_collider(
                &Collider2d::circle(0.25),
                PhysicsPose2d::new(Vec2::X * 2.0, 0.0),
            )
            .unwrap()
            .with_sensor(true),
        ),
        (
            4,
            shape_collider(&Collider2d::circle(0.25), PhysicsPose2d::new(Vec2::X, 0.0))
                .unwrap()
                .with_enabled(false),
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
    assert!((hits[0].distance - 3.0).abs() < 1e-4);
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
    let scene = StaticCollisionScene::with_ids([(
        1,
        shape_collider(&Collider2d::circle(1.0), PhysicsPose2d::IDENTITY).unwrap(),
    )])
    .unwrap();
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
    assert!((hit.point - Vec2::Y).length() < 1e-4);
    assert!((hit.normal - Vec2::Y).length() < 1e-4);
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
    let ball = StaticShape2d::new(&Collider2d::circle(0.5)).unwrap();
    for (y, bound, clearance) in [(2.75, 0.25, 0.25), (2.5, 0.0, 0.0), (2.25, 0.0, -0.25)] {
        let contacts = scene
            .shape_contacts(
                &ball,
                PhysicsPose2d::new(Vec2::new(0.0, y), 0.0),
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
        assert!((contact.point - Vec2::new(0.0, 2.0)).length() < 1e-4);
        assert!((contact.query_point - Vec2::new(0.0, y - 0.5)).length() < 1e-4);
        assert!((contact.normal - Vec2::Y).length() < 1e-4);
        assert!((contact.surface_clearance - clearance).abs() < 1e-4);
        assert!((contact.penetration_depth - (-clearance).max(0.0)).abs() < 1e-4);
    }
}

#[test]
fn touching_circles_are_included_and_exclusion_removes_the_contact() {
    let scene = StaticCollisionScene::with_ids([(
        17,
        shape_collider(&Collider2d::circle(1.0), PhysicsPose2d::IDENTITY).unwrap(),
    )])
    .unwrap();
    let ball = StaticShape2d::new(&Collider2d::circle(1.0)).unwrap();
    let pose = PhysicsPose2d::new(Vec2::X * 2.0, 0.0);
    let contacts = scene
        .shape_contacts(&ball, pose, 0.0, StaticQueryFilter::default())
        .unwrap();
    assert!(contacts.unsupported_ids.is_empty());
    assert!(contacts.contacts[0].surface_clearance.abs() < 1e-4);
    let excluded = scene
        .shape_contacts(
            &ball,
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
fn duplicate_ids_and_invalid_requests_are_rejected() {
    let ball_collider = shape_collider(&Collider2d::circle(1.0), PhysicsPose2d::IDENTITY).unwrap();
    assert!(matches!(
        StaticCollisionScene::with_ids([(42, ball_collider.clone()), (42, ball_collider.clone())]),
        Err(CollisionError::DuplicateId(42))
    ));
    let scene = StaticCollisionScene::with_ids([(42, ball_collider)]).unwrap();
    let ball = StaticShape2d::new(&Collider2d::circle(1.0)).unwrap();
    let filter = StaticQueryFilter::default();
    assert!(matches!(
        scene.shape_contacts(&ball, PhysicsPose2d::IDENTITY, f32::NAN, filter),
        Err(CollisionError::InvalidClearance)
    ));
    assert!(scene.cast_ray(Vec2::ZERO, Vec2::ZERO, 1.0, filter).is_err());
}

const BACKENDS: &[nara_physics2d::PhysicsBackend] = &[
    #[cfg(feature = "rapier")]
    nara_physics2d::PhysicsBackend::Rapier,
    #[cfg(feature = "baryx")]
    nara_physics2d::PhysicsBackend::Baryx,
];

#[test]
fn oblique_motion_keeps_normal_clearance_and_zero_duration_is_legal() {
    let character = StatelessTopDownCharacter::new(&Collider2d::circle(0.25), 0.1).unwrap();
    let wall = shape_collider(
        &Collider2d::rect(Vec2::new(1.0, 30.0)),
        PhysicsPose2d::new(Vec2::X * 3.0, 0.0),
    )
    .unwrap();
    for &backend in BACKENDS {
        let scene = StaticCollisionScene::with_backend(backend, [wall.clone()]).unwrap();
        let pose = PhysicsPose2d::IDENTITY;
        let moved = character
            .move_shape(&scene, pose, Vec2::new(3.0, 8.0), Duration::ZERO)
            .unwrap();
        assert!(
            moved.translation.abs_diff_eq(Vec2::new(2.15, 8.0), 0.005),
            "{backend:?} {moved:?}"
        );
        assert!(moved.collision_count > 0);
        assert_eq!(
            character.move_shape(&scene, pose, Vec2::splat(1.0e20), Duration::ZERO),
            Err(CollisionError::InvalidMovement)
        );
    }
}

#[test]
fn surface_rays_ignore_large_convex_hull_partition_edges() {
    let vertices = (0..12)
        .map(|i| Vec2::from_angle(std::f32::consts::TAU * i as f32 / 12.0) * 2.0)
        .collect::<Vec<_>>();
    let center = Vec2::new(2.0, 3.0);
    let angle = 0.37;
    let polygon = shape_collider(
        &Collider2d::convex_polygon(vertices),
        PhysicsPose2d::new(center, angle),
    )
    .unwrap();
    let filter = StaticQueryFilter::default();
    let direction =
        Vec2::from_angle(angle + std::f32::consts::FRAC_PI_2 + std::f32::consts::PI / 12.0);
    let origin = center - direction * 0.4;
    let expected = 0.4 + 2.0 * (std::f32::consts::PI / 12.0).cos();
    for &backend in BACKENDS {
        let scene =
            StaticCollisionScene::with_ids_and_backend(backend, [(42, polygon.clone())]).unwrap();
        assert_eq!(
            scene.cast_ray(origin, direction, 1.0, filter).unwrap(),
            None,
            "{backend:?}"
        );
        let hits = scene.cast_ray_all(origin, direction, 4.0, filter).unwrap();
        assert_eq!(hits.len(), 1);
        let hit = hits[0];
        assert_eq!(hit.id, 42);
        assert!(
            (hit.distance - expected).abs() < 1.0e-4,
            "{backend:?} {hit:?}"
        );
        assert!(hit.normal.dot(direction) > 0.9999, "{backend:?} {hit:?}");
    }
}

#[test]
fn static_overlap_skips_excluded_and_disabled_candidates() {
    let ball = shape_collider(&Collider2d::circle(1.0), PhysicsPose2d::IDENTITY).unwrap();
    let probe = StaticShape2d::new(&Collider2d::circle(0.25)).unwrap();
    for &backend in BACKENDS {
        let scene = StaticCollisionScene::with_ids_and_backend(
            backend,
            [
                (1, ball.clone()),
                (2, ball.clone().with_enabled(false)),
                (3, ball.clone().with_sensor(true)),
            ],
        )
        .unwrap();
        let filter = StaticQueryFilter {
            exclude: &[1],
            include_sensors: false,
        };
        assert!(
            !scene
                .overlaps_shape(&probe, PhysicsPose2d::IDENTITY, filter)
                .unwrap()
        );
        assert!(
            scene
                .overlaps_shape(
                    &probe,
                    PhysicsPose2d::IDENTITY,
                    StaticQueryFilter {
                        include_sensors: true,
                        ..filter
                    }
                )
                .unwrap()
        );
    }
}

#[test]
fn solid_rays_from_interior_points_hit_immediately() {
    for &backend in BACKENDS {
        for (shape, origin) in [
            (Collider2d::rect(Vec2::splat(2.)), Vec2::new(0.25, 0.1)),
            (Collider2d::circle(1.), Vec2::ZERO),
        ] {
            let collider = shape_collider(&shape, PhysicsPose2d::IDENTITY).unwrap();
            let scene = StaticCollisionScene::with_backend(backend, [collider]).unwrap();
            let hit = scene
                .cast_ray_solid(origin, Vec2::X * 2., 3., StaticQueryFilter::default())
                .unwrap()
                .unwrap();
            assert_eq!(hit.distance, 0.);
            assert_eq!(hit.point, origin);
            assert_eq!(hit.normal, Vec2::NEG_X);
        }
    }
}
