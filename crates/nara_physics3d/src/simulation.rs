use std::collections::HashMap;

use nara_core::{Mat3, Vec3};
use nara_ecs::{Entity, EntityHashMap, EntityHashSet, Resource, bevy_ecs::change_detection::Tick};
use nara_physics::ContactPair;
use nara_scene::EntityOrderKey;
use rapier3d::{
    math::Pose,
    prelude::{ColliderHandle, PhysicsWorld, RigidBodyHandle, RigidBodyType},
};

use crate::{
    Collider3d, CompoundCollider3d, MassProperties3d, PhysicsError3d, PhysicsPose3d, RigidBody3d,
    Sleeping3d, Velocity3d, joint::JointState, native_vector, scene_vector,
};

mod areas;
mod checkpoint;
pub use checkpoint::PhysicsCheckpoint3d;
mod bodies;
mod dirty;
mod events;
mod hierarchy;
mod interpolation;
mod origin;
mod stepping;
#[cfg(test)]
mod tests;

use areas::AreaState;
pub(crate) use dirty::{collect_body_edits, register_structural_edits};
use hierarchy::HierarchyPosition;
pub(super) use hierarchy::{SpatialAncestors, composed_pose, spatial_ancestors};
use interpolation::PreviousPhysicsPose3d;
pub(crate) use interpolation::{interpolate_physics_transforms, restore_physics_transforms};
pub(crate) use origin::rebase_physics;
pub(super) use stepping::{step_physics, write_back_dynamic_state};

// Keep the solver's runtime fallback in ECS index order, including slot reuse.
pub(super) fn registration_order(key: EntityOrderKey) -> (Option<u32>, EntityOrderKey) {
    let index = match key {
        EntityOrderKey::Authored(_) => None,
        EntityOrderKey::Runtime(entity) => Some(entity.index_u32()),
    };
    (index, key)
}

/// The latest committed fixed-step physics state.
///
/// ECS changes become queryable when the next [`crate::Physics3dSet::Step`] completes. Queries
/// before the first step see an empty world.
#[derive(Resource, Default)]
#[require(nara_app::FixedCheckpointRequirement("PhysicsWorld3d (nara_net/physics-3d)"))]
pub struct PhysicsWorld3d {
    pub(super) native: PhysicsWorld,
    pub(super) posture_residuals: EntityHashMap<[f64; 3]>,
    pub(super) pending_pushes: Vec<crate::character::PendingPush>,
    areas: AreaState,
    bodies: EntityHashMap<BodyEntry>,
    retired_order: EntityHashMap<EntityOrderKey>,
    collider_entities: HashMap<ColliderHandle, Entity>,
    active_contacts: nara_physics::ContactLifecycle<Vec3>,
    pending_rebase_contacts: Vec<(ContactPair<Vec3>, bool)>,
    pub(super) vehicle_supports: EntityHashMap<crate::vehicle::Support>,
    removed_colliders: Vec<ColliderHandle>,
    visual_bodies: Vec<Entity>,
    moving_bodies: Vec<Entity>,
    errors: EntityHashMap<PhysicsError3d>,
    joints: JointState,
    initialized: bool,
    reconcile_ecs: bool,
    awake: Vec<Entity>,
    velocity_kinematics: EntityHashSet,
    writeback: Vec<Entity>,
    written: Vec<Entity>,
    #[cfg(test)]
    bodies_synced_last_tick: usize,
    #[cfg(test)]
    bodies_written_back_last_tick: usize,
    #[cfg(test)]
    body_rows_scanned_last_tick: usize,
}

/// The shape, world pose, and body type of a collider from the last completed step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColliderGeometry3d<'a> {
    pub entity: Entity,
    /// Zero for a single-shape collider, or the index in the authored compound.
    pub part_index: usize,
    pub body: RigidBody3d,
    pub shape: &'a Collider3d,
    pub pose: PhysicsPose3d,
    pub sensor: bool,
}

/// Committed compound geometry, including the collider offset and the body's world pose.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompoundColliderGeometry3d<'a> {
    pub entity: Entity,
    pub pose: PhysicsPose3d,
    pub sensor: bool,
    pub parts: &'a [(PhysicsPose3d, Collider3d)],
}

impl PhysicsWorld3d {
    /// The default is `(0, -9.81, 0)` scene units per second squared.
    #[must_use]
    pub fn gravity(&self) -> Vec3 {
        scene_vector(self.native.gravity)
    }

    /// Sets finite gravity for the next tick and wakes sleeping bodies when it changes.
    pub fn set_gravity(&mut self, gravity: Vec3) -> Result<(), PhysicsError3d> {
        if !gravity.is_finite() {
            return Err(PhysicsError3d::InvalidGravity);
        }
        let gravity = native_vector(gravity);
        if self.native.gravity != gravity {
            self.native.gravity = gravity;
            self.native.wake_up_all(true);
        }
        Ok(())
    }

    /// Why the last step rejected a body or area input. Repairing its ECS inputs admits it on a later tick.
    #[must_use]
    pub fn body_error(&self, entity: Entity) -> Option<PhysicsError3d> {
        self.errors
            .get(&entity)
            .or_else(|| self.areas.errors.get(&entity))
            .copied()
    }

    /// Why the last step excluded the joint on this entity.
    #[must_use]
    pub fn joint_error(&self, entity: Entity) -> Option<PhysicsError3d> {
        self.joints.error(entity)
    }

    /// Whether this entity's joint is present after the last step.
    #[must_use]
    pub fn contains_joint(&self, entity: Entity) -> bool {
        self.joints.contains(entity)
    }

    /// The last committed world pose of a registered body, including collider-only entities.
    #[must_use]
    pub fn body_pose(&self, entity: Entity) -> Option<PhysicsPose3d> {
        let body = self.native.bodies.get(self.body_handle(entity)?)?;
        Some(PhysicsPose3d::from_native(body.position()))
    }

    /// Iterates committed single-shape colliders, including sensors.
    /// See [`Self::compound_colliders`] for compound geometry.
    pub fn colliders(&self) -> impl Iterator<Item = ColliderGeometry3d<'_>> + '_ {
        self.bodies.iter().filter_map(|(&entity, entry)| {
            let shape = entry.collider.as_ref()?;
            let ColliderSpec::Primitive(spec) = &shape.spec else {
                return None;
            };
            let collider = self.native.colliders.get(shape.handle)?;
            let body = match self.native.bodies[entry.handle].body_type() {
                RigidBodyType::Fixed => RigidBody3d::Static,
                RigidBodyType::Dynamic | RigidBodyType::SoftFrame => RigidBody3d::Dynamic,
                RigidBodyType::KinematicPositionBased => RigidBody3d::KinematicPosition,
                RigidBodyType::KinematicVelocityBased => RigidBody3d::KinematicVelocity,
            };
            Some(ColliderGeometry3d {
                entity,
                part_index: 0,
                body,
                shape: spec,
                pose: PhysicsPose3d::from_native(collider.position()),
                sensor: collider.is_sensor(),
            })
        })
    }

    /// Iterates solid, committed static geometry in `(entity, part_index)` order.
    /// Compound parts include both the committed collider pose and their local pose.
    pub fn static_geometry(&self) -> impl Iterator<Item = ColliderGeometry3d<'_>> + '_ {
        let mut colliders: Vec<_> = self
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                let attached = entry.collider.as_ref()?;
                let collider = self.native.colliders.get(attached.handle)?;
                (self.native.bodies[entry.handle].is_fixed() && !collider.is_sensor()).then_some((
                    entity,
                    &attached.spec,
                    PhysicsPose3d::from_native(collider.position()),
                ))
            })
            .collect();
        colliders.sort_unstable_by_key(|&(entity, _, _)| entity);
        colliders.into_iter().flat_map(|(entity, spec, pose)| {
            let (primitive, parts) = match spec {
                ColliderSpec::Primitive(shape) => (Some(shape), &[][..]),
                ColliderSpec::Compound(compound) => (None, compound.parts()),
            };
            primitive
                .into_iter()
                .map(move |shape| ColliderGeometry3d {
                    entity,
                    part_index: 0,
                    body: RigidBody3d::Static,
                    shape,
                    pose,
                    sensor: false,
                })
                .chain(
                    parts
                        .iter()
                        .enumerate()
                        .map(move |(part_index, (local, shape))| ColliderGeometry3d {
                            entity,
                            part_index,
                            body: RigidBody3d::Static,
                            shape,
                            pose: PhysicsPose3d::new(
                                pose.translation + pose.rotation * local.translation,
                                pose.rotation * crate::normalize_rotation(local.rotation),
                            ),
                            sensor: false,
                        }),
                )
        })
    }

    /// Iterates committed compound colliders, including sensors.
    pub fn compound_colliders(&self) -> impl Iterator<Item = CompoundColliderGeometry3d<'_>> + '_ {
        self.bodies.iter().filter_map(|(&entity, entry)| {
            let attached = entry.collider.as_ref()?;
            let ColliderSpec::Compound(spec) = &attached.spec else {
                return None;
            };
            let collider = self.native.colliders.get(attached.handle)?;
            Some(CompoundColliderGeometry3d {
                entity,
                pose: PhysicsPose3d::from_native(collider.position()),
                sensor: collider.is_sensor(),
                parts: spec.parts(),
            })
        })
    }

    pub(super) fn collider_entity(&self, handle: ColliderHandle) -> Option<Entity> {
        self.collider_entities.get(&handle).copied()
    }

    pub(super) fn entity_order(&self, entity: Entity) -> EntityOrderKey {
        entity_order(&self.bodies, &self.retired_order, entity)
    }

    pub(super) fn body_handle(&self, entity: Entity) -> Option<RigidBodyHandle> {
        self.bodies.get(&entity).map(|entry| entry.handle)
    }

    pub(super) fn record_character_target(
        &mut self,
        entity: Entity,
        base: PhysicsPose3d,
        target: PhysicsPose3d,
    ) {
        if let Some(entry) = self.bodies.get_mut(&entity)
            && base == entry.pose.current
        {
            entry.pose.character_target = Some(target);
        }
    }
}

fn entity_order(
    bodies: &EntityHashMap<BodyEntry>,
    retired: &EntityHashMap<EntityOrderKey>,
    entity: Entity,
) -> EntityOrderKey {
    bodies
        .get(&entity)
        .map(|entry| entry.order)
        .or_else(|| retired.get(&entity).copied())
        .unwrap_or(EntityOrderKey::Runtime(entity))
}

#[derive(Clone)]
struct BodyEntry {
    handle: RigidBodyHandle,
    collider: Option<BodyCollider>,
    pose: PreviousPhysicsPose3d,
    order: EntityOrderKey,
    // The last authored target in the physics basis, with the child offset retained.
    parented_position: Option<HierarchyPosition>,
    transform_written: Option<Tick>,
    velocity_written: Option<Tick>,
    sleeping_written: Option<Tick>,
    last_velocity: Option<Velocity3d>,
    sleeping: Option<Sleeping3d>,
}

#[derive(Clone)]
struct BodyCollider {
    spec: ColliderSpec,
    handle: ColliderHandle,
    mesh_residual: Option<Mat3>,
    mesh_source: Option<nara_scene::components::MeshCollider3d>,
    base_offset: Pose,
    mass: Option<MassProperties3d>,
}

#[derive(Clone)]
/// Collider definition in the committed solver, which can lag a pending ECS edit.
pub enum ColliderSpec {
    Primitive(Collider3d),
    Compound(CompoundCollider3d),
}
