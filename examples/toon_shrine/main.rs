//! Production Toon / Anime Cel-Shading showcase ("Sky Shrine") built on Nara's L4 Custom
//! Multi-Pass `RenderViewPass` + L2 Shared Depth/Normal Ink Crease & Comic Halftone Post-Process.
//!
//! Run interactively:
//!   cargo run --release --example toon_shrine --features "desktop-winit,render-3d,presentation-ui,gpu-timestamps,debug-hud"
//!   cargo run --release --example toon_shrine --features "desktop-winit,render-3d,presentation-ui,gpu-timestamps,debug-hud" -- --preset sunset --style halftone
//!
//! Run headless verification (captures noon, sunset, and halftone screenshots + asserts 0 steady allocations):
//!   cargo run --release --example toon_shrine --features "desktop-winit,render-3d,presentation-ui,gpu-timestamps,debug-hud" -- --verify --out-dir <dir>
//!
//! Run 1080p per-pass GPU benchmark:
//!   cargo run --release --example toon_shrine --features "desktop-winit,render-3d,presentation-ui,gpu-timestamps,debug-hud" -- --bench --frames 120 --resolution 1920x1080

mod pipeline;
mod runner;
mod scene;

use std::{env, error::Error, path::PathBuf};

use nara::{
    prelude::*,
    render_core::{Extent2d, RenderTarget},
    ui::UiDebugHudPlugin,
};

use crate::{
    pipeline::{TimeOfDay, ToonStyle},
    scene::setup_shrine,
};

enum Mode {
    Interactive,
    Verify { out_dir: Option<PathBuf> },
    Bench { extent: Extent2d, frames: u64 },
}

struct Cli {
    mode: Mode,
    style: ToonStyle,
    time_of_day: TimeOfDay,
}

fn parse_extent(spec: &str) -> Result<Extent2d, Box<dyn Error>> {
    let (w, h) = spec
        .split_once('x')
        .ok_or("resolution must be formatted as WIDTHxHEIGHT, e.g. 1920x1080")?;
    let width: u32 = w.parse()?;
    let height: u32 = h.parse()?;
    Extent2d::new(width, height).ok_or_else(|| "resolution dimensions must be non-zero".into())
}

fn parse_cli() -> Result<Cli, Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let mut verify = false;
    let mut bench = false;
    let mut out_dir = None;
    let mut frames = 120u64;
    let mut extent = Extent2d::new(1920, 1080).expect("valid 1080p extent");
    let mut style = ToonStyle::AnimeCel;
    let mut time_of_day = TimeOfDay::Noon;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--verify" => verify = true,
            "--bench" => bench = true,
            "--out-dir" => {
                let value = args.next().ok_or("--out-dir requires a directory path")?;
                out_dir = Some(PathBuf::from(value));
            }
            "--frames" => {
                let value = args.next().ok_or("--frames requires a positive integer")?;
                frames = value.parse()?;
            }
            "--resolution" => {
                let value = args.next().ok_or("--resolution requires WIDTHxHEIGHT")?;
                extent = parse_extent(&value)?;
            }
            "--style" => {
                let value = args.next().ok_or("--style requires cel|halftone|soft")?;
                style = match value.as_str() {
                    "cel" => ToonStyle::AnimeCel,
                    "halftone" => ToonStyle::ComicHalftone,
                    "soft" => ToonStyle::SoftGhibli,
                    other => {
                        return Err(format!(
                            "unknown --style `{other}` (expected cel|halftone|soft)"
                        )
                        .into());
                    }
                };
            }
            "--preset" => {
                let value = args.next().ok_or("--preset requires noon|sunset|night")?;
                time_of_day = match value.as_str() {
                    "noon" => TimeOfDay::Noon,
                    "sunset" => TimeOfDay::Sunset,
                    "night" => TimeOfDay::Night,
                    other => {
                        return Err(format!(
                            "unknown --preset `{other}` (expected noon|sunset|night)"
                        )
                        .into());
                    }
                };
            }
            "--help" | "-h" => {
                println!(
                    "toon_shrine [--preset noon|sunset|night] [--style cel|halftone|soft] [--verify [--out-dir DIR]] [--bench [--frames N] [--resolution WxH]]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }

    let mode = if verify {
        Mode::Verify { out_dir }
    } else if bench {
        Mode::Bench { extent, frames }
    } else {
        Mode::Interactive
    };
    Ok(Cli {
        mode,
        style,
        time_of_day,
    })
}

fn main() -> Result<(), Box<dyn Error>> {
    let cli = parse_cli()?;
    match cli.mode {
        Mode::Verify { out_dir } => runner::run_verify(out_dir),
        Mode::Bench { extent, frames } => {
            runner::run_bench(extent, frames, cli.style, cli.time_of_day)
        }
        Mode::Interactive => {
            let mut app = App::new();
            app.add_plugins(
                DefaultPlugins::new("Nara Sky Shrine | Production Toon / Cel-Shading Pipeline")
                    .with_window_size(1440, 810)
                    .without_gamepad(),
            )?;
            app.add_plugin(UiDebugHudPlugin)?;
            setup_shrine(
                &mut app,
                RenderTarget::PrimaryWindow,
                cli.style,
                cli.time_of_day,
                true,
            )?;
            app.run()?;
            Ok(())
        }
    }
}
