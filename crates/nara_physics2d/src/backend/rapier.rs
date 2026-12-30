//! Native `rapier2d` backend for `nara_physics2d`.

use std::{collections::HashMap, sync::Arc};

use nara_app::{FixedBytes, FixedTime, RenderTime};
use nara_core::{Affine2, Vec2};
use nara_ecs::{
    Commands, DetectChanges, DetectChangesMut, Entity, MessageCursor, Messages, Query, World,
    bevy_ecs::entity::{Entities, EntityHashMap, EntityHashSet},
};
use nara_physics::{
    ContactPair, PhysicsBodySample, PhysicsInterpolation, PhysicsInterpolationSettings,
    PhysicsMaterial, RigidBodyMode, parented_collider_rotation_2d,
};
use nara_scene::{
    EntityOrderKey,
    spatial::{SpatialRoots, Transform, WorldOriginRebaseEvent, WorldOriginRebasePoses3d},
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
    Joint2d, JointMotor2d, MassProperties2d, OneWayPassThrough2d, Physics2dConfig,
    PhysicsDisablePolicy2d, PhysicsError2d, PhysicsPose2d, RigidBody2d, Teleport2d, Velocity2d,
    dynamics::ConsumedImpulses,
    events::PhysicsMessages2d,
    native_groups, native_vector,
    one_way::{OneWayPhysicsHooks, OneWayState},
    scene_vector,
    simulation::{
        AreaInputs, AreaScratch, AreaState, BodyFilter, BodyInput, BodyInputItem, BodyOrder,
        ColliderGeometry2d, ColliderSpec, CompoundColliderGeometry2d, DisabledBodies, DropThroughs,
        JointInputs, MotorTarget, PreviousPhysicsPose2d, RapierEvents, RebaseInputs,
        RejectionWarnings, TransformWrite, WorldConfigWatch, registration_order, reserves_pose_3d,
        same_planar_pose, same_rotation, warn_config,
    },
    validate_shape_pose,
};

use nara_physics::GRAVITY_METERS_PER_SECOND_SQUARED;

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

impl JointEntry {
    fn retire(&self, native: &mut PhysicsWorld) {
        if let Some(joint) = native.impulse_joints.remove(self.handle, true)
            && !joint.data.contacts_enabled()
        {
            refresh_joint_contacts(native, [joint.body1(), joint.body2()]);
        }
    }
}

fn refresh_joint_contacts(native: &mut PhysicsWorld, bodies: [RigidBodyHandle; 2]) {
    for handle in bodies {
        for &collider in native.bodies[handle].colliders() {
            let collider = &mut native.colliders[collider];
            refresh_contacts(collider);
        }
    }
}

fn refresh_contacts(collider: &mut Collider) {
    let groups = collider.collision_groups();
    collider.set_collision_groups(InteractionGroups::new(
        !groups.memberships,
        groups.filter,
        groups.test_mode,
    ));
    collider.set_collision_groups(groups);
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

impl BodyEntry {
    fn retire(&self, native: &mut PhysicsWorld, removed_colliders: &mut Vec<ColliderHandle>) {
        native.remove_body(self.handle);
        if let Some(collider) = &self.collider {
            removed_colliders.push(collider.handle);
        }
    }
}

#[derive(Clone)]
pub(crate) struct BodyCollider {
    pub(crate) spec: ColliderSpec,
    pub(crate) handle: ColliderHandle,
    pub(crate) mass: Option<MassProperties2d>,
}

struct ColliderSettings {
    sensor: bool,
    hooks: ActiveHooks,
    groups: InteractionGroups,
    material: PhysicsMaterial,
}

impl ColliderSettings {
    fn insert(
        &self,
        native: &mut PhysicsWorld,
        entity: Entity,
        parent: RigidBodyHandle,
        shape: SharedShape,
    ) -> ColliderHandle {
        let pair_types = ActiveCollisionTypes::default()
            | ActiveCollisionTypes::KINEMATIC_FIXED
            | ActiveCollisionTypes::KINEMATIC_KINEMATIC;
        let builder = ColliderBuilder::new(shape)
            .user_data(entity.to_bits().into())
            .sensor(self.sensor)
            .collision_groups(self.groups)
            .friction(self.material.friction)
            .restitution(self.material.restitution)
            .active_collision_types(pair_types)
            .active_hooks(self.hooks)
            .active_events(ActiveEvents::COLLISION_EVENTS | ActiveEvents::CONTACT_FORCE_EVENTS)
            .contact_force_event_threshold(0.0);
        native.insert_collider(builder, Some(parent))
    }

    fn update(&self, colliders: &mut ColliderSet, handle: ColliderHandle, surface_changed: bool) {
        let collider = &colliders[handle];
        if surface_changed
            || collider.active_hooks() != self.hooks
            || collider.is_sensor() != self.sensor
            || collider.collision_groups() != self.groups
            || collider.friction() != self.material.friction
            || collider.restitution() != self.material.restitution
        {
            let collider = &mut colliders[handle];
            collider.set_sensor(self.sensor);
            collider.set_active_hooks(self.hooks);
            if surface_changed && collider.collision_groups() == self.groups {
                refresh_contacts(collider);
            } else {
                collider.set_collision_groups(self.groups);
            }
            collider.set_friction(self.material.friction);
            collider.set_restitution(self.material.restitution);
        }
    }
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
        let same_world = std::ptr::eq(watch.world.as_ptr(), Arc::as_ptr(&self.identity));
        if self.configured {
            watch.active = Some(
                Physics2dConfig::with_pixels_per_meter(self.pixels_per_meter()).unwrap_or_default(),
            );
        } else if same_world {
            watch.active = None;
        }
        let running = watch.active.is_some();
        let active = *watch.active.get_or_insert(config);
        if active != config && !watch.warned_scale {
            watch.warned_scale = true;
            warn_config(
                "physics2d.scale-changed",
                "Ignored a 2D physics scale change after simulation started",
            );
        }
        if !self.configured || !same_world {
            if running && !same_world && !watch.warned_replacement {
                watch.warned_replacement = true;
                warn_config(
                    "physics2d.world-replaced",
                    "The 2D physics world was replaced after simulation started; live solver state was lost",
                );
            }
            watch.world = Arc::downgrade(&self.identity);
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
                .filter_map(|(handle, body)| body.is_enabled().then_some(handle))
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
        self.bodies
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
            .collect()
    }

    pub(crate) fn compound_colliders(&self) -> Vec<CompoundColliderGeometry2d<'_>> {
        self.bodies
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
            .collect()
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
        samples.sort_unstable_by_key(|sample| self.body_order_key(sample.entity));
        samples
    }

    pub(crate) fn committed_contacts(&self) -> Vec<ContactPair<Vec2>> {
        let mut contacts: Vec<_> = self.active_contacts.values().copied().collect();
        contacts.sort_unstable_by_key(|pair| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
                pair.is_sensor,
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

    pub(crate) fn has_body(&self, entity: Entity) -> bool {
        self.bodies.contains_key(&entity)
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
        out.len_prefix(self.pending_rebase_contacts.len());
        for (pair, started) in &self.pending_rebase_contacts {
            out.entity(pair.a);
            out.entity(pair.b);
            out.flag(*started);
            out.flag(pair.is_sensor);
            out.floats(pair.point.to_array());
            out.floats(pair.normal.to_array());
            out.f32(pair.penetration);
        }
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
                        let rotation = snapshot.rotation;
                        if !rotation.is_finite() {
                            out.fail(nara_app::FixedDigestError::NonFinite);
                            return;
                        }
                        let [x, y, z, w] = rotation.to_array();
                        let flip = w < 0.0
                            || w == 0.0
                                && (x < 0.0 || x == 0.0 && (y < 0.0 || y == 0.0 && z < 0.0));
                        out.floats((if flip { -rotation } else { rotation }).to_array());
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
            .map(|p| ((id(p.collider1), id(p.collider2)), p))
            .collect();
        pairs.sort_unstable_by_key(|p| p.0);
        out.len_prefix(pairs.len());
        for ((a, b), pair) in pairs {
            out.u64(a);
            out.u64(b);
            for manifolds in [pair.manifolds(), pair.solver_manifolds()] {
                out.len_prefix(manifolds.len());
                for m in manifolds {
                    out.u64(m.subshape1.into());
                    out.u64(m.subshape2.into());
                    out.floats(m.data.normal.to_array());
                    out.len_prefix(m.points.len());
                    for p in &m.points {
                        out.floats(p.local_p1.to_array());
                        out.floats(p.local_p2.to_array());
                        out.floats([p.dist, p.data.impulse, p.data.warmstart_impulse]);
                        out.floats(p.data.tangent_impulse.iter().copied());
                        out.floats(p.data.warmstart_tangent_impulse.iter().copied());
                        out.floats(p.data.solver_dp1.to_array());
                        out.floats(p.data.solver_dp2.to_array());
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn step_physics(
        &mut self,
        changes: impl Iterator<Item = (bool, Entity)>,
        bodies: &Query<BodyInput, BodyFilter>,
        disabled: &DisabledBodies,
        area_inputs: &AreaInputs,
        drop_throughs: &mut DropThroughs,
        joints: &JointInputs,
        messages: &mut PhysicsMessages2d<'_>,
        commands: &mut Commands,
        events: &mut RapierEvents,
        areas: &mut AreaScratch,
        ordered: &mut Vec<Entity>,
        parked: &mut Vec<RigidBodyHandle>,
        warnings: &mut RejectionWarnings,
        entities: &Entities,
        default_mode: PhysicsInterpolation,
        dt: f32,
    ) {
        #[cfg(test)]
        {
            self.synced_last_tick = 0;
        }
        self.synchronized = true;
        self.errors.clear();
        for (present, entity) in changes {
            if !present {
                let entry = &self.bodies[&entity];
                let park = disabled
                    .get(entity)
                    .is_ok_and(|(policy, kind, shape, compound)| {
                        *policy == PhysicsDisablePolicy2d::Sleep
                            && (!entry.explicit_body || kind)
                            && entry
                                .collider
                                .as_ref()
                                .is_none_or(|collider| match &collider.spec {
                                    ColliderSpec::Primitive(_) => shape,
                                    ColliderSpec::Compound(_) => compound,
                                })
                    });
                if !park {
                    self.retire_body(entity);
                } else if !entry.parked {
                    parked.push(entry.handle);
                    self.park_body(entity);
                }
                continue;
            }
            let Ok(input) = bodies.get(entity) else {
                continue;
            };
            #[cfg(test)]
            {
                self.synced_last_tick += 1;
            }
            let teleport = input.teleport;
            match self.synchronize(input, default_mode) {
                Ok(consumed) => {
                    if self
                        .body_handle(entity)
                        .is_some_and(|handle| !self.native.bodies[handle].is_fixed())
                    {
                        self.writeback.push(entity);
                    }
                    if teleport {
                        commands.entity(entity).remove::<Teleport2d>();
                    }
                    if consumed.center {
                        commands.entity(entity).insert(ExternalImpulse2d::default());
                    }
                    if consumed.at_point {
                        commands
                            .entity(entity)
                            .insert(ExternalImpulseAtPoint2d::default());
                    }
                }
                Err(error) => {
                    self.retire_body(entity);
                    self.errors.insert(entity, error);
                }
            }
        }

        self.apply_character_pushes();
        self.synchronize_joints(joints, ordered);
        if self.one_way.has_surfaces() {
            ordered.extend(
                drop_throughs
                    .iter()
                    .filter_map(|(entity, pass)| pass.requested().then_some(entity)),
            );
            ordered.sort_unstable_by_key(|&entity| self.body_order_key(entity));
            for entity in ordered.drain(..) {
                if let Some(handle) = self.body_handle(entity) {
                    let body = &mut self.native.bodies[handle];
                    if body.is_dynamic() && body.is_sleeping() {
                        body.wake_up(true);
                    }
                }
            }
        }
        self.active_areas(area_inputs, &mut areas.active);
        self.apply_areas(areas, &mut messages.areas);
        self.step_native(
            dt,
            &|body| drop_throughs.get(body).ok().map(|(_, pass)| pass),
            events.handler(),
        );
        for handle in parked.drain(..) {
            if !self.native.bodies[handle].is_sleeping() {
                self.native.bodies[handle].sleep();
            }
        }
        self.areas.restore_authored(&mut self.native);
        if !areas.active.is_empty() {
            self.finish_areas(&areas.active, &mut messages.areas);
        }
        let passages = self.one_way.finish_step(&self.native, entities);
        for (entity, mut pass) in drop_throughs.iter_mut() {
            if !pass.remaining_seconds.is_finite() {
                self.errors
                    .entry(entity)
                    .or_insert(PhysicsError2d::InvalidOneWayPassThrough);
                pass.remaining_seconds = 0.0;
            }
            let remaining = (pass.remaining_seconds - dt).max(0.0);
            if pass.remaining_seconds != remaining {
                pass.remaining_seconds = remaining;
            }
            if pass
                .ignored_platforms
                .iter()
                .any(|&platform| passages.ended(entity, platform))
            {
                pass.ignored_platforms
                    .retain(|&platform| !passages.ended(entity, platform));
            }
        }
        warnings
            .0
            .retain(|entity| self.body_error(*entity).is_some());
        for (&entity, &error) in &self.errors {
            warnings.report(entity, "body input", error);
        }
        for (&entity, &error) in &self.areas.errors {
            if !self.errors.contains_key(&entity) {
                warnings.report(entity, "area input", error);
            }
        }
        events.publish(self, messages);
        self.forget_removed_colliders();
    }

    pub(crate) fn write_back_dynamic_state(
        &mut self,
        tick: u64,
        state: &mut Query<(&mut Transform, Option<&mut Velocity2d>), nara_ecs::With<RigidBody2d>>,
    ) {
        let Self {
            native,
            bodies,
            awake,
            writeback,
            velocity_kinematics,
            moving_bodies,
            committed_tick,
            ..
        } = self;
        *committed_tick = tick;
        for entity in moving_bodies.drain(..) {
            if let Some(entry) = bodies.get_mut(&entity)
                && !entry.parked
                && !native.bodies[entry.handle].is_fixed()
            {
                entry.pose.previous = entry.pose.current;
            }
        }
        let active = native.islands.active_bodies().filter_map(|handle| {
            let body = native.bodies.get(handle)?;
            (body.is_dynamic() && !body.is_sleeping())
                .then(|| Entity::from_bits(body.user_data as u64))
        });
        nara_physics::collect_writeback_candidates(
            writeback,
            awake,
            active,
            velocity_kinematics,
            |entity| {
                let order = bodies
                    .get(&entity)
                    .map_or((EntityOrderKey::Runtime(entity), None), |entry| entry.order);
                (registration_order(order), entity)
            },
        );
        #[cfg(test)]
        let (mut written, candidates) = (0, writeback.len());
        for entity in writeback.drain(..) {
            let Some(entry) = bodies.get_mut(&entity) else {
                continue;
            };
            let body = &native.bodies[entry.handle];
            if !entry.parked
                && !body.is_fixed()
                && let Ok((mut transform, velocity)) = state.get_mut(entity)
            {
                #[cfg(test)]
                {
                    written += 1;
                }
                let pose = if body.body_type() != RigidBodyType::KinematicPositionBased {
                    let pose = PhysicsPose2d::from_native(body.position());
                    if pose != entry.pose.current || !same_planar_pose(&transform, &entry.accepted)
                    {
                        let mut snapshot = *transform;
                        pose.write_transform(&mut snapshot);
                        if transform.set_if_neq(snapshot) {
                            entry.written = Some(TransformWrite {
                                snapshot,
                                tick: transform.last_changed(),
                            });
                        }
                    }
                    entry.accepted = *transform;
                    entry.local_target = pose;
                    if body.is_dynamic()
                        && let Some(mut velocity) = velocity
                    {
                        let result = Velocity2d::from_native(body);
                        if *velocity != result {
                            *velocity = result;
                        }
                    }
                    pose
                } else {
                    entry.local_target
                };
                if entry.pose.commit(pose, tick) {
                    moving_bodies.push(entity);
                }
            }
        }
        #[cfg(test)]
        {
            self.written_back_last_tick = written;
            self.writeback_candidates_last_tick = candidates;
        }
    }

    pub(crate) fn restore_physics_transforms(&mut self, world: &mut World) {
        for entity in self.visual_bodies.drain(..) {
            let Some(entry) = self.bodies.get_mut(&entity) else {
                continue;
            };
            let (Some(visual), Ok(mut actor)) =
                (entry.pose.visual.take(), world.get_entity_mut(entity))
            else {
                continue;
            };
            if actor.contains::<Teleport2d>() {
                continue;
            }
            let Some(mut transform) = actor.get_mut::<Transform>() else {
                continue;
            };
            let mut restored = *transform;
            if restored.translation.x == visual.translation.x {
                restored.translation.x = entry.accepted.translation.x;
            }
            if restored.translation.y == visual.translation.y {
                restored.translation.y = entry.accepted.translation.y;
            }
            if same_rotation(restored.rotation, visual.rotation) {
                restored.rotation = entry.accepted.rotation;
            }
            let wrote = transform.set_if_neq(restored);
            if same_planar_pose(&restored, &entry.accepted) {
                entry.accepted = restored;
                if wrote {
                    entry.written = Some(TransformWrite {
                        snapshot: restored,
                        tick: transform.last_changed(),
                    });
                }
            }
        }
    }

    pub(crate) fn interpolate_physics_transforms(
        &mut self,
        time: &RenderTime,
        fixed: &FixedTime,
        settings: &PhysicsInterpolationSettings,
        transforms: &mut Query<(
            &mut Transform,
            Option<&PhysicsInterpolation>,
            nara_ecs::Has<Teleport2d>,
        )>,
    ) {
        self.visual_bodies.clear();
        for &entity in &self.moving_bodies {
            let Some(entry) = self.bodies.get_mut(&entity) else {
                continue;
            };
            if let Ok((mut transform, mode, teleported)) = transforms.get_mut(entity) {
                let last = entry.pose.visual.unwrap_or(entry.accepted);
                if teleported {
                    entry.pose.visual = None;
                } else if same_planar_pose(&transform, &last) {
                    let mode = mode.copied().unwrap_or(settings.default_mode);
                    let visual = entry
                        .pose
                        .sample(mode, time.interpolation_alpha(), fixed.tick());
                    let mut snapshot = *transform;
                    visual.write_transform(&mut snapshot);
                    if visual.rotation == entry.pose.current.rotation {
                        snapshot.rotation = entry.accepted.rotation;
                    }
                    if visual.translation == entry.pose.current.translation {
                        snapshot.set_xy(entry.accepted.xy());
                    }
                    transform.set_if_neq(snapshot);
                    entry.pose.visual =
                        (!same_planar_pose(&snapshot, &entry.accepted)).then_some(snapshot);
                }
            }
            if entry.pose.visual.is_some() {
                self.visual_bodies.push(entity);
            }
        }
    }

    pub(crate) fn rebase_order(&self) -> Vec<Entity> {
        let mut entities: Vec<_> = self.bodies.keys().copied().collect();
        entities.sort_unstable_by_key(|&entity| (self.body_order_key(entity), entity));
        entities
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rebase_physics(
        &mut self,
        event: &WorldOriginRebaseEvent,
        poses: &WorldOriginRebasePoses3d,
        roots: &mut SpatialRoots,
        inputs: &mut RebaseInputs,
        events: &mut RapierEvents,
        contacts: &mut Messages<ContactEvent2d>,
        impacts: &mut Messages<ImpactEvent2d>,
    ) {
        let delta = -event.delta;
        let translate = |entity, point: Vec2| {
            poses
                .translate_position(entity, point.extend(0.0), delta)
                .truncate()
        };
        let translate_snapshot = |entity, snapshot: &mut Transform| {
            snapshot.set_xy(translate(entity, snapshot.xy()));
            snapshot.translation.z += delta.z;
        };
        let translate_contact = |first_entity, second_entity, point: Vec2| {
            let first = translate(first_entity, point);
            let second = translate(second_entity, point);
            if first == second {
                first
            } else {
                first * 0.5 + second * 0.5
            }
        };
        for entity in self.rebase_order() {
            let Some(entry) = self.bodies.get_mut(&entity) else {
                continue;
            };
            if roots.contains(entity) {
                translate_snapshot(entity, &mut entry.accepted);
                if let Some(write) = &mut entry.written {
                    translate_snapshot(entity, &mut write.snapshot);
                    if let Ok(local) = inputs.transforms.get(entity)
                        && *local == write.snapshot
                    {
                        write.tick = local.last_changed();
                    }
                }
                entry.pose.previous.translation =
                    translate(entity, entry.pose.previous.translation);
                entry.pose.current.translation = translate(entity, entry.pose.current.translation);
                entry.local_target.translation = translate(entity, entry.local_target.translation);
                if let Some(visual) = &mut entry.pose.visual {
                    translate_snapshot(entity, visual);
                }
                if let Some(motor) = &mut entry.pose.character_target {
                    translate_snapshot(entity, &mut motor.before);
                    translate_snapshot(entity, &mut motor.written);
                    motor.target.translation = translate(entity, motor.target.translation);
                }
                if let Some(residual) = self.posture_residuals.get_mut(&entity) {
                    let rounding = poses.root_translation_rounding(entity, event.delta);
                    for (axis, error) in residual.iter_mut().enumerate() {
                        *error -= f64::from(rounding[axis]);
                    }
                }
            }
            if let Some(axes) = &mut entry.parent_axes {
                axes.translation = translate(entity, axes.translation);
            }
            let body = &mut self.native.bodies[entry.handle];
            let mut current = *body.position();
            let mut next = *body.next_position();
            current.translation =
                native_vector(translate(entity, scene_vector(current.translation)));
            next.translation = native_vector(translate(entity, scene_vector(next.translation)));
            if current != *body.position() || next != *body.next_position() {
                body.set_position(current, false);
                if body.is_kinematic() && next != current {
                    let activation = *body.activation();
                    body.set_next_kinematic_position(next);
                    *body.activation_mut() = activation;
                }
            }
        }
        for pair in self.active_contacts.values_mut() {
            pair.point = translate_contact(pair.a, pair.b, pair.point);
        }
        for (pair, _) in &mut self.pending_rebase_contacts {
            pair.point = translate_contact(pair.a, pair.b, pair.point);
        }
        for contact in MessageCursor::default().read_mut(contacts) {
            contact.point = translate_contact(contact.a, contact.b, contact.point);
        }
        for impact in MessageCursor::default().read_mut(impacts) {
            impact.point = translate_contact(impact.a, impact.b, impact.point);
        }
        for (entity, mut force) in &mut inputs.forces {
            let point = translate(entity, force.point);
            if force.point != point {
                force.point = point;
            }
        }
        for (entity, mut impulse) in &mut inputs.impulses {
            let point = translate(entity, impulse.point);
            if impulse.point != point {
                impulse.point = point;
            }
        }
        self.one_way
            .translate_origin(&self.native.colliders, poses, delta);
        refresh_collisions(&mut self.native, &self.one_way, &inputs.passes, events);
        events.queue_rebase_contacts(self);
    }

    fn step_native<'a>(
        &'a mut self,
        dt: f32,
        passes: &'a (dyn Fn(Entity) -> Option<&'a OneWayPassThrough2d> + Send + Sync),
        events: &impl rapier2d::pipeline::EventHandler,
    ) {
        let hooks = OneWayPhysicsHooks {
            state: &self.one_way,
            passes,
            dt,
        };
        self.native.integration_parameters.dt = dt;
        self.native.step_with_events(&hooks, events);
    }

    fn synchronize(
        &mut self,
        input: BodyInputItem<'_, '_>,
        default_mode: PhysicsInterpolation,
    ) -> Result<ConsumedImpulses, PhysicsError2d> {
        let entity = input.entity;
        let local = input.local.ok_or(PhysicsError2d::MissingBodyTransform)?;
        let motion = input.kind.copied().unwrap_or_default().mode;
        if (motion.requires_root() || input.motor) && reserves_pose_3d(input.body_3d) {
            return Err(PhysicsError2d::ConflictingPoseWriters);
        }
        if !local.xy().is_finite() || !local.rotation.is_finite() {
            return Err(PhysicsError2d::InvalidPose);
        }
        if input.parented && motion.requires_root() {
            return Err(if motion == RigidBodyMode::Dynamic {
                PhysicsError2d::ParentedDynamic
            } else {
                PhysicsError2d::ParentedVelocityKinematic
            });
        }
        let body_type = match motion {
            RigidBodyMode::Static => RigidBodyType::Fixed,
            RigidBodyMode::KinematicPosition => RigidBodyType::KinematicPositionBased,
            RigidBodyMode::KinematicVelocity => RigidBodyType::KinematicVelocityBased,
            RigidBodyMode::Dynamic => RigidBodyType::Dynamic,
        };

        input.dynamics.validate()?;
        let mass = input.mass.copied();
        if let Some(mass) = mass {
            mass.validate()?;
        }
        if body_type.is_dynamic()
            && (input.collider.is_some_and(Collider2d::is_line)
                || input.compound.is_some_and(|spec| spec.massless))
        {
            return Err(PhysicsError2d::MasslessDynamicCollider);
        }
        let material = input.material.copied().unwrap_or_default();
        if !material.is_valid() {
            return Err(PhysicsError2d::InvalidMaterial);
        }
        let one_way = input.one_way.map(|one_way| one_way.surface()).transpose()?;
        let settings = ColliderSettings {
            sensor: input.sensor,
            hooks: if one_way.is_some() {
                ActiveHooks::MODIFY_SOLVER_CONTACTS | ActiveHooks::FILTER_CONTACT_PAIRS
            } else {
                ActiveHooks::empty()
            },
            groups: native_groups(input.groups.copied().unwrap_or_default()),
            material,
        };

        let prior = self.bodies.get(&entity);
        let prior_body = prior.map(|entry| &self.native.bodies[entry.handle]);
        let motor = prior
            .and_then(|entry| entry.pose.character_target.as_ref())
            .filter(|target| {
                nara_physics::PoseSource::resolve(
                    input.teleport,
                    same_planar_pose(local, &target.written),
                    false,
                ) == nara_physics::PoseSource::Motor
            });
        let edited_input = motor.map_or(local, |motor| &motor.before);
        let edited = prior.is_some_and(|entry| !same_planar_pose(edited_input, &entry.accepted));
        let mode = input.interpolation.copied().unwrap_or(default_mode);
        let velocity_driven = motion == RigidBodyMode::KinematicVelocity;
        let resumed = prior.is_some_and(|entry| entry.parked);
        let reposition = resumed || motion.should_reposition(edited, input.teleport, mode);
        let parent_axes = if input.parented {
            let (origin, x, y, _) = input
                .global
                .ok_or(PhysicsError2d::MissingBodyTransform)?
                .affine_2d_axes();
            Some(Affine2::from_cols(x, y, origin))
        } else {
            None
        };
        let parent_changed = prior.is_some_and(|entry| {
            entry.parent_axes != parent_axes
                || input.parented && entry.accepted.scale.truncate() != local.scale.truncate()
        });
        let matching_body = prior_body.filter(|body| body.body_type() == body_type);
        let update_pose = matching_body.is_none()
            || reposition
            || !(motion.requires_root() || !edited && motor.is_none() && !parent_changed);
        let local_target = if let Some(motor) = motor {
            motor.target
        } else if update_pose
            && prior.is_none_or(|entry| {
                input.teleport || resumed || !same_rotation(local.rotation, entry.accepted.rotation)
            })
        {
            PhysicsPose2d::from_transform(local)
        } else {
            PhysicsPose2d::new(
                local.xy(),
                prior.map_or(0.0, |entry| entry.local_target.rotation),
            )
        };
        let pose = match prior_body {
            Some(body) if !update_pose => {
                if body_type == RigidBodyType::KinematicPositionBased {
                    *body.next_position()
                } else {
                    *body.position()
                }
            }
            _ => {
                let pose = if let Some(axes) = parent_axes {
                    let angle = parented_collider_rotation_2d(axes, local.scale.truncate())
                        .ok_or(PhysicsError2d::InvalidPose)?;
                    PhysicsPose2d::new(axes.translation, angle)
                } else {
                    local_target
                };
                pose.native()?
            }
        };

        let prior_collider = prior.and_then(|entry| entry.collider.as_ref());
        let prior_spec = prior_collider.map(|entry| &entry.spec);
        let has_collider = input.collider.is_some() || input.compound.is_some();
        let replacement = match (input.collider, input.compound) {
            (Some(_), Some(_)) => {
                return Err(PhysicsError2d::ConflictingColliders);
            }
            (Some(spec), None) if !matches!(prior_spec, Some(ColliderSpec::Primitive(previous)) if spec == previous) => {
                Some((ColliderSpec::Primitive(spec.clone()), spec.native_shape()?))
            }
            (None, Some(spec)) if !matches!(prior_spec, Some(ColliderSpec::Compound(previous)) if spec == previous) => {
                Some((
                    ColliderSpec::Compound(spec.clone()),
                    spec.inner.rapier.clone(),
                ))
            }
            _ => None,
        };
        let pose_changed = prior_body.is_some_and(|body| body.position() != &pose);
        if has_collider && (replacement.is_some() || pose_changed) {
            if let Some(spec) = input.compound {
                spec.validate_world_edges(&pose)?;
            }
            if let Some((_, shape)) = &replacement {
                validate_shape_pose(shape, &pose)?;
            } else if let Some(collider) = prior_collider {
                validate_shape_pose(self.native.colliders[collider.handle].shared_shape(), &pose)?;
            }
        }

        let order = input.order_key();
        let initial_pose = if motion.requires_root() {
            PhysicsPose2d::from_native(&pose)
        } else {
            local_target
        };
        let entry = self.bodies.entry(entity).or_insert_with(|| BodyEntry {
            handle: self.native.insert_body(
                RigidBodyBuilder::new(body_type)
                    .pose(pose)
                    .user_data(entity.to_bits().into()),
            ),
            collider: None,
            parked: false,
            explicit_body: input.kind.is_some(),
            pose: PreviousPhysicsPose2d::new(initial_pose),
            accepted: *local,
            written: None,
            local_target,
            parent_axes,
            order,
        });
        entry.order = order;
        entry.explicit_body = input.kind.is_some();
        if resumed {
            entry.parked = false;
            entry.pose = PreviousPhysicsPose2d::new(initial_pose);
            let body = &mut self.native.bodies[entry.handle];
            body.set_enabled(true);
            body.wake_up(true);
            if let Some(collider) = &entry.collider {
                self.native.colliders[collider.handle].set_enabled(true);
            }
        }
        if velocity_driven {
            self.velocity_kinematics.insert(entity);
        } else {
            self.velocity_kinematics.remove(&entity);
        }
        let body = &self.native.bodies[entry.handle];
        let type_changed = body.body_type() != body_type;
        if update_pose || !edited {
            entry.accepted = *local;
        }
        if update_pose {
            entry.local_target = local_target;
        }
        entry.parent_axes = parent_axes;
        if type_changed && body_type == RigidBodyType::Fixed {
            entry.pose.tick = self.committed_tick;
        }
        entry.pose.snap |= reposition || type_changed || edited && !motion.requires_root();
        entry.pose.character_target = None;
        if type_changed || reposition {
            let body = &mut self.native.bodies[entry.handle];
            body.set_body_type(body_type, true);
            body.set_position(pose, true);
        } else if body_type == RigidBodyType::KinematicPositionBased
            && body.next_position() != &pose
        {
            self.native.bodies[entry.handle].set_next_kinematic_position(pose);
        } else if body.is_fixed() && body.position() != &pose {
            self.native.bodies[entry.handle].set_position(pose, false);
        }
        let ccd_enabled = body_type.is_dynamic() && input.ccd;
        if self.native.bodies[entry.handle].is_ccd_enabled() != ccd_enabled {
            self.native.bodies[entry.handle].enable_ccd(ccd_enabled);
        }

        let shape_changed = replacement.is_some();
        let mass_changed = resumed
            || type_changed
            || shape_changed
            || entry
                .collider
                .as_ref()
                .is_some_and(|collider| !has_collider || collider.mass != mass);
        if let Some((spec, shape)) = replacement {
            let handle = if let Some(collider) = &entry.collider {
                self.one_way.invalidate_geometry(collider.handle, entity);
                self.native.colliders[collider.handle].set_shape(shape);
                collider.handle
            } else {
                let handle = settings.insert(&mut self.native, entity, entry.handle, shape);
                self.collider_entities.insert(handle, entity);
                handle
            };
            entry.collider = Some(BodyCollider {
                spec,
                handle,
                mass: None,
            });
        } else if !has_collider && let Some(collider) = entry.collider.take() {
            self.one_way.set_surface(collider.handle, None);
            self.native.remove_collider(collider.handle);
            self.removed_colliders.push(collider.handle);
        }
        if let Some(collider) = &mut entry.collider {
            if body_type.is_dynamic() && (shape_changed || type_changed || reposition) {
                self.areas.moved_colliders.push(collider.handle);
            }
            let surface_changed = self.one_way.surface(collider.handle) != one_way;
            self.one_way.set_surface(collider.handle, one_way);
            settings.update(&mut self.native.colliders, collider.handle, surface_changed);
            if mass_changed {
                let native = &mut self.native.colliders[collider.handle];
                if let Some(spec) = mass {
                    native.set_mass_properties(spec.native(native.shape())?);
                } else {
                    native.set_density(1.0);
                }
                collider.mass = mass;
            }
        }
        input
            .dynamics
            .synchronize(&mut self.native, entry.handle, mass_changed)
    }

    fn synchronize_joints(&mut self, joints: &JointInputs, ordered: &mut Vec<Entity>) {
        self.joint_errors.clear();
        ordered.extend(self.joints.keys().filter(|&&owner| !joints.contains(owner)));
        ordered.sort_unstable_by_key(|owner| registration_order((self.joints[owner].order, None)));
        for owner in ordered.drain(..) {
            if let Some(entry) = self.joints.remove(&owner) {
                entry.retire(&mut self.native);
            }
        }

        ordered.extend(joints.iter().map(|(owner, ..)| owner));
        let order =
            |owner| EntityOrderKey::new(owner, joints.get(owner).ok().and_then(|(.., id)| id));
        ordered.sort_unstable_by_key(|&owner| registration_order((order(owner), None)));
        for owner in ordered.drain(..) {
            let Ok((_, &joint, motor, identity)) = joints.get(owner) else {
                continue;
            };
            let motor = motor.copied();
            let order = EntityOrderKey::new(owner, identity);
            if let Some(entry) = self.joints.get_mut(&owner)
                && entry.spec == joint
                && entry.motor == motor
                && self
                    .bodies
                    .get(&joint.first)
                    .is_some_and(|body| !body.parked)
                && self
                    .bodies
                    .get(&joint.second)
                    .is_some_and(|body| !body.parked)
                && self.native.impulse_joints.contains(entry.handle)
            {
                entry.order = order;
                continue;
            }
            if let Some(entry) = self.joints.remove(&owner) {
                entry.retire(&mut self.native);
            }
            match self.insert_joint(joint, motor, order) {
                Ok(entry) => {
                    self.joints.insert(owner, entry);
                }
                Err(error) => {
                    self.joint_errors.insert(owner, error);
                }
            }
        }
    }

    fn insert_joint(
        &mut self,
        joint: Joint2d,
        motor: Option<JointMotor2d>,
        order: EntityOrderKey,
    ) -> Result<JointEntry, PhysicsError2d> {
        if joint.first == joint.second {
            return Err(PhysicsError2d::JointSameBody);
        }
        let endpoint = |entity| {
            self.bodies
                .get(&entity)
                .filter(|body| !body.parked)
                .map(|body| body.handle)
                .ok_or(PhysicsError2d::JointBodyUnavailable(entity))
        };
        let first = endpoint(joint.first)?;
        let second = endpoint(joint.second)?;
        let handle = self
            .native
            .insert_impulse_joint(first, second, joint.native(motor)?);
        if !joint.contacts_enabled {
            refresh_joint_contacts(&mut self.native, [first, second]);
        }
        Ok(JointEntry {
            spec: joint,
            motor,
            handle,
            order,
        })
    }

    fn park_body(&mut self, entity: Entity) {
        self.retire_character_passages(entity);
        self.velocity_kinematics.remove(&entity);
        let entry = self.bodies.get_mut(&entity).unwrap();
        entry.parked = true;
        let body = &mut self.native.bodies[entry.handle];
        body.reset_forces(false);
        body.reset_torques(false);
        body.sleep();
        body.set_enabled(false);
        if let Some(collider) = &entry.collider {
            self.one_way.set_surface(collider.handle, None);
            self.native.colliders[collider.handle].set_enabled(false);
        }
    }

    fn retire_body(&mut self, entity: Entity) {
        self.posture_residuals.remove(&entity);
        self.retire_character_passages(entity);
        self.velocity_kinematics.remove(&entity);
        if let Some(entry) = self.bodies.remove(&entity) {
            self.retired_order.insert(entity, entry.order);
            if let Some(collider) = &entry.collider {
                self.one_way.set_surface(collider.handle, None);
            }
            entry.retire(&mut self.native, &mut self.removed_colliders);
        }
    }

    fn forget_removed_colliders(&mut self) {
        for handle in self.removed_colliders.drain(..) {
            self.collider_entities.remove(&handle);
        }
        self.retired_order.clear();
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

fn refresh_collisions(
    native: &mut PhysicsWorld,
    one_way: &OneWayState,
    passes: &Query<&OneWayPassThrough2d>,
    events: &RapierEvents,
) {
    let scratch = one_way.clone();
    let hooks = OneWayPhysicsHooks {
        state: &scratch,
        passes: &|entity| passes.get(entity).ok(),
        dt: native.integration_parameters.dt,
    };
    if native.impulse_joints.is_empty() {
        native.detect_collisions(&hooks, events.handler());
        return;
    }
    let flags: Vec<_> = native
        .colliders
        .iter_mut()
        .map(|(handle, collider)| {
            let flags = collider.active_hooks();
            collider.set_active_hooks(flags | ActiveHooks::FILTER_CONTACT_PAIRS);
            (handle, flags)
        })
        .collect();
    native.collision_pipeline.step(
        native.integration_parameters.prediction_distance(),
        &mut native.islands,
        &mut native.broad_phase,
        &mut native.narrow_phase,
        &mut native.bodies,
        &mut native.colliders,
        &RebaseContactFilter {
            joints: &native.impulse_joints,
            hooks,
        },
        events.handler(),
    );
    for (handle, flags) in flags {
        native.colliders[handle].set_active_hooks(flags);
    }
    let joint = native.impulse_joints.iter().next().map(|(id, _)| id);
    if let Some(joint) = joint {
        native.impulse_joints.get_mut(joint, false);
    }
}

struct RebaseContactFilter<'a> {
    joints: &'a ImpulseJointSet,
    hooks: OneWayPhysicsHooks<'a>,
}

impl PhysicsHooks for RebaseContactFilter<'_> {
    fn filter_contact_pair(&self, pair: &PairFilterContext<'_>) -> Option<SolverFlags> {
        let blocked = pair
            .rigid_body1
            .zip(pair.rigid_body2)
            .is_some_and(|(a, b)| {
                self.joints
                    .joints_between(a, b)
                    .any(|(_, joint)| !joint.data.contacts_enabled())
            });
        if blocked {
            None
        } else {
            self.hooks.filter_contact_pair(pair)
        }
    }

    fn modify_solver_contacts(&self, context: &mut ContactModificationContext<'_>) {
        self.hooks.modify_solver_contacts(context);
    }
}
