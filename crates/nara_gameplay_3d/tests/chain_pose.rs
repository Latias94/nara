use std::{f32::consts::FRAC_PI_2, time::Duration};

use nara_app::{App, SpatialDiscontinuity};
use nara_core::{Quat, Vec2, Vec3};
use nara_ecs::Entity;
use nara_gameplay_3d::pose::{
    BoneSocket, BoneSocketTarget, FabrikIk3d, IkPole3d, LookAtIk3d, PosePostProcessPlugin,
    SpringBone3d, SpringCollider3d,
};
use nara_render_data::WorldWind3d;
use nara_scene::spatial::{ChildOf, GlobalTransform3d, Spatial3dPlugin, Transform3d};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((Spatial3dPlugin, PosePostProcessPlugin))
        .unwrap();
    app
}

fn chain(app: &mut App, root: Transform3d, count: usize) -> Vec<Entity> {
    let world = app.world_mut().unwrap();
    let mut joints = vec![world.spawn(root).id()];
    for i in 1..count {
        joints.push(
            world
                .spawn((
                    Transform3d::from_translation(Vec3::X),
                    ChildOf(joints[i - 1]),
                ))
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
        .get::<GlobalTransform3d>(entity)
        .unwrap()
        .translation()
}

fn orientation(app: &App, entity: Entity) -> Quat {
    app.world()
        .get::<Transform3d>(entity)
        .unwrap()
        .orientation()
}

#[test]
fn fabrik_converges_on_four_and_six_joint_chains_including_a_collinear_target() {
    for count in [4, 6] {
        for target in [Vec3::new(1.9, 1.3, -0.6), Vec3::X * 1.7] {
            let mut app = app();
            let joints = chain(&mut app, Transform3d::IDENTITY, count);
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
        let joints = chain(&mut app, Transform3d::IDENTITY, 4);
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
fn fabrik_pole_and_weight_use_the_unprocessed_pose_each_frame() {
    let mut app = app();
    let joints = chain(&mut app, Transform3d::IDENTITY, 4);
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
fn fabrik_steers_a_bend_at_an_already_reached_target_and_handles_a_collinear_pole() {
    let mut app = app();
    let joints = chain(&mut app, Transform3d::IDENTITY, 4);
    let world = app.world_mut().unwrap();
    world
        .get_mut::<Transform3d>(joints[1])
        .unwrap()
        .translation
        .y = 0.5;
    world
        .get_mut::<Transform3d>(joints[2])
        .unwrap()
        .translation
        .y = -0.5;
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
    let joints = chain(&mut app, Transform3d::IDENTITY, 4);
    let world = app.world_mut().unwrap();
    let producer = world
        .spawn((
            Transform3d::from_xyz(0.75, 1.0, 0.0),
            LookAtIk3d::new(Vec3::new(3.0, 1.0, 0.0)),
        ))
        .id();
    let socket = world
        .spawn(BoneSocket {
            target: BoneSocketTarget::Entity(producer.into()),
            local_offset: Transform3d::from_translation(Vec3::NEG_Z),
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

fn spring_trace(wind: bool) -> Vec<[u32; 3]> {
    let mut app = app();
    let joints = chain(&mut app, Transform3d::IDENTITY, 4);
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
        let joints = chain(&mut app, Transform3d::IDENTITY, 2);
        let world = app.world_mut().unwrap();
        let anchor = world.spawn(Transform3d::from_translation(Vec3::X)).id();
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
    let joints = chain(&mut app, Transform3d::IDENTITY, 3);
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
        .get_mut::<Transform3d>(joints[0])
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
