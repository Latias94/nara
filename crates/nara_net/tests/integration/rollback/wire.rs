//! End-to-end Mode A tests. Only the room polls the transport. The tap observes
//! wire delivery without owning an input queue or a simulation snapshot.
use nara_app::{App, CoreStage, FixedTime};
use nara_ecs::{Res, ResMut, Resource};
use nara_input::{
    ActionContext, ActionEdge, ActionId, ActionPhase, ActionState, ActionValue, AxisValue,
    FixedActionState, InputPlugin, InputSeatId, RecordedActions, VirtualActionPulse,
};
use nara_net::{
    NetError,
    input::{
        MODE_A_INPUT_HEADER_BYTES, NaraInputPredictor, NetworkInput,
        QUANTIZED_INPUT_LAYOUT_VERSION, QuantizedInputFrame as Input,
    },
    reelback::{
        simnet::{LinkProfile, SimDriver, SimNetwork},
        wire::SchemaTable,
    },
    reelback_core::*,
    rollback::{NaraSimulation, RollbackWorldRunner},
    rooms::ArenaHost,
    schema::{HostManifest, NetMode},
};
use reelback_core::wire_tags::{
    WIRE_TAG_ARENA_ACK_PING, WIRE_TAG_ARENA_CLOCK_SYNC, WIRE_TAG_ARENA_DIGEST,
    WIRE_TAG_ARENA_INPUT_ACK, WIRE_TAG_ARENA_INPUT_BUNDLE,
};
use std::{cell::RefCell, rc::Rc, time::Duration};

const LOCAL: InputSeatId = InputSeatId::PRIMARY;
const REMOTE: InputSeatId = InputSeatId::new(1);
const STEP: Duration = Duration::from_millis(16);
const MTU: usize = 1200;
const CLEAN: LinkProfile = LinkProfile {
    one_way_latency_us: 0,
    jitter_us: 0,
    ..LinkProfile::lan()
};
type Simulation = NaraSimulation<Input>;

fn manifest() -> HostManifest {
    HostManifest {
        mode: NetMode::Arena,
        fixed_dt_nanos: STEP.as_nanos() as u64,
        seed: 7,
        input_layout_version: QUANTIZED_INPUT_LAYOUT_VERSION,
        max_seats: 2,
        schema_fingerprint: SchemaTable::new().fingerprint(),
        content_digest: [0; 32],
        ai_nav_digest: [0; 32],
        dictionary_digest: [0; 32],
        quantization_version: 1,
        physics_backend_tag: HostManifest::PHYSICS_BACKEND_NONE,
        physics_ppm_2d: 0.,
        capacity_3d: Default::default(),
    }
}

fn config() -> RollbackConfig {
    RollbackConfig {
        player_count: 2,
        local_player: 0,
        max_prediction: 12,
        max_input_delay: 2,
        initial_input_delay: 0,
        snapshot_capacity: 13,
        input_capacity: 32,
        settled_log_capacity: 64,
        digest_interval: std::num::NonZeroU32::new(1),
        desync_policy: DesyncPolicy::Halt,
    }
}

#[derive(Resource, Default, Clone, PartialEq)]
struct Gameplay {
    moves: u32,
    pulses: u32,
    jumps: u32,
}

fn simulation() -> Simulation {
    let mut app = App::new();
    app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
    app.add_plugins(InputPlugin)
        .unwrap()
        .init_resource::<Gameplay>()
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            |actions: Res<FixedActionState>, mut game: ResMut<Gameplay>| {
                game.moves += u32::from(actions.for_seat(REMOTE).pressed("move"));
                game.pulses += u32::from(actions.just_pressed("pulse"));
                game.jumps += u32::from(actions.for_seat(REMOTE).just_pressed("jump"));
            },
        )
        .unwrap();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner
        .register_resource::<Gameplay>("test.wire.gameplay", |game, digest| {
            digest.push_u32(game.moves);
            digest.push_u32(game.pulses);
            digest.push_u32(game.jumps);
            Ok(())
        })
        .unwrap();
    Simulation::new(runner).unwrap()
}

fn held(seat: InputSeatId, action: &str) -> Input {
    let actions = RecordedActions::from_parts(
        [(
            seat,
            ActionId::new(action).unwrap(),
            ActionContext::gameplay(),
            ActionValue::pressed(),
        )],
        [],
        [],
    )
    .unwrap();
    Input::from_recorded_actions(&actions, false, vec![]).unwrap()
}

fn sized_input(min_bytes: usize) -> Input {
    let mut input = Input::default();
    for i in 0..128 {
        input
            .held
            .extend(held(LOCAL, &format!("action_{i:024}")).held);
        if wire_size(&input) >= min_bytes {
            return input;
        }
    }
    panic!("input fixture too small");
}

fn wire_size(input: &Input) -> usize {
    MODE_A_INPUT_HEADER_BYTES + input.validate_mtu(usize::MAX, false).unwrap().len()
}

// The first record starts at byte 7. Check every length prefix and decode each
// complete frame so a truncated retransmission cannot satisfy the assertions.
fn records(packet: &[u8]) -> Vec<(BeforeFrame, Input)> {
    assert_eq!(packet[0], WIRE_TAG_ARENA_INPUT_BUNDLE);
    let mut rest = &packet[7..];
    let mut records = Vec::new();
    for _ in 0..packet[6] {
        let frame = BeforeFrame(u64::from_le_bytes(rest[..8].try_into().unwrap()));
        let len = usize::from(u16::from_le_bytes(rest[8..10].try_into().unwrap()));
        let (data, next) = rest[10..].split_at(len);
        records.push((frame, Input::decode_input(data).unwrap()));
        rest = next;
    }
    assert!(rest.is_empty());
    records
}

#[derive(Default)]
struct Trace {
    sent: Vec<Vec<u8>>,
    received: Vec<Vec<u8>>,
    ack: Option<BeforeFrame>,
    ack_len: usize,
    acks_sent: usize,
    prefixes: Vec<(CompletedTick, [u8; 32])>,
    drop_next_bundle: bool,
    authenticated_peer: Option<PeerId>,
    reverse: bool,
    latest_only: bool,
    #[cfg(all(feature = "udp", not(target_family = "wasm")))]
    rtt: Option<u64>,
}

struct Tap {
    inner: Box<dyn TransportDriver>,
    trace: Rc<RefCell<Trace>>,
}

impl TransportDriver for Tap {
    fn poll(
        &mut self,
        now: Timestamp,
        events: &mut Vec<TransportEvent>,
        budget: PollBudget,
    ) -> PollOutcome {
        let mut incoming = vec![];
        let result = self.inner.poll(now, &mut incoming, budget);
        let mut trace = self.trace.borrow_mut();
        if trace.reverse {
            incoming.reverse();
        }
        let mut delivered = false;
        for mut event in incoming {
            // SimNet does not authenticate endpoints. Model the transport's authenticated
            // identity independently from the short-lived session id.
            if let TransportEvent::Connected { peer_id, .. } = &mut event
                && trace.authenticated_peer.is_some()
            {
                *peer_id = trace.authenticated_peer;
            }
            if let TransportEvent::Message(m) = &event
                && m.lane == Lane::UnreliableFast
            {
                #[cfg(all(feature = "udp", not(target_family = "wasm")))]
                {
                    trace.rtt = self
                        .inner
                        .telemetry(m.session, now)
                        .and_then(|stats| stats.smoothed_rtt_us);
                }
                let bytes = &m.payload;
                match bytes[0] {
                    WIRE_TAG_ARENA_INPUT_BUNDLE => {
                        if trace.latest_only && delivered {
                            continue;
                        }
                        delivered = true;
                        trace.received.push(bytes.to_vec());
                    }
                    WIRE_TAG_ARENA_INPUT_ACK => {
                        let FastAckMessage::InputAck {
                            contiguous_through, ..
                        } = FastAckMessage::decode(&bytes[10..]).unwrap()
                        else {
                            panic!("expected input ACK")
                        };
                        trace.ack = trace.ack.max(contiguous_through);
                        trace.ack_len = bytes.len();
                    }
                    WIRE_TAG_ARENA_DIGEST => {
                        let tick =
                            CompletedTick(u64::from_le_bytes(bytes[2..10].try_into().unwrap()));
                        trace.prefixes.push((tick, bytes[18..].try_into().unwrap()));
                    }
                    WIRE_TAG_ARENA_ACK_PING => assert_eq!(bytes.len(), 6),
                    WIRE_TAG_ARENA_CLOCK_SYNC => assert_eq!(bytes.len(), 42),
                    tag => panic!("unexpected arena tag {tag:#x}"),
                }
            }
            events.push(event);
        }
        result
    }
    fn try_send(
        &mut self,
        session: SessionId,
        message: OutboundMessage,
        now: Timestamp,
    ) -> Result<(), RejectedMessage> {
        if message.payload.first() == Some(&WIRE_TAG_ARENA_INPUT_ACK) {
            self.trace.borrow_mut().acks_sent += 1;
        }
        if message.payload.first() == Some(&WIRE_TAG_ARENA_INPUT_BUNDLE) {
            assert_eq!(message.lane, Lane::UnreliableFast);
            assert!(
                message.payload.len()
                    <= self.payload_limits(session).unwrap().max_unreliable_payload
            );
            let mut trace = self.trace.borrow_mut();
            trace.sent.push(message.payload.to_vec());
            if std::mem::take(&mut trace.drop_next_bundle) {
                return Ok(());
            }
        }
        self.inner.try_send(session, message, now)
    }
    fn capabilities(&self, s: SessionId) -> Option<TransportCapabilities> {
        self.inner.capabilities(s)
    }
    fn payload_limits(&self, s: SessionId) -> Option<PayloadLimits> {
        self.inner.payload_limits(s)
    }
    fn telemetry(&self, s: SessionId, now: Timestamp) -> Option<TransportTelemetry> {
        self.inner.telemetry(s, now)
    }
    fn flush(&mut self, t: Timestamp) {
        self.inner.flush(t);
    }
    fn disconnect(&mut self, s: SessionId, r: DisconnectReason) {
        self.inner.disconnect(s, r);
    }
}

struct Peer {
    host: ArenaHost<Simulation, Input, Tap, NaraInputPredictor>,
    trace: Rc<RefCell<Trace>>,
    session_id: Option<SessionId>,
    desync: Option<DesyncReport>,
    inserted: Vec<BeforeFrame>,
}
impl Peer {
    fn new(driver: impl TransportDriver + 'static, player: usize, mut cfg: RollbackConfig) -> Self {
        cfg.local_player = player;
        let trace = Rc::default();
        let tap = Tap {
            inner: Box::new(driver),
            trace: Rc::clone(&trace),
        };
        let host = ArenaHost::new(
            simulation(),
            tap,
            NaraInputPredictor,
            Input::default(),
            cfg,
            manifest(),
            MTU,
        )
        .unwrap();
        Self {
            host,
            trace,
            session_id: None,
            desync: None,
            inserted: vec![],
        }
    }
    fn poll(&mut self, now: Timestamp) {
        let poll = self.host.poll(now, PollBudget::default());
        for event in poll.events {
            match event {
                ArenaRoomEvent::PeerConnected { session_id, .. } => {
                    let remote = 1 - self.host.session().config().local_player;
                    self.host
                        .bind_peer_player(session_id, remote, &manifest())
                        .unwrap();
                    self.session_id = Some(session_id);
                }
                ArenaRoomEvent::RemoteInputReceived { frame, .. } => self.inserted.push(frame),
                ArenaRoomEvent::DesyncDetected(report) => {
                    assert!(self.desync.replace(report).is_none());
                }
                other => panic!("unexpected arena event {other:?}"),
            }
        }
    }
    fn advance(&mut self, input: Input, now: Timestamp) {
        let frame = self.host.session().current_frame();
        let outcome = self.host.advance(input, now).unwrap();
        assert!(
            matches!(outcome, AdvanceOutcome::Advanced { stepped_frame, .. } if stepped_frame == frame),
            "{outcome:?}"
        );
    }
    fn app(&self) -> &App {
        self.host.simulation().unwrap().runner().app()
    }
    fn fixed(&self) -> &FixedActionState {
        self.app().world().resource()
    }
    fn settled(&self, frame: u64) -> &SettledPrefixEntry {
        self.host
            .session()
            .settled_log()
            .get(CompletedTick(frame))
            .unwrap()
    }
    fn ack(&self) -> Option<BeforeFrame> {
        self.trace.borrow().ack
    }
    fn assert_verified(&self, frame: u64) {
        let entry = self.settled(frame);
        assert!(self.host.session().frontier().committed() >= Some(entry.tick));
        assert!(self.ack() >= Some(BeforeFrame(frame)));
        assert!(
            self.trace
                .borrow()
                .prefixes
                .contains(&(entry.tick, entry.cumulative_prefix))
        );
        assert!(self.desync.is_none());
        assert_eq!(self.host.session().status(), SessionStatus::Running);
    }
}

struct Pair {
    net: SimNetwork,
    a: SimDriver,
    b: SimDriver,
    left: Peer,
    right: Peer,
    now: Timestamp,
}
impl Pair {
    fn new(seed: u64, profile: LinkProfile, config: RollbackConfig) -> Self {
        let net = SimNetwork::new(seed);
        let a = net.create_endpoint();
        let b = net.create_endpoint();
        net.try_connect_pair(&a, &b, profile, profile).unwrap();
        let mut pair = Self {
            net,
            left: Peer::new(a.clone(), 0, config),
            right: Peer::new(b.clone(), 1, config),
            a,
            b,
            now: Timestamp(0),
        };
        pair.left.trace.borrow_mut().authenticated_peer = Some(PeerId(2));
        pair.right.trace.borrow_mut().authenticated_peer = Some(PeerId(1));
        pair.pump(1);
        pair
    }
    fn clean() -> Self {
        Self::new(31, CLEAN, config())
    }
    fn pump(&mut self, millis: usize) {
        for _ in 0..millis {
            self.now = self.now.saturating_add_micros(1000);
            self.left.poll(self.now);
            self.right.poll(self.now);
        }
    }
    fn step(&mut self, left: Input, right: Input) {
        self.left.advance(left, self.now);
        self.right.advance(right, self.now);
        self.pump(2);
    }
    fn mtu(&self, bytes: usize) {
        self.net
            .set_max_unreliable_payload(&self.a, self.left.session_id.unwrap(), bytes)
            .unwrap();
    }

    fn reject_oversize(&mut self, input: Input, limit: usize) {
        let size = wire_size(&input);
        assert!(size > limit);
        let error = self.left.host.advance(input, self.now).unwrap_err();
        let NetError::MtuExceeded {
            encoded_bytes,
            usable_mtu,
        } = error
        else {
            panic!("unexpected admission error {error:?}");
        };
        assert_eq!(encoded_bytes + MODE_A_INPUT_HEADER_BYTES, size);
        assert_eq!(usable_mtu, limit);
    }
}

// A direct backend has no prediction history. Feed it the same quantized bundles
// and compare against each sampled, settled frame on both network peers.
fn reference_step(sim: &mut Simulation, frame: u64, remote: &Input) -> [u8; 32] {
    sim.step_standalone(BeforeFrame(frame), &[Input::default(), remote.clone()])
        .unwrap();
    sim.state_digest().unwrap()
}

#[cfg(all(feature = "udp", not(target_family = "wasm")))]
#[test]
fn loopback_udp_sessions_verify_the_same_confirmed_frames_without_transport_polling() {
    use nara_net::drivers::{NaraUdpClient, NaraUdpServer, UdpConfig, UdpPsk, UdpServerKeypair};
    use std::time::Instant;
    let psk = || UdpPsk::new([7; 32]);
    // Fast-lane ACKs do not measure RTT. Probe on the room's 1 ms poll cadence.
    let udp = UdpConfig {
        keepalive_interval_us: 1_000,
        ..UdpConfig::default()
    };
    let auth = manifest()
        .auth_hook(|ticket: &[u8]| {
            if ticket == b"arena" {
                Ok(PeerId(1))
            } else {
                Err(1)
            }
        })
        .unwrap();
    let server = NaraUdpServer::bind(
        (std::net::Ipv4Addr::LOCALHOST, 0),
        UdpServerKeypair::generate().unwrap(),
        psk(),
        auth,
        udp.clone(),
        Timestamp(0),
        Default::default(),
    )
    .unwrap();
    let client = NaraUdpClient::connect(
        server.local_addr().unwrap(),
        server.public_key(),
        psk(),
        manifest().auth_payload(b"arena").unwrap(),
        udp,
        Timestamp(0),
        Default::default(),
    )
    .unwrap();
    let mut peers = [
        Peer::new(server, 0, config()),
        Peer::new(client, 1, config()),
    ];
    let start = Instant::now();
    let mut now = Timestamp(0);
    let pump = |peers: &mut [Peer; 2], now: &mut Timestamp| {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "UDP handshake or verification timeout"
        );
        // Use the same 1 ms protocol clock as the simulated link, over real UDP sockets.
        *now = now.saturating_add_micros(1_000);
        for peer in peers {
            peer.poll(*now);
        }
    };
    while peers.iter().any(|p| p.session_id.is_none()) {
        pump(&mut peers, &mut now);
    }
    let mut reference = simulation();
    let mut expected = vec![];
    // Poll receives inputs. The next advance reconciles them and sends the prefix.
    for frame in 0..=18u64 {
        let input = if frame < 18 && frame.is_multiple_of(3) {
            held(REMOTE, "move")
        } else {
            Input::default()
        };
        expected.push(reference_step(&mut reference, frame, &input));
        peers[0].advance(Input::default(), now);
        peers[1].advance(input, now);
        while peers.iter().any(|peer| {
            peer.ack() < Some(BeforeFrame(frame))
                || frame > 0
                    && !peer
                        .trace
                        .borrow()
                        .prefixes
                        .iter()
                        .any(|(tick, _)| tick.0 == frame - 1)
        }) {
            pump(&mut peers, &mut now);
        }
        if frame > 0 {
            for peer in &peers {
                peer.assert_verified(frame - 1);
                assert_eq!(
                    peer.settled(frame - 1).state_digest,
                    expected[frame as usize - 1]
                );
            }
        }
    }
    assert!(peers[0].host.session().total_replay_steps() > 0);
    assert!(peers.iter().all(|p| p.trace.borrow().rtt.is_some()));
}

#[test]
fn lossy_reordered_link_converges_and_retires_acks() {
    let profile = LinkProfile {
        one_way_latency_us: 2000,
        jitter_us: 2000,
        random_loss_ppm: 280_000,
        reorder_ppm: 550_000,
        reorder_extra_delay_us: 3000,
        duplicate_ppm: 300_000,
        ..CLEAN
    };
    let mut pair = Pair::new(53, profile, config());
    let mut reference = simulation();
    let mut expected = vec![];
    for frame in 0..42u64 {
        // Force a duplicated first bundle to arrive after its successor. The
        // remaining packets use the seeded lossy profile in both directions.
        let link = match frame {
            0 => Some(LinkProfile {
                reorder_ppm: 1_000_000,
                reorder_extra_delay_us: 8_000,
                duplicate_ppm: 1_000_000,
                ..CLEAN
            }),
            1 => Some(CLEAN),
            2 => Some(profile),
            _ => None,
        };
        if let Some(link) = link {
            assert!(
                pair.net
                    .set_link_profile(&pair.b, pair.right.session_id.unwrap(), link)
            );
        }
        let input = if frame.is_multiple_of(4) {
            held(REMOTE, "move")
        } else {
            Input::default()
        };
        expected.push(reference_step(&mut reference, frame, &input));
        pair.step(Input::default(), input);
        pair.pump(3);
    }
    pair.pump(8);
    let mut lost = false;
    for (driver, peer) in [(&pair.a, &pair.left), (&pair.b, &pair.right)] {
        let id = peer.session_id.unwrap();
        lost |= driver
            .telemetry(id, pair.now)
            .unwrap()
            .max_consecutive_lost_run
            > 0;
        assert!(pair.net.set_link_profile(driver, id, CLEAN));
    }
    assert!(lost);
    // Fast-lane recovery runs on advances. Give gap repair a bounded clean tail.
    for _ in 0..10 {
        pair.step(Input::default(), Input::default());
        if [&pair.left, &pair.right].iter().all(|p| {
            p.host.session().frontier().committed() >= Some(CompletedTick(41))
                && p.ack() >= Some(BeforeFrame(41))
        }) {
            break;
        }
    }
    assert!(pair.left.host.session().total_replay_steps() > 0);
    let mut reordered = false;
    let mut duplicated = false;
    for peer in [&pair.left, &pair.right] {
        assert!(peer.ack() >= Some(BeforeFrame(41)));
        assert!(peer.host.session().frontier().committed() >= Some(CompletedTick(41)));
        assert!(peer.desync.is_none());
        for (frame, digest) in expected.iter().enumerate() {
            assert_eq!(peer.settled(frame as u64).state_digest, *digest);
            assert_eq!(
                peer.inserted
                    .iter()
                    .filter(|f| f.get() == frame as u64)
                    .count(),
                1
            );
        }
        let trace = peer.trace.borrow();
        let newest: Vec<_> = trace
            .received
            .iter()
            .map(|bytes| records(bytes).last().unwrap().0)
            .collect();
        reordered |= newest.windows(2).any(|w| w[0] > w[1]);
        duplicated |= newest
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            < newest.len();
    }
    assert!(reordered && duplicated);
    assert_eq!(pair.left.settled(41), pair.right.settled(41));
    let last = pair.left.host.session().current_frame();
    pair.step(Input::default(), Input::default());
    pair.step(Input::default(), Input::default());
    for peer in [&pair.left, &pair.right] {
        peer.assert_verified(last.get());
        assert_eq!(records(peer.trace.borrow().sent.last().unwrap()).len(), 1);
    }
}

#[test]
fn wire_preserves_transient_axis_baseline_and_pulse_through_rollback() {
    let mut pair = Pair::clean();
    let axis = |v| {
        (
            REMOTE,
            ActionId::new("axis").unwrap(),
            ActionContext::gameplay(),
            ActionValue::Axis(AxisValue::new(v).unwrap()),
        )
    };
    let actions = RecordedActions::from_parts(
        [axis(1.)],
        [ActionEdge {
            seat: REMOTE,
            action: ActionId::new("jump").unwrap(),
            context: ActionContext::gameplay(),
            phase: ActionPhase::Started,
            value: ActionValue::pressed(),
            binding: None,
        }],
        [(
            REMOTE,
            ActionId::new("charge").unwrap(),
            ActionContext::gameplay(),
            0.5,
        )],
    )
    .unwrap()
    .with_continuous([axis(0.25)])
    .unwrap();
    let input = Input::from_recorded_actions(&actions, false, vec![]).unwrap();
    let canonical = input.to_recorded_actions().unwrap();
    let sim = pair.left.host.simulation_mut().unwrap();
    assert!(
        sim.runner_mut()
            .app_mut()
            .world_mut()
            .unwrap()
            .resource_mut::<ActionState>()
            .pulse(VirtualActionPulse::new(
                LOCAL,
                ActionId::new("pulse").unwrap(),
            ))
    );
    let pulse = sim.sample_local(0, &[LOCAL]).unwrap();
    assert_eq!(sim.sample_local(0, &[LOCAL]).unwrap(), pulse);
    let mut reference = simulation();
    reference
        .step_standalone(BeforeFrame(0), &[pulse.clone(), input.clone()])
        .unwrap();
    pair.mtu(49);
    assert!(matches!(
        pair.left.host.advance_live(&[LOCAL], pair.now),
        Err(NetError::MtuExceeded { .. })
    ));
    assert!(
        (0..pair.left.host.session().config().input_capacity).all(|f| pair
            .left
            .host
            .session()
            .local_input(BeforeFrame(f as u64))
            .is_none())
    );
    pair.mtu(MTU);
    assert!(matches!(
        pair.left.host.advance_live(&[LOCAL], pair.now).unwrap(),
        AdvanceOutcome::Advanced {
            stepped_frame: BeforeFrame(0),
            ..
        }
    ));
    assert_eq!(
        pair.left
            .host
            .session()
            .local_input(BeforeFrame(0))
            .unwrap()
            .clone(),
        pulse
    );
    pair.right.advance(input, pair.now);
    pair.pump(2);
    assert!(pair.left.fixed().just_pressed("pulse"));
    assert_eq!(pair.right.fixed().snapshot().for_seat(REMOTE), canonical);
    assert_eq!(
        pair.left.host.session().pending_rollback_frame(),
        Some(BeforeFrame(0))
    );
    pair.step(Input::default(), Input::default());
    for peer in [&pair.left, &pair.right] {
        assert_eq!(peer.host.session().total_replay_steps(), 1);
        assert_eq!(
            peer.settled(0).state_digest,
            reference.state_digest().unwrap()
        );
        let game = peer.app().world().resource::<Gameplay>();
        assert_eq!((game.pulses, game.jumps), (1, 1));
        assert!(!peer.fixed().pressed("pulse"));
    }
    let fixed = pair.left.fixed();
    assert_eq!(fixed.for_seat(REMOTE).axis("axis"), 8192.0 / 32767.0);
    assert!(fixed.for_seat(REMOTE).edges().next().is_none());
    assert_eq!(
        fixed.snapshot().for_seat(REMOTE).progress(),
        canonical.progress()
    );
}

#[test]
fn reliable_periodic_digest_reports_first_mismatching_sample() {
    // Reliable fallback keeps the arena fast lane ordered. Samples are zero-based,
    // so period two samples Nara ticks one and three.
    let mut pair = Pair::new(
        4,
        LinkProfile {
            reliable_fallback_mode: true,
            ..CLEAN
        },
        RollbackConfig {
            digest_interval: std::num::NonZeroU32::new(2),
            ..config()
        },
    );
    for _ in 0..2 {
        pair.step(Input::default(), Input::default());
    }
    pair.left.assert_verified(0);
    pair.left
        .host
        .simulation_mut()
        .unwrap()
        .runner_mut()
        .app_mut()
        .world_mut()
        .unwrap()
        .resource_mut::<Gameplay>()
        .jumps = 999;
    pair.step(Input::default(), Input::default());
    assert!(pair.left.desync.is_none());
    pair.step(Input::default(), Input::default());
    let report = pair.left.desync.as_ref().unwrap();
    assert_eq!(report.detected_tick, CompletedTick(2));
    assert_eq!(report.local_digest, pair.left.settled(2).cumulative_prefix);
    assert_eq!(
        report.remote_digest,
        pair.right.settled(2).cumulative_prefix
    );
    assert_ne!(report.local_digest, report.remote_digest);
    assert_eq!(pair.left.host.session().status(), SessionStatus::Halted);
    assert!(pair.left.host.advance(Input::default(), pair.now).is_err());
}

#[test]
fn reconnect_after_pruning_requires_matching_history_and_resumes_both_players() {
    let mut pair = Pair::clean();
    for _ in 0..16 {
        pair.step(held(LOCAL, "move"), held(REMOTE, "move"));
    }
    for peer in [&pair.left, &pair.right] {
        assert_eq!(peer.ack(), Some(BeforeFrame(15)));
        assert!(peer.host.session().local_input(BeforeFrame(0)).is_none());
    }
    // Advancing settles frame 15. Lose both frame-16 bundles just before disconnect.
    pair.left.trace.borrow_mut().drop_next_bundle = true;
    pair.right.trace.borrow_mut().drop_next_bundle = true;
    pair.step(Input::default(), Input::default());
    let first_missing = BeforeFrame(16);
    let anchor = |p: &Peer, tick| CheckpointAnchor {
        basis: p.host.session().basis(),
        running_prefix: p.settled(tick).cumulative_prefix,
    };
    let left = anchor(&pair.left, 15);
    let right = anchor(&pair.right, 15);
    let stale = anchor(&pair.right, 0);
    pair.a
        .abort_disconnect(pair.left.session_id.unwrap(), DisconnectReason::TimedOut);
    pair.now = pair.now.saturating_add_micros(1000);
    for peer in [&mut pair.left, &mut pair.right] {
        let poll = peer.host.poll(pair.now, PollBudget::default());
        assert!(
            poll.events
                .iter()
                .any(|e| matches!(e, ArenaRoomEvent::PeerDisconnected { .. }))
        );
        assert!(peer.host.advance(Input::default(), pair.now).is_err());
    }
    let (a, b) = pair
        .net
        .try_connect_pair(&pair.a, &pair.b, CLEAN, CLEAN)
        .unwrap();
    for (peer, id) in [(&mut pair.left, a), (&mut pair.right, b)] {
        assert_ne!(peer.session_id.replace(id), Some(id));
        let poll = peer.host.poll(pair.now, PollBudget::default());
        assert!(poll.events.iter().any(
            |e| matches!(e, ArenaRoomEvent::PeerConnected { session_id, .. } if *session_id == id)
        ));
    }
    let host = &mut pair.left.host;
    let mut incompatible = manifest();
    incompatible.seed += 1;
    assert!(matches!(
        host.rebind_reconnecting_peer(a, 1, &incompatible, first_missing, right),
        Err(NetError::ManifestMismatch(_))
    ));
    let gap = |result| {
        assert!(
            matches!(result, Err(NetError::Arena(e)) if matches!(*e, ArenaRoomError::NeedsResync(ResyncReason::InputGap)))
        )
    };
    gap(host.bind_peer_player(a, 1, &manifest()));
    gap(host.rebind_reconnecting_peer(a, 1, &manifest(), BeforeFrame(1), stale));
    let mut wrong = right;
    wrong.basis.token ^= 1;
    gap(host.rebind_reconnecting_peer(a, 1, &manifest(), first_missing, wrong));
    gap(host.rebind_reconnecting_peer(a, 1, &manifest(), first_missing, stale));
    gap(host.rebind_reconnecting_peer(a, 1, &manifest(), BeforeFrame(17), right));
    assert!(host.advance(Input::default(), pair.now).is_err());
    host.rebind_reconnecting_peer(a, 1, &manifest(), first_missing, right)
        .unwrap();
    pair.right
        .host
        .rebind_reconnecting_peer(b, 0, &manifest(), first_missing, left)
        .unwrap();
    for _ in 17..=48 {
        pair.step(Input::default(), Input::default());
    }
    pair.pump(3);
    for peer in [&pair.left, &pair.right] {
        peer.assert_verified(47);
    }
    assert_eq!(
        pair.left.settled(47).cumulative_prefix,
        pair.right.settled(47).cumulative_prefix
    );
}

#[test]
fn malformed_version_and_seat_partition_do_not_retire_inputs() {
    let mut pair = Pair::clean();
    let id = pair.left.session_id.unwrap();
    let mut wrong = manifest();
    wrong.input_layout_version += 1;
    assert!(matches!(
        pair.left.host.bind_peer_player(id, 1, &wrong),
        Err(NetError::ManifestMismatch(_))
    ));
    assert!(pair.left.host.bind_peer_player(id, 0, &manifest()).is_err());
    assert!(
        pair.left
            .host
            .advance(held(REMOTE, "move"), pair.now)
            .is_err()
    );
    assert!(
        (0..pair.left.host.session().config().input_capacity).all(|f| pair
            .left
            .host
            .session()
            .local_input(BeforeFrame(f as u64))
            .is_none())
    );
    let input = sized_input(650);
    pair.left.trace.borrow_mut().drop_next_bundle = true;
    pair.left.advance(input.clone(), pair.now);
    // Feed the receiver a valid frame from its own player, then the remote
    // player's packet with an unknown input layout. Neither may create an ACK.
    let reflected = pair.left.trace.borrow().sent[0].clone();
    let mut invalid = reflected.clone();
    invalid[1] = 1;
    invalid[MODE_A_INPUT_HEADER_BYTES..MODE_A_INPUT_HEADER_BYTES + 2]
        .copy_from_slice(&wrong.input_layout_version.to_le_bytes());
    assert!(Input::decode_input(&invalid[MODE_A_INPUT_HEADER_BYTES..]).is_err());
    let mut collision = reflected.clone();
    collision[1] = 1;
    for packet in [reflected, invalid, collision] {
        pair.b
            .try_send(
                pair.right.session_id.unwrap(),
                OutboundMessage::fast_input(packet, None),
                pair.now,
            )
            .unwrap();
        pair.b.flush(pair.now);
        pair.left.poll(pair.now);
        assert!(pair.left.inserted.is_empty());
        assert_eq!(pair.left.trace.borrow().acks_sent, 0);
        assert_eq!(pair.left.ack(), None);
        let session = pair.left.host.session();
        assert_eq!(session.local_input(BeforeFrame(0)), Some(&input));
        assert_eq!(session.frontier().committed(), None);
        assert_eq!(session.current_frame(), BeforeFrame(1));
        assert_eq!(session.pending_rollback_frame(), None);
    }
    assert_eq!(pair.left.trace.borrow().received.len(), 3);
    assert!(pair.right.trace.borrow().received.is_empty());
    let sent = pair.left.trace.borrow().sent.len();
    // Two different inputs cannot both fit in one datagram. The oldest gap wins.
    pair.left.advance(sized_input(750), pair.now);
    let retransmit = pair.left.trace.borrow().sent[sent].clone();
    assert_eq!(records(&retransmit), [(BeforeFrame(0), input)]);
    assert_eq!(
        &retransmit[MODE_A_INPUT_HEADER_BYTES..],
        &pair.left.trace.borrow().sent[0][MODE_A_INPUT_HEADER_BYTES..]
    );
    pair.right.advance(held(REMOTE, "move"), pair.now);
    pair.pump(2);
    assert_eq!(pair.left.inserted, [BeforeFrame(0)]);
    assert_eq!(pair.left.ack(), Some(BeforeFrame(0)));
    pair.step(Input::default(), Input::default());
    pair.left.assert_verified(0);
}

#[test]
fn delayed_inputs_start_after_neutral_prefix_and_confirm_across_window_wrap() {
    let cfg = RollbackConfig {
        initial_input_delay: 2,
        max_prediction: 4,
        snapshot_capacity: 5,
        input_capacity: 7,
        settled_log_capacity: 16,
        digest_interval: std::num::NonZeroU32::new(2),
        ..config()
    };
    // Reelback retains at least 16 samples. Tick zero is the first sample.
    let interval = u64::from(cfg.digest_interval.unwrap().get());
    let wrap_tick = cfg.settled_log_capacity as u64 * interval;
    let mut pair = Pair::new(33, CLEAN, cfg);
    let jump = held(LOCAL, "jump");
    for frame in 0..=wrap_tick {
        pair.step(jump.clone(), Input::default());
        assert_eq!(
            pair.left.host.session().local_input(BeforeFrame(frame + 2)),
            Some(&jump)
        );
        for peer in [&pair.left, &pair.right] {
            assert_eq!(peer.ack(), Some(BeforeFrame(frame + 2)));
            assert_eq!(peer.fixed().pressed("jump"), frame >= 2);
            if frame > 0 {
                assert_eq!(
                    peer.host.session().frontier().committed(),
                    Some(CompletedTick(frame))
                );
                peer.assert_verified(frame / interval * interval);
                let log = peer.host.session().settled_log();
                assert_eq!(log.get(CompletedTick(0)).is_some(), frame < wrap_tick);
            }
        }
    }
    assert_eq!(pair.left.settled(interval), pair.right.settled(interval));
    assert_eq!(pair.left.settled(wrap_tick), pair.right.settled(wrap_tick));
}

#[test]
fn rollback_splits_at_frame_boundaries_and_retries_after_a_budget_error() {
    let mut pair = Pair::clean();
    let input = held(LOCAL, "move");
    pair.left.advance(input.clone(), pair.now);
    let first = pair.left.trace.borrow().sent[0].clone();
    let size = first.len();
    assert_eq!(size, wire_size(&input));
    pair.mtu(size - 1);
    pair.reject_oversize(input.clone(), size - 1);
    assert_eq!(pair.left.trace.borrow().sent.len(), 1);
    assert_eq!(pair.left.host.session().current_frame(), BeforeFrame(1));
    assert!(
        !pair
            .left
            .host
            .session()
            .local_input(BeforeFrame(1))
            .is_some()
    );
    pair.mtu(size);
    pair.left.advance(input.clone(), pair.now);
    // When only one frame fits, the oldest unacknowledged input wins.
    assert_eq!(pair.left.trace.borrow().sent[1], first);
    pair.pump(2);
    assert_eq!(pair.left.ack(), Some(BeforeFrame(0)));
    pair.left.advance(Input::default(), pair.now);
    assert_eq!(
        records(&pair.left.trace.borrow().sent[2]),
        [(BeforeFrame(1), input)]
    );
    pair.pump(2);
    assert_eq!(pair.left.ack(), Some(BeforeFrame(1)));
    assert!(pair.left.trace.borrow().ack_len < size);
    assert_eq!(pair.right.inserted, [BeforeFrame(0), BeforeFrame(1)]);
}

#[test]
fn oversized_submit_does_not_consume_the_tick_or_block_inputs_and_acks() {
    let mut pair = Pair::clean();
    pair.reject_oversize(sized_input(MTU + 1), MTU);
    assert_eq!(pair.left.host.session().current_frame(), BeforeFrame(0));
    assert!(
        (0..pair.left.host.session().config().input_capacity).all(|f| pair
            .left
            .host
            .session()
            .local_input(BeforeFrame(f as u64))
            .is_none())
    );
    assert!(pair.left.trace.borrow().sent.is_empty());
    for frame in 0..3 {
        pair.step(held(LOCAL, "move"), Input::default());
        for peer in [&pair.left, &pair.right] {
            assert_eq!(peer.ack(), Some(BeforeFrame(frame)));
            assert_eq!(peer.host.session().current_frame(), BeforeFrame(frame + 1));
        }
    }
    pair.left.assert_verified(1);
    pair.right.assert_verified(1);
}

#[test]
fn submit_reserves_both_watermarks_across_the_ack_varint_boundary() {
    let mut pair = Pair::clean();
    for _ in 0..127 {
        pair.step(Input::default(), Input::default());
    }
    let actions = sized_input(900);
    let required = wire_size(&actions);
    // Reelback uses fixed-width frame IDs and a separate ACK bitmap. Neither
    // direction may grow the admitted input or ACK when crossing 127 -> 128.
    let ack_sizes = [
        pair.left.trace.borrow().ack_len,
        pair.right.trace.borrow().ack_len,
    ];
    pair.mtu(required - 1);
    pair.reject_oversize(actions.clone(), required - 1);
    assert_eq!(pair.left.host.session().current_frame(), BeforeFrame(127));
    assert!(
        !pair
            .left
            .host
            .session()
            .local_input(BeforeFrame(127))
            .is_some()
    );
    pair.mtu(required);
    for frame in [127, 128] {
        pair.step(actions.clone(), Input::default());
        let trace = pair.left.trace.borrow();
        let packet = trace.sent.last().unwrap();
        assert_eq!(packet.len(), required);
        assert_eq!(records(packet), [(BeforeFrame(frame), actions.clone())]);
        for (peer, bytes) in [&pair.left, &pair.right].into_iter().zip(ack_sizes) {
            assert_eq!(peer.ack(), Some(BeforeFrame(frame)));
            assert_eq!(peer.trace.borrow().ack_len, bytes);
        }
    }
    pair.left.assert_verified(127);
    pair.right.assert_verified(127);
}

#[test]
fn reversed_and_latest_only_delivery_recover_the_oldest_gap() {
    for latest_only in [false, true] {
        let mut pair = Pair::clean();
        {
            let mut trace = pair.right.trace.borrow_mut();
            trace.reverse = true;
            trace.latest_only = latest_only;
        }
        let large = sized_input(650);
        let mut expected = vec![];
        for frame in 0..3 {
            // Under latest-only delivery a single frame fills the path. Otherwise
            // the most recent bundle can include both earlier gaps in order.
            let input = if latest_only || frame == 0 {
                large.clone()
            } else {
                held(LOCAL, &format!("action{frame}"))
            };
            pair.left.advance(input.clone(), pair.now);
            expected.push((BeforeFrame(frame), input));
        }
        assert_eq!(pair.left.trace.borrow().sent.len(), 3);
        pair.pump(2);
        if latest_only {
            for oldest in 0..3 {
                if oldest > 0 {
                    pair.left.advance(large.clone(), pair.now);
                    pair.pump(2);
                }
                assert_eq!(pair.left.ack(), Some(BeforeFrame(oldest)));
                let trace = pair.right.trace.borrow();
                assert_eq!(trace.received.len(), oldest as usize + 1);
                assert_eq!(
                    records(trace.received.last().unwrap()),
                    expected[oldest as usize..=oldest as usize]
                );
            }
        } else {
            let trace = pair.right.trace.borrow();
            assert_eq!(trace.received.len(), 3);
            assert_eq!(records(&trace.received[0]), expected);
            assert_eq!(trace.received[2], pair.left.trace.borrow().sent[0]);
        }
        assert_eq!(pair.left.ack(), Some(BeforeFrame(2)));
        assert_eq!(
            pair.right.inserted,
            [BeforeFrame(0), BeforeFrame(1), BeforeFrame(2)]
        );
    }
}
