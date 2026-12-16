//! A procedural summer valley and a three-stage HDR painterly post-process.
//!
//! Clean-room attribution: original Rust, WGSL, geometry, and textures. Inspiration:
//! - `summer-cycle` (MIT), for the Japanese countryside cycling vignette.
//! - `threejs-stylized-paint-shader` (clean-room inspiration), for painterly modes.
//! - `godot-shaders` (MIT code/shaders, zero art used), for stylized foliage and water.
//! - `ez-tree` (MIT), for procedural trees.
//! - `GodotGrass` (MIT), for wind-driven grass.
//! - `SunshineClouds2` (MIT), for volumetric clouds.
//! - `Sky3D` (MIT), for the day/night sky.
//!
//! Run `cargo run --locked --example painterly_world --features dev-3d -- --help`
//! for controls, verification, and benchmarking.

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
    pipeline::PainterlySettings,
    scene::{SceneMotion, setup_world},
};

type DemoResult<T> = Result<T, Box<dyn Error>>;

#[cfg(not(target_arch = "wasm32"))]
const HELP: &str = "Painterly World | A summer valley in five rendering styles

Usage:
  painterly_world [--style pbr|ghibli|oil|watercolor|night_cafe] [--split]
                  [--preset afternoon|sunset|night]
  painterly_world --verify [--output-dir DIR]
  painterly_world --bench [--frames N] [--resolution WxH]
                  [--style STYLE] [--split] [--preset PRESET]
  painterly_world --help

Controls
  1–5  PBR, Ghibli Toon, Impasto Oil, Watercolor, Night Cafe
  S    Compare PBR (left) with the current style (right)
  T    Cycle afternoon, sunset, and night
  Space  Pause or resume animation
  F3   Toggle the Debug HUD

Clean-room attribution
  summer-cycle (MIT), threejs-stylized-paint-shader (clean-room inspiration),
  godot-shaders (MIT code/shaders, zero art used), ez-tree (MIT),
  GodotGrass (MIT), SunshineClouds2 (MIT), and Sky3D (MIT).
  All example code, shaders, geometry, and textures are original.";

#[cfg(not(target_arch = "wasm32"))]
fn main() -> DemoResult<()> {
    let mut settings = PainterlySettings::default();
    let mut preset = None;
    let options = Options {
        benchmark_warmup: Some(runner::WARMUP_FRAMES),
        scene_flags: &["--style", "--preset", "--split"],
        ..Options::default()
    };
    let Some(mode) = showcase_cli::parse(HELP, options, |flag, args| {
        match flag {
            "--style" => settings.style = args.text(flag)?.parse()?,
            "--preset" => preset = Some(args.text(flag)?.parse()?),
            "--split" => settings.split_screen = true,
            _ => unreachable!("undeclared showcase option {flag}"),
        }
        Ok(())
    }) else {
        return Ok(());
    };
    let preset = preset.unwrap_or_else(|| settings.style.default_preset());
    match mode {
        Mode::Verify { output_dir } => runner::run_verify(output_dir.as_deref()),
        Mode::Bench { extent, frames } => {
            runner::run_bench(extent, u64::from(frames), settings, preset)
        }
        Mode::Interactive => interactive(settings, preset),
    }
}

fn interactive(
    settings: PainterlySettings,
    preset: scene::TimePreset,
) -> Result<(), Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Painterly World | Summer in the valley")
            .with_window_size(1440, 810)
            .without_gamepad(),
    )?;
    setup_world(
        &mut app,
        RenderTarget::PrimaryWindow,
        settings,
        preset,
        SceneMotion::Interactive,
    )?;
    println!("1–5 styles · S split view · T time of day · Space pause · F3 Debug HUD");
    app.run()?;
    Ok(())
}

#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!({
    let settings = PainterlySettings::default();
    interactive(settings, settings.style.default_preset())
});
