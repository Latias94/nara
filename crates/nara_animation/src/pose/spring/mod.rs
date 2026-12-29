mod collider;
mod contact;
mod rig;
mod simulation;

use super::{PoseState, SpringBone3d, SpringCollider3d, hierarchy_into, set_rotation, socket};
use collider::ColliderWorld;
use nara_app::VirtualTime;
use nara_core::{Vec2, Vec3};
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
    colliders: &'a [(Entity, ColliderWorld)],
}

#[derive(Default)]
pub(super) struct SpringWork {
    removed_transforms: RemovedComponentReader<nara_scene::spatial::Transform>,
    time: f64,
    removed: RemovedComponentReader<SpringBone3d>,
    histories: EntityHashMap<History>,
    owners: Vec<(Entity, usize)>,
    colliders: Vec<(Entity, ColliderWorld)>,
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

/// Samples Nara's `WorldWind3d` at exact f64 world coordinates with periodic spatial phase
/// wrapping so springs at `1_000_000_000.0` match springs near the origin.
fn sample_world_wind(wind: WorldWind3d, abs_pos: [f64; 3], time: f64) -> Vec3 {
    let dir2 = wind.direction.try_normalize().unwrap_or(Vec2::X);
    let dir = Vec3::new(dir2.x, 0.0, dir2.y);
    let side = Vec3::new(-dir2.y, 0.0, dir2.x);
    let base_speed = wind.speed.max(0.0);

    let scale = f64::from(wind.noise_scale.max(1e-3));
    let phase_x = ((abs_pos[0] / scale).rem_euclid(1.0) * std::f64::consts::TAU) as f32;
    let phase_z = ((abs_pos[2] / scale).rem_euclid(1.0) * std::f64::consts::TAU) as f32;
    let spatial = (phase_x + phase_z * 1.37).sin();

    let gust_freq = f64::from(wind.gust_frequency.max(0.0));
    let gust_phase = ((time * gust_freq).rem_euclid(1.0) * std::f64::consts::TAU) as f32;
    let gust = wind.gust_strength * (0.5 + 0.5 * (gust_phase + spatial).sin());

    let turb = wind.turbulence * (phase_x * 1.7 - phase_z * 2.1 + (time as f32) * 2.3).cos();
    let speed = (base_speed * (1.0 + gust)).max(0.0);
    dir * speed + side * (speed * turb)
}

pub(super) fn solve(
    world: &mut World,
    owners_query: &mut SpringOwners,
    colliders_query: &mut SpringColliders,
    wind_query: &mut SceneWind,
    mut work: Local<SpringWork>,
) {
    let _fp = verim::fp_guard::DeterministicFpGuard::enter();
    let work = &mut *work;
    if let Some(events) = world
        .component_id::<nara_scene::spatial::Transform>()
        .and_then(|id| world.removed_components().get(id))
    {
        if work.removed_transforms.missed_messages(events) != 0 {
            work.histories.clear();
        }
        let removed: EntityHashSet = work
            .removed_transforms
            .read(events)
            .cloned()
            .map(Entity::from)
            .collect();
        if !removed.is_empty() {
            work.histories
                .retain(|_, history| !history.uses_any(&removed));
        }
    }
    // Drop histories for removed SpringBone3d components.
    if let Some(component) = world.component_id::<SpringBone3d>()
        && let Some(removed) = world.removed_components().get(component)
    {
        if work.removed.missed_messages(removed) != 0 {
            work.histories.clear();
        }
        for entity in work.removed.read(removed).cloned() {
            work.histories.remove(&Entity::from(entity));
        }
    }

    let dt = world
        .get_resource::<VirtualTime>()
        .map_or(0.0, |t| t.delta.as_secs_f32())
        .max(0.0);
    work.time += f64::from(dt);
    let sim_time = work.time;

    // Gather WorldWind3d (deterministic lowest Entity if multiple exist).
    let wind = wind_query
        .iter(world)
        .min_by_key(|&(e, _)| e)
        .map(|(_, w)| *w);

    // Gather active SpringBone3d owners sorted by root depth, then Entity.
    work.owners.clear();
    for (owner, spring) in owners_query.iter(world) {
        if !spring.enabled || spring.joints.len() < 2 {
            continue;
        }
        let depth = spring
            .joints
            .first()
            .and_then(|j| j.resolve(world, owner))
            .and_then(|root| {
                work.path.clear();
                super::chain::append_path_with_scratch(world, root, &mut work.path, &mut work.seen)
                    .ok()?;
                Some(work.path.len())
            })
            .unwrap_or(usize::MAX);
        work.owners.push((owner, depth));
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
        .sort_unstable_by_key(|&(owner, depth)| (depth, owner));

    // Gather all world colliders once per frame (sorted by Entity for binary_search).
    work.colliders.clear();
    for (entity, &shape, global) in colliders_query.iter(world) {
        if let Some(origin) = socket::precise_point(world, entity, Vec3::ZERO, &mut work.path)
            && let Some(c) = ColliderWorld::from_world(origin, shape, global)
        {
            work.colliders.push((entity, c));
        }
    }
    work.colliders.sort_unstable_by_key(|&(e, _)| e);

    // Simulate each spring chain and write back rotations (spatial propagation runs
    // in `SpatialSet::SpatialPropagatePose` right after `SecondaryMotion` with zero alloc).
    let frame = Frame {
        dt,
        time: sim_time,
        wind,
        colliders: &work.colliders,
    };

    for &(owner, _) in &work.owners {
        let Some(spring) = world.get::<SpringBone3d>(owner) else {
            continue;
        };
        let history = work.histories.entry(owner).or_default();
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
                pose_state.springs_changed |= base != rot;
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
