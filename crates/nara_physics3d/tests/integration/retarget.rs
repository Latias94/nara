use nara_animation::{
    AnimationRetarget3d, AnimationRetargetMap, AnimationRetargetPlugin, BoneRetargetRule, Easing,
    HumanoidBone, KeyframeValue, MeshSkin3d, PropertyAnimationClip, PropertyKeyframe,
    PropertyPlaybackMode, PropertyTrack,
};
use nara_app::{App, SimClock};
use nara_asset::model::{SkeletonAsset, SkeletonJoint};
use nara_core::{EntityUuid, Vec3};
use nara_ecs::{Entity, World};
use nara_reflect::{ComponentTypeId, Schema};
use nara_scene::spatial::{Spatial3dPlugin, Transform3d};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

const STEP: Duration = Duration::from_millis(16);

fn assert_vec(actual: Vec3, expected: Vec3) {
    assert!(actual.abs_diff_eq(expected, 1e-5), "{actual} != {expected}");
}

fn spawn_skin(world: &mut World, name: &str, rest: Transform3d) -> (Entity, Entity) {
    let joint = world.spawn(rest).id();
    let affine = rest.affine();
    let skeleton = Arc::new(
        SkeletonAsset::new(vec![SkeletonJoint {
            name: name.into(),
            parent: None,
            local_transform: affine,
            inverse_bind: affine.inverse(),
        }])
        .unwrap(),
    );
    let skin = world
        .spawn(MeshSkin3d::new(skeleton, [joint]).unwrap())
        .id();
    (skin, joint)
}

#[test]
fn fixed_animation_retargets_each_tick_and_drives_the_next_physics_step() {
    use std::num::NonZeroU32;

    use nara_animation::{
        AnimationPlayer, AnimationPlugin, AnimationTargetEntities,
        graph::{AnimationGraph, AnimationGraphPlayer, ClipNode},
    };
    use nara_asset::{AssetPlugin, add_asset};
    use nara_physics3d::{
        PhysicalBone3d, PhysicalBoneShape3d, Ragdoll3d, Ragdoll3dPlugin, RagdollBodies3d,
    };
    use nara_physics3d::{Physics3dPlugin, PhysicsWorld3d};

    for graph in [false, true] {
        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            AnimationPlugin,
            Spatial3dPlugin,
            Physics3dPlugin,
            Ragdoll3dPlugin,
            AnimationRetargetPlugin,
        ))
        .unwrap();
        let world = app.world_mut().unwrap();
        let (source, source_bone) = spawn_skin(world, "pelvis", Transform3d::IDENTITY);
        let (target, target_bone) = spawn_skin(world, "hips", Transform3d::IDENTITY);
        let uuid: EntityUuid = "0193f990-1111-7000-8000-000000000002".parse().unwrap();
        let clip = add_asset(
            world,
            PropertyAnimationClip::new(
                STEP * 4,
                PropertyPlaybackMode::Once,
                vec![
                    PropertyTrack::new(
                        Some(uuid),
                        ComponentTypeId::new(Transform3d::COMPONENT_ID),
                        "translation".parse().unwrap(),
                        vec![
                            PropertyKeyframe::new(
                                Duration::ZERO,
                                KeyframeValue::Vec3(Vec3::ZERO),
                                Easing::Linear,
                            ),
                            PropertyKeyframe::new(
                                STEP * 4,
                                KeyframeValue::Vec3(4.0 * Vec3::X),
                                Easing::Linear,
                            ),
                        ],
                    )
                    .unwrap(),
                ],
                vec![],
            )
            .unwrap(),
        )
        .unwrap();
        world
            .entity_mut(source)
            .insert(AnimationTargetEntities::new(BTreeMap::from([(
                uuid,
                source_bone,
            )])));
        if graph {
            let graph = AnimationGraph::new(ClipNode::new(clip).into(), []).unwrap();
            let graph = add_asset(world, graph).unwrap();
            world
                .entity_mut(source)
                .insert(AnimationGraphPlayer::new(graph));
        } else {
            world.entity_mut(source).insert(AnimationPlayer::new(clip));
        }
        world.entity_mut(target).insert((
            AnimationRetarget3d::new(source),
            AnimationRetargetMap {
                rules: vec![BoneRetargetRule::humanoid(
                    HumanoidBone::Hips,
                    "pelvis",
                    "hips",
                )],
                ..Default::default()
            },
            Ragdoll3d::default(),
        ));
        world.entity_mut(target_bone).insert(PhysicalBone3d::new(
            target,
            PhysicalBoneShape3d::Sphere { radius: 0.2 },
        ));

        let proxy_translation = |world: &nara_ecs::World| {
            let body = world
                .resource::<RagdollBodies3d>()
                .body(target_bone)
                .unwrap();
            world
                .resource::<PhysicsWorld3d>()
                .body_pose(body)
                .unwrap()
                .translation
        };
        for (ticks, distance) in [(1, 1.0), (2, 3.0), (1, 4.0)] {
            app.step_fixed_batch(STEP, NonZeroU32::new(ticks).unwrap())
                .unwrap();
            let world = app.world();
            let expected = Vec3::X * distance;
            assert_eq!(
                world.get::<Transform3d>(source_bone).unwrap().translation,
                expected,
                "source sample with graph={graph}"
            );
            assert_vec(
                world.get::<Transform3d>(target_bone).unwrap().translation,
                expected,
            );
            let proxy = proxy_translation(world);
            assert!(
                proxy.abs_diff_eq(Vec3::X * (distance - 1.0), 1e-5),
                "proxy with graph={graph}: {proxy:?}"
            );
        }

        let world = app.world_mut().unwrap();
        if graph {
            let mut player = world.get_mut::<AnimationGraphPlayer>(source).unwrap();
            player.clock = SimClock::Virtual;
            player.restart();
        } else {
            let mut player = world.get_mut::<AnimationPlayer>(source).unwrap();
            player.clock = SimClock::Virtual;
            player.restart();
        }
        world
            .get_mut::<Transform3d>(source_bone)
            .unwrap()
            .translation = Vec3::ZERO;
        app.step_fixed(STEP).unwrap();
        assert_vec(proxy_translation(app.world()), Vec3::X * 4.0);
        assert_vec(
            app.world()
                .get::<Transform3d>(target_bone)
                .unwrap()
                .translation,
            Vec3::X * 4.0,
        );
        app.update_with_delta(STEP).unwrap();
        assert_vec(
            app.world()
                .get::<Transform3d>(target_bone)
                .unwrap()
                .translation,
            Vec3::X,
        );
    }
}
