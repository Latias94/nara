use super::*;

#[derive(Clone, Copy)]
pub(super) struct BaryxMountedShape {
    pub(super) id: ShapeId,
    pub(super) part_index: usize,
    pub(super) zero_density: bool,
}

#[derive(Clone)]
pub(super) struct BaryxBodyCollider {
    pub(super) spec: ColliderSpec,
    // Compounds already cache their expanded parts.
    primitive: Option<Arc<BaryxShape2d>>,
    pub(super) unit_mass: f32,
    unit_com: Vec2,
    unit_inertia: f32,
    pub(super) shapes: Vec<BaryxMountedShape>,
    pub(super) sensor: bool,
    pub(super) groups: CollisionGroups2d,
    pub(super) material: PhysicsMaterial,
    pub(super) one_way: Option<OneWayCollider2d>,
    pub(super) mass: Option<MassProperties2d>,
}

#[derive(Clone)]
pub(super) struct BaryxBodyEntry {
    pub(super) body_id: BodyId,
    pub(super) motion: RigidBodyMode,
    pub(super) parked: bool,
    // Desired native position while the host keeps this body quarantined.
    #[cfg(feature = "reelback")]
    pub(super) deferred_position: Option<Vec2>,
    pub(super) sync_rolled_back: bool,
    pub(super) explicit_body: bool,
    pub(super) collider: Option<BaryxBodyCollider>,
    pub(super) pose: PreviousPhysicsPose2d,
    pub(super) accepted: Transform,
    pub(super) written: Option<TransformWrite>,
    pub(super) local_target: PhysicsPose2d,
    pub(super) world_target: PhysicsPose2d,
    pub(super) parent_axes: Option<Affine2>,
    pub(super) order: BodyOrder,
    pub(super) locked_axes: LockedAxes2d,
    pub(super) ccd: bool,
    pub(super) damping: (f32, f32),
    pub(super) active_damping: (f32, f32),
    pub(super) gravity_scale: f32,
    pub(super) active_gravity_scale: f32,
    pub(super) user_force: Vec2,
    pub(super) user_torque: f32,
    pub(super) last_velocity: Option<Velocity2d>,
    pub(super) cached_mass: f32,
    pub(super) cached_local_com: Vec2,
    pub(super) cached_inertia: f32,
    pub(super) mass_version: u64,
    pub(super) kinematic_vel: (Vec2, f32),
}

// Invalid ECS input retires the body. A rejected native edit preserves the committed body.
pub(super) enum BodySyncError {
    Invalid(PhysicsError2d),
    RolledBack(PhysicsError2d),
}

impl From<PhysicsError2d> for BodySyncError {
    fn from(error: PhysicsError2d) -> Self {
        Self::Invalid(error)
    }
}

fn edit_body<T>(
    world: &mut World2d,
    scratch: &mut baryx_2d::CoreCheckpoint2d,
    transactional: bool,
    edit: impl FnOnce(&mut World2d) -> Result<T, PhysicsError2d>,
) -> Result<T, BodySyncError> {
    if !transactional {
        return edit(world).map_err(BodySyncError::Invalid);
    }
    let mut reason = PhysicsError2d::InvalidCollider;
    world
        .try_core_transaction(scratch, |world| {
            edit(world).map_err(|err| {
                reason = err;
                baryx_2d::PhysicsError::InvalidHandle
            })
        })
        .map_err(|_| BodySyncError::RolledBack(reason))
}

mod native;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ColliderChange {
    Reuse,
    Remove,
    Mount,
}

struct NewColliderData2d {
    spec: ColliderSpec,
    primitive: Option<Arc<BaryxShape2d>>,
    parts: Vec<(Transform2, Shape2d)>,
    unit_mass: (f32, Vec2, f32),
}

#[derive(Clone, Copy)]
struct ValidatedBody<'a> {
    local: &'a Transform,
    motion: RigidBodyMode,
    body_type: BodyType,
    material: PhysicsMaterial,
    mass: Option<MassProperties2d>,
    one_way: Option<OneWayCollider2d>,
}

struct BodyTransitionPlan<'a> {
    body: ValidatedBody<'a>,
    edited: bool,
    resumed: bool,
    reposition: bool,
    parent_axes: Option<Affine2>,
    update_pose: bool,
    local_target: PhysicsPose2d,
    pose_tf: Transform2,
    order: BodyOrder,
    world_target: PhysicsPose2d,
    initial_pose: PhysicsPose2d,
    locks: LockedAxes2d,
    ccd: bool,
    created: bool,
    collider_change: ColliderChange,
    type_changed: bool,
    old_sensor: Option<bool>,
    transactional: bool,
    resolved_mass: Option<(f32, Vec2, f32, f32)>,
    new_collider_data: Option<NewColliderData2d>,
    loads: BodyLoads,
}

#[derive(Default)]
struct BodyLoads {
    force: Vec2,
    torque: f32,
    point_impulse_torque: f32,
}

struct NativeEdit {
    staged: Option<BaryxBodyEntry>,
    retired_one_way_platform: bool,
}

impl BaryxWorld2d {
    pub(super) fn synchronize_body(
        &mut self,
        input: BodyInputItem<'_, '_>,
        default_mode: PhysicsInterpolation,
    ) -> Result<crate::dynamics::ConsumedImpulses, BodySyncError> {
        let body = Self::validate_body_input(&input)?;
        let mut plan = self.plan_body_transition(&input, body, default_mode)?;
        let edit = self.apply_native_body_edit(&input, &mut plan)?;

        self.commit_body_wrapper_state(&input, &plan, edit);
        Ok(self.sync_body_dynamics(&input, &plan))
    }

    fn validate_body_input<'a>(
        input: &'a BodyInputItem<'_, '_>,
    ) -> Result<ValidatedBody<'a>, BodySyncError> {
        let local = input.local.ok_or(PhysicsError2d::MissingBodyTransform)?;
        let motion = input.kind.copied().unwrap_or_default().mode;
        if (motion.requires_root() || input.motor) && reserves_pose_3d(input.body_3d) {
            return Err(BodySyncError::Invalid(
                PhysicsError2d::ConflictingPoseWriters,
            ));
        }
        if !local.xy().is_finite() || !local.rotation.is_finite() {
            return Err(BodySyncError::Invalid(PhysicsError2d::InvalidPose));
        }
        if input.parented && motion.requires_root() {
            return Err(BodySyncError::Invalid(
                if motion == RigidBodyMode::Dynamic {
                    PhysicsError2d::ParentedDynamic
                } else {
                    PhysicsError2d::ParentedVelocityKinematic
                },
            ));
        }
        let body_type = match motion {
            RigidBodyMode::Static => BodyType::Static,
            RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity => {
                BodyType::Kinematic
            }
            RigidBodyMode::Dynamic => BodyType::Dynamic,
        };
        input.dynamics.validate()?;
        let dominance = input.dynamics.dominance_or_default().0;
        if dominance != 0 {
            return Err(BodySyncError::Invalid(
                PhysicsError2d::UnsupportedDominance(dominance),
            ));
        }
        let mass = input.mass.copied();
        if let Some(mass) = mass {
            mass.validate()?;
        }
        if body_type == BodyType::Dynamic
            && (input.collider.is_some_and(Collider2d::is_line)
                || input.compound.is_some_and(|spec| spec.massless))
        {
            return Err(BodySyncError::Invalid(
                PhysicsError2d::MasslessDynamicCollider,
            ));
        }
        let material = input.material.copied().unwrap_or_default();
        if !material.is_valid() {
            return Err(BodySyncError::Invalid(PhysicsError2d::InvalidMaterial));
        }
        if material.restitution > 1.0 {
            return Err(BodySyncError::Invalid(
                PhysicsError2d::UnsupportedRestitution,
            ));
        }
        let one_way = input.one_way.copied();
        if let Some(ow) = one_way {
            ow.surface()?;
        }
        if input.collider.is_some() && input.compound.is_some() {
            return Err(BodySyncError::Invalid(PhysicsError2d::ConflictingColliders));
        }
        Ok(ValidatedBody {
            local,
            motion,
            body_type,
            material,
            mass,
            one_way,
        })
    }
    // Resolve point loads against the proposed pose and mass. Finite operands may still overflow.
    fn validate_body_loads(
        &self,
        input: &BodyInputItem<'_, '_>,
        tf: Transform2,
        cached_local_com: Vec2,
        has_mass: bool,
    ) -> Result<BodyLoads, BodySyncError> {
        let ppm = self.state.pixels_per_meter;
        let inv_ppm = self.inv_ppm();
        let inv_ppm2 = inv_ppm * inv_ppm;
        let force = input.dynamics.force_or_default();
        let force_at_point = input.dynamics.force_at_point_or_default();
        let world_com =
            from_bx_vec2(tf.p) * ppm + from_bx_vec2(tf.q.rotate(to_bx_vec2(cached_local_com)));
        let total_force = force.force + force_at_point.force;
        let lever = force_at_point.point - world_com;
        let total_torque = force.torque + lever.perp_dot(force_at_point.force);

        if !(total_force * inv_ppm).is_finite() || !(total_torque * inv_ppm2).is_finite() {
            return Err(BodySyncError::Invalid(PhysicsError2d::InvalidForce));
        }
        let mut point_impulse_torque = 0.;
        if has_mass {
            if let Some(imp) = input
                .dynamics
                .impulse_at_point_opt()
                .filter(|p| p.impulse != Vec2::ZERO)
            {
                point_impulse_torque = (imp.point - world_com).perp_dot(imp.impulse);
                if !(point_impulse_torque * inv_ppm2).is_finite()
                    || !(imp.impulse * inv_ppm).is_finite()
                {
                    return Err(BodySyncError::Invalid(PhysicsError2d::InvalidImpulse));
                }
            }
            if let Some(imp) = input.dynamics.impulse_opt()
                && (!(imp.impulse * inv_ppm).is_finite()
                    || !(imp.torque_impulse * inv_ppm2).is_finite())
            {
                return Err(BodySyncError::Invalid(PhysicsError2d::InvalidImpulse));
            }
        }
        Ok(BodyLoads {
            force: total_force,
            torque: total_torque,
            point_impulse_torque,
        })
    }

    fn plan_body_transition<'a>(
        &self,
        input: &BodyInputItem<'_, '_>,
        body: ValidatedBody<'a>,
        default_mode: PhysicsInterpolation,
    ) -> Result<BodyTransitionPlan<'a>, BodySyncError> {
        let ValidatedBody {
            local,
            motion,
            body_type,
            material,
            mass,
            ..
        } = body;
        let entity = input.entity;
        let prior = self.state.bodies.get(&entity);
        let motor = prior
            .and_then(|entry| entry.pose.character_target.as_ref())
            .filter(|target| !input.teleport && same_planar_pose(local, &target.written));
        let edited_input = motor.map_or(local, |motor| &motor.before);
        let edited = prior.is_some_and(|entry| !same_planar_pose(edited_input, &entry.accepted));
        let mode = input.interpolation.copied().unwrap_or(default_mode);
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
        let prior_motion = prior.map(|e| e.motion);
        let update_pose = prior_motion != Some(motion)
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
        let (pose_tf, scene_pose_tf) = match prior {
            Some(entry) if !update_pose => {
                let world_tf = self
                    .storage
                    .world()
                    .body_transform(entry.body_id)
                    .unwrap_or(self.to_world_tf(local_target)?);
                let scene_tf = to_bx_tf2(self.from_world_tf(world_tf))?;
                (world_tf, scene_tf)
            }
            _ => {
                let pose = if let Some(axes) = parent_axes {
                    let angle = parented_collider_rotation_2d(axes, local.scale.truncate())
                        .ok_or(PhysicsError2d::InvalidPose)?;
                    PhysicsPose2d::new(axes.translation, angle)
                } else {
                    local_target
                };
                (self.to_world_tf(pose)?, to_bx_tf2(pose)?)
            }
        };

        let groups = input.groups.copied().unwrap_or_default();
        let locks = input.dynamics.locked_axes_or_default();
        let order = input.order_key();
        #[cfg(feature = "reelback")]
        let order = (self.network.order(entity, order.0), order.1);
        let world_target = self.from_world_tf(pose_tf);
        let initial_pose = if motion.requires_root() {
            world_target
        } else {
            local_target
        };

        let ccd = body_type == BodyType::Dynamic && input.ccd;
        let prior_collider = prior.and_then(|entry| entry.collider.as_ref());
        let new_collider_data = match (input.collider, input.compound) {
            (Some(spec), None) => {
                let cached = prior_collider
                    .filter(|col| matches!(&col.spec, ColliderSpec::Primitive(old) if old == spec))
                    .and_then(|col| col.primitive.as_ref());
                if let Some(shape) = cached {
                    if update_pose {
                        shape.validate_pose(scene_pose_tf)?;
                    }
                    None
                } else {
                    let shape = BaryxShape2d::from_collider(spec)?;
                    shape.validate_pose(scene_pose_tf)?;
                    Some(NewColliderData2d {
                        spec: ColliderSpec::Primitive(spec.clone()),
                        parts: shape
                            .parts
                            .iter()
                            .map(|part| (Transform2::default(), part.clone()))
                            .collect(),
                        unit_mass: shape.unit_mass_properties(),
                        primitive: Some(Arc::new(shape)),
                    })
                }
            }
            (None, Some(spec)) => {
                // Only dynamic bodies mount zero-density castable lines instead of native segments.
                let remount = prior_collider.zip(prior_motion).is_none_or(|(col, old)| {
                    !matches!(&col.spec, ColliderSpec::Compound(prev) if prev == spec)
                        || ((old == RigidBodyMode::Dynamic) != (motion == RigidBodyMode::Dynamic)
                            && col.shapes.iter().any(|part| part.zero_density))
                });
                if remount || update_pose {
                    let bx = spec.inner.baryx_compound(spec.parts())?;
                    bx.validate_pose(scene_pose_tf)?;
                    remount.then(|| NewColliderData2d {
                        spec: ColliderSpec::Compound(spec.clone()),
                        parts: bx.parts.clone(),
                        unit_mass: bx.unit_mass_properties(),
                        primitive: None,
                    })
                } else {
                    None
                }
            }
            _ => None,
        };

        // Pre-validate dynamic mass properties before mutating native state.
        let inv_ppm = 1.0 / self.state.pixels_per_meter;
        let created = prior.is_none();
        let has_collider = input.collider.is_some() || input.compound.is_some();
        let collider_change = if new_collider_data.is_some() {
            ColliderChange::Mount
        } else if !has_collider && prior_collider.is_some() {
            ColliderChange::Remove
        } else {
            ColliderChange::Reuse
        };

        let type_changed = prior.is_some_and(|e| e.motion != motion);
        let old_sensor = prior_collider.map(|c| c.sensor);
        let transactional = collider_change != ColliderChange::Reuse
            || prior.is_some_and(|entry| entry.locked_axes != locks || entry.ccd != ccd)
            || resumed
            || type_changed
            || prior_collider.is_some_and(|c| {
                c.groups != groups
                    || c.sensor != input.sensor
                    || c.material != material
                    || c.mass != mass
            });

        let unit = new_collider_data
            .as_ref()
            .map(|data| data.unit_mass)
            .or_else(|| {
                prior_collider
                    .filter(|_| has_collider)
                    .map(|c| (c.unit_mass, c.unit_com, c.unit_inertia))
            });
        let resolved_mass = unit
            .filter(|unit| body_type == BodyType::Dynamic && unit.0 > 0.)
            .map(|u| Self::resolve_dynamic_mass_2d(u, mass, inv_ppm))
            .transpose()?;
        let loads = if body_type == BodyType::Dynamic {
            self.validate_body_loads(
                input,
                pose_tf,
                resolved_mass.map_or(Vec2::ZERO, |m| m.1),
                resolved_mass.is_some(),
            )?
        } else {
            BodyLoads::default()
        };
        Ok(BodyTransitionPlan {
            body,
            new_collider_data,
            loads,
            edited,
            resumed,
            reposition,
            parent_axes,
            update_pose,
            local_target,
            pose_tf,
            order,
            world_target,
            initial_pose,
            locks,
            ccd,
            created,
            collider_change,
            type_changed,
            old_sensor,
            transactional,
            resolved_mass,
        })
    }

    fn commit_body_wrapper_state(
        &mut self,
        input: &BodyInputItem<'_, '_>,
        plan: &BodyTransitionPlan,
        edit: NativeEdit,
    ) {
        let entity = input.entity;
        let BodyTransitionPlan {
            collider_change,
            old_sensor,
            type_changed,
            created,
            ..
        } = *plan;
        let NativeEdit {
            staged,
            retired_one_way_platform,
        } = edit;
        // Publish contact transitions and handle changes only after the native commit.
        if collider_change != ColliderChange::Reuse && old_sensor.is_some() {
            self.scratch.contacts.retiring.insert(entity);
        } else if let Some(sensor) = old_sensor
            && (type_changed || sensor != input.sensor)
        {
            let old_motion = self.state.bodies[&entity].motion;
            let motion = plan.body.motion;
            self.close_contacts_matching(entity, |other, is_sensor| {
                let other_motion = other.motion;
                let new_sensor = input.sensor || other.collider.as_ref().is_some_and(|c| c.sensor);
                contacts::contact_source(old_motion, other_motion, is_sensor)
                    != contacts::contact_source(motion, other_motion, new_sensor)
            });
        }
        if collider_change == ColliderChange::Mount {
            for passages in self.state.one_way_passages.values_mut() {
                if let Some(p) = passages.get_mut(&entity) {
                    p.natural.clear();
                }
            }
        }
        let previous = staged.and_then(|body| self.state.bodies.insert(entity, body));
        let body_id = self.state.bodies[&entity].body_id;
        if created {
            self.state.body_entities.insert(body_id, entity);
        }
        if collider_change != ColliderChange::Reuse {
            if let Some(old) = previous.and_then(|e| e.collider) {
                for shape in old.shapes {
                    self.state.shape_entities.remove(&shape.id);
                }
            }
            if let Some(col) = &self.state.bodies[&entity].collider {
                for shape in &col.shapes {
                    self.state.shape_entities.insert(shape.id, entity);
                }
            }
        }
        self.state.index_body(entity);
        if retired_one_way_platform {
            self.retire_one_way_platform(entity);
        }
    }

    fn sync_body_dynamics(
        &mut self,
        input: &BodyInputItem<'_, '_>,
        plan: &BodyTransitionPlan,
    ) -> crate::dynamics::ConsumedImpulses {
        let entity = input.entity;
        let body_id = self.state.bodies[&entity].body_id;
        let ValidatedBody {
            motion, body_type, ..
        } = plan.body;
        let BodyTransitionPlan {
            created,
            type_changed,
            resumed,
            locks,
            ..
        } = *plan;

        let inv_ppm = self.inv_ppm();
        let damping = input.dynamics.damping_or_default();
        let gravity_scale = input.dynamics.gravity_scale_or_default();
        // Synchronize dynamics (velocities, damping, gravity scale, forces, impulses).
        let ppm = self.state.pixels_per_meter;
        let inv_ppm2 = inv_ppm * inv_ppm;
        if motion == RigidBodyMode::KinematicVelocity {
            let velocity = input.dynamics.velocity_or_default();
            checked_native!(
                self,
                self.storage.world_mut().set_body_velocity(
                    body_id,
                    to_bx_vec2(velocity.linear * inv_ppm),
                    velocity.angular,
                )
            );
            return crate::dynamics::ConsumedImpulses::default();
        }
        if body_type != BodyType::Dynamic {
            return crate::dynamics::ConsumedImpulses::default();
        }

        let current_vel = self
            .storage
            .world()
            .body_velocity(body_id)
            .map(|(l, a)| Velocity2d {
                linear: from_bx_vec2(l) * ppm,
                angular: a,
            })
            .unwrap_or_default();
        let last_vel = if created || type_changed || resumed {
            None
        } else {
            self.state.bodies[&entity].last_velocity
        };
        let authored_vel = input
            .dynamics
            .velocity_opt()
            .filter(|v| Some(*v) != last_vel);
        let mut desired_vel = authored_vel.unwrap_or(current_vel);
        locks.constrain_velocity(&mut desired_vel);
        if desired_vel != current_vel {
            checked_native!(
                self,
                self.storage.world_mut().set_body_velocity(
                    body_id,
                    to_bx_vec2(desired_vel.linear * inv_ppm),
                    desired_vel.angular,
                )
            );
        }
        {
            let entry = self.state.bodies.get_mut(&entity).unwrap();
            entry.damping = (damping.linear, damping.angular);
            entry.gravity_scale = gravity_scale;
        }

        let mut total_force = plan.loads.force;
        let mut total_torque = plan.loads.torque;
        if locks.lock_translation_x {
            total_force.x = 0.0;
        }
        if locks.lock_translation_y {
            total_force.y = 0.0;
        }
        if locks.lock_rotation {
            total_torque = 0.0;
        }
        {
            let entry = self.state.bodies.get_mut(&entity).unwrap();
            entry.user_force = total_force;
            entry.user_torque = total_torque;
        }

        let impulse = input
            .dynamics
            .impulse_opt()
            .filter(|i| *i != ExternalImpulse2d::default());
        let impulse_at_point = input
            .dynamics
            .impulse_at_point_opt()
            .filter(|i| i.impulse != Vec2::ZERO);
        if self.state.bodies[&entity].cached_mass <= 0.0 {
            return crate::dynamics::ConsumedImpulses::default();
        }

        // Compute torque from the full point impulse before projecting linear
        // motion. A translation lock does not constrain the angular response.
        for (mut lin, angular_imp) in [
            impulse_at_point.map(|i| (i.impulse, plan.loads.point_impulse_torque)),
            impulse.map(|i| (i.impulse, i.torque_impulse)),
        ]
        .into_iter()
        .flatten()
        {
            if locks.lock_translation_x {
                lin.x = 0.0;
            }
            if locks.lock_translation_y {
                lin.y = 0.0;
            }
            if lin != Vec2::ZERO {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_impulse(body_id, to_bx_vec2(lin * inv_ppm))
                );
            }
            if !locks.lock_rotation && angular_imp != 0.0 {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_angular_impulse(body_id, angular_imp * inv_ppm2)
                );
            }
        }
        crate::dynamics::ConsumedImpulses {
            center: impulse.is_some(),
            at_point: impulse_at_point.is_some(),
        }
    }

    fn resolve_dynamic_mass_2d(
        unit: (f32, Vec2, f32),
        mass: Option<MassProperties2d>,
        inv_ppm: f32,
    ) -> Result<(f32, Vec2, f32, f32), PhysicsError2d> {
        let (m, com, inertia) = match mass {
            Some(MassProperties2d {
                mass: ColliderMass2d::Mass(explicit_mass),
                center_of_mass,
            }) => {
                let scale = explicit_mass / unit.0;
                (
                    explicit_mass,
                    center_of_mass.unwrap_or(unit.1),
                    unit.2 * scale,
                )
            }
            Some(MassProperties2d {
                mass: ColliderMass2d::Density(density),
                center_of_mass,
            }) => (
                unit.0 * density,
                center_of_mass.unwrap_or(unit.1),
                unit.2 * density,
            ),
            None => (unit.0, unit.1, unit.2),
        };
        let world_inertia = inertia * inv_ppm * inv_ppm;
        if !positive_finite(m)
            || !com.is_finite()
            || !positive_finite(inertia)
            || !positive_finite(world_inertia)
            || !(1.0 / m).is_finite()
            || !(1.0 / world_inertia).is_finite()
        {
            return Err(PhysicsError2d::InvalidMassProperties);
        }
        Ok((m, com, inertia, world_inertia))
    }

    pub(super) fn park_body(&mut self, entity: Entity) {
        self.scratch.contacts.retiring.insert(entity);
        self.state.unindex_body(entity);
        self.state.one_way_passages.remove(&entity);
        self.state
            .solver_passages
            .retain(|&(owner, _)| owner != entity);
        self.retire_one_way_platform(entity);
        if let Some(entry) = self.state.bodies.get_mut(&entity) {
            entry.parked = true;
            entry.user_force = Vec2::ZERO;
            entry.user_torque = 0.0;
            entry.last_velocity = None;
            if entry.motion != RigidBodyMode::Static
                && self.storage.world().is_body_enabled(entry.body_id) == Some(true)
            {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .set_body_velocity(entry.body_id, BxVec2::ZERO, 0.0)
                );
            }
            // All dynamic bodies are created with Baryx's default sleep capability.
            if entry.motion == RigidBodyMode::Dynamic
                && self.storage.world().is_body_enabled(entry.body_id) == Some(true)
            {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .set_body_sleeping(entry.body_id, true)
                );
            }
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .set_body_enabled(entry.body_id, false)
            );
        }
    }

    pub(super) fn retire_body(&mut self, entity: Entity) {
        #[cfg(feature = "reelback")]
        if let Some(h) = self.storage.host() {
            let exit = reelback_core::CompletedTick(h.world().step_index());
            if let Err(e) = self.quarantine(entity, exit) {
                self.failure = Some(e);
            } else {
                self.network.ecs_parked.insert(entity);
            }
            return;
        }
        if let Some(entry) = self.state.bodies.get(&entity) {
            checked_native!(self, self.storage.world_mut().destroy_body(entry.body_id));
        }
        self.retire_body_metadata(entity);
    }

    pub(super) fn retire_body_metadata(&mut self, entity: Entity) -> Option<BaryxBodyEntry> {
        self.state
            .pending_pushes
            .retain(|p| p.target_entity != entity);
        self.state.moving_bodies.retain(|&e| e != entity);
        self.state.visual_bodies.retain(|&e| e != entity);
        self.scratch.contacts.retiring.insert(entity);
        self.state.unindex_body(entity);
        self.state.posture_residuals.remove(&entity);
        self.state.one_way_passages.remove(&entity);
        self.state
            .solver_passages
            .retain(|&(owner, _)| owner != entity);
        self.retire_one_way_platform(entity);
        let entry = self.state.bodies.remove(&entity)?;
        self.state.retired_order.insert(entity, entry.order);
        self.state.body_entities.remove(&entry.body_id);
        if let Some(col) = &entry.collider {
            for mounted in &col.shapes {
                self.state.shape_entities.remove(&mounted.id);
            }
        }
        Some(entry)
    }
}

impl BaryxWorldState2d {
    fn unindex_body(&mut self, entity: Entity) {
        self.compound_entities.remove(&entity);
        self.dynamic_bodies.remove(&entity);
        self.kinematic_bodies.remove(&entity);
        self.one_way_platforms.remove(&entity);
        self.sensor_bodies.remove(&entity);
        self.zero_mask_entities.remove(&entity);
    }

    pub(super) fn index_body(&mut self, entity: Entity) {
        self.unindex_body(entity);
        let Some(body) = self.bodies.get(&entity).filter(|body| !body.parked) else {
            return;
        };
        match body.motion {
            RigidBodyMode::Dynamic => {
                self.dynamic_bodies.insert(entity);
            }
            RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity => {
                self.kinematic_bodies.insert(entity);
            }
            RigidBodyMode::Static => {}
        }
        if let Some(collider) = &body.collider {
            if matches!(collider.spec, ColliderSpec::Compound(_)) {
                self.compound_entities.insert(entity);
            }
            if collider.sensor {
                self.sensor_bodies.insert(entity);
            }
            if collider.one_way.is_some() {
                self.one_way_platforms.insert(entity);
            }
            if is_zero_mask_groups(collider.groups) {
                self.zero_mask_entities.insert(entity);
            }
        }
    }

    #[cfg(feature = "reelback")]
    pub(super) fn rebuild_indices(&mut self) {
        self.compound_entities.clear();
        self.dynamic_bodies.clear();
        self.kinematic_bodies.clear();
        self.one_way_platforms.clear();
        self.sensor_bodies.clear();
        self.zero_mask_entities.clear();
        for entity in self.bodies.keys().copied().collect::<Vec<_>>() {
            self.index_body(entity);
        }
        self.rebuild_joint_index();
    }
}
