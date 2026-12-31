//! Compare a lockstep Reelback peer with a predicting peer over a virtual SimNet link.
mod arena;
mod display;
mod net_pose;
use arena::Match;
use display::HudAction;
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
    const HELP: &str = "Usage: rollback_arena_2d [--verify [--out | --output-dir] DIR]";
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
        [s, flag, dir]
            if s == "--verify"
                && (flag == "--output-dir" || flag == "--out")
                && !dir.is_empty() =>
        {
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
    configure(&mut app, RenderTarget::PrimaryWindow)?;
    app.run()?;
    Ok(())
}

#[derive(Resource, Default)]
pub(crate) struct Controls {
    drive: Vec2,
    fire: bool,
    cursor_logical: Option<Vec2>,
    hovered: Option<HudAction>,
    diagnostics: bool,
    slow: bool,
    phase: u8,
}

fn configure(app: &mut App, target: RenderTarget) -> DemoResult {
    let world = app.world_mut()?;
    world.insert_non_send(Match::new()?);
    world.spawn((
        Camera {
            target,
            clear_color: Some(Color::rgb(0.004, 0.007, 0.024)),
            ..Camera::flat_2d()
        },
        Transform::default(),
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

impl Controls {
    fn apply(&mut self, duel: &mut Match, action: HudAction) -> SystemResult {
        use HudAction::*;
        match action {
            NoLag => {
                duel.lag_ms = 0;
                duel.burst = 0;
                duel.forced_turn = None;
            }
            AddLag => duel.lag_ms = 160,
            Turn => duel.force_turn(),
            Slow => {
                self.slow = !self.slow;
                self.phase = 0;
            }
            Reset => {
                *duel = Match::new().map_err(|error| error.to_string())?;
                *self = Self::default();
            }
            Diagnostics => self.diagnostics = !self.diagnostics,
            CycleLag => duel.cycle_lag(),
            LagSpike => duel.burst = 4,
            ToggleGhosts => duel.show_ghosts = !duel.show_ghosts,
            ToggleControl => duel.toggle_control_mode(),
        }
        Ok(())
    }

    fn step(&mut self, duel: &mut Match) -> SystemResult {
        // Throttle the host clock. Each peer still receives the same fixed dt.
        if self.slow {
            self.phase = (self.phase + 1) % 4;
            if self.phase != 0 {
                return Ok(());
            }
        }
        if !duel.desynced() {
            // Match latches the first divergent settled sample for inspection until reset.
            duel.advance(self.drive, std::mem::take(&mut self.fire))?;
        }
        Ok(())
    }
}

fn controls(
    keys: Res<ButtonInput<KeyCode>>,
    input_frame: Option<Res<InputFrame>>,
    pointer: WorldPointer,
    cameras: Query<(Entity, &Camera)>,
    mut duel: NonSendMut<Match>,
    mut controls: ResMut<Controls>,
) -> SystemResult {
    use HudAction::*;
    use KeyCode::*;
    let shift = keys.pressed(ShiftLeft) || keys.pressed(ShiftRight);
    for (key, action) in [
        (Digit1, NoLag),
        (Digit2, AddLag),
        (Digit3, Turn),
        (Digit4, Slow),
        (KeyR, Reset),
        (KeyC, ToggleControl),
        (KeyJ, CycleLag),
        (KeyL, LagSpike),
        (KeyG, ToggleGhosts),
    ] {
        if keys.just_pressed(key) {
            controls.apply(&mut duel, action)?;
        }
    }
    if keys.just_pressed(KeyD) && (!duel.is_manual() || shift) {
        controls.apply(&mut duel, Diagnostics)?;
    }
    if let Some(frame) = input_frame.as_deref() {
        let camera = cameras
            .iter()
            .find(|(_, c)| c.flat().is_some())
            .map(|(id, _)| id);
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
            .and_then(|pos| display::hit_test_button(pos, controls.diagnostics));
        if let Some(action) = camera
            .zip(clicked_pos)
            .and_then(|(cam, pos)| pointer.window_to_world(cam, pos))
            .and_then(|pos| display::hit_test_button(pos, controls.diagnostics))
        {
            controls.apply(&mut duel, action)?;
        }
    }
    let right = keys.pressed(KeyD) && duel.is_manual() && !shift;
    controls.drive = Vec2::new(
        f32::from(right) - f32::from(keys.pressed(KeyA)),
        f32::from(keys.pressed(KeyW)) - f32::from(keys.pressed(KeyS)),
    )
    .normalize_or_zero();
    controls.fire |= keys.just_pressed(Space) || keys.pressed(Space);
    Ok(())
}
fn simulate(mut duel: NonSendMut<Match>, mut controls: ResMut<Controls>) -> SystemResult {
    controls.step(&mut duel)
}

#[cfg(not(target_arch = "wasm32"))]
fn verify(dir: &std::path::Path) -> DemoResult {
    use nara::render_wgpu::{OffscreenRunner, write_rgba8_png};
    std::fs::create_dir_all(dir)?;
    let (gpu, mut config) = showcase_verify::request_offscreen()?;
    config.warmup_frames = 1;
    config.assert_zero_steady_allocations = true;
    println!("adapter={}", gpu.adapter().get_info().name);
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let mut builder = OffscreenRunner::builder(gpu, app, EXTENT, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    configure(builder.app_mut(), target)?;
    let mut runner = builder.start()?;
    let step = FixedTime::DEFAULT_TIMESTEP;
    runner.step_frames(1, std::time::Duration::ZERO)?;
    for (name, ticks, gallery) in [
        ("baseline_0ms", 103, Some("sync")),
        ("lag_prediction", 10, None),
        ("lag_prediction_correction", 2, Some("jitter")),
        ("diagnostics_view", 3, None),
    ] {
        if name == "lag_prediction" {
            runner.runtime_mut().apply_command(|world: &mut World| {
                world.non_send_mut::<Match>().force_turn();
            })?;
        } else if name == "diagnostics_view" {
            runner.runtime_mut().apply_command(|world: &mut World| {
                world.resource_mut::<Controls>().diagnostics = true;
            })?;
        }
        for _ in 1..ticks {
            runner.runtime_mut().drive(step)?;
        }
        let frame = runner.step_frames(1, step)?;
        let duel = runner.runtime().world().non_send::<Match>();
        let game = duel.game();
        assert_eq!(game.changed, duel.reference().changed);
        assert_eq!(game.changed, 2);
        assert!(duel.delivered.iter().sum::<u64>() > 0);
        assert_eq!(duel.duplicates, 0);
        assert!(duel.confirmed > 0);
        assert_eq!(duel.matching(), duel.confirmed);
        assert_eq!(duel.digests[0], duel.digests[1]);
        assert_eq!(game.tick - duel.confirmed, duel.in_flight());
        match name {
            "baseline_0ms" => {
                assert_eq!(duel.confirmed, game.tick);
                assert_eq!(duel.rewinds, 0);
                assert!(game == duel.reference());
            }
            "lag_prediction" => {
                assert!(
                    game.ship_position(1)
                        .distance(duel.reference().ship_position(1))
                        > 1.
                );
                assert_eq!(game.ships[0], duel.reference().ships[0]);
                assert_eq!(duel.rewinds, 0);
            }
            _ => {
                assert!(duel.rewinds > 0 && duel.confirmed < game.tick);
                duel.check_rollback();
                assert!(
                    duel.correction
                        .is_some_and(|c| c.before.distance(c.after) > 1.)
                );
                assert!(game == duel.reference());
            }
        }
        println!(
            "{name} tick={} confirmed={} matching={} in_flight={} rollback_count={} changed={}/{} effects={:?} duplicate_confirmed_effects={}",
            game.tick,
            duel.confirmed,
            duel.matching(),
            duel.in_flight(),
            duel.rewinds,
            game.changed,
            duel.reference().changed,
            duel.delivered,
            duel.duplicates
        );
        let rgba = runner.readback_primary(&frame)?;
        let path = dir.join(format!("{name}.png"));
        write_rgba8_png(&path, EXTENT.width, EXTENT.height, &rgba)?;
        if let Some(alias) = gallery {
            std::fs::copy(path, dir.join(format!("rollback_arena_{alias}.png")))?;
        }
    }
    // Drain the delayed inputs, including every speculative hit in the capture.
    runner.runtime_mut().apply_command(|world: &mut World| {
        world.non_send_mut::<Match>().lag_ms = 0;
    })?;
    runner.runtime_mut().drive(step)?;
    let duel = runner.runtime().world().non_send::<Match>();
    assert_eq!(duel.confirmed, duel.game().tick);
    assert_eq!(duel.matching(), duel.confirmed);
    assert!(duel.game() == duel.reference());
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
fn guided_turn_replays_the_same_tick_and_drains_confirmed_effects() {
    use HudAction::*;
    let mut duel = Match::new().unwrap();
    let mut controls = Controls::default();
    for _ in 0..103 {
        controls.step(&mut duel).unwrap();
        assert!(duel.game() == duel.reference());
        assert_eq!(duel.matching(), duel.game().tick);
    }
    controls.apply(&mut duel, AddLag).unwrap();
    controls.apply(&mut duel, Turn).unwrap();
    controls.apply(&mut duel, Slow).unwrap();
    controls.drive = Vec2::Y;
    controls.fire = true;
    for _ in 0..40 {
        controls.step(&mut duel).unwrap();
    }
    assert_eq!(duel.game().tick, 113);
    assert_eq!(duel.game().ships[0], duel.reference().ships[0]);
    let before = duel.game().ship_position(1);
    let after = duel.reference().ship_position(1);
    assert!(before.distance(after) > 1.);
    assert_eq!(duel.in_flight(), 10);
    assert_eq!(duel.rewinds, 0);
    controls.apply(&mut duel, Slow).unwrap();
    controls.step(&mut duel).unwrap();
    let correction = duel.correction.unwrap();
    assert_eq!((correction.before, correction.after), (before, after));
    assert_eq!(duel.last_replay, Some((104, 113)));
    assert!(duel.game() == duel.reference());
    controls.apply(&mut duel, NoLag).unwrap();
    controls.step(&mut duel).unwrap();
    assert_eq!(duel.matching(), duel.game().tick);
    assert_eq!(duel.delivered, duel.reference().score);
    assert_ne!(duel.delivered, [0, 0]);
    assert_eq!(duel.duplicates, 0);
    controls.apply(&mut duel, Diagnostics).unwrap();
    assert!(controls.diagnostics);
    controls.apply(&mut duel, ToggleControl).unwrap();
    assert!(!duel.is_manual());
    controls.apply(&mut duel, ToggleControl).unwrap();
    assert!(duel.is_manual());
    controls.apply(&mut duel, Reset).unwrap();
    assert!(!controls.diagnostics && !duel.is_manual());
    assert_eq!((duel.matching(), duel.confirmed, duel.rewinds), (0, 0, 0));
}
