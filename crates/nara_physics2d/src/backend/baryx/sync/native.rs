use super::*;

impl BaryxWorld2d {
    pub(super) fn apply_native_body_edit(
        &mut self,
        input: &BodyInputItem<'_, '_>,
        plan: &mut BodySyncPlan,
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
        let BodySyncPlan {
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
            needs_recreate,
            created,
            has_collider,
            shape_changed,
            type_changed,
            edit,
            resolved_mass,
            ..
        } = *plan;
        let new_collider_data = plan.new_collider_data.take();
        let inv_ppm = self.inv_ppm();
        let groups = input.groups.copied().unwrap_or_default();
        let locks = input.dynamics.locked_axes_or_default();
        let ccd_enabled = body_type == BodyType::Dynamic && input.ccd;

        let recreated_awake = if needs_recreate {
            self.state.bodies.get(&entity).map(|old| {
                self.storage
                    .world()
                    .is_body_awake(old.body_id)
                    .unwrap_or(true)
            })
        } else {
            None
        };
        #[cfg(feature = "reelback")]
        let networked = self.storage.host().is_some();
        #[cfg(feature = "reelback")]
        let user_data = if networked {
            if needs_recreate {
                return Err(BodySyncError::RolledBack(PhysicsError2d::NetworkRebuild));
            }
            self.network
                .keys
                .get(&entity)
                .ok_or(PhysicsError2d::NetworkIdentity)?
                .network_id
                .get()
        } else {
            entity.to_bits()
        };
        #[cfg(not(feature = "reelback"))]
        let user_data = entity.to_bits();
        let prior = self.state.bodies.get_mut(&entity);
        let (staged, retired_one_way_platform) = edit_body(
            self.storage.world_mut(),
            &mut self.edit_scratch,
            edit,
            |world| {
                let mut staged = if created {
                    Some(Self::create_native_body(
                        world,
                        input,
                        plan,
                        prior.as_deref(),
                        user_data,
                        inv_ppm,
                        #[cfg(feature = "reelback")]
                        networked,
                    )?)
                } else if edit {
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
                let removing_collider = !has_collider && entry.collider.is_some();
                let body_id = entry.body_id;
                // When changing body type AND changing/removing geometry in the same frame (e.g. Static+Segment
                // -> Dynamic+Circle), detach old incompatible shapes BEFORE calling `set_body_type`.
                let mut retired_one_way_platform = false;
                let mut detached_for_type_change = false;
                if !created
                    && type_changed
                    && (new_collider_data.is_some() || !has_collider)
                    && let Some(old) = entry.collider.take()
                {
                    if old.one_way.is_some() && !has_collider {
                        retired_one_way_platform = true;
                    }
                    Self::detach_body_shapes(world, &old.shapes)?;
                    detached_for_type_change = true;
                }

                if !created {
                    if type_changed {
                        world
                            .set_body_type(body_id, body_type)
                            .map_err(|_| PhysicsError2d::InvalidCollider)?;
                    }
                    if type_changed || reposition {
                        world
                            .set_body_transform(body_id, pose_tf)
                            .map_err(|_| PhysicsError2d::InvalidPose)?;
                    } else if motion == RigidBodyMode::KinematicPosition {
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
                    let prev_ccd = entry.ccd;
                    if prev_ccd != ccd_enabled && body_type == BodyType::Dynamic {
                        world
                            .set_body_bullet(body_id, ccd_enabled)
                            .map_err(|_| PhysicsError2d::InvalidPose)?;
                        entry.ccd = ccd_enabled;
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

                let mut mass_changed = resumed
                    || created
                    || type_changed
                    || shape_changed
                    || entry
                        .collider
                        .as_ref()
                        .is_some_and(|c| !has_collider || c.mass != mass);

                if let Some((spec, parts, unit_mass)) = new_collider_data {
                    if !detached_for_type_change && let Some(old) = entry.collider.take() {
                        Self::detach_body_shapes(world, &old.shapes)?;
                    }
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
                        shapes: staged,
                        sensor: input.sensor,
                        groups,
                        material,
                        one_way,
                        mass,
                    });
                    mass_changed = true;
                } else if !has_collider && (detached_for_type_change || entry.collider.is_some()) {
                    if !detached_for_type_change && let Some(old) = entry.collider.take() {
                        if old.one_way.is_some() {
                            retired_one_way_platform = true;
                        }
                        Self::detach_body_shapes(world, &old.shapes)?;
                    }

                    entry.cached_mass = 0.0;
                    entry.cached_local_com = Vec2::ZERO;
                    entry.cached_inertia = 0.0;
                } else if let Some(col) = entry.collider.as_mut() {
                    if col.sensor != input.sensor || col.groups != groups {
                        for mounted in &col.shapes {
                            let mut desc = world
                                .shape(mounted.id)
                                .ok_or(PhysicsError2d::InvalidCollider)?;
                            desc.is_sensor = input.sensor;
                            desc.filter = to_bx_filter(groups);
                            desc.friction = material.friction;
                            desc.restitution = material.restitution;
                            world
                                .replace_shape(mounted.id, desc)
                                .map_err(|_| PhysicsError2d::InvalidCollider)?;
                        }
                        // `replace_shape` recomputes native body mass on dynamic bodies, wiping custom overrides.
                        mass_changed = true;
                    } else if col.material != material {
                        for mounted in &col.shapes {
                            world
                                .set_shape_material(
                                    mounted.id,
                                    material.friction,
                                    material.restitution,
                                    0.0,
                                    0.0,
                                )
                                .map_err(|_| PhysicsError2d::InvalidMaterial)?;
                        }
                    }
                    retired_one_way_platform = col.one_way.is_some() && one_way.is_none();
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
            let key = self.network.keys[&entity];
            self.storage
                .host_mut()?
                .bind_existing_body(key, id)
                .map_err(|_| BodySyncError::RolledBack(PhysicsError2d::NetworkIdentity))?;
        }
        Ok(NativeEdit {
            staged,
            retired_one_way_platform,
            recreated_awake,
        })
    }

    fn create_native_body(
        world: &mut World2d,
        input: &BodyInputItem<'_, '_>,
        plan: &BodySyncPlan,
        prior: Option<&BaryxBodyEntry>,
        user_data: u64,
        inv_ppm: f32,
        #[cfg(feature = "reelback")] networked: bool,
    ) -> Result<BaryxBodyEntry, PhysicsError2d> {
        let BodySyncPlan {
            reposition,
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
        let locks = input.dynamics.locked_axes_or_default();
        let damping = input.dynamics.damping_or_default();
        let gravity_scale = input.dynamics.gravity_scale_or_default();
        let ccd_enabled = body_type == BodyType::Dynamic && input.ccd;

        // Read native velocity before retiring the old handle. The wrapper stays live until commit.
        let previous_velocity = prior.and_then(|old| world.body_velocity(old.body_id));
        if let Some(old) = prior {
            world
                .destroy_body(old.body_id)
                .map_err(|_| PhysicsError2d::InvalidCollider)?;
        }
        let (init_active_damp, init_active_grav) = if let Some(old) = prior
            && !reposition
            && (damping.linear, damping.angular) == old.active_damping
        {
            (old.active_damping, old.active_gravity_scale)
        } else {
            ((damping.linear, damping.angular), gravity_scale)
        };
        let mut desc = BodyDesc2d {
            body_type,
            position: pose_tf.p,
            rotation: pose_tf.q,
            linear_damping: init_active_damp.0,
            angular_damping: init_active_damp.1,
            gravity_scale: init_active_grav,
            fixed_rotation: locks.lock_rotation,
            is_bullet: ccd_enabled,
            user_data,
            ..BodyDesc2d::default()
        };
        if motion == RigidBodyMode::KinematicVelocity {
            let vel = input.dynamics.velocity_or_default();
            desc.linear_velocity = to_bx_vec2(vel.linear * inv_ppm);
            desc.angular_velocity = vel.angular;
        } else if let Some(vel) = previous_velocity
            && body_type == BodyType::Dynamic
            && !reposition
        {
            let (mut lin, mut ang) = vel;
            if locks.lock_translation_x {
                lin.x = 0.0;
            }
            if locks.lock_translation_y {
                lin.y = 0.0;
            }
            if locks.lock_rotation {
                ang = 0.0;
            }
            desc.linear_velocity = lin;
            desc.angular_velocity = ang;
        }
        let body_id = world.create_body(desc).map_err(|_e| {
            #[cfg(feature = "reelback")]
            if networked {
                return PhysicsError2d::NetworkNative(_e);
            }
            PhysicsError2d::InvalidPose
        })?;

        let (init_pose, init_last_vel, init_kin_vel, init_mass_ver) = if let Some(old) = prior {
            let mut pose = old.pose.clone();
            pose.snap = true;
            (
                pose,
                old.last_velocity,
                old.kinematic_vel,
                old.mass_version.wrapping_add(1),
            )
        } else {
            (
                PreviousPhysicsPose2d::new(initial_pose),
                None,
                (Vec2::ZERO, 0.),
                0,
            )
        };
        Ok(BaryxBodyEntry {
            body_id,
            motion,
            parked: false,
            sync_rolled_back: false,
            explicit_body: input.kind.is_some(),
            collider: None,
            pose: init_pose,
            accepted: *local,
            written: None,
            local_target,
            world_target,
            parent_axes,
            order,
            locked_axes: locks,
            ccd: ccd_enabled,
            damping: (damping.linear, damping.angular),
            active_damping: init_active_damp,
            gravity_scale,
            active_gravity_scale: init_active_grav,
            user_force: Vec2::ZERO,
            user_torque: 0.0,
            last_velocity: init_last_vel,
            cached_mass: 0.0,
            cached_local_com: Vec2::ZERO,
            cached_inertia: 0.0,
            mass_version: init_mass_ver,
            kinematic_vel: init_kin_vel,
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
            indexed_parts.sort_by_key(|&(_, _, _, is_line)| is_line);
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
