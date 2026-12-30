use super::{BodyEntry, Entity, EntityHashMap, PhysicsHooks, Vec3};
use rapier3d::{
    math::{Pose, Vector},
    pipeline::ContactModificationContext,
    prelude::Collider,
};

pub(super) struct CompoundSeams<'a> {
    pub contacts: &'a nara_physics::ContactLifecycle<Vec3>,
    pub bodies: &'a EntityHashMap<BodyEntry>,
}

// A single axis-aligned slab has an exact solid footprint. A compound's enclosing
// AABB in general does not, so never infer continuity from bounds alone.
fn slab(collider: &Collider) -> Option<(Vector, Vector)> {
    let [(local, shape)] = collider.shape().as_compound()?.shapes() else {
        return None;
    };
    let pose = *collider.position() * *local;
    let half = shape.as_cuboid()?.half_extents;
    (pose.rotation == Pose::IDENTITY.rotation)
        .then_some((pose.translation - half, pose.translation + half))
}

impl PhysicsHooks for CompoundSeams<'_> {
    fn modify_solver_contacts(&self, ctx: &mut ContactModificationContext<'_>) {
        let a = &ctx.colliders[ctx.collider1];
        let b = &ctx.colliders[ctx.collider2];
        let (ball, floor) = if a.shape().as_ball().is_some() {
            (a, b)
        } else if b.shape().as_ball().is_some() {
            (b, a)
        } else {
            return;
        };
        if !ball.parent().is_some_and(|id| ctx.bodies[id].is_dynamic()) {
            return;
        }
        let Some((lo, hi)) = slab(floor) else { return };
        let p = ball.translation();
        if p.y <= hi.y || (p.x >= lo.x && p.x <= hi.x && p.z >= lo.z && p.z <= hi.z) {
            return;
        }
        // Rapier can give a rolling ball an upward speculative impulse from the
        // next slab's corner. Drop only that redundant manifold when a committed
        // solid support still covers the ball center up to this exact edge.
        let sphere = Entity::from_bits(ball.user_data as u64);
        let covered = self.contacts.values().filter(|c| !c.is_sensor).any(|c| {
            let other = if c.a == sphere {
                c.b
            } else if c.b == sphere {
                c.a
            } else {
                return false;
            };
            let Some(body) = self.bodies.get(&other) else {
                return false;
            };
            let Some(entry) = &body.collider else {
                return false;
            };
            let support = &ctx.colliders[entry.handle];
            if !ctx.bodies[body.handle].is_fixed()
                || support.is_sensor()
                || support.collision_groups() != floor.collision_groups()
            {
                return false;
            }
            let Some((min, max)) = slab(support) else {
                return false;
            };
            hi.y == max.y
                && p.x >= min.x
                && p.x <= max.x
                && p.z >= min.z
                && p.z <= max.z
                && ((p.z >= lo.z && p.z <= hi.z && (max.x == lo.x || min.x == hi.x))
                    || (p.x >= lo.x && p.x <= hi.x && (max.z == lo.z || min.z == hi.z)))
        });
        if covered && let Some(contact) = ctx.rigid_mut() {
            contact.solver_contacts.clear();
        }
    }
}
