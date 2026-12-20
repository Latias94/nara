use nara_app::{App, PluginError};
use nara_core::Vec3;
use nara_ecs::SystemParam;
use nara_ecs::{Entity, Message, Messages, ResMut};
use nara_physics::ContactPair;

/// Solid colliders began or ended touching. Pairs use identity order, and stopped pairs can
/// refer to a despawned collider.
#[derive(Message, Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollisionEvent3d {
    Started { a: Entity, b: Entity },
    Stopped { a: Entity, b: Entity },
}

impl CollisionEvent3d {
    /// Returns the other collider if `entity` belongs to this pair.
    #[must_use]
    pub fn other(&self, entity: Entity) -> Option<Entity> {
        let (Self::Started { a, b } | Self::Stopped { a, b }) = *self;
        other_entity(a, b, entity)
    }

    /// Returns `true` when this event involves the unordered pair `(first, second)`.
    #[must_use]
    pub fn matches_pair(&self, first: Entity, second: Entity) -> bool {
        self.other(first) == Some(second)
    }
}

/// Colliders began or ended overlapping with at least one sensor in the pair.
/// Pairs use identity order, and an exit can refer to a despawned collider.
#[derive(Message, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SensorEvent3d {
    Entered { a: Entity, b: Entity },
    Exited { a: Entity, b: Entity },
}

impl SensorEvent3d {
    /// Returns the other collider if `entity` belongs to this pair.
    #[must_use]
    pub fn other(&self, entity: Entity) -> Option<Entity> {
        let (Self::Entered { a, b } | Self::Exited { a, b }) = *self;
        other_entity(a, b, entity)
    }

    /// Returns `true` when this event involves the unordered pair `(first, second)`.
    #[must_use]
    pub fn matches_pair(&self, first: Entity, second: Entity) -> bool {
        self.other(first) == Some(second)
    }
}

fn other_entity(a: Entity, b: Entity, entity: Entity) -> Option<Entity> {
    if a == entity {
        Some(b)
    } else if b == entity {
        Some(a)
    } else {
        None
    }
}

/// Geometry for a solid contact that started or ended. The point is in world space, the normal
/// points from `a` to `b`, and penetration is nonnegative. End events retain the start geometry.
/// Points are expressed in the current floating-origin basis.
#[derive(Message, Clone, Copy, Debug, PartialEq)]
pub struct ContactEvent3d {
    pub a: Entity,
    pub b: Entity,
    pub point: Vec3,
    pub normal: Vec3,
    pub penetration: f32,
    pub started: bool,
}

/// Positive solved impulse for one pair and solver substep, including resting loads.
/// Ordered by identity, then by substep within each pair. The point is the midpoint of
/// the strongest contact and its world normal points from a to b. Impulses are in
/// mass times scene units per second. Tangential magnitudes sum without cancellation.
/// Live messages follow the floating origin. Committed logs retain the basis at commit.
#[derive(Message, Clone, Copy, Debug, PartialEq)]
pub struct ImpactEvent3d {
    pub a: Entity,
    pub b: Entity,
    pub point: Vec3,
    pub normal: Vec3,
    pub total_normal_impulse: f32,
    pub max_normal_impulse: f32,
    /// Sum of solved friction magnitudes across the pair. The default grouped solver
    /// retains the final solver iteration only. For the full step, call
    /// [`crate::PhysicsWorld3d::enable_per_contact_friction`] before stepping.
    pub total_tangent_impulse: f32,
    pub tangent_impulse_is_accumulated: bool,
}

/// Solver forces on a fixed tick. Vectors point from `a` toward `b` in identity order.
#[derive(Message, Clone, Copy, Debug, PartialEq)]
pub struct ContactForceEvent3d {
    pub a: Entity,
    pub b: Entity,
    /// Vector sum of the forces at the pair's contact points.
    pub total_force: Vec3,
    /// Sum of the scalar magnitudes of the contact point forces.
    pub total_force_magnitude: f32,
    pub max_force_direction: Vec3,
    pub max_force_magnitude: f32,
}

/// A dynamic body entered or left an enabled area. Exits can refer to despawned entities.
#[derive(Message, Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhysicsAreaEvent3d {
    Entered { area: Entity, body: Entity },
    Exited { area: Entity, body: Entity },
}

pub(crate) fn install_messages(app: &mut App) -> Result<(), PluginError> {
    app.add_rollback_message::<CollisionEvent3d>()?
        .add_rollback_message::<SensorEvent3d>()?
        .add_rollback_message::<ContactEvent3d>()?
        .add_rollback_message::<ContactForceEvent3d>()?
        .add_rollback_message::<ImpactEvent3d>()?
        .add_rollback_message::<PhysicsAreaEvent3d>()?;
    Ok(())
}

#[derive(SystemParam)]
pub(crate) struct PhysicsMessages3d<'w> {
    collisions: ResMut<'w, Messages<CollisionEvent3d>>,
    sensors: ResMut<'w, Messages<SensorEvent3d>>,
    contacts: ResMut<'w, Messages<ContactEvent3d>>,
    pub(crate) impacts: ResMut<'w, Messages<ImpactEvent3d>>,
    pub(crate) forces: ResMut<'w, Messages<ContactForceEvent3d>>,
    pub(crate) areas: ResMut<'w, Messages<PhysicsAreaEvent3d>>,
}

impl PhysicsMessages3d<'_> {
    pub(crate) fn write_contacts(
        &mut self,
        contacts: impl IntoIterator<Item = (ContactPair<Vec3>, bool)>,
    ) {
        for (pair, started) in contacts {
            let ContactPair {
                a,
                b,
                point,
                normal,
                penetration,
                is_sensor,
            } = pair;
            if is_sensor {
                self.sensors.write(if started {
                    SensorEvent3d::Entered { a, b }
                } else {
                    SensorEvent3d::Exited { a, b }
                });
                continue;
            }
            self.collisions.write(if started {
                CollisionEvent3d::Started { a, b }
            } else {
                CollisionEvent3d::Stopped { a, b }
            });
            self.contacts.write(ContactEvent3d {
                a,
                b,
                point,
                normal,
                penetration,
                started,
            });
        }
    }
}
