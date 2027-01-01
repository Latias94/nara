//! Winit and WGPU presentation for Night Relay.

use std::error::Error;
#[cfg(not(target_arch = "wasm32"))]
use std::{io, path::Path};

use nara::{
    app::{FrameCleanup, FrameCleanupSet, FrameIntent, FrameIntentSet},
    audio::AudioBusId,
    ecs::{
        bevy_ecs::schedule::common_conditions::{not, resource_changed, resource_exists},
        schedule::IntoScheduleConfigs,
    },
    input::{ActionPhase, InputBinding},
    prelude::*,
    render2d::{
        animation::SpriteAnimationUpdateSet, particles::ParticleUpdateSet,
        sprite::SpriteSourceHydrationSet,
    },
    scene::spatial::{SpatialConsumerSet, SpatialFixedSet, propagate_spatial},
};
#[cfg(not(target_arch = "wasm32"))]
use nara::{
    render_wgpu::desktop::{DesktopPresentation, DesktopPresentedFrame},
    save::prelude::{FileSaveBackend, SaveError, SaveStore},
    ui::{Ui, UiPresentation},
    window::WindowId,
};

#[cfg(not(target_arch = "wasm32"))]
use crate::campaign::SaveSnapshot;
use crate::{
    GamePlugin, TITLE, WINDOW_SIZE,
    audio::MENU_BUS,
    campaign::{Campaign, Sector, resolve_switch},
    scene_roles::register_scene_roles,
    simulation::{ArenaInstance, GameplayActive, gameplay_active, simulation_active},
};

#[cfg(all(feature = "editor-play", any(unix, windows)))]
mod editor_play;
mod fonts;
mod hud;
mod menu;
#[cfg(not(target_arch = "wasm32"))]
mod probe;
#[cfg(not(target_arch = "wasm32"))]
pub use probe::verify_dw9_input;
#[cfg(all(feature = "hot-reload", not(target_arch = "wasm32")))]
mod reload;
#[cfg(any(test, target_arch = "wasm32"))]
mod save_startup;
mod settings;
mod storage;
#[cfg(target_arch = "wasm32")]
#[path = "web.rs"]
pub(crate) mod web;
mod world;

#[cfg(target_arch = "wasm32")]
pub fn web_app() -> Result<App, Box<dyn Error>> {
    // The synchronous binary entry delegates to the same async startup as wasm-bindgen.
    let mut app = App::new();
    app.set_runner(|_| {
        nara::asset::web::wasm_bindgen_futures::spawn_local(async {
            if let Err(error) = web::run().await {
                nara::window::report_web_error(&error.to_string());
            }
        });
        Ok(Default::default())
    });
    Ok(app)
}

#[cfg(target_arch = "wasm32")]
fn web_app_with_source(source: RuntimeAssetSource) -> Result<App, Box<dyn Error>> {
    let mut app = title_app(Campaign::default(), source)?;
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
    fresh_save_directory(save_dir)?;
    let campaign = Campaign::load(SaveStore::in_dir(save_dir), crate::campaign::PROGRESS_SLOT)?;
    let mut app = title_app(campaign, Some(SaveStore::in_dir(save_dir)))?;
    probe::verify_r3(&mut app, save_dir)
}
#[cfg(not(target_arch = "wasm32"))]
fn fresh_save_directory(save_dir: &Path) -> Result<(), Box<dyn Error>> {
    match std::fs::read_dir(save_dir) {
        Ok(mut entries) => {
            if entries.next().transpose()?.is_some() {
                return Err("use a fresh save directory for game flow verification".into());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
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
    #[cfg(all(
        feature = "editor-play",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    nara::dev_runtime::launch_mode()?.require_windowed(match probe {
        probe::Smoke::FirstPresent => "--verify-first-present",
        probe::Smoke::Pickup => "--verify-gameplay",
    })?;
    let mut app = desktop_app(true, None)?;
    app.insert_resource(Campaign::default())?;
    install_current_runtime(&mut app, Sector::One)?;
    probe::verify_present(&mut app, probe)
}

#[cfg(not(target_arch = "wasm32"))]
fn persistent_title_app() -> Result<App, Box<dyn Error>> {
    #[cfg(all(
        feature = "editor-play",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    if nara::dev_runtime::launch_mode()? != nara::dev_runtime::DevLaunchMode::Windowed {
        return title_app(Campaign::default(), None);
    }
    let open = |slot| {
        SaveStore::for_app(crate::campaign::SAVE_APP)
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

fn title_app(
    mut campaign: Campaign,
    #[cfg(target_arch = "wasm32")] source: RuntimeAssetSource,
    #[cfg(not(target_arch = "wasm32"))] settings_store: Option<SaveStore<FileSaveBackend>>,
) -> Result<App, Box<dyn Error>> {
    let mut app = desktop_app(
        #[cfg(not(target_arch = "wasm32"))]
        true,
        #[cfg(not(target_arch = "wasm32"))]
        settings_store,
    )?;
    campaign.sector = Sector::One;
    app.insert_resource(campaign)?;
    #[cfg(target_arch = "wasm32")]
    install_cooked(&mut app, source, Sector::One)?;
    #[cfg(not(target_arch = "wasm32"))]
    install_current_runtime(&mut app, Sector::One)?;
    fonts::install(app.world_mut()?)?;
    menu::install(app.world_mut()?).map_err(|error| error.to_string())?;
    Ok(app)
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
    let source = nara::scene::cooked::boot::open_scene_archive(path)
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
    sector: Sector,
) -> Result<(), Box<dyn Error>> {
    let root = crate::development_root()?;
    install_source_at(app, &root, snapshot, sector)
}

#[cfg(all(feature = "source", not(target_arch = "wasm32")))]
fn install_source_at(
    app: &mut App,
    root: &Path,
    snapshot: Option<&Path>,
    mut sector: Sector,
) -> Result<(), Box<dyn Error>> {
    use crate::arena::source::SourceProject;

    let project = SourceProject::new(app)?;
    let assets = open_development_assets(root, &project)?;
    let authored = snapshot
        .map(|_| crate::open_authored_assets(root))
        .transpose()?;
    let document = snapshot
        .zip(authored.as_ref())
        .map(|(path, source)| project.read_snapshot(source, path))
        .transpose()?;
    if let Some((document, source)) = document.as_ref().zip(authored.as_ref())
        && project
            .read_scene(source, Sector::Two.asset()?)
            .is_ok_and(|saved| saved.id == document.id)
    {
        sector = Sector::Two;
        app.world_mut()?.resource_mut::<Campaign>().sector = sector;
    }
    let id = sector.asset()?;
    app.set_asset_source(assets)?;
    let prepared = document
        .as_ref()
        .map(|scene| project.cook(scene))
        .transpose()?;
    #[cfg(feature = "hot-reload")]
    {
        use crate::arena::source::SceneLayers;

        let layers = authored.as_ref().map_or(SceneLayers::Saved, |source| {
            SceneLayers::capture(&project, source, id, document)
        });
        reload::install(app, root.to_owned(), project, layers)?;
    }
    if let Some(scene) = &prepared {
        // Keep the saved product resident so the watcher can track its source and prefabs.
        #[cfg(feature = "hot-reload")]
        if let Err(error) = nara::asset::load_asset_sync::<SceneAsset>(app.world_mut()?, id) {
            eprintln!("Night Relay could not watch the saved scene at startup: {error}");
        }
        switch_scene_asset_sync(app.world_mut()?, id, scene)?;
    } else {
        switch_scene_sync(app.world_mut()?, id)?;
    }
    app.add_plugins(GamePlugin)?;
    Ok(())
}

#[cfg(all(feature = "source", not(target_arch = "wasm32")))]
fn open_development_assets(
    root: &Path,
    project: &crate::arena::source::SourceProject,
) -> Result<RuntimeAssetSource, Box<dyn Error>> {
    let paths = nara_cook::project::read_project_paths(root)?;
    let importers = nara_cook::preview::project_preview_importers(project.schemas())?;
    Ok(
        RuntimeAssetSource::from_project_dir_with_importers_and_scan_options(
            root,
            &paths.assets,
            importers,
            "development",
            (&paths).into(),
        )?,
    )
}

fn desktop_app(
    #[cfg(not(target_arch = "wasm32"))] process_owned_gamepad: bool,
    #[cfg(not(target_arch = "wasm32"))] settings_store: Option<SaveStore<FileSaveBackend>>,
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
    #[cfg(all(
        feature = "editor-play",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    let process_owned_gamepad = process_owned_gamepad
        && nara::dev_runtime::launch_mode()? == nara::dev_runtime::DevLaunchMode::Windowed;
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if process_owned_gamepad {
        app.add_plugin(nara::input::GamepadPlugin::process_owned(true))?;
    }
    configure_presentation(
        &mut app,
        RenderTarget::PrimaryWindow,
        #[cfg(not(target_arch = "wasm32"))]
        settings_store,
    )?;
    Ok(app)
}

fn configure_presentation(
    app: &mut App,
    target: RenderTarget,
    #[cfg(not(target_arch = "wasm32"))] settings_store: Option<SaveStore<FileSaveBackend>>,
) -> Result<(), Box<dyn Error>> {
    app.world_mut()?
        .resource_mut::<AudioMixer>()
        .add_bus(AudioBusId::new(MENU_BUS))?;
    register_scene_roles(app)?;
    #[cfg(target_arch = "wasm32")]
    app.insert_resource(nara::render_core::gpu::RenderMemoryBudget::wasm_standard())?;
    fonts::install_world_text(app.world_mut()?)?;
    settings::install(
        app.world_mut()?,
        #[cfg(not(target_arch = "wasm32"))]
        settings_store,
    )
    .map_err(|error| error.to_string())?;
    install_presentation_systems(app, target)
}

fn install_world_clocks(app: &mut App) -> Result<(), Box<dyn Error>> {
    app.configure_sets(
        FixedUpdate,
        (
            nara::animation::AnimationSet::Fixed.run_if(simulation_active),
            SpriteAnimationUpdateSet.run_if(simulation_active),
            ParticleUpdateSet.run_if(simulation_active),
        ),
    )?
    .configure_sets(
        Update,
        (
            nara::animation::AnimationSet::Frame.run_if(simulation_active),
            SpriteAnimationUpdateSet.run_if(simulation_active),
        ),
    )?
    .configure_sets(PostUpdate, ParticleUpdateSet.run_if(simulation_active))?
    .add_systems(Update, world::update_fade)?;
    Ok(())
}

fn install_presentation_systems(app: &mut App, target: RenderTarget) -> Result<(), Box<dyn Error>> {
    use nara::save::prelude::{ManagedSaveSlot, SaveAppExt};
    install_world_clocks(app)?;
    app.register_save_slot_close(|campaign: &mut Campaign| campaign.save.as_mut())?
        .register_save_slot_close(|slot: &mut ManagedSaveSlot<settings::SettingsSnapshot>| {
            Some(slot)
        })?;
    // route applies committed settings before projecting prompts or reading actions.
    let controls = (menu::route, read_controls)
        .chain()
        .in_set(FrameIntentSet::Collect);
    #[cfg(target_arch = "wasm32")]
    let controls = controls.run_if(not(resource_exists::<web::PendingSaves>));
    if cfg!(not(target_arch = "wasm32")) {
        app.add_systems(
            FrameCleanup,
            menu::save_on_exit
                .in_set(FrameCleanupSet::Prepare)
                .after(crate::campaign::checkpoint_progress),
        )?;
    }
    app.add_systems(
        Startup,
        (
            move |world: &mut World| hud::setup(world, target),
            fonts::register_hud,
            hud::update,
        )
            .chain()
            .in_set(SpatialSet::StartupReady),
    )?
    .add_systems(First, fonts::sync_budget)?
    .add_systems(FrameIntent, controls)?
    .add_systems(
        CoreStage::PostUpdate,
        hud::update
            .after(SpatialConsumerSet::FloatingText)
            .run_if(resource_exists::<menu::MenuFlow>),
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
                .chain()
                .after(menu::settle_scene)
                .run_if(resource_changed::<ArenaInstance>),
        ),
    )?
    .add_systems(
        FixedUpdate,
        (
            crate::simulation::read_pilot_actions
                .in_set(FixedSimSet::Input)
                .run_if(gameplay_active),
            (
                world::update_appearance
                    .in_set(SpatialFixedSet::TransformWriters)
                    .before(SpriteAnimationUpdateSet)
                    .run_if(gameplay_active),
                hud::update
                    .after(SpatialFixedSet::AudioSpatial)
                    .run_if(not(resource_exists::<menu::MenuFlow>)),
            )
                .in_set(FixedUpdateSet::Finalize),
        ),
    )?;
    #[cfg(not(target_arch = "wasm32"))]
    app.add_systems(CoreStage::TaskUpdate, poll_saves.before(resolve_switch))?;
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn night_relay_fixed_update_with_animation_is_unambiguous() -> Result<(), Box<dyn Error>> {
    use nara::ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings};

    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    assert!(app.has_plugin(nara::animation::AnimationPlugin::declaration().id));
    app.set_schedule_build_settings(
        FixedUpdate,
        ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        },
    )?;
    install_presentation_systems(&mut app, RenderTarget::PrimaryWindow)?;
    crate::simulation::install_systems(&mut app)?;
    let report = app.inspect_schedule(FixedUpdate)?;
    assert!(report.ambiguities.is_empty(), "{report:#?}");
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn night_relay_schedules_are_unambiguous() -> Result<(), Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin)?;
    install_presentation_systems(&mut app, RenderTarget::PrimaryWindow)?;
    crate::simulation::install_systems(&mut app)?;
    for report in [
        app.inspect_schedule(Startup)?,
        app.inspect_schedule(CoreStage::TaskUpdate)?,
        app.inspect_schedule(FrameIntent)?,
        app.inspect_schedule(FixedUpdate)?,
        app.inspect_schedule(Update)?,
        app.inspect_schedule(CoreStage::PostUpdate)?,
        app.inspect_schedule(FrameCleanup)?,
    ] {
        assert!(!report.systems.is_empty());
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub fn verify_gallery(dir: &Path) -> Result<(), Box<dyn Error>> {
    use nara::render_wgpu::{OffscreenRunner, OffscreenRunnerConfig, wgpu};
    use std::time::Duration;

    std::fs::create_dir_all(dir)?;
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let timeout = match gpu.adapter().get_info().device_type {
        wgpu::DeviceType::Cpu => Duration::from_secs(180),
        _ => Duration::from_secs(30),
    };
    let config = OffscreenRunnerConfig {
        gpu_timeout: timeout,
        readback_timeout: timeout,
        ..Default::default()
    };
    let extent = Extent2d::new(1280, 720).unwrap();
    for (sector, filename) in [
        (Sector::One, "night_relay.png"),
        (Sector::Two, "night_relay_sector_2.png"),
    ] {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::offscreen())?;
        let mut builder = OffscreenRunner::builder(gpu.clone(), app, extent, config)?;
        let target = RenderTarget::Image(builder.primary_image().image());
        let app = builder.app_mut();
        configure_presentation(app, target, None)?;
        app.insert_resource(Campaign {
            sector,
            ..Default::default()
        })?;
        install_gallery_sector(app, sector)?;
        fonts::install(app.world_mut()?)?;
        app.add_systems(
            CoreStage::TaskUpdate,
            (move |mut cameras: Query<&mut Camera>| {
                for mut camera in &mut cameras {
                    if camera.flat().is_some() {
                        camera.target = target;
                    }
                }
            })
            .after(world::dress_arena),
        )?;
        let mut runner = builder.start()?;
        // Source imports and cooked texture loads finish asynchronously. Keep the
        // simulation clock still until the renderer has all the scene artwork.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            runner.runtime_mut().drive(Duration::ZERO)?;
            if gallery_ready(runner.runtime().world(), sector) {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(format!("timed out loading Night Relay artwork for {sector:?}").into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let step = Duration::from_nanos(16_666_667);
        // Advance the arena animation at fixed time before submitting the gallery frame.
        for _ in 0..30 {
            runner.runtime_mut().drive(step)?;
        }
        let frame = runner.step(step)?;
        runner.write_primary_png(&frame, dir.join(filename))?;
        runner.finish()?;
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn gallery_ready(world: &World, sector: Sector) -> bool {
    use nara::render2d::sprite_render::batching::{QueuedSpriteItems, SpriteBatchKind};

    let Some(effects) = world.get_resource::<world::ArenaEffects>() else {
        return false;
    };
    let sprites = world.resource::<QueuedSpriteItems>().as_slice();
    let mut courier = false;
    let mut gate = false;
    let mut deck = sector == Sector::One;
    let mut cells = 0;
    for sprite in sprites {
        if Some(sprite.entity) == effects.gate {
            gate |= sprite.material_extension.is_some();
        }
        if sprite.image.is_some() {
            courier |= Some(sprite.entity) == effects.pilot;
            deck |= sprite.kind == SpriteBatchKind::Tilemap;
            if world.get::<AnimationPlayer>(sprite.entity).is_some() {
                cells += 1;
            }
        }
    }
    courier && gate && deck && cells == crate::arena::CELL_COUNT
}

#[cfg(not(target_arch = "wasm32"))]
fn install_gallery_sector(app: &mut App, sector: Sector) -> Result<(), Box<dyn Error>> {
    #[cfg(feature = "source")]
    {
        install_source(app, None, sector)
    }
    #[cfg(not(feature = "source"))]
    {
        if !std::env::current_exe()?
            .with_file_name("game.npak")
            .is_file()
        {
            let local = nara::scene::cooked::boot::project_cooked_archive(Path::new("."));
            let archive = if local.is_file() {
                local
            } else {
                nara::scene::cooked::boot::project_cooked_archive(Path::new("reference-game"))
            };
            return install_archive(app, &archive, sector);
        }
        install_current_runtime(app, sector)
    }
}

fn poll_saves(world: &mut World) -> nara::ecs::bevy_ecs::error::Result {
    let delta = world.resource::<RealTime>().delta;
    if world.resource_mut::<Campaign>().poll_save(delta) {
        menu::sync_title_progress(world);
    }
    settings::poll_save(world)?;
    storage::refresh(world);
    Ok(())
}

fn read_controls(
    actions: Res<ActionState>,
    active: Option<Res<GameplayActive>>,
    mut exit: ResMut<AppExitRequests>,
) {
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
