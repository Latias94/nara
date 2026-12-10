//! Tropical Archipelago, a procedural stress test of Nara's 3D world features.
//!
//! Clean-room attribution. The scene code, geometry, and assets were authored for Nara.
//! Conceptual references are Bonkahe/SunshineClouds2 (MIT), clayjohn/godot-volumetric-cloud-demo
//! (MIT), TokisanGames/Sky3D (MIT), 2Retr0/GodotGrass (MIT), dgreenheck/ez-tree (MIT),
//! 2Retr0/GodotOceanWaves (MIT), dgreenheck/tidewater (MIT), gdquest-demos/godot-shaders (MIT code),
//! and Ameobea/three-good-godrays (zlib-style notice). No reference code or art is included.

mod runner;
mod scene;
mod trace;
mod verification;

use std::{env, error::Error, ffi::OsString, path::PathBuf};

use nara::{prelude::*, ui::UiDebugHudPlugin};

use scene::{Ocean, Preset};

type DemoResult<T = ()> = Result<T, Box<dyn Error>>;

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

enum Mode {
    Interactive,
    Export,
    Verify(Option<PathBuf>),
    Bench { extent: Extent2d, frames: u64 },
    Help,
}

struct Cli {
    mode: Mode,
    preset: Preset,
    ocean: Ocean,
    export_path: Option<PathBuf>,
}

fn value(args: &mut impl Iterator<Item = OsString>, flag: &str) -> DemoResult<OsString> {
    args.next()
        .filter(|arg| !arg.to_string_lossy().starts_with("--"))
        .ok_or_else(|| format!("{flag} requires a value").into())
}

fn parse_cli() -> DemoResult<Cli> {
    let mut args = env::args_os().skip(1);
    let mut cli = Cli {
        mode: Mode::Interactive,
        preset: Preset::Noon,
        ocean: Ocean::Fft,
        export_path: None,
    };
    let (mut verify, mut bench) = (false, false);
    let (mut out_dir, mut frames, mut extent) = (None, None, None);

    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => {
                cli.mode = Mode::Help;
                return Ok(cli);
            }
            Some("--verify") => verify = true,
            Some("--bench") => bench = true,
            Some("--output-dir" | "--out-dir") => {
                out_dir = Some(value(&mut args, "--output-dir")?.into());
            }
            Some("--export-tree-glb") => {
                cli.export_path = Some(value(&mut args, "--export-tree-glb")?.into());
            }
            Some("--frames") => {
                let count: u64 = value(&mut args, "--frames")?.to_string_lossy().parse()?;
                if count == 0 {
                    return Err("--frames must be positive".into());
                }
                frames = Some(count);
            }
            Some("--resolution") => {
                let spec = value(&mut args, "--resolution")?;
                let spec = spec.to_string_lossy();
                let (width, height) = spec
                    .split_once(['x', 'X'])
                    .ok_or("--resolution requires WIDTHxHEIGHT")?;
                extent = Some(
                    Extent2d::new(width.parse()?, height.parse()?)
                        .ok_or("resolution dimensions must be positive")?,
                );
            }
            Some("--preset") => {
                cli.preset = match value(&mut args, "--preset")?.to_str() {
                    Some("dawn") => Preset::Dawn,
                    Some("noon") => Preset::Noon,
                    Some("sunset") => Preset::Sunset,
                    Some("night") => Preset::Night,
                    _ => return Err("--preset requires dawn|noon|sunset|night".into()),
                };
            }
            Some("--ocean") => {
                cli.ocean = match value(&mut args, "--ocean")?.to_str() {
                    Some("fft") => Ocean::Fft,
                    Some("gerstner") => Ocean::Gerstner,
                    _ => return Err("--ocean requires fft|gerstner".into()),
                };
            }
            _ => return Err(format!("unknown argument: {}", arg.to_string_lossy()).into()),
        }
    }

    if verify && bench {
        return Err("choose either --verify or --bench".into());
    }
    if out_dir.is_some() && !verify {
        return Err("--output-dir requires --verify".into());
    }
    if (frames.is_some() || extent.is_some()) && !bench {
        return Err("--frames and --resolution require --bench".into());
    }
    cli.mode = if verify {
        Mode::Verify(out_dir)
    } else if bench {
        Mode::Bench {
            extent: extent.unwrap_or_else(|| Extent2d::new(1920, 1080).expect("valid 1080p")),
            frames: frames.unwrap_or(120),
        }
    } else if cli.export_path.is_some() {
        Mode::Export
    } else {
        Mode::Interactive
    };
    Ok(cli)
}

fn main() -> DemoResult {
    let cli = parse_cli()?;
    if matches!(cli.mode, Mode::Help) {
        print!("{HELP}");
        return Ok(());
    }
    if let Some(path) = cli.export_path {
        let glb = scene::export_tree()?;
        nara::asset::model::write_glb_file(&path, &glb)?;
        println!(
            "Exported Sakura tree ({} bytes) to {}",
            glb.len(),
            path.display()
        );
    }

    match cli.mode {
        Mode::Help | Mode::Export => Ok(()),
        Mode::Verify(out_dir) => runner::run_verify(out_dir.as_deref()),
        Mode::Bench { extent, frames } => runner::run_bench(extent, frames, cli.preset, cli.ocean),
        Mode::Interactive => {
            let mut app = App::new();
            app.add_plugins(
                DefaultPlugins::new("Nara | Tropical Archipelago")
                    .with_window_size(1440, 810)
                    .without_gamepad(),
            )?;
            app.add_plugin(UiDebugHudPlugin)?;
            scene::setup(
                &mut app,
                RenderTarget::PrimaryWindow,
                cli.preset,
                cli.ocean,
                true,
            )?;
            app.run()?;
            Ok(())
        }
    }
}
