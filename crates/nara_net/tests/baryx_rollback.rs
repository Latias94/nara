#![cfg(any(feature = "baryx-2d", feature = "baryx-3d"))]

use nara_app::{App, FixedEventLog, FixedTime};
use nara_ecs::{Entity, Message, Messages, World};
use nara_input::InputPlugin;
use nara_net::{
    NetError,
    input::QuantizedInputFrame,
    participant::AuthorityDomain,
    portable::{PortableEnvelope, PortableState},
    reelback::wire::SchemaFingerprint,
    reelback_core::{
        BeforeFrame, CheckpointAnchor, EntityKey, PortableCheckpoint, RollbackBackend,
    },
    rollback::{
        NaraSimulation, PortableSetup, RollbackIdentity, RollbackLocal, RollbackWorldRunner,
    },
    schema::{HostManifest, NetMode},
};
use nara_scene_data::spatial::{SpatialPlugin, Transform};
use std::time::Duration;

const DT: Duration = Duration::from_millis(16);
type Simulation = NaraSimulation<QuantizedInputFrame>;

fn key(index: usize) -> EntityKey {
    EntityKey::try_from_raw(42 + index as u64, 7).unwrap()
}

fn event_stream<M: Message + Copy + PartialEq + std::fmt::Debug>(
    world: &mut World,
    install: bool,
    events: Vec<M>,
    pending: Vec<M>,
) {
    let tick = world.resource::<FixedTime>().tick();
    if install {
        FixedEventLog::<M>::install(world, tick, events, pending).unwrap();
    } else {
        assert_eq!(world.resource::<FixedEventLog<M>>().at(tick), events);
        let actual: Vec<_> = world
            .resource::<Messages<M>>()
            .iter_current_update_messages()
            .copied()
            .collect();
        assert_eq!(actual, pending);
    }
}

macro_rules! tests {
    ($plugin:ident, $physics:ident, $rigid:ident, $velocity:ident, $shape:expr, $event:ident, $gravity:expr, $section:literal) => {
        fn runner(reverse: bool) -> (RollbackWorldRunner, [Entity; 2]) {
            let mut app = App::new();
            app.add_plugins((InputPlugin, SpatialPlugin, $plugin::baryx()))
                .unwrap();
            app.insert_resource(FixedTime::new(DT).unwrap()).unwrap();
            let mut physics = $physics::new_networked_baryx(DT.as_secs_f32()).unwrap();
            physics.set_gravity($gravity).unwrap();
            let mut ids = [Entity::PLACEHOLDER; 2];
            for i in if reverse { [1, 0] } else { [0, 1] } {
                let world = app.world_mut().unwrap();
                if reverse {
                    world.spawn((RollbackLocal, Transform::from_xyz(31., 77., 0.)));
                }
                let entity = world
                    .spawn((
                        Transform::from_xyz(i as f32 * 3., 0., 0.),
                        $rigid::Dynamic,
                        $shape,
                        $velocity::default(),
                        nara_physics::CharacterPosture::new(3., 1.),
                    ))
                    .id();
                // Deliberately omit authored UUIDs. The participant must supply stable order.
                physics
                    .register_networked_entity(entity, key(i), 2)
                    .unwrap();
                ids[i] = entity;
            }
            app.insert_resource(physics).unwrap();
            let runner = RollbackWorldRunner::new(app).unwrap();
            let audit = runner.coverage_audit();
            assert!(audit.is_same_world_ready(), "{audit:?}");
            assert!(!audit.missing_portable_participants.contains(&$section));
            (runner, ids)
        }

        fn fixture(reverse: bool) -> (Simulation, [Entity; 2]) {
            let (runner, ids) = runner(reverse);
            (Simulation::new(runner).unwrap(), ids)
        }

        fn all_streams(sim: &mut Simulation, install: bool) -> [Entity; 2] {
            let world = sim.runner_mut().app_mut().world_mut().unwrap();
            let physics = world.resource::<$physics>();
            let ids = [0, 1].map(|i| {
                world
                    .archetypes()
                    .iter()
                    .flat_map(|arch| arch.entities())
                    .map(|row| row.id())
                    .find(|&e| physics.networked_entity_key(e) == Some(key(i)))
                    .unwrap()
            });
            let [a, b] = ids;
            event_stream(
                world,
                install,
                vec![$event::Started { a, b }, $event::Stopped { a, b }],
                vec![$event::Started { a: b, b: a }],
            );
            event_stream(
                world,
                install,
                vec![Sensor::Entered { a, b }],
                vec![Sensor::Exited { a, b }],
            );
            event_stream(
                world,
                install,
                vec![Area::Entered { area: b, body: a }],
                vec![Area::Exited { area: b, body: a }],
            );
            let point = $gravity;
            let normal = point.normalize();
            let contact = Contact {
                a,
                b,
                point,
                normal,
                penetration: 0.25,
                started: true,
            };
            event_stream(
                world,
                install,
                vec![contact],
                vec![Contact {
                    started: false,
                    ..contact
                }],
            );
            let force = Force {
                a,
                b,
                total_force: point,
                total_force_magnitude: 9.,
                max_force_direction: normal,
                max_force_magnitude: 7.,
            };
            event_stream(
                world,
                install,
                vec![force],
                vec![Force {
                    max_force_magnitude: 5.,
                    ..force
                }],
            );
            let impact = impact(a, b);
            event_stream(
                world,
                install,
                vec![
                    impact,
                    Impact {
                        max_normal_impulse: 1.,
                        ..impact
                    },
                ],
                vec![impact],
            );
            ids
        }

        #[test]
        fn portable_event_logs_and_pending_messages_remap_and_continue_in_order() {
            let (mut source, _) = fixture(false);
            let (mut target, _) = fixture(true);
            source.enable_portable(setup()).unwrap();
            target.enable_portable(setup()).unwrap();
            source.step_standalone(BeforeFrame(0), &[]).unwrap();
            source.step_standalone(BeforeFrame(1), &[]).unwrap();
            let original = all_streams(&mut source, true);
            let mut bytes = Vec::new();
            source.encode_checkpoint(&mut bytes).unwrap();
            let before = target.state_digest().unwrap();
            for damage in 0..7 {
                let mut envelope = PortableEnvelope::decode(&bytes, Default::default()).unwrap();
                let (_, section) = envelope
                    .sections
                    .iter_mut()
                    .find(|(id, _)| id == concat!($section, ".events.v1"))
                    .unwrap();
                // The first collision follows the tick and count, with two 17-byte identities.
                match damage {
                    0 => section[0] ^= 1,
                    1 => section[8..12].fill(0xff),
                    2 => section[12] = 0xff,
                    3 => section[12 + 1 + 8] ^= 1, // stale incarnation of the same network ID
                    4 => section[12 + 2 * 17] = 2, // noncanonical transition
                    5 => {
                        section.truncate(section.len() - 1);
                    }
                    _ => section.push(0),
                }
                assert!(
                    target
                        .decode_checkpoint(&envelope.encode(Default::default()).unwrap())
                        .is_err()
                );
                assert_eq!(before, target.state_digest().unwrap());
            }
            assert_eq!(target.decode_checkpoint(&bytes).unwrap(), BeforeFrame(2));
            let [a, b] = all_streams(&mut target, false);
            assert_ne!(original, [a, b]);
            assert_eq!(
                source.state_digest().unwrap(),
                target.state_digest().unwrap()
            );
            for frame in 2..4 {
                source.step_standalone(BeforeFrame(frame), &[]).unwrap();
                target.step_standalone(BeforeFrame(frame), &[]).unwrap();
                assert_eq!(
                    source.state_digest().unwrap(),
                    target.state_digest().unwrap()
                );
                let log = target
                    .runner()
                    .app()
                    .world()
                    .resource::<FixedEventLog<$event>>();
                if frame == 2 {
                    assert_eq!(log.at(3), &[$event::Started { a: b, b: a }]);
                } else {
                    assert!(log.at(4).is_empty());
                }
            }
        }

        #[test]
        fn portable_posture_preserves_sub_ulp_progress_across_instances() {
            fn advance(sim: &mut Simulation, id: Entity, half: f32) -> (f32, u64) {
                let world = sim.runner_mut().app_mut().world_mut().unwrap();
                let mut posture = world.get_mut::<nara_physics::CharacterPosture>(id).unwrap();
                posture.speed = Some(1e-7);
                let step = posture.adjustment(half, 0., 0.1).unwrap();
                posture.commit_adjustment(step, false);
                (step.next_half, posture.snapshot().unwrap().5)
            }
            let (mut source, [a, _]) = fixture(false);
            let (mut target, [b, _]) = fixture(true);
            assert_ne!(a, b);
            source.enable_portable(setup()).unwrap();
            target.enable_portable(setup()).unwrap();
            source.step_standalone(BeforeFrame(0), &[]).unwrap();
            let mut left = advance(&mut source, a, 1.);
            assert_eq!(left.0, 1.);
            assert_ne!(left.1, 0);
            let mut bytes = Vec::new();
            source.encode_checkpoint(&mut bytes).unwrap();
            assert_eq!(target.decode_checkpoint(&bytes).unwrap(), BeforeFrame(1));
            assert_eq!(
                source.runner().canonical_digest().unwrap(),
                target.runner().canonical_digest().unwrap()
            );
            let mut right = left;
            for tick in 1..32 {
                left = advance(&mut source, a, left.0);
                right = advance(&mut target, b, right.0);
                assert_eq!(left, right);
                source.step_standalone(BeforeFrame(tick), &[]).unwrap();
                target.step_standalone(BeforeFrame(tick), &[]).unwrap();
                assert_eq!(
                    source.runner().canonical_digest().unwrap(),
                    target.runner().canonical_digest().unwrap()
                );
            }
            assert!(left.0 > 1.);
        }

        fn setup() -> PortableSetup {
            PortableSetup {
                manifest: HostManifest {
                    mode: NetMode::Arena,
                    fixed_dt_nanos: DT.as_nanos() as u64,
                    seed: 11,
                    input_layout_version: 1,
                    max_seats: 2,
                    schema_fingerprint: SchemaFingerprint([0; 32]),
                    content_digest: [1; 32],
                    ai_nav_digest: [2; 32],
                    dictionary_digest: [3; 32],
                    quantization_version: 1,
                    physics_backend_tag: if $section == "baryx-2d" {
                        HostManifest::PHYSICS_BACKEND_BARYX_2D
                    } else {
                        HostManifest::PHYSICS_BACKEND_BARYX_3D
                    },
                    physics_ppm_2d: if $section == "baryx-2d" { 1. } else { 0. },
                    capacity_3d: Default::default(),
                },
                state: PortableState {
                    match_id: 7,
                    domain: AuthorityDomain::ArenaCommitted,
                    delivered_through: 0,
                    anchor: CheckpointAnchor {
                        basis: Default::default(),
                        running_prefix: [0; 32],
                    },
                    rng: [1; 4],
                    identities: Vec::new(),
                },
                limits: Default::default(),
                factory: Box::new(|_| {
                    // Hydrate the candidate's authored topology in reverse allocation order.
                    let (mut candidate, _) = runner(true);
                    candidate.step(DT, Default::default())?;
                    Ok(candidate)
                }),
            }
        }

        #[test]
        fn portable_candidate_validates_the_native_section_before_publication() {
            let (mut source, _) = fixture(false);
            let (mut target, _) = fixture(true);
            source.enable_portable(setup()).unwrap();
            target.enable_portable(setup()).unwrap();
            source.step_standalone(BeforeFrame(0), &[]).unwrap();
            source.step_standalone(BeforeFrame(1), &[]).unwrap();
            let mut bytes = Vec::new();
            assert_eq!(
                source.encode_checkpoint(&mut bytes).unwrap(),
                BeforeFrame(2)
            );
            let mut broken = PortableEnvelope::decode(&bytes, Default::default()).unwrap();
            let (_, native) = broken
                .sections
                .iter_mut()
                .find(|(id, _)| id == $section)
                .unwrap();
            native[0] ^= 1;
            let before = target.state_digest().unwrap();
            let bad = broken.encode(Default::default()).unwrap();
            assert!(target.decode_checkpoint(&bad).is_err());
            assert_eq!(target.state_digest().unwrap(), before);
            assert_eq!(target.decode_checkpoint(&bytes).unwrap(), BeforeFrame(2));
            assert_eq!(
                source.state_digest().unwrap(),
                target.state_digest().unwrap()
            );
            source.step_standalone(BeforeFrame(2), &[]).unwrap();
            target.step_standalone(BeforeFrame(2), &[]).unwrap();
            assert_eq!(
                source.state_digest().unwrap(),
                target.state_digest().unwrap()
            );
        }

        #[test]
        fn reversed_spawn_order_replays_and_recycles_the_host_slot() {
            let (mut left, ids) = fixture(false);
            let (mut right, _) = fixture(true);
            for frame in 0..2 {
                left.step_standalone(BeforeFrame(frame), &[]).unwrap();
                right.step_standalone(BeforeFrame(frame), &[]).unwrap();
                assert_eq!(left.state_digest().unwrap(), right.state_digest().unwrap());
            }
            let mut slot = None;
            let original = left.state_digest().unwrap();
            left.capture(&mut slot).unwrap();
            let physics = left.runner().app().world().resource::<$physics>();
            let handle = physics.networked_host().unwrap().body_id(key(0)).unwrap();
            left.runner_mut()
                .app_mut()
                .world_mut()
                .unwrap()
                .resource_mut::<$physics>()
                .set_networked_teleport_epoch(ids[0], key(0), 9)
                .unwrap();
            assert_ne!(original, left.state_digest().unwrap());
            left.step_standalone(BeforeFrame(2), &[]).unwrap();
            left.restore(slot.as_ref().unwrap()).unwrap();
            assert_eq!(left.tick().unwrap(), BeforeFrame(2));
            assert_eq!(left.state_digest().unwrap(), original);
            left.step_standalone(BeforeFrame(2), &[]).unwrap();
            right.step_standalone(BeforeFrame(2), &[]).unwrap();
            assert_eq!(left.state_digest().unwrap(), right.state_digest().unwrap());
            left.capture(&mut slot).unwrap();
            left.recycle_slot(&mut slot);
            assert!(slot.is_none());
            let host = left
                .runner()
                .app()
                .world()
                .resource::<$physics>()
                .networked_host()
                .unwrap();
            assert_eq!(host.body_id(key(0)), Some(handle));
            assert!(host.recycled_pool_len() > 0);
        }

        #[test]
        fn host_replacement_fails_preflight_before_the_clock_moves() {
            let (mut sim, _) = fixture(false);
            let mut slot = None;
            sim.capture(&mut slot).unwrap();
            sim.step_standalone(BeforeFrame(0), &[]).unwrap();
            let replacement = $physics::new_networked_baryx(DT.as_secs_f32()).unwrap();
            sim.runner_mut()
                .app_mut()
                .world_mut()
                .unwrap()
                .insert_resource(replacement);
            assert!(matches!(
                sim.restore(slot.as_ref().unwrap()),
                Err(NetError::PhysicsHost(_))
            ));
            assert_eq!(sim.tick().unwrap(), BeforeFrame(1));
            assert!(!sim.is_tainted());
            sim.recycle_slot(&mut slot);
            assert!(slot.is_none());
        }

        #[test]
        fn conflicting_ecs_and_host_incarnations_are_rejected() {
            let (mut sim, [a, _]) = fixture(false);
            let other = EntityKey::try_from_raw(key(0).network_id.get(), 8).unwrap();
            sim.runner_mut()
                .app_mut()
                .world_mut()
                .unwrap()
                .entity_mut(a)
                .insert(RollbackIdentity(other));
            assert!(matches!(
                sim.capture(&mut None),
                Err(NetError::InvalidConfig(_))
            ));
            assert!(matches!(
                sim.state_digest(),
                Err(NetError::InvalidConfig(_))
            ));
        }

        #[test]
        fn both_pending_and_committed_collision_events_affect_the_digest() {
            let (mut left, [a, b]) = fixture(false);
            let (mut right, _) = fixture(true);
            let event = $event::Started { a, b };
            left.runner_mut()
                .app_mut()
                .world_mut()
                .unwrap()
                .resource_mut::<Messages<$event>>()
                .write(event);
            assert_ne!(left.state_digest().unwrap(), right.state_digest().unwrap());
            left.step_standalone(BeforeFrame(0), &[]).unwrap();
            right.step_standalone(BeforeFrame(0), &[]).unwrap();
            let world = left.runner_mut().app_mut().world_mut().unwrap();
            assert_eq!(world.resource::<FixedEventLog<$event>>().at(1), &[event]);
            world.resource_mut::<Messages<$event>>().clear();
            assert_ne!(left.state_digest().unwrap(), right.state_digest().unwrap());
            let mut slot = None;
            left.capture(&mut slot).unwrap();
            left.step_standalone(BeforeFrame(1), &[]).unwrap();
            left.restore(slot.as_ref().unwrap()).unwrap();
            assert_eq!(
                left.runner()
                    .app()
                    .world()
                    .resource::<FixedEventLog<$event>>()
                    .at(1),
                &[event]
            );
            left.recycle_slot(&mut slot);
        }
    };
}

#[cfg(feature = "baryx-2d")]
mod planar {
    use super::*;
    use nara_physics2d::{
        Collider2d, CollisionEvent2d, ContactEvent2d as Contact, ContactForceEvent2d as Force,
        ImpactEvent2d as Impact, Physics2dPlugin, PhysicsAreaEvent2d as Area, PhysicsWorld2d,
        RigidBody2d, SensorEvent2d as Sensor, Velocity2d,
    };
    fn impact(a: Entity, b: Entity) -> Impact {
        Impact {
            a,
            b,
            point: nara_core::Vec2::new(1., 2.),
            normal: nara_core::Vec2::X,
            total_normal_impulse: 3.,
            max_normal_impulse: 2.,
            total_tangent_impulse: 0.5,
        }
    }
    tests!(
        Physics2dPlugin,
        PhysicsWorld2d,
        RigidBody2d,
        Velocity2d,
        Collider2d::circle(0.5),
        CollisionEvent2d,
        nara_core::Vec2::new(0., -9.),
        "baryx-2d"
    );
}

#[cfg(feature = "baryx-3d")]
mod spatial {
    use super::*;
    use nara_physics3d::{
        Collider3d, CollisionEvent3d, ContactEvent3d as Contact, ContactForceEvent3d as Force,
        ImpactEvent3d as Impact, Physics3dPlugin, PhysicsAreaEvent3d as Area, PhysicsWorld3d,
        RigidBody3d, SensorEvent3d as Sensor, Velocity3d,
    };
    fn impact(a: Entity, b: Entity) -> Impact {
        Impact {
            a,
            b,
            point: nara_core::Vec3::new(1., 2., 3.),
            normal: nara_core::Vec3::Z,
            total_normal_impulse: 3.,
            max_normal_impulse: 2.,
            total_tangent_impulse: 0.5,
            tangent_impulse_is_accumulated: true,
        }
    }
    tests!(
        Physics3dPlugin,
        PhysicsWorld3d,
        RigidBody3d,
        Velocity3d,
        Collider3d::sphere(0.5),
        CollisionEvent3d,
        nara_core::Vec3::new(0., -9., 0.),
        "baryx-3d"
    );
}
