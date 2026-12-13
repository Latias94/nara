use nara_ecs::{World, bevy_ecs::world::EntityRef};

use crate::NetError;

use super::{
    CanonicalDigest, RollbackWorldRunner,
    digest::{entity_order, push_entity},
    world::{SavedWorld, check_unique_keys},
};

pub(super) fn register(runner: &mut RollbackWorldRunner) {
    runner.register_resource_capture::<nara_physics::PhysicsInterpolationSettings>();
    runner.register_physics_component::<nara_physics::PhysicsInterpolation>(|_| true);
    #[cfg(feature = "physics-2d")]
    two_d::register(runner);
    #[cfg(feature = "physics-3d")]
    three_d::register(runner);
}

pub(super) fn digest(world: &World, digest: &mut CanonicalDigest) -> Result<(), NetError> {
    #[cfg(feature = "physics-2d")]
    two_d::digest(world, digest)?;
    #[cfg(feature = "physics-3d")]
    three_d::digest(world, digest)?;
    Ok(())
}

// The native checkpoint and ECS inputs must be restored as one boundary. Capture physics
// components even if their entity is disabled or hasn't registered with Rapier yet.
macro_rules! capture_components {
    ($runner:ident, $($component:ty),+ $(,)?) => {
        $($runner.register_physics_component::<$component>(|_| true);)+
    };
}

#[cfg(feature = "physics-2d")]
mod two_d {
    use nara_physics2d::prelude::*;
    use nara_scene_data::spatial::{GlobalTransform2d, Transform2d};

    use super::*;

    pub(super) fn register(runner: &mut RollbackWorldRunner) {
        if !runner.app().world().contains_resource::<PhysicsWorld2d>() {
            return;
        }
        runner.register_physics_component::<Transform2d>(spatial);
        runner.register_physics_component::<GlobalTransform2d>(spatial);
        capture_components!(
            runner,
            RigidBody2d,
            Collider2d,
            ColliderShape2d,
            CompoundCollider2d,
            PhysicsArea2d,
            GravityScale2d,
            Velocity2d,
            ExternalForce2d,
            ExternalForceAtPoint2d,
            ExternalImpulse2d,
            ExternalImpulseAtPoint2d,
            CollisionGroups2d,
            Damping2d,
            Dominance2d,
            MassProperties2d,
            LockedAxes2d,
            PhysicsMaterial2d,
            OneWayCollider2d,
            OneWayPassThrough2d,
            Joint2d,
            CharacterMotor2d,
            CharacterState2d
        );
        runner.register_marker::<Sensor2d>();
        runner.register_marker::<Ccd2d>();
        runner.register_marker::<Teleport2d>();
        runner.register_component_capture::<TopDownCharacter>();
        runner.register_component_capture::<PlatformerCharacter>();
        runner.register_resource_capture::<Physics2dConfig>();
        runner.add_capture(|world| {
            let checkpoint = world
                .get_resource::<PhysicsWorld2d>()
                .map(PhysicsWorld2d::capture_checkpoint);
            SavedWorld {
                entities: Vec::new(),
                restore: Box::new(move |world| {
                    if let Some(checkpoint) = &checkpoint {
                        world.init_resource::<PhysicsWorld2d>();
                        world
                            .resource_mut::<PhysicsWorld2d>()
                            .restore_checkpoint(checkpoint);
                    } else {
                        world.remove_resource::<PhysicsWorld2d>();
                    }
                }),
            }
        });
    }

    fn spatial(row: EntityRef<'_>) -> bool {
        row.contains::<RigidBody2d>()
            || row.contains::<Collider2d>()
            || row.contains::<ColliderShape2d>()
            || row.contains::<CompoundCollider2d>()
            || row.contains::<PhysicsArea2d>()
            || row.contains::<TilemapColliderGrid2d>()
            || row.contains::<nara_ecs::Children>()
    }

    pub(super) fn digest(world: &World, digest: &mut CanonicalDigest) -> Result<(), NetError> {
        digest.push_str("physics-2d");
        let physics = world.get_resource::<PhysicsWorld2d>();
        digest.push_bool(physics.is_some());
        let Some(physics) = physics else {
            return Ok(());
        };
        digest.push_vec2(physics.gravity())?;
        digest.push_f32(physics.pixels_per_meter())?;
        let bodies = physics.committed_bodies();
        check_unique_keys(bodies.iter().map(|body| entity_order(world, body.entity)))?;
        digest.push_u64(bodies.len() as u64);
        for body in bodies {
            push_entity(digest, entity_order(world, body.entity));
            digest.push_vec2(body.pose.translation)?;
            digest.push_f32(body.pose.rotation)?;
            digest.push_vec2(body.velocity.linear)?;
            digest.push_f32(body.velocity.angular)?;
            digest.push_bool(body.sleeping);
            let motor = world.get::<CharacterMotor2d>(body.entity);
            digest.push_bool(motor.is_some());
            if let Some(motor) = motor {
                digest.push_vec2(motor.velocity)?;
            }
            let state = world.get::<CharacterState2d>(body.entity);
            digest.push_bool(state.is_some());
            if let Some(state) = state {
                digest.push_vec2(state.velocity())?;
                digest.push_bool(state.is_grounded());
                if let Some(Ok(movement)) = state.movement {
                    digest.push_bool(true);
                    digest.push_vec2(movement.translation())?;
                } else {
                    digest.push_bool(false);
                }
            }
        }
        let contacts = physics.committed_contacts();
        digest.push_u64(contacts.len() as u64);
        for contact in contacts {
            push_entity(digest, entity_order(world, contact.a));
            push_entity(digest, entity_order(world, contact.b));
            digest.push_bool(contact.is_sensor);
            digest.push_vec2(contact.point)?;
            digest.push_vec2(contact.normal)?;
            digest.push_f32(contact.penetration)?;
        }
        Ok(())
    }
}

#[cfg(feature = "physics-3d")]
mod three_d {
    use nara_physics3d::prelude::*;
    use nara_scene_data::{
        components::MeshCollider3d,
        spatial::{GlobalTransform3d, Transform3d, WorldOriginOffset3d},
    };

    use super::*;

    pub(super) fn register(runner: &mut RollbackWorldRunner) {
        if !runner.app().world().contains_resource::<PhysicsWorld3d>() {
            return;
        }
        runner.register_physics_component::<Transform3d>(spatial);
        runner.register_physics_component::<GlobalTransform3d>(spatial);
        capture_components!(
            runner,
            RigidBody3d,
            Collider3d,
            CompoundCollider3d,
            ColliderOffset3d,
            PhysicsArea3d,
            GravityScale3d,
            Velocity3d,
            ExternalForce3d,
            ExternalForceAtPoint3d,
            ExternalImpulse3d,
            ExternalImpulseAtPoint3d,
            StepForce3d,
            CollisionGroups3d,
            Damping3d,
            Dominance3d,
            MassProperties3d,
            LockedAxes3d,
            PhysicsMaterial3d,
            Sleeping3d,
            Joint3d,
            JointMotor3d,
            CharacterMotor3d,
            CharacterState3d,
            PhysicsBodyOwner3d,
            RaycastVehicle3d,
            VehicleInput3d,
            VehicleWheel3d,
            VehicleWheelState3d
        );
        runner.register_marker::<Sensor3d>();
        runner.register_marker::<Ccd3d>();
        runner.register_marker::<Teleport3d>();
        runner.register_component_capture::<CharacterController3d>();
        runner.register_component_capture::<MeshCollider3d>();
        runner.register_resource_capture::<WorldOriginOffset3d>();
        runner.add_capture(|world| {
            let checkpoint = world
                .get_resource::<PhysicsWorld3d>()
                .map(PhysicsWorld3d::capture_checkpoint);
            SavedWorld {
                entities: Vec::new(),
                restore: Box::new(move |world| {
                    if let Some(checkpoint) = &checkpoint {
                        world.init_resource::<PhysicsWorld3d>();
                        world
                            .resource_mut::<PhysicsWorld3d>()
                            .restore_checkpoint(checkpoint);
                    } else {
                        world.remove_resource::<PhysicsWorld3d>();
                    }
                }),
            }
        });
    }

    fn spatial(row: EntityRef<'_>) -> bool {
        row.contains::<RigidBody3d>()
            || row.contains::<Collider3d>()
            || row.contains::<CompoundCollider3d>()
            || row.contains::<MeshCollider3d>()
            || row.contains::<PhysicsArea3d>()
            || row.contains::<VehicleWheel3d>()
            || row.contains::<nara_ecs::Children>()
    }

    pub(super) fn digest(world: &World, digest: &mut CanonicalDigest) -> Result<(), NetError> {
        digest.push_str("physics-3d");
        let physics = world.get_resource::<PhysicsWorld3d>();
        digest.push_bool(physics.is_some());
        let Some(physics) = physics else {
            return Ok(());
        };
        digest.push_vec3(physics.gravity())?;
        let bodies = physics.committed_bodies();
        check_unique_keys(bodies.iter().map(|body| entity_order(world, body.entity)))?;
        digest.push_u64(bodies.len() as u64);
        for body in bodies {
            push_entity(digest, entity_order(world, body.entity));
            digest.push_vec3(body.pose.translation)?;
            digest.push_quat(body.pose.rotation)?;
            digest.push_vec3(body.velocity.linear)?;
            digest.push_vec3(body.velocity.angular)?;
            digest.push_bool(body.sleeping);
            let motor = world.get::<CharacterMotor3d>(body.entity);
            digest.push_bool(motor.is_some());
            if let Some(motor) = motor {
                digest.push_vec3(motor.velocity)?;
            }
            let state = world.get::<CharacterState3d>(body.entity);
            digest.push_bool(state.is_some());
            if let Some(state) = state {
                digest.push_vec3(state.gravity_velocity())?;
                if let Some(Ok(movement)) = state.movement {
                    digest.push_bool(true);
                    digest.push_vec3(movement.translation)?;
                    digest.push_bool(movement.grounded);
                    digest.push_vec3(movement.ground_carry)?;
                    digest.push_u32(movement.collision_count);
                } else {
                    digest.push_bool(false);
                }
            }
        }
        let contacts = physics.committed_contacts();
        digest.push_u64(contacts.len() as u64);
        for contact in contacts {
            push_entity(digest, entity_order(world, contact.a));
            push_entity(digest, entity_order(world, contact.b));
            digest.push_bool(contact.is_sensor);
            digest.push_vec3(contact.point)?;
            digest.push_vec3(contact.normal)?;
            digest.push_f32(contact.penetration)?;
        }
        Ok(())
    }
}
