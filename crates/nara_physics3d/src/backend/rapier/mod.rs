mod checkpoint;
mod rebase;
mod step;
mod vehicle;

mod seams;

use std::collections::HashMap;

use nara_app::{FixedBytes, FixedTime};
use nara_core::{Mat3, Vec3};
use nara_ecs::{
    Entity, EntityHashMap, EntityHashSet, Query, With, bevy_ecs::change_detection::Tick,
};
use nara_physics::{ContactPair, PhysicsBodySample, PhysicsInterpolationSettings};
use nara_scene::{EntityOrderKey, SpatialRoots, WorldOriginRebaseEvent, WorldOriginRebasePoses3d};
use rapier3d::{
    math::{Pose, Vector},
    prelude::{
        ActiveHooks, ColliderHandle, EventHandler, ImpulseJointSet, PairFilterContext,
        PhysicsHooks, PhysicsWorld, RigidBody, RigidBodyBuilder, RigidBodyHandle,
        RigidBodyPosition, RigidBodyType, SolverFlags,
    },
};

use crate::{
    BodyMassInput3d, BodyMassProperties3d, Collider3d, ColliderGeometry3d, ColliderSpec,
    CompoundColliderGeometry3d, Joint3d, JointMotor3d, MassProperties3d, PhysicsError3d,
    PhysicsPose3d, PhysicsQueryFilter3d, RayHit3d, RigidBody3d, Sleeping3d, Velocity3d,
    events::PhysicsMessages3d,
    joint::{JointInputs, JointState},
    native_vector, scene_vector,
    simulation::{
        AreaInputs, AreaState, BodyFilter, BodyInput, BodyOutput, DirtyBodies, HierarchyPosition,
        PreviousPhysicsPose3d, RapierEvents, RebaseInputs, SpatialAncestors, registration_order,
    },
    vehicle::{
        Support, VehicleBodySnapshot, VehicleInputs, VehiclePhysicsBackend, VehicleStep,
        refresh_vehicle_queries,
    },
};

fn rapier_body_mass_properties(body: &RigidBody) -> BodyMassProperties3d {
    let mass_props = body.mass_properties();
    let inv_i = mass_props.effective_world_inv_inertia;
    let effective_world_inv_inertia = Mat3::from_cols(
        scene_vector(inv_i * Vector::X),
        scene_vector(inv_i * Vector::Y),
        scene_vector(inv_i * Vector::Z),
    );
    BodyMassProperties3d {
        mass: if body.is_dynamic() { body.mass() } else { 0.0 },
        effective_inv_mass: scene_vector(mass_props.effective_inv_mass),
        effective_world_inv_inertia,
        center_of_mass: scene_vector(body.center_of_mass()),
    }
}

pub(crate) fn compute_body_mass_properties(
    input: BodyMassInput3d<'_>,
) -> Option<BodyMassProperties3d> {
    if input.body != RigidBody3d::Dynamic {
        return None;
    }
    let body_pose = input.pose.native().ok()?;
    let local_pose = input
        .collider_offset
        .map_or(PhysicsPose3d::IDENTITY, |offset| offset.0)
        .native()
        .ok()?;
    let shape = match (input.collider, input.compound) {
        (Some(collider), None) => {
            if collider.is_concave() {
                return None;
            }
            collider.native_shape().ok()?
        }
        (None, Some(compound)) => compound.inner.0.rapier.clone(),
        _ => return None,
    };
    let collider_mp = input
        .mass
        .unwrap_or_default()
        .native(shape.as_ref(), &local_pose)
        .ok()?;
    let body_local_mp = collider_mp.transform_by(&local_pose);
    let mut body = RigidBodyBuilder::dynamic()
        .pose(body_pose)
        .locked_axes(input.locked_axes.unwrap_or_default().native())
        .additional_mass_properties(body_local_mp)
        .build();
    body.recompute_mass_properties_from_colliders(&rapier3d::prelude::ColliderSet::new());
    Some(rapier_body_mass_properties(&body))
}

#[derive(Default)]
pub(crate) struct RapierWorld3d {
    seam_scratch: seams::SeamScratch,
    pub(crate) native: PhysicsWorld,
    pub(crate) posture_residuals: EntityHashMap<[f64; 3]>,
    pub(crate) pending_pushes: Vec<crate::character::PendingPush>,
    pub(crate) areas: AreaState,
    pub(crate) bodies: EntityHashMap<BodyEntry>,
    pub(crate) retired_order: EntityHashMap<EntityOrderKey>,
    pub(crate) collider_entities: HashMap<ColliderHandle, Entity>,
    pub(crate) active_contacts: nara_physics::ContactLifecycle<Vec3>,
    pub(crate) pending_rebase_contacts: Vec<(ContactPair<Vec3>, bool)>,
    pub(crate) vehicle_supports: EntityHashMap<crate::vehicle::Support>,
    pub(crate) removed_colliders: Vec<ColliderHandle>,
    pub(crate) visual_bodies: Vec<Entity>,
    pub(crate) moving_bodies: Vec<Entity>,
    pub(crate) errors: EntityHashMap<PhysicsError3d>,
    pub(crate) joints: JointState,
    pub(crate) initialized: bool,
    pub(crate) reconcile_ecs: bool,
    pub(crate) awake: Vec<Entity>,
    pub(crate) velocity_kinematics: EntityHashSet,
    pub(crate) writeback: Vec<Entity>,
    pub(crate) written: Vec<Entity>,
    #[cfg(test)]
    pub(crate) bodies_synced_last_tick: usize,
    #[cfg(test)]
    pub(crate) bodies_written_back_last_tick: usize,
    #[cfg(test)]
    pub(crate) body_rows_scanned_last_tick: usize,
}

#[derive(Clone)]
pub(crate) struct BodyEntry {
    pub(crate) handle: RigidBodyHandle,
    pub(crate) collider: Option<BodyCollider>,
    pub(crate) pose: PreviousPhysicsPose3d,
    pub(crate) order: EntityOrderKey,
    pub(crate) parented_position: Option<HierarchyPosition>,
    pub(crate) transform_written: Option<Tick>,
    pub(crate) velocity_written: Option<Tick>,
    pub(crate) sleeping_written: Option<Tick>,
    pub(crate) last_velocity: Option<Velocity3d>,
    pub(crate) sleeping: Option<Sleeping3d>,
}

#[derive(Clone)]
pub(crate) struct BodyCollider {
    pub(crate) spec: ColliderSpec,
    pub(crate) handle: ColliderHandle,
    pub(crate) mesh_residual: Option<Mat3>,
    pub(crate) mesh_source: Option<nara_scene::components::MeshCollider3d>,
    pub(crate) base_offset: Pose,
    pub(crate) mass: Option<MassProperties3d>,
}

pub(crate) fn entity_order(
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

impl RapierWorld3d {
    pub(crate) fn gravity(&self) -> Vec3 {
        scene_vector(self.native.gravity)
    }

    pub(crate) fn set_gravity(&mut self, gravity: Vec3) -> Result<(), PhysicsError3d> {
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

    pub(crate) fn body_error(&self, entity: Entity) -> Option<PhysicsError3d> {
        self.errors
            .get(&entity)
            .or_else(|| self.areas.errors.get(&entity))
            .copied()
    }

    pub(crate) fn joint_error(&self, entity: Entity) -> Option<PhysicsError3d> {
        self.joints.error(entity)
    }

    pub(crate) fn contains_joint(&self, entity: Entity) -> bool {
        self.joints.contains(entity)
    }

    pub(crate) fn body_pose(&self, entity: Entity) -> Option<PhysicsPose3d> {
        let body = self.native.bodies.get(self.body_handle(entity)?)?;
        Some(PhysicsPose3d::from_native(body.position()))
    }

    pub(crate) fn body_mass_properties(&self, entity: Entity) -> Option<BodyMassProperties3d> {
        let body = self.native.bodies.get(self.body_handle(entity)?)?;
        Some(rapier_body_mass_properties(body))
    }

    pub(crate) fn colliders(&self) -> Vec<ColliderGeometry3d<'_>> {
        let mut result: Vec<_> = self
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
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
            .collect();
        result.sort_unstable_by_key(|c| (self.entity_order(c.entity), c.entity));
        result
    }

    pub(crate) fn static_geometry(&self) -> Vec<ColliderGeometry3d<'_>> {
        let colliders: Vec<_> = self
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
        crate::simulation::static_geometry(colliders, |e| self.entity_order(e))
    }

    pub(crate) fn compound_colliders(&self) -> Vec<CompoundColliderGeometry3d<'_>> {
        let mut result: Vec<_> = self
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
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
            .collect();
        result.sort_unstable_by_key(|c| (self.entity_order(c.entity), c.entity));
        result
    }

    pub(crate) fn collider_entity(&self, handle: ColliderHandle) -> Option<Entity> {
        self.collider_entities.get(&handle).copied()
    }

    pub(crate) fn entity_order(&self, entity: Entity) -> EntityOrderKey {
        entity_order(&self.bodies, &self.retired_order, entity)
    }

    pub(crate) fn body_handle(&self, entity: Entity) -> Option<RigidBodyHandle> {
        self.bodies.get(&entity).map(|entry| entry.handle)
    }

    pub(crate) fn record_character_target(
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

    pub(crate) fn posture_blocked(
        &self,
        entity: Entity,
        collider: &Collider3d,
        origin: PhysicsPose3d,
        travel: Vec3,
        filter: crate::PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<bool, PhysicsError3d> {
        let shape = collider.native_shape()?;
        let pose = crate::query::validate_sweep(&shape, origin, travel)?;
        let options = rapier3d::parry::query::ShapeCastOptions {
            max_time_of_impact: 1.0,
            stop_at_penetration: false,
            ..Default::default()
        };
        Ok(self.body_handle(entity).is_none()
            || self.with_queries_matching(filter, include, |q| {
                q.cast_shape(&pose, native_vector(travel), shape.as_ref(), options)
                    .is_some()
            }))
    }

    pub(crate) fn set_posture_pose(
        &mut self,
        entity: Entity,
        new_base: PhysicsPose3d,
    ) -> Result<(), PhysicsError3d> {
        let native = new_base.native()?;
        if let Some(handle) = self.body_handle(entity) {
            self.native.bodies[handle].set_position(native, true);
        }
        Ok(())
    }

    pub(crate) fn committed_bodies(&self) -> Vec<PhysicsBodySample<PhysicsPose3d, Velocity3d>> {
        let mut samples: Vec<_> = self
            .bodies
            .iter()
            .map(|(&entity, entry)| {
                let body = &self.native.bodies[entry.handle];
                PhysicsBodySample {
                    entity,
                    pose: PhysicsPose3d::from_native(body.position()),
                    velocity: Velocity3d::from_native(body),
                    sleeping: body.is_sleeping(),
                }
            })
            .collect();
        samples.sort_unstable_by_key(|sample| self.entity_order(sample.entity));
        samples
    }

    pub(crate) fn committed_contacts(&self) -> Vec<ContactPair<Vec3>> {
        let mut contacts: Vec<_> = self
            .active_contacts
            .values()
            .map(|p| p.ordered_by(|e| self.entity_order(e)))
            .collect();
        contacts.sort_unstable_by_key(|pair| {
            (
                self.entity_order(pair.a),
                self.entity_order(pair.b),
                pair.is_sensor,
            )
        });
        contacts
    }

    pub(crate) fn committed_collider_spec(
        &self,
        e: Entity,
    ) -> Option<(&ColliderSpec, Option<MassProperties3d>)> {
        self.bodies
            .get(&e)?
            .collider
            .as_ref()
            .map(|c| (&c.spec, c.mass))
    }

    pub(crate) fn committed_joint(&self, e: Entity) -> Option<(Joint3d, Option<JointMotor3d>)> {
        self.joints.committed(e)
    }
}
