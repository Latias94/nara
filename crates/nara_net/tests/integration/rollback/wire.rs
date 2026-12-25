use super::*;
use nara_input::{ActionState, AxisValue, VirtualActionPulse};
use nara_net::transport::{NetChannel, NetTransport, TransportPacket};
use nara_net::{
    NetSessionId,
    rollback::RollbackDriver,
    sim_transport::{SimulatedNetwork, SimulatedNetworkConfig},
};
use std::{collections::VecDeque, num::NonZeroU32};

fn peer<T: NetTransport>(seat: InputSeatId, transport: T) -> RollbackDriver<T> {
    RollbackDriver::new(
        NetSessionId(7),
        session_with_live_input(),
        vec![seat],
        NonZeroU32::new(3).unwrap(),
        transport,
    )
    .unwrap()
}
#[cfg(not(target_family = "wasm"))]
#[test]
fn loopback_udp_sessions_verify_the_same_confirmed_frames_without_transport_polling() {
    use nara_net::UdpPeerTransport;
    use std::{net::UdpSocket, time::Instant};
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let a = UdpPeerTransport::bind(
        "127.0.0.1:0",
        socket.local_addr().unwrap(),
        Default::default(),
    )
    .unwrap();
    let b =
        UdpPeerTransport::from_socket(socket, a.local_addr().unwrap(), Default::default()).unwrap();
    let driver = |seat, transport| {
        RollbackDriver::new(
            NetSessionId(7),
            session_with_live_input(),
            vec![seat],
            NonZeroU32::MIN,
            transport,
        )
        .unwrap()
    };
    let (mut left, mut right) = (driver(LOCAL, a), driver(REMOTE, b));
    let mut reference = session_with_live_input();
    let mut rewound = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    for tick in 1..=18 {
        let input = if tick % 3 == 1 {
            held(REMOTE, "move")
        } else {
            RecordedActions::default()
        };
        left.submit(RecordedActions::default()).unwrap();
        right.submit(input.clone()).unwrap();
        reference
            .submit_inputs([
                (REMOTE, NetTick(tick), input),
                (LOCAL, NetTick(tick), RecordedActions::default()),
            ])
            .unwrap();
        reference.advance().unwrap();
        left.advance().unwrap();
        right.advance().unwrap();
        loop {
            rewound |= left.poll().unwrap().is_some();
            right.poll().unwrap();
            if [&left, &right]
                .iter()
                .all(|driver| driver.session().verified_through() == NetTick(tick))
            {
                break;
            }
            assert!(Instant::now() < deadline, "unverified UDP frame {tick}");
            std::thread::yield_now();
        }
        let truth = reference
            .digest_record(NetTick(tick))
            .unwrap()
            .confirmed
            .unwrap();
        for driver in [&left, &right] {
            assert_eq!(
                driver
                    .session()
                    .digest_record(NetTick(tick))
                    .unwrap()
                    .confirmed,
                Some(truth)
            );
        }
    }
    assert!(rewound);
    assert!(
        left.transport_mut().stats().rtt_ms_ema.is_some()
            && right.transport_mut().stats().rtt_ms_ema.is_some()
    );
}

#[test]
fn lossy_reordered_link_converges_and_retires_acks() {
    let (mut net, a, b) = SimulatedNetwork::pair(
        SimulatedNetworkConfig {
            latency_ticks: 2,
            jitter_ticks: 2,
            drop_probability: 0.28,
            reorder_probability: 0.55,
            reorder_delay_ticks: 3,
            duplicate_probability: 0.3,
            ..Default::default()
        },
        53,
    )
    .unwrap();
    let (mut left, mut right) = (peer(LOCAL, a), peer(REMOTE, b));
    let mut reference = session_with_live_input();
    let mut rewound = false;
    for tick in 1..=42 {
        let input = if tick % 4 == 1 {
            held(REMOTE, "move")
        } else {
            RecordedActions::default()
        };
        left.submit(RecordedActions::default()).unwrap();
        right.submit(input.clone()).unwrap();
        reference
            .submit_inputs([
                (REMOTE, NetTick(tick), input),
                (LOCAL, NetTick(tick), RecordedActions::default()),
            ])
            .unwrap();
        reference.advance().unwrap();
        left.advance().unwrap();
        right.advance().unwrap();
        for _ in 0..5 {
            net.advance_to(NetTick(net.now().0 + 1)).unwrap();
            rewound |= left.poll().unwrap().is_some();
            right.poll().unwrap();
        }
    }
    for _ in 0..40 {
        net.advance_to(NetTick(net.now().0 + 1)).unwrap();
        left.poll().unwrap();
        right.poll().unwrap();
    }
    assert!(rewound);
    assert!(
        net.stats().dropped > 0
            && net.stats().delayed_for_reordering > 0
            && net.stats().discarded_by_sequencer > 0
    );
    for driver in [&left, &right] {
        assert_eq!(driver.acknowledged_through(), NetTick(42));
        assert_eq!(driver.peer_confirmed_through(), NetTick(42));
        assert_eq!(driver.session().verified_through(), NetTick(42));
        assert_eq!(
            driver
                .session()
                .digest_record(NetTick(42))
                .unwrap()
                .confirmed,
            reference.digest_record(NetTick(42)).unwrap().confirmed
        );
    }
}
#[test]
fn wire_preserves_transient_axis_baseline_and_pulse_through_rollback() {
    let (mut net, a, b) = SimulatedNetwork::pair(Default::default(), 31).unwrap();
    let (mut left, mut right) = (peer(LOCAL, a), peer(REMOTE, b));
    let axis = |v| {
        (
            REMOTE,
            ActionId::new("axis").unwrap(),
            ActionContext::gameplay(),
            ActionValue::Axis(AxisValue::new(v).unwrap()),
        )
    };
    let actions = RecordedActions::from_parts(
        [axis(1.0)],
        [edge(REMOTE, "jump", ActionPhase::Started)],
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
    left.app_mut()
        .world_mut()
        .unwrap()
        .resource_mut::<ActionState>()
        .pulse(VirtualActionPulse::new(
            LOCAL,
            ActionId::new("pulse").unwrap(),
        ));
    left.capture().unwrap();
    right.submit(actions.clone()).unwrap();
    left.advance().unwrap();
    right.advance().unwrap();
    left.poll().unwrap();
    right.poll().unwrap();
    net.advance_to(NetTick(1)).unwrap();
    assert_eq!(left.poll().unwrap(), Some(NetTick(1)));
    right.poll().unwrap();
    for driver in [&mut left, &mut right] {
        let fixed = driver
            .session()
            .app()
            .world()
            .resource::<FixedActionState>();
        assert_eq!(fixed.snapshot().for_seat(REMOTE), actions);
        assert!(fixed.just_pressed("pulse"));
    }
    left.submit(RecordedActions::default()).unwrap();
    left.advance().unwrap();
    let fixed = left.session().app().world().resource::<FixedActionState>();
    assert_eq!(fixed.for_seat(REMOTE).axis("axis"), 0.25);
    assert!(!fixed.pressed("pulse"));
}
#[test]
fn reliable_periodic_digest_reports_first_mismatching_sample() {
    let (mut net, a, b) = SimulatedNetwork::pair(Default::default(), 4).unwrap();
    let (mut left, mut right) = (peer(LOCAL, a), peer(REMOTE, b));
    left.app_mut()
        .world_mut()
        .unwrap()
        .resource_mut::<Gameplay>()
        .jumps = 999;
    for tick in 1..=3 {
        left.submit(Default::default()).unwrap();
        right.submit(Default::default()).unwrap();
        left.advance().unwrap();
        right.advance().unwrap();
        left.poll().unwrap();
        right.poll().unwrap();
        net.advance_to(NetTick(tick)).unwrap();
    }
    left.poll().unwrap();
    right.poll().unwrap();
    net.advance_to(NetTick(4)).unwrap();
    assert!(matches!(
        left.poll(),
        Err(NetError::DesyncDetected(DesyncReport {
            tick: NetTick(3),
            ..
        }))
    ));
    assert!(left.session().desync().is_some());
}

#[test]
fn malformed_version_and_seat_partition_do_not_retire_inputs() {
    let (mut net, a, mut b) = SimulatedNetwork::pair(Default::default(), 23).unwrap();
    let mut left = peer(LOCAL, a);
    left.submit(Default::default()).unwrap();
    b.send(TransportPacket {
        channel: NetChannel::UnreliableSequenced,
        bytes: b"NRBK\x02".to_vec(),
    })
    .unwrap();
    net.advance_to(NetTick(1)).unwrap();
    assert!(matches!(
        left.poll(),
        Err(NetError::ProtocolMismatch { received: 2, .. })
    ));
    peer(LOCAL, b).poll().unwrap();
    net.advance_to(NetTick(2)).unwrap();
    assert!(matches!(left.poll(), Err(NetError::Malformed(_))));
    assert_eq!(left.acknowledged_through(), NetTick(0));
    assert_eq!(left.session().current_tick(), NetTick(0));
}

#[test]
fn delayed_inputs_start_after_neutral_prefix_and_confirm_across_window_wrap() {
    let make = |seat, transport| {
        let mut app = App::new();
        app.add_plugins(InputPlugin).unwrap();
        let config = RollbackConfig {
            input_delay_ticks: 2,
            max_rollback_ticks: 4,
            ..config()
        };
        let session = RollbackSession::new(config, RollbackWorldRunner::new(app).unwrap()).unwrap();
        RollbackDriver::new(
            NetSessionId(11),
            session,
            vec![seat],
            NonZeroU32::new(2).unwrap(),
            transport,
        )
        .unwrap()
    };
    let (mut net, a, b) = SimulatedNetwork::pair(Default::default(), 33).unwrap();
    let (mut left, mut right) = (make(LOCAL, a), make(REMOTE, b));
    for tick in 1..=10 {
        assert_eq!(left.submit(held(LOCAL, "jump")).unwrap(), NetTick(tick + 2));
        right.submit(Default::default()).unwrap();
        left.advance().unwrap();
        right.advance().unwrap();
        for _ in 0..3 {
            left.poll().unwrap();
            right.poll().unwrap();
            net.advance_to(NetTick(net.now().0 + 1)).unwrap();
        }
        for driver in [&left, &right] {
            assert_eq!(
                driver
                    .session()
                    .app()
                    .world()
                    .resource::<FixedActionState>()
                    .pressed("jump"),
                tick > 2
            );
            assert_eq!(driver.session().confirmed_through(), NetTick(tick));
            assert_eq!(driver.session().verified_through(), NetTick(tick / 2 * 2));
        }
    }
}

#[derive(Default)]
struct Link {
    limit: usize,
    incoming: VecDeque<TransportPacket>,
    sent: VecDeque<TransportPacket>,
}
impl NetTransport for Link {
    fn max_packet_bytes(&self) -> usize {
        self.limit
    }
    fn send(&mut self, packet: TransportPacket) -> Result<(), NetError> {
        assert!(packet.bytes.len() <= self.limit);
        self.sent.push_back(packet);
        Ok(())
    }
    fn recv(&mut self) -> Option<TransportPacket> {
        self.incoming.pop_front()
    }
}
fn link() -> Link {
    Link {
        limit: 1200,
        ..Default::default()
    }
}

#[test]
fn rollback_splits_at_frame_boundaries_and_retries_after_a_budget_error() {
    let (mut left, mut right) = (peer(LOCAL, link()), peer(REMOTE, link()));
    left.submit(held(LOCAL, "move")).unwrap();
    left.poll().unwrap();
    let first = left.transport_mut().sent.pop_front().unwrap();
    let size = first.bytes.len();
    left.advance().unwrap();
    left.submit(held(LOCAL, "move")).unwrap();
    left.transport_mut().limit = size - 1;
    assert!(
        matches!(left.poll(), Err(NetError::BudgetExceeded { actual, limit, .. })
        if actual == size && limit == size - 1)
    );
    assert!(left.transport_mut().sent.is_empty());
    left.transport_mut().limit = size;
    left.poll().unwrap();
    let sent = &mut left.transport_mut().sent;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1], first);
    right.transport_mut().incoming.append(sent);
    right.poll().unwrap();
    left.transport_mut()
        .incoming
        .append(&mut right.transport_mut().sent);
    left.poll().unwrap();
    assert_eq!(left.acknowledged_through(), NetTick(2));
    assert_eq!(left.transport_mut().sent.len(), 1);
    assert!(left.transport_mut().sent[0].bytes.len() < size);
}

fn sized_input(min_bytes: usize) -> RecordedActions {
    for count in 1..=128 {
        let rows = (0..count).map(|i| {
            (
                LOCAL,
                ActionId::new(format!("action_{i:024}")).unwrap(),
                ActionContext::gameplay(),
                ActionValue::pressed(),
            )
        });
        let actions = RecordedActions::from_parts(rows, [], []).unwrap();
        if postcard::to_stdvec(&actions).unwrap().len() >= min_bytes {
            return actions;
        }
    }
    panic!("input fixture too small");
}

fn deliver(from: &mut RollbackDriver<Link>, to: &mut RollbackDriver<Link>) {
    from.poll().unwrap();
    to.transport_mut()
        .incoming
        .append(&mut from.transport_mut().sent);
}

#[test]
fn oversized_submit_does_not_consume_the_tick_or_block_inputs_and_acks() {
    let (mut left, mut right) = (peer(LOCAL, link()), peer(REMOTE, link()));
    assert!(matches!(left.submit(sized_input(1200)),
        Err(NetError::BudgetExceeded { actual, limit: 1200, .. }) if actual > 1200));
    assert!(left.advance().is_err());
    deliver(&mut left, &mut right);
    for tick in 1..=3 {
        assert_eq!(left.submit(held(LOCAL, "move")).unwrap(), NetTick(tick));
        right.submit(Default::default()).unwrap();
        left.advance().unwrap();
        right.advance().unwrap();
        deliver(&mut left, &mut right);
        deliver(&mut right, &mut left);
        deliver(&mut left, &mut right);
        deliver(&mut right, &mut left);
        assert_eq!(left.acknowledged_through(), NetTick(tick));
        assert_eq!(right.acknowledged_through(), NetTick(tick));
    }
}

#[test]
fn submit_reserves_both_watermarks_across_the_ack_varint_boundary() {
    let (mut left, mut right) = (peer(LOCAL, link()), peer(REMOTE, link()));
    left.poll().unwrap();
    let header = left.transport_mut().sent.pop_front().unwrap().bytes.len();
    let actions = sized_input(900);
    let frame = postcard::to_stdvec(&(NetTick(128), &actions))
        .unwrap()
        .len();
    for _ in 1..128 {
        left.submit(Default::default()).unwrap();
        right.submit(Default::default()).unwrap();
        left.advance().unwrap();
        right.advance().unwrap();
        deliver(&mut left, &mut right);
        deliver(&mut right, &mut left);
    }
    // Each u64 watermark can grow from one to ten bytes after submission.
    let required = header + frame + 18;
    left.transport_mut().limit = required - 1;
    assert!(matches!(left.submit(actions.clone()),
        Err(NetError::BudgetExceeded { actual, .. }) if actual == required));
    left.transport_mut().limit = required;
    assert_eq!(left.submit(actions).unwrap(), NetTick(128));
    right.submit(Default::default()).unwrap();
    left.advance().unwrap();
    right.advance().unwrap();
    deliver(&mut right, &mut left);
    deliver(&mut left, &mut right);
    assert_eq!(
        right.transport_mut().incoming.back().unwrap().bytes.len(),
        header + frame + 2
    );
    deliver(&mut right, &mut left);
    left.poll().unwrap();
    assert_eq!(left.acknowledged_through(), NetTick(128));
}

#[test]
fn reversed_and_latest_only_delivery_recover_the_oldest_gap() {
    for latest_only in [false, true] {
        let (mut left, mut right) = (peer(LOCAL, link()), peer(REMOTE, link()));
        for _ in 0..3 {
            left.submit(sized_input(650)).unwrap();
            left.advance().unwrap();
        }
        for round in 1..=3 {
            left.poll().unwrap();
            let sent = &mut left.transport_mut().sent;
            if round == 1 {
                assert_eq!(sent.len(), 3);
            }
            assert!(
                sent.iter()
                    .all(|p| p.channel == NetChannel::UnreliableSequenced)
            );
            let keep = if latest_only { 1 } else { sent.len() };
            right
                .transport_mut()
                .incoming
                .extend(sent.drain(..).rev().take(keep));
            deliver(&mut right, &mut left);
            left.poll().unwrap();
            left.transport_mut().sent.clear();
            assert_eq!(
                left.acknowledged_through(),
                NetTick(if latest_only { round } else { 3 })
            );
            if !latest_only {
                break;
            }
        }
    }
}
