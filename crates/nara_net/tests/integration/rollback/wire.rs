use super::*;
use nara_input::{ActionState, AxisValue, VirtualActionPulse};
use nara_net::{
    NetSessionId,
    rollback::RollbackDriver,
    sim_transport::{SimulatedNetwork, SimulatedNetworkConfig},
};
use std::num::NonZeroU32;
fn peer(seat: InputSeatId) -> RollbackDriver {
    RollbackDriver::new(
        NetSessionId(7),
        session_with_live_input(),
        vec![seat],
        NonZeroU32::new(3).unwrap(),
    )
    .unwrap()
}
#[cfg(not(target_family = "wasm"))]
#[test]
fn loopback_udp_sessions_verify_the_same_confirmed_frames_without_transport_polling() {
    use nara_net::UdpPeerTransport;
    use std::{net::UdpSocket, time::Instant};
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut a = UdpPeerTransport::bind(
        "127.0.0.1:0",
        socket.local_addr().unwrap(),
        Default::default(),
    )
    .unwrap();
    let mut b =
        UdpPeerTransport::from_socket(socket, a.local_addr().unwrap(), Default::default()).unwrap();
    let driver = |seat| {
        RollbackDriver::new(
            NetSessionId(7),
            session_with_live_input(),
            vec![seat],
            NonZeroU32::MIN,
        )
        .unwrap()
    };
    let (mut left, mut right) = (driver(LOCAL), driver(REMOTE));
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
            rewound |= left.poll(&mut a).unwrap().is_some();
            right.poll(&mut b).unwrap();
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
    assert!(a.stats().rtt_ms_ema.is_some() && b.stats().rtt_ms_ema.is_some());
}

#[test]
fn lossy_reordered_link_converges_and_retires_acks() {
    let (mut net, mut a, mut b) = SimulatedNetwork::pair(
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
    let (mut left, mut right) = (peer(LOCAL), peer(REMOTE));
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
            rewound |= left.poll(&mut a).unwrap().is_some();
            right.poll(&mut b).unwrap();
        }
    }
    for _ in 0..40 {
        net.advance_to(NetTick(net.now().0 + 1)).unwrap();
        left.poll(&mut a).unwrap();
        right.poll(&mut b).unwrap();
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
    let (mut net, mut a, mut b) = SimulatedNetwork::pair(Default::default(), 31).unwrap();
    let (mut left, mut right) = (peer(LOCAL), peer(REMOTE));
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
    left.poll(&mut a).unwrap();
    right.poll(&mut b).unwrap();
    net.advance_to(NetTick(1)).unwrap();
    assert_eq!(left.poll(&mut a).unwrap(), Some(NetTick(1)));
    right.poll(&mut b).unwrap();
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
    let (mut net, mut a, mut b) = SimulatedNetwork::pair(Default::default(), 4).unwrap();
    let (mut left, mut right) = (peer(LOCAL), peer(REMOTE));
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
        left.poll(&mut a).unwrap();
        right.poll(&mut b).unwrap();
        net.advance_to(NetTick(tick)).unwrap();
    }
    left.poll(&mut a).unwrap();
    right.poll(&mut b).unwrap();
    net.advance_to(NetTick(4)).unwrap();
    assert!(matches!(
        left.poll(&mut a),
        Err(NetError::DesyncDetected(DesyncReport {
            tick: NetTick(3),
            ..
        }))
    ));
    assert!(left.session().desync().is_some());
}

#[test]
fn malformed_version_and_seat_partition_do_not_retire_inputs() {
    use nara_net::transport::{NetChannel, NetTransport, TransportPacket};
    let (mut net, mut a, mut b) = SimulatedNetwork::pair(Default::default(), 23).unwrap();
    let mut left = peer(LOCAL);
    left.submit(Default::default()).unwrap();
    b.send(TransportPacket {
        channel: NetChannel::UnreliableSequenced,
        bytes: b"NRBK\x02".to_vec(),
    })
    .unwrap();
    net.advance_to(NetTick(1)).unwrap();
    assert!(matches!(
        left.poll(&mut a),
        Err(NetError::ProtocolMismatch { received: 2, .. })
    ));
    peer(LOCAL).poll(&mut b).unwrap();
    net.advance_to(NetTick(2)).unwrap();
    assert!(matches!(left.poll(&mut a), Err(NetError::Malformed(_))));
    assert_eq!(left.acknowledged_through(), NetTick(0));
    assert_eq!(left.session().current_tick(), NetTick(0));
}

#[test]
fn delayed_inputs_start_after_neutral_prefix_and_confirm_across_window_wrap() {
    let make = |seat| {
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
        )
        .unwrap()
    };
    let (mut left, mut right) = (make(LOCAL), make(REMOTE));
    let (mut net, mut a, mut b) = SimulatedNetwork::pair(Default::default(), 33).unwrap();
    for tick in 1..=10 {
        assert_eq!(left.submit(held(LOCAL, "jump")).unwrap(), NetTick(tick + 2));
        right.submit(Default::default()).unwrap();
        left.advance().unwrap();
        right.advance().unwrap();
        for _ in 0..3 {
            left.poll(&mut a).unwrap();
            right.poll(&mut b).unwrap();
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

#[test]
fn rollback_splits_at_frame_boundaries_and_retries_after_a_budget_error() {
    use nara_net::transport::{NetTransport, TransportPacket};
    use std::collections::VecDeque;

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
    let (mut left, mut right) = (peer(LOCAL), peer(REMOTE));
    let mut link = Link {
        limit: 1200,
        ..Default::default()
    };
    left.submit(held(LOCAL, "move")).unwrap();
    left.poll(&mut link).unwrap();
    let first = link.sent.pop_front().unwrap();
    let size = first.bytes.len();
    left.advance().unwrap();
    left.submit(held(LOCAL, "move")).unwrap();
    link.limit = size - 1;
    assert!(
        matches!(left.poll(&mut link), Err(NetError::BudgetExceeded { actual, limit, .. })
        if actual == size && limit == size - 1)
    );
    assert!(link.sent.is_empty());
    link.limit = size;
    left.poll(&mut link).unwrap();
    assert_eq!(link.sent.len(), 2);
    assert_eq!(link.sent[0], first);
    let mut other = Link {
        limit: 1200,
        incoming: link.sent,
        ..Default::default()
    };
    right.poll(&mut other).unwrap();
    link.incoming = other.sent;
    link.sent = VecDeque::new();
    left.poll(&mut link).unwrap();
    assert_eq!(left.acknowledged_through(), NetTick(2));
    assert_eq!(link.sent.len(), 1);
    assert!(link.sent[0].bytes.len() < size);
}
