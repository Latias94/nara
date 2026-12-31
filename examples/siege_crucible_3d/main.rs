//! Iron Bastion — two independent fixed worlds and a presentation-only host.
#![forbid(unsafe_code)]
mod combat;
mod link;
mod scene;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_capture.rs"]
mod showcase_capture;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_cli.rs"]
pub mod showcase_cli;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;
mod sim;
mod sound;
mod tactics;
#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive());
use link::Match;
use nara::prelude::*;
use sim::State;
type DemoResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const EXTENT: Extent2d = Extent2d {
    width: 1280,
    height: 720,
};
const ATTACKERS: usize = 24;
const UNITS: usize = ATTACKERS + 12;
const HERO: usize = UNITS;
const ROCK: usize = HERO + 1;
const SLAB: usize = ROCK + 1;
const BODIES: usize = SLAB + 6;
fn start(i: usize) -> Vec3 {
    let lane = (i % 6) as f32 - 2.5;
    match i {
        HERO => Vec3::new(0., 0.4, -1.5),
        ROCK => Vec3::new(-2., 2.51, -11.),
        _ if i >= SLAB => Vec3::new((i - SLAB) as f32 - 2.5, 2.002, 0.),
        _ if i < ATTACKERS => Vec3::new(lane * 1.18, 0.32, -4. - (i / 6) as f32 * 1.5),
        _ => Vec3::new(lane * 1.7, 0.32, 7. + ((i - ATTACKERS) / 6) as f32 * 1.5),
    }
}
#[derive(Resource, Default, Clone, Copy)]
struct Orders {
    drive: Vec2,
    fire: bool,
    strike: bool,
}
#[derive(Resource, Default)]
struct View {
    map: bool,
    debug: bool,
    script: bool,
}
#[derive(Resource, Default, UiBindable, PartialEq)]
struct Hud {
    split: bool,
    sync_text: String,
    sync_ok: bool,
    sync_err: bool,
    gate: String,
    units: String,
    left: String,
    right: String,
    net: String,
    stats: String,
    audio: String,
    mode: String,
    debug: bool,
    ticks: String,
}
#[cfg(not(target_arch = "wasm32"))]
fn main() -> DemoResult {
    use showcase_cli::Mode;
    const HELP: &str = "Iron Bastion | siege_crucible_3d [--verify [--output-dir DIR]]
1 lockstep | 2 SimNet 140ms + jitter | 3 catapult | 4 tactical overview
WASD move | Space siege strike | R reset | F3 debug HUD";
    match showcase_cli::parse(HELP, Default::default(), |_, _| Ok(())) {
        Some(Mode::Interactive) => interactive(),
        Some(Mode::Verify { output_dir }) => verify(output_dir.as_deref()),
        None => Ok(()),
        Some(Mode::Bench { .. }) => unreachable!(),
    }
}
fn interactive() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Nara | Iron Bastion").with_window_size(EXTENT.width, EXTENT.height),
    )?;
    configure(&mut app, RenderTarget::PrimaryWindow)?;
    app.run()?;
    Ok(())
}
fn configure(app: &mut App, target: RenderTarget) -> DemoResult {
    let world = app.world_mut()?;
    world.insert_non_send(Match::new()?);
    sound::install(world)?;
    scene::build(world, target)?;
    let doc = UiDocument::from_fretb_with_bindings(
        include_bytes!("hud.fretb"),
        "SiegeHud",
        FretHostBindings {
            externs: Hud::FIELDS.iter().map(|f| format!("hud.{f}")).collect(),
            ..Default::default()
        },
    )?;
    let overlay = UiOverlay::new(doc).with_target(target);
    let id = overlay.id();
    world.spawn(overlay);
    app.init_resource::<Hud>()?
        .init_resource::<View>()?
        .init_resource::<Orders>()?
        .bind_ui_resource::<Hud>(id, "hud")?
        .add_systems(FixedUpdate, tick.in_set(FixedUpdateSet::Simulate))?
        .add_systems(Update, (controls, telemetry, scene::draw).chain())?;
    Ok(())
}
fn controls(
    keys: Res<ButtonInput<KeyCode>>,
    mut mixer: ResMut<AudioMixer>,
    mut view: ResMut<View>,
    mut duel: NonSendMut<Match>,
    mut orders: ResMut<Orders>,
) -> SystemResult {
    use KeyCode::*;
    if view.script {
        return Ok(());
    }
    if keys.just_pressed(KeyR) {
        let next = Match::new().map_err(|e| e.to_string())?;
        duel.sound.ledger.reset(&mut mixer);
        *duel = next;
        *view = View::default();
        *orders = Orders::default();
    }
    if keys.just_pressed(Digit1) {
        duel.lag_ms = 0;
    }
    if keys.just_pressed(Digit2) {
        duel.lag_ms = 140;
    }
    if keys.just_pressed(Digit4) {
        view.map = !view.map;
    }
    let axis = |a, b| f32::from(keys.pressed(a)) - f32::from(keys.pressed(b));
    let drive = Vec2::new(axis(KeyD, KeyA), axis(KeyW, KeyS)).normalize_or_zero();
    // Keep movement screen-relative when the breach camera faces the bridge.
    orders.drive = if view.map {
        Vec2::new(-8. * drive.x + 11. * drive.y, -11. * drive.x - 8. * drive.y) / 185_f32.sqrt()
    } else if duel.reference().breach > 0 {
        -drive
    } else {
        drive
    };
    orders.fire |= keys.just_pressed(Digit3);
    orders.strike |= keys.just_pressed(Space);
    Ok(())
}
fn tick(
    mut duel: NonSendMut<Match>,
    mut orders: ResMut<Orders>,
    mut mixer: ResMut<AudioMixer>,
    assets: Res<Assets<AudioClip>>,
    clips: Res<sound::Clips>,
) -> SystemResult {
    duel.advance(
        *orders,
        sound::Output {
            mixer: &mut mixer,
            assets: &assets,
            clips: &clips,
        },
    )?;
    orders.fire = false;
    orders.strike = false;
    Ok(())
}
fn digest(bytes: [u8; 32]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().unwrap())
}
fn telemetry(
    mut duel: NonSendMut<Match>,
    view: Res<View>,
    diagnostics: Option<Res<nara::render_wgpu::RenderDiagnostics>>,
    mut hud: ResMut<Hud>,
) {
    duel.present();
    let s = duel.reference();
    let [hp, stamina, rally] = s.stats();
    let [a, b] = duel.digests.map(digest);
    let sync_ok = duel.confirmed > 0 && duel.digests[0] == duel.digests[1];
    let sync_err = duel.confirmed > 0 && duel.digests[0] != duel.digests[1];
    let sync_text = if sync_ok {
        "MATCH"
    } else if sync_err {
        "DESYNC"
    } else {
        "SYNCING"
    }
    .into();
    let debug = view.debug || diagnostics.as_deref().is_some_and(|d| d.is_enabled());
    *hud = Hud {
        split: !view.map,
        sync_text,
        sync_ok,
        sync_err,
        gate: format!(
            "GATE  {}  /  {hp}.0   Q16.16",
            if s.breach > 0 { "BREACHED" } else { "INTACT" }
        ),
        units: format!("KRISIX   {} active    /    {} inside", s.active, s.crossed),
        left: format!("{a:016X}    /    T{}", duel.confirmed),
        right: format!("PEER B  /  SIMNET  {}ms       {b:016X}", duel.lag_ms),
        stats: format!("Stamina  {stamina}     Rally  {rally}"),
        net: format!(
            "Rollback  {}      In-flight  {}      VisualSmoothing  {:.3} m",
            duel.rewinds,
            duel.in_flight(),
            duel.offset
        ),
        audio: format!(
            "Duplicate Audio = {}",
            duel.sound.ledger.snapshot().duplicate_starts
        ),
        mode: if view.map {
            "TACTICAL   /   NAV + FLOW + UNITS"
        } else if duel.lag_ms > 0 {
            "SIMNET   /   JITTER"
        } else {
            "LOCKSTEP"
        }
        .into(),
        debug,
        ticks: format!(
            "Tick {}    Confirmed {}    Hodox route {}    Audio admissions {}",
            s.tick,
            duel.confirmed,
            s.route,
            duel.sound.ledger.snapshot().admissions
        ),
    };
}
#[cfg(not(target_arch = "wasm32"))]
mod verify;
#[cfg(not(target_arch = "wasm32"))]
use verify::verify;
