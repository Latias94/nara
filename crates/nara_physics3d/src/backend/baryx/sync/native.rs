use super::*;
impl BaryxWorld3d {
    pub(super) fn apply_native_body_edit(
        &mut self,
        input: &BodyInputItem<'_, '_>,
        plan: &mut BodySyncPlan,
    ) -> Result<Option<BaryxBodyEntry>, BodySyncError> {
        let BodySyncPlan {
            target,
            local_pose,
            unit_mass,
            precomputed_mass,
            order,
            created,
            type_changed,
            has_collider,
            edit,
            eff_dt,
            eff_damping,
            user_data,
            ..
        } = *plan;
        let BodyTarget {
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
        } = target;
        let replacement = plan.replacement.take();
        let shape_changed = replacement.is_some();
        let entity = input.entity;
        let velocity_driven = motion == RigidBodyMode::KinematicVelocity;
        #[cfg(feature = "reelback")]
        let networked = self.storage.host().is_some();
        let standalone = self.storage.standalone().is_some();
        let locks = input.dynamics.locked_axes_or_default();
        let damping = input.dynamics.damping_or_default();
        let gravity_scale = input.dynamics.gravity_scale_or_default();
        let ccd_enabled = body_type == BodyType::Dynamic && input.ccd;
        let prior = self.state.bodies.get_mut(&entity);
        edit_body(
            self.storage.world_mut(),
            &mut self.edit_scratch,
            edit,
            |world| {
                let mut staged = if created {
                    let mut desc = BodyDesc3d::default();
                    desc.body_type = body_type;
                    desc.position = pose_tf.p;
                    desc.rotation = pose_tf.q;
                    desc.locked_axes = to_bx_locked_axes(locks);
                    desc.linear_damping = eff_damping.0;
                    desc.angular_damping = eff_damping.1;
                    desc.gravity_scale = gravity_scale;
                    desc.is_bullet = ccd_enabled;
                    desc.user_data = user_data;
                    if velocity_driven {
                        let vel = input.dynamics.velocity_or_default();
                        desc.linear_velocity = to_bx_vec3(vel.linear);
                        desc.angular_velocity = to_bx_vec3(vel.angular);
                    }
                    let body_id = world.create_body(desc).map_err(|_e| {
                        #[cfg(feature = "reelback")]
                        if networked {
                            return PhysicsError3d::NetworkNative(_e);
                        }
                        PhysicsError3d::InvalidPose
                    })?;
                    Some(BaryxBodyEntry {
                        body_id,
                        motion,
                        collider: None,
                        pose: PreviousPhysicsPose3d::new(local),
                        order,
                        parented_position,
                        transform_written: None,
                        velocity_written: None,
                        sleeping_written: None,
                        last_velocity: None,
                        sleeping: None,
                        was_awake: body_type == BodyType::Dynamic,
                        locked_axes: locks,
                        ccd: ccd_enabled,
                        damping: (damping.linear, damping.angular),
                        damping_dt: if standalone && body_type == BodyType::Dynamic {
                            eff_dt.unwrap_or(0.0)
                        } else {
                            0.0
                        },
                        applied_damping: eff_damping,
                        gravity_scale,
                        applied_gravity_scale: gravity_scale,
                        user_force: Vec3::ZERO,
                        user_torque: Vec3::ZERO,
                        step_force: StepForce3d::default(),
                        cached_mass: 0.0,
                        cached_local_com: Vec3::ZERO,
                        cached_local_inertia: SymMat3::default(),
                        mass_version: 0,
                        pending_kinematic_target: None,
                        kinematic_vel: (Vec3::ZERO, Vec3::ZERO),
                        vehicle_quiet_time: 0.0,
                    })
                } else if edit {
                    prior.as_deref().cloned()
                } else {
                    None
                };
                // Pose-only synchronization needs neither a checkpoint nor a collider clone.
                let entry = staged.as_mut().or(prior).expect("new or existing body");
                let body_id = entry.body_id;
                // If switching body type AND replacing/removing shapes (e.g. Static TriMesh -> Dynamic
                // Sphere), detach incompatible old shapes FIRST, then migrate native body type, and
                // only commit wrapper `motion` after native migration succeeds.
                if type_changed {
                    // Baryx only accepts bullet edits on a dynamic body. Remove
                    // the swept proxy before migrating away from that body type.
                    if entry.ccd && !ccd_enabled {
                        world
                            .set_body_bullet(body_id, false)
                            .map_err(|_| PhysicsError3d::InvalidPose)?;
                        entry.ccd = false;
                    }
                    if (replacement.is_some() || !has_collider)
                        && let Some(old) = entry.collider.take()
                    {
                        for sid in old.shapes {
                            world
                                .detach_shape(sid)
                                .map_err(|_| PhysicsError3d::InvalidCollider)?;
                        }
                    }
                    world
                        .set_body_type(body_id, body_type)
                        .map_err(|_| PhysicsError3d::InvalidCollider)?;
                }

                entry.order = order;
                entry.parented_position = parented_position;
                entry.motion = motion;
                entry.pose.snap |= edited || type_changed || input.teleport;
                entry.pose.character_target = None;
                if !created {
                    if type_changed {
                        entry.kinematic_vel = (Vec3::ZERO, Vec3::ZERO);
                        entry.vehicle_quiet_time = 0.0;
                        entry.was_awake = body_type == BodyType::Dynamic;
                        if body_type != BodyType::Dynamic {
                            entry.damping_dt = 0.0;
                            entry.damping = (damping.linear, damping.angular);
                            entry.applied_damping = (damping.linear, damping.angular);
                            entry.gravity_scale = gravity_scale;
                            entry.applied_gravity_scale = gravity_scale;
                            entry.locked_axes = locks;
                            entry.user_force = Vec3::ZERO;
                            entry.user_torque = Vec3::ZERO;
                            entry.step_force = StepForce3d::default();
                            entry.last_velocity = None;
                            if motion == RigidBodyMode::Static {
                                entry.pose = PreviousPhysicsPose3d::new(local);
                            }
                        }
                    }
                    if type_changed || reposition {
                        world
                            .set_body_transform(body_id, pose_tf.p, pose_tf.q)
                            .map_err(|_| PhysicsError3d::InvalidPose)?;
                        entry.pending_kinematic_target = None;
                        entry.kinematic_vel = (Vec3::ZERO, Vec3::ZERO);
                        entry.vehicle_quiet_time = 0.0;
                    } else if motion == RigidBodyMode::KinematicPosition {
                        world
                            .set_kinematic_target(body_id, pose_tf.p, pose_tf.q)
                            .map_err(|_| PhysicsError3d::InvalidPose)?;
                        entry.pending_kinematic_target = Some(from_bx_tf3(pose_tf));
                    } else if motion == RigidBodyMode::Static {
                        let current = world.body_transform(body_id);
                        let target = BodyPose3d::new(pose_tf.p, pose_tf.q);
                        if current != Some(target) {
                            world
                                .set_body_transform(body_id, pose_tf.p, pose_tf.q)
                                .map_err(|_| PhysicsError3d::InvalidPose)?;
                        }
                    }
                    if entry.ccd != ccd_enabled {
                        world
                            .set_body_bullet(body_id, ccd_enabled)
                            .map_err(|_| PhysicsError3d::InvalidPose)?;
                        entry.ccd = ccd_enabled;
                    }
                }

                let mut mass_changed = created || type_changed || shape_changed;
                let density_for_shape = match mass {
                    Some(MassProperties3d {
                        mass: ColliderMass3d::Density(d),
                        ..
                    }) => d,
                    _ => 1.0,
                };

                if let Some(ColliderReplacement3d {
                    spec,
                    parts,
                    base_offset: new_base_offset,
                    mesh_residual,
                    mesh_source,
                }) = replacement
                {
                    if let Some(old) = entry.collider.take() {
                        for sid in old.shapes {
                            world
                                .detach_shape(sid)
                                .map_err(|_| PhysicsError3d::InvalidCollider)?;
                        }
                    }
                    // Stage all mounted ShapeIds locally and roll back on partial failure so zero
                    // ShapeIds leak into `self.state.shape_entities`.
                    let mut staged = Vec::with_capacity(parts.len());
                    let shape_local_offset = parts[0].0;
                    for (part_tf, sh) in parts {
                        let mut desc = ShapeDesc3d::new(sh);
                        desc.local_transform = compose_tf3(local_pose, part_tf);
                        desc.density = density_for_shape;
                        desc.friction = material.friction;
                        desc.restitution = material.restitution;
                        desc.filter = to_bx_filter(groups);
                        desc.is_sensor = input.sensor;
                        desc.enable_hit_events = true;
                        desc.user_data = user_data;
                        #[cfg(test)]
                        if self.fail_attach_at == Some(staged.len() + 1) {
                            return Err(PhysicsError3d::InvalidCollider);
                        }
                        let id = world
                            .attach_shape(body_id, desc)
                            .map_err(|_| PhysicsError3d::InvalidCollider)?;
                        staged.push(id);
                    }
                    entry.collider = Some(BaryxBodyCollider {
                        unit_mass,
                        shape_local_offset,
                        spec,
                        shapes: staged,
                        sensor: input.sensor,
                        groups,
                        material,
                        mesh_residual,
                        mesh_source,
                        base_offset: new_base_offset,
                        offset,
                        mass: None,
                    });
                } else if !has_collider {
                    if let Some(old) = entry.collider.take() {
                        for sid in old.shapes {
                            world
                                .detach_shape(sid)
                                .map_err(|_| PhysicsError3d::InvalidCollider)?;
                        }
                        entry.cached_mass = 0.0;
                        entry.cached_local_com = Vec3::ZERO;
                        entry.cached_local_inertia = SymMat3::default();
                        entry.mass_version = entry.mass_version.wrapping_add(1);
                        mass_changed = true;
                    }
                } else if let Some(col) = &mut entry.collider {
                    if col.sensor != input.sensor {
                        for &sid in &col.shapes {
                            world
                                .set_shape_sensor(sid, input.sensor)
                                .map_err(|_| PhysicsError3d::InvalidCollider)?;
                        }
                        col.sensor = input.sensor;
                        mass_changed = true;
                    }
                    if col.groups != groups {
                        let f = to_bx_filter(groups);
                        for &sid in &col.shapes {
                            world
                                .set_shape_filter(sid, f)
                                .map_err(|_| PhysicsError3d::InvalidCollider)?;
                        }
                        col.groups = groups;
                        // `set_shape_filter` calls `clear_mass_override` in baryx-3d, so re-apply
                        // custom mass/COM/inertia overrides below.
                        mass_changed = true;
                    }
                    if col.material != material {
                        for &sid in &col.shapes {
                            world
                                .set_shape_material(
                                    sid,
                                    material.friction,
                                    material.restitution,
                                    0.0,
                                )
                                .map_err(|_| PhysicsError3d::InvalidMaterial)?;
                        }
                        col.material = material;
                    }
                    if col.offset != offset {
                        let new_local = compose_tf3(offset, col.base_offset);
                        match &col.spec {
                            ColliderSpec::Primitive(_) => {
                                let combined = compose_tf3(new_local, col.shape_local_offset);
                                for &sid in &col.shapes {
                                    world
                                        .set_shape_local_transform(sid, combined)
                                        .map_err(|_| PhysicsError3d::InvalidCollider)?;
                                }
                            }
                            ColliderSpec::Compound(c) => {
                                let bx = c.inner.baryx_compound(c.parts())?;
                                for (&sid, (part_tf, _)) in col.shapes.iter().zip(&bx.parts) {
                                    world
                                        .set_shape_local_transform(
                                            sid,
                                            compose_tf3(new_local, *part_tf),
                                        )
                                        .map_err(|_| PhysicsError3d::InvalidCollider)?;
                                }
                            }
                        }
                        col.offset = offset;
                        mass_changed = true;
                    }
                    mass_changed |= col.mass != mass;
                }

                if mass_changed {
                    if body_type == BodyType::Dynamic {
                        if let Some((m, com, inertia)) = precomputed_mass
                            && let Some(col) = &mut entry.collider
                        {
                            world
                                .set_body_mass_properties(body_id, m, to_bx_vec3(com), inertia)
                                .map_err(|_| PhysicsError3d::InvalidMassProperties)?;
                            entry.cached_mass = m;
                            entry.cached_local_com = com;
                            entry.cached_local_inertia = inertia;
                            entry.mass_version = entry.mass_version.wrapping_add(1);
                            col.mass = mass;
                        } else {
                            entry.cached_mass = 0.0;
                            entry.cached_local_com = Vec3::ZERO;
                            entry.cached_local_inertia = SymMat3::default();
                            entry.mass_version = entry.mass_version.wrapping_add(1);
                        }
                    } else {
                        let local_com = precomputed_mass.map_or(Vec3::ZERO, |(_, com, _)| com);
                        entry.cached_mass = 0.0;
                        entry.cached_local_com = local_com;
                        entry.cached_local_inertia = SymMat3::default();
                        if type_changed {
                            entry.mass_version = entry.mass_version.wrapping_add(1);
                        }
                        if let Some(col) = &mut entry.collider {
                            col.mass = mass;
                        }
                    }
                }

                Ok(staged)
            },
        )
    }
}
