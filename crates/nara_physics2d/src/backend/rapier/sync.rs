use super::*;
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

impl BodyEntry {
    fn retire(&self, native: &mut PhysicsWorld, removed_colliders: &mut Vec<ColliderHandle>) {
        native.remove_body(self.handle);
        if let Some(collider) = &self.collider {
            removed_colliders.push(collider.handle);
        }
    }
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

impl RapierWorld2d {
    pub(super) fn synchronize(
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
        let posture = motor
            .and_then(|m| m.posture)
            .map(PhysicsPose2d::native)
            .transpose()?;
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
        } else if body_type == RigidBodyType::KinematicPositionBased {
            let body = &mut self.native.bodies[entry.handle];
            if let Some(base) = posture {
                body.set_position(base, true);
            }
            if body.next_position() != &pose {
                body.set_next_kinematic_position(pose);
            }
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

    pub(super) fn synchronize_joints(&mut self, joints: &JointInputs, ordered: &mut Vec<Entity>) {
        self.joint_errors.clear();
        ordered.extend(self.joints.keys().filter(|&&owner| !joints.contains(owner)));
        ordered.sort_unstable_by_key(|&owner| {
            (registration_order((self.joints[&owner].order, None)), owner)
        });
        for owner in ordered.drain(..) {
            if let Some(entry) = self.joints.remove(&owner) {
                entry.retire(&mut self.native);
            }
        }

        ordered.extend(joints.iter().map(|(owner, ..)| owner));
        let order =
            |owner| EntityOrderKey::new(owner, joints.get(owner).ok().and_then(|(.., id)| id));
        ordered.sort_unstable_by_key(|&owner| (registration_order((order(owner), None)), owner));
        for owner in ordered.drain(..) {
            let Ok((_, &joint, motor, identity)) = joints.get(owner) else {
                continue;
            };
            let motor = motor.copied();
            let order = EntityOrderKey::new(owner, identity);
            if let Err(error) = self.sync_joint(owner, joint, motor, order) {
                if let Some(entry) = self.joints.remove(&owner) {
                    entry.retire(&mut self.native);
                }
                self.joint_errors.insert(owner, error);
            }
        }
    }

    fn sync_joint(
        &mut self,
        owner: Entity,
        joint: Joint2d,
        motor: Option<JointMotor2d>,
        order: EntityOrderKey,
    ) -> Result<(), PhysicsError2d> {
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
        if let Some(entry) = self.joints.get_mut(&owner)
            && entry.spec.with_contacts_enabled(joint.contacts_enabled) == joint
            && self.native.impulse_joints.contains(entry.handle)
        {
            entry.order = order;
            if entry.motor == motor && entry.spec == joint {
                return Ok(());
            }
            let contacts_changed = entry.spec.contacts_enabled != joint.contacts_enabled;
            // Validate before mutating the live constraint. Retain the warm start for
            // continuous drives, but discard stale impulses on removal or insertion.
            let mut data = joint.native(motor)?;
            if let Some(live) = self.native.impulse_joints.get_mut(entry.handle, true) {
                if motor.is_some() && entry.motor.is_some() {
                    for (next, previous) in data.motors.iter_mut().zip(&live.data.motors) {
                        next.impulse = previous.impulse;
                    }
                }
                if motor != entry.motor {
                    live.data.motor_axes = data.motor_axes;
                    live.data.motors = data.motors;
                }
                if contacts_changed {
                    live.data.set_contacts_enabled(joint.contacts_enabled);
                    refresh_joint_contacts(&mut self.native, [first, second]);
                }
                entry.spec = joint;
                entry.motor = motor;
                return Ok(());
            }
        }
        let data = joint.native(motor)?;
        if let Some(entry) = self.joints.remove(&owner) {
            entry.retire(&mut self.native);
        }
        let handle = self.native.insert_impulse_joint(first, second, data);
        if !joint.contacts_enabled {
            refresh_joint_contacts(&mut self.native, [first, second]);
        }
        self.joints.insert(
            owner,
            JointEntry {
                spec: joint,
                motor,
                handle,
                order,
            },
        );
        Ok(())
    }

    pub(super) fn park_body(&mut self, entity: Entity) {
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

    pub(super) fn retire_body(&mut self, entity: Entity) {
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

    pub(super) fn forget_removed_colliders(&mut self) {
        for handle in self.removed_colliders.drain(..) {
            self.collider_entities.remove(&handle);
        }
        self.retired_order.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Physics2dPlugin, PhysicsWorld2d};
    use nara_app::App;
    use std::time::Duration;

    #[test]
    fn drive_and_contact_edits_preserve_the_live_joint_until_invalidated() {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin::rapier()).unwrap();
        let world = app.world_mut().unwrap();
        let anchor = world.spawn(RigidBody2d::Static).id();
        let body = world
            .spawn((RigidBody2d::Dynamic, Collider2d::circle(1.0)))
            .id();
        let joint = Joint2d::revolute(anchor, body);
        let owner = world.spawn(joint).id();
        let dt = Duration::from_millis(10);
        app.step_fixed(dt).unwrap();
        let handle = app.world().resource::<PhysicsWorld2d>().as_rapier().joints[&owner].handle;
        for (target, contacts) in [(0.5, false), (-0.5, true), (-0.5, false)] {
            app.world_mut().unwrap().entity_mut(owner).insert((
                joint.with_contacts_enabled(contacts),
                JointMotor2d {
                    target_pos: target,
                    stiffness: 10.0,
                    damping: 2.0,
                    max_force: 20.0,
                    ..Default::default()
                },
            ));
            app.step_fixed(dt).unwrap();
            let world = app.world().resource::<PhysicsWorld2d>().as_rapier();
            assert_eq!(world.joints[&owner].handle, handle);
            let data = &world.native.impulse_joints.get(handle).unwrap().data;
            assert_eq!(data.contacts_enabled(), contacts);
            assert_eq!(
                data.motors[rapier2d::prelude::JointAxis::AngX as usize].target_pos,
                target
            );
        }
        app.world_mut()
            .unwrap()
            .entity_mut(owner)
            .remove::<JointMotor2d>();
        app.step_fixed(dt).unwrap();
        let world = app.world().resource::<PhysicsWorld2d>().as_rapier();
        assert!(
            world
                .native
                .impulse_joints
                .get(handle)
                .unwrap()
                .data
                .motor_axes
                .is_empty()
        );
        app.world_mut()
            .unwrap()
            .entity_mut(owner)
            .insert(JointMotor2d {
                target_vel: f32::NAN,
                ..Default::default()
            });
        app.step_fixed(dt).unwrap();
        let world = app.world().resource::<PhysicsWorld2d>().as_rapier();
        assert_eq!(world.joint_error(owner), Some(PhysicsError2d::InvalidJoint));
        assert!(!world.native.impulse_joints.contains(handle));
    }
}
