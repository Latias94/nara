//! Neon Foundry exhibits native Tier-2 PBR, volumetric lighting, and instanced architecture
//! alongside the WESL material tiers, live RTT feed, and `--custom-pipeline` Toon renderer.

mod custom_pipeline;
mod exhibits;
mod extensions;
mod gallery;
mod materials;
mod prewarm;
mod runner;
mod scene;

use std::{error::Error, path::PathBuf};

use nara::{
    prelude::*,
    render_core::{Extent2d, RenderTarget},
    ui::UiDebugHudPlugin,
};

enum Mode {
    Interactive {
        custom_pipeline: bool,
    },
    Verify {
        out_dir: Option<PathBuf>,
    },
    Bench {
        extent: Extent2d,
        frames: u64,
        custom_pipeline: bool,
    },
}

fn parse_args() -> Result<Mode, Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let mut verify = false;
    let mut bench = false;
    let mut custom_pipeline = false;
    let mut out_dir: Option<PathBuf> = None;
    let mut frames: u64 = 120;
    let mut width: u32 = 1920;
    let mut height: u32 = 1080;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--verify" => verify = true,
            "--bench" => bench = true,
            "--custom-pipeline" => custom_pipeline = true,
            "--output-dir" | "--out-dir" => {
                let value = args
                    .next()
                    .filter(|value| !value.starts_with("--"))
                    .ok_or("--output-dir requires a directory path")?;
                out_dir = Some(PathBuf::from(value));
            }
            "--frames" => {
                let value = args.next().ok_or("--frames requires a count")?;
                frames = value.parse()?;
            }
            "--resolution" => {
                let value = args.next().ok_or("--resolution requires WxH")?;
                let (w, h) = value
                    .split_once('x')
                    .ok_or("--resolution must look like 1920x1080")?;
                width = w.parse()?;
                height = h.parse()?;
            }
            "--help" | "-h" => {
                println!(
                    "Neon Foundry v2\n\
                     Usage:\n\
                       render_foundry [--custom-pipeline]\n\
                       render_foundry --verify [--output-dir <dir>]\n\
                       render_foundry --bench [--frames <N>] [--resolution WxH] [--custom-pipeline]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }

    if verify {
        Ok(Mode::Verify { out_dir })
    } else if bench {
        let extent = Extent2d::new(width, height).ok_or("--resolution width/height must be > 0")?;
        Ok(Mode::Bench {
            extent,
            frames,
            custom_pipeline,
        })
    } else {
        Ok(Mode::Interactive { custom_pipeline })
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    match parse_args()? {
        Mode::Verify { out_dir } => runner::run_verify(out_dir.as_deref()),
        Mode::Bench {
            extent,
            frames,
            custom_pipeline,
        } => runner::run_bench(extent, frames, custom_pipeline),
        Mode::Interactive { custom_pipeline } => {
            let title = if custom_pipeline {
                "Neon Foundry v2 | L4 Custom Toon"
            } else {
                "Neon Foundry v2 | Production PBR"
            };
            let mut app = App::new();
            app.add_plugins(
                DefaultPlugins::new(title)
                    .with_window_size(1280, 720)
                    .without_gamepad(),
            )?;
            app.add_plugin(UiDebugHudPlugin)?;
            scene::setup_foundry(&mut app, RenderTarget::PrimaryWindow, custom_pipeline, true)?;
            app.run()?;
            Ok(())
        }
    }
}
