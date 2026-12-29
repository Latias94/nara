use super::*;
use crate::skeletal_clip::nara_to_afterpose_transform;
use afterpose::{
    BoneId, CoordSystem, Pose, Radians, Skeleton, SkeletonBuilder,
    hit_reaction::{
        HitImpulse, HitReactionConfig, HitReactionState, apply_hit_impulse, step_hit_reaction,
    },
};
use nara_app::VirtualTime;

/// Parent-before-child joints form a forest. Only roots may have unlisted
/// ancestors: a relay between two listed joints cannot be represented by this rig.
#[derive(PartialEq)]
struct Forest {
    joints: Vec<Entity>,
    parents: Vec<Option<u16>>,
    frames: Vec<Option<Entity>>,
    direct: Vec<Option<Entity>>,
    // Include edges, since reattaching a branch can preserve visit order.
    ancestors: Vec<(Entity, Option<Entity>, bool)>,
}

impl Forest {
    fn resolve(world: &World, owner: Entity, settings: &HitReaction3d) -> Option<Self> {
        let count = settings.joints.len();
        if !settings.enabled
            || count == 0
            || count > chain::MAX_NODES
            || world.get::<Disabled>(owner).is_some()
        {
            return None;
        }
        let mut indices = EntityHashMap::with_capacity(count);
        let mut joints = Vec::with_capacity(count);
        for j in &settings.joints {
            let e = j.resolve(world, owner)?;
            joint(world, e)?;
            if indices.insert(e, joints.len()).is_some() {
                return None;
            }
            joints.push(e);
        }
        let mut parents = Vec::with_capacity(count);
        let mut direct = Vec::with_capacity(count);
        let mut frames = Vec::with_capacity(count);
        let mut ancestors = Vec::new();
        let mut completed = EntityHashMap::default();
        let mut visited = nara_ecs::bevy_ecs::entity::EntityHashSet::default();
        for (i, &e) in joints.iter().enumerate() {
            let mut cursor = world.get::<ChildOf>(e).map(ChildOf::parent);
            direct.push(cursor);
            if let Some(&p) = cursor.and_then(|p| indices.get(&p)) {
                if p >= i {
                    return None;
                }
                parents.push(Some(p as u16));
                frames.push(None);
                continue;
            }
            parents.push(None);
            let start = ancestors.len();
            let mut frame = None;
            while let Some(node) = cursor {
                if let Some(&known) = completed.get(&node) {
                    frame = known;
                    break;
                }
                if ancestors.len() >= chain::MAX_NODES - count
                    || indices.contains_key(&node)
                    || !visited.insert(node)
                {
                    return None;
                }
                let entity = world.get_entity(node).ok()?;
                cursor = entity.get::<ChildOf>().map(ChildOf::parent);
                ancestors.push((node, cursor, entity.contains::<Transform>()));
            }
            // Resolve the nearest published parent once per unique ancestor.
            for &(node, _, has_local) in ancestors[start..].iter().rev() {
                if world.get::<GlobalTransform>(node).is_some() {
                    frame = Some(node);
                } else if has_local {
                    return None;
                }
                completed.insert(node, frame);
            }
            frames.push(frame);
        }
        Some(Self {
            joints,
            parents,
            frames,
            direct,
            ancestors,
        })
    }

    fn parent_frame(&self, world: &World, index: usize) -> Affine3A {
        self.frames[index]
            .and_then(|e| world.get::<GlobalTransform>(e))
            .map_or(Affine3A::IDENTITY, GlobalTransform::affine)
    }
}

pub(super) struct HitReactionEntry {
    forest: Forest,
    config: HitReactionConfig,
    roots: Vec<Entity>,
    joint_indices: EntityHashMap<usize>,
    skeleton: Skeleton,
    ids: Vec<BoneId>,
    state: HitReactionState,
}

impl HitReactionEntry {
    pub(super) fn uses_any(&self, removed: &nara_ecs::bevy_ecs::entity::EntityHashSet) -> bool {
        self.forest.joints.iter().any(|e| removed.contains(e))
            || self.forest.ancestors.iter().any(|a| removed.contains(&a.0))
    }

    fn matches(&self, forest: &Forest, c: &HitReaction3d) -> bool {
        self.forest == *forest
            && self.config.ancestor_weights.as_ref() == c.ancestor_weights
            && self.config.descendant_weights.as_ref() == c.descendant_weights
            && self.config.max_angle.get() == c.max_angle_rad
            && self.config.halflife == c.halflife
    }

    fn build(world: &World, forest: Forest, c: &HitReaction3d) -> Option<Self> {
        let mut builder = SkeletonBuilder::new(CoordSystem::RH_Y_UP);
        let mut roots = Vec::new();
        let mut joint_indices = EntityHashMap::with_capacity(forest.joints.len());
        for (i, &e) in forest.joints.iter().enumerate() {
            let parent = forest.parents[i];
            if parent.is_none() {
                roots.push(e);
            }
            joint_indices.insert(e, i);
            builder.add_bone(
                parent,
                nara_to_afterpose_transform(*world.get::<Transform>(e)?),
            );
        }
        let (skeleton, remap) = builder.build().ok()?;
        let state = HitReactionState::new(&skeleton);
        let config = HitReactionConfig {
            ancestor_weights: c.ancestor_weights.clone().into_boxed_slice(),
            descendant_weights: c.descendant_weights.clone().into_boxed_slice(),
            max_angle: Radians::from_radians(c.max_angle_rad),
            halflife: c.halflife,
        };
        Some(Self {
            forest,
            config,
            roots,
            joint_indices,
            skeleton,
            ids: remap.old_to_new.to_vec(),
            state,
        })
    }
}

pub(super) fn solve_all(world: &mut World) -> Result<(), BevyError> {
    let dt = world
        .get_resource::<VirtualTime>()
        .map_or(0.0, |t| t.delta.as_secs_f32())
        .max(0.0);

    let owners: Vec<_> = query_including_disabled::<Entity, nara_ecs::With<HitReaction3d>>(world)
        .iter(world)
        .collect();

    world.resource_scope(|world, mut pose_state: nara_ecs::Mut<PoseState>| {
        let pose_state = &mut *pose_state;
        if let Some(component) = world.component_id::<HitReaction3d>()
            && let Some(removed) = world.removed_components().get(component)
        {
            if pose_state.removed_hit_reaction.missed_messages(removed) != 0 {
                pose_state.hit_reactions.clear();
            }
            for removal in pose_state.removed_hit_reaction.read(removed).cloned() {
                pose_state.hit_reactions.remove(&Entity::from(removal));
            }
        }
        pose_state.hit_reactions.retain(|&owner, _| {
            world.get::<Disabled>(owner).is_none() && world.get::<HitReaction3d>(owner).is_some()
        });

        for owner in owners {
            // An impulse belongs to this display tick, including invalid or disabled ticks.
            let mut component = world.get_mut::<HitReaction3d>(owner).unwrap();
            let pending = if component.pending_impulses.is_empty() {
                Vec::new()
            } else {
                std::mem::take(&mut component.pending_impulses)
            };
            let component = world.get::<HitReaction3d>(owner).unwrap();
            let Some(forest) = Forest::resolve(world, owner, component) else {
                pose_state.hit_reactions.remove(&owner);
                continue;
            };
            if pose_state
                .hit_reactions
                .get(&owner)
                .is_none_or(|entry| !entry.matches(&forest, component))
            {
                let Some(entry) = HitReactionEntry::build(world, forest, component) else {
                    pose_state.hit_reactions.remove(&owner);
                    continue;
                };
                pose_state.hit_reactions.insert(owner, entry);
            }
            let entry = pose_state.hit_reactions.get_mut(&owner).unwrap();
            let resolved_joints = &entry.forest.joints;
            if pending.is_empty() && !entry.state.is_active() {
                continue;
            }

            let root_parent = entry.forest.parent_frame(world, 0);
            let mut pose = Pose::from_rest(&entry.skeleton);
            pose.set_root(root_parent);
            let mut base_rots = Vec::with_capacity(resolved_joints.len());
            for (idx, (&entity, &bone)) in resolved_joints.iter().zip(&entry.ids).enumerate() {
                let local = *world.get::<Transform>(entity).unwrap();
                base_rots.push(local.rotation);
                if idx > 0 && entry.forest.parents[idx].is_none() {
                    let own_parent = entry.forest.parent_frame(world, idx);
                    let rel = if socket::invertible(root_parent) {
                        root_parent.inverse() * own_parent * local.affine()
                    } else {
                        local.affine()
                    };
                    let tr = Transform::try_from_affine(rel).unwrap_or(local);
                    pose.set_local(&entry.skeleton, bone, nara_to_afterpose_transform(tr));
                } else {
                    pose.set_local(&entry.skeleton, bone, nara_to_afterpose_transform(local));
                }
            }
            pose.refresh_all(&entry.skeleton);

            let cfg = &entry.config;
            for impulse in pending {
                if let Some(target_e) = impulse.bone.resolve(world, owner)
                    && let Some(&pos) = entry.joint_indices.get(&target_e)
                {
                    apply_hit_impulse(
                        &entry.skeleton,
                        &mut pose,
                        cfg,
                        &mut entry.state,
                        HitImpulse {
                            bone: entry.ids[pos],
                            angular_velocity_ws: impulse.angular_velocity_ws,
                        },
                    );
                }
            }

            if step_hit_reaction(&entry.skeleton, &mut pose, cfg, &mut entry.state, dt) {
                let mut changed = false;
                let mut writeback = Vec::with_capacity(resolved_joints.len());
                for (idx, ((&entity, &bone), base)) in resolved_joints
                    .iter()
                    .zip(&entry.ids)
                    .zip(base_rots)
                    .enumerate()
                {
                    let mut solved = pose.local(bone).rotation.normalize();
                    if idx > 0 && entry.forest.parents[idx].is_none() {
                        let own_parent = entry.forest.parent_frame(world, idx);
                        let rp_rot =
                            socket::extract_rotation(root_parent).unwrap_or(Quat::IDENTITY);
                        let op_rot = socket::extract_rotation(own_parent).unwrap_or(Quat::IDENTITY);
                        solved = (op_rot.conjugate() * rp_rot * solved).normalize();
                    }
                    if solved.is_finite() {
                        writeback.push((entity, base, solved));
                    }
                }
                let roots_to_propagate = entry.roots.clone();
                for (entity, base, solved) in writeback {
                    pose_state.remember_rotation(entity, base, solved);
                    if base != solved {
                        set_rotation(world, entity, solved);
                        changed = true;
                    }
                }
                if changed {
                    nara_scene::spatial::propagate_dirty_entities(world, &roots_to_propagate)?;
                }
            }
        }
        Ok(())
    })
}
