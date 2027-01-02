use super::*;

#[derive(Clone)]
pub(super) struct BaryxBodyCollider {
    pub(super) spec: ColliderSpec,
    pub(super) shapes: Vec<ShapeId>,
    pub(super) sensor: bool,
    pub(super) groups: CollisionGroups3d,
    pub(super) material: PhysicsMaterial,
    pub(super) mesh_residual: Option<Mat3>,
    pub(super) mesh_source: Option<MeshCollider3d>,
    pub(super) base_offset: Transform3,
    pub(super) offset: Transform3,
    pub(super) mass: Option<MassProperties3d>,
    pub(super) unit_mass: f32,
    shape_local_offset: Transform3,
}

#[derive(Clone)]
pub(super) struct BaryxBodyEntry {
    pub(super) body_id: BodyId,
    pub(super) motion: RigidBodyMode,
    pub(super) collider: Option<BaryxBodyCollider>,
    pub(super) pose: PreviousPhysicsPose3d,
    pub(super) order: EntityOrderKey,
    pub(super) parented_position: Option<HierarchyPosition>,
    pub(super) transform_written: Option<Tick>,
    pub(super) velocity_written: Option<Tick>,
    pub(super) sleeping_written: Option<Tick>,
    pub(super) last_velocity: Option<Velocity3d>,
    pub(super) sleeping: Option<Sleeping3d>,
    pub(super) was_awake: bool,
    pub(super) locked_axes: LockedAxes3d,
    pub(super) ccd: bool,
    pub(super) damping: (f32, f32),
    pub(super) damping_dt: f32,
    pub(super) applied_damping: (f32, f32),
    pub(super) gravity_scale: f32,
    pub(super) applied_gravity_scale: f32,
    pub(super) user_force: Vec3,
    pub(super) user_torque: Vec3,
    pub(super) step_force: StepForce3d,
    pub(super) cached_mass: f32,
    pub(super) cached_local_com: Vec3,
    pub(super) cached_local_inertia: SymMat3,
    pub(super) mass_version: u64,
    pub(super) pending_kinematic_target: Option<PhysicsPose3d>,
    pub(super) kinematic_vel: (Vec3, Vec3),
    pub(super) vehicle_quiet_time: f32,
}

// Invalid ECS input retires the body. A rejected native edit preserves the committed body.
pub(super) enum BodySyncError {
    Invalid(PhysicsError3d),
    RolledBack(PhysicsError3d),
}

impl From<PhysicsError3d> for BodySyncError {
    fn from(error: PhysicsError3d) -> Self {
        Self::Invalid(error)
    }
}

fn edit_body<T>(
    world: &mut World3d,
    scratch: &mut baryx_3d::World3dCoreCheckpoint,
    transactional: bool,
    edit: impl FnOnce(&mut World3d) -> Result<T, PhysicsError3d>,
) -> Result<T, BodySyncError> {
    if !transactional {
        return edit(world).map_err(BodySyncError::Invalid);
    }
    let mut reason = PhysicsError3d::InvalidCollider;
    world
        .try_core_transaction(scratch, |world| {
            edit(world).map_err(|err| {
                reason = err;
                baryx_3d::PhysicsError::InvalidHandle
            })
        })
        .map_err(|_| BodySyncError::RolledBack(reason))
}

mod collider;
mod native;
use crate::simulation::BodyInputItem;
type MassProps = (f32, Vec3, SymMat3);
struct ColliderReplacement3d {
    spec: ColliderSpec,
    parts: Vec<(Transform3, Shape3d)>,
    base_offset: Transform3,
    mesh_residual: Option<Mat3>,
    mesh_source: Option<MeshCollider3d>,
}

#[derive(Clone, Copy)]
struct BodyTarget {
    motion: RigidBodyMode,
    body_type: BodyType,
    local: PhysicsPose3d,
    pose_tf: Transform3,
    parented_position: Option<HierarchyPosition>,
    edited: bool,
    reposition: bool,
    offset: Transform3,
    material: PhysicsMaterial,
    groups: CollisionGroups3d,
    mass: Option<MassProperties3d>,
}
struct BodySyncPlan {
    target: BodyTarget,
    replacement: Option<ColliderReplacement3d>,
    local_pose: Transform3,
    unit_mass: f32,
    precomputed_mass: Option<MassProps>,
    order: EntityOrderKey,
    created: bool,
    type_changed: bool,
    old_sensor: Option<bool>,
    has_collider: bool,
    remount: bool,
    edit: bool,
    eff_dt: Option<f32>,
    eff_damping: (f32, f32),
    user_data: u64,
    user_force: Vec3,
    user_torque: Vec3,
}

impl BaryxWorld3d {
    pub(super) fn retire_body(&mut self, entity: Entity) {
        #[cfg(feature = "reelback")]
        if let Some(h) = self.storage.host() {
            let exit = reelback_core::CompletedTick(h.world().step_index());
            if let Err(e) = self.quarantine(entity, exit) {
                self.failure.get_or_insert(e);
            } else {
                self.network.ecs_parked.insert(entity);
            }
            return;
        }
        self.state.posture_residuals.remove(&entity);
        self.clear_body_activity(entity);
        self.state
            .pending_pushes
            .retain(|push| push.target_entity != entity);
        self.state.sensor_entities.remove(&entity);
        self.state.zero_mask_entities.remove(&entity);
        // Retire contacts together after all body edits have committed.
        self.scratch.contacts.retiring.insert(entity);
        if let Some(entry) = self.state.bodies.remove(&entity) {
            self.state.retired_order.insert(entity, entry.order);
            if let Some(col) = entry.collider {
                for sid in col.shapes {
                    self.state.shape_entities.remove(&sid);
                }
            }
            self.state.body_entities.remove(&entry.body_id);
            checked_native!(self, self.storage.world_mut().destroy_body(entry.body_id));
        }
        self.state.errors.remove(&entity);
    }

    pub(super) fn clear_body_activity(&mut self, e: Entity) {
        self.state.awake_dynamic.retain(|&entity| entity != e);
        self.state.compound_bounds.remove(&e);
        self.state.persistent_loads.remove(&e);
        self.retire_vehicle_supports(e);
        self.state.areas.effects.applied.remove(&e);
        self.state.velocity_kinematics.remove(&e);
        self.state.kinematics.remove(&e);
        self.scratch.step_area_forces.remove(&e);
        self.scratch.vehicle_wrenched_this_step.remove(&e);
        self.scratch.vehicle_woken_this_step.remove(&e);
    }

    pub(super) fn compute_collider_mass_props(
        (unit_mass, unit_com, unit_inertia): MassProps,
        col_local: Transform3,
        mass: Option<MassProperties3d>,
        dynamic: bool,
    ) -> Result<(f32, Vec3, SymMat3), PhysicsError3d> {
        if !dynamic {
            let local_com = mass.and_then(|m| m.center_of_mass).unwrap_or_else(|| {
                if unit_mass > 0.0 && unit_com.is_finite() {
                    unit_com
                } else {
                    from_bx_vec3(col_local.p)
                }
            });
            if !local_com.is_finite() {
                return Err(PhysicsError3d::InvalidMassProperties);
            }
            return Ok((0.0, local_com, SymMat3::default()));
        }
        if unit_mass <= 0.0 {
            return Err(PhysicsError3d::InvalidMassProperties);
        }
        let (m, com, inertia) = match mass {
            Some(MassProperties3d {
                mass: ColliderMass3d::Mass(explicit_mass),
                center_of_mass,
            }) => {
                let scale = explicit_mass / unit_mass;
                (
                    explicit_mass,
                    center_of_mass.unwrap_or(unit_com),
                    scale_sym_mat3(unit_inertia, scale),
                )
            }
            Some(MassProperties3d {
                mass: ColliderMass3d::Density(d),
                center_of_mass,
            }) => (
                unit_mass * d,
                center_of_mass.unwrap_or(unit_com),
                scale_sym_mat3(unit_inertia, d),
            ),
            None => (unit_mass, unit_com, unit_inertia),
        };
        let inv = inertia.inverse_or_zero();
        if !positive_finite(m)
            || !(1.0 / m).is_finite()
            || !com.is_finite()
            || !valid_inertia(inertia)
            || !inertia.is_positive_definite_f64()
            || !(inv.zz > 0.0 && sym_mat3_finite(inv))
        {
            return Err(PhysicsError3d::InvalidMassProperties);
        }
        Ok((m, com, inertia))
    }

    pub(super) fn synchronize_body(
        &mut self,
        input: crate::simulation::BodyInputItem<'_, '_>,
        ancestors: &SpatialAncestors,
        visited: &mut EntityHashSet,
        default_mode: PhysicsInterpolation,
        step_dt: Option<f32>,
    ) -> Result<ConsumedImpulses, BodySyncError> {
        let target = self.validate_body_input(&input, ancestors, visited, default_mode)?;
        let mut plan = self.plan_body_sync(&input, target, step_dt)?;
        let staged = self.apply_native_body_edit(&input, &mut plan)?;
        self.commit_body_wrapper_state(&input, &plan, staged)?;
        let consumed = self.sync_body_dynamics(&input, &plan);
        self.state.index_loads(input.entity);
        Ok(consumed)
    }

    fn validate_body_input(
        &self,
        input: &BodyInputItem<'_, '_>,
        ancestors: &SpatialAncestors,
        visited: &mut EntityHashSet,
        default_mode: PhysicsInterpolation,
    ) -> Result<BodyTarget, BodySyncError> {
        let entity = input.entity;
        let motion = input.kind.copied().unwrap_or_default().mode;
        if input.parent.is_some() && motion.requires_root() {
            return Err(BodySyncError::Invalid(
                if motion == RigidBodyMode::Dynamic {
                    PhysicsError3d::ParentedDynamic
                } else {
                    PhysicsError3d::ParentedVelocityKinematic
                },
            ));
        }
        if input.dynamics.dominance_or_default() != 0 {
            return Err(BodySyncError::Invalid(PhysicsError3d::UnsupportedDominance));
        }
        let body_type = match motion {
            RigidBodyMode::Static => BodyType::Static,
            RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity => {
                BodyType::Kinematic
            }
            RigidBodyMode::Dynamic => BodyType::Dynamic,
        };
        if body_type == BodyType::Dynamic
            && input
                .collider
                .as_deref()
                .is_some_and(Collider3d::is_concave)
        {
            return Err(BodySyncError::Invalid(
                PhysicsError3d::ConcaveDynamicCollider,
            ));
        }
        if input.collider.is_some() && input.compound.is_some() {
            return Err(BodySyncError::Invalid(PhysicsError3d::ConflictingColliders));
        }
        let generated = input
            .mesh_collider
            .as_ref()
            .filter(|_| input.collider.is_none() && input.compound.is_none());
        if body_type == BodyType::Dynamic && generated.is_some() {
            return Err(BodySyncError::Invalid(PhysicsError3d::DynamicMeshCollider));
        }
        input.dynamics.validate()?;
        let mass = input.mass.copied();
        if let Some(mass) = mass {
            mass.validate()?;
        }
        let offset = to_bx_tf3(input.offset.copied().unwrap_or_default().0)?;
        let material = input.material.copied().unwrap_or_default();
        if !material.is_valid() {
            return Err(BodySyncError::Invalid(PhysicsError3d::InvalidMaterial));
        }
        if material.restitution > 1.0 {
            return Err(BodySyncError::Invalid(
                PhysicsError3d::UnsupportedRestitution,
            ));
        }
        let groups = input.groups.copied().unwrap_or_default();
        let prior = self.state.bodies.get(&entity);
        let local = PhysicsPose3d::from_transform(input.local);
        let edited = prior.is_some_and(|entry| {
            local != entry.pose.current && Some(local) != entry.pose.character_target
        });
        let mode = input.interpolation.copied().unwrap_or(default_mode);
        let velocity_driven = motion == RigidBodyMode::KinematicVelocity;
        let reposition = motion.should_reposition(edited, input.teleport, mode);

        let (pose_tf, parented_position) = match prior {
            Some(entry)
                if entry.motion == motion
                    && (motion == RigidBodyMode::Dynamic || velocity_driven)
                    && !reposition =>
            {
                let p = self
                    .storage
                    .world()
                    .body_transform(entry.body_id)
                    .unwrap_or(BodyPose3d::new(BxVec3::ZERO, BxQuat::IDENTITY));
                (Transform3 { p: p.p, q: p.q }, None)
            }
            _ => {
                let (authored_pose, position) = input.authored_pose(ancestors, visited)?;
                (to_bx_tf3(authored_pose)?, position)
            }
        };

        Ok(BodyTarget {
            motion,
            body_type,
            local,
            pose_tf,
            parented_position,
            edited,
            reposition,
            offset,
            material,
            groups,
            mass,
        })
    }

    fn plan_body_sync(
        &self,
        input: &BodyInputItem<'_, '_>,
        target: BodyTarget,
        step_dt: Option<f32>,
    ) -> Result<BodySyncPlan, BodySyncError> {
        let BodyTarget {
            motion,
            body_type,
            pose_tf,
            offset,
            material,
            groups,
            mass,
            ..
        } = target;
        let entity = input.entity;
        let prior = self.state.bodies.get(&entity);
        let prior_collider = prior.and_then(|e| e.collider.as_ref());
        let has_collider =
            input.collider.is_some() || input.compound.is_some() || input.mesh_collider.is_some();
        let replacement = self.collider_replacement(input, target, prior_collider)?;
        let base_offset = replacement
            .as_ref()
            .map(|r| r.base_offset)
            .or_else(|| prior_collider.map(|c| c.base_offset))
            .unwrap_or(Transform3::IDENTITY);
        let local_pose = compose_tf3(offset, base_offset);

        // Validate the proposed pose independently of whether the geometry changed.
        let validate = |shape: &Shape3d, local: Transform3| -> Result<(), PhysicsError3d> {
            validate_shape_3d_pose(shape, compose_tf3(pose_tf, local))
        };
        let dynamic = body_type == BodyType::Dynamic;
        let mut unit_mass = prior_collider.map_or(0., |c| c.unit_mass);
        let props = if let Some(ColliderReplacement3d { spec, parts, .. }) = &replacement {
            for (part, shape) in parts {
                validate(shape, compose_tf3(local_pose, *part))?;
            }
            Some(match spec {
                ColliderSpec::Primitive(_) => {
                    BaryxShape3d::shape_mass(&parts[0].1, compose_tf3(local_pose, parts[0].0))
                }
                ColliderSpec::Compound(c) => c
                    .inner
                    .baryx_compound(c.parts())?
                    .unit_mass_properties(local_pose),
            })
        } else if let Some(col) = prior_collider.filter(|_| has_collider) {
            let changed = col.offset != offset;
            let compound = match &col.spec {
                ColliderSpec::Compound(c) if changed => Some(c.inner.baryx_compound(c.parts())?),
                _ => None,
            };
            for (index, &id) in col.shapes.iter().enumerate() {
                let desc = self
                    .storage
                    .world()
                    .shape(id)
                    .ok_or(PhysicsError3d::InvalidCollider)?;
                let local = if changed {
                    compose_tf3(
                        local_pose,
                        compound.map_or(col.shape_local_offset, |c| c.parts[index].0),
                    )
                } else {
                    desc.local_transform
                };
                validate(&desc.shape, local)?;
            }
            if changed || col.mass != mass || prior.is_some_and(|e| e.motion != motion) {
                Some(match &col.spec {
                    ColliderSpec::Primitive(_) => {
                        let desc = self
                            .storage
                            .world()
                            .shape(*col.shapes.first().ok_or(PhysicsError3d::InvalidCollider)?)
                            .ok_or(PhysicsError3d::InvalidCollider)?;
                        BaryxShape3d::shape_mass(
                            &desc.shape,
                            compose_tf3(local_pose, col.shape_local_offset),
                        )
                    }
                    ColliderSpec::Compound(c) => c
                        .inner
                        .baryx_compound(c.parts())?
                        .unit_mass_properties(local_pose),
                })
            } else {
                None
            }
        } else {
            None
        };
        let precomputed_mass = if let Some(props) = props {
            unit_mass = props.0;
            Some(Self::compute_collider_mass_props(
                props, local_pose, mass, dynamic,
            )?)
        } else if has_collider {
            prior.map(|e| (e.cached_mass, e.cached_local_com, e.cached_local_inertia))
        } else {
            None
        };
        let (user_force, user_torque) = if dynamic {
            let com = precomputed_mass.map_or(Vec3::ZERO, |(_, com, _)| com);
            let world_com = from_bx_vec3(pose_tf.p + pose_tf.q.rotate(to_bx_vec3(com)));
            let has_mass = precomputed_mass.is_some_and(|(m, _, _)| m > 0.0);
            Self::validate_body_loads(input, world_com, has_mass)?
        } else {
            (Vec3::ZERO, Vec3::ZERO)
        };
        let order = EntityOrderKey::new(entity, input.identity);
        #[cfg(feature = "reelback")]
        let order = self.network.order(entity, order);
        let created = prior.is_none();
        let damping = input.dynamics.damping_or_default();
        let eff_dt = step_dt
            .filter(|&dt| dt > 0.0 && dt.is_finite())
            .or_else(|| {
                (self.state.last_step_dt > 0.0 && self.state.last_step_dt.is_finite())
                    .then_some(self.state.last_step_dt)
            });
        let substeps = self.storage.world().config().substeps.max(1);
        let eff_damping = if body_type == BodyType::Dynamic
            && let Some(dt) = eff_dt
        {
            (
                baryx_equivalent_damping(damping.linear, dt, substeps),
                baryx_equivalent_damping(damping.angular, dt, substeps),
            )
        } else {
            (damping.linear, damping.angular)
        };
        let shape_changed = replacement.is_some();
        let type_changed = !created && prior.is_some_and(|e| e.motion != motion);
        let old_sensor = prior_collider.map(|c| c.sensor);
        let remount = shape_changed || (!has_collider && prior_collider.is_some());
        let edit = remount
            || type_changed
            || prior_collider.is_some_and(|c| {
                c.groups != groups
                    || c.sensor != input.sensor
                    || c.material != material
                    || c.mass != mass
                    || c.offset != offset
            });
        #[cfg(feature = "reelback")]
        let networked = self.storage.host().is_some();
        #[cfg(feature = "reelback")]
        let user_data = if networked {
            self.network.require_key(entity)?.network_id.get()
        } else {
            entity.to_bits()
        };
        #[cfg(not(feature = "reelback"))]
        let user_data = entity.to_bits();
        Ok(BodySyncPlan {
            target,
            replacement,
            local_pose,
            unit_mass,
            precomputed_mass,
            order,
            created,
            type_changed,
            old_sensor,
            has_collider,
            remount,
            edit,
            eff_dt,
            eff_damping,
            user_data,
            user_force,
            user_torque,
        })
    }
    // Individual fields were checked by validate_body_input. The proposed COM is
    // needed to check sums and moment arms for overflow before entering edit_body.
    fn validate_body_loads(
        input: &BodyInputItem<'_, '_>,
        world_com: Vec3,
        has_mass: bool,
    ) -> Result<(Vec3, Vec3), BodySyncError> {
        let force = input.dynamics.force_or_default();
        let step_force = input.dynamics.step_force_or_default();
        let force_at_point = input.dynamics.force_at_point_or_default();
        let lever = force_at_point.point - world_com;
        let user_force = force.force + force_at_point.force;
        let user_torque = force.torque + lever.cross(force_at_point.force);
        if !(user_force + step_force.force).is_finite()
            || !(user_torque + step_force.torque).is_finite()
        {
            return Err(BodySyncError::Invalid(PhysicsError3d::InvalidForce));
        }
        if has_mass
            && let Some(imp) = input
                .dynamics
                .impulse_at_point_opt()
                .filter(|i| i.impulse != Vec3::ZERO)
            && !(imp.point - world_com).cross(imp.impulse).is_finite()
        {
            return Err(PhysicsError3d::InvalidImpulse.into());
        }
        Ok((user_force, user_torque))
    }

    fn commit_body_wrapper_state(
        &mut self,
        input: &BodyInputItem<'_, '_>,
        plan: &BodySyncPlan,
        staged: Option<BaryxBodyEntry>,
    ) -> Result<(), BodySyncError> {
        let entity = input.entity;
        let BodySyncPlan {
            created,
            remount,
            old_sensor,
            ..
        } = *plan;
        let groups = plan.target.groups;
        let velocity_driven = plan.target.motion == RigidBodyMode::KinematicVelocity;
        #[cfg(feature = "reelback")]
        if self.storage.host().is_some() && created {
            let id = staged
                .as_ref()
                .ok_or(PhysicsError3d::NetworkIdentity)?
                .body_id;
            let bind = self.network.require_key(entity).and_then(|key| {
                self.storage
                    .host_mut()?
                    .bind_existing_body(key, id)
                    .map_err(|_| PhysicsError3d::NetworkIdentity)
            });
            if let Err(error) = bind {
                self.storage
                    .world_mut()
                    .destroy_body(id)
                    .map_err(PhysicsError3d::NetworkNative)?;
                return Err(BodySyncError::RolledBack(error));
            }
        }
        // Publish contact transitions and handle changes only after the native commit.
        if !created && remount {
            self.scratch.contacts.retiring.insert(entity);
        } else if let Some(sensor) = old_sensor
            && (plan.type_changed || sensor != input.sensor)
        {
            self.scratch
                .contacts
                .old_motion
                .insert(entity, self.state.bodies[&entity].motion);
        }

        if plan.target.body_type == BodyType::Kinematic {
            self.state.kinematics.insert(entity);
        } else {
            self.state.kinematics.remove(&entity);
        }
        if velocity_driven {
            self.state.velocity_kinematics.insert(entity);
        } else {
            self.state.velocity_kinematics.remove(&entity);
        }
        let previous = staged.and_then(|body| self.state.bodies.insert(entity, body));
        if remount {
            self.state.index_compound(entity)?;
        }
        let body_id = self.state.bodies[&entity].body_id;
        if created {
            self.state.body_entities.insert(body_id, entity);
        }
        if remount {
            if let Some(old) = previous.and_then(|e| e.collider) {
                for shape in old.shapes {
                    self.state.shape_entities.remove(&shape);
                }
            }
            if let Some(col) = &self.state.bodies[&entity].collider {
                for shape in &col.shapes {
                    self.state.shape_entities.insert(*shape, entity);
                }
            }
        }
        let entry = self.state.bodies.get_mut(&entity).unwrap();
        if entry.collider.as_ref().is_some_and(|c| c.sensor) {
            self.state.sensor_entities.insert(entity);
        } else {
            self.state.sensor_entities.remove(&entity);
        }
        if entry.collider.is_some() && (groups.memberships.0 == 0 || groups.filters.0 == 0) {
            self.state.zero_mask_entities.insert(entity);
        } else {
            self.state.zero_mask_entities.remove(&entity);
        }
        Ok(())
    }

    fn sync_body_dynamics(
        &mut self,
        input: &BodyInputItem<'_, '_>,
        plan: &BodySyncPlan,
    ) -> ConsumedImpulses {
        let BodySyncPlan {
            created,
            type_changed,
            eff_dt,
            eff_damping,
            user_force,
            user_torque,
            ..
        } = *plan;
        let body_type = plan.target.body_type;
        let velocity_driven = plan.target.motion == RigidBodyMode::KinematicVelocity;
        let standalone = self.storage.standalone().is_some();
        let entry = self.state.bodies.get_mut(&input.entity).unwrap();
        let body_id = entry.body_id;
        let locks = input.dynamics.locked_axes_or_default();
        let damping = input.dynamics.damping_or_default();
        let gravity_scale = input.dynamics.gravity_scale_or_default();
        let sleeping = input.sleeping.copied();

        // Synchronize dynamics.
        if velocity_driven {
            entry.sleeping = sleeping;
            let velocity = input.dynamics.velocity_or_default();
            let current = self
                .storage
                .world()
                .body_velocity(body_id)
                .map(|(l, a)| Velocity3d {
                    linear: from_bx_vec3(l),
                    angular: from_bx_vec3(a),
                })
                .unwrap_or_default();
            if velocity != current {
                checked_native!(
                    self,
                    self.storage.world_mut().set_body_velocity(
                        body_id,
                        to_bx_vec3(velocity.linear),
                        to_bx_vec3(velocity.angular),
                    )
                );
            }
            return ConsumedImpulses::default();
        }
        if body_type != BodyType::Dynamic {
            entry.sleeping = sleeping;
            return ConsumedImpulses::default();
        }

        // Apply body properties (locks, effective damping, gravity scale) BEFORE any
        // `Sleeping3d { sleeping: true }` transition so property setters cannot re-wake
        // a body explicitly put to sleep on the same tick.
        if entry.locked_axes != locks {
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .set_body_locked_axes(body_id, to_bx_locked_axes(locks))
            );
            entry.locked_axes = locks;
        }
        if entry.damping != (damping.linear, damping.angular) || type_changed {
            entry.damping = (damping.linear, damping.angular);
            if entry.applied_damping != eff_damping {
                checked_native!(
                    self,
                    self.storage.world_mut().set_body_damping(
                        body_id,
                        eff_damping.0,
                        eff_damping.1
                    )
                );
                entry.applied_damping = eff_damping;
            }
            if standalone && let Some(dt) = eff_dt {
                entry.damping_dt = dt;
            }
            entry.vehicle_quiet_time = 0.0;
        }
        if entry.gravity_scale != gravity_scale {
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .set_body_gravity_scale(body_id, gravity_scale)
            );
            entry.gravity_scale = gravity_scale;
            entry.applied_gravity_scale = gravity_scale;
            entry.vehicle_quiet_time = 0.0;
        }

        // Synchronize sleeping state without needlessly calling `set_body_can_sleep` (which
        // wakes the connected island in baryx-3d even when the flag is unchanged).
        if sleeping.is_some() || entry.sleeping.is_some() {
            let desired = sleeping.unwrap_or_default();
            let prev_can_sleep = entry.sleeping.is_none_or(|s| s.can_sleep);
            if created || type_changed || prev_can_sleep != desired.can_sleep {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .set_body_can_sleep(body_id, desired.can_sleep)
                );
            }
            let request = sleeping
                .filter(|_| type_changed || sleeping != entry.sleeping)
                .map(|s| s.sleeping);
            if !desired.can_sleep || request == Some(false) {
                checked_native!(
                    self,
                    self.storage.world_mut().set_body_sleeping(body_id, false)
                );
                entry.vehicle_quiet_time = 0.0;
            } else if request == Some(true) {
                checked_native!(
                    self,
                    self.storage.world_mut().set_body_sleeping(body_id, true)
                );
                entry.vehicle_quiet_time = 0.0;
            }
        }
        entry.sleeping = sleeping;

        let last_vel = if type_changed {
            None
        } else {
            entry.last_velocity
        };
        let authored_vel = input
            .dynamics
            .velocity_opt()
            .filter(|v| Some(*v) != last_vel);
        let current_vel = self
            .storage
            .world()
            .body_velocity(body_id)
            .map(|(l, a)| Velocity3d {
                linear: from_bx_vec3(l),
                angular: from_bx_vec3(a),
            })
            .unwrap_or_default();
        let mut desired_vel = authored_vel.unwrap_or(current_vel);
        locks.constrain_velocity(&mut desired_vel);
        if desired_vel != current_vel {
            checked_native!(
                self,
                self.storage.world_mut().set_body_velocity(
                    body_id,
                    to_bx_vec3(desired_vel.linear),
                    to_bx_vec3(desired_vel.angular),
                )
            );
            entry.vehicle_quiet_time = 0.0;
        }

        let step_force = input.dynamics.step_force_or_default();
        entry.user_force = user_force;
        entry.user_torque = user_torque;
        entry.step_force = step_force;
        let step_force_consumed = step_force != StepForce3d::default();
        let impulse = input
            .dynamics
            .impulse_opt()
            .filter(|i| *i != ExternalImpulse3d::default());
        let impulse_at_point = input
            .dynamics
            .impulse_at_point_opt()
            .filter(|i| i.impulse != Vec3::ZERO);
        if entry.cached_mass <= 0.0 {
            return ConsumedImpulses {
                step_force: step_force_consumed,
                ..ConsumedImpulses::default()
            };
        }
        if let Some(imp) = impulse_at_point {
            checked_native!(
                self,
                self.storage.world_mut().apply_impulse_at_point(
                    body_id,
                    to_bx_vec3(imp.impulse),
                    to_bx_vec3(imp.point),
                )
            );
            entry.vehicle_quiet_time = 0.0;
        }
        if let Some(imp) = impulse {
            if imp.impulse != Vec3::ZERO {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_impulse(body_id, to_bx_vec3(imp.impulse))
                );
            }
            if imp.torque_impulse != Vec3::ZERO {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_angular_impulse(body_id, to_bx_vec3(imp.torque_impulse))
                );
            }
            entry.vehicle_quiet_time = 0.0;
        }
        ConsumedImpulses {
            center: impulse.is_some(),
            at_point: impulse_at_point.is_some(),
            step_force: step_force_consumed,
        }
    }
}

impl BaryxWorldState3d {
    pub(super) fn index_loads(&mut self, e: Entity) {
        if self.bodies.get(&e).is_some_and(|b| {
            b.motion == RigidBodyMode::Dynamic
                && (b.user_force != Vec3::ZERO || b.user_torque != Vec3::ZERO)
        }) {
            self.persistent_loads.insert(e);
        } else {
            self.persistent_loads.remove(&e);
        }
    }
    pub(super) fn index_compound(&mut self, e: Entity) -> Result<(), PhysicsError3d> {
        self.compound_bounds.remove(&e);
        if let Some(ColliderSpec::Compound(c)) = self
            .bodies
            .get(&e)
            .and_then(|b| b.collider.as_ref())
            .map(|c| &c.spec)
        {
            self.compound_bounds
                .insert(e, c.inner.baryx_compound(c.parts())?.bounds);
        }
        Ok(())
    }
}
