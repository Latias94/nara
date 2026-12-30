//! Additional fixed inputs registered alongside the solver. Like the native RBBX import,
//! require matching authored topology in the candidate. Restore mutable input values and
//! verify immutable collider geometry by content without duplicating large assets.

pub(super) mod events;

#[cfg(feature = "baryx-2d")]
use nara_app::FixedBytes;
use nara_physics::{CharacterPosture, CharacterPush};
#[cfg(feature = "baryx-2d")]
use nara_physics2d::{CompoundCollider2d, JointMotor2d, PhysicsDisablePolicy2d};

use crate::{
    NetError,
    rollback::{
        RollbackWorldRunner,
        scope::entities_with,
        topology::{FixedInput, Section, register_input},
    },
};

/// Query live components at audit time. Gameplay can attach transient forces
/// and controllers after registration. The native solver section does not own
/// these ECS values. Games can supply a section keyed by the component type.
pub(crate) fn audit(runner: &RollbackWorldRunner, missing: &mut Vec<&'static str>) {
    let w = runner.app().world();
    macro_rules! require {
        ($($ty:ty),+) => {$(
            let key = std::any::type_name::<$ty>();
            if !runner.portable.contains_key(key) && entities_with::<$ty>(w).next().is_some() { missing.push(key); }
        )+};
    }
    require!(
        nara_physics::PhysicsMaterial,
        nara_physics::PhysicsInterpolation
    );
    #[cfg(feature = "baryx-2d")]
    {
        use nara_physics2d::prelude::*;
        require!(
            ExternalForce2d,
            ExternalForceAtPoint2d,
            ExternalImpulse2d,
            ExternalImpulseAtPoint2d,
            CharacterMotor2d,
            CharacterState2d,
            TopDownCharacter,
            PlatformerCharacter,
            Teleport2d,
            GravityScale2d,
            PhysicsArea2d,
            CollisionGroups2d,
            Damping2d,
            Dominance2d,
            MassProperties2d,
            LockedAxes2d,
            OneWayCollider2d,
            OneWayPassThrough2d,
            Joint2d,
            Sensor2d,
            Ccd2d,
            TilemapColliderGrid2d,
            TilemapColliders2d
        );
    }
    #[cfg(feature = "baryx-3d")]
    {
        use nara_physics3d::prelude::*;
        require!(
            ExternalForce3d,
            ExternalForceAtPoint3d,
            ExternalImpulse3d,
            ExternalImpulseAtPoint3d,
            StepForce3d,
            CharacterMotor3d,
            CharacterState3d,
            CharacterController3d,
            RaycastVehicle3d,
            VehicleInput3d,
            VehicleWheel3d,
            VehicleWheelState3d,
            Teleport3d,
            GravityScale3d,
            PhysicsArea3d,
            CollisionGroups3d,
            Damping3d,
            Dominance3d,
            MassProperties3d,
            LockedAxes3d,
            Joint3d,
            JointMotor3d,
            Sensor3d,
            Ccd3d,
            CompoundCollider3d,
            ColliderOffset3d,
            PhysicsBodyOwner3d
        );
    }
}

pub(super) fn register(runner: &mut RollbackWorldRunner) -> Result<(), NetError> {
    let world = runner.app().world();
    #[cfg(feature = "baryx-2d")]
    let planar = world
        .get_resource::<nara_physics2d::PhysicsWorld2d>()
        .is_some_and(nara_physics2d::PhysicsWorld2d::is_networked_baryx);
    #[cfg(feature = "baryx-3d")]
    let spatial = world
        .get_resource::<nara_physics3d::PhysicsWorld3d>()
        .is_some_and(nara_physics3d::PhysicsWorld3d::is_networked_baryx);
    let active = [
        #[cfg(feature = "baryx-2d")]
        planar,
        #[cfg(feature = "baryx-3d")]
        spatial,
    ];
    if !active.contains(&true) {
        return Ok(());
    }
    register_input::<CharacterPosture>(runner)?;
    register_input::<CharacterPush>(runner)?;
    #[cfg(feature = "baryx-2d")]
    if planar {
        if runner
            .app()
            .has_plugin(nara_physics2d::PHYSICS_2D_PLUGIN_ID)
        {
            runner.register_portable(events::Planar)?;
        }
        runner.register_portable(Section::<nara_physics2d::Velocity2d>::mirror(
            "baryx.velocity-2d.v1",
        ))?;
        register_input::<JointMotor2d>(runner)?;
        register_input::<PhysicsDisablePolicy2d>(runner)?;
        register_input::<CompoundCollider2d>(runner)?;
    }
    #[cfg(feature = "baryx-3d")]
    if spatial {
        if runner
            .app()
            .has_plugin(nara_physics3d::PHYSICS_3D_PLUGIN_ID)
        {
            runner.register_portable(events::Spatial)?;
        }
        runner
            .register_portable(Section::<nara_physics3d::Velocity3d>::mirror(
                "baryx.velocity-3d.v1",
            ))?
            .register_portable(Section::<nara_physics3d::Sleeping3d>::mirror(
                "baryx.sleep-3d.v1",
            ))?;
    }
    Ok(())
}

#[cfg(feature = "baryx-2d")]
fn mismatch() -> NetError {
    NetError::PortableCheckpoint("incompatible fixed input or topology".into())
}

#[cfg(feature = "baryx-2d")]
impl FixedInput for nara_physics2d::Velocity2d {
    type Value = ([f32; 2], f32);
    fn value(&self) -> Result<Self::Value, NetError> {
        Ok((self.linear.to_array(), self.angular))
    }
    fn install(&mut self, (linear, angular): Self::Value) -> Result<(), NetError> {
        self.linear = linear.into();
        self.angular = angular;
        Ok(())
    }
}

#[cfg(feature = "baryx-3d")]
impl FixedInput for nara_physics3d::Velocity3d {
    type Value = ([f32; 3], [f32; 3]);
    fn value(&self) -> Result<Self::Value, NetError> {
        Ok((self.linear.to_array(), self.angular.to_array()))
    }
    fn install(&mut self, (linear, angular): Self::Value) -> Result<(), NetError> {
        self.linear = linear.into();
        self.angular = angular.into();
        Ok(())
    }
}

#[cfg(feature = "baryx-3d")]
impl FixedInput for nara_physics3d::Sleeping3d {
    type Value = (bool, bool);
    fn value(&self) -> Result<Self::Value, NetError> {
        Ok((self.sleeping, self.can_sleep))
    }
    fn install(&mut self, values: Self::Value) -> Result<(), NetError> {
        (self.sleeping, self.can_sleep) = values;
        Ok(())
    }
}

impl FixedInput for CharacterPosture {
    type Value = (f32, f32, Option<f32>, bool, bool);
    fn value(&self) -> Result<Self::Value, NetError> {
        Ok((
            self.standing_height,
            self.crouched_height,
            self.speed,
            self.crouching,
            self.stand_blocked,
        ))
    }
    fn install(&mut self, values: Self::Value) -> Result<(), NetError> {
        (
            self.standing_height,
            self.crouched_height,
            self.speed,
            self.crouching,
            self.stand_blocked,
        ) = values;
        Ok(())
    }
}

impl FixedInput for CharacterPush {
    type Value = (bool, f32, Option<f32>, f32);
    fn value(&self) -> Result<Self::Value, NetError> {
        Ok((
            self.push_dynamic_bodies,
            self.character_mass,
            self.max_push_mass,
            self.push_impulse_scale,
        ))
    }
    fn install(&mut self, values: Self::Value) -> Result<(), NetError> {
        (
            self.push_dynamic_bodies,
            self.character_mass,
            self.max_push_mass,
            self.push_impulse_scale,
        ) = values;
        Ok(())
    }
}

#[cfg(feature = "baryx-2d")]
impl FixedInput for PhysicsDisablePolicy2d {
    type Value = bool;
    fn value(&self) -> Result<bool, NetError> {
        Ok(*self == Self::Sleep)
    }
    fn install(&mut self, sleep: bool) -> Result<(), NetError> {
        *self = if sleep { Self::Sleep } else { Self::Retire };
        Ok(())
    }
}

#[cfg(feature = "baryx-2d")]
impl FixedInput for JointMotor2d {
    type Value = [f32; 5];
    fn value(&self) -> Result<Self::Value, NetError> {
        Ok([
            self.target_pos,
            self.target_vel,
            self.stiffness,
            self.damping,
            self.max_force,
        ])
    }
    fn install(&mut self, values: Self::Value) -> Result<(), NetError> {
        if !values.iter().all(|v| v.is_finite()) {
            return Err(mismatch());
        }
        [
            self.target_pos,
            self.target_vel,
            self.stiffness,
            self.damping,
            self.max_force,
        ] = values;
        Ok(())
    }
}

#[cfg(feature = "baryx-2d")]
impl FixedInput for CompoundCollider2d {
    type Value = [u8; 32];
    fn value(&self) -> Result<Self::Value, NetError> {
        let mut out = FixedBytes::new(&|_| None);
        self.encode_checkpoint(&mut out);
        Ok(*blake3::hash(&out.try_finish()?).as_bytes())
    }
    fn install(&mut self, hash: Self::Value) -> Result<(), NetError> {
        if self.value()? != hash {
            return Err(mismatch());
        }
        Ok(())
    }
}

impl<T: FixedInput> Section<T> {
    // Native import restores the solver and companion. The ECS mirrors must agree before
    // the next dirty pass, or it would misinterpret a stale local pose as a teleport.
    fn mirror(key: &'static str) -> Self {
        Self {
            key,
            include: |world, e, _| {
                let mut matched = false;
                #[cfg(feature = "baryx-2d")]
                {
                    matched |= world
                        .get_resource::<nara_physics2d::PhysicsWorld2d>()
                        .and_then(|p| p.networked_entity_key(e))
                        .is_some();
                }
                #[cfg(feature = "baryx-3d")]
                {
                    matched |= world
                        .get_resource::<nara_physics3d::PhysicsWorld3d>()
                        .and_then(|p| p.networked_entity_key(e))
                        .is_some();
                }
                matched
            },
        }
    }
}
