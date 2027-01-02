mod auto_bind;
mod wind_volume;
pub use auto_bind::{
    AutoColliderRule, AutoSpringBindError, AutoSpringBindReport, AutoSpringRule, AutoSpringRuleSet,
    build_spring_rig_from_joints,
};
pub use wind_volume::{LocalWindKind, LocalWindVolume3d, sample_combined_wind};
mod collider;
mod contact;
mod rig;
mod simulation;

use super::{PoseState, SpringBone3d, SpringCollider3d, hierarchy_into, set_rotation, socket};
use crate::{TimeScaleBank, TimeScaleChannel, time_scale::playback_channel};
use collider::ColliderWorld;
use nara_app::VirtualTime;
use nara_core::Vec3;
use nara_ecs::{
    Disabled, Entity, Local, QueryState, World,
    bevy_ecs::{
        entity::{EntityHashMap, EntityHashSet},
        lifecycle::RemovedComponentReader,
    },
};
use nara_scene::{WorldWind3d, spatial::GlobalTransform};
use rig::{ChainWork, History};
use simulation::simulate;
use std::collections::BTreeSet;

#[cfg(test)]
use {
    afterpose::spring_bone::{ColliderShape, ExternalSpringCollider},
    collider::resolve_external_colliders,
    contact::{enforce_cone_and_contact, min_collider_clearance, unit_angle_between},
    nara_core::{Affine3A, Quat},
    nara_scene::spatial::{ChildOf, Transform},
    std::f32::consts::{FRAC_PI_2, PI},
};

#[derive(Clone, Copy)]
struct Frame<'a> {
    dt: f32,
    time: f64,
    wind: Option<WorldWind3d>,
    volumes: &'a [(Entity, bool, LocalWindVolume3d)],
    colliders: &'a [(Entity, ColliderWorld)],
    collider_index: &'a EntityHashMap<usize>,
}

#[derive(Default)]
pub(super) struct SpringWork {
    removed_transforms: RemovedComponentReader<nara_scene::spatial::Transform>,
    time: f64,
    removed: RemovedComponentReader<SpringBone3d>,
    histories: EntityHashMap<History>,
    owners: Vec<(Entity, usize, f32)>,
    volumes: Vec<(Entity, bool, LocalWindVolume3d)>,
    colliders: Vec<(Entity, ColliderWorld)>,
    collider_index: EntityHashMap<usize>,
    path: Vec<Entity>,
    seen: EntityHashSet,
    chain: ChainWork,
}

pub(super) type SpringOwners = QueryState<(Entity, &'static SpringBone3d)>;
pub(super) type SpringColliders =
    QueryState<(Entity, &'static SpringCollider3d, &'static GlobalTransform)>;
pub(super) type SceneWind = QueryState<(Entity, &'static WorldWind3d)>;

pub(super) fn collect_socket_dependencies(world: &mut World, sockets: &mut BTreeSet<Entity>) {
    let mut path = Vec::new();
    for (owner, spring) in world.query::<(Entity, &SpringBone3d)>().iter(world) {
        if !spring.enabled {
            continue;
        }
        if let Some(root) = spring.joints.first().and_then(|j| j.resolve(world, owner))
            && hierarchy_into(world, root, &mut path)
        {
            for &entity in &path {
                if socket::owns_pose(world, entity) {
                    sockets.insert(entity);
                }
            }
        }
        for collider_ref in &spring.colliders {
            if let Some(collider) = collider_ref.resolve(world, owner)
                && hierarchy_into(world, collider, &mut path)
            {
                for &entity in &path {
                    if socket::owns_pose(world, entity) {
                        sockets.insert(entity);
                    }
                }
            }
        }
    }
    for (collider, _) in world.query::<(Entity, &SpringCollider3d)>().iter(world) {
        if hierarchy_into(world, collider, &mut path) {
            for &entity in &path {
                if socket::owns_pose(world, entity) {
                    sockets.insert(entity);
                }
            }
        }
    }
}

pub(super) fn solve(
    world: &mut World,
    owners_query: &mut SpringOwners,
    colliders_query: &mut SpringColliders,
    wind_query: &mut SceneWind,
    volume_query: &mut QueryState<(Entity, &'static LocalWindVolume3d)>,
    mut work: Local<SpringWork>,
) {
    let _fp = verim::fp_guard::DeterministicFpGuard::enter();
    let work = &mut *work;
    let mut removed = EntityHashSet::default();
    if crate::drain_removed(world, &mut work.removed_transforms, |entity| {
        removed.insert(entity);
    }) {
        work.histories.clear();
    } else if !removed.is_empty() {
        work.histories
            .retain(|_, history| !history.uses_any(&removed));
    }
    if crate::drain_removed(world, &mut work.removed, |entity| {
        work.histories.remove(&entity);
    }) {
        work.histories.clear();
    }

    let dt = world
        .get_resource::<VirtualTime>()
        .map_or(0.0, |t| t.delta.as_secs_f32())
        .max(0.0);
    let bank = world.get_resource::<TimeScaleBank>();
    let world_scale = bank.map_or(1.0, |bank| bank.scale(TimeScaleChannel::World, None));
    work.time += f64::from(dt) * f64::from(world_scale);
    let sim_time = work.time;

    // Gather WorldWind3d (deterministic lowest Entity if multiple exist).
    let wind = WorldWind3d::select(wind_query.iter(world));

    // Gather active SpringBone3d owners sorted by root depth, then Entity.
    work.owners.clear();
    for (owner, spring) in owners_query.iter(world) {
        if !spring.enabled || spring.joints.len() < 2 {
            continue;
        }
        work.path.clear();
        let depth = spring
            .joints
            .first()
            .and_then(|j| j.resolve(world, owner))
            .and_then(|root| {
                super::chain::append_path_with_scratch(world, root, &mut work.path, &mut work.seen)
                    .ok()?;
                Some(work.path.len())
            })
            .unwrap_or(usize::MAX);
        // An owner can live on the joint, elsewhere under the actor, or on a separate
        // driver. Resolve all applicable scopes together so priority still wins.
        let scale = bank.map_or(1.0, |bank| {
            let owner_path = &mut work.chain.path;
            owner_path.clear();
            if !work.path.contains(&owner) && !hierarchy_into(world, owner, owner_path) {
                owner_path.clear();
                owner_path.push(owner);
            }
            bank.scale_for(playback_channel(world, owner), |e| {
                work.path.contains(&e) || owner_path.contains(&e)
            })
        });
        work.owners.push((owner, depth, scale));
    }
    // Clear history when a spring is removed, disabled, or invalid (< 2 joints) so
    // re-enabling starts cleanly without inheriting stale momentum.
    work.histories.retain(|&owner, _| {
        world.get::<Disabled>(owner).is_none()
            && world
                .get::<SpringBone3d>(owner)
                .is_some_and(|spring| spring.enabled && spring.joints.len() >= 2)
    });

    if work.owners.is_empty() {
        return;
    }
    work.owners
        .sort_unstable_by_key(|&(owner, depth, _)| (depth, crate::animation_order(world, owner)));

    work.volumes.clear();
    work.volumes.extend(
        volume_query
            .iter(world)
            .filter(|(_, v)| v.enabled)
            .map(|(e, v)| (e, nara_scene::spatial::is_origin_exempt(world, e), *v)),
    );
    work.volumes
        .sort_unstable_by_key(|&(e, _, _)| crate::animation_order(world, e));

    // Gather all world colliders once per frame (sorted by authored EntityIdentity for determinism).
    work.colliders.clear();
    for (entity, &shape, global) in colliders_query.iter(world) {
        if let Some(origin) = socket::precise_point(world, entity, Vec3::ZERO, &mut work.path)
            && let Some(c) = ColliderWorld::from_world(origin, shape, global)
        {
            work.colliders.push((entity, c));
        }
    }
    work.colliders
        .sort_unstable_by_key(|&(e, _)| crate::animation_order(world, e));
    work.collider_index.clear();
    work.collider_index.reserve(work.colliders.len());
    for (idx, &(entity, _)) in work.colliders.iter().enumerate() {
        work.collider_index.insert(entity, idx);
    }

    // Simulate each spring chain and write back rotations (spatial propagation runs
    // in `SpatialSet::SpatialPropagatePose` right after `SecondaryMotion` with zero alloc).
    let frame = Frame {
        dt,
        time: sim_time,
        wind,
        volumes: &work.volumes,
        colliders: &work.colliders,
        collider_index: &work.collider_index,
    };

    for &(owner, _, scale) in &work.owners {
        let Some(spring) = world.get::<SpringBone3d>(owner) else {
            continue;
        };
        let history = work.histories.entry(owner).or_default();
        let mut frame = frame;
        frame.dt = (dt * scale).min(f32::MAX);
        if simulate(world, owner, spring, frame, history, &mut work.chain).is_none() {
            work.histories.remove(&owner);
            continue;
        }
        {
            let mut pose_state = world.resource_mut::<PoseState>();
            for ((&entity, local), &rot) in work
                .chain
                .joints
                .iter()
                .zip(work.chain.locals.iter())
                .zip(work.chain.rotations.iter())
            {
                let base = local.rotation;
                pose_state.secondary_motion_changed |= base != rot;
                pose_state.remember_rotation(entity, base, rot);
            }
        }
        for (&entity, &rot) in work.chain.joints.iter().zip(work.chain.rotations.iter()) {
            set_rotation(world, entity, rot);
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/pose/spring_allocations.rs"]
pub(super) mod allocation_tests;

#[cfg(test)]
#[path = "../../../tests/unit/pose/spring_regressions.rs"]
mod spring_regression_tests;
