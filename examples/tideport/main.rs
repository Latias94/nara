#![forbid(unsafe_code)]

//! Tideport — The Last Train, a 12-minute typhoon evacuation vertical slice.

mod ferry;
mod hud;
mod music;
#[cfg(any(test, not(target_arch = "wasm32")))]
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

use crate::{hud::TideportHud, sim_lod::ResidentEntities};

pub type DemoResult<T = ()> = Result<T, Box<dyn Error>>;

#[cfg(not(target_arch = "wasm32"))]
const HELP: &str = "Tideport — The Last Train\n\nUsage:\n  tideport\n  tideport --verify [--out DIR]\n  tideport --bench [--frames N] [--resolution WxH] [--dyn-res] [--target-fps N] (default 60, range 20-240)\n\nControls:\n  Space toggle drawbridge, 1-4 camera presets, 5 ferry camera, +/- time scale, F5/F9 save/load\n  V render quality, H HUD, WASD overview orbit";

#[cfg(not(target_arch = "wasm32"))]
enum CliMode {
    Interactive,
    Verify {
        output_dir: Option<PathBuf>,
    },
    Bench {
        extent: Extent2d,
        frames: u32,
        resolution: DynamicResolutionConfig,
    },
}

pub fn install_app(app: &mut App, target: RenderTarget, with_hud: bool) -> DemoResult {
    app.insert_resource(ResidentEntities::default())?
        .insert_resource(TideportHud::default())?;
    let handles = world::spawn_world(app.world_mut()?, target)?;
    scene_visuals::spawn(app.world_mut()?, &handles)?;
    sim_lod::spawn_initial_live_residents(app.world_mut()?)?;
    simulation::install(app)?;
    #[cfg(feature = "audio")]
    if target == RenderTarget::PrimaryWindow {
        music::install(app)?;
    }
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
        CliMode::Bench {
            extent,
            frames,
            resolution,
        } => runner::run_bench(extent, u64::from(frames), resolution),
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
    parse_args(env::args_os().skip(1))
}

#[cfg(not(target_arch = "wasm32"))]
fn parse_args(
    mut arguments: impl Iterator<Item = std::ffi::OsString>,
) -> DemoResult<Option<CliMode>> {
    let mut dyn_res = false;
    let mut target_fps = None;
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
                #[cfg(feature = "audio")]
                println!("  M toggle music (starts muted)");
                return Ok(None);
            }
            "--verify" => verify = true,
            "--bench" => bench = true,
            "--dyn-res" => dyn_res = true,
            "--target-fps" => {
                let value = arguments
                    .next()
                    .ok_or("--target-fps requires an unsigned integer")?;
                target_fps = Some(value.to_string_lossy().parse::<u32>()?.clamp(20, 240));
            }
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
    if (dyn_res || target_fps.is_some()) && !bench {
        return Err("--dyn-res and --target-fps require --bench".into());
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
            resolution: DynamicResolutionConfig {
                enabled: dyn_res,
                target_frame_time_ms: 1000.0 / target_fps.unwrap_or(60) as f32,
                ..RenderQualityTier::High.dynamic_resolution_defaults()
            },
        }));
    }
    Ok(Some(CliMode::Interactive))
}

#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive());

#[cfg(target_arch = "wasm32")]
fn interactive() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new("Tideport | The Last Train"))?;
    install_app(&mut app, RenderTarget::PrimaryWindow, true)?;
    app.run()?;
    Ok(())
}
