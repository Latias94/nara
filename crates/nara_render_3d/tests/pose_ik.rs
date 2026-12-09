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
use nara_gameplay_3d::{
    BoneSocket, BoneSocketTarget, IkPole3d, LookAtIk3d, PosePostProcessPlugin, TwoBoneIk3d,
};
use nara_render_3d::{MeshSkin3d, ModelInstance3d, ModelScene3d, Render3dPlugin};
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
        constraint.target_entity = Some(target_entity.into());
        constraint.target_offset = Vec3::X * 0.1;
        constraint.pole = Some(IkPole3d::Entity(pole_entity.into()));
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
}

fn assert_raw_pose(world: &World, bones: [Entity; 3], expected: [Transform3d; 3]) {
    for (bone, expected) in bones.into_iter().zip(expected) {
        let actual = local(world, bone);
        assert_eq!(actual, expected);
        let rotation = actual.rotation;
        assert!(rotation.x.is_finite());
        assert!(rotation.y.is_finite());
        assert!(rotation.z.is_finite());
        assert!(rotation.w.is_finite());
    }
}

#[test]
fn two_bone_zero_length_segment_keeps_the_raw_pose_with_a_finite_target() {
    for collapsed_link in [1, 2] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let bones @ [root, mid, tip] = unit_chain(world);
        world
            .get_mut::<Transform3d>(bones[collapsed_link])
            .unwrap()
            .translation = Vec3::ZERO;
        world.get_mut::<Transform3d>(root).unwrap().rotation = Quat::from_rotation_x(0.4);
        world.spawn(TwoBoneIk3d::new(root, mid, tip, Vec3::Y));
        let original = bones.map(|bone| local(world, bone));
        tick(&mut app);
        assert_raw_pose(app.world(), bones, original);
    }
}

#[test]
fn two_bone_nan_and_infinite_targets_keep_the_raw_pose_of_a_valid_chain() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let bones @ [root, mid, tip] = unit_chain(world);
    world.get_mut::<Transform3d>(mid).unwrap().rotation = Quat::from_rotation_z(0.45);
    let solver = world
        .spawn(TwoBoneIk3d::new(root, mid, tip, Vec3::ZERO))
        .id();
    let original = bones.map(|bone| local(world, bone));
    for target in [Vec3::splat(f32::NAN), Vec3::new(1.0, f32::INFINITY, 0.0)] {
        app.world_mut()
            .unwrap()
            .get_mut::<TwoBoneIk3d>(solver)
            .unwrap()
            .target = target;
        tick(&mut app);
        assert_raw_pose(app.world(), bones, original);
    }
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
    world.get_mut::<TwoBoneIk3d>(solver).unwrap().mid = root.into();
    tick(&mut app);
    assert_eq!(bones.map(|entity| local(app.world(), entity)), original);
    let world = app.world_mut().unwrap();
    world.get_mut::<TwoBoneIk3d>(solver).unwrap().mid = mid.into();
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
        target_entity: Some(target.into()),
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
            ..BoneSocket::new(BoneSocketTarget::Entity(bone.into()))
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
                ..BoneSocket::new(BoneSocketTarget::Entity(bone.into()))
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
                skeleton_entity: skeleton.into(),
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
            ..BoneSocket::new(BoneSocketTarget::Entity(bone.into()))
        })
        .id();
    let relay = spawn(world, Transform3d::from_translation(Vec3::Z), Some(socket));
    world.entity_mut(end).insert((
        BoneSocket::new(BoneSocketTarget::Entity(relay.into())),
        ChildOf(socket),
    ));
    tick(&mut app);
    assert_position(position(app.world(), end), Vec3::new(2.0, 2.0, 4.0));
    let world = app.world_mut().unwrap();
    world.get_mut::<BoneSocket>(socket).unwrap().target = BoneSocketTarget::Entity(end.into());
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

fn model_socket_app() -> (App, AssetProductRef, ModelAsset) {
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
    (app, model_ref, model)
}

fn wait_for_model_joint(app: &mut App, root: Entity) -> Entity {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        tick(app);
        if let Some(instance) = app.world().get::<ModelInstance3d>(root) {
            return instance.nodes()[0];
        }
        assert!(Instant::now() < deadline, "model did not hydrate");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn named_socket_resolves_hydrated_model_primitives_and_replaced_joints() {
    let (mut app, model_ref, model) = model_socket_app();
    let world = app.world_mut().unwrap();
    let root = world.spawn(Transform3d::from_xyz(2.0, 0.0, 0.0)).id();
    let socket = world
        .spawn(BoneSocket::new(BoneSocketTarget::Named {
            skeleton_entity: root.into(),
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
    let old_joint = wait_for_model_joint(&mut app, root);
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

#[test]
fn anisotropic_two_bone_reach_extends_beyond_the_collinear_endpoint() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let [root, mid, tip] = unit_chain(world);
    world.get_mut::<Transform3d>(root).unwrap().scale = Vec3::new(1.0, 4.0, 1.0);
    let target = 3.0 * Vec3::X;
    let solver = world
        .spawn(TwoBoneIk3d {
            pole: Some(IkPole3d::WorldPosition(Vec3::Y)),
            max_stretch: 1.0,
            ..TwoBoneIk3d::new(root, mid, tip, target)
        })
        .id();
    tick(&mut app);
    assert_position(position(app.world(), tip), target);
    assert!(position(app.world(), mid).y > 0.0);
    app.world_mut()
        .unwrap()
        .get_mut::<TwoBoneIk3d>(solver)
        .unwrap()
        .target = 6.0 * Vec3::X;
    tick(&mut app);
    // The maximum of (1 + x)^2 + 16(1 - x^2) is reached at x = 1/15.
    assert_position(
        position(app.world(), tip),
        (256.0_f32 / 15.0).sqrt() * Vec3::X,
    );
}

#[test]
fn two_bone_hinge_stays_continuous_when_the_authored_chain_straightens() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let [root, mid, tip] = unit_chain(world);
    world.get_mut::<Transform3d>(tip).unwrap().translation.y = 2e-3;
    let target = Vec3::new(0.8, 0.5, 0.9);
    world.spawn(TwoBoneIk3d {
        pole: Some(IkPole3d::WorldPosition(Vec3::Y)),
        ..TwoBoneIk3d::new(root, mid, tip, target)
    });
    tick(&mut app);
    let mut previous = local(app.world(), root).rotation;
    for bend in [2e-6, 0.9e-6, -0.9e-6, -2e-6] {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform3d>(tip)
            .unwrap()
            .translation
            .y = bend;
        tick(&mut app);
        let rotation = local(app.world(), root).rotation;
        assert!(previous.angle_between(rotation) < 0.01);
        assert_position(position(app.world(), tip), target);
        previous = rotation;
    }
}

#[test]
fn tip_alignment_compensates_for_negative_local_scale_axes() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let desired = Quat::from_rotation_x(0.8) * Quat::from_rotation_y(-0.3);
    let target = Vec3::new(0.9, 0.5, 0.8);
    let tips = [
        Vec3::new(1.0, -1.0, 1.0),
        Vec3::new(1.0, 1.0, -1.0),
        Vec3::new(1.0, -1.0, -1.0),
    ]
    .map(|scale| {
        let [root, mid, tip] = unit_chain(world);
        world.get_mut::<Transform3d>(tip).unwrap().scale = scale;
        world.spawn(TwoBoneIk3d {
            align_tip_rotation: Some(desired),
            ..TwoBoneIk3d::new(root, mid, tip, target)
        });
        (tip, scale)
    });
    tick(&mut app);
    for (tip, scale) in tips {
        assert_rotation(global(app.world(), tip).rotation(), desired);
        assert_position(position(app.world(), tip), target);
        assert_eq!(local(app.world(), tip).scale, scale);
    }
}

#[test]
fn two_bone_preserves_sub_ulp_link_lengths_and_target_offsets_far_from_origin() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let origin = Vec3::X * 1e8;
    let target_offset = Vec3::new(0.6, 1.0, 0.2);
    let [root, mid, tip] = unit_chain(world);
    world.get_mut::<Transform3d>(root).unwrap().translation = origin;
    let target_entity = spawn(world, Transform3d::from_translation(origin), None);
    world.spawn(TwoBoneIk3d {
        target_entity: Some(target_entity.into()),
        target_offset,
        ..TwoBoneIk3d::new(root, mid, tip, Vec3::ZERO)
    });
    tick(&mut app);
    let world = app.world();
    let tip_from_root =
        [root, mid, tip]
            .into_iter()
            .fold(Affine3A::IDENTITY.as_daffine3(), |parent, bone| {
                let mut transform = local(world, bone);
                if bone == root {
                    transform.translation = Vec3::ZERO;
                }
                parent * transform.affine().as_daffine3()
            });
    assert_position(tip_from_root.translation.as_vec3(), target_offset);
    assert_position(position(world, tip) - origin, Vec3::new(0.0, 1.0, 0.2));
}

#[test]
fn shallower_two_bone_chain_retains_exclusive_control_of_shared_joints() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let [root, mid, tip] = unit_chain(world);
    let end = spawn(world, Transform3d::from_translation(Vec3::X), Some(tip));
    world.spawn(TwoBoneIk3d::new(mid, tip, end, Vec3::new(1.0, -0.8, -0.2)));
    let target = Vec3::new(0.8, 0.9, 0.4);
    world.spawn(TwoBoneIk3d::new(root, mid, tip, target));
    tick(&mut app);
    assert_position(position(app.world(), tip), target);
    assert_eq!(local(app.world(), tip).rotation, Quat::IDENTITY);
    tick(&mut app);
    assert_position(position(app.world(), tip), target);
}

fn yaw_target(yaw: f32) -> Vec3 {
    Quat::from_rotation_y(-yaw) * Vec3::NEG_Z
}

#[test]
fn look_at_half_weight_uses_the_in_range_path_between_opposite_yaw_limits() {
    let starting_yaw = 120.0_f32.to_radians();
    for limit in [starting_yaw, std::f32::consts::PI] {
        let mut app = app();
        let bone = app
            .world_mut()
            .unwrap()
            .spawn(LookAtIk3d {
                max_yaw_rad: limit,
                weight: 0.0,
                ..LookAtIk3d::new(yaw_target(-starting_yaw))
            })
            .id();
        tick(&mut app);
        let world = app.world_mut().unwrap();
        world.get_mut::<Transform3d>(bone).unwrap().rotation = Quat::from_rotation_y(-starting_yaw);
        world.get_mut::<LookAtIk3d>(bone).unwrap().weight = 0.5;
        tick(&mut app);
        assert_rotation(local(app.world(), bone).rotation, Quat::IDENTITY);
    }
}

#[test]
fn look_at_speed_limited_transition_stays_inside_yaw_limits_across_the_rear_seam() {
    let mut app = app();
    let limit = 120.0_f32.to_radians();
    let bone = app
        .world_mut()
        .unwrap()
        .spawn(LookAtIk3d {
            max_yaw_rad: limit,
            ..LookAtIk3d::new(yaw_target(limit))
        })
        .id();
    tick(&mut app);
    {
        let mut solver = app
            .world_mut()
            .unwrap()
            .get_mut::<LookAtIk3d>(bone)
            .unwrap();
        solver.target = yaw_target(-limit);
        solver.max_angular_speed_rad_per_sec = Some(1.0);
    }
    let mut previous = local(app.world(), bone).rotation;
    for step in 1..=43 {
        tick(&mut app);
        let forward = global(app.world(), bone).forward();
        let yaw = forward.x.atan2(-forward.z);
        let expected = (limit - step as f32 * 0.1).max(-limit);
        assert!(
            (yaw - expected).abs() < 5e-4,
            "step {step}, yaw {yaw}, expected {expected}"
        );
        let current = local(app.world(), bone).rotation;
        assert!(current.angle_between(previous) <= 0.1005);
        previous = current;
    }
}

#[test]
fn look_at_carries_heading_across_zenith_and_nadir_then_recovers_up_alignment() {
    for vertical in [-1.0, 1.0] {
        let mut app = app();
        let bone = app
            .world_mut()
            .unwrap()
            .spawn(LookAtIk3d::new(Vec3::X))
            .id();
        tick(&mut app);
        let samples = [2e-6, 0.0, -2e-6]
            .into_iter()
            .chain((1..=40).map(|step| -(step as f32) * 3e-5));
        let mut previous = None::<Quat>;
        for horizontal in samples {
            let target = Vec3::new(horizontal, vertical, 0.0);
            app.world_mut()
                .unwrap()
                .get_mut::<LookAtIk3d>(bone)
                .unwrap()
                .target = target;
            tick(&mut app);
            let rotation = local(app.world(), bone).rotation;
            if let Some(previous) = previous {
                assert!(rotation.angle_between(previous) < 0.16);
            }
            assert_position(global(app.world(), bone).forward(), target.normalize());
            previous = Some(rotation);
        }
        let pitch = vertical.atan2(40.0 * 3e-5);
        let expected = Quat::from_rotation_y(FRAC_PI_2) * Quat::from_rotation_x(pitch);
        assert_rotation(local(app.world(), bone).rotation, expected);
    }
}

#[test]
fn look_at_remove_and_readd_recaptures_the_reference_and_discards_damping() {
    let mut app = app();
    let bone = app
        .world_mut()
        .unwrap()
        .spawn(LookAtIk3d::new(Vec3::X))
        .id();
    tick(&mut app);
    let new_reference = Quat::from_rotation_z(0.75);
    let world = app.world_mut().unwrap();
    let mut entity = world.entity_mut(bone);
    entity.remove::<LookAtIk3d>();
    entity.insert((
        Transform3d::from_rotation(new_reference),
        LookAtIk3d {
            max_yaw_rad: 0.0,
            max_pitch_rad: 0.0,
            max_angular_speed_rad_per_sec: Some(0.1),
            ..LookAtIk3d::new(Vec3::Y)
        },
    ));
    tick(&mut app);
    assert_rotation(local(app.world(), bone).rotation, new_reference);
}

#[test]
fn look_at_samples_the_post_solve_offset_of_a_deeper_target_branch() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let shallow = spawn(world, Transform3d::IDENTITY, None);
    let branch = spawn(world, Transform3d::from_translation(2.0 * Vec3::Z), None);
    let deep = world
        .spawn((ChildOf(branch), LookAtIk3d::new(Vec3::new(1.0, 0.0, 2.0))))
        .id();
    world.entity_mut(shallow).insert(LookAtIk3d {
        target_entity: Some(deep.into()),
        target_offset: Vec3::NEG_Z,
        ..Default::default()
    });
    tick(&mut app);
    let world = app.world();
    let target = global(world, deep).transform_point(Vec3::NEG_Z);
    assert_position(target, Vec3::new(1.0, 0.0, 2.0));
    assert_position(global(world, shallow).forward(), target.normalize());
}

#[test]
fn two_bone_reads_the_solved_socket_target_and_pole_ancestor_in_the_same_frame() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let [root, mid, tip] = unit_chain(world);
    let prop = spawn(world, Transform3d::IDENTITY, None);
    let driver = world
        .spawn((
            ChildOf(prop),
            Transform3d::from_xyz(1.0, 0.0, 0.0),
            LookAtIk3d::new(Vec3::new(1.0, 1.0, 0.0)),
        ))
        .id();
    let socket = world
        .spawn(BoneSocket::new(BoneSocketTarget::Entity(driver.into())))
        .id();
    let pole = spawn(
        world,
        Transform3d::from_translation(Vec3::NEG_Z),
        Some(socket),
    );
    let target_offset = 0.5 * Vec3::Y;
    world.spawn(TwoBoneIk3d {
        target_entity: Some(socket.into()),
        target_offset,
        pole: Some(IkPole3d::Entity(pole.into())),
        ..TwoBoneIk3d::new(root, mid, tip, Vec3::ZERO)
    });
    tick(&mut app);
    let world = app.world();
    let target = global(world, socket).transform_point(target_offset);
    assert_position(position(world, tip), target);
    let direction = target.normalize();
    let bend = |offset: Vec3| (offset - direction * offset.dot(direction)).normalize();
    assert_position(bend(position(world, mid)), bend(position(world, pole)));
}

#[test]
fn sockets_publish_full_world_matrices_under_a_parent_that_would_shear_local_trs() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let parent = spawn(
        world,
        Transform3d::from_scale(Vec3::new(2.0, 1.0, 1.0)),
        None,
    );
    let scaled_rig = spawn(
        world,
        Transform3d::from_scale(Vec3::new(3.0, 1.0, 1.0)),
        None,
    );
    let bone_pose = Transform3d::from_xyz(1.0, 2.0, 3.0)
        .with_rotation(Quat::from_rotation_z(std::f32::consts::FRAC_PI_4));
    let mut expected = Vec::new();
    for (inherit_scale, bone_parent) in [(false, None), (true, Some(scaled_rig))] {
        let bone = spawn(world, bone_pose, bone_parent);
        let offset = Transform3d::from_xyz(0.1, 0.2, 0.3).with_rotation(Quat::from_rotation_y(0.2));
        let socket = world
            .spawn((
                ChildOf(parent),
                BoneSocket {
                    inherit_scale,
                    local_offset: offset,
                    ..BoneSocket::new(BoneSocketTarget::Entity(bone.into()))
                },
            ))
            .id();
        let child_pose = Transform3d::from_xyz(0.5, 0.0, -0.25);
        let child = spawn(world, child_pose, Some(socket));
        let relay = world.spawn(ChildOf(child)).id();
        let tip_pose =
            Transform3d::from_xyz(0.25, 0.5, 1.0).with_rotation(Quat::from_rotation_x(0.3));
        let grandchild = spawn(world, tip_pose, Some(relay));
        let world_pose = bone_parent.map_or(Affine3A::IDENTITY, |rig| local(world, rig).affine())
            * bone_pose.affine()
            * offset.affine();
        let local_pose = local(world, parent).affine().inverse() * world_pose;
        assert!(Transform3d::try_from_affine(local_pose).is_none());
        expected.push((socket, Mat4::from(world_pose)));
        expected.push((
            grandchild,
            Mat4::from(world_pose * child_pose.affine() * tip_pose.affine()),
        ));
    }
    app.add_systems(
        CoreStage::Extract,
        move |globals: Query<&GlobalTransform3d>| {
            for &(entity, matrix) in &expected {
                let actual = globals.get(entity).unwrap().matrix();
                assert!(
                    actual.abs_diff_eq(matrix, 1e-5),
                    "actual {actual:?}, expected {matrix:?}"
                );
            }
        },
    )
    .unwrap();
    tick(&mut app);
    tick(&mut app);
}

#[test]
fn named_socket_falls_back_to_model_skin_when_the_explicit_joint_is_dead() {
    let (mut app, model_ref, _) = model_socket_app();
    let world = app.world_mut().unwrap();
    let model = load_asset_product_sync::<ModelAsset>(world, model_ref).unwrap();
    let root = world
        .spawn((
            Transform3d::from_xyz(2.0, 1.0, 0.0),
            ModelScene3d::new(model),
        ))
        .id();
    let joint = wait_for_model_joint(&mut app, root);
    let world = app.world_mut().unwrap();
    let removed = spawn(world, Transform3d::IDENTITY, None);
    let skeleton = Arc::new(
        SkeletonAsset::new(vec![SkeletonJoint {
            name: "Grip".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        }])
        .unwrap(),
    );
    world
        .entity_mut(root)
        .insert(MeshSkin3d::new(skeleton, vec![removed]).unwrap());
    world.despawn(removed);
    let socket = world
        .spawn(BoneSocket::new(BoneSocketTarget::Named {
            skeleton_entity: root.into(),
            bone_name: "Grip".into(),
        }))
        .id();
    tick(&mut app);
    assert_position(position(app.world(), socket), position(app.world(), joint));
    assert!(
        app.world()
            .get::<InheritedVisibility>(socket)
            .unwrap()
            .get()
    );
}

#[test]
fn named_socket_scopes_duplicate_bone_names_to_the_requested_model_instance() {
    let (mut app, model_ref, _) = model_socket_app();
    let world = app.world_mut().unwrap();
    let handle = load_asset_product_sync::<ModelAsset>(world, model_ref).unwrap();
    let root = world
        .spawn((
            Transform3d::from_xyz(2.0, 0.0, 0.0),
            ModelScene3d::new(handle),
        ))
        .id();
    let outer_joint = wait_for_model_joint(&mut app, root);
    let nested = app
        .world_mut()
        .unwrap()
        .spawn((
            ChildOf(outer_joint),
            Transform3d::from_xyz(0.0, 4.0, 0.0),
            ModelScene3d::new(handle),
        ))
        .id();
    let nested_joint = wait_for_model_joint(&mut app, nested);
    let world = app.world_mut().unwrap();
    let sockets = [root, nested].map(|skeleton_entity| {
        world
            .spawn(BoneSocket::new(BoneSocketTarget::Named {
                skeleton_entity: skeleton_entity.into(),
                bone_name: "Grip".into(),
            }))
            .id()
    });
    tick(&mut app);
    for (socket, joint) in sockets.into_iter().zip([outer_joint, nested_joint]) {
        assert_position(position(app.world(), socket), position(app.world(), joint));
        assert!(
            app.world()
                .get::<InheritedVisibility>(socket)
                .unwrap()
                .get()
        );
    }
}

#[test]
fn unresolved_sockets_invalidate_chained_targets_even_when_the_upstream_socket_is_visible() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let bone = spawn(world, Transform3d::from_xyz(3.0, 1.0, 2.0), None);
    let a = world
        .spawn(BoneSocket {
            hide_when_unresolved: false,
            ..BoneSocket::new(BoneSocketTarget::Entity(bone.into()))
        })
        .id();
    let a_child = spawn(world, Transform3d::from_translation(Vec3::Y), Some(a));
    let b = world
        .spawn(BoneSocket::new(BoneSocketTarget::Entity(a_child.into())))
        .id();
    let c = world
        .spawn(BoneSocket::new(BoneSocketTarget::Entity(b.into())))
        .id();
    tick(&mut app);
    assert_position(position(app.world(), c), Vec3::new(3.0, 2.0, 2.0));
    let world = app.world_mut().unwrap();
    world.despawn(bone);
    let fallback = [b, c].map(|entity| local(world, entity));
    tick(&mut app);
    let visible = |world: &World, entity| world.get::<InheritedVisibility>(entity).unwrap().get();
    assert!(visible(app.world(), a));
    for (socket, previous) in [b, c].into_iter().zip(fallback) {
        assert!(!visible(app.world(), socket));
        assert_eq!(local(app.world(), socket), previous);
    }
    let world = app.world_mut().unwrap();
    let replacement = spawn(world, Transform3d::from_xyz(1.0, 2.0, 3.0), None);
    world.get_mut::<BoneSocket>(a).unwrap().target = BoneSocketTarget::Entity(replacement.into());
    tick(&mut app);
    assert!(visible(app.world(), b));
    assert!(visible(app.world(), c));
    assert_position(position(app.world(), c), Vec3::new(1.0, 3.0, 3.0));
}

#[test]
fn resolving_or_removing_a_socket_preserves_a_gameplay_hidden_write() {
    for remove in [false, true] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let socket = world
            .spawn((BoneSocket::default(), Visibility::Visible))
            .id();
        tick(&mut app);
        let world = app.world_mut().unwrap();
        assert_eq!(world.get::<Visibility>(socket), Some(&Visibility::Hidden));
        *world.get_mut::<Visibility>(socket).unwrap() = Visibility::Hidden;
        tick(&mut app);
        let world = app.world_mut().unwrap();
        if remove {
            world.entity_mut(socket).remove::<BoneSocket>();
        } else {
            let bone = spawn(world, Transform3d::from_xyz(1.0, 2.0, 3.0), None);
            world.get_mut::<BoneSocket>(socket).unwrap().target =
                BoneSocketTarget::Entity(bone.into());
        }
        tick(&mut app);
        assert_eq!(
            app.world().get::<Visibility>(socket),
            Some(&Visibility::Hidden)
        );
        assert!(
            !app.world()
                .get::<InheritedVisibility>(socket)
                .unwrap()
                .get()
        );
    }
}

#[test]
fn mixed_socket_ik_dependency_cycles_leave_independent_constraints_runnable() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let aimed = spawn(world, Transform3d::IDENTITY, None);
    let socket = world
        .spawn(BoneSocket::new(BoneSocketTarget::Entity(aimed.into())))
        .id();
    let descendant = spawn(world, Transform3d::from_xyz(1.0, 1.0, 0.0), Some(socket));
    world.entity_mut(aimed).insert(LookAtIk3d {
        target_entity: Some(descendant.into()),
        ..Default::default()
    });
    let independent = world.spawn(LookAtIk3d::new(Vec3::X)).id();
    tick(&mut app);
    assert_eq!(local(app.world(), aimed), Transform3d::IDENTITY);
    assert!(
        !app.world()
            .get::<InheritedVisibility>(socket)
            .unwrap()
            .get()
    );
    assert_position(global(app.world(), independent).forward(), Vec3::X);
    app.world_mut()
        .unwrap()
        .get_mut::<LookAtIk3d>(aimed)
        .unwrap()
        .target_entity = None;
    tick(&mut app);
    assert!(
        app.world()
            .get::<InheritedVisibility>(socket)
            .unwrap()
            .get()
    );
}
