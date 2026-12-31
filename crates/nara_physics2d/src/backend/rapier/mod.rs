//! Native `rapier2d` backend for `nara_physics2d`.

use std::{collections::HashMap, sync::Arc};

use nara_app::FixedBytes;
use nara_core::{Affine2, Vec2};
use nara_ecs::{
    Commands, DetectChanges, DetectChangesMut, Entity, Messages, Query,
    bevy_ecs::entity::{EntityHashMap, EntityHashSet},
};
use nara_physics::{
    ContactPair, PhysicsBodySample, PhysicsInterpolation, PhysicsMaterial, RigidBodyMode,
    parented_collider_rotation_2d,
};
use nara_scene::{
    EntityOrderKey,
    spatial::{SpatialRoots, Transform},
};
use rapier2d::{
    math::Vector,
    prelude::{
        ActiveCollisionTypes, ActiveEvents, ActiveHooks, Collider, ColliderBuilder, ColliderHandle,
        ColliderSet, ContactModificationContext, ImpulseJointHandle, ImpulseJointSet,
        InteractionGroups, PairFilterContext, PhysicsHooks, PhysicsWorld, RigidBodyBuilder,
        RigidBodyHandle, RigidBodyType, SharedShape, SolverFlags,
    },
};

use crate::{
    Collider2d, ContactEvent2d, ExternalImpulse2d, ExternalImpulseAtPoint2d, ImpactEvent2d,
    Joint2d, JointMotor2d, MassProperties2d, OneWayPassThrough2d, Physics2dConfig, PhysicsError2d,
    PhysicsPose2d, RigidBody2d, Teleport2d, Velocity2d,
    dynamics::ConsumedImpulses,
    events::PhysicsMessages2d,
    native_groups, native_vector,
    one_way::{OneWayPhysicsHooks, OneWayState},
    scene_vector,
    simulation::{
        AreaState, BodyInputItem, BodyOrder, ColliderGeometry2d, ColliderSpec,
        CompoundColliderGeometry2d, JointInputs, MotorTarget, PreviousPhysicsPose2d, RapierEvents,
        RebaseContext, RebaseInputs, TransformWrite, WorldConfigWatch, registration_order,
        reserves_pose_3d, same_planar_pose, same_rotation,
    },
    validate_shape_pose,
};

use nara_physics::GRAVITY_METERS_PER_SECOND_SQUARED;

mod checkpoint;
mod rebase;
mod step;
mod sync;

#[derive(Default)]
pub(crate) struct RapierWorld2d {
    pub(crate) native: PhysicsWorld,
    pub(crate) posture_residuals: EntityHashMap<[f64; 2]>,
    pub(crate) pending_pushes: Vec<crate::character::PendingPush>,
    pub(crate) identity: Arc<()>,
    #[cfg(test)]
    pub(crate) synced_last_tick: usize,
    #[cfg(test)]
    pub(crate) written_back_last_tick: usize,
    #[cfg(test)]
    pub(crate) writeback_candidates_last_tick: usize,
    pub(crate) synchronized: bool,
    pub(crate) configured: bool,
    pub(crate) custom_gravity: bool,
    pub(crate) areas: AreaState,
    pub(crate) one_way: OneWayState,
    pub(crate) bodies: EntityHashMap<BodyEntry>,
    pub(crate) retired_order: EntityHashMap<BodyOrder>,
    pub(crate) collider_entities: HashMap<ColliderHandle, Entity>,
    pub(crate) active_contacts: nara_physics::ContactLifecycle<Vec2>,
    pub(crate) pending_rebase_contacts: Vec<(ContactPair<Vec2>, bool)>,
    pub(crate) removed_colliders: Vec<ColliderHandle>,
    pub(crate) visual_bodies: Vec<Entity>,
    pub(crate) moving_bodies: Vec<Entity>,
    pub(crate) awake: Vec<Entity>,
    pub(crate) writeback: Vec<Entity>,
    pub(crate) velocity_kinematics: EntityHashSet,
    pub(crate) committed_tick: u64,
    pub(crate) errors: EntityHashMap<PhysicsError2d>,
    pub(crate) joints: EntityHashMap<JointEntry>,
    pub(crate) joint_errors: EntityHashMap<PhysicsError2d>,
}

#[derive(Clone)]
pub(crate) struct JointEntry {
    pub(crate) order: EntityOrderKey,
    pub(crate) spec: Joint2d,
    pub(crate) motor: Option<JointMotor2d>,
    pub(crate) handle: ImpulseJointHandle,
}

#[derive(Clone)]
pub(crate) struct BodyEntry {
    pub(crate) handle: RigidBodyHandle,
    pub(crate) parked: bool,
    pub(crate) explicit_body: bool,
    pub(crate) collider: Option<BodyCollider>,
    pub(crate) pose: PreviousPhysicsPose2d,
    pub(crate) accepted: Transform,
    pub(crate) written: Option<TransformWrite>,
    pub(crate) local_target: PhysicsPose2d,
    pub(crate) parent_axes: Option<Affine2>,
    pub(crate) order: BodyOrder,
}

#[derive(Clone)]
pub(crate) struct BodyCollider {
    pub(crate) spec: ColliderSpec,
    pub(crate) handle: ColliderHandle,
    pub(crate) mass: Option<MassProperties2d>,
}

pub(crate) fn entity_order(
    bodies: &EntityHashMap<BodyEntry>,
    retired: &EntityHashMap<BodyOrder>,
    entity: Entity,
) -> BodyOrder {
    bodies
        .get(&entity)
        .map(|entry| entry.order)
        .or_else(|| retired.get(&entity).copied())
        .unwrap_or((EntityOrderKey::Runtime(entity), None))
}

impl RapierWorld2d {
    pub(crate) fn configure(&mut self, config: Physics2dConfig, watch: &mut WorldConfigWatch) {
        if let Some(active) = watch.resolve(
            &self.identity,
            self.configured,
            self.pixels_per_meter(),
            config,
        ) {
            self.configured = true;
            self.native.integration_parameters.length_unit = active.pixels_per_meter();
            if !self.custom_gravity {
                self.native.gravity =
                    Vector::NEG_Y * (GRAVITY_METERS_PER_SECOND_SQUARED * active.pixels_per_meter());
            }
        }
    }

    #[must_use]
    pub(crate) fn pixels_per_meter(&self) -> f32 {
        self.native.integration_parameters.length_unit
    }

    #[must_use]
    pub(crate) fn gravity(&self) -> Vec2 {
        scene_vector(self.native.gravity)
    }

    pub(crate) fn set_gravity(&mut self, gravity: Vec2) -> Result<(), PhysicsError2d> {
        if !gravity.is_finite() {
            return Err(PhysicsError2d::InvalidGravity);
        }
        self.custom_gravity = true;
        let gravity = native_vector(gravity);
        if self.native.gravity != gravity {
            self.native.gravity = gravity;
            let native = &mut self.native;
            let active: Vec<_> = native
                .bodies
                .iter()
                .filter_map(|(handle, body)| {
                    (body.is_enabled() && body.is_dynamic()).then_some(handle)
                })
                .collect();
            for handle in active {
                native.wake_up(handle, true);
            }
        }
        Ok(())
    }

    pub(crate) fn body_error(&self, entity: Entity) -> Option<PhysicsError2d> {
        self.errors
            .get(&entity)
            .or_else(|| self.areas.errors.get(&entity))
            .copied()
    }

    pub(crate) fn joint_error(&self, owner: Entity) -> Option<PhysicsError2d> {
        self.joint_errors.get(&owner).copied()
    }

    pub(crate) fn contains_joint(&self, owner: Entity) -> bool {
        self.joints.contains_key(&owner)
    }

    pub(crate) fn colliders(&self) -> Vec<ColliderGeometry2d<'_>> {
        let mut colliders: Vec<_> = self
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                if entry.parked {
                    return None;
                }
                let entry = entry.collider.as_ref()?;
                let ColliderSpec::Primitive(shape) = &entry.spec else {
                    return None;
                };
                let collider = self.native.colliders.get(entry.handle)?;
                Some(ColliderGeometry2d {
                    entity,
                    shape,
                    pose: PhysicsPose2d::from_native(collider.position()),
                    sensor: collider.is_sensor(),
                })
            })
            .collect();
        colliders.sort_unstable_by_key(|c| (self.body_order_key(c.entity), c.entity));
        colliders
    }

    pub(crate) fn compound_colliders(&self) -> Vec<CompoundColliderGeometry2d<'_>> {
        let mut colliders: Vec<_> = self
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                if entry.parked {
                    return None;
                }
                let entry = entry.collider.as_ref()?;
                let ColliderSpec::Compound(spec) = &entry.spec else {
                    return None;
                };
                let collider = self.native.colliders.get(entry.handle)?;
                Some(CompoundColliderGeometry2d::new(
                    entity,
                    PhysicsPose2d::from_native(collider.position()),
                    collider.is_sensor(),
                    spec,
                ))
            })
            .collect();
        colliders.sort_unstable_by_key(|c| (self.body_order_key(c.entity), c.entity));
        colliders
    }

    pub(crate) fn collider_entity(&self, handle: ColliderHandle) -> Option<Entity> {
        self.collider_entities.get(&handle).copied()
    }

    #[cfg(feature = "debug-draw")]
    pub(crate) fn committed_collider(&self, entity: Entity) -> Option<&Collider> {
        let handle = self.bodies.get(&entity)?.collider.as_ref()?.handle;
        self.native.colliders.get(handle).filter(|c| c.is_enabled())
    }

    pub(crate) fn body_order_key(&self, entity: Entity) -> BodyOrder {
        entity_order(&self.bodies, &self.retired_order, entity)
    }

    pub(crate) fn body_handle(&self, entity: Entity) -> Option<RigidBodyHandle> {
        self.bodies.get(&entity).map(|entry| entry.handle)
    }

    pub(crate) fn body_pose(&self, entity: Entity) -> Option<PhysicsPose2d> {
        let body = self.native.bodies.get(self.body_handle(entity)?)?;
        Some(PhysicsPose2d::from_native(body.position()))
    }

    pub(crate) fn committed_collider_spec(
        &self,
        e: Entity,
    ) -> Option<(&ColliderSpec, Option<MassProperties2d>)> {
        self.bodies
            .get(&e)?
            .collider
            .as_ref()
            .map(|c| (&c.spec, c.mass))
    }

    pub(crate) fn committed_joint(&self, e: Entity) -> Option<Joint2d> {
        self.joints.get(&e).map(|j| j.spec)
    }

    pub(crate) fn committed_bodies(&self) -> Vec<PhysicsBodySample<PhysicsPose2d, Velocity2d>> {
        let mut samples: Vec<_> = self
            .bodies
            .iter()
            .map(|(&entity, entry)| {
                let body = &self.native.bodies[entry.handle];
                PhysicsBodySample {
                    entity,
                    pose: PhysicsPose2d::from_native(body.position()),
                    velocity: Velocity2d::from_native(body),
                    sleeping: body.is_sleeping(),
                }
            })
            .collect();
        samples.sort_unstable_by_key(|sample| (self.body_order_key(sample.entity), sample.entity));
        samples
    }

    pub(crate) fn committed_contacts(&self) -> Vec<ContactPair<Vec2>> {
        let mut contacts: Vec<_> = self
            .active_contacts
            .values()
            .map(|p| p.ordered_by(|e| self.body_order_key(e)))
            .collect();
        contacts.sort_unstable_by_key(|pair| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
                pair.is_sensor,
                pair.a,
                pair.b,
            )
        });
        contacts
    }

    pub(crate) fn record_character_target(
        &mut self,
        entity: Entity,
        before: Transform,
        target: PhysicsPose2d,
        written: Transform,
    ) {
        if let Some(entry) = self.bodies.get_mut(&entity) {
            entry.pose.character_target = Some(MotorTarget {
                before,
                target,
                written,
            });
        }
    }

    pub(crate) fn motor_base(&self, entity: Entity, local: &Transform) -> PhysicsPose2d {
        if let Some(entry) = self.bodies.get(&entity)
            && same_rotation(local.rotation, entry.accepted.rotation)
        {
            PhysicsPose2d::new(local.xy(), entry.pose.current.rotation)
        } else {
            PhysicsPose2d::from_transform(local)
        }
    }

    pub(crate) fn set_character_pose_immediate(
        &mut self,
        entity: Entity,
        pose: PhysicsPose2d,
    ) -> Result<(), PhysicsError2d> {
        let native = pose.native()?;
        if let Some(handle) = self.body_handle(entity) {
            self.native.bodies[handle].set_position(native, true);
        }
        Ok(())
    }

    pub(crate) fn is_synchronized(&self) -> bool {
        self.synchronized
    }

    pub(crate) fn contains_body(&self, entity: Entity) -> bool {
        self.bodies.contains_key(&entity)
    }

    pub(crate) fn body_transform_changed(
        &self,
        entity: Entity,
        local: &Transform,
        tick: nara_ecs::bevy_ecs::change_detection::Tick,
    ) -> bool {
        let Some(entry) = self.bodies.get(&entity) else {
            return true;
        };
        !entry
            .written
            .is_some_and(|write| write.tick == tick && write.snapshot == *local)
            || !same_planar_pose(local, &entry.accepted)
    }

    pub(crate) fn body_entities(&self) -> Vec<Entity> {
        self.bodies.keys().copied().collect()
    }

    pub(crate) fn error_entities(&self) -> Vec<Entity> {
        self.errors.keys().copied().collect()
    }

    pub(crate) fn retain_posture_residuals(&mut self, mut keep: impl FnMut(Entity) -> bool) {
        self.posture_residuals.retain(|&entity, _| keep(entity));
    }

    pub(crate) fn posture_residual(&self, entity: Entity) -> [f64; 2] {
        self.posture_residuals
            .get(&entity)
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn set_posture_residual(&mut self, entity: Entity, residual: [f64; 2]) {
        self.posture_residuals.insert(entity, residual);
    }

    pub(crate) fn remove_posture_residual(&mut self, entity: Entity) {
        self.posture_residuals.remove(&entity);
    }
}
