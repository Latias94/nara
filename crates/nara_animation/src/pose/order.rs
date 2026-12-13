use std::collections::{BTreeMap, BTreeSet};

use nara_ecs::{Entity, World};

use super::{
    BoneSocket, FabrikIk3d, IkPole3d, LookAtIk3d, TwoBoneIk3d, fabrik, hierarchy_path, joint,
    socket, two_bone,
};

pub(super) enum Operation {
    LookAt(LookAtIk3d),
    TwoBone(two_bone::ResolvedTwoBone),
    Fabrik(fabrik::ResolvedFabrik),
    Socket(Option<Entity>),
}

impl Operation {
    fn writes(&self, owner: Entity) -> impl Iterator<Item = Entity> + '_ {
        let (fixed, chain) = match self {
            Self::LookAt(_) | Self::Socket(_) => ([Some(owner), None, None], &[][..]),
            Self::TwoBone(solver) => (
                [
                    Some(solver.root),
                    Some(solver.mid),
                    solver.align_tip_rotation.map(|_| solver.tip),
                ],
                &[][..],
            ),
            Self::Fabrik(solver) => ([None; 3], solver.rotating_joints()),
        };
        fixed.into_iter().flatten().chain(chain.iter().copied())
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

pub(super) fn prepare(world: &mut World) -> Vec<PreparedOperation> {
    let mut candidates = Vec::new();
    let mut socket_entities = BTreeSet::new();
    for (entity, socket) in world.query::<(Entity, &BoneSocket)>().iter(world) {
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
        candidates.push(Candidate {
            entity,
            depth,
            operation: Operation::Socket(joint),
            inputs,
        });
        socket_entities.insert(entity);
    }
    for (entity, &solver) in world.query::<(Entity, &LookAtIk3d)>().iter(world) {
        if solver.enabled
            && solver.weight.is_finite()
            && solver.weight > 0.0
            && joint(world, entity).is_some()
            && let Some(mut inputs) = hierarchy_path(world, entity)
        {
            let depth = inputs.len();
            if let Some(target) = solver.target_entity {
                let Some(target) = target.resolve(world, entity) else {
                    continue;
                };
                add_input(world, &mut inputs, Some(target));
            }
            candidates.push(Candidate {
                entity,
                depth,
                operation: Operation::LookAt(solver),
                inputs,
            });
        }
    }
    for (entity, &solver) in world.query::<(Entity, &TwoBoneIk3d)>().iter(world) {
        if solver.enabled
            && solver.weight.is_finite()
            && solver.weight > 0.0
            && let Some(solver) = two_bone::ResolvedTwoBone::resolve(world, entity, solver)
            && let Some((depth, mut inputs)) = two_bone::validate_chain(world, &solver)
        {
            add_input(world, &mut inputs, solver.target_entity);
            if let Some(IkPole3d::Entity(pole)) = solver.pole {
                add_input(world, &mut inputs, pole.resolve(world, entity));
            }
            candidates.push(Candidate {
                entity,
                depth,
                operation: Operation::TwoBone(solver),
                inputs,
            });
        }
    }
    for (entity, settings) in world.query::<(Entity, &FabrikIk3d)>().iter(world) {
        if let Some((solver, depth, mut inputs)) =
            fabrik::ResolvedFabrik::prepare(world, entity, settings)
        {
            add_input(world, &mut inputs, solver.target_entity);
            add_input(world, &mut inputs, solver.pole_entity);
            candidates.push(Candidate {
                entity,
                depth,
                operation: Operation::Fabrik(solver),
                inputs,
            });
        }
    }
    // Resolve write ownership before data dependencies. A shallower chain keeps its joints even
    // if a target dependency moves it later in the execution order.
    candidates.sort_by_key(|candidate| (candidate.depth, candidate.entity));
    let mut producers = BTreeMap::new();
    let mut accepted = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if !matches!(candidate.operation, Operation::Socket(_))
            && candidate
                .operation
                .writes(candidate.entity)
                .any(|joint| socket_entities.contains(&joint) || producers.contains_key(&joint))
        {
            continue;
        }
        for joint in candidate.operation.writes(candidate.entity) {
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
        operation
    }));
    ordered
}

fn add_input(world: &World, inputs: &mut Vec<Entity>, entity: Option<Entity>) {
    if let Some(entity) = entity
        && let Some(path) = hierarchy_path(world, entity)
    {
        inputs.extend(path);
    }
}
