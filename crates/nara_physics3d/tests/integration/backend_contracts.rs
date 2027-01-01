use nara_app::{App, FixedTime};
use nara_core::{Quat, Vec3};
use nara_ecs::Component;
use nara_physics3d::{
    CharacterConfig3d, CharacterController3d, Collider3d, ColliderOffset3d, CollisionGroups3d,
    CompoundCollider3d, Physics3dPlugin, PhysicsArea3d, PhysicsAreaOverrideMode, PhysicsBackend,
    PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d, PointGravity3d, RigidBody3d, Sensor3d,
    Sleeping3d, Velocity3d,
    stateless::{StaticCollisionScene, StaticShape3d, shape_collider},
};
use nara_scene::spatial::{FloatingOrigin3d, OriginExempt, SpatialPlugin, Transform};
use std::time::Duration;

const BACKENDS: &[PhysicsBackend] = &[
    #[cfg(feature = "rapier")]
    PhysicsBackend::Rapier,
    #[cfg(feature = "baryx")]
    PhysicsBackend::Baryx,
];
const DT: Duration = Duration::from_millis(20);
const BALL: Collider3d = Collider3d::sphere(0.5);
fn fixture(backend: PhysicsBackend) -> App {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics3dPlugin::with_backend(backend)))
        .unwrap();
    app.insert_resource(FixedTime::new(DT).unwrap()).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    assert_eq!(physics(&app).backend(), backend);
    app
}
fn physics(app: &App) -> &PhysicsWorld3d {
    app.world().resource()
}
fn pose(x: f32) -> PhysicsPose3d {
    PhysicsPose3d::new(Vec3::X * x, Quat::IDENTITY)
}

#[test]
fn compound_gap_is_inside_bounds_but_outside_both_parts() {
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        let shape = CompoundCollider3d::new([(pose(-3.), BALL), (pose(3.), BALL)]).unwrap();
        let e = app
            .world_mut()
            .unwrap()
            .spawn((shape, ColliderOffset3d(pose(1.)), RigidBody3d::Static))
            .id();
        app.step_fixed(DT).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld3d>()
            .enable_compound_seams(e);
        let p = physics(&app);
        assert_eq!(
            p.overlap_aabb(Vec3::X, Vec3::X, Default::default())
                .unwrap(),
            [e]
        );
        assert!(
            p.overlap_shape(&BALL, pose(1.), Default::default())
                .unwrap()
                .is_empty()
        );
        assert!(
            p.overlap_aabb(
                -Vec3::splat(f32::MAX),
                Vec3::splat(f32::MAX),
                Default::default()
            )
            .is_err()
        );
    }
}

#[test]
fn kinematic_solid_contact_tracks_the_committed_tick() {
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        let w = app.world_mut().unwrap();
        w.spawn((BALL, RigidBody3d::Static));
        let e = w
            .spawn((
                BALL,
                RigidBody3d::KinematicPosition,
                Transform::from_xyz(2., 0., 0.),
            ))
            .id();
        app.step_fixed(DT).unwrap();
        for (x, count) in [(0.8, 1), (2., 0)] {
            app.world_mut()
                .unwrap()
                .get_mut::<Transform>(e)
                .unwrap()
                .translation
                .x = x;
            app.step_fixed(DT).unwrap();
            assert_eq!(physics(&app).body_pose(e).unwrap().translation.x, x);
            // Rapier exposes the last solver substep. Baryx synthesizes these pairs
            // from committed poses because native non-dynamic pairs are absent.
            #[cfg(feature = "rapier")]
            if backend == PhysicsBackend::Rapier {
                assert_eq!(physics(&app).contacts_with(e).len(), 1 - count);
                app.step_fixed(DT).unwrap();
            }
            assert_eq!(
                physics(&app).contacts_with(e).len(),
                count,
                "{backend:?} at {x}"
            );
        }
    }
}

#[test]
fn origin_exempt_dynamic_contact_exits_before_next_step() {
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        let w = app.world_mut().unwrap();
        w.spawn((BALL, RigidBody3d::Static, OriginExempt));
        let e = w
            .spawn((BALL, RigidBody3d::Dynamic, Transform::from_xyz(0.9, 0., 0.)))
            .id();
        app.step_fixed(DT).unwrap();
        assert_eq!(physics(&app).contacts_with(e).len(), 1);
        app.world_mut()
            .unwrap()
            .spawn((FloatingOrigin3d, Transform::from_xyz(50000., 0., 0.)));
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(physics(&app).contacts_with(e).is_empty(), "{backend:?}");
    }
}

#[test]
fn offset_point_gravity_targets_the_sensor_center() {
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        let w = app.world_mut().unwrap();
        w.spawn((
            Collider3d::sphere(4.),
            ColliderOffset3d(pose(2.)),
            Sensor3d,
            PhysicsArea3d {
                gravity_mode: PhysicsAreaOverrideMode::Replace,
                point_gravity: Some(PointGravity3d {
                    strength: 5.,
                    ..Default::default()
                }),
                ..Default::default()
            },
        ));
        let e = w
            .spawn((
                BALL,
                Transform::from_xyz(1., 0., 0.),
                RigidBody3d::Dynamic,
                Velocity3d::default(),
            ))
            .id();
        app.step_fixed(DT).unwrap();
        assert!(
            app.world().get::<Velocity3d>(e).unwrap().linear.x > 0.,
            "{backend:?}"
        );
    }
}

#[test]
fn constant_area_allows_sleep_and_removal_wakes_the_body() {
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        let w = app.world_mut().unwrap();
        w.resource_mut::<PhysicsWorld3d>()
            .set_gravity(Vec3::NEG_Y * 10.)
            .unwrap();
        let area = w
            .spawn((
                Collider3d::sphere(4.),
                Sensor3d,
                PhysicsArea3d {
                    gravity_mode: PhysicsAreaOverrideMode::Replace,
                    gravity: Some(Vec3::ZERO),
                    ..Default::default()
                },
            ))
            .id();
        let e = w
            .spawn((
                BALL,
                RigidBody3d::Dynamic,
                Sleeping3d::default(),
                Velocity3d::default(),
            ))
            .id();
        for _ in 0..180 {
            app.step_fixed(DT).unwrap();
        }
        assert!(
            app.world().get::<Sleeping3d>(e).unwrap().sleeping,
            "{backend:?}"
        );
        app.world_mut().unwrap().despawn(area);
        app.step_fixed(DT).unwrap();
        assert!(
            app.world().get::<Velocity3d>(e).unwrap().linear.y < 0.,
            "{backend:?}"
        );
    }
}

#[test]
fn late_disabling_filter_retires_existing_and_new_matches() {
    #[derive(Component)]
    struct Hidden;
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        let e = app.world_mut().unwrap().spawn((BALL, Hidden)).id();
        app.step_fixed(DT).unwrap();
        assert!(physics(&app).body_pose(e).is_some());
        app.world_mut()
            .unwrap()
            .register_disabling_component::<Hidden>();
        app.step_fixed(DT).unwrap();
        assert!(physics(&app).body_pose(e).is_none());
        app.world_mut().unwrap().entity_mut(e).remove::<Hidden>();
        app.step_fixed(DT).unwrap();
        assert!(physics(&app).body_pose(e).is_some());
        app.world_mut().unwrap().entity_mut(e).insert(Hidden);
        app.step_fixed(DT).unwrap();
        assert!(physics(&app).body_pose(e).is_none());
    }
}

#[test]
fn character_sweeps_honor_sensors_and_ungrouped_zero_masks() {
    for &backend in BACKENDS {
        for sensor in [false, true] {
            let mut app = fixture(backend);
            let mut wall = app.world_mut().unwrap().spawn((
                Collider3d::cuboid_half(Vec3::new(0.25, 2., 2.)),
                Transform::from_xyz(2., 0., 0.),
            ));
            if sensor {
                wall.insert(Sensor3d);
            } else {
                wall.insert(CollisionGroups3d::new(0, 0));
            }
            app.step_fixed(DT).unwrap();
            let character =
                CharacterController3d::new(&BALL, CharacterConfig3d::default()).unwrap();
            for include_sensors in [false, true] {
                let m = physics(&app)
                    .move_character(
                        &character,
                        pose(0.),
                        Vec3::X * 4.,
                        DT,
                        PhysicsQueryFilter3d {
                            include_sensors,
                            ..Default::default()
                        },
                    )
                    .unwrap();
                assert_eq!(
                    m.translation.x < 2.,
                    !sensor || include_sensors,
                    "{backend:?} {m:?}"
                );
            }
        }
    }
}

#[test]
fn static_solid_ray_inside_and_invalid_overlap_pose() {
    for &backend in BACKENDS {
        let scene =
            StaticCollisionScene::with_backend(backend, [shape_collider(&BALL, pose(0.)).unwrap()])
                .unwrap();
        let hit = scene
            .cast_ray_solid(Vec3::ZERO, Vec3::X, 1., Default::default())
            .unwrap()
            .unwrap();
        assert_eq!(hit.distance, 0.);
        assert_eq!(hit.point, Vec3::ZERO);
        assert!(hit.normal.is_normalized());
        let query = StaticShape3d::new(&BALL).unwrap();
        assert!(
            scene
                .overlaps_shape(&query, pose(f32::NAN), Default::default())
                .is_err()
        );
        assert!(
            scene
                .overlaps_shape(&query, pose(0.25), Default::default())
                .unwrap()
        );
    }
}

#[cfg(feature = "debug-draw")]
#[test]
fn debug_wireframes_match_across_engines() {
    use nara_physics3d::{PhysicsDebugDraw3dConfig, draw_physics_world_3d};
    use nara_render_frame::DebugDraw3d;
    let mut baseline = None;
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        for (i, c) in [
            Collider3d::cuboid_half(Vec3::splat(0.7)),
            BALL,
            Collider3d::capsule_y(0.7, 0.45),
            Collider3d::cylinder_y(0.8, 0.5),
        ]
        .into_iter()
        .enumerate()
        {
            app.world_mut()
                .unwrap()
                .spawn((c, Transform::from_xyz(i as f32 * 2.5, 0., 0.)));
        }
        app.step_fixed(DT).unwrap();
        let mut draw = DebugDraw3d::default();
        draw_physics_world_3d(
            physics(&app),
            &PhysicsDebugDraw3dConfig::default(),
            &mut draw,
        );
        assert_eq!(draw.lines().len(), 12 + 72 + 100 + 52);
        assert!(
            draw.lines()
                .iter()
                .all(|l| l.points.iter().all(|p| p.is_finite()))
        );
        let points: Vec<_> = draw.lines().iter().map(|l| l.points).collect();
        if let Some(first) = baseline.replace(points.clone()) {
            assert_eq!(first, points);
        }
    }
}

#[test]
fn concave_targets_are_valid_but_concave_probes_are_rejected() {
    use nara_physics3d::{PhysicsError3d, PreparedShape3d};
    let mesh = Collider3d::TriMesh {
        vertices: [Vec3::ZERO, Vec3::Z, Vec3::X].into(),
        indices: [[0, 1, 2]].into(),
    };
    assert!(matches!(
        PreparedShape3d::new(&mesh),
        Err(PhysicsError3d::ConcaveQueryShape)
    ));
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        let e = app
            .world_mut()
            .unwrap()
            .spawn((mesh.clone(), RigidBody3d::Static))
            .id();
        app.step_fixed(DT).unwrap();
        let p = physics(&app);
        assert_eq!(
            p.overlap_shape(&BALL, pose(0.1), Default::default())
                .unwrap(),
            [e]
        );
        assert_eq!(
            p.intersects_shape(&mesh, pose(0.), Default::default()),
            Err(PhysicsError3d::ConcaveQueryShape)
        );
    }
}

#[test]
fn capsule_poles_have_no_zero_area_triangles() {
    let mesh = Collider3d::capsule_y(0.7, 0.5)
        .triangulate(pose(0.))
        .unwrap();
    assert!(!mesh.triangles.is_empty());
    for tri in mesh.triangles {
        let [a, b, c] = tri.map(|i| mesh.vertices[i as usize]);
        assert!((b - a).cross(c - a).length_squared() > 1e-12);
    }
}

#[test]
fn steady_area_gravity_allows_a_supported_body_to_sleep() {
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        let w = app.world_mut().unwrap();
        w.spawn((
            Collider3d::sphere(4.),
            Sensor3d,
            PhysicsArea3d {
                gravity_mode: PhysicsAreaOverrideMode::Replace,
                gravity: Some(Vec3::NEG_Y * 10.),
                ..Default::default()
            },
        ));
        w.spawn((
            Collider3d::cuboid_half(Vec3::new(4., 0.5, 4.)),
            Transform::from_xyz(0., -1., 0.),
        ));
        let e = w
            .spawn((
                BALL,
                RigidBody3d::Dynamic,
                Sleeping3d::default(),
                Velocity3d::default(),
            ))
            .id();
        for _ in 0..200 {
            app.step_fixed(DT).unwrap();
        }
        assert!(
            app.world().get::<Sleeping3d>(e).unwrap().sleeping,
            "{backend:?}"
        );
    }
}

#[cfg(feature = "ragdoll")]
#[test]
fn late_custom_filter_on_a_bone_retires_its_proxy() {
    use nara_physics3d::ragdoll::{
        PhysicalBone3d, PhysicalBoneShape3d, Ragdoll3d, Ragdoll3dPlugin, RagdollBodies3d,
    };
    #[derive(Component)]
    struct Paused;
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        app.add_plugins(Ragdoll3dPlugin).unwrap();
        let w = app.world_mut().unwrap();
        let owner = w.spawn(Ragdoll3d::default()).id();
        let bone = w
            .spawn((
                PhysicalBone3d::new(owner, PhysicalBoneShape3d::Sphere { radius: 0.2 }),
                Transform::IDENTITY,
            ))
            .id();
        app.step_fixed(DT).unwrap();
        let proxy = app
            .world()
            .resource::<RagdollBodies3d>()
            .body(bone)
            .unwrap();
        let w = app.world_mut().unwrap();
        w.register_disabling_component::<Paused>();
        w.entity_mut(bone).insert(Paused);
        app.step_fixed(DT).unwrap();
        assert_eq!(app.world().resource::<RagdollBodies3d>().body(bone), None);
        assert!(physics(&app).body_pose(proxy).is_none());
        app.world_mut().unwrap().entity_mut(bone).remove::<Paused>();
        app.step_fixed(DT).unwrap();
        let resumed = app
            .world()
            .resource::<RagdollBodies3d>()
            .body(bone)
            .unwrap();
        assert_ne!(resumed, proxy);
        assert!(physics(&app).body_pose(resumed).is_some());
    }
}

#[test]
fn equal_distance_rays_prefer_upward_support_before_identity() {
    use nara_scene::EntityIdentity;
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        let w = app.world_mut().unwrap();
        let sloped = w
            .spawn((
                Collider3d::sphere(0.625),
                Transform::from_xyz(0.375, -0.5, 0.),
                EntityIdentity("0193f990-1111-7000-8000-000000000001".parse().unwrap()),
            ))
            .id();
        let floor = w
            .spawn((
                Collider3d::cuboid_half(Vec3::splat(0.5)),
                Transform::from_xyz(0., -0.5, 0.),
                EntityIdentity("0193f990-1111-7000-8000-000000000002".parse().unwrap()),
            ))
            .id();
        app.step_fixed(DT).unwrap();
        let p = physics(&app);
        let hits = p
            .cast_ray_all(Vec3::Y, Vec3::NEG_Y, 2., Default::default())
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].distance, hits[1].distance);
        assert_eq!(
            [hits[0].entity, hits[1].entity],
            [floor, sloped],
            "{backend:?}"
        );
        assert_eq!(
            p.cast_ray(Vec3::Y, Vec3::NEG_Y, 2., Default::default())
                .unwrap(),
            Some(hits[0])
        );
    }
}

#[test]
fn slide_threshold_is_independent_of_climb_limit() {
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        let rotation = Quat::from_rotation_z(0.55);
        app.world_mut().unwrap().spawn((
            Collider3d::cuboid_half(Vec3::new(4., 0.5, 4.)),
            Transform::from_rotation(rotation),
        ));
        app.step_fixed(DT).unwrap();
        for (min_slope_slide_angle, max_slope_climb_angle, slides) in
            [(0.3, 0.4, true), (0.8, 0.4, false), (0.3, 0.7, true)]
        {
            let controller = CharacterController3d::new(
                &BALL,
                CharacterConfig3d {
                    max_slope_climb_angle,
                    min_slope_slide_angle,
                    ..Default::default()
                },
            )
            .unwrap();
            let start = PhysicsPose3d::new(rotation * Vec3::Y * 1.03, Quat::IDENTITY);
            let movement = physics(&app)
                .move_character(
                    &controller,
                    start,
                    Vec3::NEG_Y * 0.2,
                    DT,
                    Default::default(),
                )
                .unwrap();
            assert_eq!(movement.sliding, slides, "{backend:?} {movement:?}");
            assert_eq!(
                movement.translation.x < -0.02,
                slides,
                "{backend:?} {movement:?}"
            );
        }
    }
}

#[test]
fn solid_projection_keeps_deep_convex_interiors() {
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        let cube = Collider3d::cuboid_half(Vec3::ONE);
        let hull = Collider3d::ConvexHull {
            points: vec![Vec3::X, -Vec3::X, Vec3::Y, -Vec3::Y, Vec3::Z, -Vec3::Z].into(),
        };
        let shapes = [cube, Collider3d::sphere(1.), hull.clone(), hull];
        let mut queries = Vec::new();
        for (i, shape) in shapes.into_iter().enumerate() {
            let point = Vec3::X * (i as f32 * 4.);
            let groups = if i == 3 {
                CollisionGroups3d::new(0, 0)
            } else {
                CollisionGroups3d::ALL
            };
            let id = app
                .world_mut()
                .unwrap()
                .spawn((shape, groups, Transform::from_translation(point)))
                .id();
            queries.push((id, point));
        }
        // A normal collider already offers distance zero, so the masked hull
        // must win on identity even with a subnormal surface-search radius.
        let (masked, point) = queries[3];
        let w = app.world_mut().unwrap();
        w.entity_mut(masked).insert(nara_scene::EntityIdentity(
            "00000000-0000-0000-0000-000000000001".parse().unwrap(),
        ));
        w.spawn((BALL, Transform::from_translation(point)));
        app.step_fixed(DT).unwrap();
        for (id, point) in queries {
            let hit = physics(&app)
                .project_point(point, true, Default::default())
                .unwrap()
                .unwrap();
            assert_eq!(
                (hit.entity, hit.is_inside, hit.point, hit.distance),
                (id, true, point, 0.),
                "{backend:?}"
            );
        }
    }
}

#[test]
fn dynamic_sensors_receive_area_gravity() {
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        let w = app.world_mut().unwrap();
        w.spawn((
            Collider3d::sphere(4.),
            Sensor3d,
            PhysicsArea3d {
                gravity_mode: PhysicsAreaOverrideMode::Replace,
                gravity: Some(Vec3::X * 10.),
                ..Default::default()
            },
        ));
        let e = w
            .spawn((BALL, Sensor3d, RigidBody3d::Dynamic, Velocity3d::default()))
            .id();
        app.step_fixed(DT).unwrap();
        assert!(
            app.world().get::<Velocity3d>(e).unwrap().linear.x > 0.1,
            "{backend:?}"
        );
    }
}

#[test]
fn sphere_sweep_across_separate_coplanar_triangles_keeps_face_normal() {
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        let corners = [
            Vec3::new(-5., 0., -5.),
            Vec3::new(5., 0., -5.),
            Vec3::new(5., 0., 5.),
            Vec3::new(-5., 0., 5.),
        ];
        for tri in [[0, 2, 1], [0, 3, 2]] {
            app.world_mut().unwrap().spawn((
                RigidBody3d::Static,
                Collider3d::TriMesh {
                    vertices: tri.map(|i| corners[i]).into(),
                    indices: vec![[0, 1, 2]].into(),
                },
            ));
        }
        app.step_fixed(DT).unwrap();
        let hit = physics(&app)
            .sphere_cast(
                Vec3::new(-1., 0.6, 0.),
                0.5,
                Vec3::new(2., -0.2, 0.),
                Default::default(),
            )
            .unwrap()
            .unwrap();
        assert!(
            hit.normal.y > 0.999 && (hit.fraction - 0.5).abs() < 0.005,
            "{backend:?} {hit:?}"
        );
    }
}

#[test]
fn solver_bytes_ignore_allocation_order_with_active_and_pending_rebase_contacts() {
    use nara_app::FixedBytes;
    use nara_scene::spatial::FloatingOriginSettings3d;
    for &backend in BACKENDS {
        let run = |reverse: bool| {
            let mut app = fixture(backend);
            let w = app.world_mut().unwrap();
            let mut entities = Vec::new();
            for i in 0..3 {
                let index = if reverse { 2 - i } else { i };
                let id = match index {
                    0 => w
                        .spawn((RigidBody3d::Static, BALL, Transform::from_xyz(128., 0., 0.)))
                        .id(),
                    1 => w
                        .spawn((
                            RigidBody3d::Dynamic,
                            BALL,
                            Transform::from_xyz(128., 0.98, 0.),
                        ))
                        .id(),
                    _ => w
                        .spawn((
                            RigidBody3d::Static,
                            Sensor3d,
                            BALL,
                            Transform::from_xyz(0., 1., 0.),
                            OriginExempt,
                        ))
                        .id(),
                };
                entities.push(id);
            }
            if reverse {
                entities.reverse();
            }
            app.step_fixed(DT).unwrap();
            assert!(!physics(&app).contacts_with(entities[0]).is_empty());
            assert!(physics(&app).contacts_with(entities[2]).is_empty());
            let w = app.world_mut().unwrap();
            let mut settings = w.resource_mut::<FloatingOriginSettings3d>();
            settings.rebase_threshold = 64.;
            settings.grid_snap = 1.;
            w.spawn((FloatingOrigin3d, Transform::from_xyz(128., 0., 0.)));
            app.update_with_delta(DT / 4).unwrap();
            let p = physics(&app);
            assert!(!p.contacts_with(entities[2]).is_empty(), "{backend:?}");
            let ordinal = |e| entities.iter().position(|&id| id == e).map(|i| i as u64);
            let mut out = FixedBytes::new(&ordinal);
            p.encode_solver_state(&entities, &mut out);
            out.try_finish().unwrap()
        };
        let (a, b) = (run(false), run(true));
        assert_eq!(a.len(), b.len(), "{backend:?}");
        assert_eq!(
            a.iter().zip(&b).position(|(x, y)| x != y),
            None,
            "{backend:?}"
        );
    }
}

#[cfg(feature = "rapier")]
#[test]
fn oblique_solid_ray_from_surface_uses_outward_normal() {
    let shape = Collider3d::cuboid_half(Vec3::ONE);
    let scene = StaticCollisionScene::with_backend(
        PhysicsBackend::Rapier,
        [shape_collider(&shape, pose(0.)).unwrap()],
    )
    .unwrap();
    let hit = scene
        .cast_ray_solid(Vec3::Y, Vec3::new(0.5, -1., 0.), 2., Default::default())
        .unwrap()
        .unwrap();
    assert_eq!(hit.distance, 0.);
    assert_eq!(hit.normal, Vec3::Y);
}

#[test]
fn static_query_sync_withdraws_invalid_bodies_and_forgets_removed_errors() {
    for &backend in BACKENDS {
        let mut app = fixture(backend);
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((BALL, RigidBody3d::Static))
            .id();
        app.step_fixed(DT).unwrap();
        let hits = |p: &PhysicsWorld3d| {
            let ray = p
                .cast_ray(-Vec3::X * 2., Vec3::X, 4., Default::default())
                .unwrap();
            let sweep = p
                .cast_shape(&BALL, pose(-2.), Vec3::X * 4., Default::default())
                .unwrap();
            (ray.map(|h| h.entity), sweep.map(|h| h.entity))
        };
        assert_eq!(hits(physics(&app)), (Some(entity), Some(entity)));
        let world = app.world_mut().unwrap();
        world.entity_mut(entity).insert(Collider3d::sphere(-1.));
        PhysicsWorld3d::sync_static_queries(world, &[entity]).unwrap();
        let p = world.resource::<PhysicsWorld3d>();
        assert_eq!(
            p.body_error(entity),
            Some(nara_physics3d::PhysicsError3d::InvalidCollider)
        );
        assert_eq!(hits(p), (None, None), "{backend:?}");
        world.despawn(entity);
        PhysicsWorld3d::sync_static_queries(world, &[entity]).unwrap();
        assert_eq!(world.resource::<PhysicsWorld3d>().body_error(entity), None);
    }
}
