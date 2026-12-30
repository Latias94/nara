use super::{BodyEntry, Entity, EntityHashMap, PhysicsHooks, Vec3};
use rapier3d::{
    math::{Pose, Vector},
    pipeline::ContactModificationContext,
    prelude::{Collider, RigidBodyHandle},
};

pub(super) struct CompoundSeams<'a> {
    pub contacts: &'a nara_physics::ContactLifecycle<Vec3>,
    pub bodies: &'a EntityHashMap<BodyEntry>,
    pub contacts_disabled: std::collections::HashSet<(RigidBodyHandle, RigidBodyHandle)>,
    pub articulated: std::collections::HashSet<RigidBodyHandle>,
}

// Use the manifold's actual part. Compound bounds can span empty space or a wall.
fn slab(collider: &Collider, index: usize) -> Option<(Vector, Vector)> {
    let (local, shape) = collider.shape().as_compound()?.shapes().get(index)?;
    let pose = *collider.position() * *local;
    let half = shape.as_cuboid()?.half_extents;
    (pose.rotation == Pose::IDENTITY.rotation)
        .then_some((pose.translation - half, pose.translation + half))
}

impl PhysicsHooks for CompoundSeams<'_> {
    fn modify_solver_contacts(&self, ctx: &mut ContactModificationContext<'_>) {
        let a = &ctx.colliders[ctx.collider1];
        let b = &ctx.colliders[ctx.collider2];
        let Some(contact) = ctx.rigid() else { return };
        let (ball, floor, part) = if a.shape().as_ball().is_some() {
            (a, b, contact.manifold.subshape2)
        } else if b.shape().as_ball().is_some() {
            (b, a, contact.manifold.subshape1)
        } else {
            return;
        };
        let Some(ball_id) = ball.parent() else { return };
        if self.articulated.contains(&ball_id)
            || !floor.parent().is_some_and(|id| ctx.bodies[id].is_fixed())
            || !ctx.bodies[ball_id].is_dynamic()
        {
            return;
        }
        let Some((lo, hi)) = slab(floor, part as usize) else {
            return;
        };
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
            let Some(support) = ctx.colliders.get(entry.handle) else {
                return false;
            };
            if support.parent() != Some(body.handle)
                || self.articulated.contains(&body.handle)
                || self.contacts_disabled.contains(&(ball_id, body.handle))
                || self.contacts_disabled.contains(&(body.handle, ball_id))
                || !ctx.bodies[body.handle].is_fixed()
                || support.is_sensor()
                || support.collision_groups() != floor.collision_groups()
            {
                return false;
            }
            let Some(compound) = support.shape().as_compound() else {
                return false;
            };
            (0..compound.shapes().len())
                .filter_map(|i| slab(support, i))
                .any(|(min, max)| {
                    hi.y == max.y
                        && p.x >= min.x
                        && p.x <= max.x
                        && p.z >= min.z
                        && p.z <= max.z
                        && ((p.z >= lo.z && p.z <= hi.z && (max.x == lo.x || min.x == hi.x))
                            || (p.x >= lo.x && p.x <= hi.x && (max.z == lo.z || min.z == hi.z)))
                })
        });
        if covered && let Some(contact) = ctx.rigid_mut() {
            contact.solver_contacts.clear();
        }
    }
}

impl crate::PhysicsWorld3d {
    /// Opt a committed static compound into sphere seam filtering. Call after
    /// each collider replacement. Other backends need no contact override.
    pub fn enable_compound_seams(&mut self, entity: Entity) {
        use crate::backend::WorldInner3d;
        use rapier3d::prelude::ActiveHooks;
        #[allow(clippy::infallible_destructuring_match)]
        let world = match &mut self.inner {
            WorldInner3d::Rapier(world) => world,
            #[cfg(feature = "baryx")]
            WorldInner3d::Baryx(_) => return,
        };
        let Some(body) = world.bodies.get(&entity) else {
            return;
        };
        let Some(entry) = &body.collider else { return };
        let collider = &mut world.native.colliders[entry.handle];
        if world.native.bodies[body.handle].is_fixed()
            && collider.shape().as_compound().is_some_and(|compound| {
                compound
                    .shapes()
                    .iter()
                    .any(|(_, shape)| shape.as_cuboid().is_some())
            })
        {
            collider
                .set_active_hooks(collider.active_hooks() | ActiveHooks::MODIFY_SOLVER_CONTACTS);
        }
    }
}
