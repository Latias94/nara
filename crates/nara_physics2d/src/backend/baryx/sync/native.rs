use super::*;

// Locks constrain dynamics only. A kinematic target remains an authored motion.
fn native_locks(motion: RigidBodyMode, locks: LockedAxes2d) -> baryx_2d::LockedAxes2d {
    use baryx_2d::LockedAxes2d as Axes;
    let mut axes = Axes::NONE;
    if motion == RigidBodyMode::Dynamic {
        if locks.lock_translation_x {
            axes |= Axes::LOCK_LIN_X;
        }
        if locks.lock_translation_y {
            axes |= Axes::LOCK_LIN_Y;
        }
        if locks.lock_rotation {
            axes |= Axes::LOCK_ROT;
        }
    }
    axes
}

impl BaryxWorld2d {
    pub(super) fn apply_native_body_edit(
        &mut self,
        input: &BodyInputItem<'_, '_>,
        plan: &mut BodyTransitionPlan,
    ) -> Result<NativeEdit, BodySyncError> {
        let entity = input.entity;
        let ValidatedBody {
            local,
            motion,
            body_type,
            material,
            mass,
            one_way,
        } = plan.body;
        let BodyTransitionPlan {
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
            transactional,
            resolved_mass,
            ..
        } = *plan;
        let new_collider_data = plan.new_collider_data.take();
        let inv_ppm = self.inv_ppm();
        let groups = input.groups.copied().unwrap_or_default();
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
        let prior = self.state.bodies.get_mut(&entity);
        let (staged, retired_one_way_platform) = edit_body(
            self.storage.world_mut(),
            &mut self.edit_scratch,
            transactional,
            |world| {
                let mut staged = if created {
                    Some(Self::create_native_body(
                        world,
                        input,
                        plan,
                        user_data,
                        inv_ppm,
                        #[cfg(feature = "reelback")]
                        networked,
                    )?)
                } else if transactional {
                    prior.as_deref().cloned()
                } else {
                    None
                };
                // Pose-only synchronization needs neither a checkpoint nor a collider clone.
                let entry = staged.as_mut().or(prior).expect("new or existing body");
                let old_mass = (
                    entry.cached_mass,
                    entry.cached_local_com,
                    entry.cached_inertia,
                );
                let body_id = entry.body_id;
                let removing_collider = collider_change == ColliderChange::Remove;
                let retired_one_way_platform =
                    entry.collider.as_ref().is_some_and(|c| c.one_way.is_some())
                        && (removing_collider || one_way.is_none());
                // Detach exactly once, before the native mode check can reject a
                // segment that is about to be replaced by its dynamic equivalent.
                if collider_change != ColliderChange::Reuse
                    && let Some(old) = entry.collider.take()
                {
                    Self::detach_body_shapes(world, &old.shapes)?;
                }

                if !created {
                    // Only dynamic bodies accept bullet edits. Clear before leaving dynamic mode.
                    if entry.ccd && !ccd {
                        world
                            .set_body_bullet(body_id, false)
                            .map_err(|_| PhysicsError2d::InvalidPose)?;
                    }
                    if type_changed {
                        world
                            .set_body_type(body_id, body_type)
                            .map_err(|_| PhysicsError2d::InvalidCollider)?;
                    }
                    if !entry.ccd && ccd {
                        world
                            .set_body_bullet(body_id, true)
                            .map_err(|_| PhysicsError2d::InvalidPose)?;
                    }
                    entry.ccd = ccd;
                    // Changing locks cancels a pending kinematic target, so do it first.
                    let axes = native_locks(motion, locks);
                    if native_locks(entry.motion, entry.locked_axes) != axes {
                        world
                            .set_body_locked_axes(body_id, axes)
                            .map_err(|_| PhysicsError2d::InvalidPose)?;
                    }
                    if type_changed || reposition {
                        world
                            .set_body_transform(body_id, pose_tf)
                            .map_err(|_| PhysicsError2d::InvalidPose)?;
                    } else if motion == RigidBodyMode::KinematicPosition {
                        if let Some(base) = plan.posture_tf {
                            world
                                .set_body_transform(body_id, base)
                                .map_err(|_| PhysicsError2d::InvalidPose)?;
                        }
                        world
                            .set_kinematic_target(body_id, pose_tf.p, pose_tf.q)
                            .map_err(|_| PhysicsError2d::InvalidPose)?;
                    } else if motion == RigidBodyMode::Static
                        && world.body_transform(body_id) != Some(pose_tf)
                    {
                        world
                            .set_body_transform(body_id, pose_tf)
                            .map_err(|_| PhysicsError2d::InvalidPose)?;
                    }
                }

                {
                    entry.order = order;
                    entry.explicit_body = input.kind.is_some();
                    entry.motion = motion;
                    entry.locked_axes = locks;

                    if resumed {
                        entry.parked = false;
                        entry.pose = PreviousPhysicsPose2d::new(initial_pose);
                        world
                            .set_body_enabled(body_id, true)
                            .map_err(|_| PhysicsError2d::InvalidPose)?;
                        if motion == RigidBodyMode::Dynamic {
                            world
                                .wake_body(body_id)
                                .map_err(|_| PhysicsError2d::InvalidPose)?;
                        }
                    }
                    if update_pose || !edited {
                        entry.accepted = *local;
                    }
                    if update_pose {
                        entry.local_target = local_target;
                        entry.world_target = world_target;
                    }
                    entry.parent_axes = parent_axes;
                    if type_changed && motion == RigidBodyMode::Static {
                        entry.pose.tick = self.state.committed_tick;
                    }
                    entry.pose.snap |=
                        reposition || type_changed || (edited && !motion.requires_root());
                    entry.pose.character_target = None;
                }

                // Synchronize shapes.
                let density_for_shape = match mass {
                    Some(MassProperties2d {
                        mass: ColliderMass2d::Density(d),
                        ..
                    }) => d,
                    _ => 1.0,
                };

                let mass_changed = resumed
                    || created
                    || type_changed
                    || collider_change != ColliderChange::Reuse
                    || entry
                        .collider
                        .as_ref()
                        .is_some_and(|c| c.mass != mass || c.sensor != input.sensor);

                if let Some(NewColliderData2d {
                    spec,
                    primitive,
                    parts,
                    unit_mass,
                }) = new_collider_data
                {
                    let staged = Self::mount_collider(
                        world,
                        body_id,
                        parts,
                        MountSettings {
                            body_type,
                            ppm: self.state.pixels_per_meter,
                            density_for_shape,
                            groups,
                            sensor: input.sensor,
                            material,
                            user_data,
                            #[cfg(test)]
                            fail_attach_at: self.fail_attach_at,
                        },
                    )?;
                    entry.cached_mass = unit_mass.0 * density_for_shape;
                    entry.cached_local_com = unit_mass.1;
                    entry.cached_inertia = unit_mass.2 * density_for_shape;
                    entry.collider = Some(BaryxBodyCollider {
                        unit_mass: unit_mass.0,
                        unit_com: unit_mass.1,
                        unit_inertia: unit_mass.2,
                        spec,
                        primitive,
                        shapes: staged,
                        sensor: input.sensor,
                        groups,
                        material,
                        one_way,
                        mass,
                    });
                } else if removing_collider {
                    entry.cached_mass = 0.0;
                    entry.cached_local_com = Vec2::ZERO;
                    entry.cached_inertia = 0.0;
                } else if let Some(col) = entry.collider.as_mut() {
                    if col.sensor != input.sensor {
                        for mounted in &col.shapes {
                            world
                                .set_shape_sensor(mounted.id, input.sensor)
                                .map_err(|_| PhysicsError2d::InvalidCollider)?;
                        }
                    }
                    if col.groups != groups {
                        for mounted in &col.shapes {
                            world
                                .set_shape_filter(mounted.id, to_bx_filter(groups))
                                .map_err(|_| PhysicsError2d::InvalidCollider)?;
                        }
                    }
                    if col.material != material {
                        for mounted in &col.shapes {
                            world
                                .set_shape_material(
                                    mounted.id,
                                    material.friction,
                                    material.restitution,
                                    0.0,
                                )
                                .map_err(|_| PhysicsError2d::InvalidMaterial)?;
                        }
                    }

                    col.sensor = input.sensor;
                    col.groups = groups;
                    col.material = material;
                    col.one_way = one_way;
                    col.mass = mass;
                }
                // Apply custom mass properties for dynamic bodies.
                if mass_changed && let Some((m, com, inertia, world_inertia)) = resolved_mass {
                    world
                        .set_body_mass_properties(
                            body_id,
                            m,
                            to_bx_vec2(com * inv_ppm),
                            world_inertia,
                        )
                        .map_err(|_| PhysicsError2d::InvalidMassProperties)?;

                    entry.cached_mass = m;
                    entry.cached_local_com = com;
                    entry.cached_inertia = inertia;
                }

                // Count the committed change once, including zero-mass shape removal.
                if removing_collider
                    || type_changed
                    || old_mass
                        != (
                            entry.cached_mass,
                            entry.cached_local_com,
                            entry.cached_inertia,
                        )
                {
                    entry.mass_version = entry.mass_version.wrapping_add(1);
                }
                Ok((staged, retired_one_way_platform))
            },
        )?;
        #[cfg(feature = "reelback")]
        if networked && created {
            let id = staged
                .as_ref()
                .ok_or(PhysicsError2d::NetworkIdentity)?
                .body_id;
            let key = self.network.require_key(entity)?;
            if self
                .storage
                .host_mut()?
                .bind_existing_body(key, id)
                .is_err()
            {
                let _ = self.storage.world_mut().destroy_body(id);
                return Err(BodySyncError::RolledBack(PhysicsError2d::NetworkIdentity));
            }
        }
        Ok(NativeEdit {
            staged,
            retired_one_way_platform,
        })
    }

    fn create_native_body(
        world: &mut World2d,
        input: &BodyInputItem<'_, '_>,
        plan: &BodyTransitionPlan,
        user_data: u64,
        inv_ppm: f32,
        #[cfg(feature = "reelback")] networked: bool,
    ) -> Result<BaryxBodyEntry, PhysicsError2d> {
        let BodyTransitionPlan {
            locks,
            ccd,
            pose_tf,
            initial_pose,
            local_target,
            world_target,
            parent_axes,
            order,
            ..
        } = *plan;
        let ValidatedBody {
            local,
            body_type,
            motion,
            ..
        } = plan.body;

        let damping = input.dynamics.damping_or_default();
        let gravity_scale = input.dynamics.gravity_scale_or_default();
        let init_active_damp = (damping.linear, damping.angular);
        let mut desc = BodyDesc2d {
            body_type,
            position: pose_tf.p,
            rotation: pose_tf.q,
            linear_damping: init_active_damp.0,
            angular_damping: init_active_damp.1,
            gravity_scale,
            locked_axes: native_locks(motion, locks),
            is_bullet: ccd,
            user_data,
            ..BodyDesc2d::default()
        };
        if motion == RigidBodyMode::KinematicVelocity {
            let vel = input.dynamics.velocity_or_default();
            desc.linear_velocity = to_bx_vec2(vel.linear * inv_ppm);
            desc.angular_velocity = vel.angular;
        }
        let body_id = world.create_body(desc).map_err(|_e| {
            #[cfg(feature = "reelback")]
            if networked {
                return PhysicsError2d::NetworkNative(_e);
            }
            PhysicsError2d::InvalidPose
        })?;

        Ok(BaryxBodyEntry {
            body_id,
            motion,
            parked: false,
            #[cfg(feature = "reelback")]
            deferred_position: None,
            sync_rolled_back: false,
            explicit_body: input.kind.is_some(),
            collider: None,
            pose: PreviousPhysicsPose2d::new(initial_pose),
            accepted: *local,
            written: None,
            local_target,
            world_target,
            parent_axes,
            order,
            locked_axes: locks,
            ccd,
            damping: (damping.linear, damping.angular),
            damping_dt: 0.0,
            active_damping: init_active_damp,
            gravity_scale,
            active_gravity_scale: gravity_scale,
            user_force: Vec2::ZERO,
            user_torque: 0.0,
            last_velocity: None,
            cached_mass: 0.0,
            cached_local_com: Vec2::ZERO,
            cached_inertia: 0.0,
            mass_version: 0,
            kinematic_vel: (Vec2::ZERO, 0.),
        })
    }

    fn mount_collider(
        world: &mut World2d,
        body_id: BodyId,
        parts: Vec<(Transform2, Shape2d)>,
        settings: MountSettings,
    ) -> Result<Vec<BaryxMountedShape>, PhysicsError2d> {
        let MountSettings {
            body_type,
            ppm,
            density_for_shape,
            material,
            groups,
            sensor,
            user_data,
            #[cfg(test)]
            fail_attach_at,
        } = settings;
        let inv_ppm = ppm.recip();
        // Attach mass-bearing shapes BEFORE zero-density line shapes on dynamic bodies so
        // Baryx never sees a transiently massless dynamic compound. Stage mounted handles
        // locally and publish to `shape_entities` only after every part succeeds.
        let mut indexed_parts: Vec<(usize, Transform2, Shape2d, bool)> = parts
            .into_iter()
            .enumerate()
            .map(|(part_index, (local_tf, shape))| {
                let is_line = matches!(shape, Shape2d::Segment(_) | Shape2d::ChainSegment(_));
                (part_index, local_tf, shape, is_line)
            })
            .collect();
        if body_type == BodyType::Dynamic {
            indexed_parts.sort_unstable_by_key(|&(part, _, _, is_line)| (is_line, part));
        }
        let mut staged: Vec<BaryxMountedShape> = Vec::with_capacity(indexed_parts.len());
        for (part_index, local_tf, shape, is_line) in indexed_parts {
            let scaled_shape = scale_shape_2d(&shape, inv_ppm);
            let attach_shape = if is_line && body_type == BodyType::Dynamic {
                castable_shape_2d(&scaled_shape).0
            } else {
                scaled_shape
            };
            let mut desc = ShapeDesc2d::new(attach_shape);
            desc.local_transform = Transform2 {
                p: local_tf.p * inv_ppm,
                q: local_tf.q,
            };
            desc.density = if is_line {
                0.0
            } else {
                density_for_shape * ppm * ppm
            };
            desc.friction = material.friction;
            desc.restitution = material.restitution;
            desc.filter = to_bx_filter(groups);
            desc.is_sensor = sensor;
            desc.enable_hit_events = true;
            desc.user_data = user_data;
            #[cfg(test)]
            if fail_attach_at == Some(staged.len() + 1) {
                return Err(PhysicsError2d::InvalidCollider);
            }
            let id = world
                .attach_shape(body_id, desc)
                .map_err(|_| PhysicsError2d::InvalidCollider)?;
            staged.push(BaryxMountedShape {
                id,
                part_index,
                zero_density: is_line,
            });
        }
        Ok(staged)
    }

    fn detach_body_shapes(
        world: &mut World2d,
        shapes: &[BaryxMountedShape],
    ) -> Result<(), PhysicsError2d> {
        // Detach zero-density line shapes first so dynamic bodies never transiently drop to zero mass.
        for mounted in shapes.iter().filter(|m| m.zero_density) {
            world
                .detach_shape(mounted.id)
                .map_err(|_| PhysicsError2d::InvalidCollider)?;
        }
        for mounted in shapes.iter().filter(|m| !m.zero_density) {
            world
                .detach_shape(mounted.id)
                .map_err(|_| PhysicsError2d::InvalidCollider)?;
        }
        Ok(())
    }
}

struct MountSettings {
    body_type: BodyType,
    ppm: f32,
    density_for_shape: f32,
    material: PhysicsMaterial,
    groups: CollisionGroups2d,
    sensor: bool,
    user_data: u64,
    #[cfg(test)]
    fail_attach_at: Option<usize>,
}
