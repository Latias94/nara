use super::*;
use nara_app::VirtualTime;
use nara_scene::spatial::{propagate_spatial, register_spatial};
use spring::allocation_tests::allocated_bytes;
use std::time::Duration;

fn path(world: &mut World, n: usize) -> Vec<Entity> {
    let mut nodes = Vec::with_capacity(n);
    for _ in 0..n {
        let mut e = world.spawn((Transform::IDENTITY, GlobalTransform::IDENTITY));
        if let Some(&parent) = nodes.last() {
            e.insert(ChildOf(parent));
        }
        nodes.push(e.id());
    }
    nodes
}

#[test]
fn direct_and_relay_preparation_has_one_dependency_per_node_and_linear_allocations() {
    let mut world = World::new();
    let nodes = path(&mut world, 32767);
    let owner = world.spawn_empty().id();
    for stride in [1, 2] {
        let mut prior = 0;
        for count in [1024, 4096, 16384] {
            let depth = 1 + (count - 1) * stride;
            let joints = nodes[..depth]
                .iter()
                .step_by(stride)
                .copied()
                .collect::<Vec<_>>();
            let fabrik = FabrikIk3d::new(joints.iter().copied(), Vec3::X);
            let warp = MotionWarp3d::orientation(joints[0], joints[1..].iter().copied(), 1.);
            chain::PARENT_READS.set(0);
            let bytes = allocated_bytes(|| {
                let (_, d, inputs) =
                    fabrik::ResolvedFabrik::prepare(&world, owner, &fabrik).unwrap();
                assert_eq!(d, 1);
                assert!(inputs.iter().rev().eq(&nodes[..depth]));
                let (w, d, inputs) =
                    motion_warp::ResolvedMotionWarp::prepare(&world, owner, &warp).unwrap();
                assert_eq!(d, 1);
                assert!(inputs.iter().rev().eq(&nodes[..depth]));
                assert_eq!(w.writes(), joints);
            });
            assert_eq!(chain::PARENT_READS.get(), 2 * depth);
            assert!(
                bytes > 0 && bytes < 512 * depth,
                "{bytes} bytes at depth {depth}"
            );
            if prior > 0 {
                assert!(bytes <= prior * 5, "{prior} -> {bytes} bytes");
            }
            prior = bytes;
        }
    }
}

#[test]
fn joint_order_duplicates_cycles_and_total_budget_are_checked_before_solving() {
    let mut world = World::new();
    world.init_resource::<PoseState>();
    let nodes = path(&mut world, chain::MAX_NODES + 1);
    let [a, b, c] = [nodes[0], nodes[1], nodes[2]];
    let tip = *nodes.last().unwrap();
    for bad in [&[a, b, b, c][..], &[b, a, c], &[a, tip]] {
        assert!(chain::ResolvedChain::resolve(&world, bad, false).is_err());
    }
    assert!(chain::append_path(&world, tip, &mut Vec::new()).is_err());
    let owner = world.spawn(HitReaction3d::new([tip])).id();
    hit_reaction::solve_all(&mut world).unwrap();
    assert!(
        !world
            .resource::<PoseState>()
            .hit_reactions
            .contains_key(&owner)
    );
    world.entity_mut(a).insert(ChildOf(b));
    assert!(chain::ResolvedChain::resolve(&world, &[b, c], false).is_err());
    assert!(
        two_bone::ResolvedTwoBone::resolve(&world, owner, TwoBoneIk3d::new(a, b, c, Vec3::X))
            .is_err()
    );
    world.entity_mut(a).remove::<ChildOf>();
}

#[test]
fn hit_cycle_evicts_cached_forest_discards_impulses_and_recovers() {
    let mut world = World::new();
    register_spatial(&mut world);
    world.init_resource::<PoseState>();
    world.insert_resource(VirtualTime {
        delta: Duration::from_millis(16),
        ..Default::default()
    });
    let a = world.spawn(Transform::IDENTITY).id();
    let b = world.spawn((Transform::IDENTITY, ChildOf(a))).id();
    let c = world.spawn((Transform::IDENTITY, ChildOf(b))).id();
    let owner = world.spawn(HitReaction3d::new([c])).id();
    let cached = |w: &World| w.resource::<PoseState>().hit_reactions.contains_key(&owner);
    let impulse = |w: &mut World| {
        w.get_mut::<HitReaction3d>(owner)
            .unwrap()
            .apply_impulse(c, 10. * Vec3::Z)
    };
    world.run_system_cached(propagate_spatial).unwrap();
    hit_reaction::solve_all(&mut world).unwrap();
    assert!(cached(&world));
    world.entity_mut(a).insert(ChildOf(b));
    impulse(&mut world);
    hit_reaction::solve_all(&mut world).unwrap();
    assert!(!cached(&world));
    world.entity_mut(a).remove::<ChildOf>();
    hit_reaction::solve_all(&mut world).unwrap();
    assert!(cached(&world));
    assert_eq!(world.get::<Transform>(c).unwrap().rotation, Quat::IDENTITY);
    for disable_entity in [false, true] {
        if disable_entity {
            world.entity_mut(owner).insert(Disabled);
        } else {
            world.get_mut::<HitReaction3d>(owner).unwrap().enabled = false;
        }
        impulse(&mut world);
        hit_reaction::solve_all(&mut world).unwrap();
        assert!(!cached(&world));
        assert!(
            world
                .get::<HitReaction3d>(owner)
                .unwrap()
                .pending_impulses
                .is_empty()
        );
        world.entity_mut(owner).remove::<Disabled>();
        world.get_mut::<HitReaction3d>(owner).unwrap().enabled = true;
    }
    impulse(&mut world);
    hit_reaction::solve_all(&mut world).unwrap();
    assert_ne!(world.get::<Transform>(c).unwrap().rotation, Quat::IDENTITY);
    restore_procedural_pose(&mut world);
    // C still has the same direct parent, but the reference above B changed.
    let d = world.spawn(Transform::IDENTITY).id();
    world.entity_mut(b).insert(ChildOf(d));
    world.run_system_cached(propagate_spatial).unwrap();
    hit_reaction::solve_all(&mut world).unwrap();
    assert!(cached(&world));
    assert_eq!(world.get::<Transform>(c).unwrap().rotation, Quat::IDENTITY);
}

#[test]
fn hit_forest_accepts_multiple_branching_roots_and_rejects_skipped_parents() {
    let mut world = World::new();
    world.init_resource::<PoseState>();
    let nodes = path(&mut world, 4);
    let [a, b, c, d] = [nodes[0], nodes[1], nodes[2], nodes[3]];
    let other = world
        .spawn((Transform::IDENTITY, GlobalTransform::IDENTITY, ChildOf(a)))
        .id();
    let sibling = world
        .spawn((Transform::IDENTITY, GlobalTransform::IDENTITY, ChildOf(b)))
        .id();
    let owner = world.spawn_empty().id();
    for (joints, valid) in [
        (vec![b, c, sibling, d, other], true),
        (vec![c, b], false),
        (vec![b, c, b], false),
        (vec![b, d], false),
    ] {
        world.entity_mut(owner).insert(HitReaction3d::new(joints));
        hit_reaction::solve_all(&mut world).unwrap();
        assert_eq!(
            world
                .resource::<PoseState>()
                .hit_reactions
                .contains_key(&owner),
            valid
        );
    }
}

#[test]
fn warp_owner_and_pelvis_share_their_reference_ancestors_once() {
    let mut world = World::new();
    let nodes = path(&mut world, 6);
    let owner = world
        .spawn((
            Transform::IDENTITY,
            GlobalTransform::IDENTITY,
            ChildOf(nodes[1]),
        ))
        .id();
    let mut warp = MotionWarp3d::orientation(nodes[3], [nodes[5]], 1.);
    warp.warp_root = true;
    let (_, depth, inputs) =
        motion_warp::ResolvedMotionWarp::prepare(&world, owner, &warp).unwrap();
    assert_eq!(depth, 3);
    assert_eq!(inputs.len(), 7);
    assert_eq!(inputs.last(), Some(&owner));
}
