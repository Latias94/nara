use nara_ecs::{Disabled, Schedule};

use super::*;

#[derive(Component)]
struct SuspendedBone;

#[test]
fn ragdoll_rebases_world_history_without_shifting_disabled_children_local_poses() {
    let mut world = World::new();
    world.register_disabling_component::<SuspendedBone>();
    let root = world
        .spawn((Transform::IDENTITY, SuspendedBone, Disabled))
        .id();
    let relay = world.spawn((ChildOf(root), SuspendedBone)).id();
    let child = world.spawn((Transform::IDENTITY, ChildOf(relay))).id();
    let disabled_child = world
        .spawn((Transform::IDENTITY, ChildOf(relay), SuspendedBone))
        .id();
    let delta = Vec3::new(4096.0, 2048.0, -1024.0);
    let animated = AnimatedPose {
        root: delta,
        offset: Vec3::ONE,
        rotation: Quat::IDENTITY,
    };
    let velocity = Velocity3d {
        linear: Vec3::X,
        angular: Vec3::Z,
    };
    let bones = [root, child, disabled_child]
        .into_iter()
        .map(|bone| {
            let anchor = if bone == root { delta } else { Vec3::ZERO };
            (
                bone,
                BoneProxy {
                    entity: world.spawn_empty().id(),
                    owner: root,
                    animated,
                    discontinuity: 7,
                    kinematic_velocity: Some(velocity),
                    auto_joint: None,
                    damping: None,
                    material: None,
                    saved: Some(SavedPose {
                        base: Transform::from_translation(anchor + Vec3::Y),
                        output: Transform::from_translation(anchor + Vec3::Z),
                    }),
                },
            )
        })
        .collect();
    world.insert_resource(RagdollBodies3d { bones });
    world.init_resource::<WorldOriginRebasePoses3d>();
    world.insert_resource(WorldOriginRebaseEvent {
        delta,
        accumulated_offset: delta.to_array().map(f64::from),
        generation: 1,
    });

    let mut rebase = Schedule::new(WorldOriginRebase);
    rebase.add_systems(rebase_ragdoll);
    rebase.run(&mut world);

    for proxy in world.resource::<RagdollBodies3d>().bones.values() {
        assert_eq!(proxy.animated.body_pose().translation, Vec3::ONE);
        let saved = proxy.saved.unwrap();
        assert_eq!(saved.base, Transform::from_translation(Vec3::Y));
        assert_eq!(saved.output, Transform::from_translation(Vec3::Z));
        assert_eq!(proxy.kinematic_velocity, Some(velocity));
        assert_eq!(proxy.discontinuity, 7);
    }
}
