use super::{PoseConstraintStatus, joint, socket};
use crate::skeletal_clip::nara_to_afterpose_transform;
use afterpose::{BoneId, CoordSystem, Pose, Skeleton, SkeletonBuilder};
use nara_core::{Affine3A, Vec3};
use nara_ecs::{Entity, World, bevy_ecs::entity::EntityHashSet};
use nara_scene::spatial::{ChildOf, Transform};

/// Afterpose reserves the last u16 ID. Count every visited ECS node, including
/// ancestors outside the skeleton and relays without a Transform.
pub(super) const MAX_NODES: usize = u16::MAX as usize - 1;

#[cfg(test)]
thread_local! {
    pub(super) static PARENT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Extend a dependency list with the unique prefix of a second branch. When
/// joining an existing linear path, return the attachment index for depth ordering.
pub(super) fn append_path(
    world: &World,
    tip: Entity,
    path: &mut Vec<Entity>,
) -> Result<Option<usize>, PoseConstraintStatus> {
    append_path_with_scratch(world, tip, path, &mut EntityHashSet::default())
}

pub(super) fn append_path_with_scratch(
    world: &World,
    tip: Entity,
    path: &mut Vec<Entity>,
    seen: &mut EntityHashSet,
) -> Result<Option<usize>, PoseConstraintStatus> {
    let existing: EntityHashSet = path.iter().copied().collect();
    seen.clear();
    let mut cursor = Some(tip);
    while let Some(entity) = cursor {
        if existing.contains(&entity) {
            return Ok(path.iter().position(|&e| e == entity));
        }
        if path.len() >= MAX_NODES || !seen.insert(entity) {
            return Err(PoseConstraintStatus::InvalidChain);
        }
        let node = world
            .get_entity(entity)
            .map_err(|_| PoseConstraintStatus::InvalidChain)?;
        #[cfg(test)]
        PARENT_READS.with(|reads| reads.set(reads.get() + 1));
        path.push(entity);
        cursor = node.get::<ChildOf>().map(ChildOf::parent);
    }
    Ok(None)
}

#[derive(PartialEq)]
pub(super) struct ResolvedChain {
    /// Unique dependency path, tip first. The suffix above the root defines the parent frame.
    pub(super) path: Vec<Entity>,
    root_index: usize,
    /// Transform-bearing bones in FK order, including intermediate relays.
    pub(super) nodes: Vec<Entity>,
    pub(super) indices: Vec<usize>,
}

impl ResolvedChain {
    pub(super) fn resolve(
        world: &World,
        joints: &[Entity],
        reject_sockets: bool,
    ) -> Result<Self, PoseConstraintStatus> {
        use PoseConstraintStatus::*;
        if joints.is_empty() || joints.len() > MAX_NODES {
            return Err(InvalidChain);
        }
        let mut path = Vec::new();
        append_path(world, joints[joints.len() - 1], &mut path)?;
        let root_index = path
            .iter()
            .position(|&e| e == joints[0])
            .ok_or(InvalidChain)?;
        let mut nodes = Vec::new();
        let mut indices = Vec::with_capacity(joints.len());
        // A strict subsequence of an acyclic path is ordered and duplicate-free.
        for &node in path[..=root_index].iter().rev() {
            if reject_sockets && node != joints[0] && socket::owns_pose(world, node) {
                return Err(InvalidChain);
            }
            if joints.get(indices.len()) == Some(&node) {
                if joint(world, node).is_none() {
                    return Err(InvalidChain);
                }
                indices.push(nodes.len());
            }
            if let Some(local) = world.get::<Transform>(node) {
                if !local.rotation.is_finite() || !local.affine().is_finite() {
                    return Err(InvalidChain);
                }
                nodes.push(node);
            }
        }
        if indices.len() != joints.len() {
            return Err(InvalidChain);
        }
        Ok(Self {
            path,
            root_index,
            nodes,
            indices,
        })
    }

    pub(super) fn depth(&self) -> usize {
        self.parents().len() + 1
    }

    pub(super) fn parents(&self) -> &[Entity] {
        &self.path[self.root_index + 1..]
    }
}

/// Reusable compiled single-chain `afterpose::Skeleton` and `Pose` rooted at `root`'s parent
/// frame (with `root`'s local translation zeroed so `root` sits at the local origin).
pub(super) struct CachedChainPose {
    pub(super) skeleton: Skeleton,
    pub(super) pose: Pose,
    pub(super) ids: Vec<BoneId>,
    new_to_old: Vec<usize>,
    pub(super) path_scratch: Vec<Entity>,
}

impl CachedChainPose {
    /// Lazily compiles the chain skeleton on first use and refreshes locals in-place via
    /// `Pose::reset_from_fn` on subsequent frames with zero allocations.
    pub(super) fn sync_from_world<'a>(
        slot: &'a mut Option<Box<Self>>,
        world: &World,
        entities: &[Entity],
        root: Affine3A,
    ) -> Option<&'a mut Self> {
        for &entity in entities {
            let local = *world.get::<Transform>(entity)?;
            if !local.rotation.is_finite() || !local.affine().is_finite() {
                return None;
            }
        }
        let needs_build = slot
            .as_ref()
            .is_none_or(|cached| cached.ids.len() != entities.len());
        if needs_build {
            let mut builder = SkeletonBuilder::new(CoordSystem::RH_Y_UP);
            for (idx, &entity) in entities.iter().enumerate() {
                let mut local = *world.get::<Transform>(entity)?;
                if idx == 0 {
                    local.translation = Vec3::ZERO;
                }
                let parent = idx.checked_sub(1).map(|p| p as u16);
                builder.add_bone(parent, nara_to_afterpose_transform(local));
            }
            let (skeleton, remap) = builder.build().ok()?;
            let mut pose = Pose::from_rest(&skeleton);
            if root != Affine3A::IDENTITY {
                pose.set_root(root);
            }
            let ids = (0..entities.len()).map(|i| remap.old_to_new[i]).collect();
            let new_to_old = (0..entities.len())
                .map(|i| remap.new_to_old[i] as usize)
                .collect();
            *slot = Some(Box::new(Self {
                skeleton,
                pose,
                ids,
                new_to_old,
                path_scratch: Vec::new(),
            }));
            return slot.as_deref_mut();
        }
        let cached = slot.as_deref_mut()?;
        let new_to_old = &cached.new_to_old;
        cached.pose.reset_from_fn(root, |bone| {
            let idx = new_to_old[bone.index()];
            let mut local = *world
                .get::<Transform>(entities[idx])
                .expect("validated chain transform");
            if idx == 0 {
                local.translation = Vec3::ZERO;
            }
            nara_to_afterpose_transform(local)
        });
        Some(cached)
    }
}
