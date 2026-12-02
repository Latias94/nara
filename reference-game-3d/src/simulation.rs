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
    input::{ActionBinding, ActionId, ActionMap, ActionMaps, KeyCode, replay::FixedInput},
    physics3d::{
        Ccd3d, CharacterConfig3d, CharacterController3d, Collider3d, CollisionEvent,
        CollisionGroups3d, Damping3d, ExternalForce3d, GravityScale3d, Joint3d, JointKind3d,
        Physics3dSet, PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d, RigidBody3d, Sensor3d,
        Teleport3d, Velocity3d,
    },
    scene::{
        SceneManager,
        components::{Collider3dSource, RigidBody3dSource},
        spatial::{ChildOf, Transform3d, Visibility},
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
    input::replay::FixedInputReplay,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub(crate) struct AdvanceRun;

type GameResult<T> = Result<T, Box<dyn Error>>;

pub(crate) const VAULT_SCENE: &str = "0193f300-657f-7000-8000-000000000101";
pub(crate) const STATION: &str = "0193f300-657f-7000-8000-000000000115";
pub(crate) const AMBER_CELL: &str = "0193f300-657f-7000-8000-000000000116";
pub(crate) const FLOOR_HALF: Vec3 = Vec3::new(3.6, 0.20, 6.50);
pub(crate) const FLOOR_CENTER: Vec3 = Vec3::new(0.0, -FLOOR_HALF.y, 0.0);
pub(crate) const RIDGE_CENTER: Vec3 = Vec3::new(0.0, 0.22, 2.30);
pub(crate) const RIDGE_HALF: Vec3 = Vec3::new(3.43, 0.22, 0.32);
pub(crate) const GATE_CENTER: Vec3 = Vec3::new(0.0, 1.10, -2.20);
pub(crate) const GATE_HALF: Vec3 = Vec3::new(1.22, 1.075, 0.105);
pub(crate) const RELAY_CENTER: Vec3 = Vec3::new(1.72, 1.18, -1.66);
pub(crate) const RELAY_HALF: Vec3 = Vec3::new(0.22, 0.23, 0.06);
pub(crate) const EXIT_CENTER: Vec3 = Vec3::new(0.0, 0.85, -5.50);
pub(crate) const EXIT_HALF: Vec3 = Vec3::new(0.95, 0.85, 0.40);
pub(crate) const WALLS: [(Vec3, Vec3); 6] = [
    (Vec3::new(-3.50, 0.76, 0.0), Vec3::new(0.12, 0.76, 6.50)),
    (Vec3::new(3.50, 0.76, 0.0), Vec3::new(0.12, 0.76, 6.50)),
    (Vec3::new(0.0, 0.76, 6.40), Vec3::new(3.60, 0.76, 0.10)),
    (Vec3::new(0.0, 0.76, -6.40), Vec3::new(3.60, 0.76, 0.10)),
    (
        Vec3::new(-2.47, 1.10, GATE_CENTER.z),
        Vec3::new(1.13, 1.10, 0.14),
    ),
    (
        Vec3::new(2.47, 1.10, GATE_CENTER.z),
        Vec3::new(1.13, 1.10, 0.14),
    ),
];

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
const FIRE: &str = "fire";
const TERMINAL: &str = "terminal";
const PAUSE: &str = "pause";
const RESTART: &str = "restart";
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
            pulse: None,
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

pub(crate) fn install(app: &mut App) -> GameResult<()> {
    let mut bindings = Vec::new();
    for (action, keys) in [
        (FORWARD, &[KeyCode::KeyW, KeyCode::ArrowUp][..]),
        (BACK, &[KeyCode::KeyS, KeyCode::ArrowDown]),
        (LEFT, &[KeyCode::KeyA, KeyCode::ArrowLeft]),
        (RIGHT, &[KeyCode::KeyD, KeyCode::ArrowRight]),
        (JUMP, &[KeyCode::Space]),
        (FIRE, &[KeyCode::KeyE]),
        (TERMINAL, &[KeyCode::KeyF]),
        (PAUSE, &[KeyCode::Escape]),
        (RESTART, &[KeyCode::KeyR]),
    ] {
        let action = ActionId::new(action)?;
        bindings.extend(
            keys.iter()
                .map(|&key| ActionBinding::key(action.clone(), key)),
        );
    }
    app.insert_resource(ActionMaps::new(ActionMap::from_bindings(bindings)?))?;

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
            resolve_collisions.in_set(FixedUpdateSet::Finalize),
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
        .get::<RigidBody3dSource>(entity)
        .is_some_and(|body| body.mode != "static")
    {
        return Err(format!("the {name} must use a static RigidBody3dSource").into());
    }
    let mut current = Some(entity);
    while let Some(ancestor) = current {
        if world
            .get::<Transform3d>(ancestor)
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
    CollisionGroups3d {
        memberships,
        filters,
    }
}

const fn cuboid(half_extents: Vec3) -> Collider3d {
    Collider3d::Cuboid { half_extents }
}

fn spawn_level(world: &mut World, capsule: Collider3d, station: Entity, cell: Entity) -> Actors {
    let Vec3 { x, y, z } = FLOOR_HALF;
    world.spawn((
        Collider3d::TriMesh {
            vertices: [
                Vec3::new(-x, y, -z),
                Vec3::new(x, y, -z),
                Vec3::new(x, y, z),
                Vec3::new(-x, y, z),
            ]
            .into(),
            indices: [[0, 2, 1], [0, 3, 2]].into(),
        },
        Transform3d::from_translation(FLOOR_CENTER),
        SOLID_GROUPS,
    ));
    let ridge_points = [
        Vec3::new(-1.0, -1.0, -1.0),
        Vec3::new(1.0, -1.0, -1.0),
        Vec3::new(-1.0, 1.0, -1.0),
        Vec3::new(1.0, 1.0, -1.0),
        Vec3::new(-1.0, -1.0, 1.0),
        Vec3::new(1.0, -1.0, 1.0),
        Vec3::new(-1.0, 1.0, 1.0),
        Vec3::new(1.0, 1.0, 1.0),
    ]
    .map(|corner| corner * RIDGE_HALF);
    world.spawn((
        Collider3d::ConvexHull {
            points: ridge_points.into(),
        },
        Transform3d::from_translation(RIDGE_CENTER),
        SOLID_GROUPS,
    ));
    for (center, half) in WALLS {
        world.spawn((
            cuboid(half),
            Transform3d::from_translation(center),
            SOLID_GROUPS,
        ));
    }

    let player = world
        .spawn((
            Transform3d::from_translation(START),
            RigidBody3d::Kinematic,
            capsule,
            PLAYER_GROUPS,
        ))
        .id();
    let relay = world
        .spawn((
            Transform3d::from_translation(RELAY_CENTER),
            cuboid(RELAY_HALF),
            Sensor3d,
            groups(RELAY, SHOT),
        ))
        .id();
    let exit = world
        .spawn((
            Transform3d::from_translation(EXIT_CENTER),
            cuboid(EXIT_HALF),
            Sensor3d,
            groups(TRIGGER, PLAYER),
        ))
        .id();

    let pivot = Vec3::NEG_X * GATE_HALF.x;
    let post = world
        .spawn((
            RigidBody3d::Static,
            Transform3d::from_translation(GATE_CENTER + pivot),
        ))
        .id();
    let gate = world
        .spawn((
            Transform3d::from_translation(GATE_CENTER),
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
    (input, time): (Res<FixedInput>, Res<FixedTime>),
    (physics, controller, cell_rest): (
        Res<PhysicsWorld3d>,
        Res<PlayerController>,
        Res<CellRestState>,
    ),
    mut run: ResMut<Run>,
    mut transforms: Query<&mut Transform3d>,
    mut joints: Query<&mut Joint3d>,
    (mut fired, mut restarted): (MessageWriter<PulseFired>, MessageWriter<RunRestarted>),
) -> Result<(), BevyError> {
    let Actors {
        player, gate, cell, ..
    } = run.actors;
    // A frame with no fixed tick clears its edges. The next tick still sees held actions.
    let [jump, fire, terminal, pause, restart] = std::array::from_fn(|index| {
        let action = PRESS_ACTIONS[index];
        let held = input.button(action);
        let was_held = std::mem::replace(&mut run.held_buttons[index], held);
        input.just_pressed(action) || (held && !was_held)
    });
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
        joints.get_mut(gate)?.kind = JointKind3d::Fixed;
        *run = Run {
            held_buttons: run.held_buttons,
            ..Run::new(run.actors)
        };
        restarted.write(RunRestarted);
        return Ok(());
    }
    if pause && run.phase != Phase::Won {
        run.paused = !run.paused;
    }
    if run.paused || run.phase == Phase::Won || physics.body_pose(player).is_none() {
        run.running = false;
        return Ok(());
    }
    if let Some(pulse) = &mut run.pulse {
        pulse.remaining = pulse.remaining.saturating_sub(time.delta());
        if pulse.remaining.is_zero() {
            retire_pulse(&mut commands, &mut run);
        }
    }

    let axis = |positive, negative| {
        (i8::from(input.button(positive)) - i8::from(input.button(negative))) as f32
    };
    let direction = Vec3::new(axis(RIGHT, LEFT), 0.0, axis(BACK, FORWARD)).normalize_or_zero();
    let dt = time.delta().as_secs_f32();
    if run.grounded && jump {
        run.vertical_speed = JUMP_SPEED;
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
    run.grounded = movement.grounded && run.vertical_speed <= 0.0;
    if run.grounded {
        run.vertical_speed = 0.0;
    }
    run.running = run.grounded && movement.translation.dot(direction) > 0.001;

    if run.phase == Phase::ChargeGate && terminal {
        let mut hinge = joints.get_mut(gate)?;
        release_gate(&mut commands, &mut run, &mut hinge);
    } else if run.phase == Phase::ChargeGate && fire && run.pulse.is_none() {
        let muzzle = transform.translation + Vec3::Y * 0.20;
        let aim = RELAY_CENTER - muzzle;
        let direction = aim.try_normalize().unwrap_or(Vec3::NEG_Z);
        let start = muzzle + direction * (aim.length() * 0.5).min(0.38);
        fired.write(PulseFired(start));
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
                Transform3d::from_translation(start),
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

fn started(a: Entity, b: Entity) -> CollisionEvent {
    CollisionEvent::Started(a.min(b), a.max(b))
}

fn resolve_collisions(
    mut commands: Commands,
    mut collisions: MessageReader<CollisionEvent>,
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
    for &event in collisions.read() {
        if run.paused {
            continue;
        }
        match run.phase {
            Phase::FindCell if event == started(player, cell) => {
                commands
                    .entity(cell)
                    .remove::<Collider3d>()
                    .insert(Visibility::Hidden);
                run.phase = Phase::ChargeGate;
            }
            Phase::ChargeGate
                if run
                    .pulse
                    .is_some_and(|pulse| event == started(pulse.entity, relay)) =>
            {
                let mut hinge = joints.get_mut(gate)?;
                release_gate(&mut commands, &mut run, &mut hinge);
            }
            Phase::Escape if event == started(player, exit) => {
                run.phase = Phase::Won;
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
pub(crate) fn verify_replay(source: &RuntimeAssetSource) -> GameResult<()> {
    let mut record = headless_app(source)?;
    record
        .world_mut()?
        .resource_mut::<FixedInputReplay>()
        .start_recording(digest);
    prove_route(&mut record)?;
    let log = record
        .world_mut()?
        .resource_mut::<FixedInputReplay>()
        .finish_recording()
        .ok_or("Relay Vault did not record its fixed input")?;
    // Pin gameplay checkpoints independently of the recorded digests. Position permits
    // small floating-point differences across supported physics builds.
    let checkpoints = [
        (51, Phase::FindCell, Vec3::new(0.0, 0.851, 2.920), Vec3::X),
        (70, Phase::FindCell, Vec3::new(0.0, 1.632, 1.737), Vec3::X),
        (
            135,
            Phase::ChargeGate,
            Vec3::new(0.0, 0.851, -1.794),
            Vec3::X,
        ),
        (155, Phase::Escape, Vec3::new(0.0, 0.850, -0.444), Vec3::X),
        (
            258,
            Phase::Escape,
            Vec3::new(0.0, 0.851, -0.444),
            Vec3::NEG_Z,
        ),
        (348, Phase::Won, Vec3::new(0.0, 0.851, -4.917), Vec3::NEG_Z),
    ];
    let ticks = checkpoints[checkpoints.len() - 1].0;
    require(
        &record,
        log.ticks().len() == ticks,
        "the fixed input route changed length",
    )?;
    let expected = digest(record.world());
    record
        .finish()
        .map_err(|_| "could not retire the recording app")?;

    let mut playback = headless_app(source)?;
    playback
        .world_mut()?
        .resource_mut::<FixedInputReplay>()
        .start_playback(log, digest)?;
    let mut previous = 0;
    for (tick, phase, position, gate_axis) in checkpoints {
        step(&mut playback, tick - previous)?;
        let run = playback.world().resource::<Run>();
        let player = pose(&playback, run.actors.player)?.translation;
        let gate = pose(&playback, run.actors.gate)?.rotation * Vec3::X;
        // The native solvers can settle on adjacent positions at the exit sensor.
        let position_tolerance = if phase == Phase::Won {
            Vec3::new(0.02, 0.02, 0.04)
        } else {
            Vec3::splat(0.02)
        };
        if run.phase != phase
            || !(player - position).abs().cmple(position_tolerance).all()
            || !gate.abs_diff_eq(gate_axis, 0.01)
        {
            return Err(format!(
                "Relay Vault replay diverged at tick {tick}. Expected {phase:?} at {position:?} \
                 with gate axis {gate_axis:?}, got {:?} at {player:?} with gate axis {gate:?}",
                run.phase,
            )
            .into());
        }
        previous = tick;
    }
    let replay = playback.world().resource::<FixedInputReplay>();
    require(
        &playback,
        replay.playback_progress() == Some((ticks, ticks))
            && replay.error().is_none()
            && playback.world().resource::<Run>().phase == Phase::Won
            && digest(playback.world()) == expected,
        "playback did not reproduce the escape",
    )?;
    playback
        .finish()
        .map_err(|_| "could not retire the playback app")?;
    println!(
        "Relay Vault replay verified {ticks} fixed ticks, including the CCD relay and hinged gate"
    );
    Ok(())
}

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
        .resource::<Messages<CollisionEvent>>()
        .get_cursor_current();
    send_key(app, KeyE, Released)?;
    step(app, 1)?;
    let started = started(pulse.entity, actors.relay);
    let stopped = CollisionEvent::Stopped(
        pulse.entity.min(actors.relay),
        pulse.entity.max(actors.relay),
    );
    let messages = app.world().resource::<Messages<CollisionEvent>>();
    require(
        app,
        events
            .read(messages)
            .copied()
            .filter(|event| [started, stopped].contains(event))
            .eq([started, stopped])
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
fn pose(app: &App, entity: Entity) -> GameResult<Transform3d> {
    app.world()
        .get::<Transform3d>(entity)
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

#[cfg(not(target_arch = "wasm32"))]
fn digest(world: &World) -> [u8; 32] {
    let run = world.resource::<Run>();
    let actors = run.actors;
    let mut hash = blake3::Hasher::new();
    hash.update(&[
        run.phase as u8,
        u8::from(run.grounded),
        u8::from(run.running),
        u8::from(run.paused),
    ]);
    hash.update(&run.held_buttons.map(u8::from));
    hash.update(&run.vertical_speed.to_le_bytes());
    hash.update(
        &run.pulse
            .map_or(0, |pulse| pulse.remaining.as_nanos())
            .to_le_bytes(),
    );
    for entity in [
        actors.player,
        actors.gate,
        actors.cell,
        actors.relay,
        actors.exit,
    ]
    .into_iter()
    .chain(run.pulse.map(|pulse| pulse.entity))
    {
        let pose = world
            .get::<Transform3d>(entity)
            .expect("each run actor has a pose");
        for value in pose
            .translation
            .to_array()
            .into_iter()
            .chain(pose.rotation.to_array())
        {
            hash.update(&value.to_le_bytes());
        }
        if let Some(velocity) = world.get::<Velocity3d>(entity) {
            for value in velocity
                .linear
                .to_array()
                .into_iter()
                .chain(velocity.angular.to_array())
            {
                hash.update(&value.to_le_bytes());
            }
        }
    }
    *hash.finalize().as_bytes()
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
