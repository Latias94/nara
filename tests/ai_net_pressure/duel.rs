//! Drive two effectful rollback sessions on absolute Nara ticks. Each side retains
//! its own journal and admits remote inputs only after transport delivery.
use super::{fixture::*, simulation, verify};
use nara_net::{
    input::{NaraInputPredictor, QUANTIZED_INPUT_LAYOUT_VERSION},
    participant::{AuthorityDomain, SettledHostEffect},
    reelback::{
        simnet::{LinkProfile, SimNetwork},
        wire::SchemaTable,
    },
    reelback_core::*,
    rollback::NaraSnapshot,
    rooms::{ArenaBackend, SettlementCoordinator},
    schema::{HostManifest, NetMode},
    sync_test::SyncLog,
};
pub fn config(player: usize) -> RollbackConfig {
    RollbackConfig {
        mode: SessionMode::DeterministicRollback,
        player_count: 2,
        local_player: player,
        max_prediction: 12,
        max_input_delay: 2,
        initial_input_delay: 0,
        snapshot_capacity: 32,
        input_capacity: 64,
        settled_log_capacity: 384,
        digest_interval: 1,
        match_seed: SEED,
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
#[derive(Default)]
struct Packets {
    sent: u64,
    received: std::collections::BTreeSet<u64>,
    reordered: u64,
    duplicated: u64,
}
struct Peer {
    packets: Packets,
    sim: Sim,
    session: RollbackSession<NaraSnapshot, Input, SettledHostEffect>,
    coordinator: SettlementCoordinator,
    published: Vec<SettledHostEffect>,
    received: [bool; TICKS as usize],
    remote: Option<SessionId>,
    driver: Box<dyn TransportDriver>,
    rollbacks: usize,
}
const DOMAIN: AuthorityDomain = AuthorityDomain::ArenaCommitted;
impl Peer {
    fn new(seat: usize, driver: Box<dyn TransportDriver>) -> Self {
        let mut sim = simulation();
        let mut session = RollbackSession::new(config(seat), Input::default()).unwrap();
        let mut coordinator = SettlementCoordinator::new(DOMAIN, sim.tick().unwrap().0);
        sim.register_host(&manifest(), &mut coordinator).unwrap();
        session.initialize_from_host(&mut sim).unwrap();
        Self {
            sim,
            session,
            coordinator,
            published: Vec::new(),
            received: [false; TICKS as usize],
            remote: None,
            driver,
            rollbacks: 0,
            packets: Packets::default(),
        }
    }
    fn poll(&mut self, now: Timestamp, encrypted: bool) {
        let mut events = vec![];
        let _ = self.driver.poll(now, &mut events, Default::default());
        for event in events {
            match event {
                TransportEvent::Connecting { .. } => {}
                TransportEvent::Connected {
                    session,
                    capabilities,
                    ..
                } => {
                    assert!(!encrypted || capabilities.encrypted);
                    assert!(self.remote.replace(session).is_none());
                }
                TransportEvent::Message(m) => {
                    assert_eq!(m.lane, Lane::UnreliableFast);
                    let id = u64::from_le_bytes(m.payload[..8].try_into().unwrap());
                    if !self.packets.received.insert(id) {
                        self.packets.duplicated += 1;
                    } else if self.packets.received.last() != Some(&id) {
                        self.packets.reordered += 1;
                    }
                    let frame = u64::from_le_bytes(m.payload[8..16].try_into().unwrap());
                    let index = (frame - self.session.basis().origin_frame.0) as usize;
                    if !std::mem::replace(&mut self.received[index], true) {
                        let input = Input::decode_input(&m.payload[16..]).unwrap();
                        self.session
                            .try_receive_remote_input(
                                1 - self.session.config().local_player,
                                BeforeFrame(frame),
                                input,
                            )
                            .unwrap();
                    }
                }
                other => panic!("transport failure {other:?}"),
            }
        }
    }
    fn send(&mut self, now: Timestamp, index: u64) {
        let mut data = self.packets.sent.to_le_bytes().to_vec();
        data.extend_from_slice(&(self.session.basis().origin_frame.0 + index).to_le_bytes());
        Input::encode_input(
            &script(index)[self.session.config().local_player],
            &mut data,
        )
        .unwrap();
        self.driver
            .try_send(
                self.remote.unwrap(),
                OutboundMessage::fast_input(data, None),
            )
            .unwrap();
        self.packets.sent += 1;
        self.driver.flush(now);
    }
    fn advance(&mut self, index: u64) {
        let local = &script(index)[self.session.config().local_player];
        self.session.submit_local_input(local.clone()).unwrap();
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
        self.sim.commit_local(local).unwrap();
    }
    fn reconcile(&mut self) {
        let result = self
            .session
            .execute_reconcile_effectful(&mut self.sim, &NaraInputPredictor, &mut NoopTelemetrySink)
            .unwrap();
        if matches!(result, ReconcileOutcome::Replayed { .. }) {
            self.rollbacks += 1;
        }
        let generation = self.sim.restore_generation();
        if let Some(t) = self.session.frontier().committed {
            self.coordinator
                .settle(
                    world_mut(&mut self.sim),
                    Some(DOMAIN),
                    t,
                    generation,
                    self.session.effects_mut(),
                    |batch| {
                        self.published.extend_from_slice(batch);
                        Ok(())
                    },
                )
                .unwrap();
        }
    }
    fn log(&self) -> SyncLog {
        let basis = self.session.basis();
        let start = basis.origin_frame.0;
        assert_eq!(self.session.status(), SessionStatus::Running);
        assert_eq!(self.coordinator.delivered_through(), start + TICKS);
        let samples = (start..start + TICKS)
            .map(|i| {
                let e = self.session.settled_log().get(CompletedTick(i)).unwrap();
                assert_eq!(e.basis_token, basis.token);
                (e.tick, e.state_digest)
            })
            .collect();
        SyncLog { basis, samples }
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        self.session.close(&mut self.sim);
    }
}
fn run(
    drivers: [Box<dyn TransportDriver>; 2],
    encrypted: bool,
    mut clock: impl FnMut() -> Timestamp,
) {
    let [a, b] = drivers;
    let mut peers = [Peer::new(0, a), Peer::new(1, b)];
    let mut index = 0;
    for round in 0..5000 {
        let now = clock();
        for p in &mut peers {
            p.poll(now, encrypted);
        }
        if peers.iter().any(|p| p.remote.is_none()) {
            continue;
        }
        for peer in &mut peers {
            peer.reconcile();
        }
        // Repair holes on the same unreliable path. Hold the next input at the
        // edge of the prediction window, even when one peer is already caught up.
        let mut ready = true;
        for i in 0..2 {
            if let Some(gap) = peers[i].received[..index as usize].iter().position(|v| !v) {
                let age = index - gap as u64;
                if (age >= 8 || index == TICKS) && round % 3 == 0 {
                    peers[1 - i].send(now, gap as u64);
                }
                ready &= age < 12 && index < TICKS;
            }
        }
        if !ready {
            continue;
        }
        if index == TICKS {
            break;
        }
        for p in &mut peers {
            p.send(now, index);
            p.advance(index);
        }
        index += 1;
    }
    assert_eq!(index, TICKS);
    assert_eq!(peers[0].published, peers[1].published);
    let [first, second] = peers.each_ref().map(Peer::log);
    nara_net::sync_test::SyncTest::new(SEED, TICKS as usize)
        .compare(&first, &second)
        .unwrap();
    if !encrypted {
        // Drain outstanding retransmissions past the maximum link delay.
        for _ in 0..10 {
            let now = clock();
            for peer in &mut peers {
                peer.poll(now, false);
            }
        }
        let mut totals = [0; 4];
        for (i, p) in peers.iter().enumerate() {
            let delivered = p.packets.received.len() as u64;
            let dropped = peers[1 - i].packets.sent - delivered;
            for (sum, count) in totals.iter_mut().zip([
                delivered,
                dropped,
                p.packets.reordered,
                p.packets.duplicated,
            ]) {
                assert!(count > 0);
                *sum += count;
            }
        }
        let counts = peers.each_ref().map(|p| p.rollbacks);
        assert!(counts.iter().all(|&n| n > 0));
        eprintln!(
            "AI chaos delivered/dropped/reordered/duplicated={totals:?} rollbacks={counts:?}"
        );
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
    use nara_net::drivers::{NaraUdpClient, NaraUdpServer, UdpPsk};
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
        psk(),
        auth,
        Default::default(),
        Timestamp(0),
        Default::default(),
    )
    .unwrap();
    let client = NaraUdpClient::connect(
        server.local_addr().unwrap(),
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
