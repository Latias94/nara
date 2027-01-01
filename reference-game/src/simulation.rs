use std::{f32::consts::FRAC_PI_2, time::Duration};

use nara::{
    audio::AudioBusId,
    ecs::{
        Single,
        bevy_ecs::{self, error::Result as SystemResult, message::Message},
        schedule::IntoScheduleConfigs,
    },
    input::replay::ReplayCausalEvent,
    prelude::*,
    scene::{SceneUpdateSet, cooked::PreparedScene},
};

use crate::{
    RunRules,
    arena::{Actor, Arena, ArenaPlan, CELL_COUNT, COURIER, SceneActor, SceneRow, WALLS},
    audio::{ARRIVAL_BUS, Sounds},
    campaign::{Campaign, Sector, resolve_switch},
};

/// Records causal effects only when a headless probe requests them.
#[derive(Default, Resource)]
pub(crate) struct ReplayTrace {
    pub(crate) events: Vec<ReplayCausalEvent>,
    pub(crate) velocity: Vec2,
}

impl ReplayTrace {
    fn event(trace: Option<&mut Self>, kind: &str, target: Option<u64>, payload: &[i64]) {
        if let Some(trace) = trace {
            trace.events.push(ReplayCausalEvent {
                kind: kind.into(),
                actor: Some(1),
                target,
                payload: payload.to_vec(),
            });
        }
    }
}

const HIT_COOLDOWN: Duration = Duration::from_millis(950);
const PLUGIN: PluginId = PluginId::new("night-relay.game");
const DECLARATION: PluginDeclaration = PluginDeclaration::new(PLUGIN, PluginCategory::Runtime);

/// Binds the active scene to the shared fixed-step simulation.
#[derive(Clone, Copy, Debug, Default)]
pub struct GamePlugin;

impl Plugin for GamePlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        let world = app.world_mut()?;
        let instance = world
            .get_resource::<SceneManager>()
            .and_then(SceneManager::main_instance)
            .ok_or_else(|| setup_error("Night Relay requires an active scene"))?;
        bind_arena(world, instance, true).map_err(setup_error)?;
        install_systems(app)
    }
}

pub(crate) fn install_systems(app: &mut App) -> Result<(), PluginError> {
    #[cfg(all(
        feature = "editor-play",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    crate::replay_probe::register_observer(app).map_err(setup_error)?;
    app.add_message::<RunRestarted>()?
        .add_systems(Startup, setup_sounds.in_set(SpatialSet::StartupSetup))?
        .add_systems(CoreStage::TaskUpdate, resolve_switch.after(SceneUpdateSet))?
        .configure_sets(FixedUpdate, Physics2dSet::Step.run_if(simulation_active))?
        .add_systems(
            FixedUpdate,
            (advance_round, sync_actors)
                .chain()
                .in_set(FixedUpdateSet::Simulate)
                .after(Physics2dSet::Step)
                .before(FixedSimSet::AnimationSample)
                .run_if(gameplay_active),
        )?;
    #[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
    app.add_systems(
        nara::app::FrameCleanup,
        crate::campaign::checkpoint_progress.in_set(nara::app::FrameCleanupSet::Prepare),
    )?;
    Ok(())
}

/// Application flow can suspend the game while keeping input and presentation live.
#[derive(Resource)]
pub(crate) struct GameplayActive(pub bool);

pub(crate) fn gameplay_active(active: Option<Res<GameplayActive>>) -> bool {
    active.is_none_or(|active| active.0)
}

// Keep the input and restart path live on the result screen, but freeze world clocks.
pub(crate) fn simulation_active(
    active: Option<Res<GameplayActive>>,
    round: Option<Res<Round>>,
) -> bool {
    gameplay_active(active) && round.is_none_or(|round| round.status() == RoundStatus::Running)
}

#[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
#[derive(Default)]
pub(crate) struct FlightClock {
    suspended_scale: Option<f32>,
}

#[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
impl FlightClock {
    pub(crate) fn set_playing(&mut self, world: &mut World, playing: bool) -> SystemResult {
        world.insert_resource(GameplayActive(playing));
        let mut time = world.resource_mut::<nara::app::RuntimeTimeSettings>();
        if playing {
            if let Some(scale) = self.suspended_scale.take() {
                time.set_time_scale(scale)?;
            }
        } else if self.suspended_scale.is_none() {
            // Keep the host running so the menu can collect input without fixed ticks.
            self.suspended_scale = Some(time.time_scale());
            time.set_time_scale(0.0)?;
            *world.resource_mut::<PilotInput>() = PilotInput::default();
        }
        Ok(())
    }
}

fn setup_error(message: impl ToString) -> PluginError {
    PluginError::SetupFailed {
        plugin: PLUGIN,
        message: message.to_string(),
    }
}

/// Held movement and a restart request consumed by the next fixed tick.
#[derive(Clone, Copy, Debug, Default, Resource)]
pub struct PilotInput {
    pub movement: Vec2,
    pub restart: bool,
}

#[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
impl PilotInput {
    pub(crate) const MOVE: &str = "move";
    pub(crate) const RESTART: &str = "restart";

    pub(crate) fn read_actions(&mut self, actions: &ActionState) {
        self.movement = actions.axis_2d_with_deadzone(Self::MOVE, RadialDeadZone::default());
        self.restart |= actions.just_pressed(Self::RESTART);
    }
}

#[cfg(any(feature = "desktop", all(test, not(target_arch = "wasm32"))))]
pub(crate) fn read_pilot_actions(input: Res<FixedActionState>, mut pilot: ResMut<PilotInput>) {
    pilot.read_actions(&input);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoundStatus {
    Running,
    Escaped,
    Failed(Failure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    TimeExpired,
    ShieldDepleted,
}

#[derive(Message)]
pub(crate) struct RunRestarted;

#[derive(Clone, Debug, PartialEq, Resource)]
pub struct Round {
    status: RoundStatus,
    position: Vec2,
    velocity_limit: f32,
    remaining: Duration,
    shields: u32,
    /// Capacity fixed at launch, even when the next round's rules change.
    shield_capacity: u32,
    wall_contacts: u32,
    pub(crate) elapsed: Duration,
    pub(crate) cooldown: Duration,
    pub(crate) heading: f32,
    pub(crate) moving: bool,
    cells: [bool; CELL_COUNT],
}

impl Round {
    fn new(rules: RunRules, starting_pose: Transform) -> Self {
        Self {
            status: RoundStatus::Running,
            position: starting_pose.xy(),
            velocity_limit: rules.move_speed,
            remaining: Duration::from_secs(u64::from(rules.time_limit_seconds)),
            shields: rules.shield_charges,
            shield_capacity: rules.shield_charges,
            wall_contacts: 0,
            elapsed: Duration::ZERO,
            cooldown: Duration::ZERO,
            heading: starting_pose.z_angle(),
            moving: false,
            cells: [false; CELL_COUNT],
        }
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "desktop"))]
    pub(crate) fn replay_digest(
        &self,
        trace: &ReplayTrace,
    ) -> Result<[u8; 32], nara::input::replay::CanonicalDigestError> {
        let mut digest = nara::input::replay::CanonicalDigest::new("night-relay.fixed-step.v1");
        digest.push_u8(match self.status {
            RoundStatus::Running => 0,
            RoundStatus::Escaped => 1,
            RoundStatus::Failed(Failure::TimeExpired) => 2,
            RoundStatus::Failed(Failure::ShieldDepleted) => 3,
        });
        digest.push_vec2(self.position)?;
        digest.push_vec2(trace.velocity)?;
        digest.push_f32(self.velocity_limit)?;
        digest.push_f32(self.heading)?;
        digest.push_bool(self.moving);
        digest.push_u32(self.shields);
        digest.push_u32(self.wall_contacts);
        for value in [self.remaining, self.elapsed, self.cooldown] {
            digest.push_u64(value.as_secs());
            digest.push_u32(value.subsec_nanos());
        }
        for collected in self.cells {
            digest.push_bool(collected);
        }
        Ok(digest.finish())
    }

    pub fn status(&self) -> RoundStatus {
        self.status
    }

    pub fn position(&self) -> Vec2 {
        self.position
    }

    pub fn remaining(&self) -> Duration {
        self.remaining
    }

    pub fn shields(&self) -> u32 {
        self.shields
    }

    pub fn shield_capacity(&self) -> u32 {
        self.shield_capacity
    }

    pub fn wall_contacts(&self) -> u32 {
        self.wall_contacts
    }

    pub fn collected(&self) -> usize {
        self.cells.iter().filter(|&&collected| collected).count()
    }

    #[cfg(feature = "desktop")]
    pub(crate) const fn collected_cells(&self) -> [bool; CELL_COUNT] {
        self.cells
    }

    pub(crate) fn can_extract(&self) -> bool {
        self.cells.iter().all(|&collected| collected)
    }
}

#[derive(Resource)]
pub(crate) struct PilotCharacter(TopDownCharacter);

impl PilotCharacter {
    pub(crate) fn new(radius: f32) -> Result<Self, nara::physics2d::PhysicsError2d> {
        Ok(Self(TopDownCharacter::new(
            Collider2d::Circle { radius },
            0.1,
        )?))
    }
}

#[derive(Clone, Copy, Resource)]
pub(crate) struct ArenaInstance(pub SceneInstanceId);

pub(crate) fn validate_arena(scene: &PreparedScene<'_>) -> Result<(), String> {
    let plan = ArenaPlan::prepare(scene.rows().map(|row| Ok(SceneRow::from_prepared(row))))?;
    PilotCharacter::new(plan.arena.pilot.radius).map_err(|error| error.to_string())?;
    Ok(())
}

pub(crate) fn bind_arena(
    world: &mut World,
    instance: SceneInstanceId,
    reset_round: bool,
) -> SystemResult {
    let entities = world
        .resource::<SceneManager>()
        .entities(instance)
        .ok_or("the Night Relay scene is not ready")?
        .values()
        .copied()
        .collect::<Vec<_>>();
    let rows = entities.iter().map(|&entity| {
        world
            .get_entity(entity)
            .map(SceneRow::from_entity)
            .map_err(|error| error.to_string())
    });
    let plan = ArenaPlan::prepare(rows)?;
    let character = PilotCharacter::new(plan.arena.pilot.radius)?;
    let (arena, rules) = plan.bind(world, &entities);
    if reset_round {
        world.insert_resource(Round::new(rules, arena.pilot.pose));
        world.insert_resource(PilotInput::default());
    }
    world.insert_resource(arena);
    world.insert_resource(character);
    world.insert_resource(ArenaInstance(instance));
    Ok(())
}

pub(crate) fn setup_sounds(world: &mut World) -> SystemResult {
    let mut mixer = world.resource_mut::<AudioMixer>();
    let effects = mixer
        .bus_settings(&AudioBusId::SFX)
        .ok_or("Night Relay requires the sound effects bus")?;
    let arrival = AudioBusId::new(ARRIVAL_BUS);
    mixer.add_bus(arrival.clone())?;
    mixer.set_bus_volume(&arrival, effects.volume)?;
    let sounds = Sounds::register(world)?;
    world.insert_resource(sounds);
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "The fixed-step system declares its input, physics, audio, and scene access directly to Bevy."
)]
pub(crate) fn advance_round(
    mut commands: Commands,
    mut round: ResMut<Round>,
    mut input: ResMut<PilotInput>,
    rules: Single<&RunRules>,
    (time, mut trace): (Res<FixedTime>, Option<ResMut<ReplayTrace>>),
    (physics, pilot): (Res<PhysicsWorld2d>, Res<PilotCharacter>),
    (arena, instance): (Res<Arena>, Res<ArenaInstance>),
    sounds: Res<Sounds>,
    (campaign, mut scenes): (Option<ResMut<Campaign>>, ResMut<SceneManager>),
) -> SystemResult {
    if let Some(trace) = trace.as_deref_mut() {
        trace.events.clear();
        trace.velocity = Vec2::ZERO;
    }
    if input.restart {
        input.restart = false;
        if campaign
            .as_ref()
            .is_none_or(|campaign| campaign.pending.is_none())
        {
            *round = Round::new(rules.checked()?, arena.pilot.pose);
            commands.write_message(RunRestarted);
            ReplayTrace::event(trace.as_deref_mut(), "restart", None, &[]);
        }
        return Ok(());
    }
    let mut play = |clip| {
        commands.spawn((SceneMember(instance.0), AudioPlayer::one_shot(clip)));
    };
    if round.status != RoundStatus::Running {
        return Ok(());
    }
    let delta = time.delta().min(round.remaining);
    round.elapsed += delta;
    round.remaining -= delta;
    if round.remaining.is_zero() {
        round.status = RoundStatus::Failed(Failure::TimeExpired);
        ReplayTrace::event(trace.as_deref_mut(), "time-expired", None, &[]);
        play(sounds.expired);
        return Ok(());
    }

    let movement = input.movement.clamp_length_max(1.0);
    let displacement = movement * round.velocity_limit * delta.as_secs_f32();
    round.moving = false;
    if displacement != Vec2::ZERO {
        let motion = physics.move_top_down_character_with_filter(
            &pilot.0,
            PhysicsPose2d::new(round.position, 0.0),
            displacement,
            delta,
            PhysicsQueryFilter2d {
                groups: Some(CollisionGroups2d::new(COURIER, WALLS)),
                ..Default::default()
            },
        )?;
        round.position += motion.translation;
        if let Some(trace) = trace.as_deref_mut() {
            trace.velocity = motion.translation / delta.as_secs_f32();
        }
        if motion.collision_count > 0 {
            round.wall_contacts = round.wall_contacts.saturating_add(1);
            ReplayTrace::event(trace.as_deref_mut(), "wall-contact", None, &[]);
        }
        round.moving = motion.translation.length_squared() > 0.0001;
        round.heading = movement.y.atan2(movement.x) - FRAC_PI_2;
    }

    round.cooldown = round.cooldown.saturating_sub(delta);
    let position = round.position;
    let elapsed = round.elapsed.as_secs_f32();
    if round.cooldown.is_zero()
        && let Some(patrol) = arena.patrols.iter().position(|patrol| {
            position.distance_squared(patrol.position(elapsed))
                <= (patrol.radius() + arena.pilot.radius).powi(2)
        })
    {
        round.shields -= 1;
        round.cooldown = HIT_COOLDOWN;
        ReplayTrace::event(
            trace.as_deref_mut(),
            "shield-hit",
            Some(5 + patrol as u64),
            &[i64::from(round.shields)],
        );
        play(sounds.impact);
        if round.shields == 0 {
            round.status = RoundStatus::Failed(Failure::ShieldDepleted);
            ReplayTrace::event(trace.as_deref_mut(), "shield-depleted", None, &[]);
            return Ok(());
        }
    }

    for (index, (collected, cell)) in round.cells.iter_mut().zip(arena.cells).enumerate() {
        if !*collected && position.distance_squared(cell.pose.xy()) < cell.radius.powi(2) {
            *collected = true;
            ReplayTrace::event(
                trace.as_deref_mut(),
                "cell-collected",
                Some(2 + index as u64),
                &[],
            );
            play(sounds.pickup);
        }
    }
    if round.can_extract()
        && position.distance_squared(arena.gate.pose.xy()) < arena.gate.radius.powi(2)
    {
        round.status = RoundStatus::Escaped;
        ReplayTrace::event(trace.as_deref_mut(), "escaped", Some(8), &[]);
        play(sounds.escaped);
        if let Some(mut campaign) = campaign {
            campaign.clear(round.elapsed);
            if campaign.sector == Sector::One {
                campaign.request_sector(&mut scenes, Sector::Two)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn sync_actors(
    round: Res<Round>,
    arena: Res<Arena>,
    mut actors: Query<(&SceneActor, &mut Transform, &mut Visibility)>,
) {
    let age = round.elapsed.as_secs_f32();
    for (actor, mut transform, mut visibility) in &mut actors {
        let mut pose = *transform;
        let hidden = match actor.role {
            Actor::Pilot => {
                pose.set_xy(round.position());
                pose.rotation = Quat::from_rotation_z(round.heading);
                round.status() == RoundStatus::Failed(Failure::ShieldDepleted)
                    || !round.cooldown.is_zero() && ((age * 14.0) as u32).is_multiple_of(2)
            }
            Actor::Cell(index) => {
                pose.rotation =
                    Quat::from_rotation_z(actor.rotation + 0.15 * (age * 4.0 + index as f32).sin());
                round.cells[index]
            }
            Actor::Drone(index) => {
                pose.set_xy(arena.patrols[index].position(age));
                false
            }
            Actor::Gate => false,
        };
        let shown = if hidden {
            Visibility::Hidden
        } else {
            actor.visibility
        };
        if *transform != pose {
            *transform = pose;
        }
        if *visibility != shown {
            *visibility = shown;
        }
    }
}
