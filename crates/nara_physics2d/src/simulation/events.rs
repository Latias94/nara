use std::{collections::HashMap, sync::mpsc};

use nara_core::Vec2;
use nara_ecs::Entity;
use rapier2d::{
    geometry::ContactPair as RapierContactPair,
    math::Pose,
    parry::query::contact,
    prelude::{
        ColliderHandle, ColliderSet, CollisionEvent as RapierCollisionEvent,
        ContactForceEvent as RapierContactForceEvent, EventHandler, RigidBodySet, SoftBodySet,
        SoftBodyTearEvent,
    },
};

use super::PhysicsWorld2d;
use crate::scene_vector;
use nara_physics::{
    ContactEvent, ContactForceEvent, ContactPair, PhysicsDimension, PhysicsMessages,
};

#[derive(Clone, Copy, Default)]
struct ContactGeometry {
    point: Vec2,
    normal: Vec2,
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

impl PhysicsWorld2d {
    /// Returns active solid contacts and sensor overlaps in entity order.
    pub fn contacts_with(&self, entity: Entity) -> Vec<ContactPair<Vec2>> {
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
    ) -> Option<ContactPair<Vec2>> {
        let (a, b) = (self.collider_entity(first)?, self.collider_entity(second)?);
        Some(ContactPair {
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
        pair: Option<&RapierContactPair>,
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
        contact_pair: &RapierContactPair,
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
    active: HashMap<(Entity, Entity, bool), ContactPair<Vec2>>,
    contacts: Vec<ContactEvent>,
    forces: Vec<ContactForceEvent>,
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
            active: HashMap::new(),
            contacts: Vec::new(),
            forces: Vec::new(),
        }
    }
}

impl RapierEvents {
    pub(super) fn handler(&self) -> &impl EventHandler {
        &self.collector
    }

    pub(super) fn publish(&mut self, physics: &PhysicsWorld2d, messages: &mut PhysicsMessages<'_>) {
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
                self.active.insert(key, pair);
            } else {
                pair = self.active.remove(&key).unwrap_or(pair);
            }
            self.contacts.push(ContactEvent {
                dimension: PhysicsDimension::TwoD,
                a,
                b,
                point: pair.point.extend(0.0),
                normal: pair.normal.extend(0.0),
                penetration: pair.penetration,
                is_sensor,
                started,
            });
        }
        // CCD may emit several transitions for a pair in one tick. Keep their temporal order.
        self.contacts.sort_by_key(|event| (event.a, event.b));
        messages.write_contacts(self.contacts.drain(..));

        self.forces
            .extend(self.contact_force_recv.try_iter().filter_map(|force| {
                let a = physics.collider_entity(force.collider1)?;
                let b = physics.collider_entity(force.collider2)?;
                let sign = if a <= b { 1.0 } else { -1.0 };
                Some(ContactForceEvent {
                    dimension: PhysicsDimension::TwoD,
                    a: a.min(b),
                    b: a.max(b),
                    total_force: (scene_vector(force.total_force) * sign).extend(0.0),
                    total_force_magnitude: force.total_force_magnitude,
                    max_force_direction: (scene_vector(force.max_force_direction) * sign)
                        .extend(0.0),
                    max_force_magnitude: force.max_force_magnitude,
                })
            }));
        self.forces.sort_by_key(|event| (event.a, event.b));
        messages.forces.write_batch(self.forces.drain(..));
    }
}

#[cfg(test)]
mod tests {
    use nara_app::App;
    use nara_core::Vec3;
    use nara_ecs::{World, bevy_ecs::system::SystemState};
    use rapier2d::geometry::CollisionEventFlags;

    use nara_ecs::{Message, Messages, ResMut};
    use nara_physics::{CollisionEvent, SensorEvent};

    use super::*;
    use crate::Physics2dPlugin;

    fn drain<M: Message>(world: &mut World) -> Vec<M> {
        world.resource_mut::<Messages<M>>().drain().collect()
    }

    #[test]
    fn publishes_canonical_pairs_and_preserves_same_pair_transitions() {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let mut pairs: [(Entity, Entity); 4] = std::array::from_fn(|_| {
            let a = world.spawn_empty().id();
            let b = world.spawn_empty().id();
            (a.min(b), a.max(b))
        });
        pairs.sort_unstable();

        let mut events = RapierEvents::default();
        {
            let mut state = SystemState::<(ResMut<PhysicsWorld2d>, PhysicsMessages)>::new(world);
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
                    point: Vec2::Y,
                    normal: Vec2::X,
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
                            total_force: rapier2d::math::Vector::X,
                            total_force_magnitude: 1.0,
                            max_force_direction: rapier2d::math::Vector::X,
                            max_force_magnitude: 1.0,
                            started: true,
                        })
                        .unwrap();
                }
            }
            events.publish(&physics, &mut messages);
        }

        assert_eq!(
            drain::<CollisionEvent>(world),
            pairs
                .map(|(a, b)| [
                    CollisionEvent::Started {
                        dimension: PhysicsDimension::TwoD,
                        a,
                        b
                    },
                    CollisionEvent::Stopped {
                        dimension: PhysicsDimension::TwoD,
                        a,
                        b
                    },
                    CollisionEvent::Started {
                        dimension: PhysicsDimension::TwoD,
                        a,
                        b
                    }
                ])
                .concat()
        );
        assert_eq!(
            drain::<SensorEvent>(world),
            [pairs[0], pairs[2]]
                .map(|(a, b)| [
                    SensorEvent::Entered {
                        dimension: PhysicsDimension::TwoD,
                        a,
                        b
                    },
                    SensorEvent::Exited {
                        dimension: PhysicsDimension::TwoD,
                        a,
                        b
                    },
                    SensorEvent::Entered {
                        dimension: PhysicsDimension::TwoD,
                        a,
                        b
                    }
                ])
                .concat()
        );
        let contacts = drain::<ContactEvent>(world);
        assert_eq!(contacts.len(), pairs.len() * 3);
        for (index, ((a, b), transitions)) in
            pairs.into_iter().zip(contacts.chunks_exact(3)).enumerate()
        {
            let start = ContactEvent {
                dimension: PhysicsDimension::TwoD,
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
                    ContactEvent {
                        started: false,
                        ..start
                    },
                    start
                ]
            );
        }
        assert_eq!(
            drain::<ContactForceEvent>(world)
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

        use crate::{Collider2d, Joint2d, JointKind2d, RigidBody2d};

        #[derive(Component)]
        struct AlternateArchetype;

        let mut app = App::new();
        app.add_plugin(Physics2dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let anchor = world.spawn(RigidBody2d::Static).id();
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
                    .insert((RigidBody2d::Static, Collider2d::Circle { radius: 0.5 }));
                world
                    .entity_mut(owner)
                    .insert(Joint2d::new(anchor, body, JointKind2d::Fixed));
            }
        };
        let body_slots = |app: &App| {
            let physics = app.world().resource::<PhysicsWorld2d>();
            bodies.map(|entity| {
                let entry = &physics.bodies[&entity];
                (
                    entry.handle.into_raw_parts().0,
                    entry.collider.as_ref().unwrap().handle.into_raw_parts().0,
                )
            })
        };
        let joint_slots = |app: &App| {
            let physics = app.world().resource::<PhysicsWorld2d>();
            owners.map(|owner| physics.joints[&owner].handle.into_raw_parts().0)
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
                .remove::<Joint2d>();
        }
        app.step_fixed(step).unwrap();
        assert!(owners.iter().all(|&owner| {
            !app.world()
                .resource::<PhysicsWorld2d>()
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
                .remove::<(RigidBody2d, Collider2d)>();
        }
        app.step_fixed(step).unwrap();
        assert!(bodies.iter().all(|&body| {
            app.world()
                .resource::<PhysicsWorld2d>()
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
