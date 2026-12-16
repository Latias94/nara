use std::collections::{HashMap, HashSet};

use glam::DVec3;
use nara_core::{Affine3A, Quat, Vec3};
use nara_ecs::{
    ChildOf, Entity, Query,
    bevy_ecs::system::{QueryParamBuilder, SystemParamBuilder},
};
use nara_scene::spatial::Transform3d;

pub(crate) type PoseQuery<'w, 's> =
    Query<'w, 's, (Option<&'static Transform3d>, Option<&'static ChildOf>)>;

pub(crate) fn pose_query_builder()
-> impl SystemParamBuilder<PoseQuery<'static, 'static>> + Send + Sync {
    QueryParamBuilder::new(crate::origin::include_disabled)
}

#[derive(Clone, Copy)]
pub(crate) struct WorldPose {
    pub(crate) affine: Affine3A,
    pub(crate) precise_translation: DVec3,
    pub(crate) root: Option<Entity>,
    pub(super) depth: usize,
}

impl Default for WorldPose {
    fn default() -> Self {
        Self {
            affine: Affine3A::IDENTITY,
            precise_translation: DVec3::ZERO,
            root: None,
            depth: 0,
        }
    }
}

/// Resolve live local poses, including ancestors without a 3D transform. Navigation can run
/// with only the asset and navigation plugins and can see local writes from fixed preparation.
#[derive(Default)]
pub(crate) struct PoseCache {
    known: HashMap<Entity, Option<WorldPose>>,
    chain: Vec<(Entity, Option<Transform3d>)>,
    visiting: HashSet<Entity>,
}

impl PoseCache {
    pub(crate) fn clear(&mut self) {
        self.known.clear();
        self.chain.clear();
        self.visiting.clear();
    }

    pub(crate) fn resolve(
        &mut self,
        entity: Entity,
        poses: &PoseQuery<'_, '_>,
    ) -> Option<WorldPose> {
        let mut cursor = Some(entity);
        let mut result = Some(WorldPose::default());
        while let Some(ancestor) = cursor {
            if let Some(&known) = self.known.get(&ancestor) {
                result = known;
                break;
            }
            let Ok((local, parent)) = poses.get(ancestor) else {
                break;
            };
            if !self.visiting.insert(ancestor) {
                result = None;
                break;
            }
            self.chain.push((ancestor, local.copied()));
            cursor = parent.map(ChildOf::parent);
        }
        self.visiting.clear();
        for (ancestor, local) in self.chain.drain(..).rev() {
            result = result.and_then(|parent| combine(ancestor, parent, local.as_ref()));
            self.known.insert(ancestor, result);
        }
        result
    }

    // Most crowds consist of roots. They need neither a hierarchy walk nor cache entries.
    pub(super) fn agent_pose(
        &mut self,
        entity: Entity,
        poses: &PoseQuery<'_, '_>,
    ) -> Option<WorldPose> {
        let (local, parent) = poses.get(entity).ok()?;
        if parent.is_none() {
            combine(entity, WorldPose::default(), local)
        } else {
            self.resolve(entity, poses)
        }
    }

    pub(super) fn parent(
        &mut self,
        entity: Entity,
        poses: &PoseQuery<'_, '_>,
    ) -> Option<WorldPose> {
        let (_, parent) = poses.get(entity).ok()?;
        match parent {
            Some(parent) => self.resolve(parent.parent(), poses),
            None => Some(WorldPose::default()),
        }
    }

    pub(super) fn stage(
        &mut self,
        entity: Entity,
        parent: WorldPose,
        local: &Transform3d,
    ) -> Option<Vec3> {
        let pose = combine(entity, parent, Some(local))?;
        self.known.insert(entity, Some(pose));
        Some(pose.affine.translation.into())
    }
}

fn combine(entity: Entity, parent: WorldPose, local: Option<&Transform3d>) -> Option<WorldPose> {
    let affine = local.map_or(parent.affine, |local| parent.affine * local.affine());
    let precise_translation = local.map_or(parent.precise_translation, |local| {
        parent.precise_translation
            + parent
                .affine
                .transform_vector3(local.translation)
                .as_dvec3()
    });
    affine.is_finite().then_some(WorldPose {
        affine,
        precise_translation,
        root: parent.root.or(local.map(|_| entity)),
        depth: parent.depth + 1,
    })
}

pub(super) fn inverse(affine: Affine3A) -> Option<Affine3A> {
    let determinant = affine.matrix3.determinant();
    if !determinant.is_finite() || determinant == 0.0 {
        return None;
    }
    let inverse = affine.inverse();
    inverse.is_finite().then_some(inverse)
}

pub(super) fn local_motion(
    mut local: Transform3d,
    parent: Affine3A,
    destination: Vec3,
    velocity: Vec3,
    turn: f64,
) -> Option<Transform3d> {
    let inverse = inverse(parent)?;
    local.translation = inverse.transform_point3(destination);
    if !local.translation.is_finite() {
        return None;
    }
    if turn > 0.0 && (velocity.x != 0.0 || velocity.z != 0.0) {
        let orientation = local.orientation();
        let forward = orientation * Vec3::NEG_Z;
        if let Some(world_forward) = parent.transform_vector3(forward).try_normalize()
            && (world_forward.x != 0.0 || world_forward.z != 0.0)
        {
            let from = (-world_forward.x).atan2(-world_forward.z);
            let to = (-velocity.x).atan2(-velocity.z);
            let delta = (to - from + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU)
                - std::f32::consts::PI;
            let yaw = f64::from(delta).clamp(-turn, turn) as f32;
            let world_forward = Quat::from_rotation_y(yaw) * world_forward;
            if let Some(local_forward) = inverse.transform_vector3(world_forward).try_normalize() {
                local.rotation =
                    (Quat::from_rotation_arc(forward, local_forward) * orientation).normalize();
            }
        }
    }
    Some(local)
}
