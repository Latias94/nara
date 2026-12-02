use std::error::Error;
#[cfg(not(target_arch = "wasm32"))]
use std::{ffi::OsStr, path::PathBuf};

use nara::prelude::*;

mod drone;
mod pilot;
mod presentation;
#[cfg(not(target_arch = "wasm32"))]
mod probe;
mod simulation;

type GameResult<T> = Result<T, Box<dyn Error>>;
const TITLE: &str = "Relay Vault";
#[cfg(not(target_arch = "wasm32"))]
const USAGE: &str = "relay-vault [--archive <game.npak>] [--verify-3d | --verify-audio | --verify-replay | --verify-window]";

#[cfg(target_arch = "wasm32")]
fn main() {
    match web_app() {
        Ok(mut app) => {
            // The Winit runner reports failures once it owns the app.
            let _ = app.run();
        }
        Err(error) => nara::window::report_web_error(&error.to_string()),
    }
}

#[cfg(target_arch = "wasm32")]
fn web_app() -> GameResult<App> {
    let source = RuntimeAssetSource::from_web_preload()?.ok_or("game.npak was not preloaded")?;
    window_app(&source)
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> GameResult<()> {
    let mut archive = None;
    let mut mode = None;
    let mut arguments = std::env::args_os().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.to_str() {
            Some("--help" | "-h") => {
                println!("Usage: {USAGE}");
                return Ok(());
            }
            Some("--archive") if archive.is_none() => {
                archive = Some(PathBuf::from(arguments.next().ok_or(USAGE)?));
            }
            Some("--verify-3d" | "--verify-audio" | "--verify-replay" | "--verify-window")
                if mode.is_none() =>
            {
                mode = Some(argument);
            }
            _ => return Err(USAGE.into()),
        }
    }
    if mode.as_deref() == Some(OsStr::new("--verify-replay")) {
        return simulation::verify_replay();
    }
    let archive = archive.map_or_else(default_archive, Ok)?;
    let source = RuntimeAssetSource::from_npak(&archive).map_err(|error| {
        format!(
            "{}: {error}. Cook Relay Vault or pass --archive <game.npak>",
            archive.display()
        )
    })?;
    match mode.as_deref().and_then(OsStr::to_str) {
        Some("--verify-3d") => probe::verify_gpu(source),
        Some("--verify-audio") => presentation::verify_audio(source),
        mode => run_window(source, mode == Some("--verify-window")),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn default_archive() -> std::io::Result<PathBuf> {
    let packaged = std::env::current_exe()?.with_file_name("game.npak");
    if packaged.is_file() {
        return Ok(packaged);
    }
    let current = std::env::current_dir()?;
    for root in [&current, &current.join("reference-game-3d")] {
        let cooked = root.join(".nara/game.npak");
        if root.join("nara.toml").is_file() && cooked.is_file() {
            return Ok(cooked);
        }
    }
    Ok(packaged)
}

fn install_game(
    app: &mut App,
    target: RenderTarget,
    source: &RuntimeAssetSource,
    audio: bool,
) -> GameResult<()> {
    app.set_asset_source(source.clone())?;
    simulation::install(app)?;
    drone::install(app)?;
    pilot::install(app)?;
    presentation::install(app, target, source, audio)
}

fn window_app(source: &RuntimeAssetSource) -> GameResult<App> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new(TITLE).with_window_size(1120, 720))?
        .add_plugin(nara::ui::UiDebugHudPlugin)?;
    install_game(&mut app, RenderTarget::PrimaryWindow, source, true)?;
    Ok(app)
}

#[cfg(not(target_arch = "wasm32"))]
fn run_window(source: RuntimeAssetSource, verify: bool) -> GameResult<()> {
    let mut app = window_app(&source)?;
    if verify {
        probe::install_window(&mut app)?;
    }
    let exit = app.run()?;
    if verify {
        if exit != AppExit::Success {
            return Err("Relay Vault closed or timed out before it presented its scene".into());
        }
        println!(
            "Relay Vault verified screen priority, terminal occlusion, terminal activation, and eight allocation-free presentations"
        );
    }
    Ok(())
}
