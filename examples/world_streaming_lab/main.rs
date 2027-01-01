//! Frontier Grid · World Partition & NSAV v1
#![forbid(unsafe_code)]
mod sectors;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_capture.rs"]
mod showcase_capture;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_cli.rs"]
pub mod showcase_cli;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;
mod simulation;
mod terrain;
#[cfg(not(target_arch = "wasm32"))]
mod verify;
#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive());

use nara::prelude::*;
use sectors::*;
use simulation::{Lab, Session};
type DemoResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const EXTENT: Extent2d = Extent2d {
    width: 1280,
    height: 720,
};
#[cfg(not(target_arch = "wasm32"))]
fn main() -> DemoResult {
    use showcase_cli::Mode;
    const HELP: &str = "Frontier Grid · World Partition & NSAV v1
world_streaming_lab [--verify [--output-dir DIR]]
WASD / arrows  Move survey rover    E  Collect cache and activate sector beacon
M  Escort east to Region(1,0)    C  Cycle cameras    F3  Debug HUD
F5  Quick save to memory    F9  Restore in a fresh session";
    match showcase_cli::parse(HELP, Default::default(), |_, _| Ok(())) {
        Some(Mode::Interactive) => interactive(),
        Some(Mode::Verify { output_dir }) => verify::run(output_dir.as_deref()),
        None => Ok(()),
        Some(Mode::Bench { .. }) => unreachable!(),
    }
}
fn interactive() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Nara | Frontier Grid").with_window_size(EXTENT.width, EXTENT.height),
    )?;
    configure(&mut app, RenderTarget::PrimaryWindow, false)?;
    app.run()?;
    Ok(())
}
fn configure(app: &mut App, target: RenderTarget, script: bool) -> DemoResult {
    let w = app.world_mut()?;
    // The standard metrics overlay and the partition inspector both occupy the top left.
    w.insert_resource(DebugHudConfig {
        metrics: None,
        ..Default::default()
    });
    w.insert_non_send(Lab::new()?);
    w.insert_resource(View {
        script,
        camera: 0,
        debug: false,
    });
    terrain::build(w, target)?;
    let doc = UiDocument::from_fretb_with_bindings(
        include_bytes!("hud.fretb"),
        "Frontier",
        FretHostBindings {
            externs: Hud::FIELDS.iter().map(|f| format!("hud.{f}")).collect(),
            ..Default::default()
        },
    )?;
    let overlay = UiOverlay::new(doc).with_target(target);
    let id = overlay.id();
    w.spawn(overlay);
    app.init_resource::<Hud>()?
        .bind_ui_resource::<Hud>(id, "hud")?
        .add_systems(Update, (control, telemetry, terrain::draw).chain())?;
    Ok(())
}
#[derive(Resource)]
struct View {
    script: bool,
    camera: usize,
    debug: bool,
}
fn control(
    keys: Res<ButtonInput<KeyCode>>,
    time: Res<RealTime>,
    mut view: ResMut<View>,
    mut lab: NonSendMut<Lab>,
) -> SystemResult {
    use KeyCode::*;
    if view.script {
        return Ok(());
    }
    if keys.just_pressed(F3) {
        view.debug = !view.debug;
    }
    if keys.just_pressed(KeyC) {
        view.camera = (view.camera + 1) % 3;
    }
    if keys.just_pressed(F9) {
        lab.restore().map_err(|e| e.to_string())?;
    }
    if keys.just_pressed(KeyM) {
        lab.tour = true;
        view.camera = 1;
    }
    let down = |k, a| f32::from(keys.pressed(k) || keys.pressed(a));
    let drive = Vec3::new(
        down(KeyD, ArrowRight) - down(KeyA, ArrowLeft),
        0.,
        down(KeyS, ArrowDown) - down(KeyW, ArrowUp),
    );
    let step = 10. * time.delta_seconds().min(0.1);
    if drive != Vec3::ZERO {
        lab.tour = false;
    }
    let delta = if lab.tour {
        let remaining = center(EAST) + Vec3::X * 2. - lab.sim.anchor();
        lab.tour = remaining.length_squared() > 0.0001;
        remaining.clamp_length_max(step)
    } else {
        drive.normalize_or_zero() * step
    };
    lab.sim.advance(delta).map_err(|e| e.to_string())?;
    if keys.just_pressed(KeyE) {
        lab.sim.collect().map_err(|e| e.to_string())?;
    }
    if keys.just_pressed(F5) {
        lab.save().map_err(|e| e.to_string())?;
    }
    Ok(())
}
#[derive(Resource, Default, UiBindable, PartialEq)]
struct Hud {
    anchor: String,
    counts: String,
    budget: String,
    owner: String,
    ledger: String,
    save: String,
    detail: String,
    camera: String,
    debug: bool,
    s0: f32,
    s1: f32,
    s2: f32,
    s3: f32,
    s4: f32,
    s5: f32,
    s6: f32,
    s7: f32,
    s8: f32,
}
fn telemetry(lab: NonSend<Lab>, view: Res<View>, mut hud: ResMut<Hud>) {
    let sim = &lab.sim;
    let i = sector(sim.anchor());
    let r = region(i);
    let (ready, loading, done, total) = sim.progress();
    let limit = sim
        .world()
        .resource::<SceneWorkBudget>()
        .max_decode_rows_per_step;
    let budget = if total > 0 {
        format!("{done}/{total} rows")
    } else {
        format!("{limit} rows/tick")
    };
    let (c, b) = sim.mutations();
    #[cfg(feature = "world-3d")]
    let d = sim.world().resource::<WorldStreamingDiagnostics>();
    #[cfg(not(feature = "world-3d"))]
    let l = sim.ledger();
    let cell = |j| {
        if i == j {
            2.
        } else {
            f32::from(sim.instance(j).is_some())
        }
    };
    *hud = Hud {
        anchor: format!("Survey Rover   ({}, {})", r.x, r.z),
        #[cfg(feature = "world-3d")]
        counts: format!(
            "{ready} detail   {} HLOD   {loading} pending",
            d.hlod_active_chunks
        ),
        #[cfg(not(feature = "world-3d"))]
        counts: format!(
            "{ready} loaded   {loading} loading   {} unloaded",
            9usize.saturating_sub(ready + loading)
        ),
        budget: format!("SceneWorkBudget   {budget}"),
        owner: format!("Escort Drone    {}", sim.owner()),
        ledger: format!("PartitionChunkLedger  {c} collected / {b} activated"),
        save: format!("NSAV v1   {}", lab.status),
        #[cfg(feature = "world-3d")]
        detail: format!(
            "{} mounted  {} retired  {} tiles  {} edges  {} cuts",
            d.mounted_chunks,
            d.retired_chunks,
            d.active_terrain_tiles,
            d.stitched_apron_edges,
            d.active_vista_cutouts
        ),
        #[cfg(not(feature = "world-3d"))]
        detail: format!(
            "Visits {}    Restored {}    Suppressed {}",
            l.chunk_visit_count(r),
            l.mutated_entities_restored(),
            l.despawned_entities_suppressed()
        ),
        camera: ["01   /   SECTOR MAP", "02   /   ESCORT", "03   /   UPLINK"][view.camera].into(),
        debug: view.debug,
        s0: cell(0),
        s1: cell(1),
        s2: cell(2),
        s3: cell(3),
        s4: cell(4),
        s5: cell(5),
        s6: cell(6),
        s7: cell(7),
        s8: cell(8),
    };
}
