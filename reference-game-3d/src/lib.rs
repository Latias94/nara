#![cfg(any(feature = "desktop", feature = "web"))]

use std::error::Error;
#[cfg(not(target_arch = "wasm32"))]
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

#[cfg(not(target_arch = "wasm32"))]
use nara::scene::cooked::boot;
use nara::{pbr_shader::PsoManifest, prelude::*, render3d::configure_pso_prewarm};

mod drone;
#[cfg(all(not(target_arch = "wasm32"), feature = "editor-play"))]
mod editor_play;
mod level_geometry;
mod pilot;
mod presentation;
#[cfg(not(target_arch = "wasm32"))]
mod probe;
mod security_door;
mod simulation;

/// World-space sensor bounds and the action delivered on entry.
#[derive(Clone, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "relay-vault.VaultTriggerZone",
    version = 1,
    alias = "Vault Trigger"
)]
pub struct VaultTriggerZone {
    pub center: Vec3,
    pub half_extents: Vec3,
    pub action: String,
}

impl VaultTriggerZone {
    /// Include points on the faces of the box. Invalid bounds cannot fire a trigger.
    pub fn action_at(&self, point: Vec3) -> Option<&str> {
        (self.half_extents.is_finite()
            && (point - self.center).abs().cmple(self.half_extents).all())
        .then_some(self.action.as_str())
    }
}

#[cfg(all(test, not(target_arch = "wasm32"), feature = "editor-play"))]
mod snapshot_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod test_support;

type GameResult<T> = Result<T, Box<dyn Error>>;
const TITLE: &str = "Relay Vault";
#[cfg(target_arch = "wasm32")]
const PROJECT_ID: &str = "b2e65352-1b77-4780-8989-4b60c968d8fe";
#[cfg(not(target_arch = "wasm32"))]
const USAGE: &str = "relay-vault [--archive <game.npak> | --project <dir>] [--verify-gallery <DIR> | --verify-3d | --verify-audio | --verify-replay | --record-replay <log.json> | --verify-window]";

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
        render_core::gpu::RenderMemoryBudget,
        save::{install_web_save_backend, prelude::notify_web_save_status},
    };

    let source =
        RuntimeAssetSource::preload_web_source(SegmentBudgetConfig::wasm_standard()).await?;
    let manifest = nara::render3d::load_web_pso_manifest()
        .await
        .map_err(|error| {
            error
                .as_string()
                .unwrap_or_else(|| "could not load the web PSO manifest".into())
        })?;
    let mut app = window_app(&source, manifest)?;
    // This explicit browser budget takes precedence over the adapter callback.
    app.insert_resource(RenderMemoryBudget {
        allow_ssr_with_msaa: false,
        ..RenderMemoryBudget::wasm_standard()
    })?;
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
    let mut project = None;
    let mut mode = None;
    let mut record = None;
    let mut gallery = None;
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
            Some("--project") if project.is_none() => {
                project = Some(PathBuf::from(arguments.next().ok_or(USAGE)?));
            }
            #[cfg(feature = "editor-play")]
            Some("--editor-play") if snapshot.is_none() => {
                snapshot = Some(PathBuf::from(
                    arguments
                        .next()
                        .ok_or("--editor-play requires a scene snapshot path")?,
                ));
            }
            Some("--verify-gallery") if mode.is_none() => {
                gallery = Some(PathBuf::from(
                    arguments
                        .next()
                        .filter(|dir| !dir.is_empty())
                        .ok_or(USAGE)?,
                ));
                mode = Some(argument);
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
    #[cfg(all(
        feature = "editor-play",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    if mode.as_deref() == Some(OsStr::new("--verify-window")) {
        nara::dev_runtime::launch_mode()?.require_windowed("--verify-window")?;
    }
    if archive.is_some() && project.is_some() {
        return Err(USAGE.into());
    }
    #[cfg(feature = "editor-play")]
    if let Some(snapshot) = snapshot {
        if mode.is_some() || record.is_some() {
            return Err("--editor-play cannot be combined with a verification mode".into());
        }
        let project = match project {
            Some(project) => project,
            None => editor_play::project_root(&snapshot, archive.as_deref())?,
        };
        let (source, document) =
            editor_play::mount_snapshot_with_identity(&project, &snapshot, archive.as_deref())?;
        return editor_play::run(window_app(&source, None)?, document);
    }
    let replay_input = std::env::var_os(nara::input::replay::NARA_REPLAY_LOG_ENV);
    if gallery.is_some() && replay_input.is_some() {
        return Err("--verify-gallery cannot be combined with replay input".into());
    }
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
        && project.is_none()
        && !packaged_archive()?.is_file()
        && record.is_none()
        && replay_input.is_none()
        && mode.is_none()
    {
        let project = std::env::current_dir()?;
        let source = nara_cook::preview::mount_project_source(&project, &Default::default())?;
        return run_window(source, None, false);
    }
    let archive = archive
        .or_else(|| project.map(|root| boot::project_cooked_archive(&root)))
        .map_or_else(default_archive, Ok)?;
    if record.is_some()
        || replay_input.is_some()
        || mode.as_deref() == Some(OsStr::new("--verify-replay"))
    {
        let (source, metadata) = boot::with_scene_archive_snapshot(&archive, |_| {
            let loaded = simulation::replay::open_archive(&archive)?;
            if mode.is_some() {
                print_archive_evidence(&archive)?;
            }
            Ok::<_, Box<dyn Error>>(loaded)
        })?;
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
    let (source, manifest) = boot::open_scene_archive_with(&archive, |directory| {
        let manifest = nara::render3d::read_pso_manifest(directory)?;
        if mode.is_some() {
            print_archive_evidence(&archive)?;
        }
        Ok(manifest)
    })
    .map_err(|error| {
        format!(
            "{}: {error}. Cook Relay Vault and pass --project <dir>, or pass --archive <game.npak>",
            archive.display()
        )
    })?;
    if let Some(dir) = gallery {
        return probe::verify_gallery(source, manifest, &dir);
    }
    match mode.as_deref().and_then(OsStr::to_str) {
        Some("--verify-3d") => probe::verify_gpu(source, manifest),
        Some("--verify-audio") => presentation::verify_audio(source),
        mode => run_window(source, manifest, mode == Some("--verify-window")),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn default_archive() -> std::io::Result<PathBuf> {
    let packaged = packaged_archive()?;
    let current = (cfg!(feature = "source") && !packaged.is_file())
        .then(std::env::current_dir)
        .transpose()?;
    Ok(select_default_archive(current.as_deref(), packaged))
}

#[cfg(not(target_arch = "wasm32"))]
fn packaged_archive() -> std::io::Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name("game.npak"))
}

#[cfg(not(target_arch = "wasm32"))]
fn select_default_archive(dev_cwd: Option<&Path>, packaged: PathBuf) -> PathBuf {
    if let Some(current) = dev_cwd
        && !packaged.is_file()
    {
        for root in [current, &current.join("reference-game-3d")] {
            let cooked = boot::project_cooked_archive(root);
            if root.join("nara.toml").is_file() && cooked.is_file() {
                return cooked;
            }
        }
    }
    packaged
}

#[cfg(not(target_arch = "wasm32"))]
fn print_archive_evidence(path: &Path) -> std::io::Result<()> {
    let path = std::path::absolute(path)?;
    println!(
        "Archive {} (BLAKE3 {})",
        path.display(),
        boot::archive_blake3(&path)?
    );
    Ok(())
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
    )?;
    install_game(&mut app, RenderTarget::PrimaryWindow, source, true)?;
    if app.has_plugin(nara::render_core::RENDER_PLUGIN_ID) {
        configure_pso_prewarm(app.world_mut()?, manifest, source)?;
    }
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

#[cfg(all(test, not(target_arch = "wasm32")))]
mod archive_tests {
    use std::fs;

    use super::{GameResult, select_default_archive};

    #[test]
    fn default_archive_prefers_the_package_across_working_directories() -> GameResult<()> {
        let temporary = tempfile::tempdir()?;
        let checkout = temporary.path().join("checkout");
        let project = checkout.join("reference-game-3d");
        let cooked = super::boot::project_cooked_archive(&project);
        fs::create_dir_all(cooked.parent().unwrap())?;
        fs::write(project.join("nara.toml"), [])?;
        fs::write(&cooked, b"project cook")?;

        let export = temporary.path().join("export");
        fs::create_dir(&export)?;
        let packaged = export.join("game.npak");
        fs::write(&packaged, b"packaged archive")?;

        for cwd in [&project, &checkout, &export] {
            assert_eq!(
                select_default_archive(Some(cwd), packaged.clone()),
                packaged
            );
        }
        fs::remove_file(&packaged)?;
        assert_eq!(select_default_archive(None, packaged.clone()), packaged);
        assert_eq!(
            select_default_archive(Some(&project), packaged.clone()),
            cooked
        );
        assert_eq!(select_default_archive(Some(&checkout), packaged), cooked);
        Ok(())
    }
}
