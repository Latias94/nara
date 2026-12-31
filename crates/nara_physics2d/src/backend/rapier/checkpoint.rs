use super::*;

impl RapierWorld2d {
    pub(crate) fn checkpoint_copy(&self) -> Self {
        let Self {
            native,
            posture_residuals,
            pending_pushes,
            identity,
            #[cfg(test)]
                synced_last_tick: _,
            #[cfg(test)]
                written_back_last_tick: _,
            #[cfg(test)]
                writeback_candidates_last_tick: _,
            synchronized: _,
            configured,
            custom_gravity,
            areas,
            one_way,
            bodies,
            retired_order,
            collider_entities,
            active_contacts,
            pending_rebase_contacts,
            removed_colliders,
            visual_bodies,
            moving_bodies,
            awake,
            writeback: _,
            velocity_kinematics,
            committed_tick,
            errors,
            joints,
            joint_errors,
        } = self;
        Self {
            native: clone_native(native),
            posture_residuals: posture_residuals.clone(),
            pending_pushes: pending_pushes.clone(),
            identity: identity.clone(),
            #[cfg(test)]
            synced_last_tick: 0,
            #[cfg(test)]
            written_back_last_tick: 0,
            #[cfg(test)]
            writeback_candidates_last_tick: 0,
            synchronized: false,
            configured: *configured,
            custom_gravity: *custom_gravity,
            areas: areas.clone(),
            one_way: one_way.clone(),
            bodies: bodies.clone(),
            retired_order: retired_order.clone(),
            collider_entities: collider_entities.clone(),
            active_contacts: active_contacts.clone(),
            pending_rebase_contacts: pending_rebase_contacts.clone(),
            removed_colliders: removed_colliders.clone(),
            visual_bodies: visual_bodies.clone(),
            moving_bodies: moving_bodies.clone(),
            awake: awake.clone(),
            writeback: Vec::new(),
            velocity_kinematics: velocity_kinematics.clone(),
            committed_tick: *committed_tick,
            errors: errors.clone(),
            joints: joints.clone(),
            joint_errors: joint_errors.clone(),
        }
    }

    pub(crate) fn encode_solver_state(&self, entities: &[Entity], out: &mut FixedBytes<'_>) {
        out.f32(self.native.integration_parameters.dt);
        self.encode_pending_pushes(out);
        out.flag(self.configured);
        out.flag(self.custom_gravity);
        out.floats(self.gravity().to_array());
        out.f32(self.pixels_per_meter());
        let transitions: Vec<_> = self
            .pending_rebase_contacts
            .iter()
            .map(|&(pair, started)| (pair.ordered_by(|e| out.order(e)), started))
            .collect();
        nara_physics::encode_contact_transitions(&transitions, out, |v| v.to_array());
        nara_physics::encode_active_contacts(&self.active_contacts, out, |v| v.to_array());
        self.one_way.encode(&self.native.colliders, out);
        self.areas.encode(out);
        for &e in entities {
            let joint = self.joints.get(&e);
            out.option(
                joint.and_then(|entry| self.native.impulse_joints.get(entry.handle)),
                |out, j| {
                    out.option(joint.and_then(|entry| entry.motor), |out, motor| {
                        motor.encode_motor(out)
                    });
                    for i in 0..3 {
                        out.f32(j.impulses[i]);
                        out.f32(j.data.motors[i].impulse);
                        out.f32(j.data.limits[i].impulse);
                    }
                },
            );
            out.option(self.bodies.get(&e), |out, entry| {
                let body = &self.native.bodies[entry.handle];
                let sleep = body.activation();
                out.tag(body.body_type() as u8 | (u8::from(entry.parked) << 7));
                if entry.parked {
                    out.flag(entry.explicit_body);
                }
                out.tag(body.dominance_group() as u8);
                out.tag(body.locked_axes().bits());
                out.flag(body.is_ccd_enabled());
                out.floats([
                    body.gravity_scale(),
                    body.linear_damping(),
                    body.angular_damping(),
                    body.mass(),
                    sleep.angular_threshold,
                    sleep.normalized_linear_threshold,
                    sleep.time_until_sleep,
                    sleep.time_since_can_sleep,
                ]);
                out.floats(body.user_force().to_array());
                out.f32(body.user_torque());
                encode_pose(out, PhysicsPose2d::from_native(body.next_position()));
                encode_pose(out, entry.pose.previous);
                encode_pose(out, entry.pose.current);
                out.option(entry.pose.character_target, |out, motor| {
                    encode_pose(out, motor.target);
                    for snapshot in [motor.before, motor.written] {
                        out.floats(snapshot.translation.to_array());
                        out.quat(snapshot.rotation.to_array());
                        out.floats(snapshot.scale.to_array());
                    }
                });
                out.option(self.posture_residuals.get(&e), |out, residual| {
                    for &axis in residual {
                        out.f64(axis);
                    }
                });
                out.flag(entry.pose.snap);
                out.u64(if body.is_fixed() {
                    entry.pose.tick
                } else {
                    self.committed_tick
                });

                out.option(entry.collider.as_ref(), |out, c| {
                    let collider = &self.native.colliders[c.handle];
                    out.flag(collider.is_sensor());
                    out.floats([
                        collider.friction(),
                        collider.restitution(),
                        collider.density(),
                    ]);
                    let groups = collider.collision_groups();
                    out.u64(groups.memberships.bits().into());
                    out.u64(groups.filter.bits().into());
                    encode_pose(out, PhysicsPose2d::from_native(collider.position()));
                });
            });
        }
        let id = |handle| {
            self.collider_entities
                .get(&handle)
                .map(|&e| out.order(e))
                .unwrap_or(u64::MAX)
        };
        let mut pairs: Vec<_> = self
            .native
            .narrow_phase
            .contact_pairs()
            .filter_map(|pair| {
                let (a, b) = (id(pair.collider1), id(pair.collider2));
                (a != u64::MAX && b != u64::MAX).then_some(((a.min(b), a.max(b)), a > b, pair))
            })
            .collect();
        pairs.sort_unstable_by_key(|p| p.0);
        out.len_prefix(pairs.len());
        for ((a, b), flipped, pair) in pairs {
            out.u64(a);
            out.u64(b);
            for manifolds in [pair.manifolds(), pair.solver_manifolds()] {
                encode_manifolds(out, manifolds, flipped);
            }
        }
    }
}

// A native pair can be visited from either endpoint. Swap local anchors and lever arms
// together. Both the tangent basis and impulse vector reverse, so the scalar stays put.
fn encode_manifolds(
    out: &mut FixedBytes<'_>,
    manifolds: &[rapier2d::geometry::ContactManifold],
    flipped: bool,
) {
    // Use the actual encoded fields as the total key, including coincident warm starts.
    // Normalize signed zero just as FixedBytes does, and let floats() reject nonfinite input.
    let bits = |v: f32| (v + 0.0).to_bits();
    let mut records = Vec::with_capacity(manifolds.len());
    for m in manifolds {
        let (first, second, normal) = if flipped {
            (m.subshape2, m.subshape1, -m.data.normal)
        } else {
            (m.subshape1, m.subshape2, m.data.normal)
        };
        let mut points = Vec::with_capacity(m.points.len());
        for p in &m.points {
            let data = &p.data;
            let (a, b, da, db) = if flipped {
                (p.local_p2, p.local_p1, data.solver_dp2, data.solver_dp1)
            } else {
                (p.local_p1, p.local_p2, data.solver_dp1, data.solver_dp2)
            };
            points.push(
                [
                    a.x,
                    a.y,
                    b.x,
                    b.y,
                    p.dist,
                    data.impulse,
                    data.warmstart_impulse,
                    data.tangent_impulse[0],
                    data.warmstart_tangent_impulse[0],
                    da.x,
                    da.y,
                    db.x,
                    db.y,
                ]
                .map(bits),
            );
        }
        points.sort_unstable();
        records.push((first, second, normal.to_array().map(bits), points));
    }
    records.sort_unstable();
    out.len_prefix(records.len());
    for (first, second, normal, points) in records {
        out.u64(first.into());
        out.u64(second.into());
        out.floats(normal.map(f32::from_bits));
        out.len_prefix(points.len());
        for point in points {
            out.floats(point.map(f32::from_bits));
        }
    }
}

fn clone_native(world: &PhysicsWorld) -> PhysicsWorld {
    let PhysicsWorld {
        gravity,
        integration_parameters,
        physics_pipeline: _,
        collision_pipeline: _,
        islands,
        broad_phase,
        narrow_phase,
        bodies,
        colliders,
        impulse_joints,
        multibody_joints,
        soft_bodies,
        ccd_solver,
    } = world;
    PhysicsWorld {
        gravity: *gravity,
        integration_parameters: *integration_parameters,
        physics_pipeline: Default::default(),
        collision_pipeline: Default::default(),
        islands: islands.clone(),
        broad_phase: broad_phase.clone(),
        narrow_phase: narrow_phase.clone(),
        bodies: bodies.clone(),
        colliders: colliders.clone(),
        impulse_joints: impulse_joints.clone(),
        multibody_joints: multibody_joints.clone(),
        soft_bodies: soft_bodies.clone(),
        ccd_solver: ccd_solver.clone(),
    }
}

fn encode_pose(out: &mut FixedBytes<'_>, value: PhysicsPose2d) {
    out.floats(value.translation.to_array());
    out.f32(value.rotation);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifold_encoding_is_independent_of_visit_order_and_endpoint_direction() {
        use rapier2d::{
            geometry::{Contact, ContactManifold},
            parry::shape::PackedFeatureId,
        };
        let encode = |manifolds: &[ContactManifold], flipped| {
            let mut out = FixedBytes::new(&|_| None);
            encode_manifolds(&mut out, manifolds, flipped);
            out.try_finish().unwrap()
        };
        let manifold = |flipped: bool, impulses: [f32; 2]| {
            let (a, b) = if flipped { (2, 1) } else { (1, 2) };
            let mut m = ContactManifold::with_data(a, b, Default::default());
            m.data.normal = if flipped { -Vector::X } else { Vector::X };
            for impulse in impulses {
                let mut contact = Contact::flipped(
                    Vector::X,
                    Vector::Y,
                    PackedFeatureId::UNKNOWN,
                    PackedFeatureId::UNKNOWN,
                    -0.25,
                    flipped,
                );
                contact.data.solver_dp1 = contact.local_p1;
                contact.data.solver_dp2 = contact.local_p2;
                contact.data.warmstart_tangent_impulse[0] = impulse;
                m.points.push(contact);
            }
            m
        };
        let canonical = encode(
            &[manifold(false, [0.5, 0.25]), manifold(false, [0.0, 0.5])],
            false,
        );
        let mut reversed = [manifold(true, [0.5, 0.0]), manifold(true, [0.25, 0.5])];
        assert_eq!(canonical, encode(&reversed, true));
        reversed[1].points[0].data.solver_dp2.x += 1.0;
        assert_ne!(canonical, encode(&reversed, true));
    }

    #[test]
    fn digest_normalizes_pairs_and_preserves_same_pair_transition_order() {
        let mut ecs = nara_ecs::World::new();
        let [a, b, c, untracked] = std::array::from_fn(|_| ecs.spawn_empty().id());
        let digest = |world: &RapierWorld2d| {
            let order = |e| [a, b, c].iter().position(|&id| e == id).map(|i| i as u64);
            let mut out = FixedBytes::new(&order);
            world.encode_solver_state(&[a, b, c], &mut out);
            out.try_finish().unwrap()
        };
        let pair = ContactPair {
            a,
            b,
            normal: Vec2::X,
            point: Vec2::Y,
            penetration: 0.5,
            is_sensor: false,
        };
        let reverse = ContactPair {
            a: b,
            b: a,
            normal: -pair.normal,
            ..pair
        };
        let other = ContactPair { b: c, ..pair };
        let ignored = ContactPair {
            b: untracked,
            ..pair
        };
        let mut first = RapierWorld2d::default();
        first
            .pending_rebase_contacts
            .extend([(pair, true), (other, true), (pair, false)]);
        let mut second = RapierWorld2d::default();
        second.pending_rebase_contacts.extend([
            (other, true),
            (reverse, true),
            (reverse, false),
            (ignored, true),
        ]);
        second.active_contacts.transition(ignored, true);
        assert_eq!(digest(&first), digest(&second));
        second.pending_rebase_contacts.swap(1, 2);
        assert_ne!(digest(&first), digest(&second));
        second.pending_rebase_contacts.swap(1, 2);
        first.active_contacts.transition(pair, true);
        assert_ne!(digest(&first), digest(&second));
        second.active_contacts.transition(reverse, true);
        assert_eq!(digest(&first), digest(&second));
        first.native.gravity.x += 1.0;
        assert_ne!(digest(&first), digest(&second));
        second.native.gravity = first.native.gravity;
        second.native.integration_parameters.length_unit *= 2.0;
        assert_ne!(digest(&first), digest(&second));
    }
}
