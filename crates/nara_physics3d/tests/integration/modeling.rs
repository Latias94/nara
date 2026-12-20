use std::time::Duration;

use nara_app::App;
use nara_core::{Quat, Vec3};
use nara_physics3d::{
    Collider3d, ColliderOffset3d, CompoundCollider3d, ExternalForceAtPoint3d,
    ExternalImpulseAtPoint3d, Joint3d, JointKind3d, JointMotor3d, MassProperties3d,
    Physics3dPlugin, PhysicsError3d, PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d,
    RigidBody3d, Sleeping3d, Velocity3d,
};
use nara_scene::spatial::Transform3d;

const BALL: Collider3d = Collider3d::Sphere { radius: 0.5 };
const STEP: Duration = Duration::from_millis(10);

fn app() -> App {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    app
}

#[test]
fn offsets_and_compound_parts_are_committed_and_query_filters_compose() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let compound = CompoundCollider3d::new([
        (PhysicsPose3d::IDENTITY, BALL),
        (PhysicsPose3d::new(Vec3::X * 2.0, Quat::IDENTITY), BALL),
    ])
    .unwrap();
    let body = world
        .spawn((
            compound,
            ColliderOffset3d(PhysicsPose3d::new(Vec3::X * 2.0, Quat::IDENTITY)),
        ))
        .id();
    let one = world
        .spawn((BALL, Transform3d::from_xyz(6.0, 0.0, 0.0)))
        .id();
    let two = world
        .spawn((BALL, Transform3d::from_xyz(8.0, 0.0, 0.0)))
        .id();
    let three = world
        .spawn((BALL, Transform3d::from_xyz(10.0, 0.0, 0.0)))
        .id();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    let hits = physics
        .cast_ray_all(Vec3::ZERO, Vec3::X, 10.0, PhysicsQueryFilter3d::default())
        .unwrap();
    assert_eq!(
        hits.iter().map(|hit| hit.entity).collect::<Vec<_>>(),
        [body, one, two, three]
    );
    assert_eq!(hits[0].distance, 1.5);
    let filter = PhysicsQueryFilter3d {
        exclude: Some(one),
        exclude_entities: [Some(body), Some(two), None, None],
        ..Default::default()
    };
    let hit = physics
        .cast_ray(Vec3::ZERO, Vec3::X, 9.5, filter)
        .unwrap()
        .unwrap();
    assert_eq!(hit.entity, three);
    let projected = physics
        .project_point(Vec3::X * 8.0, false, filter)
        .unwrap()
        .unwrap();
    assert_eq!(projected.entity, three);
    assert_eq!(projected.distance, 1.5);
    assert_eq!(physics.compound_colliders().next().unwrap().parts.len(), 2);

    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .remove::<ColliderOffset3d>();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    assert_eq!(
        physics.compound_colliders().next().unwrap().pose,
        PhysicsPose3d::IDENTITY
    );
    assert_eq!(
        physics
            .cast_ray(Vec3::ZERO, Vec3::X, 1.0, PhysicsQueryFilter3d::default())
            .unwrap()
            .unwrap()
            .distance,
        0.0
    );
}

#[test]
fn mass_and_center_of_mass_control_point_force_and_impulse_response() {
    let mut app = app();
    let actor = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            BALL,
            Velocity3d::default(),
            MassProperties3d::mass(2.0).with_center_of_mass(Vec3::Y * 0.25),
            ColliderOffset3d(PhysicsPose3d::new(Vec3::Y * 0.2, Quat::IDENTITY)),
            ExternalImpulseAtPoint3d {
                impulse: Vec3::X * 2.0,
                point: Vec3::Y * 0.25,
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let first = *world.get::<Velocity3d>(actor).unwrap();
    assert!(
        first.linear.abs_diff_eq(Vec3::X, 1.0e-5) && first.angular.length() < 1.0e-5,
        "{first:?}"
    );
    assert_eq!(
        world.get::<ExternalImpulseAtPoint3d>(actor),
        Some(&ExternalImpulseAtPoint3d::default())
    );
    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .insert(ExternalForceAtPoint3d {
            force: Vec3::X * 4.0,
            point: Vec3::Y,
        });
    app.step_fixed(STEP).unwrap();
    let second = app.world().get::<Velocity3d>(actor).unwrap();
    assert!((second.linear.x - first.linear.x - 0.02).abs() < 1.0e-4 && second.angular.z < 0.0);
    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .insert(MassProperties3d::density(0.0));
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().resource::<PhysicsWorld3d>().body_error(actor),
        Some(PhysicsError3d::InvalidMassProperties)
    );
}

#[test]
fn sleep_is_observable_and_can_be_disabled() {
    let mut app = app();
    let actor = app
        .world_mut()
        .unwrap()
        .spawn((RigidBody3d::Dynamic, BALL, Sleeping3d::default()))
        .id();
    for _ in 0..70 {
        app.step_fixed(STEP).unwrap();
    }
    assert!(app.world().get::<Sleeping3d>(actor).unwrap().sleeping);
    app.world_mut()
        .unwrap()
        .get_mut::<Sleeping3d>(actor)
        .unwrap()
        .can_sleep = false;
    for _ in 0..70 {
        app.step_fixed(STEP).unwrap();
    }
    assert!(!app.world().get::<Sleeping3d>(actor).unwrap().sleeping);
}

#[test]
fn velocity_kinematics_integrate_and_interpolate_with_no_pose_feedback() {
    let mut app = app();
    app.insert_resource(nara_app::FixedTime::new(STEP).unwrap())
        .unwrap();
    let actor = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::KinematicVelocity,
            BALL,
            nara_physics3d::PhysicsInterpolation::Interpolate,
            Velocity3d {
                linear: Vec3::X * 3.0,
                angular: Vec3::ZERO,
            },
        ))
        .id();
    for _ in 0..9 {
        app.update_with_delta(STEP / 2).unwrap();
    }
    let world = app.world();
    let committed = world
        .resource::<PhysicsWorld3d>()
        .body_pose(actor)
        .unwrap()
        .translation;
    let visual = world.get::<Transform3d>(actor).unwrap().translation;
    assert!(committed.abs_diff_eq(Vec3::X * 0.12, 1.0e-5));
    assert!(visual.abs_diff_eq(Vec3::X * 0.105, 1.0e-5));
}

#[test]
fn a_motor_drives_a_slider_along_its_authored_axis() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let anchor = world.spawn(RigidBody3d::Static).id();
    let body = world.spawn((RigidBody3d::Dynamic, BALL)).id();
    let joint = world
        .spawn((
            Joint3d::new(
                anchor,
                body,
                JointKind3d::Prismatic {
                    limits: Some([0.0, 1.5]),
                },
            )
            .with_axis(Vec3::Y),
            JointMotor3d {
                target_pos: 1.0,
                target_vel: 0.0,
                stiffness: 100.0,
                damping: 20.0,
                max_force: 200.0,
            },
        ))
        .id();
    for _ in 0..150 {
        app.step_fixed(STEP).unwrap();
    }
    let physics = app.world().resource::<PhysicsWorld3d>();
    assert!(physics.contains_joint(joint));
    let position = physics.body_pose(body).unwrap().translation;
    assert!(position.abs_diff_eq(Vec3::Y, 0.01), "{position:?}");
}

#[test]
fn springs_and_spherical_cones_constrain_native_motion() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let anchor = world.spawn(RigidBody3d::Static).id();
    let spring = world
        .spawn((
            RigidBody3d::Dynamic,
            BALL,
            Transform3d::from_xyz(0.0, 3.0, 0.0),
        ))
        .id();
    let swinger = world
        .spawn((
            RigidBody3d::Dynamic,
            BALL,
            Transform3d::from_rotation(Quat::from_rotation_z(0.6)),
        ))
        .id();
    world.spawn(Joint3d::new(
        anchor,
        spring,
        JointKind3d::Spring {
            rest_length: 2.0,
            stiffness: 80.0,
            damping: 18.0,
        },
    ));
    world.spawn(Joint3d::new(anchor, swinger, JointKind3d::Spherical).with_cone_limit(0.2));
    for _ in 0..160 {
        app.step_fixed(STEP).unwrap();
    }
    let physics = app.world().resource::<PhysicsWorld3d>();
    let spring_position = physics.body_pose(spring).unwrap().translation;
    assert!(
        (spring_position.length() - 2.0).abs() < 0.02,
        "{spring_position:?}"
    );
    let swing = physics.body_pose(swinger).unwrap().rotation * Vec3::X;
    assert!(swing.angle_between(Vec3::X) <= 0.21, "{swing:?}");
}

#[test]
fn headless_model_scene_colliders_work_without_render_3d_and_survive_reload_cycles() {
    use std::sync::Arc;

    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, NpakEntryKind, RuntimeAssetSource,
        convex_hull::{ConvexHull3d, ConvexHullSetAsset, convex_collision_kind},
        cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
        model::{MeshAsset, MeshAttributes, ModelAsset, ModelNode, ModelPrimitive},
    };
    use nara_core::{Affine3A, AssetId};
    use nara_physics3d::{ModelColliderFailure3d, ModelColliderProvider};
    use nara_scene::{
        components::{Collider3dSource, ModelScene3dSource},
        spatial::{Spatial3dPlugin, SpatialPlugin},
    };

    let source_id: AssetId = "0193cfee-1971-7000-8000-000000000077".parse().unwrap();
    let model_ref = AssetProductRef::primary(source_id);
    let mesh_ref = AssetProductRef::named(source_id, "mesh:wall:0").unwrap();
    let wall_mesh = Collider3d::Cuboid {
        half_extents: Vec3::new(0.4, 0.9, 1.6),
    }
    .triangulate(PhysicsPose3d::new(Vec3::new(0.0, 0.9, 0.0), Quat::IDENTITY))
    .unwrap();
    let wall_indices: Vec<u32> = wall_mesh.triangles.iter().flatten().copied().collect();
    let mesh_asset = MeshAsset::new(
        wall_mesh.vertices.clone(),
        wall_indices.clone(),
        MeshAttributes::default(),
    )
    .unwrap();
    let hull_asset = ConvexHullSetAsset::new(vec![
        ConvexHull3d::new(wall_mesh.vertices, wall_indices).unwrap(),
    ])
    .unwrap();
    let node = ModelNode {
        id: "0193cfee-1971-7000-8000-000000000078".parse().unwrap(),
        name: "Wall".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        primitives: vec![ModelPrimitive {
            mesh: mesh_ref,
            material: None,
        }],
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    };
    let hull_ref = node.convex_hull_product().unwrap();
    let model_asset = ModelAsset::new(vec![node]).unwrap();

    // Archive intentionally omits materials, images, skeletons, animations, and cameras.
    let model_bytes = model_asset.encode_cooked().unwrap();
    let mesh_bytes = mesh_asset.encode_cooked().unwrap();
    let hull_bytes = hull_asset.encode_cooked();
    let inputs = [
        NpakInput::for_product(
            model_ref,
            NpakEntryKind::Model,
            &model_bytes,
            NpakCompression::None,
        ),
        NpakInput::for_product(
            mesh_ref,
            NpakEntryKind::Mesh,
            &mesh_bytes,
            NpakCompression::None,
        ),
        NpakInput::for_product(
            hull_ref,
            convex_collision_kind(),
            &hull_bytes,
            NpakCompression::None,
        ),
    ];
    let archive = NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap();

    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Spatial3dPlugin, Physics3dPlugin))
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(Arc::new(archive)))
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();

    let total_colliders = |physics: &PhysicsWorld3d| {
        physics.colliders().count() + physics.compound_colliders().count()
    };
    let settle_until = |app: &mut App, predicate: &dyn Fn(&App) -> bool| {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            app.update().unwrap();
            app.step_fixed(STEP).unwrap();
            if predicate(app) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for headless physics assets to settle"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    };

    for (collider_kind, expected_count, should_hit) in [
        ("none", 0, false),
        ("bounds", 1, true),
        ("trimesh", 1, true),
        ("convex_hull_set", 1, true),
    ] {
        // Reload twice to verify zero leaked shapes or duplicate colliders across cycles.
        for _cycle in 0..2 {
            let root = app
                .world_mut()
                .unwrap()
                .spawn((
                    Transform3d::IDENTITY,
                    ModelScene3dSource {
                        model: model_ref,
                        material: None,
                        enable_cameras: false,
                        enable_shadows: false,
                        animation_root: None,
                        collider: collider_kind.into(),
                    },
                ))
                .id();
            if expected_count > 0 {
                settle_until(&mut app, &|app| {
                    total_colliders(app.world().resource::<PhysicsWorld3d>()) == expected_count
                });
            } else {
                for _ in 0..8 {
                    app.update().unwrap();
                    app.step_fixed(STEP).unwrap();
                }
            }
            assert_eq!(
                *app.world().resource::<ModelColliderProvider>(),
                ModelColliderProvider::Headless
            );
            assert!(app.world().get::<ModelColliderFailure3d>(root).is_none());
            let physics = app.world().resource::<PhysicsWorld3d>();
            assert_eq!(
                total_colliders(physics),
                expected_count,
                "collider_kind={collider_kind}"
            );
            let hit = physics
                .cast_ray(
                    Vec3::new(-4.0, 0.9, 0.0),
                    Vec3::X,
                    10.0,
                    PhysicsQueryFilter3d::default(),
                )
                .unwrap();
            assert_eq!(hit.is_some(), should_hit, "collider_kind={collider_kind}");
            if let Some(hit) = hit {
                assert!(
                    (hit.distance - 3.6).abs() < 1e-4,
                    "collider_kind={collider_kind}, distance={}",
                    hit.distance
                );
                assert!(hit.point.abs_diff_eq(Vec3::new(-0.4, 0.9, 0.0), 1e-4));
                assert!(hit.normal.abs_diff_eq(Vec3::NEG_X, 1e-4));
            }
            if matches!(collider_kind, "bounds" | "trimesh") {
                let hierarchy = |app: &mut App| {
                    let world = app.world_mut().unwrap();
                    world
                        .query::<(nara_ecs::Entity, &nara_scene::components::MeshCollider3d)>()
                        .iter(world)
                        .map(|(e, c)| (e, Arc::clone(&c.mesh)))
                        .collect::<Vec<_>>()
                };
                let before = hierarchy(&mut app);
                assert_eq!(before.len(), 1);
                for _ in 0..4 {
                    app.step_fixed(STEP).unwrap();
                }
                let after = hierarchy(&mut app);
                assert_eq!(after.len(), 1);
                assert_eq!(before[0].0, after[0].0);
                assert!(Arc::ptr_eq(&before[0].1, &after[0].1));
                app.world_mut()
                    .unwrap()
                    .insert_resource(nara_scene::ModelSceneColliderAuthority);
                settle_until(&mut app, &|app| {
                    total_colliders(app.world().resource::<PhysicsWorld3d>()) == 0
                });
                assert!(hierarchy(&mut app).is_empty());
                app.world_mut()
                    .unwrap()
                    .remove_resource::<nara_scene::ModelSceneColliderAuthority>();
                settle_until(&mut app, &|app| {
                    total_colliders(app.world().resource::<PhysicsWorld3d>()) == 1
                });
            }
            app.world_mut().unwrap().despawn(root);
            settle_until(&mut app, &|app| {
                total_colliders(app.world().resource::<PhysicsWorld3d>()) == 0
            });
            assert_eq!(
                total_colliders(app.world().resource::<PhysicsWorld3d>()),
                0,
                "leaked collider after despawning {collider_kind}"
            );
        }
    }

    // Explicit Collider3dSource (`mesh_trimesh`) also hydrates cleanly headless.
    let explicit = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform3d::IDENTITY,
            Collider3dSource {
                shape: "mesh_trimesh".into(),
                mesh: Some(mesh_ref),
                ..Default::default()
            },
        ))
        .id();
    settle_until(&mut app, &|app| {
        total_colliders(app.world().resource::<PhysicsWorld3d>()) == 1
    });
    let hit = app
        .world()
        .resource::<PhysicsWorld3d>()
        .cast_ray(
            Vec3::new(-4.0, 0.9, 0.0),
            Vec3::X,
            10.0,
            PhysicsQueryFilter3d::default(),
        )
        .unwrap()
        .unwrap();
    assert!((hit.distance - 3.6).abs() < 1e-4);
    assert!(hit.normal.abs_diff_eq(Vec3::NEG_X, 1e-4));
    app.world_mut().unwrap().despawn(explicit);
    settle_until(&mut app, &|app| {
        total_colliders(app.world().resource::<PhysicsWorld3d>()) == 0
    });
    assert_eq!(total_colliders(app.world().resource::<PhysicsWorld3d>()), 0);

    // Invalid collider mode surfaces a structured diagnostic component instead of silent skip.
    let invalid = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform3d::IDENTITY,
            ModelScene3dSource {
                model: model_ref,
                material: None,
                enable_cameras: false,
                enable_shadows: false,
                animation_root: None,
                collider: "invalid_mode".into(),
            },
        ))
        .id();
    settle_until(&mut app, &|app| {
        app.world().get::<ModelColliderFailure3d>(invalid).is_some()
    });
    assert!(
        app.world()
            .get::<ModelColliderFailure3d>(invalid)
            .is_some_and(|failure| failure.message.contains("collider"))
    );
}
