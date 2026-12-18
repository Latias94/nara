//! Tideport — The Last Train, a 12-minute typhoon evacuation vertical slice.

mod hud;
mod save_state;
mod scene_visuals;
mod sim_lod;
mod simulation;
#[cfg(test)]
mod tests;
mod world;

#[cfg(not(target_arch = "wasm32"))]
mod runner;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;

use std::error::Error;
#[cfg(not(target_arch = "wasm32"))]
use std::{env, path::PathBuf};

use nara::prelude::*;

use crate::{hud::TideportHud, sim_lod::ResidentEntities, simulation::TideportSimulation};

pub type DemoResult<T = ()> = Result<T, Box<dyn Error>>;

#[cfg(not(target_arch = "wasm32"))]
const HELP: &str = "Tideport — The Last Train\n\nUsage:\n  tideport\n  tideport --verify [--out DIR]\n  tideport --bench [--frames N] [--resolution WxH]\n\nControls:\n  Space toggle drawbridge, 1-4 camera presets, +/- time scale, F5/F9 save/load\n  V render quality, H HUD, WASD overview orbit";

#[cfg(not(target_arch = "wasm32"))]
enum CliMode {
    Interactive,
    Verify { output_dir: Option<PathBuf> },
    Bench { extent: Extent2d, frames: u32 },
}

pub fn install_app(app: &mut App, target: RenderTarget, with_hud: bool) -> DemoResult {
    app.insert_resource(TideportSimulation::default())?
        .insert_resource(RenderQualityTier::High)?
        .insert_resource(ResidentEntities::default())?
        .insert_resource(TideportHud::default())?;
    let handles = world::spawn_world(app.world_mut()?, target)?;
    scene_visuals::spawn(app.world_mut()?, &handles)?;
    sim_lod::spawn_initial_live_residents(app.world_mut()?)?;
    simulation::install(app)?;
    if with_hud {
        hud::install(app, target)?;
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> DemoResult {
    let Some(mode) = parse_cli()? else {
        return Ok(());
    };
    match mode {
        CliMode::Verify { output_dir } => runner::run_verify(output_dir.as_deref()),
        CliMode::Bench { extent, frames } => runner::run_bench(extent, u64::from(frames)),
        CliMode::Interactive => {
            let mut app = App::new();
            app.add_plugins(
                DefaultPlugins::new("Tideport | The Last Train")
                    .with_window_size(1600, 900)
                    .without_gamepad(),
            )?;
            install_app(&mut app, RenderTarget::PrimaryWindow, true)?;
            save_state::install_file_store(&mut app)?;
            app.run()?;
            Ok(())
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn parse_cli() -> DemoResult<Option<CliMode>> {
    let mut arguments = env::args_os().skip(1);
    let mut verify = false;
    let mut bench = false;
    let mut output_dir = None;
    let mut frames = None;
    let mut extent = None;
    while let Some(argument) = arguments.next() {
        let flag = argument
            .into_string()
            .map_err(|_| "arguments must be valid UTF-8")?;
        match flag.as_str() {
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(None);
            }
            "--verify" => verify = true,
            "--bench" => bench = true,
            "--out" | "--output-dir" => {
                output_dir = Some(PathBuf::from(
                    arguments.next().ok_or("--out requires a directory")?,
                ));
            }
            "--frames" => {
                frames = Some(
                    arguments
                        .next()
                        .ok_or("--frames requires a positive integer")?
                        .into_string()
                        .map_err(|_| "--frames requires a positive integer")?
                        .parse::<u32>()
                        .map_err(|_| "--frames requires a positive integer")?,
                );
            }
            "--resolution" => {
                let value = arguments
                    .next()
                    .ok_or("--resolution requires WIDTHxHEIGHT")?
                    .into_string()
                    .map_err(|_| "--resolution requires WIDTHxHEIGHT")?;
                let (width, height) = value
                    .split_once(['x', 'X'])
                    .ok_or("--resolution requires WIDTHxHEIGHT")?;
                extent = Some(
                    Extent2d::new(
                        width.parse().map_err(|_| "invalid resolution width")?,
                        height.parse().map_err(|_| "invalid resolution height")?,
                    )
                    .ok_or("resolution dimensions must be positive")?,
                );
            }
            _ => return Err(format!("unknown argument {flag:?}").into()),
        }
    }
    if verify && bench {
        return Err("--verify and --bench are mutually exclusive".into());
    }
    if output_dir.is_some() && !verify {
        return Err("--out requires --verify".into());
    }
    if (frames.is_some() || extent.is_some()) && !bench {
        return Err("--frames and --resolution require --bench".into());
    }
    if verify {
        return Ok(Some(CliMode::Verify { output_dir }));
    }
    if bench {
        let frames = frames.unwrap_or(120);
        if frames == 0 {
            return Err("--frames requires a positive integer".into());
        }
        return Ok(Some(CliMode::Bench {
            extent: extent.unwrap_or(Extent2d {
                width: 1920,
                height: 1080,
            }),
            frames,
        }));
    }
    Ok(Some(CliMode::Interactive))
}

#[cfg(target_arch = "wasm32")]
fn main() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new("Tideport | The Last Train"))?;
    install_app(&mut app, RenderTarget::PrimaryWindow, true)?;
    app.run()?;
    Ok(())
}
