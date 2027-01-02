use super::*;

#[derive(Clone)]
pub(super) struct BaryxJointEntry {
    pub(super) order: EntityOrderKey,
    pub(super) spec: Joint2d,
    pub(super) motor: Option<JointMotor2d>,
    pub(super) joint_id: JointId,
    pub(super) body_a: BodyId,
    pub(super) body_b: BodyId,
    pub(super) mass_ver_a: u64,
    pub(super) mass_ver_b: u64,
}

impl BaryxJointEntry {
    pub(super) fn encode_spec(&self, out: &mut FixedBytes<'_>) {
        out.entity(self.spec.first);
        out.entity(self.spec.second);
        out.floats(self.spec.first_frame.translation.to_array());
        out.f32(self.spec.first_frame.rotation);
        out.floats(self.spec.second_frame.translation.to_array());
        out.f32(self.spec.second_frame.rotation);
        out.flag(self.spec.contacts_enabled);
        match self.spec.kind {
            JointKind2d::Fixed => out.tag(0),
            JointKind2d::Revolute { limits } => {
                out.tag(1);
                out.option(limits, |out, lim| out.floats(lim));
            }
            JointKind2d::Prismatic { limits } => {
                out.tag(2);
                out.option(limits, |out, lim| out.floats(lim));
            }
            JointKind2d::Spring {
                rest_length,
                stiffness,
                damping,
            } => {
                out.tag(3);
                out.floats([rest_length, stiffness, damping]);
            }
        }
        out.option(self.motor, |out, motor| motor.encode_motor(out));
    }
}

fn endpoints(a: Entity, b: Entity) -> (Entity, Entity) {
    (a.min(b), a.max(b))
}

fn count_veto(counts: &mut HashMap<(Entity, Entity), u32>, joint: Joint2d) {
    if !joint.contacts_enabled {
        *counts
            .entry(endpoints(joint.first, joint.second))
            .or_default() += 1;
    }
}

impl BaryxWorldState2d {
    pub(super) fn joint_disables_contacts(&self, a: Entity, b: Entity) -> bool {
        self.disabled_contact_joint_count
            .contains_key(&endpoints(a, b))
    }

    fn index_joint(&mut self, joint: Joint2d) {
        count_veto(&mut self.disabled_contact_joint_count, joint);
    }

    fn unindex_joint(&mut self, joint: Joint2d) {
        if joint.contacts_enabled {
            return;
        }
        let key = endpoints(joint.first, joint.second);
        if let Some(count) = self.disabled_contact_joint_count.get_mut(&key) {
            *count -= 1;
            if *count == 0 {
                self.disabled_contact_joint_count.remove(&key);
            }
        }
    }

    #[cfg(feature = "reelback")]
    pub(super) fn rebuild_joint_index(&mut self) {
        self.disabled_contact_joint_count.clear();
        for entry in self.joints.values() {
            count_veto(&mut self.disabled_contact_joint_count, entry.spec);
        }
    }
}

fn native_drive(kind: BxJointKind2d) -> Option<JointDrive2d> {
    match kind {
        BxJointKind2d::Revolute {
            enable_motor: true,
            motor_speed,
            max_motor_torque: max_effort,
            ..
        }
        | BxJointKind2d::Prismatic {
            enable_motor: true,
            motor_speed,
            max_motor_force: max_effort,
            ..
        } => Some(JointDrive2d {
            speed: motor_speed,
            max_effort,
        }),
        _ => None,
    }
}

impl BaryxWorld2d {
    fn remove_joint(&mut self, owner: Entity) {
        if let Some(entry) = self.state.joints.remove(&owner) {
            self.state.unindex_joint(entry.spec);
            // Retiring a body may already have destroyed its native joints.
            if self.storage.world().joint_desc(entry.joint_id).is_some() {
                checked_native!(self, self.storage.world_mut().destroy_joint(entry.joint_id));
            }
        }
    }

    pub(super) fn synchronize_joints(&mut self, joints: &JointInputs) {
        self.state.joint_errors.clear();
        if self.state.joints.is_empty() && joints.is_empty() {
            return;
        }
        let mut to_remove = std::mem::take(&mut self.scratch.retired_joints);
        to_remove.clear();
        to_remove.extend(
            self.state
                .joints
                .keys()
                .copied()
                .filter(|&owner| !joints.contains(owner)),
        );
        to_remove.sort_unstable_by_key(|owner| (self.state.joints[owner].order, *owner));
        for owner in to_remove.drain(..) {
            self.remove_joint(owner);
        }
        self.scratch.retired_joints = to_remove;

        let mut ordered = std::mem::take(&mut self.scratch.ordered_joints);
        ordered.clear();
        ordered.extend(joints.iter().map(|(owner, ..)| owner));
        ordered.sort_unstable_by_key(|&owner| {
            let order = EntityOrderKey::new(owner, joints.get(owner).ok().and_then(|(.., id)| id));
            #[cfg(feature = "reelback")]
            let order = self.network.order(owner, order);
            (order, owner)
        });

        for owner in ordered.drain(..) {
            let Ok((_, &joint, motor, identity)) = joints.get(owner) else {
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
                    self.failure = Some(PhysicsError2d::NetworkIdentity);
                    break;
                }
            }
            let motor = motor.copied();
            let order = EntityOrderKey::new(owner, identity);
            #[cfg(feature = "reelback")]
            let order = self.network.order(owner, order);

            match self.update_joint(owner, joint, motor, order) {
                Ok(true) => continue,
                Ok(false) => self.remove_joint(owner),
                Err(error) => {
                    self.remove_joint(owner);
                    self.state.joint_errors.insert(owner, error);
                    continue;
                }
            }
            match self.insert_joint(joint, motor, order) {
                Ok(entry) => {
                    self.state.index_joint(joint);
                    self.state.joints.insert(owner, entry);
                }
                Err(error) => {
                    self.state.joint_errors.insert(owner, error);
                }
            }
        }
        self.scratch.ordered_joints = ordered;
    }

    // Keep endpoint constraints and their warm-start state when only the drive,
    // contact policy or effective spring mass changed.
    fn update_joint(
        &mut self,
        owner: Entity,
        joint: Joint2d,
        motor: Option<JointMotor2d>,
        order: EntityOrderKey,
    ) -> Result<bool, PhysicsError2d> {
        let Some(entry) = self.state.joints.get(&owner) else {
            return Ok(false);
        };
        let old = entry.spec;
        if old.with_contacts_enabled(joint.contacts_enabled) != joint {
            return Ok(false);
        }
        let (Some(a), Some(b)) = (
            self.state.bodies.get(&joint.first),
            self.state.bodies.get(&joint.second),
        ) else {
            return Ok(false);
        };
        if a.parked || b.parked || a.body_id != entry.body_a || b.body_id != entry.body_b {
            return Ok(false);
        }
        let id = entry.joint_id;
        let versions = (a.mass_version, b.mass_version);
        if motor.is_some() || entry.motor.is_some() {
            let desired = self.validated_drive(joint, a.body_id, b.body_id, motor)?;
            let desc = self
                .storage
                .world()
                .joint_desc(id)
                .ok_or(PhysicsError2d::InvalidJoint)?;
            if native_drive(desc.kind) != desired {
                self.storage
                    .world_mut()
                    .set_joint_drive(id, desired)
                    .map_err(|_| PhysicsError2d::InvalidJoint)?;
            }
        }
        if let JointKind2d::Spring {
            stiffness, damping, ..
        } = joint.kind
            && versions != (entry.mass_ver_a, entry.mass_ver_b)
        {
            let (hertz, ratio) = self.compute_spring_softness(a, b, stiffness, damping);
            self.storage
                .world_mut()
                .set_joint_softness(id, hertz, ratio)
                .map_err(|_| PhysicsError2d::InvalidJoint)?;
        }
        if old.contacts_enabled != joint.contacts_enabled {
            self.storage
                .world_mut()
                .set_joint_collide_connected(id, joint.contacts_enabled)
                .map_err(|_| PhysicsError2d::InvalidJoint)?;
            self.state.unindex_joint(old);
            self.state.index_joint(joint);
        }
        let entry = self
            .state
            .joints
            .get_mut(&owner)
            .ok_or(PhysicsError2d::InvalidJoint)?;
        entry.spec = joint;
        entry.motor = motor;
        entry.order = order;
        (entry.mass_ver_a, entry.mass_ver_b) = versions;
        Ok(true)
    }

    fn validated_drive(
        &self,
        joint: Joint2d,
        body_a: BodyId,
        body_b: BodyId,
        motor: Option<JointMotor2d>,
    ) -> Result<Option<JointDrive2d>, PhysicsError2d> {
        let Some(m) = motor else {
            return Ok(None);
        };
        if !m.target_pos.is_finite()
            || !m.target_vel.is_finite()
            || ![m.stiffness, m.damping, m.max_force]
                .into_iter()
                .all(nonnegative_finite)
        {
            return Err(PhysicsError2d::InvalidJoint);
        }
        self.compute_axis_motor_drive(joint, body_a, body_b, m)
            .filter(|d| d.speed.is_finite() && nonnegative_finite(d.max_effort))
            .map(Some)
            .ok_or(PhysicsError2d::InvalidJoint)
    }

    fn compute_spring_softness(
        &self,
        entry_a: &BaryxBodyEntry,
        entry_b: &BaryxBodyEntry,
        stiffness: f32,
        damping: f32,
    ) -> (f32, f32) {
        let inv_mass = |entry: &BaryxBodyEntry| {
            if entry.motion == RigidBodyMode::Dynamic && entry.cached_mass > 0.0 {
                1.0 / entry.cached_mass
            } else {
                0.0
            }
        };
        nara_physics::spring_softness(
            inv_mass(entry_a),
            inv_mass(entry_b),
            stiffness,
            damping,
            1.0e-3,
        )
    }

    fn compute_axis_motor_drive(
        &self,
        joint: Joint2d,
        body_a: BodyId,
        body_b: BodyId,
        m: JointMotor2d,
    ) -> Option<JointDrive2d> {
        let f1 = self.to_world_tf(joint.first_frame).ok()?;
        let f2 = self.to_world_tf(joint.second_frame).ok()?;
        let ref_angle = joint.first_frame.rotation - joint.second_frame.rotation;
        let inv_ppm = self.inv_ppm();
        let inv_ppm2 = inv_ppm * inv_ppm;
        match joint.kind {
            JointKind2d::Revolute { .. } => {
                let (speed, max_effort) = if m.stiffness > 0.0 {
                    let qa = self
                        .storage
                        .world()
                        .body_transform(body_a)
                        .map(|t| from_bx_rot2(t.q))
                        .unwrap_or(0.0);
                    let qb = self
                        .storage
                        .world()
                        .body_transform(body_b)
                        .map(|t| from_bx_rot2(t.q))
                        .unwrap_or(0.0);
                    let current = qb - qa - ref_angle;
                    let mut err = (m.target_pos - current) % TAU;
                    if err > PI {
                        err -= TAU;
                    } else if err < -PI {
                        err += TAU;
                    }
                    let speed = m.target_vel + err * (m.stiffness / m.damping.max(1.0)).min(60.0);
                    (speed, m.max_force * inv_ppm2)
                } else if m.damping > 0.0 {
                    let wa = self
                        .storage
                        .world()
                        .body_velocity(body_a)
                        .map_or(0.0, |(_, w)| w);
                    let wb = self
                        .storage
                        .world()
                        .body_velocity(body_b)
                        .map_or(0.0, |(_, w)| w);
                    let effort = (m.damping * (m.target_vel - (wb - wa)).abs()).min(m.max_force);
                    (m.target_vel, effort * inv_ppm2)
                } else {
                    (m.target_vel, 0.0)
                };
                Some(JointDrive2d { speed, max_effort })
            }
            JointKind2d::Prismatic { .. } => {
                let axis_a = f1.q.rotate(BxVec2::X);
                let ta = self
                    .storage
                    .world()
                    .body_transform(body_a)
                    .unwrap_or_default();
                let tb = self
                    .storage
                    .world()
                    .body_transform(body_b)
                    .unwrap_or_default();
                let pa = ta.p + ta.q.rotate(f1.p);
                let pb = tb.p + tb.q.rotate(f2.p);
                let world_axis = ta.q.rotate(axis_a);
                let (speed, max_effort) = if m.stiffness > 0.0 {
                    let current = (pb - pa).dot(world_axis);
                    let err = m.target_pos * inv_ppm - current;
                    let speed =
                        m.target_vel * inv_ppm + err * (m.stiffness / m.damping.max(1.0)).min(60.0);
                    (speed, m.max_force * inv_ppm)
                } else if m.damping > 0.0 {
                    let va = self
                        .storage
                        .world()
                        .velocity_at_point(body_a, pa)
                        .unwrap_or(BxVec2::ZERO);
                    let vb = self
                        .storage
                        .world()
                        .velocity_at_point(body_b, pb)
                        .unwrap_or(BxVec2::ZERO);
                    let rel_vel_scene = (vb - va).dot(world_axis) * self.state.pixels_per_meter;
                    let effort =
                        (m.damping * (m.target_vel - rel_vel_scene).abs()).min(m.max_force);
                    (m.target_vel * inv_ppm, effort * inv_ppm)
                } else {
                    (m.target_vel * inv_ppm, 0.0)
                };
                Some(JointDrive2d { speed, max_effort })
            }
            _ => None,
        }
    }

    fn insert_joint(
        &mut self,
        joint: Joint2d,
        motor: Option<JointMotor2d>,
        order: EntityOrderKey,
    ) -> Result<BaryxJointEntry, PhysicsError2d> {
        if joint.first == joint.second {
            return Err(PhysicsError2d::JointSameBody);
        }
        let entry_a = self
            .state
            .bodies
            .get(&joint.first)
            .filter(|b| !b.parked)
            .ok_or(PhysicsError2d::JointBodyUnavailable(joint.first))?;
        let entry_b = self
            .state
            .bodies
            .get(&joint.second)
            .filter(|b| !b.parked)
            .ok_or(PhysicsError2d::JointBodyUnavailable(joint.second))?;
        let body_a = entry_a.body_id;
        let body_b = entry_b.body_id;
        let mass_ver_a = entry_a.mass_version;
        let mass_ver_b = entry_b.mass_version;

        let f1 = self
            .to_world_tf(joint.first_frame)
            .map_err(|_| PhysicsError2d::InvalidJoint)?;
        let f2 = self
            .to_world_tf(joint.second_frame)
            .map_err(|_| PhysicsError2d::InvalidJoint)?;
        // Align frames: `q_a * q_f1 == q_b * q_f2` => `angle_b - angle_a == f1.rot - f2.rot`.
        let ref_angle = joint.first_frame.rotation - joint.second_frame.rotation;
        let inv_ppm = self.inv_ppm();
        let mut hertz = 0.0;
        let mut damping_ratio = 1.0;

        let (enable_motor, motor_speed, max_effort) = self
            .validated_drive(joint, body_a, body_b, motor)?
            .map_or((false, 0., 0.), |d| (true, d.speed, d.max_effort));
        let kind = match joint.kind {
            JointKind2d::Fixed => BxJointKind2d::Weld {
                local_anchor_a: f1.p,
                local_anchor_b: f2.p,
                reference_angle: ref_angle,
            },
            JointKind2d::Revolute { limits } => {
                let (enable_limit, lower_angle, upper_angle) = match limits {
                    Some([min, max]) => {
                        if !min.is_finite() || !max.is_finite() || min > max {
                            return Err(PhysicsError2d::InvalidJoint);
                        }
                        (true, min, max)
                    }
                    None => (false, 0.0, 0.0),
                };
                BxJointKind2d::Revolute {
                    local_anchor_a: f1.p,
                    local_anchor_b: f2.p,
                    reference_angle: ref_angle,
                    enable_limit,
                    lower_angle,
                    upper_angle,
                    enable_motor,
                    motor_speed,
                    max_motor_torque: max_effort,
                }
            }
            JointKind2d::Prismatic { limits } => {
                let (enable_limit, lower_translation, upper_translation) = match limits {
                    Some([min, max]) => {
                        if !min.is_finite() || !max.is_finite() || min > max {
                            return Err(PhysicsError2d::InvalidJoint);
                        }
                        (true, min * inv_ppm, max * inv_ppm)
                    }
                    None => (false, 0.0, 0.0),
                };
                let axis_a = f1.q.rotate(BxVec2::X);
                BxJointKind2d::Prismatic {
                    local_anchor_a: f1.p,
                    local_anchor_b: f2.p,
                    local_axis_a: axis_a,
                    reference_angle: ref_angle,
                    enable_limit,
                    lower_translation,
                    upper_translation,
                    enable_motor,
                    motor_speed,
                    max_motor_force: max_effort,
                }
            }
            JointKind2d::Spring {
                rest_length,
                stiffness,
                damping,
            } => {
                if !positive_finite(rest_length)
                    || !positive_finite(stiffness)
                    || !nonnegative_finite(damping)
                {
                    return Err(PhysicsError2d::InvalidJoint);
                }
                (hertz, damping_ratio) =
                    self.compute_spring_softness(entry_a, entry_b, stiffness, damping);
                let scaled_rest = rest_length * inv_ppm;
                BxJointKind2d::Distance {
                    local_anchor_a: f1.p,
                    local_anchor_b: f2.p,
                    length: scaled_rest,
                    min_length: scaled_rest,
                    max_length: scaled_rest,
                }
            }
        };

        let desc = BxJointDesc2d {
            body_a,
            body_b,
            kind,
            hertz,
            damping_ratio,
            collide_connected: joint.contacts_enabled,
            break_force: None,
            break_torque: None,
            break_impulse: None,
            limit_spring: None,
            user_data: 0,
        };
        let joint_id = self
            .storage
            .world_mut()
            .create_joint(desc)
            .map_err(|_| PhysicsError2d::InvalidJoint)?;
        Ok(BaryxJointEntry {
            order,
            spec: joint,
            motor,
            joint_id,
            body_a,
            body_b,
            mass_ver_a,
            mass_ver_b,
        })
    }
}
