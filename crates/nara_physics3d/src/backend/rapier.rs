mod seams;

use std::collections::HashMap;

use nara_app::{FixedBytes, FixedTime, SpatialDiscontinuity};
use nara_core::{Mat3, Vec3};
use nara_ecs::{
    Commands, DetectChanges, Entity, EntityHashMap, EntityHashSet, EntityWorldMut, MessageCursor,
    Messages, Query, With, bevy_ecs::change_detection::Tick, bevy_ecs::error::warn,
};
use nara_physics::{ContactPair, PhysicsBodySample, PhysicsInterpolationSettings};
use nara_scene::{EntityOrderKey, SpatialRoots, WorldOriginRebaseEvent, WorldOriginRebasePoses3d};
use rapier3d::{
    math::{Pose, Vector},
    prelude::{
        ActiveHooks, ColliderHandle, EventHandler, ImpulseJointSet, PairFilterContext,
        PhysicsHooks, PhysicsWorld, RigidBody, RigidBodyHandle, RigidBodyPosition, RigidBodyType,
        SolverFlags,
    },
};

use crate::{
    Collider3d, ColliderGeometry3d, ColliderSpec, CompoundColliderGeometry3d, ContactEvent3d,
    ExternalImpulse3d, ExternalImpulseAtPoint3d, ImpactEvent3d, Joint3d, JointMotor3d,
    MassProperties3d, PhysicsError3d, PhysicsPose3d, PhysicsQueryFilter3d, RayHit3d, RigidBody3d,
    Sleeping3d, StepForce3d, Teleport3d, Velocity3d,
    events::PhysicsMessages3d,
    joint::{JointInputs, JointState},
    native_vector, scene_vector,
    simulation::{
        AreaInputs, AreaState, BodyFilter, BodyInput, BodyOutput, DirtyBodies, HierarchyPosition,
        PreviousPhysicsPose3d, RapierEvents, RebaseInputs, SpatialAncestors, composed_pose,
        registration_order,
    },
    vehicle::{
        Support, VehicleBodySnapshot, VehicleInputs, VehiclePhysicsBackend, VehicleStep,
        refresh_vehicle_queries,
    },
};

#[derive(Default)]
pub(crate) struct RapierWorld3d {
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

    pub(crate) fn colliders(&self) -> Vec<ColliderGeometry3d<'_>> {
        self.bodies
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
            .collect()
    }

    pub(crate) fn static_geometry(&self) -> Vec<ColliderGeometry3d<'_>> {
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
        colliders
            .into_iter()
            .flat_map(|(entity, spec, pose)| {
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
            .collect()
    }

    pub(crate) fn compound_colliders(&self) -> Vec<CompoundColliderGeometry3d<'_>> {
        self.bodies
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
            .collect()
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
        let mut contacts: Vec<_> = self.active_contacts.values().copied().collect();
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

    pub(crate) fn checkpoint_copy(&self) -> Self {
        let Self {
            native,
            posture_residuals,
            pending_pushes,
            areas,
            bodies,
            retired_order,
            collider_entities,
            active_contacts,
            pending_rebase_contacts,
            vehicle_supports,
            removed_colliders,
            visual_bodies,
            moving_bodies,
            errors,
            joints,
            initialized,
            reconcile_ecs,
            awake,
            velocity_kinematics,
            writeback,
            written,
            #[cfg(test)]
            bodies_synced_last_tick,
            #[cfg(test)]
            bodies_written_back_last_tick,
            #[cfg(test)]
            body_rows_scanned_last_tick,
        } = self;
        Self {
            native: clone_native(native),
            posture_residuals: posture_residuals.clone(),
            pending_pushes: pending_pushes.clone(),
            areas: areas.clone(),
            bodies: bodies.clone(),
            retired_order: retired_order.clone(),
            collider_entities: collider_entities.clone(),
            active_contacts: active_contacts.clone(),
            pending_rebase_contacts: pending_rebase_contacts.clone(),
            vehicle_supports: vehicle_supports.clone(),
            removed_colliders: removed_colliders.clone(),
            visual_bodies: visual_bodies.clone(),
            moving_bodies: moving_bodies.clone(),
            errors: errors.clone(),
            joints: joints.clone(),
            initialized: *initialized,
            reconcile_ecs: *reconcile_ecs,
            awake: awake.clone(),
            velocity_kinematics: velocity_kinematics.clone(),
            writeback: writeback.clone(),
            written: written.clone(),
            #[cfg(test)]
            bodies_synced_last_tick: *bodies_synced_last_tick,
            #[cfg(test)]
            bodies_written_back_last_tick: *bodies_written_back_last_tick,
            #[cfg(test)]
            body_rows_scanned_last_tick: *body_rows_scanned_last_tick,
        }
    }

    pub(crate) fn encode_solver_state(&self, entities: &[Entity], out: &mut FixedBytes<'_>) {
        out.f32(self.native.integration_parameters.dt);
        self.encode_pending_pushes(out);
        out.flag(
            self.native.integration_parameters.friction_model
                == rapier3d::dynamics::FrictionModel::Coulomb,
        );
        out.flag(self.initialized);
        out.len_prefix(self.pending_rebase_contacts.len());
        for (p, started) in &self.pending_rebase_contacts {
            out.entity(p.a);
            out.entity(p.b);
            out.flag(*started);
            out.flag(p.is_sensor);
            out.floats(p.point.to_array());
            out.floats(p.normal.to_array());
            out.f32(p.penetration);
        }
        for e in entities {
            out.option(self.vehicle_supports.get(e), |o, s| s.encode(o));
        }
        self.areas.encode(out);
        for &e in entities {
            let joint = self.joints.handle(e);
            out.option(
                joint.and_then(|h| self.native.impulse_joints.get(h)),
                |out, j| {
                    for i in 0..6 {
                        out.f32(j.impulses[i]);
                        out.f32(j.data.motors[i].impulse);
                        out.f32(j.data.limits[i].impulse);
                    }
                },
            );
            out.option(self.bodies.get(&e), |out, entry| {
                let body = &self.native.bodies[entry.handle];
                let sleep = body.activation();
                out.tag(body.body_type() as u8);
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
                out.floats(body.user_torque().to_array());
                encode_pose(out, PhysicsPose3d::from_native(body.next_position()));
                encode_pose(out, entry.pose.previous);
                encode_pose(out, entry.pose.current);
                out.option(entry.pose.character_target, encode_pose);
                out.option(self.posture_residuals.get(&e), |out, residual| {
                    for &axis in residual {
                        out.f64(axis);
                    }
                });
                out.flag(entry.pose.snap);
                out.u64(entry.pose.tick);
                out.option(entry.parented_position.as_ref(), |o, p| {
                    o.option(p.translation_root, |o, root| o.entity(root));
                    o.flag(p.root_has_exact_override);
                    for x in p.translation {
                        o.f64(x);
                    }
                });
                out.option(entry.last_velocity, |o, v| {
                    o.floats(v.linear.to_array());
                    o.floats(v.angular.to_array());
                });
                out.option(entry.sleeping, |o, v| {
                    o.flag(v.sleeping);
                    o.flag(v.can_sleep);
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
                    encode_pose(out, PhysicsPose3d::from_native(collider.position()));
                    encode_pose(out, PhysicsPose3d::from_native(&c.base_offset));
                    out.option(c.mesh_residual, |o, m| o.floats(m.to_cols_array()));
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
                        out.f32(p.data.warmstart_twist_impulse);
                        out.floats(p.data.warmstart_tangent_world.to_array());
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn step_physics(
        &mut self,
        time: &FixedTime,
        settings: &PhysicsInterpolationSettings,
        bodies: &Query<BodyInput, BodyFilter>,
        dirty: &DirtyBodies,
        area_inputs: &AreaInputs,
        vehicle_inputs: &mut VehicleInputs,
        ancestors: &SpatialAncestors,
        joints: &JointInputs,
        messages: &mut PhysicsMessages3d<'_>,
        commands: &mut Commands,
        events: &mut RapierEvents,
        visited: &mut EntityHashSet,
        vehicles: &mut VehicleStep,
    ) {
        for entity in self.written.drain(..) {
            if let Some(entry) = self.bodies.get_mut(&entity) {
                entry.transform_written = None;
                entry.velocity_written = None;
                entry.sleeping_written = None;
            }
        }
        self.initialized = true;
        #[cfg(test)]
        {
            self.bodies_synced_last_tick = 0;
            self.body_rows_scanned_last_tick = dirty.scanned_rows;
        }
        for &entity in &dirty.ordered {
            if !bodies.contains(entity) {
                self.retire(entity);
            }
        }
        for &entity in &dirty.ordered {
            let Ok(input) = bodies.get(entity) else {
                continue;
            };
            let teleport = input.teleport;
            #[cfg(test)]
            {
                self.bodies_synced_last_tick += 1;
            }
            match self.synchronize(input, ancestors, visited, settings.default_mode) {
                Ok(consumed) => {
                    self.errors.remove(&entity);
                    if self
                        .body_handle(entity)
                        .is_some_and(|handle| !self.native.bodies[handle].is_fixed())
                    {
                        self.writeback.push(entity);
                    }
                    if teleport {
                        commands.entity(entity).queue_handled(
                            |mut body: EntityWorldMut| {
                                body.entry::<SpatialDiscontinuity>()
                                    .and_modify(|mut discontinuity| discontinuity.bump())
                                    .or_insert_with(|| {
                                        let mut discontinuity = SpatialDiscontinuity::default();
                                        discontinuity.bump();
                                        discontinuity
                                    });
                                body.remove::<Teleport3d>();
                            },
                            warn,
                        );
                    }
                    if consumed.center {
                        commands.entity(entity).insert(ExternalImpulse3d::default());
                    }
                    if consumed.at_point {
                        commands
                            .entity(entity)
                            .insert(ExternalImpulseAtPoint3d::default());
                    }
                    if consumed.step_force {
                        commands.entity(entity).insert(StepForce3d::default());
                    }
                }
                Err(error) => {
                    self.retire(entity);
                    self.errors.insert(entity, error);
                }
            }
        }
        self.apply_character_pushes();
        self.reconcile_ecs = false;
        let entries = &self.bodies;
        self.joints.synchronize(&mut self.native, joints, |entity| {
            entries.get(&entity).map(|entry| entry.handle)
        });

        let areas = self.active_areas(area_inputs);
        let dt = time.delta().as_secs_f32();
        self.native.integration_parameters.dt = dt;
        self.apply_areas(&areas, area_inputs.origin_y(), &mut messages.areas);
        if vehicles.collect(self, vehicle_inputs) {
            let changed = dirty
                .ordered
                .iter()
                .filter_map(|entity| Some(self.bodies.get(entity)?.collider.as_ref()?.handle));
            refresh_vehicle_queries(&mut self.native, changed);
            vehicles.apply(self, vehicle_inputs, dt);
        }
        // The hook cannot borrow the mutable joint sets during the step.
        let contacts_disabled = self
            .native
            .impulse_joints
            .iter()
            .filter(|(_, joint)| !joint.data.contacts_enabled)
            .map(|(_, joint)| (joint.body1(), joint.body2()))
            .collect();
        // An articulation may filter self-contacts across nonadjacent links.
        // Keep native manifolds for those bodies without affecting unrelated pairs.
        let articulated = self
            .native
            .multibody_joints
            .multibodies()
            .flat_map(|body| body.links().map(|link| link.rigid_body_handle()))
            .collect();
        self.native.step_with_events(
            &seams::CompoundSeams {
                contacts: &self.active_contacts,
                bodies: &self.bodies,
                contacts_disabled,
                articulated,
            },
            events.handler(),
        );
        vehicles.restore(self);
        vehicles.publish(vehicle_inputs);
        self.areas.restore_authored(&mut self.native);
        if !areas.is_empty() {
            self.finish_areas(&areas, &mut messages.areas);
        }
        events.publish(self, messages);
        self.forget_removed_colliders();
    }

    pub(crate) fn write_back_dynamic_state(
        &mut self,
        time: &FixedTime,
        state: &mut Query<BodyOutput, With<RigidBody3d>>,
    ) {
        let Self {
            native,
            bodies,
            awake,
            writeback,
            written: pending_stamps,
            velocity_kinematics,
            moving_bodies,
            ..
        } = self;
        for entity in moving_bodies.drain(..) {
            if let Some(entry) = bodies.get_mut(&entity) {
                entry.pose.previous = entry.pose.current;
                entry.pose.tick = 0;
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
                    .map_or(EntityOrderKey::Runtime(entity), |entry| entry.order);
                registration_order(order)
            },
        );
        #[cfg(test)]
        let mut written = 0;
        for entity in writeback.drain(..) {
            let Some(entry) = bodies.get_mut(&entity) else {
                continue;
            };
            let body = &native.bodies[entry.handle];
            let Ok(mut output) = state.get_mut(entity) else {
                continue;
            };
            let local = PhysicsPose3d::from_transform(&output.transform);
            if body.body_type() == RigidBodyType::KinematicPositionBased {
                if entry.pose.commit(local, time.tick()) {
                    moving_bodies.push(entity);
                }
            } else if !body.is_fixed() {
                #[cfg(test)]
                {
                    written += 1;
                }
                let pose = PhysicsPose3d::from_native(body.position());
                if entry.pose.commit(pose, time.tick()) {
                    moving_bodies.push(entity);
                }
                let pose_changed = local != pose;
                if pose_changed {
                    pose.write_transform(&mut output.transform);
                    entry.transform_written = Some(output.transform.last_changed());
                }
                let mut velocity_changed = false;
                entry.last_velocity = None;
                if body.is_dynamic()
                    && let Some(mut velocity) = output.velocity
                {
                    let result = Velocity3d::from_native(body);
                    entry.last_velocity = Some(result);
                    if *velocity != result {
                        *velocity = result;
                        entry.velocity_written = Some(velocity.last_changed());
                        velocity_changed = true;
                    }
                }
                let mut sleep_changed = false;
                if body.is_dynamic()
                    && let Some(ref mut state) = output.sleeping
                {
                    let sleeping = body.is_sleeping();
                    if state.sleeping != sleeping {
                        state.sleeping = sleeping;
                        entry.sleeping_written = Some(state.last_changed());
                        sleep_changed = true;
                    }
                    entry.sleeping = Some(**state);
                }
                if pose_changed || velocity_changed || sleep_changed {
                    pending_stamps.push(entity);
                }
            }
        }
        #[cfg(test)]
        {
            self.bodies_written_back_last_tick = written;
        }
    }

    pub(crate) fn rebase_order(&self) -> Vec<Entity> {
        let mut entities: Vec<_> = self.bodies.keys().copied().collect();
        entities.sort_unstable_by_key(|&entity| (self.entity_order(entity), entity));
        entities
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rebase_physics(
        &mut self,
        event: &WorldOriginRebaseEvent,
        rebased: &WorldOriginRebasePoses3d,
        roots: &mut SpatialRoots,
        inputs: &mut RebaseInputs,
        events: &mut RapierEvents,
        contacts: &mut Messages<ContactEvent3d>,
        impacts: &mut Messages<ImpactEvent3d>,
    ) {
        let delta = -event.delta;
        let translate_point = |entity, point| rebased.translate_position(entity, point, delta);
        let translate_contact = |first, second, point| {
            let first = translate_point(first, point);
            let second = translate_point(second, point);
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
                entry.pose.translate(delta);
                if let Some(residual) = self.posture_residuals.get_mut(&entity) {
                    let rounding = rebased.root_translation_rounding(entity, event.delta);
                    for (axis, error) in residual.iter_mut().zip(rounding.to_array()) {
                        *axis -= f64::from(error);
                    }
                }
            }
            let body = &mut self.native.bodies[entry.handle];
            let authored = entry.parented_position.as_mut().map(|position| {
                let previous = position.rounded();
                let recomposed =
                    inputs
                        .ancestors
                        .get(entity)
                        .ok()
                        .and_then(|(local, parent, _)| {
                            composed_pose(
                                entity,
                                local?,
                                Some(parent?),
                                &inputs.ancestors,
                                &mut inputs.visited,
                            )
                            .ok()
                            .map(|(_, committed)| committed)
                        });
                let shift = if let Some(root) = position.translation_root
                    && let Some(committed) = recomposed
                    && committed.translation_root == Some(root)
                {
                    position.root_has_exact_override = committed.root_has_exact_override;
                    if !roots.contains(root) {
                        Vec3::ZERO.as_dvec3()
                    } else if committed.root_has_exact_override {
                        delta.as_dvec3()
                    } else {
                        delta.as_dvec3()
                            + rebased
                                .root_translation_rounding(root, event.delta)
                                .as_dvec3()
                    }
                } else {
                    let global_shift =
                        translate_point(entity, previous).as_dvec3() - previous.as_dvec3();
                    if global_shift == Vec3::ZERO.as_dvec3() {
                        global_shift
                    } else if let Some(committed) = recomposed {
                        let exact_shift = [
                            committed.translation[0] - position.translation[0],
                            committed.translation[1] - position.translation[1],
                            committed.translation[2] - position.translation[2],
                        ];
                        let margin = f64::from(previous.abs().max_element().max(1.0)) * 1.0e-5;
                        if (exact_shift[0] - global_shift.x).abs() <= margin
                            && (exact_shift[1] - global_shift.y).abs() <= margin
                            && (exact_shift[2] - global_shift.z).abs() <= margin
                        {
                            Vec3::ZERO.as_dvec3()
                                + Vec3::X.as_dvec3() * exact_shift[0]
                                + Vec3::Y.as_dvec3() * exact_shift[1]
                                + Vec3::Z.as_dvec3() * exact_shift[2]
                        } else {
                            global_shift
                        }
                    } else {
                        global_shift
                    }
                };
                for (axis, delta) in position.translation.iter_mut().zip(shift.to_array()) {
                    *axis += delta;
                }
                (previous.as_dvec3(), position.rounded().as_dvec3())
            });
            let translate = |position| {
                authored.map_or_else(
                    || native_vector(translate_point(entity, scene_vector(position))),
                    |(previous, current)| {
                        native_vector(
                            (scene_vector(position).as_dvec3() - previous + current).as_vec3(),
                        )
                    },
                )
            };
            let mut pose = *body.position();
            let mut next = *body.next_position();
            pose.translation = translate(pose.translation);
            next.translation = translate(next.translation);
            if pose != *body.position() || next != *body.next_position() {
                body.set_position(pose, false);
                if body.is_kinematic() && next != pose {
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
        for (entity, mut wheel) in &mut inputs.wheels {
            if let Some(mut contact) = wheel.contact {
                let point = translate_point(contact.entity, contact.point);
                if point != translate_point(entity, contact.point)
                    || translate_point(contact.entity, Vec3::ZERO)
                        != translate_point(entity, Vec3::ZERO)
                {
                    wheel.contact = None;
                    wheel.normal_load = 0.0;
                } else if point != contact.point {
                    contact.point = point;
                    wheel.contact = Some(contact);
                }
            }
        }
        for (entity, mut force) in &mut inputs.forces {
            let point = translate_point(entity, force.point);
            if point != force.point {
                force.point = point;
            }
        }
        for (entity, mut impulse) in &mut inputs.impulses {
            let point = translate_point(entity, impulse.point);
            if point != impulse.point {
                impulse.point = point;
            }
        }
        for (handle, collider) in self.native.colliders.iter_mut() {
            if collider.parent().is_none() {
                let mut pose = *collider.position();
                let Some(&entity) = self.collider_entities.get(&handle) else {
                    continue;
                };
                pose.translation =
                    native_vector(translate_point(entity, scene_vector(pose.translation)));
                collider.set_position(pose);
            }
        }
        refresh_rebased_contacts(&mut self.native, events.handler());
        events.queue_rebase_contacts(self);
    }
}

pub(crate) fn encode_pose(out: &mut FixedBytes<'_>, value: PhysicsPose3d) {
    out.floats(value.translation.to_array());
    out.quat(value.rotation.to_array());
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

fn refresh_rebased_contacts(native: &mut PhysicsWorld, events: &dyn EventHandler) {
    if native.impulse_joints.is_empty() {
        native.detect_collisions(&(), events);
        return;
    }
    let flags: Vec<_> = native
        .colliders
        .iter_mut()
        .map(|(id, collider)| {
            let flags = collider.active_hooks();
            collider.set_active_hooks(flags | ActiveHooks::FILTER_CONTACT_PAIRS);
            (id, flags)
        })
        .collect();
    native.collision_pipeline.step(
        native.integration_parameters.prediction_distance(),
        &mut native.islands,
        &mut native.broad_phase,
        &mut native.narrow_phase,
        &mut native.bodies,
        &mut native.colliders,
        &JointContactFilter(&native.impulse_joints),
        events,
    );
    for (id, flags) in flags {
        native.colliders[id].set_active_hooks(flags);
    }
    let joint = native.impulse_joints.iter().next().map(|(id, _)| id);
    if let Some(joint) = joint {
        native.impulse_joints.get_mut(joint, false);
    }
}

struct JointContactFilter<'a>(&'a ImpulseJointSet);

impl PhysicsHooks for JointContactFilter<'_> {
    fn filter_contact_pair(&self, pair: &PairFilterContext<'_>) -> Option<SolverFlags> {
        let blocked = pair
            .rigid_body1
            .zip(pair.rigid_body2)
            .is_some_and(|(a, b)| {
                self.0
                    .joints_between(a, b)
                    .any(|(_, joint)| !joint.data.contacts_enabled)
            });
        (!blocked).then(SolverFlags::default)
    }
}

fn rapier_body_snapshot(body: &RigidBody) -> VehicleBodySnapshot {
    let mass = body.mass_properties();
    let inv_i = mass.effective_world_inv_inertia;
    let world_inv_inertia = Mat3::from_cols(
        scene_vector(inv_i * Vector::X),
        scene_vector(inv_i * Vector::Y),
        scene_vector(inv_i * Vector::Z),
    );
    VehicleBodySnapshot {
        pose: PhysicsPose3d::from_native(body.position()),
        is_dynamic: body.is_dynamic(),
        is_sleeping: body.is_sleeping(),
        center_of_mass: scene_vector(body.center_of_mass()),
        linear_velocity: scene_vector(body.linvel()),
        angular_velocity: scene_vector(body.angvel()),
        effective_inv_mass: scene_vector(mass.effective_inv_mass),
        effective_world_inv_inertia: world_inv_inertia,
        user_force: scene_vector(body.user_force()),
        user_torque: scene_vector(body.user_torque()),
        gravity_scale: body.gravity_scale(),
    }
}

impl VehiclePhysicsBackend for RapierWorld3d {
    fn vehicle_entity_order(&self, entity: Entity) -> EntityOrderKey {
        self.entity_order(entity)
    }

    fn vehicle_gravity(&self) -> Vec3 {
        scene_vector(self.native.gravity)
    }

    fn vehicle_supports_mut(&mut self) -> &mut EntityHashMap<Support> {
        &mut self.vehicle_supports
    }

    fn dynamic_chassis_snapshot(&self, entity: Entity) -> Option<VehicleBodySnapshot> {
        let handle = self.body_handle(entity)?;
        let body = self.native.bodies.get(handle)?;
        (body.is_dynamic() && body.is_enabled() && body.mass().is_finite() && body.mass() > 0.0)
            .then(|| rapier_body_snapshot(body))
    }

    fn body_snapshot(&self, entity: Entity) -> Option<VehicleBodySnapshot> {
        let handle = self.body_handle(entity)?;
        let body = self.native.bodies.get(handle)?;
        Some(rapier_body_snapshot(body))
    }

    fn body_velocity_at_contact(&self, entity: Entity, point: Vec3, dt: f32) -> Vec3 {
        let Some(handle) = self.body_handle(entity) else {
            return Vec3::ZERO;
        };
        let Some(body) = self.native.bodies.get(handle) else {
            return Vec3::ZERO;
        };
        let point = native_vector(point);
        let vel = if body.body_type() == RigidBodyType::KinematicPositionBased {
            let position = RigidBodyPosition {
                position: *body.position(),
                next_position: *body.next_position(),
            };
            let center = body.local_center_of_mass();
            position
                .interpolate_velocity(dt.recip(), center)
                .velocity_at_point(point, position.position * center)
        } else {
            body.velocity_at_point(point)
        };
        scene_vector(vel)
    }

    fn vehicle_cast_ray(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<RayHit3d>, PhysicsError3d> {
        self.cast_ray_with_predicate(origin, direction, max_distance, filter, |_| true)
    }

    fn vehicle_cast_ray_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<RayHit3d>, PhysicsError3d> {
        self.cast_ray_all(origin, direction, max_distance, filter)
    }

    fn wake_dynamic_body(&mut self, entity: Entity) {
        let Some(handle) = self.body_handle(entity) else {
            return;
        };
        if self
            .native
            .bodies
            .get(handle)
            .is_some_and(|body| body.is_dynamic() && body.is_sleeping())
        {
            self.native.wake_up(handle, true);
        }
    }

    fn apply_vehicle_wrench(
        &mut self,
        entity: Entity,
        force: Vec3,
        torque: Vec3,
    ) -> Option<(Vec3, Vec3)> {
        let handle = self.body_handle(entity)?;
        let body = self.native.bodies.get_mut(handle)?;
        let orig_f = scene_vector(body.user_force());
        let orig_t = scene_vector(body.user_torque());
        if !(orig_f + force).is_finite() || !(orig_t + torque).is_finite() {
            return None;
        }
        body.add_force(native_vector(force), false);
        body.add_torque(native_vector(torque), false);
        Some((orig_f, orig_t))
    }

    fn restore_vehicle_wrench(
        &mut self,
        entity: Entity,
        original_force: Vec3,
        original_torque: Vec3,
    ) {
        let Some(handle) = self.body_handle(entity) else {
            return;
        };
        let Some(body) = self.native.bodies.get_mut(handle) else {
            return;
        };
        let orig_f = native_vector(original_force);
        let orig_t = native_vector(original_torque);
        if body.user_force() != orig_f {
            body.reset_forces(false);
            body.add_force(orig_f, false);
        }
        if body.user_torque() != orig_t {
            body.reset_torques(false);
            body.add_torque(orig_t, false);
        }
    }
}
