//! Dusk Run — one fixed-step course, drawn entirely from generated pixels.
use nara::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use nara::{app::FrameExecutionStart, render_wgpu::desktop::DesktopPresentation};
use std::{error::Error, time::Duration};

const SPAWN: Vec2 = Vec2::new(-8.0, -0.5);
const PAD: Vec2 = Vec2::new(2., 0.08);
const JUMP: JumpTimers = JumpTimers::new(Duration::from_millis(100), Duration::from_millis(120));
type ResultOf<T> = Result<T, Box<dyn Error>>;

#[derive(Component, Default)]
struct Jumper {
    timers: JumpTimers,
    velocity: Vec2,
    grounded: bool,
    squash: f32,
    climbing: bool,
    pickups: usize,
}
#[derive(Component)]
struct Beacon(f32);
#[derive(Component)]
struct Lift;

#[cfg(not(target_arch = "wasm32"))]
#[derive(Default, Resource, Debug)]
struct DemoRun {
    moving: bool,
    climbed: bool,
    jumped: bool,
    airborne: bool,
    landed: Option<u64>,
}
#[cfg(not(target_arch = "wasm32"))]
const VERIFIED: &str = "NARA_PLATFORMER slope=true jump=true one_way_landing=true pickup=true";
#[cfg(not(target_arch = "wasm32"))]
fn main() -> ResultOf<()> {
    const USAGE: &str = "Usage: platformer_demo [--verify [--output-dir DIR]]";
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    match args.as_slice() {
        [] => interactive(false),
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{USAGE}");
            Ok(())
        }
        [flag] if flag == "--verify" => interactive(true),
        [v, o, dir] if v == "--verify" && o == "--output-dir" && !dir.is_empty() => {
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
fn capture(dir: &std::path::Path) -> ResultOf<()> {
    use nara::render_wgpu::OffscreenRunner;
    std::fs::create_dir_all(dir)?;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let (gpu, config) = showcase_verify::request_offscreen()?;
    let extent = Extent2d::new(1280, 720).unwrap();
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    configure(builder.app_mut(), target, true)?;
    let mut runner = builder.start()?;
    let step = FixedTime::DEFAULT_TIMESTEP;
    // Only submit the landing frame to the GPU, once the sensor has reported the pickup.
    for _ in 0..102 {
        runner.runtime_mut().drive(step)?;
    }
    let demo = runner.runtime().world().resource::<DemoRun>();
    if demo.landed.is_none() {
        return Err(format!("incomplete course: {demo:?}").into());
    }
    let output = runner.step(step)?;
    let pixels = runner.readback_primary(&output)?;
    let (mut platforms, mut beacons) = (0, 0);
    for &[r, g, b, _] in pixels.as_chunks::<4>().0 {
        platforms += usize::from(g > 185 && b > 130 && r < 100);
        beacons += usize::from(r > 235 && g > 170 && b < 95);
    }
    if platforms < 500 || beacons < 100 {
        return Err("missing grass or beacons".into());
    }
    runner.write_primary_png(&output, dir.join("platformer_demo.png"))?;
    runner.finish()?;
    println!("{VERIFIED} capture=1280x720");
    Ok(())
}

fn interactive(verify: bool) -> ResultOf<()> {
    let mut app = App::new();
    let window = DefaultPlugins::new("Dusk Run — A/D or arrows, hold Space to jump higher");
    app.add_plugins(window.with_window_size(1280, 720))?;
    configure(&mut app, RenderTarget::PrimaryWindow, verify)?;
    if app.run()? != AppExit::Success && verify {
        return Err("platformer presentation ended before verification".into());
    }
    Ok(())
}

fn configure(app: &mut App, target: RenderTarget, _verify: bool) -> Result<(), PluginError> {
    let start = move |world: &mut World| setup(world, target);
    let game = (move_lift, jump, collect, animate, follow)
        .chain()
        .after(Physics2dSet::Step);
    app.add_systems(Startup, start.in_set(SpatialSet::StartupSetup))?
        .add_systems(FixedUpdate, game.in_set(FixedUpdateSet::Simulate))?;
    #[cfg(not(target_arch = "wasm32"))]
    if _verify {
        app.init_resource::<DemoRun>()?
            .add_systems(First, demo_input.before(InputSet::ProjectInput))?;
    }
    Ok(())
}

// Brushes return sRGB, optionally prefixed by alpha. Zero is transparent.
type Image = Handle<ImageAsset>;
fn image(world: &mut World, w: i32, h: i32, brush: fn(i32, i32) -> u32) -> SystemResult<Image> {
    let mut bytes = Vec::with_capacity((w * h * 4) as usize);
    for i in 0..w * h {
        let pixel = brush(i % w, i / w);
        let [a, r, g, b] = pixel.to_be_bytes();
        let alpha = if a == 0 && pixel != 0 { 255 } else { a };
        bytes.extend([r, g, b, alpha]);
    }
    let size = ImageExtent::new(w as u32, h as u32);
    let texture = ImageAsset::new(size, ImageFormat::Rgba8, ImageColorSpace::Srgb, bytes)?;
    Ok(add_asset(world, texture)?)
}

fn sprite(texture: Image, size: Vec2, layer: i32) -> Sprite {
    Sprite::from_image(texture, size)
        .with_sampler(SamplerDescriptor::NEAREST_CLAMP)
        .with_layer(layer)
}

fn sky(x: i32, y: i32) -> u32 {
    let noise = |a: i32| ((a as u32).wrapping_mul(2654435761) >> 25) as i32;
    let wave = |f: f32| ((x as f32 * f).sin() * 12.) as i32;
    // Three ridgelines, with staggered stands of firs on the near slopes.
    let ridges = [
        (258, 0x17192f, 0.039),
        (226, 0x322849, 0.065),
        (190, 0x674269, 0.044),
    ];
    for (base, color, f) in ridges {
        let ridge = base + wave(f) + wave(0.017) + wave(0.16) / 5;
        let fir = noise(x / 13 + base) / 3 - (x % 13 - 6).abs() * 7;
        if y >= ridge || (base > 200 && y >= ridge - fir) {
            return color;
        }
    }
    let sun = (x - 489).pow(2) + (y - 110).pow(2);
    if sun < 25 * 25 {
        return 0xfff5cb;
    }
    if y < 124 && noise(x + y * 181) == 1 && noise(y + x * 73) < 12 {
        return 0xffebce;
    }
    // Thin cloud banks catch the last sunlight.
    let band = (y - 139 - wave(0.021) / 2).abs();
    if band < 3 && wave(0.056) + wave(0.14) > band * 5 {
        return 0xf59694;
    }
    let t = ((y - 61) as f32 / 124.).clamp(0., 1.);
    let glow = (1. - (sun as f32).sqrt() / 113.).max(0.);
    let channel = |a: f32, b: f32| (a + (b - a) * t + glow * 68.).min(255.) as u32;
    (channel(34., 255.) << 16) | (channel(34., 143.) << 8) | channel(85., 113.)
}

fn tile(x: i32, y: i32) -> u32 {
    match y {
        0 if x < 24 => return 0xb6ffe0,
        1..=3 if x < 24 => return 0x46deb0,
        4..=8 if x < 24 && y < 5 + (x / 3 * 7) % 5 => return 0x258d87,
        _ => (),
    }
    let seam = (x + (y / 12) * 11) % 24;
    match (seam, y % 12) {
        (0, _) | (_, 11) => 0x14172e,
        (1, _) | (_, 0) => 0x494364,
        (22.., _) | (_, 10) => 0x242240,
        _ if (x * 7 + y * 11 + x * y) % 17 < 2 => 0x393552,
        _ => 0x302e4d,
    }
}

fn hero(x: i32, y: i32) -> u32 {
    let u = x - 12;
    let d = u.abs();
    match y {
        _ if u < -4 && (y - 13 - (u / 3) % 2).abs() < 2 => 0xff5048,
        13..=14 if d <= 5 => 0xff5048,
        7..=10 if matches!(u, -2..=-1 | 4..=5) => 0x8cfff4,
        6..=11 if (-4..=6).contains(&u) => 0x101b37,
        2..=12 if d <= 6 && y >= d - 1 => 0xfff0d5,
        15..=19 if d <= 4 => 0xffa441,
        20..=21 if (2..=4).contains(&d) => 0x1b1937,
        1..=12 if d <= 7 && y >= d - 3 => 0x281d41,
        15..=19 if d <= 5 => 0x281d41,
        _ => 0,
    }
}

fn setup(world: &mut World, target: RenderTarget) -> SystemResult {
    use AxisDirection::{Negative, Positive};
    let mut bindings = ActionMapBuilder::gameplay();
    bindings
        .bind_key("jump", KeyCode::Space)?
        .bind_key("exit", KeyCode::Escape)?
        .bind_key_axis("run", KeyCode::KeyA, Negative)?
        .bind_key_axis("run", KeyCode::ArrowLeft, Negative)?
        .bind_key_axis("run", KeyCode::KeyD, Positive)?
        .bind_key_axis("run", KeyCode::ArrowRight, Positive)?;
    world.insert_resource(ActionMaps::new(bindings.build()?));
    let sky = image(world, 880, 400, sky)?;
    world.spawn((Transform::default(), sprite(sky, Vec2::new(44., 20.), -4)));
    let rock = image(world, 48, 24, tile)?;
    let atlas = TileAtlasLayout::grid(Vec2::splat(24.), 2, 1);
    let tiles = TileSet::from_image(rock, atlas).with_sampler(SamplerDescriptor::NEAREST_CLAMP);
    use TileCollision2d as Tile;
    let mut map = Tilemap::new(Vec2::ONE).with_tileset(add_asset(world, tiles)?);
    let ground = [(-13..-1, -3), (1..13, -3)];
    let ledges = [(-3..3, -1), (4..7, 1), (11..14, 2)];
    for (columns, top) in ground.into_iter().chain(ledges) {
        for x in columns {
            for y in (if top < -1 { -9 } else { top })..=top {
                let cell = TileCell::new(TileIndex::new(u32::from(y < top)));
                map.set_cell(TileCoord::new(x, y), cell);
            }
        }
    }
    let cells = map.cells().map(|(p, _)| {
        let kind = if p.y >= -1 {
            Tile::ONE_WAY
        } else {
            Tile::SOLID
        };
        (p.x, p.y, kind)
    });
    let grid = TilemapColliderGrid2d::new(map.tile_size, cells);
    world.spawn((map, grid));
    let mut slope = Transform::from_xy(-5.5, -1.7);
    slope.rotation = Quat::from_rotation_z(0.34);
    let ramp = Vec2::new(3.3, 0.4);
    let turf = image(world, 24, 10, tile)?;
    world.spawn((slope, Collider2d::rect(ramp), sprite(turf, ramp, 1)));
    let striped = image(world, 48, 12, |x, y| match y {
        0..=2 => 0xfff8c5,
        3..=8 if (x + y) % 12 < 6 => 0xff7650,
        9.. => 0x13162f,
        _ => 0x58334f,
    })?;
    let block = |x, y, size| {
        let surface = sprite(striped, size, 1);
        (Transform::from_xy(x, y), Collider2d::rect(size), surface)
    };
    world.spawn(block(PAD.x, PAD.y, Vec2::new(1.2, 0.16)));
    let lift = block(9., 1., Vec2::new(2.4, 0.38));
    world.spawn((lift, Lift, RigidBody2d::KinematicPosition));
    let light = image(world, 48, 48, |x, y| {
        let (a, b) = ((x - 24).abs(), (y - 24).abs());
        match a * 3 + b * 2 {
            0..=13 => 0xfffbc1,
            14..=22 => 0xffb422,
            23..=26 => 0xf4772f,
            _ if (a == 0 || b == 0) && a + b < 18 => 0xffe584,
            _ => {
                let fade = (1. - (a * a + b * b) as f32 / 576.).max(0.);
                ((1 + (fade.powi(4) * 145.) as u32) << 24) | 0xff9220
            }
        }
    })?;
    let trail = [(-8.8, -1.), (-6., 0.4), (-2.5, 1.3), (-0.65, 0.95)];
    let ridge = [(1., 1.1), (4.5, 3.), (6.5, 3.), (9., 2.5), (12., 4.)];
    for (x, y) in trail.into_iter().chain(ridge) {
        let sensor = (Beacon(y), Sensor2d, Collider2d::circle(0.24));
        let orb = sprite(light, Vec2::splat(1.5), 2);
        world.spawn((sensor, Transform::from_xy(x, y), orb));
    }
    let mut camera = Camera::flat_2d().with_target(target);
    if let CameraProjection::Orthographic { height, .. } = &mut camera.projection {
        *height = 12.;
    }
    world.spawn((camera, Transform::from_xy(SPAWN.x, 0.)));
    let collider = Collider2d::capsule_y(0.22, 0.28);
    let controller = PlatformerCharacter::new(collider.clone(), PlatformerConfig::default())?;
    let player = Jumper {
        timers: JUMP,
        ..Default::default()
    };
    let runner = sprite(image(world, 24, 24, hero)?, Vec2::splat(1.2), 4);
    let body = (RigidBody2d::KinematicPosition, collider, controller);
    let sparks = ParticleEmitter2d::new(ParticleEmitterConfig {
        speed_range: (2.0..=6.0).into(),
        gravity: Vec2::new(0., -10.),
        size_over_life: [0.13, 0.].into(),
        layer: 5,
        color_over_life: [Color::from_hex(0xffe877), Color::from_hex(0xff823d)].into(),
        ..Default::default()
    })?;
    let burst = (sparks, ParticleEmitterState2d::default());
    let pose = Transform::from_xy(SPAWN.x, SPAWN.y);
    world.spawn((player, body, pose, runner, burst));
    Ok(())
}

fn move_lift(time: Res<FixedTime>, mut lift: Single<&mut Transform, With<Lift>>) {
    lift.translation.x = 9. + 1.45 * (time.elapsed_seconds() as f32 * 1.6).sin();
}

fn jump(
    actions: Res<FixedActionState>,
    mut exit: ResMut<AppExitRequests>,
    physics: Res<PhysicsWorld2d>,
    time: Res<FixedTime>,
    controller: Single<&PlatformerCharacter>,
    mut player: Single<(Entity, &mut Jumper, &mut Transform, &mut Sprite)>,
) -> SystemResult {
    if actions.just_pressed("exit") {
        exit.request_exit();
    }
    let (entity, p, pose, sprite) = &mut *player;
    if pose.translation.y < -6. || pose.translation.x.abs() > 14. {
        pose.set_xy(SPAWN);
        p.velocity = Vec2::ZERO;
        p.grounded = false;
        p.timers = JUMP;
    }
    let dt = time.delta_seconds();
    let grounded = p.grounded;
    let axis = actions.axis("run").clamp(-1., 1.);
    let change = if axis == 0. { 65. } else { 48. } * dt;
    let acceleration = (axis * 6.2 - p.velocity.x).clamp(-change, change);
    p.velocity.x += acceleration;
    let pressed = actions.just_pressed("jump");
    let jumped_now = p.timers.tick(time.delta(), grounded, pressed);
    if jumped_now {
        // Respect pre-landing tap-and-release when consuming a buffered jump.
        p.velocity.y = if actions.pressed("jump") {
            10.4
        } else {
            10.4 * 0.45
        };
    } else if actions.just_released("jump") && p.velocity.y > 0. {
        p.velocity.y *= 0.45;
    }
    p.velocity.y = (p.velocity.y - 23.5 * dt).max(-18.);
    let delta = p.velocity * dt;
    let filter = PhysicsQueryFilter2d {
        exclude: Some(*entity),
        ..Default::default()
    };
    let start = PhysicsPose2d::new(pose.xy(), 0.);
    let motion = physics.move_platformer(&controller, start, delta, time.delta(), filter)?;
    pose.translation += motion.translation.extend(0.);
    p.grounded = motion.grounded && p.velocity.y <= 0.;
    if p.grounded || motion.hit_ceiling {
        p.velocity.y = 0.;
    }
    let pad = pose.xy() - PAD;
    if p.grounded && pad.x.abs() < 0.85 && (0.40..0.64).contains(&pad.y) {
        p.velocity.y = 14.;
        p.grounded = false;
        p.timers = JUMP;
    }
    p.squash = (p.squash - dt * 1.6).max(0.);
    if p.grounded && !grounded {
        p.squash = 0.24;
    }
    let stride = (time.elapsed_seconds() as f32 * 22.).sin() * p.velocity.x.abs() * 0.008;
    let rise = p.velocity.y.abs() * 0.009;
    let stretch = if p.grounded { stride - p.squash } else { rise };
    sprite.size = Vec2::new(1.2 - stretch, 1.2 + stretch);
    if axis != 0. {
        sprite.flip_x = axis < 0.;
    }
    p.climbing = motion.grounded && motion.slope_angle.is_some_and(|a| a > 0.2);
    Ok(())
}

fn collect(
    mut commands: Commands,
    mut events: MessageReader<SensorEvent2d>,
    mut player: Single<(Entity, &mut Jumper, &mut ParticleEmitterState2d)>,
    beacons: Query<(), With<Beacon>>,
) {
    for &event in events.read() {
        if matches!(event, SensorEvent2d::Entered { .. })
            && let Some(id) = event.other(player.0)
            && beacons.contains(id)
        {
            commands.entity(id).despawn();
            player.1.pickups += 1;
            player.2.burst(20);
        }
    }
}

fn animate(time: Res<FixedTime>, mut lights: Query<(&Beacon, &mut Transform, &mut Sprite)>) {
    for (light, mut pose, mut sprite) in &mut lights {
        let phase = time.elapsed_seconds() as f32 * 4. + pose.translation.x;
        pose.translation.y = light.0 + 0.09 * phase.sin();
        sprite.size = Vec2::splat(1.55 + 0.2 * phase.cos());
    }
}

fn follow(
    time: Res<FixedTime>,
    player: Single<(&Jumper, &Transform)>,
    mut camera: Single<&mut Transform, (With<Camera>, Without<Jumper>)>,
) {
    let goal = player.1.xy() + Vec2::new(player.0.velocity.x * 0.35, 1.);
    let ease = 1. - (-5. * time.delta_seconds()).exp();
    let next = camera.xy().lerp(goal, ease);
    camera.set_xy(next.clamp(Vec2::new(-10., 0.), Vec2::new(10., 3.5)));
}

#[cfg(not(target_arch = "wasm32"))]
fn demo_input(
    mut edges: MessageWriter<InputEdge>,
    mut demo: ResMut<DemoRun>,
    time: Res<FrameExecutionStart>,
    clock: Res<RealTime>,
    presentation: Option<Res<DesktopPresentation>>,
    mut exit: ResMut<AppExitRequests>,
    player: Single<(&Jumper, &Transform)>,
) {
    use ButtonTransitionPhase::{Pressed, Released};
    let mut key = |key, phase| edges.write(InputEdge::primary(InputEdgeKind::Key { key, phase }));
    let (p, pose) = *player;
    let reached_ledge = p.grounded && pose.translation.y > 0.4 && p.pickups > 0;
    demo.climbed |= p.climbing;
    demo.airborne |= demo.jumped && !p.grounded && pose.translation.y > 1.;
    if demo.climbed && !demo.jumped && p.grounded && pose.translation.x >= -4.9 {
        demo.jumped = true;
        key(KeyCode::Space, Pressed);
    }
    if demo.airborne && reached_ledge && demo.landed.is_none() {
        demo.landed = Some(time.frame());
        key(KeyCode::Space, Released);
    }
    let run = (p.grounded || demo.jumped) && pose.translation.x < -0.75;
    if demo.moving != run {
        demo.moving = run;
        key(KeyCode::KeyD, if run { Pressed } else { Released });
    }
    if let Some(frame) = presentation.as_ref().and_then(|p| p.latest())
        && demo.landed.is_some_and(|n| frame.frame_index >= n)
    {
        let size = frame.extent;
        println!("{VERIFIED} presented={}x{}", size.width, size.height);
        exit.request_success();
    } else if clock.elapsed_seconds() > 12. {
        eprintln!("Platformer timed out: {demo:?}");
        exit.request_exit();
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn scripted_input_climbs_lands_and_collects_the_beacon() {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless()).unwrap();
    configure(&mut app, RenderTarget::PrimaryWindow, true).unwrap();
    let frame = Duration::from_secs_f64(1. / 144.);
    for _ in 0..576 {
        app.update_with_delta(frame).unwrap();
    }
    let run = app.world().resource::<DemoRun>();
    assert!(run.landed.is_some(), "{run:?}");
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn moving_lift_carries_standing_player_without_double_drift() {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless()).unwrap();
    configure(&mut app, RenderTarget::PrimaryWindow, false).unwrap();
    let step = FixedTime::DEFAULT_TIMESTEP;
    app.update_with_delta(step).unwrap();
    {
        let world = app.world_mut().unwrap();
        let mut q = world.query_filtered::<&mut Transform, With<Jumper>>();
        let mut pose = q.single_mut(world).unwrap();
        pose.set_xy(Vec2::new(9.0, 1.75));
    }
    // Settle onto the moving lift, then ride for one full oscillation cycle (~4 s).
    for _ in 0..20 {
        app.update_with_delta(step).unwrap();
    }
    let (grounded0, initial_dx) = {
        let world = app.world_mut().unwrap();
        let (grounded, px) = {
            let mut player_q = world.query_filtered::<(&Jumper, &Transform), Without<Lift>>();
            let (player, p0) = player_q.single(world).unwrap();
            (player.grounded, p0.translation.x)
        };
        let lx = {
            let mut lift_q = world.query_filtered::<&Transform, With<Lift>>();
            lift_q.single(world).unwrap().translation.x
        };
        (grounded, px - lx)
    };
    assert!(grounded0, "player should be settled on moving lift");
    for _ in 0..240 {
        app.update_with_delta(step).unwrap();
    }
    let (grounded1, final_dx) = {
        let world = app.world_mut().unwrap();
        let (grounded, px) = {
            let mut player_q = world.query_filtered::<(&Jumper, &Transform), Without<Lift>>();
            let (player, p1) = player_q.single(world).unwrap();
            (player.grounded, p1.translation.x)
        };
        let lx = {
            let mut lift_q = world.query_filtered::<&Transform, With<Lift>>();
            lift_q.single(world).unwrap().translation.x
        };
        (grounded, px - lx)
    };
    assert!(grounded1, "player slipped off the moving lift");
    assert!(
        (final_dx - initial_dx).abs() < 0.15,
        "double carry drift detected: initial_dx={initial_dx:.3}, final_dx={final_dx:.3}"
    );
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn buffered_short_tap_jumps_lower_than_buffered_hold() {
    use ButtonTransitionPhase::{Pressed, Released};
    let run_case = |release_before_landing: bool| -> f32 {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::headless()).unwrap();
        configure(&mut app, RenderTarget::PrimaryWindow, false).unwrap();
        let step = FixedTime::DEFAULT_TIMESTEP;
        app.update_with_delta(step).unwrap();
        // Start slightly above flat ground while descending so jump press buffers before touchdown.
        {
            let world = app.world_mut().unwrap();
            let mut q = world.query_filtered::<(&mut Jumper, &mut Transform), Without<Lift>>();
            let (mut j, mut pose) = q.single_mut(world).unwrap();
            pose.set_xy(Vec2::new(-8.0, -1.75));
            j.velocity = Vec2::new(0.0, -5.0);
            j.grounded = false;
        }
        let mut peak_y = f32::NEG_INFINITY;
        for tick in 0..45 {
            if tick == 0 {
                let mut edges = app
                    .world_mut()
                    .unwrap()
                    .resource_mut::<Messages<InputEdge>>();
                edges.write(InputEdge::primary(InputEdgeKind::Key {
                    key: KeyCode::Space,
                    phase: Pressed,
                }));
            }
            if release_before_landing && tick == 1 {
                let mut edges = app
                    .world_mut()
                    .unwrap()
                    .resource_mut::<Messages<InputEdge>>();
                edges.write(InputEdge::primary(InputEdgeKind::Key {
                    key: KeyCode::Space,
                    phase: Released,
                }));
            }
            app.update_with_delta(step).unwrap();
            let world = app.world_mut().unwrap();
            let mut q = world.query_filtered::<&Transform, With<Jumper>>();
            peak_y = peak_y.max(q.single(world).unwrap().translation.y);
        }
        peak_y
    };
    let short_peak = run_case(true);
    let hold_peak = run_case(false);
    assert!(
        hold_peak - short_peak > 0.7,
        "buffered short tap ({short_peak:.2}) should jump meaningfully lower than buffered hold ({hold_peak:.2})"
    );
}
