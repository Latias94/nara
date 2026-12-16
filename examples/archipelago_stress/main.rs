//! Tropical Archipelago, a procedural stress test of Nara's 3D world features.
//!
//! Clean-room attribution. The scene code, geometry, and assets were authored for Nara.
//! Conceptual references are Bonkahe/SunshineClouds2 (MIT), clayjohn/godot-volumetric-cloud-demo
//! (MIT), TokisanGames/Sky3D (MIT), 2Retr0/GodotGrass (MIT), dgreenheck/ez-tree (MIT),
//! 2Retr0/GodotOceanWaves (MIT), dgreenheck/tidewater (MIT), gdquest-demos/godot-shaders (MIT code),
//! and Ameobea/three-good-godrays (zlib-style notice). No reference code or art is included.

#[cfg(not(target_arch = "wasm32"))]
mod runner;
mod scene;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_cli.rs"]
mod showcase_cli;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;
#[cfg(not(target_arch = "wasm32"))]
mod trace;
#[cfg(not(target_arch = "wasm32"))]
mod verification;

use std::error::Error;
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;

use nara::prelude::*;

use scene::{Ocean, Preset};
#[cfg(not(target_arch = "wasm32"))]
use showcase_cli::{Mode, Options};

type DemoResult<T = ()> = Result<T, Box<dyn Error>>;

#[cfg(not(target_arch = "wasm32"))]
const HELP: &str = "\
archipelago_stress — Tropical Archipelago

Usage:
  archipelago_stress [--preset dawn|noon|sunset|night] [--ocean fft|gerstner]
  archipelago_stress --export-tree-glb PATH
  archipelago_stress --verify [--output-dir DIR]
  archipelago_stress --bench [--frames N] [--resolution WxH] [--preset PRESET] [--ocean MODEL]
  archipelago_stress --help

Default scene: noon, FFT ocean. Verification measures TAA shimmer, tests a live 50 km rebase,
and writes PNGs and a Perfetto trace with --output-dir. Otherwise the trace is checked in a
temporary directory and no captures are retained. Bench defaults to 120 frames at 1920x1080.
--export-tree-glb writes a Sakura GLB without a window and can be combined with either headless mode.

Controls:
  1–4     Cove, lagoon, lighthouse, and stargazing cameras
  T       Cycle dawn, noon, sunset, and night
  Space   Pause or resume the 24-hour cycle
  G       Switch between FFT and Gerstner water
  F3      Toggle the engine debug HUD

Clean-room attribution (conceptual references only):
  SunshineClouds2 (MIT), godot-volumetric-cloud-demo (MIT), Sky3D (MIT), GodotGrass (MIT),
  ez-tree (MIT), GodotOceanWaves (MIT), tidewater (MIT), godot-shaders (MIT code),
  three-good-godrays (zlib-style notice).
";

#[cfg(not(target_arch = "wasm32"))]
fn main() -> DemoResult {
    let mut preset = Preset::Noon;
    let mut ocean = Ocean::Fft;
    let mut export_path = None;
    let options = Options {
        benchmark_warmup: Some(runner::WARMUP_FRAMES),
        scene_flags: &["--preset", "--ocean"],
        standalone_flag: Some("--export-tree-glb"),
    };
    let Some(mode) = showcase_cli::parse(HELP, options, |flag, args| {
        match flag {
            "--export-tree-glb" => export_path = Some(PathBuf::from(args.value(flag)?)),
            "--preset" => {
                preset = match args.text(flag)?.as_str() {
                    "dawn" => Preset::Dawn,
                    "noon" => Preset::Noon,
                    "sunset" => Preset::Sunset,
                    "night" => Preset::Night,
                    _ => return Err("--preset requires dawn|noon|sunset|night".into()),
                };
            }
            "--ocean" => {
                ocean = match args.text(flag)?.as_str() {
                    "fft" => Ocean::Fft,
                    "gerstner" => Ocean::Gerstner,
                    _ => return Err("--ocean requires fft|gerstner".into()),
                };
            }
            _ => unreachable!("undeclared showcase option {flag}"),
        }
        Ok(())
    }) else {
        return Ok(());
    };
    if let Some(path) = export_path {
        let glb = scene::export_tree()?;
        nara::asset::model::write_glb_file(&path, &glb)?;
        println!(
            "Exported Sakura tree ({} bytes) to {}",
            glb.len(),
            path.display()
        );
        if matches!(mode, Mode::Interactive) {
            return Ok(());
        }
    }

    match mode {
        Mode::Verify { output_dir } => runner::run_verify(output_dir.as_deref()),
        Mode::Bench { extent, frames } => {
            runner::run_bench(extent, u64::from(frames), preset, ocean)
        }
        Mode::Interactive => interactive(preset, ocean),
    }
}

fn interactive(preset: Preset, ocean: Ocean) -> Result<(), Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Nara | Tropical Archipelago")
            .with_window_size(1440, 810)
            .without_gamepad(),
    )?;
    scene::setup(&mut app, RenderTarget::PrimaryWindow, preset, ocean, true)?;
    app.run()?;
    Ok(())
}

#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive(Preset::Noon, Ocean::Fft));
