//! Two independent fixed worlds. Only the delayed receiver publishes sound effects.
use super::net_pose::NetPose2d;
use super::*;
use nara::net::{
    input::QUANTIZED_INPUT_LAYOUT_VERSION,
    reelback::simnet::{LinkProfile, SimDriver, SimNetwork},
    reelback_core::{
        AdvanceOutcome, ArenaRoomEvent, DesyncPolicy, EntityKey, OutboundMessage, RollbackConfig,
        SessionId, Timestamp,
    },
    timeline::{
        before_frame_nara_tick, nara_tick_as_completed_tick, next_nara_tick, settled_to_nara_tick,
    },
};
use nara_app::{FixedBytes, FixedCheckpoint};
use nara_input::RecordedActions;
use std::collections::VecDeque;

const WINDOW: u16 = 32;
const SEED: u64 = 0xA2D;
const MTU: usize = 1200;
type Peer = ArenaHost<
    NaraSimulation<QuantizedInputFrame>,
    QuantizedInputFrame,
    SimDriver,
    NaraInputPredictor,
>;
const LOCAL: InputSeatId = InputSeatId::PRIMARY;
const REMOTE: InputSeatId = InputSeatId::new(1);
pub const LIMIT: Vec2 = Vec2::new(12., 4.75);

// Physical loadouts are constant during the duel. A restore that spuriously writes
// either component makes Changed count an extra ship, breaking digest parity.
#[derive(Component, Clone)]
struct Pilot(InputSeatId);
impl FixedCheckpoint for Pilot {
    const KEY: &'static str = "arena.pilot";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self.0 == saved.0
    }
    fn encode(&self, _: &World, _: Entity, bytes: &mut FixedBytes<'_>) {
        bytes.u64(self.0.get().into());
    }
}

#[derive(Clone, PartialEq)]
pub struct Pulse {
    pub pos: Vec2,
    pub velocity: Vec2,
    pub seat: usize,
    born: u64,
    lane: i8,
}

#[derive(Default, Resource, Clone, PartialEq)]
pub struct Combat {
    pub tick: u64,
    pub changed: u64,
    pub ships: [NetPose2d; 2],
    previous_opponent: Vec2,
    pub score: [u64; 2],
    pub hit_at: [Option<u64>; 2],
    last_shot: [u64; 2],
    pub pulses: Vec<Pulse>,
}

impl Combat {
    pub fn ship_position(&self, seat: usize) -> Vec2 {
        self.ships[seat].translation
    }
}

const HIT: &str = "arena.hit";

fn body_key(index: usize) -> EntityKey {
    EntityKey::try_from_raw(index as u64 + 1, 1).expect("six arena bodies")
}

fn steer(input: Res<FixedActionState>, mut pilots: Query<(&Pilot, &mut Velocity2d)>) {
    for (pilot, mut velocity) in &mut pilots {
        let drive = input.for_seat(pilot.0).axis_2d("drive");
        let (speed, response) = if pilot.0 == REMOTE {
            (9., 0.32)
        } else {
            (6., 0.14)
        };
        velocity.linear = velocity.linear.lerp(drive * speed, response);
    }
}

fn battle(
    input: Res<FixedActionState>,
    pilots: Query<(&Pilot, &Transform)>,
    changed: Query<(), Changed<Pilot>>,
    mut combat: ResMut<Combat>,
    mut effects: ResMut<StagedEffects>,
) {
    let state = &mut *combat;
    state.tick += 1;
    let tick = state.tick;
    // The final forward step sees the corrected pose at the previous boundary.
    state.previous_opponent = state.ship_position(1);
    state.changed += changed.iter().count() as u64;
    for (pilot, pose) in &pilots {
        state.ships[pilot.0.get() as usize] = (*pose).into();
    }
    for (seat, id) in [LOCAL, REMOTE].into_iter().enumerate() {
        if input.for_seat(id).pressed("pulse") && tick - state.last_shot[seat] >= 16 {
            state.last_shot[seat] = tick;
            let pos = state.ship_position(seat);
            let aim = (state.ship_position(1 - seat) - pos).normalize_or_zero();
            for lane in -1..=1 {
                state.pulses.push(Pulse {
                    seat,
                    pos,
                    born: tick,
                    lane,
                    velocity: Vec2::from_angle(lane as f32 * 0.29).rotate(aim) * 19.,
                });
            }
        }
    }
    state.pulses.retain_mut(|pulse| {
        pulse.pos += pulse.velocity * FixedTime::DEFAULT_TIMESTEP.as_secs_f32();
        for axis in 0..2 {
            if pulse.pos[axis].abs() > LIMIT[axis] {
                pulse.velocity[axis] *= -1.;
                pulse.pos[axis] = pulse.pos[axis].clamp(-LIMIT[axis], LIMIT[axis]);
            }
        }
        let seat = pulse.seat;
        if pulse
            .pos
            .distance_squared(state.ships[1 - seat].translation)
            < 0.88 * 0.88
        {
            state.score[seat] += 1;
            state.hit_at[1 - seat] = Some(tick);
            // Shooter, launch tick and lane identify a shot across corrected trajectories.
            let shooter = body_key(4 + seat);
            let mut shot = vec![seat as u8, pulse.lane as u8];
            shot.extend(pulse.born.to_le_bytes());
            effects
                .emit(shooter, HIT, shot)
                .expect("bounded shots per pilot");
            return false;
        }
        tick - pulse.born < 105
    });
}

fn peer(driver: SimDriver, local_player: usize, manifest: HostManifest) -> DemoResult<Peer> {
    let mut app = App::new();
    let mut physics =
        PhysicsWorld2d::new_networked_baryx(FixedTime::DEFAULT_TIMESTEP.as_secs_f32())?;
    app.add_plugins((InputPlugin, SpatialPlugin, Physics2dPlugin::baryx()))?
        .init_resource::<Combat>()?;
    install_peer_systems(&mut app)?;
    app.register_fixed_checkpoint::<Pilot>()?;
    let world = app.world_mut()?;
    for (i, sign) in [-1., 1.].into_iter().enumerate() {
        for axis in 0..2 {
            let mut center = Vec2::ZERO;
            center[axis] = sign * (LIMIT[axis] + 0.5);
            let mut size = LIMIT * 2. + Vec2::splat(2.);
            size[axis] = 1.;
            let wall = world
                .spawn((
                    RigidBody2d::Static,
                    Transform::from_translation(center.extend(0.0)),
                    Collider2d::rect(size),
                    PhysicsMaterial::new(0., 1.),
                ))
                .id();
            physics.register_networked_entity(wall, body_key(i * 2 + axis), 1)?;
        }
        let ship = world
            .spawn((
                Pilot([LOCAL, REMOTE][i]),
                Transform::from_xy(sign * 6.8, sign * 1.2),
                RigidBody2d::Dynamic,
                GravityScale2d(0.),
                Velocity2d::default(),
                Collider2d::circle(0.69),
                PhysicsMaterial::new(0., 1.),
            ))
            .id();
        physics.register_networked_entity(ship, body_key(4 + i), 1)?;
    }
    world.insert_resource(physics);
    let mut runner = RollbackWorldRunner::new_with_policy(app, RollbackAdmissionPolicy::Strict)?;
    runner.register_resource::<Combat>("arena.combat", |game, digest| {
        digest.push_u64(game.tick);
        digest.push_u64(game.changed);
        digest.push_vec2(game.previous_opponent)?;
        for i in 0..2 {
            digest.push_u64(game.score[i]);
            digest.push_u64(game.last_shot[i]);
            digest.push_u64(game.hit_at[i].unwrap_or_default());
            digest.push_vec2(game.ships[i].translation)?;
            digest.push_f32(game.ships[i].angle)?;
        }
        digest.push_u64(game.pulses.len() as u64);
        for p in &game.pulses {
            digest.push_u64(p.born);
            digest.push_u64(p.seat as u64);
            digest.push_u64(p.lane as u64);
            digest.push_vec2(p.pos)?;
            digest.push_vec2(p.velocity)?;
        }
        Ok(())
    })?;
    let audit = runner.coverage_audit();
    assert!(audit.is_same_world_ready(), "{audit:?}");
    Ok(ArenaHost::new(
        NaraSimulation::new(runner)?,
        driver,
        NaraInputPredictor,
        QuantizedInputFrame::default(),
        RollbackConfig {
            player_count: 2,
            local_player,
            max_prediction: if local_player == 1 { 0 } else { WINDOW },
            max_input_delay: 0,
            initial_input_delay: 0,
            snapshot_capacity: usize::from(WINDOW) + 1,
            input_capacity: usize::from(WINDOW) * 2,
            settled_log_capacity: usize::from(WINDOW) * 2,
            digest_interval: std::num::NonZeroU32::new(1),
            desync_policy: DesyncPolicy::Halt,
        },
        manifest,
        MTU,
    )?)
}

fn actions(seat: InputSeatId, drive: Vec2, fire: bool) -> RecordedActions {
    let held = |name, value| {
        (
            seat,
            ActionId::new(name).unwrap(),
            ActionContext::gameplay(),
            value,
        )
    };
    RecordedActions::from_parts(
        std::iter::once(held(
            "drive",
            ActionValue::axis2d(drive.clamp_length_max(1.)),
        ))
        .chain(fire.then(|| held("pulse", ActionValue::pressed()))),
        [],
        [],
    )
    .expect("finite arena controls")
}

/// Positions at the same tick immediately before and after replay.
#[derive(Clone, Copy)]
pub struct Correction {
    pub before: Vec2,
    pub after: Vec2,
    pub received: u64,
}

fn profile(lag_ms: u64) -> LinkProfile {
    LinkProfile {
        one_way_latency_us: lag_ms * 1000,
        jitter_us: 0,
        max_unreliable_payload: MTU,
        ..LinkProfile::lan()
    }
}

fn poll(peer: &mut Peer, now: Timestamp) -> Result<(), NetError> {
    let report = peer.poll(now, Default::default());
    for event in report.events {
        match event {
            ArenaRoomEvent::RemoteInputReceived { .. } => (),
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

pub struct Match {
    a: Peer,
    b: Peer,
    network: SimNetwork,
    sender: SimDriver,
    session: SessionId,
    now: Timestamp,
    active_lag_ms: u64,
    expected_hits: VecDeque<NaraEffect>,
    matching: u64,
    pub lag_ms: u64,
    pub burst: u64,
    pub rewinds: u64,
    pub arcs: VecDeque<(u64, u64)>,
    pub correction: Option<Correction>,
    pub last_replay: Option<(u64, u64)>,
    remote_drive: Vec2,
    next_turn: u64,
    pub forced_turn: Option<u64>,
    pub show_ghosts: bool,
    pub force_manual: bool,
    pub confirmed: u64,
    pub digests: [[u8; 32]; 2],
    pub delivered: [u64; 2],
    pub duplicates: u64,
    manual_until: u64,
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
            schema_fingerprint: NetPose2d::schema_table().fingerprint(),
            content_digest: *blake3::hash(b"nara.rollback_arena_2d.duel.v1").as_bytes(),
            ai_nav_digest: [0; 32],
            dictionary_digest: [0; 32],
            quantization_version: 1,
            physics_backend_tag: HostManifest::PHYSICS_BACKEND_BARYX_2D,
            physics_ppm_2d: 1.,
            capacity_3d: Default::default(),
        };
        let mut a = peer(sender.clone(), 1, manifest.clone())?;
        let mut b = peer(receiver, 0, manifest.clone())?;
        let now = Timestamp::ZERO;
        for (host, id) in [(&mut a, session), (&mut b, return_path)] {
            let connected = host.poll(now, Default::default());
            if !matches!(connected.events.as_slice(), [ArenaRoomEvent::PeerConnected { session_id, .. }] if *session_id == id)
            {
                return Err("SimNet connection failed".into());
            }
            host.send_control(
                id,
                OutboundMessage::reliable_ordered(manifest.encode()?),
                now,
            )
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
            matching: 0,
            lag_ms: 0,
            burst: 0,
            rewinds: 0,
            arcs: VecDeque::new(),
            correction: None,
            last_replay: None,
            remote_drive: Vec2::new(-0.8, -0.6),
            next_turn: 41,
            forced_turn: None,
            show_ghosts: true,
            force_manual: false,
            confirmed: 0,
            digests: [[0; 32]; 2],
            delivered: [0; 2],
            duplicates: 0,
            manual_until: 0,
        })
    }
    #[cfg(any(test, not(target_arch = "wasm32")))]
    pub fn check_rollback(&self) {
        assert!(!self.desynced());
        let physics = self
            .b
            .simulation()
            .expect("active receiver")
            .runner()
            .app()
            .world()
            .resource::<PhysicsWorld2d>();
        assert!(physics.is_networked_baryx());
        assert!(physics.networked_host().unwrap().recycled_pool_len() > 0);
    }
    pub fn game(&self) -> &Combat {
        self.b
            .simulation()
            .expect("active receiver")
            .runner()
            .app()
            .world()
            .resource()
    }
    pub fn reference(&self) -> &Combat {
        self.a
            .simulation()
            .expect("active reference")
            .runner()
            .app()
            .world()
            .resource()
    }
    pub fn matching(&self) -> u64 {
        self.matching
    }
    pub fn desynced(&self) -> bool {
        self.matching < self.confirmed
    }
    pub fn in_flight(&self) -> u64 {
        let session = self.b.session();
        let received = session.all_players_confirmed_through().map_or(0, |frame| {
            before_frame_nara_tick(frame).expect("stepped input frame")
        });
        session.current_frame().get().saturating_sub(received)
    }
    pub fn force_turn(&mut self) {
        self.lag_ms = 160;
        // The first tick confirms the spawn handshake before any delayed inputs.
        self.forced_turn = Some((self.game().tick + 1).max(2));
    }
    fn opponent(&mut self, tick: u64) -> RecordedActions {
        // Hold each course long enough for last-input prediction to converge after a turn.
        let pos = self.reference().ship_position(1);
        if self.forced_turn == Some(tick) {
            let reverse = -self.remote_drive;
            let near_wall = (pos + reverse * 2.).abs().cmpgt(LIMIT - Vec2::splat(0.8));
            self.remote_drive = if near_wall.any() {
                let side = reverse.perp();
                if pos.dot(side) > 0. { -side } else { side }
            } else {
                reverse
            };
            self.next_turn = tick + 40;
        } else if tick == self.next_turn {
            self.remote_drive = Vec2::new(0.8 * (6. - pos.x).signum(), -0.6 * pos.y.signum());
            self.next_turn += 40;
        }
        actions(REMOTE, self.remote_drive, true)
    }
    pub fn cycle_lag(&mut self) {
        self.lag_ms = match self.lag_ms {
            0 => 80,
            80 => 120,
            120 => 160,
            _ => 0,
        };
    }
    pub fn is_manual(&self) -> bool {
        self.force_manual || (self.manual_until > 0 && self.reference().tick <= self.manual_until)
    }
    pub fn toggle_control_mode(&mut self) {
        if self.is_manual() {
            self.force_manual = false;
            self.manual_until = 0;
        } else {
            self.force_manual = true;
        }
    }

    pub fn advance(&mut self, movement: Vec2, fire: bool) -> Result<(), NetError> {
        let tick = next_nara_tick(self.reference().tick)?;
        let t = tick as f32 / 60.;
        if movement != Vec2::ZERO || fire {
            self.manual_until = tick + 90;
        }
        let autopilot = !self.force_manual && tick > self.manual_until;
        let drive = if autopilot {
            Vec2::new(0.42 * (t * 1.36).cos(), 0.93 * (t * 1.95).cos())
        } else {
            movement
        };
        let local = actions(LOCAL, drive, fire || autopilot);
        let remote = self.opponent(tick);
        let local = QuantizedInputFrame::from_recorded_actions(&local, false, vec![])?;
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
        self.now = self.now.saturating_add_micros(step_us + drain * 1000);
        let now = self.now;
        // The lockstep peer sends first. Its retry reuses the same frozen frame once
        // the predicting peer's input arrives over the zero-latency return path.
        if self.a.advance(remote.clone(), now)? != AdvanceOutcome::WaitingForInputs {
            return Err(NetError::InvalidConfig(
                "reference advanced before local input",
            ));
        }
        if tick > 1 && self.burst > 0 && self.in_flight() < u64::from(WINDOW) - 1 {
            self.burst -= 1;
        } else {
            poll(&mut self.b, now)?;
        }
        let before = self.game().ship_position(1);
        let AdvanceOutcome::Advanced {
            replayed_steps,
            committed,
            ..
        } = self.b.advance(local, now)?
        else {
            return Err(NetError::InvalidConfig("arena exceeded prediction window"));
        };
        poll(&mut self.a, now)?;
        if !matches!(
            self.a.advance(remote, now)?,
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
            let replay = (tick - u64::from(replayed_steps), tick - 1);
            self.arcs.push_back(replay);
            self.last_replay = Some(replay);
            self.correction = Some(Correction {
                before,
                after: self.game().previous_opponent,
                received: tick,
            });
        }
        self.arcs.retain(|(_, end)| end + 80 >= tick);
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
            self.digests = [digest(&self.a)?, digest(&self.b)?];
            self.confirmed = i;
            if self.digests[0] != self.digests[1] {
                return Ok(());
            }
            self.matching = i;
        }
        self.a.settle_confirmed(|hits| {
            self.expected_hits.extend(hits.iter().cloned());
            Ok(())
        })?;
        self.b.settle_confirmed(|hits| {
            for hit in hits {
                if hit.source != HIT || self.expected_hits.pop_front().as_ref() != Some(hit) {
                    self.duplicates += 1;
                } else {
                    self.delivered[usize::from(hit.payload[0])] += 1;
                }
            }
            Ok(())
        })?;
        assert!(
            self.expected_hits
                .front()
                .is_none_or(|hit| hit.settled_nara_tick > through),
            "missing hit through {through}"
        );
        assert_eq!(
            self.duplicates, 0,
            "unexpected confirmed hit through {through}"
        );
        Ok(())
    }
}

fn install_peer_systems(app: &mut App) -> DemoResult {
    app.add_systems(FixedUpdate, steer.in_set(FixedSimSet::GameplayIntent))?
        .add_systems(
            FixedUpdate,
            battle
                .in_set(FixedUpdateSet::Simulate)
                .after(Physics2dSet::Step),
        )?;
    Ok(())
}

#[cfg(test)]
#[test]
fn rollback_peer_schedules_have_no_ambiguities() {
    let mut app = App::new();
    install_peer_systems(&mut app).unwrap();
    for stage in [Update, FixedUpdate] {
        let report = app.inspect_schedule(stage).unwrap();
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
}

#[cfg(test)]
#[test]
fn interactive_lag_captures_pre_rewind_snaps_with_full_parity() {
    let mut duel = Match::new().unwrap();
    assert!(duel.show_ghosts);
    duel.cycle_lag();
    assert_eq!(duel.lag_ms, 80);
    duel.cycle_lag();
    assert_eq!(duel.lag_ms, 120);
    duel.cycle_lag();
    assert_eq!(duel.lag_ms, 160);
    duel.cycle_lag();
    assert_eq!(duel.lag_ms, 0);

    duel.lag_ms = 120;
    let mut saw_snap = false;
    let mut saw_divergence = false;
    let mut before_burst = 0;
    for tick in 0..140 {
        if tick == 90 {
            before_burst = duel.confirmed;
            duel.burst = 4;
        }
        duel.advance(Vec2::ZERO, false).unwrap();
        if (90..94).contains(&tick) {
            assert_eq!(duel.confirmed, before_burst);
        } else if tick == 94 {
            assert_eq!(duel.confirmed, before_burst + 5);
        }
        if duel.correction.is_some_and(|c| c.before != c.after) {
            saw_snap = true;
        }
        if duel
            .game()
            .ship_position(1)
            .distance(duel.reference().ship_position(1))
            > 0.08
        {
            saw_divergence = true;
        }
    }
    assert!(
        saw_snap,
        "expected corrected opponent position under 120ms lag"
    );
    assert!(
        saw_divergence,
        "expected Peer B prediction to diverge from Peer A under lag"
    );
    assert!(duel.rewinds > 0);
    duel.check_rollback();
    assert_eq!(duel.duplicates, 0);
    assert_eq!(duel.game().changed, 2);
    assert_eq!(duel.reference().changed, 2);

    duel.lag_ms = 0;
    duel.advance(Vec2::ZERO, false).unwrap();
    assert_eq!(duel.confirmed, duel.game().tick);
    assert_eq!(duel.delivered, duel.reference().score);
    assert_eq!(duel.duplicates, 0);
}

#[cfg(test)]
#[test]
fn gallery_timing_drains_the_delayed_link_without_republishing_hits() {
    let mut duel = Match::new().unwrap();
    for tick in 1_u64..=118 {
        if tick == 104 {
            duel.force_turn();
        }
        duel.advance(Vec2::ZERO, false).unwrap();
        assert_eq!(duel.matching(), duel.confirmed);
        assert_eq!(duel.reference().tick, tick);
        assert_eq!(duel.in_flight(), tick.saturating_sub(103).min(10));
        if tick <= 103 {
            assert!(duel.game() == duel.reference());
            assert_eq!(duel.rewinds, 0);
        } else if tick == 113 {
            assert_eq!(duel.confirmed, 103);
            assert_eq!(duel.rewinds, 0);
            assert!(
                duel.game()
                    .ship_position(1)
                    .distance(duel.reference().ship_position(1))
                    > 1.
            );
        } else if tick >= 114 {
            assert_eq!(duel.last_replay, Some((104, 113)));
            assert!(duel.game() == duel.reference());
        }
        duel.b
            .settle_confirmed(|_| panic!("published twice at tick {tick}"))
            .unwrap();
    }
    duel.lag_ms = 0;
    duel.advance(Vec2::ZERO, false).unwrap();
    assert_eq!((duel.matching(), duel.in_flight()), (119, 0));
    assert!(duel.expected_hits.is_empty());
    assert_ne!(duel.delivered, [0, 0]);
    assert_eq!(duel.delivered, duel.reference().score);
}

#[cfg(test)]
#[test]
fn first_digest_mismatch_freezes_the_failed_sample_until_reset() {
    let mut duel = Match::new().unwrap();
    let mut controls = Controls::default();
    controls.step(&mut duel).unwrap();
    // Perturb one registered resource. The next real session digest must catch it.
    duel.b
        .simulation_mut()
        .unwrap()
        .runner_mut()
        .app_mut()
        .world_mut()
        .unwrap()
        .resource_mut::<Combat>()
        .score[0] += 1;
    controls.step(&mut duel).unwrap();
    assert!(duel.desynced());
    assert_ne!(duel.digests[0], duel.digests[1]);
    assert_eq!((duel.matching(), duel.confirmed), (1, 2));
    controls.step(&mut duel).unwrap();
    assert_eq!(duel.game().tick, 2);
    controls.apply(&mut duel, HudAction::Reset).unwrap();
    controls.step(&mut duel).unwrap();
    assert!(!duel.desynced());
    assert_eq!((duel.matching(), duel.confirmed), (1, 1));
}
