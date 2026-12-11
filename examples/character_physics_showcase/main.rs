//! Kinetic Field Lab, a procedural character physics proving ground.

mod acoustics;
mod characters;
mod navigation;
mod stage;
mod vehicle;
mod verify;

use std::{error::Error, path::PathBuf, time::Duration};

use nara::{ecs::IntoScheduleConfigs, prelude::*};

use crate::stage::{Kit, View};

type DemoResult<T = ()> = Result<T, Box<dyn Error>>;
const STEP: Duration = Duration::from_nanos(16_666_667);
const TITLE: &str = "Kinetic Field Lab";
const CONTROLS: &str = "1–5 Cameras  |  Arrows Orbit  |  Q/E Zoom  |  R Ragdoll  |  B Barrier  |  L Listener  |  WASD Buggy  |  Space Brake  |  V Reset buggy";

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
    world.insert_resource(stage::Orbit::new(View::Overview));
    app.add_systems(
        FixedUpdate,
        characters::animate_dummy.in_set(FixedUpdateSet::Prepare),
    )?;
    app.add_systems(
        FixedUpdate,
        navigation::register_landing
            .in_set(FixedUpdateSet::Finalize)
            .after(Physics3dSet::Step),
    )?;
    app.add_systems(Update, characters::orbit_beacon)?;
    app.add_systems(
        PostUpdate,
        draw_instruments.before(nara::scene::spatial::SpatialSet::PostUpdate),
    )?;
    if !verify {
        app.add_systems(Update, interactive_controls)?;
        app.add_systems(
            FixedUpdate,
            navigation::patrol.after(nara::nav::NavUpdateSet),
        )?;
    }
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
    if reset_car {
        arena.buggy.reset(world);
    } else {
        *world
            .get_mut::<VehicleInput3d>(arena.buggy.chassis)
            .unwrap() = input;
    }
    let delta = world.resource::<VirtualTime>().delta_seconds();
    let mut camera_orbit = world.resource_mut::<stage::Orbit>();
    if let Some(view) = view {
        *camera_orbit = stage::Orbit::new(view);
    }
    let camera_transform = camera_orbit.move_camera(orbit * delta);
    *world.get_mut::<Transform3d>(arena.camera).unwrap() = camera_transform;
}

fn interactive() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new(format!("{TITLE}   |   {CONTROLS}"))
            .with_window_size(1280, 720)
            .without_gamepad()
            .build()
            .disable_id(TiledNavMesh3dPlugin::declaration().id),
    )?;
    println!("{TITLE}\n{CONTROLS}");
    setup(&mut app, RenderTarget::PrimaryWindow, false)?;
    app.run()?;
    Ok(())
}

fn main() -> DemoResult {
    let mut args = std::env::args_os().skip(1);
    let mut verify = false;
    let mut output = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--verify") => verify = true,
            Some("--output-dir") if output.is_none() => {
                output = Some(PathBuf::from(
                    args.next()
                        .filter(|path| !path.as_encoded_bytes().starts_with(b"--"))
                        .ok_or("--output-dir requires a path")?,
                ));
            }
            Some("--help" | "-h") => {
                println!(
                    "{TITLE}\ncharacter_physics_showcase [--verify [--output-dir <path>]]\n{CONTROLS}"
                );
                return Ok(());
            }
            _ => return Err(format!("unknown or repeated argument {arg:?}").into()),
        }
    }
    match (verify, output) {
        (true, output) => verify::run(output.as_deref()),
        (false, None) => interactive(),
        (false, Some(_)) => Err("--output-dir requires --verify".into()),
    }
}
