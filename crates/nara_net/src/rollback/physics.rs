pub(super) mod fields;
mod geometry;
mod participant;
#[cfg(any(feature = "baryx-2d", feature = "baryx-3d"))]
pub(super) mod portable;
pub(super) use geometry::GeometryCache;
use nara_ecs::{DetectChangesMut, World};
use participant::physics_participants;

use crate::NetError;

use super::{CanonicalDigest, RollbackWorldRunner, scope::EntityScope, world::check_unique_keys};

pub(super) fn register(runner: &mut RollbackWorldRunner) -> Result<(), NetError> {
    runner.register_physics_component::<nara_physics::PhysicsMaterial>();
    runner.register_resource_capture::<nara_physics::PhysicsInterpolationSettings>();
    runner.register_physics_component::<nara_physics::PhysicsInterpolation>();
    #[cfg(feature = "physics-2d")]
    two_d::register(runner)?;
    #[cfg(feature = "physics-3d")]
    three_d::register(runner)?;
    #[cfg(any(feature = "baryx-2d", feature = "baryx-3d"))]
    portable::register(runner)?;
    Ok(())
}

pub(super) fn digest(
    world: &World,
    scope: &EntityScope,
    digest: &mut CanonicalDigest,
    cache: &mut GeometryCache,
) -> Result<(), NetError> {
    let settings = world.get_resource::<nara_physics::PhysicsInterpolationSettings>();
    if let Some(s) = settings {
        digest.push_str("physics-interpolation");
        digest.push_u8(s.default_mode as u8);
    }
    #[cfg(feature = "physics-2d")]
    two_d::digest(world, scope, digest, cache)?;
    #[cfg(feature = "physics-3d")]
    three_d::digest(world, scope, digest, cache)?;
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
    use crate::rollback::world::SavedWorld;
    use nara_physics2d::{PhysicsCheckpoint2d, TilemapColliderCheckpoint2d, prelude::*};

    use super::*;

    pub(super) fn validate_local(world: &World) -> Result<(), NetError> {
        crate::rollback::scope::reject_local_components(
            world,
            &[
                world.component_id::<RigidBody2d>(),
                world.component_id::<Collider2d>(),
                world.component_id::<CompoundCollider2d>(),
                world.component_id::<TilemapColliders2d>(),
                world.component_id::<TilemapColliderGrid2d>(),
                world.component_id::<CharacterMotor2d>(),
            ],
            "RollbackLocal entities cannot carry 2D solver or tilemap collider components",
        )
    }

    physics_participants!(
        PhysicsWorld2d,
        PhysicsCheckpoint2d,
        restore_physics_world_2d_with,
        nara_physics2d::PHYSICS_2D_PLUGIN_ID,
        "physics-2d",
        push_vec2,
        "baryx-2d",
        nara_physics2d::NetworkedSnapshot2d
    );

    pub(super) fn register(runner: &mut RollbackWorldRunner) -> Result<(), NetError> {
        if !runner.app().world().contains_resource::<PhysicsWorld2d>() {
            return Ok(());
        }
        register_solver(runner)?;
        if runner
            .app()
            .has_plugin(nara_physics2d::PHYSICS_2D_PLUGIN_ID)
        {
            fields::register_event::<CollisionEvent2d>(runner)?;
            fields::register_event::<SensorEvent2d>(runner)?;
            fields::register_event::<PhysicsAreaEvent2d>(runner)?;
            fields::register_event::<ContactEvent2d>(runner)?;
            fields::register_event::<ContactForceEvent2d>(runner)?;
            fields::register_event::<ImpactEvent2d>(runner)?;
        }
        runner.add_scope_source(|world, related| {
            use crate::rollback::scope::entities_with;
            for e in entities_with::<CharacterMotor2d>(world) {
                let filter = &world.get::<CharacterMotor2d>(e).unwrap().filter;
                related.extend(filter.exclude);
                related.extend(filter.exclude_entities.into_iter().flatten());
            }
            for e in entities_with::<OneWayPassThrough2d>(world) {
                related.extend(
                    &world
                        .get::<OneWayPassThrough2d>(e)
                        .unwrap()
                        .ignored_platforms,
                );
            }
            for e in entities_with::<Joint2d>(world) {
                let joint = world.get::<Joint2d>(e).unwrap();
                related.extend([joint.first, joint.second]);
            }
        });
        runner.track_component::<TilemapColliders2d>();
        fields::register::<TilemapColliders2d>(runner);
        runner.add_capture(|world, _| {
            let tiles = TilemapColliderCheckpoint2d::capture(world);
            SavedWorld::custom(tiles.entities().collect(), move |world| {
                tiles
                    .restore(world)
                    .map_err(NetError::MissingCheckpointEntity)
            })
        });
        capture_components!(
            runner,
            TilemapColliderGrid2d,
            RigidBody2d,
            Collider2d,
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
        Ok(())
    }

    pub(super) fn restore_physics_world_2d_with(
        world: &mut World,
        checkpoint: Option<&PhysicsCheckpoint2d>,
        restore: impl FnOnce(&mut PhysicsWorld2d, &PhysicsCheckpoint2d) -> Result<(), PhysicsError2d>,
    ) -> Result<(), NetError> {
        if let Some(checkpoint) = checkpoint {
            let needs_recreate = world
                .get_resource::<PhysicsWorld2d>()
                .is_none_or(|physics| physics.backend() != checkpoint.backend());
            if needs_recreate {
                let mut rebuilt =
                    PhysicsWorld2d::try_with_backend(checkpoint.backend()).map_err(|_| {
                        NetError::InvalidConfig(
                            "2D physics rollback checkpoint requires an uncompiled backend",
                        )
                    })?;
                restore(&mut rebuilt, checkpoint).map_err(|_| {
                    NetError::InvalidConfig("failed to restore 2D physics checkpoint")
                })?;
                world.insert_resource(rebuilt);
            } else {
                restore(
                    world
                        .resource_mut::<PhysicsWorld2d>()
                        .bypass_change_detection(),
                    checkpoint,
                )
                .map_err(|_| NetError::InvalidConfig("failed to restore 2D physics checkpoint"))?;
            }
        } else {
            world.remove_resource::<PhysicsWorld2d>();
        }
        Ok(())
    }

    pub(super) fn digest(
        world: &World,
        scope: &EntityScope,
        digest: &mut CanonicalDigest,
        cache: &mut GeometryCache,
    ) -> Result<(), NetError> {
        let Some(physics) = world.get_resource::<PhysicsWorld2d>() else {
            return Ok(());
        };
        digest.push_str("physics-2d");
        let config = world.get_resource::<Physics2dConfig>();
        digest.push_bool(config.is_some());
        if let Some(c) = config {
            digest.push_f32(c.pixels_per_meter())?;
        }
        digest.push_f32(physics.pixels_per_meter())?;
        #[cfg(feature = "baryx-2d")]
        if physics.is_networked_baryx() {
            // The participant hashes the native world and companion once, in EntityKey order.
            return Ok(());
        }
        use fields::Field;
        use nara_physics2d::CommittedCollider2d;
        let ordinal = |e| scope.ordinal(e);
        let mut stream = geometry::Stream::new(&ordinal);
        let out = &mut stream.out;
        physics.encode_solver_state(scope.entities(), out);
        for &e in scope.entities() {
            let out = &mut stream.out;
            physics.body_error(e).write(out);
            physics.joint_error(e).write(out);
            physics.committed_joint(e).write(out);
            let collider = physics.committed_collider_spec(e);
            out.flag(collider.is_some());
            if let Some((spec, mass)) = collider {
                let o = out;
                mass.write(o);
                match spec {
                    CommittedCollider2d::Primitive(shape) => {
                        o.tag(0);
                        stream.field(cache, e, shape)?;
                    }
                    CommittedCollider2d::Compound(shape) => {
                        o.tag(1);
                        stream.field(cache, e, shape)?;
                    }
                }
            }
        }
        digest.push_bytes(&stream.finish()?);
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
    use nara_physics3d::{AuthoredCollider, PhysicsCheckpoint3d, prelude::*};
    use nara_scene_data::components::{Collider3dSource, MeshCollider3d, ModelScene3dSource};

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

    physics_participants!(
        PhysicsWorld3d,
        PhysicsCheckpoint3d,
        restore_physics_world_3d_with,
        nara_physics3d::PHYSICS_3D_PLUGIN_ID,
        "physics-3d",
        push_vec3,
        "baryx-3d",
        nara_physics3d::NetworkedSnapshot3d
    );

    pub(super) fn register(runner: &mut RollbackWorldRunner) -> Result<(), NetError> {
        if !runner.app().world().contains_resource::<PhysicsWorld3d>() {
            return Ok(());
        }
        register_solver(runner)?;
        if runner
            .app()
            .has_plugin(nara_physics3d::PHYSICS_3D_PLUGIN_ID)
        {
            fields::register_event::<CollisionEvent3d>(runner)?;
            fields::register_event::<SensorEvent3d>(runner)?;
            fields::register_event::<PhysicsAreaEvent3d>(runner)?;
            fields::register_event::<ContactEvent3d>(runner)?;
            fields::register_event::<ContactForceEvent3d>(runner)?;
            fields::register_event::<ImpactEvent3d>(runner)?;
        }
        runner.add_scope_source(|world, related| {
            use crate::rollback::scope::entities_with;
            for e in entities_with::<CharacterMotor3d>(world) {
                let filter = &world.get::<CharacterMotor3d>(e).unwrap().filter;
                related.extend(filter.exclude);
                related.extend(filter.exclude_entities.into_iter().flatten());
            }
            for e in entities_with::<PhysicsBodyOwner3d>(world) {
                related.push(world.get::<PhysicsBodyOwner3d>(e).unwrap().0);
            }
            for e in entities_with::<CharacterState3d>(world) {
                if let Some(Ok(m)) = world.get::<CharacterState3d>(e).unwrap().movement {
                    related.extend(
                        [m.ground_entity, m.ceiling_entity, m.wall_entity]
                            .into_iter()
                            .flatten(),
                    );
                }
            }
            for e in entities_with::<VehicleWheelState3d>(world) {
                if let Some(hit) = world.get::<VehicleWheelState3d>(e).unwrap().contact {
                    related.push(hit.entity);
                }
            }
            for e in entities_with::<Joint3d>(world) {
                let joint = world.get::<Joint3d>(e).unwrap();
                related.extend([joint.first, joint.second]);
            }
        });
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
        fields::register::<ModelScene3dSource>(runner);
        fields::register::<MeshCollider3d>(runner);
        runner.register_component_capture::<MeshCollider3d>(|a, b| {
            a.mode == b.mode && std::sync::Arc::ptr_eq(&a.mesh, &b.mesh)
        });
        Ok(())
    }

    pub(super) fn restore_physics_world_3d_with(
        world: &mut World,
        checkpoint: Option<&PhysicsCheckpoint3d>,
        restore: impl FnOnce(&mut PhysicsWorld3d, &PhysicsCheckpoint3d) -> Result<(), PhysicsError3d>,
    ) -> Result<(), NetError> {
        if let Some(checkpoint) = checkpoint {
            let needs_recreate = world
                .get_resource::<PhysicsWorld3d>()
                .is_none_or(|physics| physics.backend() != checkpoint.backend());
            if needs_recreate {
                let mut rebuilt =
                    PhysicsWorld3d::try_with_backend(checkpoint.backend()).map_err(|_| {
                        NetError::InvalidConfig(
                            "3D physics rollback checkpoint requires an uncompiled backend",
                        )
                    })?;
                restore(&mut rebuilt, checkpoint).map_err(|_| {
                    NetError::InvalidConfig("failed to restore 3D physics checkpoint")
                })?;
                world.insert_resource(rebuilt);
            } else {
                restore(
                    world
                        .resource_mut::<PhysicsWorld3d>()
                        .bypass_change_detection(),
                    checkpoint,
                )
                .map_err(|_| NetError::InvalidConfig("failed to restore 3D physics checkpoint"))?;
            }
        } else {
            world.remove_resource::<PhysicsWorld3d>();
        }
        Ok(())
    }

    pub(super) fn digest(
        world: &World,
        scope: &EntityScope,
        digest: &mut CanonicalDigest,
        cache: &mut GeometryCache,
    ) -> Result<(), NetError> {
        let Some(physics) = world.get_resource::<PhysicsWorld3d>() else {
            return Ok(());
        };
        digest.push_str("physics-3d");
        #[cfg(feature = "baryx-3d")]
        if physics.is_networked_baryx() {
            return Ok(());
        }
        use fields::Field;
        use nara_physics3d::CommittedCollider3d;
        let ordinal = |e| scope.ordinal(e);
        let mut stream = geometry::Stream::new(&ordinal);
        let out = &mut stream.out;
        physics.encode_solver_state(scope.entities(), out);
        for &e in scope.entities() {
            let out = &mut stream.out;
            physics.body_error(e).write(out);
            physics.joint_error(e).write(out);
            out.option(physics.committed_joint(e), |o, (spec, motor)| {
                spec.write(o);
                motor.write(o);
            });
            let collider = physics.committed_collider_spec(e);
            out.flag(collider.is_some());
            if let Some((spec, mass)) = collider {
                let o = out;
                mass.write(o);
                match spec {
                    CommittedCollider3d::Primitive(shape) => {
                        o.tag(0);
                        stream.field(cache, e, shape)?;
                    }
                    CommittedCollider3d::Compound(shape) => {
                        o.tag(1);
                        stream.field(cache, e, shape)?;
                    }
                }
            }
        }
        digest.push_bytes(&stream.finish()?);
        let mut bodies = physics.committed_bodies();
        bodies.retain(|body| scope.ordinal(body.entity).is_some());
        check_unique_keys(bodies.iter().map(|body| entity_order(world, body.entity)))?;
        digest.push_u64(bodies.len() as u64);
        for body in bodies {
            scope.push_entity(digest, entity_order(world, body.entity));
            digest.push_vec3(body.pose.translation)?;
            crate::rollback::digest::push_rotation(digest, body.pose.rotation)?;
            digest.push_vec3(body.velocity.linear)?;
            digest.push_vec3(body.velocity.angular)?;
            digest.push_bool(body.sleeping);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "physics-2d")]
    #[test]
    fn failed_cross_backend_2d_restore_preserves_original_live_world() {
        use nara_core::Vec2;
        use nara_physics2d::{PhysicsBackend, PhysicsError2d, PhysicsWorld2d};

        let mut world = World::new();
        let mut live = PhysicsWorld2d::try_with_backend(PhysicsBackend::Rapier).unwrap();
        live.set_gravity(Vec2::new(0.0, -42.0)).unwrap();
        world.insert_resource(live);

        if let Ok(other) = PhysicsWorld2d::try_with_backend(PhysicsBackend::Baryx) {
            let other_cp = other.capture_checkpoint();
            let err = two_d::restore_physics_world_2d_with(&mut world, Some(&other_cp), |_, _| {
                Err(PhysicsError2d::BackendMismatch {
                    world: PhysicsBackend::Baryx,
                    checkpoint: PhysicsBackend::Rapier,
                })
            })
            .unwrap_err();
            assert!(matches!(err, NetError::InvalidConfig(_)));

            let intact = world.resource::<PhysicsWorld2d>();
            assert_eq!(intact.backend(), PhysicsBackend::Rapier);
            assert_eq!(intact.gravity(), Vec2::new(0.0, -42.0));
        }

        // Also exercise `needs_recreate` when the resource is absent: a failed restore must not
        // publish an uninitialized PhysicsWorld2d resource.
        let cp = world.resource::<PhysicsWorld2d>().capture_checkpoint();
        let mut empty = World::new();
        let err = two_d::restore_physics_world_2d_with(&mut empty, Some(&cp), |_, _| {
            Err(PhysicsError2d::BackendMismatch {
                world: PhysicsBackend::Rapier,
                checkpoint: PhysicsBackend::Baryx,
            })
        })
        .unwrap_err();
        assert!(matches!(err, NetError::InvalidConfig(_)));
        assert!(empty.get_resource::<PhysicsWorld2d>().is_none());
    }

    #[cfg(feature = "physics-3d")]
    #[test]
    fn failed_cross_backend_3d_restore_preserves_original_live_world() {
        use nara_core::Vec3;
        use nara_physics3d::{PhysicsBackend, PhysicsError3d, PhysicsWorld3d};

        let mut world = World::new();
        let mut live = PhysicsWorld3d::try_with_backend(PhysicsBackend::Rapier).unwrap();
        live.set_gravity(Vec3::new(0.0, -25.0, 0.0)).unwrap();
        world.insert_resource(live);

        if let Ok(other) = PhysicsWorld3d::try_with_backend(PhysicsBackend::Baryx) {
            let other_cp = other.capture_checkpoint();
            let err =
                three_d::restore_physics_world_3d_with(&mut world, Some(&other_cp), |_, _| {
                    Err(PhysicsError3d::CheckpointFailed)
                })
                .unwrap_err();
            assert!(matches!(err, NetError::InvalidConfig(_)));

            let intact = world.resource::<PhysicsWorld3d>();
            assert_eq!(intact.backend(), PhysicsBackend::Rapier);
            assert_eq!(intact.gravity(), Vec3::new(0.0, -25.0, 0.0));
        }

        let cp = world.resource::<PhysicsWorld3d>().capture_checkpoint();
        let mut empty = World::new();
        let err = three_d::restore_physics_world_3d_with(&mut empty, Some(&cp), |_, _| {
            Err(PhysicsError3d::CheckpointFailed)
        })
        .unwrap_err();
        assert!(matches!(err, NetError::InvalidConfig(_)));
        assert!(empty.get_resource::<PhysicsWorld3d>().is_none());
    }
}
