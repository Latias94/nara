//! Winit and WGPU presentation for Night Relay.

use std::error::Error;
#[cfg(not(target_arch = "wasm32"))]
use std::{io, path::Path};

use nara::{
    app::{FrameCleanup, FrameIntent, FrameIntentSet},
    audio::AudioBusId,
    ecs::{
        bevy_ecs::schedule::common_conditions::{not, resource_changed, resource_exists},
        schedule::IntoScheduleConfigs,
    },
    input::{ActionPhase, InputBinding},
    prelude::*,
    render2d::{animation::SpriteAnimationUpdateSet, sprite::SpriteSourceHydrationSet},
    scene::spatial::propagate_spatial,
};
#[cfg(not(target_arch = "wasm32"))]
use nara::{
    render_wgpu::desktop::{DesktopPresentation, DesktopPresentedFrame},
    save::{SaveBackend, SaveError, SaveOperationId, SaveSlotKey, SaveStore},
    ui::{Ui, UiPresentation},
    window::WindowId,
};

#[cfg(not(target_arch = "wasm32"))]
use crate::campaign::SaveSnapshot;
use crate::{
    GamePlugin, PilotInput, TITLE, WINDOW_SIZE,
    audio::MENU_BUS,
    campaign::{Campaign, GameSaveStore, Sector, resolve_switch},
    scene_roles::register_scene_roles,
    simulation::{ArenaInstance, GameplayActive, gameplay_active},
};

#[cfg(all(feature = "editor-play", any(unix, windows)))]
mod editor_play;
mod fonts;
mod hud;
mod menu;
#[cfg(not(target_arch = "wasm32"))]
mod probe;
#[cfg(all(feature = "hot-reload", not(target_arch = "wasm32")))]
mod reload;
mod settings;
#[cfg(target_arch = "wasm32")]
#[path = "web.rs"]
pub(crate) mod web;
#[cfg(any(test, target_arch = "wasm32"))]
#[path = "web/save_startup.rs"]
mod web_save_startup;
mod world;

#[cfg(target_arch = "wasm32")]
pub fn web_app() -> Result<App, Box<dyn Error>> {
    let mut app = title_app(Campaign::default(), None)?;
    web::restore_saves(&mut app)?;
    Ok(app)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn run(verify_first_present: bool) -> Result<(), Box<dyn Error>> {
    if verify_first_present {
        return run_smoke(probe::Smoke::FirstPresent);
    }
    let mut app = persistent_title_app()?;
    app.run()?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn verify_gameplay() -> Result<(), Box<dyn Error>> {
    run_smoke(probe::Smoke::Pickup)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn verify_r1(save_dir: &Path) -> Result<(), Box<dyn Error>> {
    verify_campaign(save_dir, probe::CampaignRun::Arrival)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn verify_r2(save_dir: &Path) -> Result<(), Box<dyn Error>> {
    verify_campaign(save_dir, probe::CampaignRun::BothSectors)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn verify_r3(save_dir: &Path) -> Result<(), Box<dyn Error>> {
    match std::fs::read_dir(save_dir) {
        Ok(mut entries) => {
            if entries.next().transpose()?.is_some() {
                return Err("use a fresh save directory for game flow verification".into());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let campaign = Campaign::load(SaveStore::in_dir(save_dir), crate::campaign::PROGRESS_SLOT)?;
    let mut app = title_app(campaign, Some(SaveStore::in_dir(save_dir)))?;
    probe::verify_r3(&mut app, save_dir)
}

#[cfg(not(target_arch = "wasm32"))]
fn verify_campaign(save_dir: &Path, run: probe::CampaignRun) -> Result<(), Box<dyn Error>> {
    let store = SaveStore::in_dir(save_dir);
    match store.load::<SaveSnapshot>(run.save_slot()) {
        Err(SaveError::NotFound(_)) => {}
        Ok(_) => return Err("use a fresh save directory for campaign verification".into()),
        Err(error) => return Err(error.into()),
    }
    let mut app = desktop_app(true, None)?;
    app.insert_resource(Campaign::load(store, run.save_slot())?)?;
    install_archive(
        &mut app,
        &std::env::current_exe()?.with_file_name("game.npak"),
        Sector::One,
    )?;
    probe::verify_campaign(&mut app, save_dir, run)
}

#[cfg(not(target_arch = "wasm32"))]
fn run_smoke(probe: probe::Smoke) -> Result<(), Box<dyn Error>> {
    let mut app = desktop_app(true, None)?;
    app.insert_resource(Campaign::default())?;
    install_current_runtime(&mut app, Sector::One)?;
    probe::verify_present(&mut app, probe)
}

#[cfg(not(target_arch = "wasm32"))]
fn persistent_title_app() -> Result<App, Box<dyn Error>> {
    let open = |slot| {
        open_save_store(slot)
            .map_err(|error| {
                eprintln!("Night Relay could not open its {slot} save: {error}");
            })
            .ok()
    };
    let settings = open("settings");
    let slot = crate::campaign::PROGRESS_SLOT;
    let campaign = open(slot).map_or_else(Campaign::default, |store| {
        Campaign::load(store, slot).unwrap_or_else(|error| {
            eprintln!("Night Relay could not load progress: {error}");
            Campaign::default()
        })
    });
    title_app(campaign, settings)
}

#[cfg(not(target_arch = "wasm32"))]
fn open_save_store(slot: &str) -> Result<GameSaveStore, SaveError> {
    let store = SaveStore::for_app("night-relay")?;
    let backend = store.backend();
    let key = SaveSlotKey::new(slot)?;
    match nara::tasks::block_on(backend.load_slot(&key)) {
        Ok(Some(_)) => {}
        Ok(None) | Err(SaveError::LegacyImportRequired(_)) => {
            match backend.import_legacy(&key, SaveOperationId::generate()?) {
                Ok(_) | Err(SaveError::Conflict { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    }
    Ok(store)
}

fn title_app(
    mut campaign: Campaign,
    settings_store: Option<GameSaveStore>,
) -> Result<App, Box<dyn Error>> {
    let mut app = desktop_app(
        #[cfg(not(target_arch = "wasm32"))]
        true,
        settings_store,
    )?;
    campaign.sector = Sector::One;
    app.insert_resource(campaign)?;
    install_current_runtime(&mut app, Sector::One)?;
    fonts::install(app.world_mut()?)?;
    menu::install(app.world_mut()?).map_err(|error| error.to_string())?;
    Ok(app)
}

#[cfg(target_arch = "wasm32")]
fn install_current_runtime(app: &mut App, sector: Sector) -> Result<(), Box<dyn Error>> {
    let source = RuntimeAssetSource::from_web_preload()?.ok_or("game.npak was not preloaded")?;
    install_cooked(app, source, sector)
}

#[cfg(not(target_arch = "wasm32"))]
fn install_current_runtime(app: &mut App, sector: Sector) -> Result<(), Box<dyn Error>> {
    let archive = std::env::current_exe()?.with_file_name("game.npak");
    #[cfg(feature = "source")]
    if !archive.try_exists()? {
        return install_source(app, None, sector);
    }
    install_archive(app, &archive, sector)
}

#[cfg(not(target_arch = "wasm32"))]
fn install_archive(app: &mut App, path: &Path, sector: Sector) -> Result<(), Box<dyn Error>> {
    let source = RuntimeAssetSource::from_npak(path)
        .map_err(|error| format!("could not open {}: {error}", path.display()))?;
    install_cooked(app, source, sector)
}

fn install_cooked(
    app: &mut App,
    source: RuntimeAssetSource,
    sector: Sector,
) -> Result<(), Box<dyn Error>> {
    app.set_asset_source(source)?;
    switch_scene_sync(app.world_mut()?, sector.asset()?)?;
    app.add_plugins(GamePlugin)?;
    Ok(())
}

#[cfg(all(feature = "editor-play", any(unix, windows)))]
pub fn run_editor_play(scene_path: &Path) -> Result<(), Box<dyn Error>> {
    let mut app = desktop_app(false, None)?;
    app.insert_resource(Campaign::default())?;
    install_source(&mut app, Some(scene_path), Sector::One)?;
    editor_play::run(app)
}

#[cfg(all(feature = "source", not(target_arch = "wasm32")))]
fn install_source(
    app: &mut App,
    snapshot: Option<&Path>,
    mut sector: Sector,
) -> Result<(), Box<dyn Error>> {
    use crate::{arena::source::SourceProject, development_root};

    let root = development_root()?;
    #[cfg(feature = "hot-reload")]
    let watcher = nara_asset::watch::AssetWatcher::new(root.join("assets"))?;
    let assets = open_development_assets(&root)?;
    let project = SourceProject::new(app)?;
    let document = snapshot
        .map(|path| project.read_snapshot(&assets, path))
        .transpose()?;
    if let Some(document) = &document
        && project
            .read_scene(&assets, Sector::Two.asset()?)
            .is_ok_and(|saved| saved.id == document.id)
    {
        sector = Sector::Two;
        app.world_mut()?.resource_mut::<Campaign>().sector = sector;
    }
    let id = sector.asset()?;
    app.set_asset_source(assets.clone())?;
    let prepared = document
        .as_ref()
        .map(|scene| project.cook(scene))
        .transpose()?;
    if let Some(scene) = &prepared {
        switch_scene_asset_sync(app.world_mut()?, id, scene)?;
    } else {
        switch_scene_sync(app.world_mut()?, id)?;
    }
    app.add_plugins(GamePlugin)?;
    #[cfg(feature = "hot-reload")]
    {
        use crate::arena::source::SceneLayers;

        let layers = SceneLayers::capture(&project, &assets, id, document);
        reload::Reload::new(root, project, layers, id, prepared, watcher).install(app)?;
    }
    Ok(())
}

#[cfg(all(feature = "source", not(target_arch = "wasm32")))]
fn open_development_assets(root: &Path) -> Result<RuntimeAssetSource, Box<dyn Error>> {
    use nara::{
        asset::{AssetLoadError, ImporterRegistry},
        render2d::material::register_wesl_importers,
    };

    let mut importers = ImporterRegistry::new();
    register_wesl_importers(&mut importers)?;
    RuntimeAssetSource::from_project_dir_with_importers(root, "assets", importers, "development")
        .map_err(|error| -> Box<dyn Error> {
            match error {
                AssetLoadError::Scan(error) => Box::new(error),
                error => Box::new(error),
            }
        })
}

fn desktop_app(
    #[cfg(not(target_arch = "wasm32"))] process_owned_gamepad: bool,
    settings_store: Option<GameSaveStore>,
) -> Result<App, Box<dyn Error>> {
    let mut app = App::new();
    let plugins = DefaultPlugins::new(TITLE).with_window_size(WINDOW_SIZE.0, WINDOW_SIZE.1);
    #[cfg(not(target_arch = "wasm32"))]
    let plugins = if process_owned_gamepad {
        plugins.without_gamepad()
    } else {
        plugins
    };
    app.add_plugins(plugins)?;
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if process_owned_gamepad {
        app.add_plugin(nara::input::GamepadPlugin::process_owned(true))?;
    }
    app.world_mut()?
        .resource_mut::<AudioMixer>()
        .add_bus(AudioBusId::new(MENU_BUS))?;
    register_scene_roles(&mut app)?;
    app.insert_resource(world::post_process())?;
    settings::install(app.world_mut()?, settings_store).map_err(|error| error.to_string())?;
    let controls = (menu::route, settings::apply, read_controls)
        .chain()
        .in_set(FrameIntentSet::Collect);
    #[cfg(target_arch = "wasm32")]
    let controls = controls.run_if(not(resource_exists::<web::PendingSaves>));
    if cfg!(not(target_arch = "wasm32")) {
        app.add_systems(FrameCleanup, menu::save_on_exit)?;
    }
    app.add_systems(
        Startup,
        (hud::setup, fonts::register_hud, hud::update).chain(),
    )?
    .add_systems(FrameIntent, controls)?
    .add_systems(Update, world::update_fade)?
    .add_systems(
        CoreStage::PostUpdate,
        hud::update.run_if(resource_exists::<menu::MenuFlow>),
    )?
    .add_systems(
        CoreStage::TaskUpdate,
        (
            world::dress_arena
                .after(resolve_switch)
                .after(SpriteSourceHydrationSet),
            menu::settle_scene.after(world::dress_arena),
            (
                propagate_spatial,
                hud::update.run_if(not(resource_exists::<menu::MenuFlow>)),
            )
                .after(world::dress_arena)
                .run_if(resource_changed::<ArenaInstance>),
        ),
    )?
    .add_systems(
        FixedUpdate,
        (
            world::update_appearance
                .before(SpatialSet::AfterFixed)
                .before(SpriteAnimationUpdateSet)
                .run_if(gameplay_active),
            hud::update.run_if(not(resource_exists::<menu::MenuFlow>)),
        )
            .in_set(FixedUpdateSet::Finalize),
    )?;
    Ok(app)
}

fn read_controls(
    actions: Res<ActionState>,
    active: Option<Res<GameplayActive>>,
    mut input: ResMut<PilotInput>,
    mut exit: ResMut<AppExitRequests>,
) {
    if active.as_ref().is_some_and(|active| !active.0) {
        return;
    }
    input.movement = actions.axis_2d_with_deadzone("move", RadialDeadZone::default());
    if actions.just_pressed("restart") {
        input.restart = true;
    }
    if active.is_none()
        && actions.edges().iter().any(|edge| {
            edge.action.as_str() == "pause"
                && edge.phase == ActionPhase::Started
                && edge.binding == Some(InputBinding::Key(KeyCode::Escape))
        })
    {
        exit.request_exit();
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn presented_hud_glyphs(frame: &DesktopPresentedFrame, hud: Option<UiPresentation>) -> u64 {
    hud.filter(|hud| hud.window == frame.window && hud.frame_index == frame.frame_index)
        .map_or(0, |hud| hud.work.glyphs as u64)
}

#[cfg(not(target_arch = "wasm32"))]
fn hud_presentation(world: &World) -> Option<UiPresentation> {
    let hud = world.get_resource::<hud::HudState>()?;
    world.get_non_send::<Ui>()?.presentation(hud.id())
}

#[cfg(not(target_arch = "wasm32"))]
fn is_game_frame(frame: &DesktopPresentedFrame, glyphs: u64) -> bool {
    frame.window == WindowId::PRIMARY
        && frame.direct_surface
        && glyphs > 0
        && frame.world_instances > 0
}

#[cfg(not(target_arch = "wasm32"))]
fn presented_game(
    presentation: &DesktopPresentation,
    hud: Option<UiPresentation>,
) -> Option<(DesktopPresentedFrame, u64)> {
    let frame = presentation.latest()?;
    let glyphs = presented_hud_glyphs(&frame, hud);
    is_game_frame(&frame, glyphs).then_some((frame, glyphs))
}
