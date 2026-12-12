#![cfg(any(feature = "desktop", feature = "web"))]

use std::error::Error;
#[cfg(not(target_arch = "wasm32"))]
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use nara::{prelude::*, render_core::material::PsoManifest, render3d::configure_pso_prewarm};

mod drone;
#[cfg(all(not(target_arch = "wasm32"), feature = "editor-play"))]
mod editor_play;
mod pilot;
mod presentation;
#[cfg(not(target_arch = "wasm32"))]
mod probe;
mod simulation;
#[cfg(all(test, not(target_arch = "wasm32"), feature = "editor-play"))]
mod snapshot_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod test_support;

type GameResult<T> = Result<T, Box<dyn Error>>;
const TITLE: &str = "Relay Vault";
#[cfg(target_arch = "wasm32")]
const PROJECT_ID: &str = "b2e65352-1b77-4780-8989-4b60c968d8fe";
#[cfg(not(target_arch = "wasm32"))]
const USAGE: &str = "relay-vault [--archive <game.npak>] [--verify-3d | --verify-audio | --verify-replay | --record-replay <log.json> | --verify-window]";

#[cfg(target_arch = "wasm32")]
pub async fn start_segmented() -> Result<(), wasm_bindgen::JsValue> {
    start_web()
        .await
        .map_err(|error| wasm_bindgen::JsValue::from_str(&error.to_string()))
}

#[cfg(target_arch = "wasm32")]
async fn start_web() -> GameResult<()> {
    use nara::{
        asset::SegmentBudgetConfig,
        save::{install_web_save_backend, prelude::notify_web_save_status},
    };

    RuntimeAssetSource::preload_web(SegmentBudgetConfig::default()).await?;
    let source = RuntimeAssetSource::from_web_preload()?.ok_or("missing prepared boot pack")?;
    let manifest = nara::render_wgpu::desktop::load_web_pso_manifest()
        .await
        .map_err(|error| {
            error
                .as_string()
                .unwrap_or_else(|| "could not load the web PSO manifest".into())
        })?;
    let mut app = window_app(&source, manifest)?;
    let status = install_web_save_backend(&mut app, PROJECT_ID.parse()?, "campaign").await?;
    if status.fallback_reason().is_some() {
        notify_web_save_status(Some("Save storage is session-only."));
    }
    app.run()?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn run() -> GameResult<()> {
    let mut archive = None;
    let mut mode = None;
    let mut record = None;
    #[cfg(feature = "editor-play")]
    let mut snapshot = None;
    let mut arguments = std::env::args_os().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.to_str() {
            Some("--help" | "-h") => {
                println!("Usage: {USAGE}");
                #[cfg(feature = "editor-play")]
                println!(
                    "       relay-vault [--archive <game.npak>] --editor-play <snapshot.scene.ron>"
                );
                return Ok(());
            }
            Some("--archive") if archive.is_none() => {
                archive = Some(PathBuf::from(arguments.next().ok_or(USAGE)?));
            }
            #[cfg(feature = "editor-play")]
            Some("--editor-play") if snapshot.is_none() => {
                snapshot = Some(PathBuf::from(
                    arguments
                        .next()
                        .ok_or("--editor-play requires a scene snapshot path")?,
                ));
            }
            Some("--record-replay") if record.is_none() => {
                record = Some(PathBuf::from(arguments.next().ok_or(USAGE)?));
            }
            Some("--verify-3d" | "--verify-audio" | "--verify-replay" | "--verify-window")
                if mode.is_none() =>
            {
                mode = Some(argument);
            }
            _ => return Err(USAGE.into()),
        }
    }
    #[cfg(feature = "editor-play")]
    if let Some(snapshot) = snapshot {
        if mode.is_some() || record.is_some() {
            return Err("--editor-play cannot be combined with a verification mode".into());
        }
        let project = editor_play::project_root(&snapshot, archive.as_deref())?;
        let (source, document) =
            editor_play::mount_snapshot_with_identity(&project, &snapshot, archive.as_deref())?;
        return editor_play::run(window_app(&source, None)?, document);
    }
    let replay_input = std::env::var_os(nara::input::replay::NARA_REPLAY_LOG_ENV);
    if record.is_some() && (mode.is_some() || replay_input.is_some()) {
        return Err("--record-replay requires a standalone replay recording".into());
    }
    if !cfg!(feature = "replay-probe") && (record.is_some() || replay_input.is_some()) {
        return Err("JSON replay requires a build with --features replay-probe".into());
    }
    #[cfg(all(
        feature = "source",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    if archive.is_none()
        && record.is_none()
        && replay_input.is_none()
        && mode.as_deref().is_none_or(|mode| mode == "--verify-window")
    {
        let project = std::env::current_dir()?;
        let source =
            nara_project::workflow::preview::mount_project_source(&project, &Default::default())?;
        return run_window(source, None, mode.is_some());
    }
    let archive = archive.map_or_else(default_archive, Ok)?;
    if record.is_some()
        || replay_input.is_some()
        || mode.as_deref() == Some(OsStr::new("--verify-replay"))
    {
        let (source, metadata) = simulation::replay::open_archive(&archive)?;
        #[cfg(feature = "replay-probe")]
        if let Some(path) = record {
            return simulation::replay::record(&source, &metadata, &path);
        }
        #[cfg(feature = "replay-probe")]
        if let Some(input) = replay_input {
            return simulation::replay::play_recording(&source, &metadata, Path::new(&input));
        }
        return simulation::replay::verify(&source, &metadata);
    }
    let (source, manifest) = nara::scene::cooked::boot::open_scene_archive_with(
        &archive,
        nara::render3d::read_pso_manifest,
    )
    .map_err(|error| {
        format!(
            "{}: {error}. Cook Relay Vault or pass --archive <game.npak>",
            archive.display()
        )
    })?;
    match mode.as_deref().and_then(OsStr::to_str) {
        Some("--verify-3d") => probe::verify_gpu(source),
        Some("--verify-audio") => presentation::verify_audio(source),
        mode => run_window(source, manifest, mode == Some("--verify-window")),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn default_archive() -> std::io::Result<PathBuf> {
    let packaged = std::env::current_exe()?.with_file_name("game.npak");
    Ok(select_default_archive(&std::env::current_dir()?, packaged))
}

#[cfg(not(target_arch = "wasm32"))]
fn select_default_archive(current: &Path, packaged: PathBuf) -> PathBuf {
    for root in [current, &current.join("reference-game-3d")] {
        let cooked = root.join(".nara/game.npak");
        if root.join("nara.toml").is_file() && cooked.is_file() {
            return cooked;
        }
    }
    packaged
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
    presentation::install(app, target, audio)
}

fn window_app(source: &RuntimeAssetSource, manifest: Option<PsoManifest>) -> GameResult<App> {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new(TITLE)
            .with_window_size(1120, 720)
            .with_process_owned_gamepad(true),
    )?
    .add_plugin(nara::ui::UiDebugHudPlugin)?;
    install_game(&mut app, RenderTarget::PrimaryWindow, source, true)?;
    configure_pso_prewarm(app.world_mut()?, manifest, source)?;
    Ok(app)
}

#[cfg(not(target_arch = "wasm32"))]
fn run_window(
    source: RuntimeAssetSource,
    manifest: Option<PsoManifest>,
    verify: bool,
) -> GameResult<()> {
    let mut app = window_app(&source, manifest)?;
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
