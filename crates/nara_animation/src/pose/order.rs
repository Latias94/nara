use std::collections::{BTreeMap, BTreeSet};

use nara_ecs::{Disabled as DisabledEntity, Entity, World, query_including_disabled};
use nara_scene::spatial::{GlobalTransform, Transform};

use super::afterpose_bridge::{fabrik, motion_warp, node_constraint, two_bone};
use super::{
    BoneSocket, FabrikIk3d, IkPole3d, LookAtIk3d, MotionWarp3d, NodeConstraint3d,
    PoseConstraintStatus, TwoBoneIk3d, hierarchy_path, joint, socket,
};

pub(super) enum Operation {
    LookAt(LookAtIk3d),
    TwoBone(two_bone::ResolvedTwoBone),
    Fabrik(fabrik::ResolvedFabrik),
    NodeConstraint(node_constraint::ResolvedNodeConstraint),
    MotionWarp(motion_warp::ResolvedMotionWarp),
    Socket(Option<Entity>),
}

impl Operation {
    const fn kind_rank(&self) -> u8 {
        match self {
            Self::Socket(_) => 0,
            Self::LookAt(_) => 1,
            Self::TwoBone(_) => 2,
            Self::Fabrik(_) => 3,
            Self::NodeConstraint(_) => 4,
            Self::MotionWarp(_) => 5,
        }
    }

    fn writes(&self, owner: Entity) -> Vec<Entity> {
        match self {
            Self::LookAt(_) | Self::Socket(_) => vec![owner],
            Self::TwoBone(solver) => {
                let mut out = vec![solver.root, solver.mid];
                if solver.align_tip_rotation.is_some() {
                    out.push(solver.tip);
                }
                out
            }
            Self::Fabrik(solver) => solver.rotating_joints().to_vec(),
            Self::NodeConstraint(constraint) => vec![constraint.destination],
            Self::MotionWarp(warp) => warp.writes(),
        }
    }
}

pub(super) struct PreparedOperation {
    pub(super) entity: Entity,
    pub(super) operation: Operation,
    pub(super) socket_dependencies: Vec<Entity>,
    pub(super) cyclic: bool,
}

impl PreparedOperation {
    pub(super) fn ready(&self, sockets: &socket::SocketPoses) -> bool {
        !self.cyclic
            && self
                .socket_dependencies
                .iter()
                .all(|&entity| sockets.resolved(entity))
    }
}

struct Candidate {
    entity: Entity,
    depth: usize,
    operation: Operation,
    inputs: Vec<Entity>,
}

pub(super) type Statuses = BTreeMap<Entity, PoseConstraintStatus>;

pub(super) fn report(statuses: &mut Statuses, entity: Entity, status: PoseConstraintStatus) {
    statuses
        .entry(entity)
        .and_modify(|prior| {
            if *prior == PoseConstraintStatus::Ready {
                *prior = status;
            }
        })
        .or_insert(status);
}

pub(super) fn prepare(world: &mut World) -> (Vec<PreparedOperation>, Statuses) {
    use PoseConstraintStatus::*;
    let mut statuses = Statuses::new();
    type Constraint = nara_ecs::Or<(
        nara_ecs::With<BoneSocket>,
        nara_ecs::With<LookAtIk3d>,
        nara_ecs::With<TwoBoneIk3d>,
        nara_ecs::With<FabrikIk3d>,
        nara_ecs::With<NodeConstraint3d>,
        nara_ecs::With<MotionWarp3d>,
    )>;
    for entity in
        query_including_disabled::<Entity, (Constraint, nara_ecs::With<DisabledEntity>)>(world)
            .iter(world)
    {
        statuses.insert(entity, Disabled);
    }
    let mut candidates = Vec::new();
    let mut socket_entities = BTreeSet::new();
    for (entity, socket) in world
        .query_filtered::<(Entity, &BoneSocket), nara_ecs::Without<DisabledEntity>>()
        .iter(world)
    {
        let path = hierarchy_path(world, entity);
        let joint = path
            .as_ref()
            .and_then(|_| socket::resolve_target(world, entity, socket));
        let depth = path.as_ref().map_or(usize::MAX, Vec::len);
        let mut inputs = path.unwrap_or_default();
        let joint = joint.filter(|&joint| {
            let Some(joint_path) = hierarchy_path(world, joint) else {
                return false;
            };
            if joint_path.contains(&entity) {
                return false;
            }
            inputs.extend(joint_path);
            true
        });
        let status = match (joint, depth) {
            (Some(_), _) => Ready,
            (None, usize::MAX) => InvalidChain,
            _ => UnresolvedTarget,
        };
        report(&mut statuses, entity, status);
        candidates.push(Candidate {
            entity,
            depth,
            operation: Operation::Socket(joint),
            inputs,
        });
        socket_entities.insert(entity);
    }
    for (entity, &solver) in world.query::<(Entity, &LookAtIk3d)>().iter(world) {
        let assemble = || {
            if !solver.enabled || solver.weight <= 0.0 {
                return Err(Disabled);
            }
            if world.get::<Transform>(entity).is_none()
                || world.get::<GlobalTransform>(entity).is_none()
            {
                return Err(MissingJoint);
            }
            if !solver.weight.is_finite() || joint(world, entity).is_none() {
                return Err(InvalidChain);
            }
            let mut inputs = hierarchy_path(world, entity).ok_or(InvalidChain)?;
            let depth = inputs.len();
            if let Some(target) = solver.target_entity {
                let target = target.resolve(world, entity).ok_or(UnresolvedTarget)?;
                add_input(world, &mut inputs, Some(target));
            }
            Ok(Candidate {
                entity,
                depth,
                operation: Operation::LookAt(solver),
                inputs,
            })
        };
        admit(&mut candidates, &mut statuses, entity, assemble());
    }
    for (entity, &solver) in world.query::<(Entity, &TwoBoneIk3d)>().iter(world) {
        let assemble = || {
            if !solver.enabled || solver.weight <= 0.0 {
                return Err(Disabled);
            }
            if !solver.weight.is_finite() {
                return Err(InvalidChain);
            }
            let solver = two_bone::ResolvedTwoBone::resolve(world, entity, solver)?;
            if [solver.root, solver.mid, solver.tip]
                .into_iter()
                .any(|joint| {
                    world.get::<Transform>(joint).is_none()
                        || world.get::<GlobalTransform>(joint).is_none()
                })
            {
                return Err(MissingJoint);
            }
            let (depth, mut inputs) =
                two_bone::validate_chain(world, &solver).ok_or(InvalidChain)?;
            add_input(world, &mut inputs, solver.target_entity);
            if let Some(IkPole3d::Entity(pole)) = solver.pole {
                add_input(world, &mut inputs, pole.resolve(world, entity));
            }
            Ok(Candidate {
                entity,
                depth,
                operation: Operation::TwoBone(solver),
                inputs,
            })
        };
        admit(&mut candidates, &mut statuses, entity, assemble());
    }
    for (entity, settings) in world.query::<(Entity, &FabrikIk3d)>().iter(world) {
        let assemble = || {
            let (solver, depth, mut inputs) =
                fabrik::ResolvedFabrik::prepare(world, entity, settings)?;
            add_input(world, &mut inputs, solver.target_entity);
            add_input(world, &mut inputs, solver.pole_entity);
            Ok(Candidate {
                entity,
                depth,
                operation: Operation::Fabrik(solver),
                inputs,
            })
        };
        admit(&mut candidates, &mut statuses, entity, assemble());
    }
    for (entity, &constraint) in world.query::<(Entity, &NodeConstraint3d)>().iter(world) {
        let assemble = || {
            let (resolved, depth, inputs) =
                node_constraint::ResolvedNodeConstraint::prepare(world, entity, constraint)?;
            Ok(Candidate {
                entity,
                depth,
                operation: Operation::NodeConstraint(resolved),
                inputs,
            })
        };
        admit(&mut candidates, &mut statuses, entity, assemble());
    }
    for (entity, warp) in world.query::<(Entity, &MotionWarp3d)>().iter(world) {
        let assemble = || {
            let (resolved, depth, inputs) =
                motion_warp::ResolvedMotionWarp::prepare(world, entity, warp)?;
            Ok(Candidate {
                entity,
                depth,
                operation: Operation::MotionWarp(resolved),
                inputs,
            })
        };
        admit(&mut candidates, &mut statuses, entity, assemble());
    }

    // Resolve write ownership before data dependencies. A shallower chain keeps its joints even
    // if a target dependency moves it later in the execution order.
    candidates.sort_unstable_by_key(|candidate| {
        (
            candidate.depth,
            candidate.entity,
            candidate.operation.kind_rank(),
        )
    });
    let mut producers = BTreeMap::new();
    let mut accepted = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let writes = candidate.operation.writes(candidate.entity);
        if !matches!(candidate.operation, Operation::Socket(_))
            && writes
                .iter()
                .any(|joint| socket_entities.contains(joint) || producers.contains_key(joint))
        {
            report(&mut statuses, candidate.entity, WriteConflict);
            continue;
        }
        for joint in writes {
            producers.insert(joint, accepted.len());
        }
        accepted.push(candidate);
    }

    let mut dependents = vec![Vec::new(); accepted.len()];
    let mut indegrees = Vec::with_capacity(accepted.len());
    let mut prepared = Vec::with_capacity(accepted.len());
    for (index, candidate) in accepted.into_iter().enumerate() {
        let prerequisites: BTreeSet<_> = candidate
            .inputs
            .iter()
            .filter_map(|input| producers.get(input).copied())
            .filter(|&producer| producer != index)
            .collect();
        let socket_dependencies = candidate
            .inputs
            .into_iter()
            .filter(|entity| {
                socket_entities.contains(entity) && producers.get(entity) != Some(&index)
            })
            .collect();
        for &producer in &prerequisites {
            dependents[producer].push(index);
        }
        indegrees.push(prerequisites.len());
        prepared.push(Some(PreparedOperation {
            entity: candidate.entity,
            operation: candidate.operation,
            socket_dependencies,
            cyclic: false,
        }));
    }
    // Kahn's algorithm uses the sorted candidate indices as the depth/entity tie-breaker.
    let mut ready: BTreeSet<_> = indegrees
        .iter()
        .enumerate()
        .filter_map(|(index, &degree)| (degree == 0).then_some(index))
        .collect();
    let mut ordered = Vec::with_capacity(prepared.len());
    while let Some(index) = ready.pop_first() {
        ordered.extend(prepared[index].take());
        for &dependent in &dependents[index] {
            indegrees[dependent] -= 1;
            if indegrees[dependent] == 0 {
                ready.insert(dependent);
            }
        }
    }
    // A dependency cycle invalidates the cycle and its consumers for this frame. Other poses
    // still run, and unresolved sockets use their normal visibility policy.
    ordered.extend(prepared.into_iter().flatten().map(|mut operation| {
        operation.cyclic = true;
        statuses.insert(operation.entity, DependencyCycle);
        operation
    }));
    (ordered, statuses)
}

fn admit(
    candidates: &mut Vec<Candidate>,
    statuses: &mut Statuses,
    entity: Entity,
    candidate: Result<Candidate, PoseConstraintStatus>,
) {
    match candidate {
        Ok(candidate) => {
            report(statuses, entity, PoseConstraintStatus::Ready);
            candidates.push(candidate);
        }
        Err(status) => report(statuses, entity, status),
    }
}

fn add_input(world: &World, inputs: &mut Vec<Entity>, entity: Option<Entity>) {
    if let Some(entity) = entity
        && let Some(path) = hierarchy_path(world, entity)
    {
        inputs.extend(path);
    }
}
