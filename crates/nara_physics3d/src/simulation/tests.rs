use std::time::Duration;

use nara_app::App;
#[cfg(feature = "rapier")]
use nara_app::FixedTime;
#[cfg(feature = "rapier")]
use nara_ecs::DetectChanges;
use nara_scene::spatial::{ChildOf, Transform};

use super::*;
#[cfg(feature = "rapier")]
use crate::{
    Ccd3d, Damping3d, GravityScale3d, Joint3d, PhysicsArea3d, PhysicsAreaOverrideMode, Sensor3d,
};
use crate::{ExternalForce3d, Physics3dPlugin, Velocity3d};

const BALL: Collider3d = Collider3d::Sphere { radius: 0.5 };

fn app() -> App {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    app
}

fn tick(app: &mut App) {
    app.step_fixed(Duration::from_millis(50)).unwrap();
}

fn physics(app: &App) -> &PhysicsWorld3d {
    app.world().resource::<PhysicsWorld3d>()
}

#[test]
fn prepared_shapes_match_sphere_queries_and_reuse_overlap_storage() {
    let mut app = app();
    let target = app
        .world_mut()
        .unwrap()
        .spawn((BALL, Transform::from_xyz(4.0, 0.0, 0.0)))
        .id();
    tick(&mut app);
    let physics = physics(&app);
    let shape = crate::PreparedShape3d::new(&BALL).unwrap();
    let filter = crate::PhysicsQueryFilter3d::default();
    let start = crate::PhysicsPose3d::new(Vec3::ZERO, nara_core::Quat::IDENTITY);
    let center = Vec3::X * 4.0;
    let pose = crate::PhysicsPose3d::new(center, nara_core::Quat::IDENTITY);
    let cast = physics
        .sphere_cast(Vec3::ZERO, 0.5, center, filter)
        .unwrap();
    assert_eq!(cast.unwrap().entity, target);
    assert_eq!(
        physics
            .cast_prepared(&shape, start, center, filter)
            .unwrap(),
        cast
    );
    assert!(physics.check_sphere(center, 0.5, filter).unwrap());
    assert_eq!(
        physics.colliders_at_point(center, filter).unwrap(),
        [target]
    );
    let mut hits = Vec::with_capacity(4);
    physics
        .overlap_prepared_into(&shape, pose, filter, &mut hits)
        .unwrap();
    assert_eq!(hits, [target]);
    assert_eq!(physics.overlap_sphere(center, 0.5, filter).unwrap(), hits);
    assert_eq!(
        physics.overlap_box(pose, Vec3::splat(0.5), filter).unwrap(),
        hits
    );
    physics
        .overlap_prepared_into(&shape, start, filter, &mut hits)
        .unwrap();
    assert!(hits.is_empty());
    assert_eq!(hits.capacity(), 4);
}

#[cfg(feature = "rapier")]
#[test]
fn area_exit_restores_native_parameters_without_dirty_body_sync() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let area = world
        .spawn((
            Collider3d::Cuboid {
                half_extents: Vec3::splat(5.0),
            },
            Sensor3d,
            PhysicsArea3d {
                gravity: Some(Vec3::Y * 4.0),
                gravity_mode: PhysicsAreaOverrideMode::Replace,
                linear_damping: Some(10.0),
                angular_damping: Some(8.0),
                ..Default::default()
            },
        ))
        .id();
    let body = world
        .spawn((
            BALL,
            RigidBody3d::Dynamic,
            Transform::default(),
            Velocity3d::default(),
            GravityScale3d(1.75),
            Damping3d {
                linear: 3.25,
                angular: 2.125,
            },
        ))
        .id();
    tick(&mut app);
    assert!(app.world().get::<Velocity3d>(body).unwrap().linear.y > 0.0);
    app.world_mut()
        .unwrap()
        .get_mut::<PhysicsArea3d>(area)
        .unwrap()
        .enabled = false;
    tick(&mut app);

    let physics = physics(&app);
    assert_eq!(physics.bodies_synced_last_tick(), 0);
    let rapier = physics.as_rapier();
    let native = &rapier.native.bodies[rapier.body_handle(body).unwrap()];
    assert_eq!(native.gravity_scale().to_bits(), 1.75_f32.to_bits());
    assert_eq!(native.linear_damping().to_bits(), 3.25_f32.to_bits());
    assert_eq!(native.angular_damping().to_bits(), 2.125_f32.to_bits());
}

#[cfg(feature = "rapier")]
#[test]
fn two_thousand_settled_bodies_do_no_sync_or_writeback_work() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    world.spawn_batch((0..1_000).map(|index| {
        (
            RigidBody3d::Static,
            BALL,
            Transform::from_translation(Vec3::X * (index * 4) as f32),
        )
    }));
    let dynamic: Vec<_> = world
        .spawn_batch((0..1_000).map(|index| {
            (
                RigidBody3d::Dynamic,
                BALL,
                Transform::from_translation(Vec3::X * (index * 4 + 2) as f32),
                Velocity3d::default(),
            )
        }))
        .collect();
    let unrelated: Vec<_> = world
        .spawn_batch((0..2_000).map(|_| Transform::default()))
        .collect();
    tick(&mut app);
    assert_eq!(physics(&app).bodies_synced_last_tick(), 2_000);
    assert_eq!(physics(&app).bodies_written_back_last_tick(), 1_000);
    for _ in 0..20 {
        tick(&mut app);
    }
    assert!(dynamic.iter().all(|&entity| {
        let rapier = physics(&app).as_rapier();
        rapier.native.bodies[rapier.body_handle(entity).unwrap()].is_sleeping()
    }));
    for entity in unrelated {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(entity)
            .unwrap()
            .translation = Vec3::X;
    }
    for _ in 0..8 {
        tick(&mut app);
        assert_eq!(physics(&app).bodies_synced_last_tick(), 0);
        assert_eq!(physics(&app).bodies_written_back_last_tick(), 0);
        assert_eq!(physics(&app).body_rows_scanned_last_tick(), 0);
    }
    println!(
        "2,000 bodies, 8 steady ticks: 0 rows scanned, 0 synchronizations, 0 write-backs per tick."
    );
}

#[cfg(feature = "rapier")]
#[test]
fn custom_disabling_retires_and_restores_the_same_ecs_body() {
    #[derive(nara_ecs::Component)]
    #[component(storage = "SparseSet")]
    struct CustomDisabled;

    let mut app = app();
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<CustomDisabled>();
    let entity = world.spawn((RigidBody3d::Static, BALL)).id();
    tick(&mut app);
    let handle = physics(&app).as_rapier().body_handle(entity).unwrap();
    let collider = physics(&app).as_rapier().bodies[&entity]
        .collider
        .as_ref()
        .unwrap()
        .handle;
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .insert(CustomDisabled);
    tick(&mut app);
    assert!(physics(&app).as_rapier().body_handle(entity).is_none());
    assert!(
        physics(&app)
            .as_rapier()
            .native
            .bodies
            .get(handle)
            .is_none()
    );
    assert!(
        physics(&app)
            .as_rapier()
            .native
            .colliders
            .get(collider)
            .is_none()
    );
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<CustomDisabled>();
    tick(&mut app);
    let restored = physics(&app).as_rapier().body_handle(entity).unwrap();
    assert_ne!(restored, handle);
    assert_eq!(physics(&app).bodies_synced_last_tick(), 1);
    tick(&mut app);
    assert_eq!(physics(&app).bodies_synced_last_tick(), 0);
    assert_eq!(physics(&app).body_rows_scanned_last_tick(), 0);
}

#[test]
fn descendant_poses_follow_moving_reparented_and_detached_branches() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::default()).id();
    let other = world
        .spawn((
            RigidBody3d::Static,
            Transform::from_translation(Vec3::Y * 3.0),
        ))
        .id();
    let branch = world.spawn(ChildOf(parent)).id();
    let child = world
        .spawn((
            BALL,
            RigidBody3d::KinematicPosition,
            ChildOf(branch),
            Transform::from_translation(Vec3::Z),
        ))
        .id();
    tick(&mut app);
    assert_eq!(physics(&app).body_pose(child).unwrap().translation, Vec3::Z);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(parent)
        .unwrap()
        .translation = Vec3::X;
    tick(&mut app);
    assert_eq!(physics(&app).bodies_synced_last_tick(), 1);
    assert_eq!(
        physics(&app).body_pose(child).unwrap().translation,
        Vec3::X + Vec3::Z
    );
    app.world_mut()
        .unwrap()
        .entity_mut(branch)
        .insert(ChildOf(other));
    tick(&mut app);
    assert_eq!(
        physics(&app).body_pose(child).unwrap().translation,
        Vec3::Y * 3.0 + Vec3::Z
    );
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(other)
        .unwrap()
        .translation = Vec3::Y * 4.0;
    tick(&mut app);
    assert_eq!(physics(&app).bodies_synced_last_tick(), 2);
    assert_eq!(
        physics(&app).body_pose(child).unwrap().translation,
        Vec3::Y * 4.0 + Vec3::Z
    );
    app.world_mut()
        .unwrap()
        .entity_mut(branch)
        .remove::<ChildOf>();
    tick(&mut app);
    assert_eq!(physics(&app).body_pose(child).unwrap().translation, Vec3::Z);
}

#[cfg(feature = "rapier")]
#[test]
fn component_removals_retire_only_the_affected_handles() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let body_only = world.spawn((RigidBody3d::Static, BALL)).id();
    let collider_only = world.spawn((RigidBody3d::KinematicPosition, BALL)).id();
    let despawned = world.spawn(BALL).id();
    tick(&mut app);
    let body_handle = physics(&app).as_rapier().body_handle(body_only).unwrap();
    let removed_collider = physics(&app).as_rapier().bodies[&body_only]
        .collider
        .as_ref()
        .unwrap()
        .handle;
    let collider_body_handle = physics(&app)
        .as_rapier()
        .body_handle(collider_only)
        .unwrap();
    let despawned_handle = physics(&app).as_rapier().body_handle(despawned).unwrap();
    let world = app.world_mut().unwrap();
    world.entity_mut(body_only).remove::<Collider3d>();
    world.entity_mut(collider_only).remove::<RigidBody3d>();
    world.despawn(despawned);
    tick(&mut app);
    let state = physics(&app);
    let rapier = state.as_rapier();
    assert_eq!(state.bodies_synced_last_tick(), 2);
    assert_eq!(rapier.body_handle(body_only), Some(body_handle));
    assert!(rapier.native.colliders.get(removed_collider).is_none());
    assert!(rapier.collider_entity(removed_collider).is_none());
    assert_eq!(
        rapier.body_handle(collider_only),
        Some(collider_body_handle)
    );
    assert!(rapier.native.bodies[collider_body_handle].is_fixed());
    assert!(rapier.native.bodies.get(despawned_handle).is_none());
    assert!(rapier.body_handle(despawned).is_none());

    app.world_mut()
        .unwrap()
        .entity_mut(body_only)
        .remove::<RigidBody3d>();
    for _ in 0..3 {
        app.update_with_delta(Duration::ZERO).unwrap();
    }
    tick(&mut app);
    assert!(
        physics(&app)
            .as_rapier()
            .native
            .bodies
            .get(body_handle)
            .is_none()
    );
}

#[cfg(feature = "rapier")]
#[test]
fn falling_asleep_publishes_the_last_pose_and_velocity_once() {
    let mut app = app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            BALL,
            Velocity3d {
                linear: Vec3::X * 0.1,
                angular: Vec3::ZERO,
            },
            Damping3d {
                linear: 1.0,
                angular: 0.0,
            },
        ))
        .id();
    tick(&mut app);
    let handle = physics(&app).as_rapier().body_handle(entity).unwrap();
    let mut awake_ticks = 0;
    for _ in 0..40 {
        let velocity = *app.world().get::<Velocity3d>(entity).unwrap();
        assert!(velocity.linear.x > 0.0);
        tick(&mut app);
        let state = physics(&app);
        assert_eq!(state.bodies_synced_last_tick(), 0);
        assert_eq!(state.bodies_written_back_last_tick(), 1);
        if state.as_rapier().native.bodies[handle].is_sleeping() {
            break;
        }
        awake_ticks += 1;
    }
    assert!(awake_ticks > 0 && physics(&app).as_rapier().native.bodies[handle].is_sleeping());
    assert_eq!(
        *app.world().get::<Velocity3d>(entity).unwrap(),
        Velocity3d::default()
    );
    assert!(
        physics(&app).as_rapier().bodies[&entity]
            .velocity_written
            .is_some()
    );
    let transform = app.world().entity(entity).get_ref::<Transform>().unwrap();
    assert_eq!(
        transform.translation,
        physics(&app).body_pose(entity).unwrap().translation
    );
    let final_tick = transform.last_changed();
    let world = app.world_mut().unwrap();
    let reused_tick = Tick::new(world.read_change_tick().get().wrapping_add(128));
    use nara_ecs::DetectChangesMut;
    world
        .get_mut::<Velocity3d>(entity)
        .unwrap()
        .set_last_changed(reused_tick);
    world
        .resource_mut::<PhysicsWorld3d>()
        .as_rapier_mut()
        .bodies
        .get_mut(&entity)
        .unwrap()
        .velocity_written = Some(reused_tick);
    for _ in 0..4 {
        tick(&mut app);
        assert_eq!(physics(&app).bodies_synced_last_tick(), 0);
        assert_eq!(physics(&app).bodies_written_back_last_tick(), 0);
        assert!(
            physics(&app).as_rapier().bodies[&entity]
                .velocity_written
                .is_none()
        );
        assert!(
            physics(&app).as_rapier().bodies[&entity]
                .transform_written
                .is_none()
        );
        assert_eq!(
            app.world()
                .entity(entity)
                .get_ref::<Transform>()
                .unwrap()
                .last_changed(),
            final_tick
        );
    }
    let world = app.world_mut().unwrap();
    let advance = reused_tick
        .get()
        .wrapping_sub(world.read_change_tick().get());
    assert!(advance < 128);
    for _ in 0..advance {
        world.increment_change_tick();
    }
    let mut velocity = world.get_mut::<Velocity3d>(entity).unwrap();
    velocity.linear = Vec3::X;
    assert_eq!(velocity.last_changed(), reused_tick);
    tick(&mut app);
    assert!(!physics(&app).as_rapier().native.bodies[handle].is_sleeping());
    assert_eq!(physics(&app).bodies_synced_last_tick(), 1);
    assert_eq!(physics(&app).bodies_written_back_last_tick(), 1);
}

#[test]
fn continuous_force_persists_until_removal_without_resync() {
    let mut app = app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            BALL,
            Velocity3d::default(),
            ExternalForce3d {
                force: Vec3::X,
                torque: Vec3::ZERO,
            },
        ))
        .id();
    tick(&mut app);
    let first = app.world().get::<Velocity3d>(entity).unwrap().linear.x;
    assert!(first > 0.0);
    tick(&mut app);
    let second = app.world().get::<Velocity3d>(entity).unwrap().linear.x;
    assert!(second > first);
    assert_eq!(physics(&app).bodies_written_back_last_tick(), 1);
    assert_eq!(physics(&app).bodies_synced_last_tick(), 0);
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<ExternalForce3d>();
    tick(&mut app);
    assert_eq!(physics(&app).bodies_synced_last_tick(), 1);
    assert_eq!(
        app.world().get::<Velocity3d>(entity).unwrap().linear.x,
        second
    );
}

#[cfg(feature = "rapier")]
#[test]
fn dirty_body_creation_is_sorted_across_archetypes_and_repeated_runs() {
    use rapier3d::prelude::RigidBodyHandle;
    fn simulate() -> Vec<(Entity, RigidBodyHandle, PhysicsPose3d)> {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let entities: Vec<_> = (0..12)
            .map(|index| {
                let mut body = world.spawn((
                    RigidBody3d::Dynamic,
                    BALL,
                    Transform::from_translation(Vec3::X * (index * 2) as f32),
                ));
                if index % 2 == 0 {
                    body.insert(Velocity3d {
                        linear: Vec3::Y,
                        angular: Vec3::ZERO,
                    });
                }
                body.id()
            })
            .collect();
        tick(&mut app);
        let result: Vec<_> = entities
            .into_iter()
            .map(|entity| {
                (
                    entity,
                    physics(&app).as_rapier().body_handle(entity).unwrap(),
                    physics(&app).body_pose(entity).unwrap(),
                )
            })
            .collect();
        assert!(
            result
                .windows(2)
                .all(|pair| pair[0].1.into_raw_parts().0 < pair[1].1.into_raw_parts().0)
        );
        result
    }
    assert_eq!(simulate(), simulate());
}

#[cfg(feature = "rapier")]
#[test]
fn joint_handle_allocation_and_reuse_follow_entity_order() {
    use crate::JointKind3d;

    fn simulate(reverse: bool) -> Vec<((u32, u32), (u32, u32))> {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let anchor = world.spawn(RigidBody3d::Static).id();
        let pairs: Vec<_> = (0..8)
            .map(|_| {
                let body = world.spawn(RigidBody3d::Dynamic).id();
                let entity = world.spawn_empty().id();
                (entity, Joint3d::new(anchor, body, JointKind3d::Fixed))
            })
            .collect();
        let indices: Vec<_> = if reverse {
            (0..pairs.len()).rev().collect()
        } else {
            (0..pairs.len()).collect()
        };
        for &index in &indices {
            let (entity, spec) = pairs[index];
            world.entity_mut(entity).insert(spec);
            if index % 2 == 0 {
                world.entity_mut(entity).insert(Transform::default());
            }
        }
        let handles = |app: &App| {
            pairs
                .iter()
                .map(|&(entity, _)| {
                    physics(app)
                        .as_rapier()
                        .joints
                        .handle(entity)
                        .unwrap()
                        .into_raw_parts()
                })
                .collect::<Vec<_>>()
        };
        tick(&mut app);
        let first = handles(&app);
        assert!(first.windows(2).all(|pair| pair[0].0 < pair[1].0));
        for &index in &indices {
            app.world_mut()
                .unwrap()
                .entity_mut(pairs[index].0)
                .remove::<Joint3d>();
        }
        tick(&mut app);
        assert!(
            pairs.iter().all(|&(entity, _)| physics(&app)
                .as_rapier()
                .joints
                .handle(entity)
                .is_none())
        );
        for &index in &indices {
            let (entity, spec) = pairs[index];
            app.world_mut().unwrap().entity_mut(entity).insert(spec);
        }
        tick(&mut app);
        first.into_iter().zip(handles(&app)).collect()
    }

    assert_eq!(simulate(false), simulate(true));
}

#[cfg(feature = "rapier")]
#[test]
fn ccd_tracks_body_type_with_the_marker_retained() {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin::rapier()).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((RigidBody3d::Dynamic, Ccd3d))
        .id();

    for (kind, enabled) in [
        (RigidBody3d::Dynamic, true),
        (RigidBody3d::KinematicPosition, false),
        (RigidBody3d::Dynamic, true),
        (RigidBody3d::Static, false),
        (RigidBody3d::Dynamic, true),
    ] {
        app.world_mut().unwrap().entity_mut(entity).insert(kind);
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld3d>().as_rapier();
        let handle = physics.body_handle(entity).unwrap();
        assert_eq!(physics.native.bodies[handle].is_ccd_enabled(), enabled);
    }
}

#[test]
fn stationary_static_body_requires_no_followup_scan() {
    let mut app = app();
    app.world_mut().unwrap().spawn((RigidBody3d::Static, BALL));
    tick(&mut app);
    tick(&mut app);
    tick(&mut app);
    assert_eq!(physics(&app).body_rows_scanned_last_tick(), 0);
    assert_eq!(physics(&app).bodies_written_back_last_tick(), 0);
}
