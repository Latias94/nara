//! Public L4 view pass and hostless Fret studio.
mod forms;
mod lighting;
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

use nara::prelude::*;
type Result<T = (), E = Box<dyn std::error::Error>> = std::result::Result<T, E>;

#[cfg(not(target_arch = "wasm32"))]
fn main() -> Result {
    use showcase_cli::{Mode, Options};
    const HELP: &str = "Volumetric Cloud Lab
  cloud_lab [--help]
  cloud_lab --verify [--output-dir DIR]
  cloud_lab --bench [W H FRAMES] | --bench [--resolution WxH] [--frames N]

Drag to orbit, right-drag for sunlight, scroll to zoom. WASD/QE fly, Shift boosts.
1–8 family, F1–F7 light (Shift+F3 for Dawn), F3 debug HUD, N seed, I inspect,
C compare, X slice, Space pause, H studio, R reset.";
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let [flag, w, h, n] = args.as_slice()
        && flag == "--bench"
        && !w.as_encoded_bytes().starts_with(b"-")
    {
        let number = |v: &std::ffi::OsStr| -> Result<u32> {
            Ok(v.to_str()
                .ok_or(HELP)?
                .parse::<std::num::NonZeroU32>()?
                .get())
        };
        return runner::bench(
            Extent2d::new(number(w)?, number(h)?).ok_or(HELP)?,
            number(n)?,
        );
    }
    let options = Options {
        benchmark_warmup: Some(runner::WARMUP),
        ..Default::default()
    };
    match showcase_cli::parse(HELP, options, |_, _| unreachable!()) {
        Some(Mode::Interactive) => interactive(),
        Some(Mode::Verify { output_dir }) => runner::verify(output_dir),
        Some(Mode::Bench { extent, frames }) => runner::bench(extent, frames),
        None => Ok(()),
    }
}

fn interactive() -> Result {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Nara | Volumetric Cloud Lab")
            .with_window_size(1440, 810)
            .without_gamepad(),
    )?;
    scene::setup(
        &mut app,
        RenderTarget::PrimaryWindow,
        scene::Studio::default(),
        true,
    )?;
    app.run()?;
    Ok(())
}

#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive());
