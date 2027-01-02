use std::{collections::BTreeMap, f32::consts::FRAC_PI_2, sync::Arc, time::Duration};

use nara_animation::{
    Easing, KeyframeValue, PropertyAnimationClip, PropertyKeyframe, PropertyPlaybackMode,
    PropertyTrack, SimClock,
};
use nara_animation::{
    LookAtIk3d, PosePostProcessPlugin,
    retarget::{
        AnimationRetarget3d, AnimationRetargetBindFailed, AnimationRetargetClock,
        AnimationRetargetError, AnimationRetargetMap, AnimationRetargetPlugin,
        AnimationRetargetSource, BoneRetargetRule, HumanoidBone, RetargetRootMotion, RetargetTwist,
        SkeletalAnimationClip,
    },
};
use nara_animation::{MeshSkin3d, ModelInstance3d};
use nara_app::App;
use nara_asset::{
    Assets, allocate_anonymous_handle,
    model::{SkeletonAsset, SkeletonJoint},
};
use nara_core::{Affine3A, EntityUuid, Quat, Vec3};
use nara_ecs::{Entity, Messages, World};
use nara_reflect::{ComponentRegistryPlugin, ComponentTypeId, Schema, component_registry};
use nara_scene::spatial::{ChildOf, GlobalTransform, SpatialPlugin, Transform};

const STEP: Duration = Duration::from_millis(16);

fn joint(name: &str, parent: Option<u32>, local: Transform) -> SkeletonJoint {
    SkeletonJoint {
        name: name.into(),
        parent,
        local_transform: local.affine(),
        inverse_bind: Affine3A::IDENTITY,
    }
}

fn skeleton(joints: Vec<SkeletonJoint>) -> Arc<SkeletonAsset> {
    Arc::new(SkeletonAsset::new(joints).unwrap())
}

fn single_joint(name: &str, local: Transform) -> Arc<SkeletonAsset> {
    skeleton(vec![joint(name, None, local)])
}

fn assert_vec(actual: Vec3, expected: Vec3) {
    assert!(
        actual.abs_diff_eq(expected, 1e-5),
        "{actual:?} != {expected:?}"
    );
}

fn assert_rotation(actual: Quat, expected: Quat) {
    assert!(actual.is_normalized(), "{actual:?}");
    for axis in [Vec3::X, Vec3::Y, Vec3::Z] {
        assert_vec(actual * axis, expected * axis);
    }
}

#[test]
fn named_rules_rebase_a_delta_through_different_local_and_parent_bind_axes() {
    let source_parent = Quat::from_rotation_x(0.4);
    let source_bind = Quat::from_rotation_y(-0.5);
    let target_parent = Quat::from_rotation_z(0.6);
    let target_bind = Quat::from_rotation_x(0.7);
    let source = skeleton(vec![
        joint("shoulder.L", Some(1), Transform::from_rotation(source_bind)),
        joint(
            "source-spine",
            None,
            Transform::from_rotation(source_parent),
        ),
    ]);
    let target = skeleton(vec![
        joint(
            "target-spine",
            None,
            Transform::from_rotation(target_parent),
        ),
        joint(
            "left_upper_arm",
            Some(0),
            Transform::from_rotation(target_bind),
        ),
    ]);
    let map = AnimationRetargetMap {
        rules: vec![BoneRetargetRule::named("shoulder.L", "left_upper_arm")],
        ..Default::default()
    };
    let bound = map.bind(&source, &target).unwrap();
    let untouched = Transform::from_rotation(target_parent).with_translation(Vec3::Y);
    let target_arm = Transform::from_rotation(target_bind)
        .with_translation(2.0 * Vec3::X)
        .with_scale(Vec3::splat(3.0));
    let mut pose = [untouched, target_arm];
    let local_delta = Quat::from_rotation_z(0.9);
    let source_pose = [
        Transform::from_rotation(source_bind * local_delta).with_translation(5.0 * Vec3::Y),
        Transform::from_rotation(source_parent),
    ];
    for channel in 0..3 {
        let mut invalid = pose;
        match channel {
            0 => invalid[1].rotation.x = f32::NAN,
            1 => invalid[1].translation.y = f32::INFINITY,
            _ => invalid[1].scale.z = f32::NEG_INFINITY,
        }
        assert!(matches!(
            bound.retarget_pose(&source_pose, &mut invalid),
            Err(AnimationRetargetError::InvalidPose(1))
        ));
        assert_eq!(invalid[0], untouched);
    }
    bound.retarget_pose(&source_pose, &mut pose).unwrap();

    let source_world_delta =
        source_parent * source_pose[0].rotation * (source_parent * source_bind).conjugate();
    let target_world_delta =
        target_parent * pose[1].rotation * (target_parent * target_bind).conjugate();
    assert_rotation(target_world_delta, source_world_delta);
    assert_eq!(pose[0], untouched);
    assert_eq!(pose[1].translation, target_arm.translation);
    assert_eq!(pose[1].scale, target_arm.scale);

    let first = pose;
    for _ in 0..32 {
        bound.retarget_pose(&source_pose, &mut pose).unwrap();
        assert_eq!(
            pose[1].rotation.to_array().map(f32::to_bits),
            first[1].rotation.to_array().map(f32::to_bits)
        );
    }

    let source_rest = [Transform::from_rotation(source_bind), source_pose[1]];
    bound.retarget_pose(&source_rest, &mut pose).unwrap();
    assert_rotation(pose[1].rotation, target_bind);
}

#[test]
fn humanoid_hips_scale_parent_space_displacement_by_rest_height() {
    let source_parent = Transform::from_translation(Vec3::Y);
    let source_hips = Transform::from_translation(Vec3::Y);
    let target_rotation = Quat::from_rotation_z(FRAC_PI_2);
    let target_parent = source_parent.with_rotation(target_rotation);
    let target_hips = Transform::from_translation(3.0 * Vec3::X);
    let source = skeleton(vec![
        joint("rig", None, source_parent),
        joint("pelvis", Some(0), source_hips),
    ]);
    let target = skeleton(vec![
        joint("Armature", None, target_parent),
        joint("Hips", Some(0), target_hips),
    ]);
    let map = AnimationRetargetMap::from_humanoid(
        &BTreeMap::from([(HumanoidBone::Hips, "pelvis".into())]),
        &BTreeMap::from([(HumanoidBone::Hips, "Hips".into())]),
    );
    let bound = map.bind(&source, &target).unwrap();
    let displacement = Vec3::new(0.25, 0.5, -0.75);
    let mut pose = [target_parent, target_hips];
    let source_pose = [
        source_parent,
        source_hips.with_translation(source_hips.translation + displacement),
    ];
    bound.retarget_pose(&source_pose, &mut pose).unwrap();

    assert_vec(
        target_rotation * (pose[1].translation - target_hips.translation),
        2.0 * displacement,
    );
    assert_eq!(pose[0], target_parent);

    let disabled = AnimationRetargetMap {
        root_motion: RetargetRootMotion::Disabled,
        ..map
    };
    pose[1] = target_hips;
    disabled
        .bind(&source, &target)
        .unwrap()
        .retarget_pose(&source_pose, &mut pose)
        .unwrap();
    assert_eq!(pose[1].translation, target_hips.translation);
}

#[test]
fn named_root_motion_uses_explicit_hip_heights_when_the_pivot_is_on_the_ground() {
    let source = single_joint("source-root", Transform::IDENTITY);
    let target = single_joint("target-root", Transform::IDENTITY);
    let map = AnimationRetargetMap {
        rules: vec![BoneRetargetRule::named("source-root", "target-root")],
        root_motion: RetargetRootMotion::Joint {
            target: "target-root".into(),
            source_hip_height: Some(1.5),
            target_hip_height: Some(2.4),
        },
        ..Default::default()
    };
    let mut pose = [Transform::IDENTITY];
    map.bind(&source, &target)
        .unwrap()
        .retarget_pose(&[Transform::from_xyz(0.0, 1.5, -3.0)], &mut pose)
        .unwrap();
    assert_vec(pose[0].translation, Vec3::new(0.0, 2.4, -4.8));
}

#[test]
fn mask_leaves_target_locals_intact_and_twist_weight_preserves_swing() {
    let rest = Transform::IDENTITY;
    let source = skeleton(vec![joint("arm", None, rest), joint("head", None, rest)]);
    let target = skeleton(vec![joint("limb", None, rest), joint("face", None, rest)]);
    let map = AnimationRetargetMap {
        rules: vec![
            BoneRetargetRule::named("arm", "limb").with_twist(RetargetTwist {
                axis: Vec3::Y,
                weight: 0.5,
            }),
            BoneRetargetRule::named("head", "face"),
        ],
        mask: Some(vec!["limb".into()]),
        ..Default::default()
    };
    let swing = Quat::from_rotation_x(0.7);
    let twist = Quat::from_rotation_y(-1.2);
    let source_pose = [
        Transform::from_rotation(swing * twist),
        Transform::from_rotation(twist),
    ];
    let face = Transform::from_rotation(Quat::from_rotation_z(0.3));
    let mut pose = [rest, face];
    let bound = map.bind(&source, &target).unwrap();
    bound.retarget_pose(&source_pose, &mut pose).unwrap();
    assert_rotation(pose[0].rotation, swing * Quat::from_rotation_y(-0.6));
    assert_eq!(pose[1], face);

    // A half-turn perpendicular to the twist axis has no unique twist. Preserve its swing.
    let half_turn = Quat::from_xyzw(1.0, 0.0, 0.0, 0.0);
    bound
        .retarget_pose(&[Transform::from_rotation(half_turn), rest], &mut pose)
        .unwrap();
    assert_rotation(pose[0].rotation, half_turn);
}

#[test]
fn ambiguous_names_and_invalid_source_poses_are_rejected_before_writes() {
    let rest = Transform::IDENTITY;
    let duplicate = skeleton(vec![joint("arm", None, rest), joint("arm", None, rest)]);
    let target = skeleton(vec![joint("arm", None, rest), joint("head", None, rest)]);
    let map = AnimationRetargetMap {
        rules: vec![
            BoneRetargetRule::named("arm", "arm"),
            BoneRetargetRule::named("head", "head"),
        ],
        ..Default::default()
    };
    assert!(matches!(
        map.bind(&duplicate, &target),
        Err(AnimationRetargetError::AmbiguousJoint { .. })
    ));

    let bound = map.bind(&target, &target).unwrap();
    let mut pose = [rest, rest];
    let invalid = Transform::from_rotation(Quat::from_xyzw(f32::NAN, 0.0, 0.0, 1.0));
    assert!(
        bound
            .retarget_pose(
                &[
                    Transform::from_rotation(Quat::from_rotation_x(0.5)),
                    invalid
                ],
                &mut pose
            )
            .is_err()
    );
    assert_eq!(pose, [rest, rest]);
}

#[test]
fn binding_only_validates_the_active_joint_paths() {
    let rest = Transform::IDENTITY;
    let mut sheared = joint("relay", None, rest);
    sheared.local_transform = Affine3A::from_scale(Vec3::new(2.0, 1.0, 1.0))
        * Affine3A::from_quat(Quat::from_rotation_z(0.5));
    let source = skeleton(vec![
        joint("finger", Some(2), rest),
        joint("arm", None, rest),
        sheared.clone(),
    ]);
    let target = skeleton(vec![
        joint("finger", None, rest),
        joint("arm", None, rest),
        sheared,
    ]);
    let mut map = AnimationRetargetMap {
        rules: vec![
            BoneRetargetRule::named("finger", "finger"),
            BoneRetargetRule::named("arm", "arm"),
        ],
        mask: Some(vec!["arm".into()]),
        ..Default::default()
    };
    let bound = map.bind(&source, &target).unwrap();
    let animated = Transform::from_rotation(Quat::from_rotation_y(0.75));
    let mut output = [rest; 3];
    bound.retarget_pose(&[animated; 3], &mut output).unwrap();
    assert_eq!(output[0], rest);
    assert_rotation(output[1].rotation, animated.rotation);
    assert_eq!(output[2], rest);

    map.mask = None;
    assert!(matches!(
        map.bind(&source, &target),
        Err(AnimationRetargetError::InvalidBind {
            skeleton: "source",
            joint: 2,
        })
    ));
}

#[test]
fn root_motion_uses_unmasked_dependencies_only_when_measuring_hip_height() {
    let mut hips = joint("hips", Some(1), Transform::from_xyz(0.0, 2.0, 0.0));
    hips.local_transform.matrix3.y_axis.x = 0.5;
    let root = joint("root", None, Transform::IDENTITY);
    let source = skeleton(vec![hips, root.clone()]);
    let target = skeleton(vec![
        joint("hips", Some(1), Transform::from_xyz(0.0, 4.0, 0.0)),
        root,
    ]);
    let mut map = AnimationRetargetMap {
        rules: vec![
            BoneRetargetRule::humanoid(HumanoidBone::Hips, "hips", "hips"),
            BoneRetargetRule::named("root", "root"),
        ],
        mask: Some(vec!["root".into()]),
        root_motion: RetargetRootMotion::Joint {
            target: "root".into(),
            source_hip_height: Some(2.0),
            target_hip_height: None,
        },
    };
    let mut pose = [Transform::IDENTITY; 2];
    map.bind(&source, &target)
        .unwrap()
        .retarget_pose(
            &[Transform::IDENTITY, Transform::from_translation(Vec3::X)],
            &mut pose,
        )
        .unwrap();
    assert_vec(pose[1].translation, Vec3::X * 2.0);

    map.root_motion = RetargetRootMotion::Joint {
        target: "root".into(),
        source_hip_height: None,
        target_hip_height: None,
    };
    assert!(matches!(
        map.bind(&source, &target),
        Err(AnimationRetargetError::InvalidBind {
            skeleton: "source",
            joint: 0
        })
    ));
    map.mask = Some(vec![]);
    assert!(map.bind(&source, &target).is_ok());
}

fn spawn_skin(world: &mut World, name: &str, bind: Transform) -> (Entity, Entity) {
    let bone = world.spawn(bind).id();
    let skin = MeshSkin3d::new(single_joint(name, bind), vec![bone]).unwrap();
    (world.spawn(skin).id(), bone)
}

#[test]
fn mirrored_rest_and_motion_preserve_the_target_scale_convention() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AnimationRetargetPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let source_rest = Transform::from_scale(Vec3::new(1.0, -1.0, 1.0));
    let (source, source_bone) = spawn_skin(world, "arm", source_rest);
    let map = AnimationRetargetMap {
        rules: vec![BoneRetargetRule::named("arm", "arm")],
        ..Default::default()
    };
    let target_rest = Transform::from_rotation(Quat::from_rotation_y(0.2));
    let targets = [Vec3::ONE, Vec3::new(1.0, 1.0, -1.0)].map(|scale| {
        let rest = target_rest.with_scale(scale);
        let (target, bone) = spawn_skin(world, "arm", rest);
        world
            .entity_mut(target)
            .insert((map.clone(), AnimationRetarget3d::new(source)));
        (bone, rest)
    });

    for delta in [Quat::IDENTITY, Quat::from_rotation_z(0.6)] {
        let source_pose = source_rest.with_rotation(delta);
        app.world_mut()
            .unwrap()
            .entity_mut(source_bone)
            .insert(source_pose);
        app.update_with_delta(STEP).unwrap();
        for (bone, rest) in targets {
            let written = app.world().get::<Transform>(bone).unwrap();
            assert_eq!(written.scale, rest.scale);
            assert_rotation(written.rotation, delta * rest.rotation);

            let mut detached_pose = [rest];
            map.bind(
                &single_joint("arm", source_rest),
                &single_joint("arm", rest),
            )
            .unwrap()
            .retarget_pose(&[source_pose], &mut detached_pose)
            .unwrap();
            assert_eq!(detached_pose[0].scale, rest.scale);
            assert_rotation(detached_pose[0].rotation, delta * rest.rotation);
        }
    }
}

#[test]
fn bind_failure_reports_the_missing_name_once_per_map_and_skeleton_revision() {
    use nara_ecs::bevy_ecs::message::MessageCursor;

    for shared in [true, false] {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, AnimationRetargetPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let rest = Transform::IDENTITY;
        let (source, source_bone) = spawn_skin(world, "arm", rest);
        let (target, bone) = spawn_skin(world, "limb", rest);
        let animated = Quat::from_rotation_z(0.5);
        world.get_mut::<Transform>(source_bone).unwrap().rotation = animated;
        let map = AnimationRetargetMap {
            rules: vec![BoneRetargetRule::named("arm", "missing")],
            ..Default::default()
        };
        let handle = allocate_anonymous_handle().unwrap();
        let mut driver = AnimationRetarget3d::new(source);
        if shared {
            world
                .resource_mut::<Assets<AnimationRetargetMap>>()
                .insert(handle, map);
            driver.map_asset = Some(handle);
        } else {
            world.entity_mut(target).insert(map);
        }
        world.entity_mut(target).insert(driver);

        let mut cursor = MessageCursor::<AnimationRetargetBindFailed>::default();
        let mut read = |world: &World| {
            cursor
                .read(world.resource::<Messages<AnimationRetargetBindFailed>>())
                .map(|message| (message.driver, message.error.to_string()))
                .collect::<Vec<_>>()
        };
        app.update_with_delta(STEP * 2).unwrap();
        assert_eq!(
            read(app.world()),
            [(
                target,
                "target skeleton has no joint named 'missing'".into()
            )]
        );
        assert_eq!(app.world().get::<Transform>(bone), Some(&rest));
        app.step_fixed(STEP).unwrap();
        app.update_with_delta(STEP).unwrap();
        assert!(read(app.world()).is_empty());

        let world = app.world_mut().unwrap();
        if shared {
            world
                .resource_mut::<Assets<AnimationRetargetMap>>()
                .get_mut(handle)
                .unwrap()
                .rules[0]
                .target = "replacement".into();
        } else {
            world.get_mut::<AnimationRetargetMap>(target).unwrap().rules[0].target =
                "replacement".into();
        }
        app.update_with_delta(STEP).unwrap();
        assert_eq!(
            read(app.world()),
            [(
                target,
                "target skeleton has no joint named 'replacement'".into()
            )]
        );

        let world = app.world_mut().unwrap();
        world
            .entity_mut(source)
            .insert(MeshSkin3d::new(single_joint("other-arm", rest), [source_bone]).unwrap());
        app.update_with_delta(STEP).unwrap();
        assert_eq!(
            read(app.world()),
            [(target, "source skeleton has no joint named 'arm'".into())]
        );

        let world = app.world_mut().unwrap();
        world
            .entity_mut(source)
            .insert(MeshSkin3d::new(single_joint("arm", rest), [source_bone]).unwrap());
        world
            .entity_mut(target)
            .insert(MeshSkin3d::new(single_joint("replacement", rest), [bone]).unwrap());
        app.update_with_delta(STEP).unwrap();
        assert!(read(app.world()).is_empty());
        assert_rotation(
            app.world().get::<Transform>(bone).unwrap().rotation,
            animated,
        );
    }
}

#[test]
fn mapped_joint_uses_fixed_retargeting_only_when_all_its_drivers_are_fixed() {
    use nara_animation::{AnimationPlayer, Tween3d};

    for (player, tween, should_run_fixed) in [
        (None, None, false),
        (None, Some(SimClock::Fixed), true),
        (Some(SimClock::Fixed), None, true),
        (Some(SimClock::Fixed), Some(SimClock::Fixed), true),
        (Some(SimClock::Fixed), Some(SimClock::Virtual), false),
        (Some(SimClock::Virtual), Some(SimClock::Fixed), false),
    ] {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, AnimationRetargetPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let rest = Transform::IDENTITY;
        let (source, source_bone) = spawn_skin(world, "source", rest);
        let (target, target_bone) = spawn_skin(world, "target", rest);
        let rotation = Quat::from_rotation_x(0.75);
        let mut joint = world.entity_mut(source_bone);
        joint.insert(rest.with_rotation(rotation));
        if let Some(clock) = player {
            let mut player = AnimationPlayer::new(allocate_anonymous_handle().unwrap());
            player.clock = clock;
            joint.insert(player);
        }
        if let Some(clock) = tween {
            joint.insert(Tween3d::new(STEP, Easing::Linear).with_clock(clock));
        }
        world.entity_mut(target).insert((
            AnimationRetarget3d::new(source),
            AnimationRetargetMap {
                rules: vec![BoneRetargetRule::named("source", "target")],
                ..Default::default()
            },
        ));

        let target_rotation =
            |app: &App| app.world().get::<Transform>(target_bone).unwrap().rotation;
        app.step_fixed(STEP).unwrap();
        assert_rotation(
            target_rotation(&app),
            if should_run_fixed {
                rotation
            } else {
                Quat::IDENTITY
            },
        );
        app.update_with_delta(STEP).unwrap();
        assert_rotation(target_rotation(&app), rotation);
    }
}

#[test]
fn live_retarget_propagates_before_look_at_and_only_reads_source_animation() {
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        SpatialPlugin,
        PosePostProcessPlugin,
        AnimationRetargetPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let (source, source_bone) = spawn_skin(world, "pelvis", Transform::from_xyz(0.0, 1.0, 0.0));
    let (target, target_bone) = spawn_skin(world, "hips", Transform::from_xyz(0.0, 2.0, 0.0));
    let source_pose =
        Transform::from_xyz(0.5, 1.0, -1.0).with_rotation(Quat::from_rotation_x(0.75));
    world.entity_mut(source_bone).insert(source_pose);
    let map = AnimationRetargetMap {
        rules: vec![BoneRetargetRule::humanoid(
            HumanoidBone::Hips,
            "pelvis",
            "hips",
        )],
        ..Default::default()
    };
    assert_eq!(
        AnimationRetargetMap::decode_postcard(&map.encode_postcard().unwrap()).unwrap(),
        map
    );
    world
        .entity_mut(target)
        .insert((map, AnimationRetarget3d::new(source)));
    let aim = world
        .spawn(LookAtIk3d {
            target_entity: Some(target_bone.into()),
            ..Default::default()
        })
        .id();

    for _ in 0..3 {
        app.update_with_delta(STEP).unwrap();
        let world = app.world();
        let expected = Vec3::new(1.0, 2.0, -2.0);
        assert_eq!(world.get::<Transform>(source_bone), Some(&source_pose));
        assert_vec(
            world
                .get::<GlobalTransform>(target_bone)
                .unwrap()
                .translation(),
            expected,
        );
        assert_rotation(
            world.get::<Transform>(target_bone).unwrap().rotation,
            source_pose.rotation,
        );
        assert_vec(
            world.get::<GlobalTransform>(aim).unwrap().forward(),
            expected.normalize(),
        );
    }
    assert!(
        component_registry(app.world())
            .unwrap()
            .components()
            .iter()
            .any(|schema| schema.id().as_str() == AnimationRetargetMap::COMPONENT_ID)
    );
}

#[test]
fn live_model_retarget_folds_static_relays_in_skeleton_space() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AnimationRetargetPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let model = world
        .spawn(Transform::from_xyz(10.0, 0.0, 0.0).with_rotation(Quat::from_rotation_z(0.5)))
        .id();
    let root = world.spawn((Transform::IDENTITY, ChildOf(model))).id();
    let relay_pose = Transform::from_rotation(Quat::from_rotation_y(FRAC_PI_2));
    let relay = world.spawn((relay_pose, ChildOf(root))).id();
    let source_delta = Quat::from_rotation_x(0.7);
    let source_bone = world
        .spawn((Transform::from_rotation(source_delta), ChildOf(relay)))
        .id();
    let source_skin = world
        .spawn((
            MeshSkin3d::new(
                skeleton(vec![
                    joint("elbow", Some(1), relay_pose),
                    joint("shoulder", None, Transform::IDENTITY),
                ]),
                vec![source_bone, root],
            )
            .unwrap(),
            ChildOf(model),
        ))
        .id();
    world.entity_mut(model).insert(ModelInstance3d::new(
        vec![root],
        vec![root, relay, source_bone],
        vec![source_skin],
        BTreeMap::new(),
        model,
    ));
    let (target, target_bone) = spawn_skin(world, "elbow", Transform::IDENTITY);
    world.entity_mut(target).insert((
        AnimationRetargetMap {
            rules: vec![BoneRetargetRule::named("elbow", "elbow")],
            ..Default::default()
        },
        AnimationRetarget3d::new(model),
    ));

    app.update_with_delta(STEP).unwrap();
    let expected = relay_pose.rotation * source_delta * relay_pose.rotation.conjugate();
    assert_rotation(
        app.world().get::<Transform>(target_bone).unwrap().rotation,
        expected,
    );
}

#[test]
fn models_retarget_distinct_palettes_with_a_shared_joint_and_collapsed_parent() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AnimationRetargetPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let mut spawn_model = || {
        let model = world.spawn(Transform::IDENTITY).id();
        let hips = world
            .spawn((Transform::from_translation(Vec3::Y), ChildOf(model)))
            .id();
        let arm = world
            .spawn((Transform::from_translation(Vec3::X), ChildOf(hips)))
            .id();
        let leg = world
            .spawn((Transform::from_translation(Vec3::NEG_Y), ChildOf(hips)))
            .id();
        let palettes = [
            MeshSkin3d::new(
                single_joint("arm", Transform::from_translation(Vec3::X + Vec3::Y)),
                vec![arm],
            ),
            MeshSkin3d::new(
                skeleton(vec![
                    joint("hips", None, Transform::from_translation(Vec3::Y)),
                    joint("arm", Some(0), Transform::from_translation(Vec3::X)),
                ]),
                vec![hips, arm],
            ),
            MeshSkin3d::new(
                skeleton(vec![
                    joint("leg", Some(1), Transform::from_translation(Vec3::NEG_Y)),
                    joint("hips", None, Transform::from_translation(Vec3::Y)),
                ]),
                vec![leg, hips],
            ),
        ];
        let skins = palettes
            .into_iter()
            .map(|skin| world.spawn((skin.unwrap(), ChildOf(model))).id())
            .collect();
        world.entity_mut(model).insert(ModelInstance3d::new(
            vec![hips],
            vec![hips, arm, leg],
            skins,
            BTreeMap::new(),
            model,
        ));
        (model, [hips, arm, leg])
    };
    let (source, from) = spawn_model();
    let (target, to) = spawn_model();
    let rotations = [
        Quat::from_rotation_y(0.5),
        Quat::from_rotation_x(0.7),
        Quat::from_rotation_z(-0.3),
    ];
    for (entity, rotation) in from.into_iter().zip(rotations) {
        world.get_mut::<Transform>(entity).unwrap().rotation = rotation;
    }
    world.entity_mut(target).insert((
        AnimationRetargetMap {
            rules: ["hips", "arm", "leg"]
                .map(|name| BoneRetargetRule::named(name, name))
                .into(),
            ..Default::default()
        },
        AnimationRetarget3d::new(source),
    ));
    for _ in 0..2 {
        app.update_with_delta(STEP).unwrap();
        for (entity, rotation) in to.into_iter().zip(rotations) {
            assert_rotation(
                app.world().get::<Transform>(entity).unwrap().rotation,
                rotation,
            );
        }
    }
}

#[test]
fn multi_skin_retarget_retries_repaired_hierarchies_and_preserves_local_rest_precision() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AnimationRetargetPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let model = world.spawn(Transform::IDENTITY).id();
    let distant = Transform::from_xyz(33_554_432.0, 0.0, 0.0);
    let local = Transform::from_xyz(1.0, 0.0, 0.0);
    let grandparent = world.spawn((distant, ChildOf(model))).id();
    let parent = world.spawn((local, ChildOf(grandparent))).id();
    let source = world.spawn(local).id();
    let skins = [
        ("root-motion", source, Transform::from_xyz(2.0, 0.0, 0.0)),
        ("parent", parent, local),
    ]
    .map(|(name, leaf, bind)| {
        world
            .spawn((
                MeshSkin3d::new(
                    skeleton(vec![
                        joint("grandparent", None, distant),
                        joint(name, Some(0), bind),
                    ]),
                    vec![grandparent, leaf],
                )
                .unwrap(),
                ChildOf(model),
            ))
            .id()
    });
    world.entity_mut(model).insert(ModelInstance3d::new(
        vec![grandparent],
        vec![grandparent, parent, source],
        skins.into(),
        BTreeMap::new(),
        model,
    ));
    let (target, target_joint) = spawn_skin(world, "root-motion", Transform::IDENTITY);
    world.entity_mut(target).insert((
        AnimationRetargetMap {
            rules: vec![BoneRetargetRule::named("root-motion", "root-motion")],
            root_motion: RetargetRootMotion::Joint {
                target: "root-motion".into(),
                source_hip_height: Some(1.0),
                target_hip_height: Some(1.0),
            },
            ..Default::default()
        },
        AnimationRetarget3d::new(model),
    ));
    let target_x = |app: &App| {
        app.world()
            .get::<Transform>(target_joint)
            .unwrap()
            .translation
            .x
    };
    app.update_with_delta(STEP).unwrap();
    assert_eq!(target_x(&app), 0.0);

    app.world_mut()
        .unwrap()
        .entity_mut(source)
        .insert(ChildOf(parent));
    app.update_with_delta(STEP).unwrap();
    assert_eq!(
        target_x(&app),
        0.0,
        "a stationary joint must not emit root motion"
    );
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(source)
        .unwrap()
        .translation
        .x = 1.5;
    app.update_with_delta(STEP).unwrap();
    assert_eq!(
        target_x(&app),
        0.5,
        "repair must activate the same skin bindings"
    );

    app.world_mut()
        .unwrap()
        .entity_mut(source)
        .insert(ChildOf(grandparent));
    app.update_with_delta(STEP).unwrap();
    assert_eq!(
        target_x(&app),
        -0.5,
        "the cached rig must follow a changed parent"
    );
}

fn rotation_clip() -> PropertyAnimationClip {
    let duration = STEP * 4;
    PropertyAnimationClip::new(
        duration,
        PropertyPlaybackMode::Loop,
        vec![
            PropertyTrack::new(
                None,
                ComponentTypeId::new(Transform::COMPONENT_ID),
                "rotation".parse().unwrap(),
                vec![
                    PropertyKeyframe::new(
                        Duration::ZERO,
                        KeyframeValue::Quat(Quat::IDENTITY),
                        Easing::Linear,
                    ),
                    PropertyKeyframe::new(
                        duration,
                        KeyframeValue::Quat(Quat::from_rotation_y(1.0)),
                        Easing::Linear,
                    ),
                ],
            )
            .unwrap(),
        ],
        vec![],
    )
    .unwrap()
}

fn playing_clip(clock: SimClock) -> (App, Entity, Entity) {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AnimationRetargetPlugin))
        .unwrap();
    let clip = SkeletalAnimationClip::new(
        rotation_clip(),
        single_joint("root", Transform::IDENTITY),
        &[(None, 0)].into(),
    )
    .unwrap();
    let handle = allocate_anonymous_handle().unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<Assets<SkeletalAnimationClip>>()
        .insert(handle, clip);
    let (target, bone) = spawn_skin(world, "root", Transform::IDENTITY);
    world.entity_mut(target).insert((
        AnimationRetarget3d::play_clip(handle),
        AnimationRetargetMap {
            rules: vec![BoneRetargetRule::named("root", "root")],
            ..Default::default()
        },
        AnimationRetargetClock(clock),
    ));

    (app, target, bone)
}

fn fixed_digest_input(app: &App) -> Result<Vec<u8>, nara_app::FixedDigestError> {
    let mut entities = Vec::new();
    app.fixed_checkpoint_entities(&mut entities);
    entities.sort_unstable();
    entities.dedup();
    let mut out = nara_app::FixedBytes::new(&|entity| Some(entity.to_bits()));
    app.encode_fixed_checkpoints(&entities, &mut out);
    out.try_finish()
}

#[test]
fn implicit_fixed_retarget_checkpoints_follow_source_players_and_target_tweens() {
    use nara_animation::{AnimationPlayer, Tween3d};

    for use_player in [true, false] {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, AnimationRetargetPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let rest = Transform::IDENTITY;
        let (source, source_bone) = spawn_skin(world, "source", rest);
        let (owner, target_bone) = spawn_skin(world, "target", rest);
        let pose = Quat::from_rotation_y(0.75);
        world.get_mut::<Transform>(source_bone).unwrap().rotation = pose;
        if use_player {
            let mut player = AnimationPlayer::new(allocate_anonymous_handle().unwrap());
            player.clock = SimClock::Fixed;
            world.entity_mut(source).insert(player);
        } else {
            world
                .entity_mut(target_bone)
                .insert(Tween3d::new(STEP, Easing::Linear).with_clock(SimClock::Fixed));
        }
        let driver = AnimationRetarget3d::new(source);
        let map = AnimationRetargetMap {
            rules: vec![BoneRetargetRule::named("source", "target")],
            ..Default::default()
        };
        world.entity_mut(owner).insert((driver, map.clone()));

        let mut scope = Vec::new();
        app.fixed_checkpoint_entities(&mut scope);
        assert!(
            [owner, source, source_bone, target_bone]
                .iter()
                .all(|entity| scope.contains(entity))
        );
        let expected = fixed_digest_input(&app).unwrap();
        let snapshot = app.capture_fixed_timeline().unwrap();
        app.step_fixed_simulation(STEP).unwrap();
        assert_rotation(
            app.world().get::<Transform>(target_bone).unwrap().rotation,
            pose,
        );

        let world = app.world_mut().unwrap();
        world
            .entity_mut(owner)
            .remove::<(AnimationRetarget3d, AnimationRetargetMap)>();
        world.get_mut::<Transform>(target_bone).unwrap().rotation = Quat::IDENTITY;
        assert_ne!(fixed_digest_input(&app).unwrap(), expected);
        app.restore_fixed_timeline(&snapshot).unwrap();
        assert_eq!(app.world().get::<AnimationRetarget3d>(owner), Some(&driver));
        assert_eq!(app.world().get::<AnimationRetargetMap>(owner), Some(&map));
        assert!(app.world().get::<AnimationRetargetClock>(owner).is_none());
        assert_eq!(fixed_digest_input(&app).unwrap(), expected);
        app.step_fixed_simulation(STEP).unwrap();
        assert_rotation(
            app.world().get::<Transform>(target_bone).unwrap().rotation,
            pose,
        );
    }
}

#[test]
fn rollback_removes_a_late_fixed_writer_and_recovers_a_replaced_virtual_driver() {
    let (mut app, owner, bone) = playing_clip(SimClock::Fixed);
    let world = app.world_mut().unwrap();
    let driver = *world.get::<AnimationRetarget3d>(owner).unwrap();
    let map = world.get::<AnimationRetargetMap>(owner).unwrap().clone();
    let (host, _) = spawn_skin(world, "host", Transform::IDENTITY);
    let host_map = AnimationRetargetMap {
        rules: vec![BoneRetargetRule::named("root", "host")],
        ..Default::default()
    };
    world.entity_mut(host).insert((
        driver,
        host_map.clone(),
        AnimationRetargetClock(SimClock::Virtual),
    ));
    let extra = world.spawn_empty().id();
    let stashed_map = world.spawn(host_map.clone()).id();
    app.step_fixed_simulation(STEP).unwrap();
    let snapshot = app.capture_fixed_timeline().unwrap();
    let digest = fixed_digest_input(&app).unwrap();
    let rotation = |app: &App| app.world().get::<Transform>(bone).unwrap().rotation;
    assert_rotation(rotation(&app), Quat::from_rotation_y(0.25));

    let late_driver = AnimationRetarget3d {
        target: Some(owner.into()),
        ..driver
    };
    for entity in [extra, host, stashed_map] {
        app.world_mut().unwrap().entity_mut(entity).insert((
            late_driver,
            map.clone(),
            AnimationRetargetClock(SimClock::Fixed),
        ));
    }
    app.step_fixed_simulation(STEP).unwrap();
    assert_rotation(rotation(&app), Quat::from_rotation_y(0.25));

    app.restore_fixed_timeline(&snapshot).unwrap();
    for entity in [extra, stashed_map] {
        assert!(app.world().get::<AnimationRetarget3d>(entity).is_none());
        assert!(app.world().get::<AnimationRetargetClock>(entity).is_none());
    }
    assert!(app.world().get::<AnimationRetargetMap>(extra).is_none());
    assert_eq!(
        app.world().get::<AnimationRetargetMap>(stashed_map),
        Some(&host_map)
    );
    assert_eq!(app.world().get::<AnimationRetarget3d>(host), Some(&driver));
    assert_eq!(
        app.world().get::<AnimationRetargetClock>(host),
        Some(&AnimationRetargetClock(SimClock::Virtual))
    );
    assert_eq!(
        app.world().get::<AnimationRetargetMap>(host),
        Some(&host_map)
    );
    assert_eq!(fixed_digest_input(&app).unwrap(), digest);
    app.step_fixed_simulation(STEP).unwrap();
    assert_rotation(rotation(&app), Quat::from_rotation_y(0.5));
}

#[test]
fn skeletal_clip_digest_covers_resolved_bindings_skeleton_and_bind_pose() {
    let (mut app, owner, _) = playing_clip(SimClock::Fixed);
    let rest = Transform::IDENTITY;
    let joints = vec![joint("root", None, rest), joint("child", Some(0), rest)];
    let npan = rotation_clip();
    let palette = skeleton(joints.clone());
    let bind = |palette, joint| {
        SkeletalAnimationClip::new(npan.clone(), palette, &[(None, joint)].into()).unwrap()
    };
    let baseline = bind(palette.clone(), 0);
    let rebound = bind(palette, 1);
    assert_ne!(
        baseline.sample_joint(0, STEP),
        rebound.sample_joint(0, STEP)
    );

    let mut renamed = joints.clone();
    renamed[1].name = "another-child".into();
    let mut rebased = joints;
    rebased[1].local_transform = Transform::from_xyz(0.0, 2.0, 0.0).affine();
    let mut inverse_bind = rebased.clone();
    inverse_bind[1].inverse_bind = Transform::from_xyz(0.0, -2.0, 0.0).affine();
    let mut digest = |asset| {
        let handle = allocate_anonymous_handle().unwrap();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<Assets<SkeletalAnimationClip>>()
            .insert(handle, asset);
        world
            .entity_mut(owner)
            .insert(AnimationRetarget3d::play_clip(handle));
        fixed_digest_input(&app).unwrap()
    };
    let expected = digest(baseline.clone());
    assert_eq!(
        digest(baseline),
        expected,
        "anonymous handle slots must stay out of the digest"
    );
    assert_ne!(digest(rebound), expected);
    assert_ne!(digest(bind(skeleton(renamed), 0)), expected);
    let changed_rest = digest(bind(skeleton(rebased), 0));
    assert_ne!(changed_rest, expected);
    assert_ne!(digest(bind(skeleton(inverse_bind), 0)), changed_rest);
}

#[test]
fn fixed_retarget_digest_reports_nonfinite_twist_weight() {
    let (mut app, owner, _) = playing_clip(SimClock::Fixed);
    let mut map = app
        .world_mut()
        .unwrap()
        .get_mut::<AnimationRetargetMap>(owner)
        .unwrap();
    map.rules[0].twist = Some(RetargetTwist {
        axis: Vec3::Y,
        weight: f32::NAN,
    });
    assert!(matches!(
        fixed_digest_input(&app),
        Err(nara_app::FixedDigestError::NonFinite)
    ));
}

#[test]
fn fixed_retarget_replays_elapsed_pose_and_digest_exactly() {
    let (mut app, owner, bone) = playing_clip(SimClock::Fixed);
    let state = |app: &App| {
        let driver = app.world().get::<AnimationRetarget3d>(owner).unwrap();
        let AnimationRetargetSource::PlayingClip { elapsed, .. } = driver.source else {
            panic!()
        };
        let mut out = nara_app::FixedBytes::new(&|e| Some(e.to_bits()));
        app.encode_fixed_checkpoints(&[owner], &mut out);
        (elapsed, out.finish())
    };
    app.step_fixed_simulation(STEP).unwrap();
    let snapshot = app.capture_fixed_timeline().unwrap();
    let initial = state(&app);
    app.step_fixed_simulation(STEP * 2).unwrap();
    let expected = state(&app);
    let pose = app
        .world()
        .get::<Transform>(bone)
        .unwrap()
        .rotation
        .to_array()
        .map(f32::to_bits);
    assert_eq!(expected.0, STEP * 3);
    assert_ne!(initial.1, expected.1);
    app.restore_fixed_timeline(&snapshot).unwrap();
    assert_eq!(state(&app), initial);
    app.step_fixed_simulation(STEP * 2).unwrap();
    assert_eq!(state(&app), expected);
    assert_eq!(
        app.world()
            .get::<Transform>(bone)
            .unwrap()
            .rotation
            .to_array()
            .map(f32::to_bits),
        pose
    );
}

#[test]
fn playing_clip_advances_and_loops_on_the_selected_clock() {
    for clock in [SimClock::Fixed, SimClock::Virtual, SimClock::Real] {
        let (mut app, _, bone) = playing_clip(clock);
        if clock != SimClock::Fixed {
            app.step_fixed(STEP).unwrap();
            assert_rotation(
                app.world().get::<Transform>(bone).unwrap().rotation,
                Quat::IDENTITY,
            );
        }
        for (delta, phase) in [(STEP, 0.25), (STEP * 2, 0.75), (STEP, 0.0), (STEP, 0.25)] {
            match clock {
                SimClock::Fixed => {
                    app.step_fixed(delta).unwrap();
                }
                SimClock::Virtual | SimClock::Real => {
                    app.update_with_delta(delta).unwrap();
                }
            }
            assert_rotation(
                app.world().get::<Transform>(bone).unwrap().rotation,
                Quat::from_rotation_y(phase),
            );
        }
    }
}

#[test]
fn overlapping_live_input_and_output_palettes_cannot_feed_retargeted_poses_back() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AnimationRetargetPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let (left, left_bone) = spawn_skin(world, "left", Transform::IDENTITY);
    let (right, right_bone) = spawn_skin(world, "right", Transform::IDENTITY);
    let left_pose = Transform::from_rotation(Quat::from_rotation_x(0.5));
    let right_pose = Transform::from_rotation(Quat::from_rotation_y(1.0));
    world.entity_mut(left_bone).insert(left_pose);
    world.entity_mut(right_bone).insert(right_pose);
    for (target, target_name, source, source_name) in [
        (left, "left", right, "right"),
        (right, "right", left, "left"),
    ] {
        world.entity_mut(target).insert((
            AnimationRetargetMap {
                rules: vec![BoneRetargetRule::named(source_name, target_name)],
                ..Default::default()
            },
            AnimationRetarget3d::new(source),
        ));
    }
    world
        .entity_mut(left)
        .insert(AnimationRetargetClock(SimClock::Fixed));
    app.step_fixed(STEP).unwrap();
    assert_eq!(app.world().get::<Transform>(left_bone), Some(&left_pose));
    for _ in 0..8 {
        app.update_with_delta(STEP).unwrap();
        assert_eq!(app.world().get::<Transform>(left_bone), Some(&left_pose));
        assert_eq!(app.world().get::<Transform>(right_bone), Some(&right_pose));
    }
}

#[test]
fn samples_a_cooked_npan_clip_through_a_shared_map_without_source_entities() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AnimationRetargetPlugin))
        .unwrap();
    let uuid: EntityUuid = "0193f990-1111-7000-8000-000000000001".parse().unwrap();
    let half = Duration::from_millis(500);
    let duration = Duration::from_secs(1);
    let start = Transform::from_xyz(0.0, 1.0, 0.0);
    let track = |path: &str, first, last| {
        PropertyTrack::new(
            Some(uuid),
            ComponentTypeId::new(Transform::COMPONENT_ID),
            path.parse().unwrap(),
            vec![
                PropertyKeyframe::new(Duration::ZERO, first, Easing::Linear),
                PropertyKeyframe::new(duration, last, Easing::Linear),
            ],
        )
        .unwrap()
    };
    let clip = PropertyAnimationClip::new(
        duration,
        PropertyPlaybackMode::Once,
        vec![
            track(
                "rotation",
                KeyframeValue::Quat(Quat::IDENTITY),
                KeyframeValue::Quat(Quat::from_rotation_x(1.0)),
            ),
            track(
                "translation",
                KeyframeValue::Vec3(start.translation),
                KeyframeValue::Vec3(Vec3::new(0.0, 1.0, -2.0)),
            ),
            track(
                "translation.x",
                KeyframeValue::F32(0.0),
                KeyframeValue::F32(2.0),
            ),
        ],
        vec![],
    )
    .unwrap();
    let bytes = clip.encode_cooked().unwrap();
    assert_eq!(&bytes[..4], b"NPAN");
    let clip = SkeletalAnimationClip::new(
        PropertyAnimationClip::from_cooked(&bytes).unwrap(),
        single_joint("pelvis", start),
        &BTreeMap::from([(Some(uuid), 0)]),
    )
    .unwrap();
    let map = AnimationRetargetMap {
        rules: vec![BoneRetargetRule::humanoid(
            HumanoidBone::Hips,
            "pelvis",
            "root",
        )],
        ..Default::default()
    };
    let clip_handle = allocate_anonymous_handle().unwrap();
    let map_handle = allocate_anonymous_handle().unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<Assets<SkeletalAnimationClip>>()
        .insert(clip_handle, clip);
    world
        .resource_mut::<Assets<AnimationRetargetMap>>()
        .insert(map_handle, map);
    let (target, bone) = spawn_skin(world, "root", Transform::from_xyz(0.0, 2.0, 0.0));
    world.entity_mut(target).insert(AnimationRetarget3d {
        source: AnimationRetargetSource::Clip {
            clip: clip_handle,
            time: half,
        },
        target: None,
        map_asset: Some(map_handle),
    });

    app.step_fixed(STEP).unwrap();
    assert_vec(
        app.world().get::<Transform>(bone).unwrap().translation,
        Vec3::Y * 2.0,
    );
    app.update_with_delta(STEP).unwrap();
    let result = *app.world().get::<Transform>(bone).unwrap();
    assert_vec(result.translation, Vec3::new(2.0, 2.0, -2.0));
    assert_rotation(result.rotation, Quat::from_rotation_x(0.5));
    app.update_with_delta(STEP).unwrap();
    assert_eq!(app.world().get::<Transform>(bone), Some(&result));

    let world = app.world_mut().unwrap();
    world.get_mut::<AnimationRetarget3d>(target).unwrap().source = AnimationRetargetSource::Clip {
        clip: clip_handle,
        time: duration,
    };
    world
        .resource_mut::<Assets<AnimationRetargetMap>>()
        .get_mut(map_handle)
        .unwrap()
        .mask = Some(Vec::new());
    app.update_with_delta(STEP).unwrap();
    assert_eq!(app.world().get::<Transform>(bone), Some(&result));

    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<AnimationRetargetMap>>()
        .get_mut(map_handle)
        .unwrap()
        .mask = None;
    app.update_with_delta(STEP).unwrap();
    let end = app.world().get::<Transform>(bone).unwrap();
    assert_vec(end.translation, Vec3::new(4.0, 2.0, -4.0));
    assert_rotation(end.rotation, Quat::from_rotation_x(1.0));

    app.world_mut().unwrap().entity_mut(target).insert((
        AnimationRetarget3d {
            source: AnimationRetargetSource::Clip {
                clip: clip_handle,
                time: half,
            },
            target: None,
            map_asset: Some(map_handle),
        },
        AnimationRetargetClock(SimClock::Fixed),
    ));
    app.step_fixed(STEP).unwrap();
    assert_eq!(app.world().get::<Transform>(bone), Some(&result));
}

#[test]
fn live_root_motion_inverts_a_rotated_scaled_target_relay_once() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AnimationRetargetPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let (source, source_bone) = spawn_skin(world, "hips", Transform::IDENTITY);
    let delta = Vec3::new(2., 1., -3.);
    world
        .entity_mut(source_bone)
        .insert(Transform::from_translation(delta));
    let model = world.spawn(Transform::IDENTITY).id();
    let relay =
        Transform::from_rotation(Quat::from_rotation_z(FRAC_PI_2)).with_scale(Vec3::splat(2.));
    let parent = world.spawn((relay, ChildOf(model))).id();
    let hips = world.spawn((Transform::IDENTITY, ChildOf(parent))).id();
    let skin = world
        .spawn((
            MeshSkin3d::new(single_joint("hips", relay), vec![hips]).unwrap(),
            ChildOf(model),
        ))
        .id();
    world.entity_mut(model).insert((
        ModelInstance3d::new(
            vec![parent],
            vec![parent, hips],
            vec![skin],
            BTreeMap::new(),
            model,
        ),
        AnimationRetargetMap {
            rules: vec![BoneRetargetRule::named("hips", "hips")],
            root_motion: RetargetRootMotion::Joint {
                target: "hips".into(),
                source_hip_height: Some(1.),
                target_hip_height: Some(1.),
            },
            ..Default::default()
        },
        AnimationRetarget3d::new(source),
    ));
    app.update_with_delta(STEP).unwrap();
    let local = app.world().get::<Transform>(hips).unwrap();
    assert_vec(relay.affine().transform_point3(local.translation), delta);
}

#[test]
fn o20_9a7_batch_and_live_retarget_match_under_mirrored_scaled_parent_and_negative_scale_twist() {
    use nara_core::Mat3;

    let src_parent_bind = Transform::from_rotation(Quat::from_rotation_x(0.25));
    let src_child_bind =
        Transform::from_xyz(0.0, 1.0, 0.0).with_rotation(Quat::from_rotation_y(-0.3));
    let tgt_parent_bind = Transform::from_rotation(Quat::from_rotation_z(0.2));
    let tgt_child_bind =
        Transform::from_xyz(0.0, 1.5, 0.0).with_rotation(Quat::from_rotation_x(0.35));

    let src_skel = skeleton(vec![
        joint("parent", None, src_parent_bind),
        joint("child", Some(0), src_child_bind),
    ]);
    let tgt_skel = skeleton(vec![
        joint("parent", None, tgt_parent_bind),
        joint("child", Some(0), tgt_child_bind),
    ]);

    let map = AnimationRetargetMap {
        rules: vec![
            BoneRetargetRule::named("parent", "parent"),
            BoneRetargetRule::named("child", "child").with_twist(RetargetTwist {
                axis: Vec3::Y,
                weight: 0.5,
            }),
        ],
        ..Default::default()
    };
    let bound = map.bind(&src_skel, &tgt_skel).unwrap();
    let mut session = bound.session().unwrap();

    // 1. Negative joint scale (1, -1, 1) relative to positive bind scale (1, 1, 1) with
    // RetargetTwist { weight: 0.5 } must NOT introduce a 90-degree sign-flip twist at rest!
    let neg_child_scale = Vec3::new(1.0, -1.0, 1.0);
    let rest_src = [src_parent_bind, src_child_bind];
    let mut rest_tgt = [tgt_parent_bind, tgt_child_bind.with_scale(neg_child_scale)];
    bound.retarget_pose(&rest_src, &mut rest_tgt).unwrap();
    let expected_linear = Mat3::from_quat(tgt_child_bind.rotation);
    let actual_linear =
        Mat3::from_quat(rest_tgt[1].rotation) * Mat3::from_diagonal(neg_child_scale);
    // X and Y columns match bind axes (reflection assigned to X in Gram-Schmidt, wait: det=-1 -> X flipped, Y & Z preserved!).
    assert_vec(actual_linear.y_axis, expected_linear.y_axis);
    assert_vec(actual_linear.z_axis, expected_linear.z_axis);

    // 2. Full parity between BoundAnimationRetargetMap::retarget_pose, RetargetSession::retarget_pose,
    // and live ECS AnimationRetarget3d under mirrored non-uniform target parent scale + negative
    // target child scale + RetargetTwist { weight: 0.5 }.
    let mirrored_parent_scale = Vec3::new(-2.0, 1.5, 1.0);
    let anim_src = [
        src_parent_bind
            .with_rotation((src_parent_bind.rotation * Quat::from_rotation_y(0.45)).normalize()),
        src_child_bind.with_rotation(
            (src_child_bind.rotation * Quat::from_rotation_x(0.5) * Quat::from_rotation_y(-0.8))
                .normalize(),
        ),
    ];
    let initial_tgt = [
        tgt_parent_bind.with_scale(mirrored_parent_scale),
        tgt_child_bind.with_scale(neg_child_scale),
    ];

    let mut batch_pose = initial_tgt;
    bound.retarget_pose(&anim_src, &mut batch_pose).unwrap();

    let mut session_pose = initial_tgt;
    session.retarget_pose(&anim_src, &mut session_pose).unwrap();

    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AnimationRetargetPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let s_parent = world.spawn(anim_src[0]).id();
    let s_child = world.spawn((anim_src[1], ChildOf(s_parent))).id();
    let source = world
        .spawn(MeshSkin3d::new(src_skel, vec![s_parent, s_child]).unwrap())
        .id();

    let t_parent = world.spawn(initial_tgt[0]).id();
    let t_child = world.spawn((initial_tgt[1], ChildOf(t_parent))).id();
    let target = world
        .spawn((
            MeshSkin3d::new(tgt_skel, vec![t_parent, t_child]).unwrap(),
            map,
            AnimationRetarget3d::new(source),
        ))
        .id();
    let _ = target;

    app.update_with_delta(STEP).unwrap();
    let live_parent = *app.world().get::<Transform>(t_parent).unwrap();
    let live_child = *app.world().get::<Transform>(t_child).unwrap();

    for (idx, (batch, sess, live)) in [
        (batch_pose[0], session_pose[0], live_parent),
        (batch_pose[1], session_pose[1], live_child),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(batch.scale, live.scale, "joint {idx} scale mismatch");
        assert_eq!(sess.scale, live.scale, "joint {idx} session scale mismatch");
        assert_rotation(batch.rotation, live.rotation);
        assert_rotation(sess.rotation, live.rotation);
        assert_eq!(
            batch.rotation.to_array().map(f32::to_bits),
            live.rotation.to_array().map(f32::to_bits),
            "joint {idx} batch vs live rotation must match bit-for-bit"
        );
        assert_eq!(
            sess.rotation.to_array().map(f32::to_bits),
            live.rotation.to_array().map(f32::to_bits),
            "joint {idx} session vs live rotation must match bit-for-bit"
        );
    }
}

#[test]
fn o20_9fix_degenerate_parent_scale_fails_closed_instead_of_identity() {
    use nara_animation::retarget3d::RetargetFrame;

    let src_skel = skeleton(vec![
        joint("parent", None, Transform::IDENTITY),
        joint("child", Some(0), Transform::from_xyz(0.0, 1.0, 0.0)),
    ]);
    let tgt_skel = skeleton(vec![
        joint("parent", None, Transform::IDENTITY),
        joint("child", Some(0), Transform::from_xyz(0.0, 1.0, 0.0)),
    ]);
    let map = AnimationRetargetMap {
        rules: vec![BoneRetargetRule::named("child", "child")],
        ..Default::default()
    };
    let bound = map.bind(&src_skel, &tgt_skel).unwrap();

    for (parent_scale, src_rot) in [
        (Vec3::new(1e-39, 1.0, 1.0), Quat::from_rotation_z(0.6)),
        (Vec3::new(1e-39, 1.0, 1.0), Quat::from_rotation_x(0.6)),
        (Vec3::new(1e-10, 1.0, 1.0), Quat::from_rotation_z(0.6)),
    ] {
        let initial_child =
            Transform::from_xyz(0.0, 1.0, 0.0).with_rotation(Quat::from_rotation_y(0.4));
        let source_pose = [
            Transform::IDENTITY,
            Transform::from_xyz(0.0, 1.0, 0.0).with_rotation(src_rot),
        ];
        let mut target_pose = [Transform::from_scale(parent_scale), initial_child];
        let err = bound.retarget_pose(&source_pose, &mut target_pose);
        assert!(
            matches!(err, Err(AnimationRetargetError::InvalidPose(1))),
            "degenerate parent scale {parent_scale:?} must fail closed with InvalidPose, got {err:?} (child rot={:?})",
            target_pose[1].rotation
        );
        assert_eq!(
            target_pose[1], initial_child,
            "failed retarget_pose must leave target pose intact rather than writing Quat::IDENTITY"
        );

        let degenerate_frame = RetargetFrame::IDENTITY
            .with_parent(Transform::from_scale(parent_scale))
            .unwrap();
        assert!(
            bound.bones()[0]
                .retarget_local(
                    source_pose[1],
                    RetargetFrame::IDENTITY,
                    initial_child,
                    degenerate_frame,
                )
                .is_none(),
            "retarget_local must return None for degenerate target_frame scale {parent_scale:?}"
        );
    }
}

#[test]
fn o20_9fix_masked_hip_height_path_does_not_leak_into_runtime_reads() {
    // Independent roots: Hips (height 2.0 vs 4.0 -> 2x ratio) and WeaponRoot (masked allowlist).
    let src_skel = skeleton(vec![
        joint("Hips", None, Transform::from_xyz(0.0, 2.0, 0.0)),
        joint("WeaponRoot", None, Transform::IDENTITY),
    ]);
    let tgt_skel = skeleton(vec![
        joint("Hips", None, Transform::from_xyz(0.0, 4.0, 0.0)),
        joint("WeaponRoot", None, Transform::IDENTITY),
    ]);
    let weapon_map = AnimationRetargetMap {
        rules: vec![
            BoneRetargetRule::humanoid(HumanoidBone::Hips, "Hips", "Hips"),
            BoneRetargetRule::named("WeaponRoot", "WeaponRoot"),
        ],
        mask: Some(vec!["WeaponRoot".into()]),
        root_motion: RetargetRootMotion::Joint {
            target: "WeaponRoot".into(),
            source_hip_height: None,
            target_hip_height: None,
        },
    };
    let bound = weapon_map.bind(&src_skel, &tgt_skel).unwrap();

    // 1. Batch `retarget_pose`: non-finite masked-out Hips must NOT fail runtime retargeting!
    let poison = Transform::from_xyz(f32::NAN, f32::INFINITY, 0.0);
    let anim_weapon =
        Transform::from_xyz(1.0, 0.5, -0.25).with_rotation(Quat::from_rotation_y(0.7));
    let src_pose = [poison, anim_weapon];
    let mut tgt_pose = [poison, Transform::IDENTITY];
    bound.retarget_pose(&src_pose, &mut tgt_pose).unwrap();
    assert_vec(tgt_pose[1].translation, anim_weapon.translation * 2.0);
    assert_rotation(tgt_pose[1].rotation, anim_weapon.rotation);
    assert!(tgt_pose[0].translation.x.is_nan());

    // 2. Live ECS: another driver writing `source.Hips` must NOT cause a false read-write conflict
    // with `weapon_map` (which only reads/writes `WeaponRoot`), AND missing/non-finite `Hips`
    // must NOT prevent `weapon_map` from retargeting `WeaponRoot`.
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AnimationRetargetPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();

    let (third_src, third_hips) = spawn_skin(world, "Hips", Transform::from_xyz(0.0, 2.0, 0.0));
    world.get_mut::<Transform>(third_hips).unwrap().rotation = Quat::from_rotation_x(0.4);

    let src_hips = world.spawn(Transform::from_xyz(0.0, 2.0, 0.0)).id();
    let src_weapon = world.spawn(anim_weapon).id();
    let src_rig = world
        .spawn((
            MeshSkin3d::new(Arc::clone(&src_skel), vec![src_hips, src_weapon]).unwrap(),
            // Driver A writes `src_hips` from `third_src`.
            AnimationRetargetMap {
                rules: vec![BoneRetargetRule::named("Hips", "Hips")],
                root_motion: RetargetRootMotion::Disabled,
                ..Default::default()
            },
            AnimationRetarget3d::new(third_src),
        ))
        .id();

    let tgt_hips = world.spawn(Transform::from_xyz(0.0, 4.0, 0.0)).id();
    let tgt_weapon = world.spawn(Transform::IDENTITY).id();
    world.spawn((
        MeshSkin3d::new(Arc::clone(&tgt_skel), vec![tgt_hips, tgt_weapon]).unwrap(),
        // Driver B reads `src_rig` with `mask = Some(["WeaponRoot"])` (Hips is bind-only!).
        weapon_map,
        AnimationRetarget3d::new(src_rig),
    ));

    app.update_with_delta(STEP).unwrap();
    assert_rotation(
        app.world().get::<Transform>(src_hips).unwrap().rotation,
        Quat::from_rotation_x(0.4),
    );
    let out_weapon = *app.world().get::<Transform>(tgt_weapon).unwrap();
    assert_vec(out_weapon.translation, anim_weapon.translation * 2.0);
    assert_rotation(out_weapon.rotation, anim_weapon.rotation);

    // Removing `Transform` from `src_hips` and poisoning `tgt_hips` must still let `WeaponRoot`
    // retarget cleanly on the next frame!
    let next_weapon =
        Transform::from_xyz(-0.5, 1.0, 2.0).with_rotation(Quat::from_rotation_z(-0.5));
    {
        let world = app.world_mut().unwrap();
        world.entity_mut(src_rig).remove::<AnimationRetarget3d>();
        world.entity_mut(src_hips).remove::<Transform>();
        *world.get_mut::<Transform>(tgt_hips).unwrap() = poison;
        *world.get_mut::<Transform>(src_weapon).unwrap() = next_weapon;
    }
    app.update_with_delta(STEP).unwrap();
    let out_weapon2 = *app.world().get::<Transform>(tgt_weapon).unwrap();
    assert_vec(out_weapon2.translation, next_weapon.translation * 2.0);
    assert_rotation(out_weapon2.rotation, next_weapon.rotation);
}
