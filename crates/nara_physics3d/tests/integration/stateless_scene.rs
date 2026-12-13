use std::sync::Arc;

use nara_asset::model::{MeshAsset, MeshAttributes};
use nara_core::{Affine3A, Mat3, Quat, Vec3};
use nara_physics3d::{
    Collider3d, PhysicsError3d, PhysicsPose3d,
    stateless::{
        CollisionError, StaticCollisionScene, StaticQueryFilter, mesh_collider,
        rapier::{
            math::{IVector, Pose, Vector},
            prelude::{
                ColliderBuilder, ColliderSet, QueryFilter, RigidBodyBuilder, RigidBodySet,
                SharedShape,
            },
        },
        shape_collider,
    },
};
use nara_scene::components::{Collider3dSource, MeshCollider3d, MeshColliderMode};

#[test]
fn ray_order_is_stable_and_enabled_sensors_are_opt_in() {
    let id = 1 << 115;
    let shape = Collider3d::from_source(&Collider3dSource {
        half_extents: Vec3::ONE,
        ..Default::default()
    })
    .unwrap();
    let tagged = shape_collider(&shape, PhysicsPose3d::new(Vec3::X * 4.0, Quat::IDENTITY)).unwrap();
    let entries = [
        (id, tagged.clone()),
        (1, tagged),
        (
            8,
            ColliderBuilder::ball(0.25)
                .translation(Vector::X * 2.0)
                .sensor(true)
                .build(),
        ),
        (
            9,
            ColliderBuilder::ball(0.25)
                .translation(Vector::X)
                .enabled(false)
                .build(),
        ),
    ];
    let scene = StaticCollisionScene::with_ids(entries.clone()).unwrap();
    let shuffled = StaticCollisionScene::with_ids(entries.into_iter().rev()).unwrap();
    let filter = StaticQueryFilter::default();
    let hits = scene
        .cast_ray_all(Vec3::ZERO, Vec3::X * 3.0, 3.0, filter)
        .unwrap();
    assert_eq!(
        hits,
        shuffled
            .cast_ray_all(Vec3::ZERO, Vec3::X, 3.0, filter)
            .unwrap()
    );
    assert_eq!(hits.iter().map(|hit| hit.id).collect::<Vec<_>>(), [1, id]);
    assert_eq!(hits[0].point, Vec3::X * 3.0);
    assert_eq!(hits[0].normal, -Vec3::X);
    assert_eq!(scene.collider_count(), 4);
    assert!(scene.queries(QueryFilter::default()).bodies.is_empty());
    let hits = scene
        .cast_ray_all(
            Vec3::ZERO,
            Vec3::X,
            3.0,
            StaticQueryFilter {
                exclude: &[1],
                include_sensors: true,
            },
        )
        .unwrap();
    assert_eq!(hits.iter().map(|hit| hit.id).collect::<Vec<_>>(), [8, id]);
}

#[test]
fn world_space_contact_preserves_witnesses_clearances_and_exclusion() {
    let wall = shape_collider(
        &Collider3d::Cuboid {
            half_extents: Vec3::new(1.0, 2.0, 2.0),
        },
        PhysicsPose3d::new(
            Vec3::Y * 2.0,
            Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
        ),
    )
    .unwrap();
    let scene = StaticCollisionScene::with_ids([(99, wall.clone()), (5, wall)]).unwrap();
    let probe = SharedShape::ball(0.5);
    for (y, bound, expected) in [(3.75, 0.26, 0.25), (3.25, 0.0, -0.25)] {
        let contacts = scene
            .shape_contacts(
                probe.as_ref(),
                Pose::from_translation(Vector::Y * y),
                bound,
                StaticQueryFilter {
                    exclude: &[5],
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(contacts.unsupported_ids.is_empty());
        assert_eq!(contacts.contacts.len(), 1);
        let contact = contacts.contacts[0];
        assert_eq!(contact.id, 99);
        assert!(contact.point.abs_diff_eq(Vec3::Y * 3.0, 1e-5));
        assert!(contact.query_point.abs_diff_eq(Vec3::Y * (y - 0.5), 1e-5));
        assert!(contact.normal.abs_diff_eq(Vec3::Y, 1e-5));
        assert!((contact.surface_clearance - expected).abs() < 1e-5);
        assert!((contact.penetration_depth - (-expected).max(0.0)).abs() < 1e-5);
    }
    let hit = scene
        .cast_ray(Vec3::Y * 2.0, Vec3::Y, 1.01, StaticQueryFilter::default())
        .unwrap()
        .unwrap();
    assert_eq!(hit.id, 5);
    assert!(hit.point.abs_diff_eq(Vec3::Y * 3.0, 1e-5));
    assert!(hit.normal.abs_diff_eq(Vec3::Y, 1e-5));
}

#[test]
fn open_meshes_and_heightfields_query_their_surfaces() {
    let vertices = [
        Vec3::new(-4.0, 0.0, -4.0),
        Vec3::new(4.0, 0.0, -4.0),
        Vec3::new(-4.0, 0.0, 4.0),
        Vec3::new(4.0, 0.0, 4.0),
    ];
    let floor_mesh = Collider3d::TriMesh {
        vertices: vertices.into(),
        indices: [[0, 2, 1], [1, 2, 3]].into(),
    };
    let floor_field = Collider3d::Heightfield {
        rows: 2,
        columns: 2,
        heights: [0.0; 4].into(),
        scale: Vec3::new(8.0, 1.0, 8.0),
    };
    let scene = StaticCollisionScene::with_ids([
        (
            9,
            shape_collider(&floor_mesh, PhysicsPose3d::IDENTITY).unwrap(),
        ),
        (
            3,
            shape_collider(&floor_field, PhysicsPose3d::IDENTITY).unwrap(),
        ),
    ])
    .unwrap();
    let origin = Vec3::new(1.0, 2.0, 0.5);
    let filter = StaticQueryFilter::default();
    let hits = scene.cast_ray_all(origin, -Vec3::Y, 2.0, filter).unwrap();
    assert_eq!(hits.iter().map(|hit| hit.id).collect::<Vec<_>>(), [3, 9]);
    assert!(hits.iter().all(|hit| hit.normal.abs_diff_eq(Vec3::Y, 1e-6)));
    let probe = SharedShape::ball(0.5);
    for (y, expected) in [(0.75, 0.25), (0.25, -0.25)] {
        let result = scene
            .shape_contacts(
                probe.as_ref(),
                Pose::from_translation(Vector::new(1.0, y, 0.5)),
                0.26,
                filter,
            )
            .unwrap();
        assert!(result.unsupported_ids.is_empty());
        assert_eq!(
            result.contacts.iter().map(|hit| hit.id).collect::<Vec<_>>(),
            [3, 9]
        );
        for contact in result.contacts {
            assert!(contact.point.abs_diff_eq(Vec3::new(1.0, 0.0, 0.5), 1e-5));
            assert!(contact.normal.abs_diff_eq(Vec3::Y, 1e-5));
            assert!((contact.surface_clearance - expected).abs() < 1e-5);
        }
    }
}

#[test]
fn mesh_builder_preserves_reflected_sheared_geometry_and_bounds_offsets() {
    let mesh = Arc::new(
        MeshAsset::new(
            vec![Vec3::X, Vec3::X * 2.0, Vec3::X + Vec3::Y],
            vec![0, 1, 2],
            MeshAttributes::default(),
        )
        .unwrap(),
    );
    let affine = Affine3A::from_mat3_translation(
        Mat3::from_cols(-Vec3::X * 2.0, Vec3::new(0.5, 3.0, 0.0), Vec3::Z),
        Vec3::X * 10.0,
    );
    for (mode, expected_z) in [
        (MeshColliderMode::Bounds, 0.0005),
        (MeshColliderMode::TriMesh, 0.0),
    ] {
        let collider = mesh_collider(
            &MeshCollider3d {
                mesh: Arc::clone(&mesh),
                mode,
            },
            affine,
            Quat::IDENTITY,
        )
        .unwrap();
        let scene = StaticCollisionScene::with_ids([(5, collider)]).unwrap();
        let cast = |x| {
            scene
                .cast_ray(
                    Vec3::new(x, 0.5, 2.0),
                    -Vec3::Z,
                    3.0,
                    StaticQueryFilter::default(),
                )
                .unwrap()
        };
        let hit = cast(7.5).unwrap();
        assert!((hit.point.z - expected_z).abs() < 1e-5);
        assert_eq!(hit.normal, Vec3::Z);
        assert!(cast(9.0).is_none());
        assert_eq!(cast(8.4).is_some(), mode == MeshColliderMode::Bounds);
    }
}

#[test]
fn unknown_contacts_and_invalid_geometry_remain_explicit() {
    let voxel = ColliderBuilder::new(SharedShape::voxels(Vector::ONE, &[IVector::ZERO])).build();
    let scene = StaticCollisionScene::with_ids([(42, voxel.clone())]).unwrap();
    let probe = SharedShape::ball(1.0);
    let filter = StaticQueryFilter::default();
    let contacts = scene
        .shape_contacts(probe.as_ref(), Pose::IDENTITY, 0.0, filter)
        .unwrap();
    assert!(contacts.contacts.is_empty());
    assert_eq!(contacts.unsupported_ids, [42]);
    assert!(matches!(
        StaticCollisionScene::with_ids([(42, voxel.clone()), (42, voxel)]),
        Err(CollisionError::DuplicateId(42))
    ));

    let mut bodies = RigidBodySet::new();
    let mut colliders = ColliderSet::new();
    let body = bodies.insert(RigidBodyBuilder::fixed());
    let handle = colliders.insert_with_parent(ColliderBuilder::ball(1.0), body, &mut bodies);
    assert!(matches!(
        StaticCollisionScene::new([colliders[handle].clone()]),
        Err(CollisionError::AttachedCollider)
    ));
    assert!(matches!(
        scene.shape_contacts(probe.as_ref(), Pose::IDENTITY, -0.1, filter),
        Err(CollisionError::InvalidClearance)
    ));
    assert!(matches!(
        scene.cast_ray(Vec3::ZERO, Vec3::ZERO, 1.0, filter),
        Err(CollisionError::Physics(PhysicsError3d::InvalidRay))
    ));
    assert!(matches!(
        shape_collider(&Collider3d::Sphere { radius: 0.0 }, PhysicsPose3d::IDENTITY),
        Err(CollisionError::Physics(PhysicsError3d::InvalidCollider))
    ));
}
