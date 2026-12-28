use super::{fixture::*, media_clock};
use nara_app::{
    App, EffectivePauseState, MediaPolicy, PauseOwnerId, PausePolicy, PauseReason, PauseReasonSet,
    SessionPauseMode,
};
use nara_input::*;
use nara_net::{
    input::{NaraInputPredictor, QuantizedInputFrame as Frame},
    reelback_core::{
        AdvanceOutcome, CompletedTick, DesyncPolicy, NoopTelemetrySink, RollbackConfig,
        RollbackSession, SessionMode,
    },
    rollback::{NaraEffect, NaraSimulation, NaraSnapshot, RollbackWorldRunner},
};
use nara_platform::{JoinRequest, PlatformEvent, mock::MockFault};
use nara_test_support::{nara_input, nara_net, nara_platform};
use std::time::Duration;

const LOCAL: InputSeatId = InputSeatId::PRIMARY;
pub const DESCRIPTOR: &str = "private-arena-join-descriptor";

// Run the remote peer on an independent rollback timeline, feeding it the
// actual per-seat samples produced at each local fixed boundary.
struct Peer {
    sim: NaraSimulation<Frame>,
    session: RollbackSession<NaraSnapshot, Frame, NaraEffect>,
}
impl Peer {
    fn new() -> Self {
        let mut app = App::new();
        app.add_plugin(InputPlugin).unwrap();
        let mut sim = NaraSimulation::new(RollbackWorldRunner::new(app).unwrap()).unwrap();
        let mut session = RollbackSession::new(
            RollbackConfig {
                mode: SessionMode::DeterministicRollback,
                player_count: 2,
                local_player: 0,
                max_prediction: 8,
                initial_input_delay: 0,
                max_input_delay: 0,
                snapshot_capacity: 16,
                input_capacity: 16,
                settled_log_capacity: 16,
                digest_interval: 1,
                match_seed: 742,
                desync_policy: DesyncPolicy::Halt,
            },
            Frame::default(),
        )
        .unwrap();
        session.initialize_from_host(&mut sim).unwrap();
        Self { sim, session }
    }
    fn settle(&mut self, input: &FixedActionState, index: u64) {
        let actions = input.snapshot();
        let encode =
            |seat| Frame::from_recorded_actions(&actions.for_seat(seat), false, vec![]).unwrap();
        let local = encode(LOCAL);
        assert!(local.held.is_empty() && local.edges.is_empty());
        let remote = encode(REMOTE);
        assert_eq!(remote.held.len(), 1);
        let (frame, _) = self.session.submit_local_input(local).unwrap();
        self.session
            .try_receive_remote_input(1, frame, remote)
            .unwrap();
        assert!(matches!(
            self.session
                .execute_advance_effectful(
                    &mut self.sim,
                    &NaraInputPredictor,
                    &mut NoopTelemetrySink
                )
                .unwrap(),
            AdvanceOutcome::Advanced { .. }
        ));
        assert_eq!(
            self.session.frontier().committed,
            Some(CompletedTick(index))
        );
        let peer = self
            .sim
            .runner()
            .app()
            .world()
            .resource::<FixedActionState>();
        assert!(peer.for_seat(REMOTE).pressed("attack"));
        neutral(peer);
    }
}
fn neutral(input: &FixedActionState) {
    let seat = input.for_seat(LOCAL);
    assert!(
        !seat.pressed("attack") && !seat.just_pressed("attack") && !seat.just_released("attack")
    );
}
fn edge(game: &mut Game, seat: InputSeatId, phase: ButtonTransitionPhase) {
    game.world(|world| {
        world
            .write_message(InputEdge::new(
                InputWindowId::PRIMARY,
                seat,
                InputEdgeKind::Key {
                    key: KeyCode::Space,
                    phase,
                },
            ))
            .unwrap();
    });
}
pub fn overlay(game: &mut Game, active: bool) {
    game.sdk.inject(if active {
        MockFault::OverlayOpened
    } else {
        MockFault::OverlayClosed
    });
    let ingress = game.pump();
    assert_eq!(ingress.overlays.active(), active);
    game.world(|world| {
        world.resource_mut::<PauseReasonSet>().set(
            PauseReason::PlatformOverlay,
            PauseOwnerId(2),
            ingress.overlays.active(),
        )
    });
}

pub fn interrupt(game: &mut Game) {
    use ButtonTransitionPhase::{Pressed, Released};
    let multiplayer =
        game.runtime.world().resource::<PausePolicy>().mode == SessionPauseMode::MultiplayerKeepSim;
    let mut peer = multiplayer.then(Peer::new);
    let token = game.world(|world| {
        world
            .resource_mut::<PauseReasonSet>()
            .acquire(PauseReason::UserMenu, PauseOwnerId(1));
        world
            .resource_mut::<ActionMaps>()
            .push_context(
                InputContextLayer::new(ActionContext::navigation(), 300, ModalPolicy::BlockLower)
                    .for_seat(LOCAL),
            )
            .unwrap()
    });
    overlay(game, true);
    let reasons = game.runtime.world().resource::<PauseReasonSet>();
    assert!(
        reasons.contains(PauseReason::PlatformOverlay) && reasons.contains(PauseReason::UserMenu)
    );
    let tick = game.tick();
    let pts = game.clock.position;
    let polls = game.platform.stats().polls;
    edge(game, REMOTE, Pressed);
    for i in 0..120 {
        game.sdk.inject(MockFault::InviteReceived(JoinRequest {
            provider: STORE.into(),
            lobby: format!("arena-{i}"),
            join_descriptor: DESCRIPTOR.as_bytes().to_vec(),
        }));
        let mut ingress = game.pump();
        let Some(PlatformEvent::JoinRequested(invite)) = ingress.drain().next() else {
            panic!("callback missing during overlay")
        };
        assert_eq!(invite.lobby, format!("arena-{i}"));
        assert_eq!(invite.join_descriptor, DESCRIPTOR.as_bytes());
        edge(game, LOCAL, if i % 2 == 0 { Pressed } else { Released });
        game.runtime.drive(STEP).unwrap();
        let state = game.runtime.world().resource::<EffectivePauseState>();
        assert!(state.block_input);
        assert_eq!(state.simulation_paused, !multiplayer);
        assert_eq!(
            state.media,
            if multiplayer {
                MediaPolicy::Duck
            } else {
                MediaPolicy::Pause
            }
        );
        let media = state.media;
        let input = game.runtime.world().resource::<FixedActionState>();
        neutral(input);
        if let Some(peer) = &mut peer {
            peer.settle(input, i);
        }
        assert_eq!(game.tick(), tick + if multiplayer { i + 1 } else { 0 });
        media_clock::advance(game, media);
        if !multiplayer {
            assert_eq!(game.clock.position, pts);
        }
    }
    assert_eq!(game.platform.stats().polls - polls, 120);
    assert_eq!(game.clock.position > pts, multiplayer);
    overlay(game, false);
    game.runtime.drive(STEP).unwrap();
    let reasons = game.runtime.world().resource::<PauseReasonSet>();
    assert!(
        reasons.contains(PauseReason::UserMenu) && !reasons.contains(PauseReason::PlatformOverlay)
    );
    assert!(
        game.runtime
            .world()
            .resource::<EffectivePauseState>()
            .block_input
    );
    assert_eq!(game.tick(), tick + if multiplayer { 121 } else { 0 });
    game.world(|world| {
        assert!(
            world
                .resource_mut::<PauseReasonSet>()
                .release(PauseReason::UserMenu, PauseOwnerId(1))
        );
        assert!(world.resource_mut::<ActionMaps>().pop_context(token));
    });
    let before = game.tick();
    game.runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(game.tick(), before);
    assert!(
        !game
            .runtime
            .world()
            .resource::<EffectivePauseState>()
            .block_input
    );
    game.runtime.drive(STEP).unwrap();
    assert_eq!(game.tick(), before + 1);
    neutral(game.runtime.world().resource());
    media_clock::advance(game, MediaPolicy::Keep);
    assert!(game.clock.position > pts);
    edge(game, LOCAL, Pressed);
    game.runtime.drive(STEP).unwrap();
    assert!(
        game.runtime
            .world()
            .resource::<FixedActionState>()
            .just_pressed("attack")
    );
}

#[test]
fn sdk_and_remote_seat_survive_nested_pause() {
    for mode in [
        SessionPauseMode::SinglePlayer,
        SessionPauseMode::MultiplayerKeepSim,
    ] {
        let mut game = Game::new(mode);
        media_clock::start(&mut game);
        interrupt(&mut game);
    }
}
