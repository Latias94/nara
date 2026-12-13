use nara_core::Vec3;
use nara_ecs::{Entity, Message, Messages, ResMut, SystemParam, bevy_ecs::message::MessageCursor};

/// The simulation that produced a physics message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysicsDimension {
    TwoD,
    ThreeD,
}

/// A collider pair began or ended contact or sensor overlap. Pairs use entity order.
/// A stopped pair can refer to a collider that has been despawned.
#[derive(Message, Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollisionEvent {
    Started {
        dimension: PhysicsDimension,
        a: Entity,
        b: Entity,
    },
    Stopped {
        dimension: PhysicsDimension,
        a: Entity,
        b: Entity,
    },
}

/// A sensor overlap pair began or ended. Pairs use entity order.
/// Emitted whenever at least one collider in the pair is a sensor.
#[derive(Message, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SensorEvent {
    Entered {
        dimension: PhysicsDimension,
        a: Entity,
        b: Entity,
    },
    Exited {
        dimension: PhysicsDimension,
        a: Entity,
        b: Entity,
    },
}

/// Representative geometry for a touching pair. The point is in world space, the normal points
/// from `a` to `b`, and penetration is a nonnegative depth. A zero normal denotes an overlap for
/// which the narrow phase could not provide contact geometry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactPair<V> {
    /// First collider in entity order.
    pub a: Entity,
    pub b: Entity,
    pub point: V,
    pub normal: V,
    pub penetration: f32,
    pub is_sensor: bool,
}

/// A contact or sensor overlap started or ended. Stop messages carry the geometry recorded on
/// entry, including after collider removal. 2D points and normals have zero Z. 3D points use the
/// floating-origin basis current at the time of reading.
#[derive(Message, Clone, Copy, Debug, PartialEq)]
pub struct ContactEvent {
    pub dimension: PhysicsDimension,
    pub a: Entity,
    pub b: Entity,
    pub point: Vec3,
    pub normal: Vec3,
    pub penetration: f32,
    pub is_sensor: bool,
    pub started: bool,
}

/// Contact forces reported by the solver on a fixed step. Vectors point from `a` toward `b`,
/// with zero Z in 2D.
#[derive(Message, Clone, Copy, Debug, PartialEq)]
pub struct ContactForceEvent {
    pub dimension: PhysicsDimension,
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

/// A dynamic body entered or left an enabled physics area. Transitions within each dimension
/// are ordered by area and body entity. Exits can refer to despawned entities.
#[derive(Message, Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhysicsAreaEvent {
    Entered {
        dimension: PhysicsDimension,
        area: Entity,
        body: Entity,
    },
    Exited {
        dimension: PhysicsDimension,
        area: Entity,
        body: Entity,
    },
}

/// The common message writers used by both physics backends.
#[derive(SystemParam)]
pub struct PhysicsMessages<'w> {
    collisions: ResMut<'w, Messages<CollisionEvent>>,
    sensors: ResMut<'w, Messages<SensorEvent>>,
    contacts: ResMut<'w, Messages<ContactEvent>>,
    pub forces: ResMut<'w, Messages<ContactForceEvent>>,
    pub areas: ResMut<'w, Messages<PhysicsAreaEvent>>,
}

impl PhysicsMessages<'_> {
    pub fn write_contacts(&mut self, contacts: impl IntoIterator<Item = ContactEvent>) {
        for event in contacts {
            let ContactEvent {
                dimension,
                a,
                b,
                is_sensor,
                started,
                ..
            } = event;
            self.collisions.write(if started {
                CollisionEvent::Started { dimension, a, b }
            } else {
                CollisionEvent::Stopped { dimension, a, b }
            });
            if is_sensor {
                self.sensors.write(if started {
                    SensorEvent::Entered { dimension, a, b }
                } else {
                    SensorEvent::Exited { dimension, a, b }
                });
            }
            self.contacts.write(event);
        }
    }

    pub fn rebase_3d_contact_points(&mut self, delta: Vec3) {
        for contact in MessageCursor::default().read_mut(&mut self.contacts) {
            if contact.dimension == PhysicsDimension::ThreeD {
                contact.point += delta;
            }
        }
    }
}
