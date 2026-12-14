//! *The Mill of Four Winds* (`《纸灯溪》`) — Nara flagship Stylized PBR × Ghibli 4-season showcase.
//!
//! Built exclusively on Nara's first-class Wave 21 engine APIs: continuous `EnvironmentFrame3d`,
//! per-light `Material3d` hooks (`direct_light_custom` / `indirect_light_custom` / `surface_override`
//! / `vertex_displace`), `DynamicMaterialParameters3d`, `FullPbr` custom transmission, 8-layer
//! height-blended `TerrainMaterialSet3d`, `SurfaceAccumulation3d`, `River3d` + `HydrologyField3d`,
//! automatic single-submission HDR `WaterPlanarReflectionRig3d`, GPU-driven indirect LOD
//! `MultiMesh3d` trees with phenology, `FoliageField3d`, `GpuParticleEmitter3d` 3D mesh particles,
//! `CloudWeatherMap3d` + `HeroCloudVolume3d` + live Cloud IBL, responsive `DdgiVolume3d` +
//! `GiDirtyRegion3d` + `GiEmissiveProxy3d`, `PainterlySettings3d`, `InkCreaseSettings3d`,
//! pre-resident 4-season dual-LUT `ColorGradingSettings`, `LensTrack3d`, and transactional
//! `UiLivePreviewMode::LivePreview` Fret HUD.
//!
//! Run `cargo run --locked --example ghibli_seasons --no-default-features --features dev-3d -- --help`
//! for controls, verification, full visual matrix capture, and benchmarking.

mod architecture;
mod atmosphere;
mod cameras;
mod ecosystem;
mod hud;
mod materials;
mod runner;
mod seasons;
#[path = "../common/showcase_cli.rs"]
mod showcase_cli;
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;
mod terrain_river;
mod world_layout;

use std::error::Error;

use nara::{prelude::*, render_core::RenderTarget};
use showcase_cli::{Mode, Options};

use crate::{
    seasons::{SeasonController, SeasonId, TimeOfDay},
    world_layout::{BASIN_WATER_Y, CameraShotKind},
};

pub type DemoResult<T> = Result<T, Box<dyn Error>>;

const HELP: &str = "The Mill of Four Winds (纸灯溪) | Stylized PBR x Ghibli 4-Season Showcase

Usage:
  ghibli_seasons [--season spring|summer|autumn|winter]
                 [--time noon|golden|blue_hour|moonlight]
                 [--shot panorama|creek_walk|closeup|witness|orbit]
                 [--raw-pbr]
  ghibli_seasons --verify [--output-dir DIR]
  ghibli_seasons --full-matrix [--output-dir DIR]
  ghibli_seasons --bench [--frames N] [--resolution WxH]
                 [--season SEASON] [--time TIME] [--shot SHOT] [--raw-pbr]
  ghibli_seasons --help";

pub fn setup_world(
    app: &mut App,
    target: RenderTarget,
    reflection_extent: Extent2d,
    initial_ctrl: SeasonController,
    install_interactive_hud: bool,
) -> DemoResult<Entity> {
    let climate = initial_ctrl.climate();
    let env_history = EnvironmentHistory3d::new(climate.to_environment_frame());

    app.insert_resource(initial_ctrl.clone())?
        .insert_resource(env_history)?;

    let camera_entity = {
        let world = app.world_mut()?;
        materials::build_material_palette(world, &climate)?;
        let mut reflection_rig = WaterPlanarReflectionRig3d::create(
            world,
            Vec3::new(0.0, BASIN_WATER_Y, 0.0),
            Vec3::Y,
            reflection_extent,
        )?;
        terrain_river::spawn_terrain_and_river(world, &mut reflection_rig, &climate)?;
        world.spawn(reflection_rig);
        architecture::spawn_architecture(world, &climate)?;
        ecosystem::spawn_ecosystem(world, &climate)?;
        atmosphere::spawn_atmosphere_and_gi(world, &climate)?;
        let cam = cameras::spawn_cameras(world, target, &initial_ctrl, &climate)?;
        sync_world_now(world);
        cam
    };

    app.add_systems(Update, tick_showcase_world)?;
    if install_interactive_hud {
        hud::install_hud(app)?;
    }
    Ok(camera_entity)
}

/// Immediately pushes the current [`SeasonController`] state into `EnvironmentHistory3d` and every
/// showcase subsystem (used during initial setup and deterministic `--verify` / `--full-matrix`).
pub fn sync_world_now(world: &mut World) {
    sync_world_step(world, 0.0);
}

/// Advances [`EnvironmentHistory3d`] by `dt_seconds` (when `> 0`) and syncs all subsystems.
pub fn sync_world_step(world: &mut World, dt_seconds: f32) {
    let ctrl = world
        .get_resource::<SeasonController>()
        .cloned()
        .unwrap_or_default();
    let climate = ctrl.climate();
    let frame = climate.to_environment_frame();
    if let Some(mut history) = world.get_resource_mut::<EnvironmentHistory3d>() {
        if dt_seconds > 0.0 {
            history.advance_with(frame, f64::from(dt_seconds));
        } else {
            let phase = history.current().wind_phase;
            let mut snapped = frame;
            snapped.wind_phase = phase;
            *history = EnvironmentHistory3d::new(snapped);
        }
    }
    materials::sync_material_palette(world, &ctrl, &climate);
    terrain_river::sync_terrain_and_river(world, &ctrl, &climate);
    architecture::sync_architecture(world, &ctrl, &climate);
    ecosystem::sync_ecosystem(world, &ctrl, &climate);
    atmosphere::sync_atmosphere_and_gi(world, &ctrl, &climate);
    cameras::sync_cameras(world, &ctrl, &climate);
}

fn tick_showcase_world(world: &mut World) {
    let dt = world
        .get_resource::<VirtualTime>()
        .map_or(1.0 / 60.0, |time| time.delta_seconds().clamp(0.0, 0.1));
    if let Some(mut ctrl) = world.get_resource_mut::<SeasonController>() {
        ctrl.advance(dt);
    }
    sync_world_step(world, dt);
}

fn main() -> DemoResult<()> {
    let mut season = SeasonId::Spring;
    let mut time = TimeOfDay::Noon;
    let mut shot = CameraShotKind::HeroPanorama;
    let mut raw_pbr = false;
    let mut full_matrix = false;
    let options = Options {
        benchmark_warmup: Some(runner::WARMUP_FRAMES),
        scene_flags: &["--season", "--time", "--shot", "--raw-pbr"],
        standalone_flag: Some("--full-matrix"),
    };
    let Some(mode) = showcase_cli::parse(HELP, options, |flag, args| {
        match flag {
            "--season" => season = args.text(flag)?.parse()?,
            "--time" => time = args.text(flag)?.parse()?,
            "--shot" => {
                shot = match args.text(flag)?.trim().to_ascii_lowercase().as_str() {
                    "panorama" => CameraShotKind::HeroPanorama,
                    "creek_walk" | "creek" => CameraShotKind::CreekWalk,
                    "closeup" | "close" => CameraShotKind::IntimateCloseup,
                    "witness" => CameraShotKind::SeasonWitness,
                    "orbit" => CameraShotKind::FreeOrbit,
                    other => {
                        return Err(format!(
                            "unknown shot {other:?} (expected panorama|creek_walk|closeup|witness|orbit)"
                        )
                        .into());
                    }
                };
            }
            "--raw-pbr" => raw_pbr = true,
            "--full-matrix" => full_matrix = true,
            _ => unreachable!("undeclared showcase option {flag}"),
        }
        Ok(())
    }) else {
        return Ok(());
    };

    if full_matrix {
        let out_dir = match &mode {
            Mode::Verify { output_dir } => output_dir.as_deref(),
            _ => None,
        };
        return runner::run_full_matrix(out_dir);
    }

    match mode {
        Mode::Verify { output_dir } => runner::run_verify(output_dir.as_deref()),
        Mode::Bench { extent, frames } => {
            runner::run_bench(extent, u64::from(frames), season, time, shot, raw_pbr)
        }
        Mode::Interactive => {
            let mut app = App::new();
            app.add_plugins(
                DefaultPlugins::new("The Mill of Four Winds | 纸灯溪")
                    .with_window_size(1600, 900)
                    .without_gamepad(),
            )?;
            let mut ctrl = SeasonController::at(season.season_t(), time);
            ctrl.active_shot = shot;
            if raw_pbr {
                ctrl.painterly_enabled = false;
                ctrl.ink_enabled = false;
            }
            setup_world(
                &mut app,
                RenderTarget::PrimaryWindow,
                Extent2d::new(640, 360).expect("valid reflection extent"),
                ctrl,
                true,
            )?;
            app.run()?;
            Ok(())
        }
    }
}
