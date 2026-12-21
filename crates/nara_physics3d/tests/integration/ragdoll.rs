use std::{f32::consts::FRAC_PI_2, sync::Arc, time::Duration};

use nara_animation::{
    BoneSocket, BoneSocketTarget, Easing, LookAtIk3d, MeshSkin3d, PosePostProcessPlugin,
    PosePostProcessSet, SimClock, SpringCollider3d, Tween3d, TweenPlugin,
};
use nara_app::{App, CoreStage, FixedTime, SpatialDiscontinuity};
use nara_asset::model::{SkeletonAsset, SkeletonJoint};
use nara_core::{Mat4, Quat, Vec3};
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Query, World,
    bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings},
};
use nara_physics3d::ragdoll::{
    PhysicalBone3d, PhysicalBoneJoint3d, PhysicalBoneShape3d, Ragdoll3d, Ragdoll3dPlugin,
    RagdollBodies3d, RagdollMode,
};
use nara_physics3d::{
    CharacterConfig3d, CharacterController3d, CharacterMotor3d, CharacterState3d, Collider3d,
    Joint3d, JointKind3d, LockedAxes3d, Physics3dPlugin, PhysicsPose3d, PhysicsWorld3d,
    RigidBody3d, Teleport3d, Velocity3d,
};
use nara_scene::{
    FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d,
    spatial::{
        ChildOf, DAffine3, GlobalTransform, OriginExempt, SpatialAffineOverride, SpatialPlugin,
        Transform,
    },
};

const STEP: Duration = Duration::from_millis(20);
const BALL: PhysicalBoneShape3d = PhysicalBoneShape3d::Sphere { radius: 0.2 };

fn app(gravity: Vec3) -> App {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics3dPlugin, Ragdoll3dPlugin))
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

fn local(world: &World, bone: Entity) -> Transform {
    *world.get::<Transform>(bone).unwrap()
}

fn global(world: &World, bone: Entity) -> GlobalTransform {
    *world.get::<GlobalTransform>(bone).unwrap()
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
    let parent = Transform::from_xyz(2.0, 4.0, -1.0)
        .with_rotation(Quat::from_rotation_z(0.65))
        .with_scale(Vec3::new(1.5, 0.6, 2.1));
    let owner = world.spawn((Ragdoll3d::default(), parent)).id();
    let base = Transform::from_xyz(1.0, -0.25, 0.5).with_rotation(Quat::from_rotation_y(0.45));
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
        Some(&RigidBody3d::KinematicPosition)
    );
    let first = physics(app.world()).body_pose(body).unwrap();
    assert_vec(first.translation, parent.transform_point(base.translation));
    assert_rotation(first.rotation, parent.rotation * base.rotation);

    let angle = 0.04;
    let next = base
        .with_translation(base.translation + Vec3::new(0.05, -0.02, 0.03))
        .with_rotation(Quat::from_rotation_x(angle) * base.rotation);
    *app.world_mut().unwrap().get_mut::<Transform>(bone).unwrap() = next;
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
fn handoff_across_rebase_distinguishes_a_stationary_child_from_subpixel_motion() {
    let dt = STEP.as_secs_f32();
    for movement in [0.0, 0.0007] {
        let mut app = app(Vec3::ZERO);
        let world = app.world_mut().unwrap();
        world.resource_mut::<FloatingOriginSettings3d>().enabled = false;
        let parent = world
            .spawn((
                Ragdoll3d::default(),
                FloatingOrigin3d,
                Transform::from_xyz(50_000.0, 0.0, 0.0),
            ))
            .id();
        let bone = world
            .spawn((
                PhysicalBone3d::new(parent, BALL),
                Transform::from_xyz(-0.125, 0.0, 0.0),
                ChildOf(parent),
            ))
            .id();
        fixed(&mut app);
        let local_x = 0.0018;
        let world = app.world_mut().unwrap();
        let mut transform = world.get_mut::<Transform>(bone).unwrap();
        transform.translation.x = local_x;
        transform.rotation = Quat::from_rotation_y(0.0625);
        fixed(&mut app);
        let body = proxy(app.world(), bone);
        assert_eq!(global(app.world(), bone).translation().x, 50_000.0);

        app.world_mut()
            .unwrap()
            .resource_mut::<FloatingOriginSettings3d>()
            .enabled = true;
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world().resource::<WorldOriginOffset3d>().last_delta,
            Vec3::X * 50_000.0,
        );
        assert_eq!(global(app.world(), bone).translation().x, local_x);
        let world = app.world_mut().unwrap();
        world.get_mut::<Transform>(bone).unwrap().translation.x += movement;
        world.get_mut::<Ragdoll3d>(parent).unwrap().mode = RagdollMode::Physical;
        fixed(&mut app);

        let expected = if movement == 0.0 {
            Velocity3d {
                linear: Vec3::X * ((local_x + 0.125) / dt),
                angular: Vec3::Y * (0.0625 / dt),
            }
        } else {
            Velocity3d {
                linear: Vec3::X * (movement / dt),
                angular: Vec3::ZERO,
            }
        };
        let velocity = app.world().get::<Velocity3d>(body).unwrap();
        assert_vec(velocity.linear, expected.linear);
        assert_vec(velocity.angular, expected.angular);
        assert_vec(
            physics(app.world()).body_pose(body).unwrap().translation,
            Vec3::X * local_x + expected.linear * dt,
        );
    }
}

#[test]
fn ragdoll_proxies_inherit_and_follow_bone_origin_domains() {
    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    let owner = world
        .spawn((
            Ragdoll3d {
                mode: RagdollMode::Physical,
                ..Default::default()
            },
            OriginExempt,
            Transform::from_translation(Vec3::X * 3.0),
        ))
        .id();
    let bone = world
        .spawn((
            PhysicalBone3d::new(owner, BALL),
            ChildOf(owner),
            Transform::from_translation(Vec3::Y),
        ))
        .id();
    fixed(&mut app);
    let body = proxy(app.world(), bone);
    assert!(app.world().get::<OriginExempt>(body).is_some());
    let base = Vec3::new(3.0, 1.0, 0.0);
    let delta = Vec3::X * 8192.0;
    let anchor = app
        .world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_translation(delta)))
        .id();

    for (generation, exempt, fixed_step, expected) in [
        (1, true, false, base),
        (2, false, false, base - delta),
        (3, true, true, base - delta),
    ] {
        let world = app.world_mut().unwrap();
        if exempt {
            world.entity_mut(owner).insert(OriginExempt);
        } else {
            world.entity_mut(owner).remove::<OriginExempt>();
        }
        world
            .entity_mut(anchor)
            .insert(Transform::from_translation(delta));
        if fixed_step {
            fixed(&mut app);
        } else {
            app.update_with_delta(Duration::ZERO).unwrap();
        }
        let world = app.world();
        assert_eq!(
            world.resource::<WorldOriginOffset3d>().generation,
            generation
        );
        assert_eq!(proxy(world, bone), body);
        assert_eq!(world.get::<OriginExempt>(body).is_some(), exempt);
        assert_vec(
            physics(world).body_pose(body).unwrap().translation,
            expected,
        );
        assert_vec(global(world, bone).translation(), expected);
    }
}

#[test]
fn ragdoll_samples_and_applies_bones_in_a_sheared_attachment_frame() {
    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    let owner = world
        .spawn((
            Ragdoll3d::default(),
            SpatialAffineOverride(DAffine3::from_cols(
                Vec3::X.as_dvec3(),
                (Vec3::X + Vec3::Y).as_dvec3(),
                Vec3::Z.as_dvec3(),
                Vec3::ZERO.as_dvec3(),
            )),
        ))
        .id();
    let bone = world
        .spawn((
            PhysicalBone3d::new(owner, BALL),
            ChildOf(owner),
            Transform::from_translation(Vec3::Y),
        ))
        .id();
    fixed(&mut app);
    let body = proxy(app.world(), bone);
    let expected = Vec3::X + Vec3::Y;
    assert_vec(global(app.world(), bone).translation(), expected);
    assert_vec(
        physics(app.world()).body_pose(body).unwrap().translation,
        expected,
    );

    app.world_mut()
        .unwrap()
        .get_mut::<Ragdoll3d>(owner)
        .unwrap()
        .mode = RagdollMode::Physical;
    fixed(&mut app);
    let target = Vec3::new(7.0, 3.0, 1.0);
    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .insert((Transform::from_translation(target), Teleport3d));
    fixed(&mut app);
    assert_vec(
        physics(app.world()).body_pose(body).unwrap().translation,
        target,
    );
    assert_vec(global(app.world(), bone).translation(), target);
    assert_vec(
        local(app.world(), bone).translation,
        Vec3::new(4.0, 3.0, 1.0),
    );
}

#[test]
fn handoff_integrates_the_current_animation_delta_once() {
    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    let owner = world.spawn(Ragdoll3d::default()).id();
    let bone = world.spawn(PhysicalBone3d::new(owner, BALL)).id();
    fixed(&mut app);

    let dt = STEP.as_secs_f32();
    let angle = 0.25;
    let world = app.world_mut().unwrap();
    world
        .entity_mut(bone)
        .insert(Transform::from_translation(Vec3::X).with_rotation(Quat::from_rotation_y(angle)));
    world.get_mut::<Ragdoll3d>(owner).unwrap().mode = RagdollMode::Physical;
    fixed(&mut app);

    let world = app.world();
    let body = proxy(world, bone);
    let pose = physics(world).body_pose(body).unwrap();
    assert_vec(pose.translation, Vec3::X);
    assert_rotation(pose.rotation, Quat::from_rotation_y(angle));
    let velocity = world.get::<Velocity3d>(body).unwrap();
    assert_vec(velocity.linear, Vec3::X / dt);
    assert_vec(velocity.angular, Vec3::Y * (angle / dt));
}

fn moving_character(world: &mut World) -> Entity {
    world
        .spawn((
            CharacterMotor3d {
                velocity: Vec3::X / STEP.as_secs_f32(),
                ..Default::default()
            },
            CharacterController3d::new(
                &Collider3d::Sphere { radius: 0.2 },
                CharacterConfig3d::default(),
            )
            .unwrap(),
        ))
        .id()
}

#[test]
fn proxy_sampling_uses_the_character_motor_target_from_the_same_tick() {
    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    let character = moving_character(world);
    let rig = world.spawn((Ragdoll3d::default(), ChildOf(character))).id();
    let bone = world
        .spawn((
            PhysicalBone3d::new(rig, BALL),
            Transform::from_translation(Vec3::Y),
            ChildOf(rig),
        ))
        .id();

    for tick in 1..=3 {
        fixed(&mut app);
        let world = app.world();
        let body = proxy(world, bone);
        let expected = Vec3::new(tick as f32, 1.0, 0.0);
        assert_vec(
            physics(world).body_pose(body).unwrap().translation,
            expected,
        );
        assert_vec(global(world, bone).translation(), expected);
    }
}

#[test]
fn character_motor_ignores_its_rig_but_collides_with_another_characters_proxy() {
    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    let character = moving_character(world);
    world
        .get_mut::<CharacterMotor3d>(character)
        .unwrap()
        .velocity = Vec3::ZERO;
    let own_rig = world.spawn((Ragdoll3d::default(), ChildOf(character))).id();
    world.spawn((
        PhysicalBone3d::new(own_rig, BALL),
        Transform::from_xyz(0.65, 0.0, 0.0),
        ChildOf(own_rig),
    ));
    let other = moving_character(world);
    world.get_mut::<CharacterMotor3d>(other).unwrap().velocity = Vec3::ZERO;
    world.entity_mut(other).insert(Ragdoll3d::default());
    let other_bone = world
        .spawn((
            PhysicalBone3d::new(other, BALL),
            Transform::from_xyz(0.95, 0.0, 0.0),
            ChildOf(other),
        ))
        .id();
    fixed(&mut app);

    app.world_mut()
        .unwrap()
        .get_mut::<CharacterMotor3d>(character)
        .unwrap()
        .velocity = Vec3::X / STEP.as_secs_f32();
    fixed(&mut app);
    let world = app.world();
    let movement = world
        .get::<CharacterState3d>(character)
        .unwrap()
        .movement
        .unwrap()
        .unwrap();
    assert_eq!(movement.wall_entity, Some(proxy(world, other_bone)));
    assert!(
        (0.52..0.56).contains(&movement.translation.x),
        "{movement:?}"
    );
}

#[test]
fn teleport_on_a_joint_ancestor_does_not_feed_handoff_velocity() {
    for (marker, wait_one_tick) in [(false, false), (true, false), (false, true)] {
        let mut app = app(Vec3::ZERO);
        let world = app.world_mut().unwrap();
        let owner = world
            .spawn((Ragdoll3d::default(), RigidBody3d::KinematicPosition))
            .id();
        let bone = world
            .spawn((PhysicalBone3d::new(owner, BALL), ChildOf(owner)))
            .id();
        fixed(&mut app);

        let world = app.world_mut().unwrap();
        let mut rig = world.entity_mut(owner);
        rig.insert(Transform::from_xyz(100.0, 0.0, 0.0));
        if marker {
            let mut discontinuity = SpatialDiscontinuity::default();
            discontinuity.bump();
            rig.insert(discontinuity);
        } else {
            rig.insert(Teleport3d);
        }
        if wait_one_tick {
            fixed(&mut app);
            let world = app.world();
            let body = proxy(world, bone);
            assert_vec(
                physics(world).body_pose(body).unwrap().translation,
                Vec3::X * 100.0,
            );
            assert_eq!(world.get::<Velocity3d>(body), Some(&Velocity3d::default()));

            app.world_mut()
                .unwrap()
                .get_mut::<Transform>(owner)
                .unwrap()
                .translation
                .x += 1.0;
        }
        app.world_mut()
            .unwrap()
            .get_mut::<Ragdoll3d>(owner)
            .unwrap()
            .mode = RagdollMode::Physical;
        fixed(&mut app);

        let world = app.world();
        let body = proxy(world, bone);
        let movement = if wait_one_tick { 1.0 } else { 0.0 };
        assert_vec(
            physics(world).body_pose(body).unwrap().translation,
            Vec3::X * (100.0 + movement),
        );
        assert_vec(
            world.get::<Velocity3d>(body).unwrap().linear,
            Vec3::X * (movement / STEP.as_secs_f32()),
        );
    }
}

#[test]
fn blend_restores_translation_channels_that_the_game_did_not_edit() {
    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    let owner = world
        .spawn(Ragdoll3d {
            mode: RagdollMode::Blended { weight: 0.5 },
            ..Default::default()
        })
        .id();
    let bone = world.spawn(PhysicalBone3d::new(owner, BALL)).id();
    fixed(&mut app);

    let body = proxy(app.world(), bone);
    let world = app.world_mut().unwrap();
    world
        .entity_mut(body)
        .insert((Transform::from_xyz(0.0, -2.0, 0.0), Teleport3d));
    fixed(&mut app);
    assert_vec(local(app.world(), bone).translation, Vec3::NEG_Y);

    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(bone)
        .unwrap()
        .translation
        .x = 4.0;
    fixed(&mut app);
    assert_vec(
        local(app.world(), bone).translation,
        Vec3::new(2.0, -1.0, 0.0),
    );
}

#[test]
fn full_physical_child_uses_the_blended_parent_frame_of_another_rig() {
    let mut app = app(Vec3::ZERO);
    let world = app.world_mut().unwrap();
    let parent_owner = world
        .spawn(Ragdoll3d {
            mode: RagdollMode::Blended { weight: 0.5 },
            ..Default::default()
        })
        .id();
    let child_owner = world
        .spawn(Ragdoll3d {
            mode: RagdollMode::Physical,
            ..Default::default()
        })
        .id();
    let parent = world.spawn(PhysicalBone3d::new(parent_owner, BALL)).id();
    let relay = world.spawn(ChildOf(parent)).id();
    let child = world
        .spawn((
            PhysicalBone3d::new(child_owner, BALL),
            Transform::from_translation(Vec3::Y),
            ChildOf(relay),
        ))
        .id();
    fixed(&mut app);

    let body = proxy(app.world(), parent);
    app.world_mut().unwrap().entity_mut(body).insert((
        Transform::from_xyz(2.0, 0.0, 0.0).with_rotation(Quat::from_rotation_z(0.8)),
        Teleport3d,
    ));
    fixed(&mut app);

    let world = app.world();
    assert_vec(global(world, parent).translation(), Vec3::X);
    let pose = physics(world).body_pose(proxy(world, child)).unwrap();
    assert_vec(global(world, child).translation(), pose.translation);
    assert_rotation(
        local(world, parent).rotation * local(world, child).rotation,
        pose.rotation,
    );
}

#[test]
fn look_at_added_during_ragdoll_captures_the_restored_base_rotation() {
    let mut app = app(Vec3::ZERO);
    app.add_plugin(PosePostProcessPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let owner = world
        .spawn(Ragdoll3d {
            mode: RagdollMode::Physical,
            ..Default::default()
        })
        .id();
    let bone = world.spawn(PhysicalBone3d::new(owner, BALL)).id();
    fixed(&mut app);

    let body = proxy(app.world(), bone);
    let fallen = Quat::from_rotation_y(1.2);
    app.world_mut()
        .unwrap()
        .entity_mut(body)
        .insert((Transform::from_rotation(fallen), Teleport3d));
    fixed(&mut app);
    assert_rotation(local(app.world(), bone).rotation, fallen);

    let world = app.world_mut().unwrap();
    world.entity_mut(bone).insert(LookAtIk3d {
        max_yaw_rad: 0.0,
        max_pitch_rad: 0.0,
        ..LookAtIk3d::new(Vec3::NEG_Z)
    });
    app.update_with_delta(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Ragdoll3d>(owner)
        .unwrap()
        .mode = RagdollMode::Kinematic;
    app.update_with_delta(STEP).unwrap();
    assert_rotation(local(app.world(), bone).rotation, Quat::IDENTITY);
}

#[test]
fn secondary_motion_sees_ragdoll_updates_and_restores_in_the_same_pass() {
    #[derive(nara_ecs::Resource, Default)]
    struct SpringCenters(Vec<Vec3>);

    let mut app = app(Vec3::ZERO);
    app.add_plugin(PosePostProcessPlugin).unwrap();
    app.init_resource::<SpringCenters>().unwrap();
    let world = app.world_mut().unwrap();
    let owner = world
        .spawn(Ragdoll3d {
            mode: RagdollMode::Physical,
            ..Default::default()
        })
        .id();
    let bone = world
        .spawn((PhysicalBone3d::new(owner, BALL), Transform::IDENTITY))
        .id();
    let collider = world
        .spawn((
            ChildOf(bone),
            Transform::IDENTITY,
            SpringCollider3d::Sphere {
                offset: Vec3::X,
                radius: 0.2,
            },
        ))
        .id();
    app.add_systems(
        CoreStage::PostUpdate,
        (
            (move |mut owners: Query<&mut Ragdoll3d>, centers: nara_ecs::Res<SpringCenters>| {
                if !centers.0.is_empty() {
                    owners.get_mut(owner).unwrap().mode = RagdollMode::Kinematic;
                }
            })
            .in_set(PosePostProcessSet::Prepare),
            (move |colliders: Query<(&SpringCollider3d, &GlobalTransform)>,
                   mut centers: nara_ecs::ResMut<SpringCenters>| {
                let (collider, global) = colliders.get(collider).unwrap();
                let SpringCollider3d::Sphere { offset, .. } = *collider else {
                    unreachable!()
                };
                centers.0.push(global.transform_point(offset));
            })
            .in_set(PosePostProcessSet::SecondaryMotion),
        ),
    )
    .unwrap();

    fixed(&mut app);
    let body = proxy(app.world(), bone);
    app.world_mut().unwrap().entity_mut(body).insert((
        Transform::from_rotation(Quat::from_rotation_z(FRAC_PI_2)),
        Teleport3d,
    ));
    fixed(&mut app);
    app.update_with_delta(Duration::ZERO).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let &[applied, restored] = app.world().resource::<SpringCenters>().0.as_slice() else {
        panic!("expected one spring collider sample per presentation frame");
    };
    assert_vec(applied, Vec3::Y);
    assert_vec(restored, Vec3::X);
    assert_rotation(local(app.world(), bone).rotation, Quat::IDENTITY);
}

#[test]
fn physical_fall_publishes_a_scaled_hierarchy_to_the_skin_palette() {
    let mut app = app(Vec3::NEG_Y * 9.81);
    let world = app.world_mut().unwrap();
    let parent = Transform::from_xyz(0.0, 6.0, 0.0)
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
        Transform::from_rotation(Quat::from_rotation_y(0.4)).with_scale(Vec3::new(1.1, 0.7, 1.3));
    let tip_base = Transform::from_xyz(0.8, 0.3, 0.0)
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
            Transform::from_rotation(Quat::from_rotation_z(0.7)),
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
            Transform::from_rotation(Quat::from_rotation_z(0.65) * Quat::from_rotation_y(0.4)),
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
    for clock in [SimClock::Fixed, SimClock::Virtual] {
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
        let animated = Transform::from_xyz(1.0, 0.0, 0.0).with_rotation(Quat::from_rotation_y(0.3));
        let physical = Transform::from_xyz(5.0, 0.0, 0.0).with_rotation(Quat::from_rotation_y(0.8));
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
                local_offset: Transform::from_translation(Vec3::NEG_Z),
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
            Some(&RigidBody3d::KinematicPosition)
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
            Transform::from_xyz(0.0, -0.5, 0.0),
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
                Transform::from_xyz(x, 0.18, 0.0),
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
fn a_custom_disabling_component_pauses_ragdoll_pose_before_retiring_proxies() {
    #[derive(Component)]
    struct Paused;

    let mut app = app(Vec3::NEG_Y * 10.0);
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<Paused>();
    let owner = world
        .spawn(Ragdoll3d {
            mode: RagdollMode::Physical,
            ..Default::default()
        })
        .id();
    let base = Transform::from_xyz(0.0, 3.0, 0.0);
    let bone = world.spawn((PhysicalBone3d::new(owner, BALL), base)).id();
    for _ in 0..3 {
        fixed(&mut app);
    }
    let body = proxy(app.world(), bone);
    assert!(local(app.world(), bone).translation.y < base.translation.y);

    app.world_mut().unwrap().entity_mut(owner).insert(Paused);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(proxy(app.world(), bone), body);
    assert_eq!(local(app.world(), bone), base);

    fixed(&mut app);
    assert_retired(app.world(), body);
    assert_eq!(local(app.world(), bone), base);

    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<Paused>();
    fixed(&mut app);
    assert_ne!(proxy(app.world(), bone), body);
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
            Transform::from_translation(Vec3::Y),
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
            Transform::from_translation(Vec3::Y),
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
