use std::error::Error;
#[cfg(not(target_arch = "wasm32"))]
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use nara::prelude::*;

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
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen(
    inline_js = "export function show_save_status(message) { globalThis.__nara_on_save_status?.(message); }"
)]
extern "C" {
    fn show_save_status(message: &str);
}
#[cfg(not(target_arch = "wasm32"))]
const USAGE: &str = "relay-vault [--archive <game.npak>] [--verify-3d | --verify-audio | --verify-replay | --verify-window]";

#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn nara_segmented_start() -> Result<(), wasm_bindgen::JsValue> {
    start_segmented()
        .await
        .map_err(|error| wasm_bindgen::JsValue::from_str(&error.to_string()))
}

#[cfg(target_arch = "wasm32")]
async fn start_segmented() -> GameResult<()> {
    use nara::{
        asset::{AssetProductRef, SegmentBudgetConfig, SegmentCancellation, SegmentedAssetBackend},
        save::install_web_save_backend,
    };

    let backend = SegmentedAssetBackend::from_web_boot(SegmentBudgetConfig::default()).await?;
    let cancel = SegmentCancellation::default();
    for id in [
        drone::VAULT_NAV,
        pilot::ROBOT,
        presentation::RELAY_CUE,
        pilot::FOOTSTEP_CLIP,
    ] {
        backend
            .request_product(AssetProductRef::primary(id.parse()?), &cancel)
            .await?;
    }
    let source = RuntimeAssetSource::new(backend);
    let mut app = window_app(&source)?;
    let status = install_web_save_backend(&mut app, PROJECT_ID.parse()?, "campaign").await?;
    if status.fallback_reason().is_some() {
        show_save_status("Save storage is session-only.");
    }
    app.run()?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> GameResult<()> {
    let mut archive = None;
    let mut mode = None;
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
        if mode.is_some() {
            return Err("--editor-play cannot be combined with a verification mode".into());
        }
        let project = editor_play::project_root(&snapshot, archive.as_deref())?;
        let (source, document) =
            editor_play::mount_snapshot_with_identity(&project, &snapshot, archive.as_deref())?;
        return editor_play::run(window_app(&source)?, document);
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
        Some("--verify-replay") => simulation::verify_replay(&source),
        mode => run_window(source, mode == Some("--verify-window")),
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
    presentation::install(app, target, source, audio)
}

fn window_app(source: &RuntimeAssetSource) -> GameResult<App> {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new(TITLE)
            .with_window_size(1120, 720)
            .with_process_owned_gamepad(true),
    )?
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
