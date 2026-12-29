use super::*;
use nara::net::{
    input::QUANTIZED_INPUT_LAYOUT_VERSION,
    reelback::simnet::{LinkProfile, SimDriver, SimNetwork},
    reelback_core::{
        AdvanceOutcome, ArenaRoomEvent, DesyncPolicy, OutboundMessage, RollbackConfig, SessionId,
        SessionMode, Timestamp,
    },
    timeline::{nara_tick_as_completed_tick, next_nara_tick, settled_to_nara_tick},
};
use nara_input::RecordedActions;
use std::collections::VecDeque;

const WINDOW: u16 = 32;
const SEED: u64 = 0x118A;
const MTU: usize = 1200;
type Peer = ArenaHost<
    NaraSimulation<QuantizedInputFrame>,
    QuantizedInputFrame,
    SimDriver,
    NaraInputPredictor,
>;

const REMOTE: InputSeatId = InputSeatId::new(1);
use crate::sound::Sound;
use nara::net::presentation::{Pose3d, ReconcileDelta, VisualEpoch, VisualSmoothing3d};
fn peer(driver: SimDriver, local_player: usize, manifest: HostManifest) -> DemoResult<Peer> {
    let runner = sim::runner(local_player == 0)?;
    Ok(ArenaHost::new(
        NaraSimulation::new(runner)?,
        driver,
        NaraInputPredictor,
        QuantizedInputFrame::default(),
        RollbackConfig {
            mode: SessionMode::DeterministicRollback,
            player_count: 2,
            local_player,
            max_prediction: if local_player == 1 { 0 } else { WINDOW },
            max_input_delay: 0,
            initial_input_delay: 0,
            snapshot_capacity: usize::from(WINDOW) + 1,
            input_capacity: usize::from(WINDOW) * 2,
            settled_log_capacity: usize::from(WINDOW) * 2,
            digest_interval: 1,
            match_seed: SEED,
            desync_policy: DesyncPolicy::Halt,
        },
        manifest,
        MTU,
    )?)
}

fn actions(seat: InputSeatId, drive: Vec2, fire: bool, strike: bool) -> RecordedActions {
    let held = |name, value| {
        (
            seat,
            ActionId::new(name).unwrap(),
            ActionContext::gameplay(),
            value,
        )
    };
    let drive_value = ActionValue::axis2d(drive.clamp_length_max(1.));
    RecordedActions::from_parts(
        std::iter::once(held("drive", drive_value))
            .chain(fire.then(|| held("fire", ActionValue::pressed())))
            .chain(strike.then(|| held("strike", ActionValue::pressed()))),
        [],
        [],
    )
    .and_then(|actions| actions.with_continuous(std::iter::once(held("drive", drive_value))))
    .expect("finite arena controls")
}

fn profile(lag_ms: u64) -> LinkProfile {
    LinkProfile {
        one_way_latency_us: lag_ms * 1000,
        jitter_us: if lag_ms == 0 { 0 } else { 16_000 },
        max_unreliable_payload: MTU,
        ..LinkProfile::lan()
    }
}

fn poll(peer: &mut Peer, now: Timestamp) -> Result<(), NetError> {
    let report = peer.poll(now, Default::default());
    for event in report.events {
        match event {
            ArenaRoomEvent::RemoteInputReceived { .. } => (),
            ArenaRoomEvent::RollbackAborted(abort) => {
                return Err(NetError::Rollback(Box::new(abort)));
            }
            other => {
                return Err(NetError::Transport(format!(
                    "unexpected arena event: {other:?}"
                )));
            }
        }
    }
    if report.outcome.has_pending_work {
        return Err(NetError::InvalidConfig("arena poll budget exhausted"));
    }
    Ok(())
}

fn advance_peer(
    peer: &mut Peer,
    input: QuantizedInputFrame,
    now: Timestamp,
) -> Result<AdvanceOutcome, NetError> {
    let result = peer.advance(input, now);
    if result.is_err() {
        // A failed backend step reports the complete abort on the next poll.
        poll(peer, now)?;
    }
    result
}

pub struct Match {
    a: Box<Peer>,
    b: Box<Peer>,
    network: SimNetwork,
    sender: SimDriver,
    session: SessionId,
    now: Timestamp,
    active_lag_ms: u64,
    expected_hits: VecDeque<NaraEffect>,

    pub lag_ms: u64,
    pub rewinds: u64,
    pub confirmed: u64,
    pub digests: [[u8; 32]; 2],
    pub sound: Sound,
    tracks: Vec<VisualSmoothing3d>,
    pub shown: Vec<Pose3d>,
    pub offset: f32,
    decay_frame: u8,
}
fn epoch(i: usize) -> VisualEpoch {
    VisualEpoch {
        entity: sim::identity(i).0,
        teleport_epoch: 0,
        resync_generation: 0,
    }
}
impl Match {
    pub fn new() -> DemoResult<Self> {
        let network = SimNetwork::new(SEED);
        let sender = network.create_endpoint();
        let receiver = network.create_endpoint();
        let (session, return_path) = network
            .try_connect_pair(&sender, &receiver, profile(0), profile(0))
            .map_err(|error| NetError::Transport(format!("SimNet: {error:?}")))?;
        let manifest = HostManifest {
            mode: NetMode::Arena,
            fixed_dt_nanos: FixedTime::DEFAULT_TIMESTEP.as_nanos() as u64,
            seed: SEED,
            input_layout_version: QUANTIZED_INPUT_LAYOUT_VERSION,
            max_seats: 2,
            schema_fingerprint: nara::net::reelback::wire::SchemaTable::new().fingerprint(),
            content_digest: *blake3::hash(b"nara.iron_bastion.v1").as_bytes(),
            ai_nav_digest: *blake3::hash(b"bridge.orca.regiments.v1").as_bytes(),
            dictionary_digest: [0; 32],
            quantization_version: 1,
            physics_backend_tag: 3,
            physics_ppm_2d: 0.,
            capacity_3d: Default::default(),
        };
        let mut a = Box::new(peer(sender.clone(), 1, manifest.clone())?);
        let mut b = Box::new(peer(receiver, 0, manifest.clone())?);
        let now = Timestamp::ZERO;
        for (host, id) in [(&mut a, session), (&mut b, return_path)] {
            let connected = host.poll(now, Default::default());
            if !matches!(connected.events.as_slice(), [ArenaRoomEvent::PeerConnected { session_id }] if *session_id == id)
            {
                return Err("SimNet connection failed".into());
            }
            host.send_control(id, OutboundMessage::reliable_ordered(manifest.encode()?))
                .map_err(|e| NetError::Transport(format!("manifest: {:?}", e.error)))?;
        }
        // A flushes first. B receives A's manifest and flushes its own in the same poll.
        poll(&mut a, now)?;
        for (host, id, player) in [(&mut b, return_path, 1), (&mut a, session, 0)] {
            let received = host.poll(now, Default::default()).control;
            let [message] = received.as_slice() else {
                return Err("missing SimNet manifest".into());
            };
            host.bind_peer_player(id, player, &HostManifest::decode(&message.payload)?)?;
        }
        Ok(Self {
            a,
            b,
            network,
            sender,
            session,
            now,
            active_lag_ms: 0,
            expected_hits: VecDeque::new(),

            lag_ms: 0,
            rewinds: 0,
            confirmed: 0,
            digests: [[0; 32]; 2],
            sound: Sound::default(),
            tracks: (0..BODIES)
                .map(|i| VisualSmoothing3d::new(epoch(i)))
                .collect(),
            shown: vec![],
            offset: 0.,
            decay_frame: 4,
        })
    }
    pub fn game(&self) -> &State {
        self.b
            .simulation()
            .expect("active receiver")
            .runner()
            .app()
            .world()
            .resource()
    }
    pub fn reference(&self) -> &State {
        self.a
            .simulation()
            .expect("active reference")
            .runner()
            .app()
            .world()
            .resource()
    }
    pub fn in_flight(&self) -> u64 {
        self.reference().tick - self.confirmed
    }
    pub fn present(&mut self) {
        let state = self.game().poses.clone();
        self.offset = 0.;
        self.shown.clear();
        for (track, p) in self.tracks.iter_mut().zip(state) {
            // Reelback divides the residual by 1 + 12 * dt. Choose the
            // four samples to retain 75%, 50%, 25%, then zero of a correction.
            let left = 4 - self.decay_frame;
            if left == 1 {
                track.snap(epoch(self.shown.len()));
            }
            let dt = 1. / (12. * f32::from(left.saturating_sub(1).max(1)));
            let pose = track.sample(sim::pose(p), Vec3::ZERO, dt);
            self.offset = self.offset.max(pose.position.distance(p.translation));
            self.shown.push(pose);
        }
        self.decay_frame = (self.decay_frame + 1).min(4);
    }
    pub fn advance(&mut self, input: Orders) -> Result<(), NetError> {
        let tick = next_nara_tick(self.reference().tick)?;
        let local = QuantizedInputFrame::default();
        let remote = actions(REMOTE, input.drive, input.fire, input.strike);
        let remote = QuantizedInputFrame::from_recorded_actions(&remote, false, vec![])?;
        // Confirm initial spawn observations before introducing latency. SimNet keeps
        // existing delivery dates, so advance only the network clock by the reduction
        // in latency (at most 160 ms). One bounded poll then drains the due packets.
        let lag = if tick == 1 { 0 } else { self.lag_ms };
        let drain = self.active_lag_ms.saturating_sub(lag);
        if lag != self.active_lag_ms {
            if !self
                .network
                .set_link_profile(&self.sender, self.session, profile(lag))
            {
                return Err(NetError::InvalidConfig("arena link closed"));
            }
            self.active_lag_ms = lag;
        }
        let step_us = FixedTime::DEFAULT_TIMESTEP.as_micros() as u64;
        self.now = self
            .now
            .saturating_add_micros(step_us + if drain == 0 { 0 } else { (drain + 16) * 1000 });
        let now = self.now;
        // The lockstep peer sends first. Its retry reuses the same frozen frame once
        // the predicting peer's input arrives over the zero-latency return path.
        if advance_peer(&mut self.a, remote.clone(), now)? != AdvanceOutcome::WaitingForInputs {
            return Err(NetError::InvalidConfig(
                "reference advanced before local input",
            ));
        }
        poll(&mut self.b, now)?;
        let before = self.game().poses.clone();
        let AdvanceOutcome::Advanced {
            replayed_steps,
            committed,
            ..
        } = advance_peer(&mut self.b, local, now)?
        else {
            return Err(NetError::InvalidConfig("arena exceeded prediction window"));
        };
        poll(&mut self.a, now)?;
        if !matches!(
            advance_peer(&mut self.a, remote, now)?,
            AdvanceOutcome::Advanced {
                replayed_steps: 0,
                ..
            }
        ) {
            return Err(NetError::InvalidConfig(
                "missing local input on return path",
            ));
        }
        if replayed_steps > 0 {
            self.rewinds += 1;
            self.decay_frame = 0;
            let at = nara_tick_as_completed_tick(tick - 1)?;
            let corrected = self.game().previous.clone();
            for (i, track) in self.tracks.iter_mut().enumerate() {
                track.consume_reconcile_delta(ReconcileDelta {
                    transaction: self.rewinds,
                    epoch: epoch(i),
                    old: (at, sim::pose(before[i])),
                    corrected: (at, sim::pose(corrected[i])),
                });
            }
        }
        let through = committed
            .map(settled_to_nara_tick)
            .transpose()?
            .unwrap_or(0);
        for i in self.confirmed + 1..=through {
            let at = nara_tick_as_completed_tick(i)?;
            let digest = |peer: &Peer| {
                peer.session()
                    .settled_log()
                    .get(at)
                    .map(|entry| entry.state_digest)
                    .ok_or(NetError::InvalidConfig("missing settled arena digest"))
            };
            // Fold each complete 256-bit sample into the displayed history.
            // Check both the raw sample and the prefix on every confirmed tick.
            let samples = [digest(&self.a)?, digest(&self.b)?];
            if samples[0] != samples[1] {
                return Err(NetError::Transport(format!("state divergence at tick {i}")));
            }
            for (history, sample) in self.digests.iter_mut().zip(samples) {
                let mut hash = blake3::Hasher::new();
                hash.update(history)
                    .update(&i.to_le_bytes())
                    .update(&sample);
                *history = *hash.finalize().as_bytes();
            }
            self.confirmed = i;
            if self.digests[0] != self.digests[1] {
                return Err(NetError::InvalidConfig("settled siege digest mismatch"));
            }
        }
        self.a.settle_confirmed(|hits| {
            self.expected_hits.extend(hits.iter().cloned());
            Ok(())
        })?;
        self.b.settle_confirmed(|hits| {
            for hit in hits {
                if self.expected_hits.pop_front().as_ref() != Some(hit) {
                    return Err(NetError::InvalidConfig("siege effect mismatch"));
                }
                self.sound.settled += 1;
            }
            Ok(())
        })?;
        if self
            .expected_hits
            .front()
            .is_some_and(|e| e.settled_nara_tick <= through)
        {
            return Err(NetError::InvalidConfig("missing siege effect"));
        }
        let simulation = self.b.simulation_mut().expect("live receiver");
        let generation = simulation.restore_generation();
        let rows = std::mem::take(
            &mut simulation
                .runner_mut()
                .app_mut()
                .world_mut()?
                .resource_mut::<sound::Batch>()
                .0,
        );
        self.sound
            .reconcile(
                rows,
                tick - u64::from(replayed_steps),
                tick,
                generation,
                self.confirmed,
            )
            .map_err(|e| NetError::Transport(e.to_string()))?;
        Ok(())
    }
}
