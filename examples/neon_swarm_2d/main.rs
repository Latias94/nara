#![forbid(unsafe_code)]

//! Neon Harbor Swarm. Run with --help for native capture and timing modes.
mod art;
mod harbor;
#[cfg(not(target_arch = "wasm32"))]
mod runner;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;
mod swarm;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive());

use nara::prelude::*;
use nara::render2d::lighting::LightingDiagnostics2d;
use std::{error::Error, fmt::Write};
type DemoResult<T = ()> = Result<T, Box<dyn Error>>;
const CYAN: Color = Color::rgb(0.04, 1.9, 2.7);
const AMBER: Color = Color::rgb(2.5, 0.78, 0.08);
const PINK: Color = Color::rgb(2.3, 0.045, 0.39);
const START: Vec2 = Vec2::new(-96., 0.);
const BLAST_COUNT: usize = 4;
const EXTENT: Extent2d = Extent2d {
    width: 1280,
    height: 720,
};
const PLAYER_LIMIT: Vec2 = Vec2::new(
    EXTENT.width as f32 / 2. - 30.,
    EXTENT.height as f32 / 2. - 30.,
);
const CAMERA_LIMIT: Vec2 = Vec2::new(EXTENT.width as f32 / 4., EXTENT.height as f32 / 4.);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Preset {
    Tactical,
    Swarm,
    Extreme,
    Lights,
}
impl Preset {
    const fn count(self) -> usize {
        match self {
            Self::Tactical | Self::Lights => 2500,
            Self::Swarm => 10000,
            Self::Extreme => 25_000,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Tactical => "01 / TACTICAL",
            Self::Swarm => "02 / SWARM",
            Self::Extreme => "03 / EXTREME",
            Self::Lights => "04 / LIGHTS",
        }
    }
}

#[derive(Resource)]
struct Game {
    preset: Preset,
    lit: bool,
    scripted: bool,
    time: f32,
    tick: usize,
    player: Vec2,
    score: u32,
    shield: f32,
    saw_bridge: bool,
    surge: bool,
    toggle_at: usize,
}
#[derive(Component)]
struct Pilot;
#[derive(Component)]
struct Reticle;
#[derive(Resource, Default, UiBindable, PartialEq)]
struct Hud {
    mode: String,
    total: String,
    telemetry: String,
    status: String,
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> DemoResult {
    const HELP: &str = "Usage: neon_swarm_2d [--verify [--output-dir] DIR | --stress]";
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    match args.as_slice() {
        [] => interactive(),
        [s] if s == "--help" || s == "-h" => {
            println!("{HELP}");
            Ok(())
        }
        [s] if s == "--stress" => runner::stress(),
        [s, path]
            if s == "--verify"
                && !path.is_empty()
                && !path.as_encoded_bytes().starts_with(b"-") =>
        {
            runner::verify(path.as_ref())
        }
        [s, flag, path] if s == "--verify" && flag == "--output-dir" && !path.is_empty() => {
            runner::verify(path.as_ref())
        }
        _ => Err(HELP.into()),
    }
}
fn interactive() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Nara | Neon Harbor Swarm")
            .with_window_size(EXTENT.width, EXTENT.height),
    )?;
    configure(&mut app, RenderTarget::PrimaryWindow, Preset::Swarm, false)?;
    app.run()?;
    Ok(())
}

fn trail(color: Color, width: f32) -> Trail2d {
    Trail2d::default()
        .with_layer(6)
        .with_width(width, 0.)
        .with_min_vertex_distance(1.)
        .with_lifetime(0.42)
        .with_color(color, color.with_alpha(0.))
}
fn configure(app: &mut App, target: RenderTarget, preset: Preset, scripted: bool) -> DemoResult {
    let world = app.world_mut()?;
    let a = art::Art::new(world)?;
    harbor::build(world, &a)?;
    swarm::Swarm::spawn(world, &a)?;
    world.spawn((
        Camera {
            target,
            clear_color: Some(Color::rgb(0.003, 0.01, 0.025)),
            ..Camera::flat_2d()
        },
        Transform::default(),
        Lighting2d::default(),
        HdrSettings::linear(),
        BloomSettings {
            threshold: 0.78,
            intensity: 0.4,
            soft_knee: 0.16,
            radius: 6.,
            ..BloomSettings::hdr()
        },
        VignetteSettings {
            intensity: 0.30,
            ..Default::default()
        },
    ));
    world.spawn((
        Pilot,
        TopDownCharacter::new(Collider2d::circle(16.), 0.25)?,
        Transform::from_translation(START.extend(0.0)),
        Sprite::from_image(a.craft, Vec2::splat(74.)).with_layer(10),
        Unlit2d,
        trail(CYAN, 10.),
        PointLight2d::default().with_color(CYAN).with_radius(202.),
        LightShadow2d::default().with_source_radius(3.),
    ));
    world.spawn((
        Reticle,
        Sprite::from_image(a.ring, Vec2::splat(103.))
            .with_tint(CYAN)
            .with_layer(9),
        Transform::from_translation(START.extend(0.0)),
        Unlit2d,
    ));
    for i in 0..BLAST_COUNT {
        let color = if i % 2 == 0 { PINK } else { AMBER };
        world.spawn((
            swarm::Blast(i, 0.),
            Transform::from_translation(START.extend(0.0)),
            PointLight2d::default().with_color(color).with_radius(96.),
            LightShadow2d::default().with_source_radius(2.),
            Unlit2d,
            ParticleEmitter2d::new(ParticleEmitterConfig {
                max_particles: 128,
                lifetime_range: (0.14..=0.36).into(),
                speed_range: (38.0..=176.0).into(),
                size_over_life: [3.6, 0.3].into(),
                color_over_life: [color, color.with_alpha(0.)].into(),
                layer: 11,
                seed: 117 + i as u64,
                ..Default::default()
            })?,
            ParticleEmitterState2d::default(),
        ));
    }
    // Rebuild with the nara_ui example `rebuild_fretb -- --write`.
    let doc = UiDocument::from_fretb_with_bindings(
        include_bytes!("hud.fretb"),
        "HarborHud",
        FretHostBindings {
            externs: Hud::FIELDS.iter().map(|f| format!("hud.{f}")).collect(),
            ..Default::default()
        },
    )?;
    let overlay = UiOverlay::new(doc).with_target(target);
    let id = overlay.id();
    world.spawn(overlay);
    app.insert_resource(Game {
        preset,
        scripted,
        lit: true,
        time: 0.,
        tick: 0,
        player: START,
        score: 0,
        shield: 100.,
        saw_bridge: false,
        surge: false,
        // Let the leading pair land before the next wave diverts.
        toggle_at: if scripted { 115 } else { 420 },
    })?;
    #[cfg(feature = "debug-hud")]
    app.insert_resource(DebugHudConfig {
        metrics: Some(DebugHudShortcut::bare(KeyCode::F2)),
        ..Default::default()
    })?;
    app.init_resource::<Hud>()?
        .bind_ui_resource::<Hud>(id, "hud")?;
    install_systems(app)?;
    Ok(())
}
fn controls(
    keys: Res<ButtonInput<KeyCode>>,
    mut game: ResMut<Game>,
    mut clock: ResMut<RuntimeTimeSettings>,
    mut overlay: Single<&mut UiOverlay>,
) -> SystemResult {
    use KeyCode::*;
    for (key, preset) in [
        (Digit1, Preset::Tactical),
        (Digit2, Preset::Swarm),
        (Digit3, Preset::Extreme),
        (Digit4, Preset::Lights),
    ] {
        if keys.just_pressed(key) {
            game.preset = preset;
        }
    }
    if keys.just_pressed(KeyZ) {
        game.toggle_at = game.tick;
    }
    if keys.just_pressed(KeyL) {
        game.lit = !game.lit;
    }
    if keys.just_pressed(Space) {
        // Freeze both game clocks while keeping Update alive for input and the HUD.
        let scale = if clock.time_scale() == 0. { 1. } else { 0. };
        clock.set_time_scale(scale)?;
    }
    if keys.just_pressed(F3) {
        overlay.visible = !overlay.visible;
    }
    Ok(())
}
fn pilot(
    mut game: ResMut<Game>,
    keys: Res<ButtonInput<KeyCode>>,
    clock: Res<FixedTime>,
    physics: Res<PhysicsWorld2d>,
    mut pilot: Single<(&TopDownCharacter, &mut Transform)>,
) -> SystemResult {
    game.time += clock.delta_seconds();
    game.tick += 1;
    let (controller, t) = &mut *pilot;
    let axis = |a, b| f32::from(keys.pressed(a)) - f32::from(keys.pressed(b));
    let input = if game.scripted {
        let angle = game.time * 2.8;
        Vec2::new(angle.cos(), angle.sin() * 0.6)
    } else {
        Vec2::new(
            axis(KeyCode::KeyD, KeyCode::KeyA),
            axis(KeyCode::KeyW, KeyCode::KeyS),
        )
        .normalize_or_zero()
    };
    let motion = physics.move_top_down_character(
        controller,
        PhysicsPose2d::new(t.xy(), 0.),
        input * clock.delta_seconds() * 202.,
        clock.delta(),
        None,
    )?;
    let position = (t.xy() + motion.translation).clamp(-PLAYER_LIMIT, PLAYER_LIMIT);
    t.set_xy(position);
    if input.length_squared() > 0.001 {
        t.rotation = Quat::from_rotation_z(input.to_angle());
    }
    game.player = t.xy();
    Ok(())
}
fn lights(
    game: Res<Game>,
    mut spots: Query<(&harbor::Search, &mut SpotLight2d)>,
    mut points: Query<(
        &mut PointLight2d,
        Option<&swarm::Blast>,
        Has<harbor::Beacon>,
    )>,
) {
    if !game.is_changed() {
        return;
    }
    for (s, mut light) in &mut spots {
        if light.enabled != game.lit {
            light.enabled = game.lit;
        }
        light.direction = Vec2::from_angle(s.0 + 0.48 * (game.time * 0.85 + s.0 * 3.).sin());
    }
    for (mut light, blast, base) in &mut points {
        let intensity = if !game.lit {
            0.
        } else if let Some(blast) = blast {
            blast.1 * 8.
        } else if base {
            2.1 + 0.7 * (game.time * 3.).sin()
        } else {
            3.1
        };
        if light.intensity != intensity {
            light.intensity = intensity;
        }
    }
}
fn camera(
    game: Res<Game>,
    mut cam: Single<(&mut Camera, &mut Transform, &mut Lighting2d)>,
    mut ring: Single<&mut Transform, (With<Reticle>, Without<Camera>)>,
) {
    if !game.is_changed() {
        return;
    }
    let (camera, t, light) = &mut *cam;
    let zoom = matches!(game.preset, Preset::Lights);
    let magnification = if zoom { 2.05 } else { 1. };
    if let CameraProjection::Orthographic { zoom, .. } = &mut camera.projection
        && *zoom != magnification
    {
        *zoom = magnification;
    }
    let position = if zoom {
        game.player.clamp(-CAMERA_LIMIT, CAMERA_LIMIT)
    } else {
        Vec2::ZERO
    };
    if t.xy() != position {
        t.set_xy(position);
    }
    let ambient = if game.lit {
        Color::rgb(0.18, 0.23, 0.33)
    } else {
        Color::WHITE
    };
    if light.ambient != ambient {
        light.ambient = ambient;
    }
    ring.set_xy(game.player);
    ring.rotation = Quat::from_rotation_z(game.time);
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct HudValues {
    preset: Preset,
    total: usize,
    telemetry: (usize, usize, usize),
    status: (&'static str, u32, u32, bool),
}

fn hud(
    game: Res<Game>,
    clock: Res<RuntimeTimeSettings>,
    mut model: ResMut<Hud>,
    overlay: Single<&UiOverlay>,
    (agents, batches): (Query<&NavAgent2d>, Query<&MultiMesh2d>),
    diagnostics: Res<LightingDiagnostics2d>,
    mut previous: Local<Option<HudValues>>,
) {
    if !overlay.visible {
        return;
    }
    let stats = diagnostics
        .views()
        .first()
        .map(|v| v.counts)
        .unwrap_or_default();
    let lights = stats.point_lights.applied + stats.spot_lights.applied;
    let total: usize = batches.iter().map(|m| m.visible_instances().len()).sum();
    let state = if clock.time_scale() == 0. {
        "PAUSED"
    } else if game.shield <= 0. {
        "BREACH"
    } else {
        "SHIELD"
    };
    let occluders = stats.occluders.applied;
    let agents = agents.iter().count();
    let values = HudValues {
        preset: game.preset,
        total,
        telemetry: (lights, occluders, agents),
        status: (
            state,
            game.shield.round_ties_even() as u32,
            game.score,
            game.surge,
        ),
    };
    if *previous == Some(values) {
        return;
    }
    let old = previous.replace(values);
    if old.is_none_or(|old| old.preset != values.preset) {
        model.mode.clear();
        model.mode.push_str(game.preset.label());
    }
    if old.is_none_or(|old| old.total != total) {
        model.total.clear();
        if total < 1000 {
            let _ = write!(model.total, "{total}");
        } else {
            let _ = write!(model.total, "{},{:03}", total / 1000, total % 1000);
        }
    }
    if old.is_none_or(|old| old.telemetry != values.telemetry) {
        model.telemetry.clear();
        let _ = write!(
            model.telemetry,
            "{lights} lights   /   {occluders} occluders   /   {agents} nav agents"
        );
    }
    if old.is_none_or(|old| old.status != values.status) {
        model.status.clear();
        let _ = write!(
            model.status,
            "{state} {:.0}%  /  {} HITS  /  Z  EMP {}",
            game.shield,
            game.score,
            if game.surge { "ON" } else { "OFF" }
        );
    }
}

fn install_systems(app: &mut App) -> Result<(), PluginError> {
    app.add_systems(
        FixedUpdate,
        harbor::traffic.in_set(FixedSimSet::Input).before(pilot),
    )?;
    app.add_systems(
        FixedUpdate,
        (pilot, harbor::agents, swarm::combat)
            .chain()
            .in_set(FixedUpdateSet::Simulate)
            .after(Physics2dSet::Step),
    )?;
    app.add_systems(
        Update,
        (controls, swarm::upload, lights, camera, hud).chain(),
    )?;
    Ok(())
}

#[cfg(test)]
#[test]
fn neon_swarm_2d_schedules_have_no_ambiguities() {
    let mut app = App::new();
    install_systems(&mut app).unwrap();
    for stage in [Update, FixedUpdate] {
        let report = app.inspect_schedule(stage).unwrap();
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
}
