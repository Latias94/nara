use super::*;
fn rapier_body_snapshot(body: &RigidBody) -> VehicleBodySnapshot {
    let mass = body.mass_properties();
    let inv_i = mass.effective_world_inv_inertia;
    let world_inv_inertia = Mat3::from_cols(
        scene_vector(inv_i * Vector::X),
        scene_vector(inv_i * Vector::Y),
        scene_vector(inv_i * Vector::Z),
    );
    VehicleBodySnapshot {
        pose: PhysicsPose3d::from_native(body.position()),
        is_dynamic: body.is_dynamic(),
        is_sleeping: body.is_sleeping(),
        center_of_mass: scene_vector(body.center_of_mass()),
        linear_velocity: scene_vector(body.linvel()),
        angular_velocity: scene_vector(body.angvel()),
        effective_inv_mass: scene_vector(mass.effective_inv_mass),
        effective_world_inv_inertia: world_inv_inertia,
        user_force: scene_vector(body.user_force()),
        user_torque: scene_vector(body.user_torque()),
        gravity_scale: body.gravity_scale(),
    }
}

impl VehiclePhysicsBackend for RapierWorld3d {
    fn vehicle_entity_order(&self, entity: Entity) -> EntityOrderKey {
        self.entity_order(entity)
    }

    fn vehicle_gravity(&self) -> Vec3 {
        scene_vector(self.native.gravity)
    }

    fn vehicle_supports_mut(&mut self) -> &mut EntityHashMap<Support> {
        &mut self.vehicle_supports
    }

    fn dynamic_chassis_snapshot(&self, entity: Entity) -> Option<VehicleBodySnapshot> {
        let handle = self.body_handle(entity)?;
        let body = self.native.bodies.get(handle)?;
        (body.is_dynamic() && body.is_enabled() && body.mass().is_finite() && body.mass() > 0.0)
            .then(|| rapier_body_snapshot(body))
    }

    fn body_snapshot(&self, entity: Entity) -> Option<VehicleBodySnapshot> {
        let handle = self.body_handle(entity)?;
        let body = self.native.bodies.get(handle)?;
        Some(rapier_body_snapshot(body))
    }

    fn body_velocity_at_contact(&self, entity: Entity, point: Vec3, dt: f32) -> Vec3 {
        let Some(handle) = self.body_handle(entity) else {
            return Vec3::ZERO;
        };
        let Some(body) = self.native.bodies.get(handle) else {
            return Vec3::ZERO;
        };
        let point = native_vector(point);
        let vel = if body.body_type() == RigidBodyType::KinematicPositionBased
            && dt > 0.0
            && dt.is_finite()
        {
            let position = RigidBodyPosition {
                position: *body.position(),
                next_position: *body.next_position(),
            };
            let center = body.local_center_of_mass();
            position
                .interpolate_velocity(dt.recip(), center)
                .velocity_at_point(point, position.position * center)
        } else {
            body.velocity_at_point(point)
        };
        scene_vector(vel)
    }

    fn vehicle_cast_ray(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<RayHit3d>, PhysicsError3d> {
        self.cast_ray_with_predicate(origin, direction, max_distance, filter, |_| true)
    }

    fn vehicle_cast_ray_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<RayHit3d>, PhysicsError3d> {
        self.cast_ray_all(origin, direction, max_distance, filter)
    }

    fn wake_dynamic_body(&mut self, entity: Entity) {
        let Some(handle) = self.body_handle(entity) else {
            return;
        };
        if self
            .native
            .bodies
            .get(handle)
            .is_some_and(|body| body.is_dynamic() && body.is_sleeping())
        {
            self.native.wake_up(handle, true);
        }
    }

    fn apply_vehicle_wrench(
        &mut self,
        entity: Entity,
        force: Vec3,
        torque: Vec3,
    ) -> Option<(Vec3, Vec3)> {
        let handle = self.body_handle(entity)?;
        let body = self.native.bodies.get_mut(handle)?;
        let orig_f = scene_vector(body.user_force());
        let orig_t = scene_vector(body.user_torque());
        if !(orig_f + force).is_finite() || !(orig_t + torque).is_finite() {
            return None;
        }
        body.add_force(native_vector(force), false);
        body.add_torque(native_vector(torque), false);
        Some((orig_f, orig_t))
    }

    fn restore_vehicle_wrench(
        &mut self,
        entity: Entity,
        original_force: Vec3,
        original_torque: Vec3,
    ) {
        let Some(handle) = self.body_handle(entity) else {
            return;
        };
        let Some(body) = self.native.bodies.get_mut(handle) else {
            return;
        };
        let orig_f = native_vector(original_force);
        let orig_t = native_vector(original_torque);
        if body.user_force() != orig_f {
            body.reset_forces(false);
            body.add_force(orig_f, false);
        }
        if body.user_torque() != orig_t {
            body.reset_torques(false);
            body.add_torque(orig_t, false);
        }
    }
}
