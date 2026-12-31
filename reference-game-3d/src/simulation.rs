use std::{error::Error, f32::consts::FRAC_PI_2, time::Duration};

use nara::{
    app::{App, CoreStage, FixedTime, FixedUpdateSet},
    core::{Quat, Vec3},
    ecs::{
        Commands, Component, Entity, Query, Res, ResMut, Resource, World,
        bevy_ecs::{
            self,
            error::BevyError,
            message::{Message, MessageReader, MessageWriter},
            schedule::SystemSet,
        },
        schedule::IntoScheduleConfigs,
    },
    input::{
        ActionContext, ActionMapBuilder, ActionMaps, Axis2dBinding, FixedActionState,
        GamepadButton, InputBinding, InputContextLayer, KeyCode, ModalPolicy, PausePolicy,
        replay::ReplayCausalEvent,
    },
    physics3d::{
        Ccd3d, CharacterConfig3d, CharacterController3d, Collider3d, CollisionGroups3d, Damping3d,
        ExternalForce3d, GravityScale3d, Joint3d, JointKind3d, Physics3dSet, PhysicsPose3d,
        PhysicsQueryFilter3d, PhysicsWorld3d, RigidBody3d, Sensor3d, SensorEvent3d, Teleport3d,
        Velocity3d,
    },
    scene::{
        RegisterSceneComponent, SceneManager,
        components::Collider3dSource,
        spatial::{ChildOf, Transform, Visibility},
        switch_scene_sync,
    },
};

#[cfg(not(target_arch = "wasm32"))]
use nara::ecs::bevy_ecs::message::Messages;
#[cfg(not(target_arch = "wasm32"))]
use nara::input::{ButtonTransitionPhase, InputEdge, InputEdgeKind, InputSeatId, InputWindowId};
#[cfg(not(target_arch = "wasm32"))]
use nara::{
    DefaultPlugins,
    asset::{AssetAppExt, RuntimeAssetSource},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub(crate) struct AdvanceRun;

type GameResult<T> = Result<T, Box<dyn Error>>;

pub(crate) const VAULT_SCENE: &str = "0193f300-657f-7000-8000-000000000101";
pub(crate) const STATION: &str = "0193f300-657f-7000-8000-000000000115";
pub(crate) const AMBER_CELL: &str = "0193f300-657f-7000-8000-000000000116";
pub(crate) use crate::level_geometry::{GATE_CENTER, GATE_HALF};
pub(crate) const RELAY_CENTER: Vec3 = Vec3::new(1.72, 1.18, -1.66);
pub(crate) const RELAY_HALF: Vec3 = Vec3::new(0.22, 0.23, 0.06);
pub(crate) const EXIT_CENTER: Vec3 = Vec3::new(0.0, 0.85, -5.50);
pub(crate) const EXIT_HALF: Vec3 = Vec3::new(0.95, 0.85, 0.40);
#[cfg(not(target_arch = "wasm32"))]
const RIDGE_CENTER: Vec3 = crate::level_geometry::VAULT_GEOMETRY.ridge.center;
#[cfg(not(target_arch = "wasm32"))]
const RIDGE_HALF: Vec3 = crate::level_geometry::VAULT_GEOMETRY.ridge.half_extents;

pub(crate) const START: Vec3 = Vec3::new(0.0, 0.86, 4.50);
pub(crate) const PLAYER_HALF_HEIGHT: f32 = 0.55;
pub(crate) const PLAYER_RADIUS: f32 = 0.29;
pub(crate) const PULSE_RADIUS: f32 = 0.075;

const WALK_SPEED: f32 = 4.50;
const JUMP_SPEED: f32 = 5.40;
const GRAVITY: f32 = 18.0;
const PULSE_SPEED: f32 = 66.0;
const PULSE_LIFETIME: Duration = Duration::from_millis(300);
#[cfg(not(target_arch = "wasm32"))]
const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;

const FORWARD: &str = "move-forward";
const BACK: &str = "move-back";
const LEFT: &str = "move-left";
const RIGHT: &str = "move-right";
const JUMP: &str = "jump";
pub(crate) const MOVE: &str = "move";
pub(crate) const SCREEN_MOVE: &str = "screen-move";
pub(crate) const FIRE: &str = "fire";
pub(crate) const TERMINAL: &str = "terminal";
pub(crate) const PAUSE: &str = "pause";
pub(crate) const RESUME: &str = "resume";
pub(crate) const RESTART: &str = "restart";
pub(crate) fn command_context() -> ActionContext {
    ActionContext::new("vault.ui").expect("static input context")
}
const PRESS_ACTIONS: [&str; 5] = [JUMP, FIRE, TERMINAL, PAUSE, RESTART];

const SOLID: u32 = 1 << 0;
const PLAYER: u32 = 1 << 1;
const TRIGGER: u32 = 1 << 2;
const RELAY: u32 = 1 << 3;
const SHOT: u32 = 1 << 4;
const SOLID_GROUPS: CollisionGroups3d = groups(SOLID, SOLID | PLAYER | SHOT);
const PLAYER_GROUPS: CollisionGroups3d = groups(PLAYER, SOLID | TRIGGER);

#[derive(Clone, Copy)]
pub(crate) struct Actors {
    pub(crate) player: Entity,
    pub(crate) station: Entity,
    pub(crate) gate: Entity,
    pub(crate) cell: Entity,
    pub(crate) relay: Entity,
    pub(crate) exit: Entity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    FindCell,
    ChargeGate,
    Escape,
    Won,
}

#[derive(Resource)]
pub(crate) struct Run {
    pub(crate) actors: Actors,
    pub(crate) phase: Phase,
    pub(crate) grounded: bool,
    pub(crate) running: bool,
    pub(crate) paused: bool,
    vertical_speed: f32,
    held_buttons: [bool; PRESS_ACTIONS.len()],
    pending_jump: bool,
    pulse: Option<ActivePulse>,
}

impl Run {
    fn new(actors: Actors) -> Self {
        Self {
            actors,
            phase: Phase::FindCell,
            grounded: true,
            running: false,
            paused: false,
            vertical_speed: 0.0,
            held_buttons: [false; PRESS_ACTIONS.len()],
            pending_jump: false,
            pulse: None,
        }
    }
}

// Stable replay actor roles shared by the fixed simulation and its probe.
const PILOT: u64 = 1;
const CELL: u64 = 2;
const GATE: u64 = 3;
const RELAY_ROLE: u64 = 4;
const EXIT: u64 = 5;
const PULSE: u64 = 6;

#[derive(Default, Resource)]
struct ReplayTrace {
    events: Vec<ReplayCausalEvent>,
    velocity: Vec3,
}

impl ReplayTrace {
    fn event(trace: Option<&mut Self>, kind: &str, actor: u64, target: Option<u64>) {
        if let Some(trace) = trace {
            trace.events.push(ReplayCausalEvent {
                actor: Some(actor),
                target,
                ..ReplayCausalEvent::new(kind)
            });
        }
    }
}

#[derive(Component)]
pub(crate) struct Pulse;

#[derive(Message)]
pub(crate) struct PulseFired(pub(crate) Vec3);

#[derive(Message)]
pub(crate) struct RunRestarted;

#[derive(Clone, Copy)]
struct ActivePulse {
    entity: Entity,
    remaining: Duration,
}

#[derive(Resource)]
struct PlayerController(CharacterController3d);

#[derive(Resource)]
struct CellRestState {
    collider: Collider3d,
    visibility: Visibility,
}

pub(crate) fn vault_maps() -> GameResult<ActionMaps> {
    let mut bindings = ActionMapBuilder::gameplay();
    bindings.default_navigation()?.declare_context_with_pause(
        command_context(),
        true,
        PausePolicy::Continue,
    )?;
    bindings
        .gamepad_left_stick(MOVE)?
        .gamepad_dpad(MOVE)?
        .bind_gamepad_button(JUMP, GamepadButton::South)?
        .bind_gamepad_button(FIRE, GamepadButton::RightTrigger)?
        .bind_gamepad_button(FIRE, GamepadButton::RightShoulder)?;
    // Touch positions use screen coordinates (+Y down). Keep this vector
    // independent from the gamepad's +Y up through fixed capture and replay.
    bindings.bind_axis_2d(
        SCREEN_MOVE,
        Axis2dBinding::Digital {
            left: InputBinding::Key(KeyCode::ArrowLeft),
            right: InputBinding::Key(KeyCode::ArrowRight),
            down: InputBinding::Key(KeyCode::ArrowUp),
            up: InputBinding::Key(KeyCode::ArrowDown),
        },
    )?;
    for (action, key) in [
        (FORWARD, KeyCode::KeyW),
        (BACK, KeyCode::KeyS),
        (LEFT, KeyCode::KeyA),
        (RIGHT, KeyCode::KeyD),
        (JUMP, KeyCode::Space),
        (FIRE, KeyCode::KeyE),
    ] {
        bindings.bind_key(action, key)?;
    }
    bindings
        .bind_key(TERMINAL, KeyCode::KeyF)?
        .bind_gamepad_button(TERMINAL, GamepadButton::West)?;
    for (action, key, button) in [
        (PAUSE, KeyCode::Escape, GamepadButton::Start),
        (RESTART, KeyCode::KeyR, GamepadButton::North),
    ] {
        bindings
            .bind_key_in(command_context(), action, key)?
            .bind_gamepad_button_in(command_context(), action, button)?;
    }
    let mut maps = ActionMaps::new(bindings.build()?);
    // Navigation owns Fret traversal. Vault commands remain available above
    // the pause modal, including during exact steps without an Update stage.
    maps.push_context(InputContextLayer::new(
        command_context(),
        400,
        ModalPolicy::ConsumeMatched,
    ))?;
    Ok(maps)
}

pub(crate) fn install(app: &mut App) -> GameResult<()> {
    app.register_scene_component::<crate::VaultTriggerZone>()?;
    app.insert_resource(vault_maps()?)?;

    let capsule = Collider3d::CapsuleY {
        half_height: PLAYER_HALF_HEIGHT,
        radius: PLAYER_RADIUS,
    };
    let controller = CharacterController3d::new(
        &capsule,
        CharacterConfig3d {
            snap_to_ground: Some(0.06),
            ..Default::default()
        },
    )?;
    let world = app.world_mut()?;
    let (station, cell) = install_authored_room(world)?;
    let actors = spawn_level(world, capsule, station, cell);
    world.insert_resource(Run::new(actors));
    world.insert_resource(PlayerController(controller));
    install_systems(app)
}

pub(crate) fn install_systems(app: &mut App) -> GameResult<()> {
    #[cfg(all(
        feature = "editor-play",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    replay::register_observer(app)?;
    app.add_message::<PulseFired>()?
        .add_message::<RunRestarted>()?
        .configure_sets(
            CoreStage::FixedUpdate,
            Physics3dSet::Step.run_if(physics_active),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            advance_run
                .in_set(AdvanceRun)
                .in_set(FixedUpdateSet::Prepare),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            resolve_sensor_overlaps.in_set(FixedUpdateSet::Finalize),
        )?;
    Ok(())
}

fn install_authored_room(world: &mut World) -> GameResult<(Entity, Entity)> {
    let instance = switch_scene_sync(world, VAULT_SCENE.parse()?)?;
    let rows = world
        .resource::<SceneManager>()
        .entities(instance)
        .ok_or("the authored vault room did not activate")?;
    let station = *rows
        .get(&STATION.parse()?)
        .ok_or("the vault scene is missing the maintenance station")?;
    let cell = *rows
        .get(&AMBER_CELL.parse()?)
        .ok_or("the vault scene is missing the amber power cell")?;
    validate_room_actor(world, station, "maintenance station", "half_extents")?;
    validate_room_actor(world, cell, "amber power cell", "radius")?;
    let collider = |entity| {
        world
            .get::<Collider3dSource>(entity)
            .and_then(Collider3d::from_source)
    };
    let Some(station_collider @ Collider3d::Cuboid { .. }) = collider(station) else {
        return Err("the maintenance station requires an authored cuboid".into());
    };
    if world.get::<Sensor3d>(station).is_some() {
        return Err("the maintenance station must be solid".into());
    }
    let Some(cell_collider @ Collider3d::Sphere { .. }) = collider(cell) else {
        return Err("the amber power cell requires an authored sphere".into());
    };
    if world.get::<Sensor3d>(cell).is_none() {
        return Err("the amber power cell must be a sensor".into());
    }
    let visibility = world.get::<Visibility>(cell).copied().unwrap_or_default();
    world
        .entity_mut(station)
        .insert((station_collider, SOLID_GROUPS));
    world
        .entity_mut(cell)
        .insert((cell_collider.clone(), groups(TRIGGER, PLAYER)));
    world.insert_resource(CellRestState {
        collider: cell_collider,
        visibility,
    });
    Ok((station, cell))
}

fn validate_room_actor(world: &World, entity: Entity, name: &str, size: &str) -> GameResult<()> {
    if world
        .get::<RigidBody3d>(entity)
        .is_some_and(|body| *body != RigidBody3d::Static)
    {
        return Err(format!("the {name} must use a static RigidBody3d").into());
    }
    let mut current = Some(entity);
    while let Some(ancestor) = current {
        if world
            .get::<Transform>(ancestor)
            .is_some_and(|transform| !transform.scale.abs_diff_eq(Vec3::ONE, 1e-4))
        {
            return Err(format!(
                "the {name} and its ancestors must use unit scale; resize via Collider3dSource.{size}"
            )
            .into());
        }
        current = world.get::<ChildOf>(ancestor).map(ChildOf::parent);
    }
    Ok(())
}

const fn groups(memberships: u32, filters: u32) -> CollisionGroups3d {
    CollisionGroups3d::new(memberships, filters)
}

const fn cuboid(half_extents: Vec3) -> Collider3d {
    Collider3d::Cuboid { half_extents }
}

fn spawn_level(world: &mut World, capsule: Collider3d, station: Entity, cell: Entity) -> Actors {
    let _ =
        crate::level_geometry::VaultLevelGeometry::canonical().spawn_physics(world, SOLID_GROUPS);

    let player = world
        .spawn((
            Transform::from_translation(START),
            RigidBody3d::KinematicPosition,
            capsule,
            PLAYER_GROUPS,
        ))
        .id();
    let relay = world
        .spawn((
            Transform::from_translation(RELAY_CENTER),
            cuboid(RELAY_HALF),
            Sensor3d,
            groups(RELAY, SHOT),
        ))
        .id();
    let exit = world
        .spawn((
            Transform::from_translation(EXIT_CENTER),
            cuboid(EXIT_HALF),
            crate::VaultTriggerZone {
                center: EXIT_CENTER,
                half_extents: EXIT_HALF,
                action: "escape".into(),
            },
            Sensor3d,
            groups(TRIGGER, PLAYER),
        ))
        .id();

    let pivot = Vec3::NEG_X * GATE_HALF.x;
    let post = world
        .spawn((
            RigidBody3d::Static,
            Transform::from_translation(GATE_CENTER + pivot),
        ))
        .id();
    let gate = world
        .spawn((
            Transform::from_translation(GATE_CENTER),
            RigidBody3d::Dynamic,
            cuboid(GATE_HALF),
            SOLID_GROUPS,
            GravityScale3d(0.0),
            Velocity3d::default(),
            ExternalForce3d::default(),
            Damping3d {
                angular: 6.0,
                ..Default::default()
            },
        ))
        .id();
    // Revolute joints use their frame's local X axis. The hinge must turn about world Y.
    let axis = Quat::from_rotation_z(FRAC_PI_2);
    world.entity_mut(gate).insert(Joint3d {
        first_frame: PhysicsPose3d::new(Vec3::ZERO, axis),
        second_frame: PhysicsPose3d::new(pivot, axis),
        ..Joint3d::new(post, gate, JointKind3d::Fixed)
    });

    Actors {
        player,
        station,
        gate,
        cell,
        relay,
        exit,
    }
}

fn physics_active(run: Res<Run>) -> bool {
    !run.paused && run.phase != Phase::Won
}

fn advance_run(
    mut commands: Commands,
    (input, time, mut trace): (
        Res<FixedActionState>,
        Res<FixedTime>,
        Option<ResMut<ReplayTrace>>,
    ),
    (physics, controller, cell_rest): (
        Res<PhysicsWorld3d>,
        Res<PlayerController>,
        Res<CellRestState>,
    ),
    mut run: ResMut<Run>,
    mut transforms: Query<&mut Transform>,
    mut joints: Query<&mut Joint3d>,
    (mut fired, mut restarted): (MessageWriter<PulseFired>, MessageWriter<RunRestarted>),
) -> Result<(), BevyError> {
    let Actors {
        player, gate, cell, ..
    } = run.actors;
    if let Some(trace) = trace.as_deref_mut() {
        trace.events.clear();
        trace.velocity = Vec3::ZERO;
    }
    // Retain sampled button state across fixed steps and scripted input changes.
    let ui = command_context();
    let [jump, fire, terminal, pause, restart] = std::array::from_fn(|index| {
        let action = PRESS_ACTIONS[index];
        let held = input.button(action) || input.pressed_in(&ui, action);
        let was_held = std::mem::replace(&mut run.held_buttons[index], held);
        input.just_pressed(action) || input.just_pressed_in(&ui, action) || (held && !was_held)
    });
    // A resume changes the next tick's admission, never this tick's world interaction.
    let terminal = terminal && !run.paused;
    if restart {
        retire_pulse(&mut commands, &mut run);
        for (entity, translation) in [(player, START), (gate, GATE_CENTER)] {
            let mut transform = transforms.get_mut(entity)?;
            transform.translation = translation;
            transform.rotation = Quat::IDENTITY;
            commands.entity(entity).insert(Teleport3d);
        }
        commands
            .entity(gate)
            .insert((Velocity3d::default(), ExternalForce3d::default()));
        commands
            .entity(cell)
            .insert((cell_rest.collider.clone(), cell_rest.visibility));
        if let Ok(mut hinge) = joints.get_mut(gate) {
            hinge.kind = JointKind3d::Fixed;
        }
        *run = Run {
            held_buttons: run.held_buttons,
            ..Run::new(run.actors)
        };
        ReplayTrace::event(trace.as_deref_mut(), "restart", PILOT, None);
        restarted.write(RunRestarted);
        return Ok(());
    }
    let pause = pause || (run.paused && input.just_pressed_in(&ui, RESUME));
    if pause && run.phase != Phase::Won {
        run.paused = !run.paused;
        let event = if run.paused { "paused" } else { "resumed" };
        ReplayTrace::event(trace.as_deref_mut(), event, PILOT, None);
    }
    if run.paused || run.phase == Phase::Won {
        run.running = false;
        return Ok(());
    }
    let interacting = terminal && run.phase == Phase::ChargeGate;
    run.pending_jump |= jump && !interacting && !pause;
    if physics.body_pose(player).is_none() {
        run.running = false;
        return Ok(());
    }
    let jump = std::mem::take(&mut run.pending_jump);
    if let Some(pulse) = &mut run.pulse {
        pulse.remaining = pulse.remaining.saturating_sub(time.delta());
        if pulse.remaining.is_zero() {
            retire_pulse(&mut commands, &mut run);
            ReplayTrace::event(trace.as_deref_mut(), "pulse-expired", PULSE, None);
        }
    }

    let axis = |positive, negative| {
        (i8::from(input.button(positive)) - i8::from(input.button(negative))) as f32
    };
    let pad = input.axis_2d(MOVE);
    let screen = input.axis_2d(SCREEN_MOVE);
    let direction = if interacting || pause {
        Vec3::ZERO
    } else {
        Vec3::new(
            axis(RIGHT, LEFT) + pad.x + screen.x,
            0.0,
            axis(BACK, FORWARD) - pad.y + screen.y,
        )
        .clamp_length_max(1.0)
    };
    let dt = time.delta().as_secs_f32();
    if run.grounded && jump {
        run.vertical_speed = JUMP_SPEED;
        ReplayTrace::event(trace.as_deref_mut(), "jumped", PILOT, None);
    }
    run.vertical_speed -= GRAVITY * dt;

    let mut transform = transforms.get_mut(player)?;
    let movement = physics.move_character(
        &controller.0,
        PhysicsPose3d::new(transform.translation, transform.rotation),
        (direction * WALK_SPEED + Vec3::Y * run.vertical_speed) * dt,
        time.delta(),
        PhysicsQueryFilter3d {
            exclude: Some(player),
            groups: Some(PLAYER_GROUPS),
            ..Default::default()
        },
    )?;
    transform.translation += movement.translation;
    if direction != Vec3::ZERO {
        transform.rotation = Quat::from_rotation_y((-direction.x).atan2(-direction.z));
    }
    let was_grounded = run.grounded;
    run.grounded = movement.grounded && run.vertical_speed <= 0.0;
    if let Some(trace) = trace.as_deref_mut() {
        trace.velocity = movement.translation / dt;
    }
    if run.grounded && !was_grounded {
        ReplayTrace::event(trace.as_deref_mut(), "landed", PILOT, None);
    }
    if run.grounded {
        run.vertical_speed = 0.0;
    }
    run.running = run.grounded && movement.translation.dot(direction) > 0.001;

    if run.phase == Phase::ChargeGate && terminal {
        if let Ok(mut hinge) = joints.get_mut(gate) {
            release_gate(&mut commands, &mut run, &mut hinge);
        } else {
            retire_pulse(&mut commands, &mut run);
            run.phase = Phase::Escape;
        }
        ReplayTrace::event(
            trace.as_deref_mut(),
            "gate-released-by-terminal",
            PILOT,
            Some(GATE),
        );
    } else if run.phase == Phase::ChargeGate && fire && !pause && run.pulse.is_none() {
        let muzzle = transform.translation + Vec3::Y * 0.20;
        let aim = RELAY_CENTER - muzzle;
        let direction = aim.try_normalize().unwrap_or(Vec3::NEG_Z);
        let start = muzzle + direction * (aim.length() * 0.5).min(0.38);
        fired.write(PulseFired(start));
        ReplayTrace::event(trace.as_deref_mut(), "pulse-fired", PILOT, Some(RELAY_ROLE));
        let entity = commands
            .spawn((
                Pulse,
                Ccd3d,
                RigidBody3d::Dynamic,
                GravityScale3d(0.0),
                Velocity3d {
                    linear: direction * PULSE_SPEED,
                    ..Default::default()
                },
                Collider3d::Sphere {
                    radius: PULSE_RADIUS,
                },
                groups(SHOT, SOLID | RELAY),
                Transform::from_translation(start),
            ))
            .id();
        run.pulse = Some(ActivePulse {
            entity,
            remaining: PULSE_LIFETIME,
        });
    }
    Ok(())
}

fn retire_pulse(commands: &mut Commands, run: &mut Run) {
    if let Some(pulse) = run.pulse.take() {
        commands.entity(pulse.entity).despawn();
    }
}

fn release_gate(commands: &mut Commands, run: &mut Run, hinge: &mut Joint3d) {
    retire_pulse(commands, run);
    hinge.kind = JointKind3d::Revolute {
        limits: Some([0.0, FRAC_PI_2]),
    };
    commands.entity(run.actors.gate).insert(ExternalForce3d {
        torque: Vec3::Y * 24.0,
        ..Default::default()
    });
    run.phase = Phase::Escape;
}

fn is_entered(event: SensorEvent3d, a: Entity, b: Entity) -> bool {
    matches!(event, SensorEvent3d::Entered { .. }) && event.matches_pair(a, b)
}

#[cfg(not(target_arch = "wasm32"))]
fn is_exited(event: SensorEvent3d, a: Entity, b: Entity) -> bool {
    matches!(event, SensorEvent3d::Exited { .. }) && event.matches_pair(a, b)
}

fn resolve_sensor_overlaps(
    mut commands: Commands,
    mut sensors: MessageReader<SensorEvent3d>,
    mut trace: Option<ResMut<ReplayTrace>>,
    mut run: ResMut<Run>,
    mut joints: Query<&mut Joint3d>,
) -> Result<(), BevyError> {
    let Actors {
        player,
        gate,
        cell,
        relay,
        exit,
        station: _,
    } = run.actors;
    for &event in sensors.read() {
        if run.paused {
            continue;
        }
        match run.phase {
            Phase::FindCell if is_entered(event, player, cell) => {
                commands
                    .entity(cell)
                    .remove::<Collider3d>()
                    .insert(Visibility::Hidden);
                run.phase = Phase::ChargeGate;
                ReplayTrace::event(trace.as_deref_mut(), "cell-collected", PILOT, Some(CELL));
            }
            Phase::ChargeGate
                if run
                    .pulse
                    .is_some_and(|pulse| is_entered(event, pulse.entity, relay)) =>
            {
                ReplayTrace::event(trace.as_deref_mut(), "relay-hit", PULSE, Some(RELAY_ROLE));
                if let Ok(mut hinge) = joints.get_mut(gate) {
                    release_gate(&mut commands, &mut run, &mut hinge);
                } else {
                    retire_pulse(&mut commands, &mut run);
                    run.phase = Phase::Escape;
                }
                ReplayTrace::event(
                    trace.as_deref_mut(),
                    "gate-released-by-relay",
                    RELAY_ROLE,
                    Some(GATE),
                );
            }
            Phase::Escape if is_entered(event, player, exit) => {
                run.phase = Phase::Won;
                ReplayTrace::event(trace.as_deref_mut(), "escaped", PILOT, Some(EXIT));
                run.running = false;
            }
            _ => {}
        }
    }
    Ok(())
}

/// A synthetic keyboard edge for the same seat and window as desktop play.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const fn key_edge(key: KeyCode, phase: ButtonTransitionPhase) -> InputEdge {
    InputEdge::new(
        InputWindowId::PRIMARY,
        InputSeatId::PRIMARY,
        InputEdgeKind::Key { key, phase },
    )
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod replay;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn headless_app(source: &RuntimeAssetSource) -> GameResult<App> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless())?;
    app.set_asset_source(source.clone())?;
    install(&mut app)?;
    Ok(app)
}

#[cfg(not(target_arch = "wasm32"))]
fn prove_route(app: &mut App) -> GameResult<()> {
    drive_escape(app, step)
}

#[cfg(not(target_arch = "wasm32"))]
fn drive_escape(
    app: &mut App,
    mut step: impl FnMut(&mut App, usize) -> GameResult<()>,
) -> GameResult<()> {
    use ButtonTransitionPhase::{Pressed, Released};
    use KeyCode::{KeyE, KeyS, KeyW, Space};

    let actors = app.world().resource::<Run>().actors;
    step(app, 12)?;
    require(
        app,
        app.world().resource::<Run>().grounded,
        "the capsule did not settle on the floor",
    )?;
    send_key(app, KeyE, Pressed)?;
    step(app, 1)?;
    require(
        app,
        app.world().resource::<Run>().pulse.is_none(),
        "the pulse fired without a charge cell",
    )?;
    send_key(app, KeyE, Released)?;
    send_key(app, KeyW, Pressed)?;
    step(app, 38)?;
    let ridge_front = RIDGE_CENTER.z + RIDGE_HALF.z;
    require(
        app,
        (ridge_front..ridge_front + 0.40).contains(&pose(app, actors.player)?.translation.z),
        "the ridge did not block a walking capsule",
    )?;

    send_key(app, Space, Pressed)?;
    step(app, 1)?;
    require(
        app,
        !app.world().resource::<Run>().grounded,
        "the jump did not leave the ground",
    )?;
    send_key(app, Space, Released)?;
    step(app, 18)?;
    require(
        app,
        pose(app, actors.player)?.translation.y > START.y + 0.44,
        "the jump did not rise above the ridge",
    )?;
    step(app, 65)?;
    let gate_front = GATE_CENTER.z + GATE_HALF.z;
    let run = app.world().resource::<Run>();
    require(
        app,
        run.phase == Phase::ChargeGate
            && run.grounded
            && (gate_front..gate_front + 0.40).contains(&pose(app, actors.player)?.translation.z)
            && pose(app, actors.gate)?
                .rotation
                .abs_diff_eq(Quat::IDENTITY, 0.001),
        "the capsule did not collect the cell and stop at the locked gate",
    )?;

    // The shot crosses the entire thin relay between two committed poses on this route.
    send_key(app, KeyW, Released)?;
    send_key(app, KeyS, Pressed)?;
    step(app, 18)?;
    send_key(app, KeyS, Released)?;
    send_key(app, KeyE, Pressed)?;
    step(app, 1)?;
    let pulse = app
        .world()
        .resource::<Run>()
        .pulse
        .ok_or("the charged shot did not create a pulse")?;
    let mut events = app
        .world()
        .resource::<Messages<SensorEvent3d>>()
        .get_cursor_current();
    send_key(app, KeyE, Released)?;
    step(app, 1)?;
    let messages = app.world().resource::<Messages<SensorEvent3d>>();
    let transitions: Vec<_> = events
        .read(messages)
        .copied()
        .filter(|&event| {
            is_entered(event, pulse.entity, actors.relay)
                || is_exited(event, pulse.entity, actors.relay)
        })
        .collect();
    require(
        app,
        transitions.len() == 2
            && is_entered(transitions[0], pulse.entity, actors.relay)
            && is_exited(transitions[1], pulse.entity, actors.relay)
            && app.world().resource::<Run>().phase == Phase::Escape,
        "the CCD pulse did not cross the relay and release the gate",
    )?;

    step(app, 12)?;
    let swinging_gate = pose(app, actors.gate)?;
    send_key(app, KeyCode::Escape, Pressed)?;
    step(app, 1)?;
    send_key(app, KeyCode::Escape, Released)?;
    step(app, 12)?;
    require(
        app,
        app.world().resource::<Run>().paused && pose(app, actors.gate)? == swinging_gate,
        "pausing did not freeze the moving gate",
    )?;
    send_key(app, KeyCode::Escape, Pressed)?;
    step(app, 1)?;
    send_key(app, KeyCode::Escape, Released)?;
    step(app, 77)?;
    let physics = app.world().resource::<PhysicsWorld3d>();
    let gate = pose(app, actors.gate)?;
    let hinge = gate.translation + gate.rotation * (Vec3::NEG_X * GATE_HALF.x);
    require(
        app,
        physics.contains_joint(actors.gate)
            && (gate.rotation * Vec3::X).z < -0.90
            && hinge.distance(GATE_CENTER + Vec3::NEG_X * GATE_HALF.x) < 0.04,
        "the gate did not swing clear around its hinge",
    )?;

    send_key(app, KeyW, Pressed)?;
    step(app, 90)?;
    require(
        app,
        app.world().resource::<Run>().phase == Phase::Won,
        "the capsule could not walk through the open gate into the exit",
    )?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn send_key(app: &mut App, key: KeyCode, phase: ButtonTransitionPhase) -> GameResult<()> {
    app.world_mut()?
        .write_message(key_edge(key, phase))
        .ok_or("input message queue is unavailable")?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn step(app: &mut App, ticks: usize) -> GameResult<()> {
    for _ in 0..ticks {
        app.step_fixed(STEP)?;
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn pose(app: &App, entity: Entity) -> GameResult<Transform> {
    app.world()
        .get::<Transform>(entity)
        .copied()
        .ok_or_else(|| format!("missing pose for {entity:?}").into())
}

#[cfg(not(target_arch = "wasm32"))]
fn require(app: &App, condition: bool, message: &str) -> GameResult<()> {
    if condition {
        return Ok(());
    }
    let world = app.world();
    let run = world.resource::<Run>();
    let tick = world.resource::<FixedTime>().tick();
    let position = pose(app, run.actors.player)?.translation;
    Err(format!(
        "Relay Vault tick {tick}, {:?} at {position:?}: {message}",
        run.phase
    )
    .into())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
