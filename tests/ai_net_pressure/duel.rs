//! Drive two effectful rollback sessions on absolute Nara ticks. Each side retains
//! its own journal and admits remote inputs only after transport delivery.
use super::{fixture::*, simulation, verify};
use nara_net::reelback_core::wire_tags::WIRE_TAG_ARENA_INPUT_BUNDLE;
use nara_net::{
    input::{NaraInputPredictor, QUANTIZED_INPUT_LAYOUT_VERSION},
    participant::SettledHostEffect,
    reelback::{
        simnet::{LinkProfile, SimNetwork},
        wire::SchemaTable,
    },
    reelback_core::*,
    rooms::ArenaHost,
    schema::{HostManifest, NetMode},
    sync_test::SyncLog,
};
pub fn config(player: usize) -> RollbackConfig {
    RollbackConfig {
        player_count: 2,
        local_player: player,
        max_prediction: 12,
        max_input_delay: 2,
        initial_input_delay: 0,
        snapshot_capacity: 32,
        input_capacity: 64,
        settled_log_capacity: 384,
        digest_interval: std::num::NonZeroU32::new(1),
        desync_policy: DesyncPolicy::Halt,
    }
}
pub fn manifest() -> HostManifest {
    HostManifest {
        mode: NetMode::Arena,
        fixed_dt_nanos: DT.as_nanos() as u64,
        seed: SEED,
        input_layout_version: QUANTIZED_INPUT_LAYOUT_VERSION,
        max_seats: 2,
        schema_fingerprint: SchemaTable::new().fingerprint(),
        content_digest: [1; 32],
        ai_nav_digest: [2; 32],
        dictionary_digest: [0; 32],
        quantization_version: 1,
        physics_backend_tag: 3,
        physics_ppm_2d: 0.,
        capacity_3d: Default::default(),
    }
}
use std::{cell::RefCell, collections::BTreeSet, rc::Rc};
// Number accepted fast datagrams below ArenaRoom. A retransmitted input bundle is
// a new packet, while a duplicate from the conditioner keeps its original number.
#[derive(Default)]
struct Counts {
    repair: bool,
    encrypted: bool,
    sent: u64,
    received: BTreeSet<u64>,
    duplicated: u64,
    reordered: u64,
}
struct Meter {
    tail: std::collections::VecDeque<(SessionId, OutboundMessage)>,
    driver: Box<dyn TransportDriver>,
    counts: Rc<RefCell<Counts>>,
}
impl TransportDriver for Meter {
    fn poll(
        &mut self,
        now: Timestamp,
        out: &mut Vec<TransportEvent>,
        budget: PollBudget,
    ) -> PollOutcome {
        // No forward input remains to carry ArenaRoom redundancy after the final tick.
        if std::mem::take(&mut self.counts.borrow_mut().repair) {
            for (s, m) in self.tail.clone() {
                self.try_send(s, m, now).unwrap();
            }
        }
        let first = out.len();
        let result = self.driver.poll(now, out, budget);
        for event in &mut out[first..] {
            if let TransportEvent::Connected { capabilities, .. } = event {
                self.counts.borrow_mut().encrypted = capabilities.encrypted;
            }
            if let TransportEvent::Message(m) = event
                && m.lane == Lane::UnreliableFast
            {
                let id = u64::from_le_bytes(m.payload[..8].try_into().unwrap());
                m.payload = m.payload.try_slice(8..m.payload.len()).unwrap();
                let mut c = self.counts.borrow_mut();
                if !c.received.insert(id) {
                    c.duplicated += 1;
                } else if c.received.last() != Some(&id) {
                    c.reordered += 1;
                }
            }
        }
        result
    }
    fn try_send(
        &mut self,
        s: SessionId,
        mut m: OutboundMessage,
        now: Timestamp,
    ) -> Result<(), RejectedMessage> {
        if m.lane != Lane::UnreliableFast {
            return self.driver.try_send(s, m, now);
        }
        if m.payload.first() == Some(&WIRE_TAG_ARENA_INPUT_BUNDLE) {
            if self.tail.len() == 12 {
                self.tail.pop_front();
            }
            self.tail.push_back((s, m.clone()));
        }
        let mut c = self.counts.borrow_mut();
        let mut payload = Vec::from(c.sent.to_le_bytes());
        payload.extend_from_slice(&m.payload);
        m.payload = payload.into();
        self.driver.try_send(s, m, now).map_err(|mut r| {
            r.message.payload = r
                .message
                .payload
                .try_slice(8..r.message.payload.len())
                .unwrap();
            r
        })?;
        c.sent += 1;
        Ok(())
    }
    fn capabilities(&self, s: SessionId) -> Option<TransportCapabilities> {
        self.driver.capabilities(s)
    }
    fn payload_limits(&self, s: SessionId) -> Option<PayloadLimits> {
        let mut p = self.driver.payload_limits(s)?;
        p.max_unreliable_payload -= 8;
        Some(p)
    }
    fn telemetry(&self, s: SessionId, now: Timestamp) -> Option<TransportTelemetry> {
        self.driver.telemetry(s, now)
    }
    fn disconnect(&mut self, s: SessionId, r: DisconnectReason) {
        self.driver.disconnect(s, r)
    }
    fn flush(&mut self, t: Timestamp) {
        self.driver.flush(t)
    }
}

struct Peer {
    host: ArenaHost<Sim, Input, Meter, NaraInputPredictor>,
    counts: Rc<RefCell<Counts>>,
    published: Vec<SettledHostEffect>,
    bound: bool,
}
impl Peer {
    fn new(player: usize, driver: Box<dyn TransportDriver>) -> Self {
        let counts = Rc::default();
        let host = ArenaHost::new(
            simulation(),
            Meter {
                tail: Default::default(),
                driver,
                counts: Rc::clone(&counts),
            },
            NaraInputPredictor,
            Input::default(),
            config(player),
            manifest(),
            1100,
        )
        .unwrap();
        Self {
            host,
            counts,
            published: vec![],
            bound: false,
        }
    }
    fn poll(&mut self, now: Timestamp) {
        let poll = self.host.poll(now, Default::default());
        for event in poll.events {
            match event {
                ArenaRoomEvent::PeerConnected { session_id, .. } => {
                    self.host
                        .bind_peer_player(
                            session_id,
                            1 - self.host.session().config().local_player,
                            &manifest(),
                        )
                        .unwrap();
                    self.bound = true;
                }
                ArenaRoomEvent::RemoteInputReceived { .. } => {}
                other => panic!("unexpected event {other:?}"),
            }
        }
    }
    fn advance(&mut self, now: Timestamp, index: u64) {
        let s = self.host.session();
        if s.current_frame().get() != s.basis().origin_frame.get() + index {
            return;
        }
        let input = script(index)[s.config().local_player].clone();
        self.host.advance(input, now).unwrap();
        self.host
            .settle_confirmed(|batch| {
                self.published.extend_from_slice(batch);
                Ok(())
            })
            .unwrap();
    }
    fn log(&self) -> SyncLog {
        let s = self.host.session();
        let basis = s.basis();
        let start = basis.origin_frame.get();
        assert_eq!(self.host.settlement.delivered_through(), start + TICKS);
        let samples = (start..start + TICKS)
            .map(|i| {
                let e = s.settled_log().get(CompletedTick(i)).unwrap();
                assert_eq!(e.basis_token, basis.token);
                (e.tick, e.state_digest)
            })
            .collect();
        SyncLog { basis, samples }
    }
}
fn run(
    drivers: [Box<dyn TransportDriver>; 2],
    encrypted: bool,
    mut clock: impl FnMut() -> Timestamp,
) {
    let [a, b] = drivers;
    let mut peers = [Peer::new(0, a), Peer::new(1, b)];
    let mut pump = |peers: &mut [Peer; 2]| {
        let now = clock();
        for p in peers {
            p.poll(now);
        }
        now
    };
    let mut now = pump(&mut peers);
    while !peers.iter().all(|p| p.bound) {
        now = pump(&mut peers);
    }
    let origin = peers[0].host.session().basis().origin_frame.get();
    for i in 0..TICKS {
        for attempt in 0..10000 {
            for p in &mut peers {
                p.advance(now, i);
            }
            if attempt > 0 {
                for p in &peers {
                    p.counts.borrow_mut().repair = true;
                }
            }
            now = pump(&mut peers);
            if peers
                .iter()
                .all(|p| p.host.session().current_frame().get() > origin + i)
            {
                break;
            }
            assert!(attempt < 9999, "unrepaired input at {i}");
        }
        if encrypted {
            while peers.iter().any(|p| {
                p.host.session().all_players_confirmed_through() < Some(BeforeFrame(origin + i))
            }) {
                now = pump(&mut peers);
            }
        }
    }
    let last = Some(BeforeFrame(origin + TICKS - 1));
    for i in 0..10000 {
        if peers
            .iter()
            .all(|p| p.host.session().all_players_confirmed_through() == last)
        {
            break;
        }
        if i % 10 == 9 {
            for p in &peers {
                p.counts.borrow_mut().repair = true;
            }
        }
        now = pump(&mut peers);
    }
    // One unconfirmed forward step reconciles the final remote confirmation.
    for p in &mut peers {
        assert_eq!(p.host.session().all_players_confirmed_through(), last);
        p.advance(now, TICKS);
    }
    for _ in 0..24 {
        pump(&mut peers);
    }
    assert_eq!(peers[0].published, peers[1].published);
    let [first, second] = peers.each_ref().map(Peer::log);
    nara_net::sync_test::SyncTest::new(SEED, TICKS as usize)
        .compare(&first, &second)
        .unwrap();
    for (i, p) in peers.iter().enumerate() {
        let c = p.counts.borrow();
        if encrypted {
            assert!(c.encrypted);
        } else {
            assert!(c.received.len() < peers[1 - i].counts.borrow().sent as usize);
            assert!(c.reordered > 0 && c.duplicated > 0);
            assert!(p.host.session().total_replay_steps() > 0);
        }
    }
    verify(Some(first), std::mem::take(&mut peers[0].published));
}
pub fn chaos() {
    let network = SimNetwork::new(SEED);
    let a = network.create_endpoint();
    let b = network.create_endpoint();
    let profile = LinkProfile {
        one_way_latency_us: 50_000,
        jitter_us: 20_000,
        random_loss_ppm: 75_000,
        burst_enter_ppm: 0,
        reorder_ppm: 80_000,
        reorder_extra_delay_us: 35_000,
        duplicate_ppm: 20_000,
        ..LinkProfile::lan()
    };
    network.try_connect_pair(&a, &b, profile, profile).unwrap();
    let mut t = 0;
    run([Box::new(a), Box::new(b)], false, || {
        t += 16_667;
        Timestamp(t)
    });
}
#[cfg(not(target_family = "wasm"))]
pub fn loopback() {
    use nara_net::drivers::{NaraUdpClient, NaraUdpServer, UdpPsk, UdpServerKeypair};
    use std::time::{Duration, Instant};
    let psk = || UdpPsk::new([17; 32]);
    let auth = manifest()
        .auth_hook(|ticket: &[u8]| {
            if ticket == b"duel" {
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
        Default::default(),
        Timestamp(0),
        Default::default(),
    )
    .unwrap();
    let client = NaraUdpClient::connect(
        server.local_addr().unwrap(),
        server.public_key(),
        psk(),
        manifest().auth_payload(b"duel").unwrap(),
        Default::default(),
        Timestamp(0),
        Default::default(),
    )
    .unwrap();
    let start = Instant::now();
    run([Box::new(server), Box::new(client)], true, || {
        assert!(start.elapsed() < Duration::from_secs(90));
        std::thread::yield_now();
        Timestamp(start.elapsed().as_micros() as u64)
    });
}
