use super::*;
use crate::skeletal_clip::nara_to_afterpose_transform;
use afterpose::{
    BoneId, CoordSystem, Pose, Skeleton, SkeletonBuilder, Transform as AfterTransform,
    constraint::{NodeConstraint, NodeConstraintPlan, apply_node_constraints},
};

pub(super) struct ResolvedNodeConstraint {
    pub(super) source: Entity,
    pub(super) destination: Entity,
    pub(super) kind: crate::NodeConstraintKind3d,
    pub(super) weight: f32,
}

impl ResolvedNodeConstraint {
    pub(super) fn prepare(
        world: &World,
        owner: Entity,
        constraint: NodeConstraint3d,
    ) -> Result<(Self, usize, Vec<Entity>), PoseConstraintStatus> {
        use PoseConstraintStatus::*;
        if !constraint.enabled || constraint.weight <= 0.0 {
            return Err(Disabled);
        }
        if !constraint.weight.is_finite() {
            return Err(InvalidChain);
        }
        let source = constraint
            .source
            .resolve(world, owner)
            .ok_or(UnresolvedTarget)?;
        let destination = constraint
            .destination
            .resolve(world, owner)
            .ok_or(MissingJoint)?;
        if source == destination {
            return Err(InvalidChain);
        }
        if world.get::<Transform>(source).is_none()
            || world.get::<GlobalTransform>(source).is_none()
            || world.get::<Transform>(destination).is_none()
            || world.get::<GlobalTransform>(destination).is_none()
        {
            return Err(MissingJoint);
        }
        let src_path = hierarchy_path(world, source).ok_or(InvalidChain)?;
        let dst_path = hierarchy_path(world, destination).ok_or(InvalidChain)?;
        let depth = dst_path.len();
        let mut inputs = dst_path;
        inputs.extend(src_path);
        Ok((
            Self {
                source,
                destination,
                kind: constraint.kind,
                weight: constraint.weight.clamp(0.0, 1.0),
            },
            depth,
            inputs,
        ))
    }
}

pub(super) struct NodeConstraintRest {
    pub(super) src_path: Vec<Entity>,
    pub(super) dst_path: Vec<Entity>,
    skeleton: Skeleton,
    pose: Pose,
    source: BoneId,
    destination: BoneId,
    plan: Option<(crate::NodeConstraintKind3d, f32, NodeConstraintPlan)>,
}

impl NodeConstraintRest {
    fn new(src_path: Vec<Entity>, dst_path: Vec<Entity>, src: Quat, dst: Quat) -> Option<Self> {
        let mut builder = SkeletonBuilder::new(CoordSystem::RH_Y_UP);
        builder.add_bone(None, AfterTransform::from_rotation(src));
        builder.add_bone(None, AfterTransform::from_rotation(dst));
        let (skeleton, remap) = builder.build().ok()?;
        let pose = Pose::from_rest(&skeleton);
        Some(Self {
            src_path,
            dst_path,
            skeleton,
            pose,
            source: remap.old_to_new[0],
            destination: remap.old_to_new[1],
            plan: None,
        })
    }

    fn evaluate(
        &mut self,
        constraint: &ResolvedNodeConstraint,
        src: AfterTransform,
        dst: AfterTransform,
    ) -> Option<Quat> {
        // Changing weight or kind recompiles the plan without recapturing animated rest rotations.
        if self.plan.as_ref().is_none_or(|(kind, weight, _)| {
            *kind != constraint.kind || *weight != constraint.weight
        }) {
            let plan = NodeConstraintPlan::build(
                &self.skeleton,
                &[NodeConstraint {
                    source: self.source,
                    destination: self.destination,
                    kind: constraint.kind.to_afterpose(),
                    weight: constraint.weight,
                }],
            )
            .ok()?;
            self.plan = Some((constraint.kind, constraint.weight, plan));
        }
        self.pose.set_local(&self.skeleton, self.source, src);
        self.pose.set_local(&self.skeleton, self.destination, dst);
        apply_node_constraints(&self.skeleton, &mut self.pose, &self.plan.as_ref()?.2);
        Some(self.pose.local(self.destination).rotation.normalize())
    }
}

pub(super) fn capture_references(world: &mut World, state: &mut PoseState) {
    if let Some(component) = world.component_id::<NodeConstraint3d>()
        && let Some(removed) = world.removed_components().get(component)
    {
        if state.removed_node_constraint.missed_messages(removed) != 0 {
            state.node_constraint_rests.clear();
        }
        for removal in state.removed_node_constraint.read(removed).cloned() {
            state.node_constraint_rests.remove(&Entity::from(removal));
        }
    }
    state.node_constraint_rests.retain(|&owner, _| {
        world.get::<Disabled>(owner).is_none() && world.get::<NodeConstraint3d>(owner).is_some()
    });
    let mut src_path = Vec::new();
    let mut dst_path = Vec::new();
    for (owner, constraint) in world.query::<(Entity, &NodeConstraint3d)>().iter(world) {
        let Some(source) = constraint.source.resolve(world, owner) else {
            state.node_constraint_rests.remove(&owner);
            continue;
        };
        let Some(destination) = constraint.destination.resolve(world, owner) else {
            state.node_constraint_rests.remove(&owner);
            continue;
        };
        if !hierarchy_into(world, source, &mut src_path)
            || !hierarchy_into(world, destination, &mut dst_path)
        {
            state.node_constraint_rests.remove(&owner);
            continue;
        }
        let (Some(src), Some(dst)) = (
            world.get::<Transform>(source),
            world.get::<Transform>(destination),
        ) else {
            state.node_constraint_rests.remove(&owner);
            continue;
        };
        if state
            .node_constraint_rests
            .get(&owner)
            .is_some_and(|r| r.src_path == src_path && r.dst_path == dst_path)
        {
            continue;
        }
        state.node_constraint_rests.remove(&owner);
        if let Some(rest) = NodeConstraintRest::new(
            src_path.clone(),
            dst_path.clone(),
            src.orientation(),
            dst.orientation(),
        ) {
            state.node_constraint_rests.insert(owner, rest);
        }
    }
}

pub(super) fn solve(
    world: &mut World,
    state: &mut PoseState,
    owner: Entity,
    constraint: &ResolvedNodeConstraint,
) -> Result<(), BevyError> {
    let Some((src_local, _)) = joint(world, constraint.source) else {
        return Ok(());
    };
    let Some((dst_local, _)) = joint(world, constraint.destination) else {
        return Ok(());
    };
    let Some(rest) = state.node_constraint_rests.get_mut(&owner) else {
        return Ok(());
    };
    let dst_parent_f64 = socket::affine_in_path(world, &rest.dst_path[1..]);
    if !dst_parent_f64.is_finite() || dst_parent_f64.matrix3.determinant() == 0.0 {
        return Ok(());
    }
    let src_ws = socket::affine_in_path(world, &rest.src_path).translation;
    let src_rel_f64 = dst_parent_f64.inverse().transform_point3(src_ws);
    if !src_rel_f64.is_finite() {
        return Ok(());
    }
    let src_pos_rel = src_rel_f64.as_vec3();

    let Some(solved) = rest.evaluate(
        constraint,
        AfterTransform::new(src_pos_rel, src_local.orientation(), Vec3::ONE),
        nara_to_afterpose_transform(dst_local),
    ) else {
        return Ok(());
    };
    if solved.is_finite() {
        state.remember_rotation(constraint.destination, dst_local.rotation, solved);
        if dst_local.rotation != solved {
            set_rotation(world, constraint.destination, solved);
            propagate_pose(world, state, constraint.destination)?;
        }
    }
    Ok(())
}
