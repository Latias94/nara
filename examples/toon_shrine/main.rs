//! Production Toon / Anime Cel-Shading showcase ("Sky Shrine") built on Nara's L4 Custom
//! Multi-Pass `RenderViewPass` + L2 Shared Depth/Normal Ink Crease & Comic Halftone Post-Process.
//!
//! Run `cargo run --locked --example toon_shrine --features dev-3d -- --help`
//! for the interactive, offscreen verification, and GPU benchmark options.

mod pipeline;
#[cfg(not(target_arch = "wasm32"))]
mod runner;
mod scene;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_cli.rs"]
mod showcase_cli;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;

use std::error::Error;

use nara::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use showcase_cli::{Mode, Options};

use crate::{
    pipeline::{TimeOfDay, ToonStyle},
    scene::setup_shrine,
};

#[cfg(not(target_arch = "wasm32"))]
const HELP: &str = "Sky Shrine

Usage:
  toon_shrine [--preset noon|sunset|night] [--style cel|halftone|soft]
  toon_shrine --verify [--output-dir DIR]
  toon_shrine --bench [--frames N] [--resolution WxH] [--preset PRESET] [--style STYLE]
  toon_shrine --help";

#[cfg(not(target_arch = "wasm32"))]
fn main() -> Result<(), Box<dyn Error>> {
    let mut style = ToonStyle::AnimeCel;
    let mut time_of_day = TimeOfDay::Noon;
    let options = Options {
        benchmark_warmup: Some(runner::WARMUP_FRAMES),
        scene_flags: &["--style", "--preset"],
        ..Options::default()
    };
    let Some(mode) = showcase_cli::parse(HELP, options, |flag, args| {
        match flag {
            "--style" => {
                style = match args.text(flag)?.as_str() {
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
                time_of_day = match args.text(flag)?.as_str() {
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
            _ => unreachable!("undeclared showcase option {flag}"),
        }
        Ok(())
    }) else {
        return Ok(());
    };
    match mode {
        Mode::Verify { output_dir } => runner::run_verify(output_dir),
        Mode::Bench { extent, frames } => runner::run_bench(extent, frames, style, time_of_day),
        Mode::Interactive => interactive(style, time_of_day),
    }
}

fn interactive(style: ToonStyle, time_of_day: TimeOfDay) -> Result<(), Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Nara Sky Shrine | Production Toon / Cel-Shading Pipeline")
            .with_window_size(1440, 810)
            .without_gamepad(),
    )?;
    setup_shrine(
        &mut app,
        RenderTarget::PrimaryWindow,
        style,
        time_of_day,
        true,
    )?;
    app.run()?;
    Ok(())
}

#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive(ToonStyle::AnimeCel, TimeOfDay::Noon));
