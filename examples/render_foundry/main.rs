//! Neon Foundry exhibits native Tier-2 PBR, volumetric lighting, and instanced architecture
//! alongside the WESL material tiers, live RTT feed, and `--custom-pipeline` Toon renderer.

mod custom_pipeline;
mod exhibits;
mod extensions;
mod gallery;
mod materials;
mod prewarm;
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

#[cfg(not(target_arch = "wasm32"))]
const HELP: &str = "Neon Foundry

Usage:
  render_foundry [--custom-pipeline]
  render_foundry --verify [--output-dir DIR]
  render_foundry --bench [--frames N] [--resolution WxH] [--custom-pipeline]
  render_foundry --help";

#[cfg(not(target_arch = "wasm32"))]
fn main() -> Result<(), Box<dyn Error>> {
    let mut custom_pipeline = false;
    let options = Options {
        benchmark_warmup: Some(runner::WARMUP_FRAMES),
        scene_flags: &["--custom-pipeline"],
        ..Options::default()
    };
    let Some(mode) = showcase_cli::parse(HELP, options, |_, _| {
        custom_pipeline = true;
        Ok(())
    }) else {
        return Ok(());
    };
    match mode {
        Mode::Verify { output_dir } => runner::run_verify(output_dir.as_deref()),
        Mode::Bench { extent, frames } => {
            runner::run_bench(extent, u64::from(frames), custom_pipeline)
        }
        Mode::Interactive => interactive(custom_pipeline),
    }
}

fn interactive(custom_pipeline: bool) -> Result<(), Box<dyn Error>> {
    let title = if custom_pipeline {
        "Neon Foundry | L4 Custom Toon"
    } else {
        "Neon Foundry | Production PBR"
    };
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new(title)
            .with_window_size(1280, 720)
            .without_gamepad(),
    )?;
    scene::setup_foundry(&mut app, RenderTarget::PrimaryWindow, custom_pipeline, true)?;
    app.run()?;
    Ok(())
}

#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive(false));
