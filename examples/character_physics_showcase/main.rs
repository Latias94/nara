//! Kinetic Field Lab, a procedural character physics proving ground.

mod acoustics;
mod characters;
mod navigation;
#[cfg(not(target_arch = "wasm32"))]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "Kinetic Field Lab has no benchmark mode")
)]
#[path = "../common/showcase_cli.rs"]
mod showcase_cli;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;
mod stage;
mod vehicle;
#[cfg(not(target_arch = "wasm32"))]
mod verify;

use std::{error::Error, time::Duration};

use nara::prelude::*;

use crate::stage::{Kit, View};

type DemoResult<T = ()> = Result<T, Box<dyn Error>>;
const STEP: Duration = Duration::from_nanos(16_666_667);
const TITLE: &str = "Kinetic Field Lab";
const CONTROLS: &str = "1–5 Cameras  |  Arrows Orbit  |  Q/E Zoom  |  R Ragdoll  |  B Barrier  |  L Listener  |  M Audio  |  WASD Buggy  |  Space Brake  |  V Reset buggy";

#[derive(Resource, Clone, Copy)]
struct Arena {
    pose: characters::PoseLab,
    dummy: characters::Dummy,
    buggy: vehicle::Buggy,
    court: navigation::Court,
    audio: acoustics::Acoustics,
    camera: Entity,
}

fn setup(app: &mut App, target: RenderTarget, verify: bool) -> DemoResult<Arena> {
    app.insert_resource(FixedTime::new(STEP)?)?;
    navigation::install(app, verify)?;
    let kit = Kit::new()?;
    let world = app.world_mut()?;
    let camera = stage::build(world, &kit, target)?;
    let arena = Arena {
        pose: characters::spawn_pose_lab(world, &kit, verify)?,
        dummy: characters::spawn_dummy(world, &kit)?,
        buggy: vehicle::spawn(world, &kit)?,
        court: navigation::spawn(world, &kit)?,
        audio: acoustics::spawn(world, &kit)?,
        camera,
    };
    world.insert_resource(arena);
    world.init_resource::<acoustics::SignalCache>();
    world.init_resource::<navigation::RouteCache>();
    world.insert_resource(stage::Orbit::new(View::Overview));
    if !verify {
        arena.audio.install_controls(world, &kit, camera)?;
    }
    install_systems(app, verify)?;
    Ok(arena)
}

fn draw_instruments(world: &mut World) {
    let arena = *world.resource::<Arena>();
    arena.court.draw_route(world);
    arena.audio.draw_signal(world);
}

fn interactive_controls(world: &mut World) {
    let arena = *world.resource::<Arena>();
    let keys = world.resource::<ButtonInput<KeyCode>>();
    let view = [
        KeyCode::Digit1,
        KeyCode::Digit2,
        KeyCode::Digit3,
        KeyCode::Digit4,
        KeyCode::Digit5,
    ]
    .into_iter()
    .zip(View::ALL)
    .find_map(|(key, view)| keys.just_pressed(key).then_some(view));
    let axis =
        |positive, negative| f32::from(keys.pressed(positive)) - f32::from(keys.pressed(negative));
    let orbit = Vec3::new(
        axis(KeyCode::ArrowRight, KeyCode::ArrowLeft),
        axis(KeyCode::ArrowUp, KeyCode::ArrowDown),
        axis(KeyCode::KeyE, KeyCode::KeyQ),
    );
    let ragdoll = keys.just_pressed(KeyCode::KeyR);
    let barrier = keys.just_pressed(KeyCode::KeyB);
    let listener = keys.just_pressed(KeyCode::KeyL);
    let audio = keys.just_pressed(KeyCode::KeyM);
    let reset_car = keys.just_pressed(KeyCode::KeyV);
    let throttle = axis(KeyCode::KeyW, KeyCode::KeyS);
    let input = VehicleInput3d {
        throttle,
        steering: axis(KeyCode::KeyA, KeyCode::KeyD),
        brake: if throttle == 0.0 { 0.5 } else { 0.0 },
        handbrake: f32::from(keys.pressed(KeyCode::Space)),
    };
    if ragdoll {
        if world.get::<Ragdoll3d>(arena.dummy.root).unwrap().mode == RagdollMode::Kinematic {
            arena.dummy.release(world);
        } else {
            arena.dummy.reset(world);
        }
    }
    if barrier {
        arena.court.toggle_barrier(world);
    }
    if listener {
        arena.audio.toggle_listener(world);
    }
    if audio {
        arena.audio.toggle_mute(world);
    }
    if reset_car {
        arena.buggy.reset(world);
    } else {
        *world
            .get_mut::<VehicleInput3d>(arena.buggy.chassis)
            .unwrap() = input;
    }
    let delta = world.resource::<VirtualTime>().delta_seconds();
    let motion = orbit * delta;
    if view.is_some() || motion != Vec3::ZERO || world.resource::<stage::Orbit>().is_dirty() {
        let mut camera_orbit = world.resource_mut::<stage::Orbit>();
        if let Some(view) = view {
            *camera_orbit = stage::Orbit::new(view);
        }
        let camera_transform = camera_orbit.move_camera(motion);
        *world.get_mut::<Transform>(arena.camera).unwrap() = camera_transform;
    }
}

fn interactive() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new(format!("{TITLE}   |   {CONTROLS}"))
            .with_baryx_3d()
            .with_window_size(1280, 720)
            .without_gamepad(),
    )?;
    println!("{TITLE}\n{CONTROLS}");
    setup(&mut app, RenderTarget::PrimaryWindow, false)?;
    app.run()?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> DemoResult {
    use showcase_cli::Mode;

    let help = format!(
        "{TITLE}\n\nUsage:\n  character_physics_showcase [--verify [--output-dir DIR]]\n  character_physics_showcase --help\n\n{CONTROLS}"
    );
    match showcase_cli::parse(&help, showcase_cli::Options::default(), |_, _| {
        unreachable!("no showcase-specific options")
    }) {
        Some(Mode::Verify { output_dir }) => verify::run(output_dir.as_deref()),
        Some(Mode::Interactive) => interactive(),
        Some(Mode::Bench { .. }) => unreachable!("benchmarks are disabled"),
        None => Ok(()),
    }
}

#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive());

fn install_systems(app: &mut App, verify: bool) -> Result<(), PluginError> {
    app.add_systems(
        FixedUpdate,
        (characters::animate_dummy, characters::lift_step)
            .chain()
            .in_set(FixedUpdateSet::Prepare),
    )?;
    app.add_systems(
        FixedUpdate,
        (characters::plant_feet, navigation::register_landing)
            .chain()
            .in_set(FixedUpdateSet::Finalize)
            .after(Physics3dSet::Step),
    )?;
    app.add_systems(Update, characters::orbit_beacon)?;
    app.add_systems(
        PostUpdate,
        draw_instruments.before(SpatialSet::SpatialPropagateInitial),
    )?;
    if !verify {
        app.add_systems(Update, interactive_controls.after(characters::orbit_beacon))?;
        app.add_systems(
            FixedUpdate,
            navigation::patrol
                .in_set(FixedSimSet::GameplayIntent)
                .after(nara::nav::Nav3dUpdateSet),
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn character_physics_showcase_schedules_have_no_ambiguities() {
    let mut app = App::new();
    install_systems(&mut app, false).unwrap();
    for stage in [Update, FixedUpdate] {
        let report = app.inspect_schedule(stage).unwrap();
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
}
