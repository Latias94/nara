use rapier2d::{
    parry::query::{NonlinearRigidMotion, ShapeCastHit, cast_shapes_nonlinear},
    pipeline::{ContactModificationContext, PairFilterContext, PhysicsHooks},
    prelude::{
        ColliderSet, RigidBody, RigidBodyPosition, RigidBodySet, RigidBodyVelocity, SolverFlags,
    },
};

use super::*;

const VELOCITY_EPSILON: f32 = 1.0e-5;

// Manifold ids index the composite's leaves. Each leaf can separate independently.
pub(super) fn with_part<R>(
    collider: &Collider,
    part: u32,
    f: impl FnOnce(&Pose, &dyn Shape) -> R,
) -> Option<R> {
    let pose = collider.position();
    let shape = collider.shape();
    if let Some(composite) = shape.as_composite_shape() {
        // Nara's compounds and polylines use dense leaf ids. Parry indexes them unchecked.
        if part >= composite.bvh().leaf_count() {
            return None;
        }
        let mut f = Some(f);
        let mut result = None;
        composite.map_part_at(part, &mut |local, shape, _| {
            if let Some(f) = f.take() {
                result = Some(f(&local.map_or(*pose, |local| *pose * *local), shape));
            }
        });
        result
    } else {
        Some(f(pose, shape))
    }
}

pub(super) fn intersects_parts(
    body: &Collider,
    body_part: u32,
    platform: &Collider,
    platform_part: u32,
) -> bool {
    with_part(body, body_part, |body_pose, body_shape| {
        with_part(platform, platform_part, |platform_pose, platform_shape| {
            shapes_intersect(body_pose, body_shape, platform_pose, platform_shape)
        }) == Some(true)
    }) == Some(true)
}

pub(crate) struct OneWayPhysicsHooks<'a> {
    pub(crate) state: &'a OneWayState,
    pub(crate) passes: &'a (dyn Fn(Entity) -> Option<&'a OneWayPassThrough2d> + Send + Sync),
    pub(crate) dt: f32,
}

struct OneWayPair<'a> {
    key: SolverPair,
    surface: NormalizedOneWaySurface,
    platform: &'a Collider,
    body: &'a Collider,
}

impl OneWayPair<'_> {
    fn entities(&self) -> EntityPair {
        (owner(self.body), owner(self.platform))
    }

    fn subshapes(&self, platform: u32, body: u32) -> SubshapePair {
        SubshapePair {
            colliders: self.key,
            body,
            platform,
        }
    }

    fn intersects(&self) -> bool {
        intersects(self.body.position(), self.body.shape(), self.platform)
    }

    fn intersects_subshapes(&self, key: SubshapePair) -> bool {
        intersects_parts(self.body, key.body, self.platform, key.platform)
    }

    fn relative_speed(&self, bodies: &RigidBodySet, point: Vector, dt: f32) -> f32 {
        let velocity = |collider: &Collider| {
            collider
                .parent()
                .and_then(|handle| bodies.get(handle))
                .map_or(Vector::ZERO, |body| velocity_at_point(body, point, dt))
        };
        (velocity(self.body) - velocity(self.platform))
            .dot(self.surface.normal(self.platform.position()))
    }

    fn ccd_allows(&self, state: &OneWayState, bodies: &RigidBodySet) -> bool {
        if state.explicit_latched(self) {
            return false;
        }
        let (platform_start, platform_end) = ColliderSweep::from_collider(self.platform, bodies);
        let (body_start, body_end) = ColliderSweep::from_collider(self.body, bodies);
        let platform = platform_start.to(platform_end);
        let body = body_start.to(body_end);
        // Rapier supplies the candidate pair before casting. Evaluate the first impact
        // normal in the platform's frame at that instant.
        let Some(hit) = cast_motion(&platform, self.platform.shape(), &body, self.body.shape())
        else {
            return true;
        };
        let key = self.subshapes(hit.subshape1, hit.subshape2);
        let at_impact = platform.position_at_time(hit.time_of_impact);
        if !NormalizedOneWaySurface::faces(
            at_impact.rotation * hit.normal1,
            self.surface.normal(&at_impact),
        ) {
            // Narrow phase already classified existing overlaps. For a new passage,
            // confirm that these parts intersect once CCD commits the motion.
            if !self.intersects_subshapes(key) {
                state.lock_solver().pending_natural.insert(key);
            }
            return false;
        }
        !state.natural_latched(self, key)
    }
}

fn interpolated_velocity(body: &RigidBody, target: Pose, dt: f32) -> RigidBodyVelocity<f32> {
    RigidBodyPosition {
        position: *body.position(),
        next_position: target,
    }
    .interpolate_velocity(dt.recip(), body.mass_properties().local_mprops.local_com)
}

fn velocity_at_point(body: &RigidBody, point: Vector, dt: f32) -> Vector {
    if body.body_type() == RigidBodyType::KinematicPositionBased && dt > 0.0 {
        // The first manifolds are built before Rapier updates the kinematic velocities.
        interpolated_velocity(body, *body.next_position(), dt)
            .velocity_at_point(point, body.center_of_mass())
    } else {
        body.velocity_at_point(point)
    }
}

#[derive(Clone)]
pub(super) struct ColliderSweep {
    start: Pose,
    local_com: Vector,
}

impl ColliderSweep {
    pub(super) fn translate_origin(&mut self, delta: Vector) {
        self.start.translation += delta;
    }

    fn from_collider(collider: &Collider, bodies: &RigidBodySet) -> (Self, Pose) {
        let start = *collider.position();
        let (end, local_com) = collider
            .parent()
            .and_then(|handle| bodies.get(handle))
            .zip(collider.position_wrt_parent())
            .map_or((start, Vector::ZERO), |(body, offset)| {
                (
                    *body.next_position() * *offset,
                    offset.inverse_transform_point(body.mass_properties().local_mprops.local_com),
                )
            });
        (Self { start, local_com }, end)
    }

    pub(super) fn to(self, end: Pose) -> NonlinearRigidMotion {
        let velocity = RigidBodyPosition {
            position: self.start,
            next_position: end,
        }
        .interpolate_velocity(1.0, self.local_com);
        NonlinearRigidMotion::new(self.start, self.local_com, velocity.linvel, velocity.angvel)
    }
}

pub(super) fn cast_motion(
    platform: &NonlinearRigidMotion,
    platform_shape: &dyn Shape,
    body: &NonlinearRigidMotion,
    body_shape: &dyn Shape,
) -> Option<ShapeCastHit> {
    if platform.angvel == 0.0 && body.angvel == 0.0 {
        cast_shapes(
            &platform.start,
            platform.linvel,
            platform_shape,
            &body.start,
            body.linvel,
            body_shape,
            ShapeCastOptions {
                max_time_of_impact: 1.0,
                stop_at_penetration: false,
                compute_impact_geometry_on_penetration: true,
                target_distance: 0.0,
            },
        )
    } else {
        cast_shapes_nonlinear(platform, platform_shape, body, body_shape, 0.0, 1.0, false)
    }
    .ok()
    .flatten()
}

impl OneWayState {
    fn lock_solver(&self) -> std::sync::MutexGuard<'_, SolverPassages> {
        self.solver.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // The collider snapshots are immutable throughout each hook. Check membership first,
    // run Parry without holding the passage lock, then retire only a still-live latch.
    fn explicit_latched(&self, pair: &OneWayPair<'_>) -> bool {
        if !self.lock_solver().explicit.contains_key(&pair.key) {
            return false;
        }
        if pair.intersects() {
            return true;
        }
        let mut solver = self.lock_solver();
        if let Some(entities) = solver.explicit.remove(&pair.key) {
            solver.exits.insert(entities);
        }
        false
    }

    fn natural_latched(&self, pair: &OneWayPair<'_>, key: SubshapePair) -> bool {
        if !self.lock_solver().natural.contains(&key) {
            return false;
        }
        if pair.intersects_subshapes(key) {
            return true;
        }
        self.lock_solver().natural.remove(&key);
        false
    }
}

impl SolverPassages {
    fn request(&mut self, pair: &OneWayPair<'_>, touching: bool) {
        let tracked = if touching {
            &mut self.explicit
        } else {
            &mut self.pending_explicit
        };
        tracked.insert(pair.key, pair.entities());
    }
}

impl OneWayPhysicsHooks<'_> {
    fn pair<'a>(
        &self,
        colliders: &'a ColliderSet,
        platform: ColliderHandle,
        body: ColliderHandle,
    ) -> Option<OneWayPair<'a>> {
        Some(OneWayPair {
            key: (body.into_raw_parts(), platform.into_raw_parts()),
            surface: self.state.surface(platform)?,
            platform: colliders.get(platform)?,
            body: colliders.get(body)?,
        })
    }

    fn requested(&self, pair: &OneWayPair<'_>) -> Option<&OneWayPassThrough2d> {
        let (body, platform) = pair.entities();
        (self.passes)(body).filter(|pass| pass.ignores(platform))
    }
}

impl PhysicsHooks for OneWayPhysicsHooks<'_> {
    fn filter_contact_pair(&self, context: &PairFilterContext<'_>) -> Option<SolverFlags> {
        // Rapier's CCD pass sees the solved target pose before it is committed. Keep ordinary
        // narrow-phase pairs on the manifold path, even if their CCD flag is still active.
        if self.dt <= 0.0
            || context.colliders[context.collider1].is_sensor()
            || context.colliders[context.collider2].is_sensor()
            || [context.rigid_body1, context.rigid_body2]
                .into_iter()
                .flatten()
                .all(|handle| {
                    let body = &context.bodies[handle];
                    !body.is_ccd_active() || body.next_position() == body.position()
                })
        {
            return Some(SolverFlags::default());
        }
        let mut accepts = true;
        for (platform, body) in [
            (context.collider1, context.collider2),
            (context.collider2, context.collider1),
        ] {
            let Some(pair) = self.pair(context.colliders, platform, body) else {
                continue;
            };
            if let Some(pass) = self.requested(&pair) {
                let touching = pair.intersects();
                let sweep = (!touching && pass.ignored_platforms.contains(&owner(pair.platform)))
                    .then(|| {
                        (
                            ColliderSweep::from_collider(pair.platform, context.bodies).0,
                            ColliderSweep::from_collider(pair.body, context.bodies).0,
                        )
                    });
                let mut solver = self.state.lock_solver();
                solver.request(&pair, touching);
                if let Some(sweep) = sweep {
                    solver.swept_explicit.entry(pair.key).or_insert(sweep);
                }
                accepts = false;
            } else {
                accepts &= pair.ccd_allows(self.state, context.bodies);
            }
        }
        accepts.then(SolverFlags::default)
    }

    fn modify_solver_contacts(&self, context: &mut ContactModificationContext<'_>) {
        let Some(rigid) = context.rigid() else { return };
        if rigid.solver_contacts.is_empty() {
            return;
        }
        let mut suppress = false;
        let touching = rigid.manifold.points.iter().any(|hit| hit.dist <= 0.0);
        // Rapier's manifold normal points from collider1 to collider2.
        for (platform, body, platform_part, body_part, sign) in [
            (
                context.collider1,
                context.collider2,
                rigid.manifold.subshape1,
                rigid.manifold.subshape2,
                1.0,
            ),
            (
                context.collider2,
                context.collider1,
                rigid.manifold.subshape2,
                rigid.manifold.subshape1,
                -1.0,
            ),
        ] {
            let Some(pair) = self.pair(context.colliders, platform, body) else {
                continue;
            };
            let requested = self.requested(&pair).is_some();
            let explicitly_latched = self.state.explicit_latched(&pair);
            if requested || explicitly_latched {
                if requested {
                    self.state.lock_solver().request(&pair, touching);
                }
                suppress = true;
                continue;
            }
            let key = pair.subshapes(platform_part, body_part);
            if self.state.natural_latched(&pair, key) {
                suppress = true;
                continue;
            }
            let normal = pair.surface.normal(pair.platform.position());
            let faces = NormalizedOneWaySurface::faces(*rigid.normal * sign, normal);
            let center = with_part(pair.body, body_part, |pose, shape| {
                shape.compute_aabb(pose).center()
            })
            .unwrap_or_else(|| pair.body.compute_aabb().center());
            let mut front = false;
            let mut approaching = false;
            if faces {
                for hit in rigid.solver_contacts.iter() {
                    let point = if sign > 0.0 { hit.anchor1 } else { hit.anchor2 };
                    if (center - point).dot(normal) >= -pair.surface.tolerance
                        || hit.dist >= -pair.surface.tolerance
                    {
                        front = true;
                        approaching |=
                            pair.relative_speed(context.bodies, point, self.dt) <= VELOCITY_EPSILON;
                    }
                }
            }
            if !front {
                let mut solver = self.state.lock_solver();
                let tracked = if touching {
                    &mut solver.natural
                } else {
                    &mut solver.pending_natural
                };
                tracked.insert(key);
            }
            suppress |= !approaching;
        }
        if suppress && let Some(rigid) = context.rigid_mut() {
            rigid.solver_contacts.clear();
        }
    }
}
