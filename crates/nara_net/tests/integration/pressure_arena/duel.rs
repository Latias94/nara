use super::fixture::*;
use nara_net::{
    drivers::*,
    input::{NaraInputPredictor, QUANTIZED_INPUT_LAYOUT_VERSION},
    participant::SettledHostEffect,
    reelback::{
        simnet::{LinkProfile, SimNetwork},
        wire::SchemaTable,
    },
    reelback_core::*,
    rooms::ArenaHost,
    schema::{HostManifest, NetMode},
    sync_test::{SyncLog, SyncTest},
    telemetry::{self, recorder::NetTraceRecorder},
};
use reelback_core::wire_tags::WIRE_TAG_ARENA_INPUT_BUNDLE;
use std::{cell::RefCell, collections::BTreeSet, rc::Rc};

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
        physics_backend_tag: HostManifest::PHYSICS_BACKEND_BARYX_3D,
        physics_ppm_2d: 0.,
        capacity_3d: Default::default(),
    }
}
// Number accepted fast datagrams below ArenaRoom. A retransmitted input bundle is
// a new packet, while a duplicate from the conditioner keeps its original number.
#[derive(Default)]
struct Counts {
    repair: bool,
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
    host: ArenaHost<Sim, Input, FramedEndpoint<Meter>, NaraInputPredictor>,
    counts: Rc<RefCell<Counts>>,
    id: Option<SessionId>,
    trace: NetTraceRecorder,
    desyncs: u64,
    effects: Vec<SettledHostEffect>,
    ordered: Vec<Vec<u8>>,
    snapshot: Option<BulkSnapshot>,
}
impl Peer {
    fn new(player: usize, driver: Box<dyn TransportDriver>, sim: Sim) -> Self {
        let counts = Rc::default();
        let host = ArenaHost::new(
            sim,
            FramedEndpoint::wrap(
                Meter {
                    tail: Default::default(),
                    driver,
                    counts: Rc::clone(&counts),
                },
                Default::default(),
            ),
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
            id: None,
            trace: Default::default(),
            desyncs: 0,
            effects: vec![],
            ordered: vec![],
            snapshot: None,
        }
    }
    fn poll(&mut self, now: Timestamp) {
        let poll = self.host.poll(now, PollBudget::default());
        for e in poll.events {
            match e {
                ArenaRoomEvent::PeerConnected { session_id, .. } => {
                    let remote = 1 - self.host.session().config().local_player;
                    self.host
                        .bind_peer_player(session_id, remote, &manifest())
                        .unwrap();
                    self.id = Some(session_id);
                }
                ArenaRoomEvent::RemoteInputReceived { .. } => {}
                ArenaRoomEvent::DesyncDetected(report) => {
                    self.desyncs += 1;
                    self.trace
                        .begin_tick(self.host.session().current_frame().get());
                    self.trace
                        .record_telemetry_event(TelemetryEvent::DesyncDetected {
                            peer: PeerId((1 - self.host.session().config().local_player) as u32),
                            tick: report.detected_tick,
                        });
                    self.trace.finish_tick();
                }
                other => panic!("arena desync or failed connection: {other:?}"),
            }
        }
        for m in poll.control {
            assert_eq!(m.lane, Lane::ReliableOrdered);
            self.ordered.push(m.payload.into_vec());
        }
        for m in poll.bulk {
            if let Some(snapshot) = self.host.receive_bulk(&m).unwrap() {
                assert!(self.snapshot.replace(snapshot).is_none());
            }
        }
    }
    fn advance(&mut self, now: Timestamp, frame: u64) -> bool {
        let s = self.host.session();
        assert_eq!(s.current_frame(), BeforeFrame(frame));
        let input = script(frame)[s.config().local_player].clone();
        let before = s.total_replay_steps();
        let result = self.host.advance(input, now);
        let s = self.host.session();
        let replayed_steps = u32::try_from(s.total_replay_steps() - before).unwrap();
        assert!(replayed_steps <= 12);
        let advanced = matches!(result, Ok(AdvanceOutcome::Advanced { .. }));
        if !advanced && replayed_steps == 0 {
            result.unwrap();
            return false;
        }
        let committed = s.frontier().committed();
        self.trace.begin_tick(frame);
        self.trace.record_session(
            telemetry::NetMode::ModeAArena,
            telemetry::NetSessionHealth::InGame,
            committed.map(|t| t.0),
        );
        if replayed_steps > 0 {
            self.trace.record_rollback(
                BeforeFrame(frame - u64::from(replayed_steps)),
                replayed_steps,
            );
        }
        self.trace.finish_tick();
        result.unwrap();
        if !advanced {
            return false;
        }
        let generation = self.host.simulation().unwrap().inner.restore_generation();
        self.host
            .settle(
                generation,
                |sim| Ok(world_mut(sim)),
                |batch| {
                    self.effects.extend_from_slice(batch);
                    Ok(())
                },
            )
            .unwrap();
        true
    }
    fn log(&self) -> SyncLog {
        let s = self.host.session();
        assert_eq!(s.status(), SessionStatus::Running);
        assert_eq!(self.host.settlement.delivered_through(), TICKS);
        let duel: Vec<_> = self.effects.iter().filter(|e| e.source == "duel").collect();
        assert_eq!(duel.len(), TICKS as usize);
        for (tick, e) in (1..=TICKS).zip(duel) {
            assert_eq!(e.settled_nara_tick, tick);
            assert_eq!(
                e.payload,
                (tick + self.host.simulation().unwrap().origin).to_le_bytes()
            );
        }
        let trace = self.trace.snapshot();
        assert_eq!(trace.desync_count, self.desyncs);
        assert_eq!(trace.desync_count, 0);
        assert_eq!(trace.total_replay_steps, s.total_replay_steps());
        assert_eq!(trace.trace_frames_retained, Some(120));
        assert_eq!(
            self.trace.trace().frames()[0].tick,
            CompletedTick(TICKS - 119)
        );
        assert_eq!(trace.settled_tick, Some(TICKS - 1));
        SyncLog {
            basis: s.basis(),
            samples: (0..TICKS)
                .map(|i| {
                    let e = s.settled_log().get(CompletedTick(i)).unwrap();
                    assert_eq!(e.basis_token, s.basis().token);
                    (e.tick, e.state_digest)
                })
                .collect(),
        }
    }
}

pub fn chaos(
    factory: impl Fn() -> Sim,
    checkpoint: &[u8],
) -> (SyncLog, Vec<SettledHostEffect>, Vec<u8>) {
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
    let mut clock = 0;
    duel(
        factory,
        [Box::new(a), Box::new(b)],
        checkpoint,
        true,
        || {
            clock += 1000;
            Timestamp(clock)
        },
    )
}
pub fn duel(
    factory: impl Fn() -> Sim,
    drivers: [Box<dyn TransportDriver>; 2],
    checkpoint: &[u8],
    chaos: bool,
    mut clock: impl FnMut() -> Timestamp,
) -> (SyncLog, Vec<SettledHostEffect>, Vec<u8>) {
    let [a, b] = drivers;
    let mut pair = [Peer::new(0, a, factory()), Peer::new(1, b, factory())];
    let mut pump = |pair: &mut [Peer; 2]| {
        let now = clock();
        for p in pair {
            p.poll(now);
        }
        now
    };
    let mut now = pump(&mut pair);
    for _ in 0..100_000 {
        if pair.iter().all(|p| p.id.is_some()) {
            break;
        }
        now = pump(&mut pair);
    }
    assert!(pair.iter().all(|p| p.id.is_some()));
    let id = pair[0].id.unwrap();
    let anchor = BulkAnchor {
        transfer_id: 42,
        basis: pair[0].host.session().basis(),
        frame: BeforeFrame(120),
    };
    for frame in 0..TICKS {
        if frame == 120 {
            for i in [1, 2] {
                pair[0]
                    .host
                    .send_control(id, OutboundMessage::reliable_ordered(vec![i]), now)
                    .unwrap();
            }
            if !checkpoint.is_empty() {
                let mut chunks = 0;
                pair[0]
                    .host
                    .queue_bulk(id, anchor, checkpoint.into())
                    .unwrap();
                loop {
                    chunks += 1;
                    match pair[0]
                        .host
                        .send_bulk_chunk(id, anchor.transfer_id)
                        .unwrap()
                    {
                        BulkSendStatus::Sent => {}
                        BulkSendStatus::Completed => break,
                        other => panic!("unexpected bulk status {other:?}"),
                    }
                }
                assert!(chunks > 1);
                eprintln!("portable bytes={} chunks={chunks}", checkpoint.len());
            }
        }
        for attempt in 0..=60 {
            let mut advanced = true;
            for p in &mut pair {
                if p.host.session().current_frame() == BeforeFrame(frame) {
                    advanced &= p.advance(now, frame);
                }
            }
            if advanced {
                break;
            }
            assert!(attempt < 60, "unrepaired gap at {frame}");
            for _ in 0..16 {
                now = pump(&mut pair);
            }
        }
        if chaos {
            for _ in 0..if frame % 3 == 0 { 16 } else { 17 } {
                now = pump(&mut pair);
            }
        } else {
            while pair.iter().any(|p| {
                p.host.session().all_players_confirmed_through() < Some(BeforeFrame(frame))
            }) {
                now = pump(&mut pair);
            }
        }
    }
    // Poll the trailing datagrams before a single unconfirmed advance reconciles tick 360.
    for ms in 0..1000 {
        if chaos && ms % 150 == 149 {
            for p in &pair {
                p.counts.borrow_mut().repair = true;
            }
        }
        now = pump(&mut pair);
        if pair.iter().all(|p| {
            p.host.session().all_players_confirmed_through() == Some(BeforeFrame(TICKS - 1))
        }) && pair[1].ordered.len() == 2
            && (checkpoint.is_empty() || pair[1].snapshot.is_some())
        {
            break;
        }
    }
    for p in &mut pair {
        assert_eq!(
            p.host.session().all_players_confirmed_through(),
            Some(BeforeFrame(TICKS - 1))
        );
        assert!(p.advance(now, TICKS));
    }
    // Include the last input ACKs in the loss accounting (two one-way delays).
    for _ in 0..400 {
        pump(&mut pair);
    }
    assert_eq!(pair[1].ordered, [vec![1], vec![2]]);
    let bytes = pair[1]
        .snapshot
        .take()
        .map(|s| {
            assert_eq!(s.anchor, anchor);
            s.bytes
        })
        .unwrap_or_default();
    assert_eq!(bytes, checkpoint);
    let log = pair[0].log();
    SyncTest::new(SEED, TICKS as usize)
        .compare(&log, &pair[1].log())
        .unwrap();
    assert_eq!(pair[0].effects, pair[1].effects);
    if chaos {
        let mut totals = [0u64; 4];
        for i in 0..2 {
            let c = pair[i].counts.borrow();
            let delivered = c.received.len() as u64;
            let dropped = pair[1 - i].counts.borrow().sent - delivered;
            for (sum, n) in totals
                .iter_mut()
                .zip([delivered, dropped, c.reordered, c.duplicated])
            {
                assert!(n > 0);
                *sum += n;
            }
            assert!(pair[i].trace.snapshot().rollback_count > 0);
            assert!(pair[i].host.session().total_replay_steps() > 0);
        }
        eprintln!(
            "chaos delivered/dropped/reordered/duplicated={totals:?} rollbacks={:?}",
            pair.each_ref().map(|p| p.trace.snapshot().rollback_count)
        );
    }
    (log, std::mem::take(&mut pair[0].effects), bytes)
}

#[test]
fn controlled_divergence_reaches_trace_and_observation() {
    let driver = InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
    let client = ClientAsDriver::new(driver.connect_local_client(vec![]));
    let mut bad = super::simulation();
    world_mut(&mut bad)
        .resource_mut::<nara_net::rollback::NetworkBindings>()
        .next_spawn = 42;
    let mut pair = [
        Peer::new(0, Box::new(driver), super::simulation()),
        Peer::new(1, Box::new(client), bad),
    ];
    for i in 0..16 {
        let now = Timestamp::from_millis(i * 16);
        for p in &mut pair {
            p.poll(now);
        }
        if pair.iter().any(|p| p.desyncs > 0) {
            break;
        }
        if pair.iter().all(|p| p.id.is_some()) {
            for p in &mut pair {
                p.advance(now, p.host.session().current_frame().get());
            }
        }
    }
    let p = pair
        .iter()
        .find(|p| p.desyncs > 0)
        .expect("real desync event");
    assert_eq!(p.trace.snapshot().desync_count, p.desyncs);
    let records = p
        .trace
        .trace()
        .frames()
        .iter()
        .flat_map(|frame| &frame.events)
        .filter(|event| {
            matches!(
                event,
                reelback_trace::TraceEventPayload::Builtin(
                    reelback_trace::BuiltinTraceEvent::DesyncDetected { .. }
                )
            )
        })
        .count();
    assert_eq!(records as u64, p.desyncs);
}
