use std::sync::mpsc;

use bevy_ecs::{
    message::MessageCursor,
    prelude::{Entity, Message, Messages, Res, ResMut},
    system::SystemParam,
};
use nara_app::FixedTime;
use nara_core::Vec3;
use rapier3d::{
    geometry::ContactPair,
    math::Pose,
    parry::query::contact,
    prelude::{
        ColliderHandle, ColliderSet, CollisionEvent as RapierCollisionEvent,
        ContactForceEvent as RapierContactForceEvent, EventHandler, RigidBodySet, SoftBodySet,
        SoftBodyTearEvent,
    },
};

use super::PhysicsWorld3d;
use crate::{CollisionEvent, PhysicsAreaEvent3d, SensorEvent, scene_vector};

/// Representative geometry for a touching pair from the last fixed step. The point is in world
/// space, the normal points from `a` to `b`, and penetration is a nonnegative depth. A zero normal
/// denotes an overlap for which the narrow phase could not provide contact geometry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactPair3d {
    /// First collider in entity order.
    pub a: Entity,
    pub b: Entity,
    pub point: Vec3,
    pub normal: Vec3,
    pub penetration: f32,
    pub is_sensor: bool,
}

/// A contact or sensor overlap started or ended. Stop messages carry the geometry recorded on
/// entry, so they remain usable even if a collider was removed.
#[derive(Message, Clone, Copy, Debug, PartialEq)]
pub struct ContactEvent3d {
    pub a: Entity,
    pub b: Entity,
    /// World-space point in the current floating-origin basis at the time of reading.
    pub point: Vec3,
    pub normal: Vec3,
    pub penetration: f32,
    pub is_sensor: bool,
    pub started: bool,
}

/// Contact forces reported by Rapier on a fixed step. Vectors point from `a` toward `b`.
#[derive(Message, Clone, Copy, Debug, PartialEq)]
pub struct ContactForceEvent3d {
    /// First collider in entity order.
    pub a: Entity,
    pub b: Entity,
    /// Vector sum of the forces at the pair's contact points.
    pub total_force: Vec3,
    /// Sum of the scalar force magnitudes at all contact points.
    pub total_force_magnitude: f32,
    pub max_force_direction: Vec3,
    pub max_force_magnitude: f32,
}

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
        pair: Option<&ContactPair>,
    ) -> Self {
        let (Some(a), Some(b)) = (colliders.get(first), colliders.get(second)) else {
            return Self::default();
        };
        let (pose1, pose2) = (a.position(), b.position());
        if let Some((manifold, point)) = pair.and_then(ContactPair::find_deepest_contact) {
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
    /// Returns active solid contacts and sensor overlaps in entity order.
    pub fn contacts_with(&self, entity: Entity) -> Vec<ContactPair3d> {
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
        contacts.sort_unstable_by_key(|pair| (pair.a, pair.b, pair.is_sensor));
        contacts
    }

    fn contact_pair(
        &self,
        first: ColliderHandle,
        second: ColliderHandle,
        is_sensor: bool,
        geometry: ContactGeometry,
    ) -> Option<ContactPair3d> {
        let (a, b) = (self.collider_entity(first)?, self.collider_entity(second)?);
        Some(ContactPair3d {
            a: a.min(b),
            b: a.max(b),
            point: geometry.point,
            normal: if a <= b {
                geometry.normal
            } else {
                -geometry.normal
            },
            penetration: geometry.penetration,
            is_sensor,
        })
    }
}

type Collision = (RapierCollisionEvent, ContactGeometry);

struct Collector {
    collision_send: mpsc::Sender<Collision>,
    contact_force_send: mpsc::Sender<RapierContactForceEvent>,
}

impl EventHandler for Collector {
    fn handle_collision_event(
        &self,
        _: &RigidBodySet,
        colliders: &ColliderSet,
        event: RapierCollisionEvent,
        pair: Option<&ContactPair>,
    ) {
        // Capture start geometry here, while the manifold is still valid even on CCD substeps.
        let geometry = if event.started() {
            ContactGeometry::read(colliders, event.collider1(), event.collider2(), pair)
        } else {
            ContactGeometry::default()
        };
        let _ = self.collision_send.send((event, geometry));
    }

    fn handle_contact_force_event(
        &self,
        dt: f32,
        _: &RigidBodySet,
        _: &ColliderSet,
        contact_pair: &ContactPair,
        total_force_magnitude: f32,
    ) {
        let force =
            RapierContactForceEvent::from_contact_pair(dt, contact_pair, total_force_magnitude);
        let _ = self.contact_force_send.send(force);
    }

    fn handle_soft_body_tear_event(&self, _: &SoftBodySet, _: &SoftBodyTearEvent) {}
}

pub(crate) struct RapierEvents {
    collector: Collector,
    collision_recv: mpsc::Receiver<Collision>,
    contact_force_recv: mpsc::Receiver<RapierContactForceEvent>,
    contacts: Vec<ContactEvent3d>,
    forces: Vec<ContactForceEvent3d>,
}

impl Default for RapierEvents {
    fn default() -> Self {
        let (collision_send, collision_recv) = mpsc::channel();
        let (contact_force_send, contact_force_recv) = mpsc::channel();
        Self {
            collector: Collector {
                collision_send,
                contact_force_send,
            },
            collision_recv,
            contact_force_recv,
            contacts: Vec::new(),
            forces: Vec::new(),
        }
    }
}

#[derive(SystemParam)]
pub(crate) struct ContactMessages<'w> {
    collisions: ResMut<'w, Messages<CollisionEvent>>,
    sensors: ResMut<'w, Messages<SensorEvent>>,
    contacts: ResMut<'w, Messages<ContactEvent3d>>,
    forces: ResMut<'w, Messages<ContactForceEvent3d>>,
    pub(super) areas: ResMut<'w, Messages<PhysicsAreaEvent3d>>,
}

impl ContactMessages<'_> {
    pub(super) fn rebase_points(&mut self, delta: Vec3) {
        for contact in MessageCursor::default().read_mut(&mut self.contacts) {
            contact.point += delta;
        }
    }
}

impl RapierEvents {
    pub(super) fn handler(&self) -> &impl EventHandler {
        &self.collector
    }

    pub(super) fn publish(
        &mut self,
        physics: &mut PhysicsWorld3d,
        messages: &mut ContactMessages<'_>,
    ) {
        for (event, geometry) in self.collision_recv.try_iter() {
            let is_sensor = event.sensor();
            let Some(mut pair) =
                physics.contact_pair(event.collider1(), event.collider2(), is_sensor, geometry)
            else {
                continue;
            };
            let (a, b) = (pair.a, pair.b);
            let key = (a, b, is_sensor);
            let started = event.started();
            if started {
                physics.active_contacts.insert(key, pair);
            } else {
                pair = physics.active_contacts.remove(&key).unwrap_or(pair);
            }
            self.contacts.push(ContactEvent3d {
                a,
                b,
                point: pair.point,
                normal: pair.normal,
                penetration: pair.penetration,
                is_sensor,
                started,
            });
        }
        // CCD may emit several transitions for a pair in one tick. Keep their temporal order.
        self.contacts.sort_by_key(|event| (event.a, event.b));
        for &event in &self.contacts {
            let (a, b) = (event.a, event.b);
            messages.collisions.write(if event.started {
                CollisionEvent::Started(a, b)
            } else {
                CollisionEvent::Stopped(a, b)
            });
            if event.is_sensor {
                messages.sensors.write(if event.started {
                    SensorEvent::Entered(a, b)
                } else {
                    SensorEvent::Exited(a, b)
                });
            }
        }
        messages.contacts.write_batch(self.contacts.drain(..));

        self.forces
            .extend(self.contact_force_recv.try_iter().filter_map(|force| {
                let a = physics.collider_entity(force.collider1)?;
                let b = physics.collider_entity(force.collider2)?;
                let sign = if a <= b { 1.0 } else { -1.0 };
                Some(ContactForceEvent3d {
                    a: a.min(b),
                    b: a.max(b),
                    total_force: scene_vector(force.total_force) * sign,
                    total_force_magnitude: force.total_force_magnitude,
                    max_force_direction: scene_vector(force.max_force_direction) * sign,
                    max_force_magnitude: force.max_force_magnitude,
                })
            }));
        self.forces.sort_by_key(|event| (event.a, event.b));
        messages.forces.write_batch(self.forces.drain(..));
    }
}

pub(crate) fn advance_contact_events(
    time: Res<FixedTime>,
    mut contacts: ResMut<Messages<ContactEvent3d>>,
    mut forces: ResMut<Messages<ContactForceEvent3d>>,
    mut areas: ResMut<Messages<PhysicsAreaEvent3d>>,
) {
    if time.steps_this_frame() == 1 {
        contacts.update();
        forces.update();
        areas.update();
    }
}

#[cfg(test)]
mod tests {
    use bevy_ecs::{prelude::World, system::SystemState};
    use nara_app::App;
    use rapier3d::geometry::CollisionEventFlags;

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
            let mut state = SystemState::<(ResMut<PhysicsWorld3d>, ContactMessages)>::new(world);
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
                        .collision_send
                        .send((event, geometry))
                        .unwrap();
                }
                if flags.is_empty() {
                    events
                        .collector
                        .contact_force_send
                        .send(RapierContactForceEvent {
                            collider1: first,
                            collider2: second,
                            total_force: rapier3d::math::Vector::X,
                            total_force_magnitude: 1.0,
                            max_force_direction: rapier3d::math::Vector::X,
                            max_force_magnitude: 1.0,
                            started: true,
                        })
                        .unwrap();
                }
            }
            events.publish(&mut physics, &mut messages);
        }

        assert_eq!(
            drain::<CollisionEvent>(world),
            pairs
                .map(|(a, b)| [
                    CollisionEvent::Started(a, b),
                    CollisionEvent::Stopped(a, b),
                    CollisionEvent::Started(a, b)
                ])
                .concat()
        );
        assert_eq!(
            drain::<SensorEvent>(world),
            [pairs[0], pairs[2]]
                .map(|(a, b)| [
                    SensorEvent::Entered(a, b),
                    SensorEvent::Exited(a, b),
                    SensorEvent::Entered(a, b)
                ])
                .concat()
        );
        let contacts = drain::<ContactEvent3d>(world);
        assert_eq!(contacts.len(), pairs.len() * 3);
        for (index, ((a, b), transitions)) in
            pairs.into_iter().zip(contacts.chunks_exact(3)).enumerate()
        {
            let start = ContactEvent3d {
                a,
                b,
                point: Vec3::Y,
                normal: Vec3::NEG_X,
                penetration: 0.25,
                is_sensor: index % 2 == 0,
                started: true,
            };
            assert_eq!(
                transitions,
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

        use bevy_ecs::prelude::Component;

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
