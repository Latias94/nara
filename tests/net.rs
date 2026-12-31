#![cfg(feature = "net")]

#[cfg(all(feature = "net-rollback", feature = "nav-2d"))]
use nara::core::Vec2;
#[cfg(all(feature = "net-rollback", any(feature = "nav-2d", feature = "nav-3d")))]
use std::sync::Arc;

#[path = "net/replication.rs"]
mod replication;

#[cfg(all(
    feature = "net-rollback",
    any(feature = "physics-2d", feature = "physics-3d")
))]
#[path = "net/physics.rs"]
mod physics;

#[cfg(all(feature = "net-rollback", feature = "ragdoll"))]
#[path = "net/ragdoll.rs"]
mod ragdoll;

#[cfg(all(feature = "net-rollback", feature = "audio"))]
#[path = "net/audio.rs"]
mod audio;

#[cfg(feature = "net-rollback")]
mod rollback {
    use nara::{
        app::{App, FixedTime},
        ecs::World,
        input::{ActionContext, ActionId, ActionValue, InputPlugin, InputSeatId, RecordedActions},
        net::{
            input::{NaraInputPredictor, QuantizedInputFrame},
            reelback_core::{
                AdvanceOutcome, BeforeFrame, CompletedTick, DesyncPolicy, DeterministicSession,
                InsertInputOutcome, NoopTelemetrySink, ReconcileOutcome, RollbackBackend,
                RollbackConfig,
            },
            rollback::{NaraEffect, NaraSimulation, NaraSnapshot, RollbackWorldRunner},
        },
    };
    use std::time::Duration;

    pub(super) fn pressed(action: &str) -> QuantizedInputFrame {
        let actions = RecordedActions::from_parts(
            [(
                InputSeatId::PRIMARY,
                ActionId::new(action).unwrap(),
                ActionContext::gameplay(),
                ActionValue::pressed(),
            )],
            [],
            [],
        )
        .unwrap();
        QuantizedInputFrame::from_recorded_actions(&actions, false, vec![]).unwrap()
    }

    #[cfg(any(
        feature = "nav-2d",
        feature = "nav-3d",
        feature = "physics-2d",
        feature = "physics-3d",
        feature = "audio"
    ))]
    pub(super) fn actor_identity() -> (
        nara::net::rollback::RollbackIdentity,
        nara::scene::EntityIdentity,
    ) {
        use nara::net::{reelback_core::EntityKey, rollback::RollbackIdentity};
        let id = RollbackIdentity(EntityKey::try_from_raw(7, 1).unwrap());
        (id, id.spatial_identity())
    }

    // The local player submits an empty bundle. The remote player owns the primary seat.
    pub(super) struct Peer {
        session: DeterministicSession<NaraSnapshot, QuantizedInputFrame, NaraEffect>,
        simulation: NaraSimulation<QuantizedInputFrame>,
    }

    impl Peer {
        pub(super) fn new(mut app: App, step: Duration) -> Self {
            app.add_plugins(InputPlugin).unwrap();
            app.insert_resource(FixedTime::new(step).unwrap()).unwrap();
            let mut simulation =
                NaraSimulation::new(RollbackWorldRunner::new(app).unwrap()).unwrap();
            let config = RollbackConfig {
                player_count: 2,
                local_player: 0,
                max_prediction: 8,
                initial_input_delay: 0,
                max_input_delay: 0,
                snapshot_capacity: 16,
                input_capacity: 16,
                settled_log_capacity: 16,
                digest_interval: std::num::NonZeroU32::new(1),
                desync_policy: DesyncPolicy::Halt,
            };
            let mut session =
                DeterministicSession::new(config, QuantizedInputFrame::default()).unwrap();
            assert_eq!(
                session.initialize(&mut simulation, 1).unwrap(),
                BeforeFrame(0)
            );
            Self {
                session,
                simulation,
            }
        }

        pub(super) fn world(&self) -> &World {
            self.simulation.runner().app().world()
        }

        pub(super) fn advance(&mut self, remote: Option<QuantizedInputFrame>) -> [u8; 32] {
            let (frame, _) = self
                .session
                .submit_local_input(QuantizedInputFrame::default())
                .unwrap();
            if let Some(input) = remote {
                self.session.receive_remote_input(1, frame, input).unwrap();
            }
            let outcome = self
                .session
                .execute_advance(
                    &mut self.simulation,
                    &NaraInputPredictor,
                    &mut NoopTelemetrySink,
                )
                .unwrap();
            let AdvanceOutcome::Advanced {
                stepped_frame,
                digest: Some(digest),
                replayed_steps: 0,
                ..
            } = outcome
            else {
                panic!("expected one forward step with a digest, got {outcome:?}");
            };
            assert_eq!(stepped_frame, frame);
            digest
        }

        pub(super) fn correct(
            &mut self,
            frame: BeforeFrame,
            input: QuantizedInputFrame,
            steps: u32,
        ) {
            let generation = self.simulation.restore_generation();
            assert_eq!(
                self.session.receive_remote_input(1, frame, input).unwrap(),
                InsertInputOutcome::Inserted { mispredicted: true }
            );
            assert_eq!(
                self.session
                    .execute_reconcile(
                        &mut self.simulation,
                        &NaraInputPredictor,
                        &mut NoopTelemetrySink
                    )
                    .unwrap(),
                ReconcileOutcome::Replayed {
                    restore_frame: frame,
                    replayed_steps: steps,
                    committed: Some(CompletedTick(frame.get() + u64::from(steps) - 1))
                }
            );
            assert!(self.simulation.restore_generation() > generation);
            assert!(!self.simulation.is_tainted());
        }

        pub(super) fn assert_settled_like(&self, direct: &Self, last: CompletedTick) {
            for peer in [self, direct] {
                assert_eq!(peer.session.frontier().committed(), Some(last));
                assert_eq!(peer.session.current_frame(), BeforeFrame(last.get() + 1));
                assert_eq!(
                    peer.simulation.state_digest().unwrap(),
                    peer.session.settled_log().get(last).unwrap().state_digest
                );
            }
            for index in 0..=last.get() {
                let tick = CompletedTick(index);
                assert_eq!(
                    self.session.settled_log().get(tick).unwrap(),
                    direct.session.settled_log().get(tick).unwrap()
                );
            }
        }
    }

    impl Drop for Peer {
        fn drop(&mut self) {
            self.session.close(&mut self.simulation);
        }
    }

    #[test]
    fn late_action_replaces_the_predicted_digest() {
        use nara::input::FixedActionState;
        let mut direct = Peer::new(App::new(), FixedTime::DEFAULT_TIMESTEP);
        let mut delayed = Peer::new(App::new(), FixedTime::DEFAULT_TIMESTEP);
        let action = pressed("late");
        let expected = direct.advance(Some(action.clone()));
        assert_ne!(delayed.advance(None), expected);
        delayed.correct(BeforeFrame(0), action, 1);
        assert!(
            delayed
                .world()
                .resource::<FixedActionState>()
                .pressed("late")
        );
        delayed.assert_settled_like(&direct, CompletedTick(0));
    }
}

#[cfg(all(feature = "net-rollback", any(feature = "nav-2d", feature = "nav-3d")))]
fn verify_navigation_rollback<A: nara::ecs::Component + Clone>(
    fixture: impl Fn() -> (nara::app::App, nara::ecs::Entity),
    checkpoint_eq: fn(&A, &A) -> bool,
) {
    use nara::{
        net::reelback_core::{BeforeFrame, CompletedTick},
        scene::spatial::Transform,
    };
    use rollback::{Peer, pressed};
    let step = std::time::Duration::from_millis(100);
    let mut direct = Peer::new(fixture().0, step);
    let (app, actor) = fixture();
    let mut delayed = Peer::new(app, step);
    let action = pressed("late");
    direct.advance(Some(action.clone()));
    delayed.advance(None);
    // The unused action changes the fixed input digest, but cannot affect the agent.
    let predicted = delayed.world().get::<A>(actor).unwrap().clone();
    let position = delayed.world().get::<Transform>(actor).unwrap().translation;
    delayed.correct(BeforeFrame(0), action, 1);
    assert!(checkpoint_eq(
        &predicted,
        delayed.world().get::<A>(actor).unwrap()
    ));
    assert_eq!(
        delayed.world().get::<Transform>(actor).unwrap().translation,
        position
    );
    delayed.assert_settled_like(&direct, CompletedTick(0));
}

#[cfg(all(feature = "net-rollback", feature = "nav-2d"))]
#[test]
fn headless_facade_installs_2d_navigation_checkpoints() {
    use nara::{
        app::App,
        asset::AssetPlugin,
        nav::{Nav2dPlugin, NavAgent2d, NavMesh2dAsset, NavMesh2dQuery},
        scene::spatial::Transform,
    };

    verify_navigation_rollback(
        || {
            let mut app = App::new();
            app.add_plugins((AssetPlugin, Nav2dPlugin)).unwrap();
            let mesh = NavMesh2dAsset::new(
                vec![Vec2::ZERO, Vec2::X * 8., Vec2::Y * 8.],
                vec![[0, 1, 2]],
            )
            .unwrap();
            app.insert_resource(NavMesh2dQuery::new(Arc::new(mesh)).unwrap())
                .unwrap();
            let actor = app
                .world_mut()
                .unwrap()
                .spawn((
                    rollback::actor_identity(),
                    Transform::from_xy(1., 1.),
                    NavAgent2d::autonomous(Vec2::new(4., 1.)).with_acceleration(3.),
                ))
                .id();
            (app, actor)
        },
        NavAgent2d::checkpoint_eq,
    );
}

#[cfg(all(feature = "net-rollback", feature = "nav-3d"))]
#[test]
fn headless_facade_installs_3d_navigation_checkpoints() {
    use nara::{
        app::App,
        asset::AssetPlugin,
        core::Vec3,
        nav::{Nav3dPlugin, NavAgent3d, NavMesh3dAsset, NavMesh3dQuery},
        scene::spatial::Transform,
    };

    verify_navigation_rollback(
        || {
            let mut app = App::new();
            app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
            let mesh = NavMesh3dAsset::new(
                vec![Vec3::ZERO, Vec3::X * 8., Vec3::Z * 8.],
                vec![[0, 1, 2]],
            )
            .unwrap();
            app.insert_resource(NavMesh3dQuery::new(Arc::new(mesh)).unwrap())
                .unwrap();
            let actor = app
                .world_mut()
                .unwrap()
                .spawn((
                    rollback::actor_identity(),
                    Transform::from_xyz(1., 0., 1.),
                    NavAgent3d::autonomous(Vec3::new(4., 0., 1.)).with_acceleration(3.),
                ))
                .id();
            (app, actor)
        },
        NavAgent3d::checkpoint_eq,
    );
}
