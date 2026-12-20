//! Two independent fixed worlds. Only the delayed receiver publishes sound effects.
use super::*;
use nara_app::{ConfirmedEffectQueue, FixedBytes, FixedCheckpoint};
use nara_input::RecordedActions;
use nara_net::{NetError, NetTick};
use std::collections::VecDeque;

const WINDOW: u32 = 32;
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
    pub ships: [Vec2; 2],
    pub score: [u64; 2],
    pub hit_at: [Option<u64>; 2],
    last_shot: [u64; 2],
    pub pulses: Vec<Pulse>,
}

// Shooter, launch tick and lane identify a shot across corrected trajectories.
type ShotId = (usize, u64, i8);
type Effects = ConfirmedEffectQueue<usize, ShotId>;

fn steer(input: Res<FixedActionState>, mut pilots: Query<(&Pilot, &mut Velocity2d)>) {
    for (pilot, mut velocity) in &mut pilots {
        let drive = input.for_seat(pilot.0).axis_2d("drive");
        velocity.linear = velocity.linear.lerp(drive * 6., 0.14);
    }
}

fn battle(
    input: Res<FixedActionState>,
    pilots: Query<(&Pilot, &Transform2d)>,
    changed: Query<(), Changed<Pilot>>,
    mut combat: ResMut<Combat>,
    mut effects: ResMut<Effects>,
) {
    let state = &mut *combat;
    state.tick += 1;
    let tick = state.tick;
    // The first replay step invalidates the entire speculative suffix.
    effects.rollback_from(tick);
    state.changed += changed.iter().count() as u64;
    for (pilot, pose) in &pilots {
        state.ships[pilot.0.get() as usize] = pose.translation;
    }
    for (seat, id) in [LOCAL, REMOTE].into_iter().enumerate() {
        if input.for_seat(id).pressed("pulse") && tick - state.last_shot[seat] >= 16 {
            state.last_shot[seat] = tick;
            let pos = state.ships[seat];
            let aim = (state.ships[1 - seat] - pos).normalize_or_zero();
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
        if pulse.pos.distance_squared(state.ships[1 - seat]) < 0.88 * 0.88 {
            state.score[seat] += 1;
            state.hit_at[1 - seat] = Some(tick);
            effects.enqueue(tick, (seat, pulse.born, pulse.lane), seat);
            return false;
        }
        tick - pulse.born < 105
    });
}

fn peer() -> DemoResult<RollbackSession> {
    let mut app = App::new();
    app.add_plugins((InputPlugin, Physics2dPlugin))?
        .init_resource::<Combat>()?
        .init_resource::<Effects>()?;
    install_peer_systems(&mut app)?;
    app.register_fixed_checkpoint::<Pilot>()?;
    let world = app.world_mut()?;
    let identity = |index: u8| {
        nara_scene::EntityIdentity(
            format!("76d5195b-c927-4bf9-9129-72f57aace1{index:02x}")
                .parse()
                .unwrap(),
        )
    };
    for (i, sign) in [-1., 1.].into_iter().enumerate() {
        for axis in 0..2 {
            let mut center = Vec2::ZERO;
            center[axis] = sign * (LIMIT[axis] + 0.5);
            let mut size = LIMIT * 2. + Vec2::splat(2.);
            size[axis] = 1.;
            world.spawn((
                identity((i * 2 + axis) as u8),
                Transform2d::from_translation(center),
                Collider2d::rect(size),
                PhysicsMaterial2d::new(0., 1.),
            ));
        }
        world.spawn((
            identity(4 + i as u8),
            Pilot([LOCAL, REMOTE][i]),
            Transform2d::from_xy(sign * 6.8, sign * 1.2),
            RigidBody2d::Dynamic,
            GravityScale2d(0.),
            Velocity2d::default(),
            Collider2d::circle(0.69),
            PhysicsMaterial2d::new(0., 1.),
        ));
    }
    let audit = RollbackPlan::default().audit(&app);
    assert!(!audit.has_incompatible(), "{audit}");
    let mut runner = RollbackWorldRunner::new(app)?;
    runner.register_resource::<Combat>("arena.combat", |game, digest| {
        digest.push_u64(game.tick);
        digest.push_u64(game.changed);
        for i in 0..2 {
            digest.push_u64(game.score[i]);
            digest.push_u64(game.last_shot[i]);
            digest.push_u64(game.hit_at[i].unwrap_or_default());
            digest.push_vec2(game.ships[i])?;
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
    Ok(RollbackSession::new(
        RollbackConfig {
            fixed_dt: FixedTime::DEFAULT_TIMESTEP,
            max_rollback_ticks: WINDOW,
            input_delay_ticks: 0,
            seat_count: 2,
        },
        runner,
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

pub struct Match {
    a: RollbackSession,
    b: RollbackSession,
    transit: VecDeque<(NetTick, RecordedActions)>,
    expected_hits: VecDeque<(u64, ShotId)>,
    pub lag_ms: u64,
    pub burst: u64,
    pub rewinds: u64,
    pub arcs: VecDeque<(u64, u64)>,
    pub pre_rewind_ships: Option<([Vec2; 2], u64, u64)>,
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
        Ok(Self {
            a: peer()?,
            b: peer()?,
            transit: VecDeque::new(),
            expected_hits: VecDeque::new(),
            lag_ms: 0,
            burst: 0,
            rewinds: 0,
            arcs: VecDeque::new(),
            pre_rewind_ships: None,
            show_ghosts: true,
            force_manual: false,
            confirmed: 0,
            digests: [[0; 32]; 2],
            delivered: [0; 2],
            duplicates: 0,
            manual_until: 0,
        })
    }
    pub fn game(&self) -> &Combat {
        self.b.app().world().resource()
    }
    pub fn reference(&self) -> &Combat {
        self.a.app().world().resource()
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
        self.force_manual || (self.manual_until > 0 && self.a.current_tick().0 <= self.manual_until)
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
        let tick = self.a.current_tick().0 + 1;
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
        // Crisp periodic evasive jukes emulate real player directional taps so
        // network latency produces unmistakably visible prediction ghosts and snaps.
        let juke_x = if (tick / 27).is_multiple_of(2) {
            0.85
        } else {
            -0.85
        };
        let juke_y = if ((tick + 11) / 19).is_multiple_of(2) {
            0.95
        } else {
            -0.95
        };
        let remote = actions(
            REMOTE,
            Vec2::new(
                (juke_x - 0.25 * (t * 1.29).cos()).clamp(-1.0, 1.0),
                (juke_y - 0.20 * (t * 1.63).cos()).clamp(-1.0, 1.0),
            ),
            true,
        );
        let now = NetTick(tick);
        self.a
            .submit_inputs([(LOCAL, now, local.clone()), (REMOTE, now, remote.clone())])?;
        self.a.advance()?;
        // The lockstep peer is the oracle for the exact hit IDs, even when
        // multiple projectiles score on the same tick.
        let mut effects = self.a.app_mut().world_mut()?.resource_mut::<Effects>();
        for hit in effects.confirm_through(tick) {
            self.expected_hits.push_back((hit.tick, hit.key));
        }
        effects.retain_confirmed_window(tick.saturating_sub(WINDOW.into()));
        self.b.submit_input(LOCAL, now, local)?;
        self.transit.push_back((now, remote));
        // Jitter coalesces successive packets. L blocks four full fixed steps,
        // then releases the burst on top of the configured baseline latency.
        // Tick 1 completes the initial spawn handshake so ECS initial-spawn
        // Changed<Pilot> observations are confirmed before latency/rollbacks begin.
        let lag = if tick <= 1 {
            0
        } else {
            (self.lag_ms * 60 + 500) / 1000
        };
        let keep = if self.burst > 0 {
            self.burst -= 1;
            self.transit.len()
        } else if lag > 0 && tick % 4 == 1 {
            lag as usize + 1
        } else {
            lag as usize
        };
        let count = self
            .transit
            .len()
            .saturating_sub(keep.min(WINDOW as usize - 1));
        let pre_ships = self.game().ships;
        let mut rewound_from = None;
        if count > 0
            && let Some(from) = self.b.submit_inputs(
                self.transit
                    .drain(..count)
                    .map(|(at, input)| (REMOTE, at, input)),
            )?
        {
            self.rewinds += 1;
            self.arcs.push_back((from.0, tick - 1));
            rewound_from = Some(from.0);
        }
        self.arcs.retain(|(_, end)| end + 80 >= tick);
        self.b.advance()?;
        if let Some(from) = rewound_from {
            let rewind_depth = tick.saturating_sub(from);
            let post_ships = self.game().ships;
            let moved = pre_ships[0]
                .distance(post_ships[0])
                .max(pre_ships[1].distance(post_ships[1]));
            if moved > 0.05 || self.pre_rewind_ships.is_none() {
                self.pre_rewind_ships = Some((pre_ships, tick, rewind_depth));
            }
        }
        if let Some((_, at, _)) = self.pre_rewind_ships
            && tick.saturating_sub(at) > 36
        {
            self.pre_rewind_ships = None;
        }
        let through = self.b.confirmed_through().0;
        for i in self.confirmed + 1..=through {
            let at = NetTick(i);
            let confirmed =
                |session: &RollbackSession| session.digest_record(at).unwrap().confirmed.unwrap();
            let peer_a_confirmed_digest = confirmed(&self.a);
            let peer_b_confirmed_digest = confirmed(&self.b);
            assert_eq!(
                peer_a_confirmed_digest, peer_b_confirmed_digest,
                "desync at tick {i}"
            );
            self.b
                .receive_authoritative_digest(at, peer_a_confirmed_digest)?;
            self.digests = [peer_a_confirmed_digest, peer_b_confirmed_digest];
            let mut effects = self.b.app_mut().world_mut()?.resource_mut::<Effects>();
            for event in effects.confirm_through(i) {
                if self.expected_hits.pop_front() != Some((event.tick, event.key)) {
                    self.duplicates += 1;
                }
                self.delivered[event.payload] += 1;
                // Simulate a redundant delivery from the peer after confirmation.
                effects.enqueue(event.tick, event.key, event.payload);
            }
            self.duplicates += effects.confirm_through(i).len() as u64;
            effects.retain_confirmed_window(i.saturating_sub(WINDOW.into()));
            assert!(
                self.expected_hits.front().is_none_or(|(at, _)| *at > i),
                "missing hit at {i}"
            );
            assert_eq!(self.duplicates, 0, "unexpected confirmed hit at {i}");
        }
        self.confirmed = through;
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
    for tick in 0..140 {
        if tick == 90 {
            duel.burst = 4;
        }
        duel.advance(Vec2::ZERO, false).unwrap();
        if duel.pre_rewind_ships.is_some_and(|(_, _, depth)| depth > 0) {
            saw_snap = true;
        }
        if duel.game().ships[1].distance(duel.reference().ships[1]) > 0.08 {
            saw_divergence = true;
        }
    }
    assert!(
        saw_snap,
        "expected pre_rewind_ships snap capture under 120ms lag"
    );
    assert!(
        saw_divergence,
        "expected Peer B prediction to diverge from Peer A under lag"
    );
    assert!(duel.rewinds > 0);
    assert_eq!(duel.duplicates, 0);
    assert_eq!(duel.game().changed, 2);
    assert_eq!(duel.reference().changed, 2);

    duel.lag_ms = 0;
    duel.advance(Vec2::ZERO, false).unwrap();
    assert_eq!(duel.confirmed, duel.game().tick);
    assert_eq!(duel.delivered, duel.reference().score);
    assert_eq!(duel.duplicates, 0);
}
