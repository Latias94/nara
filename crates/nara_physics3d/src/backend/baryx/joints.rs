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

fn joint_has_axis(kind: JointKind3d) -> bool {
    matches!(
        kind,
        JointKind3d::Revolute { .. } | JointKind3d::Prismatic { .. } | JointKind3d::Spherical
    )
}

fn validate_motor_and_cone(
    spec: Joint3d,
    motor: Option<JointMotor3d>,
) -> Result<(), PhysicsError3d> {
    if let Some(m) = motor
        && (!joint_has_axis(spec.kind)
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
    Ok(())
}

fn validate_axis_limits(
    limits: Option<[f32; 2]>,
    angular: bool,
) -> Result<Option<(f32, f32)>, PhysicsError3d> {
    match limits {
        Some([min, max]) => {
            if !min.is_finite()
                || !max.is_finite()
                || min > max
                || (angular && (min.abs() > PI || max.abs() > PI))
            {
                return Err(PhysicsError3d::InvalidJoint);
            }
            Ok(Some((min, max)))
        }
        None => Ok(None),
    }
}

fn swing_twist_motor(m: JointMotor3d) -> AngularMotor3d {
    let target_q = to_bx_quat(Quat::from_rotation_x(m.target_pos));
    let twist_spring = AngularMotorSpring3d::stiffness_damping(m.stiffness, m.damping, m.max_force);
    AngularMotor3d::position_and_velocity(
        target_q,
        BxVec3::new(m.target_vel, 0.0, 0.0),
        AngularMotorSpring3d::OFF,
        twist_spring,
    )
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
                    break;
                }
            }
            let motor = motor.copied();
            match self.update_joint(owner, joint, motor, order) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    if let Some(old) = self.state.joints.remove(&owner) {
                        checked_native!(self, self.storage.world_mut().destroy_joint(old.joint_id));
                    }
                    self.state.joint_errors.insert(owner, error);
                    continue;
                }
            }
            let mut angle = 0.0;
            if let Some(old) = self.state.joints.remove(&owner) {
                let same_frame_and_endpoints = old.spec.first == joint.first
                    && old.spec.second == joint.second
                    && old.spec.first_frame == joint.first_frame
                    && old.spec.second_frame == joint.second_frame
                    && old.spec.local_axis == joint.local_axis
                    && std::mem::discriminant(&old.spec.kind)
                        == std::mem::discriminant(&joint.kind)
                    && self
                        .state
                        .bodies
                        .get(&joint.first)
                        .zip(self.state.bodies.get(&joint.second))
                        .is_some_and(|(a, b)| (a.body_id, b.body_id) == old.endpoint_bodies);
                if same_frame_and_endpoints {
                    angle = old.revolute_angle;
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

    // Preserve native JointId and PGS/TGS warm-start impulses when only motor, limits,
    // spring softness/rest-length, or collide-connected settings change.
    pub(super) fn update_joint(
        &mut self,
        owner: Entity,
        joint: Joint3d,
        motor: Option<JointMotor3d>,
        order: EntityOrderKey,
    ) -> Result<bool, PhysicsError3d> {
        let Some(entry) = self.state.joints.get(&owner) else {
            return Ok(false);
        };
        let Some((endpoint_bodies, mass_versions)) = self
            .state
            .bodies
            .get(&joint.first)
            .zip(self.state.bodies.get(&joint.second))
            .map(|(a, b)| ((a.body_id, b.body_id), (a.mass_version, b.mass_version)))
        else {
            return Ok(false);
        };
        let old = entry.spec;
        let same_topology = old.first == joint.first
            && old.second == joint.second
            && old.first_frame == joint.first_frame
            && old.second_frame == joint.second_frame
            && old.local_axis == joint.local_axis
            && std::mem::discriminant(&old.kind) == std::mem::discriminant(&joint.kind)
            && entry.endpoint_bodies == endpoint_bodies;
        if !same_topology {
            return Ok(false);
        }
        if joint.kind == JointKind3d::Spherical {
            let was_swing_twist = old.cone_limit.is_some() || entry.motor.is_some();
            let wants_swing_twist = joint.cone_limit.is_some() || motor.is_some();
            if was_swing_twist != wants_swing_twist {
                return Ok(false);
            }
        }
        let id = entry.joint_id;
        let Some(desc) = self.storage.world().joint_desc(id).copied() else {
            return Ok(false);
        };
        let old_motor = entry.motor;
        let old_mass_versions = entry.endpoint_mass_versions;
        let mut angle = entry.revolute_angle;

        // Validate all edited parameters before mutating native state.
        validate_motor_and_cone(joint, motor)?;
        enum InPlaceKindUpdate {
            None,
            Axis {
                limits: Option<Option<(f32, f32)>>,
                drive: Option<Option<JointDrive3d>>,
            },
            Spring {
                rest_length: Option<f32>,
                softness: Option<(f32, f32)>,
            },
            SwingTwist {
                cone: Option<f32>,
                motor: Option<Option<AngularMotor3d>>,
            },
        }
        let kind_update = match joint.kind {
            JointKind3d::Fixed => InPlaceKindUpdate::None,
            JointKind3d::Spherical => {
                if joint.cone_limit.is_some() || motor.is_some() {
                    if !matches!(desc.kind, BxJointKind3d::SwingTwist(_)) {
                        return Ok(false);
                    }
                    let cone = (old.cone_limit != joint.cone_limit)
                        .then(|| joint.cone_limit.unwrap_or(PI));
                    let st_motor = (old_motor != motor).then(|| motor.map(swing_twist_motor));
                    InPlaceKindUpdate::SwingTwist {
                        cone,
                        motor: st_motor,
                    }
                } else {
                    InPlaceKindUpdate::None
                }
            }
            JointKind3d::Revolute { limits } | JointKind3d::Prismatic { limits } => {
                let (current_lim, current_drive) = match desc.kind {
                    BxJointKind3d::Revolute(l, d) | BxJointKind3d::Prismatic(l, d) => (l, d),
                    _ => return Ok(false),
                };
                let angular = matches!(joint.kind, JointKind3d::Revolute { .. });
                let desired_lim = validate_axis_limits(limits, angular)?;
                let desired_drive = motor
                    .map(|m| {
                        self.compute_axis_motor_drive(
                            joint,
                            desc.body_a,
                            desc.body_b,
                            desc.frame.local_anchor_a,
                            desc.frame.local_rot_a,
                            desc.frame.local_anchor_b,
                            desc.frame.local_rot_b,
                            m,
                            &mut angle,
                        )
                    })
                    .transpose()?;
                InPlaceKindUpdate::Axis {
                    limits: (current_lim != desired_lim).then_some(desired_lim),
                    drive: (current_drive != desired_drive).then_some(desired_drive),
                }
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
                let BxJointKind3d::Distance(cur_min, cur_max) = desc.kind else {
                    return Ok(false);
                };
                let update_rest =
                    (cur_min != rest_length || cur_max != rest_length).then_some(rest_length);
                let softness = if old.kind != joint.kind || old_mass_versions != mass_versions {
                    let (hertz, zeta) = self.compute_spring_softness(joint, stiffness, damping);
                    ((desc.hertz, desc.zeta) != (hertz, zeta)).then_some((hertz, zeta))
                } else {
                    None
                };
                InPlaceKindUpdate::Spring {
                    rest_length: update_rest,
                    softness,
                }
            }
        };

        if old.contacts_enabled != joint.contacts_enabled {
            self.storage
                .world_mut()
                .set_joint_collide_connected(id, joint.contacts_enabled)
                .map_err(|_| PhysicsError3d::InvalidJoint)?;
        }
        match kind_update {
            InPlaceKindUpdate::None => {}
            InPlaceKindUpdate::Axis { limits, drive } => {
                if let Some(lim) = limits {
                    self.storage
                        .world_mut()
                        .set_joint_limits(id, lim)
                        .map_err(|_| PhysicsError3d::InvalidJoint)?;
                }
                if let Some(drive) = drive {
                    self.storage
                        .world_mut()
                        .set_joint_drive(id, drive)
                        .map_err(|_| PhysicsError3d::InvalidJoint)?;
                }
            }
            InPlaceKindUpdate::Spring {
                rest_length,
                softness,
            } => {
                if let Some(rest) = rest_length {
                    self.storage
                        .world_mut()
                        .set_joint_limits(id, Some((rest, rest)))
                        .map_err(|_| PhysicsError3d::InvalidJoint)?;
                }
                if let Some((hertz, zeta)) = softness {
                    self.storage
                        .world_mut()
                        .set_joint_softness(id, hertz, zeta)
                        .map_err(|_| PhysicsError3d::InvalidJoint)?;
                }
            }
            InPlaceKindUpdate::SwingTwist { cone, motor } => {
                if let Some(cone) = cone {
                    self.storage
                        .world_mut()
                        .set_joint_swing_twist_limits(id, cone, cone, -PI, PI)
                        .map_err(|_| PhysicsError3d::InvalidJoint)?;
                }
                if let Some(st_motor) = motor {
                    self.storage
                        .world_mut()
                        .set_joint_swing_twist_motor(id, st_motor)
                        .map_err(|_| PhysicsError3d::InvalidJoint)?;
                }
            }
        }
        let entry = self
            .state
            .joints
            .get_mut(&owner)
            .ok_or(PhysicsError3d::InvalidJoint)?;
        entry.spec = joint;
        entry.motor = motor;
        entry.order = order;
        entry.revolute_angle = angle;
        entry.endpoint_mass_versions = mass_versions;
        Ok(true)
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
        let has_axis = joint_has_axis(spec.kind);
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

        validate_motor_and_cone(spec, motor)?;

        let mut hertz = 0.0;
        let mut damping_ratio = 1.0;

        let kind = match spec.kind {
            JointKind3d::Fixed => BxJointKind3d::Fixed,
            JointKind3d::Spherical => {
                if spec.cone_limit.is_some() || motor.is_some() {
                    let cone = spec.cone_limit.unwrap_or(PI);
                    let mut st = SwingTwistJoint3d::new(cone, cone, -PI, PI);
                    if let Some(m) = motor {
                        st = st.with_motor(swing_twist_motor(m));
                    }
                    BxJointKind3d::SwingTwist(st)
                } else {
                    BxJointKind3d::Spherical
                }
            }
            JointKind3d::Revolute { limits } => {
                let lim = validate_axis_limits(limits, true)?;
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
                let lim = validate_axis_limits(limits, false)?;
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

#[test]
fn in_place_joint_edits_preserve_native_id_and_topology_edits_recreate() {
    use super::unit_tests::{STEP, baryx_app, baryx_ref};
    use nara_scene::spatial::Transform;

    let mut app = baryx_app();
    let world = app.world_mut().unwrap();
    let a = world.spawn((RigidBody3d::Static, Transform::IDENTITY)).id();
    let b = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::from_xyz(0., 2., 0.),
        ))
        .id();
    let c = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::sphere(0.5),
            Transform::from_xyz(0., 4., 0.),
        ))
        .id();

    let rev = world
        .spawn(Joint3d::new(a, b, JointKind3d::Revolute { limits: None }))
        .id();
    let pris = world
        .spawn(Joint3d::new(a, b, JointKind3d::Prismatic { limits: None }))
        .id();
    let st = world
        .spawn(Joint3d::new(a, b, JointKind3d::Spherical).with_cone_limit(0.9))
        .id();
    let spring = world
        .spawn(Joint3d::new(
            a,
            b,
            JointKind3d::Spring {
                rest_length: 2.0,
                stiffness: 20.0,
                damping: 2.0,
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();

    let ids = |app: &nara_app::App| {
        let bx = baryx_ref(app.world().resource());
        (
            bx.state.joints[&rev].joint_id,
            bx.state.joints[&pris].joint_id,
            bx.state.joints[&st].joint_id,
            bx.state.joints[&spring].joint_id,
        )
    };
    let (rev_id, pris_id, st_id, spring_id) = ids(&app);

    // 1. Add motors, limits, softness, and collide_connected updates in place.
    let motor_a = JointMotor3d {
        target_pos: 0.4,
        target_vel: 1.5,
        stiffness: 12.0,
        damping: 2.0,
        max_force: 25.0,
    };
    {
        let w = app.world_mut().unwrap();
        let mut r = w.get_mut::<Joint3d>(rev).unwrap();
        r.kind = JointKind3d::Revolute {
            limits: Some([-0.5, 0.5]),
        };
        r.contacts_enabled = true;
        w.entity_mut(rev).insert(motor_a);

        let mut p = w.get_mut::<Joint3d>(pris).unwrap();
        p.kind = JointKind3d::Prismatic {
            limits: Some([-0.25, 0.75]),
        };
        p.contacts_enabled = true;
        w.entity_mut(pris).insert(motor_a);

        let mut s = w.get_mut::<Joint3d>(st).unwrap();
        s.cone_limit = Some(0.45);
        s.contacts_enabled = true;
        w.entity_mut(st).insert(motor_a);

        let mut sp = w.get_mut::<Joint3d>(spring).unwrap();
        sp.kind = JointKind3d::Spring {
            rest_length: 1.5,
            stiffness: 60.0,
            damping: 4.5,
        };
        sp.contacts_enabled = true;
    }
    app.step_fixed(STEP).unwrap();
    assert_eq!(ids(&app), (rev_id, pris_id, st_id, spring_id));
    {
        let bx = baryx_ref(app.world().resource());
        let w = bx.storage.world();
        let rd = w.joint_desc(rev_id).unwrap();
        assert!(rd.collide_connected);
        assert!(matches!(
            rd.kind,
            BxJointKind3d::Revolute(Some((-0.5, 0.5)), Some(_))
        ));
        let pd = w.joint_desc(pris_id).unwrap();
        assert!(pd.collide_connected);
        assert!(matches!(
            pd.kind,
            BxJointKind3d::Prismatic(Some((-0.25, 0.75)), Some(_))
        ));
        let std = w.joint_desc(st_id).unwrap();
        assert!(std.collide_connected);
        assert!(matches!(
            std.kind,
            BxJointKind3d::SwingTwist(sw) if (sw.normal_half_cone_angle - 0.45).abs() < 1e-6 && sw.motor.is_some()
        ));
        let spd = w.joint_desc(spring_id).unwrap();
        assert!(spd.collide_connected);
        assert!(matches!(spd.kind, BxJointKind3d::Distance(1.5, 1.5)));
        assert!(spd.hertz > 0.0);
    }

    // 2. Edit motors, remove motors, and clear limits in place — JointIds stay identical.
    {
        let w = app.world_mut().unwrap();
        w.entity_mut(rev).remove::<JointMotor3d>();
        w.get_mut::<Joint3d>(rev).unwrap().kind = JointKind3d::Revolute { limits: None };
        w.entity_mut(pris).remove::<JointMotor3d>();
        w.entity_mut(st).remove::<JointMotor3d>();
        w.get_mut::<Joint3d>(st).unwrap().cone_limit = Some(0.7);
    }
    app.step_fixed(STEP).unwrap();
    assert_eq!(ids(&app), (rev_id, pris_id, st_id, spring_id));
    {
        let bx = baryx_ref(app.world().resource());
        let w = bx.storage.world();
        assert!(matches!(
            w.joint_desc(rev_id).unwrap().kind,
            BxJointKind3d::Revolute(None, None)
        ));
        assert!(matches!(
            w.joint_desc(pris_id).unwrap().kind,
            BxJointKind3d::Prismatic(Some((-0.25, 0.75)), None)
        ));
        assert!(matches!(
            w.joint_desc(st_id).unwrap().kind,
            BxJointKind3d::SwingTwist(sw) if (sw.normal_half_cone_angle - 0.7).abs() < 1e-6 && sw.motor.is_none()
        ));
    }

    // 3. Topology/anchor/axis/endpoint edits recreate cleanly with fresh JointIds.
    {
        let w = app.world_mut().unwrap();
        w.get_mut::<Joint3d>(rev).unwrap().first_frame.translation = Vec3::new(0.25, 0.0, 0.0);
        w.get_mut::<Joint3d>(pris).unwrap().local_axis = Vec3::Y;
        w.get_mut::<Joint3d>(st).unwrap().second = c;
        w.get_mut::<Joint3d>(spring).unwrap().kind = JointKind3d::Fixed;
    }
    app.step_fixed(STEP).unwrap();
    let (rev_id2, pris_id2, st_id2, spring_id2) = ids(&app);
    assert_ne!(rev_id2, rev_id);
    assert_ne!(pris_id2, pris_id);
    assert_ne!(st_id2, st_id);
    assert_ne!(spring_id2, spring_id);
}
