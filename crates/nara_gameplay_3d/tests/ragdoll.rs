#![cfg(feature = "physics")]

use std::{f32::consts::FRAC_PI_2, sync::Arc, time::Duration};

use nara_app::{App, CoreStage, FixedTime};
use nara_asset::model::{SkeletonAsset, SkeletonJoint};
use nara_core::{Mat4, Quat, Vec3};
use nara_ecs::{
    Entity, World,
    bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings},
};
use nara_gameplay_3d::{
    BoneSocket, BoneSocketTarget, LookAtIk3d, PosePostProcessPlugin,
    ragdoll::{
        PhysicalBone3d, PhysicalBoneJoint3d, PhysicalBoneShape3d, Ragdoll3d, Ragdoll3dPlugin,
        RagdollBodies3d, RagdollMode,
    },
};
use nara_physics3d::{
    Collider3d, Joint3d, JointKind3d, LockedAxes3d, Physics3dPlugin, PhysicsPose3d, PhysicsWorld3d,
    RigidBody3d, Teleport3d, Velocity3d,
};
use nara_render_data::MeshSkin3d;
use nara_scene::{
    animation::{AnimationClock, Easing, Tween3d, TweenPlugin},
    spatial::{ChildOf, GlobalTransform3d, Spatial3dPlugin, Transform3d},
};

const STEP: Duration = Duration::from_millis(20);
const BALL: PhysicalBoneShape3d = PhysicalBoneShape3d::Sphere { radius: 0.2 };

fn app(gravity: Vec3) -> App {
    let mut app = App::new();
    app.add_plugins((Spatial3dPlugin, Physics3dPlugin, Ragdoll3dPlugin))
        .unwrap();
    app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(gravity)
        .unwrap();
    app
}

fn fixed(app: &mut App) {
    app.step_fixed(STEP).unwrap();
}

fn proxy(world: &World, bone: Entity) -> Entity {
    world.resource::<RagdollBodies3d>().body(bone).unwrap()
}

fn physics(world: &World) -> &PhysicsWorld3d {
    world.resource::<PhysicsWorld3d>()
}

fn local(world: &World, bone: Entity) -> Transform3d {
    *world.get::<Transform3d>(bone).unwrap()
}

fn global(world: &World, bone: Entity) -> GlobalTransform3d {
    *world.get::<GlobalTransform3d>(bone).unwrap()
}

fn assert_vec(actual: Vec3, expected: Vec3) {
    assert!(
        actual.abs_diff_eq(expected, 2e-4),
        "{actual:?} != {expected:?}"
    );
}

fn assert_rotation(actual: Quat, expected: Quat) {
    assert!(
        actual.is_normalized() && actual.dot(expected).abs() > 1.0 - 1e-6,
        "{actual:?} != {expected:?}"
    );
}

#[test]
fn kinematic_handoff_keeps_world_linear_and_angular_velocity() {
    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    let parent = Transform3d::from_xyz(2.0, 4.0, -1.0)
        .with_rotation(Quat::from_rotation_z(0.65))
        .with_scale(Vec3::new(1.5, 0.6, 2.1));
    let owner = world.spawn((Ragdoll3d::default(), parent)).id();
    let base = Transform3d::from_xyz(1.0, -0.25, 0.5).with_rotation(Quat::from_rotation_y(0.45));
    let offset = Vec3::new(0.12, 0.23, -0.08);
    let bone = world
        .spawn((
            PhysicalBone3d {
                collider_offset: PhysicsPose3d::new(offset, Quat::IDENTITY),
                ..PhysicalBone3d::new(owner, BALL)
            },
            base,
            ChildOf(owner),
        ))
        .id();
    fixed(&mut app);
    let body = proxy(app.world(), bone);
    assert!(app.world().get::<ChildOf>(body).is_none());
    assert!(app.world().get::<RigidBody3d>(bone).is_none());
    assert_eq!(
        app.world().get::<RigidBody3d>(body),
        Some(&RigidBody3d::Kinematic)
    );
    let first = physics(app.world()).body_pose(body).unwrap();
    assert_vec(first.translation, parent.transform_point(base.translation));
    assert_rotation(first.rotation, parent.rotation * base.rotation);

    let angle = 0.04;
    let next = base
        .with_translation(base.translation + Vec3::new(0.05, -0.02, 0.03))
        .with_rotation(Quat::from_rotation_x(angle) * base.rotation);
    *app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(bone)
        .unwrap() = next;
    fixed(&mut app);
    let translation = parent.transform_point(next.translation);
    let rotation = parent.rotation * next.rotation;
    let dt = STEP.as_secs_f32();
    let before_center = first.translation + first.rotation * offset;
    let center = translation + rotation * offset;
    let expected_linear = (center - before_center) / dt;
    let expected_angular = parent.rotation * Vec3::X * (angle / dt);
    let tracked = app.world().get::<Velocity3d>(body).unwrap();
    assert_vec(tracked.linear, expected_linear);
    assert_vec(tracked.angular, expected_angular);

    app.world_mut()
        .unwrap()
        .get_mut::<Ragdoll3d>(owner)
        .unwrap()
        .mode = RagdollMode::Physical;
    fixed(&mut app);
    let world = app.world();
    assert_eq!(proxy(world, bone), body);
    assert_eq!(world.get::<RigidBody3d>(body), Some(&RigidBody3d::Dynamic));
    let velocity = world.get::<Velocity3d>(body).unwrap();
    assert_vec(velocity.linear, expected_linear);
    assert_vec(velocity.angular, expected_angular);
    let physical = physics(world).body_pose(body).unwrap();
    let advanced_center = physical.translation + physical.rotation * offset;
    assert_vec(advanced_center, center + expected_linear * dt);
    assert_vec(global(world, bone).translation(), physical.translation);
}

#[test]
fn physical_fall_publishes_a_scaled_hierarchy_to_the_skin_palette() {
    let mut app = app(Vec3::NEG_Y * 9.81);
    let world = app.world_mut().unwrap();
    let parent = Transform3d::from_xyz(0.0, 6.0, 0.0)
        .with_rotation(Quat::from_rotation_z(0.7))
        .with_scale(Vec3::new(1.5, 0.8, 2.0));
    let owner = world
        .spawn((
            Ragdoll3d {
                mode: RagdollMode::Physical,
                ..Default::default()
            },
            parent,
        ))
        .id();
    let root_base =
        Transform3d::from_rotation(Quat::from_rotation_y(0.4)).with_scale(Vec3::new(1.1, 0.7, 1.3));
    let tip_base = Transform3d::from_xyz(0.8, 0.3, 0.0)
        .with_rotation(Quat::from_rotation_x(0.35))
        .with_scale(Vec3::new(0.8, 1.4, 1.0));
    let tip = world.spawn(tip_base).id();
    let root = world
        .spawn((
            root_base,
            ChildOf(owner),
            PhysicalBone3d::new(
                owner,
                PhysicalBoneShape3d::CapsuleY {
                    half_height: 0.15,
                    radius: 0.14,
                },
            ),
        ))
        .id();
    let relay = world.spawn(ChildOf(root)).id();
    world.entity_mut(tip).insert((
        ChildOf(relay),
        PhysicalBone3d {
            joint: Some(PhysicalBoneJoint3d {
                cone_limit: Some(0.4),
                ..PhysicalBoneJoint3d::new(root, JointKind3d::Spherical)
            }),
            ..PhysicalBone3d::new(
                owner,
                PhysicalBoneShape3d::Cuboid {
                    half_extents: Vec3::splat(0.15),
                },
            )
        },
    ));
    let rest = [root_base.affine(), root_base.affine() * tip_base.affine()];
    let skeleton = SkeletonAsset::new(
        [root_base, tip_base]
            .into_iter()
            .enumerate()
            .map(|(i, bind)| SkeletonJoint {
                name: format!("joint{i}"),
                parent: (i == 1).then_some(0),
                local_transform: bind.affine(),
                inverse_bind: rest[i].inverse(),
            })
            .collect(),
    )
    .unwrap();
    let mesh = MeshSkin3d::new(Arc::new(skeleton), [root, tip]).unwrap();
    world.entity_mut(owner).insert(mesh);

    for _ in 0..16 {
        fixed(&mut app);
    }
    let world = app.world();
    let root_body = proxy(world, root);
    let tip_body = proxy(world, tip);
    let root_pose = physics(world).body_pose(root_body).unwrap();
    let tip_pose = physics(world).body_pose(tip_body).unwrap();
    assert!(physics(world).contains_joint(tip_body));
    assert!(root_pose.translation.y < parent.translation.y - 0.4);
    assert_vec(global(world, root).translation(), root_pose.translation);
    assert_vec(global(world, tip).translation(), tip_pose.translation);
    assert_rotation(
        parent.rotation * local(world, root).orientation(),
        root_pose.rotation,
    );
    assert_rotation(
        root_pose.rotation * local(world, tip).orientation(),
        tip_pose.rotation,
    );
    assert_eq!(local(world, root).scale, root_base.scale);
    assert_eq!(local(world, tip).scale, tip_base.scale);

    let mut palette = Vec::new();
    world.get::<MeshSkin3d>(owner).unwrap().write_palette(
        world,
        global(world, owner).matrix().inverse(),
        &mut palette,
    );
    assert_eq!(palette.len(), 2);
    assert!(palette.iter().all(|matrix| matrix.is_finite()));
    assert!(
        palette
            .iter()
            .all(|matrix| !matrix.abs_diff_eq(Mat4::IDENTITY, 0.05))
    );
}

#[test]
fn native_joint_limits_enforce_the_spherical_cone_and_hinge() {
    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    let owner = world.spawn(Ragdoll3d::default()).id();
    let root = world.spawn(PhysicalBone3d::new(owner, BALL)).id();
    let cone = world
        .spawn((
            PhysicalBone3d {
                joint: Some(PhysicalBoneJoint3d {
                    cone_limit: Some(0.2),
                    frames: Some([PhysicsPose3d::IDENTITY; 2]),
                    ..PhysicalBoneJoint3d::new(root, JointKind3d::Spherical)
                }),
                ..PhysicalBone3d::new(owner, BALL)
            },
            Transform3d::from_rotation(Quat::from_rotation_z(0.7)),
        ))
        .id();
    let hinge = world
        .spawn((
            PhysicalBone3d {
                joint: Some(PhysicalBoneJoint3d {
                    local_axis: Vec3::Z,
                    frames: Some([PhysicsPose3d::IDENTITY; 2]),
                    ..PhysicalBoneJoint3d::new(
                        root,
                        JointKind3d::Revolute {
                            limits: Some([-0.15, 0.2]),
                        },
                    )
                }),
                ..PhysicalBone3d::new(owner, BALL)
            },
            Transform3d::from_rotation(Quat::from_rotation_z(0.65) * Quat::from_rotation_y(0.4)),
        ))
        .id();
    fixed(&mut app);
    let anchor = proxy(app.world(), root);
    let world = app.world_mut().unwrap();
    world.entity_mut(anchor).insert(LockedAxes3d {
        lock_translation_x: true,
        lock_translation_y: true,
        lock_translation_z: true,
        lock_rotation_x: true,
        lock_rotation_y: true,
        lock_rotation_z: true,
    });
    world.get_mut::<Ragdoll3d>(owner).unwrap().mode = RagdollMode::Physical;
    for _ in 0..160 {
        fixed(&mut app);
    }
    let world = app.world();
    let [cone_body, hinge_body] = [cone, hinge].map(|bone| proxy(world, bone));
    assert!(physics(world).contains_joint(cone_body));
    assert!(physics(world).contains_joint(hinge_body));
    let cone = physics(world).body_pose(cone_body).unwrap().rotation;
    assert!((cone * Vec3::X).angle_between(Vec3::X) <= 0.22);
    let hinge = physics(world).body_pose(hinge_body).unwrap().rotation;
    assert_vec(hinge * Vec3::Z, Vec3::Z);
    let axis = hinge * Vec3::X;
    assert!((-0.17..=0.22).contains(&axis.y.atan2(axis.x)));
}

#[test]
fn blended_pose_keeps_its_animation_base_across_fixed_and_virtual_frames() {
    for clock in [AnimationClock::Fixed, AnimationClock::Virtual] {
        let mut app = app(Vec3::ZERO);
        app.add_plugins((TweenPlugin, PosePostProcessPlugin))
            .unwrap();
        app.set_schedule_build_settings(
            CoreStage::PostUpdate,
            ScheduleBuildSettings {
                ambiguity_detection: LogLevel::Error,
                ..Default::default()
            },
        )
        .unwrap();
        let world = app.world_mut().unwrap();
        let weight = 0.25;
        let owner = world
            .spawn(Ragdoll3d {
                mode: RagdollMode::Blended { weight },
                ..Default::default()
            })
            .id();
        let bone = world.spawn(PhysicalBone3d::new(owner, BALL)).id();
        fixed(&mut app);
        let body = proxy(app.world(), bone);
        let animated =
            Transform3d::from_xyz(1.0, 0.0, 0.0).with_rotation(Quat::from_rotation_y(0.3));
        let physical =
            Transform3d::from_xyz(5.0, 0.0, 0.0).with_rotation(Quat::from_rotation_y(0.8));
        let world = app.world_mut().unwrap();
        world.entity_mut(body).insert((physical, Teleport3d));
        world.entity_mut(bone).insert((
            animated,
            Tween3d::new(Duration::from_secs(1), Easing::Linear)
                .with_clock(clock)
                .with_translation(animated.translation, animated.translation)
                .with_rotation(animated.rotation, animated.rotation),
            LookAtIk3d {
                weight: 0.5,
                ..LookAtIk3d::new(Vec3::X * 10.0)
            },
        ));
        let socket = world
            .spawn(BoneSocket {
                local_offset: Transform3d::from_translation(Vec3::NEG_Z),
                ..BoneSocket::new(BoneSocketTarget::Entity(bone.into()))
            })
            .id();
        let mixed_position = animated.translation.lerp(physical.translation, weight);
        let mixed_rotation = animated.rotation.slerp(physical.rotation, weight);
        let solved_rotation = mixed_rotation.slerp(Quat::from_rotation_y(-FRAC_PI_2), 0.5);
        app.update_with_delta(STEP).unwrap();
        app.world_mut()
            .unwrap()
            .get_mut::<Tween3d>(bone)
            .unwrap()
            .pause();
        for _ in 0..5 {
            let world = app.world();
            assert_vec(local(world, bone).translation, mixed_position);
            assert_rotation(local(world, bone).rotation, solved_rotation);
            assert_vec(
                global(world, socket).translation(),
                mixed_position + solved_rotation * Vec3::NEG_Z,
            );
            fixed(&mut app);
            assert_vec(local(app.world(), bone).translation, mixed_position);
            assert_rotation(local(app.world(), bone).rotation, mixed_rotation);
            app.update_with_delta(STEP).unwrap();
        }
        let world = app.world_mut().unwrap();
        world.get_mut::<Ragdoll3d>(owner).unwrap().mode = RagdollMode::Kinematic;
        world.get_mut::<LookAtIk3d>(bone).unwrap().enabled = false;
        app.update_with_delta(STEP).unwrap();
        let world = app.world();
        assert_eq!(
            world.get::<RigidBody3d>(body),
            Some(&RigidBody3d::Kinematic)
        );
        assert_vec(local(world, bone).translation, animated.translation);
        assert_rotation(local(world, bone).rotation, animated.rotation);
    }
}

#[test]
fn unjointed_bones_filter_each_other_and_still_contact_the_world() {
    let mut app = app(Vec3::NEG_Y * 9.81);
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((
            Transform3d::from_xyz(0.0, -0.5, 0.0),
            Collider3d::Cuboid {
                half_extents: Vec3::new(3.0, 0.5, 3.0),
            },
        ))
        .id();
    let owner = world
        .spawn(Ragdoll3d {
            mode: RagdollMode::Physical,
            ..Default::default()
        })
        .id();
    let bones = [0.0, 0.1].map(|x| {
        world
            .spawn((
                Transform3d::from_xyz(x, 0.18, 0.0),
                PhysicalBone3d::new(owner, BALL),
            ))
            .id()
    });
    for _ in 0..20 {
        fixed(&mut app);
    }
    let world = app.world();
    for bone in bones {
        let body = proxy(world, bone);
        let contacts = physics(world).contacts_with(body);
        assert_eq!(contacts.len(), 1, "{contacts:?}");
        assert!(contacts[0].a == floor || contacts[0].b == floor);
    }
}

fn assert_retired(world: &World, body: Entity) {
    assert!(world.get_entity(body).is_err());
    assert!(physics(world).body_pose(body).is_none());
    assert!(!physics(world).contains_joint(body));
}

#[test]
fn fixed_boundary_retires_disabled_removed_and_despawned_proxy_bodies_and_joints() {
    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    let owner = world.spawn(Ragdoll3d::default()).id();
    let root_spec = PhysicalBone3d::new(owner, BALL);
    let root = world.spawn(root_spec).id();
    let child_spec = PhysicalBone3d {
        joint: Some(PhysicalBoneJoint3d::new(root, JointKind3d::Spherical)),
        ..PhysicalBone3d::new(owner, BALL)
    };
    let child = world
        .spawn((
            child_spec,
            Transform3d::from_translation(Vec3::Y),
            ChildOf(root),
        ))
        .id();
    fixed(&mut app);
    let parent_body = proxy(app.world(), root);
    let child_body = proxy(app.world(), child);
    assert!(physics(app.world()).contains_joint(child_body));

    app.world_mut()
        .unwrap()
        .get_mut::<PhysicalBone3d>(root)
        .unwrap()
        .enabled = false;
    fixed(&mut app);
    assert_retired(app.world(), parent_body);
    assert_eq!(proxy(app.world(), child), child_body);
    assert!(!physics(app.world()).contains_joint(child_body));
    assert!(app.world().get::<Joint3d>(child_body).is_none());
    app.world_mut().unwrap().entity_mut(root).insert(root_spec);
    fixed(&mut app);
    let parent_body = proxy(app.world(), root);
    assert!(physics(app.world()).contains_joint(child_body));

    app.world_mut()
        .unwrap()
        .entity_mut(child)
        .remove::<PhysicalBone3d>();
    fixed(&mut app);
    assert_retired(app.world(), child_body);
    app.world_mut()
        .unwrap()
        .entity_mut(child)
        .insert(child_spec);
    fixed(&mut app);
    let child_body = proxy(app.world(), child);
    assert!(physics(app.world()).contains_joint(child_body));

    app.world_mut()
        .unwrap()
        .get_mut::<Ragdoll3d>(owner)
        .unwrap()
        .enabled = false;
    fixed(&mut app);
    assert_retired(app.world(), parent_body);
    assert_retired(app.world(), child_body);
    app.world_mut()
        .unwrap()
        .get_mut::<Ragdoll3d>(owner)
        .unwrap()
        .enabled = true;
    fixed(&mut app);
    let child_body = proxy(app.world(), child);
    assert!(physics(app.world()).contains_joint(child_body));

    app.world_mut().unwrap().despawn(child);
    fixed(&mut app);
    assert_retired(app.world(), child_body);
    let parent_body = proxy(app.world(), root);
    let child = app
        .world_mut()
        .unwrap()
        .spawn((
            child_spec,
            Transform3d::from_translation(Vec3::Y),
            ChildOf(root),
        ))
        .id();
    fixed(&mut app);
    let child_body = proxy(app.world(), child);
    assert!(physics(app.world()).contains_joint(child_body));

    app.world_mut().unwrap().despawn(owner);
    fixed(&mut app);
    assert!(app.world().get_entity(root).is_ok());
    assert!(app.world().get_entity(child).is_ok());
    assert_retired(app.world(), parent_body);
    assert_retired(app.world(), child_body);
    assert_eq!(physics(app.world()).colliders().count(), 0);
}
