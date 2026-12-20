//! A shared prediction arena with independent lockstep and rollback peers.
mod arena;
mod display;
use arena::Match;
use nara::prelude::*;
type DemoResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const EXTENT: Extent2d = Extent2d {
    width: 1280,
    height: 720,
};

#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive());

#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;

#[cfg(not(target_arch = "wasm32"))]
fn main() -> DemoResult {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    const HELP: &str = "Usage: rollback_arena_2d [--verify [--output-dir] DIR]";
    match args.as_slice() {
        [] => interactive(),
        [s] if s == "--help" || s == "-h" => {
            println!("{HELP}");
            Ok(())
        }
        [s, dir]
            if s == "--verify" && !dir.is_empty() && !dir.as_encoded_bytes().starts_with(b"-") =>
        {
            verify(dir.as_ref())
        }
        [s, flag, dir] if s == "--verify" && flag == "--output-dir" && !dir.is_empty() => {
            verify(dir.as_ref())
        }
        _ => Err(HELP.into()),
    }
}

fn interactive() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Nara | Rollback Arena 2D")
            .with_window_size(EXTENT.width, EXTENT.height),
    )?;
    // Launch interactive & Web Gallery sessions with 120 ms simulated lag so
    // authoritative ghosts, golden rewind arcs, and snap vectors are visible immediately.
    configure(&mut app, RenderTarget::PrimaryWindow, 120)?;
    app.run()?;
    Ok(())
}

#[derive(Resource, Default)]
pub(crate) struct Controls {
    drive: Vec2,
    fire: bool,
    cursor_logical: Option<Vec2>,
    pub(crate) hovered: Option<display::HudAction>,
}

fn configure(app: &mut App, target: RenderTarget, initial_lag_ms: u64) -> DemoResult {
    let world = app.world_mut()?;
    let mut duel = Match::new()?;
    duel.lag_ms = initial_lag_ms;
    world.insert_non_send(duel);
    world.spawn((
        Camera2d {
            target,
            clear_color: Some(Color::rgb(0.004, 0.007, 0.024)),
            ..Default::default()
        }
        .with_viewport_height(720.),
        Transform2d::default(),
        HdrSettings::linear(),
        BloomSettings {
            threshold: 0.94,
            intensity: 0.26,
            soft_knee: 0.12,
            radius: 6.,
            ..BloomSettings::hdr()
        },
    ));
    display::install(world)?;
    install_systems(app, target)?;
    Ok(())
}

fn install_systems(app: &mut App, _target: RenderTarget) -> DemoResult {
    #[cfg(feature = "audio")]
    if _target == RenderTarget::PrimaryWindow {
        let clip = add_asset(
            app.world_mut()?,
            AudioClip::from_bytes(include_bytes!("../assets/pickup.wav"))?,
        )?;
        let play_confirmed =
            move |duel: NonSend<Match>, mut played: Local<u64>, mut commands: Commands| {
                let total = duel.delivered.iter().sum();
                for _ in *played..total {
                    commands.spawn(AudioPlayer::one_shot(clip));
                }
                *played = total;
            };
        app.add_systems(Update, play_confirmed.after(controls))?;
    }
    app.init_resource::<Controls>()?
        .add_systems(Update, (controls, display::draw).chain())?
        .add_systems(FixedUpdate, simulate.in_set(FixedUpdateSet::Simulate))?;
    Ok(())
}

fn apply_hud_action(duel: &mut Match, action: display::HudAction) {
    match action {
        display::HudAction::CycleLag => duel.cycle_lag(),
        display::HudAction::LagSpike => duel.burst = 4,
        display::HudAction::ToggleGhosts => duel.show_ghosts = !duel.show_ghosts,
        display::HudAction::ToggleControl => duel.toggle_control_mode(),
    }
}

fn controls(
    keys: Res<ButtonInput<KeyCode>>,
    input_frame: Option<Res<InputFrame>>,
    pointer: WorldPointer,
    cameras: Query<Entity, With<Camera2d>>,
    mut duel: NonSendMut<Match>,
    mut controls: ResMut<Controls>,
) {
    use KeyCode::*;
    if keys.just_pressed(KeyJ) {
        duel.cycle_lag();
    }
    if keys.just_pressed(KeyL) {
        duel.burst = 4;
    }
    if keys.just_pressed(KeyG) {
        duel.show_ghosts = !duel.show_ghosts;
    }
    if keys.just_pressed(KeyC) {
        duel.toggle_control_mode();
    }
    if let Some(frame) = input_frame.as_deref() {
        let camera = cameras.iter().next();
        let mut clicked_pos = None;
        for (index, edge) in frame.edges().iter().enumerate() {
            if frame.is_consumed(index) {
                continue;
            }
            match edge.kind {
                InputEdgeKind::PointerMoved { position, .. } => {
                    controls.cursor_logical = Some(position);
                }
                InputEdgeKind::PointerLeft { .. } | InputEdgeKind::PointerCaptureLost { .. } => {
                    controls.cursor_logical = None;
                }
                InputEdgeKind::PointerButton {
                    button: MouseButton::Left,
                    phase: ButtonTransitionPhase::Pressed,
                    position,
                    ..
                } => {
                    let pos = position.or(controls.cursor_logical);
                    controls.cursor_logical = pos;
                    clicked_pos = pos;
                }
                InputEdgeKind::Touch {
                    phase: TouchPhase::Started,
                    position,
                    ..
                } => {
                    controls.cursor_logical = Some(position);
                    clicked_pos = Some(position);
                }
                _ => {}
            }
        }
        controls.hovered = camera
            .zip(controls.cursor_logical)
            .and_then(|(cam, pos)| pointer.window_to_world(cam, pos))
            .and_then(display::hit_test_button);
        if let Some(action) = camera
            .zip(clicked_pos)
            .and_then(|(cam, pos)| pointer.window_to_world(cam, pos))
            .and_then(display::hit_test_button)
        {
            apply_hud_action(&mut duel, action);
        }
    }
    let axis = |a, b| f32::from(keys.pressed(a)) - f32::from(keys.pressed(b));
    controls.drive = Vec2::new(axis(KeyD, KeyA), axis(KeyW, KeyS)).normalize_or_zero();
    controls.fire |= keys.just_pressed(Space) || keys.pressed(Space);
}
fn simulate(mut duel: NonSendMut<Match>, mut controls: ResMut<Controls>) -> SystemResult {
    duel.advance(controls.drive, std::mem::take(&mut controls.fire))?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn verify(dir: &std::path::Path) -> DemoResult {
    use nara::render_wgpu::{OffscreenRunner, write_rgba8_png};
    std::fs::create_dir_all(dir)?;
    let (gpu, config) = showcase_verify::request_offscreen()?;
    println!("adapter={}", gpu.adapter().get_info().name);
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let mut builder = OffscreenRunner::builder(gpu, app, EXTENT, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    configure(builder.app_mut(), target, 0)?;
    let mut runner = builder.start()?;
    let step = FixedTime::DEFAULT_TIMESTEP;
    for (name, lag, ticks) in [("sync", 0, 112), ("jitter", 160, 147)] {
        runner
            .runtime_mut()
            .apply_command(move |world: &mut World| {
                world.non_send_mut::<Match>().lag_ms = lag;
            })?;
        for _ in 0..ticks - 4 {
            runner.runtime_mut().drive(step)?;
        }
        if lag > 0 {
            runner.runtime_mut().apply_command(|world: &mut World| {
                world.non_send_mut::<Match>().burst = 4;
            })?;
        }
        let frame = runner.step_frames(4, step)?;
        let duel = runner.runtime().world().non_send::<Match>();
        let game = duel.game();
        assert_eq!(game.changed, duel.reference().changed);
        assert_eq!(game.changed, 2);
        assert!(duel.delivered.iter().sum::<u64>() > 0);
        assert_eq!(duel.duplicates, 0);
        if lag > 0 {
            assert!(duel.rewinds > 0 && duel.confirmed < game.tick);
        } else {
            assert_eq!(duel.confirmed, game.tick);
            assert_eq!(duel.rewinds, 0);
        }
        println!(
            "{name} tick={} confirmed={} match=100% digest={:02x?} rollback_count={} changed={}/{} effects={:?} duplicate_confirmed_effects={} incompatible=0",
            game.tick,
            duel.confirmed,
            duel.digests[0],
            duel.rewinds,
            game.changed,
            duel.reference().changed,
            duel.delivered,
            duel.duplicates
        );
        let rgba = runner.readback_primary(&frame)?;
        write_rgba8_png(
            dir.join(format!("rollback_arena_{name}.png")),
            EXTENT.width,
            EXTENT.height,
            &rgba,
        )?;
    }
    // Confirm the last burst too, including every speculative hit in the capture.
    runner.runtime_mut().apply_command(|world: &mut World| {
        world.non_send_mut::<Match>().lag_ms = 0;
    })?;
    runner.runtime_mut().drive(step)?;
    let duel = runner.runtime().world().non_send::<Match>();
    assert_eq!(duel.confirmed, duel.game().tick);
    assert_eq!(duel.delivered, duel.reference().score);
    assert_eq!(duel.duplicates, 0);
    println!(
        "drained through={} effects={:?} rollbacks={}",
        duel.confirmed, duel.delivered, duel.rewinds
    );
    runner.finish()?;
    Ok(())
}

#[cfg(test)]
#[test]
fn rollback_arena_2d_schedules_have_no_ambiguities() {
    let mut app = App::new();
    #[cfg(feature = "audio")]
    app.add_plugin(nara::asset::AssetPlugin).unwrap();
    install_systems(&mut app, RenderTarget::PrimaryWindow).unwrap();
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
fn hud_buttons_hit_test_and_apply_actions_cleanly() {
    let mut duel = Match::new().unwrap();
    assert_eq!(
        display::hit_test_button(Vec2::new(-478., -341.)),
        Some(display::HudAction::CycleLag)
    );
    assert_eq!(
        display::hit_test_button(Vec2::new(-246., -341.)),
        Some(display::HudAction::LagSpike)
    );
    assert_eq!(
        display::hit_test_button(Vec2::new(-22., -341.)),
        Some(display::HudAction::ToggleGhosts)
    );
    assert_eq!(
        display::hit_test_button(Vec2::new(206., -341.)),
        Some(display::HudAction::ToggleControl)
    );
    assert_eq!(display::hit_test_button(Vec2::ZERO), None);

    apply_hud_action(&mut duel, display::HudAction::CycleLag);
    assert_eq!(duel.lag_ms, 80);
    apply_hud_action(&mut duel, display::HudAction::LagSpike);
    assert_eq!(duel.burst, 4);
    apply_hud_action(&mut duel, display::HudAction::ToggleGhosts);
    assert!(!duel.show_ghosts);
    apply_hud_action(&mut duel, display::HudAction::ToggleControl);
    assert!(duel.is_manual());
    apply_hud_action(&mut duel, display::HudAction::ToggleControl);
    assert!(!duel.is_manual());
}
