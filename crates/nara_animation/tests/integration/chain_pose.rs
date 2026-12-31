use std::{f32::consts::FRAC_PI_2, time::Duration};

use nara_animation::{
    BoneSocket, BoneSocketTarget, FabrikIk3d, IkPole3d, LookAtIk3d, PosePostProcessPlugin,
    SpringBone3d, SpringCollider3d,
};
use nara_app::{App, SpatialDiscontinuity};
use nara_core::{Affine3A, Quat, Vec2, Vec3};
use nara_ecs::Entity;
use nara_scene::WorldWind3d;
use nara_scene::{
    FloatingOrigin3d, WorldOriginOffset3d,
    spatial::{ChildOf, GlobalTransform, SpatialPlugin, Transform},
};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, PosePostProcessPlugin))
        .unwrap();
    app
}

fn chain(app: &mut App, root: Transform, count: usize) -> Vec<Entity> {
    let world = app.world_mut().unwrap();
    let mut joints = vec![world.spawn(root).id()];
    for i in 1..count {
        joints.push(
            world
                .spawn((Transform::from_translation(Vec3::X), ChildOf(joints[i - 1])))
                .id(),
        );
    }
    joints
}

fn tick(app: &mut App) {
    app.update_with_delta(Duration::from_secs_f64(1.0 / 60.0))
        .unwrap();
}

fn position(app: &App, entity: Entity) -> Vec3 {
    app.world()
        .get::<GlobalTransform>(entity)
        .unwrap()
        .translation()
}

fn orientation(app: &App, entity: Entity) -> Quat {
    app.world().get::<Transform>(entity).unwrap().orientation()
}

#[test]
fn fabrik_converges_on_four_and_six_joint_chains_including_a_collinear_target() {
    for count in [4, 6] {
        for target in [Vec3::new(1.9, 1.3, -0.6), Vec3::X * 1.7] {
            let mut app = app();
            let joints = chain(&mut app, Transform::IDENTITY, count);
            let tip = joints[count - 1];
            app.world_mut()
                .unwrap()
                .spawn(FabrikIk3d::new(joints.iter().copied(), target));
            tick(&mut app);
            let actual = position(&app, tip);
            assert!(
                actual.distance(target) < 1e-3,
                "{count} joints: {actual:?} != {target:?}"
            );
            for segment in joints.windows(2) {
                assert!(
                    (position(&app, segment[0]).distance(position(&app, segment[1])) - 1.0).abs()
                        < 1e-5
                );
            }
        }
    }
}

#[test]
fn fabrik_stretches_toward_an_unreachable_target_and_respects_per_link_cones() {
    for limited in [false, true] {
        let mut app = app();
        let joints = chain(&mut app, Transform::IDENTITY, 4);
        let mut ik = FabrikIk3d::new(joints.iter().copied(), Vec3::Y * 10.0);
        if limited {
            ik.swing_limits = vec![Some(0.0), Some(0.2), Some(0.3)];
        }
        app.world_mut().unwrap().spawn(ik);
        tick(&mut app);
        if limited {
            for (joint, angle) in joints.iter().zip([0.0, 0.2, 0.3]) {
                let actual = (orientation(&app, *joint) * Vec3::X).angle_between(Vec3::X);
                assert!(actual <= angle + 1e-5, "{actual} > {angle}");
            }
            assert!(position(&app, joints[3]).x > 2.5);
        } else {
            assert!(position(&app, joints[3]).abs_diff_eq(Vec3::Y * 3.0, 1e-5));
        }
    }
}

#[test]
fn fabrik_reaches_beyond_the_incoming_lengths_under_nonuniform_scale() {
    for scale in [Vec3::new(1.0, 4.0, 1.0), Vec3::new(1.0, 1.0, 4.0)] {
        let mut app = app();
        let joints = chain(&mut app, Transform::from_scale(scale), 3);
        let target = Vec3::X * 3.0;
        app.world_mut()
            .unwrap()
            .spawn(FabrikIk3d::new(joints.iter().copied(), target));
        tick(&mut app);
        let actual = position(&app, joints[2]);
        assert!(actual.distance(target) < 1e-3, "{scale:?}: {actual:?}");
    }
}

#[test]
fn fabrik_preserves_entity_offsets_at_large_world_coordinates() {
    let mut app = app();
    let joints = chain(&mut app, Transform::from_xyz(0.25, 0.0, 0.0), 3);
    let world = app.world_mut().unwrap();
    let origin = world.spawn(Transform::from_xyz(1e8, 0.0, 0.0)).id();
    world.entity_mut(joints[0]).insert(ChildOf(origin));
    let offset = Vec3::new(0.6, 1.0, 0.2);
    let mut ik = FabrikIk3d::new(joints.iter().copied(), Vec3::ZERO);
    ik.target_entity = Some(origin.into());
    ik.target_offset = offset;
    world.spawn(ik);
    tick(&mut app);

    let world = app.world();
    let relative_tip =
        joints
            .iter()
            .enumerate()
            .fold(Affine3A::IDENTITY, |parent, (index, &joint)| {
                let mut local = *world.get::<Transform>(joint).unwrap();
                if index == 0 {
                    local.translation = Vec3::ZERO;
                }
                parent * local.affine()
            });
    let actual = Vec3::from(relative_tip.translation);
    assert!(
        actual.distance(offset - Vec3::X * 0.25) < 1e-3,
        "{actual:?}"
    );
}

#[test]
fn fabrik_finishes_a_locked_chain_with_an_unbounded_authored_budget() {
    let mut app = app();
    let joints = chain(&mut app, Transform::IDENTITY, 4);
    let mut ik = FabrikIk3d::new(joints.iter().copied(), Vec3::Y);
    ik.swing_limits = vec![Some(0.0); 3];
    ik.max_iterations = u32::MAX;
    app.world_mut().unwrap().spawn(ik);
    tick(&mut app);
    assert_eq!(position(&app, joints[3]), Vec3::X * 3.0);
    assert!(
        joints
            .iter()
            .all(|&joint| orientation(&app, joint) == Quat::IDENTITY)
    );
}

#[test]
fn fabrik_pole_and_weight_use_the_unprocessed_pose_each_frame() {
    let mut app = app();
    let joints = chain(&mut app, Transform::IDENTITY, 4);
    let target = Vec3::X * 2.25;
    let mut solver = FabrikIk3d::new(joints.iter().copied(), target);
    solver.pole = Some(IkPole3d::WorldPosition(Vec3::Z * 4.0));
    let owner = app.world_mut().unwrap().spawn(solver).id();
    tick(&mut app);
    let full = orientation(&app, joints[0]);
    assert!(position(&app, joints[1]).z > 0.1);
    assert!(position(&app, joints[3]).distance(target) < 1e-3);
    app.world_mut()
        .unwrap()
        .get_mut::<FabrikIk3d>(owner)
        .unwrap()
        .weight = 0.5;
    for _ in 0..4 {
        tick(&mut app);
        assert!(
            orientation(&app, joints[0])
                .dot(Quat::IDENTITY.slerp(full, 0.5))
                .abs()
                > 1.0 - 1e-6
        );
    }
    app.world_mut()
        .unwrap()
        .get_mut::<FabrikIk3d>(owner)
        .unwrap()
        .weight = 0.0;
    tick(&mut app);
    assert_eq!(orientation(&app, joints[0]), Quat::IDENTITY);
}

#[test]
fn fabrik_world_pole_keeps_its_bend_with_an_entity_relative_target_across_rebase() {
    let mut app = app();
    let shift = Vec3::new(4096.0, 0.0, -2048.0);
    let joints = chain(&mut app, Transform::from_translation(shift), 4);
    let world = app.world_mut().unwrap();
    let target_entity = world
        .spawn(Transform::from_translation(shift + Vec3::X))
        .id();
    let mut solver = FabrikIk3d::new(joints.iter().copied(), Vec3::ZERO);
    solver.target_entity = Some(target_entity.into());
    solver.target_offset = Vec3::X * 1.25;
    solver.pole = Some(IkPole3d::WorldPosition(shift + Vec3::Z * 4.0));
    world.spawn(solver);
    tick(&mut app);
    let before = orientation(&app, joints[0]);
    assert!((before * Vec3::X).z > 0.1);

    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_translation(shift)));
    tick(&mut app);
    assert_eq!(
        app.world().resource::<WorldOriginOffset3d>().last_delta,
        shift
    );
    assert!(position(&app, joints[3]).distance(Vec3::X * 2.25) < 1e-3);
    assert!(orientation(&app, joints[0]).dot(before).abs() > 1.0 - 1e-6);
}

#[test]
fn fabrik_steers_a_bend_at_an_already_reached_target_and_handles_a_collinear_pole() {
    let mut app = app();
    let joints = chain(&mut app, Transform::IDENTITY, 4);
    let world = app.world_mut().unwrap();
    world.get_mut::<Transform>(joints[1]).unwrap().translation.y = 0.5;
    world.get_mut::<Transform>(joints[2]).unwrap().translation.y = -0.5;
    let mut ik = FabrikIk3d::new(joints.iter().copied(), Vec3::X * 3.0);
    ik.pole = Some(IkPole3d::WorldPosition(Vec3::Z * 4.0));
    let owner = world.spawn(ik).id();
    tick(&mut app);
    assert!(position(&app, joints[1]).z > 0.25);
    assert!(position(&app, joints[3]).distance(Vec3::X * 3.0) < 1e-3);

    let mut outputs = Vec::new();
    for offset in [-1e-6, 0.0, 1e-6] {
        app.world_mut()
            .unwrap()
            .get_mut::<FabrikIk3d>(owner)
            .unwrap()
            .pole = Some(IkPole3d::WorldPosition(Vec3::X * 5.0 + Vec3::Z * offset));
        tick(&mut app);
        let rotation = orientation(&app, joints[0]);
        assert!(rotation.is_finite() && rotation.is_normalized());
        assert!(position(&app, joints[3]).distance(Vec3::X * 3.0) < 1e-3);
        outputs.push(rotation);
    }
    assert!(outputs[0].dot(outputs[2]).abs() > 0.9999);
}

#[test]
fn fabrik_reads_the_socket_pose_produced_by_another_constraint() {
    let mut app = app();
    let joints = chain(&mut app, Transform::IDENTITY, 4);
    let world = app.world_mut().unwrap();
    let producer = world
        .spawn((
            Transform::from_xyz(0.75, 1.0, 0.0),
            LookAtIk3d::new(Vec3::new(3.0, 1.0, 0.0)),
        ))
        .id();
    let socket = world
        .spawn(BoneSocket {
            target: BoneSocketTarget::Entity(producer.into()),
            local_offset: Transform::from_translation(Vec3::NEG_Z),
            ..Default::default()
        })
        .id();
    let mut ik = FabrikIk3d::new(joints.iter().copied(), Vec3::ZERO);
    ik.target_entity = Some(socket.into());
    world.spawn(ik);
    tick(&mut app);
    let target = position(&app, socket);
    assert!(target.abs_diff_eq(Vec3::new(1.75, 1.0, 0.0), 1e-5));
    assert!(position(&app, joints[3]).distance(target) < 1e-3);
}

#[test]
fn chain_solvers_release_socket_owned_tips_and_relays_until_the_socket_is_removed() {
    for spring in [false, true] {
        for relay in [false, true] {
            let mut app = app();
            let joints = chain(&mut app, Transform::IDENTITY, 2);
            let world = app.world_mut().unwrap();
            let socket = if relay {
                let relay = world.spawn((Transform::IDENTITY, ChildOf(joints[0]))).id();
                world.entity_mut(joints[1]).insert(ChildOf(relay));
                relay
            } else {
                joints[1]
            };
            let source = world
                .spawn(Transform::from_translation(if relay {
                    Vec3::ZERO
                } else {
                    Vec3::X
                }))
                .id();
            world
                .entity_mut(socket)
                .insert(BoneSocket::new(BoneSocketTarget::Entity(source.into())));
            if spring {
                world.spawn(SpringBone3d::new(joints.iter().copied()));
            } else {
                world.spawn(FabrikIk3d::new(joints.iter().copied(), Vec3::Y));
            }
            for _ in 0..3 {
                tick(&mut app);
                assert_eq!(
                    orientation(&app, joints[0]),
                    Quat::IDENTITY,
                    "spring={spring} relay={relay}"
                );
                assert!(position(&app, joints[1]).abs_diff_eq(Vec3::X, 1e-5));
            }
            app.world_mut()
                .unwrap()
                .entity_mut(socket)
                .remove::<BoneSocket>();
            tick(&mut app);
            assert_ne!(orientation(&app, joints[0]), Quat::IDENTITY);
        }
    }
}

fn spring_trace(wind: bool) -> Vec<[u32; 3]> {
    let mut app = app();
    let joints = chain(&mut app, Transform::IDENTITY, 4);
    let world = app.world_mut().unwrap();
    world.spawn(SpringBone3d {
        wind_sensitivity: 2.0,
        max_angle: FRAC_PI_2,
        ..SpringBone3d::new(joints.iter().copied())
    });
    if wind {
        world.spawn(WorldWind3d {
            direction: Vec2::Y,
            speed: 6.0,
            gust_strength: 0.0,
            turbulence: 0.0,
            ..Default::default()
        });
    }
    (0..90)
        .map(|_| {
            tick(&mut app);
            let tip = position(&app, joints[3]);
            assert!(tip.is_finite());
            tip.to_array().map(f32::to_bits)
        })
        .collect()
}

#[test]
fn springs_droop_in_gravity_deflect_with_world_wind_and_replay_bit_exactly() {
    let breeze = spring_trace(true);
    assert_eq!(breeze, spring_trace(true));
    let still = spring_trace(false);
    let normal_tip = Vec3::from_array(still[89].map(f32::from_bits));
    let windy_tip = Vec3::from_array(breeze[89].map(f32::from_bits));
    assert!(normal_tip.y < -0.25, "{normal_tip:?}");
    assert!(normal_tip.z.abs() < 1e-6);
    assert!(windy_tip.z > 0.25, "{windy_tip:?}");
}

#[test]
fn nearby_springs_keep_distinct_periodic_wind_phases_at_large_absolute_coordinates() {
    let sample = |offset| {
        let mut app = app();
        app.world_mut()
            .unwrap()
            .resource_mut::<WorldOriginOffset3d>()
            .accumulated_offset = offset;
        let tips = [1.0, 5.0].map(|x| {
            let joints = chain(&mut app, Transform::from_xyz(x, 0.0, 0.5), 2);
            app.world_mut().unwrap().spawn(SpringBone3d {
                gravity: Vec3::ZERO,
                wind_sensitivity: 2.0,
                ..SpringBone3d::new(joints.iter().copied())
            });
            joints[1]
        });
        app.world_mut().unwrap().spawn(WorldWind3d {
            direction: Vec2::Y,
            speed: 6.0,
            gust_strength: 1.0,
            gust_frequency: 0.0,
            noise_scale: 32.0,
            turbulence: 0.3,
        });
        for _ in 0..20 {
            tick(&mut app);
        }
        tips.map(|tip| position(&app, tip).z)
    };
    let near = sample([0.0; 3]);
    let far = sample([1_000_000_000.0, 0.0, -1_000_000_000.0]);
    assert!((near[0] - near[1]).abs() > 0.01, "{near:?}");
    assert!((far[0] - far[1]).abs() > 0.01, "{far:?}");
    assert!(
        far.iter()
            .zip(near)
            .all(|(&far, near)| (far - near).abs() < 1e-5),
        "{far:?} vs {near:?}"
    );
}

#[test]
fn springs_droop_at_y_50_000() {
    let droop = |height| {
        let mut app = app();
        let joints = chain(&mut app, Transform::from_xyz(0.0, height, 0.0), 2);
        app.world_mut()
            .unwrap()
            .spawn(SpringBone3d::new(joints.iter().copied()));
        tick(&mut app);
        let first = (orientation(&app, joints[0]) * Vec3::X).y;
        assert!(first < -0.0005, "height {height}: first-step droop {first}");
        for _ in 0..60 {
            tick(&mut app);
        }
        position(&app, joints[1]).y - height
    };
    let near = droop(0.0);
    let far = droop(50_000.0);
    assert!(far < -0.15 && (far - near).abs() < 0.004, "{near} vs {far}");
}

#[test]
fn springs_sample_moving_socket_ancestors_of_roots_and_colliders_before_solving() {
    for socket_moves_root in [false, true] {
        let mut app = app();
        let joints = chain(&mut app, Transform::IDENTITY, 2);
        let world = app.world_mut().unwrap();
        let source = world.spawn(Transform::from_translation(Vec3::Y * 4.0)).id();
        let upstream = world
            .spawn(BoneSocket::new(BoneSocketTarget::Entity(source.into())))
            .id();
        let socket = world
            .spawn(BoneSocket::new(BoneSocketTarget::Entity(upstream.into())))
            .id();
        let relay = world.spawn(ChildOf(socket)).id();
        let collider = world
            .spawn((
                SpringCollider3d::Sphere {
                    offset: Vec3::ZERO,
                    radius: 0.3,
                },
                Transform::from_translation(Vec3::X),
            ))
            .id();
        let attached = if socket_moves_root {
            joints[0]
        } else {
            collider
        };
        world.entity_mut(attached).insert(ChildOf(relay));
        world.spawn(SpringBone3d {
            gravity: Vec3::ZERO,
            colliders: vec![collider.into()],
            ..SpringBone3d::new(joints.iter().copied())
        });
        tick(&mut app);
        assert_eq!(
            orientation(&app, joints[0]),
            Quat::IDENTITY,
            "socket_moves_root={socket_moves_root}"
        );

        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(source)
            .unwrap()
            .translation = Vec3::ZERO;
        tick(&mut app);
        let tip = position(&app, joints[1]);
        assert!(
            tip.distance(Vec3::X) >= 0.31999,
            "socket_moves_root={socket_moves_root}: {tip:?}"
        );
    }
}

#[test]
fn spring_colliders_preserve_sub_ulp_hierarchy_offsets() {
    for origin in [0.0, 16_777_216.0] {
        let mut app = app();
        let joints = chain(&mut app, Transform::IDENTITY, 2);
        let world = app.world_mut().unwrap();
        let parent = world.spawn(Transform::from_xyz(origin, 0.0, 0.0)).id();
        world.entity_mut(joints[0]).insert(ChildOf(parent));
        let collider = world
            .spawn((
                ChildOf(parent),
                Transform::from_xyz(0.75, 0.0, 0.0),
                SpringCollider3d::Sphere {
                    offset: Vec3::X * 0.25,
                    radius: 0.3,
                },
            ))
            .id();
        world.spawn(SpringBone3d {
            gravity: Vec3::ZERO,
            radius: 0.02,
            colliders: vec![collider.into()],
            ..SpringBone3d::new(joints.iter().copied())
        });

        tick(&mut app);
        let relative_tip = orientation(&app, joints[0]) * Vec3::X;
        assert!(
            relative_tip.distance(Vec3::X) >= 0.31999,
            "{relative_tip:?}"
        );
    }
}

#[test]
fn springs_test_world_clearance_under_a_nonuniform_bone_parent() {
    let mut app = app();
    let joints = chain(&mut app, Transform::IDENTITY, 2);
    let world = app.world_mut().unwrap();
    let parent = world
        .spawn(Transform::from_scale(Vec3::new(10.0, 1.0, 1.0)))
        .id();
    world.entity_mut(joints[0]).insert(ChildOf(parent));
    let sphere = world
        .spawn((
            SpringCollider3d::Sphere {
                offset: Vec3::ZERO,
                radius: 0.5,
            },
            Transform::from_xyz(8.0, 0.0, 0.0),
        ))
        .id();
    world.spawn(SpringBone3d {
        gravity: Vec3::ZERO,
        ..SpringBone3d::new(joints.iter().copied())
    });
    tick(&mut app);
    assert_eq!(position(&app, joints[1]), Vec3::X * 10.0);
    assert_eq!(orientation(&app, joints[0]), Quat::IDENTITY);

    let center = Vec3::X * 10.0;
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(sphere)
        .unwrap()
        .translation = center;
    tick(&mut app);
    let tip = position(&app, joints[1]);
    assert!(tip.distance(center) >= 0.51999, "{tip:?}");
    assert!((Vec3::new(tip.x / 10.0, tip.y, tip.z).length() - 1.0).abs() < 1e-5);
}

#[test]
fn springs_find_a_feasible_tangent_when_a_contact_push_hits_the_cone_limit() {
    let mut app = app();
    let joints = chain(&mut app, Transform::IDENTITY, 2);
    let world = app.world_mut().unwrap();
    let center = Quat::from_rotation_z(25.0_f32.to_radians()) * Vec3::X;
    let limit = 30.0_f32.to_radians();
    world.spawn((
        Transform::from_translation(center),
        SpringCollider3d::Sphere {
            offset: Vec3::ZERO,
            radius: 0.2,
        },
    ));
    world.spawn(SpringBone3d {
        gravity: Vec3::Y * 20_000.0,
        stiffness: 0.0,
        radius: 0.0,
        max_angle: limit,
        ..SpringBone3d::new(joints.iter().copied())
    });
    app.update_with_delta(Duration::from_secs_f64(1.0 / 120.0))
        .unwrap();
    let tip = position(&app, joints[1]);
    assert!(tip.distance(center) >= 0.19999, "{tip:?}");
    assert!(tip.x >= limit.cos() - 1e-5, "{tip:?}");
    assert!(
        (tip.length() - 1.0).abs() < 1e-5 && tip.z.abs() > 0.1,
        "{tip:?}"
    );
}

#[test]
fn springs_refine_clearance_when_the_feasible_cone_arc_is_narrow() {
    let mut app = app();
    let joints = chain(&mut app, Transform::IDENTITY, 2);
    let world = app.world_mut().unwrap();
    let limit = 30.0_f32.to_radians();
    let center = Quat::from_rotation_x(22.5_f32.to_radians())
        * (Quat::from_rotation_z(25.0_f32.to_radians()) * Vec3::X);
    let radius = 0.923;
    world.spawn((
        Transform::from_translation(center),
        SpringCollider3d::Sphere {
            offset: Vec3::ZERO,
            radius,
        },
    ));
    world.spawn(SpringBone3d {
        gravity: Vec3::Y * 20_000.0,
        stiffness: 0.0,
        radius: 0.0,
        max_angle: limit,
        ..SpringBone3d::new(joints.iter().copied())
    });
    app.update_with_delta(Duration::from_secs_f64(1.0 / 120.0))
        .unwrap();
    let tip = position(&app, joints[1]);
    assert!(tip.distance(center) >= radius - 1e-5, "{tip:?}");
    assert!(tip.x >= limit.cos() - 1e-5, "{tip:?}");
}

#[test]
fn springs_drop_history_when_removed_and_reinserted_between_solves() {
    let mut app = app();
    let joints = chain(&mut app, Transform::IDENTITY, 2);
    let spring = SpringBone3d::new(joints.iter().copied());
    let owner = app.world_mut().unwrap().spawn(spring.clone()).id();
    tick(&mut app);
    let initial = orientation(&app, joints[0]);
    for _ in 0..24 {
        tick(&mut app);
    }
    assert!(position(&app, joints[1]).y < -0.1);

    let mut owner = app.world_mut().unwrap().entity_mut(owner);
    owner.remove::<SpringBone3d>().insert(spring);
    tick(&mut app);
    assert_eq!(orientation(&app, joints[0]), initial);
}

#[test]
fn springs_push_out_of_shapes_at_exact_overlap_and_publish_sockets_afterwards() {
    for shape in [
        SpringCollider3d::Sphere {
            offset: Vec3::ZERO,
            radius: 0.33,
        },
        SpringCollider3d::Capsule {
            start: Vec3::Y * -0.5,
            end: Vec3::Y * 0.5,
            radius: 0.33,
        },
    ] {
        let mut app = app();
        let joints = chain(&mut app, Transform::IDENTITY, 2);
        let world = app.world_mut().unwrap();
        let anchor = world.spawn(Transform::from_translation(Vec3::X)).id();
        world.spawn((shape, ChildOf(anchor)));
        world.spawn(SpringBone3d {
            gravity: Vec3::ZERO,
            radius: 0.07,
            ..SpringBone3d::new(joints.iter().copied())
        });
        let socket = world
            .spawn(BoneSocket::new(BoneSocketTarget::Entity(joints[1].into())))
            .id();
        world.spawn(LookAtIk3d {
            target_entity: Some(socket.into()),
            ..Default::default()
        });
        for _ in 0..12 {
            tick(&mut app);
            let tip = position(&app, joints[1]);
            let center = Vec3::X
                + match shape {
                    SpringCollider3d::Sphere { .. } => Vec3::ZERO,
                    SpringCollider3d::Capsule { .. } => Vec3::Y * tip.y.clamp(-0.5, 0.5),
                    SpringCollider3d::InsideSphere { .. }
                    | SpringCollider3d::InsideCapsule { .. }
                    | SpringCollider3d::Plane { .. } => unreachable!(),
                };
            assert!(tip.distance(center) >= 0.39999, "{shape:?}: {tip:?}");
            assert!((tip.length() - 1.0).abs() < 1e-5);
            assert!(position(&app, socket).abs_diff_eq(tip, 1e-5));
        }
    }
}

#[test]
fn springs_clear_momentum_after_world_teleport_and_discontinuity_marker() {
    let mut app = app();
    let joints = chain(&mut app, Transform::IDENTITY, 3);
    app.world_mut()
        .unwrap()
        .spawn(SpringBone3d::new(joints.iter().copied()));
    for _ in 0..60 {
        tick(&mut app);
    }
    assert!(position(&app, joints[2]).y < -0.2);
    let teleport = Vec3::new(20.0, 10.0, 30.0);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(joints[0])
        .unwrap()
        .translation = teleport;
    tick(&mut app);
    assert!(position(&app, joints[2]).abs_diff_eq(teleport + Vec3::X * 2.0, 1e-5));

    for _ in 0..40 {
        tick(&mut app);
    }
    assert!(position(&app, joints[2]).y < teleport.y - 0.2);
    let mut discontinuity = SpatialDiscontinuity::default();
    discontinuity.bump();
    app.world_mut()
        .unwrap()
        .entity_mut(joints[0])
        .insert(discontinuity);
    tick(&mut app);
    assert!(position(&app, joints[2]).abs_diff_eq(teleport + Vec3::X * 2.0, 1e-5));
}

#[test]
fn initial_penetration_preserves_animated_cones_across_segments() {
    let mut app = app();
    let joints = chain(&mut app, Transform::IDENTITY, 4);
    let world = app.world_mut().unwrap();
    let center = Vec3::new(1., -0.07, 0.);
    world.spawn((
        Transform::from_translation(center),
        SpringCollider3d::Sphere {
            offset: Vec3::ZERO,
            radius: 0.22,
        },
    ));
    let limit = 0.2_f32;
    world.spawn(SpringBone3d {
        gravity: Vec3::Y * 1000.,
        stiffness: 0.,
        radius: 0.,
        max_angle: limit,
        ..SpringBone3d::new(joints.iter().copied())
    });
    app.update_with_delta(Duration::from_secs_f64(1. / 120.))
        .unwrap();
    assert!(position(&app, joints[1]).distance(center) >= 0.21999);
    for &id in &joints[..3] {
        let local = app.world().get::<Transform>(id).unwrap().orientation();
        assert!((local * Vec3::X).x >= limit.cos() - 1e-5);
    }
}

#[test]
fn scaled_spring_auto_colliders_match_explicit_at_deflected_tip() {
    fn run(explicit: bool, contact: bool) -> Vec<Vec3> {
        let mut app = app();
        let joints = chain(&mut app, Transform::IDENTITY, 2);
        let world = app.world_mut().unwrap();
        let parent = world
            .spawn(Transform::from_scale(Vec3::new(1., 4., 1.)))
            .id();
        world.entity_mut(joints[0]).insert(ChildOf(parent));
        let sphere = world
            .spawn((
                SpringCollider3d::Sphere {
                    offset: Vec3::ZERO,
                    radius: 0.55,
                },
                Transform::from_xyz(0.25, if contact { -3.8 } else { -10. }, 0.),
            ))
            .id();
        let mut spring = SpringBone3d {
            gravity: Vec3::NEG_Y * 100.,
            stiffness: 0.,
            ..SpringBone3d::new(joints.iter().copied())
        };
        if explicit {
            spring.colliders = vec![sphere.into()];
        }
        world.spawn(spring);
        (0..60)
            .map(|_| {
                tick(&mut app);
                position(&app, joints[1])
            })
            .collect()
    }
    let explicit = run(true, true);
    assert!(
        explicit
            .iter()
            .zip(run(true, false))
            .any(|(a, b)| a.distance(b) > 0.01),
        "no contact: {:?}",
        explicit.last()
    );
    for (auto, manual) in run(false, true).iter().zip(explicit) {
        assert!(auto.distance(manual) < 1e-5, "{auto:?} vs {manual:?}");
    }
}

#[test]
fn dynamic_spring_settings_preserve_particle_momentum() {
    let run = |edit| {
        let mut app = app();
        let joints = chain(&mut app, Transform::IDENTITY, 3);
        let owner = app
            .world_mut()
            .unwrap()
            .spawn(SpringBone3d::new(joints.iter().copied()))
            .id();
        for _ in 0..10 {
            tick(&mut app);
        }
        if edit {
            let mut spring = app
                .world_mut()
                .unwrap()
                .get_mut::<SpringBone3d>(owner)
                .unwrap();
            spring.wind_sensitivity += 1.;
            spring.teleport_distance += 2.;
            spring.colliders.push(owner.into());
        }
        std::array::from_fn::<_, 3, _>(|_| {
            tick(&mut app);
            position(&app, joints[2])
        })
    };
    let control = run(false);
    assert_ne!(control[0], control[2]);
    assert_eq!(run(true), control);
}

#[test]
fn hit_reaction_reads_and_republishes_early_sockets() {
    use nara_animation::HitReaction3d;
    let mut app = app();
    let world = app.world_mut().unwrap();
    let bone = world.spawn(Transform::IDENTITY).id();
    let socket = world
        .spawn(BoneSocket {
            local_offset: Transform::from_translation(Vec3::X),
            ..BoneSocket::new(BoneSocketTarget::Entity(bone.into()))
        })
        .id();
    let child = world.spawn((Transform::IDENTITY, ChildOf(socket))).id();
    let mut hit = HitReaction3d::new([bone]);
    hit.apply_impulse(bone, Vec3::Z * 8.);
    world.spawn(hit);
    world.spawn(HitReaction3d::new([child]));
    tick(&mut app);
    let tip = orientation(&app, bone) * Vec3::X;
    assert!(tip.y.abs() > 0.001);
    assert!(position(&app, socket).distance(tip) < 1e-5);
    assert!(position(&app, child).distance(tip) < 1e-5);
}
