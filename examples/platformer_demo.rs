use nara::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use nara::{app::FrameExecutionStart, render_wgpu::desktop::DesktopPresentation};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
use std::{error::Error, time::Duration};

#[derive(Component)]
struct Jumper {
    controller: PlatformerCharacter,
    timers: JumpTimers,
    speed: f32,
    grounded: bool,
}

#[derive(Component)]
struct Coin;

#[cfg(not(target_arch = "wasm32"))]
#[derive(Resource)]
struct DemoRun {
    deadline: Instant,
    jumped: bool,
    climbed_slope: bool,
    picked_up: bool,
    landed_at: Option<u64>,
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> Result<(), Box<dyn Error>> {
    const USAGE: &str = "Usage: platformer_demo [--verify [--output-dir DIR]]";
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    match args.as_slice() {
        [] => interactive(false),
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{USAGE}");
            Ok(())
        }
        [flag] if flag == "--verify" => interactive(true),
        [verify, output, dir]
            if verify == "--verify" && output == "--output-dir" && !dir.is_empty() =>
        {
            capture(std::path::Path::new(dir))
        }
        _ => Err(USAGE.into()),
    }
}

#[cfg(target_arch = "wasm32")]
#[path = "common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive(false));

#[cfg(not(target_arch = "wasm32"))]
#[path = "common/showcase_verify.rs"]
mod showcase_verify;

#[cfg(not(target_arch = "wasm32"))]
fn capture(dir: &std::path::Path) -> Result<(), Box<dyn Error>> {
    use nara::render_wgpu::{OffscreenRunner, OffscreenRunnerConfig};

    std::fs::create_dir_all(dir)?;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    configure(&mut app)?;
    script_input(&mut app)?;
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let timeout = showcase_verify::submission_timeout(
        gpu.adapter().get_info().device_type,
        std::time::Duration::from_secs(30),
    );
    let config = OffscreenRunnerConfig {
        gpu_timeout: timeout,
        readback_timeout: timeout,
        ..Default::default()
    };
    let extent = Extent2d::new(1280, 720).unwrap();
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    builder.app_mut().add_systems(
        Startup,
        (move |mut camera: Single<&mut Camera2d>| {
            camera.target = target;
        })
        .after(setup),
    )?;
    let mut runner = builder.start()?;
    let step = Duration::from_nanos(16_666_667);
    // Simulate up to takeoff without submitting every intermediate frame to software Vulkan.
    for _ in 0..120 {
        runner.runtime_mut().drive(step)?;
        if runner.runtime().world().resource::<DemoRun>().jumped {
            let takeoff_y = runner
                .runtime_mut()
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        world
                            .query_filtered::<&Transform2d, With<Jumper>>()
                            .single(world)
                            .map(|pose| pose.translation.y)
                    })
                })?
                .output?;
            for _ in 0..23 {
                runner.runtime_mut().drive(step)?;
            }
            let (airborne, current_y) = runner
                .runtime_mut()
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        world
                            .query::<(&Jumper, &Transform2d)>()
                            .single(world)
                            .map(|(jumper, pose)| (!jumper.grounded, pose.translation.y))
                    })
                })?
                .output?;
            if !airborne || current_y <= takeoff_y + 0.5 {
                return Err(format!(
                    "platformer jumper did not become physically airborne (airborne={airborne}, y={current_y:.2} vs takeoff={takeoff_y:.2})"
                )
                .into());
            }
            let output = runner.step(step)?;
            let rgba = runner.readback_primary(&output)?;
            let mut jumper_pixels = 0usize;
            let mut platform_pixels = 0usize;
            for px in rgba.chunks_exact(4) {
                let (r, g, b, a) = (px[0], px[1], px[2], px[3]);
                if a > 200 && r > 200 && g > 170 && b < 170 {
                    jumper_pixels += 1;
                }
                if a > 200 && g > 160 && b > 120 && r < 90 {
                    platform_pixels += 1;
                }
            }
            if jumper_pixels < 100 || platform_pixels < 500 {
                return Err(format!(
                    "platformer capture missing visible jumper ({jumper_pixels}px) or platforms ({platform_pixels}px)"
                )
                .into());
            }
            runner.write_primary_png(&output, dir.join("platformer_demo.png"))?;
            runner.finish()?;
            return Ok(());
        }
    }
    Err("platformer did not jump after climbing the slope".into())
}

fn interactive(verify: bool) -> Result<(), Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Nara Platformer — A/D or arrows, Space to jump")
            .with_window_size(960, 600),
    )?;
    configure(&mut app)?;
    #[cfg(not(target_arch = "wasm32"))]
    if verify {
        script_input(&mut app)?;
        app.add_systems(Last, verify_presentation)?;
    }
    let outcome = app.run()?;
    if verify && outcome != AppExit::Success {
        return Err("platformer presentation ended before verification".into());
    }
    Ok(())
}

fn configure(app: &mut App) -> Result<(), PluginError> {
    app.add_systems(Startup, setup)?
        .add_systems(Update, exit_on_escape)?
        .add_systems(
            FixedUpdate,
            (jump, collect_coins)
                .chain()
                .in_set(FixedUpdateSet::Simulate)
                .after(Physics2dSet::Step),
        )?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn script_input(app: &mut App) -> Result<(), PluginError> {
    app.insert_resource(DemoRun {
        deadline: Instant::now() + Duration::from_secs(12),
        jumped: false,
        climbed_slope: false,
        picked_up: false,
        landed_at: None,
    })?
    .add_systems(First, demo_input.before(InputSet::ProjectInput))?;
    Ok(())
}

fn setup(world: &mut World) -> SystemResult {
    use AxisDirection::{Negative, Positive};
    let movement = ActionId::new("horizontal")?;
    let mut bindings = ActionMapBuilder::gameplay();
    bindings
        .bind_key("jump", KeyCode::Space)?
        .bind_key("exit", KeyCode::Escape)?;
    for (key, direction) in [
        (KeyCode::KeyA, Negative),
        (KeyCode::ArrowLeft, Negative),
        (KeyCode::KeyD, Positive),
        (KeyCode::ArrowRight, Positive),
    ] {
        bindings.bind(ActionBinding::key_axis(movement.clone(), key, direction))?;
    }
    world.insert_resource(ActionMaps::new(bindings.build()?));
    let mut map = Tilemap::new(Vec2::ONE);
    let solid = TileCell::new(TileIndex::new(0)).with_color(Color::from_srgb_u8(62, 83, 128, 255));
    let one_way =
        TileCell::new(TileIndex::new(1)).with_color(Color::from_srgb_u8(38, 201, 165, 255));
    for (columns, y, tile) in [
        (-12..12, -4, solid),
        (-12..-1, -3, solid),
        (1..12, -3, solid),
        (-3..3, -1, one_way),
        (3..7, 1, one_way),
    ] {
        for x in columns {
            map.set_cell(TileCoord::new(x, y), tile);
        }
    }
    let colliders = TilemapColliderGrid2d::new(
        map.tile_size,
        map.cells().map(|(coord, cell)| {
            let collision = if cell.tile == one_way.tile {
                TileCollision2d::ONE_WAY
            } else {
                TileCollision2d::SOLID
            };
            (coord.x, coord.y, collision)
        }),
    );
    world.spawn((map, colliders));
    let mut slope = Transform2d::from_xy(-5.5, -1.7);
    slope.rotation = 0.34;
    let size = Vec2::new(3.3, 0.4);
    world.spawn((
        slope,
        Collider2d::rect(size),
        Sprite::from_color(size, Color::rgb(0.24, 0.38, 0.58)),
    ));
    world.spawn((
        Camera2d {
            viewport_height: 12.0,
            clear_color: Some(Color::rgb(0.018, 0.024, 0.045)),
            ..Default::default()
        },
        Transform2d::default(),
    ));
    let collider = Collider2d::capsule_y(0.22, 0.28);
    let controller = PlatformerCharacter::new(
        collider.clone(),
        PlatformerConfig {
            snap_to_ground: Some(0.24),
            ..Default::default()
        },
    )?;
    world.spawn((
        Jumper {
            controller,
            timers: jump_timers(),
            speed: 0.0,
            grounded: false,
        },
        Transform2d::from_xy(-8.0, -0.5),
        RigidBody2d::KinematicPosition,
        collider,
        Sprite::from_color(Vec2::new(0.56, 1.0), Color::rgb(0.95, 0.67, 0.26)).with_layer(1),
    ));
    world.spawn((
        Coin,
        Transform2d::from_xy(-0.85, 0.55),
        Sensor2d,
        Collider2d::circle(0.23),
        Sprite::from_color(Vec2::splat(0.42), Color::from_hex(0xffdf59)).with_layer(1),
    ));
    Ok(())
}

fn jump_timers() -> JumpTimers {
    JumpTimers::new(Duration::from_millis(110), Duration::from_millis(120))
}

fn exit_on_escape(actions: Res<ActionState>, mut exit: ResMut<AppExitRequests>) {
    if actions.just_pressed("exit") {
        exit.request_exit();
    }
}

fn jump(
    actions: Res<FixedActionState>,
    physics: Res<PhysicsWorld2d>,
    time: Res<FixedTime>,
    #[cfg(not(target_arch = "wasm32"))] demo: Option<ResMut<DemoRun>>,
    mut player: Single<(Entity, &mut Jumper, &mut Transform2d)>,
) -> SystemResult {
    let (entity, player, pose) = &mut *player;
    if pose.translation.y < -6.0 || pose.translation.x.abs() > 12.0 {
        pose.translation = Vec2::new(-8.0, -0.5);
        player.speed = 0.0;
        player.grounded = false;
        player.timers = jump_timers();
    }
    let step = time.delta_seconds();
    let grounded = player.grounded;
    if player
        .timers
        .tick(time.delta(), grounded, actions.just_pressed("jump"))
    {
        player.speed = 9.6;
    } else {
        player.speed = (player.speed - 19.0 * step).max(-18.0);
    }
    let motion = physics.move_platformer(
        &player.controller,
        PhysicsPose2d::new(pose.translation, 0.0),
        Vec2::new(
            actions.axis("horizontal").clamp(-1.0, 1.0) * 5.6,
            player.speed,
        ) * step,
        time.delta(),
        PhysicsQueryFilter2d {
            exclude: Some(*entity),
            ..Default::default()
        },
    )?;
    pose.translation += motion.translation;
    player.grounded = motion.grounded && player.speed <= 0.0;
    if player.grounded || motion.hit_ceiling {
        player.speed = 0.0;
    }
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(mut demo) = demo {
        demo.climbed_slope |=
            motion.grounded && motion.slope_angle.is_some_and(|angle| angle > 0.2);
    }
    Ok(())
}

fn collect_coins(
    mut commands: Commands,
    mut events: MessageReader<SensorEvent2d>,
    player: Single<Entity, With<Jumper>>,
    coins: Query<(), With<Coin>>,
    #[cfg(not(target_arch = "wasm32"))] mut demo: Option<ResMut<DemoRun>>,
) {
    for &event in events.read() {
        if matches!(event, SensorEvent2d::Entered { .. })
            && let Some(coin) = event.other(*player)
            && coins.contains(coin)
        {
            commands.entity(coin).despawn();
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(demo) = demo.as_deref_mut() {
                demo.picked_up = true;
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn demo_input(
    mut edges: MessageWriter<InputEdge>,
    mut demo: ResMut<DemoRun>,
    mut moving: Local<bool>,
    player: Single<(&Jumper, &Transform2d)>,
) {
    use ButtonTransitionPhase::{Pressed, Released};

    let (player, pose) = *player;
    let mut send_key = |key, phase| {
        edges.write(InputEdge::primary(InputEdgeKind::Key { key, phase }));
    };
    let horizontal = pose.translation.x;
    if !demo.jumped && demo.climbed_slope && horizontal >= -4.9 && player.grounded {
        demo.jumped = true;
        send_key(KeyCode::Space, Pressed);
        send_key(KeyCode::Space, Released);
    }
    let should_move = (player.grounded || demo.jumped) && horizontal < -0.75;
    if *moving != should_move {
        *moving = should_move;
        send_key(KeyCode::KeyD, if should_move { Pressed } else { Released });
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn verify_presentation(
    presentation: Res<DesktopPresentation>,
    time: Res<FrameExecutionStart>,
    mut demo: ResMut<DemoRun>,
    player: Single<(&Jumper, &Transform2d)>,
    maps: Query<(&Tilemap, &TilemapColliders2d)>,
    colliders: Query<&CompoundCollider2d>,
    mut exit: ResMut<AppExitRequests>,
) {
    let (player, pose) = *player;
    if Instant::now() >= demo.deadline {
        eprintln!(
            "Platformer run timed out at {:?} (slope={}, jumped={}, grounded={}, pickup={})",
            pose.translation, demo.climbed_slope, demo.jumped, player.grounded, demo.picked_up
        );
        exit.request_exit();
        return;
    }
    if demo.jumped && player.grounded && pose.translation.y > 0.4 {
        demo.landed_at.get_or_insert(time.frame());
    }
    if let Some(frame) = presentation.latest()
        && demo.picked_up
        && demo
            .landed_at
            .is_some_and(|index| frame.frame_index >= index)
        && let Ok((tiles, map)) = maps.single()
    {
        let rectangles = map
            .entities()
            .iter()
            .filter_map(|&entity| colliders.get(entity).ok())
            .map(|collider| collider.boxes().len())
            .sum::<usize>();
        if rectangles > 0 && rectangles < tiles.cell_count() {
            println!(
                "NARA_PLATFORMER slope=true one_way_landing=true pickup=true tiles={} rectangles={rectangles} presented={}x{}",
                tiles.cell_count(),
                frame.extent.width,
                frame.extent.height
            );
            exit.request_success();
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn scripted_input_climbs_lands_and_collects_the_coin() {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless()).unwrap();
        configure(&mut app).unwrap();
        script_input(&mut app).unwrap();
        let display_frame = Duration::from_secs_f64(1.0 / 144.0);
        for _ in 0..(4 * 144) {
            app.update_with_delta(display_frame).unwrap();
        }
        let world = app.world();
        let demo = world.resource::<DemoRun>();
        assert!(demo.climbed_slope && demo.jumped && demo.picked_up);
        let (player, pose) = world
            .try_query::<(&Jumper, &Transform2d)>()
            .unwrap()
            .single(world)
            .unwrap();
        assert!(player.grounded && pose.translation.y > 0.4);
    }
}
