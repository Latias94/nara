use super::{BodyEntry, Entity, EntityHashMap, PhysicsHooks, Vec3};
use rapier3d::{
    math::Vector,
    pipeline::ContactModificationContext,
    prelude::{Collider, RigidBodyHandle},
};

#[derive(Default)]
pub(super) struct SeamScratch {
    neighbors: EntityHashMap<Vec<Entity>>,
    contacts_disabled: std::collections::HashSet<(RigidBodyHandle, RigidBodyHandle)>,
    articulated: std::collections::HashSet<RigidBodyHandle>,
}
impl SeamScratch {
    pub(super) fn refresh(
        &mut self,
        native: &super::PhysicsWorld,
        contacts: &nara_physics::ContactLifecycle<Vec3>,
    ) {
        self.contacts_disabled.clear();
        self.contacts_disabled.extend(
            native
                .impulse_joints
                .iter()
                .filter(|(_, j)| !j.data.contacts_enabled)
                .map(|(_, j)| (j.body1(), j.body2())),
        );
        self.articulated.clear();
        self.articulated.extend(
            native
                .multibody_joints
                .multibodies()
                .flat_map(|body| body.links().map(|link| link.rigid_body_handle())),
        );
        self.neighbors.clear();
        for c in contacts.values().filter(|c| !c.is_sensor) {
            self.neighbors.entry(c.a).or_default().push(c.b);
            self.neighbors.entry(c.b).or_default().push(c.a);
        }
    }
}
pub(super) struct CompoundSeams<'a> {
    pub scratch: &'a SeamScratch,
    pub bodies: &'a EntityHashMap<BodyEntry>,
}
fn near(a: f32, b: f32) -> bool {
    (a - b).abs() <= 1e-5
}

// Use the manifold's actual part. Compound bounds can span empty space or a wall.
fn slab(collider: &Collider, index: usize) -> Option<(Vector, Vector)> {
    let (local, shape) = collider.shape().as_compound()?.shapes().get(index)?;
    let pose = *collider.position() * *local;
    let half = shape.as_cuboid()?.half_extents;
    (pose.rotation.w.abs() >= 1.0 - 1e-6)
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
        if self.scratch.articulated.contains(&ball_id)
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
        let covered = self
            .scratch
            .neighbors
            .get(&sphere)
            .into_iter()
            .flatten()
            .any(|&other| {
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
                    || self.scratch.articulated.contains(&body.handle)
                    || self
                        .scratch
                        .contacts_disabled
                        .contains(&(ball_id, body.handle))
                    || self
                        .scratch
                        .contacts_disabled
                        .contains(&(body.handle, ball_id))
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
                        near(hi.y, max.y)
                            && p.x >= min.x
                            && p.x <= max.x
                            && p.z >= min.z
                            && p.z <= max.z
                            && ((p.z >= lo.z
                                && p.z <= hi.z
                                && (near(max.x, lo.x) || near(min.x, hi.x)))
                                || (p.x >= lo.x
                                    && p.x <= hi.x
                                    && (near(max.z, lo.z) || near(min.z, hi.z))))
                    })
            });
        if covered && let Some(contact) = ctx.rigid_mut() {
            contact.solver_contacts.clear();
        }
    }
}

impl super::RapierWorld3d {
    pub(crate) fn enable_compound_seams(&mut self, entity: Entity) {
        use rapier3d::prelude::ActiveHooks;
        let Some(body) = self.bodies.get(&entity) else {
            return;
        };
        let Some(entry) = &body.collider else { return };
        let collider = &mut self.native.colliders[entry.handle];
        if self.native.bodies[body.handle].is_fixed()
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
