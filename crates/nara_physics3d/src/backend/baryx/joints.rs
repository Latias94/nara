use super::*;

#[derive(Clone)]
pub(super) struct BaryxJointEntry {
    pub(super) revolute_angle: f32,
    pub(super) joint_id: JointId,
    pub(super) order: EntityOrderKey,
    pub(super) spec: Joint3d,
    pub(super) motor: Option<JointMotor3d>,
    pub(super) endpoint_bodies: (BodyId, BodyId),
    pub(super) endpoint_mass_versions: (u64, u64),
}

impl BaryxWorld3d {
    fn compute_spring_softness(&self, spec: Joint3d, stiffness: f32, damping: f32) -> (f32, f32) {
        let inv_mass = |entity: Entity| -> f32 {
            self.state
                .bodies
                .get(&entity)
                .filter(|e| e.motion == RigidBodyMode::Dynamic && e.cached_mass > 0.0)
                .map_or(0.0, |e| 1.0 / e.cached_mass)
        };
        nara_physics::spring_softness(
            inv_mass(spec.first),
            inv_mass(spec.second),
            stiffness,
            damping,
            1.0e-6,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_axis_motor_drive(
        &self,
        spec: Joint3d,
        body_a: BodyId,
        body_b: BodyId,
        anchor_a: BxVec3,
        rot_a: BxQuat,
        anchor_b: BxVec3,
        rot_b: BxQuat,
        m: JointMotor3d,
        angle: &mut f32,
    ) -> Result<JointDrive3d, PhysicsError3d> {
        let pa_tf = self
            .storage
            .world()
            .body_transform(body_a)
            .unwrap_or(BodyPose3d::new(BxVec3::ZERO, BxQuat::IDENTITY));
        let pb_tf = self
            .storage
            .world()
            .body_transform(body_b)
            .unwrap_or(BodyPose3d::new(BxVec3::ZERO, BxQuat::IDENTITY));
        let (lin_a, ang_a) = self
            .storage
            .world()
            .body_velocity(body_a)
            .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
        let (lin_b, ang_b) = self
            .storage
            .world()
            .body_velocity(body_b)
            .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
        let qa = from_bx_quat(pa_tf.q) * from_bx_quat(rot_a);
        let qb = from_bx_quat(pb_tf.q) * from_bx_quat(rot_b);
        let axis = qa * Vec3::X;

        let drive = match spec.kind {
            JointKind3d::Revolute { .. } => {
                let current_vel = (from_bx_vec3(ang_b) - from_bx_vec3(ang_a)).dot(axis);
                // Quaternions represent a principal angle. Unwrap the measurement
                // across ticks, leaving the authored multi-turn target intact.
                let rel = qa.conjugate() * qb;
                let measured = 2.0 * rel.x.atan2(rel.w);
                *angle += (measured - *angle + PI).rem_euclid(TAU) - PI;
                if m.stiffness > 0.0 {
                    let err = m.target_pos - *angle;
                    let speed = m.target_vel + err * (m.stiffness / m.damping.max(1.0)).min(60.0);
                    JointDrive3d {
                        speed,
                        max_effort: m.max_force,
                    }
                } else {
                    let effort = if m.damping > 0.0 {
                        (m.damping * (m.target_vel - current_vel).abs()).min(m.max_force)
                    } else {
                        0.0
                    };
                    JointDrive3d {
                        speed: m.target_vel,
                        max_effort: effort,
                    }
                }
            }
            JointKind3d::Prismatic { .. } => {
                let wa = from_bx_vec3(pa_tf.p + pa_tf.q.rotate(anchor_a));
                let wb = from_bx_vec3(pb_tf.p + pb_tf.q.rotate(anchor_b));
                let com_a = self
                    .state
                    .bodies
                    .get(&spec.first)
                    .map_or(Vec3::ZERO, |e| e.cached_local_com);
                let com_b = self
                    .state
                    .bodies
                    .get(&spec.second)
                    .map_or(Vec3::ZERO, |e| e.cached_local_com);
                let world_com_a = from_bx_vec3(pa_tf.p + pa_tf.q.rotate(to_bx_vec3(com_a)));
                let world_com_b = from_bx_vec3(pb_tf.p + pb_tf.q.rotate(to_bx_vec3(com_b)));
                let va = from_bx_vec3(lin_a) + from_bx_vec3(ang_a).cross(wa - world_com_a);
                let vb = from_bx_vec3(lin_b) + from_bx_vec3(ang_b).cross(wb - world_com_b);
                let current_vel = (vb - va).dot(axis);
                if m.stiffness > 0.0 {
                    let current = (wb - wa).dot(axis);
                    let err = m.target_pos - current;
                    let speed = m.target_vel + err * (m.stiffness / m.damping.max(1.0)).min(60.0);
                    JointDrive3d {
                        speed,
                        max_effort: m.max_force,
                    }
                } else {
                    let effort = if m.damping > 0.0 {
                        (m.damping * (m.target_vel - current_vel).abs()).min(m.max_force)
                    } else {
                        0.0
                    };
                    JointDrive3d {
                        speed: m.target_vel,
                        max_effort: effort,
                    }
                }
            }
            _ => JointDrive3d {
                speed: m.target_vel,
                max_effort: m.max_force,
            },
        };
        if !drive.speed.is_finite() || !nonnegative_finite(drive.max_effort) {
            return Err(PhysicsError3d::InvalidJoint);
        }
        Ok(drive)
    }

    pub(super) fn synchronize_joints(&mut self, joints: &JointInputs) {
        self.state.joint_errors.clear();
        if self.state.joints.is_empty() && joints.is_empty() {
            return;
        }
        let mut to_remove = std::mem::take(&mut self.scratch.retired_joints);
        to_remove.extend(
            self.state
                .joints
                .keys()
                .copied()
                .filter(|&owner| !joints.contains(owner)),
        );
        to_remove.sort_unstable_by_key(|owner| registration_order(self.state.joints[owner].order));
        for owner in to_remove.drain(..) {
            if let Some(entry) = self.state.joints.remove(&owner) {
                checked_native!(self, self.storage.world_mut().destroy_joint(entry.joint_id));
            }
        }

        self.scratch.retired_joints = to_remove;
        let mut ordered = std::mem::take(&mut self.scratch.ordered_joints);
        ordered.extend(
            joints
                .iter()
                .map(|(owner, _, _, id)| (EntityOrderKey::new(owner, id), owner)),
        );
        #[cfg(feature = "reelback")]
        for (order, owner) in &mut ordered {
            *order = self.network.order(*owner, *order);
        }
        ordered.sort_unstable_by_key(|&(order, e)| (registration_order(order), e));

        for (order, owner) in ordered.drain(..) {
            let Ok((_, &joint, motor, _)) = joints.get(owner) else {
                continue;
            };
            #[cfg(feature = "reelback")]
            if self.storage.host().is_some() {
                if self.network.parked.contains_key(&joint.first)
                    || self.network.parked.contains_key(&joint.second)
                {
                    continue;
                }
                if self.network.require_key(owner).is_err() {
                    self.failure.get_or_insert(PhysicsError3d::NetworkIdentity);
                    return;
                }
            }
            let motor = motor.copied();
            let current_endpoints = self
                .state
                .bodies
                .get(&joint.first)
                .zip(self.state.bodies.get(&joint.second))
                .map(|(a, b)| ((a.body_id, b.body_id), (a.mass_version, b.mass_version)));
            let mut angle = self
                .state
                .joints
                .get(&owner)
                .map_or(0., |j| j.revolute_angle);
            let mut update_spring: Option<(JointId, f32, f32, (u64, u64))> = None;
            let mut update_drive: Option<(JointId, JointDrive3d)> = None;
            let needs_recreate = if let (Some(entry), Some((endpoint_bodies, mass_versions))) =
                (self.state.joints.get(&owner), current_endpoints)
            {
                if (Joint3d {
                    contacts_enabled: joint.contacts_enabled,
                    ..entry.spec
                }) == joint
                    && entry.motor == motor
                    && entry.endpoint_bodies == endpoint_bodies
                {
                    if let JointKind3d::Spring {
                        stiffness, damping, ..
                    } = joint.kind
                        && entry.endpoint_mass_versions != mass_versions
                    {
                        let (hertz, zeta) = self.compute_spring_softness(joint, stiffness, damping);
                        update_spring = Some((entry.joint_id, hertz, zeta, mass_versions));
                    }
                    if let Some(m) = motor
                        && matches!(
                            joint.kind,
                            JointKind3d::Revolute { .. } | JointKind3d::Prismatic { .. }
                        )
                        && let Some(desc) = self.storage.world().joint_desc(entry.joint_id).copied()
                    {
                        let Ok(drive) = self.compute_axis_motor_drive(
                            joint,
                            desc.body_a,
                            desc.body_b,
                            desc.frame.local_anchor_a,
                            desc.frame.local_rot_a,
                            desc.frame.local_anchor_b,
                            desc.frame.local_rot_b,
                            m,
                            &mut angle,
                        ) else {
                            let id = entry.joint_id;
                            self.state.joints.remove(&owner);
                            checked_native!(self, self.storage.world_mut().destroy_joint(id));
                            self.state
                                .joint_errors
                                .insert(owner, PhysicsError3d::InvalidJoint);
                            continue;
                        };
                        let current_drive = match desc.kind {
                            BxJointKind3d::Revolute(_, d) | BxJointKind3d::Prismatic(_, d) => d,
                            _ => None,
                        };
                        if current_drive != Some(drive) {
                            update_drive = Some((entry.joint_id, drive));
                        }
                    }
                    false
                } else {
                    true
                }
            } else {
                true
            };
            if !needs_recreate {
                if let Some(entry) = self.state.joints.get_mut(&owner) {
                    entry.revolute_angle = angle;
                    entry.order = order;
                    if entry.spec.contacts_enabled != joint.contacts_enabled {
                        let result = self
                            .storage
                            .world_mut()
                            .set_joint_collide_connected(entry.joint_id, joint.contacts_enabled);
                        if result.is_ok() {
                            entry.spec.contacts_enabled = joint.contacts_enabled;
                        } else {
                            self.state
                                .joint_errors
                                .insert(owner, PhysicsError3d::InvalidJoint);
                        }
                        checked_native!(self, result);
                    }
                }
                if let Some((jid, hertz, zeta, versions)) = update_spring {
                    checked_native!(
                        self,
                        self.storage
                            .world_mut()
                            .set_joint_softness(jid, hertz, zeta)
                    );
                    if let Some(entry) = self.state.joints.get_mut(&owner) {
                        entry.endpoint_mass_versions = versions;
                    }
                }
                if let Some((jid, drive)) = update_drive {
                    checked_native!(
                        self,
                        self.storage.world_mut().set_joint_drive(jid, Some(drive))
                    );
                }
                continue;
            }
            if let Some(old) = self.state.joints.remove(&owner) {
                if old.spec != joint
                    || current_endpoints.is_none_or(|(ids, _)| ids != old.endpoint_bodies)
                {
                    angle = 0.;
                }
                checked_native!(self, self.storage.world_mut().destroy_joint(old.joint_id));
            }
            match self.insert_joint(joint, motor, order, angle) {
                Ok(entry) => {
                    self.state.joints.insert(owner, entry);
                }
                Err(error) => {
                    self.state.joint_errors.insert(owner, error);
                }
            }
        }
        self.scratch.ordered_joints = ordered;
        self.state.index_disabled_contacts();
    }

    fn insert_joint(
        &mut self,
        spec: Joint3d,
        motor: Option<JointMotor3d>,
        order: EntityOrderKey,
        mut angle: f32,
    ) -> Result<BaryxJointEntry, PhysicsError3d> {
        if spec.first == spec.second {
            return Err(PhysicsError3d::JointSameBody);
        }
        let (body_a, mass_ver_a) = self
            .state
            .bodies
            .get(&spec.first)
            .map(|b| (b.body_id, b.mass_version))
            .ok_or(PhysicsError3d::JointBodyUnavailable(spec.first))?;
        let (body_b, mass_ver_b) = self
            .state
            .bodies
            .get(&spec.second)
            .map(|b| (b.body_id, b.mass_version))
            .ok_or(PhysicsError3d::JointBodyUnavailable(spec.second))?;

        let local_axis = unit_vector(spec.local_axis).ok_or(PhysicsError3d::InvalidJoint)?;
        let alignment = Quat::from_rotation_arc(Vec3::X, local_axis);
        let has_axis = matches!(
            spec.kind,
            JointKind3d::Revolute { .. } | JointKind3d::Prismatic { .. } | JointKind3d::Spherical
        );
        let align_frame = |pose: PhysicsPose3d| -> Result<(BxVec3, BxQuat), PhysicsError3d> {
            let tf = to_bx_tf3(pose).map_err(|_| PhysicsError3d::InvalidJoint)?;
            let rot = if has_axis {
                to_bx_quat(from_bx_quat(tf.q) * alignment)
            } else {
                tf.q
            };
            Ok((tf.p, rot))
        };
        let (anchor_a, rot_a) = align_frame(spec.first_frame)?;
        let (anchor_b, rot_b) = align_frame(spec.second_frame)?;

        if let Some(m) = motor
            && (!has_axis
                || !m.target_pos.is_finite()
                || !m.target_vel.is_finite()
                || ![m.stiffness, m.damping, m.max_force]
                    .into_iter()
                    .all(nonnegative_finite))
        {
            return Err(PhysicsError3d::InvalidJoint);
        }
        if let Some(angle) = spec.cone_limit
            && (spec.kind != JointKind3d::Spherical || !(0.0..=PI).contains(&angle))
        {
            return Err(PhysicsError3d::InvalidJoint);
        }

        let mut hertz = 0.0;
        let mut damping_ratio = 1.0;

        let kind = match spec.kind {
            JointKind3d::Fixed => BxJointKind3d::Fixed,
            JointKind3d::Spherical => {
                if spec.cone_limit.is_some() || motor.is_some() {
                    let cone = spec.cone_limit.unwrap_or(PI);
                    let mut st = SwingTwistJoint3d::new(cone, cone, -PI, PI);
                    if let Some(m) = motor {
                        let target_q = to_bx_quat(Quat::from_rotation_x(m.target_pos));
                        let twist_spring = AngularMotorSpring3d::stiffness_damping(
                            m.stiffness,
                            m.damping,
                            m.max_force,
                        );
                        st = st.with_motor(AngularMotor3d::position_and_velocity(
                            target_q,
                            BxVec3::new(m.target_vel, 0.0, 0.0),
                            AngularMotorSpring3d::OFF,
                            twist_spring,
                        ));
                    }
                    BxJointKind3d::SwingTwist(st)
                } else {
                    BxJointKind3d::Spherical
                }
            }
            JointKind3d::Revolute { limits } => {
                let lim = match limits {
                    Some([min, max]) => {
                        if !min.is_finite() || !max.is_finite() || min > max {
                            return Err(PhysicsError3d::InvalidJoint);
                        }
                        Some((min, max))
                    }
                    None => None,
                };
                let drive = motor
                    .map(|m| {
                        self.compute_axis_motor_drive(
                            spec, body_a, body_b, anchor_a, rot_a, anchor_b, rot_b, m, &mut angle,
                        )
                    })
                    .transpose()?;
                BxJointKind3d::Revolute(lim, drive)
            }
            JointKind3d::Prismatic { limits } => {
                let lim = match limits {
                    Some([min, max]) => {
                        if !min.is_finite() || !max.is_finite() || min > max {
                            return Err(PhysicsError3d::InvalidJoint);
                        }
                        Some((min, max))
                    }
                    None => None,
                };
                let drive = motor
                    .map(|m| {
                        self.compute_axis_motor_drive(
                            spec, body_a, body_b, anchor_a, rot_a, anchor_b, rot_b, m, &mut angle,
                        )
                    })
                    .transpose()?;
                BxJointKind3d::Prismatic(lim, drive)
            }
            JointKind3d::Spring {
                rest_length,
                stiffness,
                damping,
            } => {
                if !positive_finite(rest_length)
                    || !positive_finite(stiffness)
                    || !nonnegative_finite(damping)
                {
                    return Err(PhysicsError3d::InvalidJoint);
                }
                (hertz, damping_ratio) = self.compute_spring_softness(spec, stiffness, damping);
                BxJointKind3d::Distance(rest_length, rest_length)
            }
        };

        let mut desc = JointDesc3d::new(
            body_a,
            body_b,
            JointFrame3d {
                local_anchor_a: anchor_a,
                local_anchor_b: anchor_b,
                local_rot_a: rot_a,
                local_rot_b: rot_b,
            },
            kind,
        );
        desc.hertz = hertz;
        desc.zeta = damping_ratio;
        desc.collide_connected = spec.contacts_enabled;
        desc.break_force = None;
        desc.break_torque = None;
        desc.user_data = 0;
        let joint_id = self
            .storage
            .world_mut()
            .create_joint(desc)
            .map_err(|_| PhysicsError3d::InvalidJoint)?;
        Ok(BaryxJointEntry {
            revolute_angle: angle,
            joint_id,
            order,
            spec,
            motor,
            endpoint_bodies: (body_a, body_b),
            endpoint_mass_versions: (mass_ver_a, mass_ver_b),
        })
    }
}
pub(super) fn encode_pose(out: &mut FixedBytes<'_>, pose: PhysicsPose3d) {
    out.floats(pose.translation.to_array());
    out.quat(pose.rotation.to_array());
}

impl BaryxJointEntry {
    pub(super) fn encode_spec(&self, out: &mut FixedBytes<'_>) {
        out.entity(self.spec.first);
        out.entity(self.spec.second);
        encode_pose(out, self.spec.first_frame);
        encode_pose(out, self.spec.second_frame);
        out.flag(self.spec.contacts_enabled);
        out.floats(self.spec.local_axis.to_array());
        out.option(self.spec.cone_limit, |o, v| o.f32(v));
        match self.spec.kind {
            JointKind3d::Fixed => out.tag(0),
            JointKind3d::Spherical => out.tag(4),
            JointKind3d::Revolute { limits } => {
                out.tag(1);
                out.option(limits, |out, lim| out.floats(lim));
            }
            JointKind3d::Prismatic { limits } => {
                out.tag(2);
                out.option(limits, |out, lim| out.floats(lim));
            }
            JointKind3d::Spring {
                rest_length,
                stiffness,
                damping,
            } => {
                out.tag(3);
                out.floats([rest_length, stiffness, damping]);
            }
        }

        out.option(self.motor, |o, m| {
            o.floats([
                m.target_pos,
                m.target_vel,
                m.stiffness,
                m.damping,
                m.max_force,
            ])
        });
    }
}

impl BaryxWorldState3d {
    pub(super) fn index_disabled_contacts(&mut self) {
        self.disabled_contact_joint_count.clear();
        for j in self.joints.values().filter(|j| !j.spec.contacts_enabled) {
            *self
                .disabled_contact_joint_count
                .entry(canonical_entity_pair(j.spec.first, j.spec.second))
                .or_default() += 1;
        }
    }
}

#[test]
fn invalid_recomputed_drive_retires_the_native_joint_and_allows_recovery() {
    use super::unit_tests::{STEP, baryx_app, baryx_mut};
    use nara_scene::spatial::Transform;
    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let a = world.spawn((RigidBody3d::Static, Transform::IDENTITY)).id();
    let b = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::IDENTITY,
        ))
        .id();
    let owner = world
        .spawn((
            Joint3d::new(a, b, JointKind3d::Revolute { limits: None }),
            JointMotor3d {
                target_pos: 1.,
                stiffness: 10.,
                damping: 1.,
                max_force: 5.,
                ..Default::default()
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let id = {
        let mut physics = app
            .world_mut()
            .unwrap()
            .resource_mut::<crate::PhysicsWorld3d>();
        let backend = baryx_mut(&mut physics);
        let entry = backend.state.joints.get_mut(&owner).unwrap();
        // Overflow the recomputed speed without changing the authored motor or endpoints.
        entry.revolute_angle = f32::MAX;
        entry.joint_id
    };
    app.step_fixed(STEP).unwrap();
    {
        let mut physics = app
            .world_mut()
            .unwrap()
            .resource_mut::<crate::PhysicsWorld3d>();
        let backend = baryx_mut(&mut physics);
        assert_eq!(
            backend.joint_error(owner),
            Some(PhysicsError3d::InvalidJoint)
        );
        assert!(!backend.contains_joint(owner));
        assert!(backend.storage.world().joint_desc(id).is_none());
    }
    app.step_fixed(STEP).unwrap();
    let mut physics = app
        .world_mut()
        .unwrap()
        .resource_mut::<crate::PhysicsWorld3d>();
    assert!(baryx_mut(&mut physics).contains_joint(owner));
}
