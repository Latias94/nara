use std::{
    f32::consts::FRAC_PI_2,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use nara_app::{App, CoreStage};
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, Assets, NpakEntryKind, RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
    load_asset_product_sync,
    model::{
        MeshAsset, MeshAttributes, ModelAsset, ModelNode, ModelPrimitive, ModelSkin, SkeletonAsset,
        SkeletonJoint, VertexSkin,
    },
};
use nara_core::{Affine3A, AssetId, Mat4, Quat, Vec3};
use nara_ecs::{
    Entity, Query, World,
    bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings},
};
use nara_render_3d::{
    BoneSocket, BoneSocketTarget, IkPole3d, LookAtIk3d, MeshSkin3d, ModelInstance3d, ModelScene3d,
    PosePostProcessPlugin, Render3dPlugin, TwoBoneIk3d,
};
use nara_scene::{
    animation::{AnimationClock, AnimationPlugin, Easing, Tween3d, TweenPlugin},
    spatial::{
        ChildOf, GlobalTransform3d, InheritedVisibility, Spatial3dPlugin, SpatialPlugin,
        Transform3d, Visibility,
    },
};

const STEP: Duration = Duration::from_millis(100);
const EPSILON: f32 = 1e-3;

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Spatial3dPlugin, PosePostProcessPlugin))
        .unwrap();
    app.set_schedule_build_settings(
        CoreStage::PostUpdate,
        ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        },
    )
    .unwrap();
    app
}

fn tick(app: &mut App) {
    app.update_with_delta(STEP).unwrap();
}

fn spawn(world: &mut World, transform: Transform3d, parent: Option<Entity>) -> Entity {
    let mut entity = world.spawn(transform);
    if let Some(parent) = parent {
        entity.insert(ChildOf(parent));
    }
    entity.id()
}

fn chain(world: &mut World, parent: Option<Entity>, transforms: [Transform3d; 3]) -> [Entity; 3] {
    let root = spawn(world, transforms[0], parent);
    let mid = spawn(world, transforms[1], Some(root));
    let tip = spawn(world, transforms[2], Some(mid));
    [root, mid, tip]
}

fn unit_chain(world: &mut World) -> [Entity; 3] {
    chain(
        world,
        None,
        [
            Transform3d::IDENTITY,
            Transform3d::from_translation(Vec3::X),
            Transform3d::from_translation(Vec3::X),
        ],
    )
}

fn local(world: &World, entity: Entity) -> Transform3d {
    *world.get::<Transform3d>(entity).unwrap()
}

fn global(world: &World, entity: Entity) -> GlobalTransform3d {
    *world.get::<GlobalTransform3d>(entity).unwrap()
}

fn position(world: &World, entity: Entity) -> Vec3 {
    global(world, entity).translation()
}

fn assert_position(actual: Vec3, expected: Vec3) {
    assert!(
        actual.distance(expected) < EPSILON,
        "actual {actual:?}, expected {expected:?}"
    );
}

fn assert_rotation(actual: Quat, expected: Quat) {
    assert!(
        actual.is_normalized() && actual.dot(expected).abs() > 1.0 - 1e-6,
        "actual {actual:?}, expected {expected:?}"
    );
}

fn assert_finite(world: &World, entities: [Entity; 3]) {
    for entity in entities {
        assert!(local(world, entity).matrix().is_finite());
        assert!(global(world, entity).matrix().is_finite());
    }
}

#[test]
fn analytical_ik_reaches_in_rotated_uniform_and_nonuniform_parent_spaces() {
    for scale in [Vec3::ONE, Vec3::splat(1.7), Vec3::new(0.65, 2.0, 1.35)] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let ancestor_pose = Transform3d::from_xyz(2.0, -3.0, 1.0)
            .with_rotation(Quat::from_rotation_z(0.7))
            .with_scale(scale);
        let ancestor = spawn(world, ancestor_pose, None);
        let parent_pose =
            Transform3d::from_xyz(-0.4, 1.2, 0.8).with_rotation(Quat::from_rotation_y(1.1));
        let parent = spawn(world, parent_pose, Some(ancestor));
        let parent_space = ancestor_pose.affine() * parent_pose.affine();
        let root_pose = Transform3d::from_xyz(0.3, 0.2, -0.5)
            .with_rotation(Quat::from_rotation_x(0.8) * Quat::from_rotation_y(-0.4));
        let [root, mid, tip] = chain(
            world,
            Some(parent),
            [
                root_pose,
                Transform3d::from_xyz(0.4, 0.75, -0.35).with_rotation(Quat::from_rotation_z(0.55)),
                Transform3d::from_xyz(0.3, -0.5, 0.8),
            ],
        );
        let direction = Vec3::new(-0.7, 0.4, 0.9).normalize();
        let pole_vector = Vec3::new(0.5, 1.0, 0.2);
        let target = parent_space.transform_point3(root_pose.translation + direction * 1.1);
        let pole = parent_space.transform_point3(root_pose.translation + pole_vector);
        let solver = world
            .spawn(TwoBoneIk3d {
                pole: Some(IkPole3d::WorldPosition(pole)),
                ..TwoBoneIk3d::new(root, mid, tip, target)
            })
            .id();
        tick(&mut app);
        assert_position(position(app.world(), tip), target);
        let mid_vector = parent_space
            .inverse()
            .transform_point3(position(app.world(), mid))
            - root_pose.translation;
        let bend = mid_vector - direction * mid_vector.dot(direction);
        let expected = pole_vector - direction * pole_vector.dot(direction);
        assert!(bend.normalize().dot(expected.normalize()) > 0.9999);
        // The same target through a moving entity and local offset uses the current frame pose.
        let target_pose = Transform3d::from_translation(target - Vec3::Y * 0.1)
            .with_rotation(Quat::from_rotation_z(FRAC_PI_2));
        let world = app.world_mut().unwrap();
        let target_entity = spawn(world, target_pose, None);
        let pole_entity = spawn(world, Transform3d::from_translation(pole), None);
        let mut constraint = world.get_mut::<TwoBoneIk3d>(solver).unwrap();
        constraint.target_entity = Some(target_entity);
        constraint.target_offset = Vec3::X * 0.1;
        constraint.pole = Some(IkPole3d::Entity(pole_entity));
        tick(&mut app);
        assert_position(position(app.world(), tip), target);
        let world = app.world_mut().unwrap();
        world
            .get_mut::<Transform3d>(target_entity)
            .unwrap()
            .translation += parent_space.transform_vector3(Vec3::Y * 0.15);
        tick(&mut app);
        assert_position(
            position(app.world(), tip),
            target + parent_space.transform_vector3(Vec3::Y * 0.15),
        );
    }
}

#[test]
fn ik_handles_fixed_offset_relays_and_nonuniform_scale_inside_the_chain() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let root = spawn(
        world,
        Transform3d::from_scale(Vec3::new(1.5, 0.8, 1.2)),
        None,
    );
    let relay = spawn(
        world,
        Transform3d::from_xyz(0.4, 0.0, 0.0).with_rotation(Quat::from_rotation_x(0.5)),
        Some(root),
    );
    let mid = spawn(
        world,
        Transform3d::from_xyz(0.6, 0.0, 0.0).with_scale(Vec3::new(0.8, 1.2, 0.9)),
        Some(relay),
    );
    let relay2 = world.spawn(ChildOf(mid)).id();
    let tip = spawn(world, Transform3d::from_translation(Vec3::X), Some(relay2));
    let target = Vec3::new(0.7, 0.5, -0.6);
    world.spawn(TwoBoneIk3d {
        pole: Some(IkPole3d::LocalHint(Vec3::Y)),
        ..TwoBoneIk3d::new(root, mid, tip, target)
    });
    tick(&mut app);
    assert_position(position(app.world(), tip), target);
    assert_eq!(local(app.world(), root).scale, Vec3::new(1.5, 0.8, 1.2));
    assert_eq!(
        local(app.world(), relay).rotation,
        Quat::from_rotation_x(0.5)
    );
    assert_eq!(local(app.world(), mid).translation, Vec3::X * 0.6);
}

#[test]
fn two_bone_weights_blend_the_base_pose_and_hold_across_ticks() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let target = Vec3::new(0.9, 0.9, 0.4);
    let desired_tip = Quat::from_rotation_y(0.7) * Quat::from_rotation_x(0.4);
    let chains = [0.0, 0.5, 1.0].map(|weight| {
        let [root, mid, tip] = unit_chain(world);
        world.spawn(TwoBoneIk3d {
            weight,
            align_tip_rotation: Some(desired_tip),
            pole: Some(IkPole3d::WorldPosition(Vec3::Z)),
            ..TwoBoneIk3d::new(root, mid, tip, target)
        });
        [root, mid, tip]
    });
    let original = chains[0].map(|entity| local(world, entity));
    tick(&mut app);
    let solved = chains[2].map(|entity| local(app.world(), entity).rotation);
    assert_position(position(app.world(), chains[2][2]), target);
    assert_position(position(app.world(), chains[0][2]), Vec3::X * 2.0);
    assert_eq!(chains[0].map(|entity| local(app.world(), entity)), original);
    for index in 0..2 {
        assert_rotation(
            local(app.world(), chains[1][index]).rotation,
            original[index].rotation.slerp(solved[index], 0.5),
        );
    }
    assert_rotation(global(app.world(), chains[2][2]).rotation(), desired_tip);
    assert_rotation(
        global(app.world(), chains[1][2]).rotation(),
        Quat::IDENTITY.slerp(desired_tip, 0.5),
    );
    let poses = chains.map(|chain| chain.map(|entity| global(app.world(), entity).matrix()));
    for _ in 0..16 {
        tick(&mut app);
        for (chain, expected) in chains.iter().zip(poses) {
            for (&entity, expected) in chain.iter().zip(expected) {
                assert!(
                    global(app.world(), entity)
                        .matrix()
                        .abs_diff_eq(expected, 1e-5)
                );
            }
        }
    }
}

#[test]
fn two_bone_extreme_reach_and_collinear_poles_remain_finite_and_stable() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let bones @ [root, mid, tip] = unit_chain(world);
    let solver = world
        .spawn(TwoBoneIk3d {
            pole: Some(IkPole3d::WorldPosition(Vec3::X)),
            ..TwoBoneIk3d::new(root, mid, tip, Vec3::X * 1e30)
        })
        .id();
    tick(&mut app);
    assert_position(position(app.world(), tip), Vec3::X * 1.998);
    assert_finite(app.world(), bones);
    let first = local(app.world(), root).rotation;
    for _ in 0..4 {
        tick(&mut app);
        assert_rotation(local(app.world(), root).rotation, first);
    }
    app.world_mut()
        .unwrap()
        .get_mut::<TwoBoneIk3d>(solver)
        .unwrap()
        .target = Vec3::ZERO;
    tick(&mut app);
    assert!((position(app.world(), tip).length() - 0.002).abs() < EPSILON);
    assert_finite(app.world(), bones);
    // An unequal chain cannot contract below the difference of the two lengths.
    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(mid)
        .unwrap()
        .translation = 2.0 * Vec3::X;
    tick(&mut app);
    assert!((position(app.world(), tip).length() - 1.0).abs() < EPSILON);
    assert_finite(app.world(), bones);
    // Coincident joints and nonfinite targets leave a valid pose untouched.
    let world = app.world_mut().unwrap();
    world.get_mut::<Transform3d>(mid).unwrap().translation = Vec3::ZERO;
    world.get_mut::<TwoBoneIk3d>(solver).unwrap().target = Vec3::splat(f32::NAN);
    tick(&mut app);
    assert_finite(app.world(), bones);
}

#[test]
fn invalid_missing_and_cyclic_ik_chains_leave_transforms_untouched() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let bones @ [root, mid, tip] = unit_chain(world);
    let stranger = spawn(world, Transform3d::from_xyz(1.0, 0.0, 0.0), None);
    let solver = world
        .spawn(TwoBoneIk3d::new(root, stranger, tip, Vec3::Y))
        .id();
    let original = bones.map(|entity| local(world, entity));
    tick(&mut app);
    assert_eq!(bones.map(|entity| local(app.world(), entity)), original);
    let world = app.world_mut().unwrap();
    world.get_mut::<TwoBoneIk3d>(solver).unwrap().mid = root;
    tick(&mut app);
    assert_eq!(bones.map(|entity| local(app.world(), entity)), original);
    let world = app.world_mut().unwrap();
    world.get_mut::<TwoBoneIk3d>(solver).unwrap().mid = mid;
    world.entity_mut(root).insert(ChildOf(tip));
    tick(&mut app);
    assert_eq!(bones.map(|entity| local(app.world(), entity)), original);
    let world = app.world_mut().unwrap();
    world.entity_mut(root).remove::<ChildOf>();
    world.entity_mut(tip).remove::<GlobalTransform3d>();
    tick(&mut app);
    assert_eq!(bones.map(|entity| local(app.world(), entity)), original);
    app.world_mut().unwrap().despawn(tip);
    tick(&mut app);
    assert_eq!(local(app.world(), root), original[0]);
    assert_eq!(local(app.world(), mid), original[1]);
}

#[test]
fn look_at_exact_aim_with_custom_axes_and_a_nonuniform_parent() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let parent = spawn(
        world,
        Transform3d::from_xyz(-1.0, 2.0, 0.3)
            .with_rotation(Quat::from_rotation_z(0.9))
            .with_scale(Vec3::new(1.5, 0.6, 2.0)),
        None,
    );
    let bone = spawn(
        world,
        Transform3d::from_xyz(0.4, 0.6, -0.2).with_rotation(Quat::from_rotation_y(0.4)),
        Some(parent),
    );
    let target_pose =
        Transform3d::from_xyz(2.0, -0.5, 4.0).with_rotation(Quat::from_rotation_y(0.6));
    let target = spawn(world, target_pose, None);
    let axis = Vec3::new(1.0, 0.0, -0.5).normalize();
    let offset = Vec3::new(0.1, 0.2, -0.3);
    world.entity_mut(bone).insert(LookAtIk3d {
        forward_axis: axis,
        target_entity: Some(target),
        target_offset: offset,
        ..Default::default()
    });
    tick(&mut app);
    let aim = global(app.world(), bone)
        .affine()
        .transform_vector3(axis)
        .normalize();
    let expected = (target_pose.transform_point(offset) - position(app.world(), bone)).normalize();
    assert_position(aim, expected);
}

#[test]
fn look_at_clamps_are_symmetric_relative_to_reference_and_never_drift() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let reference = Quat::from_rotation_z(0.5) * Quat::from_rotation_y(0.4);
    let bone = world
        .spawn((
            Transform3d::from_rotation(reference),
            LookAtIk3d {
                max_yaw_rad: 0.4,
                max_pitch_rad: 0.25,
                ..Default::default()
            },
        ))
        .id();
    for sign in [1.0, -1.0] {
        let target = reference
            * (Quat::from_rotation_y(-sign * 1.2)
                * Quat::from_rotation_x(sign * 0.9)
                * Vec3::NEG_Z);
        app.world_mut()
            .unwrap()
            .get_mut::<LookAtIk3d>(bone)
            .unwrap()
            .target = target;
        let expected =
            reference * Quat::from_rotation_y(-sign * 0.4) * Quat::from_rotation_x(sign * 0.25);
        for _ in 0..12 {
            tick(&mut app);
            assert_rotation(local(app.world(), bone).rotation, expected);
        }
    }
    let world = app.world_mut().unwrap();
    let mut solver = world.get_mut::<LookAtIk3d>(bone).unwrap();
    solver.weight = 0.0;
    tick(&mut app);
    assert_eq!(local(app.world(), bone).rotation, reference);
}

#[test]
fn look_at_zenith_nadir_invalid_axes_and_coincident_target_are_safe() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let bone = world.spawn(LookAtIk3d::new(Vec3::X)).id();
    tick(&mut app);
    for target in [Vec3::Y, Vec3::NEG_Y] {
        app.world_mut()
            .unwrap()
            .get_mut::<LookAtIk3d>(bone)
            .unwrap()
            .target = target;
        tick(&mut app);
        assert_position(global(app.world(), bone).forward(), target);
        let rotation = local(app.world(), bone).rotation;
        for _ in 0..4 {
            tick(&mut app);
            assert_rotation(local(app.world(), bone).rotation, rotation);
        }
    }
    app.world_mut()
        .unwrap()
        .get_mut::<LookAtIk3d>(bone)
        .unwrap()
        .target = Vec3::ZERO;
    tick(&mut app);
    assert_eq!(local(app.world(), bone), Transform3d::IDENTITY);
    let world = app.world_mut().unwrap();
    let mut solver = world.get_mut::<LookAtIk3d>(bone).unwrap();
    solver.target = Vec3::X;
    solver.up_axis = Vec3::NEG_Z;
    tick(&mut app);
    assert_eq!(local(app.world(), bone), Transform3d::IDENTITY);
}

#[test]
fn look_at_angular_speed_is_bounded_by_virtual_delta() {
    let mut app = app();
    let bone = app
        .world_mut()
        .unwrap()
        .spawn(LookAtIk3d {
            max_angular_speed_rad_per_sec: Some(1.0),
            ..LookAtIk3d::new(Vec3::X)
        })
        .id();
    let mut previous = Quat::IDENTITY;
    for step in 1..=20 {
        tick(&mut app);
        let rotation = local(app.world(), bone).rotation;
        let travelled = rotation.angle_between(Quat::IDENTITY);
        assert!((travelled - (step as f32 * 0.1).min(FRAC_PI_2)).abs() < 5e-4);
        assert!(rotation.angle_between(previous) <= 0.1005);
        previous = rotation;
    }
    assert_position(global(app.world(), bone).forward(), Vec3::X);
    app.world_mut()
        .unwrap()
        .get_mut::<LookAtIk3d>(bone)
        .unwrap()
        .target = Vec3::NEG_X;
    tick(&mut app);
    assert!(local(app.world(), bone).rotation.angle_between(previous) <= 0.1005);
}

#[test]
fn parent_look_at_propagates_before_child_look_at_independent_of_spawn_order() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let target = Vec3::new(3.0, 2.0, -1.0);
    let head = world
        .spawn((
            Transform3d::from_xyz(0.0, 0.8, 0.2),
            LookAtIk3d::new(target),
        ))
        .id();
    let neck = world
        .spawn((
            Transform3d::from_xyz(0.0, 0.7, 0.0),
            LookAtIk3d {
                weight: 0.5,
                ..LookAtIk3d::new(target)
            },
        ))
        .id();
    let spine = world
        .spawn(LookAtIk3d {
            weight: 0.3,
            ..LookAtIk3d::new(target)
        })
        .id();
    world.entity_mut(head).insert(ChildOf(neck));
    world.entity_mut(neck).insert(ChildOf(spine));
    tick(&mut app);
    assert_position(
        global(app.world(), head).forward(),
        (target - position(app.world(), head)).normalize(),
    );
    let first = global(app.world(), head).matrix();
    tick(&mut app);
    assert!(global(app.world(), head).matrix().abs_diff_eq(first, 1e-5));
}

#[test]
fn animated_base_rotations_and_paused_animation_do_not_accumulate_ik() {
    for clock in [AnimationClock::Fixed, AnimationClock::Virtual] {
        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            SpatialPlugin,
            Spatial3dPlugin,
            AnimationPlugin,
            TweenPlugin,
            PosePostProcessPlugin,
        ))
        .unwrap();
        let animation = Quat::from_rotation_y(0.4);
        let bone = app
            .world_mut()
            .unwrap()
            .spawn((
                Transform3d::IDENTITY,
                Tween3d::new(Duration::from_secs(10), Easing::Linear)
                    .with_clock(clock)
                    .with_rotation(animation, animation),
                LookAtIk3d {
                    weight: 0.5,
                    ..LookAtIk3d::new(Vec3::X)
                },
            ))
            .id();
        let expected = animation.slerp(Quat::from_rotation_y(-FRAC_PI_2), 0.5);
        tick(&mut app);
        assert_rotation(local(app.world(), bone).rotation, expected);
        app.world_mut()
            .unwrap()
            .get_mut::<Tween3d>(bone)
            .unwrap()
            .pause();
        for _ in 0..5 {
            tick(&mut app);
            assert_rotation(local(app.world(), bone).rotation, expected);
        }
        app.world_mut()
            .unwrap()
            .get_mut::<LookAtIk3d>(bone)
            .unwrap()
            .enabled = false;
        tick(&mut app);
        assert_rotation(local(app.world(), bone).rotation, animation);
    }
}

#[test]
fn sockets_follow_post_ik_affines_and_propagate_parented_grandchildren_before_extract() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let bone = world
        .spawn((
            Transform3d::from_xyz(1.0, 2.0, 0.5).with_scale(Vec3::new(2.0, 3.0, 4.0)),
            LookAtIk3d::new(Vec3::new(5.0, 2.0, 0.5)),
        ))
        .id();
    let scaled = world
        .spawn(BoneSocket {
            inherit_scale: true,
            ..BoneSocket::new(BoneSocketTarget::Entity(bone))
        })
        .id();
    let parent = world
        .spawn(
            Transform3d::from_xyz(-3.0, 0.5, 1.2)
                .with_scale(Vec3::splat(2.0))
                .with_rotation(Quat::from_rotation_z(0.7)),
        )
        .id();
    let offset = Transform3d::from_xyz(0.3, 0.4, -0.5).with_rotation(Quat::from_rotation_y(0.8));
    let socket = world
        .spawn((
            BoneSocket {
                local_offset: offset,
                ..BoneSocket::new(BoneSocketTarget::Entity(bone))
            },
            ChildOf(parent),
        ))
        .id();
    let child = spawn(world, Transform3d::from_xyz(0.0, 0.0, 0.4), Some(socket));
    let grandchild = spawn(world, Transform3d::from_xyz(0.1, 0.3, 0.0), Some(child));
    let socket_expected = Affine3A::from_rotation_translation(
        Quat::from_rotation_y(-FRAC_PI_2),
        Vec3::new(1.0, 2.0, 0.5),
    ) * offset.affine();
    let grandchild_expected =
        socket_expected * local(world, child).affine() * local(world, grandchild).affine();
    app.add_systems(
        CoreStage::Extract,
        move |globals: Query<&GlobalTransform3d>| {
            assert!(
                globals
                    .get(grandchild)
                    .unwrap()
                    .matrix()
                    .abs_diff_eq(Mat4::from(grandchild_expected), 1e-4)
            );
        },
    )
    .unwrap();
    tick(&mut app);
    let world = app.world();
    assert!(
        global(world, scaled)
            .matrix()
            .abs_diff_eq(global(world, bone).matrix(), 1e-4)
    );
    assert!(
        global(world, socket)
            .matrix()
            .abs_diff_eq(Mat4::from(socket_expected), 1e-4)
    );
    assert_position(global(world, socket).scale(), Vec3::ONE);
    assert!(local(world, socket).matrix().abs_diff_eq(
        global(world, parent).matrix().inverse() * Mat4::from(socket_expected),
        1e-4
    ));
}

#[test]
fn sockets_restore_visibility_and_rebind_names_and_reject_singular_parents() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let skeleton = world.spawn(Transform3d::IDENTITY).id();
    let socket = world
        .spawn((
            Visibility::Visible,
            BoneSocket::new(BoneSocketTarget::Named {
                skeleton_entity: skeleton,
                bone_name: "Hand".into(),
            }),
        ))
        .id();
    let child = spawn(world, Transform3d::from_translation(Vec3::Y), Some(socket));
    tick(&mut app);
    assert!(
        !app.world()
            .get::<InheritedVisibility>(socket)
            .unwrap()
            .get()
    );
    assert!(!app.world().get::<InheritedVisibility>(child).unwrap().get());
    let rig = Arc::new(
        SkeletonAsset::new(vec![SkeletonJoint {
            name: "Hand".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        }])
        .unwrap(),
    );
    let world = app.world_mut().unwrap();
    let hand = spawn(world, Transform3d::from_xyz(1.0, 3.0, 2.0), Some(skeleton));
    world
        .entity_mut(skeleton)
        .insert(MeshSkin3d::new(Arc::clone(&rig), vec![hand]).unwrap());
    tick(&mut app);
    assert_eq!(
        app.world().get::<Visibility>(socket),
        Some(&Visibility::Visible)
    );
    assert_position(position(app.world(), socket), position(app.world(), hand));
    assert_position(
        position(app.world(), child),
        position(app.world(), hand) + Vec3::Y,
    );
    let world = app.world_mut().unwrap();
    world.despawn(hand);
    let replacement = spawn(world, Transform3d::from_xyz(-2.0, 1.0, 0.5), Some(skeleton));
    world
        .entity_mut(skeleton)
        .insert(MeshSkin3d::new(rig, vec![replacement]).unwrap());
    tick(&mut app);
    assert_position(
        position(app.world(), socket),
        position(app.world(), replacement),
    );
    let world = app.world_mut().unwrap();
    let parent = spawn(
        world,
        Transform3d::from_scale(Vec3::new(1.0, 0.0, 1.0)),
        None,
    );
    world.entity_mut(socket).insert(ChildOf(parent));
    let before = local(world, socket);
    tick(&mut app);
    assert_eq!(local(app.world(), socket), before);
    assert!(
        !app.world()
            .get::<InheritedVisibility>(socket)
            .unwrap()
            .get()
    );
    let world = app.world_mut().unwrap();
    world.entity_mut(socket).remove::<BoneSocket>();
    tick(&mut app);
    assert_eq!(
        app.world().get::<Visibility>(socket),
        Some(&Visibility::Visible)
    );
}

#[test]
fn socket_dependencies_are_solved_target_and_parent_first() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let end = world.spawn_empty().id();
    let bone = spawn(world, Transform3d::from_xyz(1.0, 2.0, 3.0), None);
    let socket = world
        .spawn(BoneSocket {
            local_offset: Transform3d::from_translation(Vec3::X),
            ..BoneSocket::new(BoneSocketTarget::Entity(bone))
        })
        .id();
    let relay = spawn(world, Transform3d::from_translation(Vec3::Z), Some(socket));
    world.entity_mut(end).insert((
        BoneSocket::new(BoneSocketTarget::Entity(relay)),
        ChildOf(socket),
    ));
    tick(&mut app);
    assert_position(position(app.world(), end), Vec3::new(2.0, 2.0, 4.0));
    let world = app.world_mut().unwrap();
    world.get_mut::<BoneSocket>(socket).unwrap().target = BoneSocketTarget::Entity(end);
    let previous = local(world, socket);
    tick(&mut app);
    assert_eq!(local(app.world(), socket), previous);
    assert!(
        !app.world()
            .get::<InheritedVisibility>(socket)
            .unwrap()
            .get()
    );
}

#[test]
fn named_socket_resolves_hydrated_model_primitives_and_replaced_joints() {
    let mut app = App::new();
    // Installing the headless plugin as well must not run pose processing twice.
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        Spatial3dPlugin,
        Render3dPlugin,
        PosePostProcessPlugin,
    ))
    .unwrap();
    let asset: AssetId = "0193f601-2100-7000-8000-000000000020".parse().unwrap();
    let model_ref = AssetProductRef::primary(asset);
    let mesh_ref = AssetProductRef::named(asset, "mesh").unwrap();
    let rig_ref = AssetProductRef::named(asset, "rig").unwrap();
    let model_node = ModelNode {
        id: "0193f601-2100-7000-8000-000000000021".parse().unwrap(),
        name: "ModelGrip".into(),
        parent: None,
        local_transform: Affine3A::from_translation(Vec3::X),
        primitives: vec![
            ModelPrimitive {
                mesh: mesh_ref,
                material: None
            };
            2
        ],
        skin: Some(ModelSkin {
            skeleton: rig_ref,
            joints: vec![0],
        }),
        morph_weights: None,
        camera: None,
        light: None,
    };
    let model = ModelAsset::new(vec![model_node]).unwrap();
    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0; 4],
                    weights: [1.0, 0.0, 0.0, 0.0]
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    let rig = SkeletonAsset::new(vec![SkeletonJoint {
        name: "Grip".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        inverse_bind: Affine3A::IDENTITY,
    }])
    .unwrap();
    let products = [
        (
            model_ref,
            NpakEntryKind::Model,
            model.encode_cooked().unwrap(),
        ),
        (mesh_ref, NpakEntryKind::Mesh, mesh.encode_cooked().unwrap()),
        (
            rig_ref,
            NpakEntryKind::Skeleton,
            rig.encode_cooked().unwrap(),
        ),
    ];
    let inputs: Vec<_> = products
        .iter()
        .map(|(id, kind, bytes)| NpakInput::for_product(*id, *kind, bytes, NpakCompression::None))
        .collect();
    let archive = NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(Arc::new(archive)))
        .unwrap();
    let world = app.world_mut().unwrap();
    let root = world.spawn(Transform3d::from_xyz(2.0, 0.0, 0.0)).id();
    let socket = world
        .spawn(BoneSocket::new(BoneSocketTarget::Named {
            skeleton_entity: root,
            bone_name: "Grip".into(),
        }))
        .id();
    tick(&mut app);
    assert!(
        !app.world()
            .get::<InheritedVisibility>(socket)
            .unwrap()
            .get()
    );
    let world = app.world_mut().unwrap();
    let handle = load_asset_product_sync::<ModelAsset>(world, model_ref).unwrap();
    world.entity_mut(root).insert(ModelScene3d::new(handle));
    let deadline = Instant::now() + Duration::from_secs(5);
    let old_joint = loop {
        tick(&mut app);
        if let Some(instance) = app.world().get::<ModelInstance3d>(root) {
            break instance.nodes()[0];
        }
        assert!(Instant::now() < deadline, "model did not hydrate");
        thread::sleep(Duration::from_millis(1));
    };
    assert_position(position(app.world(), socket), Vec3::X * 3.0);
    assert!(
        app.world()
            .get::<InheritedVisibility>(socket)
            .unwrap()
            .get()
    );
    let world = app.world_mut().unwrap();
    let mut nodes = model.nodes().to_vec();
    nodes[0].local_transform = Affine3A::from_translation(Vec3::Y * 2.0);
    world
        .resource_mut::<Assets<ModelAsset>>()
        .insert(handle, ModelAsset::new(nodes).unwrap());
    tick(&mut app);
    let new_joint = app.world().get::<ModelInstance3d>(root).unwrap().nodes()[0];
    assert_ne!(old_joint, new_joint);
    assert!(app.world().get_entity(old_joint).is_err());
    assert_position(position(app.world(), socket), Vec3::new(2.0, 2.0, 0.0));
    assert!(
        app.world()
            .get::<InheritedVisibility>(socket)
            .unwrap()
            .get()
    );
}
