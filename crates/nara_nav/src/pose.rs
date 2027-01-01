use std::collections::{HashMap, HashSet};

use glam::DVec3;
#[cfg(feature = "3d")]
use nara_core::Quat;
use nara_core::{Affine3A, Vec3};
use nara_ecs::{
    ChildOf, Entity, Query,
    bevy_ecs::system::{QueryParamBuilder, SystemParamBuilder},
};
use nara_scene::spatial::{SpatialAffineOverride, Transform};

type LocalPose = (Option<Transform>, Option<SpatialAffineOverride>);

pub(crate) type PoseQuery<'w, 's> = Query<
    'w,
    's,
    (
        Option<&'static Transform>,
        Option<&'static ChildOf>,
        Option<&'static SpatialAffineOverride>,
    ),
>;

pub(crate) type TransformAccess<'w, 's> = nara_ecs::ParamSet<
    'w,
    's,
    (
        PoseQuery<'static, 'static>,
        Query<'static, 'static, &'static mut Transform>,
    ),
>;

pub(crate) fn pose_query_builder()
-> impl SystemParamBuilder<PoseQuery<'static, 'static>> + Send + Sync {
    QueryParamBuilder::new(crate::runtime::include_disabled)
}

#[derive(Clone, Copy)]
pub(crate) struct WorldPose {
    pub(crate) affine: Affine3A,
    pub(crate) precise_translation: DVec3,
    pub(crate) root: Option<Entity>,
    pub(crate) depth: usize,
}

#[cfg(feature = "2d")]
impl WorldPose {
    pub(crate) fn planar(self) -> nara_core::Affine2 {
        nara_core::Affine2::from_cols(
            self.affine.matrix3.x_axis.truncate(),
            self.affine.matrix3.y_axis.truncate(),
            self.affine.translation.truncate(),
        )
    }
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
    chain: Vec<(Entity, LocalPose)>,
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
            let Ok((local, parent, exact)) = poses.get(ancestor) else {
                break;
            };
            if !self.visiting.insert(ancestor) {
                result = None;
                break;
            }
            self.chain
                .push((ancestor, (local.copied(), exact.copied())));
            cursor = parent.map(ChildOf::parent);
        }
        self.visiting.clear();
        for (ancestor, (local, exact)) in self.chain.drain(..).rev() {
            result =
                result.and_then(|parent| combine(ancestor, parent, local.as_ref(), exact.as_ref()));
            self.known.insert(ancestor, result);
        }
        result
    }

    #[cfg(feature = "3d")]
    // Most crowds consist of roots. They need neither a hierarchy walk nor cache entries.
    pub(crate) fn agent_pose(
        &mut self,
        entity: Entity,
        poses: &PoseQuery<'_, '_>,
    ) -> Option<WorldPose> {
        let (local, parent, exact) = poses.get(entity).ok()?;
        if parent.is_none() {
            combine(entity, WorldPose::default(), local, exact)
        } else {
            self.resolve(entity, poses)
        }
    }

    pub(crate) fn parent(
        &mut self,
        entity: Entity,
        poses: &PoseQuery<'_, '_>,
    ) -> Option<WorldPose> {
        let (_, parent, _) = poses.get(entity).ok()?;
        match parent {
            Some(parent) => self.resolve(parent.parent(), poses),
            None => Some(WorldPose::default()),
        }
    }

    pub(crate) fn stage(
        &mut self,
        entity: Entity,
        parent: WorldPose,
        local: &Transform,
    ) -> Option<Vec3> {
        let pose = combine(entity, parent, Some(local), None)?;
        self.known.insert(entity, Some(pose));
        Some(pose.affine.translation.into())
    }
}

fn combine(
    entity: Entity,
    parent: WorldPose,
    local: Option<&Transform>,
    exact: Option<&SpatialAffineOverride>,
) -> Option<WorldPose> {
    let (affine, precise_translation) = if let (Some(_), Some(exact)) = (local, exact) {
        (
            (parent.affine.as_daffine3() * exact.0).as_affine3a(),
            parent.precise_translation + parent.affine.matrix3.as_dmat3() * exact.0.translation,
        )
    } else if let Some(local) = local {
        (
            parent.affine * local.affine(),
            parent.precise_translation
                + parent
                    .affine
                    .transform_vector3(local.translation)
                    .as_dvec3(),
        )
    } else {
        (parent.affine, parent.precise_translation)
    };
    (affine.is_finite() && precise_translation.is_finite()).then_some(WorldPose {
        affine,
        precise_translation,
        root: parent.root.or(local.map(|_| entity)),
        depth: parent.depth + 1,
    })
}

#[cfg(feature = "3d")]
pub(crate) fn inverse(affine: Affine3A) -> Option<Affine3A> {
    let determinant = affine.matrix3.determinant();
    if !determinant.is_finite() || determinant == 0.0 {
        return None;
    }
    let inverse = affine.inverse();
    inverse.is_finite().then_some(inverse)
}

#[cfg(feature = "3d")]
pub(crate) fn local_motion(
    mut local: Transform,
    parent: Affine3A,
    destination: Vec3,
    velocity: Vec3,
    turn: f64,
) -> Option<Transform> {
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

#[cfg(all(test, feature = "3d"))]
mod tests {
    use super::*;
    use nara_ecs::{World, bevy_ecs::system::RunSystemOnce};
    use nara_scene::spatial::{GlobalTransform, propagate_dirty_entities};

    #[test]
    fn live_spatial_pose_uses_precise_socket_affine_and_stages_child_motion() {
        let mut world = World::new();
        let mut affine = Affine3A::IDENTITY.as_daffine3();
        affine.matrix3.y_axis.x = 1.0;
        let socket = world
            .spawn((Transform::IDENTITY, SpatialAffineOverride(affine)))
            .id();
        let agent = world
            .spawn((Transform::from_translation(Vec3::Y), ChildOf(socket)))
            .id();
        let relay = world
            .spawn((ChildOf(agent), SpatialAffineOverride(affine)))
            .id();
        world.entity_mut(relay).remove::<Transform>();
        let child = world
            .spawn((Transform::from_translation(Vec3::Y), ChildOf(relay)))
            .id();
        propagate_dirty_entities(&mut world, &[socket]).unwrap();
        let published = *world.get::<GlobalTransform>(child).unwrap();
        world
            .run_system_once(move |poses: PoseQuery| {
                let mut cache = PoseCache::default();
                assert_eq!(
                    cache.resolve(child, &poses).unwrap().affine,
                    published.affine()
                );
                assert_eq!(published.translation(), Vec3::new(2.0, 2.0, 0.0));
                cache.clear();
                let parent = cache.parent(agent, &poses).unwrap();
                let destination = Vec3::new(3.0, 2.0, 0.0);
                let local = local_motion(
                    Transform::IDENTITY,
                    parent.affine,
                    destination,
                    Vec3::ZERO,
                    0.0,
                )
                .unwrap();
                assert_eq!(cache.stage(agent, parent, &local), Some(destination));
                assert_eq!(
                    Vec3::from(cache.resolve(child, &poses).unwrap().affine.translation),
                    Vec3::new(4.0, 3.0, 0.0)
                );
            })
            .unwrap();
    }
}
