use std::sync::Mutex;

use nara_core::Vec3;
use nara_ecs::Entity;
use rapier3d::dynamics::FrictionModel;
use rapier3d::{
    geometry::ContactPair as RapierContactPair,
    math::Pose,
    parry::query::contact,
    prelude::{
        ColliderHandle, ColliderSet, CollisionEvent as RapierCollisionEvent,
        ContactForceEvent as RapierContactForceEvent, EventHandler, RigidBodySet, SoftBodySet,
        SoftBodyTearEvent,
    },
};

use super::PhysicsWorld3d;
use crate::scene_vector;
use crate::{ContactForceEvent3d, ImpactEvent3d, events::PhysicsMessages3d};
use nara_physics::{ContactManifold, ContactPair, ContactPoint};

#[derive(Clone, Copy, Default)]
struct ContactGeometry {
    point: Vec3,
    normal: Vec3,
    penetration: f32,
}

impl ContactGeometry {
    fn read(
        colliders: &ColliderSet,
        first: ColliderHandle,
        second: ColliderHandle,
        pair: Option<&RapierContactPair>,
    ) -> Self {
        let (Some(a), Some(b)) = (colliders.get(first), colliders.get(second)) else {
            return Self::default();
        };
        let (pose1, pose2) = (a.position(), b.position());
        if let Some((manifold, point)) = pair.and_then(RapierContactPair::find_deepest_contact) {
            let part1 = *pose1 * manifold.subshape_pos1().copied().unwrap_or(Pose::IDENTITY);
            let part2 = *pose2 * manifold.subshape_pos2().copied().unwrap_or(Pose::IDENTITY);
            return Self {
                point: scene_vector(
                    (part1 * point.local_p1) * 0.5 + (part2 * point.local_p2) * 0.5,
                ),
                normal: scene_vector(manifold.data.normal),
                penetration: (-point.dist).max(0.0),
            };
        }
        if let Ok(Some(hit)) = contact(pose1, a.shape(), pose2, b.shape(), 0.0) {
            return Self {
                point: scene_vector(hit.point1 * 0.5 + hit.point2 * 0.5),
                normal: scene_vector(hit.normal1),
                penetration: (-hit.dist).max(0.0),
            };
        }
        Self {
            point: scene_vector(pose1.translation * 0.5 + pose2.translation * 0.5),
            ..Self::default()
        }
    }
}

impl PhysicsWorld3d {
    /// Enable per-contact Coulomb friction for fully accumulated tangent telemetry.
    /// Select before the first step. This changes friction response. The default grouped
    /// model preserves existing simulation behavior and exposes only the final iteration.
    pub fn enable_per_contact_friction(&mut self) {
        self.native.integration_parameters.friction_model = FrictionModel::Coulomb;
    }

    /// Active non-sensor patches for this unordered pair at the last committed fixed step.
    /// Reads the checkpointed solver state, including sleeping contacts.
    pub fn contact_manifolds(&self, first: Entity, second: Entity) -> Vec<ContactManifold<Vec3>> {
        let handle = |entity| {
            self.bodies
                .get(&entity)?
                .collider
                .as_ref()
                .map(|c| c.handle)
        };
        let Some(pair) = handle(first)
            .zip(handle(second))
            .and_then(|(a, b)| self.native.contact_pair(a, b))
        else {
            return Vec::new();
        };
        let (a, b) = if self.entity_order(first) <= self.entity_order(second) {
            (first, second)
        } else {
            (second, first)
        };
        let flip = self.collider_entity(pair.collider1) != Some(a);
        pair.solver_manifolds()
            .iter()
            .filter(|m| !m.data.solver_contacts.is_empty())
            .map(|m| {
                let normal = scene_vector(m.data.normal);
                let points = solved_points(&self.native.colliders, pair, m)
                    .map(|(mut p, _, _)| {
                        if flip {
                            std::mem::swap(&mut p.local_a, &mut p.local_b);
                            std::mem::swap(&mut p.world_a, &mut p.world_b);
                        }
                        p
                    })
                    .collect();
                ContactManifold {
                    a,
                    b,
                    normal: if flip { -normal } else { normal },
                    points,
                }
            })
            .collect()
    }

    /// Returns active solid contacts and sensor overlaps in identity order.
    pub fn contacts_with(&self, entity: Entity) -> Vec<ContactPair<Vec3>> {
        let Some(collider) = self
            .bodies
            .get(&entity)
            .and_then(|body| body.collider.as_ref())
        else {
            return Vec::new();
        };
        let handle = collider.handle;
        let solids = self
            .native
            .contact_pairs_with(handle)
            .filter(|pair| pair.has_any_active_contact())
            .filter_map(|pair| {
                let (first, second) = (pair.collider1, pair.collider2);
                let geometry =
                    ContactGeometry::read(&self.native.colliders, first, second, Some(pair));
                self.contact_pair(first, second, false, geometry)
            });
        let sensors = self
            .native
            .intersection_pairs_with(handle)
            .filter(|&(_, _, _, _, overlapping)| overlapping)
            .filter_map(|(first, _, second, _, _)| {
                let geometry = ContactGeometry::read(&self.native.colliders, first, second, None);
                self.contact_pair(first, second, true, geometry)
            });
        let mut contacts: Vec<_> = solids.chain(sensors).collect();
        contacts.sort_unstable_by_key(|pair| {
            (
                self.entity_order(pair.a),
                self.entity_order(pair.b),
                pair.is_sensor,
            )
        });
        contacts
    }

    fn contact_pair(
        &self,
        first: ColliderHandle,
        second: ColliderHandle,
        is_sensor: bool,
        geometry: ContactGeometry,
    ) -> Option<ContactPair<Vec3>> {
        let (a, b) = (self.collider_entity(first)?, self.collider_entity(second)?);
        let pair = ContactPair {
            a,
            b,
            point: geometry.point,
            normal: geometry.normal,
            penetration: geometry.penetration,
            is_sensor,
        };
        Some(pair.ordered_by(|entity| self.entity_order(entity)))
    }
}

// Use the solver's selected points (including clustered compound patches), excluding
// discarded predictions and contacts suppressed by hooks.
fn solved_points<'a>(
    colliders: &'a ColliderSet,
    pair: &RapierContactPair,
    m: &'a rapier3d::geometry::ContactManifold,
) -> impl Iterator<Item = (ContactPoint<Vec3>, f32, f32)> + 'a {
    let pose_a = *colliders[pair.collider1].position();
    let pose_b = *colliders[pair.collider2].position();
    let part_a = m.subshape_pos1().copied().unwrap_or(Pose::IDENTITY);
    let part_b = m.subshape_pos2().copied().unwrap_or(Pose::IDENTITY);
    m.data.solver_contacts.iter().map(move |c| {
        let p = &m.points[c.contact_indices()[0] as usize];
        let local_a = part_a * p.local_p1;
        let local_b = part_b * p.local_p2;
        let world_a = scene_vector(pose_a * local_a);
        let world_b = scene_vector(pose_b * local_b);
        let distance = (world_b - world_a).dot(scene_vector(m.data.normal));
        (
            ContactPoint {
                local_a: scene_vector(local_a),
                local_b: scene_vector(local_b),
                world_a,
                world_b,
                distance,
            },
            p.data.impulse,
            p.data.tangent_impulse.norm(),
        )
    })
}

#[derive(Default)]
struct SolvedImpact {
    point: Vec3,
    normal: Vec3,
    total: f32,
    peak: f32,
    tangent: f32,
    grouped_tangent: f32,
}

impl SolvedImpact {
    fn read(colliders: &ColliderSet, pair: &RapierContactPair) -> Self {
        let mut impact = Self::default();
        for m in pair.solver_manifolds() {
            // The grouped solver copies one solved friction vector to every point of
            // each four-contact constraint. Count it once, excluding twist torque.
            for chunk in m.data.solver_contacts.chunks(4) {
                let p = &m.points[chunk[0].contact_indices()[0] as usize];
                impact.grouped_tangent += p.data.warmstart_tangent_world.length();
            }
            for (p, impulse, tangent) in solved_points(colliders, pair, m) {
                impact.total += impulse;
                impact.tangent += tangent;
                if impulse > impact.peak {
                    impact.peak = impulse;
                    impact.normal = scene_vector(m.data.normal);
                    impact.point = p.world_a * 0.5 + p.world_b * 0.5;
                }
            }
        }
        impact
    }
}

type Collision = (RapierCollisionEvent, ContactGeometry);

// Rapier lends callbacks a shared handler, then returns exclusive access for
// publication. Drain the same buffers each step instead of allocating channel blocks.
#[derive(Default)]
struct Collector {
    collisions: Mutex<Vec<Collision>>,
    forces: Mutex<Vec<(RapierContactForceEvent, SolvedImpact)>>,
}

impl EventHandler for Collector {
    fn handle_collision_event(
        &self,
        _: &RigidBodySet,
        colliders: &ColliderSet,
        event: RapierCollisionEvent,
        pair: Option<&RapierContactPair>,
    ) {
        // Capture start geometry here, while the manifold is still valid even on CCD substeps.
        let geometry = if event.started() {
            ContactGeometry::read(colliders, event.collider1(), event.collider2(), pair)
        } else {
            ContactGeometry::default()
        };
        self.collisions.lock().unwrap().push((event, geometry));
    }

    fn handle_contact_force_event(
        &self,
        dt: f32,
        _: &RigidBodySet,
        colliders: &ColliderSet,
        contact_pair: &RapierContactPair,
        total_force_magnitude: f32,
    ) {
        let force =
            RapierContactForceEvent::from_contact_pair(dt, contact_pair, total_force_magnitude);
        let impact = SolvedImpact::read(colliders, contact_pair);
        self.forces.lock().unwrap().push((force, impact));
    }

    fn handle_soft_body_tear_event(&self, _: &SoftBodySet, _: &SoftBodyTearEvent) {}
}

#[derive(Default)]
pub(crate) struct RapierEvents {
    collector: Collector,
    contacts: Vec<(ContactPair<Vec3>, bool)>,
    forces: Vec<(usize, ContactForceEvent3d, SolvedImpact)>,
}

impl RapierEvents {
    pub(super) fn handler(&self) -> &impl EventHandler {
        &self.collector
    }

    fn collect_contacts(&mut self, physics: &mut PhysicsWorld3d) {
        for (event, geometry) in self.collector.collisions.get_mut().unwrap().drain(..) {
            let is_sensor = event.sensor();
            let Some(pair) =
                physics.contact_pair(event.collider1(), event.collider2(), is_sensor, geometry)
            else {
                continue;
            };
            self.contacts
                .extend(physics.active_contacts.transition(pair, event.started()));
        }
    }

    pub(super) fn queue_rebase_contacts(&mut self, physics: &mut PhysicsWorld3d) {
        self.collect_contacts(physics);
        physics.pending_rebase_contacts.append(&mut self.contacts);
    }

    pub(super) fn publish(
        &mut self,
        physics: &mut PhysicsWorld3d,
        messages: &mut PhysicsMessages3d<'_>,
    ) {
        self.contacts.append(&mut physics.pending_rebase_contacts);
        self.collect_contacts(physics);
        let contacts = nara_physics::drain_contact_transitions(&mut self.contacts, |entity| {
            physics.entity_order(entity)
        });
        messages.write_contacts(contacts);

        self.forces.extend(
            self.collector
                .forces
                .get_mut()
                .unwrap()
                .drain(..)
                .enumerate()
                .filter_map(|(index, (force, mut impact))| {
                    let a = physics.collider_entity(force.collider1)?;
                    let b = physics.collider_entity(force.collider2)?;
                    let (a, b, sign) = if physics.entity_order(a) <= physics.entity_order(b) {
                        (a, b, 1.0)
                    } else {
                        (b, a, -1.0)
                    };
                    impact.normal *= sign;
                    Some((
                        index,
                        ContactForceEvent3d {
                            a,
                            b,
                            total_force: scene_vector(force.total_force) * sign,
                            total_force_magnitude: force.total_force_magnitude,
                            max_force_direction: scene_vector(force.max_force_direction) * sign,
                            max_force_magnitude: force.max_force_magnitude,
                        },
                        impact,
                    ))
                }),
        );
        // Keep callback order for equal pairs without stable sort scratch.
        self.forces.sort_unstable_by_key(|(index, event, _)| {
            (
                physics.entity_order(event.a),
                physics.entity_order(event.b),
                *index,
            )
        });
        for (_, force, impact) in self.forces.drain(..) {
            if impact.peak > 0.0 {
                let accumulated =
                    physics.native.integration_parameters.friction_model == FrictionModel::Coulomb;
                messages.impacts.write(ImpactEvent3d {
                    a: force.a,
                    b: force.b,
                    point: impact.point,
                    normal: impact.normal,
                    total_normal_impulse: impact.total,
                    max_normal_impulse: impact.peak,
                    total_tangent_impulse: if accumulated {
                        impact.tangent
                    } else {
                        impact.grouped_tangent
                    },
                    tangent_impulse_is_accumulated: accumulated,
                });
            }
            messages.forces.write(force);
        }
    }
}

#[cfg(test)]
mod tests {
    use nara_app::App;
    use nara_ecs::{World, bevy_ecs::system::SystemState};
    use rapier3d::geometry::CollisionEventFlags;

    use crate::{CollisionEvent3d, ContactEvent3d, SensorEvent3d};
    use nara_ecs::{Message, Messages, ResMut};

    use super::*;
    use crate::Physics3dPlugin;

    fn drain<M: Message>(world: &mut World) -> Vec<M> {
        world.resource_mut::<Messages<M>>().drain().collect()
    }

    #[test]
    fn publishes_canonical_pairs_and_preserves_same_pair_transitions() {
        let mut app = App::new();
        app.add_plugin(Physics3dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let mut pairs: [(Entity, Entity); 4] = std::array::from_fn(|_| {
            let a = world.spawn_empty().id();
            let b = world.spawn_empty().id();
            (a.min(b), a.max(b))
        });
        pairs.sort_unstable();

        let mut events = RapierEvents::default();
        {
            let mut state = SystemState::<(ResMut<PhysicsWorld3d>, PhysicsMessages3d)>::new(world);
            let (mut physics, mut messages) = state.get_mut(world).unwrap();
            // Queue pairs in reverse order and send their collider handles in the opposite orientation.
            for (index, &(a, b)) in pairs.iter().enumerate().rev() {
                let first = ColliderHandle::from_raw_parts(index as u32 * 2, 0);
                let second = ColliderHandle::from_raw_parts(index as u32 * 2 + 1, 0);
                physics.collider_entities.insert(first, b);
                physics.collider_entities.insert(second, a);
                let flags = if index % 2 == 0 {
                    CollisionEventFlags::SENSOR
                } else {
                    CollisionEventFlags::empty()
                };
                let geometry = ContactGeometry {
                    point: Vec3::Y,
                    normal: Vec3::X,
                    penetration: 0.25,
                };
                let start = RapierCollisionEvent::Started(first, second, flags);
                let stop = RapierCollisionEvent::Stopped(first, second, flags);
                for event in [start, stop, start] {
                    let geometry = if event.started() {
                        geometry
                    } else {
                        ContactGeometry::default()
                    };
                    events
                        .collector
                        .collisions
                        .get_mut()
                        .unwrap()
                        .push((event, geometry));
                }
                if flags.is_empty() {
                    events.collector.forces.get_mut().unwrap().push((
                        RapierContactForceEvent {
                            collider1: first,
                            collider2: second,
                            total_force: rapier3d::math::Vector::X,
                            total_force_magnitude: 1.0,
                            max_force_direction: rapier3d::math::Vector::X,
                            max_force_magnitude: 1.0,
                            started: true,
                        },
                        SolvedImpact::default(),
                    ));
                }
            }
            events.publish(&mut physics, &mut messages);
        }

        let solids = [pairs[1], pairs[3]];
        assert_eq!(
            drain::<CollisionEvent3d>(world),
            solids
                .map(|(a, b)| [
                    CollisionEvent3d::Started { a, b },
                    CollisionEvent3d::Stopped { a, b },
                    CollisionEvent3d::Started { a, b }
                ])
                .concat()
        );
        assert_eq!(
            drain::<SensorEvent3d>(world),
            [pairs[0], pairs[2]]
                .map(|(a, b)| [
                    SensorEvent3d::Entered { a, b },
                    SensorEvent3d::Exited { a, b },
                    SensorEvent3d::Entered { a, b }
                ])
                .concat()
        );
        let contacts = drain::<ContactEvent3d>(world);
        assert_eq!(contacts.len(), solids.len() * 3);
        for ((a, b), transitions) in solids.into_iter().zip(contacts.as_chunks::<3>().0.iter()) {
            let start = ContactEvent3d {
                a,
                b,
                point: Vec3::Y,
                normal: Vec3::NEG_X,
                penetration: 0.25,
                started: true,
            };
            assert_eq!(
                *transitions,
                [
                    start,
                    ContactEvent3d {
                        started: false,
                        ..start
                    },
                    start
                ]
            );
        }
        assert_eq!(
            drain::<ContactForceEvent3d>(world)
                .into_iter()
                .map(|event| {
                    assert_eq!(event.total_force, Vec3::NEG_X);
                    (event.a, event.b)
                })
                .collect::<Vec<_>>(),
            [pairs[1], pairs[3]]
        );
    }

    #[test]
    fn retiring_multiple_bodies_and_joints_reuses_native_slots_in_entity_order() {
        use std::time::Duration;

        use nara_ecs::Component;

        use crate::{Collider3d, Joint3d, JointKind3d, RigidBody3d};

        #[derive(Component)]
        struct AlternateArchetype;

        let mut app = App::new();
        app.add_plugin(Physics3dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let anchor = world.spawn(RigidBody3d::Static).id();
        let bodies: [Entity; 8] = std::array::from_fn(|index| {
            let mut body = world.spawn_empty();
            if index % 2 == 0 {
                body.insert(AlternateArchetype);
            }
            body.id()
        });
        let owners = bodies.map(|_| world.spawn_empty().id());
        let insert_bodies_and_joints = |app: &mut App| {
            let world = app.world_mut().unwrap();
            for (body, owner) in bodies.into_iter().zip(owners).rev() {
                world
                    .entity_mut(body)
                    .insert((RigidBody3d::Static, Collider3d::Sphere { radius: 0.5 }));
                world
                    .entity_mut(owner)
                    .insert(Joint3d::new(anchor, body, JointKind3d::Fixed));
            }
        };
        let body_slots = |app: &App| {
            let physics = app.world().resource::<PhysicsWorld3d>();
            bodies.map(|entity| {
                let entry = &physics.bodies[&entity];
                (
                    entry.handle.into_raw_parts().0,
                    entry.collider.as_ref().unwrap().handle.into_raw_parts().0,
                )
            })
        };
        let joint_slots = |app: &App| {
            let physics = app.world().resource::<PhysicsWorld3d>();
            owners.map(|owner| physics.joints.handle(owner).unwrap().into_raw_parts().0)
        };
        let step = Duration::from_millis(10);
        insert_bodies_and_joints(&mut app);
        app.step_fixed(step).unwrap();
        let mut initial_bodies = body_slots(&app);
        let mut initial_joints = joint_slots(&app);
        assert!(
            initial_bodies
                .windows(2)
                .all(|pair| pair[0].0 < pair[1].0 && pair[0].1 < pair[1].1)
        );
        assert!(initial_joints.is_sorted());

        for owner in owners.into_iter().rev() {
            app.world_mut()
                .unwrap()
                .entity_mut(owner)
                .remove::<Joint3d>();
        }
        app.step_fixed(step).unwrap();
        assert!(owners.iter().all(|&owner| {
            !app.world()
                .resource::<PhysicsWorld3d>()
                .contains_joint(owner)
        }));
        insert_bodies_and_joints(&mut app);
        app.step_fixed(step).unwrap();
        initial_joints.reverse();
        assert_eq!(joint_slots(&app), initial_joints);

        for body in bodies.into_iter().rev() {
            app.world_mut()
                .unwrap()
                .entity_mut(body)
                .remove::<(RigidBody3d, Collider3d)>();
        }
        app.step_fixed(step).unwrap();
        assert!(bodies.iter().all(|&body| {
            app.world()
                .resource::<PhysicsWorld3d>()
                .body_pose(body)
                .is_none()
        }));
        insert_bodies_and_joints(&mut app);
        app.step_fixed(step).unwrap();
        // Rapier's free list returns slots in reverse removal order.
        initial_bodies.reverse();
        assert_eq!(body_slots(&app), initial_bodies);
    }
}
