use nara_core::{Affine3A, Mat3, Quat, Vec3};
use nara_ecs::{Entity, World, bevy_ecs::entity_disabling::Disabled};
use nara_scene::spatial::{ChildOf, Transform3d};

use super::{math, socket};

#[derive(Clone, Copy)]
pub(super) struct BoneLink {
    pub entity: Entity,
    pub child: Entity,
    pub local: Transform3d,
    child_translation: Vec3,
    relay: Affine3A,
}

impl BoneLink {
    pub(super) fn between(world: &World, entity: Entity, child: Entity) -> Option<Self> {
        if entity == child
            || world.get::<Disabled>(entity).is_some()
            || world.get::<Disabled>(child).is_some()
            || socket::owns_pose(world, entity)
            || socket::owns_pose(world, child)
        {
            return None;
        }
        let local = *world.get::<Transform3d>(entity)?;
        let child_translation = world.get::<Transform3d>(child)?.translation;
        if !local.rotation.is_finite()
            || !local.affine().is_finite()
            || !child_translation.is_finite()
        {
            return None;
        }
        let mut relay = Affine3A::IDENTITY;
        let mut node = world.get::<ChildOf>(child)?.parent();
        for _ in 0..world.entities().len() {
            if node == entity {
                return relay.is_finite().then_some(Self {
                    entity,
                    child,
                    local,
                    child_translation,
                    relay,
                });
            }
            if socket::owns_pose(world, node) {
                return None;
            }
            if let Some(local) = world.get::<Transform3d>(node) {
                relay = local.affine() * relay;
            }
            node = world.get::<ChildOf>(node)?.parent();
        }
        None
    }

    /// The animated link vector relative to its joint's parent, including local scale.
    pub(super) fn base_vector(self) -> Vec3 {
        self.local.orientation()
            * (self.local.scale * self.relay.transform_point3(self.child_translation))
    }

    pub(super) fn maximum_stretch(self) -> f64 {
        let axes = Mat3::from_diagonal(self.local.scale) * Mat3::from(self.relay.matrix3);
        math::maximum_stretch(axes)
    }

    pub(super) fn aim(self, direction: Vec3, limit: f32) -> Quat {
        let base = self.local.orientation();
        let Some(from) = self.base_vector().try_normalize() else {
            return self.local.rotation;
        };
        let to = cone_direction(from, direction.try_normalize().unwrap_or(from), limit);
        if from.abs_diff_eq(to, 1e-7) {
            return self.local.rotation;
        }
        let hint = base * Vec3::Y;
        let Some(mut swing) = math::swing_twist(from, to, hint, None) else {
            return self.local.rotation;
        };
        // The shortest arc has no unique axis near a half turn. Approach it through a fixed
        // bend plane, preserving the endpoint direction while avoiding a sudden roll.
        if from.dot(to) < -0.999
            && let Some(half_turn) = math::swing_twist(from, -from, hint, None)
            && let Some(correction) = math::swing_twist(-from, to, hint, None)
        {
            let influence = math::smoothstep(f64::from((from.dot(to) + 1.0) * 1_000.0));
            swing = math::blend(correction * half_turn, swing, influence as f32);
        }
        (swing * base).normalize()
    }

    /// Advances to the child's parent frame and returns the child's actual tip position.
    pub(super) fn advance(self, parent: Affine3A, rotation: Quat) -> (Affine3A, Vec3) {
        let local = Transform3d {
            rotation,
            ..self.local
        };
        let parent = parent * local.affine() * self.relay;
        (parent, parent.transform_point3(self.child_translation))
    }
}

pub(super) fn perpendicular(axis: Vec3, hint: Vec3) -> Vec3 {
    hint - axis * axis.dot(hint)
}

pub(super) fn cone_direction(axis: Vec3, direction: Vec3, limit: f32) -> Vec3 {
    if limit <= 0.0 {
        return axis;
    }
    if limit >= std::f32::consts::PI {
        return direction;
    }
    let (sine, cosine) = limit.sin_cos();
    if axis.dot(direction) >= cosine {
        return direction;
    }
    let tangent = perpendicular(axis, direction)
        .try_normalize()
        .unwrap_or_else(|| axis.any_orthonormal_vector());
    (axis * cosine + tangent * sine).normalize_or(axis)
}
