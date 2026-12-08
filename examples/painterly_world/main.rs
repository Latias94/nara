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
//! Run `cargo run --example painterly_world --features '
//! desktop-winit,world-3d,physics-3d,presentation-ui,gpu-timestamps,debug-hud' -- --help`
//! for controls, verification, and benchmarking.

mod pipeline;
mod runner;
mod scene;

use std::{env, error::Error, num::NonZeroU64, path::PathBuf};

use nara::{
    prelude::*,
    render_core::{Extent2d, RenderTarget},
    ui::UiDebugHudPlugin,
};

use crate::{
    pipeline::PainterlySettings,
    scene::{SceneMotion, setup_world},
};

type DemoResult<T> = Result<T, Box<dyn Error>>;

const HELP: &str = "Painterly World | A summer valley in five rendering styles

  painterly_world [--style pbr|ghibli|oil|watercolor|night_cafe] [--split]
                  [--preset afternoon|sunset|night]
  painterly_world --verify [--out-dir DIR]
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Interactive,
    Verify,
    Bench,
}

fn parse_extent(spec: &str) -> DemoResult<Extent2d> {
    let (width, height) = spec
        .split_once('x')
        .ok_or("resolution requires WIDTHxHEIGHT")?;
    Extent2d::new(width.parse()?, height.parse()?)
        .ok_or_else(|| "resolution must be nonzero".into())
}

fn main() -> DemoResult<()> {
    let mut mode = Mode::Interactive;
    let mut settings = PainterlySettings::default();
    let mut preset = None;
    let mut out_dir = None;
    let mut bench_frames = None;
    let mut bench_extent = None;
    let mut args = env::args().skip(1);
    let mut style_arg = false;
    while let Some(arg) = args.next() {
        let mut value = || args.next().filter(|value| !value.starts_with("--"));
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "--verify" | "--bench" => {
                if mode != Mode::Interactive {
                    return Err("choose one of --verify and --bench".into());
                }
                mode = if arg == "--verify" {
                    Mode::Verify
                } else {
                    Mode::Bench
                };
            }
            "--style" => {
                settings.style = value().ok_or("--style requires a name")?.parse()?;
                style_arg = true;
            }
            "--preset" => preset = Some(value().ok_or("--preset requires a name")?.parse()?),
            "--split" => settings.split_screen = true,
            "--out-dir" => {
                out_dir = Some(PathBuf::from(value().ok_or("--out-dir requires a path")?))
            }
            "--frames" => {
                bench_frames = Some(
                    value()
                        .ok_or("--frames requires a count")?
                        .parse::<NonZeroU64>()?,
                )
            }
            "--resolution" => {
                bench_extent = Some(parse_extent(
                    &value().ok_or("--resolution requires WIDTHxHEIGHT")?,
                )?)
            }
            _ => return Err(format!("unknown argument {arg:?}, see --help").into()),
        }
    }
    if mode != Mode::Verify && out_dir.is_some() {
        return Err("--out-dir requires --verify".into());
    }
    if mode == Mode::Verify && (style_arg || preset.is_some() || settings.split_screen) {
        return Err("--style, --preset, and --split cannot be combined with --verify".into());
    }
    if mode != Mode::Bench && (bench_frames.is_some() || bench_extent.is_some()) {
        return Err("--frames and --resolution require --bench".into());
    }
    let preset = preset.unwrap_or_else(|| settings.style.default_preset());
    match mode {
        Mode::Verify => runner::run_verify(out_dir.as_deref()),
        Mode::Bench => runner::run_bench(
            bench_extent.unwrap_or(Extent2d {
                width: 1920,
                height: 1080,
            }),
            bench_frames.map_or(120, NonZeroU64::get),
            settings,
            preset,
        ),
        Mode::Interactive => {
            let mut app = App::new();
            app.add_plugins(
                DefaultPlugins::new("Painterly World | Summer in the valley")
                    .with_window_size(1440, 810)
                    .without_gamepad(),
            )?;
            app.add_plugin(UiDebugHudPlugin)?;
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
    }
}
