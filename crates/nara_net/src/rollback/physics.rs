use nara_ecs::{DetectChangesMut, World};

use crate::NetError;

use super::{
    CanonicalDigest, RollbackWorldRunner,
    scope::EntityScope,
    world::{SavedWorld, check_unique_keys},
};

pub(super) fn register(runner: &mut RollbackWorldRunner) {
    runner.register_resource_capture::<nara_physics::PhysicsInterpolationSettings>();
    runner.register_physics_component::<nara_physics::PhysicsInterpolation>();
    #[cfg(feature = "physics-2d")]
    two_d::register(runner);
    #[cfg(feature = "physics-3d")]
    three_d::register(runner);
}

pub(super) fn digest(
    world: &World,
    scope: &EntityScope,
    digest: &mut CanonicalDigest,
) -> Result<(), NetError> {
    #[cfg(feature = "physics-2d")]
    two_d::digest(world, scope, digest)?;
    #[cfg(feature = "physics-3d")]
    three_d::digest(world, scope, digest)?;
    Ok(())
}

pub(super) fn validate_local(world: &World) -> Result<(), NetError> {
    #[cfg(feature = "physics-2d")]
    two_d::validate_local(world)?;
    #[cfg(feature = "physics-3d")]
    three_d::validate_local(world)?;
    Ok(())
}

// The native checkpoint and ECS inputs must be restored as one boundary. Capture physics
// components even if their entity is disabled or hasn't registered with Rapier yet.
macro_rules! capture_components {
    ($runner:ident, $($component:ty),+ $(,)?) => {
        $($runner.register_physics_component::<$component>();)+
    };
}

#[cfg(feature = "physics-2d")]
mod two_d {
    use nara_physics2d::{TilemapColliderCheckpoint2d, prelude::*};

    use super::*;

    pub(super) fn validate_local(world: &World) -> Result<(), NetError> {
        crate::rollback::scope::reject_local_components(
            world,
            &[
                world.component_id::<RigidBody2d>(),
                world.component_id::<Collider2d>(),
                world.component_id::<ColliderShape2d>(),
                world.component_id::<CompoundCollider2d>(),
                world.component_id::<TilemapColliders2d>(),
                world.component_id::<TilemapColliderGrid2d>(),
                world.component_id::<CharacterMotor2d>(),
            ],
            "RollbackLocal entities cannot carry 2D solver or tilemap collider components",
        )
    }

    pub(super) fn register(runner: &mut RollbackWorldRunner) {
        if !runner.app().world().contains_resource::<PhysicsWorld2d>() {
            return;
        }
        runner.support_checkpoint_resource::<PhysicsWorld2d>();
        runner.track_component::<TilemapColliders2d>();
        runner.add_capture(|world, _| {
            let tiles = TilemapColliderCheckpoint2d::capture(world);
            SavedWorld {
                entities: tiles.entities().collect(),
                restore: Box::new(move |world, _| {
                    tiles
                        .restore(world)
                        .map_err(NetError::MissingCheckpointEntity)
                }),
            }
        });
        capture_components!(
            runner,
            TilemapColliderGrid2d,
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
            CharacterState2d,
            TopDownCharacter,
            PlatformerCharacter
        );
        runner.register_marker::<Sensor2d>();
        runner.register_marker::<Ccd2d>();
        runner.register_marker::<Teleport2d>();
        runner.register_resource_capture::<Physics2dConfig>();
        runner.add_capture(|world, _| {
            let checkpoint = world
                .get_resource::<PhysicsWorld2d>()
                .map(PhysicsWorld2d::capture_checkpoint);
            SavedWorld {
                entities: Vec::new(),
                restore: Box::new(move |world, _| {
                    if let Some(checkpoint) = &checkpoint {
                        world.init_resource::<PhysicsWorld2d>();
                        world
                            .resource_mut::<PhysicsWorld2d>()
                            .bypass_change_detection()
                            .restore_checkpoint(checkpoint);
                    } else {
                        world.remove_resource::<PhysicsWorld2d>();
                    }
                    Ok(())
                }),
            }
        });
    }

    pub(super) fn digest(
        world: &World,
        scope: &EntityScope,
        digest: &mut CanonicalDigest,
    ) -> Result<(), NetError> {
        let Some(physics) = world.get_resource::<PhysicsWorld2d>() else {
            return Ok(());
        };
        digest.push_str("physics-2d");
        digest.push_vec2(physics.gravity())?;
        digest.push_f32(physics.pixels_per_meter())?;
        let mut bodies = physics.committed_bodies();
        bodies.retain(|body| scope.ordinal(body.entity).is_some());
        let order = |entity| physics.body_order_key(entity);
        check_unique_keys(bodies.iter().map(|body| order(body.entity)))?;
        let push_body = |digest: &mut CanonicalDigest, entity| {
            let (owner, tile) = order(entity);
            scope.push_entity(digest, owner);
            digest.push_bool(tile.is_some());
            if let Some(tile) = tile {
                digest.push_u64(tile as u64);
            }
        };
        digest.push_u64(bodies.len() as u64);
        for body in bodies {
            push_body(digest, body.entity);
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
        let mut contacts = physics.committed_contacts();
        contacts.retain(|contact| {
            scope.ordinal(contact.a).is_some() && scope.ordinal(contact.b).is_some()
        });
        digest.push_u64(contacts.len() as u64);
        for contact in contacts {
            push_body(digest, contact.a);
            push_body(digest, contact.b);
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
    use nara_physics3d::{AuthoredCollider, prelude::*};
    use nara_scene_data::{
        SpatialDiscontinuity,
        components::{Collider3dSource, MeshCollider3d, ModelScene3dSource},
    };

    use super::*;
    use crate::rollback::digest::entity_order;

    pub(super) fn validate_local(world: &World) -> Result<(), NetError> {
        use crate::rollback::{
            RollbackLocal,
            scope::{entities_with, reject_local_components},
        };

        reject_local_components(
            world,
            &[
                world.component_id::<RigidBody3d>(),
                world.component_id::<Collider3d>(),
                world.component_id::<Collider3dSource>(),
                world.component_id::<MeshCollider3d>(),
                world.component_id::<CompoundCollider3d>(),
                world.component_id::<AuthoredCollider>(),
                world.component_id::<CharacterMotor3d>(),
            ],
            "RollbackLocal entities cannot carry 3D solver components",
        )?;
        if entities_with::<ModelScene3dSource>(world).any(|entity| {
            world.get::<RollbackLocal>(entity).is_some()
                && world
                    .get::<ModelScene3dSource>(entity)
                    .is_some_and(ModelScene3dSource::uses_convex_hull_set)
        }) {
            return Err(NetError::InvalidConfig(
                "RollbackLocal models cannot produce convex-hull colliders",
            ));
        }
        Ok(())
    }

    pub(super) fn register(runner: &mut RollbackWorldRunner) {
        if !runner.app().world().contains_resource::<PhysicsWorld3d>() {
            return;
        }
        runner.support_checkpoint_resource::<PhysicsWorld3d>();
        runner.register_scoped_capture::<SpatialDiscontinuity>(PartialEq::eq);
        runner.register_conditional_component_capture::<ModelScene3dSource>(
            PartialEq::eq,
            ModelScene3dSource::uses_convex_hull_set,
        );
        capture_components!(
            runner,
            Collider3dSource,
            AuthoredCollider,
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
            VehicleWheelState3d,
            CharacterController3d
        );
        runner.register_marker::<Sensor3d>();
        runner.register_marker::<Ccd3d>();
        runner.register_marker::<Teleport3d>();
        runner.register_component_capture::<MeshCollider3d>(|a, b| {
            a.mode == b.mode && std::sync::Arc::ptr_eq(&a.mesh, &b.mesh)
        });
        runner.add_capture(|world, _| {
            let checkpoint = world
                .get_resource::<PhysicsWorld3d>()
                .map(PhysicsWorld3d::capture_checkpoint);
            SavedWorld {
                entities: Vec::new(),
                restore: Box::new(move |world, _| {
                    if let Some(checkpoint) = &checkpoint {
                        world.init_resource::<PhysicsWorld3d>();
                        world
                            .resource_mut::<PhysicsWorld3d>()
                            .bypass_change_detection()
                            .restore_checkpoint(checkpoint);
                    } else {
                        world.remove_resource::<PhysicsWorld3d>();
                    }
                    Ok(())
                }),
            }
        });
    }

    pub(super) fn digest(
        world: &World,
        scope: &EntityScope,
        digest: &mut CanonicalDigest,
    ) -> Result<(), NetError> {
        let Some(physics) = world.get_resource::<PhysicsWorld3d>() else {
            return Ok(());
        };
        digest.push_str("physics-3d");
        digest.push_vec3(physics.gravity())?;
        let mut bodies = physics.committed_bodies();
        bodies.retain(|body| scope.ordinal(body.entity).is_some());
        check_unique_keys(bodies.iter().map(|body| entity_order(world, body.entity)))?;
        digest.push_u64(bodies.len() as u64);
        for body in bodies {
            scope.push_entity(digest, entity_order(world, body.entity));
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
        let mut contacts = physics.committed_contacts();
        contacts.retain(|contact| {
            scope.ordinal(contact.a).is_some() && scope.ordinal(contact.b).is_some()
        });
        digest.push_u64(contacts.len() as u64);
        for contact in contacts {
            scope.push_entity(digest, entity_order(world, contact.a));
            scope.push_entity(digest, entity_order(world, contact.b));
            digest.push_bool(contact.is_sensor);
            digest.push_vec3(contact.point)?;
            digest.push_vec3(contact.normal)?;
            digest.push_f32(contact.penetration)?;
        }
        Ok(())
    }
}
