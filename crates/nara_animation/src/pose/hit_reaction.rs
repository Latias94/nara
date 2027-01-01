use super::*;
use crate::skeletal_clip::nara_to_afterpose_transform;
use afterpose::{
    BoneId, CoordSystem, Pose, Radians, Skeleton, SkeletonBuilder,
    hit_reaction::{
        HitImpulse, HitReactionConfig, HitReactionState, apply_hit_impulse, step_hit_reaction,
    },
};
use nara_app::VirtualTime;
use nara_ecs::DetectChangesMut;

pub(super) fn collect_socket_dependencies(world: &mut World, sockets: &mut BTreeSet<Entity>) {
    let mut visited = nara_ecs::bevy_ecs::entity::EntityHashSet::default();
    for (owner, reaction) in world.query::<(Entity, &HitReaction3d)>().iter(world) {
        if !reaction.enabled || reaction.joints.len() > chain::MAX_NODES {
            continue;
        }
        // A forest can have several roots. Walk each shared ancestor just once.
        for joint in &reaction.joints {
            let mut cursor = joint.resolve(world, owner);
            while let Some(entity) = cursor {
                if !visited.insert(entity) {
                    break;
                }
                if socket::owns_pose(world, entity) {
                    sockets.insert(entity);
                }
                cursor = world.get::<ChildOf>(entity).map(ChildOf::parent);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct HitScratch {
    owners: Vec<Entity>,
    resolution: ForestScratch,
    pending: Vec<crate::HitImpulse3d>,
    base_rots: Vec<Quat>,
    writeback: Vec<(Entity, Quat, Quat)>,
}

/// Parent-before-child joints form a forest. Only roots may have unlisted
/// ancestors: a relay between two listed joints cannot be represented by this rig.
#[derive(Default, PartialEq)]
struct Forest {
    joints: Vec<Entity>,
    parents: Vec<Option<u16>>,
    frames: Vec<Option<Entity>>,
    direct: Vec<Option<Entity>>,
    // Include edges, since reattaching a branch can preserve visit order.
    ancestors: Vec<(Entity, Option<Entity>, bool)>,
}

#[derive(Default)]
struct ForestScratch {
    forest: Forest,
    indices: EntityHashMap<usize>,
    completed: EntityHashMap<Option<Entity>>,
    visited: nara_ecs::bevy_ecs::entity::EntityHashSet,
}

impl ForestScratch {
    fn resolve(&mut self, world: &World, owner: Entity, settings: &HitReaction3d) -> Option<()> {
        let count = settings.joints.len();
        if !settings.enabled
            || !settings.max_angle_rad.is_finite()
            || !settings.halflife.is_finite()
            || settings.halflife <= 0.0
            || !settings
                .ancestor_weights
                .iter()
                .chain(&settings.descendant_weights)
                .all(|w| w.is_finite())
            || count == 0
            || count > chain::MAX_NODES
            || world.get::<Disabled>(owner).is_some()
        {
            return None;
        }
        let Self {
            forest,
            indices,
            completed,
            visited,
        } = self;
        let Forest {
            joints,
            parents,
            direct,
            frames,
            ancestors,
        } = forest;
        indices.clear();
        completed.clear();
        visited.clear();
        joints.clear();
        parents.clear();
        direct.clear();
        frames.clear();
        ancestors.clear();
        for j in &settings.joints {
            let e = j.resolve(world, owner)?;
            joint(world, e)?;
            if indices.insert(e, joints.len()).is_some() {
                return None;
            }
            joints.push(e);
        }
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
        Some(())
    }
}

impl Forest {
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
    pose: Pose,
}

impl HitReactionEntry {
    pub(super) fn uses_any(&self, removed: &nara_ecs::bevy_ecs::entity::EntityHashSet) -> bool {
        self.forest.joints.iter().any(|e| removed.contains(e))
            || self.forest.ancestors.iter().any(|a| removed.contains(&a.0))
    }

    fn matches(&self, forest: &Forest, c: &HitReaction3d) -> bool {
        let same = |a: &[f32], b: &[f32]| {
            a.iter()
                .map(|v| v.to_bits())
                .eq(b.iter().map(|v| v.to_bits()))
        };
        self.forest == *forest
            && same(&self.config.ancestor_weights, &c.ancestor_weights)
            && same(&self.config.descendant_weights, &c.descendant_weights)
            && self.config.max_angle.get().to_bits() == c.max_angle_rad.to_bits()
            && self.config.halflife.to_bits() == c.halflife.to_bits()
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
            pose: Pose::from_rest(&skeleton),
            skeleton,
            ids: remap.old_to_new.to_vec(),
            state,
        })
    }
}

pub(super) fn solve_all(world: &mut World) -> Result<(), BevyError> {
    let mut work = std::mem::take(&mut world.resource_mut::<PoseState>().hit_work);
    let result = solve(world, &mut work);
    world.resource_mut::<PoseState>().hit_work = work;
    result
}

fn solve(world: &mut World, work: &mut HitScratch) -> Result<(), BevyError> {
    let dt = world
        .get_resource::<VirtualTime>()
        .map_or(0.0, |t| t.delta.as_secs_f32())
        .max(0.0);

    let HitScratch {
        owners,
        pending,
        base_rots,
        writeback,
        resolution,
    } = work;
    owners.clear();
    owners.extend(
        query_including_disabled::<Entity, nara_ecs::With<HitReaction3d>>(world).iter(world),
    );
    owners.sort_unstable_by_key(|&entity| crate::animation_order(world, entity));
    world.resource_scope(|world, mut pose_state: nara_ecs::Mut<PoseState>| {
        let pose_state = &mut *pose_state;
        if crate::drain_removed(world, &mut pose_state.removed_hit_reaction, |entity| {
            pose_state.hit_reactions.remove(&entity);
        }) {
            pose_state.hit_reactions.clear();
        }
        pose_state.hit_reactions.retain(|&owner, _| {
            world.get::<Disabled>(owner).is_none() && world.get::<HitReaction3d>(owner).is_some()
        });

        for &owner in owners.iter() {
            // An impulse belongs to this display tick, including invalid or disabled ticks.
            let mut component = world.get_mut::<HitReaction3d>(owner).unwrap();
            pending.clear();
            pending.append(&mut component.bypass_change_detection().pending_impulses);
            pending.retain(|impulse| impulse.angular_velocity_ws.is_finite());
            let component = world.get::<HitReaction3d>(owner).unwrap();
            if resolution.resolve(world, owner, component).is_none() {
                pose_state.hit_reactions.remove(&owner);
                continue;
            }
            if pose_state
                .hit_reactions
                .get(&owner)
                .is_none_or(|entry| !entry.matches(&resolution.forest, component))
            {
                let Some(entry) = HitReactionEntry::build(
                    world,
                    std::mem::take(&mut resolution.forest),
                    component,
                ) else {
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
            let pose = &mut entry.pose;
            pose.set_root(root_parent);
            base_rots.clear();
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
            for impulse in pending.drain(..) {
                if let Some(target_e) = impulse.bone.resolve(world, owner)
                    && let Some(&pos) = entry.joint_indices.get(&target_e)
                {
                    apply_hit_impulse(
                        &entry.skeleton,
                        pose,
                        cfg,
                        &mut entry.state,
                        HitImpulse {
                            bone: entry.ids[pos],
                            angular_velocity_ws: impulse.angular_velocity_ws,
                        },
                    );
                }
            }

            if step_hit_reaction(&entry.skeleton, pose, cfg, &mut entry.state, dt) {
                let mut changed = false;
                writeback.clear();
                for (idx, ((&entity, &bone), base)) in resolved_joints
                    .iter()
                    .zip(&entry.ids)
                    .zip(base_rots.iter().copied())
                    .enumerate()
                {
                    let mut solved = pose.local(bone).rotation.normalize();
                    if idx > 0
                        && entry.forest.parents[idx].is_none()
                        && socket::invertible(root_parent)
                    {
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

                for (entity, base, solved) in writeback.drain(..) {
                    pose_state.remember_rotation(entity, base, solved);
                    if base != solved {
                        set_rotation(world, entity, solved);
                        changed = true;
                    }
                }
                if changed {
                    pose_state.secondary_motion_changed = true;
                    nara_scene::spatial::propagate_dirty_entities(
                        world,
                        &pose_state.hit_reactions[&owner].roots,
                    )?;
                }
            }
        }
        Ok(())
    })
}
