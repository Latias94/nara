use super::*;
impl PhysicsWorld3d {
    /// Reconcile a locally simulated body at a committed boundary. Wire positions are global
    /// metres. Use World::resource_scope to borrow the ECS mirror and solver together.
    pub fn reconcile_committed_body(
        &mut self,
        ecs: &mut nara_ecs::World,
        e: Entity,
        key: EntityKey,
        epoch: u32,
        target: &ReconcileKinematics,
    ) -> Result<NonDestructiveOutcome, PhysicsError3d> {
        use NonDestructiveOutcome::*;
        use reelback_core::{ReconcileThresholds, ReconcileZone, classify_reconcile_zone};
        self.networked_step_result()?;
        let b = self.network_backend_mut()?;
        if b.network.keys.get(&e) != Some(&key) || ecs.get::<Transform>(e).is_none() {
            return Err(PhysicsError3d::NetworkIdentity);
        }
        if b.network.epochs.get(&e) != Some(&epoch) {
            return Ok(RequiresHardRollback);
        }
        if b.network.parked.contains_key(&e) {
            return Ok(SkippedDisabledOrStatic);
        }
        let entry = b
            .state
            .bodies
            .get(&e)
            .ok_or(PhysicsError3d::NetworkIdentity)?;
        let h = b.storage.host().ok_or(PhysicsError3d::NetworkIdentity)?;
        let id = entry.body_id;
        if h.body_id(key) != Some(id) {
            return Err(PhysicsError3d::NetworkIdentity);
        }
        let w = h.world();
        if !w
            .is_body_enabled(id)
            .ok_or(PhysicsError3d::NetworkIdentity)?
            || w.body_type(id).ok_or(PhysicsError3d::NetworkIdentity)? == BodyType::Static
        {
            return Ok(SkippedDisabledOrStatic);
        }
        let tf = w
            .body_transform(id)
            .ok_or(PhysicsError3d::NetworkIdentity)?;
        let (lin, ang) = w.body_velocity(id).ok_or(PhysicsError3d::NetworkIdentity)?;
        let asleep = !w.is_body_awake(id).ok_or(PhysicsError3d::NetworkIdentity)?;
        let local =
            nara_physics::numeric::local_coordinates(h.origin().global_to_local(target.position))
                .ok_or(PhysicsError3d::InvalidPose)?;
        let rotation = nara_physics::numeric::reconcile_rotation(target.rotation)
            .ok_or(PhysicsError3d::InvalidPose)?;
        if !target
            .angular_velocity
            .iter()
            .chain(&target.linear_velocity)
            .all(|x| x.is_finite())
        {
            return Err(PhysicsError3d::InvalidPose);
        }
        let distance = from_bx_vec3(tf.p).distance(Vec3::from_array(local));
        let angle = from_bx_quat(tf.q).angle_between(rotation);
        let speed = from_bx_vec3(lin).distance(Vec3::from_array(target.linear_velocity));
        let angular = from_bx_vec3(ang).distance(Vec3::from_array(target.angular_velocity));
        if ![distance, angle, speed, angular]
            .into_iter()
            .all(f32::is_finite)
        {
            return Err(PhysicsError3d::InvalidPose);
        }
        let policy = baryx_3d::ReconcilePolicy::default();
        let limits = ReconcileThresholds {
            hard_rollback_pos_m: policy.position_snap_threshold,
            hard_rollback_rot_rad: policy.rotation_snap_threshold,
            ..Default::default()
        };
        let sample = reelback_core::ReconcileSample {
            is_locally_owned: true,
            local_sleeping: asleep,
            authoritative_sleeping: target.authoritative_sleeping,
            pos_err_m: distance,
            rot_err_rad: angle,
            lin_vel_err_mps: speed,
            ang_vel_err_rad_s: angular,
        };
        match classify_reconcile_zone(&sample, &limits) {
            ReconcileZone::HardRollback | ReconcileZone::PredictiveInterpolate => {
                return Ok(RequiresHardRollback);
            }
            ReconcileZone::SkipNoOp => return Ok(SkippedNoOp),
            ReconcileZone::SoftReconcile => {}
        }
        // The committed mirror cannot establish a current parent world transform.
        if entry.motion == RigidBodyMode::KinematicPosition
            && ecs.get::<nara_scene::spatial::ChildOf>(e).is_some()
        {
            return Err(PhysicsError3d::InvalidPose);
        }
        let mut normalized = *target;
        normalized.rotation = rotation.to_array();
        let outcome = b
            .storage
            .host_mut()?
            .reconcile_entity(key, &normalized)
            .map_err(network_error)?;
        match outcome {
            SkippedNoOp | SkippedDisabledOrStatic | RequiresHardRollback => return Ok(outcome),
            Teleported => return Err(PhysicsError3d::CheckpointFailed),
            ReconciledPreservingWarmStart { .. } => {}
        }
        b.storage
            .world_mut()
            .sync_queries()
            .map_err(PhysicsError3d::NetworkNative)?;
        let w = b.storage.world();
        let tf = w
            .body_transform(id)
            .ok_or(PhysicsError3d::NetworkIdentity)?;
        let (lin, ang) = w.body_velocity(id).ok_or(PhysicsError3d::NetworkIdentity)?;
        let entry = b
            .state
            .bodies
            .get_mut(&e)
            .ok_or(PhysicsError3d::NetworkIdentity)?;
        let mut transform = ecs
            .get_mut::<Transform>(e)
            .ok_or(PhysicsError3d::NetworkIdentity)?;
        let pose = from_bx_pose3(tf);
        pose.write_transform(&mut transform);
        entry.transform_written = Some(transform.last_changed());
        entry.was_awake = w.is_body_awake(id) == Some(true);
        if entry.motion == RigidBodyMode::Dynamic {
            b.state.awake_dynamic.retain(|&other| other != e);
            if entry.was_awake {
                b.state.awake_dynamic.push(e);
            }
        }
        if let Some(mut v) = ecs.get_mut::<Velocity3d>(e) {
            v.linear = from_bx_vec3(lin);
            v.angular = from_bx_vec3(ang);
            entry.last_velocity = Some(*v);
            entry.velocity_written = Some(v.last_changed());
        }
        if let Some(mut sleep) = ecs.get_mut::<crate::Sleeping3d>(e) {
            sleep.sleeping = !entry.was_awake;
            entry.sleeping = Some(*sleep);
            entry.sleeping_written = Some(sleep.last_changed());
        }
        b.state.written.push(e);
        entry.pose.previous = pose;
        entry.pose.current = pose;
        entry.pose.visual = None;
        entry.pose.snap = false;
        entry.pose.character_target = None;
        entry.kinematic_vel = (Vec3::ZERO, Vec3::ZERO);
        entry.pending_kinematic_target = None;
        Ok(outcome)
    }
}
